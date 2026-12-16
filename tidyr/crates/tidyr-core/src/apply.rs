//! Apply: execute an approved plan safely in a background task.
//!
//! Guarantees:
//! - Exact inverse destinations and content identities are durable before mutation.
//! - Reviewed snapshots and surviving duplicate keepers are rechecked at mutation.
//! - Pending entries are reconciled by identity, never replayed blindly.
//! - Move destinations never overwrite (auto-suffix).
//! - Journal failures propagate and leave the session recoverable.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::backend::FsBackend;
use crate::dedupe::unchanged_since_scan;
use crate::journal;
use crate::plan::{Action, Plan, PlanAction};
use crate::quarantine::{verify_file, Quarantine};
use crate::rules::suffixed_destination;
use crate::safety;
use crate::{Error, Result};

/// Snapshot handed to the progress listener after each action.
#[derive(Debug, Clone, Copy, Default)]
pub struct ApplyTick {
    pub done: u64,
    pub total: u64,
    pub skipped: u64,
}

/// Progress counters for the apply task.
///
/// `on_tick` is optional so the CLI and tests can run with zero overhead; the
/// Tauri shell installs one to stream `tidyr://apply-progress` to the UI.
#[derive(Default)]
pub struct ApplyProgress {
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub skipped: AtomicU64,
    pub on_tick: Option<Box<dyn Fn(ApplyTick) + Send + Sync>>,
}

impl std::fmt::Debug for ApplyProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApplyProgress")
            .field("done", &self.done)
            .field("total", &self.total)
            .field("skipped", &self.skipped)
            .field("has_listener", &self.on_tick.is_some())
            .finish()
    }
}

impl ApplyProgress {
    /// Emit the current counters to the listener, if any.
    fn emit(&self) {
        if let Some(cb) = &self.on_tick {
            cb(ApplyTick {
                done: self.done.load(Ordering::Relaxed),
                total: self.total.load(Ordering::Relaxed),
                skipped: self.skipped.load(Ordering::Relaxed),
            });
        }
    }
}

/// Outcome of applying one action (for the result screen).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionOutcome {
    pub action_id: String,
    /// Path the action targeted, so the UI can name the file instead of an
    /// opaque action id.
    pub path: String,
    pub status: ActionStatus,
    /// Human-readable Indonesian note (e.g. restored-with-suffix report).
    pub note: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionStatus {
    Done,
    Skipped,
    Failed,
}

/// Full result of applying a plan.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ApplyResult {
    pub session_id: String,
    pub outcomes: Vec<ActionOutcome>,
    pub files_moved: usize,
    pub files_quarantined: usize,
    pub cancelled: bool,
    /// Cursor for the persisted result stream; never silently truncate outcomes.
    #[serde(default)]
    pub outcome_next: Option<i64>,
    #[serde(default)]
    pub not_applied_count: usize,
    /// Empty-directory quarantines; never counted as files.
    #[serde(default)]
    pub empty_dirs_quarantined: usize,
}

/// Context needed to execute a plan.
pub struct ApplyContext<'a> {
    pub journal_conn: &'a rusqlite::Connection,
    pub quarantine: &'a Quarantine,
    pub app_data_dir: &'a Path,
    /// Explicit approval from the CLI flag or desktop confirmation dialog.
    pub large_batch_approved: bool,
}

/// Execute enabled actions with durable inverses. Cancellation finishes normal
/// bookkeeping; journal failures and unresolved mutations stay recoverable.
pub fn apply_plan(
    plan: &Plan,
    ctx: &ApplyContext<'_>,
    progress: &ApplyProgress,
    cancel: &crate::scan::CancelFlag,
) -> Result<ApplyResult> {
    if plan
        .enabled_actions()
        .any(|action| matches!(action.action, Action::Archive { .. }))
    {
        crate::archive::codec::require_enabled()?;
    }
    if crate::plan::needs_confirmation(plan) && !ctx.large_batch_approved {
        return Err(Error::ActionFailed(
            "large-batch-requires-explicit-confirmation".to_string(),
        ));
    }
    let mut current_paths = BTreeMap::new();
    let quarantined: BTreeSet<PathBuf> = plan
        .enabled_actions()
        .filter_map(|action| match &action.action {
            Action::Quarantine { path, .. } | Action::Archive { from: path, .. } => {
                Some(safety::canonicalize_best_effort(path))
            }
            _ => None,
        })
        .collect();
    let keepers = keeper_index(plan);
    let enabled: Vec<&PlanAction> = plan.enabled_actions().collect();
    progress
        .total
        .store(enabled.len() as u64, Ordering::Relaxed);
    let label = plan_summary_label(plan);
    let session_id = journal::begin_session(ctx.journal_conn, &label)?;
    let mut result = ApplyResult {
        session_id: session_id.clone(),
        ..Default::default()
    };

    for action in enabled {
        if cancel.is_cancelled() {
            result.cancelled = true;
            break;
        }
        let outcome = execute_one(
            &session_id,
            action,
            plan,
            ctx,
            &mut current_paths,
            &quarantined,
            &keepers,
            directory_dependencies_completed(plan, action, ctx.journal_conn, &session_id)?,
            cancel,
        )?;
        match outcome.status {
            ActionStatus::Done => {
                if matches!(action.action, Action::Move { .. } | Action::Rename { .. }) {
                    result.files_moved += 1;
                }
                // `files_quarantined` counts files only, so duplicate-group
                // arithmetic stays exact; directory quarantines are additive.
                if matches!(
                    action.action,
                    Action::Quarantine { .. } | Action::Archive { .. }
                ) {
                    result.files_quarantined += 1;
                }
                if matches!(action.action, Action::QuarantineEmptyDir { .. }) {
                    result.empty_dirs_quarantined += 1;
                }
                progress.done.fetch_add(1, Ordering::Relaxed);
            }
            ActionStatus::Skipped | ActionStatus::Failed => {
                progress.skipped.fetch_add(1, Ordering::Relaxed);
                result.not_applied_count += 1;
            }
        }
        progress.emit();
        result.outcomes.push(outcome);
        if cancel.is_cancelled() {
            result.cancelled = true;
            break;
        }
    }

    journal::finish_session(
        ctx.journal_conn,
        &session_id,
        result.files_moved,
        result.files_quarantined,
    )?;
    Ok(result)
}

/// Execute a reviewed catalog in bounded pages using the same inverse-first
/// executor as the in-memory policy tests. Survivor lookup and moved paths are
/// persisted, so neither action count nor duplicate bucket size grows memory.
pub fn apply_store(
    store: &crate::catalog::PlanStore,
    ctx: &ApplyContext<'_>,
    progress: &ApplyProgress,
    cancel: &crate::scan::CancelFlag,
) -> Result<ApplyResult> {
    if store.needs_confirmation()? && !ctx.large_batch_approved {
        return Err(Error::ActionFailed(
            "large-batch-requires-explicit-confirmation".into(),
        ));
    }
    if !cfg!(feature = "zip-archive") {
        let mut after = 0;
        loop {
            let page = store.action_rows(after, crate::catalog::PAGE_SIZE, true)?;
            if page.is_empty() {
                break;
            }
            for (seq, action) in page {
                after = seq;
                if matches!(action.action, Action::Archive { .. }) {
                    crate::archive::codec::require_enabled()?;
                }
            }
        }
    }
    let summary = store.summary()?;
    progress
        .total
        .store(summary.enabled_actions as u64, Ordering::Relaxed);
    let session_id = journal::begin_session(
        ctx.journal_conn,
        &format!(
            "{} aksi di {}",
            summary.enabled_actions,
            store.root()?.display()
        ),
    )?;
    let mut result = ApplyResult {
        session_id: session_id.clone(),
        ..Default::default()
    };
    let mut after = 0;
    'actions: loop {
        let page = store.action_rows(after, crate::catalog::PAGE_SIZE, true)?;
        if page.is_empty() {
            break;
        }
        for (seq, action) in page {
            after = seq;
            if cancel.is_cancelled() {
                result.cancelled = true;
                break 'actions;
            }
            let reviewed = store.execution_plan(&action)?;
            let mut moved = BTreeMap::new();
            let outcome = execute_one(
                &session_id,
                &action,
                &reviewed,
                ctx,
                &mut moved,
                &BTreeSet::new(),
                &keeper_index(&reviewed),
                store.directory_dependencies_completed(ctx.journal_conn, &action, &session_id)?,
                cancel,
            )?;
            for (from, to) in moved {
                store.record_current_path(&from, &to)?;
            }
            match outcome.status {
                ActionStatus::Done => {
                    if matches!(action.action, Action::Move { .. } | Action::Rename { .. }) {
                        result.files_moved += 1;
                    }
                    if matches!(
                        action.action,
                        Action::Quarantine { .. } | Action::Archive { .. }
                    ) {
                        result.files_quarantined += 1;
                    }
                    if matches!(action.action, Action::QuarantineEmptyDir { .. }) {
                        result.empty_dirs_quarantined += 1;
                    }
                    progress.done.fetch_add(1, Ordering::Relaxed);
                }
                ActionStatus::Skipped | ActionStatus::Failed => {
                    progress.skipped.fetch_add(1, Ordering::Relaxed);
                    result.not_applied_count += 1;
                }
            }
            store.record_outcome(&session_id, &outcome)?;
            progress.emit();
            if cancel.is_cancelled() {
                result.cancelled = true;
                break 'actions;
            }
        }
    }
    journal::finish_session(
        ctx.journal_conn,
        &session_id,
        result.files_moved,
        result.files_quarantined,
    )?;
    let outcomes = store.outcomes_page(&session_id, 0, crate::catalog::PAGE_SIZE)?;
    result.outcomes = outcomes.items;
    result.outcome_next = outcomes.next;
    Ok(result)
}

fn plan_summary_label(plan: &Plan) -> String {
    format!(
        "{} aksi di {}",
        plan.enabled_actions().count(),
        plan.root.display()
    )
}

/// Allocate and journal the exact inverse before any filesystem mutation.
#[allow(clippy::too_many_arguments)]
fn execute_one(
    session_id: &str,
    plan_action: &PlanAction,
    plan: &Plan,
    ctx: &ApplyContext<'_>,
    current_paths: &mut BTreeMap<PathBuf, PathBuf>,
    quarantined: &BTreeSet<PathBuf>,
    keepers: &KeeperIndex<'_>,
    directory_dependencies_completed: bool,
    cancel: &crate::scan::CancelFlag,
) -> Result<ActionOutcome> {
    let outcome = |status, note: String| ActionOutcome {
        action_id: plan_action.id.clone(),
        path: plan_action.action.display_target(),
        status,
        note,
    };
    let Some(source) = plan_action.action.target_path() else {
        return Ok(outcome(
            ActionStatus::Failed,
            "Aksi media harus dikonfirmasi lewat penyimpanan Android.".to_string(),
        ));
    };
    let prepared = (|| -> Result<(serde_json::Value, Option<crate::quarantine::QuarantineRecord>)> {
        safety::check_action_path(source, ctx.app_data_dir)?;
        match &plan_action.action {
            Action::Move { from, to } | Action::Rename { from, to } => {
                let snapshot = checked_snapshot(plan, from)?;
                safety::check_action_path(to, ctx.app_data_dir)?;
                let dest = available_destination(to);
                safety::check_action_path(&dest, ctx.app_data_dir)?;
                if dest == *from {
                    return Err(Error::ActionFailed("source-equals-destination".to_string()));
                }
                let hash = match snapshot.hash.as_ref() {
                    Some(hash) => hash.clone(),
                    None => crate::quarantine::blake3_file(from)?,
                };
                if !unchanged_since_scan(from, snapshot.size, snapshot.mtime) {
                    return Err(Error::ChangedSinceScan(from.clone()));
                }
                Ok((serde_json::json!({
                    "version": 1, "actual_dest": dest,
                    "hash": hash, "size": snapshot.size,
                    "created_dirs": missing_parent_dirs(&dest)?
                }), None))
            }
            Action::Archive { from, to } => {
                crate::archive::codec::require_enabled()?;
                let snapshot = checked_snapshot(plan, from)?;
                if snapshot.size == 0 || !plan.file_ids.contains_key(from)
                    || !FsBackend::symlink_metadata(from)?.is_file()
                {
                    return Err(Error::ChangedSinceScan(from.clone()));
                }
                safety::check_action_path(to, ctx.app_data_dir)?;
                let dest = available_destination(to);
                safety::check_action_path(&dest, ctx.app_data_dir)?;
                if dest == *from {
                    return Err(Error::ActionFailed("source-equals-destination".into()));
                }
                validate_archive_keeper(keepers, from, snapshot, current_paths, quarantined)?;
                let rec = ctx.quarantine.prepare_file(from, snapshot.size, snapshot.mtime, session_id)?;
                if snapshot.hash.as_deref().is_some_and(|hash| hash != rec.hash) {
                    return Err(Error::ChangedSinceScan(from.clone()));
                }
                Ok((serde_json::json!({
                    "version": 3, "actual_dest": rec.stored_path,
                    "hash": rec.hash, "size": rec.size, "quarantine_id": rec.id,
                    "source_identity": plan.file_ids[from],
                    "output": { "path": dest },
                    "created_dirs": missing_parent_dirs(&dest)?,
                    "created_dir_ids": {}
                }), Some(rec)))
            }
            Action::Quarantine { path, .. } => {
                let snapshot = checked_snapshot(plan, path)?;
                // The keeper invariant protects duplicate groups: a quarantine
                // must never leave a reviewed group with zero copies. It is
                // scoped to actions that carry a duplicate identity, which is
                // exactly the reviewed `group_id`. Junk, suggestions and empty
                // files are planned with their own group id, so they carry the
                // same protection without weakening the duplicate refusal.
                if snapshot.size != 0 {
                    validate_surviving_keeper(
                        keepers,
                        path,
                        plan_action.category,
                        snapshot,
                        current_paths,
                        quarantined,
                    )?;
                }
                let rec = ctx.quarantine.prepare_file(path, snapshot.size, snapshot.mtime, session_id)?;
                // `prepare_file` verified size and mtime and hashed the current
                // bytes itself. A reviewed snapshot without a pre-computed hash
                // (junk, rules, suggested files) adopts that hash; when a hash
                // was recorded it must match exactly.
                if let Some(expected) = snapshot.hash.as_deref() {
                    if rec.hash != expected {
                        return Err(Error::ChangedSinceScan(path.clone()));
                    }
                }
                Ok((serde_json::json!({
                    "version": 1, "actual_dest": rec.stored_path,
                    "hash": rec.hash, "size": rec.size, "quarantine_id": rec.id
                }), Some(rec)))
            }
            Action::QuarantineEmptyDir { path, .. } => {
                if !directory_dependencies_completed {
                    return Err(Error::ChangedSinceScan(path.clone()));
                }
                let snapshot = plan.directory_snapshots.get(path)
                    .ok_or_else(|| Error::ChangedSinceScan(path.clone()))?;
                let rec = ctx.quarantine.prepare_directory(path, &snapshot.identity, session_id)?;
                Ok((serde_json::json!({
                    "version": 2, "actual_dest": rec.stored_path,
                    "identity": rec.identity, "quarantine_id": rec.id
                }), Some(rec)))
            }
            Action::DeleteEmptyDir { .. } => Err(Error::ActionFailed(
                "legacy-directory-delete-requires-rescan".into(),
            )),
            Action::TrashMedia { .. } => unreachable!(),
        }
    })();
    let (mut undo_data, quarantine_record) = match prepared {
        Ok(data) => data,
        // Database errors must never masquerade as per-file failures.
        Err(error @ Error::Journal(_)) => return Err(error),
        Err(error) => return Ok(failure_outcome(outcome, error)),
    };
    let entry_id = journal::record_before(
        ctx.journal_conn,
        session_id,
        &plan_action.action,
        plan_action.category,
        &undo_data,
    )?;
    let mutation = (|| -> Result<()> {
        // Recheck after allocation and the durable journal write.
        safety::check_action_path(source, ctx.app_data_dir)?;
        match &plan_action.action {
            Action::Move { from, .. } | Action::Rename { from, .. } => {
                let dest = recorded_destination(&undo_data)?;
                safety::check_action_path(&dest, ctx.app_data_dir)?;
                let snapshot = checked_snapshot(plan, from)?;
                verify_file(from, snapshot.size, recorded_hash(&undo_data)?)?;
                FsBackend::move_path(from, &dest)?;
                verify_file(
                    &dest,
                    undo_data["size"].as_u64().unwrap_or(0),
                    recorded_hash(&undo_data)?,
                )?;
                current_paths.insert(from.clone(), dest);
                Ok(())
            }
            Action::Quarantine { path, .. } => {
                let snapshot = checked_snapshot(plan, path)?;
                if snapshot.size != 0 {
                    validate_surviving_keeper(
                        keepers,
                        path,
                        plan_action.category,
                        snapshot,
                        current_paths,
                        quarantined,
                    )?;
                }
                let rec = quarantine_record
                    .as_ref()
                    .ok_or_else(|| Error::ActionFailed("quarantine-mapping-missing".to_string()))?;
                ctx.quarantine.execute_prepared(rec)
            }
            Action::Archive { from, .. } => execute_archive(
                ctx,
                entry_id,
                plan,
                from,
                quarantine_record.as_ref(),
                &mut undo_data,
                keepers,
                current_paths,
                quarantined,
                cancel,
            ),
            Action::QuarantineEmptyDir { .. } => {
                let rec = quarantine_record
                    .as_ref()
                    .ok_or_else(|| Error::ActionFailed("quarantine-mapping-missing".into()))?;
                ctx.quarantine.execute_prepared(rec)
            }
            Action::DeleteEmptyDir { .. } => Err(Error::ActionFailed(
                "legacy-directory-delete-requires-rescan".into(),
            )),
            Action::TrashMedia { .. } => unreachable!(),
        }
    })();
    match mutation {
        Ok(()) => {
            journal::mark_done(ctx.journal_conn, entry_id)?;
            Ok(outcome(ActionStatus::Done, String::new()))
        }
        Err(error @ Error::Journal(_)) => Err(error),
        Err(error) => Ok(failure_outcome(outcome, error)),
    }
}

fn validate_archive_keeper(
    keepers: &KeeperIndex<'_>,
    from: &Path,
    snapshot: &crate::plan::FileSnapshot,
    current_paths: &BTreeMap<PathBuf, PathBuf>,
    quarantined: &BTreeSet<PathBuf>,
) -> Result<()> {
    // A unique archived file retains its exact original. Known duplicate
    // buckets still need an independent, non-archived keeper. Catalog plans
    // carry one survivor, or only the source if no safe survivor was found.
    if snapshot.hash.is_some() {
        validate_surviving_keeper(
            keepers,
            from,
            crate::plan::Category::Archive,
            snapshot,
            current_paths,
            quarantined,
        )?;
    }
    Ok(())
}

fn inverse_path(data: &serde_json::Value, key: &str) -> Result<PathBuf> {
    data.get(key)
        .and_then(|value| value.as_str())
        .map(PathBuf::from)
        .ok_or_else(|| Error::ActionFailed(format!("archive-{key}-missing")))
}

fn owned_identity(path: &Path, identity: &str) -> Result<()> {
    if !FsBackend::symlink_metadata(path)?.is_file()
        || FsBackend::stable_identity(path)?.as_deref() != Some(identity)
    {
        return Err(Error::ActionFailed(
            "archive-output-ownership-mismatch".into(),
        ));
    }
    Ok(())
}

#[cfg(not(feature = "zip-archive"))]
#[allow(clippy::too_many_arguments)]
fn execute_archive(
    _ctx: &ApplyContext<'_>,
    _entry_id: i64,
    _plan: &Plan,
    _from: &Path,
    _record: Option<&crate::quarantine::QuarantineRecord>,
    _data: &mut serde_json::Value,
    _keepers: &KeeperIndex<'_>,
    _current_paths: &BTreeMap<PathBuf, PathBuf>,
    _quarantined: &BTreeSet<PathBuf>,
    _cancel: &crate::scan::CancelFlag,
) -> Result<()> {
    crate::archive::codec::require_enabled()
}

#[cfg(feature = "zip-archive")]
#[allow(clippy::too_many_arguments)]
fn execute_archive(
    ctx: &ApplyContext<'_>,
    entry_id: i64,
    plan: &Plan,
    from: &Path,
    record: Option<&crate::quarantine::QuarantineRecord>,
    data: &mut serde_json::Value,
    keepers: &KeeperIndex<'_>,
    current_paths: &BTreeMap<PathBuf, PathBuf>,
    quarantined: &BTreeSet<PathBuf>,
    cancel: &crate::scan::CancelFlag,
) -> Result<()> {
    use crate::backend::{BackendDestination, FileBackend};
    use crate::source::SourceId;
    let check_cancel = || -> Result<()> {
        if cancel.is_cancelled() {
            Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "cancelled",
            )))
        } else {
            Ok(())
        }
    };
    let output = inverse_path(&data["output"], "path")?;
    let name = from
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| Error::ActionFailed("archive-source-name-not-utf8".into()))?;
    let record = record.ok_or_else(|| Error::ActionFailed("quarantine-mapping-missing".into()))?;
    check_cancel()?;
    let dirs: Vec<PathBuf> = serde_json::from_value(data["created_dirs"].clone())?;
    for dir in dirs.iter().rev() {
        check_cancel()?;
        safety::check_action_path(dir, ctx.app_data_dir)?;
        let destination = BackendDestination {
            parent: SourceId::from(
                dir.parent()
                    .ok_or_else(|| Error::ActionFailed("archive-parent-missing".into()))?
                    .to_path_buf(),
            ),
            name: dir
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| Error::ActionFailed("archive-directory-name-not-utf8".into()))?
                .into(),
        };
        // The initial inverse is already durable; create_dir refuses a race.
        FsBackend.create_dir(&destination)?;
        let identity = FsBackend::stable_identity(dir)?
            .ok_or_else(|| Error::ActionFailed("archive-directory-identity-unavailable".into()))?;
        data["created_dir_ids"][dir.to_string_lossy().as_ref()] = serde_json::json!(identity);
        journal::set_undo_data(ctx.journal_conn, entry_id, data)?;
    }
    check_cancel()?;
    safety::check_action_path(&output, ctx.app_data_dir)?;
    checked_snapshot(plan, from)?;
    let destination = BackendDestination {
        parent: SourceId::from(
            output
                .parent()
                .ok_or_else(|| Error::ActionFailed("archive-parent-missing".into()))?
                .to_path_buf(),
        ),
        name: output
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| Error::ActionFailed("archive-output-name-not-utf8".into()))?
            .into(),
    };
    let (mut writer, identity) = FsBackend::create_owned_file(&destination)?;
    data["output"]["identity"] = serde_json::json!(identity);
    // A crash before this stamp leaves an unknown occupant: recovery refuses
    // to touch it, and the source has not moved.
    journal::set_undo_data(ctx.journal_conn, entry_id, data)?;
    owned_identity(&output, &identity)?;
    crate::archive::codec::write_single(from, writer.as_mut(), name, record.size, cancel)?;
    drop(writer);
    owned_identity(&output, &identity)?;
    crate::archive::codec::verify_single(&output, name, record.size, &record.hash, cancel)?;
    let (hash, size) =
        crate::dedupe::hash_stream(&FsBackend, &SourceId::from(output.clone()), cancel)?;
    owned_identity(&output, &identity)?;
    data["output"]["hash"] = serde_json::json!(hash);
    data["output"]["size"] = serde_json::json!(size);
    journal::set_undo_data(ctx.journal_conn, entry_id, data)?;
    check_cancel()?;
    safety::check_action_path(from, ctx.app_data_dir)?;
    safety::check_action_path(&output, ctx.app_data_dir)?;
    let snapshot = checked_snapshot(plan, from)?;
    validate_archive_keeper(keepers, from, snapshot, current_paths, quarantined)?;
    owned_identity(&output, &identity)?;
    verify_file(&output, size, data["output"]["hash"].as_str().unwrap_or(""))?;
    // This is the only source mutation, after full decompressed verification.
    check_cancel()?;
    checked_snapshot(plan, from)?;
    ctx.quarantine.execute_prepared(record)?;
    verify_file(&record.stored_path, record.size, &record.hash)
}

fn failure_outcome(
    outcome: impl FnOnce(ActionStatus, String) -> ActionOutcome,
    error: Error,
) -> ActionOutcome {
    let (status, note) = match error {
        Error::ChangedSinceScan(_) => (
            ActionStatus::Skipped,
            "Dilewati: file berubah atau identitas pindaian tidak tersedia".to_string(),
        ),
        Error::WouldOverwrite(_) => (
            ActionStatus::Skipped,
            "Dilewati: nama tujuan sudah dipakai".to_string(),
        ),
        Error::ProtectedPath(_) => (
            ActionStatus::Skipped,
            "Dilewati: lokasi dilindungi".to_string(),
        ),
        error if is_locked_or_in_use(&error) => (
            ActionStatus::Skipped,
            "dilewati: sedang dipakai".to_string(),
        ),
        error => (
            ActionStatus::Failed,
            format!("Gagal: {}", short_err(&error.to_string())),
        ),
    };
    outcome(status, note)
}

fn is_locked_or_in_use(err: &Error) -> bool {
    match err {
        Error::LockedOrInUse(_) => true,
        Error::Io(e) => {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                return true;
            }
            if let Some(code) = e.raw_os_error() {
                if matches!(code, 5 | 16 | 26 | 32 | 33) {
                    return true;
                }
            }
            false
        }
        Error::ActionFailed(msg) => {
            let lower = msg.to_lowercase();
            lower.contains("sedang dipakai")
                || lower.contains("access is denied")
                || lower.contains("being used by another process")
                || lower.contains("sharing violation")
                || lower.contains("permission denied")
        }
        _ => false,
    }
}

fn directory_dependencies_completed(
    plan: &Plan,
    action: &PlanAction,
    conn: &rusqlite::Connection,
    session: &str,
) -> Result<bool> {
    let Action::QuarantineEmptyDir { path, .. } = &action.action else {
        return Ok(true);
    };
    let Some(snapshot) = plan.directory_snapshots.get(path) else {
        return Ok(false);
    };
    let mut completed = 0;
    for child in plan
        .enabled_actions()
        .filter(|child| child.action.target_path().and_then(Path::parent) == Some(path.as_path()))
    {
        let done: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM entries WHERE session_id=?1 AND action=?2 AND done=1)",
            rusqlite::params![session, serde_json::to_string(&child.action)?],
            |row| row.get(0),
        )?;
        if done {
            completed += 1;
        }
    }
    Ok(completed == snapshot.child_count)
}

fn checked_snapshot<'a>(plan: &'a Plan, path: &Path) -> Result<&'a crate::plan::FileSnapshot> {
    let snapshot = plan
        .fingerprints
        .get(path)
        .ok_or_else(|| Error::ChangedSinceScan(path.to_path_buf()))?;
    if let Some(identity) = plan.file_ids.get(path) {
        if FsBackend::stable_identity(path)?.as_ref() != Some(identity) {
            return Err(Error::ChangedSinceScan(path.to_path_buf()));
        }
    }
    if !unchanged_since_scan(path, snapshot.size, snapshot.mtime) {
        return Err(Error::ChangedSinceScan(path.to_path_buf()));
    }
    if let Some(hash) = snapshot.hash.as_deref() {
        match verify_file(path, snapshot.size, hash) {
            Err(Error::ActionFailed(_)) => return Err(Error::ChangedSinceScan(path.to_path_buf())),
            result => result?,
        }
    }
    Ok(snapshot)
}

/// Index of plan paths by `(size, hash)` so keeper validation does not scan
/// every fingerprint (and canonicalize it) for each quarantine action.
pub(crate) type KeeperIndex<'a> = BTreeMap<(u64, Option<&'a str>), Vec<&'a PathBuf>>;

pub(crate) fn keeper_index(plan: &Plan) -> KeeperIndex<'_> {
    let mut index: KeeperIndex<'_> = BTreeMap::new();
    for (path, snapshot) in &plan.fingerprints {
        index
            .entry((snapshot.size, snapshot.hash.as_deref()))
            .or_default()
            .push(path);
    }
    index
}

fn validate_surviving_keeper(
    index: &KeeperIndex<'_>,
    path: &Path,
    category: crate::plan::Category,
    snapshot: &crate::plan::FileSnapshot,
    current_paths: &BTreeMap<PathBuf, PathBuf>,
    quarantined: &BTreeSet<PathBuf>,
) -> Result<()> {
    let source_identity = safety::canonicalize_best_effort(path);
    // The bucket always contains this file, because a reviewed action only
    // exists for a fingerprinted path. One entry therefore means "unique file",
    // which legitimately has no group to keep alive. Two or more entries mean
    // a same-content set exists, and the executor must prove a survivor.
    let Some(candidates) = index.get(&(snapshot.size, snapshot.hash.as_deref())) else {
        return Ok(());
    };
    // A bucket holding only this path records no other copy of this content.
    // Junk is the one planner-produced quarantine that deliberately targets a
    // file with no group: an aged installer or temp file has nothing to keep
    // alive, and the move is reversible from quarantine. Every group-based
    // category (duplicates, installers, a forged or stale plan) must instead
    // prove a survivor, so it falls through to the companion check.
    let sole_member = candidates.len() == 1 && candidates.iter().all(|c| **c == *path);
    if sole_member
        && matches!(
            category,
            crate::plan::Category::Junk | crate::plan::Category::Archive
        )
    {
        return Ok(());
    }
    // Check every same-content companion, irrespective of category/group
    // metadata supplied by a custom or deserialized plan. A moved keeper is
    // tracked by its exact journaled destination, never guessed by filename.
    // Without a recorded hash, same (size, hash) says nothing about content:
    // two unrelated files can share both. Such a set is not a duplicate group,
    // so there is nothing to keep alive and nothing to prove.
    let Some(hash) = snapshot.hash.as_deref() else {
        return Ok(());
    };
    for original in candidates {
        let identity = safety::canonicalize_best_effort(original);
        if identity == source_identity || quarantined.contains(&identity) {
            continue;
        }
        let current = current_paths.get(*original).unwrap_or(original);
        if verify_file(current, snapshot.size, hash).is_ok() {
            return Ok(());
        }
    }
    Err(Error::EmptyKeeper)
}

fn available_destination(path: &Path) -> PathBuf {
    if FsBackend::exists(path) {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
        suffixed_destination(parent, name)
    } else {
        path.to_path_buf()
    }
}

fn recorded_destination(data: &serde_json::Value) -> Result<PathBuf> {
    data.get("actual_dest")
        .and_then(|value| value.as_str())
        .map(PathBuf::from)
        .ok_or_else(|| {
            Error::ActionFailed("exact-destination-missing; recovery-requires-review".to_string())
        })
}

fn recorded_hash(data: &serde_json::Value) -> Result<&str> {
    data.get("hash")
        .and_then(|value| value.as_str())
        .filter(|hash| hash.len() == 64)
        .ok_or_else(|| {
            Error::ActionFailed("content-identity-missing; recovery-requires-review".to_string())
        })
}

/// Undo a whole session: reverse the journaled entries.
///
/// Each entry is undone independently: one unrecoverable file (deleted by the
/// user, quarantine store wiped) must never abort the restore of the others,
/// which is what used to happen — the first failure returned early, leaving
/// every remaining file still moved, while the UI reported a bare failure.
/// Failures are reported per entry so the user can see exactly what came back.
///
/// The session becomes `Undone` only when every entry was restored. Unresolved
/// entries keep it `InProgress`, including failed identity reconciliation.
pub fn undo_session(
    journal_conn: &rusqlite::Connection,
    quarantine: &Quarantine,
    session_id: &str,
) -> Result<Vec<ActionOutcome>> {
    let mut entries = journal::session_entries(journal_conn, session_id)?;
    entries.reverse();
    let directories = directory_inverses(journal_conn, session_id)?;

    let mut outcomes = Vec::new();
    let mut all_restored = true;
    for entry in entries {
        let (status, note) =
            match undo_one(journal_conn, quarantine, session_id, &directories, &entry) {
                Ok((status, note)) => {
                    if status != ActionStatus::Done {
                        all_restored = false;
                    }
                    (status, note)
                }
                Err(error @ Error::Journal(_)) => return Err(error),
                Err(e) => {
                    all_restored = false;
                    (
                        ActionStatus::Failed,
                        format!("Gagal dikembalikan: {}", short_err(&e.to_string())),
                    )
                }
            };
        outcomes.push(ActionOutcome {
            action_id: format!("entry-{}", entry.id),
            path: entry.action.display_target(),
            status,
            note,
        });
    }

    let final_status = if all_restored {
        journal::SessionStatus::Undone
    } else {
        journal::SessionStatus::InProgress
    };
    journal::set_session_status(journal_conn, session_id, final_status)?;
    Ok(outcomes)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UndoResult {
    pub outcomes: Vec<ActionOutcome>,
    pub failed_count: usize,
    pub next: Option<i64>,
}

/// Recover every journal entry in reverse order, persisting the outcome stream.
/// The existing per-entry identity reconciliation remains the sole undo engine.
pub fn undo_session_store(
    journal_conn: &rusqlite::Connection,
    quarantine: &Quarantine,
    session_id: &str,
    store: &crate::catalog::PlanStore,
) -> Result<UndoResult> {
    let mut after = i64::MAX;
    let mut failed_count = 0;
    let directories = directory_inverses(journal_conn, session_id)?;
    store.clear_undo_outcomes(session_id)?;
    loop {
        let entries = journal::entries_page(
            journal_conn,
            session_id,
            after,
            crate::catalog::PAGE_SIZE,
            true,
        )?;
        if entries.is_empty() {
            break;
        }
        for entry in entries {
            after = entry.id;
            let (status, note) =
                match undo_one(journal_conn, quarantine, session_id, &directories, &entry) {
                    Ok(result) => result,
                    Err(error @ Error::Journal(_)) => return Err(error),
                    Err(error) => (
                        ActionStatus::Failed,
                        format!("Gagal dikembalikan: {}", short_err(&error.to_string())),
                    ),
                };
            if status != ActionStatus::Done {
                failed_count += 1;
            }
            store.record_undo_outcome(
                session_id,
                &ActionOutcome {
                    action_id: format!("entry-{}", entry.id),
                    path: entry.action.display_target(),
                    status,
                    note,
                },
            )?;
        }
    }
    journal::set_session_status(
        journal_conn,
        session_id,
        if failed_count == 0 {
            journal::SessionStatus::Undone
        } else {
            journal::SessionStatus::InProgress
        },
    )?;
    let page = store.undo_outcomes_page(session_id, 0, crate::catalog::PAGE_SIZE)?;
    Ok(UndoResult {
        outcomes: page.items,
        failed_count,
        next: page.next,
    })
}

/// Undo one journaled entry.
///
/// Returns an explicit status instead of encoding failure inside the note
/// string: callers must never have to pattern-match Indonesian prose to learn
/// whether the file actually came back.
fn undo_one(
    conn: &rusqlite::Connection,
    quarantine: &Quarantine,
    session_id: &str,
    directories: &BTreeMap<PathBuf, String>,
    entry: &journal::JournalEntry,
) -> Result<(ActionStatus, String)> {
    let mut data = entry.undo_data.clone();
    if !data.is_object() {
        return Err(Error::ActionFailed("invalid-inverse-record".to_string()));
    }
    let app_data = quarantine.dir().parent().unwrap_or(quarantine.dir());
    if let Some(path) = entry.action.target_path() {
        safety::check_action_path(path, app_data)?;
        verify_restored_ancestors(directories, path)?;
    }
    if let Some(path) = data.get("restore_dest").and_then(|value| value.as_str()) {
        safety::check_action_path(Path::new(path), app_data)?;
    }
    match &entry.action {
        Action::Move { from, .. } | Action::Rename { from, .. } => {
            let current = recorded_destination(&data)?;
            safety::check_action_path(&current, app_data)?;
            let created_dirs: Vec<PathBuf> = match data.get("created_dirs") {
                Some(value) => serde_json::from_value(value.clone())?,
                None => Vec::new(), // Historical entries cannot prove directory ownership.
            };
            for dir in &created_dirs {
                safety::check_action_path(dir, app_data)?;
            }
            restore_exact(conn, entry.id, &mut data, from, &current)?;
            for dir in created_dirs {
                match FsBackend::remove_dir(&dir) {
                    Ok(()) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                        ) => {}
                    Err(error) => return Err(Error::Io(error)),
                }
            }
        }
        Action::Quarantine { path, .. } => {
            // Legacy quarantine records already carry a full content hash.
            // Resolve only a unique mapping in this exact session, never a
            // path-only search or a fallback after an identity failure.
            let rec = if let Some(id) = data.get("quarantine_id").and_then(|v| v.as_i64()) {
                quarantine.get(id)?
            } else {
                let mut matching = quarantine
                    .list()?
                    .into_iter()
                    .filter(|rec| rec.original_path == *path && rec.session_id == session_id);
                let first = matching.next();
                if matching.next().is_some() {
                    return Err(Error::ActionFailed(
                        "ambiguous-quarantine-mapping".to_string(),
                    ));
                }
                first
            };
            if let Some(rec) = rec {
                quarantine.validate_record(&rec)?;
                if rec.original_path != *path || rec.session_id != session_id {
                    return Err(Error::ActionFailed(
                        "quarantine-mapping-mismatch".to_string(),
                    ));
                }
                if data.get("hash").is_none() {
                    data["hash"] = serde_json::json!(rec.hash);
                    data["size"] = serde_json::json!(rec.size);
                    data["actual_dest"] = serde_json::json!(rec.stored_path);
                    journal::set_undo_data(conn, entry.id, &data)?;
                }
                if recorded_destination(&data)? != rec.stored_path
                    || recorded_hash(&data)? != rec.hash
                    || data.get("size").and_then(|v| v.as_u64()) != Some(rec.size)
                {
                    return Err(Error::ActionFailed(
                        "quarantine-identity-mismatch".to_string(),
                    ));
                }
                restore_exact(conn, entry.id, &mut data, path, &rec.stored_path)?;
                quarantine.forget_restored(rec.id)?;
            } else {
                let current = recorded_destination(&data)?;
                restore_exact(conn, entry.id, &mut data, path, &current)?;
            }
        }
        Action::Archive { from, .. } => {
            undo_archive(
                conn, quarantine, session_id, entry.id, from, &mut data, app_data,
            )?;
        }
        Action::QuarantineEmptyDir { path, .. } => {
            let identity = data
                .get("identity")
                .and_then(|value| value.as_str())
                .ok_or_else(|| Error::ActionFailed("directory-identity-missing".into()))?
                .to_string();
            let current = recorded_destination(&data)?;
            let id = data
                .get("quarantine_id")
                .and_then(|value| value.as_i64())
                .ok_or_else(|| Error::ActionFailed("quarantine-mapping-missing".into()))?;
            if let Some(rec) = quarantine.get(id)? {
                if rec.kind != crate::quarantine::QuarantineKind::EmptyDirectory
                    || rec.original_path != *path
                    || rec.stored_path != current
                    || rec.session_id != session_id
                    || rec.identity.as_deref() != Some(identity.as_str())
                {
                    return Err(Error::ActionFailed("quarantine-identity-mismatch".into()));
                }
                quarantine.restore_record(&rec)?;
            } else {
                // A previous inverse may have moved the directory and removed
                // its record before the journal completion was committed.
                crate::quarantine::verify_directory(path, &identity)?;
                if FsBackend::try_exists(&current)? {
                    return Err(Error::WouldOverwrite(current));
                }
            }
            data["restored"] = serde_json::json!(true);
            journal::set_undo_data(conn, entry.id, &data)?;
            quarantine.forget_restored(id)?;
        }
        Action::DeleteEmptyDir { path } => {
            if !entry.done && data.get("directory_existed").and_then(|v| v.as_bool()) != Some(true)
            {
                return Err(Error::ActionFailed(
                    "directory-inverse-missing; recovery-requires-review".to_string(),
                ));
            }
            if FsBackend::try_exists(path)? {
                if !FsBackend::symlink_metadata(path)?.is_dir() {
                    return Err(Error::WouldOverwrite(path.clone()));
                }
            } else {
                FsBackend::create_dir_all(path)?;
            }
            data["restored"] = serde_json::json!(true);
            journal::set_undo_data(conn, entry.id, &data)?;
        }
        Action::TrashMedia { .. } => {
            return Err(Error::ActionFailed(
                "Pemulihan media dilakukan lewat aplikasi Android.".to_string(),
            ))
        }
    }
    let note = data
        .get("restore_dest")
        .and_then(|v| v.as_str())
        .filter(|dest| Some(Path::new(dest)) != entry.action.target_path())
        .map(|dest| format!("Dikembalikan dengan nama baru: {dest}"))
        .unwrap_or_default();
    Ok((ActionStatus::Done, note))
}

/// Archive recovery never needs the optional codec: the exact original is the
/// authority, and partial/complete generated bytes are retired, not extracted.
fn undo_archive(
    conn: &rusqlite::Connection,
    quarantine: &Quarantine,
    session_id: &str,
    entry_id: i64,
    original: &Path,
    data: &mut serde_json::Value,
    app_data: &Path,
) -> Result<()> {
    let stored = recorded_destination(data)?;
    let original_id = data["quarantine_id"]
        .as_i64()
        .ok_or_else(|| Error::ActionFailed("archive-original-mapping-missing".into()))?;
    if let Some(record) = quarantine.get(original_id)? {
        quarantine.validate_record(&record)?;
        if record.original_path != original
            || record.stored_path != stored
            || record.session_id != session_id
            || record.hash != recorded_hash(data)?
            || Some(record.size) != data["size"].as_u64()
            || record.kind != crate::quarantine::QuarantineKind::File
        {
            return Err(Error::ActionFailed(
                "archive-original-mapping-mismatch".into(),
            ));
        }
    }
    // Restore even when the generated output has changed. Such an entry must
    // nevertheless remain unresolved rather than reporting full undo success.
    restore_exact(conn, entry_id, data, original, &stored)?;
    quarantine.forget_restored(original_id)?;

    let output = inverse_path(&data["output"], "path")?;
    safety::check_action_path(&output, app_data)?;
    retire_archive_output(conn, quarantine, session_id, entry_id, data, &output)?;
    let dirs: Vec<PathBuf> = serde_json::from_value(data["created_dirs"].clone())?;
    for dir in dirs {
        safety::check_action_path(&dir, app_data)?;
        let Some(identity) = data["created_dir_ids"]
            .get(dir.to_string_lossy().as_ref())
            .and_then(|value| value.as_str())
        else {
            continue;
        };
        if !FsBackend::try_exists(&dir)? {
            continue;
        }
        if FsBackend::stable_identity(&dir)?.as_deref() != Some(identity)
            || !FsBackend::symlink_metadata(&dir)?.is_dir()
        {
            return Err(Error::ActionFailed(
                "archive-directory-ownership-mismatch".into(),
            ));
        }
        match FsBackend::remove_dir(&dir) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                ) => {}
            Err(error) => return Err(Error::Io(error)),
        }
    }
    data["archive_undone"] = serde_json::json!(true);
    journal::set_undo_data(conn, entry_id, data)
}

fn retire_archive_output(
    conn: &rusqlite::Connection,
    quarantine: &Quarantine,
    session_id: &str,
    entry_id: i64,
    data: &mut serde_json::Value,
    output: &Path,
) -> Result<()> {
    if data["output"]["retired"].as_bool() == Some(true) {
        return Ok(());
    }
    if let Some(id) = data["output"]["quarantine_id"].as_i64() {
        let record = quarantine
            .get(id)?
            .ok_or_else(|| Error::ActionFailed("archive-output-quarantine-missing".into()))?;
        quarantine.validate_record(&record)?;
        if record.original_path != output
            || record.session_id != session_id
            || inverse_path(&data["output"], "stored_path")? != record.stored_path
            || data["output"]["retire_hash"].as_str() != Some(record.hash.as_str())
            || data["output"]["retire_size"].as_u64() != Some(record.size)
        {
            return Err(Error::ActionFailed(
                "archive-output-quarantine-mismatch".into(),
            ));
        }
        if FsBackend::try_exists(&record.stored_path)? {
            verify_file(&record.stored_path, record.size, &record.hash)?;
            // Even identical bytes at the old output name may be a new user
            // file. Never delete that occupant to reconcile an inverse.
            if FsBackend::try_exists(output)? {
                return Err(Error::WouldOverwrite(output.to_path_buf()));
            }
        } else {
            let identity = data["output"]["identity"]
                .as_str()
                .ok_or_else(|| Error::ActionFailed("archive-output-ownership-missing".into()))?;
            owned_identity(output, identity)?;
            quarantine.execute_prepared(&record)?;
        }
        data["output"]["retired"] = serde_json::json!(true);
        return journal::set_undo_data(conn, entry_id, data);
    }
    if !FsBackend::try_exists(output)? {
        if data["output"]["identity"].is_string() {
            return Err(Error::ActionFailed("archive-output-missing".into()));
        }
        // No output was ever stamped or created (e.g. an interrupted mkdir).
        return Ok(());
    }
    let identity = data["output"]["identity"]
        .as_str()
        .ok_or_else(|| {
            Error::ActionFailed("archive-output-ownership-missing; occupant-untouched".into())
        })?
        .to_string();
    owned_identity(output, &identity)?;
    if let (Some(size), Some(hash)) = (
        data["output"]["size"].as_u64(),
        data["output"]["hash"].as_str(),
    ) {
        verify_file(output, size, hash)?;
    }
    let metadata = FsBackend::symlink_metadata(output)?;
    let record = quarantine.prepare_file(output, metadata.len(), 0, session_id)?;
    owned_identity(output, &identity)?;
    if let Some(hash) = data["output"]["hash"].as_str() {
        if hash != record.hash {
            return Err(Error::ActionFailed("archive-output-content-changed".into()));
        }
    }
    data["output"]["quarantine_id"] = serde_json::json!(record.id);
    data["output"]["stored_path"] = serde_json::json!(record.stored_path);
    data["output"]["retire_hash"] = serde_json::json!(record.hash);
    data["output"]["retire_size"] = serde_json::json!(record.size);
    journal::set_undo_data(conn, entry_id, data)?;
    owned_identity(output, &identity)?;
    quarantine.execute_prepared(&record)?;
    data["output"]["retired"] = serde_json::json!(true);
    journal::set_undo_data(conn, entry_id, data)
}

/// Directory quarantines in one session, keyed by original path. Built with a
/// single query so undoing N files does not rescan the journal N times.
fn directory_inverses(
    conn: &rusqlite::Connection,
    session: &str,
) -> Result<BTreeMap<PathBuf, String>> {
    let mut stmt = conn.prepare_cached(
        "SELECT json_extract(action,'$.path'), undo_data FROM entries
         WHERE session_id=?1 AND json_extract(action,'$.kind')='quarantine_empty_dir'",
    )?;
    let rows = stmt.query_map([session], |row| {
        Ok((row.get::<_, Option<String>>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out = BTreeMap::new();
    for row in rows {
        let (path, data) = row?;
        let Some(path) = path else {
            return Err(Error::ActionFailed("directory-inverse-path-missing".into()));
        };
        let value: serde_json::Value = serde_json::from_str(&data)?;
        let identity = value
            .get("identity")
            .and_then(|value| value.as_str())
            .ok_or_else(|| Error::ActionFailed("directory-identity-missing".into()))?;
        out.insert(PathBuf::from(path), identity.to_string());
    }
    Ok(out)
}

fn verify_restored_ancestors(directories: &BTreeMap<PathBuf, String>, path: &Path) -> Result<()> {
    for parent in path.ancestors().skip(1) {
        let Some(identity) = directories.get(parent) else {
            continue;
        };
        if FsBackend::stable_identity(parent)?.as_deref() != Some(identity.as_str()) {
            return Err(Error::ChangedSinceScan(parent.to_path_buf()));
        }
    }
    Ok(())
}

/// Reconcile both sides of a pending forward/inverse move by full content
/// identity. A partial copy or unknown occupant is retained and reported.
fn restore_exact(
    conn: &rusqlite::Connection,
    entry_id: i64,
    data: &mut serde_json::Value,
    original: &Path,
    current: &Path,
) -> Result<()> {
    let size = data
        .get("size")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| Error::ActionFailed("content-size-missing".to_string()))?;
    let hash = recorded_hash(data)?.to_string();
    let already_restored = data.get("restored").and_then(|v| v.as_bool()) == Some(true);
    let dest = if let Some(dest) = data.get("restore_dest").and_then(|v| v.as_str()) {
        PathBuf::from(dest)
    } else if FsBackend::try_exists(original)? && verify_file(original, size, &hash).is_ok() {
        original.to_path_buf()
    } else {
        available_destination(original)
    };
    if already_restored {
        return verify_file(&dest, size, &hash);
    }
    // The restore destination itself is write-ahead, including any suffix.
    data["restore_dest"] = serde_json::json!(dest);
    journal::set_undo_data(conn, entry_id, data)?;
    if FsBackend::try_exists(&dest)? {
        verify_file(&dest, size, &hash)?;
        if FsBackend::try_exists(current)? && current != dest {
            verify_file(current, size, &hash)?;
            FsBackend::remove_verified_file(current)?;
        }
    } else {
        verify_file(current, size, &hash)?;
        FsBackend::move_path(current, &dest)?;
        verify_file(&dest, size, &hash)?;
    }
    data["restored"] = serde_json::json!(true);
    journal::set_undo_data(conn, entry_id, data)?;
    Ok(())
}

/// Record only absent destination ancestors; undo never guesses ownership of
/// existing empty directories.
fn missing_parent_dirs(destination: &Path) -> Result<Vec<PathBuf>> {
    let mut directories = Vec::new();
    let mut parent = destination.parent();
    while let Some(path) = parent {
        if path.as_os_str().is_empty() || FsBackend::try_exists(path)? {
            break;
        }
        directories.push(path.to_path_buf());
        parent = path.parent();
    }
    Ok(directories)
}

fn short_err(msg: &str) -> String {
    msg.chars().take(120).collect()
}

/// Shared cancel flag type re-exported for Tauri glue convenience.
pub type Cancel = Arc<AtomicBool>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keeper::KeeperConfig;
    use crate::rules::{OrganizeMode, RulesConfig};
    use crate::scan::{scan_folder, CancelFlag, ScanProgress};
    use std::fs;

    #[test]
    fn apply_then_undo_restores_tree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("target");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("doc.pdf"), b"document-payload-123").unwrap();
        fs::write(root.join("doc (1).pdf"), b"document-payload-123").unwrap();
        fs::write(root.join("foto.jpg"), b"photo-payload-123456").unwrap();

        let app_data = dir.path().join("appdata");
        let quarantine = Quarantine::open(&app_data).unwrap();
        let journal_conn = journal::open(&app_data.join("journal.db")).unwrap();

        let scanned = scan_folder(&root, &[], &ScanProgress::default(), &CancelFlag::new());
        assert_eq!(scanned.files.len(), 3);
        let groups = crate::dedupe::find_duplicates(&scanned.files, None);
        assert_eq!(groups.len(), 1);
        let plan = crate::plan::build_plan(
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
            quarantine: &quarantine,
            app_data_dir: &app_data,
            large_batch_approved: false,
        };
        let res = apply_plan(&plan, &ctx, &ApplyProgress::default(), &CancelFlag::new()).unwrap();
        assert!(!res.cancelled);
        assert_eq!(res.files_quarantined, 1);

        // One file quarantined, others moved into type folders.
        let remaining: Vec<_> = walk_simple(&root);
        assert!(remaining
            .iter()
            .all(|p| p != &root.join("doc (1).pdf") || !p.exists()));

        // Undo restores everything.
        let outcomes = undo_session(&journal_conn, &quarantine, &res.session_id).unwrap();
        assert!(!outcomes.is_empty());
        assert!(root.join("doc.pdf").exists() || root.join("doc (2).pdf").exists());
        assert!(root.join("foto.jpg").exists());
        // Both duplicate copies exist again (maybe with suffix).
        let pdfs: Vec<_> = walk_simple(&root)
            .into_iter()
            .filter(|p| p.extension().map(|e| e == "pdf").unwrap_or(false))
            .collect();
        assert_eq!(pdfs.len(), 2);
    }

    #[test]
    fn progress_listener_receives_ticks_and_outcomes_carry_paths() {
        // The UI progress bar and the "not applied" list both depend on these;
        // before this, ApplyProgress counters were never read and outcomes had
        // no path, so nothing could be shown.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("target");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a.pdf"), b"same-payload-123").unwrap();
        fs::write(root.join("a (1).pdf"), b"same-payload-123").unwrap();

        let app_data = dir.path().join("appdata");
        let quarantine = Quarantine::open(&app_data).unwrap();
        let journal_conn = journal::open(&app_data.join("journal.db")).unwrap();
        let scanned = scan_folder(&root, &[], &ScanProgress::default(), &CancelFlag::new());
        let groups = crate::dedupe::find_duplicates(&scanned.files, None);
        let plan = crate::plan::build_plan(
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
            quarantine: &quarantine,
            app_data_dir: &app_data,
            large_batch_approved: false,
        };

        let ticks: Arc<std::sync::Mutex<Vec<ApplyTick>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&ticks);
        let progress = ApplyProgress {
            on_tick: Some(Box::new(move |t| sink.lock().unwrap().push(t))),
            ..Default::default()
        };

        let res = apply_plan(&plan, &ctx, &progress, &CancelFlag::new()).unwrap();
        let total = plan.enabled_actions().count() as u64;
        assert!(total > 0);

        let seen = ticks.lock().unwrap();
        assert_eq!(seen.len() as u64, total, "one tick per action");
        assert_eq!(seen.last().unwrap().total, total);
        assert_eq!(
            seen.last().unwrap().done + seen.last().unwrap().skipped,
            total
        );

        // Every outcome names the file it targeted.
        assert!(res.outcomes.iter().all(|o| !o.path.is_empty()));
    }

    #[test]
    fn changed_file_is_skipped_not_moved() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("t");
        fs::create_dir(&root).unwrap();
        let f = root.join("a.txt");
        fs::write(&f, b"hello-world-data").unwrap();
        let app_data = dir.path().join("appdata");
        let quarantine = Quarantine::open(&app_data).unwrap();
        let journal_conn = journal::open(&app_data.join("journal.db")).unwrap();

        let scanned = scan_folder(&root, &[], &ScanProgress::default(), &CancelFlag::new());
        // Tamper after scan.
        fs::write(&f, b"tampered-tampered-tampered").unwrap();

        let plan = crate::plan::build_plan(
            &root,
            &scanned.files,
            &[],
            &scanned.dirs,
            &[],
            OrganizeMode::ByType,
            &RulesConfig::default(),
            &KeeperConfig::default(),
            1_700_000_000,
        )
        .unwrap();
        let ctx = ApplyContext {
            journal_conn: &journal_conn,
            quarantine: &quarantine,
            app_data_dir: &app_data,
            large_batch_approved: false,
        };
        let res = apply_plan(&plan, &ctx, &ApplyProgress::default(), &CancelFlag::new()).unwrap();
        // The tampered file must not have been moved.
        assert!(f.exists());
        assert!(res
            .outcomes
            .iter()
            .all(|o| o.status != ActionStatus::Done || !o.action_id.starts_with("move")));
    }

    #[test]
    fn locked_or_in_use_error_recognition() {
        let p = PathBuf::from("/tmp/test.txt");
        assert!(is_locked_or_in_use(&Error::LockedOrInUse(p.clone())));
        assert!(is_locked_or_in_use(&Error::Io(
            std::io::Error::from_raw_os_error(32)
        ))); // ERROR_SHARING_VIOLATION
        assert!(is_locked_or_in_use(&Error::Io(
            std::io::Error::from_raw_os_error(33)
        ))); // ERROR_LOCK_VIOLATION
        assert!(is_locked_or_in_use(&Error::Io(
            std::io::Error::from_raw_os_error(5)
        ))); // ERROR_ACCESS_DENIED
        assert!(is_locked_or_in_use(&Error::Io(
            std::io::Error::from_raw_os_error(16)
        ))); // EBUSY
        assert!(is_locked_or_in_use(&Error::Io(
            std::io::Error::from_raw_os_error(26)
        ))); // ETXTBSY
        assert!(is_locked_or_in_use(&Error::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "permission denied"
        ))));
        assert!(is_locked_or_in_use(&Error::ActionFailed("move-failed: The process cannot access the file because it is being used by another process.".to_string())));
        assert!(!is_locked_or_in_use(&Error::EmptyKeeper));
    }

    #[cfg(windows)]
    #[test]
    fn windows_sharing_violation_skips_action() {
        use std::fs::OpenOptions;
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("t");
        fs::create_dir(&root).unwrap();
        let f1 = root.join("locked.txt");
        let f2 = root.join("normal.txt");
        fs::write(&f1, b"locked file content").unwrap();
        fs::write(&f2, b"normal file content").unwrap();

        let _lock = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&f1)
            .unwrap();

        let app_data = dir.path().join("appdata");
        let quarantine = Quarantine::open(&app_data).unwrap();
        let journal_conn = journal::open(&app_data.join("journal.db")).unwrap();
        let scanned = scan_folder(&root, &[], &ScanProgress::default(), &CancelFlag::new());
        let plan = crate::plan::build_plan(
            &root,
            &scanned.files,
            &[],
            &scanned.dirs,
            &[],
            OrganizeMode::ByType,
            &RulesConfig::default(),
            &KeeperConfig::default(),
            1_700_000_000,
        )
        .unwrap();

        let ctx = ApplyContext {
            journal_conn: &journal_conn,
            quarantine: &quarantine,
            app_data_dir: &app_data,
            large_batch_approved: false,
        };

        let res = apply_plan(&plan, &ctx, &ApplyProgress::default(), &CancelFlag::new()).unwrap();
        assert!(res
            .outcomes
            .iter()
            .any(|o| o.note.contains("sedang dipakai")));
        let sessions = journal::list_sessions(&journal_conn).unwrap();
        assert_eq!(sessions[0].status, journal::SessionStatus::Done);
    }
    fn walk_simple(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            if let Ok(rd) = fs::read_dir(&d) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        stack.push(p);
                    } else {
                        out.push(p);
                    }
                }
            }
        }
        out
    }
}
