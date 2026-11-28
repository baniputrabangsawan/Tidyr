//! F2: configurable, sortable, suggest-only review of large and old files.
//!
//! Every case uses a temp directory. Suggestions are the only thing these
//! tests enable. The invariants proven here are that the default policy is
//! inert, that paging is stable and complete past one page, and that an
//! approved suggestion is a reversible move which restores identity on undo.

use std::path::{Path, PathBuf};

use tidyr_core::apply::{self, ApplyContext};
use tidyr_core::backend::{FsBackend, ListingRoot};
use tidyr_core::catalog::{self, PlanStore, SuggestionSort};
use tidyr_core::keeper::KeeperConfig;
use tidyr_core::plan::{Action, Category, PlanAction};
use tidyr_core::rules::{
    LargeOldReviewConfig, OrganizeMode, RulesConfig, LARGE_REVIEW_BYTES_MAX,
    LARGE_REVIEW_BYTES_MIN, OLD_REVIEW_DAYS_MAX, OLD_REVIEW_DAYS_MIN,
};
use tidyr_core::scan::{CancelFlag, FileEntry, ScanProgress};
use tidyr_core::source::SourceId;
use tidyr_core::{journal, quarantine};

const NOW: i64 = 1_795_000_000;
const MEBI: u64 = 1024 * 1024;
const DAY: i64 = 86_400;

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

    /// Write a file with exactly `size` bytes and a pinned modification time.
    ///
    /// Content is derived from the path, so two fixtures are never accidental
    /// byte duplicates: the duplicate planner legitimately owns those. Callers
    /// place files in their classified folder so organization proposes no move
    /// and review is the only intention in play.
    fn write_sized(&self, name: &str, size: u64, mtime: i64) -> PathBuf {
        let path = self.root.join(name);
        if let Some(parent) = path.parent() {
            FsBackend::create_dir_all(parent).unwrap();
        }
        let key = path.to_string_lossy().into_owned().into_bytes();
        let mut bytes = vec![0u8; size as usize];
        for (index, slot) in bytes.iter_mut().enumerate() {
            *slot = key[index % key.len()]
                .wrapping_mul(31)
                .wrapping_add((index / key.len()) as u8);
        }
        FsBackend::write(&path, &bytes).unwrap();
        filetime::set_file_mtime(&path, filetime::FileTime::from_unix_time(mtime, 0)).unwrap();
        path
    }

    fn build(&self, review: &LargeOldReviewConfig) {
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
            .build_plan_reviewed(
                &self.root,
                OrganizeMode::ByType,
                &RulesConfig::default(),
                &KeeperConfig::default(),
                review,
                NOW,
                &CancelFlag::new(),
            )
            .unwrap();
    }

    fn actions(&self) -> Vec<PlanAction> {
        let mut out = Vec::new();
        let mut after = 0;
        loop {
            let page = self.store.page_filtered(after, 128, None).unwrap();
            out.extend(page.plan.actions);
            match page.next {
                Some(next) => after = next,
                None => break,
            }
        }
        out
    }

    /// Walk every page of one ordering, exactly as a shell would.
    fn suggestions(&self, sort: SuggestionSort) -> Vec<catalog::SuggestionRow> {
        let mut out = Vec::new();
        let mut cursor = None;
        loop {
            let page = self
                .store
                .suggestions_page(sort, cursor.as_ref(), catalog::PAGE_SIZE)
                .unwrap();
            out.extend(page.items);
            match page.next {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        out
    }

    fn apply(&self) -> apply::ApplyResult {
        let conn = journal::open(&self.app.join("journal.db")).unwrap();
        let q = quarantine::Quarantine::open(&self.app).unwrap();
        let ctx = ApplyContext {
            journal_conn: &conn,
            quarantine: &q,
            app_data_dir: &self.app,
            large_batch_approved: true,
        };
        apply::apply_store(&self.store, &ctx, &Default::default(), &CancelFlag::new()).unwrap()
    }

    fn undo(&self, result: &apply::ApplyResult) -> apply::UndoResult {
        let conn = journal::open(&self.app.join("journal.db")).unwrap();
        let q = quarantine::Quarantine::open(&self.app).unwrap();
        apply::undo_session_store(&conn, &q, &result.session_id, &self.store).unwrap()
    }
}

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
                out.push((relative, Some(quarantine::blake3_file(&path).unwrap())));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

fn review(
    large_files: bool,
    large_bytes: u64,
    old_files: bool,
    old_days: i64,
) -> LargeOldReviewConfig {
    LargeOldReviewConfig {
        large_files,
        large_bytes,
        old_files,
        old_days,
        categories: Vec::new(),
    }
}

fn entry(size: u64, mtime: i64) -> FileEntry {
    FileEntry {
        path: PathBuf::from("/review/file.bin"),
        size,
        mtime,
        is_readonly: false,
        file_id: None,
    }
}

#[test]
fn review_thresholds_reject_out_of_range_values() {
    let base = review(true, LARGE_REVIEW_BYTES_MIN, true, OLD_REVIEW_DAYS_MIN);
    base.validate().unwrap();
    assert!(base
        .reason_for(&entry(LARGE_REVIEW_BYTES_MIN + 1, NOW - 2 * DAY), NOW)
        .is_some());

    let mut below_min = base.clone();
    below_min.large_bytes = LARGE_REVIEW_BYTES_MIN - 1;
    assert!(below_min.validate().is_err(), "below 1 MiB must be refused");

    let mut above_max = base.clone();
    above_max.large_bytes = LARGE_REVIEW_BYTES_MAX + 1;
    assert!(above_max.validate().is_err(), "above 1 TiB must be refused");

    let mut zero_days = base.clone();
    zero_days.old_days = OLD_REVIEW_DAYS_MIN - 1;
    assert!(zero_days.validate().is_err(), "0 days must be refused");

    let mut too_long = base;
    too_long.old_days = OLD_REVIEW_DAYS_MAX + 1;
    assert!(
        too_long.validate().is_err(),
        "over 100 years must be refused"
    );
}

#[test]
fn default_policy_produces_no_suggestions_and_changes_no_behavior() {
    let fixture = Fixture::new();
    fixture.write_sized("Lainnya/huge.bin", 2 * MEBI, NOW - 5_000 * DAY);
    fixture.write_sized("Dokumen/note.txt", 16, NOW - 5_000 * DAY);
    fixture.build(&LargeOldReviewConfig::default());

    let summary = fixture.store.summary().unwrap();
    assert_eq!(summary.suggestions, 0, "the default policy must be inert");
    assert_eq!(summary.suggestions_bytes, 0);
    let actions = fixture.actions();
    assert!(
        !actions.iter().any(|a| a.category == Category::Tinjauan),
        "nothing may be suggested while both rules are off: {actions:?}"
    );
}

#[test]
fn large_and_old_files_become_disabled_suggestions() {
    let fixture = Fixture::new();
    let large = fixture.write_sized("Lainnya/large.bin", 2 * MEBI, NOW - 10 * DAY);
    let old = fixture.write_sized("Dokumen/old.txt", 32, NOW - 800 * DAY);
    let both = fixture.write_sized("Lainnya/both.bin", 3 * MEBI, NOW - 800 * DAY);
    let fresh_small = fixture.write_sized("Dokumen/fresh.txt", 32, NOW - DAY);

    fixture.build(&review(true, MEBI, true, 365));

    let summary = fixture.store.summary().unwrap();
    assert_eq!(summary.suggestions, 3, "large, old, and both qualify");
    assert_eq!(
        summary.suggestions_bytes,
        5 * MEBI + 32,
        "suggestion bytes cover every reviewed file"
    );
    assert_eq!(
        summary.enabled_actions, 0,
        "suggestions never start enabled"
    );

    let review_actions: Vec<PlanAction> = fixture
        .actions()
        .into_iter()
        .filter(|a| a.category == Category::Tinjauan)
        .collect();
    assert_eq!(review_actions.len(), 3);
    for action in &review_actions {
        assert!(!action.enabled, "suggestions are disabled by construction");
        assert!(
            action.reason.contains("tidak dipilih otomatis"),
            "every suggestion carries an explicit reason: {}",
            action.reason
        );
        assert!(
            action.reason.contains("besar") || action.reason.contains("lama"),
            "the reason names the rule that matched: {}",
            action.reason
        );
        match &action.action {
            Action::Move { to, .. } => assert_eq!(
                to.parent(),
                Some(fixture.root.join("Tinjauan").as_path()),
                "review moves into the review folder"
            ),
            other => panic!("unexpected action: {other:?}"),
        }
    }
    let paths: Vec<PathBuf> = review_actions
        .iter()
        .filter_map(|a| a.action.target_path().map(Path::to_path_buf))
        .collect();
    assert!(paths.contains(&large) && paths.contains(&old) && paths.contains(&both));
    assert!(
        !paths.contains(&fresh_small),
        "a small fresh file must not be suggested"
    );
}

#[test]
fn thresholds_are_strict_and_category_scope_is_applied() {
    let fixture = Fixture::new();
    // Exactly at both thresholds: neither rule may match (strict comparisons).
    let edge = fixture.write_sized("Lainnya/edge.bin", 2 * MEBI, NOW - 30 * DAY);
    let clip = fixture.write_sized("Video/clip.mp4", 3 * MEBI, NOW - 30 * DAY);

    let mut config = review(true, 2 * MEBI, true, 30);
    fixture.build(&config);

    let paths: Vec<PathBuf> = fixture
        .suggestions(SuggestionSort::SizeDesc)
        .into_iter()
        .map(|row| row.path)
        .collect();
    assert!(
        !paths.contains(&edge),
        "equal size and equal age are excluded"
    );
    assert!(paths.contains(&clip));

    // Scope to images only: the video suggestion disappears.
    config.categories = vec![tidyr_core::classify::FileCategory::Gambar];
    fixture.build(&config);
    assert_eq!(
        fixture.store.summary().unwrap().suggestions,
        0,
        "category scope removes the video suggestion"
    );
}

#[test]
fn enable_disable_round_trip_persists_revision() {
    let fixture = Fixture::new();
    fixture.write_sized("Lainnya/large.bin", 2 * MEBI, NOW);
    fixture.build(&review(true, MEBI, false, 365));

    let plan_path = fixture.app.join("cache.db");
    let before = fixture.store.manifest(&plan_path).unwrap();
    assert_eq!(fixture.store.summary().unwrap().enabled_actions, 0);

    let id = fixture.suggestions(SuggestionSort::SizeDesc)[0].id.clone();
    let after_enable = fixture.store.set_enabled(&id, true).unwrap();
    assert_eq!(after_enable.enabled_actions, 1);
    let enabled = fixture.store.manifest(&plan_path).unwrap();
    assert_ne!(before.revision, enabled.revision, "toggle bumps revision");
    fixture.store.validate_manifest(&enabled).unwrap();

    let after_disable = fixture.store.set_enabled(&id, false).unwrap();
    assert_eq!(after_disable.enabled_actions, 0);
    let disabled = fixture.store.manifest(&plan_path).unwrap();
    assert!(
        disabled.revision > enabled.revision,
        "revision keeps moving forward"
    );
    assert!(fixture.store.validate_manifest(&disabled).is_ok());

    // Category-level toggling uses the same path and the same revision bump.
    let all_on = fixture
        .store
        .set_all_enabled(Some(Category::Tinjauan), true)
        .unwrap();
    assert_eq!(all_on.enabled_actions, 1);
    let all_off = fixture
        .store
        .set_all_enabled(Some(Category::Tinjauan), false)
        .unwrap();
    assert_eq!(all_off.enabled_actions, 0);
}

#[test]
fn sorting_pages_are_stable_and_cover_every_row() {
    let fixture = Fixture::new();
    // Three pages' worth of rows: PAGE_SIZE is 128. Old-file review keeps the
    // fixture cheap while every row still has a distinct size and mtime.
    let total = 300u64;
    let mut expected_sizes: Vec<u64> = Vec::new();
    for i in 0..total {
        let size = 4 + i;
        // Distinct mtimes, so the mtime ordering is unambiguous.
        fixture.write_sized(
            &format!("Lainnya/f{i:03}.bin"),
            size,
            NOW - 2 * DAY - i as i64,
        );
        expected_sizes.push(size);
    }
    fixture.build(&review(false, MEBI, true, 1));
    assert_eq!(fixture.store.summary().unwrap().suggestions, total as usize);

    let by_size = fixture.suggestions(SuggestionSort::SizeDesc);
    assert_eq!(by_size.len() as u64, total, "paging must not truncate rows");
    expected_sizes.sort_unstable_by(|a, b| b.cmp(a));
    let actual: Vec<u64> = by_size.iter().map(|row| row.size).collect();
    assert_eq!(actual, expected_sizes, "SQLite sorts size descending");

    let again = fixture.suggestions(SuggestionSort::SizeDesc);
    assert_eq!(
        again.iter().map(|row| row.id.clone()).collect::<Vec<_>>(),
        by_size.iter().map(|row| row.id.clone()).collect::<Vec<_>>(),
        "repeating a page sequence is stable"
    );

    let by_mtime = fixture.suggestions(SuggestionSort::MtimeAsc);
    assert_eq!(by_mtime.len() as u64, total);
    assert!(
        by_mtime.windows(2).all(|w| w[0].mtime <= w[1].mtime),
        "mtime pages are ascending"
    );

    let by_name = fixture.suggestions(SuggestionSort::NameAsc);
    assert_eq!(by_name.len() as u64, total);
    assert!(
        by_name.windows(2).all(|w| w[0].path <= w[1].path),
        "name pages are ascending"
    );

    let mut ids: Vec<String> = by_size.iter().map(|r| r.id.clone()).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len() as u64, total, "no row repeats across pages");
}

#[test]
fn a_suggestion_never_removes_or_overwrites_anything() {
    let fixture = Fixture::new();
    let large = fixture.write_sized("Dokumen/large.pdf", 2 * MEBI, NOW);
    fixture.build(&review(true, MEBI, false, 365));
    let rows = fixture.suggestions(SuggestionSort::SizeDesc);
    assert_eq!(rows.len(), 1, "only the large file is suggested");

    let planned = inventory(&fixture.root);
    fixture
        .store
        .set_all_enabled(Some(Category::Tinjauan), true)
        .unwrap();
    assert_eq!(
        inventory(&fixture.root),
        planned,
        "enabling a suggestion mutates nothing"
    );

    // A file appears at the reviewed destination after review, before apply.
    let occupant = fixture.write_sized("Tinjauan/large.pdf", 16, NOW);
    let occupant_bytes = std::fs::read(&occupant).unwrap();
    let before = inventory(&fixture.root);

    let result = fixture.apply();
    assert_eq!(result.not_applied_count, 0, "{:?}", result.outcomes);
    assert_eq!(result.files_moved, 1);
    assert_eq!(result.files_quarantined, 0, "review never quarantines");
    assert_eq!(
        std::fs::read(&occupant).unwrap(),
        occupant_bytes,
        "the existing destination is never overwritten"
    );
    assert!(!large.exists(), "the reviewed file left its old path");
    assert!(
        fixture.root.join("Tinjauan/large (2).pdf").exists(),
        "a free suffixed name is allocated instead"
    );

    let undone = fixture.undo(&result);
    assert_eq!(undone.failed_count, 0, "{:?}", undone.outcomes);
    assert_eq!(inventory(&fixture.root), before, "identity is restored");
    assert!(large.exists());
}

#[test]
fn enabled_suggestion_apply_and_undo_restores_identity() {
    let fixture = Fixture::new();
    let large = fixture.write_sized("Video/movie.mp4", 2 * MEBI, NOW - 2_000);
    let untouched = fixture.write_sized("Dokumen/notes.txt", 64, NOW - 100);
    let before = inventory(&fixture.root);

    fixture.build(&review(true, MEBI, true, 30));
    let rows = fixture.suggestions(SuggestionSort::SizeDesc);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].path, large);
    assert!(!rows[0].enabled);

    let summary = fixture.store.set_enabled(&rows[0].id, true).unwrap();
    assert_eq!(summary.enabled_actions, 1);
    assert!(
        fixture.suggestions(SuggestionSort::SizeDesc)[0].enabled,
        "the toggle round-trips to the paged view"
    );

    let result = fixture.apply();
    assert_eq!(result.not_applied_count, 0, "{:?}", result.outcomes);
    assert_eq!(result.files_moved, 1);
    assert_eq!(result.files_quarantined, 0, "review never quarantines");
    assert!(!large.exists(), "the approved file leaves its old path");
    assert!(fixture.root.join("Tinjauan/movie.mp4").exists());
    assert!(untouched.exists(), "unreviewed files are untouched");

    let undone = fixture.undo(&result);
    assert_eq!(undone.failed_count, 0, "{:?}", undone.outcomes);
    assert_eq!(
        inventory(&fixture.root),
        before,
        "undo restores exact paths and content"
    );
}

#[test]
fn old_file_review_ignores_unknown_mtime_and_keeps_fresh_files() {
    let fixture = Fixture::new();
    fixture.write_sized("Dokumen/aged.txt", 128, NOW - 400 * DAY);
    // An epoch mtime is "unknown", so it must never be called old.
    fixture.write_sized("Dokumen/unknown.txt", 128, 0);
    fixture.write_sized("Dokumen/fresh.txt", 128, NOW - DAY);

    fixture.build(&review(false, MEBI, true, 365));
    let rows = fixture.suggestions(SuggestionSort::MtimeAsc);
    let names: Vec<String> = rows
        .iter()
        .map(|row| row.path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["aged.txt".to_string()]);
    assert_eq!(rows[0].mtime, NOW - 400 * DAY);
    assert_eq!(rows[0].size, 128);
}

#[test]
fn stale_scan_identity_blocks_a_review_move() {
    let fixture = Fixture::new();
    let path = fixture.write_sized("Dokumen/changed.pdf", 2 * MEBI, NOW - 30 * DAY);
    fixture.build(&review(true, MEBI, false, 365));
    let rows = fixture.suggestions(SuggestionSort::SizeDesc);
    fixture.store.set_enabled(&rows[0].id, true).unwrap();

    // Content changes after review: the changed-since-scan gate must stop it.
    FsBackend::write(&path, b"different payload").unwrap();
    let result = fixture.apply();
    assert_eq!(result.files_moved, 0);
    assert!(path.exists(), "a changed file is never moved");
    assert_eq!(result.not_applied_count, 1);
}

#[test]
fn cursor_from_one_sort_is_ignored_by_another() {
    let fixture = Fixture::new();
    for i in 0..4u64 {
        fixture.write_sized(
            &format!("Lainnya/a{i}.bin"),
            8 + i,
            NOW - 2 * DAY - i as i64,
        );
    }
    fixture.build(&review(false, MEBI, true, 1));
    let page = fixture
        .store
        .suggestions_page(SuggestionSort::SizeDesc, None, 2)
        .unwrap();
    let cursor = page.next.expect("more rows than one page");
    assert_eq!(cursor.sort, SuggestionSort::SizeDesc);

    // Replaying a size cursor against the name ordering restarts cleanly.
    let restarted = fixture
        .store
        .suggestions_page(SuggestionSort::NameAsc, Some(&cursor), 10)
        .unwrap();
    assert_eq!(restarted.items.len(), 4);
}
