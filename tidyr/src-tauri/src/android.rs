//! Android shell: ContentResolver bridge, worker lifecycle, and consent coordination.
//! Cleanup decisions and durable operation records stay in tidyr-core.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::android_backend::{Access, SafBackend};
use serde::Serialize;
use serde_json::json;
use tauri::{AppHandle, Emitter, Manager};
use tidyr_core::backend::{
    FileBackend, ListingRoot, MutationSource, QuarantineReceipt, QuarantineTarget,
};
use tidyr_core::catalog::{PlanStore, PAGE_SIZE};
use tidyr_core::dedupe;
use tidyr_core::mobile::{
    self, CleanupRules, MediaItem, MediaPlan, MediaState, Operation, OperationPage,
};
use tidyr_core::mobile_catalog::MediaCatalog;
use tidyr_core::scan::{CancelFlag, ScanProgress};
use tidyr_core::source::{ContentReader, SourceId};

#[derive(Default)]
pub struct MobileTasks {
    busy: AtomicBool,
    cancel: Mutex<CancelFlag>,
}

pub(crate) fn scan_policy(app: &AppHandle) -> Result<tidyr_core::device::ResourcePolicy, String> {
    let profile = SafBackend(app.clone())
        .device_profile()
        .map_err(|e| e.to_string())?;
    let policy = profile.resource_policy();
    policy
        .ensure_scan_admitted()
        .map_err(|_| "scan-low-battery".to_owned())?;
    Ok(policy)
}

struct Busy<'a>(&'a AtomicBool);
impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Serialize)]
pub struct ScanResult {
    plan: MediaPlan,
    access: Access,
}

pub(crate) async fn worker<T: Send + 'static>(
    app: AppHandle,
    task: impl FnOnce(&AppHandle, &MobileTasks, &CancelFlag) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let cancel = CancelFlag::new();
    {
        let tasks = app.state::<MobileTasks>();
        if tasks
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err("Pekerjaan lain masih berjalan.".into());
        }
        match tasks.cancel.lock() {
            Ok(mut active) => *active = cancel.clone(),
            Err(_) => {
                tasks.busy.store(false, Ordering::Release);
                return Err("Gagal mengakses pekerjaan.".into());
            }
        };
    }
    let result = tokio::task::spawn_blocking(move || {
        let tasks = app.state::<MobileTasks>();
        let _busy = Busy(&tasks.busy);
        task(&app, &tasks, &cancel)
    })
    .await;
    result.map_err(|e| format!("Pekerjaan Android gagal: {e}"))?
}

pub(crate) fn database(app: &AppHandle) -> Result<rusqlite::Connection, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let conn = tidyr_core::journal::open(&dir.join("journal.db")).map_err(|e| e.to_string())?;
    mobile::initialize_operations(&conn).map_err(|e| e.to_string())?;
    Ok(conn)
}

fn catalog_store(app: &AppHandle) -> Result<PlanStore, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    PlanStore::open(&dir.join("media-catalog.db")).map_err(|e| e.to_string())
}

/// Check admission while each hash stream is consumed, not merely between
/// files. Never emit more than ten progress events per second.
struct ScanGuard {
    app: AppHandle,
    cancel: CancelFlag,
    last: Mutex<std::time::Instant>,
    low_battery: AtomicBool,
}

impl ScanGuard {
    fn check(&self) -> std::io::Result<()> {
        if self.cancel.is_cancelled() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "cancelled",
            ));
        }
        let mut last = self
            .last
            .lock()
            .map_err(|_| std::io::Error::other("scan-state-unavailable"))?;
        if last.elapsed() >= std::time::Duration::from_millis(100) {
            *last = std::time::Instant::now();
            if let Err(error) = scan_policy(&self.app) {
                self.low_battery
                    .store(error.contains("scan-low-battery"), Ordering::Relaxed);
                self.cancel.cancel();
                return Err(std::io::Error::other(error));
            }
        }
        Ok(())
    }

    fn error(&self, error: impl std::fmt::Display) -> String {
        if self.low_battery.load(Ordering::Relaxed) {
            "scan-low-battery".into()
        } else if self.cancel.is_cancelled() {
            super::SCAN_CANCELLED.into()
        } else {
            error.to_string()
        }
    }
}

#[derive(Clone)]
pub(crate) struct GuardedReader(Arc<ScanGuard>);

impl GuardedReader {
    pub(crate) fn new(app: &AppHandle, cancel: &CancelFlag) -> Self {
        Self(Arc::new(ScanGuard {
            app: app.clone(),
            cancel: cancel.clone(),
            last: Mutex::new(std::time::Instant::now()),
            low_battery: AtomicBool::new(false),
        }))
    }

    pub(crate) fn check(&self) -> std::io::Result<()> {
        self.0.check()
    }

    pub(crate) fn error(&self, error: impl std::fmt::Display) -> String {
        self.0.error(error)
    }
}

struct GuardedStream {
    stream: Box<dyn std::io::Read + Send>,
    guard: Arc<ScanGuard>,
}

impl std::io::Read for GuardedStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.guard.check()?;
        self.stream.read(buffer)
    }
}

struct GuardedSeekStream {
    stream: Box<dyn tidyr_core::source::ReadSeek + Send>,
    guard: Arc<ScanGuard>,
}

impl std::io::Read for GuardedSeekStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.guard.check()?;
        self.stream.read(buffer)
    }
}

impl std::io::Seek for GuardedSeekStream {
    fn seek(&mut self, position: std::io::SeekFrom) -> std::io::Result<u64> {
        self.guard.check()?;
        self.stream.seek(position)
    }
}

impl ContentReader for GuardedReader {
    fn open_read(&self, source: &SourceId) -> std::io::Result<Box<dyn std::io::Read + Send>> {
        self.0.check()?;
        Ok(Box::new(GuardedStream {
            stream: SafBackend(self.0.app.clone()).open_read(source)?,
            guard: self.0.clone(),
        }))
    }

    fn open_seekable(
        &self,
        source: &SourceId,
    ) -> std::io::Result<Option<Box<dyn tidyr_core::source::ReadSeek + Send>>> {
        self.0.check()?;
        Ok(SafBackend(self.0.app.clone())
            .open_seekable(source)?
            .map(|stream| {
                Box::new(GuardedSeekStream {
                    stream,
                    guard: self.0.clone(),
                }) as Box<dyn tidyr_core::source::ReadSeek + Send>
            }))
    }
}

fn emit_progress(
    app: &AppHandle,
    last: &Mutex<std::time::Instant>,
    phase: &str,
    done: u64,
    total: u64,
) {
    let Ok(mut last) = last.lock() else { return };
    if last.elapsed() >= std::time::Duration::from_millis(100) {
        *last = std::time::Instant::now();
        let _ = app.emit(
            "tidyr://mobile-progress",
            json!({"phase":phase,"done":done,"total":total}),
        );
    }
}

fn inspect<'a>(
    app: &AppHandle,
    items: impl IntoIterator<Item = &'a MediaItem>,
) -> Result<Vec<MediaState>, String> {
    SafBackend(app.clone())
        .inspect_media(items.into_iter().map(|item| &item.source))
        .map_err(|error| error.to_string())
}

fn reconcile_operation(
    app: &AppHandle,
    conn: &mut rusqlite::Connection,
    operation: &Operation,
    cancel: &CancelFlag,
) -> Result<Operation, String> {
    let mut after = 0;
    loop {
        if cancel.is_cancelled() {
            return Err(super::SCAN_CANCELLED.into());
        }
        let page = mobile::operation_rows(conn, &operation.id, after, PAGE_SIZE)
            .map_err(|e| e.to_string())?;
        if page.items.is_empty() {
            break;
        }
        after = page.items.last().map(|entry| entry.id).unwrap_or(after);
        let candidates: Vec<_> = page
            .items
            .iter()
            .filter(|entry| !matches!(entry.state.as_str(), "not_applied" | "missing"))
            .collect();
        let mut states = inspect(app, candidates.iter().map(|entry| &entry.item))?;
        let reader = SafBackend(app.clone());
        for entry in candidates {
            let SourceId::MediaStore { uri, .. } = &entry.item.source else {
                continue;
            };
            if let Some(state) = states
                .iter_mut()
                .find(|s| s.uri == *uri && matches!(s.state.as_str(), "active" | "trashed"))
            {
                let hash = dedupe::full_hash_with_cancellable(&reader, &entry.item.source, cancel);
                if hash.ok().as_ref() != entry.item.hash.as_ref()
                    || state.provider_version != entry.item.provider_version
                    || state.size != Some(entry.item.size)
                {
                    state.state = "inaccessible".into();
                }
            }
        }
        mobile::reconcile_observations(conn, &operation.id, &states).map_err(|e| e.to_string())?;
        if page.next.is_none() {
            break;
        }
    }
    mobile::reconcile(conn, &operation.id, &[]).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn mobile_permissions(app: AppHandle, request: bool) -> Result<Access, String> {
    worker(app, move |app, _, _| {
        SafBackend(app.clone())
            .access(request)
            .map_err(|error| error.to_string())
    })
    .await
}

#[tauri::command]
pub async fn mobile_scan(
    app: AppHandle,
    rules: CleanupRules,
    scope: String,
) -> Result<ScanResult, String> {
    worker(app, move |app, _, cancel| {
        if !matches!(scope.as_str(), "media" | "whatsapp" | "screenshots") {
            return Err("Sumber pindaian tidak valid.".into());
        }
        let mut store = catalog_store(app)?;
        store.set_resource_policy(scan_policy(app)?);
        let catalog = MediaCatalog::new(&store).map_err(|e| e.to_string())?;
        catalog.invalidate().map_err(|e| e.to_string())?;
        let guard = GuardedReader::new(app, cancel);
        let reader = guard.clone();
        let last = Arc::new(Mutex::new(std::time::Instant::now()));
        let tick_guard = guard.clone();
        let tick_app = app.clone();
        let tick_last = last.clone();
        let progress = ScanProgress {
            on_tick: Some(Box::new(move |done, _| {
                let _ = tick_guard.check();
                emit_progress(&tick_app, &tick_last, "memindai", done, 0);
            })),
            ..Default::default()
        };
        let backend = SafBackend(app.clone());
        // Android media listings carry no user exclusions; the app data
        // directory is not addressable through MediaStore.
        let exclusions = tidyr_core::rules::Exclusions::default();
        store
            .scan_filtered(
                &backend,
                ListingRoot::MediaStore,
                &exclusions,
                &progress,
                cancel,
                &|entry| {
                    entry.file.size > 0
                        && match scope.as_str() {
                            "whatsapp" => mobile::is_whatsapp_path(&entry.relative_path),
                            "screenshots" => entry
                                .relative_path
                                .split('/')
                                .any(|s| s.eq_ignore_ascii_case("Screenshots")),
                            _ => true,
                        }
                },
            )
            .map_err(|e| guard.error(e))?;
        store
            .dedupe(&reader, cancel, &|done, total| {
                let _ = guard.check();
                emit_progress(app, &last, "mencari-duplikat", done, total);
            })
            .map_err(|e| guard.error(e))?;
        let id = catalog
            .build(rules, tidyr_core::quarantine::now_secs(), cancel)
            .map_err(|e| guard.error(e))?;
        catalog
            .hash_candidates(&reader, cancel)
            .map_err(|e| guard.error(e))?;
        let plan = catalog.page(&id, 1, 0, None).map_err(|e| e.to_string())?;
        let access = backend.access(false).map_err(|e| e.to_string())?;
        Ok(ScanResult { plan, access })
    })
    .await
}

#[tauri::command]
pub async fn mobile_cancel(app: AppHandle) -> Result<(), String> {
    app.state::<MobileTasks>()
        .cancel
        .lock()
        .map_err(|_| "Gagal mengakses pekerjaan.")?
        .cancel();
    tokio::task::spawn_blocking(move || SafBackend(app).cancel_reads().map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())??;
    Ok(())
}

#[tauri::command]
pub async fn media_plan_page(
    app: AppHandle,
    plan_id: Option<String>,
    revision: Option<u64>,
    after: Option<i64>,
    category: Option<String>,
) -> Result<Option<MediaPlan>, String> {
    worker(app, move |app, _, _| {
        let store = catalog_store(app)?;
        let catalog = MediaCatalog::new(&store).map_err(|e| e.to_string())?;
        let descriptor = match (plan_id, revision) {
            (Some(id), Some(revision)) => Some((id, revision)),
            (None, None) => catalog.descriptor().map_err(|e| e.to_string())?,
            _ => return Err("stale-plan".into()),
        };
        descriptor
            .map(|(id, revision)| {
                catalog.page(&id, revision, after.unwrap_or(0), category.as_deref())
            })
            .transpose()
            .map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
pub async fn mobile_select(
    app: AppHandle,
    plan_id: String,
    revision: u64,
    id: String,
    enabled: bool,
    after: Option<i64>,
    category: Option<String>,
) -> Result<MediaPlan, String> {
    worker(app, move |app, _, _| {
        let store = catalog_store(app)?;
        let catalog = MediaCatalog::new(&store).map_err(|e| e.to_string())?;
        let revision = catalog
            .select(&plan_id, revision, &id, enabled)
            .map_err(|e| e.to_string())?;
        catalog
            .page(&plan_id, revision, after.unwrap_or(0), category.as_deref())
            .map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
pub async fn mobile_select_all(
    app: AppHandle,
    plan_id: String,
    revision: u64,
    category: String,
    enabled: bool,
    after: Option<i64>,
) -> Result<MediaPlan, String> {
    worker(app, move |app, _, _| {
        let store = catalog_store(app)?;
        let catalog = MediaCatalog::new(&store).map_err(|e| e.to_string())?;
        let revision = catalog
            .select_all(&plan_id, revision, &category, enabled)
            .map_err(|e| e.to_string())?;
        catalog
            .page(&plan_id, revision, after.unwrap_or(0), Some(&category))
            .map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
pub async fn mobile_keeper(
    app: AppHandle,
    plan_id: String,
    revision: u64,
    group_id: String,
    item_id: i64,
    after: Option<i64>,
    category: Option<String>,
) -> Result<MediaPlan, String> {
    worker(app, move |app, _, _| {
        let store = catalog_store(app)?;
        let catalog = MediaCatalog::new(&store).map_err(|e| e.to_string())?;
        let revision = catalog
            .keeper(&plan_id, revision, &group_id, item_id)
            .map_err(|e| e.to_string())?;
        catalog
            .page(&plan_id, revision, after.unwrap_or(0), category.as_deref())
            .map_err(|e| e.to_string())
    })
    .await
}

fn revalidate(
    app: &AppHandle,
    catalog: &MediaCatalog<'_>,
    cancel: &CancelFlag,
) -> Result<(), String> {
    let mut after = 0;
    let reader = SafBackend(app.clone());
    loop {
        if cancel.is_cancelled() {
            return Err(super::SCAN_CANCELLED.into());
        }
        let rows = catalog.rows(after, None, true).map_err(|e| e.to_string())?;
        if rows.is_empty() {
            break;
        }
        let states = inspect(app, rows.iter().map(|(_, item)| item))?;
        for (id, item) in rows {
            after = id;
            let SourceId::MediaStore { uri, .. } = &item.source else {
                return Err("Sumber media tidak valid.".into());
            };
            let state = states
                .iter()
                .find(|s| s.uri == *uri)
                .ok_or("Media tidak dapat diperiksa kembali.")?;
            if state.state != "active"
                || state.size != Some(item.size)
                || state.mtime != Some(item.mtime)
                || item.generation.is_some() && state.generation != item.generation
                || state.provider_version != item.provider_version
            {
                return Err(
                    "Media berubah atau izin dicabut. Pindai ulang sebelum menerapkan.".into(),
                );
            }
            let hash = dedupe::full_hash_with_cancellable(&reader, &item.source, cancel)
                .map_err(|e| e.to_string())?;
            if item.hash.as_ref() != Some(&hash) {
                return Err("Isi media berubah sejak dipindai. Pindai ulang.".into());
            }
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn mobile_apply(
    app: AppHandle,
    plan_id: String,
    revision: u64,
    confirmed_large_batch: bool,
) -> Result<Operation, String> {
    worker(app, move |app, _, cancel| {
        let store = catalog_store(app)?;
        let catalog = MediaCatalog::new(&store).map_err(|e| e.to_string())?;
        catalog
            .require(&plan_id, revision)
            .map_err(|e| e.to_string())?;
        let totals = catalog.totals().map_err(|e| e.to_string())?;
        if tidyr_core::plan::batch_needs_confirmation(totals.selected, totals.selected_bytes)
            && !confirmed_large_batch
        {
            return Err("large-batch-confirmation-required".into());
        }
        revalidate(app, &catalog, cancel)?;
        let mut conn = database(app)?;
        let id = catalog
            .prepare_operation(&mut conn, &plan_id, revision)
            .map_err(|e| e.to_string())?;
        mutate_operation(app, &mut conn, &id, false, cancel)
    })
    .await
}

/// Both directions operate on bounded journal pages; the 2,000 URI Android
/// limit is an upper bound, never a reason to retain all operation metadata.
fn mutate_operation(
    app: &AppHandle,
    conn: &mut rusqlite::Connection,
    id: &str,
    restore: bool,
    cancel: &CancelFlag,
) -> Result<Operation, String> {
    let backend = SafBackend(app.clone());
    let mut after = 0;
    loop {
        if cancel.is_cancelled() {
            break;
        }
        let page = mobile::operation_rows(conn, id, after, PAGE_SIZE).map_err(|e| e.to_string())?;
        if page.items.is_empty() {
            break;
        }
        after = page.items.last().map(|entry| entry.id).unwrap_or(after);
        let batch: Vec<_> = page
            .items
            .iter()
            .filter(|entry| entry.state == if restore { "trashed" } else { "prepared" })
            .collect();
        if !batch.is_empty() {
            let ids: Vec<_> = batch.iter().map(|entry| entry.id).collect();
            mobile::awaiting_consent(conn, id, &ids, restore).map_err(|e| e.to_string())?;
            let sources: Vec<_> = batch
                .iter()
                .map(|entry| MutationSource {
                    id: &entry.item.source,
                    parent: None,
                })
                .collect();
            let result = if restore {
                backend.restore(&sources, QuarantineTarget::SystemTrash, cancel)
            } else {
                backend.quarantine(&sources, QuarantineTarget::SystemTrash, cancel)
            };
            // Dialog result alone never certifies a mutation.
            let observed = inspect(app, batch.iter().map(|entry| &entry.item));
            if let Ok(states) = observed {
                mobile::reconcile_observations(conn, id, &states).map_err(|e| e.to_string())?;
            }
            if !matches!(result, Ok(QuarantineReceipt::Consent { approved: true })) {
                break;
            }
        }
        if page.next.is_none() {
            break;
        }
    }
    // Rows never submitted to Android are definitively not applied.
    conn.execute(
        "UPDATE mobile_items SET state='not_applied' WHERE operation_id=?1 AND state='prepared'",
        [id],
    )
    .map_err(|e| e.to_string())?;
    mobile::reconcile(conn, id, &[]).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn mobile_history(
    app: AppHandle,
    after: Option<String>,
) -> Result<OperationPage, String> {
    worker(app, move |app, _, cancel| {
        let mut conn = database(app)?;
        let page = mobile::operations_page(&conn, after.as_deref()).map_err(|e| e.to_string())?;
        for operation in &page.items {
            reconcile_operation(app, &mut conn, operation, cancel)?;
        }
        mobile::operations_page(&conn, after.as_deref()).map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
pub async fn media_operation_page(
    app: AppHandle,
    operation_id: String,
    after: Option<i64>,
) -> Result<Operation, String> {
    worker(app, move |app, _, _| {
        let conn = database(app)?;
        mobile::operation_page(&conn, &operation_id, after.unwrap_or(0), PAGE_SIZE)
            .map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
pub async fn mobile_undo(app: AppHandle, operation_id: String) -> Result<Operation, String> {
    worker(app, move |app, _, cancel| {
        let mut conn = database(app)?;
        let operation = mobile::get_operation(&conn, &operation_id).map_err(|e| e.to_string())?;
        reconcile_operation(app, &mut conn, &operation, cancel)?;
        mutate_operation(app, &mut conn, &operation_id, true, cancel)
    })
    .await
}

#[tauri::command]
pub async fn mobile_pick_documents(
    app: AppHandle,
    tree: bool,
) -> Result<serde_json::Value, String> {
    worker(app, move |app, _, _| {
        SafBackend(app.clone())
            .pick_documents(tree)
            .map_err(|e| e.to_string())
    })
    .await
}
