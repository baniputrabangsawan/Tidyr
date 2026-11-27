//! Typed source identity and content access.
//!
//! The desktop backend addresses files by filesystem path; the Android
//! backend addresses media by MediaStore content URI and documents by SAF
//! document URI. Both must flow through the same dedupe/plan/journal
//! pipeline, so every reference carries a typed identity instead of a bare
//! `PathBuf` that would force URIs to masquerade as paths.
//!
//! Design rules (docs/ANDROID.md D3):
//! - `SourceId` is the identity; `display` is only for humans and logs.
//! - Content is read through [`ContentReader`], never by opening `path`
//!   directly, so Android streams from a ContentResolver-backed FD while
//!   desktop keeps `File::open` with zero behavioral change.
//! - The filesystem backend is the default; it must pass every existing
//!   desktop test unchanged.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// Where a scanned item actually lives.
///
/// Variants are exhaustive on purpose: adding a backend means adding a
/// variant here and handling it in every executor, which is the review
/// point where safety invariants get checked.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SourceId {
    /// A regular filesystem path (desktop, CLI, tests).
    Path { path: PathBuf },
    /// A MediaStore item: content URI plus the row id that produced it.
    /// The URI string is opaque; it is never parsed into path segments.
    MediaStore { uri: String, media_id: i64 },
    /// A SAF document: document URI plus the tree grant it came from.
    Saf { uri: String, tree_uri: String },
}

impl SourceId {
    /// Stable serialization for journals, caches, and plans. URIs are kept
    /// verbatim; no canonicalization is attempted because providers differ.
    pub fn key(&self) -> String {
        match self {
            SourceId::Path { path } => format!("path:{}", path.to_string_lossy()),
            SourceId::MediaStore { uri, media_id } => format!("ms:{media_id}:{uri}"),
            SourceId::Saf { uri, tree_uri } => format!("saf:{tree_uri}:{uri}"),
        }
    }

    /// File name for display and journaling, when one can be derived.
    pub fn file_name(&self) -> Option<String> {
        match self {
            SourceId::Path { path } => path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.to_string()),
            // The last path segment of a content URI is usually the display
            // name or a numeric id; treat it as a display hint only.
            SourceId::MediaStore { uri, .. } | SourceId::Saf { uri, .. } => uri
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string()),
        }
    }

    /// True when this identity is a plain filesystem path.
    pub fn is_path(&self) -> bool {
        matches!(self, SourceId::Path { .. })
    }

    /// The filesystem path, when this is one. Android backends never have
    /// one; callers must not fall back to guessing paths from URIs.
    pub fn as_path(&self) -> Option<&Path> {
        match self {
            SourceId::Path { path } => Some(path),
            _ => None,
        }
    }
}

impl fmt::Display for SourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SourceId::Path { path } => write!(f, "{}", path.display()),
            SourceId::MediaStore { uri, media_id } => write!(f, "media:{media_id}:{uri}"),
            SourceId::Saf { uri, .. } => write!(f, "saf:{uri}"),
        }
    }
}

impl From<PathBuf> for SourceId {
    fn from(path: PathBuf) -> Self {
        SourceId::Path { path }
    }
}

/// A content stream that supports positioning without reopening its source.
pub trait ReadSeek: std::io::Read + std::io::Seek {}

impl<T: std::io::Read + std::io::Seek> ReadSeek for T {}

/// Opens content for reading as a byte stream.
///
/// Implementations:
/// - [`FileReader`]: desktop/CLI/tests, `std::fs::File` (unchanged behavior).
/// - Android bridge: wraps a ParcelFileDescriptor handed over JNI; the FD is
///   owned by the returned reader and closed on drop.
///
/// The trait exists so hashing and verification never depend on where the
/// bytes live. Every read is streaming; no implementation may buffer a whole
/// media file (safety doc: "file content is never held fully in memory").
pub trait ContentReader: Send + Sync {
    /// Open the source for reading. Returns an error the caller can map to
    /// "unreadable/changed" without distinguishing why.
    fn open(&self, id: &SourceId) -> std::io::Result<Box<dyn std::io::Read + Send>>;

    /// Open a seekable stream when the provider supports it. `None` means the
    /// caller must use `open` and consume sequentially; real access errors
    /// must be returned as errors, not disguised as unsupported seeking.
    fn open_seekable(&self, _id: &SourceId) -> std::io::Result<Option<Box<dyn ReadSeek + Send>>> {
        Ok(None)
    }
}

/// Filesystem-backed reader: the desktop default.
#[derive(Debug, Clone, Copy, Default)]
pub struct FileReader;

impl ContentReader for FileReader {
    fn open(&self, id: &SourceId) -> std::io::Result<Box<dyn std::io::Read + Send>> {
        match id {
            SourceId::Path { path } => {
                std::fs::File::open(path).map(|f| Box::new(f) as Box<dyn std::io::Read + Send>)
            }
            // A URI is not a path. Opening it through the filesystem would
            // silently hash the wrong bytes (or fail confusingly); refuse
            // loudly instead.
            _ => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "non-path source requires a platform reader",
            )),
        }
    }

    fn open_seekable(&self, id: &SourceId) -> std::io::Result<Option<Box<dyn ReadSeek + Send>>> {
        match id {
            SourceId::Path { path } => Ok(Some(Box::new(std::fs::File::open(path)?))),
            _ => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "non-path source requires a platform reader",
            )),
        }
    }
}

/// Shared reader handle for parallel hashing.
pub type SharedReader = Arc<dyn ContentReader>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn path_key_roundtrips_through_serde() {
        let id = SourceId::Path {
            path: PathBuf::from("/tmp/a b.txt"),
        };
        let json = serde_json::to_string(&id).unwrap();
        let back: SourceId = serde_json::from_str(&json).unwrap();
        assert_eq!(id, back);
        assert!(id.is_path());
        assert_eq!(id.file_name().as_deref(), Some("a b.txt"));
    }

    #[test]
    fn uri_ids_never_masquerade_as_paths() {
        let ms = SourceId::MediaStore {
            uri: "content://media/external/images/42".to_string(),
            media_id: 42,
        };
        assert!(!ms.is_path());
        assert!(ms.as_path().is_none());
        let saf = SourceId::Saf {
            uri: "content://com.android.providers.downloads.documents/doc/9".to_string(),
            tree_uri: "content://com.android.externalstorage.documents/tree/primary%3ADownload"
                .to_string(),
        };
        assert!(!saf.is_path());
        // FileReader refuses non-path ids instead of guessing.
        let kind = FileReader
            .open(&ms)
            .err()
            .map(|e| e.kind())
            .unwrap_or(std::io::ErrorKind::Other);
        assert_eq!(kind, std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn file_reader_streams_real_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.txt");
        std::fs::write(&p, b"hello").unwrap();
        let mut r = FileReader.open(&SourceId::Path { path: p }).unwrap();
        let mut buf = String::new();
        r.read_to_string(&mut buf).unwrap();
        assert_eq!(buf, "hello");
    }

    #[test]
    fn source_json_shapes_remain_stable() {
        let cases = [
            (
                SourceId::Path {
                    path: PathBuf::from("/a"),
                },
                serde_json::json!({"kind": "path", "path": "/a"}),
            ),
            (
                SourceId::MediaStore {
                    uri: "content://media/42".into(),
                    media_id: 42,
                },
                serde_json::json!({"kind": "media_store", "uri": "content://media/42", "media_id": 42}),
            ),
            (
                SourceId::Saf {
                    uri: "content://docs/1".into(),
                    tree_uri: "content://tree/2".into(),
                },
                serde_json::json!({"kind": "saf", "uri": "content://docs/1", "tree_uri": "content://tree/2"}),
            ),
        ];
        for (source, json) in cases {
            assert_eq!(serde_json::to_value(&source).unwrap(), json);
            assert_eq!(serde_json::from_value::<SourceId>(json).unwrap(), source);
        }
    }
}
