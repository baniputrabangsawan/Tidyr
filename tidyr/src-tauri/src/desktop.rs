//! Tidyr Tauri shell: thin glue over tidyr-core. No business logic here.
//!
//! Long-running work (scan/apply) runs on background threads and reports
//! progress via window events (`tidyr://scan-progress`, `tidyr://apply-progress`).
//! Cancellation is cooperative through shared [`CancelFlag`] handles kept in
//! managed state.

use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;
use tidyr_core::backend::FsBackend;
use tidyr_core::scan::{CancelFlag, ScanProgress};
use tidyr_core::{apply, catalog, detect, journal, keeper, plan, quarantine, rules, safety};

/// Shared handles for cooperative cancellation of background tasks.
#[derive(Default)]
pub struct TaskState {
    pub scan_cancel: Mutex<Option<CancelFlag>>,
    pub apply_cancel: Mutex<Option<CancelFlag>>,
    busy: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

struct TaskLease(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl TaskLease {
    fn acquire(state: &TaskState) -> Result<Self, String> {
        state
            .busy
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .map_err(|_| "task-busy".to_string())?;
        Ok(Self(state.busy.clone()))
    }
}

impl Drop for TaskLease {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// Resolve the app data dir via Tauri's path API (mockable in tests).
fn app_data_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_data_dir()
        .map_err(|e| format!("Tidak bisa membuka folder data aplikasi: {e}"))
}

/// Scan response contains the complete summary and the first bounded action
/// page. Remaining actions and duplicate members are loaded by cursor.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanOutcome {
    pub plan: plan::Plan,
    pub unreadable_count: usize,
    pub symlink_count: usize,
    pub empty_count: usize,
    pub next: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgressPayload {
    pub files: u64,
    pub bytes: u64,
    pub phase: String,
}

/// Payload for `tidyr://apply-progress`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplyProgressPayload {
    pub done: u64,
    pub total: u64,
    pub skipped: u64,
}

/// Error string the UI treats as "user cancelled", not a failure. Keeping it a
/// plain marker avoids widening every command's error type for one case.
pub const SCAN_CANCELLED: &str = "__tidyr_scan_cancelled__";

/// Pick a folder with the native dialog. Returns None when cancelled.
///
/// Desktop-only: the Android shell uses SAF pickers through its Kotlin
/// bridge instead of the desktop dialog plugin, which has no mobile
/// implementation for folder picking.
#[cfg(desktop)]
#[tauri::command]
async fn pick_folder(app: AppHandle) -> Result<Option<String>, String> {
    let picked = app
        .dialog()
        .file()
        .blocking_pick_folder()
        .map(|fp| fp.into_path().map(|p| p.to_string_lossy().to_string()));
    match picked {
        Some(Ok(s)) => Ok(Some(s)),
        Some(Err(_)) => Err("Folder yang dipilih tidak valid".to_string()),
        None => Ok(None),
    }
}

/// Validate a folder dropped onto the window / typed by the user.
///
/// On refusal the error text explains *why* (not found / not a folder /
/// protected) so the UI never fails silently on a system path.
#[tauri::command]
async fn validate_folder(app: AppHandle, path: String) -> Result<String, String> {
    let dir = app_data_dir(&app)?;
    let p = std::path::Path::new(&path);
    match detect::refusal_reason(p, &dir) {
        None => safety::check_scan_root(p, &dir)
            .map(|c| c.to_string_lossy().to_string())
            .map_err(|_| "Folder ini tidak bisa dirapikan.".to_string()),
        Some(reason) => Err(reason),
    }
}

/// Detect the common folders (Unduhan, Desktop, WhatsApp, Gambar) for this OS.
///
/// Runs on a blocking thread because the shallow stat pass touches the disk,
/// but it is hard-bounded by `detect::STAT_BUDGET` so startup never waits on a
/// huge or unresponsive folder.
#[tauri::command]
async fn detect_folders(app: AppHandle) -> Result<Vec<detect::DetectedFolder>, String> {
    let dir = app_data_dir(&app)?;
    let last: Option<PathBuf> = FsBackend::read_to_string(dir.join("settings.json"))
        .ok()
        .and_then(|d| serde_json::from_str::<Settings>(&d).ok())
        .and_then(|s| s.last_folder.map(PathBuf::from));
    tokio::task::spawn_blocking(move || {
        let home = safety::dirs_home().ok_or_else(|| "Folder home tidak ditemukan.".to_string())?;
        Ok(detect::detect_common_folders(&home, &dir, last.as_deref()))
    })
    .await
    .map_err(|e| format!("Deteksi folder gagal: {e}"))?
}

/// Run scan + dedupe + plan in a background thread, emitting progress.
#[tauri::command]
async fn scan_folder_cmd(
    app: AppHandle,
    state: State<'_, TaskState>,
    path: String,
    mode: String,
    paths: Option<Vec<String>>,
) -> Result<ScanOutcome, String> {
    let _lease = TaskLease::acquire(&state)?;
    let dir = app_data_dir(&app)?;
    // F4: an explicit list scans several folders into one catalog. Every folder
    // is validated independently, so one protected path cannot smuggle others.
    let requested: Vec<String> = match paths {
        Some(list) if !list.is_empty() => list,
        _ => vec![path],
    };
    let mut checked = Vec::with_capacity(requested.len());
    for candidate in &requested {
        checked.push(
            safety::check_scan_root(std::path::Path::new(candidate), &dir).map_err(|_| {
                "Folder ini dilindungi sistem dan tidak bisa dirapikan.".to_string()
            })?,
        );
    }
    let roots = checked.clone();
    let root = checked.remove(0);
    let organize_mode = match mode.as_str() {
        "by-date" => rules::OrganizeMode::ByDate,
        _ => rules::OrganizeMode::ByType,
    };

    let cancel = CancelFlag::new();
    *state
        .scan_cancel
        .lock()
        .map_err(|_| "state-race".to_string())? = Some(cancel.clone());
    let app_for_scan = app.clone();
    let progress = ScanProgress {
        on_tick: Some(Box::new(move |files: u64, bytes: u64| {
            let _ = app_for_scan.emit(
                "tidyr://scan-progress",
                ProgressPayload {
                    files,
                    bytes,
                    phase: "memindai".to_string(),
                },
            );
        })),
        ..Default::default()
    };
    let app_for_events = app.clone();
    let settings_path = dir.join("settings.json");
    // One read for both exclusion paths and review thresholds. A missing or
    // corrupt file yields defaults, exactly as before: scanning must still
    // work when settings cannot be loaded.
    let settings = read_settings(&settings_path).unwrap_or_default();
    let review_policy = settings.review;
    let keeper_policy = settings.keeper;
    let rule_set = settings.rules;
    let junk_policy = settings.junk;
    let mut rules: Vec<tidyr_core::rules::ExclusionRule> = settings
        .excluded_folders
        .into_iter()
        .map(|path| tidyr_core::rules::ExclusionRule::Folder {
            path: PathBuf::from(path),
        })
        .chain(
            settings
                .excluded_globs
                .into_iter()
                .map(|pattern| tidyr_core::rules::ExclusionRule::Glob { pattern }),
        )
        .collect();
    // The app's own data directory is never a scan target.
    rules.push(tidyr_core::rules::ExclusionRule::Folder { path: dir.clone() });
    let exclusions = tidyr_core::rules::Exclusions { rules };
    exclusions.validate().map_err(|e| e.to_string())?;
    let handle = tokio::task::spawn_blocking(move || {
        let profile = FsBackend.device_profile();
        let policy = profile.resource_policy();
        policy.ensure_scan_admitted().map_err(|e| e.to_string())?;
        let mut store =
            catalog::PlanStore::open(&dir.join("cache.db")).map_err(|e| e.to_string())?;
        store.set_resource_policy(policy);
        let sources: Vec<tidyr_core::source::SourceId> = roots
            .iter()
            .cloned()
            .map(tidyr_core::source::SourceId::from)
            .collect();
        let counts = store
            .scan_many(&FsBackend, &sources, &exclusions, &progress, &cancel)
            .map_err(|e| {
                if cancel.is_cancelled() {
                    SCAN_CANCELLED.into()
                } else {
                    e.to_string()
                }
            })?;
        let app_for_hash = app_for_events.clone();
        store
            .dedupe(&FsBackend, &cancel, &move |done, total| {
                let _ = app_for_hash.emit(
                    "tidyr://hash-progress",
                    ProgressPayload {
                        files: done,
                        bytes: total,
                        phase: "mencari-duplikat".into(),
                    },
                );
            })
            .map_err(|e| {
                if cancel.is_cancelled() {
                    SCAN_CANCELLED.into()
                } else {
                    e.to_string()
                }
            })?;
        store
            .build_plan_with_junk(
                &root,
                organize_mode,
                &rules::RulesConfig::default(),
                &keeper_policy,
                &review_policy,
                &rule_set,
                &junk_policy,
                quarantine::now_secs(),
                &cancel,
            )
            .map_err(|e| {
                if cancel.is_cancelled() {
                    SCAN_CANCELLED.into()
                } else {
                    e.to_string()
                }
            })?;
        let page = store
            .page(0, catalog::PAGE_SIZE)
            .map_err(|e| e.to_string())?;
        let outcome = ScanOutcome {
            plan: page.plan,
            next: page.next,
            unreadable_count: counts.unreadable,
            symlink_count: counts.symlinks,
            empty_count: counts.empty,
        };
        FsBackend::write(
            dir.join("last-plan.json"),
            serde_json::to_string(
                &store
                    .manifest(&dir.join("cache.db"))
                    .map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        Ok::<_, String>(outcome)
    });
    let outcome = handle.await.map_err(|e| format!("Pemindaian gagal: {e}"));
    // Clear the cancel handle on every exit, including failures: a stale flag
    // would make the next scan see a cancel that belongs to a dead run.
    *state
        .scan_cancel
        .lock()
        .map_err(|_| "state-race".to_string())? = None;
    Ok(outcome??)
}

/// Cancel a running scan.
#[tauri::command]
async fn cancel_scan(state: State<'_, TaskState>) -> Result<(), String> {
    if let Some(flag) = state.scan_cancel.lock().map_err(|e| e.to_string())?.take() {
        flag.cancel();
    }
    Ok(())
}

/// Cancel a running apply.
#[tauri::command]
async fn cancel_apply(state: State<'_, TaskState>) -> Result<(), String> {
    if let Some(flag) = state.apply_cancel.lock().map_err(|e| e.to_string())?.take() {
        flag.cancel();
    }
    Ok(())
}

/// Toggle one action in the persisted plan.
#[tauri::command]
async fn set_action_enabled(
    app: AppHandle,
    state: State<'_, TaskState>,
    id: String,
    enabled: bool,
) -> Result<plan::PlanSummary, String> {
    let _lease = TaskLease::acquire(&state)?;
    read_store(&app_data_dir(&app)?)?
        .set_enabled(&id, enabled)
        .map_err(|e| e.to_string())
}

/// Toggle all actions of a category (None = all categories).
#[tauri::command]
async fn set_all_enabled(
    app: AppHandle,
    state: State<'_, TaskState>,
    category: Option<plan::Category>,
    enabled: bool,
) -> Result<plan::PlanSummary, String> {
    let _lease = TaskLease::acquire(&state)?;
    read_store(&app_data_dir(&app)?)?
        .set_all_enabled(category, enabled)
        .map_err(|e| e.to_string())
}

/// Change the keeper of a duplicate group.
#[tauri::command]
async fn set_keeper(
    app: AppHandle,
    state: State<'_, TaskState>,
    group_id: String,
    keeper: i64,
) -> Result<plan::PlanSummary, String> {
    let _lease = TaskLease::acquire(&state)?;
    read_store(&app_data_dir(&app)?)?
        .set_keeper(&group_id, keeper)
        .map_err(|e| e.to_string())
}

/// Read one page of large/old review suggestions. Sorting and keyset paging
/// are executed by SQLite in the catalog; this command only forwards them.
/// Per-category storage totals derived from the scan rows (F6).
/// Every selectable preset: shipped built-ins first, then the user's copies.
#[tauri::command]
async fn list_presets(app: AppHandle) -> Result<Vec<rules::RulePreset>, String> {
    let settings = read_settings(&app_data_dir(&app)?.join("settings.json")).unwrap_or_default();
    settings.presets.validate().map_err(|e| e.to_string())?;
    Ok(settings.presets.all())
}

/// Save one user preset (built-in ids and flags are refused in core).
#[tauri::command]
async fn save_preset(
    app: AppHandle,
    preset: rules::RulePreset,
) -> Result<Vec<rules::RulePreset>, String> {
    let path = app_data_dir(&app)?.join("settings.json");
    let mut settings = read_settings(&path)?;
    settings.presets.save(preset).map_err(|e| e.to_string())?;
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    Ok(settings.presets.all())
}

/// Activate a preset: its rules become the active rule set, so a preset is
/// simply a named bundle the existing engine already understands.
#[tauri::command]
async fn activate_preset(app: AppHandle, preset_id: String) -> Result<rules::RuleSet, String> {
    let path = app_data_dir(&app)?.join("settings.json");
    let mut settings = read_settings(&path)?;
    let preset = settings
        .presets
        .all()
        .into_iter()
        .find(|p| p.id == preset_id)
        .ok_or_else(|| "preset-not-found".to_string())?;
    settings.rules = preset.rule_set();
    settings.active_preset = Some(preset.id);
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    Ok(settings.rules)
}

/// Dry-run bulk rename over the reviewed scan (F10). Touches nothing.
#[tauri::command]
async fn preview_bulk_rename_cmd(
    app: AppHandle,
    template: String,
) -> Result<rules::RenamePreview, String> {
    rules::validate_rename_template(&template).map_err(|e| e.to_string())?;
    let store = read_store(&app_data_dir(&app)?)?;
    // Only files the plan does not already remove are rename candidates.
    let mut entries = Vec::new();
    let mut after = 0;
    loop {
        let page = store
            .entries_page(after, catalog::PAGE_SIZE)
            .map_err(|e| e.to_string())?;
        if page.items.is_empty() {
            break;
        }
        for member in page.items {
            after = member.id;
            if member.file.size == 0 {
                continue;
            }
            entries.push(member.file);
        }
    }
    rules::preview_bulk_rename(&entries, &template, &CancelFlag::new()).map_err(|e| e.to_string())
}

/// Turn an accepted preview into planned rename actions in the reviewed catalog.
#[tauri::command]
async fn apply_bulk_rename(
    app: AppHandle,
    state: State<'_, TaskState>,
    template: String,
) -> Result<usize, String> {
    let _lease = TaskLease::acquire(&state)?;
    let store = read_store(&app_data_dir(&app)?)?;
    // Recompute from the same candidates the preview showed, so the applied set
    // cannot drift from what the user reviewed.
    let entries = rename_candidates(&store)?;
    let preview = rules::preview_bulk_rename(&entries, &template, &CancelFlag::new())
        .map_err(|e| e.to_string())?;
    let actions = rules::rename_actions(&preview);
    for action in &actions {
        store
            .insert_action_public(action)
            .map_err(|e| e.to_string())?;
    }
    Ok(actions.len())
}

/// Render the reviewed plan as JSON or CSV text (F12). The caller writes the
/// file the user chose; this command never logs and never touches a path.
#[tauri::command]
async fn export_plan_report(app: AppHandle, format: String) -> Result<String, String> {
    let format = match format.as_str() {
        "csv" => catalog::ExportFormat::Csv,
        _ => catalog::ExportFormat::Json,
    };
    let store = read_store(&app_data_dir(&app)?)?;
    let rows = store
        .export_plan_rows(&CancelFlag::new())
        .map_err(|e| e.to_string())?;
    catalog::PlanStore::render_plan_report(&rows, format).map_err(|e| e.to_string())
}

/// Render the operation history as JSON or CSV text (F12).
#[tauri::command]
async fn export_history_report(app: AppHandle, format: String) -> Result<String, String> {
    let format = match format.as_str() {
        "csv" => catalog::ExportFormat::Csv,
        _ => catalog::ExportFormat::Json,
    };
    let dir = app_data_dir(&app)?;
    let store = read_store(&dir)?;
    let journal_conn = journal::open(&dir.join("journal.db")).map_err(|e| e.to_string())?;
    let rows = catalog::export_session_rows(&journal_conn, &store).map_err(|e| e.to_string())?;
    catalog::PlanStore::render_session_report(&rows, format).map_err(|e| e.to_string())
}

#[tauri::command]
async fn category_usage(app: AppHandle) -> Result<Vec<catalog::CategoryUsage>, String> {
    read_store(&app_data_dir(&app)?)?
        .category_usage()
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn review_suggestions_page(
    app: AppHandle,
    sort: Option<String>,
    after: Option<catalog::SuggestionCursor>,
    limit: Option<usize>,
) -> Result<catalog::SuggestionPage, String> {
    let sort = match sort.as_deref() {
        Some("mtime_asc") => catalog::SuggestionSort::MtimeAsc,
        Some("name_asc") => catalog::SuggestionSort::NameAsc,
        _ => catalog::SuggestionSort::SizeDesc,
    };
    read_store(&app_data_dir(&app)?)?
        .suggestions_page(sort, after.as_ref(), limit.unwrap_or(catalog::PAGE_SIZE))
        .map_err(|e| e.to_string())
}

/// Read the saved review thresholds. Old settings files load the off default.
#[tauri::command]
async fn get_review_settings(app: AppHandle) -> Result<rules::LargeOldReviewConfig, String> {
    let dir = app_data_dir(&app)?;
    let path = dir.join("settings.json");
    Ok(read_settings(&path)?.review)
}

/// Validate and persist new review thresholds without disturbing other
/// settings. Re-analysis is required because suggestions are scan-derived.
#[tauri::command]
async fn save_review_settings(
    app: AppHandle,
    review: rules::LargeOldReviewConfig,
) -> Result<rules::LargeOldReviewConfig, String> {
    review.validate().map_err(|e| e.to_string())?;
    let dir = app_data_dir(&app)?;
    let path = dir.join("settings.json");
    let mut settings = read_settings(&path)?;
    settings.review = review;
    FsBackend::create_dir_all(&dir).map_err(|e| e.to_string())?;
    FsBackend::write(
        path,
        serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    Ok(settings.review)
}

/// Load settings, falling back to defaults when the file is absent. A corrupt
/// file is refused so a partial save never silently resets safety settings.
fn read_settings(path: &std::path::Path) -> Result<Settings, String> {
    match FsBackend::read_to_string(path) {
        Ok(data) => {
            let settings: Settings =
                serde_json::from_str(&data).map_err(|_| "Pengaturan rusak.".to_string())?;
            quarantine::validate_retention_days(settings.retention_days)
                .map_err(|e| e.to_string())?;
            settings.review.validate().map_err(|e| e.to_string())?;
            Ok(settings)
        }
        Err(_) => Ok(Settings::default()),
    }
}

#[tauri::command]
async fn plan_needs_confirmation(app: AppHandle) -> Result<bool, String> {
    read_store(&app_data_dir(&app)?)?
        .needs_confirmation()
        .map_err(|e| e.to_string())
}

/// Before/after preview for the current plan, recomputed from the last scan.
///
/// Reads the persisted plan (so per-action toggles and keeper changes are
/// reflected) and the fingerprint map from the scan, which is all
/// `preview_tree` needs: it counts files per directory and simulates actions.
#[tauri::command]
async fn preview_tree_cmd(
    app: AppHandle,
    after: Option<i64>,
    limit: Option<usize>,
) -> Result<catalog::PreviewPage, String> {
    read_store(&app_data_dir(&app)?)?
        .preview_page(after.unwrap_or(0), limit.unwrap_or(catalog::PAGE_SIZE))
        .map_err(|e| e.to_string())
}

/// Apply the persisted plan in a background task with progress events.
#[tauri::command]
async fn apply_plan_cmd(
    app: AppHandle,
    state: State<'_, TaskState>,
    confirmed_large_batch: bool,
) -> Result<apply::ApplyResult, String> {
    let _lease = TaskLease::acquire(&state)?;
    let dir = app_data_dir(&app)?;
    let stored = read_store(&dir)?;
    let cancel = CancelFlag::new();
    *state
        .apply_cancel
        .lock()
        .map_err(|_| "state-race".to_string())? = Some(cancel.clone());

    let emit_app = app.clone();
    let handle = tokio::task::spawn_blocking(move || {
        let journal_conn = journal::open(&dir.join("journal.db")).map_err(|e| e.to_string())?;
        let q = quarantine::Quarantine::open(&dir).map_err(|e| e.to_string())?;
        let ctx = apply::ApplyContext {
            journal_conn: &journal_conn,
            quarantine: &q,
            app_data_dir: &dir,
            large_batch_approved: confirmed_large_batch,
        };
        let progress = apply::ApplyProgress {
            on_tick: Some(Box::new(move |tick: apply::ApplyTick| {
                let _ = emit_app.emit(
                    "tidyr://apply-progress",
                    ApplyProgressPayload {
                        done: tick.done,
                        total: tick.total,
                        skipped: tick.skipped,
                    },
                );
            })),
            ..Default::default()
        };
        let res =
            apply::apply_store(&stored, &ctx, &progress, &cancel).map_err(|e| e.to_string())?;
        Ok::<_, String>(res)
    });
    let res = handle.await.map_err(|e| format!("Penerapan gagal: {e}"));
    *state
        .apply_cancel
        .lock()
        .map_err(|_| "state-race".to_string())? = None;
    let res = res??;
    let _ = app.emit("tidyr://apply-done", &res.session_id);
    Ok(res)
}

/// List past sessions for the Riwayat screen.
#[tauri::command]
async fn list_sessions(app: AppHandle) -> Result<Vec<journal::SessionInfo>, String> {
    let dir = app_data_dir(&app)?;
    let conn = journal::open(&dir.join("journal.db")).map_err(|e| e.to_string())?;
    journal::list_sessions(&conn).map_err(|e| e.to_string())
}

/// Undo one session.
#[tauri::command]
async fn undo_session_cmd(
    app: AppHandle,
    state: State<'_, TaskState>,
    session_id: String,
) -> Result<apply::UndoResult, String> {
    let _lease = TaskLease::acquire(&state)?;
    let dir = app_data_dir(&app)?;
    let conn = journal::open(&dir.join("journal.db")).map_err(|e| e.to_string())?;
    let q = quarantine::Quarantine::open(&dir).map_err(|e| e.to_string())?;
    let store = read_store(&dir)?;
    apply::undo_session_store(&conn, &q, &session_id, &store).map_err(|e| e.to_string())
}

/// Sessions interrupted by a crash/kill (offer rollback-or-finish on startup).
#[tauri::command]
async fn interrupted_sessions(app: AppHandle) -> Result<Vec<journal::SessionInfo>, String> {
    let dir = app_data_dir(&app)?;
    let conn = journal::open(&dir.join("journal.db")).map_err(|e| e.to_string())?;
    journal::interrupted_sessions(&conn).map_err(|e| e.to_string())
}

/// Restore one quarantined file by record id.
#[tauri::command]
async fn restore_quarantined(app: AppHandle, id: i64) -> Result<String, String> {
    let dir = app_data_dir(&app)?;
    let q = quarantine::Quarantine::open(&dir).map_err(|e| e.to_string())?;
    q.restore(id)
        .map(|o| o.path().to_string_lossy().to_string())
        .map_err(|_| "File karantina tidak bisa dipulihkan.".to_string())
}

/// List quarantined files.
#[tauri::command]
async fn list_quarantined(app: AppHandle) -> Result<Vec<quarantine::QuarantineRecord>, String> {
    let dir = app_data_dir(&app)?;
    let q = quarantine::Quarantine::open(&dir).map_err(|e| e.to_string())?;
    q.list().map_err(|e| e.to_string())
}

/// Purge expired quarantine entries; returns purged original paths.
#[tauri::command]
async fn purge_quarantine(
    app: AppHandle,
    retention_days: i64,
) -> Result<quarantine::PurgeReport, String> {
    quarantine::validate_retention_days(retention_days).map_err(|e| e.to_string())?;
    let dir = app_data_dir(&app)?;
    let q = quarantine::Quarantine::open(&dir).map_err(|e| e.to_string())?;
    q.purge_expired(retention_days, quarantine::now_secs())
        .map_err(|e| e.to_string())
}

fn read_store(dir: &std::path::Path) -> Result<catalog::PlanStore, String> {
    catalog::PlanStore::open(&dir.join("cache.db")).map_err(|e| e.to_string())
}

#[tauri::command]
async fn plan_page(
    app: AppHandle,
    after: Option<i64>,
    limit: Option<usize>,
    category: Option<plan::Category>,
) -> Result<catalog::PlanPage, String> {
    read_store(&app_data_dir(&app)?)?
        .page_filtered(
            after.unwrap_or(0),
            limit.unwrap_or(catalog::PAGE_SIZE),
            category,
        )
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn duplicate_groups_page(
    app: AppHandle,
    after: Option<i64>,
    limit: Option<usize>,
) -> Result<catalog::Page<catalog::GroupHeader>, String> {
    read_store(&app_data_dir(&app)?)?
        .groups_page(after.unwrap_or(0), limit.unwrap_or(catalog::PAGE_SIZE))
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn duplicate_members_page(
    app: AppHandle,
    group_id: String,
    after: Option<i64>,
    limit: Option<usize>,
) -> Result<catalog::Page<catalog::CatalogMember>, String> {
    read_store(&app_data_dir(&app)?)?
        .members_page(
            &group_id,
            after.unwrap_or(0),
            limit.unwrap_or(catalog::PAGE_SIZE),
        )
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn set_group_enabled(
    app: AppHandle,
    state: State<'_, TaskState>,
    group_id: String,
    enabled: bool,
) -> Result<plan::PlanSummary, String> {
    let _lease = TaskLease::acquire(&state)?;
    read_store(&app_data_dir(&app)?)?
        .set_group_enabled(&group_id, enabled)
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn apply_outcomes_page(
    app: AppHandle,
    session_id: String,
    after: Option<i64>,
    limit: Option<usize>,
) -> Result<catalog::Page<apply::ActionOutcome>, String> {
    read_store(&app_data_dir(&app)?)?
        .outcomes_page(
            &session_id,
            after.unwrap_or(0),
            limit.unwrap_or(catalog::PAGE_SIZE),
        )
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn undo_outcomes_page(
    app: AppHandle,
    session_id: String,
    after: Option<i64>,
    limit: Option<usize>,
) -> Result<catalog::Page<apply::ActionOutcome>, String> {
    read_store(&app_data_dir(&app)?)?
        .undo_outcomes_page(
            &session_id,
            after.unwrap_or(0),
            limit.unwrap_or(catalog::PAGE_SIZE),
        )
        .map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuarantineInfo {
    pub path: String,
    pub total_bytes: u64,
    pub count: usize,
}

#[tauri::command]
async fn get_quarantine_info(app: AppHandle) -> Result<QuarantineInfo, String> {
    let dir = app_data_dir(&app)?;
    let q = quarantine::Quarantine::open(&dir).map_err(|e| e.to_string())?;
    let records = q.list().map_err(|e| e.to_string())?;
    let total_bytes = records.iter().map(|r| r.size).sum();
    let q_path = dir.join("quarantine").to_string_lossy().to_string();
    Ok(QuarantineInfo {
        path: q_path,
        total_bytes,
        count: records.len(),
    })
}

#[tauri::command]
async fn open_quarantine_folder(app: AppHandle) -> Result<(), String> {
    let dir = app_data_dir(&app)?;
    let q_dir = dir.join("quarantine");
    let _ = FsBackend::create_dir_all(&q_dir);

    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer").arg(&q_dir).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(&q_dir).spawn();
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(&q_dir).spawn();
    }
    Ok(())
}

/// App settings persisted as JSON in the app data dir.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    // quarantine_dir: omitted by design — quarantine is app-managed in app_data_dir/quarantine
    pub retention_days: i64,
    pub excluded_folders: Vec<String>,
    /// Glob patterns relative to the scan root, e.g. `*.tmp` or `Photos/**`.
    #[serde(default)]
    pub excluded_globs: Vec<String>,
    /// Explicit keeper strategy (F5). Defaults to the historical weighting.
    #[serde(default)]
    pub keeper: tidyr_core::keeper::KeeperConfig,
    pub auto_update_check: bool,
    pub language: String,
    pub theme: String,
    pub last_update_check_secs: i64,
    pub skipped_version: Option<String>,
    /// Folder used in the previous session, so the app can preselect it and
    /// offer "Analisis ulang". `serde(default)` keeps old settings files valid.
    #[serde(default)]
    pub last_folder: Option<String>,
    /// Large/old review thresholds (F2). Both rules default to off.
    #[serde(default)]
    pub review: tidyr_core::rules::LargeOldReviewConfig,
    /// Declarative user rules (F8), evaluated first-match-wins.
    #[serde(default)]
    pub rules: tidyr_core::rules::RuleSet,
    /// Editable preset library (F9). Built-ins are never stored here.
    #[serde(default)]
    pub presets: tidyr_core::rules::PresetLibrary,
    /// Preset currently active; its rules are what `rules` was derived from.
    #[serde(default)]
    pub active_preset: Option<String>,
    /// Allowlisted junk policy (F11). Off by default.
    #[serde(default)]
    pub junk: tidyr_core::rules::JunkPolicy,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            retention_days: 30,
            excluded_folders: Vec::new(),
            excluded_globs: Vec::new(),
            keeper: tidyr_core::keeper::KeeperConfig::default(),
            auto_update_check: true,
            language: "id".to_string(),
            theme: "system".to_string(),
            last_update_check_secs: 0,
            skipped_version: None,
            last_folder: None,
            review: tidyr_core::rules::LargeOldReviewConfig::default(),
            rules: tidyr_core::rules::RuleSet::default(),
            presets: tidyr_core::rules::PresetLibrary::default(),
            active_preset: None,
            junk: tidyr_core::rules::JunkPolicy::default(),
        }
    }
}

#[tauri::command]
async fn get_settings(app: AppHandle) -> Result<Settings, String> {
    let dir = app_data_dir(&app)?;
    read_settings(&dir.join("settings.json"))
}

#[tauri::command]
async fn save_settings(app: AppHandle, settings: Settings) -> Result<(), String> {
    quarantine::validate_retention_days(settings.retention_days).map_err(|e| e.to_string())?;
    settings.review.validate().map_err(|e| e.to_string())?;
    let dir = app_data_dir(&app)?;
    FsBackend::create_dir_all(&dir).map_err(|e| e.to_string())?;
    FsBackend::write(
        dir.join("settings.json"),
        serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(TaskState::default())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .invoke_handler(tauri::generate_handler![
            pick_folder,
            validate_folder,
            detect_folders,
            scan_folder_cmd,
            cancel_scan,
            cancel_apply,
            set_action_enabled,
            set_all_enabled,
            set_keeper,
            plan_page,
            duplicate_groups_page,
            duplicate_members_page,
            set_group_enabled,
            apply_outcomes_page,
            undo_outcomes_page,
            export_plan_report,
            export_history_report,
            preview_bulk_rename_cmd,
            apply_bulk_rename,
            list_presets,
            save_preset,
            activate_preset,
            category_usage,
            review_suggestions_page,
            plan_needs_confirmation,
            preview_tree_cmd,
            apply_plan_cmd,
            list_sessions,
            undo_session_cmd,
            interrupted_sessions,
            restore_quarantined,
            list_quarantined,
            purge_quarantine,
            get_quarantine_info,
            open_quarantine_folder,
            get_settings,
            save_settings,
            get_review_settings,
            save_review_settings,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
