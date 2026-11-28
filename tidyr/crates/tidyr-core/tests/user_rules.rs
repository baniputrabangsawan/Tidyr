//! F8: declarative rules are ordered, validating, and produce only reversible
//! Move/Rename actions through the existing executor.
use std::path::PathBuf;

use tempfile::TempDir;
use tidyr_core::apply::{self, ApplyContext};
use tidyr_core::backend::{FsBackend, ListingRoot};
use tidyr_core::catalog::PlanStore;
use tidyr_core::keeper::KeeperConfig;
use tidyr_core::plan::{Action, Category};
use tidyr_core::rules::{
    render_rename_template, OrganizeMode, RuleAction, RuleCondition, RuleSet, RulesConfig, UserRule,
};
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

    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.root.join(name);
        if let Some(parent) = path.parent() {
            FsBackend::create_dir_all(parent).unwrap();
        }
        FsBackend::write(&path, bytes).unwrap();
        path
    }

    fn build(&self, rules: &RuleSet) {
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
            .build_plan_with_rules(
                &self.root,
                OrganizeMode::ByType,
                &RulesConfig::default(),
                &KeeperConfig::default(),
                &tidyr_core::rules::LargeOldReviewConfig::default(),
                rules,
                NOW,
                &CancelFlag::new(),
            )
            .unwrap();
    }

    fn rule_actions(&self) -> Vec<tidyr_core::plan::PlanAction> {
        let mut out = Vec::new();
        let mut after = 0;
        loop {
            let page = self
                .store
                .page_filtered(after, 128, Some(Category::Rules))
                .unwrap();
            out.extend(page.plan.actions.iter().cloned());
            match page.next {
                Some(next) => after = next,
                None => break,
            }
        }
        out
    }
}

fn rule(id: &str, condition: RuleCondition, action: RuleAction) -> UserRule {
    UserRule {
        id: id.to_string(),
        condition,
        action,
        enabled: true,
    }
}

#[test]
fn a_name_glob_moves_matching_files_only() {
    let fixture = Fixture::new();
    fixture.write("invoice-2024.pdf", b"invoice content");
    fixture.write("notes.txt", b"unrelated notes");
    fixture.build(&RuleSet {
        rules: vec![rule(
            "invoices",
            RuleCondition {
                name_glob: Some("invoice*.pdf".into()),
                ..Default::default()
            },
            RuleAction::Move {
                dest: "Keuangan".into(),
            },
        )],
    });

    let actions = fixture.rule_actions();
    assert_eq!(actions.len(), 1, "only the matching file: {actions:?}");
    match &actions[0].action {
        Action::Move { from, to } => {
            assert!(from.ends_with("invoice-2024.pdf"));
            assert_eq!(to, &fixture.root.join("Keuangan").join("invoice-2024.pdf"));
        }
        other => panic!("expected a move, got {other:?}"),
    }
}

#[test]
fn first_match_wins_and_later_rules_do_not_stack() {
    let fixture = Fixture::new();
    fixture.write("report.pdf", b"report body");
    fixture.build(&RuleSet {
        rules: vec![
            rule(
                "first",
                RuleCondition {
                    extension: Some("pdf".into()),
                    ..Default::default()
                },
                RuleAction::Move {
                    dest: "Pertama".into(),
                },
            ),
            rule(
                "second",
                RuleCondition {
                    extension: Some("pdf".into()),
                    ..Default::default()
                },
                RuleAction::Move {
                    dest: "Kedua".into(),
                },
            ),
        ],
    });

    let actions = fixture.rule_actions();
    assert_eq!(actions.len(), 1, "one file, one rule: {actions:?}");
    match &actions[0].action {
        Action::Move { to, .. } => assert_eq!(to, &fixture.root.join("Pertama").join("report.pdf")),
        other => panic!("expected a move, got {other:?}"),
    }
}

#[test]
fn disabled_rules_produce_nothing() {
    let fixture = Fixture::new();
    fixture.write("a.pdf", b"single document");
    let mut disabled = rule(
        "off",
        RuleCondition {
            extension: Some("pdf".into()),
            ..Default::default()
        },
        RuleAction::Move { dest: "X".into() },
    );
    disabled.enabled = false;
    fixture.build(&RuleSet {
        rules: vec![disabled],
    });
    assert!(fixture.rule_actions().is_empty());
}

#[test]
fn size_age_folder_and_category_conditions_compose() {
    let fixture = Fixture::new();
    fixture.write("big.mp4", &vec![b'v'; 4_000]);
    fixture.write("small.mp4", b"tiny clip");
    fixture.write("old.pdf", b"aged document");

    fixture.build(&RuleSet {
        rules: vec![
            rule(
                "large-video",
                RuleCondition {
                    min_bytes: Some(1_000),
                    category: Some(tidyr_core::classify::FileCategory::Video),
                    ..Default::default()
                },
                RuleAction::Move {
                    dest: "VideoBesar".into(),
                },
            ),
            rule(
                "older-docs",
                RuleCondition {
                    min_age_days: Some(1),
                    category: Some(tidyr_core::classify::FileCategory::Dokumen),
                    ..Default::default()
                },
                RuleAction::Move {
                    dest: "DokumenLama".into(),
                },
            ),
        ],
    });

    let actions = fixture.rule_actions();
    let targets: Vec<String> = actions
        .iter()
        .filter_map(|a| match &a.action {
            Action::Move { from, .. } => {
                Some(from.file_name().unwrap().to_string_lossy().into_owned())
            }
            _ => None,
        })
        .collect();
    assert_eq!(targets, vec!["big.mp4".to_string()], "{actions:?}");
}

#[test]
fn a_rename_template_renders_name_extension_and_date() {
    let fixture = Fixture::new();
    let path = fixture.write("photo.jpg", b"img");
    let entry = tidyr_core::scan::FileEntry {
        path: path.clone(),
        size: 3,
        mtime: NOW,
        is_readonly: false,
        file_id: None,
    };
    let rendered = render_rename_template("liburan-{date}-{name}.{ext}", &entry).unwrap();
    assert!(rendered.starts_with("liburan-20"), "{rendered}");
    assert!(rendered.ends_with("photo.jpg"), "{rendered}");
    assert!(
        !rendered.contains('{'),
        "no placeholder survives: {rendered}"
    );
}

#[test]
fn invalid_rules_are_rejected_whole() {
    let cases = vec![
        rule(
            "",
            RuleCondition {
                extension: Some("pdf".into()),
                ..Default::default()
            },
            RuleAction::Move { dest: "X".into() },
        ),
        rule(
            "empty-condition",
            RuleCondition::default(),
            RuleAction::Move { dest: "X".into() },
        ),
        rule(
            "escaping-dest",
            RuleCondition {
                extension: Some("pdf".into()),
                ..Default::default()
            },
            RuleAction::Move {
                dest: "../outside".into(),
            },
        ),
        rule(
            "template-loses-name",
            RuleCondition {
                extension: Some("pdf".into()),
                ..Default::default()
            },
            RuleAction::Rename {
                template: "fixed.pdf".into(),
            },
        ),
        rule(
            "inverted-range",
            RuleCondition {
                min_bytes: Some(10),
                max_bytes: Some(1),
                ..Default::default()
            },
            RuleAction::Move { dest: "X".into() },
        ),
    ];
    for bad in cases {
        let set = RuleSet {
            rules: vec![bad.clone()],
        };
        assert!(set.validate().is_err(), "must reject {bad:?}");
    }

    let duplicate_ids = RuleSet {
        rules: vec![
            rule(
                "same",
                RuleCondition {
                    extension: Some("pdf".into()),
                    ..Default::default()
                },
                RuleAction::Move { dest: "A".into() },
            ),
            rule(
                "same",
                RuleCondition {
                    extension: Some("txt".into()),
                    ..Default::default()
                },
                RuleAction::Move { dest: "B".into() },
            ),
        ],
    };
    assert!(duplicate_ids.validate().is_err(), "ids must be unique");
}

#[test]
fn a_rule_action_applies_and_undos_like_any_other_move() {
    let fixture = Fixture::new();
    let source = fixture.write("invoice-1.pdf", b"invoice bytes");
    let before = tidyr_core::quarantine::blake3_file(&source).unwrap();
    fixture.build(&RuleSet {
        rules: vec![rule(
            "invoices",
            RuleCondition {
                name_glob: Some("invoice*".into()),
                ..Default::default()
            },
            RuleAction::Move {
                dest: "Keuangan".into(),
            },
        )],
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
    let moved = fixture.root.join("Keuangan").join("invoice-1.pdf");
    assert!(moved.is_file(), "the rule moved the file");
    assert!(!source.exists());

    let undone = apply::undo_session_store(&conn, &q, &result.session_id, &fixture.store).unwrap();
    assert_eq!(undone.failed_count, 0, "{:?}", undone.outcomes);
    assert!(source.is_file(), "undo restored the original path");
    assert_eq!(
        tidyr_core::quarantine::blake3_file(&source).unwrap(),
        before
    );
}

#[test]
fn a_rule_never_claims_a_file_the_plan_quarantines() {
    let fixture = Fixture::new();
    let payload = vec![b'd'; 500];
    fixture.write("dup-a.pdf", &payload);
    fixture.write("dup-b.pdf", &payload);
    fixture.build(&RuleSet {
        rules: vec![rule(
            "all-pdf",
            RuleCondition {
                extension: Some("pdf".into()),
                ..Default::default()
            },
            RuleAction::Move {
                dest: "SemuaPDF".into(),
            },
        )],
    });

    let rule_targets: Vec<String> = fixture
        .rule_actions()
        .iter()
        .filter_map(|a| {
            a.action
                .target_path()
                .map(|p| p.to_string_lossy().into_owned())
        })
        .collect();
    assert_eq!(
        rule_targets.len(),
        1,
        "the quarantined duplicate is left to the quarantine plan: {rule_targets:?}"
    );
}
