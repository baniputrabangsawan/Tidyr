//! Opt-in desktop watching and scheduled review (F16/F17).
//!
//! This module is the *decision* half: it turns raw filesystem events into at
//! most one pending plan, and it decides when a schedule is due. It contains no
//! OS watcher and no timer, so every rule below is testable without a GUI, a
//! real inotify stream, or a clock.
//!
//! Invariants that hold here, and are asserted by tests:
//!
//! 1. Watching is off unless the user turned it on.
//! 2. Nothing is applied. The output is a plan in the inbox; the existing
//!    `apply_store` path may only run it after a review.
//! 3. An automatic rule may only *move* a file into a new folder. Quarantine,
//!    duplicates and deletion are never produced by a watch or a schedule.
//! 4. A file that is still being written is never proposed. Size must be stable
//!    for a settle window, and partial-download extensions are refused outright.
//! 5. Beres's own directories are ignored, so a plan can never feed itself.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::rules::{OrganizeMode, RulesConfig};

/// Extensions a download manager uses while the file is still arriving.
/// A plan must never touch these: moving a half-written download corrupts it.
pub const PARTIAL_EXTENSIONS: &[&str] = &["crdownload", "part", "tmp", "download", "partial"];

/// Default settle window: size must not change for this long.
pub const DEFAULT_SETTLE: Duration = Duration::from_secs(10);

/// Default most plans allowed to wait in the inbox.
pub const DEFAULT_MAX_PENDING: usize = 5;

/// Default most files one watch pass may propose.
pub const DEFAULT_MAX_FILES_PER_PASS: usize = 50;

/// One folder the user asked to watch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchRoot {
    pub path: PathBuf,
    /// Move matching files into a type folder without asking, once the plan is
    /// approved. Off by default; a rules-only watch never auto-applies.
    #[serde(default)]
    pub auto_move: bool,
}

/// Everything the decision engine needs. Stored in settings; all of it is off
/// by default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchConfig {
    /// Master switch. Watching does nothing at all while this is false.
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub roots: Vec<WatchRoot>,
    /// Seconds a file's size must stay unchanged before it is proposed.
    #[serde(default = "default_settle_secs")]
    pub settle_secs: u64,
    #[serde(default = "default_max_pending")]
    pub max_pending_plans: usize,
    #[serde(default = "default_max_files")]
    pub max_files_per_pass: usize,
    /// "Jeda semua": true pauses every root without losing the configuration.
    #[serde(default)]
    pub paused: bool,
}

fn default_settle_secs() -> u64 {
    DEFAULT_SETTLE.as_secs()
}

fn default_max_pending() -> usize {
    DEFAULT_MAX_PENDING
}

fn default_max_files() -> usize {
    DEFAULT_MAX_FILES_PER_PASS
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            roots: Vec::new(),
            settle_secs: DEFAULT_SETTLE.as_secs(),
            max_pending_plans: DEFAULT_MAX_PENDING,
            max_files_per_pass: DEFAULT_MAX_FILES_PER_PASS,
            paused: false,
        }
    }
}

impl WatchConfig {
    /// Reject a configuration that would make the guard meaningless.
    pub fn validate(&self) -> Result<()> {
        if !(1..=3600).contains(&self.settle_secs) {
            return Err(Error::ActionFailed(
                "settle-seconds-out-of-range".to_string(),
            ));
        }
        if !(1..=100).contains(&self.max_pending_plans) {
            return Err(Error::ActionFailed(
                "max-pending-plans-out-of-range".to_string(),
            ));
        }
        if !(1..=1000).contains(&self.max_files_per_pass) {
            return Err(Error::ActionFailed(
                "max-files-per-pass-out-of-range".to_string(),
            ));
        }
        let mut seen = BTreeSet::new();
        for root in &self.roots {
            let canonical = crate::safety::canonicalize_best_effort(&root.path);
            if !seen.insert(canonical) {
                return Err(Error::ActionFailed("watch-root-duplicated".to_string()));
            }
        }
        Ok(())
    }

    pub fn settle(&self) -> Duration {
        Duration::from_secs(self.settle_secs)
    }

    /// True when the watcher should currently be doing work.
    pub fn is_active(&self) -> bool {
        self.enabled && !self.paused && !self.roots.is_empty()
    }
}

/// Why a path was refused, so the UI and the tests can name the reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IgnoreReason {
    /// Belongs to Beres itself: quarantine, journal, cache, plan inbox.
    OwnDirectory,
    /// A download manager's temporary file.
    PartialDownload,
    /// The size is still changing, or the file is too new to judge.
    StillChanging,
    /// Outside every configured watch root.
    OutsideRoot,
    /// Not a regular file (directory, symlink, device).
    NotARegularFile,
    /// The planner produced nothing for this file.
    NoAction,
}

impl IgnoreReason {
    pub fn label_id(self) -> &'static str {
        match self {
            IgnoreReason::OwnDirectory => "Folder milik Beres",
            IgnoreReason::PartialDownload => "Unduhan belum selesai",
            IgnoreReason::StillChanging => "Ukuran masih berubah",
            IgnoreReason::OutsideRoot => "Di luar folder pantau",
            IgnoreReason::NotARegularFile => "Bukan berkas biasa",
            IgnoreReason::NoAction => "Tidak ada tindakan",
        }
    }
}

/// Observed state of one candidate file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observed {
    pub path: PathBuf,
    pub size: u64,
    pub is_file: bool,
    /// Seconds since the last change was noticed by the watcher.
    pub stable_for: Duration,
    /// The size this watcher last saw, if it saw the file before.
    pub previous_size: Option<u64>,
}

/// Directories that belong to Beres and must never be watched, scanned or
/// proposed from. Derived from the caller's app-data directory so the list
/// follows wherever that lands, instead of hardcoding a platform path.
pub struct OwnDirs {
    canonical: Vec<PathBuf>,
}

impl OwnDirs {
    /// `app_data` is the shell's `app_data_dir`; the files named here are the
    /// stores `desktop.rs` and `quarantine.rs` actually open.
    pub fn new(app_data: &Path) -> Self {
        let names = [
            "quarantine",
            "journal.db",
            "cache.db",
            "media-catalog.db",
            "settings.json",
            "inbox",
        ];
        let mut canonical = Vec::with_capacity(names.len());
        for name in names {
            canonical.push(crate::safety::canonicalize_best_effort(
                &app_data.join(name),
            ));
        }
        canonical.push(crate::safety::canonicalize_best_effort(app_data));
        Self { canonical }
    }

    /// True when `path` is one of Beres's own stores or lives under one.
    pub fn contains(&self, path: &Path) -> bool {
        let canonical = crate::safety::canonicalize_best_effort(path);
        self.canonical.iter().any(|own| canonical.starts_with(own))
    }
}

/// True when the file name ends in an extension a download manager uses while
/// the content is still incomplete.
pub fn is_partial_download(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            let lower = extension.to_ascii_lowercase();
            PARTIAL_EXTENSIONS.contains(&lower.as_str())
        })
}

/// Decide whether one observed file may be proposed, and why not.
pub fn classify(observed: &Observed, config: &WatchConfig, own: &OwnDirs) -> Option<IgnoreReason> {
    if !observed.is_file {
        return Some(IgnoreReason::NotARegularFile);
    }
    if own.contains(&observed.path) {
        return Some(IgnoreReason::OwnDirectory);
    }
    if is_partial_download(&observed.path) {
        return Some(IgnoreReason::PartialDownload);
    }
    // A size that differs from the previous observation is still moving. A file
    // whose size has not been stable long enough is not ready either: an editor
    // or a browser can hold a handle and write in bursts.
    if observed.previous_size != Some(observed.size) || observed.stable_for < config.settle() {
        return Some(IgnoreReason::StillChanging);
    }
    None
}

/// One file a pass proposes to move into a new folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxEntry {
    pub from: PathBuf,
    pub to: PathBuf,
    pub size: u64,
}

/// A plan produced by watching or by a schedule. It is a *proposal*: the inbox
/// holds it until the user reviews it, exactly like a scanned plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxPlan {
    pub id: String,
    pub kind: InboxKind,
    pub created_at: i64,
    pub root: PathBuf,
    pub entries: Vec<InboxEntry>,
    /// Set only when every entry came from a root with `auto_move`.
    #[serde(default)]
    pub auto_applied: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxKind {
    Watch,
    Schedule,
}

impl InboxPlan {
    pub fn bytes(&self) -> u64 {
        self.entries.iter().map(|entry| entry.size).sum()
    }
}

/// Accumulates observations across passes so "stable for N seconds" is measured
/// from when the watcher first saw this size, not from the file's mtime.
///
/// Event-driven by construction: the caller feeds events, nothing here polls.
#[derive(Default)]
pub struct SettleTracker {
    seen: BTreeMap<PathBuf, (u64, std::time::Instant)>,
}

impl SettleTracker {
    /// Record a sighting. Returns the observation for the decision engine.
    ///
    /// `now` is injected so tests never sleep.
    pub fn observe(&mut self, path: &Path, size: u64, now: std::time::Instant) -> Observed {
        let previous = self.seen.get(path).copied();
        let stable_for = match previous {
            Some((seen_size, first_at)) if seen_size == size => now.duration_since(first_at),
            _ => Duration::ZERO,
        };
        self.seen.insert(
            path.to_path_buf(),
            match previous {
                Some((seen_size, first_at)) if seen_size == size => (size, first_at),
                _ => (size, now),
            },
        );
        Observed {
            path: path.to_path_buf(),
            size,
            is_file: true,
            stable_for,
            previous_size: previous.map(|(size, _)| size),
        }
    }

    /// Re-observe a known path *without* restarting its settle window.
    ///
    /// This is what a deadline re-check must use. Calling `observe` again would
    /// treat the re-check itself as a new sighting, reset the window, and the
    /// file would never settle.
    pub fn advance(&mut self, path: &Path, size: u64, now: std::time::Instant) -> Observed {
        match self.seen.get(path).copied() {
            // Same size: keep the original start, so `stable_for` keeps growing.
            Some((seen_size, first_at)) if seen_size == size => Observed {
                path: path.to_path_buf(),
                size,
                is_file: true,
                stable_for: now.duration_since(first_at),
                previous_size: Some(size),
            },
            // Size changed or unseen: this is a genuine new sighting.
            _ => self.observe(path, size, now),
        }
    }

    /// Forget a path, so a re-created file starts its settle window over.
    pub fn forget(&mut self, path: &Path) {
        self.seen.remove(path);
    }

    /// Every path still being tracked, in stable order.
    pub fn paths(&self) -> Vec<PathBuf> {
        self.seen.keys().cloned().collect()
    }

    /// When the earliest tracked path becomes settled, if any is pending.
    ///
    /// This is what makes the worker wake exactly once per file that needs a
    /// re-check instead of polling: a finished download emits no further event,
    /// so the only way to notice it settled is to look at its deadline.
    pub fn earliest_settle(&self, settle: Duration) -> Option<std::time::Instant> {
        self.seen
            .values()
            .map(|(_, first_at)| *first_at + settle)
            .min()
    }

    pub fn len(&self) -> usize {
        self.seen.len()
    }

    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }
}

/// Build the proposal for one pass.
///
/// Returns `Ok(None)` when there is nothing to propose, or when the inbox is
/// already full: a full inbox is not an error, it is back-pressure.
pub fn build_pass(
    config: &WatchConfig,
    own: &OwnDirs,
    observations: &[Observed],
    pending_plans: usize,
    now_secs: i64,
) -> Result<Option<InboxPlan>> {
    config.validate()?;
    if !config.is_active() {
        return Ok(None);
    }
    if pending_plans >= config.max_pending_plans {
        return Ok(None);
    }
    let mut entries = Vec::new();
    for observed in observations {
        if entries.len() >= config.max_files_per_pass {
            break;
        }
        if classify(observed, config, own).is_some() {
            continue;
        }
        // The file must live under one of the configured roots.
        let Some(root) = config
            .roots
            .iter()
            .find(|root| observed.path.starts_with(&root.path))
        else {
            continue;
        };
        // Where the planner would put it. A file already in its own type
        // folder is not a move, so it is never proposed.
        // A file already inside its own type folder is not a move. Compared by
        // parent, so a rename inside that folder is not proposed either.
        let to = destination_for(&root.path, &observed.path);
        if to == observed.path || to.parent() == observed.path.parent() {
            continue;
        }
        entries.push(InboxEntry {
            from: observed.path.clone(),
            to,
            size: observed.size,
        });
    }
    if entries.is_empty() {
        return Ok(None);
    }
    let root = config
        .roots
        .first()
        .map(|root| root.path.clone())
        .unwrap_or_default();
    Ok(Some(InboxPlan {
        id: format!("watch-{now_secs}"),
        kind: InboxKind::Watch,
        created_at: now_secs,
        root,
        entries,
        auto_applied: false,
    }))
}

/// Full destination path for a watched file, folder and file name.
///
/// Delegates to `rules::destination_for` — the same function the planner uses —
/// so a watched file lands exactly where a scan would have put it. A second
/// destination rule here would drift from the planner.
pub fn destination_for(root: &Path, file: &Path) -> PathBuf {
    let entry = crate::scan::FileEntry {
        path: file.to_path_buf(),
        size: 0,
        mtime: 0,
        is_readonly: false,
        file_id: None,
    };
    let folder = match crate::rules::destination_for(
        &entry,
        OrganizeMode::ByType,
        &RulesConfig::default(),
        0,
    ) {
        Some(folder) => folder,
        // No rule claims this file, so the pass must not invent a destination.
        // Returning the file itself makes every caller skip it.
        None => return file.to_path_buf(),
    };
    let name = match file.file_name() {
        Some(name) => name,
        None => return file.to_path_buf(),
    };
    root.join(folder).join(name)
}

// ---------------------------------------------------------------------------
// F17: schedules
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cadence {
    Weekly,
    Monthly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_cadence")]
    pub cadence: Cadence,
    /// Root the scheduled plan scans. Empty means "use the last folder".
    #[serde(default)]
    pub root: Option<PathBuf>,
    /// Unix seconds of the previous run, so the shell can decide it is due.
    #[serde(default)]
    pub last_run_secs: Option<i64>,
    /// Day of week (0 = Sunday) for weekly, day of month for monthly.
    #[serde(default = "default_day")]
    pub day: u32,
    /// Hour of day, local time, 0-23.
    #[serde(default = "default_hour")]
    pub hour: u32,
}

fn default_cadence() -> Cadence {
    Cadence::Weekly
}
fn default_day() -> u32 {
    0
}
fn default_hour() -> u32 {
    9
}

impl Default for ScheduleConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            cadence: Cadence::Weekly,
            root: None,
            last_run_secs: None,
            day: 0,
            hour: 9,
        }
    }
}

impl ScheduleConfig {
    pub fn validate(&self) -> Result<()> {
        if self.hour > 23 {
            return Err(Error::ActionFailed("schedule-hour-out-of-range".into()));
        }
        let max_day = match self.cadence {
            Cadence::Weekly => 6,
            Cadence::Monthly => 28,
        };
        if self.day > max_day {
            return Err(Error::ActionFailed("schedule-day-out-of-range".into()));
        }
        Ok(())
    }

    /// True when a run is due at `now_secs`.
    ///
    /// Deliberately conservative: it never runs twice in the same window, and a
    /// device that was asleep simply runs late instead of piling up runs.
    pub fn is_due(&self, now_secs: i64) -> bool {
        if !self.enabled {
            return false;
        }
        let Some(last) = self.last_run_secs else {
            // Never run before: due only once the scheduled moment has passed
            // since the app started, which the shell decides by passing a
            // last_run of the install moment. Treat as due.
            return true;
        };
        let elapsed = now_secs.saturating_sub(last);
        let window = match self.cadence {
            Cadence::Weekly => 7 * 86_400,
            Cadence::Monthly => 28 * 86_400,
        };
        elapsed >= window
    }

    /// Seconds until the next run, for the UI.
    pub fn next_run_secs(&self, now_secs: i64) -> Option<i64> {
        if !self.enabled {
            return None;
        }
        let window = match self.cadence {
            Cadence::Weekly => 7 * 86_400,
            Cadence::Monthly => 28 * 86_400,
        };
        Some(self.last_run_secs.map_or(now_secs, |last| last + window))
    }
}

// ---------------------------------------------------------------------------
// Plan inbox
// ---------------------------------------------------------------------------

/// Persistent queue of proposals waiting for review.
///
/// Reuses the same SQLite stack as the catalog and journal. It stores proposals
/// only: nothing here applies anything, and a drained inbox is an empty table.
pub struct InboxStore {
    conn: rusqlite::Connection,
}

impl InboxStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            crate::backend::FsBackend::create_dir_all(parent)?;
        }
        let conn = rusqlite::Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS inbox_plans (
                 id TEXT PRIMARY KEY,
                 kind TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 root TEXT NOT NULL,
                 entry_count INTEGER NOT NULL,
                 bytes INTEGER NOT NULL,
                 payload TEXT NOT NULL,
                 auto_applied INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS inbox_created ON inbox_plans(created_at DESC);",
        )?;
        Ok(Self { conn })
    }

    /// Number of proposals waiting. Drives the `max_pending_plans` limit.
    pub fn pending(&self) -> Result<usize> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM inbox_plans", [], |row| row.get(0))?;
        Ok(count as usize)
    }

    /// Store a proposal. Rejects one that would grow the inbox past the limit,
    /// so a burst of events cannot fill it without bound.
    ///
    /// Replacing an id already present is always allowed: it adds no proposal,
    /// so a cap that is full must not block an update.
    pub fn push(&self, plan: &InboxPlan, max_pending: usize) -> Result<bool> {
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM inbox_plans WHERE id = ?1)",
            [&plan.id],
            |row| row.get(0),
        )?;
        if !exists && self.pending()? >= max_pending {
            return Ok(false);
        }
        self.conn.execute(
            "INSERT OR REPLACE INTO inbox_plans(id,kind,created_at,root,entry_count,bytes,payload,auto_applied)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            rusqlite::params![
                plan.id,
                serde_json::to_string(&plan.kind)?,
                plan.created_at,
                plan.root.to_string_lossy(),
                plan.entries.len() as i64,
                plan.bytes() as i64,
                serde_json::to_string(plan)?,
                plan.auto_applied as i64,
            ],
        )?;
        Ok(true)
    }

    /// Newest first. The UI lists these; approving one turns it into a reviewed
    /// plan, it does not apply it.
    pub fn list(&self, limit: usize) -> Result<Vec<InboxPlan>> {
        let mut statement = self
            .conn
            .prepare_cached("SELECT payload FROM inbox_plans ORDER BY created_at DESC LIMIT ?1")?;
        let rows = statement.query_map([limit as i64], |row| row.get::<_, String>(0))?;
        let mut plans = Vec::new();
        for row in rows {
            plans.push(serde_json::from_str(&row?)?);
        }
        Ok(plans)
    }

    /// Remove a proposal the user dismissed or already turned into a plan.
    pub fn remove(&self, id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM inbox_plans WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Drop everything. Used by "jeda semua" alongside pausing the watcher, so
    /// a pause cannot leave stale proposals looking fresh.
    pub fn clear(&self) -> Result<usize> {
        let removed = self.conn.execute("DELETE FROM inbox_plans", [])?;
        Ok(removed)
    }

    /// A proposal becomes a reviewed plan here, never an applied one.
    pub fn to_plan(&self, id: &str) -> Result<Option<crate::plan::Plan>> {
        let Some(inbox) = self
            .list(usize::MAX)?
            .into_iter()
            .find(|plan| plan.id == id)
        else {
            return Ok(None);
        };
        Ok(Some(inbox_plan_to_plan(&inbox)))
    }
}

/// Convert a proposal into the existing `Plan` shape so it can be reviewed with
/// the same UI, confirmation rules, journal and undo as a scanned plan.
///
/// Every action is a `Move` into a folder. There is deliberately no path from
/// here to `Quarantine`, so a watch can never be the thing that removes a file.
pub fn inbox_plan_to_plan(inbox: &InboxPlan) -> crate::plan::Plan {
    let mut plan = crate::plan::Plan {
        root: inbox.root.clone(),
        roots: vec![inbox.root.clone()],
        ..Default::default()
    };
    for (index, entry) in inbox.entries.iter().enumerate() {
        plan.actions.push(crate::plan::PlanAction {
            id: format!("{}-move-{}", inbox.id, index + 1),
            action: crate::plan::Action::Move {
                from: entry.from.clone(),
                to: entry.to.clone(),
            },
            category: crate::plan::Category::Rapikan,
            reason: "Dipantau".to_string(),
            bytes_affected: entry.size,
            enabled: true,
            group_id: None,
        });
    }
    plan
}
