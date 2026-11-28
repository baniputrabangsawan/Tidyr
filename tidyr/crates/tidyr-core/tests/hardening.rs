//! Hardening of the execution path.
//!
//! Three classes of defect were found during feature work, each by a test rather
//! than by inspection: prefix-only path matching, hash-dependent validation that
//! refused files with no recorded hash, and keeper validation that treated a
//! unique file as an empty duplicate group. Each has a dedicated regression here
//! so the same mistake cannot return silently.
//!
//! This file also pins the apply -> undo identity property for **every** Action
//! variant a real plan can emit, including the ones added later.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use proptest::prelude::*;
use tidyr_core::apply::{self, ApplyContext};
use tidyr_core::backend::{FsBackend, ListingRoot};
use tidyr_core::catalog::PlanStore;
use tidyr_core::keeper::KeeperConfig;
use tidyr_core::plan::{Action, Category, FileSnapshot, Plan, PlanAction};
use tidyr_core::rules::{path_contains_segments, LargeOldReviewConfig, OrganizeMode, RulesConfig};
use tidyr_core::scan::{CancelFlag, FileEntry, ScanProgress};
use tidyr_core::source::SourceId;
use tidyr_core::{journal, quarantine};

const NOW: i64 = 1_795_000_000;

// ---------------------------------------------------------------------------
// Regression 1: prefix-only path matching (the `under_folder` bug)
// ---------------------------------------------------------------------------

#[test]
fn android_whatsapp_tree_is_matched_mid_path() {
    // The Android tree is never at the start of a relative path.
    let android = "Android/media/com.whatsapp/WhatsApp/Media/WhatsApp Images/Sent";
    assert!(
        path_contains_segments(android, "WhatsApp/Media"),
        "a mid-path WhatsApp tree must match"
    );
    assert!(tidyr_core::mobile::is_whatsapp_path(android));
    // Desktop still matches at the start.
    assert!(path_contains_segments(
        "WhatsApp/Media/WhatsApp Video",
        "WhatsApp/Media"
    ));
    // A partial segment must not match: `WhatsApp/Mediocrity` is not Media.
    assert!(!path_contains_segments(
        "Android/media/com.whatsapp/WhatsApp/Mediocrity/x.jpg",
        "WhatsApp/Media"
    ));
    // An unrelated path never matches.
    assert!(!path_contains_segments(
        "Downloads/WhatsApp/Other/x",
        "WhatsApp/Media"
    ));
    assert!(!path_contains_segments("", "WhatsApp/Media"));
}

#[test]
fn every_whatsapp_rule_actually_fires_on_the_android_layout() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    FsBackend::create_dir_all(&root).unwrap();
    let base = "Android/media/com.whatsapp/WhatsApp/Media";
    for (name, bytes) in [
        (format!("{base}/WhatsApp Images/IMG-1.jpg"), "img"),
        (format!("{base}/WhatsApp Video/VID-1.mp4"), "vid"),
        (format!("{base}/WhatsApp Audio/AUD-1.opus"), "aud"),
        (format!("{base}/WhatsApp Images/Sent/IMG-2.jpg"), "sent"),
    ] {
        let path = root.join(&name);
        FsBackend::create_dir_all(path.parent().unwrap()).unwrap();
        FsBackend::write(&path, bytes.as_bytes()).unwrap();
    }
    let store = PlanStore::open(&dir.path().join("cache.db")).unwrap();
    let source = SourceId::from(root.clone());
    store
        .scan(
            &FsBackend,
            ListingRoot::Directory(&source),
            &[],
            &ScanProgress::default(),
            &CancelFlag::new(),
        )
        .unwrap();
    store
        .dedupe(&FsBackend, &CancelFlag::new(), &|_, _| {})
        .unwrap();
    let preset = tidyr_core::rules::whatsapp_preset("wa", "WhatsApp");
    store
        .build_plan_with_rules(
            &root,
            OrganizeMode::ByType,
            &RulesConfig::default(),
            &KeeperConfig::default(),
            &LargeOldReviewConfig::default(),
            &preset.rule_set(),
            NOW,
            &CancelFlag::new(),
        )
        .unwrap();

    let page = store.page_filtered(0, 128, Some(Category::Rules)).unwrap();
    let destinations: Vec<String> = page
        .plan
        .actions
        .iter()
        .filter_map(|a| match &a.action {
            Action::Move { to, .. } => Some(to.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    for expected in ["WhatsApp/Gambar", "WhatsApp/Video", "WhatsApp/Audio"] {
        assert!(
            destinations.iter().any(|to| to.contains(expected)),
            "{expected} must be produced for the Android layout: {destinations:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Regression 2: hash-dependent refusal (quarantine without a recorded hash)
// ---------------------------------------------------------------------------

#[test]
fn quarantine_works_when_the_snapshot_has_no_recorded_hash() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    let app = dir.path().join("app");
    FsBackend::create_dir_all(&root).unwrap();
    let file = root.join("leftover.tmp");
    FsBackend::write(&file, b"junk bytes").unwrap();
    let metadata = std::fs::metadata(&file).unwrap();
    let mtime = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap();

    // A plan whose snapshot deliberately has NO hash, as a junk or rule action
    // produces. The executor must adopt the hash it computes itself.
    let mut plan = Plan {
        root: root.clone(),
        ..Default::default()
    };
    plan.fingerprints.insert(
        file.clone(),
        FileSnapshot {
            size: metadata.len(),
            mtime,
            hash: None,
        },
    );
    plan.actions.push(PlanAction {
        id: "junk-1".into(),
        action: Action::Quarantine {
            path: file.clone(),
            reason: "Berkas sementara".into(),
        },
        category: Category::Junk,
        reason: "Berkas sementara".into(),
        bytes_affected: metadata.len(),
        enabled: true,
        group_id: Some("junk-group".into()),
    });

    let conn = journal::open(&app.join("journal.db")).unwrap();
    let q = quarantine::Quarantine::open(&app).unwrap();
    let ctx = ApplyContext {
        journal_conn: &conn,
        quarantine: &q,
        app_data_dir: &app,
        large_batch_approved: true,
    };
    let result = apply::apply_plan(&plan, &ctx, &Default::default(), &CancelFlag::new()).unwrap();
    assert_eq!(
        result.not_applied_count, 0,
        "a missing reviewed hash is not 'changed': {:?}",
        result.outcomes
    );
    assert!(!file.exists(), "the junk file moved into quarantine");
    assert_eq!(q.list().unwrap().len(), 1);
}

// ---------------------------------------------------------------------------
// Regression 3: a unique file must not be treated as an empty duplicate group
// ---------------------------------------------------------------------------

#[test]
fn a_unique_file_is_quarantined_without_a_duplicate_group() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    let app = dir.path().join("app");
    FsBackend::create_dir_all(&root).unwrap();
    let file = root.join("unique.bin");
    FsBackend::write(&file, b"only copy of this content").unwrap();
    let metadata = std::fs::metadata(&file).unwrap();
    let mtime = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap();
    let hash = tidyr_core::quarantine::blake3_file(&file).unwrap();

    let mut plan = Plan {
        root: root.clone(),
        ..Default::default()
    };
    plan.fingerprints.insert(
        file.clone(),
        FileSnapshot {
            size: metadata.len(),
            mtime,
            hash: Some(hash),
        },
    );
    plan.actions.push(PlanAction {
        id: "q-1".into(),
        action: Action::Quarantine {
            path: file.clone(),
            reason: "Berkas sementara".into(),
        },
        category: Category::Junk,
        reason: "Berkas sementara".into(),
        bytes_affected: metadata.len(),
        enabled: true,
        group_id: Some("junk-1".into()),
    });

    let conn = journal::open(&app.join("journal.db")).unwrap();
    let q = quarantine::Quarantine::open(&app).unwrap();
    let ctx = ApplyContext {
        journal_conn: &conn,
        quarantine: &q,
        app_data_dir: &app,
        large_batch_approved: true,
    };
    let result = apply::apply_plan(&plan, &ctx, &Default::default(), &CancelFlag::new()).unwrap();
    assert_eq!(
        result.not_applied_count, 0,
        "a lone unique file has no group to keep alive: {:?}",
        result.outcomes
    );
}

#[test]
fn every_duplicate_still_keeps_one_file_when_all_are_selected() {
    // The invariant the guard exists for must still hold: selecting every
    // member of a real group is refused, not silently emptied.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    let app = dir.path().join("app");
    FsBackend::create_dir_all(&root).unwrap();
    let a = root.join("a.txt");
    let b = root.join("b.txt");
    FsBackend::write(&a, b"same bytes").unwrap();
    FsBackend::write(&b, b"same bytes").unwrap();
    let hash = tidyr_core::quarantine::blake3_file(&a).unwrap();
    let mtime = std::fs::metadata(&a)
        .unwrap()
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap();

    let mut plan = Plan {
        root: root.clone(),
        ..Default::default()
    };
    for path in [&a, &b] {
        plan.fingerprints.insert(
            path.clone(),
            FileSnapshot {
                size: 10,
                mtime,
                hash: Some(hash.clone()),
            },
        );
    }
    for (index, path) in [&a, &b].iter().enumerate() {
        plan.actions.push(PlanAction {
            id: format!("dup-{index}"),
            action: Action::Quarantine {
                path: (*path).clone(),
                reason: "duplikat".into(),
            },
            category: Category::Duplikat,
            reason: "duplikat".into(),
            bytes_affected: 10,
            enabled: true,
            group_id: Some("dup-0".into()),
        });
    }

    let conn = journal::open(&app.join("journal.db")).unwrap();
    let q = quarantine::Quarantine::open(&app).unwrap();
    let ctx = ApplyContext {
        journal_conn: &conn,
        quarantine: &q,
        app_data_dir: &app,
        large_batch_approved: true,
    };
    let result = apply::apply_plan(&plan, &ctx, &Default::default(), &CancelFlag::new()).unwrap();
    assert_eq!(
        result.files_quarantined, 0,
        "no copy may be quarantined when every copy is selected"
    );
    assert!(a.exists() && b.exists());
}

// ---------------------------------------------------------------------------
// Property: apply -> undo is the identity for every emittable Action variant
// ---------------------------------------------------------------------------

/// Tree inventory: relative path -> file hash (directories recorded as None).
fn inventory(root: &Path) -> BTreeMap<PathBuf, Option<String>> {
    fn walk(dir: &Path, root: &Path, out: &mut BTreeMap<PathBuf, Option<String>>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let relative = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
            if meta.is_dir() {
                out.insert(relative, None);
                walk(&path, root, out);
            } else if meta.is_file() {
                out.insert(
                    relative,
                    Some(tidyr_core::quarantine::blake3_file(&path).unwrap()),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn entry_for(path: &Path) -> FileEntry {
    let metadata = std::fs::metadata(path).unwrap();
    let mtime = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap();
    let hash = tidyr_core::quarantine::blake3_file(path).unwrap();
    FileEntry {
        path: path.to_path_buf(),
        size: metadata.len(),
        mtime,
        // The helper above is only used for inventory comparison.
        is_readonly: false,
        file_id: Some(hash),
    }
}

/// Apply one plan and undo it, returning the outcome so the caller can assert.
fn apply_and_undo(
    plan: &Plan,
    root: &Path,
) -> (
    apply::ApplyResult,
    Vec<apply::ActionOutcome>,
    BTreeMap<PathBuf, Option<String>>,
) {
    let app = root.parent().unwrap().join("app");
    std::fs::create_dir_all(&app).unwrap();
    let conn = journal::open(&app.join("journal.db")).unwrap();
    let q = quarantine::Quarantine::open(&app).unwrap();
    let ctx = ApplyContext {
        journal_conn: &conn,
        quarantine: &q,
        app_data_dir: &app,
        large_batch_approved: true,
    };
    let before = inventory(root);
    let result = apply::apply_plan(plan, &ctx, &Default::default(), &CancelFlag::new()).unwrap();
    let undone = apply::undo_session(&conn, &q, &result.session_id).unwrap();
    (result, undone, before)
}

/// The reviewed catalog path: scan, build, apply, undo.
#[test]
fn plan_store_apply_and_undo_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.txt"), b"payload one").unwrap();
    std::fs::write(root.join("b.txt"), b"payload two").unwrap();
    std::fs::create_dir_all(root.join("empty-sub")).unwrap();
    let before = inventory(&root);

    let store = PlanStore::open(&dir.path().join("cache.db")).unwrap();
    let source = SourceId::from(root.clone());
    store
        .scan(
            &FsBackend,
            ListingRoot::Directory(&source),
            &[],
            &ScanProgress::default(),
            &CancelFlag::new(),
        )
        .unwrap();
    store
        .dedupe(&FsBackend, &CancelFlag::new(), &|_, _| {})
        .unwrap();
    store
        .build_plan(
            &root,
            OrganizeMode::ByType,
            &RulesConfig::default(),
            &KeeperConfig::default(),
            NOW,
            &CancelFlag::new(),
        )
        .unwrap();

    let app = dir.path().join("app");
    let conn = journal::open(&app.join("journal.db")).unwrap();
    let q = quarantine::Quarantine::open(&app).unwrap();
    let ctx = ApplyContext {
        journal_conn: &conn,
        quarantine: &q,
        app_data_dir: &app,
        large_batch_approved: true,
    };
    let result = apply::apply_store(&store, &ctx, &Default::default(), &CancelFlag::new()).unwrap();
    assert!(result.files_moved >= 2, "the two files are type-organized");
    let undone = apply::undo_session_store(&conn, &q, &result.session_id, &store).unwrap();
    assert_eq!(undone.failed_count, 0, "{:?}", undone.outcomes);
    assert_eq!(inventory(&root), before);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(
        std::env::var("PROPTEST_CASES").ok().and_then(|s| s.parse().ok()).unwrap_or(48)
    ))]

    /// Every Action variant a plan can emit must round-trip exactly, and every
    /// variant that cannot be applied must be *reported*, never silently done.
    #[test]
    fn prop_every_action_variant_round_trips(kind in 0u8..5) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("files");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), b"payload one").unwrap();
        let empty_dir = root.join("empty-sub");
        std::fs::create_dir_all(&empty_dir).unwrap();
        let victim = root.join("a.txt");
        let moved = root.join("Keuangan/a.txt");
        let renamed = root.join("a-renamed.txt");

        let plan = match kind {
            // Move, Rename, Quarantine: the executor owns the snapshot.
            0..=2 => {
                let mut plan = Plan { root: root.clone(), ..Default::default() };
                plan.fingerprints.insert(victim.clone(), FileSnapshot {
                    size: std::fs::metadata(&victim).unwrap().len(),
                    mtime: entry_for(&victim).mtime,
                    hash: Some(tidyr_core::quarantine::blake3_file(&victim).unwrap()),
                });
                let (action, category) = match kind {
                    0 => (Action::Move { from: victim.clone(), to: moved.clone() }, Category::Rapikan),
                    1 => (Action::Rename { from: victim.clone(), to: renamed.clone() }, Category::Rapikan),
                    // Junk is the category that legitimately quarantines a file
                    // with no duplicate group; a Duplikat label without a
                    // companion is refused by design (see the forged-keeper
                    // regression in tests/catalog.rs).
                    _ => (
                        Action::Quarantine {
                            path: victim.clone(),
                            reason: "uji".into(),
                        },
                        Category::Junk,
                    ),
                };
                plan.actions.push(PlanAction {
                    id: "chosen".into(),
                    action,
                    category,
                    reason: "uji".into(),
                    bytes_affected: 11,
                    enabled: true,
                    group_id: None,
                });
                plan
            }
            // QuarantineEmptyDir: the real builder owns the directory identity,
            // so take the snapshot and action from it rather than inventing one.
            3 => tidyr_core::plan::build_plan(
                &root,
                &[],
                &[],
                std::slice::from_ref(&empty_dir),
                &[],
                OrganizeMode::ByType,
                &RulesConfig::default(),
                &KeeperConfig::default(),
                NOW,
            ).unwrap(),
            // Legacy DeleteEmptyDir: deliberately refuses and must say so.
            _ => {
                let mut plan = Plan { root: root.clone(), ..Default::default() };
                plan.actions.push(PlanAction {
                    id: "legacy".into(),
                    action: Action::DeleteEmptyDir { path: empty_dir.clone() },
                    category: Category::FolderKosong,
                    reason: "uji".into(),
                    bytes_affected: 0,
                    enabled: true,
                    group_id: None,
                });
                plan
            }
        };
        prop_assert!(!plan.actions.is_empty(), "kind {kind} produced no action to test");

        let before = inventory(&root);
        let (result, undone, snapshot) = apply_and_undo(&plan, &root);

        if kind == 4 {
            prop_assert_eq!(result.not_applied_count, plan.actions.len(),
                "a legacy directory delete is never applied");
            prop_assert_eq!(result.files_moved, 0);
            prop_assert_eq!(inventory(&root), before, "a refused action changes nothing");
        } else {
            prop_assert_eq!(result.not_applied_count, 0, "{:?}", result.outcomes);
            prop_assert!(
                result.files_moved + result.files_quarantined + result.empty_dirs_quarantined > 0,
                "kind {kind} reported nothing applied"
            );
            prop_assert_eq!(undone.iter().filter(|o| o.status == tidyr_core::apply::ActionStatus::Failed).count(), 0,
                "{:?}", undone);
            prop_assert_eq!(inventory(&root), snapshot, "undo restores the exact tree");
        }
    }
}

// ---------------------------------------------------------------------------
// Crash mid-apply: the journal must roll back to the pre-apply tree
// ---------------------------------------------------------------------------

#[test]
fn a_crash_mid_apply_rolls_back_through_the_journal() {
    // A per-file failure is recorded, never fatal, so a *die* mid-apply is a
    // process that stops after the journal row is durable but before the
    // mutation completes. Reproduce exactly that state with the same journal
    // primitives the executor uses, then recover from the database alone.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    let app = dir.path().join("app");
    std::fs::create_dir_all(&root).unwrap();
    for i in 0..4 {
        std::fs::write(root.join(format!("f{i}.txt")), format!("content {i}")).unwrap();
    }
    let before = inventory(&root);

    let conn = journal::open(&app.join("journal.db")).unwrap();
    let q = quarantine::Quarantine::open(&app).unwrap();
    let session_id = journal::begin_session(&conn, "crash").unwrap();

    // Two moves land and are marked done.
    let mut landed = Vec::new();
    for i in 0..2 {
        let from = root.join(format!("f{i}.txt"));
        let to = root.join("Txt").join(format!("f{i}.txt"));
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        let hash = tidyr_core::quarantine::blake3_file(&from).unwrap();
        let size = std::fs::metadata(&from).unwrap().len();
        let entry = journal::record_before(
            &conn,
            &session_id,
            &Action::Move {
                from: from.clone(),
                to: to.clone(),
            },
            Category::Rapikan,
            &serde_json::json!({
                "size": size,
                "hash": hash,
                "actual_dest": to,
                // The executor journals the directories it had to create, so
                // undo can prove ownership of them and remove them again.
                "created_dirs": [root.join("Txt")],
            }),
        )
        .unwrap();
        std::fs::rename(&from, &to).unwrap();
        journal::mark_done(&conn, entry).unwrap();
        landed.push((from, to));
    }
    // Then the process dies: one more row is durable, its move never happened.
    let from = root.join("f2.txt");
    let to = root.join("Txt").join("f2.txt");
    journal::record_before(
        &conn,
        &session_id,
        &Action::Move {
            from: from.clone(),
            to: to.clone(),
        },
        Category::Rapikan,
        &serde_json::json!({
            "size": std::fs::metadata(&from).unwrap().len(),
            "hash": tidyr_core::quarantine::blake3_file(&from).unwrap(),
            "actual_dest": to,
        }),
    )
    .unwrap();

    // Recovery starts from the database, as a restart does.
    let interrupted = journal::interrupted_sessions(&conn).unwrap();
    assert_eq!(interrupted.len(), 1, "exactly one recoverable session");
    assert_eq!(interrupted[0].id, session_id);
    assert!(from.exists(), "the half-recorded move did not happen");

    let undone = apply::undo_session(&conn, &q, &session_id).unwrap();
    assert!(
        undone
            .iter()
            .all(|o| o.status != tidyr_core::apply::ActionStatus::Failed),
        "{undone:?}"
    );
    for (original, moved) in landed {
        assert!(original.exists(), "{original:?} must be restored");
        assert!(!moved.exists(), "{moved:?} must be gone");
    }
    assert_eq!(
        inventory(&root),
        before,
        "rollback after a mid-apply crash restores the exact tree"
    );
    // And the session is not left reporting itself as interrupted.
    assert!(journal::interrupted_sessions(&conn).unwrap().is_empty());
}

#[test]
fn a_partial_apply_is_never_reported_as_fully_done() {
    // A graceful cancel is not a crash: the session is finalized, and nothing
    // may be reported as done.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    let app = dir.path().join("app");
    std::fs::create_dir_all(&root).unwrap();
    for i in 0..6 {
        std::fs::write(root.join(format!("g{i}.pdf")), format!("doc {i}")).unwrap();
    }
    let store = PlanStore::open(&dir.path().join("cache.db")).unwrap();
    let source = SourceId::from(root.clone());
    store
        .scan(
            &FsBackend,
            ListingRoot::Directory(&source),
            &[],
            &ScanProgress::default(),
            &CancelFlag::new(),
        )
        .unwrap();
    store
        .dedupe(&FsBackend, &CancelFlag::new(), &|_, _| {})
        .unwrap();
    store
        .build_plan(
            &root,
            OrganizeMode::ByType,
            &RulesConfig::default(),
            &KeeperConfig::default(),
            NOW,
            &CancelFlag::new(),
        )
        .unwrap();

    let conn = journal::open(&app.join("journal.db")).unwrap();
    let q = quarantine::Quarantine::open(&app).unwrap();
    let ctx = ApplyContext {
        journal_conn: &conn,
        quarantine: &q,
        app_data_dir: &app,
        large_batch_approved: true,
    };
    let cancel = CancelFlag::new();
    cancel.cancel();
    let result = apply::apply_store(&store, &ctx, &Default::default(), &cancel).unwrap();
    assert!(result.cancelled, "a cancelled run reports cancellation");
    assert!(result.files_moved == 0, "nothing may be claimed as moved");
    // And every produced action is journalled as not-done, so undo is a no-op
    // rather than a guess.
    let undone = apply::undo_session_store(&conn, &q, &result.session_id, &store).unwrap();
    assert_eq!(undone.failed_count, 0, "{:?}", undone.outcomes);
}
