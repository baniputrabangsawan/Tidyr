use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tidyr_core::backend::{
    BackendCapabilities, BackendDestination, BackendEntry, EntryKind, FileBackend, FsBackend,
    ListingRoot, MutationSource, QuarantineReceipt, QuarantineTarget,
};
use tidyr_core::catalog::PlanStore;
use tidyr_core::folder_duplicates::{FolderDuplicatesConfig, FolderDuplicatesSummary};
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
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let store = PlanStore::open(&dir.path().join("cache.db")).unwrap();
        Self { dir, root, store }
    }
    fn folder(&self, path: &str) {
        std::fs::create_dir_all(self.root.join(path)).unwrap();
    }
    fn file(&self, path: &str, bytes: &[u8]) {
        let path = self.root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
    fn scan(&self) {
        self.filtered(&FsBackend, &Exclusions::default(), &|_| true);
    }
    fn filtered<B: FileBackend>(
        &self,
        backend: &B,
        exclusions: &Exclusions,
        predicate: &dyn Fn(&BackendEntry) -> bool,
    ) {
        self.store
            .scan_filtered(
                backend,
                ListingRoot::Directory(&SourceId::from(self.root.clone())),
                exclusions,
                &ScanProgress::default(),
                &CancelFlag::new(),
                predicate,
            )
            .unwrap();
        self.ready();
        // Exercise F20's missing-hash path after a real standard plan exists.
        self.store
            .connection()
            .execute("UPDATE scan_entries SET full_hash=NULL", [])
            .unwrap();
    }
    fn ready(&self) {
        let phase: String = self
            .store
            .connection()
            .query_row("SELECT phase FROM scan_state WHERE id=1", [], |row| {
                row.get(0)
            })
            .unwrap();
        if phase == "scanned" {
            self.store
                .dedupe(&FsBackend, &CancelFlag::new(), &|_, _| {})
                .unwrap();
        }
        self.store
            .build_plan(
                &self.root,
                OrganizeMode::ByType,
                &RulesConfig::default(),
                &KeeperConfig::default(),
                1_795_737_600,
                &CancelFlag::new(),
            )
            .unwrap();
    }
    fn detect<B: FileBackend>(&self, backend: &B) -> FolderDuplicatesSummary {
        self.store
            .detect_duplicate_folders(
                backend,
                &FolderDuplicatesConfig { enabled: true },
                &CancelFlag::new(),
            )
            .unwrap()
    }
    fn members(&self) -> Vec<Vec<PathBuf>> {
        let mut result = Vec::new();
        let mut after = 0;
        loop {
            let page = self.store.folder_duplicate_groups_page(after, 128).unwrap();
            for group in page.items {
                let mut members = Vec::new();
                let mut cursor = 0;
                loop {
                    let page = self
                        .store
                        .folder_duplicate_members_page(group.id, cursor, 128)
                        .unwrap();
                    members.extend(page.items.into_iter().map(|item| item.path));
                    if let Some(next) = page.next {
                        cursor = next;
                    } else {
                        break;
                    }
                }
                members.sort();
                result.push(members);
            }
            if let Some(next) = page.next {
                after = next;
            } else {
                break;
            }
        }
        result
    }
    fn has_pair(&self, a: &str, b: &str) -> bool {
        self.members().iter().any(|members| {
            members.contains(&self.root.join(a)) && members.contains(&self.root.join(b))
        })
    }
    fn intentions(&self) -> String {
        let conn = self.store.connection();
        let mut out = Vec::new();
        for sql in [
            "SELECT action || ':' || enabled FROM scan_actions ORDER BY seq",
            "SELECT id || ':' || coalesce(keeper,'') FROM scan_groups ORDER BY cursor",
            "SELECT backend || ':' || coalesce(full_hash,'') FROM scan_entries ORDER BY id",
        ] {
            out.extend(
                conn.prepare(sql)
                    .unwrap()
                    .query_map([], |row| row.get::<_, String>(0))
                    .unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .unwrap(),
            );
        }
        out.push(
            serde_json::to_string(
                &self
                    .store
                    .manifest(&self.dir.path().join("cache.db"))
                    .unwrap(),
            )
            .unwrap(),
        );
        out.join("\n")
    }
}

#[derive(Default)]
struct Observed {
    opens: AtomicUsize,
    probes: AtomicUsize,
    bytes: Arc<AtomicUsize>,
    paths: Mutex<Vec<PathBuf>>,
    listing: bool,
    inject: Option<(PathBuf, EntryKind)>,
    listing_error: Option<PathBuf>,
    stale: Option<PathBuf>,
    denied: Option<PathBuf>,
    cancel: Option<CancelFlag>,
    fail_read: bool,
    grow: bool,
    change_after_open: bool,
    huge: Option<PathBuf>,
    virtual_entries: HashMap<PathBuf, BackendEntry>,
    add_child_after_open: Option<PathBuf>,
}
struct Reader {
    inner: Box<dyn Read + Send>,
    bytes: Arc<AtomicUsize>,
    cancel: Option<CancelFlag>,
}
impl Read for Reader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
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
        let opens = self.opens.fetch_add(1, Ordering::Relaxed);
        if opens == 0 {
            if let Some(path) = &self.add_child_after_open {
                std::fs::create_dir(path).unwrap();
            }
        }
        if self.fail_read {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let inner: Box<dyn Read + Send> = if self.grow {
            Box::new(std::io::repeat(b'x'))
        } else {
            FsBackend.open_read(source)?
        };
        Ok(Box::new(Reader {
            inner,
            bytes: self.bytes.clone(),
            cancel: self.cancel.clone(),
        }))
    }
}
impl FileBackend for Observed {
    type Entries<'a> = std::vec::IntoIter<io::Result<BackendEntry>>;
    fn list<'a>(
        &'a self,
        root: ListingRoot<'a>,
        cancel: &'a CancelFlag,
    ) -> io::Result<Self::Entries<'a>> {
        assert!(self.listing, "detector must not traverse");
        let mut entries: Vec<_> = FsBackend
            .list(root, cancel)?
            .map(|item| {
                item.map(|mut entry| {
                    if let Some((path, kind)) = &self.inject {
                        if &entry.file.path == path {
                            entry.kind = *kind;
                        }
                    }
                    entry
                })
            })
            .collect();
        if let (Some(path), ListingRoot::Directory(SourceId::Path { path: current })) =
            (&self.listing_error, root)
        {
            if path == current {
                entries.push(Err(io::ErrorKind::PermissionDenied.into()));
            }
        }
        entries.reverse();
        Ok(entries.into_iter())
    }
    fn metadata(&self, source: &SourceId) -> io::Result<BackendEntry> {
        self.probes.fetch_add(1, Ordering::Relaxed);
        if let SourceId::Path { path } = source {
            self.paths.lock().unwrap().push(path.clone());
            if self.denied.as_ref() == Some(path) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        if let SourceId::Path { path } = source {
            if let Some(entry) = self.virtual_entries.get(path) {
                return Ok(entry.clone());
            }
        }
        let mut entry = FsBackend.metadata(source)?;
        if self.stale.as_ref() == Some(&entry.file.path)
            || (self.change_after_open
                && self.opens.load(Ordering::Relaxed) > 0
                && entry.kind == EntryKind::File)
        {
            entry.file.file_id = Some("replaced".into());
        }
        if self.huge.as_ref() == Some(&entry.file.path) {
            entry.file.size = 256 * 1024 * 1024;
        }
        Ok(entry)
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
fn default_off_never_reads_lists_or_creates_feature_schema_and_clears_review() {
    let f = Fixture::new();
    f.file("a/file", b"abc");
    f.file("b/file", b"abc");
    f.scan();
    let backend = Observed::default();
    let before = f.intentions();
    let config: FolderDuplicatesConfig = serde_json::from_str("{}").unwrap();
    assert_eq!(
        f.store
            .detect_duplicate_folders(&backend, &config, &CancelFlag::new())
            .unwrap(),
        FolderDuplicatesSummary::default()
    );
    assert_eq!(
        backend.opens.load(Ordering::Relaxed) + backend.probes.load(Ordering::Relaxed),
        0
    );
    assert_eq!(
        f.store
            .connection()
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name LIKE 'folder_duplicate_%'",
                [],
                |row| row.get::<_, usize>(0)
            )
            .unwrap(),
        0
    );
    assert_eq!(f.detect(&backend).groups, 1);
    assert_eq!(f.intentions(), before);
    let opens = backend.opens.load(Ordering::Relaxed);
    let probes = backend.probes.load(Ordering::Relaxed);
    f.store
        .detect_duplicate_folders(&backend, &config, &CancelFlag::new())
        .unwrap();
    assert_eq!(backend.opens.load(Ordering::Relaxed), opens);
    assert_eq!(backend.probes.load(Ordering::Relaxed), probes);
    assert_eq!(
        f.store.folder_duplicate_groups_page(0, 128).unwrap().total,
        0
    );
}

#[test]
fn nested_trees_empty_files_and_empty_folders_match_with_per_tree_logical_totals() {
    let f = Fixture::new();
    for root in ["a", "b"] {
        f.file(&format!("{root}/nested/data"), b"abc");
        f.file(&format!("{root}/empty"), b"");
        f.folder(&format!("{root}/void"));
    }
    f.scan();
    let backend = Observed::default();
    let summary = f.detect(&backend);
    assert_eq!(summary.checked, 7);
    assert_eq!(summary.skipped, 0);
    assert_eq!(summary.groups, 3);
    assert!(f.has_pair("a", "b"));
    assert!(f.has_pair("a/void", "b/void"));
    assert!(f
        .store
        .folder_duplicate_groups_page(0, 128)
        .unwrap()
        .items
        .iter()
        .any(|g| g.folders == 2 && g.files == 2 && g.bytes == 3));
    assert_eq!(backend.opens.load(Ordering::Relaxed), 2);
}

#[test]
fn relative_names_layout_lengths_content_case_unicode_and_extra_empty_dirs_are_semantic() {
    let f = Fixture::new();
    f.file("base/child/file", b"abc");
    f.file("equal/child/file", b"abc");
    f.file("different-name/child/other", b"abc");
    f.file("different-layout/file", b"abc");
    f.file("different-size/child/file", b"abcd");
    f.file("different-bytes/child/file", b"abd");
    f.file("different-case/Child/file", b"abc");
    f.file("extra-empty/child/file", b"abc");
    f.folder("extra-empty/void");
    f.file("unicode-a/é-file", b"abc");
    f.file("unicode-b/é-file", b"abc");
    f.file("delimiter-a/ab/c", b"abc");
    f.file("delimiter-b/a/bc", b"abc");
    f.scan();
    f.detect(&Observed::default());
    assert!(f.has_pair("base", "equal"));
    for other in [
        "different-name",
        "different-layout",
        "different-size",
        "different-bytes",
        "different-case",
        "extra-empty",
    ] {
        assert!(!f.has_pair("base", other), "{other}");
    }
    assert!(!f.has_pair("unicode-a", "unicode-b"));
    assert!(!f.has_pair("delimiter-a", "delimiter-b"));
}

#[test]
fn listing_insertion_order_does_not_affect_tree_identity() {
    let f = Fixture::new();
    for root in ["a", "b"] {
        f.file(&format!("{root}/z"), b"zz");
        f.file(&format!("{root}/a"), b"aa");
        f.folder(&format!("{root}/void"));
    }
    f.filtered(
        &Observed {
            listing: true,
            ..Default::default()
        },
        &Exclusions::default(),
        &|_| true,
    );
    f.detect(&Observed::default());
    assert!(f.has_pair("a", "b"));
}

#[test]
fn explicit_roots_themselves_can_match_across_roots() {
    let f = Fixture::new();
    f.file("a/file", b"abc");
    f.file("b/file", b"abc");
    f.store
        .scan_many(
            &FsBackend,
            &[
                SourceId::from(f.root.join("a")),
                SourceId::from(f.root.join("b")),
            ],
            &Exclusions::default(),
            &ScanProgress::default(),
            &CancelFlag::new(),
        )
        .unwrap();
    f.ready();
    assert_eq!(f.detect(&Observed::default()).groups, 1);
    assert!(f.has_pair("a", "b"));
}

#[test]
fn empty_roots_match_and_metadata_permissions_are_not_semantics() {
    let f = Fixture::new();
    f.folder("a");
    f.folder("b");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(f.root.join("b"), std::fs::Permissions::from_mode(0o555)).unwrap();
    }
    f.scan();
    assert_eq!(f.detect(&Observed::default()).groups, 1);
    assert!(f.has_pair("a", "b"));
}

#[test]
fn hidden_excluded_predicate_unsupported_and_unknown_errors_invalidate_ancestors() {
    for mode in 0..5 {
        let f = Fixture::new();
        for root in ["a", "b"] {
            f.file(&format!("{root}/child/file"), b"abc");
        }
        let extra = if mode == 0 {
            "a/child/.hidden"
        } else {
            "a/child/extra"
        };
        f.file(extra, b"ignored");
        let backend = Observed {
            listing: true,
            inject: (mode == 3).then(|| (f.root.join(extra), EntryKind::Other)),
            listing_error: (mode == 4).then(|| f.root.join("a/child")),
            ..Default::default()
        };
        let exclusions = if mode == 1 {
            Exclusions {
                rules: vec![ExclusionRule::Folder {
                    path: f.root.join(extra),
                }],
            }
        } else {
            Exclusions::default()
        };
        f.filtered(&backend, &exclusions, &|entry| {
            mode != 2 || entry.file.path != f.root.join(extra)
        });
        f.detect(&Observed::default());
        assert!(!f.has_pair("a/child", "b/child"), "mode {mode}");
        assert!(!f.has_pair("a", "b"), "mode {mode}");
    }
}

#[cfg(unix)]
#[test]
fn symlinks_in_listing_and_replaced_ancestor_aliases_are_refused_before_open() {
    let f = Fixture::new();
    f.file("a/child/file", b"abc");
    f.file("b/child/file", b"abc");
    std::os::unix::fs::symlink("file", f.root.join("a/child/link")).unwrap();
    f.scan();
    f.detect(&Observed::default());
    assert!(!f.has_pair("a", "b"));
    std::fs::remove_file(f.root.join("a/child/link")).unwrap();
    f.scan();
    std::fs::rename(f.root.join("a"), f.dir.path().join("outside")).unwrap();
    std::os::unix::fs::symlink(f.dir.path().join("outside"), f.root.join("a")).unwrap();
    let backend = Observed::default();
    f.detect(&backend);
    assert!(!f.has_pair("a", "b"));
    assert!(!backend
        .paths
        .lock()
        .unwrap()
        .contains(&f.root.join("a/child/file")));
}

#[test]
fn stale_files_and_same_kind_replaced_directory_ancestors_never_open_descendants() {
    for stale in ["a", "a/file"] {
        let f = Fixture::new();
        f.file("a/file", b"abc");
        f.file("b/file", b"abc");
        f.scan();
        let backend = Observed {
            stale: Some(f.root.join(stale)),
            ..Default::default()
        };
        f.detect(&backend);
        assert!(!f.has_pair("a", "b"));
        assert_eq!(backend.opens.load(Ordering::Relaxed), 1);
        if stale == "a" {
            assert!(!backend
                .paths
                .lock()
                .unwrap()
                .contains(&f.root.join("a/file")));
        }
    }
}

#[test]
fn scan_full_hashes_are_reused_without_private_hashes_mutating_standard_review() {
    let f = Fixture::new();
    f.file("a/nested/file", b"abc");
    f.file("b/nested/file", b"abc");
    f.store
        .scan(
            &FsBackend,
            ListingRoot::Directory(&SourceId::from(f.root.clone())),
            &[],
            &ScanProgress::default(),
            &CancelFlag::new(),
        )
        .unwrap();
    f.ready();
    f.store.set_all_enabled(None, false).unwrap();
    let before = f.intentions();
    let backend = Observed::default();
    assert_eq!(f.detect(&backend).groups, 2);
    assert_eq!(backend.opens.load(Ordering::Relaxed), 0);
    assert_eq!(f.intentions(), before);
}

#[cfg(unix)]
#[test]
fn hardlinked_content_is_read_once_without_claiming_savings_or_keeper() {
    let f = Fixture::new();
    f.file("a/file", b"abc");
    f.folder("b");
    std::fs::hard_link(f.root.join("a/file"), f.root.join("b/file")).unwrap();
    f.scan();
    let backend = Observed::default();
    assert_eq!(f.detect(&backend).groups, 1);
    assert_eq!(backend.opens.load(Ordering::Relaxed), 1);
    assert_eq!(
        f.store.folder_duplicate_groups_page(0, 1).unwrap().items[0].bytes,
        3
    );
}

#[test]
fn bounded_growth_failed_reads_and_after_read_changes_do_not_match() {
    for mode in 0..3 {
        let f = Fixture::new();
        f.file("a/file", b"abc");
        f.file("b/file", b"abc");
        f.scan();
        let backend = Observed {
            grow: mode == 0,
            fail_read: mode == 1,
            change_after_open: mode == 2,
            ..Default::default()
        };
        let summary = f.detect(&backend);
        assert_eq!(summary.groups, 0);
        assert!(summary.skipped >= 2);
        if mode == 0 {
            assert_eq!(backend.bytes.load(Ordering::Relaxed), 8);
        }
    }
}

#[test]
fn cancellation_and_storage_failure_discard_old_and_partial_results() {
    let f = Fixture::new();
    f.file("a/file", b"abc");
    f.file("b/file", b"abc");
    f.scan();
    assert_eq!(f.detect(&Observed::default()).groups, 1);
    let cancel = CancelFlag::new();
    let backend = Observed {
        cancel: Some(cancel.clone()),
        ..Default::default()
    };
    assert!(f
        .store
        .detect_duplicate_folders(&backend, &FolderDuplicatesConfig { enabled: true }, &cancel)
        .is_err());
    assert_eq!(
        f.store.folder_duplicate_groups_page(0, 128).unwrap().total,
        0
    );
    assert_eq!(f.detect(&Observed::default()).groups, 1);
    f.store.connection().execute_batch("CREATE TRIGGER fail_folder_group BEFORE INSERT ON folder_duplicate_groups BEGIN SELECT RAISE(FAIL,'storage failure'); END;").unwrap();
    assert!(f
        .store
        .detect_duplicate_folders(
            &Observed::default(),
            &FolderDuplicatesConfig { enabled: true },
            &CancelFlag::new()
        )
        .is_err());
    assert_eq!(
        f.store.folder_duplicate_groups_page(0, 128).unwrap().total,
        0
    );
}

#[test]
fn stale_directory_snapshot_after_scan_or_legacy_unknown_completeness_cannot_match() {
    let f = Fixture::new();
    f.file("a/file", b"abc");
    f.file("b/file", b"abc");
    f.scan();
    std::fs::create_dir(f.root.join("a/new")).unwrap();
    f.detect(&Observed::default());
    assert!(!f.has_pair("a", "b"));
    f.scan();
    f.store
        .connection()
        .execute("UPDATE scan_dirs SET complete=0,backend=NULL", [])
        .unwrap();
    let summary = f.detect(&Observed::default());
    assert_eq!(summary.groups, 0);
    assert_eq!(summary.checked, 0);
}

#[test]
fn pages_are_capped_stable_never_reuse_group_ids_and_new_scan_invalidates_members() {
    let f = Fixture::new();
    for index in 0..140 {
        f.folder(&format!("empty-{index:03}"));
    }
    f.scan();
    f.detect(&Observed::default());
    let groups = f.store.folder_duplicate_groups_page(0, usize::MAX).unwrap();
    assert_eq!(groups.total, 1);
    let id = groups.items[0].id;
    let first = f
        .store
        .folder_duplicate_members_page(id, 0, usize::MAX)
        .unwrap();
    assert_eq!(first.items.len(), 128);
    assert_eq!(first.total, 140);
    let last = f
        .store
        .folder_duplicate_members_page(id, first.next.unwrap(), 128)
        .unwrap();
    assert_eq!(last.items.len(), 12);
    assert!(last.next.is_none());
    assert_eq!(
        f.store
            .folder_duplicate_members_page(id, 0, 0)
            .unwrap()
            .items
            .len(),
        1
    );
    f.scan();
    assert_eq!(
        f.store
            .folder_duplicate_members_page(id, 0, 128)
            .unwrap()
            .total,
        0
    );
    f.detect(&Observed::default());
    let new = f.store.folder_duplicate_groups_page(0, 128).unwrap().items[0].id;
    assert!(new > id);
    assert_eq!(
        f.store
            .folder_duplicate_members_page(id, 0, 128)
            .unwrap()
            .total,
        0
    );
}

#[test]
fn additional_read_budget_skips_large_tree_but_completes_independent_empty_trees() {
    let f = Fixture::new();
    f.file("large/file", b"x");
    f.folder("a");
    f.folder("b");
    f.scan();
    let conn = f.store.connection();
    let json: String = conn
        .query_row("SELECT backend FROM scan_entries LIMIT 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    let mut entry: BackendEntry = serde_json::from_str(&json).unwrap();
    entry.file.size = 256 * 1024 * 1024;
    conn.execute(
        "UPDATE scan_entries SET backend=?1,size=?2",
        rusqlite::params![serde_json::to_string(&entry).unwrap(), entry.file.size],
    )
    .unwrap();
    let backend = Observed {
        huge: Some(f.root.join("large/file")),
        ..Default::default()
    };
    let summary = f.detect(&backend);
    assert!(summary.truncated);
    assert_eq!(summary.groups, 1);
    assert!(f.has_pair("a", "b"));
    assert_eq!(backend.opens.load(Ordering::Relaxed), 0);
}

#[test]
fn catalog_node_caps_are_conservative_without_extra_backend_reads() {
    for files in [true, false] {
        let f = Fixture::new();
        f.file("a/file", b"abc");
        f.scan();
        let conn = f.store.connection();
        if files {
            conn.execute_batch("WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<20000) INSERT INTO scan_entries(source_key,source,path,file,size,mtime,alias,backend,parent,category) SELECT 'synthetic-'||x,source,path,file,size,mtime,alias,backend,parent,category FROM n, (SELECT * FROM scan_entries LIMIT 1);").unwrap();
        } else {
            conn.execute_batch("WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<10000) INSERT INTO scan_dirs(source_key,source,path,depth,complete,backend) SELECT 'synthetic-'||x,source,'synthetic-'||x,depth,complete,backend FROM n,(SELECT * FROM scan_dirs LIMIT 1);").unwrap();
        }
        let backend = Observed::default();
        let summary = f.detect(&backend);
        assert!(summary.truncated);
        assert_eq!(summary.groups, 0);
        assert_eq!(summary.checked, 0);
        assert_eq!(
            backend.probes.load(Ordering::Relaxed) + backend.opens.load(Ordering::Relaxed),
            0
        );
    }
}

#[test]
fn depth_128_is_allowed_but_deeper_children_invalidate_every_ancestor() {
    let f = Fixture::new();
    let prefix = std::iter::repeat_n("d", 128).collect::<Vec<_>>().join("/");
    f.folder(&prefix);
    f.scan();
    assert!(!f.detect(&Observed::default()).truncated);
    f.folder(&format!("{prefix}/extra"));
    f.scan();
    let summary = f.detect(&Observed::default());
    assert!(summary.truncated);
    assert_eq!(summary.checked, 0);
    assert_eq!(summary.groups, 0);
}

#[test]
fn indexed_group_cap_and_group_pages_are_bounded_without_large_disk_fixtures() {
    let f = Fixture::new();
    f.file("seed/file", b"x");
    f.scan();
    let conn = f.store.connection();
    let dir_json: String = conn
        .query_row(
            "SELECT backend FROM scan_dirs WHERE path=?1",
            [f.root.join("seed").to_string_lossy()],
            |row| row.get(0),
        )
        .unwrap();
    let file_json: String = conn
        .query_row("SELECT backend FROM scan_entries LIMIT 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    let dir_template: BackendEntry = serde_json::from_str(&dir_json).unwrap();
    let file_template: BackendEntry = serde_json::from_str(&file_json).unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    tx.execute("DELETE FROM scan_entries", []).unwrap();
    tx.execute(
        "DELETE FROM scan_dirs WHERE path<>?1",
        [f.root.to_string_lossy()],
    )
    .unwrap();
    let mut backend = Observed::default();
    for index in 0..4098 {
        let path = f.root.join(format!("tree-{index:04}"));
        let mut dir = dir_template.clone();
        dir.source = SourceId::from(path.clone());
        dir.file.path = path.clone();
        dir.parent = Some(SourceId::from(f.root.clone()));
        tx.execute("INSERT INTO scan_dirs(source_key,source,path,depth,visited,complete,backend,parent) VALUES(?1,?2,?3,?4,1,1,?5,?6)",rusqlite::params![dir.source.key(),serde_json::to_string(&dir.source).unwrap(),path.to_string_lossy(),path.components().count(),serde_json::to_string(&dir).unwrap(),f.root.to_string_lossy()]).unwrap();
        let mut file = file_template.clone();
        file.source = SourceId::from(path.join("file"));
        file.file.path = path.join("file");
        file.parent = Some(dir.source.clone());
        let hash = blake3::hash(&(index / 2usize).to_le_bytes())
            .to_hex()
            .to_string();
        tx.execute("INSERT INTO scan_entries(source_key,source,path,file,size,mtime,alias,backend,parent,full_hash) VALUES(?1,?2,?3,?4,1,?5,?1,?6,?7,?8)",rusqlite::params![file.source.key(),serde_json::to_string(&file.source).unwrap(),file.file.path.to_string_lossy(),serde_json::to_string(&file.file).unwrap(),file.file.mtime,serde_json::to_string(&file).unwrap(),path.to_string_lossy(),hash]).unwrap();
        backend.virtual_entries.insert(path, dir);
        backend.virtual_entries.insert(file.file.path.clone(), file);
    }
    tx.commit().unwrap();
    let summary = f.detect(&backend);
    assert_eq!(summary.groups, 2048);
    assert!(summary.truncated);
    assert_eq!(backend.opens.load(Ordering::Relaxed), 0);
    let mut after = 0;
    let mut count = 0;
    loop {
        let page = f
            .store
            .folder_duplicate_groups_page(after, usize::MAX)
            .unwrap();
        assert!(page.items.len() <= 128);
        assert_eq!(page.total, 2048);
        count += page.items.len();
        for group in page.items {
            assert_eq!(group.folders, 2);
            assert_eq!(
                f.store
                    .folder_duplicate_members_page(group.id, 0, 128)
                    .unwrap()
                    .total,
                2
            );
        }
        if let Some(next) = page.next {
            assert!(next > after);
            after = next;
        } else {
            break;
        }
    }
    assert_eq!(count, 2048);
}

#[test]
fn repeated_basenames_and_sql_wildcards_have_exact_parent_ownership() {
    let f = Fixture::new();
    f.file("percent%/same/file", b"abc");
    f.file("under_/same/file", b"abc");
    f.file("percentX/same/file", b"abd");
    f.file("underX/same/file", b"abd");
    f.scan();
    f.detect(&Observed::default());
    assert!(f.has_pair("percent%/same", "under_/same"));
    assert!(!f.has_pair("percent%/same", "percentX/same"));
    assert!(!f.has_pair("under_/same", "underX/same"));
}

#[test]
fn directory_child_inserted_during_file_reads_invalidates_its_ancestors() {
    let f = Fixture::new();
    f.file("a/child/file", b"abc");
    f.file("b/child/file", b"abc");
    f.scan();
    let backend = Observed {
        add_child_after_open: Some(f.root.join("a/child/new")),
        ..Default::default()
    };
    let summary = f.detect(&backend);
    assert!(summary.skipped >= 3);
    assert!(!f.has_pair("a/child", "b/child"));
    assert!(!f.has_pair("a", "b"));
}

#[cfg(unix)]
#[test]
fn non_utf8_child_cannot_leave_a_lossy_partial_tree_review() {
    use std::os::unix::ffi::OsStringExt;
    let f = Fixture::new();
    f.folder("a");
    f.folder("b");
    f.scan();
    assert_eq!(f.detect(&Observed::default()).groups, 1);
    std::fs::write(
        f.root
            .join("a")
            .join(std::ffi::OsString::from_vec(vec![b'x', 0xff])),
        b"x",
    )
    .unwrap();
    // PathBuf's existing catalog serializer cannot represent this child.
    // The scan must fail, not expose an apparently empty containing folder.
    assert!(f
        .store
        .scan(
            &FsBackend,
            ListingRoot::Directory(&SourceId::from(f.root.clone())),
            &[],
            &ScanProgress::default(),
            &CancelFlag::new()
        )
        .is_err());
    assert_eq!(
        f.store.folder_duplicate_groups_page(0, 128).unwrap().total,
        0
    );
}
