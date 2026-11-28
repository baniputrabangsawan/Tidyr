//! Acceptance tests for tidyr-core.
//!
//! - Fixture: 5,000 mixed files with 500 duplicates; the plan summary must
//!   match the fixture ground truth.
//! - Property: apply(plan) then undo(session) restores the exact original
//!   tree (compared by path + hash sets).
//! - Crash recovery: a session recorded but never finished shows up as
//!   interrupted and can be rolled back.
//!
//! NEVER run against real user folders: everything lives in tempdirs.

use proptest::prelude::*;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use tidyr_core::apply::{self, ApplyContext};
use tidyr_core::backend::{BackendDestination, FileBackend, FsBackend, MutationSource};
use tidyr_core::journal;
use tidyr_core::keeper::KeeperConfig;
use tidyr_core::plan;
use tidyr_core::quarantine::{self, Quarantine};
use tidyr_core::rules::{OrganizeMode, RulesConfig};
use tidyr_core::scan::{scan_folder, CancelFlag, ScanProgress};
use tidyr_core::source::SourceId;

fn move_fixture(from: &Path, to: &Path) {
    FsBackend::create_dir_all(to.parent().unwrap()).unwrap();
    FsBackend
        .move_entry(
            MutationSource {
                id: &SourceId::from(from.to_path_buf()),
                parent: None,
            },
            &BackendDestination {
                parent: SourceId::from(to.parent().unwrap().to_path_buf()),
                name: to.file_name().unwrap().to_str().unwrap().to_string(),
            },
            &CancelFlag::new(),
        )
        .unwrap();
}

/// Deterministic pseudo-random bytes (xorshift64) so fixtures are stable.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn fill(&mut self, buf: &mut [u8]) {
        let mut i = 0;
        while i < buf.len() {
            let v = self.next().to_le_bytes();
            let n = (buf.len() - i).min(8);
            buf[i..i + n].copy_from_slice(&v[..n]);
            i += n;
        }
    }
}

/// Build the acceptance fixture:
///
/// - 4,500 unique files spread over nested dirs (mixed extensions, Unicode
///   and long names included)
/// - 500 extra files that are exact duplicates of 500 of the unique ones
///
/// Returns (unique_count, duplicate_count).
fn build_fixture(root: &Path) -> (usize, usize) {
    let mut rng = Rng(0x1234_5678_9abc_def0);
    let exts = ["pdf", "jpg", "mp4", "mp3", "zip", "txt", "png", "docx"];
    let mut contents: Vec<Vec<u8>> = Vec::new();
    // 4,500 unique files.
    for i in 0..4500usize {
        let dir = root.join(format!("dir{:03}/sub{}", i % 90, i % 7));
        fs::create_dir_all(&dir).unwrap();
        let mut name = format!("file-{i:05}.{}", exts[i % exts.len()]);
        if i % 500 == 0 {
            name = format!("foto-liburan-🎉-{i}-{}.jpg", "a".repeat(60));
        }
        let mut buf = vec![0u8; 64 + (i % 900)];
        rng.fill(&mut buf);
        // Make each unique: fold the index into the first bytes.
        buf[0..8].copy_from_slice(&(i as u64).to_le_bytes());
        fs::write(dir.join(&name), &buf).unwrap();
        if i % 9 == 0 {
            contents.push(buf);
        }
    }
    // 500 duplicates: copies of earlier files with messy copy-like names.
    for (k, content) in contents.iter().take(500).enumerate() {
        let dir = root.join(format!("Downloads/dup{k:03}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("file ({}).bin", k % 9 + 1)), content).unwrap();
    }
    (4500, 500)
}

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, String> {
    let mut map = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                let rel = p.strip_prefix(root).unwrap().to_path_buf();
                map.insert(rel, quarantine::blake3_file(&p).unwrap());
            }
        }
    }
    map
}

/// Every directory under `root`, relative, sorted: lets a test prove undo
/// restored the shape of the tree and not just the files in it.
fn list_dirs(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                out.push(p.strip_prefix(root).unwrap().to_path_buf());
                stack.push(p);
            }
        }
    }
    out.sort();
    out
}

#[test]
fn acceptance_plan_matches_ground_truth() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("target");
    fs::create_dir(&root).unwrap();
    let (unique, dups) = build_fixture(&root);

    let store = tidyr_core::catalog::PlanStore::open(&dir.path().join("cache.db")).unwrap();
    let source = SourceId::from(root.clone());
    let scanned = store
        .scan(
            &FsBackend,
            tidyr_core::backend::ListingRoot::Directory(&source),
            &[],
            &ScanProgress::default(),
            &CancelFlag::new(),
        )
        .unwrap();
    assert_eq!(
        scanned.files as usize,
        unique + dups,
        "all fixture files must be scanned"
    );
    store
        .dedupe(&FsBackend, &CancelFlag::new(), &|_, _| {})
        .unwrap();
    store
        .build_plan(
            &root,
            OrganizeMode::ByType,
            &RulesConfig::default(),
            &KeeperConfig::default(),
            1_700_000_000,
            &CancelFlag::new(),
        )
        .unwrap();
    let summary = store.summary().unwrap();
    assert_eq!(summary.files_found, unique + dups);
    assert_eq!(summary.duplicate_groups, 500);
    assert_eq!(summary.duplicate_files, 500);
    assert!(summary.bytes_reclaimable > 0);
    let mut after = 0;
    let mut groups = 0;
    loop {
        let page = store.groups_page(after, 128).unwrap();
        for group in &page.items {
            let members = store.members_page(&group.id, 0, 128).unwrap();
            assert_eq!(members.items.len(), 2);
            assert!(members.items.iter().any(|member| member.id == group.keeper));
            groups += 1;
        }
        match page.next {
            Some(next) => after = next,
            None => break,
        }
    }
    assert_eq!(groups, 500);
}

#[test]
fn acceptance_apply_then_undo_restores_tree() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("target");
    fs::create_dir(&root).unwrap();
    build_fixture(&root);
    let before = snapshot_tree(&root);

    let app_data = dir.path().join("appdata");
    let q = Quarantine::open(&app_data).unwrap();
    let journal_conn = journal::open(&app_data.join("journal.db")).unwrap();

    let scanned = scan_folder(&root, &[], &ScanProgress::default(), &CancelFlag::new());
    let groups = tidyr_core::dedupe::find_duplicates(&scanned.files, None);
    let built = plan::build_plan(
        &root,
        &scanned.files,
        &scanned.empty_files,
        &scanned.dirs,
        &groups,
        OrganizeMode::ByType,
        &RulesConfig::default(),
        &KeeperConfig::default(),
        1_700_000_000,
    )
    .unwrap();
    let ctx = ApplyContext {
        journal_conn: &journal_conn,
        quarantine: &q,
        app_data_dir: &app_data,
        large_batch_approved: true,
    };
    let res = apply::apply_plan(
        &built,
        &ctx,
        &apply::ApplyProgress::default(),
        &CancelFlag::new(),
    )
    .unwrap();
    assert!(!res.cancelled);
    // Empty files also count as quarantine actions now; the duplicate
    // invariant is that exactly the non-keeper members of every group moved.
    let duplicate_moves = res
        .outcomes
        .iter()
        .filter(|outcome| {
            outcome.status == apply::ActionStatus::Done && outcome.action_id.starts_with("dup-")
        })
        .count();
    assert_eq!(duplicate_moves, 500);
    assert!(res.files_quarantined >= duplicate_moves);
    // The keeper may still be reorganized into a type folder, so its original
    // path is not proof. The invariant is that no keeper was quarantined.
    let quarantined_paths: std::collections::HashSet<String> = res
        .outcomes
        .iter()
        .filter(|outcome| {
            outcome.status == apply::ActionStatus::Done && outcome.action_id.starts_with("dup-")
        })
        .map(|outcome| outcome.path.clone())
        .collect();
    for group in &built.dup_groups {
        let keeper = &group.files[group.keeper];
        assert!(
            !quarantined_paths.contains(&keeper.path.to_string_lossy().into_owned()),
            "a duplicate keeper was quarantined: {}",
            keeper.path.display()
        );
    }

    // Simulate crash recovery bookkeeping: session is done, none interrupted.
    assert!(journal::interrupted_sessions(&journal_conn)
        .unwrap()
        .is_empty());

    apply::undo_session(&journal_conn, &q, &res.session_id).unwrap();
    let after = snapshot_tree(&root);
    // Compare by hash multisets: same content set restored (names may carry
    // a suffix when the original path got occupied mid-test, which cannot
    // happen here, so require exact equality).
    assert_eq!(before, after, "tree must be restored exactly");
}

#[test]
fn acceptance_undo_restores_directories_not_just_files() {
    // Regression: undo used to restore every file but leave behind the folder
    // it created (e.g. "Dokumen"), and applied runs removed folders that had
    // been empty before the scan. The restored tree must match byte-for-byte
    // AND directory-for-directory.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("target");
    fs::create_dir_all(root.join("already/a/b/c")).unwrap();
    fs::write(root.join("loose.pdf"), b"payload").unwrap();
    let before_dirs = list_dirs(&root);
    let before_files = snapshot_tree(&root);

    let app_data = dir.path().join("appdata");
    let q = Quarantine::open(&app_data).unwrap();
    let journal_conn = journal::open(&app_data.join("journal.db")).unwrap();
    let scanned = scan_folder(&root, &[], &ScanProgress::default(), &CancelFlag::new());
    let groups = tidyr_core::dedupe::find_duplicates(&scanned.files, None);
    let built = plan::build_plan(
        &root,
        &scanned.files,
        &scanned.empty_files,
        &scanned.dirs,
        &groups,
        OrganizeMode::ByType,
        &RulesConfig::default(),
        &KeeperConfig::default(),
        1_700_000_000,
    )
    .unwrap();
    // The pre-existing empty chain must be proposed for removal: already,
    // already/a, already/a/b, already/a/b/c.
    assert_eq!(built.summary.empty_dirs, 4);

    let ctx = ApplyContext {
        journal_conn: &journal_conn,
        quarantine: &q,
        app_data_dir: &app_data,
        large_batch_approved: false,
    };
    let res = apply::apply_plan(
        &built,
        &ctx,
        &apply::ApplyProgress::default(),
        &CancelFlag::new(),
    )
    .unwrap();
    assert!(!root.join("already").exists(), "empty chain removed");

    apply::undo_session(&journal_conn, &q, &res.session_id).unwrap();
    assert_eq!(before_files, snapshot_tree(&root), "files restored");
    assert_eq!(
        before_dirs,
        list_dirs(&root),
        "directory tree restored exactly"
    );
}

#[test]
fn crash_recovery_offers_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let app_data = dir.path().join("appdata");
    let journal_conn = journal::open(&app_data.join("journal.db")).unwrap();
    // Simulate a kill mid-apply: session begun, action journaled, never done.
    let sid = journal::begin_session(&journal_conn, "test").unwrap();
    let action = plan::Action::Move {
        from: PathBuf::from("/a"),
        to: PathBuf::from("/b"),
    };
    journal::record_before(
        &journal_conn,
        &sid,
        &action,
        plan::Category::Rapikan,
        &serde_json::json!({}),
    )
    .unwrap();
    let interrupted = journal::interrupted_sessions(&journal_conn).unwrap();
    assert_eq!(interrupted.len(), 1);
    journal::set_session_status(&journal_conn, &sid, journal::SessionStatus::RolledBack).unwrap();
    assert!(journal::interrupted_sessions(&journal_conn)
        .unwrap()
        .is_empty());
}

#[test]
fn crash_recovery_mid_apply_and_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("target");
    fs::create_dir(&root).unwrap();
    let sub = root.join("downloads");
    fs::create_dir_all(&sub).unwrap();

    fs::write(sub.join("a.txt"), b"duplicate content").unwrap();
    fs::write(sub.join("a (1).txt"), b"duplicate content").unwrap();
    fs::write(sub.join("b.txt"), b"unique doc").unwrap();
    fs::write(sub.join("c.txt"), b"another doc").unwrap();

    let before = snapshot_tree(&root);

    let app_data = dir.path().join("appdata");
    let q = Quarantine::open(&app_data).unwrap();
    let journal_conn = journal::open(&app_data.join("journal.db")).unwrap();

    let scanned = scan_folder(&root, &[], &ScanProgress::default(), &CancelFlag::new());
    let groups = tidyr_core::dedupe::find_duplicates(&scanned.files, None);
    let built = plan::build_plan(
        &root,
        &scanned.files,
        &scanned.empty_files,
        &scanned.dirs,
        &groups,
        OrganizeMode::ByType,
        &RulesConfig::default(),
        &KeeperConfig::default(),
        1_700_000_000,
    )
    .unwrap();

    // Simulate crash after applying partial actions:
    let sid = journal::begin_session(&journal_conn, root.to_str().unwrap()).unwrap();
    let first = &built.actions[0];
    let undo_data = match &first.action {
        plan::Action::Move { from, to } => {
            let hash = quarantine::blake3_file(from).unwrap();
            let size = fs::metadata(from).unwrap().len();
            move_fixture(from, to);
            serde_json::json!({ "actual_dest": to, "hash": hash, "size": size })
        }
        plan::Action::Quarantine { path, .. } => {
            let meta = fs::metadata(path).unwrap();
            let rec = q.quarantine_file(path, meta.len(), 123, &sid).unwrap();
            serde_json::json!({ "quarantine_id": rec.id })
        }
        _ => serde_json::json!({}),
    };
    let entry_id = journal::record_before(
        &journal_conn,
        &sid,
        &first.action,
        first.category,
        &undo_data,
    )
    .unwrap();
    journal::mark_done(&journal_conn, entry_id).unwrap();

    // Process crashed! Session status is still InProgress.
    let interrupted = journal::interrupted_sessions(&journal_conn).unwrap();
    assert_eq!(interrupted.len(), 1);
    assert_eq!(interrupted[0].id, sid);

    // Recovery path invoked by UI
    let outcomes = apply::undo_session(&journal_conn, &q, &sid).unwrap();
    assert_eq!(outcomes.len(), 1);

    // Verify status is RolledBack and tree is restored
    assert!(journal::interrupted_sessions(&journal_conn)
        .unwrap()
        .is_empty());
    let after = snapshot_tree(&root);
    assert_eq!(
        before, after,
        "tree must be restored after crash recovery rollback"
    );
}

#[test]
fn acceptance_cancel_mid_apply_leaves_consistent_and_undo_restores() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("target");
    fs::create_dir(&root).unwrap();
    let sub = root.join("files");
    fs::create_dir_all(&sub).unwrap();

    for i in 0..12 {
        fs::write(
            sub.join(format!("doc_{i}.txt")),
            format!("unique content {i}").as_bytes(),
        )
        .unwrap();
    }
    for i in 0..4 {
        fs::write(
            sub.join(format!("dup_{i}.bin")),
            format!("dup content {i}").as_bytes(),
        )
        .unwrap();
        fs::write(
            sub.join(format!("dup_{i} (1).bin")),
            format!("dup content {i}").as_bytes(),
        )
        .unwrap();
    }

    let before = snapshot_tree(&root);

    let app_data = dir.path().join("appdata");
    let q = Quarantine::open(&app_data).unwrap();
    let journal_conn = journal::open(&app_data.join("journal.db")).unwrap();

    let scanned = scan_folder(&root, &[], &ScanProgress::default(), &CancelFlag::new());
    let groups = tidyr_core::dedupe::find_duplicates(&scanned.files, None);
    let built = plan::build_plan(
        &root,
        &scanned.files,
        &scanned.empty_files,
        &scanned.dirs,
        &groups,
        OrganizeMode::ByType,
        &RulesConfig::default(),
        &KeeperConfig::default(),
        1_700_000_000,
    )
    .unwrap();

    assert!(built.actions.len() >= 10);

    let ctx = ApplyContext {
        journal_conn: &journal_conn,
        quarantine: &q,
        app_data_dir: &app_data,
        large_batch_approved: false,
    };

    let cancel = CancelFlag::new();
    let cancel_clone = cancel.clone();
    let progress = Arc::new(apply::ApplyProgress::default());
    let prog_clone = progress.clone();

    let cancel_thread = thread::spawn(move || {
        while prog_clone.done.load(std::sync::atomic::Ordering::Relaxed) < 2 {
            thread::yield_now();
        }
        cancel_clone.cancel();
    });

    let res = apply::apply_plan(&built, &ctx, &progress, &cancel).unwrap();
    cancel_thread.join().unwrap();

    assert!(res.cancelled);
    let sessions = journal::list_sessions(&journal_conn).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].status, journal::SessionStatus::Done);

    let _ = apply::undo_session(&journal_conn, &q, &res.session_id).unwrap();

    let after = snapshot_tree(&root);
    assert_eq!(
        before, after,
        "tree must match exactly after undoing a cancelled session"
    );
}

// Property test: random small trees, apply then undo == original (path+hash sets).
proptest! {
    #![proptest_config(ProptestConfig::with_cases(
        std::env::var("PROPTEST_CASES")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(20)
    ))]
    #[test]
    fn prop_apply_undo_is_identity(seed in 0u64..1_000_000u64) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("t");
        fs::create_dir(&root).unwrap();
        let mut rng = Rng(seed ^ 0x9e37_79b9_7f4a_7c15);
        // Random tree: 5..40 files, some duplicated.
        let n_files = 5 + (rng.next() % 35) as usize;
        let mut pool: Vec<Vec<u8>> = Vec::new();
        for i in 0..n_files {
            let reuse = !pool.is_empty() && rng.next().is_multiple_of(3);
            let content = if reuse {
                pool[(rng.next() as usize) % pool.len()].clone()
            } else {
                let mut buf = vec![0u8; 1 + (rng.next() % 2000) as usize];
                rng.fill(&mut buf);
                let tag = (seed ^ i as u64).to_le_bytes();
                let n = 8.min(buf.len());
                buf[0..n].copy_from_slice(&tag[..n]);
                pool.push(buf.clone());
                buf
            };
            let sub = root.join(format!("d{}", rng.next() % 4));
            fs::create_dir_all(&sub).unwrap();
            fs::write(sub.join(format!("f{i}.dat")), &content).unwrap();
        }
        let before = snapshot_tree(&root);

        let app_data = dir.path().join("appdata");
        let q = Quarantine::open(&app_data).unwrap();
        let journal_conn = journal::open(&app_data.join("journal.db")).unwrap();
        let scanned = scan_folder(&root, &[], &ScanProgress::default(), &CancelFlag::new());
        let groups = tidyr_core::dedupe::find_duplicates(&scanned.files, None);
        let built = plan::build_plan(
            &root, &scanned.files, &scanned.empty_files, &scanned.dirs, &groups,
            OrganizeMode::ByType, &RulesConfig::default(), &KeeperConfig::default(), 1_700_000_000,
        ).unwrap();
        let ctx = ApplyContext {
            journal_conn: &journal_conn, quarantine: &q,
            app_data_dir: &app_data, large_batch_approved: false,
        };
        let res = apply::apply_plan(&built, &ctx, &apply::ApplyProgress::default(), &CancelFlag::new()).unwrap();
        prop_assert!(!res.cancelled);
        // No group ever ends with zero files: quarantine count == groups' non-keeper count.
        let expected_q: usize = groups.iter().map(|g| if g.is_hardlink_set { 0 } else { g.files.len() - 1 }).sum();
        prop_assert_eq!(res.files_quarantined, expected_q);
        apply::undo_session(&journal_conn, &q, &res.session_id).unwrap();
        let after = snapshot_tree(&root);
        prop_assert_eq!(before, after);
    }
}

#[ignore]
#[test]
fn bench_100k_files() {
    use std::time::Instant;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("bench_100k");
    fs::create_dir_all(&root).unwrap();

    let exts = ["pdf", "jpg", "txt", "png", "docx"];
    let num_files = 100_000usize;
    let num_dups = 5_000usize;

    println!("\n=== Generating 100,000-file fixture ===");
    let start_gen = Instant::now();
    for d in 0..100 {
        fs::create_dir_all(root.join(format!("d{d:02}"))).unwrap();
    }
    fs::create_dir_all(root.join("dup_dir")).unwrap();

    for i in 0..(num_files - num_dups) {
        let p = root.join(format!("d{:02}/f_{i:06}.{}", i % 100, exts[i % exts.len()]));
        let buf = format!("unique content {i}").into_bytes();
        fs::write(p, buf).unwrap();
    }
    for i in 0..num_dups {
        let p = root.join(format!("dup_dir/copy_{i:05}.pdf"));
        let buf = format!("unique content {i}").into_bytes();
        fs::write(p, buf).unwrap();
    }
    println!(
        "Fixture generation completed in {:.2?}",
        start_gen.elapsed()
    );

    let app_data = dir.path().join("appdata");
    let cache_path = app_data.join("cache.db");

    // 1. Cold Scan (no cache)
    println!("=== 1. Cold Scan ===");
    let start_cold = Instant::now();
    let scanned_cold = scan_folder(&root, &[], &ScanProgress::default(), &CancelFlag::new());
    let cache_conn = tidyr_core::cache::open(&cache_path).unwrap();
    let groups = tidyr_core::dedupe::find_duplicates(&scanned_cold.files, Some(&cache_conn));
    let cold_dur = start_cold.elapsed();
    println!("Cold scan + dedupe: {:.2?} (target: <= 30s)", cold_dur);
    assert_eq!(scanned_cold.files.len(), 100_000);
    assert!(!groups.is_empty());

    // 2. Warm Scan (populated cache)
    println!("=== 2. Warm Scan ===");
    let start_warm = Instant::now();
    let scanned_warm = scan_folder(&root, &[], &ScanProgress::default(), &CancelFlag::new());
    let groups_warm = tidyr_core::dedupe::find_duplicates(&scanned_warm.files, Some(&cache_conn));
    let warm_dur = start_warm.elapsed();
    println!("Warm scan + dedupe: {:.2?} (target: <= 10s)", warm_dur);
    assert_eq!(scanned_warm.files.len(), 100_000);
    assert_eq!(groups_warm.len(), groups.len());

    // 3. Plan
    println!("=== 3. Plan ===");
    let start_plan = Instant::now();
    let built = plan::build_plan(
        &root,
        &scanned_warm.files,
        &scanned_warm.empty_files,
        &scanned_warm.dirs,
        &groups_warm,
        OrganizeMode::ByType,
        &RulesConfig::default(),
        &KeeperConfig::default(),
        1_700_000_000,
    )
    .unwrap();
    let plan_dur = start_plan.elapsed();
    println!("Plan build: {:.2?}", plan_dur);
    assert!(built.actions.len() >= 5_000);

    // 4. Memory check
    #[cfg(target_os = "linux")]
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if line.starts_with("VmHWM:") || line.starts_with("VmRSS:") {
                println!("{line}");
            }
        }
    }
}

fn reviewed_plan(root: &Path) -> plan::Plan {
    let scanned = scan_folder(root, &[], &ScanProgress::default(), &CancelFlag::new());
    let groups = tidyr_core::dedupe::find_duplicates(&scanned.files, None);
    plan::build_plan(
        root,
        &scanned.files,
        &scanned.empty_files,
        &scanned.dirs,
        &groups,
        OrganizeMode::ByType,
        &RulesConfig::default(),
        &KeeperConfig::default(),
        quarantine::now_secs(),
    )
    .unwrap()
}

#[test]
fn safety_pending_moves_reconcile_before_after_link_copy_and_partial_copy() {
    for phase in ["before", "moved", "linked", "copied", "partial"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("files");
        let app_data = dir.path().join("appdata");
        fs::create_dir(&root).unwrap();
        let source = root.join("source.txt");
        let destination = root.join("organized/source.txt");
        fs::write(&source, b"reviewed payload").unwrap();
        let before = snapshot_tree(&root);
        let conn = journal::open(&app_data.join("journal.db")).unwrap();
        let session = journal::begin_session(&conn, phase).unwrap();
        let hash = quarantine::blake3_file(&source).unwrap();
        journal::record_before(
            &conn,
            &session,
            &plan::Action::Move {
                from: source.clone(),
                to: destination.clone(),
            },
            plan::Category::Rapikan,
            &serde_json::json!({
                "version": 1, "actual_dest": destination, "hash": hash,
                "size": fs::metadata(&source).unwrap().len()
            }),
        )
        .unwrap();
        match phase {
            "moved" => move_fixture(&source, &destination),
            "linked" | "copied" | "partial" => {
                fs::create_dir_all(destination.parent().unwrap()).unwrap();
                match phase {
                    "linked" => fs::hard_link(&source, &destination).unwrap(),
                    "copied" => {
                        fs::copy(&source, &destination).unwrap();
                    }
                    _ => fs::write(&destination, b"partial").unwrap(),
                }
            }
            _ => {}
        }
        // No completion write: reopen both stores as after process death.
        drop(conn);
        let conn = journal::open(&app_data.join("journal.db")).unwrap();
        let q = Quarantine::open(&app_data).unwrap();
        let outcomes = apply::undo_session(&conn, &q, &session).unwrap();
        assert_eq!(outcomes.len(), 1);
        if phase == "partial" {
            assert_eq!(outcomes[0].status, apply::ActionStatus::Failed);
            assert_eq!(fs::read(&source).unwrap(), b"reviewed payload");
            assert_eq!(fs::read(&destination).unwrap(), b"partial");
            assert_eq!(journal::interrupted_sessions(&conn).unwrap().len(), 1);
        } else {
            assert_eq!(outcomes[0].status, apply::ActionStatus::Done);
            assert_eq!(snapshot_tree(&root), before);
            let repeated = apply::undo_session(&conn, &q, &session).unwrap();
            assert_eq!(repeated[0].status, apply::ActionStatus::Done);
            assert_eq!(snapshot_tree(&root), before);
        }
    }
}

#[test]
fn safety_apply_completion_failure_keeps_durable_inverse_and_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    let app_data = dir.path().join("appdata");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("doc.txt"), b"reviewed payload").unwrap();
    let before = snapshot_tree(&root);
    let reviewed = reviewed_plan(&root);
    let conn = journal::open(&app_data.join("journal.db")).unwrap();
    let q = Quarantine::open(&app_data).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER deny_completion BEFORE UPDATE OF done ON entries
         BEGIN SELECT RAISE(ABORT, 'completion unavailable'); END;",
    )
    .unwrap();
    let ctx = ApplyContext {
        journal_conn: &conn,
        quarantine: &q,
        app_data_dir: &app_data,
        large_batch_approved: false,
    };
    assert!(apply::apply_plan(
        &reviewed,
        &ctx,
        &apply::ApplyProgress::default(),
        &CancelFlag::new()
    )
    .is_err());
    let session = journal::interrupted_sessions(&conn).unwrap()[0].id.clone();
    let entries = journal::session_entries(&conn, &session).unwrap();
    assert_eq!(entries.len(), 1);
    assert!(!entries[0].done);
    assert_eq!(entries[0].undo_data["hash"].as_str().unwrap().len(), 64);
    let destination = PathBuf::from(entries[0].undo_data["actual_dest"].as_str().unwrap());
    assert!(destination.exists());
    assert!(!root.join("doc.txt").exists());
    drop(conn);
    drop(q);
    let conn = journal::open(&app_data.join("journal.db")).unwrap();
    let q = Quarantine::open(&app_data).unwrap();
    let outcomes = apply::undo_session(&conn, &q, &session).unwrap();
    assert_eq!(outcomes[0].status, apply::ActionStatus::Done);
    assert_eq!(snapshot_tree(&root), before);
}

#[test]
fn safety_reviewed_snapshot_survives_serialization_and_rejects_changes_or_missing_identity() {
    for missing in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("files");
        let app_data = dir.path().join("appdata");
        fs::create_dir(&root).unwrap();
        let source = root.join("doc.txt");
        fs::write(&source, b"reviewed").unwrap();
        fs::write(root.join("reviewed-copy.txt"), b"reviewed").unwrap();
        let reviewed = reviewed_plan(&root);
        let mut reviewed: plan::Plan =
            serde_json::from_str(&serde_json::to_string(&reviewed).unwrap()).unwrap();
        // Duplicate content already has a reviewed full hash, so even a
        // same-size rewrite with a preserved mtime must fail closed.
        reviewed
            .actions
            .retain(|action| action.action.target_path() == Some(source.as_path()));
        if missing {
            reviewed.fingerprints.clear();
        } else {
            let mtime =
                filetime::FileTime::from_last_modification_time(&fs::metadata(&source).unwrap());
            fs::write(&source, b"tampered").unwrap();
            filetime::set_file_mtime(&source, mtime).unwrap();
        }
        let before = snapshot_tree(&root);
        let conn = journal::open(&app_data.join("journal.db")).unwrap();
        let q = Quarantine::open(&app_data).unwrap();
        let ctx = ApplyContext {
            journal_conn: &conn,
            quarantine: &q,
            app_data_dir: &app_data,
            large_batch_approved: false,
        };
        let result = apply::apply_plan(
            &reviewed,
            &ctx,
            &apply::ApplyProgress::default(),
            &CancelFlag::new(),
        )
        .unwrap();
        assert_eq!(result.files_moved, 0);
        assert!(result
            .outcomes
            .iter()
            .all(|o| o.status != apply::ActionStatus::Done));
        assert_eq!(snapshot_tree(&root), before);
        assert!(journal::session_entries(&conn, &result.session_id)
            .unwrap()
            .is_empty());
    }
}

#[test]
fn safety_keeper_must_survive_even_in_custom_cross_category_plans() {
    for mode in [
        "all_quarantined",
        "keeper_changed",
        "alias_only",
        "keeper_moved_first",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("files");
        let app_data = dir.path().join("appdata");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a.txt"), b"same bytes").unwrap();
        fs::write(root.join("b.txt"), b"same bytes").unwrap();
        let mut reviewed = reviewed_plan(&root);
        let group = reviewed.dup_groups[0].clone();
        let keeper = group.files[group.keeper].path.clone();
        let duplicate = group.files[1 - group.keeper].path.clone();
        reviewed
            .actions
            .retain(|a| matches!(a.action, plan::Action::Quarantine { .. }));
        match mode {
            "all_quarantined" => reviewed.actions.push(plan::PlanAction {
                id: "custom-installer".to_string(),
                action: plan::Action::Quarantine {
                    path: keeper.clone(),
                    reason: String::new(),
                },
                category: plan::Category::Installer,
                reason: String::new(),
                bytes_affected: 10,
                enabled: true,
                group_id: None,
            }),
            "keeper_changed" => fs::write(&keeper, b"other data").unwrap(),
            "alias_only" => {
                reviewed.fingerprints.remove(&keeper);
                let alias = root.join(".").join(duplicate.file_name().unwrap());
                let identity = reviewed.fingerprints[&duplicate].clone();
                reviewed.fingerprints.insert(alias, identity);
            }
            "keeper_moved_first" => reviewed.actions.insert(
                0,
                plan::PlanAction {
                    id: "move-keeper".to_string(),
                    action: plan::Action::Move {
                        from: keeper.clone(),
                        to: root.join("kept/keeper.txt"),
                    },
                    category: plan::Category::Rapikan,
                    reason: String::new(),
                    bytes_affected: 10,
                    enabled: true,
                    group_id: None,
                },
            ),
            _ => unreachable!(),
        }
        // The executor must enforce the invariant even without group metadata.
        reviewed.dup_groups.clear();
        for action in &mut reviewed.actions {
            action.group_id = None;
        }
        let reviewed: plan::Plan =
            serde_json::from_str(&serde_json::to_string(&reviewed).unwrap()).unwrap();
        let before = snapshot_tree(&root);
        let conn = journal::open(&app_data.join("journal.db")).unwrap();
        let q = Quarantine::open(&app_data).unwrap();
        let ctx = ApplyContext {
            journal_conn: &conn,
            quarantine: &q,
            app_data_dir: &app_data,
            large_batch_approved: false,
        };
        let result = apply::apply_plan(
            &reviewed,
            &ctx,
            &apply::ApplyProgress::default(),
            &CancelFlag::new(),
        )
        .unwrap();
        if mode == "keeper_moved_first" {
            assert_eq!(result.files_quarantined, 1);
            assert!(root.join("kept/keeper.txt").exists());
            assert!(apply::undo_session(&conn, &q, &result.session_id)
                .unwrap()
                .iter()
                .all(|outcome| outcome.status == apply::ActionStatus::Done));
            assert_eq!(snapshot_tree(&root), before);
        } else {
            assert_eq!(
                result.files_quarantined, 0,
                "mode {mode}: {:?}",
                result.outcomes
            );
            assert_eq!(snapshot_tree(&root), before);
            assert!(q.list().unwrap().is_empty());
        }
    }
}

#[test]
fn safety_undo_rejects_same_size_replacement_and_never_guesses_siblings() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    let app_data = dir.path().join("appdata");
    fs::create_dir(&root).unwrap();
    let source = root.join("doc.txt");
    let destination = root.join("sorted/doc.txt");
    fs::write(&source, b"original").unwrap();
    let hash = quarantine::blake3_file(&source).unwrap();
    let conn = journal::open(&app_data.join("journal.db")).unwrap();
    let q = Quarantine::open(&app_data).unwrap();
    let session = journal::begin_session(&conn, "identity").unwrap();
    let id = journal::record_before(
        &conn,
        &session,
        &plan::Action::Move {
            from: source.clone(),
            to: destination.clone(),
        },
        plan::Category::Rapikan,
        &serde_json::json!({"actual_dest": destination, "hash": hash, "size": 8}),
    )
    .unwrap();
    move_fixture(&source, &destination);
    journal::mark_done(&conn, id).unwrap();
    fs::write(&destination, b"impostor").unwrap();
    fs::write(root.join("sorted/doc (2).txt"), b"original").unwrap();
    let before = snapshot_tree(&root);
    let outcomes = apply::undo_session(&conn, &q, &session).unwrap();
    assert_eq!(outcomes[0].status, apply::ActionStatus::Failed);
    assert_eq!(snapshot_tree(&root), before);
    assert!(!source.exists());
}

#[test]
fn safety_legacy_move_without_hash_is_readable_but_never_blindly_replayed() {
    let dir = tempfile::tempdir().unwrap();
    let app_data = dir.path().join("appdata");
    let source = dir.path().join("old.txt");
    let destination = dir.path().join("new.txt");
    fs::write(&destination, b"not proven to be the old file").unwrap();
    let conn = journal::open(&app_data.join("journal.db")).unwrap();
    let q = Quarantine::open(&app_data).unwrap();
    let session = journal::begin_session(&conn, "old").unwrap();
    let id = journal::record_before(
        &conn,
        &session,
        &plan::Action::Move {
            from: source.clone(),
            to: destination.clone(),
        },
        plan::Category::Rapikan,
        &serde_json::json!({"actual_dest": destination}),
    )
    .unwrap();
    journal::mark_done(&conn, id).unwrap();
    assert_eq!(journal::session_entries(&conn, &session).unwrap().len(), 1);
    let outcomes = apply::undo_session(&conn, &q, &session).unwrap();
    assert_eq!(outcomes[0].status, apply::ActionStatus::Failed);
    assert!(!source.exists());
    assert_eq!(
        fs::read(&destination).unwrap(),
        b"not proven to be the old file"
    );
    assert_eq!(
        journal::list_sessions(&conn).unwrap()[0].status,
        journal::SessionStatus::InProgress
    );
}

#[test]
fn safety_corrupt_action_category_or_inverse_json_errors_before_undo() {
    for column in ["action", "category", "undo_data"] {
        let dir = tempfile::tempdir().unwrap();
        let app_data = dir.path().join("appdata");
        let conn = journal::open(&app_data.join("journal.db")).unwrap();
        let q = Quarantine::open(&app_data).unwrap();
        let session = journal::begin_session(&conn, "corrupt").unwrap();
        let path = dir.path().join("must-not-be-created");
        let id = journal::record_before(
            &conn,
            &session,
            &plan::Action::DeleteEmptyDir { path: path.clone() },
            plan::Category::FolderKosong,
            &serde_json::json!({}),
        )
        .unwrap();
        journal::mark_done(&conn, id).unwrap();
        conn.execute(
            &format!("UPDATE entries SET {column} = '{{bad-json' WHERE id = ?1"),
            [id],
        )
        .unwrap();
        assert!(journal::session_entries(&conn, &session).is_err());
        assert!(apply::undo_session(&conn, &q, &session).is_err());
        assert!(!path.exists());
    }
}

#[test]
fn safety_large_batch_requires_explicit_approval_and_counts_moves() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    let app_data = dir.path().join("appdata");
    fs::create_dir(&root).unwrap();
    for index in 0..52 {
        fs::write(
            root.join(format!("copy-{index}.txt")),
            b"same reviewed content",
        )
        .unwrap();
    }
    let reviewed = reviewed_plan(&root);
    assert!(plan::needs_confirmation(&reviewed));
    let before = snapshot_tree(&root);
    let conn = journal::open(&app_data.join("journal.db")).unwrap();
    let q = Quarantine::open(&app_data).unwrap();
    let mut ctx = ApplyContext {
        journal_conn: &conn,
        quarantine: &q,
        app_data_dir: &app_data,
        large_batch_approved: false,
    };
    assert!(apply::apply_plan(
        &reviewed,
        &ctx,
        &apply::ApplyProgress::default(),
        &CancelFlag::new()
    )
    .is_err());
    assert!(journal::list_sessions(&conn).unwrap().is_empty());
    assert_eq!(snapshot_tree(&root), before);
    ctx.large_batch_approved = true;
    let result = apply::apply_plan(
        &reviewed,
        &ctx,
        &apply::ApplyProgress::default(),
        &CancelFlag::new(),
    )
    .unwrap();
    assert_eq!(result.files_quarantined, 51);
    assert!(apply::undo_session(&conn, &q, &result.session_id)
        .unwrap()
        .iter()
        .all(|outcome| outcome.status == apply::ActionStatus::Done));
    assert_eq!(snapshot_tree(&root), before);
    let mut moves = reviewed_plan(&root);
    moves
        .actions
        .retain(|a| matches!(a.action, plan::Action::Move { .. }));
    moves.actions[0].bytes_affected = 1024 * 1024 * 1024 + 1;
    ctx.large_batch_approved = false;
    assert!(
        plan::needs_confirmation(&moves),
        "moves also count toward 1 GiB"
    );
    assert!(apply::apply_plan(
        &moves,
        &ctx,
        &apply::ApplyProgress::default(),
        &CancelFlag::new()
    )
    .is_err());
    assert_eq!(snapshot_tree(&root), before);
    assert!(!plan::batch_needs_confirmation(50, 1024 * 1024 * 1024));
    assert!(plan::batch_needs_confirmation(51, 0));
    assert!(plan::batch_needs_confirmation(0, 1024 * 1024 * 1024 + 1));
}

#[test]
fn safety_journal_failures_propagate_before_apply_and_undo_mutations() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    let app_data = dir.path().join("appdata");
    fs::create_dir(&root).unwrap();
    let source = root.join("doc.txt");
    fs::write(&source, b"reviewed").unwrap();
    let reviewed = reviewed_plan(&root);
    let conn = journal::open(&app_data.join("journal.db")).unwrap();
    let q = Quarantine::open(&app_data).unwrap();
    let ctx = ApplyContext {
        journal_conn: &conn,
        quarantine: &q,
        app_data_dir: &app_data,
        large_batch_approved: false,
    };
    conn.execute_batch(
        "CREATE TRIGGER deny_entry BEFORE INSERT ON entries
         BEGIN SELECT RAISE(ABORT, 'journal unavailable'); END;",
    )
    .unwrap();
    assert!(apply::apply_plan(
        &reviewed,
        &ctx,
        &apply::ApplyProgress::default(),
        &CancelFlag::new()
    )
    .is_err());
    assert_eq!(fs::read(&source).unwrap(), b"reviewed");
    conn.execute_batch("DROP TRIGGER deny_entry;").unwrap();
    let result = apply::apply_plan(
        &reviewed,
        &ctx,
        &apply::ApplyProgress::default(),
        &CancelFlag::new(),
    )
    .unwrap();
    assert!(!source.exists());
    let before = snapshot_tree(&root);
    conn.execute_batch(
        "CREATE TRIGGER deny_inverse BEFORE UPDATE OF undo_data ON entries
         BEGIN SELECT RAISE(ABORT, 'inverse unavailable'); END;",
    )
    .unwrap();
    assert!(apply::undo_session(&conn, &q, &result.session_id).is_err());
    assert_eq!(
        snapshot_tree(&root),
        before,
        "restore must not precede its durable inverse"
    );
    conn.execute_batch("DROP TRIGGER deny_inverse;").unwrap();
    assert!(apply::undo_session(&conn, &q, &result.session_id)
        .unwrap()
        .iter()
        .all(|outcome| outcome.status == apply::ActionStatus::Done));
    assert_eq!(fs::read(&source).unwrap(), b"reviewed");
}

#[test]
fn safety_quarantine_completion_failure_recovers_pending_entry() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    let app_data = dir.path().join("appdata");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("a.txt"), b"same reviewed bytes").unwrap();
    fs::write(root.join("b.txt"), b"same reviewed bytes").unwrap();
    let before = snapshot_tree(&root);
    let reviewed = reviewed_plan(&root);
    let conn = journal::open(&app_data.join("journal.db")).unwrap();
    let q = Quarantine::open(&app_data).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER deny_completion BEFORE UPDATE OF done ON entries
         BEGIN SELECT RAISE(ABORT, 'completion unavailable'); END;",
    )
    .unwrap();
    let ctx = ApplyContext {
        journal_conn: &conn,
        quarantine: &q,
        app_data_dir: &app_data,
        large_batch_approved: false,
    };
    assert!(apply::apply_plan(
        &reviewed,
        &ctx,
        &apply::ApplyProgress::default(),
        &CancelFlag::new()
    )
    .is_err());
    let session = journal::interrupted_sessions(&conn).unwrap()[0].id.clone();
    let entries = journal::session_entries(&conn, &session).unwrap();
    assert_eq!(entries.len(), 1);
    assert!(!entries[0].done);
    let record = q
        .get(entries[0].undo_data["quarantine_id"].as_i64().unwrap())
        .unwrap()
        .unwrap();
    assert!(!record.original_path.exists());
    assert!(record.stored_path.exists());
    drop(conn);
    drop(q);
    let conn = journal::open(&app_data.join("journal.db")).unwrap();
    let q = Quarantine::open(&app_data).unwrap();
    assert!(apply::undo_session(&conn, &q, &session)
        .unwrap()
        .iter()
        .all(|outcome| outcome.status == apply::ActionStatus::Done));
    assert_eq!(snapshot_tree(&root), before);
    assert!(q.list().unwrap().is_empty());
}

#[test]
fn safety_exact_inverse_preserves_preexisting_directories_and_collision_occupants() {
    for occupied in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("files");
        let app_data = dir.path().join("appdata");
        fs::create_dir_all(root.join("sorted")).unwrap();
        let source = root.join("doc.txt");
        let requested = root.join("sorted/doc.txt");
        fs::write(&source, b"reviewed payload").unwrap();
        if occupied {
            fs::write(&requested, b"unrelated occupant").unwrap();
        }
        let before = snapshot_tree(&root);
        let before_dirs = list_dirs(&root);
        let mut reviewed = reviewed_plan(&root);
        reviewed.actions = vec![plan::PlanAction {
            id: "custom-move".to_string(),
            action: plan::Action::Move {
                from: source.clone(),
                to: requested.clone(),
            },
            category: plan::Category::Rapikan,
            reason: String::new(),
            bytes_affected: 16,
            enabled: true,
            group_id: None,
        }];
        let conn = journal::open(&app_data.join("journal.db")).unwrap();
        let q = Quarantine::open(&app_data).unwrap();
        let ctx = ApplyContext {
            journal_conn: &conn,
            quarantine: &q,
            app_data_dir: &app_data,
            large_batch_approved: false,
        };
        let result = apply::apply_plan(
            &reviewed,
            &ctx,
            &apply::ApplyProgress::default(),
            &CancelFlag::new(),
        )
        .unwrap();
        assert_eq!(result.files_moved, 1);
        let entries = journal::session_entries(&conn, &result.session_id).unwrap();
        let actual = PathBuf::from(entries[0].undo_data["actual_dest"].as_str().unwrap());
        assert_eq!(actual == requested, !occupied);
        assert_eq!(fs::read(&actual).unwrap(), b"reviewed payload");
        assert!(apply::undo_session(&conn, &q, &result.session_id)
            .unwrap()
            .iter()
            .all(|outcome| outcome.status == apply::ActionStatus::Done));
        assert_eq!(snapshot_tree(&root), before);
        assert_eq!(list_dirs(&root), before_dirs);
    }
}

#[test]
fn safety_legacy_quarantine_without_entry_hash_uses_verified_session_mapping() {
    let dir = tempfile::tempdir().unwrap();
    let app_data = dir.path().join("appdata");
    let source = dir.path().join("original.txt");
    fs::write(&source, b"historical bytes").unwrap();
    let conn = journal::open(&app_data.join("journal.db")).unwrap();
    let q = Quarantine::open(&app_data).unwrap();
    let session = journal::begin_session(&conn, "legacy").unwrap();
    let rec = q.quarantine_file(&source, 16, 123, &session).unwrap();
    let id = journal::record_before(
        &conn,
        &session,
        &plan::Action::Quarantine {
            path: source.clone(),
            reason: String::new(),
        },
        plan::Category::Duplikat,
        &serde_json::json!({}),
    )
    .unwrap();
    journal::mark_done(&conn, id).unwrap();
    let outcomes = apply::undo_session(&conn, &q, &session).unwrap();
    assert_eq!(outcomes[0].status, apply::ActionStatus::Done);
    assert_eq!(fs::read(&source).unwrap(), b"historical bytes");
    assert!(!rec.stored_path.exists());
    assert!(q.list().unwrap().is_empty());
}

#[test]
fn safety_plan_reuses_duplicate_hashes_and_captures_unique_inverse_only_at_apply() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    let app_data = dir.path().join("appdata");
    fs::create_dir(&root).unwrap();
    let unique = root.join("unique.txt");
    fs::write(&unique, b"unique reviewed metadata").unwrap();
    fs::write(root.join("a.txt"), b"matching duplicate").unwrap();
    fs::write(root.join("b.txt"), b"matching duplicate").unwrap();
    let before = snapshot_tree(&root);
    let mut reviewed = reviewed_plan(&root);
    assert!(reviewed.fingerprints[&unique].hash.is_none());
    for group in &reviewed.dup_groups {
        for file in &group.files {
            assert_eq!(
                reviewed.fingerprints[&file.path].hash.as_deref(),
                Some(group.hash.as_str())
            );
        }
    }
    reviewed
        .actions
        .retain(|action| action.action.target_path() == Some(unique.as_path()));
    let reviewed: plan::Plan =
        serde_json::from_str(&serde_json::to_string(&reviewed).unwrap()).unwrap();
    let expected_hash = quarantine::blake3_file(&unique).unwrap();
    let conn = journal::open(&app_data.join("journal.db")).unwrap();
    let q = Quarantine::open(&app_data).unwrap();
    let ctx = ApplyContext {
        journal_conn: &conn,
        quarantine: &q,
        app_data_dir: &app_data,
        large_batch_approved: false,
    };
    let result = apply::apply_plan(
        &reviewed,
        &ctx,
        &apply::ApplyProgress::default(),
        &CancelFlag::new(),
    )
    .unwrap();
    assert_eq!(result.files_moved, 1);
    let entries = journal::session_entries(&conn, &result.session_id).unwrap();
    assert_eq!(
        entries[0].undo_data["hash"].as_str(),
        Some(expected_hash.as_str())
    );
    assert!(apply::undo_session(&conn, &q, &result.session_id)
        .unwrap()
        .iter()
        .all(|outcome| outcome.status == apply::ActionStatus::Done));
    assert_eq!(snapshot_tree(&root), before);
}

#[test]
fn safety_bounded_apply_undo_profile() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    let app_data = dir.path().join("appdata");
    fs::create_dir_all(&root).unwrap();
    for index in 0..100 {
        fs::write(
            root.join(format!("doc-{index}.txt")),
            format!("unique payload {index}"),
        )
        .unwrap();
    }
    for index in 0..10 {
        fs::write(
            root.join(format!("copy-{index}.txt")),
            format!("unique payload {index}"),
        )
        .unwrap();
    }
    let before = snapshot_tree(&root);
    let start = std::time::Instant::now();
    let reviewed = reviewed_plan(&root);
    let plan_elapsed = start.elapsed();
    let conn = journal::open(&app_data.join("journal.db")).unwrap();
    let q = Quarantine::open(&app_data).unwrap();
    let ctx = ApplyContext {
        journal_conn: &conn,
        quarantine: &q,
        app_data_dir: &app_data,
        large_batch_approved: false,
    };
    let start = std::time::Instant::now();
    let result = apply::apply_plan(
        &reviewed,
        &ctx,
        &apply::ApplyProgress::default(),
        &CancelFlag::new(),
    )
    .unwrap();
    let apply_elapsed = start.elapsed();
    let start = std::time::Instant::now();
    let outcomes = apply::undo_session(&conn, &q, &result.session_id).unwrap();
    let undo_elapsed = start.elapsed();
    assert!(outcomes
        .iter()
        .all(|outcome| outcome.status == apply::ActionStatus::Done));
    assert_eq!(snapshot_tree(&root), before);
    println!("110-file plan={plan_elapsed:?} apply={apply_elapsed:?} undo={undo_elapsed:?}");
}
