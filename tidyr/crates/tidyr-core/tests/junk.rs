//! F11: only allowlisted junk becomes quarantine; nothing is deleted.
use std::path::PathBuf;

use tempfile::TempDir;
use tidyr_core::apply::{self, ApplyContext};
use tidyr_core::backend::{FsBackend, ListingRoot};
use tidyr_core::catalog::PlanStore;
use tidyr_core::keeper::KeeperConfig;
use tidyr_core::plan::{Action, Category};
use tidyr_core::rules::{JunkPolicy, JunkRule, LargeOldReviewConfig, OrganizeMode, RulesConfig};
use tidyr_core::scan::{CancelFlag, ScanProgress};
use tidyr_core::source::SourceId;
use tidyr_core::{journal, quarantine};

const NOW: i64 = 1_795_000_000;
const DAY: i64 = 86_400;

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

    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.root.join(name);
        if let Some(parent) = path.parent() {
            FsBackend::create_dir_all(parent).unwrap();
        }
        FsBackend::write(&path, bytes).unwrap();
        path
    }

    fn build(&self, junk: &JunkPolicy) {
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
                &tidyr_core::rules::RuleSet::default(),
                junk,
                NOW,
                &CancelFlag::new(),
            )
            .unwrap();
    }

    fn junk_paths(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut after = 0;
        loop {
            let page = self
                .store
                .page_filtered(after, 128, Some(Category::Junk))
                .unwrap();
            for action in &page.plan.actions {
                if let Action::Quarantine { path, .. } = &action.action {
                    out.push(path.clone());
                }
            }
            match page.next {
                Some(next) => after = next,
                None => break,
            }
        }
        out.sort();
        out
    }
}

#[test]
fn the_policy_is_off_by_default() {
    let fixture = Fixture::new();
    fixture.write("leftover.tmp", b"junk");
    fixture.build(&JunkPolicy::default());
    assert!(
        fixture.junk_paths().is_empty(),
        "off means nothing is suggested"
    );
}

#[test]
fn allowlisted_extensions_become_quarantine_actions() {
    let fixture = Fixture::new();
    let tmp = fixture.write("cache.tmp", b"junk");
    let part = fixture.write("movie.mkv.part", b"partial");
    let keep = fixture.write("thesis.docx", b"important");
    fixture.build(&JunkPolicy {
        enabled: true,
        ..Default::default()
    });

    let junk = fixture.junk_paths();
    let mut expected = vec![part, tmp];
    expected.sort();
    assert_eq!(junk, expected, "exactly the allowlisted files: {junk:?}");
    assert!(!junk.contains(&keep), "documents are never junk");
}

#[test]
fn a_temp_file_outside_a_download_folder_is_still_allowlisted_by_extension() {
    // The rule is an extension allowlist, not "everywhere under Downloads"; this
    // test pins that behaviour so it is a deliberate property, not an accident.
    let fixture = Fixture::new();
    let tmp = fixture.write("project/build/output.tmp", b"build artifact");
    fixture.build(&JunkPolicy {
        enabled: true,
        ..Default::default()
    });
    assert_eq!(fixture.junk_paths(), vec![tmp.clone()]);
    // Quarantine, never deletion: the file still exists at plan time.
    assert!(tmp.is_file());
}

#[test]
fn old_installers_need_the_configured_age() {
    let fixture = Fixture::new();
    let old = fixture.write("setup.exe", b"installer");
    let fresh = fixture.write("new-setup.exe", b"installer");
    // Pin one file far in the past and leave the other freshly written.
    filetime::set_file_mtime(&old, filetime::FileTime::from_unix_time(NOW - 400 * DAY, 0)).unwrap();
    fixture.build(&JunkPolicy {
        enabled: true,
        rules: vec![JunkRule::OldInstaller { min_age_days: 90 }],
    });

    let junk = fixture.junk_paths();
    assert_eq!(junk, vec![old], "only the aged installer: {junk:?}");
    assert!(fresh.is_file(), "a fresh installer stays untouched");
}

#[test]
fn an_invalid_policy_is_rejected() {
    for bad in [
        JunkPolicy {
            enabled: true,
            rules: vec![JunkRule::TempExtension { extensions: vec![] }],
        },
        JunkPolicy {
            enabled: true,
            rules: vec![JunkRule::TempExtension {
                extensions: vec!["a/b".to_string()],
            }],
        },
        JunkPolicy {
            enabled: true,
            rules: vec![JunkRule::NamePattern {
                contains: "  ".to_string(),
            }],
        },
        JunkPolicy {
            enabled: true,
            rules: vec![JunkRule::OldInstaller { min_age_days: -1 }],
        },
    ] {
        assert!(bad.validate().is_err(), "must reject {bad:?}");
    }
    assert!(JunkPolicy::default().validate().is_ok());
}

#[test]
fn junk_is_quarantined_and_restorable_within_retention() {
    let fixture = Fixture::new();
    let tmp = fixture.write("leftover.tmp", b"junk bytes");
    let hash = tidyr_core::quarantine::blake3_file(&tmp).unwrap();
    fixture.build(&JunkPolicy {
        enabled: true,
        rules: vec![JunkRule::TempExtension {
            extensions: vec!["tmp".to_string()],
        }],
    });

    let conn = journal::open(&fixture.app.join("journal.db")).unwrap();
    let q = quarantine::Quarantine::open(&fixture.app).unwrap();
    let ctx = ApplyContext {
        journal_conn: &conn,
        quarantine: &q,
        app_data_dir: &fixture.app,
        large_batch_approved: true,
    };
    let result = apply::apply_store(
        &fixture.store,
        &ctx,
        &Default::default(),
        &CancelFlag::new(),
    )
    .unwrap();
    assert_eq!(result.not_applied_count, 0, "{:?}", result.outcomes);
    assert!(!tmp.exists(), "junk left its original path");
    assert_eq!(
        result.files_quarantined, 1,
        "junk is quarantined, not deleted"
    );

    let restored =
        apply::undo_session_store(&conn, &q, &result.session_id, &fixture.store).unwrap();
    assert_eq!(restored.failed_count, 0, "{:?}", restored.outcomes);
    assert!(tmp.is_file());
    assert_eq!(
        tidyr_core::quarantine::blake3_file(&tmp).unwrap(),
        hash,
        "content is byte-identical after restore"
    );
}

#[test]
fn junk_never_claims_a_file_the_plan_already_handles() {
    let fixture = Fixture::new();
    // A duplicate pair of `.tmp` files: the duplicate planner owns one of them.
    let payload = vec![b'j'; 400];
    fixture.write("a.tmp", &payload);
    fixture.write("b.tmp", &payload);
    fixture.build(&JunkPolicy {
        enabled: true,
        rules: vec![JunkRule::TempExtension {
            extensions: vec!["tmp".to_string()],
        }],
    });

    let junk = fixture.junk_paths();
    let duplicates: usize = fixture
        .store
        .connection()
        .query_row(
            "SELECT count(*) FROM scan_actions WHERE category=?1",
            [serde_json::to_string(&Category::Junk).unwrap()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(junk.len(), duplicates);
    // Each path appears at most once across the whole plan.
    let mut after = 0;
    let mut seen = std::collections::HashSet::new();
    loop {
        let page = fixture.store.page_filtered(after, 128, None).unwrap();
        for action in &page.plan.actions {
            if let Some(path) = action.action.target_path() {
                assert!(
                    seen.insert(path.to_path_buf()),
                    "a path was planned twice: {path:?}"
                );
            }
        }
        match page.next {
            Some(next) => after = next,
            None => break,
        }
    }
}
