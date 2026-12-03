//! Opt-in, bounded review of catalog files and recorded symlinks. Never actions.
use std::collections::VecDeque;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::backend::{BackendEntry, EntryKind, FileBackend};
use crate::catalog::{PlanStore, PAGE_SIZE};
use crate::rules::Exclusions;
use crate::scan::{CancelFlag, FileEntry};
use crate::source::SourceId;
use crate::Result;

const MAX_ENTRIES: usize = 20_000;
const MAX_FINDINGS: usize = 2_048;
const MAX_HOPS: usize = 40;
const MAX_COMPONENTS: usize = 4_096;
const HEADER_BYTES: usize = 64;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiagnosticsConfig {
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticsSummary {
    pub enabled: bool,
    pub checked: usize,
    pub skipped: usize,
    pub findings: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticKind {
    BrokenSymlink,
    UnresolvedSymlink,
    FilenameControl,
    FilenameReserved,
    FilenameCharacters,
    FilenameTrailing,
    FilenameLength,
    SignatureMismatch,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticFinding {
    pub id: i64,
    pub path: PathBuf,
    pub kind: DiagnosticKind,
    pub expected: Option<String>,
    pub detected: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiagnosticsPage {
    pub items: Vec<DiagnosticFinding>,
    pub next: Option<i64>,
    pub total: usize,
}

fn has_results(store: &PlanStore) -> Result<bool> {
    Ok(store.connection().query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='diagnostic_findings')",
        [],
        |row| row.get(0),
    )?)
}

fn check_cancel(cancel: &CancelFlag) -> Result<()> {
    if cancel.is_cancelled() {
        Err(io::Error::new(io::ErrorKind::Interrupted, "diagnostics cancelled").into())
    } else {
        Ok(())
    }
}

impl PlanStore {
    pub fn diagnose<B: FileBackend>(
        &self,
        backend: &B,
        config: &DiagnosticsConfig,
        exclusions: &Exclusions,
        cancel: &CancelFlag,
    ) -> Result<DiagnosticsSummary> {
        // Clearing precedes the transaction, so errors cannot revive an old review.
        if has_results(self)? {
            self.connection()
                .execute("DELETE FROM diagnostic_findings", [])?;
        }
        if !config.enabled {
            return Ok(DiagnosticsSummary::default());
        }
        check_cancel(cancel)?;
        let conn = self.connection();
        let plan_id: String = conn.query_row(
            "SELECT plan_id FROM scan_state WHERE id=1 AND phase='ready'",
            [],
            |row| row.get(0),
        )?;
        let roots = self.roots()?.into_iter().map(scope_owned).collect();
        // Reuse scanner normalization only for explicit user exclusion settings,
        // never for a derived link target. Off returns before this preparation.
        let folders = exclusions.folders().into_iter().map(scope_owned).collect();
        let scope = Scope {
            roots,
            exclusions,
            folders,
        };
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS diagnostic_findings (
               id INTEGER PRIMARY KEY AUTOINCREMENT, plan_id TEXT NOT NULL,
               path TEXT NOT NULL, kind TEXT NOT NULL, expected TEXT, detected TEXT);
             CREATE INDEX IF NOT EXISTS diagnostic_plan ON diagnostic_findings(plan_id,id);",
        )?;
        let tx = conn.unchecked_transaction()?;
        let mut summary = DiagnosticsSummary {
            enabled: true,
            ..Default::default()
        };
        // One bounded query over the existing catalog, not another tree walk.
        // Symlinks remain exclusively in scan_issues, never scan_entries/actions.
        let mut statement = tx.prepare_cached(
            "SELECT path,file,backend,0 AS symlink,id FROM scan_entries
             UNION ALL SELECT path,NULL,NULL,1,id FROM scan_issues WHERE kind='symlink'
             ORDER BY symlink,id LIMIT ?1",
        )?;
        let mut rows = statement.query([MAX_ENTRIES + 1])?;
        while let Some(row) = rows.next()? {
            check_cancel(cancel)?;
            if summary.checked + summary.skipped == MAX_ENTRIES {
                summary.truncated = true;
                break;
            }
            let is_link: bool = row.get(3)?;
            let path: PathBuf = if is_link {
                PathBuf::from(row.get::<_, String>(0)?)
            } else {
                let file: FileEntry = serde_json::from_str(&row.get::<_, String>(1)?)?;
                file.path
            };
            let mut findings = Vec::new();
            let checked = if is_link {
                inspect_link(backend, &scope, &path, cancel, &mut findings)?
            } else {
                let recorded: BackendEntry = serde_json::from_str(&row.get::<_, String>(2)?)?;
                inspect_file(backend, &scope, &recorded, cancel, &mut findings)?
            };
            if checked {
                summary.checked += 1;
            } else {
                summary.skipped += 1;
            }
            for (kind, expected, detected) in findings {
                if summary.findings == MAX_FINDINGS {
                    summary.truncated = true;
                    break;
                }
                tx.execute(
                    "INSERT INTO diagnostic_findings(plan_id,path,kind,expected,detected) VALUES(?1,?2,?3,?4,?5)",
                    params![plan_id, serde_json::to_string(&path)?, serde_json::to_string(&kind)?, expected, detected],
                )?;
                summary.findings += 1;
            }
            if summary.truncated {
                break;
            }
        }
        check_cancel(cancel)?;
        drop(rows);
        drop(statement);
        tx.commit()?;
        Ok(summary)
    }

    pub fn diagnostics_page(&self, after: i64, limit: usize) -> Result<DiagnosticsPage> {
        if !has_results(self)? {
            return Ok(DiagnosticsPage::default());
        }
        let conn = self.connection();
        let total = conn.query_row(
            "SELECT count(*) FROM diagnostic_findings d JOIN scan_state s ON s.id=1 AND s.plan_id=d.plan_id",
            [], |row| row.get(0),
        )?;
        let mut statement = conn.prepare_cached(
            "SELECT d.id,d.path,d.kind,d.expected,d.detected FROM diagnostic_findings d
             JOIN scan_state s ON s.id=1 AND s.plan_id=d.plan_id
             WHERE d.id>?1 ORDER BY d.id LIMIT ?2",
        )?;
        let rows = statement.query_map(params![after, limit.clamp(1, PAGE_SIZE)], |row| {
            Ok((
                row.get(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?;
        let mut items = Vec::new();
        for row in rows {
            let (id, path, kind, expected, detected) = row?;
            items.push(DiagnosticFinding {
                id,
                path: serde_json::from_str(&path)?,
                kind: serde_json::from_str(&kind)?,
                expected,
                detected,
            });
        }
        let last = items.last().map_or(after, |item| item.id);
        let more: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM diagnostic_findings d JOIN scan_state s ON s.id=1 AND s.plan_id=d.plan_id WHERE d.id>?1)",
            [last], |row| row.get(0),
        )?;
        Ok(DiagnosticsPage {
            items,
            next: more.then_some(last),
            total,
        })
    }
}

type Finding = (DiagnosticKind, Option<String>, Option<String>);

// Windows canonical scan roots may use verbatim drive/UNC prefixes while
// read_link returns ordinary absolute paths. Compare equivalent prefixes
// lexically without opening or canonicalizing a target.
fn scope_owned(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        scope_path(&path).into_owned()
    }
    #[cfg(not(windows))]
    {
        path
    }
}

fn scope_path(path: &Path) -> std::borrow::Cow<'_, Path> {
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

struct Scope<'a> {
    roots: Vec<PathBuf>,
    exclusions: &'a Exclusions,
    folders: Vec<PathBuf>,
}

impl Scope<'_> {
    fn allows(&self, path: &Path) -> bool {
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

    fn ancestor(&self, path: &Path) -> bool {
        let path = scope_path(path);
        self.roots.iter().any(|root| root.starts_with(&path))
    }
}

fn same_entry(left: &BackendEntry, right: &BackendEntry) -> bool {
    left.kind == right.kind
        && left.source == right.source
        && left.file == right.file
        && left.generation == right.generation
        && left.provider_version == right.provider_version
}

// Check all ancestors before accessing a catalog source. A symlink replacing a
// scanned directory is not permission to open/probe its descendants.
fn source_metadata<B: FileBackend>(
    backend: &B,
    scope: &Scope<'_>,
    path: &Path,
    cancel: &CancelFlag,
) -> Result<Option<BackendEntry>> {
    if !path.is_absolute() || !scope.allows(path) {
        return Ok(None);
    }
    let mut prefix = PathBuf::new();
    let mut result = None;
    for (index, component) in path.components().enumerate() {
        check_cancel(cancel)?;
        if index == MAX_COMPONENTS {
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
        result = Some(entry);
    }
    Ok(result)
}

fn inspect_file<B: FileBackend>(
    backend: &B,
    scope: &Scope<'_>,
    recorded: &BackendEntry,
    cancel: &CancelFlag,
    findings: &mut Vec<Finding>,
) -> Result<bool> {
    let path = &recorded.file.path;
    let Some(before) = source_metadata(backend, scope, path, cancel)? else {
        return Ok(false);
    };
    if before.kind != EntryKind::File || !same_entry(recorded, &before) {
        return Ok(false);
    }
    check_cancel(cancel)?;
    let header = read_header(backend, &recorded.source, cancel)?;
    check_cancel(cancel)?;
    let Some(after) = source_metadata(backend, scope, path, cancel)? else {
        return Ok(false);
    };
    if !same_entry(&before, &after) {
        return Ok(false);
    }
    filename_findings(path, findings);
    let Some((header, length)) = header else {
        return Ok(false);
    };
    if let Some(format) = signature(&header[..length]) {
        if let Some(extension) = path.extension().and_then(|value| value.to_str()) {
            if !extension.is_empty()
                && !format
                    .extensions
                    .iter()
                    .any(|alias| extension.eq_ignore_ascii_case(alias))
            {
                findings.push((
                    DiagnosticKind::SignatureMismatch,
                    Some(extension.chars().take(32).collect()),
                    Some(format.label.into()),
                ));
            }
        }
    }
    Ok(true)
}

fn read_header<B: FileBackend>(
    backend: &B,
    source: &SourceId,
    cancel: &CancelFlag,
) -> Result<Option<([u8; HEADER_BYTES], usize)>> {
    let Ok(mut reader) = backend.open_read(source) else {
        return Ok(None);
    };
    let mut header = [0; HEADER_BYTES];
    let mut length = 0;
    while length < header.len() {
        check_cancel(cancel)?;
        match reader.read(&mut header[length..]) {
            Ok(0) => break,
            Ok(count) => length += count,
            Err(_) => {
                check_cancel(cancel)?;
                return Ok(None);
            }
        }
    }
    check_cancel(cancel)?;
    Ok(Some((header, length)))
}

fn inspect_link<B: FileBackend>(
    backend: &B,
    scope: &Scope<'_>,
    path: &Path,
    cancel: &CancelFlag,
    findings: &mut Vec<Finding>,
) -> Result<bool> {
    let Some(before) = source_metadata(backend, scope, path, cancel)? else {
        return Ok(false);
    };
    if before.kind != EntryKind::Symlink {
        return Ok(false);
    }
    let resolution = resolve_link(backend, scope, path, cancel)?;
    check_cancel(cancel)?;
    let Some(after) = source_metadata(backend, scope, path, cancel)? else {
        return Ok(false);
    };
    if !same_entry(&before, &after) {
        return Ok(false);
    }
    filename_findings(path, findings);
    match resolution {
        Resolution::Valid => Ok(true),
        Resolution::Broken => {
            findings.push((DiagnosticKind::BrokenSymlink, None, None));
            Ok(true)
        }
        Resolution::Unknown => {
            findings.push((DiagnosticKind::UnresolvedSymlink, None, None));
            Ok(false)
        }
    }
}

#[derive(Clone, Copy)]
enum Resolution {
    Valid,
    Broken,
    Unknown,
}

// Resolve components explicitly. Never metadata("symlink-parent/child"), never
// canonicalize, list, or open a target. Every redirected path must remain within
// reviewed roots. Before/after observations detect source/chain replacement;
// this read-only API cannot provide an atomic snapshot against concurrent edits.
fn resolve_link<B: FileBackend>(
    backend: &B,
    scope: &Scope<'_>,
    path: &Path,
    cancel: &CancelFlag,
) -> Result<Resolution> {
    let mut pending: VecDeque<_> = path
        .components()
        .map(|part| part.as_os_str().to_os_string())
        .collect();
    let mut prefix = PathBuf::new();
    let mut hops = 0;
    let mut observations = Vec::new();
    let mut resolution = Resolution::Valid;
    let mut components = 0;
    while let Some(part) = pending.pop_front() {
        check_cancel(cancel)?;
        components += 1;
        if components > MAX_COMPONENTS {
            resolution = Resolution::Unknown;
            break;
        }
        if part == ".." {
            prefix.pop();
            continue;
        }
        prefix.push(part);
        if !prefix.is_absolute() {
            continue;
        }
        if !scope.allows(&prefix) && !scope.ancestor(&prefix) {
            resolution = Resolution::Unknown;
            break;
        }
        let entry = match backend.metadata(&SourceId::from(prefix.clone())) {
            Ok(entry) => entry,
            Err(error) => {
                resolution = match error.kind() {
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => Resolution::Broken,
                    _ => Resolution::Unknown,
                };
                break;
            }
        };
        if entry.kind == EntryKind::Symlink {
            // Ancestors above the selected root may not redirect probes.
            if !scope.allows(&prefix) || hops == MAX_HOPS {
                resolution = Resolution::Unknown;
                break;
            }
            hops += 1;
            let target = match backend.read_link(&entry.source) {
                Ok(target) => target,
                Err(_) => {
                    resolution = Resolution::Unknown;
                    break;
                }
            };
            check_cancel(cancel)?;
            let redirected = if target.is_absolute() {
                target
            } else {
                prefix.parent().unwrap_or(Path::new("")).join(target)
            };
            // Do not erase .. before resolving: link/.. must observe the link.
            if !scope.allows(&crate::safety::normalize(&redirected)) {
                resolution = Resolution::Unknown;
                break;
            }
            let mut replacement: VecDeque<_> = redirected
                .components()
                .map(|part| part.as_os_str().to_os_string())
                .collect();
            replacement.append(&mut pending);
            pending = replacement;
            prefix.clear();
            observations.push(entry);
        } else if !pending.is_empty() && entry.kind != EntryKind::Directory {
            resolution = Resolution::Broken;
            break;
        }
    }
    // Recheck through safe ancestor inspection, not an implicitly followed path.
    for before in observations {
        let Some(after) = source_metadata(backend, scope, &before.file.path, cancel)? else {
            return Ok(Resolution::Unknown);
        };
        if !same_entry(&before, &after) {
            return Ok(Resolution::Unknown);
        }
    }
    Ok(resolution)
}

fn filename_findings(path: &Path, findings: &mut Vec<Finding>) {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    let mut add = |kind| findings.push((kind, None, None));
    if name.chars().any(|ch| ch.is_control() || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')) {
        add(DiagnosticKind::FilenameControl);
    }
    let basename = name.split('.').next().unwrap_or("").trim_end_matches(' ');
    if ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"]
        .iter()
        .any(|device| basename.eq_ignore_ascii_case(device))
        || ["COM", "LPT"].iter().any(|prefix| {
            basename
                .get(..3)
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
                && basename.get(3..).is_some_and(|tail| {
                    matches!(
                        tail,
                        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                    )
                })
        })
    {
        add(DiagnosticKind::FilenameReserved);
    }
    if name
        .chars()
        .any(|ch| matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
    {
        add(DiagnosticKind::FilenameCharacters);
    }
    if name.ends_with(['.', ' ']) {
        add(DiagnosticKind::FilenameTrailing);
    }
    if name.encode_utf16().take(256).count() > 255 {
        add(DiagnosticKind::FilenameLength);
    }
}

struct Format {
    label: &'static str,
    extensions: &'static [&'static str],
}

fn signature(header: &[u8]) -> Option<Format> {
    let (label, extensions): (&str, &[&str]) = if header.starts_with(&[0xff, 0xd8, 0xff]) {
        ("JPEG", &["jpg", "jpeg", "jpe", "jfif"])
    } else if header.starts_with(b"\x89PNG\r\n\x1a\n") {
        ("PNG", &["png", "apng"])
    } else if header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a") {
        ("GIF", &["gif"])
    } else if header.len() >= 12 && &header[..4] == b"RIFF" && &header[8..12] == b"WEBP" {
        ("WebP", &["webp"])
    } else if header.len() >= 8
        && header.starts_with(b"%PDF-")
        && header[5].is_ascii_digit()
        && header[6] == b'.'
        && header[7].is_ascii_digit()
    {
        ("PDF", &["pdf"])
    } else if header.starts_with(b"PK\x03\x04")
        || header.starts_with(b"PK\x05\x06")
        || header.starts_with(b"PK\x07\x08")
    {
        (
            "ZIP",
            &[
                "zip", "zipx", "docx", "docm", "dotx", "dotm", "xlsx", "xlsm", "xlsb", "xltx",
                "xltm", "xlam", "pptx", "pptm", "potx", "potm", "ppsx", "ppsm", "ppam", "sldx",
                "sldm", "apk", "aab", "apks", "xapk", "jar", "war", "ear", "epub", "odt", "ods",
                "odp", "odg", "ott", "ots", "otp", "pages", "numbers", "key", "kmz", "cbz", "vsdx",
                "nupkg",
            ],
        )
    } else if header.len() >= 10 && header.starts_with(b"\x1f\x8b\x08") && header[3] & 0xe0 == 0 {
        ("GZIP", &["gz", "gzip", "tgz", "svgz"])
    } else if header.starts_with(b"7z\xbc\xaf\x27\x1c") {
        ("7z", &["7z"])
    } else if header.starts_with(b"Rar!\x1a\x07\x00") || header.starts_with(b"Rar!\x1a\x07\x01\x00")
    {
        ("RAR", &["rar", "cbr"])
    } else if header.len() >= 64 && header.starts_with(b"MZ") {
        (
            "MZ",
            &[
                "exe", "dll", "sys", "ocx", "scr", "cpl", "drv", "efi", "com",
            ],
        )
    } else if header.len() >= 16
        && header.starts_with(b"\x7fELF")
        && matches!(header[4], 1 | 2)
        && matches!(header[5], 1 | 2)
        && header[6] == 1
    {
        ("ELF", &["elf", "so", "o", "bin", "out", "ko"])
    } else if header.starts_with(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1") {
        (
            "OLE",
            &[
                "doc", "dot", "xls", "xlt", "xla", "ppt", "pot", "pps", "msg", "msi", "msp", "mst",
                "vsd", "pub", "ole",
            ],
        )
    } else if header.starts_with(b"II\x2a\x00")
        || header.starts_with(b"MM\x00\x2a")
        || header.starts_with(b"II\x2b\x00\x08\x00\x00\x00")
        || header.starts_with(b"MM\x00\x2b\x00\x08\x00\x00")
    {
        (
            "TIFF",
            &["tif", "tiff", "dng", "nef", "cr2", "arw", "orf", "rw2"],
        )
    } else if header.len() >= 12 && &header[..4] == b"RIFF" && &header[8..12] == b"WAVE" {
        ("WAV", &["wav", "wave"])
    } else if header.len() >= 12 && &header[..4] == b"RIFF" && &header[8..12] == b"AVI " {
        ("AVI", &["avi"])
    } else if header.starts_with(b"fLaC") {
        ("FLAC", &["flac"])
    } else if header.len() >= 27 && header.starts_with(b"OggS\x00") {
        ("Ogg", &["ogg", "oga", "ogv", "ogx", "opus", "spx"])
    } else if header.len() >= 10
        && header.starts_with(b"ID3")
        && matches!(header[3], 2..=4)
        && header[4] != 0xff
        && header[6..10].iter().all(|byte| byte & 0x80 == 0)
    {
        ("ID3", &["mp3", "aac", "aif", "aiff", "wav", "flac", "ogg"])
    } else {
        return None;
    };
    Some(Format { label, extensions })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filenames_warn_without_normalizing_or_overmatching_devices() {
        for (name, kind) in [
            ("report\u{202e}txt", DiagnosticKind::FilenameControl),
            ("a\u{0085}b", DiagnosticKind::FilenameControl),
            ("a\nb", DiagnosticKind::FilenameControl),
            ("con.txt", DiagnosticKind::FilenameReserved),
            ("Lpt².log", DiagnosticKind::FilenameReserved),
            ("a?b", DiagnosticKind::FilenameCharacters),
            ("a.", DiagnosticKind::FilenameTrailing),
            ("a ", DiagnosticKind::FilenameTrailing),
        ] {
            let mut findings = Vec::new();
            filename_findings(Path::new(name), &mut findings);
            assert!(findings.iter().any(|item| item.0 == kind), "{name:?}");
        }
        for name in ["COM0", "COM10.txt", "LPT0", "console.txt", "ordinary.txt"] {
            let mut findings = Vec::new();
            filename_findings(Path::new(name), &mut findings);
            assert!(findings.is_empty(), "{name}");
        }
        let mut findings = Vec::new();
        filename_findings(Path::new(&"😀".repeat(128)), &mut findings);
        assert_eq!(findings[0].0, DiagnosticKind::FilenameLength);
        findings.clear();
        filename_findings(Path::new(&"a".repeat(255)), &mut findings);
        assert!(findings.is_empty());
    }

    #[test]
    fn unknown_and_incomplete_signatures_make_no_claim() {
        for header in [
            b"".as_slice(),
            b"unknown",
            b"\x89PNG",
            b"%PDF-",
            b"RIFF1234WEB",
            b"MZ",
            b"ID3",
            b"PK\x03",
            b"OggS\x00",
        ] {
            assert!(signature(header).is_none(), "{header:?}");
        }
    }
}

#[cfg(all(test, windows))]
#[test]
fn equivalent_windows_drive_prefixes_keep_absolute_targets_in_scope() {
    let exclusions = Exclusions::default();
    let scope = Scope {
        roots: vec![scope_owned(PathBuf::from(r"\\?\c:\Users\Example\Review"))],
        exclusions: &exclusions,
        folders: Vec::new(),
    };
    assert!(scope.allows(Path::new(r"C:\Users\Example\Review\target.txt")));
    assert!(scope.allows(Path::new(r"\\?\C:\Users\Example\Review\target.txt")));
    assert!(!scope.allows(Path::new(r"C:\Users\Example\Outside\target.txt")));
}
