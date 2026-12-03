use std::collections::HashSet;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use tidyr_core::backend::{
    BackendCapabilities, BackendDestination, BackendEntry, FileBackend, FsBackend, ListingRoot,
    MutationSource, QuarantineReceipt, QuarantineTarget,
};
use tidyr_core::catalog::{PlanStore, PAGE_SIZE};
use tidyr_core::diagnostics::{
    DiagnosticFinding, DiagnosticKind, DiagnosticsConfig, DiagnosticsSummary,
};
use tidyr_core::keeper::KeeperConfig;
use tidyr_core::rules::{ExclusionRule, Exclusions, OrganizeMode, RulesConfig};
use tidyr_core::scan::{CancelFlag, ScanProgress};
use tidyr_core::source::{ContentReader, SourceId};

struct Fixture {
    dir: tempfile::TempDir,
    root: PathBuf,
    store: PlanStore,
}
impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("files");
        std::fs::create_dir(&root).unwrap();
        let store = PlanStore::open(&dir.path().join("cache.db")).unwrap();
        Self { dir, root, store }
    }
    fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.root.join(name), bytes).unwrap();
    }
    fn scan(&self) {
        let source = SourceId::from(self.root.clone());
        let cancel = CancelFlag::new();
        self.store
            .scan(
                &FsBackend,
                ListingRoot::Directory(&source),
                &[],
                &ScanProgress::default(),
                &cancel,
            )
            .unwrap();
        self.store.dedupe(&FsBackend, &cancel, &|_, _| {}).unwrap();
        self.store
            .build_plan(
                &self.root,
                OrganizeMode::ByType,
                &RulesConfig::default(),
                &KeeperConfig::default(),
                1_795_737_600,
                &cancel,
            )
            .unwrap();
    }
    fn detect<B: FileBackend>(&self, backend: &B) -> DiagnosticsSummary {
        self.store
            .diagnose(
                backend,
                &DiagnosticsConfig { enabled: true },
                &Exclusions::default(),
                &CancelFlag::new(),
            )
            .unwrap()
    }
    fn findings(&self) -> Vec<DiagnosticFinding> {
        let mut all = Vec::new();
        let mut after = 0;
        loop {
            let page = self.store.diagnostics_page(after, usize::MAX).unwrap();
            assert!(page.items.len() <= PAGE_SIZE);
            all.extend(page.items);
            match page.next {
                Some(next) => {
                    assert!(next > after);
                    after = next;
                }
                None => return all,
            }
        }
    }
    fn intentions(&self) -> String {
        let conn = self.store.connection();
        let mut values = Vec::new();
        for sql in [
            "SELECT action || ':' || enabled FROM scan_actions ORDER BY seq",
            "SELECT id || ':' || coalesce(keeper,'') FROM scan_groups ORDER BY cursor",
        ] {
            values.extend(
                conn.prepare(sql)
                    .unwrap()
                    .query_map([], |row| row.get::<_, String>(0))
                    .unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .unwrap(),
            );
        }
        values.push(
            serde_json::to_string(
                &self
                    .store
                    .manifest(&self.dir.path().join("cache.db"))
                    .unwrap(),
            )
            .unwrap(),
        );
        values.join("\n")
    }
}

#[derive(Default)]
struct Observed {
    opens: AtomicUsize,
    probes: AtomicUsize,
    links: AtomicUsize,
    bytes: Arc<AtomicUsize>,
    probe_paths: std::sync::Mutex<Vec<PathBuf>>,
    stale_after_open: bool,
    stale_before_open: bool,
    stale_link: bool,
    denied: Option<PathBuf>,
    unsupported_links: bool,
    cancel_read: Option<(usize, CancelFlag)>,
}
struct ObservedRead {
    inner: Box<dyn Read + Send>,
    bytes: Arc<AtomicUsize>,
    cancel: Option<CancelFlag>,
}
impl Read for ObservedRead {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        // Short reads exercise the cancellation and bounded accumulator loop.
        let limit = buffer.len().min(7);
        let count = self.inner.read(&mut buffer[..limit])?;
        self.bytes.fetch_add(count, Ordering::Relaxed);
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        Ok(count)
    }
}
impl ContentReader for Observed {
    fn open_read(&self, source: &SourceId) -> io::Result<Box<dyn Read + Send>> {
        let count = self.opens.fetch_add(1, Ordering::Relaxed) + 1;
        let cancel = self
            .cancel_read
            .as_ref()
            .filter(|(nth, _)| *nth == count)
            .map(|(_, flag)| flag.clone());
        Ok(Box::new(ObservedRead {
            inner: FsBackend.open_read(source)?,
            bytes: self.bytes.clone(),
            cancel,
        }))
    }
}
impl FileBackend for Observed {
    type Entries<'a> = std::iter::Empty<io::Result<BackendEntry>>;
    fn list<'a>(&'a self, _: ListingRoot<'a>, _: &'a CancelFlag) -> io::Result<Self::Entries<'a>> {
        panic!("diagnostics must reuse catalog");
    }
    fn metadata(&self, source: &SourceId) -> io::Result<BackendEntry> {
        self.probes.fetch_add(1, Ordering::Relaxed);
        if let SourceId::Path { path } = source {
            self.probe_paths.lock().unwrap().push(path.clone());
            if self.denied.as_ref() == Some(path) {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
        }
        let mut entry = FsBackend.metadata(source)?;
        if self.stale_before_open
            || (self.stale_after_open && self.opens.load(Ordering::Relaxed) > 0)
            || (self.stale_link && self.links.load(Ordering::Relaxed) > 0)
        {
            entry.file.file_id = Some("changed-identity".into());
        }
        Ok(entry)
    }
    fn read_link(&self, source: &SourceId) -> io::Result<PathBuf> {
        self.links.fetch_add(1, Ordering::Relaxed);
        if self.unsupported_links {
            return Err(io::Error::from(io::ErrorKind::Unsupported));
        }
        FsBackend.read_link(source)
    }
    fn capabilities(&self, _: &BackendEntry) -> BackendCapabilities {
        panic!("review only")
    }
    fn create_dir(&self, _: &BackendDestination) -> io::Result<SourceId> {
        panic!("review only")
    }
    fn create_file(&self, _: &BackendDestination) -> io::Result<(SourceId, Box<dyn Write + Send>)> {
        panic!("review only")
    }
    fn rename(&self, _: MutationSource<'_>, _: &str, _: &CancelFlag) -> io::Result<SourceId> {
        panic!("review only")
    }
    fn move_entry(
        &self,
        _: MutationSource<'_>,
        _: &BackendDestination,
        _: &CancelFlag,
    ) -> io::Result<SourceId> {
        panic!("review only")
    }
    fn copy(&self, _: &SourceId, _: &BackendDestination, _: &CancelFlag) -> io::Result<SourceId> {
        panic!("review only")
    }
    fn quarantine(
        &self,
        _: &[MutationSource<'_>],
        _: QuarantineTarget<'_>,
        _: &CancelFlag,
    ) -> io::Result<QuarantineReceipt> {
        panic!("review only")
    }
    fn restore(
        &self,
        _: &[MutationSource<'_>],
        _: QuarantineTarget<'_>,
        _: &CancelFlag,
    ) -> io::Result<QuarantineReceipt> {
        panic!("review only")
    }
    fn purge(&self, _: &SourceId, _: &SourceId, _: &CancelFlag) -> io::Result<()> {
        panic!("review only")
    }
}

#[test]
fn default_off_has_no_io_no_schema_and_keeps_review_intentions() {
    let fixture = Fixture::new();
    fixture.write("original.txt", b"%PDF-1.7");
    fixture.write("copy.txt", b"%PDF-1.7");
    fixture.scan();
    fixture.store.set_all_enabled(None, false).unwrap();
    let before = fixture.intentions();
    let backend = Observed::default();
    let config: DiagnosticsConfig = serde_json::from_str("{}").unwrap();
    let summary = fixture
        .store
        .diagnose(
            &backend,
            &config,
            &Exclusions::default(),
            &CancelFlag::new(),
        )
        .unwrap();
    assert_eq!(summary, DiagnosticsSummary::default());
    assert_eq!(
        backend.opens.load(Ordering::Relaxed)
            + backend.probes.load(Ordering::Relaxed)
            + backend.links.load(Ordering::Relaxed),
        0
    );
    let tables: usize = fixture
        .store
        .connection()
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name LIKE 'diagnostic_%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tables, 0);
    assert_eq!(fixture.intentions(), before);
    assert_eq!(fixture.store.diagnostics_page(0, 128).unwrap().total, 0);
    assert_eq!(fixture.detect(&backend).findings, 2);
    assert_eq!(fixture.intentions(), before);
    let opens = backend.opens.load(Ordering::Relaxed);
    let probes = backend.probes.load(Ordering::Relaxed);
    fixture
        .store
        .diagnose(
            &backend,
            &config,
            &Exclusions::default(),
            &CancelFlag::new(),
        )
        .unwrap();
    assert_eq!(fixture.findings().len(), 0);
    assert_eq!(backend.opens.load(Ordering::Relaxed), opens);
    assert_eq!(backend.probes.load(Ordering::Relaxed), probes);
}

#[test]
fn positive_headers_accept_aliases_containers_unknown_and_short_inputs() {
    let fixture = Fixture::new();
    let formats: Vec<(&str, Vec<u8>)> = vec![
        ("jpeg", b"\xff\xd8\xff".to_vec()),
        ("png", b"\x89PNG\r\n\x1a\n".to_vec()),
        ("gif", b"GIF89a".to_vec()),
        ("webp", b"RIFF1234WEBP".to_vec()),
        ("pdf", b"%PDF-1.7".to_vec()),
        ("zip", b"PK\x03\x04".to_vec()),
        ("gz", b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x00\x00".to_vec()),
        ("7z", b"7z\xbc\xaf\x27\x1c".to_vec()),
        ("rar", b"Rar!\x1a\x07\x01\x00".to_vec()),
        ("exe", {
            let mut bytes = vec![0; 64];
            bytes[..2].copy_from_slice(b"MZ");
            bytes
        }),
        ("elf", {
            let mut bytes = vec![0; 16];
            bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
            bytes
        }),
        ("doc", b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1".to_vec()),
        ("tiff", b"II\x2a\x00".to_vec()),
        ("wav", b"RIFF1234WAVE".to_vec()),
        ("avi", b"RIFF1234AVI ".to_vec()),
        ("flac", b"fLaC".to_vec()),
        ("ogg", {
            let mut bytes = vec![0; 27];
            bytes[..5].copy_from_slice(b"OggS\x00");
            bytes
        }),
        ("mp3", b"ID3\x04\x00\x00\x00\x00\x00\x00".to_vec()),
    ];
    for (index, (extension, bytes)) in formats.iter().enumerate() {
        fixture.write(&format!("correct-{index}.{extension}"), bytes);
        fixture.write(&format!("wrong-{index}.txt"), bytes);
    }
    for extension in ["docx", "xlsx", "pptx", "apk", "epub", "odt", "jar"] {
        fixture.write(&format!("container.{extension}"), b"PK\x03\x04");
    }
    fixture.write("alias.JPG", b"\xff\xd8\xff");
    fixture.write("alias.tif", b"MM\x00\x2a");
    for (name, bytes) in [
        ("unknown.png", b"not an image".as_slice()),
        ("short.png", b"\x89PNG"),
        ("empty.pdf", b""),
        ("short.exe", b"MZ"),
        ("short.wav", b"RIFF1234WAV"),
        ("no-extension", b"%PDF-1.7"),
    ] {
        fixture.write(name, bytes);
    }
    fixture.scan();
    let summary = fixture.detect(&Observed::default());
    assert_eq!(summary.findings, formats.len());
    assert_eq!(summary.skipped, 0);
    let findings = fixture.findings();
    assert!(findings
        .iter()
        .all(|item| item.kind == DiagnosticKind::SignatureMismatch
            && item.expected.as_deref() == Some("txt")
            && item.detected.is_some()));
    assert!(findings
        .iter()
        .any(|item| item.detected.as_deref() == Some("ZIP")));
    assert!(findings
        .iter()
        .any(|item| item.detected.as_deref() == Some("OLE")));
}

#[test]
fn header_reads_never_exceed_64_bytes_and_stale_files_are_skipped() {
    let fixture = Fixture::new();
    let mut bytes = vec![b'x'; 8192];
    bytes[..8].copy_from_slice(b"%PDF-1.7");
    fixture.write("wrong.txt", &bytes);
    fixture.scan();
    let observed = Observed::default();
    assert_eq!(fixture.detect(&observed).findings, 1);
    assert_eq!(observed.bytes.load(Ordering::Relaxed), 64);
    let changed = Observed {
        stale_before_open: true,
        ..Default::default()
    };
    let summary = fixture.detect(&changed);
    assert_eq!(
        (summary.checked, summary.skipped, summary.findings),
        (0, 1, 0)
    );
    assert_eq!(changed.opens.load(Ordering::Relaxed), 0);
    let changed = Observed {
        stale_after_open: true,
        ..Default::default()
    };
    let summary = fixture.detect(&changed);
    assert_eq!(
        (summary.checked, summary.skipped, summary.findings),
        (0, 1, 0)
    );
    assert!(fixture.findings().is_empty());
}

#[test]
fn cancellation_and_storage_error_clear_old_and_partial_findings() {
    let fixture = Fixture::new();
    fixture.write("one.txt", b"%PDF-1.7");
    fixture.write("two.txt", b"%PDF-1.7");
    fixture.scan();
    assert_eq!(fixture.detect(&FsBackend).findings, 2);
    let cancel = CancelFlag::new();
    let backend = Observed {
        cancel_read: Some((2, cancel.clone())),
        ..Default::default()
    };
    assert!(fixture
        .store
        .diagnose(
            &backend,
            &DiagnosticsConfig { enabled: true },
            &Exclusions::default(),
            &cancel
        )
        .is_err());
    assert!(fixture.findings().is_empty());
    assert_eq!(backend.bytes.load(Ordering::Relaxed), 15);
    assert_eq!(fixture.detect(&FsBackend).findings, 2);
    cancel.cancel();
    assert!(fixture
        .store
        .diagnose(
            &FsBackend,
            &DiagnosticsConfig { enabled: true },
            &Exclusions::default(),
            &cancel
        )
        .is_err());
    assert!(fixture.findings().is_empty());
    fixture.store.connection().execute_batch("CREATE TEMP TRIGGER fail_diagnostics BEFORE INSERT ON diagnostic_findings WHEN (SELECT count(*) FROM diagnostic_findings)>0 BEGIN SELECT RAISE(ABORT,'test storage failure'); END;").unwrap();
    assert!(fixture
        .store
        .diagnose(
            &FsBackend,
            &DiagnosticsConfig { enabled: true },
            &Exclusions::default(),
            &CancelFlag::new()
        )
        .is_err());
    assert!(fixture.findings().is_empty());
}

#[test]
fn pages_are_stable_bounded_and_new_scans_invalidate_old_cursors() {
    let fixture = Fixture::new();
    for index in 0..140 {
        fixture.write(&format!("file-{index}.txt"), b"%PDF-1.7");
    }
    fixture.scan();
    let intentions = fixture.intentions();
    assert_eq!(fixture.detect(&FsBackend).findings, 140);
    let first = fixture.store.diagnostics_page(0, 0).unwrap();
    assert_eq!(first.items.len(), 1);
    assert!(first.next.is_some());
    let all = fixture.findings();
    let ids: HashSet<_> = all.iter().map(|item| item.id).collect();
    assert_eq!(ids.len(), 140);
    let repeated = fixture.store.diagnostics_page(0, 0).unwrap();
    assert_eq!(repeated.items[0].id, first.items[0].id);
    assert_eq!(fixture.intentions(), intentions);
    fixture.scan();
    assert_eq!(fixture.store.diagnostics_page(0, 128).unwrap().total, 0);
    assert!(fixture
        .store
        .diagnostics_page(first.items[0].id, 128)
        .unwrap()
        .items
        .is_empty());
    assert_eq!(fixture.detect(&FsBackend).findings, 140);
    assert!(fixture.store.diagnostics_page(0, 1).unwrap().items[0].id > *ids.iter().max().unwrap());
}

#[cfg(unix)]
mod symlinks {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn real_relative_absolute_valid_dangling_and_nondirectory_links() {
        let fixture = Fixture::new();
        fixture.write("target.txt", b"ordinary");
        std::fs::create_dir(fixture.root.join("nested")).unwrap();
        for (name, target) in [
            ("relative-valid", PathBuf::from("target.txt")),
            ("absolute-valid", fixture.root.join("target.txt")),
            ("relative-dangling", PathBuf::from("missing")),
            ("absolute-dangling", fixture.root.join("missing")),
            ("not-directory", PathBuf::from("target.txt/child")),
            ("nested/up-valid", PathBuf::from("../target.txt")),
            ("chain", PathBuf::from("relative-valid")),
        ] {
            symlink(target, fixture.root.join(name)).unwrap();
        }
        fixture.scan();
        let before = fixture.intentions();
        let summary = fixture.detect(&Observed::default());
        assert_eq!(
            (summary.checked, summary.skipped, summary.findings),
            (8, 0, 3)
        );
        assert!(fixture
            .findings()
            .iter()
            .all(|item| item.kind == DiagnosticKind::BrokenSymlink));
        assert_eq!(fixture.intentions(), before);
        let entries: usize = fixture
            .store
            .connection()
            .query_row("SELECT count(*) FROM scan_entries", [], |row| row.get(0))
            .unwrap();
        assert_eq!(entries, 1);
    }

    #[test]
    fn cycles_outside_scope_unsupported_permission_and_exclusions_are_unknown() {
        let fixture = Fixture::new();
        fixture.write("target.txt", b"ordinary");
        symlink("cycle-b", fixture.root.join("cycle-a")).unwrap();
        symlink("cycle-a", fixture.root.join("cycle-b")).unwrap();
        symlink(
            fixture.dir.path().join("outside-missing"),
            fixture.root.join("outside"),
        )
        .unwrap();
        symlink("denied", fixture.root.join("permission")).unwrap();
        symlink("excluded", fixture.root.join("exclusion")).unwrap();
        fixture.scan();
        let backend = Observed {
            denied: Some(fixture.root.join("denied")),
            ..Default::default()
        };
        let exclusions = Exclusions {
            rules: vec![ExclusionRule::Folder {
                path: fixture.root.join("excluded"),
            }],
        };
        let summary = fixture
            .store
            .diagnose(
                &backend,
                &DiagnosticsConfig { enabled: true },
                &exclusions,
                &CancelFlag::new(),
            )
            .unwrap();
        assert_eq!(
            (summary.checked, summary.skipped, summary.findings),
            (1, 5, 5)
        );
        assert!(fixture
            .findings()
            .iter()
            .all(|item| item.kind == DiagnosticKind::UnresolvedSymlink));
        let probes = backend.probe_paths.lock().unwrap();
        assert!(!probes.contains(&fixture.dir.path().join("outside-missing")));
        assert!(!probes.contains(&fixture.root.join("excluded")));
        drop(probes);
        let backend = Observed {
            unsupported_links: true,
            ..Default::default()
        };
        assert_eq!(fixture.detect(&backend).skipped, 5);
        assert!(fixture
            .findings()
            .iter()
            .all(|item| item.kind == DiagnosticKind::UnresolvedSymlink));
    }

    #[test]
    fn replaced_symlink_ancestors_never_probe_or_open_outside_the_root() {
        let fixture = Fixture::new();
        let parent = fixture.root.join("parent");
        std::fs::create_dir(&parent).unwrap();
        std::fs::write(parent.join("file.txt"), b"%PDF-1.7").unwrap();
        symlink("missing", parent.join("link")).unwrap();
        let outside = fixture.dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("file.txt"), b"%PDF-1.7").unwrap();
        symlink("missing", outside.join("link")).unwrap();
        symlink("parent/missing", fixture.root.join("through-parent")).unwrap();
        fixture.scan();
        std::fs::rename(&parent, fixture.root.join("moved-parent")).unwrap();
        symlink(&outside, &parent).unwrap();
        let backend = Observed::default();
        let summary = fixture.detect(&backend);
        assert_eq!(summary.findings, 1);
        assert_eq!(
            fixture.findings()[0].kind,
            DiagnosticKind::UnresolvedSymlink
        );
        assert_eq!(backend.opens.load(Ordering::Relaxed), 0);
        for path in backend.probe_paths.lock().unwrap().iter() {
            assert!(!path.starts_with(&outside));
            assert!(path == &parent || !path.starts_with(&parent));
        }
    }

    #[test]
    fn changed_link_identity_is_skipped_without_a_broken_claim() {
        let fixture = Fixture::new();
        symlink("missing", fixture.root.join("link")).unwrap();
        fixture.scan();
        let summary = fixture.detect(&Observed {
            stale_link: true,
            ..Default::default()
        });
        assert_eq!(
            (summary.checked, summary.skipped, summary.findings),
            (0, 1, 0)
        );
    }

    #[test]
    fn filename_warnings_and_finding_cap_are_visible_without_action_changes() {
        let fixture = Fixture::new();
        for index in 0..515 {
            fixture.write(&format!("CON.{index}\u{202e}? "), b"unknown");
        }
        fixture.scan();
        let before = fixture.intentions();
        let summary = fixture.detect(&FsBackend);
        assert_eq!(summary.findings, 2048);
        assert!(summary.truncated);
        let findings = fixture.findings();
        assert_eq!(
            findings
                .iter()
                .map(|item| item.id)
                .collect::<HashSet<_>>()
                .len(),
            2048
        );
        for kind in [
            DiagnosticKind::FilenameReserved,
            DiagnosticKind::FilenameControl,
            DiagnosticKind::FilenameCharacters,
            DiagnosticKind::FilenameTrailing,
        ] {
            assert!(findings.iter().any(|item| item.kind == kind));
        }
        assert_eq!(fixture.intentions(), before);
    }
}

#[test]
fn inspected_catalog_entry_budget_is_20000_and_reports_truncation() {
    let fixture = Fixture::new();
    fixture.scan();
    // Large persisted issue catalog, generated in SQLite rather than creating
    // twenty thousand files. All paths are stale and must never be opened.
    let missing = fixture.root.join("vanished");
    fixture.store.connection().execute("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<20001) INSERT INTO scan_issues(kind,path,reason) SELECT 'symlink',?1,'never followed' FROM n", [missing.to_str().unwrap()]).unwrap();
    let backend = Observed::default();
    let summary = fixture.detect(&backend);
    assert_eq!(
        (summary.checked, summary.skipped, summary.findings),
        (0, 20000, 0)
    );
    assert!(summary.truncated);
    assert_eq!(backend.opens.load(Ordering::Relaxed), 0);
}

#[cfg(unix)]
#[test]
fn symlink_hop_budget_allows_40_but_does_not_claim_41_is_broken() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    fixture.write("target.txt", b"ordinary");
    for index in 0..41 {
        let target = if index == 40 {
            "target.txt".to_string()
        } else {
            format!("link-{}", index + 1)
        };
        symlink(target, fixture.root.join(format!("link-{index}"))).unwrap();
    }
    fixture.scan();
    let summary = fixture.detect(&FsBackend);
    assert_eq!(
        (summary.checked, summary.skipped, summary.findings),
        (41, 1, 1)
    );
    let findings = fixture.findings();
    assert_eq!(findings[0].kind, DiagnosticKind::UnresolvedSymlink);
    assert_eq!(findings[0].path, fixture.root.join("link-0"));
}

#[cfg(unix)]
#[test]
fn link_target_globs_and_second_reviewed_roots_are_respected() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    let second = fixture.dir.path().join("second");
    std::fs::create_dir(&second).unwrap();
    std::fs::write(second.join("target.txt"), b"ordinary").unwrap();
    symlink(second.join("target.txt"), fixture.root.join("other-root")).unwrap();
    symlink("hidden.tmp", fixture.root.join("glob-excluded")).unwrap();
    let cancel = CancelFlag::new();
    fixture
        .store
        .scan_roots(
            &FsBackend,
            &[SourceId::from(fixture.root.clone()), SourceId::from(second)],
            &ScanProgress::default(),
            &cancel,
        )
        .unwrap();
    fixture
        .store
        .dedupe(&FsBackend, &cancel, &|_, _| {})
        .unwrap();
    fixture
        .store
        .build_plan(
            &fixture.root,
            OrganizeMode::ByType,
            &RulesConfig::default(),
            &KeeperConfig::default(),
            1_795_737_600,
            &cancel,
        )
        .unwrap();
    let backend = Observed::default();
    let exclusions = Exclusions {
        rules: vec![ExclusionRule::Glob {
            pattern: "*.tmp".into(),
        }],
    };
    let summary = fixture
        .store
        .diagnose(
            &backend,
            &DiagnosticsConfig { enabled: true },
            &exclusions,
            &cancel,
        )
        .unwrap();
    assert_eq!(
        (summary.checked, summary.skipped, summary.findings),
        (2, 1, 1)
    );
    assert_eq!(
        fixture.findings()[0].path,
        fixture.root.join("glob-excluded")
    );
    assert_eq!(
        fixture.findings()[0].kind,
        DiagnosticKind::UnresolvedSymlink
    );
    assert!(!backend
        .probe_paths
        .lock()
        .unwrap()
        .contains(&fixture.root.join("hidden.tmp")));
}

#[cfg(unix)]
#[test]
fn configured_folder_alias_excludes_its_canonical_target() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    let excluded = fixture.root.join("excluded");
    std::fs::create_dir(&excluded).unwrap();
    std::fs::write(excluded.join("target.txt"), b"%PDF-1.7").unwrap();
    let alias = fixture.root.join("alias");
    symlink(&excluded, &alias).unwrap();
    symlink("excluded/target.txt", fixture.root.join("review-link")).unwrap();
    fixture.scan();
    let exclusions = Exclusions {
        rules: vec![ExclusionRule::Folder { path: alias }],
    };
    let backend = Observed::default();
    let summary = fixture
        .store
        .diagnose(
            &backend,
            &DiagnosticsConfig { enabled: true },
            &exclusions,
            &CancelFlag::new(),
        )
        .unwrap();
    assert_eq!(summary.checked, 0);
    assert_eq!(backend.opens.load(Ordering::Relaxed), 0);
    assert!(fixture
        .findings()
        .iter()
        .all(|item| item.kind == DiagnosticKind::UnresolvedSymlink));
    assert!(!backend
        .probe_paths
        .lock()
        .unwrap()
        .iter()
        .any(|path| path.starts_with(&excluded)));
}
