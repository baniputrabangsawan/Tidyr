//! Event source for F16: the OS watcher, wired to [`crate::watch`]'s decisions.
//!
//! Split from `watch` on purpose. `watch` holds the rules and is tested without
//! a filesystem; this file only forwards events and owns the debounce, so a
//! platform quirk cannot change a safety decision.
//!
//! Event-driven: `notify` registers kernel watches. There is no polling timer,
//! and while nothing changes this holds no CPU and touches no disk.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use notify::{RecursiveMode, Watcher};

use crate::error::{Error, Result};
use crate::watch::{self, InboxPlan, Observed, OwnDirs, SettleTracker, WatchConfig};

/// How long to gather events after the first one, so a burst from one save
/// becomes one pass instead of twenty.
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(750);

/// Live handle to a set of OS watches.
///
/// Dropping it unregisters every watch, which is what "only while the app or
/// tray runs" means mechanically: no process, no watcher.
pub struct WatchHandle {
    inner: notify::RecommendedWatcher,
    roots: Vec<PathBuf>,
}

impl WatchHandle {
    /// Register every configured root. Returns `Ok(None)` when watching is
    /// disabled, which is the default, so a mis-wired caller cannot watch by
    /// accident.
    pub fn start(
        config: &WatchConfig,
        sender: mpsc::Sender<notify::Event>,
    ) -> Result<Option<Self>> {
        if !config.is_active() {
            return Ok(None);
        }
        let mut inner = notify::recommended_watcher(move |event| {
            // A closed receiver means the app is shutting down; ignore instead
            // of panicking on the watcher thread.
            if let Ok(event) = event {
                let _ = sender.send(event);
            }
        })
        .map_err(|error| Error::ActionFailed(format!("watcher-unavailable: {error}")))?;
        let mut roots = Vec::new();
        for root in &config.roots {
            inner
                .watch(&root.path, RecursiveMode::Recursive)
                .map_err(|error| {
                    Error::ActionFailed(format!("watch-failed {}: {error}", root.path.display()))
                })?;
            roots.push(root.path.clone());
        }
        Ok(Some(Self { inner, roots }))
    }

    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        for root in &self.roots {
            let _ = self.inner.unwatch(root);
        }
    }
}

/// One debounced batch of paths that changed.
#[derive(Debug, Default)]
pub struct Batch {
    pub paths: Vec<PathBuf>,
}

/// Collect one debounced batch, but wake at `deadline` even with no event.
///
/// `deadline` exists because a file that *stops* changing emits no further
/// event: a finished download would otherwise never be re-examined. Waking once
/// at its settle deadline is not polling; with nothing pending the caller passes
/// `None` and blocks with no CPU and no disk.
pub fn next_batch_until(
    receiver: &Receiver<notify::Event>,
    debounce: Duration,
    deadline: Option<Instant>,
    own: &OwnDirs,
    limit: usize,
) -> Result<Option<Batch>> {
    let wait = match deadline {
        Some(at) => at.saturating_duration_since(Instant::now()),
        None => Duration::from_secs(86_400 * 365),
    };
    let first = match receiver.recv_timeout(wait) {
        Ok(event) => event,
        Err(RecvTimeoutError::Timeout) => return Ok(None),
        Err(RecvTimeoutError::Disconnected) => return Ok(None),
    };
    let deadline_at = Instant::now() + debounce;
    let mut paths: BTreeMap<PathBuf, ()> = BTreeMap::new();
    // A recursive watch emits directory events, attribute changes and paths
    // under Beres's own stores. Only regular files matter here: keeping a
    // directory would spend the whole per-pass budget on something the decision
    // engine can never propose, and the real file would be dropped from the
    // burst. Bound both the work (paths examined) and the result (paths kept).
    let mut examined = 0usize;
    // A `stat` costs about a microsecond, so this bounds one debounce window at
    // a few milliseconds while leaving room for a real file behind a burst of
    // cache churn. The result cap (`limit`) is what keeps a pass small.
    let examine_budget = 20_000usize;
    let mut push = |path: PathBuf, paths: &mut BTreeMap<PathBuf, ()>| {
        if paths.len() >= limit || examined >= examine_budget {
            return;
        }
        examined += 1;
        if own.contains(&path) {
            return;
        }
        // A directory, a vanished path or a special file is not a candidate.
        if !std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()) {
            return;
        }
        paths.insert(path, ());
    };
    for path in first.paths {
        push(path, &mut paths);
    }
    loop {
        let remaining = deadline_at.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match receiver.recv_timeout(remaining) {
            Ok(event) => {
                for path in event.paths {
                    push(path, &mut paths);
                }
            }
            Err(RecvTimeoutError::Timeout) => break,
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(Some(Batch {
        paths: paths.into_keys().collect(),
    }))
}

/// Collect one debounced batch.
///
/// Blocks up to `debounce` after the first event, absorbing the rest, then
/// returns the unique changed paths. `Ok(None)` means the timeout expired with
/// nothing to do.
pub fn next_batch(receiver: &Receiver<notify::Event>, debounce: Duration) -> Result<Option<Batch>> {
    let first = match receiver.recv() {
        Ok(event) => event,
        Err(_) => return Ok(None),
    };
    let deadline = Instant::now() + debounce;
    let mut paths: BTreeMap<PathBuf, ()> = BTreeMap::new();
    for path in first.paths {
        paths.insert(path, ());
    }
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match receiver.recv_timeout(remaining) {
            Ok(event) => {
                for path in event.paths {
                    paths.insert(path, ());
                }
            }
            Err(RecvTimeoutError::Timeout) => break,
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(Some(Batch {
        paths: paths.into_keys().collect(),
    }))
}

fn now_instant() -> Instant {
    Instant::now()
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// Turn a batch into observations the decision engine can judge.
///
/// Reads metadata only: no file content is opened, so a large download being
/// written is never read into the process.
pub fn observe_batch(batch: &Batch, tracker: &mut SettleTracker, now: Instant) -> Vec<Observed> {
    let mut observed = Vec::with_capacity(batch.paths.len());
    for path in &batch.paths {
        let Ok(metadata) = std::fs::symlink_metadata(path) else {
            // Deleted between the event and the read: forget it so a re-created
            // file starts a fresh settle window.
            tracker.forget(path);
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let mut observation = tracker.observe(path, metadata.len(), now);
        observation.is_file = true;
        observed.push(observation);
    }
    observed
}

/// The whole loop body for one pass, with no I/O of its own beyond metadata.
///
/// Kept separate from the thread so a test can drive it directly.
pub fn run_pass(
    config: &WatchConfig,
    own: &OwnDirs,
    tracker: &mut SettleTracker,
    batch: &Batch,
    pending_plans: usize,
    now: Instant,
) -> Result<Option<InboxPlan>> {
    let observations = observe_batch(batch, tracker, now);
    watch::build_pass(config, own, &observations, pending_plans, now_secs())
}

/// Path helper for the shell: is this event inside one of Beres's own stores?
pub fn is_own_path(path: &Path, own: &OwnDirs) -> bool {
    own.contains(path)
}

// ---------------------------------------------------------------------------
// Worker: the whole thread lifecycle, owned by core so it can be tested
// ---------------------------------------------------------------------------

/// A running watch worker: OS watcher, settle tracker and inbox, on one thread.
///
/// Everything the shell must not get wrong lives here instead of in the shell:
/// the loop, the debounce, the back-pressure, and a shutdown that cannot hang.
/// Dropping the worker stops it.
pub struct Worker {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// `Option` so `Drop` can close the event channel *before* joining. The
    /// thread is blocked in `recv`; only a closed channel wakes it, so joining
    /// first would deadlock.
    handle: Option<WatchHandle>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Worker {
    /// Start watching. Returns `Ok(None)` when watching is disabled, so a shell
    /// that forgets the master switch still watches nothing.
    ///
    /// `on_proposal` is called once per accepted proposal. It must not apply
    /// anything: the proposal is already in the inbox, waiting for review.
    pub fn start<F>(
        config: WatchConfig,
        own: OwnDirs,
        inbox: crate::watch::InboxStore,
        on_proposal: F,
    ) -> Result<Option<Self>>
    where
        F: Fn(&InboxPlan) + Send + 'static,
    {
        if !config.is_active() {
            return Ok(None);
        }
        let (sender, receiver) = mpsc::channel();
        let Some(handle) = WatchHandle::start(&config, sender)? else {
            return Ok(None);
        };
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_for_thread = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut tracker = SettleTracker::default();
            loop {
                if stop_for_thread.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                // Wake on an event, or once at the earliest settle deadline.
                // With nothing pending this blocks indefinitely: no polling.
                let deadline = tracker.earliest_settle(config.settle());
                // Bound the buffer to what one pass may propose, so a burst of
                // thousands of events cannot grow memory or starve the pass.
                let limit = config.max_files_per_pass.saturating_mul(8).max(64);
                let batch =
                    match next_batch_until(&receiver, DEFAULT_DEBOUNCE, deadline, &own, limit) {
                        Ok(Some(batch)) => batch,
                        // No event before the deadline: re-examine what is pending
                        // so a file that stopped changing can finally settle.
                        // `advance` keeps the settle window moving; a plain
                        // `observe` would treat every re-check as a new sighting
                        // and the file would never settle.
                        Ok(None) => {
                            let mut batch_paths = Vec::new();
                            for path in tracker.paths() {
                                let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                                    tracker.forget(&path);
                                    continue;
                                };
                                if !metadata.is_file() {
                                    continue;
                                }
                                tracker.advance(&path, metadata.len(), now_instant());
                                batch_paths.push(path);
                            }
                            Batch { paths: batch_paths }
                        }
                        Err(_) => continue,
                    };
                if batch.paths.is_empty() {
                    continue;
                }
                let pending = inbox.pending().unwrap_or(usize::MAX);
                let Ok(Some(plan)) =
                    run_pass(&config, &own, &mut tracker, &batch, pending, Instant::now())
                else {
                    continue;
                };
                // Back-pressure, not an error: a refused push drops the
                // proposal, which the next event can recreate.
                // A proposed file is done: keeping it would leave a deadline in
                // the past, so the loop would re-examine it immediately and
                // propose it again every wake-up.
                for entry in &plan.entries {
                    tracker.forget(&entry.from);
                }
                let pushed = inbox.push(&plan, config.max_pending_plans);
                if pushed.unwrap_or(false) {
                    on_proposal(&plan);
                }
            }
        });
        Ok(Some(Self {
            stop,
            handle: Some(handle),
            thread: Some(thread),
        }))
    }

    /// Stop and wait for the thread. Idempotent.
    pub fn stop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        drop(self.handle.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    pub fn is_running(&self) -> bool {
        self.thread.is_some()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
    }
}
