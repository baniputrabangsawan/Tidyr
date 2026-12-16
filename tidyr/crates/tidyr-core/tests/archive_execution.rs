//! Journaled execution of an approved ZIP proposal: verify-before-move,
//! crash recovery, and undo identity. Fixture paths only; no user folders.
//! Requires the `zip-archive` feature: without it there is no codec to verify.
#![cfg(feature = "zip-archive")]

use std::io::Read;
use std::path::{Path, PathBuf};

use tidyr_core::apply::{self, ActionStatus, ApplyContext, ApplyProgress};
use tidyr_core::backend::FsBackend;
use tidyr_core::catalog::PlanStore;
use tidyr_core::keeper::KeeperConfig;
use tidyr_core::plan::{Action, Category, PlanAction};
use tidyr_core::quarantine::Quarantine;
use tidyr_core::scan::CancelFlag;
use tidyr_core::{journal, rules};

const NOW: i64 = 1_795_737_600;
const DAY: i64 = 86_400;

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    app: PathBuf,
    store: PlanStore,
    journal: rusqlite::Connection,
    quarantine: Quarantine,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("files");
        let app = dir.path().join("app");
        FsBackend::create_dir_all(&root).unwrap();
        let store = PlanStore::open(&app.join("cache.db")).unwrap();
        let journal = journal::open(&app.join("journal.db")).unwrap();
        let quarantine = Quarantine::open(&app).unwrap();
        Self {
            _dir: dir,
            root,
            app,
            store,
            journal,
            quarantine,
        }
    }

    fn write(&self, name: &str, bytes: &[u8], mtime: i64) -> PathBuf {
        let path = self.root.join(name);
        FsBackend::create_dir_all(path.parent().unwrap()).unwrap();
        FsBackend::write(&path, bytes).unwrap();
        filetime::set_file_mtime(&path, filetime::FileTime::from_unix_time(mtime, 0)).unwrap();
        path
    }

    fn scan(&self) {
        let source = tidyr_core::source::SourceId::from(self.root.clone());
        self.store
            .scan(
                &FsBackend,
                tidyr_core::backend::ListingRoot::Directory(&source),
                &[],
                &tidyr_core::scan::ScanProgress::default(),
                &CancelFlag::new(),
            )
            .unwrap();
        self.store
            .dedupe(&FsBackend, &CancelFlag::new(), &|_, _| {})
            .unwrap();
        self.store
            .build_plan(
                &self.root,
                rules::OrganizeMode::ByType,
                &rules::RulesConfig::default(),
                &KeeperConfig::default(),
                NOW,
                &CancelFlag::new(),
            )
            .unwrap();
    }

    fn enable_archive(&self) {
        self.store
            .apply_archive_policy(
                &tidyr_core::archive::ArchiveConfig {
                    enabled: true,
                    min_age_days: 365,
                },
                NOW,
                &CancelFlag::new(),
            )
            .unwrap();
    }

    fn archive_action(&self) -> Option<PlanAction> {
        let page = self.store.page(0, 128).unwrap();
        page.plan
            .actions
            .iter()
            .find(|action| action.category == Category::Archive)
            .cloned()
    }

    fn apply_store(&self) -> apply::ApplyResult {
        let ctx = ApplyContext {
            journal_conn: &self.journal,
            quarantine: &self.quarantine,
            app_data_dir: &self.app,
            large_batch_approved: true,
        };
        apply::apply_store(
            &self.store,
            &ctx,
            &ApplyProgress::default(),
            &CancelFlag::new(),
        )
        .unwrap()
    }

    fn undo(&self, session_id: &str) -> Vec<apply::ActionOutcome> {
        apply::undo_session(&self.journal, &self.quarantine, session_id).unwrap()
    }
}

#[test]
fn applying_an_archive_creates_a_verified_zip_and_preserves_the_original_in_quarantine() {
    let fixture = Fixture::new();
    let bytes: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
    let source = fixture.write("Dokumen/annual.pdf", &bytes, NOW - 400 * DAY);
    fixture.scan();
    fixture.enable_archive();

    let action = fixture.archive_action().expect("an archive proposal");
    assert_eq!(
        action.action,
        Action::Archive {
            from: source.clone(),
            to: fixture.root.join("Arsip ZIP/Dokumen/annual.pdf.zip"),
        }
    );

    // The user selects the unchecked proposal, then applies.
    fixture
        .store
        .set_all_enabled(Some(Category::Archive), true)
        .unwrap();
    // The real review path: the catalog decides, the executor re-derives
    // verified snapshots per action. Nothing here trusts the page snapshot.
    let result = fixture.apply_store();
    eprintln!("OUTCOMES {:?}", result.outcomes);
    assert_eq!(result.not_applied_count, 0, "{:?}", result.outcomes);
    assert_eq!(result.files_quarantined, 1);

    let output = fixture.root.join("Arsip ZIP/Dokumen/annual.pdf.zip");
    assert!(output.exists());
    verify_zip(&output, "annual.pdf", &bytes);
    assert!(!source.exists(), "original moved");
    let quarantined = fixture
        .quarantine
        .list()
        .unwrap()
        .into_iter()
        .find(|record| record.original_path == source)
        .expect("original quarantined");
    assert_eq!(quarantined.size, bytes.len() as u64);
    assert_eq!(
        std::fs::read(&quarantined.stored_path).unwrap(),
        bytes,
        "quarantined original keeps its bytes"
    );
}

#[test]
fn an_interrupted_archive_never_overwrites_or_adopts_an_unknown_occupant() {
    // A crash mid-write leaves a partial, unowned ZIP next to the planned
    // destination and the source untouched. A retry must not overwrite that
    // occupant: it gets its own suffixed destination, and the partial bytes
    // survive for the user to inspect.
    let fixture = Fixture::new();
    let content = vec![0x41_u8; 150_000];
    let source = fixture.write("Dokumen/annual.pdf", &content, NOW - 400 * DAY);
    fixture.scan();
    fixture.enable_archive();
    let action = fixture.archive_action().unwrap();
    let destination = match &action.action {
        Action::Archive { to, .. } => to.clone(),
        _ => unreachable!(),
    };
    FsBackend::create_dir_all(destination.parent().unwrap()).unwrap();
    FsBackend::write(&destination, b"partial bytes").unwrap();

    fixture
        .store
        .set_all_enabled(Some(Category::Archive), true)
        .unwrap();
    let result = fixture.apply_store();
    assert_eq!(result.not_applied_count, 0, "{:?}", result.outcomes);
    assert_eq!(std::fs::read(&destination).unwrap(), b"partial bytes");
    // The real archive landed under the suffixed name and verifies cleanly.
    let suffixed = fixture.root.join("Arsip ZIP/Dokumen/annual.pdf (2).zip");
    verify_zip(&suffixed, "annual.pdf", &content);
    // The original is in the retention-controlled quarantine, still readable.
    let quarantined = fixture
        .quarantine
        .list()
        .unwrap()
        .into_iter()
        .find(|record| record.original_path == source)
        .expect("original quarantined");
    assert_eq!(std::fs::read(&quarantined.stored_path).unwrap(), content);
    assert!(!source.exists());
}

#[test]
fn undo_restores_the_original_and_retires_the_generated_zip_into_quarantine() {
    let fixture = Fixture::new();
    let content: Vec<u8> = (0..50_000u32).map(|i| (i % 199) as u8).collect();
    let source = fixture.write("Dokumen/annual.pdf", &content, NOW - 400 * DAY);
    fixture.scan();
    fixture.enable_archive();
    fixture
        .store
        .set_all_enabled(Some(Category::Archive), true)
        .unwrap();
    let result = fixture.apply_store();
    assert_eq!(result.not_applied_count, 0);
    let output = fixture.root.join("Arsip ZIP/Dokumen/annual.pdf.zip");
    assert!(output.exists());

    let undone = fixture.undo(&result.session_id);
    assert_eq!(
        undone
            .iter()
            .filter(|outcome| outcome.status == ActionStatus::Done)
            .count(),
        result.outcomes.len()
    );
    assert_eq!(std::fs::read(&source).unwrap(), content);
    assert!(!output.exists());

    let retired = fixture
        .quarantine
        .list()
        .unwrap()
        .into_iter()
        .find(|record| record.original_path == output)
        .expect("generated ZIP quarantined on undo");
    assert!(retired.stored_path.exists());
}

#[test]
fn undo_after_the_original_is_purged_fails_without_touching_anything() {
    let fixture = Fixture::new();
    let content = vec![0x22_u8; 40_000];
    let source = fixture.write("Dokumen/annual.pdf", &content, NOW - 400 * DAY);
    fixture.scan();
    fixture.enable_archive();
    fixture
        .store
        .set_all_enabled(Some(Category::Archive), true)
        .unwrap();
    let result = fixture.apply_store();
    assert_eq!(result.not_applied_count, 0);
    let quarantine_record = fixture
        .quarantine
        .list()
        .unwrap()
        .into_iter()
        .find(|record| record.original_path == source)
        .expect("original quarantined");
    // Retention passes before the user undoes: the original is purged.
    let after_retention = quarantine_record.quarantined_at + 31 * 86_400;
    let purged = fixture
        .quarantine
        .purge_expired(30, after_retention)
        .unwrap();
    assert_eq!(purged.count, 1, "{:?}", purged);

    let undone = fixture.undo(&result.session_id);
    assert!(
        undone
            .iter()
            .any(|outcome| outcome.status == ActionStatus::Failed),
        "{:?}",
        undone
    );
    assert!(!source.exists(), "no file can be conjured from nothing");
}

#[test]
fn the_planner_never_archives_a_duplicate_member_and_keeper_protection_survives() {
    let fixture = Fixture::new();
    let bytes = b"identical payload";
    let original = fixture.write("Dokumen/report.pdf", bytes, NOW - 400 * DAY);
    let copy = fixture.write("Downloads/report (1).pdf", bytes, NOW - 400 * DAY);
    fixture.scan();
    fixture.enable_archive();
    assert!(
        fixture.archive_action().is_none(),
        "duplicate members are excluded from archival"
    );
    let result = fixture.apply_store();
    assert_eq!(result.not_applied_count, 0);
    // The duplicate copy is quarantined by the ordinary plan, never archived,
    // and the keeper stays at its source.
    assert!(result.files_quarantined == 1, "{:?}", result.outcomes);
    assert!(original.exists());
    assert!(!copy.exists());
    assert!(!fixture
        .store
        .page(0, 128)
        .unwrap()
        .plan
        .actions
        .iter()
        .any(|action| matches!(action.action, Action::Archive { .. })),);
}

/// Independent verification of the generated archive: exactly one file entry
/// whose decompressed bytes equal the source, and no path traversal.
fn verify_zip(path: &Path, name: &str, content: &[u8]) {
    let file = std::fs::File::open(path).unwrap();
    let mut archive = zip::ZipArchive::new(file).unwrap();
    assert_eq!(archive.len(), 1, "one entry per proposal");
    let mut entry = archive.by_name(name).unwrap();
    assert!(entry.is_file());
    assert_eq!(entry.size(), content.len() as u64);
    let mut decompressed = Vec::new();
    entry.read_to_end(&mut decompressed).unwrap();
    assert_eq!(decompressed, content);
}
