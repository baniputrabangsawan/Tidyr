//! F16/F17: opt-in watching and scheduled review.
//!
//! These tests are the contract. Watching must never move a half-written
//! download, never feed on its own directories, and never apply anything
//! without review. The last test drives a real OS watcher, because a decision
//! engine that is never connected to `notify` would prove nothing.
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tidyr_core::apply::{self, ApplyContext};
use tidyr_core::backend::FsBackend;
use tidyr_core::journal;
use tidyr_core::plan::{Action, Category};
use tidyr_core::quarantine;
use tidyr_core::scan::CancelFlag;
use tidyr_core::watch::{
    self, Cadence, IgnoreReason, InboxKind, InboxStore, Observed, OwnDirs, ScheduleConfig,
    SettleTracker, WatchConfig, WatchRoot,
};
use tidyr_core::watch_source::{self, Batch, DEFAULT_DEBOUNCE};

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// A config that is on, with one root and a short settle window.
fn active_config(root: &Path) -> WatchConfig {
    WatchConfig {
        enabled: true,
        roots: vec![WatchRoot {
            path: root.to_path_buf(),
            auto_move: false,
        }],
        settle_secs: 5,
        ..Default::default()
    }
}

fn observed(root: &Path, name: &str, size: u64, stable_for: Duration) -> Observed {
    Observed {
        path: root.join(name),
        size,
        is_file: true,
        stable_for,
        previous_size: Some(size),
    }
}

/// Watching is off until the user turns it on. A default config must produce
/// nothing even when every file looks perfectly stable.
#[test]
fn watching_does_nothing_until_it_is_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    std::fs::create_dir_all(&root).unwrap();
    let own = OwnDirs::new(&dir.path().join("app"));
    let config = WatchConfig {
        // Off, with a root configured, to prove `enabled` alone decides.
        roots: vec![WatchRoot {
            path: root.clone(),
            auto_move: true,
        }],
        ..Default::default()
    };
    assert!(!config.is_active());
    let observation = [observed(&root, "a.pdf", 10, Duration::from_secs(60))];
    let plan = watch::build_pass(&config, &own, &observation, 0, now_secs()).unwrap();
    assert!(plan.is_none(), "a disabled watcher must propose nothing");
}

/// A download that is still arriving is never proposed: moving it would corrupt
/// the file the user is waiting for.
#[test]
fn a_partial_download_is_never_proposed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    std::fs::create_dir_all(&root).unwrap();
    let own = OwnDirs::new(&dir.path().join("app"));
    let config = active_config(&root);

    for name in [
        "movie.mp4.crdownload",
        "setup.exe.part",
        "draft.tmp",
        "x.download",
    ] {
        let observation = [observed(&root, name, 100, Duration::from_secs(60))];
        let plan = watch::build_pass(&config, &own, &observation, 0, now_secs()).unwrap();
        assert!(plan.is_none(), "{name} must never be proposed");
    }
}

/// A file whose size is still changing is skipped, then proposed once it has
/// held still long enough. This is the ">= N seconds" rule, driven by an
/// injected clock so the test does not sleep.
#[test]
fn a_file_is_proposed_only_after_its_size_settles() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    std::fs::create_dir_all(&root).unwrap();
    let own = OwnDirs::new(&dir.path().join("app"));
    let config = active_config(&root);
    let path = root.join("report.pdf");
    std::fs::write(&path, b"partial").unwrap();
    let mut tracker = SettleTracker::default();
    let start = Instant::now();

    // First sighting: nothing has been stable yet.
    let first = tracker.observe(&path, 7, start);
    assert_eq!(
        watch::classify(&first, &config, &own),
        Some(IgnoreReason::StillChanging)
    );

    // The producer grows the file: the window restarts, it does not accumulate.
    let grown = tracker.observe(&path, 900, start + Duration::from_secs(4));
    assert_eq!(
        watch::classify(&grown, &config, &own),
        Some(IgnoreReason::StillChanging),
        "a size change restarts the settle window"
    );

    // Still too soon.
    let soon = tracker.observe(&path, 900, start + Duration::from_secs(6));
    assert_eq!(
        watch::classify(&soon, &config, &own),
        Some(IgnoreReason::StillChanging)
    );

    // Now it has been identical for the whole window.
    let settled = tracker.observe(&path, 900, start + Duration::from_secs(12));
    assert_eq!(watch::classify(&settled, &config, &own), None);
    let plan = watch::build_pass(&config, &own, &[settled], 0, now_secs())
        .unwrap()
        .expect("a settled file is proposed");
    assert_eq!(plan.entries.len(), 1);
    assert_eq!(plan.kind, InboxKind::Watch);
    assert!(!plan.auto_applied);
}

/// Beres's own stores are ignored, including a quarantine directory nested under
/// a watch root. Without this a plan could propose moving its own journal.
#[test]
fn beres_own_folders_never_feed_the_watcher() {
    let dir = tempfile::tempdir().unwrap();
    // App data lives *inside* the watched root, the worst realistic case.
    let root = dir.path().join("files");
    let app = root.join(".tidyr");
    std::fs::create_dir_all(app.join("quarantine")).unwrap();
    let own = OwnDirs::new(&app);
    let config = active_config(&root);

    for inner in [
        ".tidyr/quarantine/2024/a.pdf",
        ".tidyr/journal.db",
        ".tidyr/cache.db",
        ".tidyr/inbox",
        ".tidyr/settings.json",
    ] {
        let path = root.join(inner);
        let observation = [Observed {
            path: path.clone(),
            size: 10,
            is_file: true,
            stable_for: Duration::from_secs(60),
            previous_size: Some(10),
        }];
        assert_eq!(
            watch::classify(&observation[0], &config, &own),
            Some(IgnoreReason::OwnDirectory),
            "{inner} belongs to Beres and must be ignored"
        );
        let plan = watch::build_pass(&config, &own, &observation, 0, now_secs()).unwrap();
        assert!(plan.is_none(), "{inner} must not appear in a plan");
    }

    // A normal file beside it is still proposed, so the rule is not over-broad.
    let normal = [observed(&root, "notes.pdf", 10, Duration::from_secs(60))];
    assert!(watch::build_pass(&config, &own, &normal, 0, now_secs())
        .unwrap()
        .is_some());
}

/// A proposal is reviewed like any other plan: it is not applied by existing.
#[test]
fn a_proposal_is_never_applied_without_review() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    std::fs::create_dir_all(&root).unwrap();
    let file = root.join("a.pdf");
    std::fs::write(&file, b"content").unwrap();
    let own = OwnDirs::new(&dir.path().join("app"));
    let config = active_config(&root);
    let observation = [observed(&root, "a.pdf", 7, Duration::from_secs(60))];

    let inbox_plan = watch::build_pass(&config, &own, &observation, 0, now_secs())
        .unwrap()
        .expect("a settled file is proposed");
    let inbox = InboxStore::open(&dir.path().join("app/inbox.db")).unwrap();
    assert!(inbox.push(&inbox_plan, 5).unwrap());
    assert_eq!(inbox.pending().unwrap(), 1);
    // The file is untouched: producing a plan performed no move.
    assert!(file.exists(), "a proposal must not move anything");

    // Turning it into a plan also moves nothing; only the executor can.
    let plan = inbox.to_plan(&inbox_plan.id).unwrap().unwrap();
    assert_eq!(plan.actions.len(), 1);
    assert!(matches!(plan.actions[0].action, Action::Move { .. }));
    assert!(file.exists(), "reviewing a proposal must not move anything");

    // Every action is a Move; a watch can never quarantine a file.
    for action in &plan.actions {
        assert!(
            matches!(action.action, Action::Move { .. }),
            "watching may only move, never remove"
        );
        assert_eq!(action.category, Category::Rapikan);
    }
}

/// After the user does approve, the move is journaled and undo is exact.
#[test]
fn an_approved_proposal_round_trips_through_the_journal() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    let app = dir.path().join("app");
    std::fs::create_dir_all(&root).unwrap();
    let file = root.join("a.pdf");
    std::fs::write(&file, b"content").unwrap();

    let own = OwnDirs::new(&app);
    let config = active_config(&root);
    let stable = Duration::from_secs(60);
    let observation = [observed(&root, "a.pdf", 7, stable)];
    let inbox_plan = watch::build_pass(&config, &own, &observation, 0, now_secs())
        .unwrap()
        .unwrap();
    let plan = watch::inbox_plan_to_plan(&inbox_plan);

    // The reviewed plan needs the snapshots the scanner would have produced.
    let mut plan = plan;
    let metadata = std::fs::metadata(&file).unwrap();
    plan.fingerprints.insert(
        file.clone(),
        tidyr_core::plan::FileSnapshot {
            size: metadata.len(),
            mtime: metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_secs() as i64)
                .unwrap_or(0),
            hash: Some(quarantine::blake3_file(&file).unwrap()),
        },
    );

    let conn = journal::open(&app.join("journal.db")).unwrap();
    let store = quarantine::Quarantine::open(&app).unwrap();
    let ctx = ApplyContext {
        journal_conn: &conn,
        quarantine: &store,
        app_data_dir: &app,
        large_batch_approved: false,
    };
    let result = apply::apply_plan(&plan, &ctx, &Default::default(), &CancelFlag::new()).unwrap();
    assert_eq!(result.files_moved, 1, "{:?}", result.outcomes);
    assert!(!file.exists());
    let moved_to = root.join("Dokumen").join("a.pdf");
    assert!(moved_to.exists(), "a PDF lands in Dokumen");

    let undone = apply::undo_session(&conn, &store, &result.session_id).unwrap();
    assert!(undone
        .iter()
        .all(|outcome| outcome.status == tidyr_core::apply::ActionStatus::Done));
    assert!(file.exists(), "undo restores the original path");
    assert!(!moved_to.exists());
}

/// The inbox applies back-pressure instead of growing without bound, and the
/// per-pass limit caps how much one burst can propose.
#[test]
fn limits_stop_a_burst_from_growing_without_bound() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    std::fs::create_dir_all(&root).unwrap();
    let own = OwnDirs::new(&dir.path().join("app"));
    let config = WatchConfig {
        max_pending_plans: 2,
        max_files_per_pass: 3,
        ..active_config(&root)
    };

    // A full inbox is back-pressure, not an error and not a plan.
    let one = [observed(&root, "a.pdf", 1, Duration::from_secs(60))];
    assert!(watch::build_pass(&config, &own, &one, 2, now_secs())
        .unwrap()
        .is_none());

    // Many stable files: only `max_files_per_pass` are proposed.
    let many: Vec<Observed> = (0..20)
        .map(|index| observed(&root, &format!("f{index}.pdf"), 1, Duration::from_secs(60)))
        .collect();
    let plan = watch::build_pass(&config, &own, &many, 0, now_secs())
        .unwrap()
        .expect("some files fit");
    assert_eq!(plan.entries.len(), 3);

    // And the store enforces the pending cap itself. Distinct ids model a
    // second pass producing a new proposal.
    let inbox = InboxStore::open(&dir.path().join("app/inbox.db")).unwrap();
    let mut other = plan.clone();
    other.id = "watch-2".into();
    let mut third = plan.clone();
    third.id = "watch-3".into();
    assert!(inbox.push(&plan, 2).unwrap());
    assert!(inbox.push(&other, 2).unwrap());
    assert!(!inbox.push(&third, 2).unwrap(), "the third is refused");
    assert_eq!(inbox.pending().unwrap(), 2);
    // Re-pushing the same id replaces instead of duplicating.
    assert!(inbox.push(&plan, 2).unwrap());
    assert_eq!(inbox.pending().unwrap(), 2);
}

/// "Jeda semua" stops everything and clears what was already waiting.
#[test]
fn pause_stops_watching_and_clears_the_inbox() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    std::fs::create_dir_all(&root).unwrap();
    let own = OwnDirs::new(&dir.path().join("app"));
    let mut config = active_config(&root);
    let stable = [observed(&root, "a.pdf", 1, Duration::from_secs(60))];

    let plan = watch::build_pass(&config, &own, &stable, 0, now_secs())
        .unwrap()
        .unwrap();
    let inbox = InboxStore::open(&dir.path().join("app/inbox.db")).unwrap();
    inbox.push(&plan, 5).unwrap();

    config.paused = true;
    assert!(!config.is_active());
    assert!(watch::build_pass(&config, &own, &stable, 0, now_secs())
        .unwrap()
        .is_none());
    assert_eq!(inbox.clear().unwrap(), 1);
    assert_eq!(inbox.pending().unwrap(), 0);
}

/// A root may not be listed twice: two watches on one tree would double every
/// event and every proposal.
#[test]
fn a_duplicated_watch_root_is_rejected() {
    let config = WatchConfig {
        enabled: true,
        roots: vec![
            WatchRoot {
                path: PathBuf::from("/tmp/tidyr-a"),
                auto_move: false,
            },
            WatchRoot {
                path: PathBuf::from("/tmp/tidyr-a/"),
                auto_move: false,
            },
        ],
        ..Default::default()
    };
    assert!(config.validate().is_err());
    assert!(WatchConfig::default().validate().is_ok());
}

/// Files already sitting in their own type folder are not proposed, so a watch
/// cannot shuffle a folder forever.
#[test]
fn a_file_already_in_place_is_not_proposed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    std::fs::create_dir_all(root.join("Dokumen")).unwrap();
    let own = OwnDirs::new(&dir.path().join("app"));
    let config = active_config(&root);
    let observation = [Observed {
        path: root.join("Dokumen/paper.pdf"),
        size: 1,
        is_file: true,
        stable_for: Duration::from_secs(60),
        previous_size: Some(1),
    }];
    assert!(
        watch::build_pass(&config, &own, &observation, 0, now_secs())
            .unwrap()
            .is_none()
    );
}

// ---------------------------------------------------------------------------
// F17: schedules
// ---------------------------------------------------------------------------

#[test]
fn a_schedule_runs_only_when_due_and_only_when_enabled() {
    let mut schedule = ScheduleConfig::default();
    assert!(!schedule.is_due(now_secs()), "off by default");

    schedule.enabled = true;
    schedule.cadence = Cadence::Weekly;
    let now = 1_700_000_000;
    schedule.last_run_secs = Some(now - 3600);
    assert!(!schedule.is_due(now), "ran an hour ago, not due");

    schedule.last_run_secs = Some(now - 8 * 86_400);
    assert!(schedule.is_due(now), "a week has passed");

    schedule.cadence = Cadence::Monthly;
    schedule.last_run_secs = Some(now - 8 * 86_400);
    assert!(!schedule.is_due(now), "eight days is not a month");

    schedule.last_run_secs = Some(now - 29 * 86_400);
    assert!(schedule.is_due(now));
}

#[test]
fn a_schedule_rejects_an_impossible_day_or_hour() {
    let mut schedule = ScheduleConfig {
        enabled: true,
        cadence: Cadence::Weekly,
        day: 7,
        ..Default::default()
    };
    assert!(schedule.validate().is_err(), "weekly day 7 does not exist");
    schedule.day = 6;
    assert!(schedule.validate().is_ok());
    schedule.cadence = Cadence::Monthly;
    schedule.day = 29;
    assert!(
        schedule.validate().is_err(),
        "day 29 is skipped in February"
    );
    schedule.day = 28;
    assert!(schedule.validate().is_ok());
}

/// A scheduled plan is a proposal with the same guarantee: moves only.
#[test]
fn a_scheduled_plan_is_a_proposal_of_moves_only() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    std::fs::create_dir_all(&root).unwrap();
    let inbox_plan = watch::InboxPlan {
        id: "schedule-1".into(),
        kind: InboxKind::Schedule,
        created_at: now_secs(),
        root: root.clone(),
        entries: vec![watch::InboxEntry {
            from: root.join("a.pdf"),
            to: root.join("Dokumen/a.pdf"),
            size: 10,
        }],
        auto_applied: false,
    };
    let plan = watch::inbox_plan_to_plan(&inbox_plan);
    assert!(plan
        .actions
        .iter()
        .all(|action| matches!(action.action, Action::Move { .. })));
    assert_eq!(inbox_plan.kind, InboxKind::Schedule);
}

// ---------------------------------------------------------------------------
// Real OS watcher: proves the engine is actually wired to `notify`
// ---------------------------------------------------------------------------

/// Drives a real recursive watch, writes a file, and checks that events arrive
/// and that the decision engine sees the file. Marked `#[ignore]` because it
/// depends on the kernel's inotify availability and on real time passing.
#[test]
fn a_real_watch_reports_a_created_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    std::fs::create_dir_all(&root).unwrap();
    let app = dir.path().join("app");
    let own = OwnDirs::new(&app);
    let config = active_config(&root);

    let (sender, receiver) = std::sync::mpsc::channel();
    let handle = watch_source::WatchHandle::start(&config, sender)
        .unwrap()
        .expect("watching is enabled");
    assert_eq!(handle.roots().len(), 1);

    std::fs::write(root.join("arrived.pdf"), b"hello").unwrap();
    let batch = watch_source::next_batch(&receiver, DEFAULT_DEBOUNCE)
        .unwrap()
        .expect("a created file produces an event");
    assert!(
        batch.paths.iter().any(|path| path.ends_with("arrived.pdf")),
        "the created file appears in the batch: {:?}",
        batch.paths
    );
    assert!(batch
        .paths
        .iter()
        .all(|path| !watch_source::is_own_path(path, &own)));

    // The engine refuses it immediately: it has not been stable yet.
    let mut tracker = SettleTracker::default();
    let plan =
        watch_source::run_pass(&config, &own, &mut tracker, &batch, 0, Instant::now()).unwrap();
    assert!(plan.is_none(), "a brand-new file is never proposed at once");

    drop(handle);
    // Disabling the watcher drops the OS registration.
    let (sender, _receiver) = std::sync::mpsc::channel();
    let disabled = WatchConfig::default();
    assert!(watch_source::WatchHandle::start(&disabled, sender)
        .unwrap()
        .is_none());
}

/// Reading metadata of a file that vanished must not abort the pass.
#[test]
fn a_file_that_vanishes_between_event_and_read_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    std::fs::create_dir_all(&root).unwrap();
    let mut tracker = SettleTracker::default();
    let gone = root.join("ghost.pdf");
    let batch = Batch {
        paths: vec![gone.clone()],
    };
    let observations = watch_source::observe_batch(&batch, &mut tracker, Instant::now());
    assert!(observations.is_empty());
    assert!(tracker.is_empty(), "a vanished path is forgotten");
    // And it will start a fresh window if it comes back.
    let observations =
        watch_source::observe_batch(&Batch { paths: vec![gone] }, &mut tracker, Instant::now());
    assert!(observations.is_empty());
    let _ = FsBackend;
}

// ---------------------------------------------------------------------------
// Worker lifecycle: owned by core, so shutdown is testable
// ---------------------------------------------------------------------------

/// Starting a worker with watching disabled yields nothing at all.
#[test]
fn a_disabled_config_starts_no_worker() {
    let dir = tempfile::tempdir().unwrap();
    let own = OwnDirs::new(dir.path());
    let inbox = InboxStore::open(&dir.path().join("inbox.db")).unwrap();
    let worker =
        tidyr_core::watch_source::Worker::start(WatchConfig::default(), own, inbox, |_| {})
            .unwrap();
    assert!(
        worker.is_none(),
        "a disabled watcher must not spawn a thread"
    );
}

/// Dropping a worker must return promptly. The thread blocks in `recv`, so a
/// shutdown that joins before closing the channel would hang forever; this test
/// fails by timing out rather than by assertion.
#[test]
fn dropping_a_worker_does_not_hang() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    std::fs::create_dir_all(&root).unwrap();
    let app = dir.path().join("app");
    let own = OwnDirs::new(&app);
    let inbox = InboxStore::open(&app.join("inbox.db")).unwrap();
    let config = active_config(&root);

    let started = Instant::now();
    let worker = tidyr_core::watch_source::Worker::start(config, own, inbox, |_| {})
        .unwrap()
        .expect("watching is enabled");
    assert!(worker.is_running());
    // Ensure the thread is parked in its receive before we stop it.
    std::thread::sleep(Duration::from_millis(150));
    drop(worker);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "shutdown took {:?}",
        started.elapsed()
    );

    // And `stop` is idempotent on a live handle.
    let worker = tidyr_core::watch_source::Worker::start(
        active_config(&root),
        OwnDirs::new(&app),
        InboxStore::open(&app.join("inbox.db")).unwrap(),
        |_| {},
    )
    .unwrap()
    .expect("watching is enabled");
    let mut worker = worker;
    worker.stop();
    assert!(!worker.is_running());
    worker.stop();
}

/// End to end: a real OS event produces a real proposal in the inbox.
///
/// The settle window is set to its minimum (1s) and the file is written twice
/// with a pause, so this exercises the full path: kernel event, debounce,
/// tracker, decision, store.
#[test]
fn a_real_event_lands_a_proposal_in_the_inbox() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    std::fs::create_dir_all(&root).unwrap();
    let app = dir.path().join("app");
    let own = OwnDirs::new(&app);
    let inbox = InboxStore::open(&app.join("inbox.db")).unwrap();
    let config = WatchConfig {
        settle_secs: 1,
        ..active_config(&root)
    };

    let worker = tidyr_core::watch_source::Worker::start(config, own, inbox, |_| {})
        .unwrap()
        .expect("watching is enabled");

    // First write: the event arrives, but the file is not yet settled.
    std::fs::write(root.join("arrived.pdf"), b"hello").unwrap();
    std::thread::sleep(Duration::from_millis(1400));
    // Second write: a new event on a now-settled file produces the proposal.
    std::fs::write(root.join("arrived.pdf"), b"hello again").unwrap();
    // Give the debounce (750ms) plus the settle tracking time to complete.
    std::thread::sleep(Duration::from_millis(2200));

    let store = InboxStore::open(&app.join("inbox.db")).unwrap();
    let pending = store.list(10).unwrap();
    drop(worker);
    assert!(
        !pending.is_empty(),
        "a settled change must produce an inbox proposal"
    );
    let plan = &pending[0];
    assert!(plan
        .entries
        .iter()
        .any(|entry| entry.from.ends_with("arrived.pdf")));
    // The proposal did not touch the file.
    assert!(root.join("arrived.pdf").exists());
    // It is a move into a new folder, never a removal.
    let plan = watch::inbox_plan_to_plan(plan);
    assert!(plan
        .actions
        .iter()
        .all(|action| matches!(action.action, Action::Move { .. })));
}

/// A deadline re-check must make progress. Using `observe` again would restart
/// the window on every re-check and the file would never settle; `advance` keeps
/// the original start.
#[test]
fn a_deadline_recheck_keeps_the_settle_window() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    std::fs::create_dir_all(&root).unwrap();
    let own = OwnDirs::new(&dir.path().join("app"));
    let config = active_config(&root);
    let path = root.join("slow.pdf");
    std::fs::write(&path, b"bytes").unwrap();
    let mut tracker = SettleTracker::default();
    let start = Instant::now();

    // First sighting.
    tracker.observe(&path, 5, start);
    // Deadline re-checks inside the 5-second window keep restarting nothing.
    for seconds in [1u64, 2, 4] {
        let observation = tracker.advance(&path, 5, start + Duration::from_secs(seconds));
        assert_eq!(
            watch::classify(&observation, &config, &own),
            Some(IgnoreReason::StillChanging),
            "still inside the {}-second window",
            config.settle_secs
        );
    }
    // Past the window: settled, with the original start preserved. This is the
    // regression: with `observe` instead of `advance` the start would have been
    // the last re-check, and this would still read StillChanging.
    let settled = tracker.advance(&path, 5, start + Duration::from_secs(6));
    assert_eq!(watch::classify(&settled, &config, &own), None);
}

/// Own paths and directories are dropped while the batch is buffered, not after,
/// and the buffer is bounded. A recursive watch emits directory and attribute
/// events too; letting them fill the buffer would starve the real files.
#[test]
fn a_burst_is_filtered_and_bounded_while_buffering() {
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("app");
    let own = OwnDirs::new(&app);
    std::fs::create_dir_all(app.join("quarantine/2024")).unwrap();
    std::fs::write(app.join("inbox.db"), b"x").unwrap();
    std::fs::write(app.join("quarantine/2024/a.pdf"), b"x").unwrap();
    let (sender, receiver) = std::sync::mpsc::channel::<notify::Event>();

    // A burst of directories and own paths first: none may consume the budget.
    let noise = notify::Event {
        paths: vec![
            dir.path().to_path_buf(),
            app.clone(),
            app.join("quarantine"),
            app.join("inbox.db"),
            app.join("quarantine/2024/a.pdf"),
        ],
        ..Default::default()
    };
    sender.send(noise).unwrap();

    // Then real files, more than the limit.
    let mut written = Vec::new();
    for index in 0..150 {
        let path = dir.path().join(format!("f{index}.pdf"));
        std::fs::write(&path, b"x").unwrap();
        written.push(path.clone());
        let event = notify::Event {
            paths: vec![path],
            ..Default::default()
        };
        sender.send(event).unwrap();
    }

    let batch = tidyr_core::watch_source::next_batch_until(
        &receiver,
        Duration::from_millis(60),
        None,
        &own,
        100,
    )
    .unwrap()
    .expect("a batch is produced");
    assert_eq!(batch.paths.len(), 100, "the buffer is bounded");
    assert!(
        batch.paths.iter().all(|path| !own.contains(path)),
        "own paths never enter the buffer"
    );
    assert!(
        batch.paths.iter().all(|path| path.is_file()),
        "only regular files enter the buffer"
    );
    assert!(
        batch.paths.iter().any(|path| written.contains(path)),
        "real files survive the noise"
    );
}
