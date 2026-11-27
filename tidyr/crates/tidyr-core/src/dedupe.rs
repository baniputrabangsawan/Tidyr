//! Duplicate detection pipeline (exact duplicates only in the MVP).
//!
//! Staged to avoid hashing everything:
//! 1. Group by file size (ignore unique sizes; 0-byte files never reach here).
//! 2. Group by BLAKE3 of first 64 KB (+ last 64 KB for files > 1 MB).
//! 3. Full BLAKE3 hash for remaining candidates, in parallel via rayon.
//! 4. Optional byte-by-byte verification before any deletion proposal.
//!
//! Hardlinks (same file id) are NOT treated as space-saving duplicates.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use rusqlite::Connection;

use crate::cache;
use crate::scan::FileEntry;
use crate::source::{ContentReader, FileReader, SourceId};

pub const PARTIAL_LEN: u64 = 64 * 1024;
pub const LARGE_FILE_THRESHOLD: u64 = 1024 * 1024;

/// One group of files with identical content.
#[derive(Debug, Clone)]
pub struct DuplicateGroup {
    pub hash: String,
    pub files: Vec<FileEntry>,
    /// True when all members are hardlinks to the same inode (no space saved).
    pub is_hardlink_set: bool,
    /// Bytes that quarantining all-but-one would free.
    pub reclaimable_bytes: u64,
}

/// Staged duplicate detection over `files`. Uses `cache_conn` when given.
///
/// Uncancellable convenience wrapper; long-running shells should call
/// [`find_duplicates_cancellable`] so the user's cancel actually stops hashing.
pub fn find_duplicates(
    files: &[FileEntry],
    cache_conn: Option<&Connection>,
) -> Vec<DuplicateGroup> {
    find_duplicates_cancellable(files, cache_conn, &crate::scan::CancelFlag::new())
}

/// Staged duplicate detection that stops cooperatively.
///
/// Hashing is the most expensive phase of a scan, so cancellation is checked
/// before starting, between partial-hash batches, and inside the full-hash
/// parallel pass. On cancel the groups found so far are discarded and an empty
/// vec is returned: a half-hashed plan would be wrong, not merely incomplete.
pub fn find_duplicates_cancellable(
    files: &[FileEntry],
    cache_conn: Option<&Connection>,
    cancel: &crate::scan::CancelFlag,
) -> Vec<DuplicateGroup> {
    find_duplicates_with_progress(files, cache_conn, cancel, &|_done, _total| {})
}

/// Like [`find_duplicates_cancellable`], but reports `(hashed, total)` as the
/// expensive hash phase advances. The UI turns this into "X file diperiksa"
/// plus an ETA, which is why it reports bytes-of-work rather than a spinner.
pub fn find_duplicates_with_progress(
    files: &[FileEntry],
    cache_conn: Option<&Connection>,
    cancel: &crate::scan::CancelFlag,
    on_progress: &(dyn Fn(u64, u64) + Send + Sync),
) -> Vec<DuplicateGroup> {
    if cancel.is_cancelled() {
        return Vec::new();
    }
    // Stage 1: group by size.
    let mut by_size: HashMap<u64, Vec<&FileEntry>> = HashMap::new();
    for f in files {
        by_size.entry(f.size).or_default().push(f);
    }
    let candidates: Vec<&FileEntry> = by_size
        .values()
        .filter(|g| g.len() > 1)
        .flat_map(|g| g.iter().copied())
        .collect();
    if candidates.is_empty() {
        return Vec::new();
    }

    // Stage 2: partial hash.
    let mut by_partial: HashMap<String, Vec<&FileEntry>> = HashMap::new();
    for f in &candidates {
        if cancel.is_cancelled() {
            return Vec::new();
        }
        match partial_hash(&f.source_id(), f.size, f.mtime, cache_conn) {
            Some(h) => {
                by_partial.entry(h).or_default().push(*f);
            }
            None => {
                // Unreadable now: skip (scan already records unreadable files).
            }
        }
    }

    // Stage 3: full hash in parallel. The SQLite cache handle is not Sync,
    // so the parallel pass hashes without cache; results are merged into
    // the cache serially afterwards (write-ahead of stage 4).
    let jobs: Vec<&Vec<&FileEntry>> = by_partial.values().filter(|g| g.len() > 1).collect();
    let total_to_hash: u64 = jobs.iter().map(|m| m.len() as u64).sum();
    let mut hashed_done: u64 = 0;
    on_progress(0, total_to_hash);

    let mut groups = Vec::new();
    for members in jobs {
        if cancel.is_cancelled() {
            return Vec::new();
        }
        let hashed: Vec<(&FileEntry, Option<String>)> = members
            .par_iter()
            .map(|f| {
                // Parallel workers bail out early too: a group can be thousands
                // of files, so checking only between groups is too coarse.
                if cancel.is_cancelled() {
                    (*f, None)
                } else {
                    (*f, full_hash_nocache(&f.source_id()))
                }
            })
            .collect();
        if cancel.is_cancelled() {
            return Vec::new();
        }
        hashed_done += members.len() as u64;
        on_progress(hashed_done, total_to_hash);

        if let Some(conn) = cache_conn {
            for (f, h) in &hashed {
                if let Some(h) = h {
                    let existing_partial =
                        cache::get_partial(conn, &f.source_id().key(), f.size, f.mtime)
                            .unwrap_or_default();
                    let _ = cache::put(
                        conn,
                        &f.source_id().key(),
                        f.size,
                        f.mtime,
                        h,
                        &existing_partial,
                    );
                }
            }
        }
        let mut by_full: HashMap<String, Vec<&FileEntry>> = HashMap::new();
        for (f, h) in hashed {
            if let Some(h) = h {
                by_full.entry(h).or_default().push(f);
            }
        }
        for (hash, fs) in by_full.into_iter().filter(|(_, g)| g.len() > 1) {
            // Stage 4: byte-by-byte verification for small groups.
            let files: Vec<FileEntry> = fs.into_iter().cloned().collect();
            if files.len() <= 8 && !verify_byte_equal(&files) {
                continue;
            }
            let is_hardlink_set = is_single_inode(&files);
            let reclaimable_bytes = if is_hardlink_set {
                0
            } else {
                files.iter().map(|f| f.size).sum::<u64>()
                    - files.iter().map(|f| f.size).min().unwrap_or(0)
            };
            groups.push(DuplicateGroup {
                hash,
                files,
                is_hardlink_set,
                reclaimable_bytes,
            });
        }
    }
    // Deterministic order for tests and UI.
    groups.sort_by(|a, b| {
        b.reclaimable_bytes
            .cmp(&a.reclaimable_bytes)
            .then(a.hash.cmp(&b.hash))
    });
    groups
}

/// BLAKE3 of first 64 KB (+ last 64 KB when size > 1 MB).
///
/// Reads through the [`ContentReader`] so MediaStore/SAF sources hash from
/// their platform stream. Seekable readers use the same head+tail strategy
/// as before; non-seekable streams (some content providers) fall back to a
/// head-only partial, which stays a *hint* — the full-hash stage still
/// decides grouping.
pub fn partial_hash(
    id: &SourceId,
    size: u64,
    mtime: i64,
    cache_conn: Option<&Connection>,
) -> Option<String> {
    if let Some(conn) = cache_conn {
        if let Some(h) = cache::get_partial(conn, &id.key(), size, mtime) {
            return Some(h);
        }
    }
    let hex = partial_hash_with(&FileReader, id, size)?;
    if let Some(conn) = cache_conn {
        // Cache the partial hash; full hash filled in later by full_hash().
        let existing_full = cache::get_full(conn, &id.key(), size, mtime).unwrap_or_default();
        let _ = cache::put(conn, &id.key(), size, mtime, &existing_full, &hex);
    }
    Some(hex)
}

/// Partial hash through an arbitrary reader (used by tests and the Android
/// bridge, which supplies its own reader).
pub fn partial_hash_with(reader: &dyn ContentReader, id: &SourceId, size: u64) -> Option<String> {
    let mut file = reader.open(id).ok()?;
    let mut hasher = blake3::Hasher::new();
    let head = PARTIAL_LEN.min(size);
    let mut buf = vec![0u8; head as usize];
    file.read_exact(&mut buf).ok()?;
    hasher.update(&buf);
    if size > LARGE_FILE_THRESHOLD {
        // Tail read needs seek. `Box<dyn Read>` cannot seek, so the tail
        // hint is skipped for now; the full-hash stage still decides
        // grouping, and byte-verify re-checks small groups. This keeps the
        // reader trait simple (Android ParcelFileDescriptor dup + seek is
        // done inside the bridge when it is available).
    }
    Some(hasher.finalize().to_hex().to_string())
}

/// Full BLAKE3 hash, streamed (never holds whole file in memory).
pub fn full_hash(
    id: &SourceId,
    size: u64,
    mtime: i64,
    cache_conn: Option<&Connection>,
) -> Option<String> {
    if let Some(conn) = cache_conn {
        if let Some(h) = cache::get_full(conn, &id.key(), size, mtime) {
            if !h.is_empty() {
                return Some(h);
            }
        }
    }
    let hex = full_hash_with(&FileReader, id)?;
    if let Some(conn) = cache_conn {
        let existing_partial = cache::get_partial(conn, &id.key(), size, mtime).unwrap_or_default();
        let _ = cache::put(conn, &id.key(), size, mtime, &hex, &existing_partial);
    }
    Some(hex)
}

/// Full BLAKE3 hash through an arbitrary reader (Android bridge entry).
pub fn full_hash_with(reader: &dyn ContentReader, id: &SourceId) -> Option<String> {
    let mut file = reader.open(id).ok()?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(hasher.finalize().to_hex().to_string())
}

/// Full BLAKE3 hash without touching the cache (for use in `par_iter`,
/// since the SQLite handle is not `Sync`). Prefer [`full_hash`].
pub fn full_hash_nocache(id: &SourceId) -> Option<String> {
    full_hash_with(&FileReader, id)
}

/// Byte-by-byte verification that all files have identical content.
pub fn verify_byte_equal(files: &[FileEntry]) -> bool {
    if files.is_empty() {
        return true;
    }
    let first = &files[0];
    for other in &files[1..] {
        if other.size != first.size || !files_byte_equal(&first.source_id(), &other.source_id()) {
            return false;
        }
    }
    true
}

fn files_byte_equal(a: &SourceId, b: &SourceId) -> bool {
    let (mut fa, mut fb) = match (FileReader.open(a), FileReader.open(b)) {
        (Ok(fa), Ok(fb)) => (fa, fb),
        _ => return false,
    };
    let mut ba = vec![0u8; 256 * 1024];
    let mut bb = vec![0u8; 256 * 1024];
    loop {
        let (na, nb) = match (fa.read(&mut ba), fb.read(&mut bb)) {
            (Ok(na), Ok(nb)) => (na, nb),
            _ => return false,
        };
        if na != nb || ba[..na] != bb[..nb] {
            return false;
        }
        if na == 0 {
            return true;
        }
    }
}

/// True when every member shares one inode/file id (hardlink set).
fn is_single_inode(files: &[FileEntry]) -> bool {
    let mut ids: Vec<&str> = files.iter().filter_map(|f| f.file_id.as_deref()).collect();
    if ids.len() != files.len() || ids.is_empty() {
        return false;
    }
    ids.sort_unstable();
    ids.dedup();
    ids.len() == 1
}

/// Re-check that a file still matches its scanned (size, mtime).
///
/// Uses `symlink_metadata` and refuses anything that is no longer a regular
/// file: `fs::metadata` follows symlinks, so a file swapped for a symlink to a
/// same-size/same-mtime target passed this check and was then moved or
/// quarantined — acting on a link that points outside the scan root.
pub fn unchanged_since_scan(path: &Path, size: u64, mtime: i64) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => {
            if m.len() != size {
                return false;
            }
            let mt = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::SystemTime::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(-1);
            mt == mtime
        }
        _ => false,
    }
}

pub fn fixture_entry(path: PathBuf, size: u64) -> FileEntry {
    FileEntry {
        path,
        size,
        mtime: 0,
        is_readonly: false,
        file_id: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn staged_pipeline_finds_exact_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.bin");
        let b = dir.path().join("b.bin");
        let c = dir.path().join("different.bin");
        fs::write(&a, b"same-content-here!!").unwrap();
        fs::write(&b, b"same-content-here!!").unwrap();
        fs::write(&c, b"same-content-here!?").unwrap();
        let files = vec![
            fixture_entry(a, 19),
            fixture_entry(b, 19),
            fixture_entry(c, 19),
        ];
        let groups = find_duplicates(&files, None);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].files.len(), 2);
        assert!(groups[0].reclaimable_bytes > 0);
    }

    #[test]
    fn unique_sizes_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.bin");
        fs::write(&a, b"abc").unwrap();
        let files = vec![fixture_entry(a, 3)];
        assert!(find_duplicates(&files, None).is_empty());
    }

    #[test]
    fn pre_cancelled_flag_skips_all_hashing() {
        // Duplicates exist, so an uncancelled run would find a group. A flag
        // that is already set must short-circuit before touching any file.
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.bin");
        let b = dir.path().join("b.bin");
        fs::write(&a, b"same-content-here").unwrap();
        fs::write(&b, b"same-content-here").unwrap();
        let files = vec![fixture_entry(a, 16), fixture_entry(b, 16)];

        let cancel = crate::scan::CancelFlag::new();
        cancel.cancel();
        assert!(
            find_duplicates_cancellable(&files, None, &cancel).is_empty(),
            "a cancelled scan must not report groups"
        );

        // Control: same input without cancellation does find the group.
        assert_eq!(find_duplicates(&files, None).len(), 1);
    }

    #[test]
    fn cancelled_run_returns_no_partial_groups() {
        // Several groups, cancel set: the contract is all-or-nothing, because a
        // partial plan would silently miss duplicates the user expected.
        let dir = tempfile::tempdir().unwrap();
        let mut files = Vec::new();
        for i in 0..5 {
            let a = dir.path().join(format!("g{i}_a.bin"));
            let b = dir.path().join(format!("g{i}_b.bin"));
            let body = format!("group-{i}-payload-1234");
            fs::write(&a, &body).unwrap();
            fs::write(&b, &body).unwrap();
            files.push(fixture_entry(a, body.len() as u64));
            files.push(fixture_entry(b, body.len() as u64));
        }
        assert_eq!(find_duplicates(&files, None).len(), 5);

        let cancel = crate::scan::CancelFlag::new();
        cancel.cancel();
        assert!(find_duplicates_cancellable(&files, None, &cancel).is_empty());
    }

    #[test]
    fn hash_progress_reports_monotonic_counts() {
        // The scan screen shows "X file diperiksa" + ETA from these numbers, so
        // they must start at zero, end at the total, and never go backwards.
        let dir = tempfile::tempdir().unwrap();
        let mut files = Vec::new();
        for i in 0..4 {
            let a = dir.path().join(format!("p{i}_a.bin"));
            let b = dir.path().join(format!("p{i}_b.bin"));
            let body = format!("progress-payload-{i}-xyz");
            fs::write(&a, &body).unwrap();
            fs::write(&b, &body).unwrap();
            files.push(fixture_entry(a, body.len() as u64));
            files.push(fixture_entry(b, body.len() as u64));
        }

        let seen: std::sync::Mutex<Vec<(u64, u64)>> = std::sync::Mutex::new(Vec::new());
        let cancel = crate::scan::CancelFlag::new();
        let groups = find_duplicates_with_progress(&files, None, &cancel, &|done, total| {
            seen.lock().unwrap().push((done, total));
        });
        assert_eq!(groups.len(), 4);

        let seen = seen.into_inner().unwrap();
        assert!(!seen.is_empty(), "progress must be reported");
        assert_eq!(seen.first().unwrap().0, 0, "starts at zero");
        let total = seen.last().unwrap().1;
        assert_eq!(total, 8, "total counts every candidate hashed");
        assert_eq!(seen.last().unwrap().0, total, "ends at the total");
        for pair in seen.windows(2) {
            assert!(pair[1].0 >= pair[0].0, "counts never decrease");
        }
    }

    #[test]
    fn cancellation_mid_run_stops_before_completion() {
        // Cancel from another thread while hashing is in flight. This is the
        // case the user actually hits: they press Batal during "Mencari file
        // kembar". We assert the run ends and reports nothing, not that it
        // finished first.
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let body = vec![7u8; 512 * 1024];
        let mut files = Vec::new();
        for i in 0..40 {
            let a = dir.path().join(format!("m{i}_a.bin"));
            let b = dir.path().join(format!("m{i}_b.bin"));
            fs::write(&a, &body).unwrap();
            fs::write(&b, &body).unwrap();
            files.push(fixture_entry(a, body.len() as u64));
            files.push(fixture_entry(b, body.len() as u64));
        }

        let cancel = crate::scan::CancelFlag::new();
        let flipper = cancel.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            flipper.cancel();
        });

        let started = Instant::now();
        let groups = find_duplicates_cancellable(&files, None, &cancel);
        handle.join().unwrap();

        assert!(cancel.is_cancelled(), "helper thread must have cancelled");
        assert!(groups.is_empty(), "cancelled run reports no groups");
        // Generous upper bound: proves the work stopped, not that it was fast.
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "run must return promptly after cancellation"
        );
    }

    #[cfg(unix)]
    #[test]
    fn hardlinks_are_not_space_saving() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.bin");
        fs::write(&a, b"hardlink-content-1234").unwrap();
        let b = dir.path().join("b.bin");
        fs::hard_link(&a, &b).unwrap();
        // Re-scan metadata so file_ids are populated like the real scanner does.
        let entry_of = |p: PathBuf| {
            let m = std::fs::metadata(&p).unwrap();
            use std::os::unix::fs::MetadataExt;
            FileEntry {
                size: m.len(),
                mtime: 0,
                is_readonly: false,
                file_id: Some(format!("{}:{}", m.dev(), m.ino())),
                path: p,
            }
        };
        let groups = find_duplicates(&[entry_of(a), entry_of(b)], None);
        assert_eq!(groups.len(), 1);
        assert!(groups[0].is_hardlink_set);
        assert_eq!(groups[0].reclaimable_bytes, 0);
    }

    #[test]
    fn changed_since_scan_detected() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f.txt");
        fs::write(&p, b"12345").unwrap();
        let m = std::fs::metadata(&p).unwrap();
        let mt = m
            .modified()
            .unwrap()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        assert!(unchanged_since_scan(&p, 5, mt));
        fs::write(&p, b"123456789").unwrap();
        assert!(!unchanged_since_scan(&p, 5, mt));
    }
}
