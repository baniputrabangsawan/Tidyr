//! Duplicate detection pipeline (exact duplicates only in the MVP).
//!
//! Staged to avoid hashing everything:
//! 1. Group by file size (ignore unique sizes; 0-byte files never reach here).
//! 2. Group by BLAKE3 of size plus the first and last 16 KiB.
//! 3. Full BLAKE3 hash for remaining candidates, in parallel via rayon.
//! 4. Optional byte-by-byte verification before any deletion proposal.
//!
//! Hardlinks (same file id) are NOT treated as space-saving duplicates.

use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use rusqlite::Connection;

use crate::backend::FsBackend;
use crate::cache;
use crate::scan::{CancelFlag, FileEntry};
use crate::source::{ContentReader, SourceId};

pub const PARTIAL_LEN: u64 = 16 * 1024;
const BUFFER_LEN: usize = 64 * 1024;
pub(crate) const PARTIAL_FORMAT: &str = "head-tail-16k-size-v2:";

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

/// Content identity plus scanned metadata. `metadata.path` is display-only:
/// it need not be unique and is never opened by the source-aware pipeline.
#[derive(Debug, Clone)]
pub struct SourceFile {
    pub source: SourceId,
    pub metadata: FileEntry,
}

/// Indices address the original `SourceFile` slice, not display paths.
#[derive(Debug, Clone)]
pub struct SourceDuplicateGroup {
    pub hash: String,
    pub indices: Vec<usize>,
    pub is_hardlink_set: bool,
    pub reclaimable_bytes: u64,
}

struct Resource<'a> {
    source: &'a SourceId,
    metadata: &'a FileEntry,
}

/// Desktop convenience wrapper. Unreadable files are excluded as before.
pub fn find_duplicates(
    files: &[FileEntry],
    cache_conn: Option<&Connection>,
) -> Vec<DuplicateGroup> {
    find_duplicates_cancellable(files, cache_conn, &CancelFlag::new())
}

/// Desktop detection; cancellation discards every partial result.
pub fn find_duplicates_cancellable(
    files: &[FileEntry],
    cache_conn: Option<&Connection>,
    cancel: &CancelFlag,
) -> Vec<DuplicateGroup> {
    find_duplicates_with_progress(files, cache_conn, cancel, &|_, _| {})
}

/// Desktop detection with `(hashed, total)` file counters.
pub fn find_duplicates_with_progress(
    files: &[FileEntry],
    cache_conn: Option<&Connection>,
    cancel: &CancelFlag,
    on_progress: &(dyn Fn(u64, u64) + Send + Sync),
) -> Vec<DuplicateGroup> {
    if cancel.is_cancelled() {
        return Vec::new();
    }
    let sources: Vec<_> = files.iter().map(FileEntry::source_id).collect();
    let resources: Vec<_> = sources
        .iter()
        .zip(files)
        .map(|(source, metadata)| Resource { source, metadata })
        .collect();
    find_resource_duplicates(
        &resources,
        &FsBackend,
        cache_conn,
        cancel,
        on_progress,
        false,
    )
    .unwrap_or_default()
    .into_iter()
    .map(|group| DuplicateGroup {
        hash: group.hash,
        files: group
            .indices
            .into_iter()
            .map(|i| files[i].clone())
            .collect(),
        is_hardlink_set: group.is_hardlink_set,
        reclaimable_bytes: group.reclaimable_bytes,
    })
    .collect()
}

/// Detect duplicates over explicit content identities, never display paths.
///
/// Every read uses `reader` and the corresponding `SourceFile.source`; missing
/// or unsupported identities are errors, never filesystem fallbacks. Read
/// errors fail the entire operation so callers cannot mistake incomplete
/// coverage for a complete scan. Cancellation returns `ErrorKind::Interrupted`.
/// Only successful groups carry indices into `files`, allowing identical names
/// on different volumes without collisions. Callers must remove known aliases
/// of the same resource before proposing mutations.
///
/// Cache keys include source identity, size and mtime. Pass `None` unless the
/// caller invalidates cached content when its provider/grant snapshot changes.
pub fn find_source_duplicates(
    files: &[SourceFile],
    reader: &dyn ContentReader,
    cache_conn: Option<&Connection>,
    cancel: &CancelFlag,
    on_progress: &(dyn Fn(u64, u64) + Send + Sync),
) -> io::Result<Vec<SourceDuplicateGroup>> {
    let resources: Vec<_> = files
        .iter()
        .map(|file| Resource {
            source: &file.source,
            metadata: &file.metadata,
        })
        .collect();
    find_resource_duplicates(&resources, reader, cache_conn, cancel, on_progress, true)
}

fn find_resource_duplicates(
    resources: &[Resource<'_>],
    reader: &dyn ContentReader,
    cache_conn: Option<&Connection>,
    cancel: &CancelFlag,
    on_progress: &(dyn Fn(u64, u64) + Send + Sync),
    strict: bool,
) -> io::Result<Vec<SourceDuplicateGroup>> {
    check_cancel(cancel)?;
    let mut by_size: HashMap<u64, Vec<usize>> = HashMap::new();
    for (index, resource) in resources.iter().enumerate() {
        if resource.metadata.size > 0 {
            by_size
                .entry(resource.metadata.size)
                .or_default()
                .push(index);
        }
    }
    struct Candidate {
        index: usize,
        key: Option<String>,
        cached_full: Option<String>,
    }
    let mut by_partial: HashMap<(u64, String), Vec<Candidate>> = HashMap::new();
    for indices in by_size.values().filter(|indices| indices.len() > 1) {
        for &index in indices {
            check_cancel(cancel)?;
            let resource = &resources[index];
            let metadata = resource.metadata;
            let key = cache_conn.map(|_| resource.source.key());
            let cached = cache_conn.zip(key.as_deref());
            let hash = match cached_partial(
                reader,
                resource.source,
                metadata.size,
                metadata.mtime,
                cached,
                cancel,
            ) {
                Ok(hash) => hash,
                Err(error) if strict || cancel.is_cancelled() => return Err(error),
                Err(_) => continue,
            };
            let cached_full = cached.and_then(|(conn, key)| {
                cache::get_full(conn, key, metadata.size, metadata.mtime)
                    .filter(|hash| !hash.is_empty())
            });
            by_partial
                .entry((metadata.size, hash))
                .or_default()
                .push(Candidate {
                    index,
                    key,
                    cached_full,
                });
        }
    }
    let total: u64 = by_partial
        .values()
        .filter(|members| members.len() > 1)
        .map(|members| members.len() as u64)
        .sum();
    let mut done = 0;
    on_progress(0, total);
    check_cancel(cancel)?;
    let mut groups = Vec::new();
    for ((_, partial_hash), members) in by_partial
        .into_iter()
        .filter(|(_, members)| members.len() > 1)
    {
        let member_count = members.len() as u64;
        let partial = cache_conn.map(|_| format!("{PARTIAL_FORMAT}{partial_hash}"));
        let hashed: Vec<_> = members
            .into_par_iter()
            .map(|candidate| {
                let result = (|| {
                    check_cancel(cancel)?;
                    if let Some(hash) = candidate.cached_full {
                        return Ok(hash);
                    }
                    let resource = &resources[candidate.index];
                    let (hash, length) = hash_stream(reader, resource.source, cancel)?;
                    if length != resource.metadata.size {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "content length changed",
                        ));
                    }
                    Ok(hash)
                })();
                (candidate.index, candidate.key, result)
            })
            .collect();
        check_cancel(cancel)?;
        done += member_count;
        on_progress(done, total);
        check_cancel(cancel)?;
        let mut by_full: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, key, result) in hashed {
            let hash = match result {
                Ok(hash) => hash,
                Err(error) if strict || cancel.is_cancelled() => return Err(error),
                Err(_) => continue,
            };
            if let (Some(conn), Some(key), Some(partial)) = (cache_conn, key, partial.as_deref()) {
                let metadata = resources[index].metadata;
                let _ = cache::put(conn, &key, metadata.size, metadata.mtime, &hash, partial);
            }
            by_full.entry(hash).or_default().push(index);
        }
        for (hash, indices) in by_full.into_iter().filter(|(_, indices)| indices.len() > 1) {
            if indices.len() <= 8 {
                let first = &resources[indices[0]];
                let mut equal = true;
                for &index in &indices[1..] {
                    match byte_equal_with(reader, first.source, resources[index].source, cancel) {
                        Ok(true) => {}
                        Ok(false) if strict => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "content changed during verification",
                            ))
                        }
                        Ok(false) => {
                            equal = false;
                            break;
                        }
                        Err(error) if strict || cancel.is_cancelled() => return Err(error),
                        Err(_) => {
                            equal = false;
                            break;
                        }
                    }
                }
                if !equal {
                    continue;
                }
            }
            let first = resources[indices[0]].metadata;
            let is_hardlink_set = first.file_id.as_ref().is_some_and(|id| {
                indices
                    .iter()
                    .all(|&index| resources[index].metadata.file_id.as_ref() == Some(id))
            });
            let reclaimable_bytes = if is_hardlink_set {
                0
            } else {
                first.size.saturating_mul((indices.len() - 1) as u64)
            };
            groups.push(SourceDuplicateGroup {
                hash,
                indices,
                is_hardlink_set,
                reclaimable_bytes,
            });
        }
    }
    check_cancel(cancel)?;
    groups.sort_by(|a, b| {
        b.reclaimable_bytes
            .cmp(&a.reclaimable_bytes)
            .then(a.hash.cmp(&b.hash))
    });
    Ok(groups)
}

fn check_cancel(cancel: &CancelFlag) -> io::Result<()> {
    if cancel.is_cancelled() {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "content operation cancelled",
        ))
    } else {
        Ok(())
    }
}

fn read_chunk(
    stream: &mut (impl Read + ?Sized),
    buf: &mut [u8],
    cancel: &CancelFlag,
) -> io::Result<usize> {
    loop {
        check_cancel(cancel)?;
        let result = stream.read(buf);
        check_cancel(cancel)?;
        match result {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

fn fill_chunk(
    stream: &mut (impl Read + ?Sized),
    buf: &mut [u8],
    cancel: &CancelFlag,
) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let count = read_chunk(stream, &mut buf[filled..], cancel)?;
        if count == 0 {
            break;
        }
        filled += count;
    }
    Ok(filled)
}

fn read_exact_chunk(
    stream: &mut (impl Read + ?Sized),
    buf: &mut [u8],
    cancel: &CancelFlag,
) -> io::Result<()> {
    if fill_chunk(stream, buf, cancel)? != buf.len() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "content length changed",
        ));
    }
    Ok(())
}

/// Desktop BLAKE3 of size plus the first and last 16 KiB.
pub fn partial_hash(
    path: &Path,
    size: u64,
    mtime: i64,
    cache_conn: Option<&Connection>,
) -> Option<String> {
    let id = SourceId::Path {
        path: path.to_path_buf(),
    };
    let key = id.key();
    cached_partial(
        &FsBackend,
        &id,
        size,
        mtime,
        cache_conn.map(|conn| (conn, key.as_str())),
        &CancelFlag::new(),
    )
    .ok()
}

fn cached_partial(
    reader: &dyn ContentReader,
    id: &SourceId,
    size: u64,
    mtime: i64,
    cached: Option<(&Connection, &str)>,
    cancel: &CancelFlag,
) -> io::Result<String> {
    check_cancel(cancel)?;
    if let Some(hash) = cached.and_then(|(conn, key)| cache::get_partial(conn, key, size, mtime)) {
        if let Some(hash) = hash.strip_prefix(PARTIAL_FORMAT) {
            return Ok(hash.to_owned());
        }
    }
    let hash = partial_hash_cancellable(reader, id, size, cancel)?;
    if let Some((conn, key)) = cached {
        let full = cache::get_full(conn, key, size, mtime).unwrap_or_default();
        let partial = format!("{PARTIAL_FORMAT}{hash}");
        let _ = cache::put(conn, key, size, mtime, &full, &partial);
    }
    Ok(hash)
}

/// Canonical head+tail partial over any provider. Sequential streams consume
/// the intervening bytes without hashing them, so they cannot split an exact
/// duplicate from a seekable resource with the same bytes.
pub fn partial_hash_with(reader: &dyn ContentReader, id: &SourceId, size: u64) -> Option<String> {
    partial_hash_cancellable(reader, id, size, &CancelFlag::new()).ok()
}

pub(crate) fn partial_hash_cancellable(
    reader: &dyn ContentReader,
    id: &SourceId,
    size: u64,
    cancel: &CancelFlag,
) -> io::Result<String> {
    check_cancel(cancel)?;
    let seekable = reader.open_seekable(id)?;
    let mut sequential;
    let mut positioned;
    let stream: &mut dyn Read;
    let mut buf = [0; BUFFER_LEN];
    let mut hasher = blake3::Hasher::new();
    let head = PARTIAL_LEN.min(size) as usize;
    hasher.update(&size.to_le_bytes());
    if let Some(mut file) = seekable {
        read_exact_chunk(&mut *file, &mut buf[..head], cancel)?;
        hasher.update(&buf[..head]);
        if size > PARTIAL_LEN {
            let tail = PARTIAL_LEN as usize;
            check_cancel(cancel)?;
            Seek::seek(&mut file, SeekFrom::Start(size - tail as u64))?;
            read_exact_chunk(&mut *file, &mut buf[..tail], cancel)?;
            hasher.update(&buf[..tail]);
        }
        positioned = file;
        stream = &mut positioned;
    } else {
        sequential = reader.open_read(id)?;
        read_exact_chunk(&mut *sequential, &mut buf[..head], cancel)?;
        hasher.update(&buf[..head]);
        if size > PARTIAL_LEN {
            let tail = PARTIAL_LEN as usize;
            let overlap = (PARTIAL_LEN * 2).saturating_sub(size) as usize;
            if overlap > 0 {
                hasher.update(&buf[head - overlap..head]);
            }
            let mut remaining = size.saturating_sub(PARTIAL_LEN * 2);
            while remaining > 0 {
                let length = remaining.min(BUFFER_LEN as u64) as usize;
                read_exact_chunk(&mut *sequential, &mut buf[..length], cancel)?;
                remaining -= length as u64;
            }
            read_exact_chunk(&mut *sequential, &mut buf[..tail - overlap], cancel)?;
            hasher.update(&buf[..tail - overlap]);
        }
        stream = &mut sequential;
    }
    // Small resources are fully read at the partial stage. Verify their end
    // instead of caching a digest of a truncated metadata snapshot.
    if size <= PARTIAL_LEN && read_chunk(stream, &mut buf[..1], cancel)? != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "content length changed",
        ));
    }
    check_cancel(cancel)?;
    Ok(hasher.finalize().to_hex().to_string())
}

/// Desktop full hash, with metadata-keyed cache lookup.
pub fn full_hash(
    path: &Path,
    size: u64,
    mtime: i64,
    cache_conn: Option<&Connection>,
) -> Option<String> {
    let id = SourceId::Path {
        path: path.to_path_buf(),
    };
    let key = id.key();
    if let Some(hash) = cache_conn.and_then(|conn| cache::get_full(conn, &key, size, mtime)) {
        if !hash.is_empty() {
            return Some(hash);
        }
    }
    let hash = full_hash_with(&FsBackend, &id)?;
    if let Some(conn) = cache_conn {
        let partial = cache::get_partial(conn, &key, size, mtime).unwrap_or_default();
        let _ = cache::put(conn, &key, size, mtime, &hash, &partial);
    }
    Some(hash)
}

/// Full BLAKE3 through the source's actual reader.
pub fn full_hash_with(reader: &dyn ContentReader, id: &SourceId) -> Option<String> {
    full_hash_with_cancellable(reader, id, &CancelFlag::new()).ok()
}

/// Full streaming BLAKE3 with cancellation checked before and after each
/// bounded read, including a single large resource. Access failures propagate.
pub fn full_hash_with_cancellable(
    reader: &dyn ContentReader,
    id: &SourceId,
    cancel: &CancelFlag,
) -> io::Result<String> {
    hash_stream(reader, id, cancel).map(|(hash, _)| hash)
}

pub(crate) fn hash_stream(
    reader: &dyn ContentReader,
    id: &SourceId,
    cancel: &CancelFlag,
) -> io::Result<(String, u64)> {
    check_cancel(cancel)?;
    let mut stream = reader.open_read(id)?;
    hash_reader(&mut *stream, cancel)
}

/// Hash a borrowed stream too, including a bounded ZIP entry, without a
/// second content-hashing implementation.
pub(crate) fn hash_reader(stream: &mut dyn Read, cancel: &CancelFlag) -> io::Result<(String, u64)> {
    check_cancel(cancel)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0; BUFFER_LEN];
    let mut length = 0;
    loop {
        let count = read_chunk(stream, &mut buf, cancel)?;
        if count == 0 {
            break;
        }
        hasher.update(&buf[..count]);
        length += count as u64;
    }
    Ok((hasher.finalize().to_hex().to_string(), length))
}

/// Desktop full hash without the SQLite cache.
pub fn full_hash_nocache(path: &Path) -> Option<String> {
    full_hash_with(
        &FsBackend,
        &SourceId::Path {
            path: path.to_path_buf(),
        },
    )
}

/// Desktop byte verification, preserving the existing convenience API.
pub fn verify_byte_equal(files: &[FileEntry]) -> bool {
    let Some(first) = files.first() else {
        return true;
    };
    let id = first.source_id();
    let cancel = CancelFlag::new();
    files[1..].iter().all(|other| {
        other.size == first.size
            && byte_equal_with(&FsBackend, &id, &other.source_id(), &cancel).unwrap_or(false)
    })
}

/// Compare streams independently of read chunk boundaries. Unlike comparing
/// two `read` return lengths, filling bounded chunks accepts legal short reads.
pub fn byte_equal_with(
    reader: &dyn ContentReader,
    a: &SourceId,
    b: &SourceId,
    cancel: &CancelFlag,
) -> io::Result<bool> {
    check_cancel(cancel)?;
    let mut a = reader.open_read(a)?;
    let mut b = reader.open_read(b)?;
    let mut left = [0; BUFFER_LEN];
    let mut right = [0; BUFFER_LEN];
    loop {
        let na = fill_chunk(&mut *a, &mut left, cancel)?;
        let nb = fill_chunk(&mut *b, &mut right, cancel)?;
        if na != nb || left[..na] != right[..nb] {
            return Ok(false);
        }
        if na == 0 {
            return Ok(true);
        }
    }
}

#[cfg(test)]
mod content_tests {
    use super::*;
    use crate::source::ReadSeek;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct ShortStream {
        bytes: Arc<[u8]>,
        position: usize,
        chunk: usize,
        reads: Arc<AtomicUsize>,
        cancel: Option<CancelFlag>,
    }

    impl Read for ShortStream {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            let count = buffer
                .len()
                .min(self.chunk)
                .min(self.bytes.len() - self.position);
            buffer[..count].copy_from_slice(&self.bytes[self.position..self.position + count]);
            self.position += count;
            if let Some(cancel) = &self.cancel {
                cancel.cancel();
            }
            Ok(count)
        }
    }

    struct TestReader {
        bytes: Arc<[u8]>,
        reads: Arc<AtomicUsize>,
        cancel: Option<CancelFlag>,
    }

    impl TestReader {
        fn new(size: usize) -> Self {
            Self {
                bytes: (0..size)
                    .map(|index| (index % 251) as u8)
                    .collect::<Vec<_>>()
                    .into(),
                reads: Arc::new(AtomicUsize::new(0)),
                cancel: None,
            }
        }
    }

    impl ContentReader for TestReader {
        fn open_read(&self, id: &SourceId) -> io::Result<Box<dyn Read + Send>> {
            let chunk = match id {
                SourceId::MediaStore { media_id: 1, .. } => 701,
                SourceId::MediaStore { media_id: 2, .. } => 8191,
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "unavailable source",
                    ))
                }
            };
            Ok(Box::new(ShortStream {
                bytes: Arc::clone(&self.bytes),
                position: 0,
                chunk,
                reads: Arc::clone(&self.reads),
                cancel: self.cancel.clone(),
            }))
        }

        fn open_seekable(&self, id: &SourceId) -> io::Result<Option<Box<dyn ReadSeek + Send>>> {
            if matches!(id, SourceId::MediaStore { media_id: 2, .. }) {
                Ok(Some(Box::new(io::Cursor::new(Arc::clone(&self.bytes)))))
            } else {
                Ok(None)
            }
        }
    }

    fn source(media_id: i64) -> SourceId {
        SourceId::MediaStore {
            uri: format!("content://media/volume-{media_id}/images/42"),
            media_id,
        }
    }

    fn entries(size: u64) -> Vec<SourceFile> {
        (1..=2)
            .map(|index| SourceFile {
                source: source(index),
                // Same display path on different volumes must remain distinct.
                metadata: fixture_entry(PathBuf::from("DCIM/same.jpg"), size),
            })
            .collect()
    }

    #[test]
    fn equal_bytes_accept_different_short_read_boundaries() {
        let reader = TestReader::new(3 * BUFFER_LEN + 17);
        assert!(byte_equal_with(&reader, &source(1), &source(2), &CancelFlag::new()).unwrap());
        assert_eq!(
            full_hash_with(&reader, &source(1)),
            Some(blake3::hash(&reader.bytes).to_hex().to_string()),
        );
    }

    #[test]
    fn sequential_and_seekable_resources_share_canonical_partials_and_groups() {
        let reader = TestReader::new(PARTIAL_LEN as usize * 4 + 317);
        let size = reader.bytes.len() as u64;
        let mut expected = blake3::Hasher::new();
        expected.update(&size.to_le_bytes());
        expected.update(&reader.bytes[..PARTIAL_LEN as usize]);
        expected.update(&reader.bytes[reader.bytes.len() - PARTIAL_LEN as usize..]);
        let expected = expected.finalize().to_hex().to_string();
        assert_eq!(
            partial_hash_with(&reader, &source(1), size).as_deref(),
            Some(expected.as_str())
        );
        assert_eq!(
            partial_hash_with(&reader, &source(2), size).as_deref(),
            Some(expected.as_str())
        );
        let groups = find_source_duplicates(
            &entries(size),
            &reader,
            None,
            &CancelFlag::new(),
            &|_, _| {},
        )
        .unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].indices, vec![0, 1]);
        assert_eq!(groups[0].reclaimable_bytes, size);
    }

    #[test]
    fn single_large_hash_cancels_inside_read() {
        let cancel = CancelFlag::new();
        let mut reader = TestReader::new(2 * 1024 * 1024);
        reader.cancel = Some(cancel.clone());
        let error = full_hash_with_cancellable(&reader, &source(1), &cancel).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(reader.reads.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn byte_comparison_cancels_inside_short_read() {
        let cancel = CancelFlag::new();
        let mut reader = TestReader::new(2 * BUFFER_LEN);
        reader.cancel = Some(cancel.clone());
        let error = byte_equal_with(&reader, &source(1), &source(2), &cancel).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(reader.reads.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn overlapping_tail_is_identical_for_sequential_and_seekable_readers() {
        for length in [
            PARTIAL_LEN as usize + 1,
            PARTIAL_LEN as usize * 2 - 1,
            PARTIAL_LEN as usize * 2,
        ] {
            let reader = TestReader::new(length);
            let mut expected = blake3::Hasher::new();
            expected.update(&(length as u64).to_le_bytes());
            expected.update(&reader.bytes[..PARTIAL_LEN as usize]);
            expected.update(&reader.bytes[length - PARTIAL_LEN as usize..]);
            let expected = expected.finalize().to_hex().to_string();
            assert_eq!(
                partial_hash_with(&reader, &source(1), length as u64).as_deref(),
                Some(expected.as_str())
            );
            assert_eq!(
                partial_hash_with(&reader, &source(2), length as u64).as_deref(),
                Some(expected.as_str())
            );
        }
    }

    #[test]
    fn sequential_partial_cancels_inside_read() {
        let cancel = CancelFlag::new();
        let mut reader = TestReader::new(2 * 1024 * 1024);
        reader.cancel = Some(cancel.clone());
        let error = find_source_duplicates(
            &entries(reader.bytes.len() as u64),
            &reader,
            None,
            &cancel,
            &|_, _| {},
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(reader.reads.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn source_errors_fail_the_scan_instead_of_opening_display_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("display.bin");
        std::fs::write(&path, b"same").unwrap();
        let mut files = entries(4);
        for file in &mut files {
            file.metadata.path = path.clone();
        }
        let error =
            find_source_duplicates(&files, &FsBackend, None, &CancelFlag::new(), &|_, _| {})
                .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn full_hash_read_failure_is_not_silently_excluded() {
        struct FailingReader(AtomicUsize);
        impl ContentReader for FailingReader {
            fn open_read(&self, _: &SourceId) -> io::Result<Box<dyn Read + Send>> {
                // Partial reads succeed, but the grant is revoked before
                // the full-hash phase opens either resource.
                if self.0.fetch_add(1, Ordering::Relaxed) < 2 {
                    Ok(Box::new(io::Cursor::new(vec![7; 100])))
                } else {
                    Err(io::Error::new(io::ErrorKind::PermissionDenied, "revoked"))
                }
            }
        }
        let reader = FailingReader(AtomicUsize::new(0));
        let error =
            find_source_duplicates(&entries(100), &reader, None, &CancelFlag::new(), &|_, _| {})
                .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn desktop_partial_hashes_size_and_first_last_16k_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.bin");
        let mut bytes = vec![5; PARTIAL_LEN as usize * 4 + 1];
        bytes[0] = 9;
        let last = bytes.len() - 1;
        bytes[last] = 13;
        std::fs::write(&path, &bytes).unwrap();
        let mut expected = blake3::Hasher::new();
        expected.update(&(bytes.len() as u64).to_le_bytes());
        expected.update(&bytes[..PARTIAL_LEN as usize]);
        expected.update(&bytes[bytes.len() - PARTIAL_LEN as usize..]);
        let original = partial_hash(&path, bytes.len() as u64, 0, None).unwrap();
        assert_eq!(original, expected.finalize().to_hex().to_string());
        bytes[PARTIAL_LEN as usize + 1] ^= 1;
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(
            partial_hash(&path, bytes.len() as u64, 0, None).unwrap(),
            original
        );
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        std::fs::write(&path, &bytes).unwrap();
        assert_ne!(
            partial_hash(&path, bytes.len() as u64, 0, None).unwrap(),
            original
        );
    }

    #[test]
    fn old_head_only_cache_cannot_split_identical_resources() {
        let dir = tempfile::tempdir().unwrap();
        let conn = cache::open(&dir.path().join("cache.db")).unwrap();
        let reader = TestReader::new(PARTIAL_LEN as usize * 4 + 1);
        let files = entries(reader.bytes.len() as u64);
        let old_partial = blake3::hash(&reader.bytes[..PARTIAL_LEN as usize])
            .to_hex()
            .to_string();
        cache::put(
            &conn,
            &source(1).key(),
            files[0].metadata.size,
            0,
            "",
            &old_partial,
        )
        .unwrap();
        let groups =
            find_source_duplicates(&files, &reader, Some(&conn), &CancelFlag::new(), &|_, _| {})
                .unwrap();
        assert_eq!(groups.len(), 1);
    }
}

/// Re-check that a file still matches its scanned (size, mtime).
///
/// Uses `symlink_metadata` and refuses anything that is no longer a regular
/// file: `fs::metadata` follows symlinks, so a file swapped for a symlink to a
/// same-size/same-mtime target passed this check and was then moved or
/// quarantined — acting on a link that points outside the scan root.
pub fn unchanged_since_scan(path: &Path, size: u64, mtime: i64) -> bool {
    match FsBackend::symlink_metadata(path) {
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
        let files = vec![fixture_entry(a, 17), fixture_entry(b, 17)];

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
        let dir = tempfile::tempdir().unwrap();
        let body = vec![7u8; 2 * BUFFER_LEN];
        let a = dir.path().join("a.bin");
        let b = dir.path().join("b.bin");
        fs::write(&a, &body).unwrap();
        fs::write(&b, &body).unwrap();
        let files = vec![
            fixture_entry(a, body.len() as u64),
            fixture_entry(b, body.len() as u64),
        ];
        let cancel = CancelFlag::new();
        let groups = find_duplicates_with_progress(&files, None, &cancel, &|done, total| {
            if done == 0 && total > 0 {
                cancel.cancel();
            }
        });
        assert!(cancel.is_cancelled());
        assert!(groups.is_empty(), "cancelled run reports no groups");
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
