//! Shared storage I/O seam. Planning, keeper policy, journal authority, and
//! retention remain in the existing core modules, never in an adapter.
//!
//! Mutators require their caller to commit an exact inverse before invoking
//! them. Capabilities describe provider support, not authorization. Unsupported
//! operations must return `io::ErrorKind::Unsupported`, never silently copy/delete
//! a document that the provider cannot move reversibly.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::device::{DeviceProfile, MAX_BUFFER_BYTES, MIN_BUFFER_BYTES};
use crate::scan::{CancelFlag, FileEntry};
use crate::source::{ContentReader, SourceId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum EntryKind {
    File,
    Directory,
    Symlink,
    Other,
}

/// Reuses the existing scan metadata. For URI sources `file.path` is display
/// context only; all access must use `source`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BackendEntry {
    pub source: SourceId,
    pub file: FileEntry,
    pub kind: EntryKind,
    pub parent: Option<SourceId>,
    pub hidden: bool,
    pub mime_type: String,
    pub flags: u64,
    pub created_at: Option<i64>,
    pub relative_path: String,
    pub favorite: Option<bool>,
    pub generation: Option<i64>,
    pub provider_version: Option<String>,
}

/// Collections are listing scopes, not fabricated file identities. MediaStore
/// collection access is still limited by the platform's current permissions.
#[derive(Debug, Clone, Copy)]
pub enum ListingRoot<'a> {
    Directory(&'a SourceId),
    MediaStore,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackendCapabilities {
    pub list: bool,
    pub read: bool,
    pub rename: bool,
    pub move_entry: bool,
    pub copy: bool,
    pub create_dir: bool,
    pub quarantine: bool,
    pub system_trash: bool,
}

#[derive(Debug, Clone)]
pub struct BackendDestination {
    pub parent: SourceId,
    pub name: String,
}

/// Expected parent authority is separate from identity because providers can
/// change document IDs during moves. No URI is interpreted as a filesystem path.
#[derive(Debug, Clone, Copy)]
pub struct MutationSource<'a> {
    pub id: &'a SourceId,
    pub parent: Option<&'a SourceId>,
}

#[derive(Debug, Clone, Copy)]
pub enum QuarantineTarget<'a> {
    Managed(&'a BackendDestination),
    SystemTrash,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuarantineReceipt {
    /// Native/filesystem operation returned a concrete new identity. The core
    /// must inspect it before committing successful completion.
    Moved(SourceId),
    /// Consent is not proof of success: inspect provider state and reconcile.
    Consent { approved: bool },
}

/// `open_read` and seekable reading are inherited from the existing
/// ContentReader contract, shared with BLAKE3 and byte verification.
///
/// Listing is lazy. Adapters retain at most a directory iterator or one native
/// page, not the entire tree. GAT iterators avoid allocating a boxed iterator for
/// every filesystem directory while allowing a paged Android implementation.
pub trait FileBackend: ContentReader {
    type Entries<'a>: Iterator<Item = io::Result<BackendEntry>> + Send
    where
        Self: 'a;

    fn list<'a>(
        &'a self,
        root: ListingRoot<'a>,
        cancel: &'a CancelFlag,
    ) -> io::Result<Self::Entries<'a>>;

    fn metadata(&self, source: &SourceId) -> io::Result<BackendEntry>;

    /// Read the link itself, never its target. Unsupported providers fail closed.
    fn read_link(&self, _source: &SourceId) -> io::Result<PathBuf> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "backend cannot read symlinks",
        ))
    }
    fn capabilities(&self, entry: &BackendEntry) -> BackendCapabilities;

    fn create_dir(&self, destination: &BackendDestination) -> io::Result<SourceId>;
    fn create_file(
        &self,
        destination: &BackendDestination,
    ) -> io::Result<(SourceId, Box<dyn Write + Send>)>;

    fn rename(
        &self,
        source: MutationSource<'_>,
        name: &str,
        cancel: &CancelFlag,
    ) -> io::Result<SourceId>;

    fn move_entry(
        &self,
        source: MutationSource<'_>,
        destination: &BackendDestination,
        cancel: &CancelFlag,
    ) -> io::Result<SourceId>;

    fn copy(
        &self,
        source: &SourceId,
        destination: &BackendDestination,
        cancel: &CancelFlag,
    ) -> io::Result<SourceId>;

    /// Managed targets accept one source with an exact journaled destination.
    /// System Trash may submit a bounded batch with real system consent.
    fn quarantine(
        &self,
        sources: &[MutationSource<'_>],
        target: QuarantineTarget<'_>,
        cancel: &CancelFlag,
    ) -> io::Result<QuarantineReceipt>;

    fn restore(
        &self,
        sources: &[MutationSource<'_>],
        target: QuarantineTarget<'_>,
        cancel: &CancelFlag,
    ) -> io::Result<QuarantineReceipt>;

    /// Only the existing retention-validated, journaled purge paths may call
    /// this primitive. The adapter also checks the recorded quarantine root.
    fn purge(
        &self,
        source: &SourceId,
        quarantine_root: &SourceId,
        cancel: &CancelFlag,
    ) -> io::Result<()>;
}

/// Default desktop/CLI adapter; owns all filesystem content and state I/O.
#[derive(Debug, Clone, Copy, Default)]
pub struct FsBackend;

impl FsBackend {
    /// Best-effort current desktop facts. Linux reads at most 4 KiB of meminfo
    /// through this backend. Other desktop platforms have no available-memory
    /// API in the existing dependencies: zero denotes unknown and deliberately
    /// selects conservative limits rather than inventing observed hardware.
    pub fn device_profile(&self) -> DeviceProfile {
        #[cfg(target_os = "linux")]
        let available_ram_bytes = self
            .open_read(&SourceId::Path {
                path: PathBuf::from("/proc/meminfo"),
            })
            .ok()
            .and_then(|mut reader| crate::device::linux_available_ram(reader.as_mut()))
            .unwrap_or(0);
        #[cfg(not(target_os = "linux"))]
        let available_ram_bytes = 0;
        DeviceProfile {
            available_ram_bytes,
            low_ram: available_ram_bytes <= 2 * 1024 * 1024 * 1024,
            cores: std::thread::available_parallelism().map_or(1, |cores| cores.get()),
            battery_percent: None,
            charging: false,
            mobile: false,
        }
    }
}

/// Copy and hash a stream without buffering the resource in memory.
pub fn copy_stream(
    reader: &mut dyn Read,
    writer: &mut dyn Write,
    cancel: &CancelFlag,
) -> io::Result<(u64, String)> {
    let mut buffer = [0; MIN_BUFFER_BYTES];
    copy_stream_with_buffer(reader, writer, cancel, &mut buffer)
}

/// Reuse a policy-sized caller-owned buffer across streams without another
/// allocation. Bounds also limit cancellation latency between read chunks.
pub fn copy_stream_with_buffer(
    reader: &mut dyn Read,
    writer: &mut dyn Write,
    cancel: &CancelFlag,
    buffer: &mut [u8],
) -> io::Result<(u64, String)> {
    if !(MIN_BUFFER_BYTES..=MAX_BUFFER_BYTES).contains(&buffer.len()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "stream buffer must contain 64 KiB to 1 MiB",
        ));
    }
    let mut hasher = blake3::Hasher::new();
    let mut total = 0u64;
    loop {
        check_cancel(cancel)?;
        let count = match reader.read(buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        check_cancel(cancel)?;
        if count == 0 {
            break;
        }
        total = total
            .checked_add(count as u64)
            .ok_or_else(|| io::Error::other("copy byte count overflow"))?;
        writer.write_all(&buffer[..count])?;
        hasher.update(&buffer[..count]);
    }
    check_cancel(cancel)?;
    writer.flush()?;
    check_cancel(cancel)?;
    Ok((total, hasher.finalize().to_hex().to_string()))
}

fn check_cancel(cancel: &CancelFlag) -> io::Result<()> {
    if cancel.is_cancelled() {
        Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
    } else {
        Ok(())
    }
}

fn path_of(source: &SourceId) -> io::Result<&Path> {
    source.as_path().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "non-path source requires a platform backend",
        )
    })
}

fn destination_path(destination: &BackendDestination) -> io::Result<PathBuf> {
    let parent = path_of(&destination.parent)?;
    let mut components = Path::new(&destination.name).components();
    if !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
        || destination.name.contains(['/', '\\'])
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination name must be one path component",
        ));
    }
    if !fs::symlink_metadata(parent)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination parent is not a directory",
        ));
    }
    Ok(parent.join(&destination.name))
}

fn checked_source<'a>(source: MutationSource<'a>) -> io::Result<&'a Path> {
    let path = path_of(source.id)?;
    if let Some(parent) = source.parent {
        let parent = path_of(parent)?;
        let actual = path.parent().unwrap_or_else(|| Path::new("."));
        if fs::canonicalize(actual)? != fs::canonicalize(parent)? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "source parent does not match recorded authority",
            ));
        }
    }
    Ok(path)
}

impl ContentReader for FsBackend {
    fn open_read(&self, source: &SourceId) -> io::Result<Box<dyn Read + Send>> {
        Ok(Box::new(fs::File::open(path_of(source)?)?))
    }

    fn open_seekable(
        &self,
        source: &SourceId,
    ) -> io::Result<Option<Box<dyn crate::source::ReadSeek + Send>>> {
        Ok(Some(Box::new(fs::File::open(path_of(source)?)?)))
    }
}

/// One lazy directory iterator; metadata is obtained once per yielded entry.
pub struct FsEntries<'a> {
    entries: fs::ReadDir,
    cancel: &'a CancelFlag,
}

impl Iterator for FsEntries<'_> {
    type Item = io::Result<BackendEntry>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.cancel.is_cancelled() {
            return None;
        }
        self.entries.next().map(|entry| {
            let entry = entry?;
            let path = entry.path();
            // DirEntry::metadata does not follow symlinks.
            let metadata = entry.metadata().map_err(|error| {
                io::Error::new(
                    error.kind(),
                    ListingError {
                        path: path.clone(),
                        error,
                    },
                )
            })?;
            Ok(entry_from_metadata(path, metadata))
        })
    }
}

#[derive(Debug)]
struct ListingError {
    path: PathBuf,
    error: io::Error,
}

impl std::fmt::Display for ListingError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.error, formatter)
    }
}

impl std::error::Error for ListingError {}

fn entry_from_metadata(path: PathBuf, metadata: fs::Metadata) -> BackendEntry {
    let kind = if metadata.file_type().is_symlink() {
        EntryKind::Symlink
    } else if metadata.is_file() {
        EntryKind::File
    } else if metadata.is_dir() {
        EntryKind::Directory
    } else {
        EntryKind::Other
    };
    let hidden = hidden_from_metadata(&path, &metadata);
    let parent = path.parent().map(|path| SourceId::from(path.to_path_buf()));
    let created_at = metadata.created().ok().and_then(seconds_since_epoch);
    let file = FileEntry {
        size: metadata.len(),
        mtime: metadata
            .modified()
            .ok()
            .and_then(seconds_since_epoch)
            .unwrap_or(0),
        is_readonly: metadata.permissions().readonly(),
        file_id: file_id(&metadata),
        path: path.clone(),
    };
    BackendEntry {
        source: SourceId::from(path),
        file,
        kind,
        parent,
        hidden,
        mime_type: String::new(),
        flags: 0,
        created_at,
        relative_path: String::new(),
        favorite: None,
        generation: None,
        provider_version: if kind == EntryKind::Directory {
            directory_version(&metadata)
        } else {
            None
        },
    }
}

// Preserve subsecond directory changes from the metadata already obtained by
// listing/metadata. Seconds-only file timestamps cannot prove a full listing
// remained unchanged when children are added or removed in the same second.
fn directory_version(metadata: &fs::Metadata) -> Option<String> {
    let modified = metadata.modified().ok()?;
    let version = match modified.duration_since(UNIX_EPOCH) {
        Ok(value) => format!("dir-v1:{}:{}", value.as_secs(), value.subsec_nanos()),
        Err(error) => {
            let value = error.duration();
            format!("dir-v1:-{}:{}", value.as_secs(), value.subsec_nanos())
        }
    };
    #[cfg(unix)]
    let version = {
        use std::os::unix::fs::MetadataExt;
        format!("{version}:{}:{}", metadata.ctime(), metadata.ctime_nsec())
    };
    Some(version)
}

fn seconds_since_epoch(time: SystemTime) -> Option<i64> {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_secs()).ok(),
        Err(error) => {
            // Pre-1970 timestamps are real mtimes. Returning 0 would mark them
            // "unknown", which every age-based rule skips. Floor so a fraction
            // of a second before the epoch never rounds to 0.
            let duration = error.duration();
            let seconds = i64::try_from(duration.as_secs()).ok()?;
            Some(if duration.subsec_nanos() == 0 {
                -seconds
            } else {
                -seconds - 1
            })
        }
    }
}

fn hidden_from_metadata(path: &Path, metadata: &fs::Metadata) -> bool {
    if path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with('.'))
    {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x6 != 0
    }
    #[cfg(not(windows))]
    {
        let _ = metadata;
        false
    }
}

#[cfg(unix)]
fn file_id(metadata: &fs::Metadata) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    Some(format!("{}:{}", metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn file_id(_metadata: &fs::Metadata) -> Option<String> {
    None
}

impl FileBackend for FsBackend {
    type Entries<'a> = FsEntries<'a>;

    fn list<'a>(
        &'a self,
        root: ListingRoot<'a>,
        cancel: &'a CancelFlag,
    ) -> io::Result<Self::Entries<'a>> {
        let ListingRoot::Directory(source) = root else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "filesystem backend has no MediaStore collection",
            ));
        };
        let path = path_of(source)?;
        check_cancel(cancel)?;
        if !fs::symlink_metadata(path)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "listing root is not a directory",
            ));
        }
        Ok(FsEntries {
            entries: fs::read_dir(path)?,
            cancel,
        })
    }

    fn metadata(&self, source: &SourceId) -> io::Result<BackendEntry> {
        let path = path_of(source)?;
        Ok(entry_from_metadata(
            path.to_path_buf(),
            fs::symlink_metadata(path)?,
        ))
    }

    fn read_link(&self, source: &SourceId) -> io::Result<PathBuf> {
        fs::read_link(path_of(source)?)
    }

    fn capabilities(&self, entry: &BackendEntry) -> BackendCapabilities {
        if !entry.source.is_path() {
            return BackendCapabilities::default();
        }
        let file = entry.kind == EntryKind::File;
        let directory = entry.kind == EntryKind::Directory;
        BackendCapabilities {
            list: directory,
            read: file,
            rename: file || directory,
            move_entry: file || directory,
            copy: file,
            create_dir: directory,
            quarantine: file || directory,
            system_trash: false,
        }
    }

    fn create_dir(&self, destination: &BackendDestination) -> io::Result<SourceId> {
        let path = destination_path(destination)?;
        fs::create_dir(&path)?;
        Ok(SourceId::from(path))
    }

    fn create_file(
        &self,
        destination: &BackendDestination,
    ) -> io::Result<(SourceId, Box<dyn Write + Send>)> {
        let path = destination_path(destination)?;
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        Ok((SourceId::from(path), Box::new(file)))
    }

    fn rename(
        &self,
        source: MutationSource<'_>,
        name: &str,
        cancel: &CancelFlag,
    ) -> io::Result<SourceId> {
        let path = checked_source(source)?;
        let destination = BackendDestination {
            parent: SourceId::from(
                path.parent()
                    .unwrap_or_else(|| Path::new("."))
                    .to_path_buf(),
            ),
            name: name.to_string(),
        };
        self.move_entry(source, &destination, cancel)
    }

    fn move_entry(
        &self,
        source: MutationSource<'_>,
        destination: &BackendDestination,
        cancel: &CancelFlag,
    ) -> io::Result<SourceId> {
        let from = checked_source(source)?;
        let to = destination_path(destination)?;
        move_no_replace(from, &to, cancel)?;
        Ok(SourceId::from(to))
    }

    fn copy(
        &self,
        source: &SourceId,
        destination: &BackendDestination,
        cancel: &CancelFlag,
    ) -> io::Result<SourceId> {
        let to = destination_path(destination)?;
        copy_verified(path_of(source)?, &to, cancel, false)?;
        Ok(SourceId::from(to))
    }

    fn quarantine(
        &self,
        sources: &[MutationSource<'_>],
        target: QuarantineTarget<'_>,
        cancel: &CancelFlag,
    ) -> io::Result<QuarantineReceipt> {
        let QuarantineTarget::Managed(destination) = target else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "filesystem system trash is not supported",
            ));
        };
        let [source] = sources else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "managed quarantine requires exactly one source",
            ));
        };
        self.move_entry(*source, destination, cancel)
            .map(QuarantineReceipt::Moved)
    }

    fn restore(
        &self,
        sources: &[MutationSource<'_>],
        target: QuarantineTarget<'_>,
        cancel: &CancelFlag,
    ) -> io::Result<QuarantineReceipt> {
        self.quarantine(sources, target, cancel)
    }

    fn purge(
        &self,
        source: &SourceId,
        quarantine_root: &SourceId,
        cancel: &CancelFlag,
    ) -> io::Result<()> {
        check_cancel(cancel)?;
        let path = path_of(source)?;
        let metadata = fs::symlink_metadata(path)?;
        let root = fs::canonicalize(path_of(quarantine_root)?)?;
        let parent = fs::canonicalize(path.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "purge source has no parent")
        })?)?;
        if !parent.starts_with(&root) || (!metadata.is_file() && !metadata.is_dir()) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "purge source is outside the quarantine root or is not a regular file",
            ));
        }
        if metadata.is_dir() {
            ensure_empty_directory(path)?;
            fs::remove_dir(path)
        } else {
            fs::remove_file(path)
        }
    }
}

fn regular_metadata(path: &Path) -> io::Result<fs::Metadata> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "operation requires a regular non-symlink file",
        ));
    }
    Ok(metadata)
}

fn hash_path(path: &Path, cancel: &CancelFlag) -> io::Result<(u64, String)> {
    let mut reader = FsBackend.open_read(&SourceId::from(path.to_path_buf()))?;
    copy_stream(&mut reader, &mut io::sink(), cancel)
}

fn copy_verified(
    from: &Path,
    to: &Path,
    cancel: &CancelFlag,
    remove_source: bool,
) -> io::Result<()> {
    check_cancel(cancel)?;
    let metadata = regular_metadata(from)?;
    let (size, expected) = hash_path(from, cancel)?;
    if size != metadata.len() {
        return Err(io::Error::other("source changed before copy"));
    }
    let mut source = fs::File::open(from)?;
    let mut destination = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    let result = (|| {
        let (copied, hash) = copy_stream(&mut source, &mut destination, cancel)?;
        destination.sync_all()?;
        let (verified_size, verified_hash) = hash_path(to, cancel)?;
        if copied != size || hash != expected || verified_size != size || verified_hash != expected
        {
            return Err(io::Error::other("copy verification mismatch"));
        }
        let current = regular_metadata(from)?;
        if current.len() != size
            || file_id(&current) != file_id(&metadata)
            || hash_path(from, cancel)? != (size, expected)
        {
            return Err(io::Error::other("source changed during copy"));
        }
        let mtime = filetime::FileTime::from_last_modification_time(&metadata);
        let atime = filetime::FileTime::from_last_access_time(&metadata);
        let _ = filetime::set_file_times(to, atime, mtime);
        if remove_source {
            check_cancel(cancel)?;
            clear_readonly(from, &current);
            fs::remove_file(from)?;
        }
        Ok(())
    })();
    drop(destination);
    if result.is_err() {
        let _ = fs::remove_file(to);
    }
    result
}

fn ensure_empty_directory(path: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "not a directory",
        ));
    }
    if fs::read_dir(path)?.next().transpose()?.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::DirectoryNotEmpty,
            "directory is not empty",
        ));
    }
    Ok(())
}

/// Native no-replace directory rename: never copy or recursively remove.
#[cfg(target_os = "linux")]
fn move_empty_directory(from: &Path, to: &Path, cancel: &CancelFlag) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    unsafe extern "C" {
        fn renameat2(
            oldfd: i32,
            old: *const std::ffi::c_char,
            newfd: i32,
            new: *const std::ffi::c_char,
            flags: u32,
        ) -> i32;
    }
    ensure_empty_directory(from)?;
    let from = CString::new(from.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL path"))?;
    let to = CString::new(to.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL path"))?;
    check_cancel(cancel)?;
    // AT_FDCWD, RENAME_NOREPLACE. EXDEV/unsupported are errors, not copy fallback.
    let result = unsafe { renameat2(-100, from.as_ptr(), -100, to.as_ptr(), 1) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "windows")]
fn move_empty_directory(from: &Path, to: &Path, cancel: &CancelFlag) -> io::Result<()> {
    ensure_empty_directory(from)?;
    check_cancel(cancel)?;
    // Windows rename refuses an existing destination and cross-volume moves.
    fs::rename(from, to)
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn move_empty_directory(_from: &Path, _to: &Path, _cancel: &CancelFlag) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "atomic no-replace directory move unavailable",
    ))
}

fn move_no_replace(from: &Path, to: &Path, cancel: &CancelFlag) -> io::Result<()> {
    check_cancel(cancel)?;
    if fs::symlink_metadata(from)?.is_dir() {
        return move_empty_directory(from, to, cancel);
    }
    let metadata = regular_metadata(from)?;
    match fs::hard_link(from, to) {
        Ok(()) => {
            let result = (|| {
                check_cancel(cancel)?;
                let current = regular_metadata(from)?;
                let linked = regular_metadata(to)?;
                if file_id(&current) != file_id(&metadata) || file_id(&linked) != file_id(&metadata)
                {
                    return Err(io::Error::other("source changed during move"));
                }
                clear_readonly(from, &metadata);
                fs::remove_file(from)
            })();
            if result.is_err() {
                let _ = fs::remove_file(to);
            }
            result
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(error),
        Err(_) => copy_verified(from, to, cancel, true),
    }
}

fn clear_readonly(path: &Path, metadata: &fs::Metadata) {
    if metadata.permissions().readonly() {
        let mut permissions = metadata.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        let _ = fs::set_permissions(path, permissions);
    }
}

#[cfg(windows)]
fn windows_identity(path: &Path) -> io::Result<String> {
    use std::os::windows::ffi::OsStrExt;
    type Handle = *mut std::ffi::c_void;
    #[repr(C)]
    #[derive(Default)]
    struct Information {
        attributes: u32,
        creation: [u32; 2],
        access: [u32; 2],
        write: [u32; 2],
        volume: u32,
        size_high: u32,
        size_low: u32,
        links: u32,
        index_high: u32,
        index_low: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            security: *mut std::ffi::c_void,
            creation: u32,
            flags: u32,
            template: Handle,
        ) -> Handle;
        fn GetFileInformationByHandle(handle: Handle, info: *mut Information) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }
    struct OwnedHandle(Handle);
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
    let name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    if name[..name.len() - 1].contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "NUL path"));
    }
    // FILE_READ_ATTRIBUTES, share read/write/delete, OPEN_EXISTING,
    // BACKUP_SEMANTICS for directories + OPEN_REPARSE_POINT (never follow).
    let raw = unsafe {
        CreateFileW(
            name.as_ptr(),
            0x80,
            7,
            std::ptr::null_mut(),
            3,
            0x02200000,
            std::ptr::null_mut(),
        )
    };
    if raw as isize == -1 {
        return Err(io::Error::last_os_error());
    }
    let handle = OwnedHandle(raw);
    let mut info = Information::default();
    if unsafe { GetFileInformationByHandle(handle.0, &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(format!(
        "{}:{}:{}",
        info.volume, info.index_high, info.index_low
    ))
}

impl FsBackend {
    /// Capture ownership from the exclusively created handle, not a second
    /// path lookup that could stamp a replacement as our partial output.
    #[cfg(feature = "zip-archive")]
    pub(crate) fn create_owned_file(
        destination: &BackendDestination,
    ) -> io::Result<(Box<dyn Write + Send>, String)> {
        let path = destination_path(destination)?;
        #[cfg(not(any(unix, windows)))]
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "file identity unavailable",
        ));
        #[cfg(any(unix, windows))]
        {
            let file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)?;
            #[cfg(unix)]
            let identity = file_id(&file.metadata()?)
                .ok_or_else(|| io::Error::other("file identity unavailable"))?;
            #[cfg(windows)]
            let identity = {
                use std::os::windows::fs::MetadataExt;
                let metadata = file.metadata()?;
                match (metadata.volume_serial_number(), metadata.file_index()) {
                    (Some(volume), Some(index)) => {
                        format!("{}:{}:{}", volume, index >> 32, index as u32)
                    }
                    _ => return Err(io::Error::other("file identity unavailable")),
                }
            };
            Ok((Box::new(file), identity))
        }
    }

    pub(crate) fn stable_identity(path: &Path) -> io::Result<Option<String>> {
        #[cfg(unix)]
        {
            Ok(file_id(&fs::symlink_metadata(path)?))
        }
        #[cfg(windows)]
        {
            windows_identity(path).map(Some)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = path;
            Ok(None)
        }
    }

    pub(crate) fn listing_error_path(error: &io::Error) -> Option<&Path> {
        error
            .get_ref()
            .and_then(|error| error.downcast_ref::<ListingError>())
            .map(|error| error.path.as_path())
    }

    pub(crate) fn list_directory<'a>(
        path: &Path,
        cancel: &'a CancelFlag,
    ) -> io::Result<FsEntries<'a>> {
        check_cancel(cancel)?;
        Ok(FsEntries {
            entries: fs::read_dir(path)?,
            cancel,
        })
    }

    /// App-private state I/O is centralized here as well as user-content I/O.
    pub fn create_dir_all(path: impl AsRef<Path>) -> io::Result<()> {
        fs::create_dir_all(path)
    }

    pub fn read_to_string(path: impl AsRef<Path>) -> io::Result<String> {
        fs::read_to_string(path)
    }

    pub fn write(path: impl AsRef<Path>, content: impl AsRef<[u8]>) -> io::Result<()> {
        fs::write(path, content)
    }

    pub(crate) fn canonicalize(path: &Path) -> io::Result<PathBuf> {
        fs::canonicalize(path)
    }

    pub(crate) fn symlink_metadata(path: &Path) -> io::Result<fs::Metadata> {
        fs::symlink_metadata(path)
    }

    pub(crate) fn exists(path: &Path) -> bool {
        path.exists()
    }

    pub(crate) fn try_exists(path: &Path) -> io::Result<bool> {
        path.try_exists()
    }

    pub(crate) fn is_dir(path: &Path) -> bool {
        path.is_dir()
    }

    pub(crate) fn remove_dir(path: &Path) -> io::Result<()> {
        fs::remove_dir(path)
    }

    /// Remove a verified redundant side of a journaled inverse operation.
    pub(crate) fn remove_verified_file(path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    pub(crate) fn move_path(from: &Path, to: &Path) -> crate::Result<()> {
        if let Some(parent) = to.parent().filter(|path| !path.as_os_str().is_empty()) {
            Self::create_dir_all(parent)?;
        }
        let source = SourceId::from(from.to_path_buf());
        let destination = BackendDestination {
            parent: SourceId::from(to.parent().unwrap_or_else(|| Path::new(".")).to_path_buf()),
            name: to
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| crate::Error::ActionFailed("invalid-destination-name".into()))?
                .to_string(),
        };
        FsBackend
            .move_entry(
                MutationSource {
                    id: &source,
                    parent: None,
                },
                &destination,
                &CancelFlag::new(),
            )
            .map(|_| ())
            .map_err(|error| {
                if error.kind() == io::ErrorKind::AlreadyExists {
                    crate::Error::WouldOverwrite(to.to_path_buf())
                } else {
                    crate::Error::Io(error)
                }
            })
    }
}

#[cfg(test)]
mod cross_volume_safety {
    use super::*;

    #[test]
    fn safety_copy_fallback_preserves_hash_identity() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let destination = dir.path().join("destination");
        fs::write(&source, b"copied and verified bytes").unwrap();
        let hash = hash_path(&source, &CancelFlag::new()).unwrap();
        copy_verified(&source, &destination, &CancelFlag::new(), true).unwrap();
        assert_eq!(hash_path(&destination, &CancelFlag::new()).unwrap(), hash);
        assert!(!source.exists());
    }
}
