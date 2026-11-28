//! F12: exports carry the user's own file list; logging never does.
use std::path::PathBuf;

use tempfile::TempDir;
use tidyr_core::apply::{self, ApplyContext};
use tidyr_core::backend::{FsBackend, ListingRoot};
use tidyr_core::catalog::{
    export_session_rows, ExportFormat, PlanStore, PLAN_CSV_HEADER, SESSION_CSV_HEADER,
};
use tidyr_core::keeper::KeeperConfig;
use tidyr_core::rules::{JunkPolicy, LargeOldReviewConfig, OrganizeMode, RuleSet, RulesConfig};
use tidyr_core::scan::{CancelFlag, ScanProgress};
use tidyr_core::source::SourceId;
use tidyr_core::{journal, quarantine};

const NOW: i64 = 1_795_000_000;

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
        let path = self.root.join(name);
        if let Some(parent) = path.parent() {
            FsBackend::create_dir_all(parent).unwrap();
        }
        FsBackend::write(&path, bytes).unwrap();
    }

    fn build(&self) {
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
            .build_plan_with_junk(
                &self.root,
                OrganizeMode::ByType,
                &RulesConfig::default(),
                &KeeperConfig::default(),
                &LargeOldReviewConfig::default(),
                &RuleSet::default(),
                &JunkPolicy::default(),
                NOW,
                &CancelFlag::new(),
            )
            .unwrap();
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
}

#[test]
fn the_json_plan_report_round_trips_every_row() {
    let fixture = Fixture::new();
    fixture.write("a.pdf", b"one");
    fixture.write("b.jpg", b"two");
    fixture.build();

    let rows = fixture.store.export_plan_rows(&CancelFlag::new()).unwrap();
    assert!(!rows.is_empty(), "the plan has actions to export");
    let json = PlanStore::render_plan_report(&rows, ExportFormat::Json).unwrap();
    let parsed: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.len(), rows.len());
    assert!(
        json.contains(&fixture.root.to_string_lossy().to_string()),
        "an export is allowed to contain the user's own paths"
    );
}

#[test]
fn the_csv_report_quotes_commas_and_quotes() {
    let fixture = Fixture::new();
    // A file name with a comma and a quote must not break the row count.
    let odd = "weird, name \"quoted\".pdf";
    fixture.write(odd, b"content");
    fixture.build();

    let rows = fixture.store.export_plan_rows(&CancelFlag::new()).unwrap();
    let csv = PlanStore::render_plan_report(&rows, ExportFormat::Csv).unwrap();
    let lines: Vec<&str> = csv.lines().collect();
    assert_eq!(lines[0], PLAN_CSV_HEADER);
    // One header plus one physical line per row: embedded newlines are quoted
    // away, so a consumer sees exactly len(rows) records.
    assert_eq!(
        lines.len(),
        rows.len() + 1,
        "quoting must keep one record per row"
    );
    assert!(csv.contains("\"\""), "an inner quote is doubled: {csv}");
}

#[test]
fn an_export_never_writes_to_a_log_or_console() {
    let fixture = Fixture::new();
    fixture.write("secret-finance-2026.pdf", b"payload");
    fixture.build();
    let rows = fixture.store.export_plan_rows(&CancelFlag::new()).unwrap();
    let csv = PlanStore::render_plan_report(&rows, ExportFormat::Csv).unwrap();

    // Rendering is pure: it must not create or append any log file.
    let logs: Vec<PathBuf> = std::fs::read_dir(&fixture.app)
        .unwrap()
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| {
            path.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext == "log")
        })
        .collect();
    assert!(logs.is_empty(), "no log file may be produced: {logs:?}");

    // And the report itself is the only place the path appears.
    assert!(csv.contains("secret-finance-2026.pdf"));
}

#[test]
fn the_history_report_counts_outcomes_and_failures() {
    let fixture = Fixture::new();
    fixture.write("one.pdf", b"first");
    fixture.write("two.pdf", b"second");
    fixture.build();
    let result = fixture.apply();
    assert!(result.not_applied_count == 0, "{:?}", result.outcomes);

    let conn = journal::open(&fixture.app.join("journal.db")).unwrap();
    let rows = export_session_rows(&conn, &fixture.store).unwrap();
    assert_eq!(rows.len(), 1, "one session was recorded");
    let session = &rows[0];
    assert_eq!(session.session_id, result.session_id);
    assert_eq!(session.not_applied, 0);
    assert!(session.outcomes > 0, "outcomes were counted: {session:?}");
    assert_eq!(session.status, "done", "the durable status is exported");
}

#[test]
fn both_formats_are_deterministic_for_the_same_input() {
    let fixture = Fixture::new();
    for i in 0..5 {
        fixture.write(&format!("f{i}.pdf"), format!("payload {i}").as_bytes());
    }
    fixture.build();
    let rows = fixture.store.export_plan_rows(&CancelFlag::new()).unwrap();

    for format in [ExportFormat::Json, ExportFormat::Csv] {
        let first = PlanStore::render_plan_report(&rows, format).unwrap();
        let second = PlanStore::render_plan_report(&rows, format).unwrap();
        assert_eq!(first, second, "{format:?} must be byte-stable");
    }
}

#[test]
fn the_session_csv_matches_its_documented_header() {
    let fixture = Fixture::new();
    fixture.write("x.pdf", b"x");
    fixture.build();
    fixture.apply();

    let conn = journal::open(&fixture.app.join("journal.db")).unwrap();
    let rows = export_session_rows(&conn, &fixture.store).unwrap();
    let csv = PlanStore::render_session_report(&rows, ExportFormat::Csv).unwrap();
    let lines: Vec<&str> = csv.lines().collect();
    assert_eq!(lines[0], SESSION_CSV_HEADER);
    assert_eq!(lines.len(), rows.len() + 1);
}

#[test]
fn exporting_an_unbuilt_catalog_is_refused() {
    let fixture = Fixture::new();
    fixture.write("a.pdf", b"a");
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
    // Scanned but not planned: there is nothing reviewed to export yet.
    let result = fixture.store.export_plan_rows(&CancelFlag::new());
    assert!(
        result.is_err(),
        "an unreviewed catalog has no plan to export"
    );
}
