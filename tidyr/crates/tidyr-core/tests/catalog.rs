//! Bounded production-catalog regressions; all content lives in temp directories.
use std::path::{Path, PathBuf};

use tempfile::TempDir;
use tidyr_core::backend::{FsBackend, ListingRoot};
use tidyr_core::catalog::{PlanStore, PAGE_SIZE};
use tidyr_core::keeper::KeeperConfig;
use tidyr_core::plan::{Action, Category, PlanAction};
use tidyr_core::rules::{OrganizeMode, RulesConfig};
use tidyr_core::scan::{CancelFlag, ScanProgress};
use tidyr_core::source::SourceId;
use tidyr_core::{apply, journal, quarantine};

struct Fixture {
    _dir: TempDir,
    root: PathBuf,
    app: PathBuf,
    store: PlanStore,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("files");
        let app = dir.path().join("app");
        FsBackend::create_dir_all(&root).unwrap();
        let store = PlanStore::open(&app.join("cache.db")).unwrap();
        Self {
            _dir: dir,
            root,
            app,
            store,
        }
    }
    fn write(&self, name: &str, bytes: &[u8]) {
        FsBackend::write(self.root.join(name), bytes).unwrap();
    }
    fn scan(&self) {
        let source = SourceId::from(self.root.clone());
        self.store
            .scan(
                &FsBackend,
                ListingRoot::Directory(&source),
                &[],
                &ScanProgress::default(),
                &CancelFlag::new(),
            )
            .unwrap();
        self.store
            .dedupe(&FsBackend, &CancelFlag::new(), &|_, _| {})
            .unwrap();
        self.store
            .build_plan(
                &self.root,
                OrganizeMode::ByType,
                &RulesConfig::default(),
                &KeeperConfig::default(),
                1_700_000_000,
                &CancelFlag::new(),
            )
            .unwrap();
    }
    fn duplicates_only(&self) {
        self.store.set_all_enabled(None, false).unwrap();
        self.store
            .set_all_enabled(Some(Category::Duplikat), true)
            .unwrap();
    }
    fn apply(&self) -> apply::ApplyResult {
        let conn = journal::open(&self.app.join("journal.db")).unwrap();
        let quarantine = quarantine::Quarantine::open(&self.app).unwrap();
        apply::apply_store(
            &self.store,
            &apply::ApplyContext {
                journal_conn: &conn,
                quarantine: &quarantine,
                app_data_dir: &self.app,
                large_batch_approved: true,
            },
            &apply::ApplyProgress::default(),
            &CancelFlag::new(),
        )
        .unwrap()
    }
}

#[test]
fn unicode_keeper_survives_catalog_planning_and_apply() {
    for stem in ["café", "e\u{301}", "照片", "📷"] {
        let fixture = Fixture::new();
        let original = fixture.root.join(format!("{stem}.txt"));
        let copy = fixture.root.join(format!("{stem} 12.txt"));
        fixture.write(
            original.file_name().unwrap().to_str().unwrap(),
            b"identical",
        );
        fixture.write(copy.file_name().unwrap().to_str().unwrap(), b"identical");
        fixture.scan();
        let group = fixture.store.groups_page(0, 1).unwrap().items.remove(0);
        assert_eq!(group.keeper_member.file.path, original);
        fixture.duplicates_only();
        let result = fixture.apply();
        assert_eq!(result.files_quarantined, 1, "{:?}", result.outcomes);
        assert_eq!(FsBackend::read_to_string(&original).unwrap(), "identical");
        assert!(!copy.exists());
    }
}

#[test]
fn incremental_same_size_bucket_and_keeper_beyond_one_page() {
    let fixture = Fixture::new();
    for i in 0..PAGE_SIZE + 3 {
        fixture.write(&format!("copy-{i:03}.bin"), b"identical");
    }
    fixture.scan();
    let manifest = fixture.store.manifest(Path::new("cache.db")).unwrap();
    let group = fixture.store.groups_page(0, 1).unwrap().items.remove(0);
    assert_eq!(group.count, PAGE_SIZE + 3);
    let members = fixture.store.members_page(&group.id, 0, PAGE_SIZE).unwrap();
    assert_eq!(members.items.len(), PAGE_SIZE);
    let tail = fixture
        .store
        .members_page(&group.id, members.next.unwrap(), PAGE_SIZE)
        .unwrap();
    assert_eq!(tail.items.len(), 3);
    let selected = tail.items.last().unwrap().id;
    fixture.store.set_keeper(&group.id, selected).unwrap();
    assert_eq!(
        fixture.store.groups_page(0, 1).unwrap().items[0]
            .keeper_member
            .id,
        selected
    );
    let actions = fixture
        .store
        .page_filtered(0, PAGE_SIZE, Some(Category::Duplikat))
        .unwrap();
    assert_eq!(actions.plan.actions.len(), PAGE_SIZE);
    assert_eq!(
        fixture
            .store
            .page_filtered(actions.next.unwrap(), PAGE_SIZE, Some(Category::Duplikat))
            .unwrap()
            .plan
            .actions
            .len(),
        2
    );
    fixture.store.set_group_enabled(&group.id, false).unwrap();
    assert!(!fixture.store.groups_page(0, 1).unwrap().items[0].enabled);
    assert!(fixture.store.validate_manifest(&manifest).is_err());
    fixture.write("additional.bin", b"identical");
    fixture.scan();
    let summary = fixture.store.summary().unwrap();
    assert_eq!(summary.files_found, PAGE_SIZE + 4);
    assert_eq!(summary.duplicate_files, PAGE_SIZE + 3);
    assert_eq!(summary.bytes_reclaimable, 9 * (PAGE_SIZE + 3) as u64);
    assert!(fixture.store.validate_manifest(&manifest).is_err());
}

#[test]
fn scan_cancellation_keeps_partial_rows_unapprovable() {
    let fixture = Fixture::new();
    for i in 0..PAGE_SIZE + 3 {
        fixture.write(&format!("{i}.bin"), b"content");
    }
    let cancel = CancelFlag::new();
    let flag = cancel.clone();
    let progress = ScanProgress {
        on_tick: Some(Box::new(move |_, _| flag.cancel())),
        ..Default::default()
    };
    let source = SourceId::from(fixture.root.clone());
    assert!(fixture
        .store
        .scan(
            &FsBackend,
            ListingRoot::Directory(&source),
            &[],
            &progress,
            &cancel
        )
        .is_err());
    assert!(fixture.store.counts().unwrap().files <= PAGE_SIZE as u64);
    assert!(fixture.store.summary().is_err());
    assert!(fixture.store.page(0, PAGE_SIZE).is_err());
}

#[test]
fn cancelled_hash_stage_never_exposes_partial_duplicates() {
    let fixture = Fixture::new();
    for i in 0..PAGE_SIZE + 3 {
        fixture.write(&format!("{i}.bin"), b"content");
    }
    let source = SourceId::from(fixture.root.clone());
    fixture
        .store
        .scan(
            &FsBackend,
            ListingRoot::Directory(&source),
            &[],
            &ScanProgress::default(),
            &CancelFlag::new(),
        )
        .unwrap();
    let cancel = CancelFlag::new();
    let flag = cancel.clone();
    assert!(fixture
        .store
        .dedupe(&FsBackend, &cancel, &move |done, _| {
            if done > 0 {
                flag.cancel();
            }
        })
        .is_err());
    assert!(fixture.store.summary().is_err());
}

#[test]
fn full_hash_separates_head_tail_collisions() {
    let fixture = Fixture::new();
    let a = vec![7; 80 * 1024];
    let mut b = a.clone();
    b[40 * 1024] = 8;
    fixture.write("a.bin", &a);
    fixture.write("a-copy.bin", &a);
    fixture.write("b.bin", &b);
    fixture.scan();
    let groups = fixture.store.groups_page(0, PAGE_SIZE).unwrap();
    assert_eq!(groups.items.len(), 1);
    assert_eq!(groups.items[0].count, 2);
}

#[test]
fn all_actions_execute_and_undo_across_result_pages() {
    let fixture = Fixture::new();
    for i in 0..PAGE_SIZE + 3 {
        fixture.write(&format!("{i:03}.bin"), b"identical");
    }
    fixture.scan();
    fixture.duplicates_only();
    let result = fixture.apply();
    assert_eq!(result.files_quarantined, PAGE_SIZE + 2);
    assert_eq!(result.not_applied_count, 0);
    assert_eq!(result.outcomes.len(), PAGE_SIZE);
    assert!(result.outcome_next.is_some());
    assert_eq!(
        fixture
            .store
            .outcomes_page(&result.session_id, result.outcome_next.unwrap(), PAGE_SIZE)
            .unwrap()
            .items
            .len(),
        2
    );
    let conn = journal::open(&fixture.app.join("journal.db")).unwrap();
    let quarantine = quarantine::Quarantine::open(&fixture.app).unwrap();
    let undone =
        apply::undo_session_store(&conn, &quarantine, &result.session_id, &fixture.store).unwrap();
    assert_eq!(undone.failed_count, 0);
    assert_eq!(undone.outcomes.len(), PAGE_SIZE);
    assert!(undone.next.is_some());
    let source = SourceId::from(fixture.root.clone());
    assert_eq!(
        fixture
            .store
            .scan(
                &FsBackend,
                ListingRoot::Directory(&source),
                &[],
                &ScanProgress::default(),
                &CancelFlag::new()
            )
            .unwrap()
            .files,
        (PAGE_SIZE + 3) as u64
    );
    // Starting a new scan cannot erase recovery/result details from old sessions.
    assert_eq!(
        fixture
            .store
            .outcomes_page(&result.session_id, 0, PAGE_SIZE)
            .unwrap()
            .items
            .len(),
        PAGE_SIZE
    );
    assert_eq!(
        fixture
            .store
            .undo_outcomes_page(&result.session_id, 0, PAGE_SIZE)
            .unwrap()
            .items
            .len(),
        PAGE_SIZE
    );
}

#[test]
fn changed_keeper_and_forged_last_keeper_quarantine_fail_closed() {
    let fixture = Fixture::new();
    fixture.write("a.bin", b"identical");
    fixture.write("b.bin", b"identical");
    fixture.write("c.bin", b"identical");
    fixture.scan();
    fixture.duplicates_only();
    let group = fixture.store.groups_page(0, 1).unwrap().items.remove(0);
    let keeper = group.keeper_member;
    let action = PlanAction {
        id: "forged-last-keeper".into(),
        action: Action::Quarantine {
            path: keeper.file.path.clone(),
            reason: "invalid all-member selection".into(),
        },
        category: Category::Rapikan,
        reason: String::new(),
        bytes_affected: keeper.file.size,
        enabled: true,
        group_id: None,
    };
    fixture.store.connection().execute("INSERT INTO scan_actions(id,action,enabled,category,source_path,bytes) VALUES(?1,?2,1,?3,?4,?5)",rusqlite::params![action.id,serde_json::to_string(&action).unwrap(),serde_json::to_string(&action.category).unwrap(),keeper.file.path.to_string_lossy(),keeper.file.size as i64]).unwrap();
    let result = fixture.apply();
    assert_eq!(result.files_quarantined, 0);
    assert_eq!(result.not_applied_count, 3);
    fixture.scan();
    fixture.duplicates_only();
    let keeper = fixture
        .store
        .groups_page(0, 1)
        .unwrap()
        .items
        .remove(0)
        .keeper_member;
    FsBackend::write(&keeper.file.path, b"different").unwrap();
    let result = fixture.apply();
    assert_eq!(result.files_quarantined, 0);
    assert_eq!(result.not_applied_count, 2);
}

#[test]
fn preview_and_category_pages_are_bounded_without_hiding_totals() {
    let fixture = Fixture::new();
    for i in 0..20 {
        let directory = fixture.root.join(format!("folder-{i}"));
        FsBackend::create_dir_all(&directory).unwrap();
        FsBackend::write(directory.join("empty.bin"), []).unwrap();
    }
    fixture.scan();
    let page = fixture.store.preview_page(0, 12).unwrap();
    assert_eq!(page.dirs.len(), 12);
    assert_eq!(page.total_dirs, 20);
    let next = fixture.store.preview_page(page.next.unwrap(), 12).unwrap();
    assert_eq!(next.dirs.len(), 8);
    assert!(next.next.is_none());
}

#[test]
fn read_failures_are_not_reported_as_complete_dedupe() {
    struct Denied;
    impl tidyr_core::source::ContentReader for Denied {
        fn open_read(&self, _: &SourceId) -> std::io::Result<Box<dyn std::io::Read + Send>> {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "revoked",
            ))
        }
    }
    let fixture = Fixture::new();
    fixture.write("a.bin", b"same");
    fixture.write("b.bin", b"same");
    let source = SourceId::from(fixture.root.clone());
    fixture
        .store
        .scan(
            &FsBackend,
            ListingRoot::Directory(&source),
            &[],
            &ScanProgress::default(),
            &CancelFlag::new(),
        )
        .unwrap();
    assert!(fixture
        .store
        .dedupe(&Denied, &CancelFlag::new(), &|_, _| {})
        .is_err());
    assert!(fixture.store.summary().is_err());
}

#[test]
fn alias_members_never_multiply_reclaimable_bytes() {
    let fixture = Fixture::new();
    fixture.write("a.bin", b"identical");
    fixture.write("b.bin", b"identical");
    fixture.write("c.bin", b"identical");
    let source = SourceId::from(fixture.root.clone());
    fixture
        .store
        .scan(
            &FsBackend,
            ListingRoot::Directory(&source),
            &[],
            &ScanProgress::default(),
            &CancelFlag::new(),
        )
        .unwrap();
    // Exercise the catalog's inode accounting independently of platform support
    // for constructing hardlinks in a test sandbox.
    fixture
        .store
        .connection()
        .execute(
            "UPDATE scan_entries SET alias='shared-inode' WHERE path IN (?1,?2)",
            rusqlite::params![
                fixture.root.join("a.bin").to_string_lossy(),
                fixture.root.join("b.bin").to_string_lossy()
            ],
        )
        .unwrap();
    fixture
        .store
        .dedupe(&FsBackend, &CancelFlag::new(), &|_, _| {})
        .unwrap();
    fixture
        .store
        .build_plan(
            &fixture.root,
            OrganizeMode::ByType,
            &RulesConfig::default(),
            &KeeperConfig::default(),
            1_700_000_000,
            &CancelFlag::new(),
        )
        .unwrap();
    let summary = fixture.store.summary().unwrap();
    assert!(summary.bytes_reclaimable <= 9);
    let page = fixture
        .store
        .page_filtered(0, PAGE_SIZE, Some(Category::Duplikat))
        .unwrap();
    for action in page.plan.actions {
        assert_ne!(
            action.action.target_path(),
            Some(fixture.root.join("a.bin").as_path())
        );
        assert_ne!(
            action.action.target_path(),
            Some(fixture.root.join("b.bin").as_path())
        );
    }
}

#[test]
fn moved_keeper_uses_exact_recorded_destination() {
    let fixture = Fixture::new();
    fixture.write("a.txt", b"same");
    fixture.write("b.txt", b"same");
    fixture.write("c.txt", b"same");
    fixture.scan();
    // Exercise the order produced when a reviewed keeper move precedes the
    // group's quarantines. Destination collision suffixing must be respected.
    fixture
        .store
        .connection()
        .execute(
            "UPDATE scan_actions SET seq=seq+10000 WHERE group_id IS NOT NULL",
            [],
        )
        .unwrap();
    let group = fixture.store.groups_page(0, 1).unwrap().items.remove(0);
    let keeper = group.keeper_member.file.path;
    let page = fixture
        .store
        .page_filtered(0, PAGE_SIZE, Some(Category::Rapikan))
        .unwrap();
    let destination = page
        .plan
        .actions
        .iter()
        .find_map(|a| match &a.action {
            Action::Move { from, to } if *from == keeper => Some(to.clone()),
            _ => None,
        })
        .unwrap();
    FsBackend::create_dir_all(destination.parent().unwrap()).unwrap();
    FsBackend::write(&destination, b"unrelated occupant").unwrap();
    let result = fixture.apply();
    assert_eq!(result.files_quarantined, 2);
    assert_eq!(result.not_applied_count, 0);
    assert_eq!(
        FsBackend::read_to_string(&destination).unwrap(),
        "unrelated occupant"
    );
}
