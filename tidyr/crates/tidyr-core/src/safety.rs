//! Protected-path checks: refuse to scan-for-modification, move, or delete
//! anything inside OS/system locations or the app's own data folders.
//!
//! Paths are normalized and canonicalized first so `..` segments and
//! symlink tricks cannot bypass the checks.

use std::path::{Component, Path, PathBuf};

use crate::backend::{BackendEntry, EntryKind, FileBackend};
use crate::rules::Exclusions;
use crate::scan::CancelFlag;
use crate::source::SourceId;
use crate::{Error, Result};

/// Normalize a path lexically: resolve `.` and `..` without touching the
/// filesystem (so it works for paths that do not exist yet).
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    // Leading `..` on a relative path: keep it.
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// Resolve symlinks in existing ancestors, then normalize any missing suffix.
/// If resolution fails, retain the legacy lexical fallback. This infallible
/// helper must not be used to authorize actions; the checks below fail closed.
pub fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if let Ok(c) = canonicalize_resolving_ancestors(path) {
        return c;
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    normalize(&abs)
}

/// Only genuinely missing entries may be resolved lexically. In particular,
/// a dangling symlink exists but cannot be canonicalized: do not discard it.
fn canonicalize_existing(path: &Path) -> std::io::Result<Option<PathBuf>> {
    match crate::backend::FsBackend::canonicalize(path) {
        Ok(canon) => Ok(Some(canon)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match crate::backend::FsBackend::symlink_metadata(path) {
                Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
                Ok(_) => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

fn canonicalize_resolving_ancestors(path: &Path) -> std::io::Result<PathBuf> {
    let absolute;
    let mut ancestor = if path.is_absolute() {
        path
    } else {
        absolute = std::env::current_dir()?.join(path);
        if !absolute.is_absolute() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "cannot resolve path to an absolute location",
            ));
        }
        absolute.as_path()
    };
    let mut suffix = Vec::new();
    let mut resolved = loop {
        if let Some(canon) = canonicalize_existing(ancestor)? {
            break canon;
        }
        let Some(parent) = ancestor.parent() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "path has no resolvable ancestor",
            ));
        };
        suffix.extend(ancestor.components().next_back());
        ancestor = parent;
    };

    // Replay rather than normalizing the whole suffix at once: after `..`
    // cancels missing components, a later component may be an existing symlink.
    let mut missing_depth = 0usize;
    for component in suffix.into_iter().rev() {
        match component {
            Component::ParentDir => {
                resolved.pop();
                missing_depth = missing_depth.saturating_sub(1);
            }
            Component::CurDir => {}
            other => {
                resolved.push(other.as_os_str());
                if missing_depth == 0 {
                    if let Some(canon) = canonicalize_existing(&resolved)? {
                        resolved = canon;
                        continue;
                    }
                }
                missing_depth += 1;
            }
        }
    }
    Ok(resolved)
}

/// OS/system locations that must never be modified. Checked against the
/// canonicalized candidate path (prefix match on whole components).
fn protected_prefixes() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if cfg!(windows) {
        if let Ok(windir) = std::env::var("WINDIR") {
            v.push(PathBuf::from(windir));
        } else {
            v.push(PathBuf::from(r"C:\Windows"));
        }
        for var in ["ProgramFiles", "ProgramFiles(x86)", "ProgramData"] {
            if let Ok(p) = std::env::var(var) {
                v.push(PathBuf::from(p));
            }
        }
        v.push(PathBuf::from(r"C:\Program Files"));
        v.push(PathBuf::from(r"C:\Program Files (x86)"));
        v.push(PathBuf::from(r"C:\ProgramData"));
    } else {
        for p in [
            "/",
            "/usr",
            "/bin",
            "/sbin",
            "/etc",
            "/private/etc",
            "/System",
            "/Library",
            "/var",
            "/private/var",
            "/boot",
            "/proc",
            "/sys",
            "/dev",
        ] {
            v.push(PathBuf::from(p));
        }
        // NOT "/home": that is the *parent* of every user folder, so treating
        // it as a protected prefix refused every real folder a Linux user owns
        // (~/Downloads, ~/Desktop, ...), making the app unusable on Linux while
        // tempdir-based tests still passed. The user's own home directory is
        // refused exactly, further down in `check_scan_root`.
        v.push(PathBuf::from("/root")); // root's home; still off-limits wholesale
        v.push(PathBuf::from("/private/var/root"));
    }
    v
}

/// Allowed user temporary workspaces (such as macOS /var/folders/... or /tmp/user...).
/// These live under system parent paths on some OSes (e.g. macOS tempdirs are symlinked
/// under /private/var/folders) but are legitimate scratch spaces, provided they are strictly
/// inside the temporary folder rather than the system root itself.
fn is_allowed_temp_workspace(_path: &Path) -> bool {
    #[cfg(not(windows))]
    {
        let path = _path;
        let allowed = [
            "/tmp",
            "/private/tmp",
            "/var/tmp",
            "/private/var/tmp",
            "/var/folders",
            "/private/var/folders",
        ];
        for p in allowed {
            let prefix = Path::new(p);
            if path.starts_with(prefix) && path != prefix {
                return true;
            }
        }
    }
    false
}

/// Returns true if `candidate` equals `prefix` or lies inside it,
/// comparing whole path components case-sensitively (and on Windows,
/// case-insensitively — handled by callers passing canonicalized paths;
/// we additionally compare case-insensitively on Windows here).
fn is_within(candidate: &Path, prefix: &Path) -> bool {
    let mut c = candidate.components();
    let mut p = prefix.components();
    loop {
        match (c.next(), p.next()) {
            (Some(a), Some(b)) => {
                let eq = if cfg!(windows) {
                    a.as_os_str().to_string_lossy().to_lowercase()
                        == b.as_os_str().to_string_lossy().to_lowercase()
                } else {
                    a.as_os_str() == b.as_os_str()
                };
                if !eq {
                    return false;
                }
            }
            (Some(_), None) => return true, // candidate longer: inside
            (None, None) => return true,    // equal
            (None, Some(_)) => return false, // candidate shorter
        }
    }
}

/// True if `path` is a filesystem root (drive root on Windows, `/` elsewhere).
pub fn is_filesystem_root(path: &Path) -> bool {
    let mut comps = path.components();
    match comps.next() {
        Some(Component::RootDir) => comps.next().is_none(),
        Some(Component::Prefix(_)) => match comps.next() {
            Some(Component::RootDir) => comps.next().is_none(),
            None => true,
            _ => false,
        },
        _ => false,
    }
}

/// Check a user-selected folder before scanning for modification.
/// Returns an error if the folder is protected, a filesystem root, the user
/// profile root itself, or inside the app's data/quarantine dirs.
pub fn check_scan_root(path: &Path, app_data_dir: &Path) -> Result<PathBuf> {
    let canon = canonicalize_resolving_ancestors(path)?;
    if is_filesystem_root(&canon) {
        return Err(Error::ProtectedPath(canon));
    }
    // User profile root itself (parent of home but home itself): refuse.
    if let Some(home) = dirs_home() {
        if canon == canonicalize_resolving_ancestors(&home)? {
            return Err(Error::ProtectedPath(canon));
        }
    }
    if !is_allowed_temp_workspace(&canon) {
        for prefix in protected_prefixes() {
            if is_filesystem_root(&prefix) {
                continue;
            }
            if is_within(&canon, &prefix) {
                return Err(Error::ProtectedPath(canon));
            }
        }
    }
    let app_canon = canonicalize_resolving_ancestors(app_data_dir)?;
    if is_within(&canon, &app_canon) || is_within(&app_canon, &canon) {
        return Err(Error::ProtectedPath(canon));
    }
    Ok(canon)
}

/// Check a single path before a move/quarantine/delete action.
pub fn check_action_path(path: &Path, app_data_dir: &Path) -> Result<PathBuf> {
    // Same rules as scan root; actions target files inside, so being equal
    // to the app dir itself is also refused via is_within.
    check_scan_root(path, app_data_dir)
}

/// The user's home directory. Single source of truth for the whole crate.
pub fn dirs_home() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        return Some(home);
    }
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE").map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

// Windows canonical scan roots may use verbatim drive/UNC prefixes while
// read_link returns ordinary absolute paths. Compare equivalent prefixes
// lexically without opening or canonicalizing a target.
pub(crate) fn scope_owned(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        scope_path(&path).into_owned()
    }
    #[cfg(not(windows))]
    {
        path
    }
}

pub(crate) fn scope_path(path: &Path) -> std::borrow::Cow<'_, Path> {
    #[cfg(not(windows))]
    {
        std::borrow::Cow::Borrowed(path)
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        let mut out = PathBuf::new();
        for part in path.components() {
            match part {
                Component::Prefix(prefix) => match prefix.kind() {
                    Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
                        out.push(format!("{}:", char::from(drive.to_ascii_uppercase())));
                    }
                    Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                        let mut unc = std::ffi::OsString::from("\\\\");
                        unc.push(server);
                        unc.push("\\");
                        unc.push(share);
                        out.push(unc);
                    }
                    _ => out.push(part),
                },
                _ => out.push(part),
            }
        }
        std::borrow::Cow::Owned(out)
    }
}

pub(crate) struct Scope<'a> {
    pub(crate) roots: Vec<PathBuf>,
    pub(crate) exclusions: &'a Exclusions,
    pub(crate) folders: Vec<PathBuf>,
}

impl Scope<'_> {
    pub(crate) fn allows(&self, path: &Path) -> bool {
        let path = scope_path(path);
        self.roots.iter().any(|root| {
            path.strip_prefix(root).is_ok_and(|tail| {
                !self.exclusions.excludes(
                    &tail.to_string_lossy().replace('\\', "/"),
                    &path,
                    &self.folders,
                )
            })
        })
    }

    pub(crate) fn ancestor(&self, path: &Path) -> bool {
        let path = scope_path(path);
        self.roots.iter().any(|root| root.starts_with(&path))
    }
}

pub(crate) fn same_entry(left: &BackendEntry, right: &BackendEntry) -> bool {
    left.kind == right.kind
        && left.source == right.source
        && left.file == right.file
        && left.generation == right.generation
        && left.provider_version == right.provider_version
}

// Check all ancestors before accessing a catalog source. A symlink replacing a
// scanned directory is not permission to open/probe its descendants.
pub(crate) fn source_metadata<B: FileBackend>(
    backend: &B,
    scope: &Scope<'_>,
    path: &Path,
    cancel: &CancelFlag,
) -> Result<Option<BackendEntry>> {
    source_metadata_checked(backend, scope, path, cancel, &|_| Ok(true))
}

pub(crate) fn source_metadata_checked<B: FileBackend>(
    backend: &B,
    scope: &Scope<'_>,
    path: &Path,
    cancel: &CancelFlag,
    accepts: &dyn Fn(&BackendEntry) -> Result<bool>,
) -> Result<Option<BackendEntry>> {
    if !path.is_absolute() || !scope.allows(path) {
        return Ok(None);
    }
    let mut prefix = PathBuf::new();
    let mut result = None;
    for (index, component) in path.components().enumerate() {
        if cancel.is_cancelled() {
            return Err(
                std::io::Error::new(std::io::ErrorKind::Interrupted, "review cancelled").into(),
            );
        }
        if index == 4_096 {
            return Ok(None);
        }
        if matches!(component, Component::ParentDir) {
            return Ok(None);
        }
        prefix.push(component);
        // A Windows drive prefix alone refers to that drive's current directory.
        if !prefix.is_absolute() {
            continue;
        }
        if !scope.allows(&prefix) && !scope.ancestor(&prefix) {
            return Ok(None);
        }
        let Ok(entry) = backend.metadata(&SourceId::from(prefix.clone())) else {
            return Ok(None);
        };
        if prefix != path && entry.kind != EntryKind::Directory {
            return Ok(None);
        }
        if !accepts(&entry)? {
            return Ok(None);
        }
        result = Some(entry);
    }
    Ok(result)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_resolves_dotdot() {
        assert_eq!(normalize(Path::new("/a/b/../c")), PathBuf::from("/a/c"));
        assert_eq!(normalize(Path::new("a/./b")), PathBuf::from("a/b"));
    }

    #[test]
    fn filesystem_root_detection() {
        assert!(is_filesystem_root(Path::new("/")));
        assert!(!is_filesystem_root(Path::new("/etc")));
        assert!(!is_filesystem_root(Path::new("/home/user")));
        #[cfg(windows)]
        {
            assert!(is_filesystem_root(Path::new(r"C:\")));
            assert!(is_filesystem_root(Path::new(r"C:")));
            assert!(!is_filesystem_root(Path::new(r"C:\Windows")));
            assert!(!is_filesystem_root(Path::new(r"C:\Users\User")));
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn refuses_system_dirs() {
        let app = PathBuf::from("/tmp/tidyr-test-app-data-xyz");
        // NOTE: "/home" is deliberately absent. It is the parent of every user
        // folder, not a system directory; refusing it refused ~/Downloads too.
        // The user's own home dir is covered by `refuses_home_root_but_not_its_subfolders`.
        for p in ["/etc", "/usr", "/var", "/", "/System", "/root"] {
            assert!(
                check_scan_root(Path::new(p), &app).is_err(),
                "{p} should be refused"
            );
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn refuses_dotdot_escape() {
        // /tmp/safe/../../etc must be refused even though the literal path
        // starts with /tmp/safe.
        let app = PathBuf::from("/tmp/tidyr-test-app-data-xyz");
        assert!(check_scan_root(Path::new("/tmp/safe/../../etc"), &app).is_err());
    }

    #[cfg(not(windows))]
    #[test]
    fn refuses_home_root_but_not_its_subfolders() {
        // Regression: "/home" was in `protected_prefixes`, so this rejected
        // ~/Downloads on every Linux machine. The app looked broken ("no
        // folders detected") while all tempdir-based tests still passed,
        // because tempdirs live under /tmp.
        let Some(home) = dirs_home() else {
            return; // no HOME in this environment
        };
        let app = home.join(".local/share/id.tidyr.app");

        // The home directory itself stays off-limits.
        assert!(
            check_scan_root(&home, &app).is_err(),
            "the user's home root must still be refused"
        );

        // But a normal folder inside it must be accepted.
        let downloads = home.join("Downloads");
        assert!(
            check_scan_root(&downloads, &app).is_ok(),
            "~/Downloads must be scannable (got {:?})",
            check_scan_root(&downloads, &app).err()
        );

        // And the app's own data dir stays protected even though it lives there.
        assert!(
            check_scan_root(&app, &app).is_err(),
            "the app data dir must remain protected"
        );
        assert!(
            check_scan_root(&home.join(".local/share/id.tidyr.app/quarantine"), &app).is_err(),
            "the quarantine dir must remain protected"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn refuses_symlink_escape() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc", &link).unwrap();
        let app = dir.path().join("app-data");
        assert!(check_scan_root(&link, &app).is_err());
    }

    #[cfg(not(windows))]
    #[test]
    fn allows_normal_folder() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("Downloads");
        std::fs::create_dir(&target).unwrap();
        let app = dir.path().join("app-data");
        assert!(check_scan_root(&target, &app).is_ok());
    }

    #[cfg(not(windows))]
    #[test]
    fn macos_temp_and_system_paths_behavior() {
        let app = PathBuf::from("/tmp/tidyr-test-app-data-xyz");
        let temp_dir = tempfile::tempdir().unwrap();
        assert!(check_scan_root(temp_dir.path(), &app).is_ok());
        assert!(check_scan_root(&temp_dir.path().join("subfolder"), &app).is_ok());

        for sys in ["/etc", "/usr", "/var", "/System", "/Library"] {
            assert!(
                check_scan_root(Path::new(sys), &app).is_err(),
                "expected {sys} to be refused"
            );
        }
    }
    #[cfg(not(windows))]
    #[test]
    fn refuses_app_data_dir_itself() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app-data");
        std::fs::create_dir(&app).unwrap();
        assert!(check_scan_root(&app, &app).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn missing_descendants_follow_protected_and_allowed_symlink_ancestors() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app-data");
        let sibling = dir.path().join("app-data-backup");
        std::fs::create_dir(&app).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        let protected_link = dir.path().join("protected-link");
        let allowed_link = dir.path().join("allowed-link");
        std::os::unix::fs::symlink(&app, &protected_link).unwrap();
        std::os::unix::fs::symlink(&sibling, &allowed_link).unwrap();

        let protected = protected_link.join("missing/descendant");
        let expected = app.canonicalize().unwrap().join("missing/descendant");
        assert_eq!(canonicalize_best_effort(&protected), expected);
        assert!(matches!(
            check_scan_root(&protected, &app),
            Err(Error::ProtectedPath(path)) if path == expected
        ));
        assert!(matches!(
            check_action_path(&protected, &app),
            Err(Error::ProtectedPath(path)) if path == expected
        ));

        let allowed = allowed_link.join("missing/descendant");
        let expected = sibling.canonicalize().unwrap().join("missing/descendant");
        assert_eq!(check_scan_root(&allowed, &app).unwrap(), expected);
        assert_eq!(check_action_path(&allowed, &app).unwrap(), expected);
        assert_eq!(
            check_scan_root(&sibling.join("missing/descendant"), &app).unwrap(),
            expected
        );
    }

    #[cfg(unix)]
    #[test]
    fn parent_traversal_resolves_symlinks_before_missing_suffixes() {
        let dir = tempfile::tempdir().unwrap();
        let storage = dir.path().join("storage");
        let app = storage.join("app-data");
        std::fs::create_dir_all(&app).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink("storage/app-data", &link).unwrap();

        for path in [
            link.join("../app-data/missing"),
            link.join("missing/../../app-data/descendant"),
            dir.path().join("missing/../link/descendant"),
        ] {
            assert!(matches!(
                check_scan_root(&path, &app),
                Err(Error::ProtectedPath(_))
            ));
            assert!(matches!(
                check_action_path(&path, &app),
                Err(Error::ProtectedPath(_))
            ));
        }

        let expected = storage.canonicalize().unwrap().join("workspace/missing");
        for path in [
            link.join("../workspace/missing"),
            link.join("missing/../../workspace/missing"),
        ] {
            assert_eq!(canonicalize_best_effort(&path), expected);
            assert_eq!(check_scan_root(&path, &app).unwrap(), expected);
            assert_eq!(check_action_path(&path, &app).unwrap(), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn unresolvable_ancestors_fail_closed_at_authorization_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app-data");
        let looping = dir.path().join("looping");
        let dangling = dir.path().join("dangling");
        let file = dir.path().join("file");
        std::os::unix::fs::symlink("looping", &looping).unwrap();
        std::os::unix::fs::symlink("missing-target", &dangling).unwrap();
        std::fs::write(&file, b"not a directory").unwrap();

        for path in [
            looping.join("descendant"),
            looping.join("../allowed"),
            dangling.join("descendant"),
            dangling.join("../allowed"),
            file.join("descendant"),
        ] {
            assert!(matches!(check_scan_root(&path, &app), Err(Error::Io(_))));
            assert!(matches!(check_action_path(&path, &app), Err(Error::Io(_))));
        }

        let allowed = dir.path().join("allowed");
        for app in [looping.join("app-data"), dangling.join("app-data")] {
            assert!(matches!(check_scan_root(&allowed, &app), Err(Error::Io(_))));
            assert!(matches!(
                check_action_path(&allowed, &app),
                Err(Error::Io(_))
            ));
        }
    }
}
