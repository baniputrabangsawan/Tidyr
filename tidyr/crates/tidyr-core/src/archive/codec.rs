//! Single-file ZIP encoding. Policy, ownership, and recovery stay in apply.

use crate::{Error, Result};

pub(crate) fn require_enabled() -> Result<()> {
    if cfg!(feature = "zip-archive") {
        Ok(())
    } else {
        Err(Error::ActionFailed("zip-archive-feature-disabled".into()))
    }
}

#[cfg(feature = "zip-archive")]
pub(crate) use enabled::{verify_single, write_single};

#[cfg(feature = "zip-archive")]
mod enabled {
    use std::io::{self, Read, Write};
    use std::path::{Component, Path};

    use crate::backend::FsBackend;
    use crate::scan::CancelFlag;
    use crate::source::{ContentReader, SourceId};
    use crate::{Error, Result};

    fn zip_error(error: zip::result::ZipError) -> Error {
        match error {
            zip::result::ZipError::Io(error) => Error::Io(error),
            error => Error::ActionFailed(format!("invalid-zip: {error}")),
        }
    }

    fn check_cancel(cancel: &CancelFlag) -> Result<()> {
        if cancel.is_cancelled() {
            Err(Error::Io(io::Error::new(
                io::ErrorKind::Interrupted,
                "cancelled",
            )))
        } else {
            Ok(())
        }
    }

    fn check_name(name: &str) -> Result<()> {
        let mut parts = Path::new(name).components();
        if name.contains(['/', '\\', '\0'])
            || !matches!(parts.next(), Some(Component::Normal(_)))
            || parts.next().is_some()
        {
            return Err(Error::ActionFailed("invalid-zip-entry-name".into()));
        }
        Ok(())
    }

    /// The caller creates the output exclusively and durably stamps ownership
    /// before giving this function its writer. Never buffer a whole source.
    pub(crate) fn write_single(
        source: &Path,
        writer: &mut dyn Write,
        name: &str,
        size: u64,
        cancel: &CancelFlag,
    ) -> Result<()> {
        check_name(name)?;
        check_cancel(cancel)?;
        let mut source = FsBackend.open_read(&SourceId::from(source.to_path_buf()))?;
        let mut zip = zip::ZipWriter::new_stream(&mut *writer);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .large_file(size >= u32::MAX as u64)
            .unix_permissions(0o600);
        zip.start_file(name, options).map_err(zip_error)?;
        let mut buffer = [0; 64 * 1024];
        let mut copied = 0u64;
        loop {
            check_cancel(cancel)?;
            let count = source.read(&mut buffer)?;
            check_cancel(cancel)?;
            if count == 0 {
                break;
            }
            copied = copied
                .checked_add(count as u64)
                .ok_or_else(|| Error::ActionFailed("archive-size-overflow".into()))?;
            if copied > size {
                return Err(Error::ActionFailed("archive-source-size-changed".into()));
            }
            zip.write_all(&buffer[..count])?;
            check_cancel(cancel)?;
        }
        if copied != size {
            return Err(Error::ActionFailed("archive-source-size-changed".into()));
        }
        zip.finish().map_err(zip_error)?;
        writer.flush()?;
        check_cancel(cancel)
    }

    /// Verify both headers and the entire bounded decompressed content. Never
    /// extract or interpret the entry name as a destination path.
    pub(crate) fn verify_single(
        path: &Path,
        name: &str,
        size: u64,
        hash: &str,
        cancel: &CancelFlag,
    ) -> Result<()> {
        check_name(name)?;
        check_cancel(cancel)?;
        let reader = FsBackend
            .open_seekable(&SourceId::from(path.to_path_buf()))?
            .ok_or_else(|| Error::ActionFailed("archive-seek-unavailable".into()))?;
        let mut zip = zip::ZipArchive::new(reader).map_err(zip_error)?;
        if zip.len() != 1 || zip.has_duplicate_names() || zip.offset() != 0 {
            return Err(Error::ActionFailed("archive-requires-one-entry".into()));
        }
        // ZIP 9.9.0 keeps this security check opt-in (RUSTSEC-2026-0548).
        zip.validate_header_consistency().map_err(zip_error)?;
        let entry = zip.by_index(0).map_err(zip_error)?;
        if !entry.is_file()
            || entry.is_symlink()
            || entry.encrypted()
            || entry.compression() != zip::CompressionMethod::Deflated
            || entry.name_raw() != name.as_bytes()
            || entry.size() != size
            || entry
                .unix_mode()
                .is_some_and(|mode| mode & 0o170000 != 0o100000)
        {
            return Err(Error::ActionFailed("archive-entry-mismatch".into()));
        }
        let bound = size
            .checked_add(1)
            .ok_or_else(|| Error::ActionFailed("archive-size-overflow".into()))?;
        let (actual_hash, actual_size) =
            crate::dedupe::hash_reader(&mut entry.take(bound), cancel)?;
        if actual_size != size || actual_hash != hash {
            return Err(Error::ActionFailed("archive-content-mismatch".into()));
        }
        check_cancel(cancel)
    }
}

#[cfg(all(test, feature = "zip-archive"))]
mod tests {
    use super::*;
    use crate::backend::FsBackend;
    use crate::scan::CancelFlag;
    use std::io::{Cursor, Write};

    fn verify(bytes: &[u8], expected: &[u8]) -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.zip");
        FsBackend::write(&path, bytes).unwrap();
        verify_single(
            &path,
            "猫.bin",
            expected.len() as u64,
            blake3::hash(expected).to_hex().as_ref(),
            &CancelFlag::new(),
        )
    }

    fn fixture(names: &[&str], symlink: bool) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for name in names {
            if symlink {
                zip.add_symlink(*name, "elsewhere", options).unwrap();
            } else {
                zip.start_file(*name, options).unwrap();
                zip.write_all(b"payload").unwrap();
            }
        }
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn verification_rejects_bad_multi_symlink_and_mismatched_headers() {
        assert!(verify(b"not zip", b"payload").is_err());
        assert!(verify(&fixture(&["猫.bin", "other"], false), b"payload").is_err());
        assert!(verify(&fixture(&["猫.bin"], true), b"payload").is_err());
        let mut headers = fixture(&["猫.bin"], false);
        headers[30] ^= 1; // Only the local filename changes.
        assert!(verify(&headers, b"payload").is_err());
        assert!(verify(&fixture(&["猫.bin"], false), b"changed").is_err());
    }

    #[test]
    fn streaming_roundtrip_and_bounded_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("猫.bin");
        let content = vec![0x9f; 150_001];
        FsBackend::write(&source, &content).unwrap();
        let mut output = Vec::new();
        write_single(
            &source,
            &mut output,
            "猫.bin",
            content.len() as u64,
            &CancelFlag::new(),
        )
        .unwrap();
        verify(&output, &content).unwrap();
        struct CancellingWriter {
            cancel: CancelFlag,
            writes: usize,
        }
        impl Write for CancellingWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.writes += 1;
                if self.writes == 2 {
                    self.cancel.cancel();
                }
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let cancel = CancelFlag::new();
        let mut writer = CancellingWriter {
            cancel: cancel.clone(),
            writes: 0,
        };
        assert!(write_single(
            &source,
            &mut writer,
            "猫.bin",
            content.len() as u64,
            &cancel
        )
        .is_err());
        assert_eq!(std::fs::read(source).unwrap(), content);
    }
}
