//! Android shell: ContentResolver bridge, worker lifecycle, and consent coordination.
//! Cleanup decisions and durable operation records stay in tidyr-core.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Seek};
use std::os::fd::FromRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::json;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_storage_android::StorageExt;
use tidyr_core::dedupe::{self, SourceFile};
use tidyr_core::mobile::{self, CleanupRules, MediaItem, MediaPlan, MediaState, Operation};
use tidyr_core::scan::{CancelFlag, FileEntry};
use tidyr_core::source::{ContentReader, ReadSeek, SourceId};

#[derive(Default)]
pub struct MobileTasks {
    busy: AtomicBool,
    cancel: Mutex<CancelFlag>,
    plan: Mutex<Option<MediaPlan>>,
}

pub(crate) fn hash_pool() -> Result<&'static rayon::ThreadPool, String> {
    static POOL: std::sync::LazyLock<Result<rayon::ThreadPool, rayon::ThreadPoolBuildError>> =
        std::sync::LazyLock::new(|| rayon::ThreadPoolBuilder::new().num_threads(2).build());
    POOL.as_ref().map_err(|e| e.to_string())
}

struct Busy<'a>(&'a AtomicBool);
impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Access {
    images: bool,
    videos: bool,
    partial: bool,
}

#[derive(Deserialize)]
struct Row {
    uri: String,
    media_id: i64,
    display_name: String,
    relative_path: String,
    size: u64,
    mtime: i64,
    mime_type: String,
    favorite: Option<bool>,
    generation: Option<i64>,
    provider_version: String,
}
#[derive(Deserialize)]
struct Page {
    items: Vec<Row>,
    next_offset: Option<u64>,
    access: Access,
}
#[derive(Deserialize)]
struct States {
    items: Vec<MediaState>,
}
#[derive(Deserialize)]
struct Consent {
    approved: bool,
}
#[derive(Serialize)]
pub struct ScanResult {
    plan: MediaPlan,
    access: Access,
}

pub(crate) fn call<T: serde::de::DeserializeOwned>(
    app: &AppHandle,
    method: &str,
    args: serde_json::Value,
) -> Result<T, String> {
    app.storage_android()
        .call(method, args)
        .map_err(|e| e.to_string())
}

#[derive(Clone)]
pub(crate) struct NativeReader(pub(crate) AppHandle);
impl NativeReader {
    pub(crate) fn file(&self, source: &SourceId) -> io::Result<File> {
        let uri = match source {
            SourceId::MediaStore { uri, .. } | SourceId::Saf { uri, .. } => uri,
            SourceId::Path { .. } => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "filesystem source in Android scan",
                ))
            }
        };
        #[derive(Deserialize)]
        struct Descriptor {
            fd: i32,
        }
        let descriptor: Descriptor =
            call(&self.0, "openMedia", json!({"uri":uri})).map_err(io::Error::other)?;
        if descriptor.fd < 0 {
            return Err(io::Error::other("invalid native descriptor"));
        }
        // The Kotlin bridge calls detachFd: this is the sole owner, including
        // every error/cancellation path, and File::drop closes the descriptor.
        Ok(unsafe { File::from_raw_fd(descriptor.fd) })
    }
}
impl ContentReader for NativeReader {
    fn open(&self, source: &SourceId) -> io::Result<Box<dyn io::Read + Send>> {
        Ok(Box::new(self.file(source)?))
    }
    fn open_seekable(&self, source: &SourceId) -> io::Result<Option<Box<dyn ReadSeek + Send>>> {
        let mut file = self.file(source)?;
        match file.stream_position() {
            Ok(_) => Ok(Some(Box::new(file))),
            Err(error) if error.raw_os_error() == Some(29) => Ok(None),
            Err(error) => Err(error),
        }
    }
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

fn inspect<'a>(
    app: &AppHandle,
    items: impl IntoIterator<Item = &'a MediaItem>,
) -> Result<Vec<MediaState>, String> {
    let mut states = Vec::new();
    let mut uris = Vec::with_capacity(200);
    for item in items {
        if let SourceId::MediaStore { uri, .. } = &item.source {
            uris.push(uri);
        }
        if uris.len() == 200 {
            let result: States = call(app, "inspectMedia", json!({"uris":uris}))?;
            states.extend(result.items);
            uris.clear();
        }
    }
    if !uris.is_empty() {
        let result: States = call(app, "inspectMedia", json!({"uris":uris}))?;
        states.extend(result.items);
    }
    Ok(states)
}

fn reconcile_operation(
    app: &AppHandle,
    conn: &mut rusqlite::Connection,
    operation: &Operation,
    cancel: &CancelFlag,
) -> Result<Operation, String> {
    let mut states = inspect(app, operation.items.iter().map(|entry| &entry.item))?;
    let reader = NativeReader(app.clone());
    for entry in &operation.items {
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
    mobile::reconcile(conn, &operation.id, &states).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn mobile_permissions(app: AppHandle, request: bool) -> Result<Access, String> {
    worker(app, move |app, _, _| {
        call(
            app,
            if request {
                "requestAccess"
            } else {
                "permissions"
            },
            json!({}),
        )
    })
    .await
}

#[tauri::command]
pub async fn mobile_scan(
    app: AppHandle,
    rules: CleanupRules,
    scope: String,
) -> Result<ScanResult, String> {
    worker(app, move |app, tasks, cancel| {
        if !matches!(scope.as_str(), "media" | "whatsapp" | "screenshots") {
            return Err("Sumber pindaian tidak valid.".into());
        }
        // Invalidate the previous approvable plan before scanning new sources.
        *tasks.plan.lock().map_err(|_| "Gagal mengakses rencana.")? = None;
        let mut offset = 0;
        let mut items = Vec::new();
        let mut identities = HashSet::new();
        let access = loop {
            if cancel.is_cancelled() {
                return Err(super::SCAN_CANCELLED.into());
            }
            let page: Page = call(app, "queryMedia", json!({"offset":offset,"limit":200}))?;
            for row in page.items {
                let source = SourceId::MediaStore {
                    uri: row.uri,
                    media_id: row.media_id,
                };
                if !identities.insert(source.clone()) {
                    return Err("Galeri berubah selama pindaian. Pindai ulang.".into());
                }
                let segments: Vec<_> = row.relative_path.split('/').collect();
                let in_scope = match scope.as_str() {
                    "whatsapp" => mobile::is_whatsapp_path(&row.relative_path),
                    "screenshots" => segments
                        .iter()
                        .any(|s| s.eq_ignore_ascii_case("Screenshots")),
                    _ => true,
                };
                if in_scope && row.size > 0 {
                    items.push(MediaItem {
                        source,
                        display_name: row.display_name,
                        relative_path: row.relative_path,
                        size: row.size,
                        mtime: row.mtime,
                        original_verified: row.mime_type.starts_with("video/"),
                        mime_type: row.mime_type,
                        favorite: row.favorite,
                        generation: row.generation,
                        provider_version: Some(row.provider_version),
                        hash: None,
                    });
                }
            }
            let _ = app.emit(
                "tidyr://mobile-progress",
                json!({"phase":"memindai","done":items.len(),"total":0}),
            );
            match page.next_offset {
                Some(next) if next > offset => offset = next,
                Some(_) => return Err("Urutan pindaian tidak valid.".into()),
                None => break page.access,
            }
        };
        let sources: Vec<_> = items
            .iter()
            .map(|item| SourceFile {
                source: item.source.clone(),
                metadata: FileEntry {
                    path: PathBuf::from(&item.relative_path).join(&item.display_name),
                    size: item.size,
                    mtime: item.mtime,
                    is_readonly: false,
                    file_id: None,
                },
            })
            .collect();
        let reader = NativeReader(app.clone());
        let groups = hash_pool()?
            .install(|| {
                dedupe::find_source_duplicates(&sources, &reader, None, cancel, &|done, total| {
                    let _ = app.emit(
                        "tidyr://mobile-progress",
                        json!({"phase":"mencari-duplikat","done":done,"total":total}),
                    );
                })
            })
            .map_err(|e| {
                if cancel.is_cancelled() {
                    super::SCAN_CANCELLED.into()
                } else {
                    format!("Media tidak bisa dibaca. Pindai ulang: {e}")
                }
            })?;
        for group in &groups {
            for &index in &group.indices {
                items[index].hash = Some(group.hash.clone());
            }
        }
        let mut plan =
            mobile::build_plan(items, &groups, rules, tidyr_core::quarantine::now_secs())
                .map_err(|e| e.to_string())?;
        // Nonduplicate rule candidates also need a content snapshot before review.
        for action in &plan.actions {
            if cancel.is_cancelled() {
                return Err(super::SCAN_CANCELLED.into());
            }
            let item = &mut plan.items[action.index];
            if item.hash.is_none() {
                item.hash = Some(
                    dedupe::full_hash_with_cancellable(&reader, &item.source, cancel)
                        .map_err(|e| e.to_string())?,
                );
            }
        }
        *tasks.plan.lock().map_err(|_| "Gagal menyimpan rencana.")? = Some(plan.clone());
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
    tokio::task::spawn_blocking(move || call::<serde_json::Value>(&app, "cancelReads", json!({})))
        .await
        .map_err(|e| e.to_string())??;
    Ok(())
}

#[tauri::command]
pub async fn mobile_select(app: AppHandle, id: String, enabled: bool) -> Result<MediaPlan, String> {
    worker(app, move |_, tasks, _| {
        let mut stored = tasks.plan.lock().map_err(|_| "Gagal mengakses rencana.")?;
        let plan = stored.as_mut().ok_or("Pindai media terlebih dahulu.")?;
        plan.set_enabled(&id, enabled).map_err(|e| e.to_string())?;
        Ok(plan.clone())
    })
    .await
}

#[tauri::command]
pub async fn mobile_select_all(
    app: AppHandle,
    category: String,
    enabled: bool,
) -> Result<MediaPlan, String> {
    worker(app, move |_, tasks, _| {
        let mut stored = tasks.plan.lock().map_err(|_| "Gagal mengakses rencana.")?;
        let plan = stored.as_mut().ok_or("Pindai media terlebih dahulu.")?;
        plan.set_all_enabled(&category, enabled)
            .map_err(|e| e.to_string())?;
        Ok(plan.clone())
    })
    .await
}

#[tauri::command]
pub async fn mobile_keeper(
    app: AppHandle,
    group_id: String,
    index: usize,
) -> Result<MediaPlan, String> {
    worker(app, move |app, tasks, cancel| {
        let mut stored = tasks.plan.lock().map_err(|_| "Gagal mengakses rencana.")?;
        let plan = stored.as_mut().ok_or("Pindai media terlebih dahulu.")?;
        plan.set_keeper(&group_id, index)
            .map_err(|e| e.to_string())?;
        // A former keeper can become a cleanup candidate after this change.
        let reader = NativeReader(app.clone());
        for action in &plan.actions {
            let item = &mut plan.items[action.index];
            if item.hash.is_none() {
                item.hash = Some(
                    dedupe::full_hash_with_cancellable(&reader, &item.source, cancel)
                        .map_err(|e| e.to_string())?,
                );
            }
        }
        Ok(plan.clone())
    })
    .await
}

fn revalidate(app: &AppHandle, plan: &MediaPlan, cancel: &CancelFlag) -> Result<(), String> {
    let selected: HashSet<_> = plan
        .actions
        .iter()
        .filter(|a| a.enabled)
        .map(|a| a.index)
        .chain(plan.groups.iter().map(|g| g.keeper))
        .collect();
    let items: Vec<_> = selected.iter().map(|&i| plan.items[i].clone()).collect();
    let states = inspect(app, &items)?;
    let reader = NativeReader(app.clone());
    for item in &items {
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
            return Err("Media berubah atau izin dicabut. Pindai ulang sebelum menerapkan.".into());
        }
        let hash = dedupe::full_hash_with_cancellable(&reader, &item.source, cancel)
            .map_err(|e| e.to_string())?;
        if item.hash.as_ref() != Some(&hash) {
            return Err("Isi media berubah sejak dipindai. Pindai ulang.".into());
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
    worker(app, move |app, tasks, cancel| {
        let mut plan = tasks
            .plan
            .lock()
            .map_err(|_| "Gagal mengakses rencana.")?
            .take()
            .ok_or("Pindai media terlebih dahulu.")?;
        plan.validate().map_err(|e| e.to_string())?;
        if plan.id != plan_id || plan.revision != revision {
            return Err("Rencana telah berubah. Tinjau ulang.".into());
        }
        let selected = plan.actions.iter().filter(|action| action.enabled);
        let (count, bytes) = selected.fold((0usize, 0u64), |(count, bytes), action| {
            (
                count + 1,
                bytes.saturating_add(plan.items[action.index].size),
            )
        });
        if tidyr_core::plan::batch_needs_confirmation(count, bytes) && !confirmed_large_batch {
            return Err("large-batch-confirmation-required".into());
        }
        // Every keeper needs the same hash proof as its nonkeeper members.
        let reader = NativeReader(app.clone());
        for group in &plan.groups {
            let item = &mut plan.items[group.keeper];
            if item.hash.is_none() {
                item.hash = Some(
                    dedupe::full_hash_with_cancellable(&reader, &item.source, cancel)
                        .map_err(|e| e.to_string())?,
                );
            }
        }
        revalidate(app, &plan, cancel)?;
        let mut conn = database(app)?;
        let id =
            mobile::prepare_operation(&mut conn, &plan, revision).map_err(|e| e.to_string())?;
        let operation = mobile::get_operation(&conn, &id).map_err(|e| e.to_string())?;
        for batch in operation.items.chunks(2000) {
            if cancel.is_cancelled() {
                break;
            }
            let ids: Vec<_> = batch.iter().map(|i| i.id).collect();
            mobile::awaiting_consent(&mut conn, &id, &ids, false).map_err(|e| e.to_string())?;
            let uris: Vec<_> = batch
                .iter()
                .filter_map(|i| match &i.item.source {
                    SourceId::MediaStore { uri, .. } => Some(uri),
                    _ => None,
                })
                .collect();
            let consent: Result<Consent, _> =
                call(app, "trashMedia", json!({"uris":uris,"trashed":true}));
            // A transport failure leaves durable pending state for recovery.
            if let Ok(result) = consent {
                if !result.approved {
                    break;
                }
            } else {
                break;
            }
        }
        reconcile_operation(app, &mut conn, &operation, &CancelFlag::new())
    })
    .await
}

#[tauri::command]
pub async fn mobile_history(app: AppHandle) -> Result<Vec<Operation>, String> {
    worker(app, |app, _, cancel| {
        let mut conn = database(app)?;
        let operations = mobile::list_operations(&conn).map_err(|e| e.to_string())?;
        for operation in &operations {
            reconcile_operation(app, &mut conn, operation, cancel)?;
        }
        mobile::list_operations(&conn).map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
pub async fn mobile_undo(app: AppHandle, operation_id: String) -> Result<Operation, String> {
    worker(app, move |app, _, cancel| {
        let mut conn = database(app)?;
        let operation = mobile::get_operation(&conn, &operation_id).map_err(|e| e.to_string())?;
        let operation = reconcile_operation(app, &mut conn, &operation, cancel)?;
        let selected: Vec<_> = operation
            .items
            .iter()
            .filter(|i| i.state == "trashed")
            .collect();
        for batch in selected.chunks(2000) {
            if cancel.is_cancelled() {
                break;
            }
            let ids: Vec<_> = batch.iter().map(|i| i.id).collect();
            mobile::awaiting_consent(&mut conn, &operation_id, &ids, true)
                .map_err(|e| e.to_string())?;
            let uris: Vec<_> = batch
                .iter()
                .filter_map(|i| match &i.item.source {
                    SourceId::MediaStore { uri, .. } => Some(uri),
                    _ => None,
                })
                .collect();
            let result: Result<Consent, _> =
                call(app, "trashMedia", json!({"uris":uris,"trashed":false}));
            match result {
                Ok(result) if result.approved => {}
                _ => break,
            }
        }
        let operation = mobile::get_operation(&conn, &operation_id).map_err(|e| e.to_string())?;
        reconcile_operation(app, &mut conn, &operation, &CancelFlag::new())
    })
    .await
}

#[tauri::command]
pub async fn mobile_pick_documents(
    app: AppHandle,
    tree: bool,
) -> Result<serde_json::Value, String> {
    worker(app, move |app, _, _| {
        call(app, "pickDocuments", json!({"tree":tree}))
    })
    .await
}
