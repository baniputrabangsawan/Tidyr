//! In-memory traversal helper for policy tests and explicitly small callers.
//!
//! Skips by default: symlinks (recorded, never followed), hidden/system
//! files, and anything under protected paths. Permission errors are
//! collected per file into `unreadable` instead of aborting the scan.
//!
//! Production shells use `catalog::PlanStore::scan`, whose lazy backend
//! iterator feeds a disk-backed directory queue and bounded metadata batches.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use crate::backend::{BackendEntry, EntryKind, FileBackend, FsBackend};
use serde::{Deserialize, Serialize};

/// Metadata for one regular file found during a scan.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    pub path: PathBuf,
    pub size: u64,
    pub mtime: i64,
    pub is_readonly: bool,
    /// Optional inode/file-id used for hardlink detection (Unix only).
    pub file_id: Option<String>,
}

impl FileEntry {
    /// Filesystem identity for entries produced by `scan_folder`.
    /// Content-backed callers must use `dedupe::SourceFile.source` instead:
    /// their metadata path is display-only and cannot identify a resource.
    pub fn source_id(&self) -> crate::source::SourceId {
        crate::source::SourceId::Path {
            path: self.path.clone(),
        }
    }
}

/// A symlink encountered during traversal (never followed).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymlinkEntry {
    pub path: PathBuf,
}

/// A file that could not be read (permission, vanished, ...).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnreadableEntry {
    pub path: PathBuf,
    pub reason: String,
}

/// Aggregate progress counters updated while scanning.
///
/// `on_tick` is optional; the Tauri shell installs one to stream live
/// `tidyr://scan-progress` updates, while the CLI and tests pay nothing.
#[derive(Default)]
pub struct ScanProgress {
    pub files_scanned: AtomicU64,
    pub bytes_scanned: AtomicU64,
    pub on_tick: Option<Box<dyn Fn(u64, u64) + Send + Sync>>,
}

impl std::fmt::Debug for ScanProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScanProgress")
            .field("files_scanned", &self.files_scanned)
            .field("bytes_scanned", &self.bytes_scanned)
            .field("has_listener", &self.on_tick.is_some())
            .finish()
    }
}

impl ScanProgress {
    /// Notify the listener with the current totals.
    fn emit(&self) {
        if let Some(cb) = &self.on_tick {
            cb(
                self.files_scanned.load(Ordering::Relaxed),
                self.bytes_scanned.load(Ordering::Relaxed),
            );
        }
    }
}

/// In-memory scan result; production catalogs persist these rows instead.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ScanResult {
    pub root: PathBuf,
    pub files: Vec<FileEntry>,
    pub symlinks: Vec<SymlinkEntry>,
    pub unreadable: Vec<UnreadableEntry>,
    /// Zero-byte files, reported separately as "file kosong".
    pub empty_files: Vec<PathBuf>,
    /// Every directory under `root` that was traversed (excluding `root`
    /// itself). Recorded so the plan can also clean folders that were already
    /// empty before the scan, not just ones Tidyr emptied by moving files out.
    pub dirs: Vec<PathBuf>,
}

/// Handle that lets the UI cancel a running scan.
#[derive(Debug, Clone, Default)]
pub struct CancelFlag {
    inner: Arc<AtomicBool>,
}

impl CancelFlag {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.inner.store(true, Ordering::Relaxed);
    }
    pub fn is_cancelled(&self) -> bool {
        self.inner.load(Ordering::Relaxed)
    }
}

/// True for hidden files/dirs: name starts with `.` (Unix) or the hidden/
/// system attribute is set (Windows).
pub fn is_hidden(path: &Path) -> bool {
    if path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with('.'))
    {
        return true;
    }
    #[cfg(windows)]
    {
        FsBackend
            .metadata(&crate::source::SourceId::from(path.to_path_buf()))
            .map(|entry| entry.hidden)
            .unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Scan `root` recursively. Never follows symlinks. Excludes any paths in
/// `excluded_folders`. Updates `progress` as it goes; stops early when `cancel`
/// is set (returns what was found so far).
pub fn scan_folder(
    root: &Path,
    excluded_folders: &[PathBuf],
    progress: &ScanProgress,
    cancel: &CancelFlag,
) -> ScanResult {
    let mut out = ScanResult {
        root: root.to_path_buf(),
        ..Default::default()
    };
    let canon_excluded: Vec<PathBuf> = excluded_folders
        .iter()
        .map(|p| crate::safety::canonicalize_best_effort(p))
        .collect();

    let root_source = crate::source::SourceId::from(root.to_path_buf());
    let mut next = Some(FsBackend.metadata(&root_source));
    let mut directories: Vec<(PathBuf, crate::backend::FsEntries<'_>)> = Vec::new();
    loop {
        if cancel.is_cancelled() {
            break;
        }
        let entry = if let Some(entry) = next.take() {
            entry
        } else {
            loop {
                let Some((_, entries)) = directories.last_mut() else {
                    return out;
                };
                if let Some(entry) = entries.next() {
                    break entry;
                }
                directories.pop();
            }
        };
        let BackendEntry {
            file, kind, hidden, ..
        } = match entry {
            Ok(entry) => entry,
            Err(error) => {
                out.unreadable.push(UnreadableEntry {
                    path: FsBackend::listing_error_path(&error)
                        .map(Path::to_path_buf)
                        .or_else(|| directories.last().map(|(path, _)| path.clone()))
                        .unwrap_or_else(|| root.to_path_buf()),
                    reason: trim_error(&error.to_string()),
                });
                continue;
            }
        };
        match kind {
            EntryKind::Symlink => out.symlinks.push(SymlinkEntry { path: file.path }),
            EntryKind::Directory => {
                if file.path != root {
                    if hidden {
                        continue;
                    }
                    let canon = crate::safety::canonicalize_best_effort(&file.path);
                    if canon_excluded
                        .iter()
                        .any(|excluded| canon.starts_with(excluded))
                    {
                        continue;
                    }
                    out.dirs.push(file.path.clone());
                }
                match FsBackend::list_directory(&file.path, cancel) {
                    Ok(entries) => directories.push((file.path, entries)),
                    Err(error) => out.unreadable.push(UnreadableEntry {
                        path: file.path,
                        reason: trim_error(&error.to_string()),
                    }),
                }
            }
            EntryKind::File => {
                if hidden {
                    continue;
                }
                if file.size == 0 {
                    out.empty_files.push(file.path);
                    continue;
                }
                let seen = progress.files_scanned.fetch_add(1, Ordering::Relaxed) + 1;
                progress
                    .bytes_scanned
                    .fetch_add(file.size, Ordering::Relaxed);
                if seen.is_multiple_of(200) {
                    progress.emit();
                }
                out.files.push(file);
            }
            EntryKind::Other => {}
        }
    }
    out
}

/// Keep log output privacy-safe: no full paths, short reason only.
fn trim_error(msg: &str) -> String {
    const MAX: usize = 120;
    let mut s: String = msg.chars().take(MAX).collect();
    if msg.len() > MAX {
        s.push('…');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn progress() -> ScanProgress {
        ScanProgress::default()
    }

    #[test]
    fn finds_files_and_skips_empty_and_hidden() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), b"hello").unwrap();
        fs::write(dir.path().join("empty.txt"), b"").unwrap();
        fs::write(dir.path().join(".hidden.txt"), b"secret").unwrap();
        let res = scan_folder(dir.path(), &[], &progress(), &CancelFlag::new());
        assert_eq!(res.files.len(), 1);
        assert_eq!(res.empty_files.len(), 1);
        assert!(res.unreadable.is_empty());
    }

    #[test]
    fn records_directories_it_traverses() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("a/b/c")).unwrap();
        fs::create_dir_all(dir.path().join("empty")).unwrap();
        fs::write(dir.path().join("a/b/c/f.txt"), b"x").unwrap();
        let res = scan_folder(dir.path(), &[], &progress(), &CancelFlag::new());
        // Root itself is never listed; every level below it is.
        assert!(!res.dirs.contains(&dir.path().to_path_buf()));
        assert!(res.dirs.contains(&dir.path().join("a")));
        assert!(res.dirs.contains(&dir.path().join("a/b/c")));
        assert!(res.dirs.contains(&dir.path().join("empty")));
    }

    #[test]
    fn progress_listener_receives_throttled_ticks() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..450 {
            fs::write(dir.path().join(format!("f{i}.txt")), b"payload").unwrap();
        }
        let ticks = Arc::new(std::sync::Mutex::new(Vec::<(u64, u64)>::new()));
        let sink = Arc::clone(&ticks);
        let p = ScanProgress {
            on_tick: Some(Box::new(move |files, bytes| {
                sink.lock().unwrap().push((files, bytes))
            })),
            ..Default::default()
        };
        let res = scan_folder(dir.path(), &[], &p, &CancelFlag::new());
        assert_eq!(res.files.len(), 450);
        let seen = ticks.lock().unwrap();
        // 450 files at one tick per 200: exactly two ticks.
        assert_eq!(seen.len(), 2);
        assert_eq!(seen.last().unwrap().0, 400);
        assert!(seen.last().unwrap().1 > 0);
    }

    #[cfg(unix)]
    #[test]
    fn records_symlinks_without_following() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("real.txt"), b"data").unwrap();
        std::os::unix::fs::symlink("real.txt", dir.path().join("link.txt")).unwrap();
        let res = scan_folder(dir.path(), &[], &progress(), &CancelFlag::new());
        assert_eq!(res.files.len(), 1);
        assert_eq!(res.symlinks.len(), 1);
    }

    #[test]
    fn unicode_and_long_names() {
        let dir = tempfile::tempdir().unwrap();
        let name = format!("foto-🎉-{}.txt", "a".repeat(120));
        fs::write(dir.path().join(&name), b"x").unwrap();
        let res = scan_folder(dir.path(), &[], &progress(), &CancelFlag::new());
        assert_eq!(res.files.len(), 1);
    }

    #[test]
    fn honors_excluded_folders() {
        let dir = tempfile::tempdir().unwrap();
        let sub1 = dir.path().join("keep");
        let sub2 = dir.path().join("excluded");
        fs::create_dir_all(&sub1).unwrap();
        fs::create_dir_all(&sub2).unwrap();
        fs::write(sub1.join("keep.txt"), b"keep").unwrap();
        fs::write(sub2.join("skip.txt"), b"skip").unwrap();

        let excluded = vec![sub2];
        let res = scan_folder(dir.path(), &excluded, &progress(), &CancelFlag::new());
        assert_eq!(res.files.len(), 1);
        assert_eq!(res.files[0].path, sub1.join("keep.txt"));
    }
}
