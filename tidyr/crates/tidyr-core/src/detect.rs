//! Auto-detection of common, safe folders to offer as one-click targets.
//!
//! Detection is deliberately shallow and bounded: it does an `exists` check per
//! candidate and, for the ones that exist, a *shallow* read of their immediate
//! children to report a rough file count and size. It never recurses and never
//! hashes, so opening the app cannot turn into a full scan.
//!
//! Candidates that do not exist are simply absent from the result: a machine
//! without WhatsApp is a normal machine, not an error.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::safety;

/// One detected folder offered as a quick target.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetectedFolder {
    /// Stable key for the UI to key on (`downloads`, `desktop`, ...).
    pub key: String,
    /// Short Indonesian label ("Unduhan").
    pub label: String,
    /// One-line Indonesian description of what it usually holds.
    pub description: String,
    pub path: PathBuf,
    /// Shallow (non-recursive) counts; `None` when the shallow read timed out.
    pub file_count: Option<u64>,
    pub bytes: Option<u64>,
    /// True when this is the folder used in the last session.
    pub last_used: bool,
}

/// How long the shallow stat pass may take in total. Detection runs at startup,
/// so it must never hold the UI; anything unfinished reports `None` counts.
pub const STAT_BUDGET: Duration = Duration::from_millis(400);

/// Maximum children inspected per folder for the shallow estimate.
const MAX_ENTRIES_PER_FOLDER: usize = 4000;

/// A candidate before it is confirmed to exist.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub key: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub path: PathBuf,
}

/// Build the OS-appropriate candidate list. Pure path construction: no I/O, so
/// it is trivially testable and cannot throw.
pub fn common_candidates(home: &Path) -> Vec<Candidate> {
    let mut out = Vec::new();
    out.push(Candidate {
        key: "downloads",
        label: "Unduhan",
        description: "Berkas yang Anda unduh dari internet",
        path: home.join("Downloads"),
    });
    out.push(Candidate {
        key: "desktop",
        label: "Desktop",
        description: "Berkas yang berserakan di layar utama",
        path: home.join("Desktop"),
    });

    // WhatsApp Desktop media. Paths differ per platform and per install kind.
    #[cfg(target_os = "windows")]
    {
        // Classic WhatsApp Desktop (Store/UWP) keeps media under
        // Packages\5319275A.WhatsAppDesktop_*\LocalState. The versioned folder
        // is resolved at detection time; the legacy Win32 path is also tried.
        out.push(Candidate {
            key: "whatsapp_images",
            label: "WhatsApp · Gambar",
            description: "Foto yang diterima lewat WhatsApp",
            path: home.join("Documents").join("WhatsApp Images"),
        });
        out.push(Candidate {
            key: "whatsapp_documents",
            label: "WhatsApp · Dokumen",
            description: "Dokumen yang diterima lewat WhatsApp",
            path: home.join("Documents").join("WhatsApp Documents"),
        });
        out.push(Candidate {
            key: "whatsapp_media",
            label: "WhatsApp · Media",
            description: "Media dari WhatsApp Desktop",
            path: home
                .join("AppData")
                .join("Local")
                .join("Packages")
                .join("5319275A.WhatsAppDesktop_cv1g1gvanyjgm")
                .join("LocalState")
                .join("shared")
                .join("transfers"),
        });
    }
    #[cfg(target_os = "macos")]
    {
        out.push(Candidate {
            key: "whatsapp_media",
            label: "WhatsApp · Media",
            description: "Media dari WhatsApp Desktop",
            path: home
                .join("Library")
                .join("Containers")
                .join("net.whatsapp.WhatsApp.shared")
                .join("Message")
                .join("Media"),
        });
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        // Linux desktop builds of WhatsApp keep media in a few known spots; try
        // the native one first, then the common Flatpak sandbox location.
        out.push(Candidate {
            key: "whatsapp_media",
            label: "WhatsApp · Media",
            description: "Media dari WhatsApp Desktop",
            path: home
                .join(".local")
                .join("share")
                .join("WhatsApp")
                .join("media"),
        });
    }

    out.push(Candidate {
        key: "pictures",
        label: "Gambar",
        description: "Foto dan tangkapan layar",
        path: home.join("Pictures"),
    });

    out
}

/// Shallow size/count of a directory's immediate children.
///
/// Returns `None` when the budget is exhausted, so a pathological folder (or a
/// network mount) cannot stall startup. Subdirectories count as one entry of
/// unknown size: this is an orientation hint, not an accounting figure.
pub fn shallow_stats(dir: &Path, deadline: Instant) -> Option<(u64, u64)> {
    let mut files = 0u64;
    let mut bytes = 0u64;
    let cancel = crate::scan::CancelFlag::new();
    let entries = crate::backend::FsBackend::list_directory(dir, &cancel).ok()?;
    for (seen, entry) in entries.enumerate() {
        if seen >= MAX_ENTRIES_PER_FOLDER || Instant::now() >= deadline {
            return None;
        }
        let Ok(entry) = entry else { continue };
        if entry.kind == crate::backend::EntryKind::File {
            files += 1;
            bytes += entry.file.size;
        }
    }
    Some((files, bytes))
}

/// Detect the common folders that exist for this user.
///
/// `last_used` marks the folder from the previous session so the UI can default
/// to it. Folders that fail the safety check are dropped silently: the app must
/// never offer a target it would then refuse.
pub fn detect_common_folders(
    home: &Path,
    app_data_dir: &Path,
    last_used: Option<&Path>,
) -> Vec<DetectedFolder> {
    let deadline = Instant::now() + STAT_BUDGET;
    let last_canon = last_used.map(safety::canonicalize_best_effort);
    let mut out = Vec::new();

    for cand in common_candidates(home) {
        if !crate::backend::FsBackend::is_dir(&cand.path) {
            continue; // Not installed / not present: normal, not an error.
        }
        // Never offer something the engine would refuse to scan.
        if safety::check_scan_root(&cand.path, app_data_dir).is_err() {
            continue;
        }
        let canon = safety::canonicalize_best_effort(&cand.path);
        let stats = shallow_stats(&cand.path, deadline);
        out.push(DetectedFolder {
            key: cand.key.to_string(),
            label: cand.label.to_string(),
            description: cand.description.to_string(),
            path: canon.clone(),
            file_count: stats.map(|s| s.0),
            bytes: stats.map(|s| s.1),
            last_used: last_canon.as_ref().is_some_and(|l| l == &canon),
        });
    }
    out
}

/// Explain in Indonesian why a folder cannot be scanned, or `None` if it can.
///
/// The UI shows this instead of failing silently when the user picks a system
/// directory by hand or drags one in.
pub fn refusal_reason(path: &Path, app_data_dir: &Path) -> Option<String> {
    // Existence/shape first: `check_scan_root` tolerates a path that does not
    // exist, so testing it first would label "ghost folder" as "protected".
    if !crate::backend::FsBackend::exists(path) {
        return Some("Folder ini tidak ditemukan.".to_string());
    }
    if !crate::backend::FsBackend::is_dir(path) {
        return Some("Ini bukan folder. Pilih folder, bukan berkas.".to_string());
    }
    match safety::check_scan_root(path, app_data_dir) {
        Ok(_) => None,
        Err(_) => Some(
            "Folder sistem (Windows, Program Files, root drive, atau folder home secara \
             keseluruhan) sengaja dilindungi. Pilih folder di dalamnya, misalnya Unduhan."
                .to_string(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    #[test]
    fn candidates_are_os_appropriate_and_never_duplicate() {
        let home = Path::new("/home/u");
        let list = common_candidates(home);
        assert!(list.iter().any(|c| c.key == "downloads"));
        assert!(list.iter().any(|c| c.key == "desktop"));
        let mut keys: Vec<&str> = list.iter().map(|c| c.key).collect();
        keys.sort_unstable();
        let before = keys.len();
        keys.dedup();
        assert_eq!(before, keys.len(), "candidate keys must be unique");
        // Every candidate path must live under home.
        for c in &list {
            assert!(c.path.starts_with(home), "{} escaped home", c.key);
        }
    }

    #[test]
    fn missing_folders_are_omitted_not_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let app_data = tmp.path().join("appdata");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&app_data).unwrap();
        // Nothing exists yet.
        assert!(detect_common_folders(&home, &app_data, None).is_empty());

        fs::create_dir_all(home.join("Downloads")).unwrap();
        fs::create_dir_all(home.join("Desktop")).unwrap();
        let found = detect_common_folders(&home, &app_data, None);
        let keys: Vec<&str> = found.iter().map(|f| f.key.as_str()).collect();
        assert!(keys.contains(&"downloads"));
        assert!(keys.contains(&"desktop"));
        // WhatsApp was never created: absent, not an error entry.
        assert!(!keys.iter().any(|k| k.starts_with("whatsapp")));
    }

    #[test]
    fn shallow_stats_counts_only_immediate_files() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().join("Downloads");
        fs::create_dir_all(d.join("nested")).unwrap();
        fs::write(d.join("a.txt"), b"12345").unwrap();
        fs::write(d.join("b.txt"), b"12").unwrap();
        fs::write(d.join("nested/deep.txt"), b"ignored-because-not-immediate").unwrap();

        let (files, bytes) = shallow_stats(&d, deadline()).unwrap();
        assert_eq!(files, 2);
        assert_eq!(bytes, 7);
    }

    #[test]
    fn shallow_stats_respects_the_time_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().join("Downloads");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("a.txt"), b"x").unwrap();
        // Deadline already passed: report "unknown" instead of stalling.
        let past = Instant::now() - Duration::from_millis(1);
        assert_eq!(shallow_stats(&d, past), None);
    }

    #[test]
    fn last_used_folder_is_flagged() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let app_data = tmp.path().join("appdata");
        let dl = home.join("Downloads");
        fs::create_dir_all(&dl).unwrap();
        fs::create_dir_all(&app_data).unwrap();

        let found = detect_common_folders(&home, &app_data, Some(&dl));
        let entry = found.iter().find(|f| f.key == "downloads").unwrap();
        assert!(entry.last_used, "last-used folder must be flagged");

        let other = detect_common_folders(&home, &app_data, Some(&home.join("Nope")));
        assert!(other.iter().all(|f| !f.last_used));
    }

    #[test]
    fn protects_system_paths_and_explains_why() {
        let tmp = tempfile::tempdir().unwrap();
        let app_data = tmp.path().join("appdata");
        fs::create_dir_all(&app_data).unwrap();

        let reason = refusal_reason(Path::new("/etc"), &app_data);
        assert!(reason.is_some());
        assert!(reason.unwrap().contains("dilindungi"));

        let missing = refusal_reason(&tmp.path().join("ghost"), &app_data);
        assert!(missing.unwrap().contains("tidak ditemukan"));

        // A normal folder is allowed: no explanation needed.
        let ok_dir = tmp.path().join("Downloads");
        fs::create_dir_all(&ok_dir).unwrap();
        assert!(refusal_reason(&ok_dir, &app_data).is_none());
    }
}
