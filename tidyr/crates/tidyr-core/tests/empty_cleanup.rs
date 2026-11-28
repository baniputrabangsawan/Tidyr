//! F1: empty files and cascading empty folders are quarantined, never removed.
use std::path::{Path, PathBuf};

use tidyr_core::apply::{self, ApplyContext};
use tidyr_core::backend::{FsBackend, ListingRoot};
use tidyr_core::catalog::PlanStore;
use tidyr_core::keeper::KeeperConfig;
use tidyr_core::plan::{Action, Category, PlanAction};
use tidyr_core::rules::{OrganizeMode, RulesConfig};
use tidyr_core::scan::{CancelFlag, ScanProgress};
use tidyr_core::source::SourceId;
use tidyr_core::{journal, quarantine};

fn null_order() -> CancelFlag {
    CancelFlag::new()
}

struct Fixture {
    _dir: tempfile::TempDir,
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

    fn build(&self) {
        let source = SourceId::from(self.root.clone());
        self.store
            .scan(
                &FsBackend,
                ListingRoot::Directory(&source),
                &[],
                &ScanProgress::default(),
                &null_order(),
            )
            .unwrap();
        self.store
            .dedupe(&FsBackend, &null_order(), &|_, _| {})
            .unwrap();
        self.store
            .build_plan(
                &self.root,
                OrganizeMode::ByType,
                &RulesConfig::default(),
                &KeeperConfig::default(),
                1_795_000_000,
                &null_order(),
            )
            .unwrap();
    }

    fn actions(&self) -> Vec<PlanAction> {
        let mut out = Vec::new();
        let mut after = 0;
        loop {
            let page = self.store.page_filtered(after, 128, None).unwrap();
            for action in &page.plan.actions {
                out.push(action.clone());
            }
            match page.next {
                Some(next) => after = next,
                None => break,
            }
        }
        out
    }

    fn apply(&self, approved: bool) -> apply::ApplyResult {
        let conn = journal::open(&self.app.join("journal.db")).unwrap();
        let q = quarantine::Quarantine::open(&self.app).unwrap();
        let ctx = ApplyContext {
            journal_conn: &conn,
            quarantine: &q,
            app_data_dir: &self.app,
            large_batch_approved: approved,
        };
        apply::apply_store(&self.store, &ctx, &Default::default(), &null_order()).unwrap()
    }

    fn undo(&self, result: &apply::ApplyResult) -> apply::UndoResult {
        let conn = journal::open(&self.app.join("journal.db")).unwrap();
        let q = quarantine::Quarantine::open(&self.app).unwrap();
        apply::undo_session_store(&conn, &q, &result.session_id, &self.store).unwrap()
    }
}

/// Full recursive inventory: paths plus content hashes.
fn inventory(root: &Path) -> Vec<(PathBuf, Option<String>)> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<(PathBuf, Option<String>)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            let relative = path.strip_prefix(root).unwrap().to_path_buf();
            if meta.is_dir() {
                out.push((relative, None));
                walk(&path, root, out);
            } else {
                let hash = tidyr_core::quarantine::blake3_file(&path).unwrap();
                out.push((relative, Some(hash)));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

fn actions_of(actions: &[PlanAction], category: Category) -> Vec<&PlanAction> {
    actions.iter().filter(|a| a.category == category).collect()
}

#[test]
fn empty_files_and_folders_are_quarantined_and_fully_restored() {
    let fixture = Fixture::new();
    FsBackend::write(fixture.root.join("keep.txt"), b"unique content").unwrap();
    FsBackend::write(fixture.root.join("empty.txt"), b"").unwrap();
    FsBackend::create_dir_all(fixture.root.join("a/b/c")).unwrap();
    FsBackend::create_dir_all(fixture.root.join("older")).unwrap();
    FsBackend::write(fixture.root.join("older/raw.txt"), b"").unwrap();
    let before = inventory(&fixture.root);

    fixture.build();
    let summary = fixture.store.summary().unwrap();
    assert_eq!(summary.empty_files, 2, "both zero-byte files are proposed");
    // a, a/b, a/b/c, older — deepest first.
    assert_eq!(summary.empty_dirs, 4);

    let actions = fixture.actions();
    let empty_actions = actions_of(&actions, Category::FolderKosong);
    assert!(
        empty_actions
            .iter()
            .filter(|a| matches!(a.action, Action::QuarantineEmptyDir { .. }))
            .count()
            == 4,
        "empty directories must be quarantined, not removed"
    );
    assert!(
        !empty_actions
            .iter()
            .any(|a| matches!(a.action, Action::DeleteEmptyDir { .. })),
        "the destructive legacy action must never be newly planned"
    );

    let result = fixture.apply(true);
    assert_eq!(result.not_applied_count, 0, "{:?}", result.outcomes);
    assert_eq!(result.files_quarantined, 2);
    assert_eq!(result.empty_dirs_quarantined, 4);
    assert!(
        !fixture.root.join("empty.txt").exists(),
        "empty file must leave its path"
    );
    assert!(
        !fixture.root.join("a").exists(),
        "cascading folders must leave their paths"
    );

    let undone = fixture.undo(&result);
    assert_eq!(undone.failed_count, 0, "{:?}", undone.outcomes);
    assert_eq!(inventory(&fixture.root), before);
}

#[test]
fn a_folder_filled_after_review_is_never_quarantined() {
    let fixture = Fixture::new();
    FsBackend::write(fixture.root.join("doc.txt"), b"content").unwrap();
    FsBackend::write(fixture.root.join("empty.txt"), b"").unwrap();
    FsBackend::create_dir_all(fixture.root.join("nested/leaf")).unwrap();
    fixture.build();

    // The user adds a file inside a reviewed folder before approving.
    FsBackend::write(fixture.root.join("nested/leaf/late.txt"), b"late data").unwrap();
    let result = fixture.apply(true);

    assert!(
        fixture.root.join("nested/leaf/late.txt").exists(),
        "unreviewed contents must survive"
    );
    assert!(
        fixture.root.join("nested/leaf").is_dir(),
        "a non-empty folder must never be moved"
    );
    assert!(
        result.not_applied_count >= 1,
        "the unsafe folder action must report not-applied"
    );
}

#[test]
fn hidden_contents_block_empty_folder_cleanup() {
    let fixture = Fixture::new();
    FsBackend::write(fixture.root.join("keep.txt"), b"content").unwrap();
    FsBackend::create_dir_all(fixture.root.join("hidden")).unwrap();
    FsBackend::write(fixture.root.join("hidden/.secret"), b"private").unwrap();
    fixture.build();

    assert_eq!(
        fixture.store.summary().unwrap().empty_dirs,
        0,
        "a folder with hidden contents is not empty"
    );
    let result = fixture.apply(true);
    assert_eq!(result.empty_dirs_quarantined, 0);
    assert!(fixture.root.join("hidden/.secret").exists());
}

#[test]
fn legacy_forward_directory_delete_requires_review() {
    let fixture = Fixture::new();
    FsBackend::create_dir_all(fixture.root.join("empty")).unwrap();
    fixture.build();
    let conn = journal::open(&fixture.app.join("journal.db")).unwrap();
    let q = quarantine::Quarantine::open(&fixture.app).unwrap();
    let stale = tidyr_core::plan::Plan {
        root: fixture.root.clone(),
        actions: vec![PlanAction {
            id: "legacy".into(),
            action: Action::DeleteEmptyDir {
                path: fixture.root.join("empty"),
            },
            category: Category::FolderKosong,
            reason: "legacy".into(),
            bytes_affected: 0,
            enabled: true,
            group_id: None,
        }],
        ..Default::default()
    };
    let ctx = ApplyContext {
        journal_conn: &conn,
        quarantine: &q,
        app_data_dir: &fixture.app,
        large_batch_approved: true,
    };
    let result = apply::apply_plan(&stale, &ctx, &Default::default(), &null_order()).unwrap();
    assert_eq!(result.not_applied_count, 1);
    assert!(
        fixture.root.join("empty").is_dir(),
        "a persisted destructive action must not delete without review"
    );
}

#[test]
fn disabling_folder_cleanup_survives_a_keeper_change() {
    let fixture = Fixture::new();
    FsBackend::write(fixture.root.join("dup-a.txt"), b"same bytes here").unwrap();
    FsBackend::write(fixture.root.join("dup-b.txt"), b"same bytes here").unwrap();
    FsBackend::create_dir_all(fixture.root.join("empty")).unwrap();
    fixture.build();
    let group = fixture.store.groups_page(0, 128).unwrap().items[0].clone();
    let members = fixture.store.members_page(&group.id, 0, 128).unwrap();
    let other = members
        .items
        .iter()
        .find(|member| member.id != group.keeper)
        .unwrap()
        .id;

    fixture
        .store
        .set_all_enabled(Some(Category::FolderKosong), false)
        .unwrap();
    fixture.store.set_keeper(&group.id, other).unwrap();

    let folder_actions = fixture.actions();
    let folders: Vec<&PlanAction> = folder_actions
        .iter()
        .filter(|action| action.category == Category::FolderKosong)
        .collect();
    assert!(!folders.is_empty(), "the folder action is rebuilt");
    assert!(
        folders.iter().all(|action| !action.enabled),
        "a deliberate folder opt-out must survive keeper changes"
    );
}

#[test]
fn empty_quarantine_uses_real_filesystem_paths_and_survives_restart() {
    let fixture = Fixture::new();
    FsBackend::write(fixture.root.join("keep.bin"), b"keep me").unwrap();
    FsBackend::write(fixture.root.join("zero.bin"), b"").unwrap();
    FsBackend::create_dir_all(fixture.root.join("outer/inner")).unwrap();
    fixture.build();
    let result = fixture.apply(true);
    assert_eq!(result.empty_dirs_quarantined, 2);
    assert_eq!(result.files_quarantined, 1);
    assert_eq!(result.not_applied_count, 0, "{:?}", result.outcomes);

    // Drop every handle (process-death analogue), reopen, and undo.
    drop(fixture.store);
    let store = PlanStore::open(&fixture.app.join("cache.db")).unwrap();
    let conn = journal::open(&fixture.app.join("journal.db")).unwrap();
    let q = quarantine::Quarantine::open(&fixture.app).unwrap();
    let undone = apply::undo_session_store(&conn, &q, &result.session_id, &store).unwrap();
    assert_eq!(undone.failed_count, 0, "{:?}", undone.outcomes);
    assert!(fixture.root.join("zero.bin").is_file());
    assert!(fixture.root.join("outer/inner").is_dir());
    assert!(fixture.root.join("keep.bin").is_file());
}
