use std::path::{Path, PathBuf};

use tidyr_core::archive::{ArchiveConfig, ARCHIVE_FOLDER};
use tidyr_core::backend::FsBackend;
use tidyr_core::catalog::{ExportFormat, PlanStore};
use tidyr_core::keeper::KeeperConfig;
use tidyr_core::plan::{self, Action, Category, PlanAction};
use tidyr_core::rules::{
    Exclusions, JunkPolicy, LargeOldReviewConfig, OrganizeMode, RuleSet, RulesConfig,
};
use tidyr_core::scan::{CancelFlag, ScanProgress};
use tidyr_core::source::SourceId;

const NOW: i64 = 1_795_000_000;
const DAY: i64 = 86_400;

struct Fixture {
    dir: tempfile::TempDir,
    roots: Vec<PathBuf>,
    store: PlanStore,
}

impl Fixture {
    fn new(names: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let roots = names
            .iter()
            .map(|name| {
                let root = dir.path().join(name);
                FsBackend::create_dir_all(&root).unwrap();
                root
            })
            .collect();
        let store = PlanStore::open(&dir.path().join("app/cache.db")).unwrap();
        Self { dir, roots, store }
    }

    fn write(&self, root: usize, name: &str, bytes: &[u8], mtime: i64) -> PathBuf {
        let path = self.roots[root].join(name);
        FsBackend::create_dir_all(path.parent().unwrap()).unwrap();
        FsBackend::write(&path, bytes).unwrap();
        filetime::set_file_mtime(&path, filetime::FileTime::from_unix_time(mtime, 0)).unwrap();
        path
    }

    fn build(
        &self,
        review: &LargeOldReviewConfig,
        rules: &RuleSet,
        junk: &JunkPolicy,
        exclusions: &Exclusions,
    ) {
        let sources: Vec<_> = self.roots.iter().cloned().map(SourceId::from).collect();
        self.store
            .scan_many(
                &FsBackend,
                &sources,
                exclusions,
                &ScanProgress::default(),
                &CancelFlag::new(),
            )
            .unwrap();
        self.store
            .dedupe(&FsBackend, &CancelFlag::new(), &|_, _| {})
            .unwrap();
        self.store
            .build_plan_with_junk(
                &self.roots[0],
                OrganizeMode::ByType,
                &RulesConfig::default(),
                &KeeperConfig::default(),
                review,
                rules,
                junk,
                NOW,
                &CancelFlag::new(),
            )
            .unwrap();
    }

    fn build_default(&self) {
        self.build(
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
        );
    }

    fn policy(&self) {
        self.store
            .apply_archive_policy(
                &ArchiveConfig {
                    enabled: true,
                    min_age_days: 365,
                },
                NOW,
                &CancelFlag::new(),
            )
            .unwrap();
    }

    fn actions(&self) -> Vec<PlanAction> {
        let mut actions = Vec::new();
        let mut after = 0;
        loop {
            let page = self.store.page(after, 128).unwrap();
            actions.extend(page.plan.actions);
            match page.next {
                Some(next) => after = next,
                None => break,
            }
        }
        actions
    }

    fn archives(&self) -> Vec<PlanAction> {
        self.actions()
            .into_iter()
            .filter(|a| a.category == Category::Archive)
            .collect()
    }
}

#[test]
fn default_policy_is_a_no_io_noop_even_without_a_scan() {
    let fixture = Fixture::new(&["files"]);
    let cancel = CancelFlag::new();
    cancel.cancel();
    fixture
        .store
        .apply_archive_policy(&ArchiveConfig::default(), NOW, &cancel)
        .unwrap();
    assert_eq!(std::fs::read_dir(&fixture.roots[0]).unwrap().count(), 0);
    assert!(!fixture.roots[0].join(ARCHIVE_FOLDER).exists());
    let config: ArchiveConfig = serde_json::from_str("{}").unwrap();
    assert!(!config.enabled);
    assert_eq!(config.min_age_days, 365);
    for days in [0, 3651] {
        assert!(ArchiveConfig {
            enabled: false,
            min_age_days: days
        }
        .validate()
        .is_err());
    }
    let summary: plan::PlanSummary = serde_json::from_str(
        r#"{"files_found":0,"duplicate_files":0,"duplicate_groups":0,"bytes_reclaimable":0,"photos_to_move":0,"installers_archived":0,"empty_dirs":0,"total_actions":0,"enabled_actions":0}"#
    ).unwrap();
    assert_eq!((summary.zip_archives, summary.archive_bytes), (0, 0));
}

#[cfg(not(feature = "zip-archive"))]
#[test]
fn enabled_policy_requires_the_compile_feature() {
    let fixture = Fixture::new(&["files"]);
    let error = fixture
        .store
        .apply_archive_policy(
            &ArchiveConfig {
                enabled: true,
                min_age_days: 365,
            },
            NOW,
            &CancelFlag::new(),
        )
        .unwrap_err();
    assert!(error.to_string().contains("zip-archive-feature-disabled"));
}

#[cfg(feature = "zip-archive")]
#[test]
fn cutoff_is_strict_unknown_time_is_skipped_and_pre_epoch_is_real() {
    let fixture = Fixture::new(&["files"]);
    let old = fixture.write(0, "Dokumen/old.txt", b"older", NOW - 365 * DAY - 1);
    fixture.write(0, "Dokumen/boundary.txt", b"boundary", NOW - 365 * DAY);
    fixture.write(0, "Dokumen/recent.txt", b"recent", NOW - DAY);
    fixture.write(0, "Dokumen/unknown.txt", b"unknown", 0);
    let pre_epoch = fixture.write(0, "Dokumen/pre-epoch.txt", b"pre epoch", -1);
    fixture.write(0, "Dokumen/empty.txt", b"", NOW - 500 * DAY);
    fixture.build_default();
    fixture.policy();
    let sources: Vec<_> = fixture
        .archives()
        .iter()
        .map(|a| a.action.target_path().unwrap().to_path_buf())
        .collect();
    assert_eq!(sources.len(), 2);
    assert!(sources.contains(&old));
    assert!(sources.contains(&pre_epoch));
}

#[cfg(feature = "zip-archive")]
#[test]
fn owning_roots_keep_relative_paths_and_existing_extensions() {
    let fixture = Fixture::new(&["first", "second"]);
    for (root, bytes) in [(0, b"one".as_slice()), (1, b"two".as_slice())] {
        fixture.write(root, "nested/report.final.pdf", bytes, NOW - 500 * DAY);
    }
    fixture.build_default();
    fixture.policy();
    let actions = fixture.archives();
    assert_eq!(actions.len(), 2);
    for action in &actions {
        let Action::Archive { from, to } = &action.action else {
            panic!("not archive")
        };
        let owner = fixture
            .roots
            .iter()
            .find(|root| from.starts_with(root))
            .unwrap();
        assert_eq!(*to, owner.join("Arsip ZIP/nested/report.final.pdf.zip"));
        assert!(!action.enabled);
    }
    for action in actions {
        fixture.store.set_enabled(&action.id, true).unwrap();
    }
    let preview = fixture.store.preview_page(0, 128).unwrap();
    for root in &fixture.roots {
        assert_eq!(preview.dirs[&root.join("nested")].files_after, 0);
        assert_eq!(preview.dirs[&root.join("Arsip ZIP/nested")].files_after, 1);
    }
}

#[cfg(feature = "zip-archive")]
#[test]
fn duplicate_groups_archives_exclusions_and_explicit_intents_win() {
    use tidyr_core::rules::{ExclusionRule, RuleAction, RuleCondition, UserRule};
    let fixture = Fixture::new(&["files"]);
    let age = NOW - 500 * DAY;
    fixture.write(0, "dup-one.txt", b"identical", age);
    fixture.write(0, "dup-two.txt", b"identical", age);
    fixture.write(0, "already.ZIP", b"already zip", age);
    fixture.write(0, "Arsip ZIP/nested/original.txt", b"already filed", age);
    let ruled = fixture.write(0, "ruled.txt", b"user rule", age);
    fixture.write(0, "leftover.tmp", b"junk bytes", age);
    fixture.write(0, "excluded/private.txt", b"excluded", age);
    let chosen = fixture.write(0, "chosen.txt", b"explicit rename", age);
    let enabled_review = fixture.write(0, "reviewed.txt", b"explicit review", age);
    let rules = RuleSet {
        rules: vec![UserRule {
            id: "explicit".into(),
            enabled: true,
            condition: RuleCondition {
                name_glob: Some("ruled.txt".into()),
                ..Default::default()
            },
            action: RuleAction::Move {
                dest: "Chosen".into(),
            },
        }],
    };
    let exclusions = Exclusions {
        rules: vec![ExclusionRule::Folder {
            path: fixture.roots[0].join("excluded"),
        }],
    };
    fixture.build(
        &LargeOldReviewConfig {
            old_files: true,
            ..Default::default()
        },
        &rules,
        &JunkPolicy {
            enabled: true,
            ..Default::default()
        },
        &exclusions,
    );
    let review_action = fixture
        .actions()
        .into_iter()
        .find(|a| a.action.target_path() == Some(enabled_review.as_path()))
        .unwrap();
    fixture.store.set_enabled(&review_action.id, true).unwrap();
    fixture
        .store
        .connection()
        .execute(
            "DELETE FROM scan_actions WHERE source_path=?1",
            [chosen.to_string_lossy()],
        )
        .unwrap();
    fixture
        .store
        .insert_action_public(&PlanAction {
            id: "rename-choice".into(),
            action: Action::Rename {
                from: chosen.clone(),
                to: chosen.with_file_name("renamed.txt"),
            },
            category: Category::Rename,
            reason: "explicit".into(),
            bytes_affected: 15,
            enabled: false,
            group_id: None,
        })
        .unwrap();
    fixture.policy();
    assert!(fixture.archives().is_empty());
    assert_eq!(
        fixture
            .actions()
            .iter()
            .filter(|a| a.action.target_path() == Some(ruled.as_path()))
            .count(),
        1
    );
    assert!(fixture
        .actions()
        .iter()
        .any(|a| a.category == Category::Rules));
}

#[cfg(feature = "zip-archive")]
#[test]
fn archive_replaces_only_cosmetic_or_disabled_review_and_preserves_cleanup_truth() {
    let fixture = Fixture::new(&["files"]);
    let source = fixture.write(0, "nested/photo.jpg", b"photo content", NOW - 500 * DAY);
    fixture.build_default();
    assert!(fixture.actions().iter().any(|a| matches!(&a.action, Action::QuarantineEmptyDir { path, .. } if *path == fixture.roots[0].join("nested"))));
    fixture.policy();
    assert_eq!(
        fixture
            .actions()
            .iter()
            .filter(|a| a.action.target_path() == Some(source.as_path()))
            .count(),
        1
    );
    assert!(!fixture.actions().iter().any(|a| matches!(&a.action, Action::QuarantineEmptyDir { path, .. } if *path == fixture.roots[0].join("nested"))));
    let archive = fixture.archives().remove(0);
    fixture
        .store
        .set_all_enabled(Some(Category::Rapikan), true)
        .unwrap();
    assert!(!fixture.archives()[0].enabled);
    let summary = fixture.store.summary().unwrap();
    assert_eq!((summary.zip_archives, summary.archive_bytes), (1, 13));
    assert_eq!(summary.bytes_reclaimable, 0);
    let rows = fixture.store.export_plan_rows(&CancelFlag::new()).unwrap();
    let row = rows.iter().find(|row| row.action_id == archive.id).unwrap();
    assert_eq!(row.kind, "archive");
    assert!(row
        .destination
        .as_deref()
        .unwrap()
        .ends_with("photo.jpg.zip"));
    let csv = PlanStore::render_plan_report(&rows, ExportFormat::Csv).unwrap();
    assert!(csv.contains(",archive,"));
    fixture.store.set_enabled(&archive.id, true).unwrap();
    let mut in_memory = fixture.store.page(0, 128).unwrap().plan;
    let preview = plan::preview_tree(&fixture.roots[0], &[], &in_memory);
    assert_eq!(
        preview.dirs[&fixture.roots[0].join("Arsip ZIP/nested")].files_after,
        1
    );
    in_memory.actions[0].bytes_affected = 1024 * 1024 * 1024 + 1;
    assert!(plan::needs_confirmation(&in_memory));

    let fixture = Fixture::new(&["files"]);
    fixture.write(0, "document.txt", b"disabled review", NOW - 500 * DAY);
    fixture.build(
        &LargeOldReviewConfig {
            old_files: true,
            ..Default::default()
        },
        &Default::default(),
        &Default::default(),
        &Default::default(),
    );
    fixture.policy();
    assert_eq!(fixture.store.summary().unwrap().suggestions, 0);
    assert_eq!(fixture.archives().len(), 1);
}

#[cfg(feature = "zip-archive")]
#[test]
fn archive_counts_toward_large_batches_and_keeper_changes_preserve_opt_out() {
    let fixture = Fixture::new(&["files"]);
    for index in 0..51 {
        fixture.write(
            0,
            &format!("Dokumen/{index}.txt"),
            format!("unique payload {index}").as_bytes(),
            NOW - 500 * DAY,
        );
    }
    fixture.write(0, "dupe-a.txt", b"same", NOW - 500 * DAY);
    fixture.write(0, "dupe-b.txt", b"same", NOW - 500 * DAY);
    fixture.build_default();
    fixture.policy();
    assert!(!fixture.store.needs_confirmation().unwrap());
    fixture
        .store
        .set_all_enabled(Some(Category::Archive), true)
        .unwrap();
    assert!(fixture.store.needs_confirmation().unwrap());
    let archive = fixture.archives().remove(0);
    fixture.store.set_enabled(&archive.id, false).unwrap();
    let group = fixture.store.groups_page(0, 128).unwrap().items.remove(0);
    let member = fixture
        .store
        .members_page(&group.id, 0, 128)
        .unwrap()
        .items
        .into_iter()
        .find(|m| m.id != group.keeper)
        .unwrap();
    fixture.store.set_keeper(&group.id, member.id).unwrap();
    assert!(
        !fixture
            .archives()
            .iter()
            .find(|a| a.id == archive.id)
            .unwrap()
            .enabled
    );
    let actions = fixture.actions();
    let mut sources = std::collections::BTreeSet::new();
    for action in actions {
        if let Some(path) = action.action.target_path() {
            assert!(
                sources.insert(path.to_path_buf()),
                "double mutation: {}",
                path.display()
            );
        }
    }
}

#[cfg(feature = "zip-archive")]
#[test]
fn archive_policy_pages_without_losing_or_double_claiming_sources() {
    let fixture = Fixture::new(&["files"]);
    for index in 0..259 {
        fixture.write(
            0,
            &format!("Dokumen/{index}.txt"),
            format!("distinct page payload {index}").as_bytes(),
            NOW - 500 * DAY,
        );
    }
    fixture.build_default();
    fixture.policy();
    let actions = fixture.archives();
    assert_eq!(actions.len(), 259);
    assert!(actions.iter().all(|a| !a.enabled));
    assert_eq!(
        actions
            .iter()
            .map(|a| a.action.target_path().unwrap())
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        259
    );
    assert_eq!(fixture.store.summary().unwrap().zip_archives, 259);
    fixture.policy();
    assert_eq!(fixture.archives().len(), 259);
}

#[cfg(feature = "zip-archive")]
#[test]
fn cancellation_is_atomic_and_changed_proposals_invalidate_manifests() {
    let fixture = Fixture::new(&["files"]);
    let source = fixture.write(0, "Dokumen/old.txt", b"original bytes", NOW - 500 * DAY);
    fixture.build_default();
    let manifest = fixture
        .store
        .manifest(&fixture.dir.path().join("app/cache.db"))
        .unwrap();
    let cancelled = CancelFlag::new();
    cancelled.cancel();
    assert!(fixture
        .store
        .apply_archive_policy(
            &ArchiveConfig {
                enabled: true,
                min_age_days: 365
            },
            NOW,
            &cancelled
        )
        .is_err());
    assert!(fixture.archives().is_empty());
    fixture.store.validate_manifest(&manifest).unwrap();
    fixture.policy();
    assert!(fixture.store.validate_manifest(&manifest).is_err());
    assert_eq!(std::fs::read(&source).unwrap(), b"original bytes");
    assert!(!fixture.roots[0].join(ARCHIVE_FOLDER).exists());
    let fresh = fixture.store.manifest(Path::new("catalog.db")).unwrap();
    fixture.policy();
    fixture.store.validate_manifest(&fresh).unwrap();
}
