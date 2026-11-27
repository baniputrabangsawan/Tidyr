//! SAF coordinator: native document inspection, folder intents, and journaled
//! moves inside one persisted local tree grant.
//!
//! Every mutation is authorized by tidyr-core's `saf` module: the coordinator
//! inspects and hashes immediately before each transition, persists the
//! intent, and reconciles an uncertain native result instead of replaying it.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::json;
use tauri::AppHandle;
use tidyr_core::dedupe::{self, SourceFile};
use tidyr_core::saf::{self, ActionKind, Document, MoveRecord, OperationState, SafPlan};
use tidyr_core::scan::{CancelFlag, FileEntry};
use tidyr_core::source::SourceId;

use crate::android::{call, database, hash_pool, worker, NativeReader};

#[derive(Deserialize)]
struct DocEntry {
    uri: String,
    display_name: String,
    size: u64,
    mtime: i64,
    mime_type: String,
    flags: u64,
}

#[derive(Deserialize)]
struct DocPage {
    items: Vec<DocEntry>,
    next_offset: Option<u64>,
}

#[derive(Deserialize)]
struct Inspected {
    uri: String,
    exists: bool,
    #[serde(default)]
    parent_uri: Option<String>,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    mime_type: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    mtime: i64,
    #[serde(default)]
    flags: u64,
}

const MAX_PAGE: usize = 200;
const QUARANTINE_DIR: &str = ".Tidyr-quarantine";

fn hash_document(
    app: &AppHandle,
    source: &SourceId,
    cancel: &CancelFlag,
) -> Result<String, String> {
    let reader = NativeReader(app.clone());
    dedupe::full_hash_with_cancellable(&reader, source, cancel).map_err(|e| e.to_string())
}

/// Inspect one document and hash its current bytes.
fn inspect_document(
    app: &AppHandle,
    tree_uri: &str,
    uri: &str,
    cancel: &CancelFlag,
) -> Result<Document, String> {
    let info: Inspected = call(app, "inspectDocument", json!({"uri": uri}))?;
    if !info.exists || info.uri != uri {
        return Err("Dokumen tidak ditemukan atau identitasnya berubah.".into());
    }
    let parent_uri = info
        .parent_uri
        .ok_or("Folder induk dokumen tidak berada dalam izin yang diberikan.")?;
    let source = SourceId::Saf {
        uri: info.uri,
        tree_uri: tree_uri.to_string(),
    };
    let hash = hash_document(app, &source, cancel)?;
    Ok(Document {
        source,
        parent_uri,
        display_name: info.display_name,
        mime_type: info.mime_type,
        size: info.size,
        mtime: info.mtime,
        flags: info.flags,
        hash,
    })
}

/// Every immediate child of `parent_uri`, paged until the provider is done.
fn list_children(app: &AppHandle, parent_uri: &str) -> Result<Vec<Inspected>, String> {
    let mut offset = 0u64;
    let mut out = Vec::new();
    loop {
        let page: DocPage = call(
            app,
            "queryDocuments",
            json!({"uri": parent_uri, "offset": offset, "limit": MAX_PAGE}),
        )?;
        for item in page.items {
            out.push(Inspected {
                exists: true,
                parent_uri: Some(parent_uri.to_string()),
                uri: item.uri,
                display_name: item.display_name,
                mime_type: item.mime_type,
                size: item.size,
                mtime: item.mtime,
                flags: item.flags,
            });
        }
        match page.next_offset {
            Some(next) if next > offset => offset = next,
            Some(_) => return Err("Urutan halaman dokumen tidak valid.".into()),
            None => break,
        }
    }
    Ok(out)
}

fn child_named(app: &AppHandle, parent_uri: &str, name: &str) -> Result<Option<Inspected>, String> {
    Ok(list_children(app, parent_uri)?
        .into_iter()
        .find(|child| child.display_name.eq_ignore_ascii_case(name)))
}

/// Ensure a directory exists under `parent_uri`, journaling the intent first.
fn ensure_folder(
    conn: &rusqlite::Connection,
    app: &AppHandle,
    plan_id: &str,
    parent_uri: &str,
    name: &str,
) -> Result<String, String> {
    let intent =
        saf::record_folder_intent(conn, plan_id, parent_uri, name).map_err(|e| e.to_string())?;
    if let Some(existing) = child_named(app, parent_uri, name)? {
        if !existing
            .mime_type
            .starts_with("vnd.android.document/directory")
        {
            return Err(format!("Nama {name} sudah dipakai berkas, bukan folder."));
        }
        saf::complete_folder_intent(conn, intent, &existing.uri).map_err(|e| e.to_string())?;
        return Ok(existing.uri);
    }
    let created: serde_json::Value = call(
        app,
        "createDirectory",
        json!({"parentUri": parent_uri, "name": name}),
    )?;
    let uri = created
        .get("uri")
        .and_then(|v| v.as_str())
        .ok_or("Penyedia tidak mengembalikan identitas folder.")?
        .to_string();
    saf::complete_folder_intent(conn, intent, &uri).map_err(|e| e.to_string())?;
    Ok(uri)
}

/// Resolve (and create as needed) the destination folders this plan needs.
fn ensure_destinations(
    conn: &rusqlite::Connection,
    app: &AppHandle,
    plan: &SafPlan,
) -> Result<(Option<String>, HashMap<String, String>), String> {
    let first = plan
        .documents
        .first()
        .ok_or("Rencana SAF tidak memiliki dokumen.")?;
    let root = saf::tree_root_document_uri(&first.source).map_err(|e| e.to_string())?;
    for document in &plan.documents {
        if saf::tree_root_document_uri(&document.source).map_err(|e| e.to_string())? != root {
            return Err("Dokumen rencana berasal dari izin folder berbeda.".into());
        }
    }
    let needs_quarantine = plan
        .actions
        .iter()
        .any(|a| a.selected && a.kind == ActionKind::Quarantine);
    let mut categories: HashMap<String, String> = HashMap::new();
    let mut quarantine = None;
    if needs_quarantine {
        let quarantine_root = ensure_folder(conn, app, &plan.id, &root, QUARANTINE_DIR)?;
        quarantine = Some(ensure_folder(
            conn,
            app,
            &plan.id,
            &quarantine_root,
            &plan.id,
        )?);
    }
    for action in plan.actions.iter().filter(|a| a.selected) {
        if action.kind != ActionKind::Organize {
            continue;
        }
        let name = action
            .destination_by_type
            .as_deref()
            .ok_or("Tujuan rapikan tidak diketahui.")?;
        if !categories.contains_key(name) {
            let uri = ensure_folder(conn, app, &plan.id, &root, name)?;
            categories.insert(name.to_string(), uri);
        }
    }
    Ok((quarantine, categories))
}

fn target_parent(
    plan: &SafPlan,
    action_index: usize,
    quarantine: Option<&str>,
    categories: &HashMap<String, String>,
) -> Result<String, String> {
    let action = plan
        .actions
        .get(action_index)
        .ok_or("Indeks aksi SAF tidak valid.")?;
    match action.kind {
        ActionKind::Quarantine => quarantine
            .map(str::to_owned)
            .ok_or_else(|| "saf-quarantine-destination-missing".to_string()),
        ActionKind::Organize => action
            .destination_by_type
            .as_deref()
            .and_then(|name| categories.get(name))
            .cloned()
            .ok_or_else(|| "Folder tujuan rapikan belum dibuat.".to_string()),
    }
}

#[tauri::command]
pub async fn saf_scan(
    app: AppHandle,
    tree_uri: String,
    parents: Vec<String>,
    organize: bool,
) -> Result<SafPlan, String> {
    worker(app, move |app, _, cancel| {
        if parents.is_empty() || parents.len() > 200 {
            return Err("Pilih 1–200 folder sumber.".into());
        }
        let mut documents = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for parent in &parents {
            for child in list_children(app, parent)? {
                if cancel.is_cancelled() {
                    return Err(crate::SCAN_CANCELLED.into());
                }
                if child
                    .mime_type
                    .starts_with("vnd.android.document/directory")
                    || child.size == 0
                {
                    continue;
                }
                let source = SourceId::Saf {
                    uri: child.uri.clone(),
                    tree_uri: tree_uri.clone(),
                };
                if !seen.insert(child.uri.clone()) {
                    continue;
                }
                let hash = hash_document(app, &source, cancel)?;
                documents.push(Document {
                    source,
                    parent_uri: parent.clone(),
                    display_name: child.display_name,
                    mime_type: child.mime_type,
                    size: child.size,
                    mtime: child.mtime,
                    flags: child.flags,
                    hash,
                });
            }
        }
        if documents.is_empty() {
            return Err("Tidak ada berkas yang dapat diakses di folder terpilih.".into());
        }
        let sources: Vec<_> = documents
            .iter()
            .map(|document| SourceFile {
                source: document.source.clone(),
                metadata: FileEntry {
                    path: std::path::PathBuf::from(&document.display_name),
                    size: document.size,
                    mtime: document.mtime,
                    is_readonly: false,
                    file_id: None,
                },
            })
            .collect();
        let reader = NativeReader(app.clone());
        let groups = hash_pool()?
            .install(|| dedupe::find_source_duplicates(&sources, &reader, None, cancel, &|_, _| {}))
            .map_err(|e| {
                if cancel.is_cancelled() {
                    crate::SCAN_CANCELLED.to_string()
                } else {
                    format!("Dokumen tidak dapat dibaca: {e}")
                }
            })?;
        let group_indices: Vec<Vec<usize>> = groups
            .iter()
            .filter(|group| !group.is_hardlink_set)
            .map(|group| group.indices.clone())
            .collect();
        let plan_id = format!(
            "{:x}",
            tidyr_core::quarantine::now_secs() as u64 * 1000 + (documents.len() as u64 % 1000)
        );
        let plan = saf::build_plan(&plan_id, 1, documents, &group_indices, organize)
            .map_err(|e| e.to_string())?;
        let conn = database(app)?;
        saf::init_schema(&conn).map_err(|e| e.to_string())?;
        saf::save_plan(&conn, &plan).map_err(|e| e.to_string())?;
        Ok(plan)
    })
    .await
}

#[tauri::command]
pub async fn saf_set_selection(
    app: AppHandle,
    plan_id: String,
    revision: u64,
    action_index: usize,
    selected: bool,
) -> Result<SafPlan, String> {
    worker(app, move |app, _, _| {
        let conn = database(app)?;
        saf::init_schema(&conn).map_err(|e| e.to_string())?;
        let mut plan = saf::load_plan(&conn, &plan_id, revision).map_err(|e| e.to_string())?;
        let action = plan
            .actions
            .get_mut(action_index)
            .ok_or("Indeks aksi SAF tidak valid.")?;
        action.selected = selected;
        plan.revision += 1;
        saf::save_plan(&conn, &plan).map_err(|e| e.to_string())?;
        Ok(plan)
    })
    .await
}

#[tauri::command]
pub async fn saf_apply(
    app: AppHandle,
    plan_id: String,
    revision: u64,
    confirmed_large_batch: bool,
) -> Result<Vec<MoveRecord>, String> {
    worker(app, move |app, _, cancel| {
        let conn = database(app)?;
        saf::init_schema(&conn).map_err(|e| e.to_string())?;
        let plan = saf::load_plan(&conn, &plan_id, revision).map_err(|e| e.to_string())?;
        let selected = plan.actions.iter().filter(|action| action.selected);
        let (quarantines, bytes) = selected.fold((0usize, 0u64), |(count, bytes), action| {
            (count + usize::from(action.kind == ActionKind::Quarantine),
             bytes.saturating_add(plan.documents[action.document_index].size))
        });
        if tidyr_core::plan::batch_needs_confirmation(quarantines, bytes) && !confirmed_large_batch {
            return Err("large-batch-confirmation-required".into());
        }
        if cancel.is_cancelled() {
            return Err(crate::SCAN_CANCELLED.into());
        }
        let (quarantine, categories) = ensure_destinations(&conn, app, &plan)?;
        let mut done = Vec::new();
        for (index, action) in plan.actions.iter().enumerate() {
            if cancel.is_cancelled() {
                break;
            }
            if !action.selected {
                continue;
            }
            let target = target_parent(&plan, index, quarantine.as_deref(), &categories)?;
            let planned = &plan.documents[action.document_index];
            let current = inspect_document(app, tree_uri_of(planned)?, uri_of(planned)?, cancel)?;
            let record = saf::prepare_move(
                &conn,
                &plan,
                index,
                &target,
                tidyr_core::quarantine::now_secs(),
            )
            .map_err(|e| e.to_string())?;
            let vacant = child_named(app, &target, &current.display_name)?.is_none();
            if !vacant {
                saf::mark_unknown(&conn, record.id).map_err(|e| e.to_string())?;
                return Err(format!(
                    "Nama {} sudah ada di folder tujuan; tidak ada berkas yang ditimpa.",
                    current.display_name
                ));
            }
            let live_keeper = if action.kind == ActionKind::Quarantine {
                saf::keeper_candidates(&plan, action.document_index).find_map(|expected| {
                    let current = inspect_document(
                        app, tree_uri_of(expected).ok()?, uri_of(expected).ok()?, cancel,
                    ).ok()?;
                    saf::verify_snapshot(expected, &current).ok()?;
                    Some(current)
                })
            } else {
                None
            };
            saf::mark_moving(&conn, record.id, &current, true, live_keeper.as_ref())
                .map_err(|e| e.to_string())?;
            if cancel.is_cancelled() {
                break;
            }
            let moved: Result<serde_json::Value, String> = call(
                app,
                "moveDocument",
                json!({
                    "uri": current.source_uri(),
                    "sourceParentUri": current.parent_uri,
                    "targetParentUri": target,
                }),
            );
            let moved = match moved {
                Ok(value) => value,
                Err(error) => {
                    // The move may or may not have happened: stop and require
                    // reconciliation rather than replaying a mutation.
                    let _ = saf::mark_unknown(&conn, record.id);
                    return Err(format!(
                        "Hasil pemindahan tidak diketahui; periksa riwayat sebelum mencoba lagi. {error}"
                    ));
                }
            };
            let actual_uri = moved
                .get("uri")
                .and_then(|v| v.as_str())
                .ok_or("Penyedia tidak mengembalikan identitas hasil pemindahan.")?;
            let actual = inspect_document(app, tree_uri_of(planned)?, actual_uri, &CancelFlag::new())?;
            saf::mark_moved(&conn, record.id, &actual, tidyr_core::quarantine::now_secs())
                .map_err(|e| e.to_string())?;
            done.push(saf::load_operation(&conn, record.id).map_err(|e| e.to_string())?);
        }
        Ok(done)
    })
    .await
}

fn uri_of(document: &Document) -> Result<&str, String> {
    match &document.source {
        SourceId::Saf { uri, .. } => Ok(uri),
        _ => Err("Dokumen rencana bukan sumber SAF.".into()),
    }
}

fn tree_uri_of(document: &Document) -> Result<&str, String> {
    match &document.source {
        SourceId::Saf { tree_uri, .. } => Ok(tree_uri),
        _ => Err("Dokumen rencana bukan sumber SAF.".into()),
    }
}

trait SourceUri {
    fn source_uri(&self) -> String;
}

impl SourceUri for Document {
    fn source_uri(&self) -> String {
        match &self.source {
            SourceId::Saf { uri, .. } => uri.clone(),
            _ => String::new(),
        }
    }
}

#[tauri::command]
pub async fn saf_undo(app: AppHandle, operation_id: i64) -> Result<MoveRecord, String> {
    worker(app, move |app, _, cancel| {
        let conn = database(app)?;
        saf::init_schema(&conn).map_err(|e| e.to_string())?;
        let record = saf::load_operation(&conn, operation_id).map_err(|e| e.to_string())?;
        if record.state != OperationState::Moved {
            return Err("Hanya dokumen terpindah yang terverifikasi dapat dipulihkan.".into());
        }
        let actual = record
            .actual_destination
            .as_ref()
            .ok_or("Identitas hasil pemindahan tidak tercatat.")?;
        let tree = tree_uri_of(&record.original)?;
        let current = inspect_document(app, tree, uri_of(actual)?, cancel)?;
        let vacant = child_named(
            app,
            &record.original.parent_uri,
            &record.original.display_name,
        )?
        .is_none();
        if !vacant {
            return Err("Nama asli sudah dipakai; pemulihan tidak menimpa berkas.".into());
        }
        saf::prepare_restore(&conn, operation_id, &current, true).map_err(|e| e.to_string())?;
        if cancel.is_cancelled() {
            return Err(crate::SCAN_CANCELLED.into());
        }
        let moved: Result<serde_json::Value, String> = call(
            app,
            "moveDocument",
            json!({
                "uri": uri_of(actual)?,
                "sourceParentUri": actual.parent_uri,
                "targetParentUri": record.original.parent_uri,
            }),
        );
        let moved = match moved {
            Ok(value) => value,
            Err(error) => {
                let _ = saf::mark_unknown(&conn, operation_id);
                return Err(format!(
                    "Hasil pemulihan tidak diketahui; periksa riwayat sebelum mencoba lagi. {error}"
                ));
            }
        };
        let restored_uri = moved
            .get("uri")
            .and_then(|v| v.as_str())
            .ok_or("Penyedia tidak mengembalikan identitas hasil pemulihan.")?;
        let restored = inspect_document(app, tree, restored_uri, &CancelFlag::new())?;
        saf::mark_restored(&conn, operation_id, &restored).map_err(|e| e.to_string())?;
        saf::load_operation(&conn, operation_id).map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
pub async fn saf_purge(
    app: AppHandle,
    operation_id: i64,
    retention_days: u32,
) -> Result<MoveRecord, String> {
    worker(app, move |app, _, cancel| {
        let conn = database(app)?;
        saf::init_schema(&conn).map_err(|e| e.to_string())?;
        let now = tidyr_core::quarantine::now_secs();
        let candidate = saf::purge_candidate(&conn, operation_id, now, retention_days)
            .map_err(|e| e.to_string())?;
        let actual = candidate
            .actual_destination
            .as_ref()
            .ok_or("Identitas karantina tidak tercatat.")?;
        let current = inspect_document(
            app,
            tree_uri_of(&candidate.original)?,
            uri_of(actual)?,
            cancel,
        )?;
        saf::prepare_purge(&conn, operation_id, &current, now, retention_days)
            .map_err(|e| e.to_string())?;
        if cancel.is_cancelled() {
            return Err(crate::SCAN_CANCELLED.into());
        }
        let result: Result<serde_json::Value, String> =
            call(app, "deleteDocument", json!({"uri": uri_of(actual)?}));
        if let Err(error) = result {
            return Err(format!(
                "Berkas karantina tidak dapat dihapus; status tidak diubah. {error}"
            ));
        }
        saf::mark_purged(&conn, operation_id, now).map_err(|e| e.to_string())?;
        saf::load_operation(&conn, operation_id).map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
pub async fn saf_operations(app: AppHandle) -> Result<Vec<MoveRecord>, String> {
    worker(app, |app, _, cancel| {
        let conn = database(app)?;
        saf::init_schema(&conn).map_err(|e| e.to_string())?;
        let records = saf::list_all_operations(&conn).map_err(|e| e.to_string())?;
        for record in &records {
            if matches!(
                record.state,
                OperationState::Moved
                    | OperationState::Restored
                    | OperationState::NotApplied
                    | OperationState::Purged
            ) {
                continue;
            }
            if cancel.is_cancelled() {
                return Err(crate::SCAN_CANCELLED.into());
            }
            let observation = (|| {
                let tree = tree_uri_of(&record.original)?;
                let original = observe_named_document(
                    app,
                    tree,
                    &record.original.parent_uri,
                    &record.original.display_name,
                    cancel,
                )?;
                let destination = observe_named_document(
                    app,
                    tree,
                    &record.target_parent_uri,
                    &record.original.display_name,
                    cancel,
                )?;
                Ok::<_, String>((original, destination))
            })();
            match observation {
                Ok((original, destination)) => {
                    saf::reconcile_operation(
                        &conn,
                        record.id,
                        original.as_ref(),
                        destination.as_ref(),
                        tidyr_core::quarantine::now_secs(),
                    )
                    .map_err(|e| e.to_string())?;
                }
                Err(_) => {
                    // Inaccessible is unknown, never proof that a document disappeared.
                    saf::mark_unknown(&conn, record.id).map_err(|e| e.to_string())?;
                }
            }
        }
        let mut records = saf::list_all_operations(&conn).map_err(|e| e.to_string())?;
        records.reverse();
        Ok(records)
    })
    .await
}

fn observe_named_document(
    app: &AppHandle,
    tree: &str,
    parent: &str,
    name: &str,
    cancel: &CancelFlag,
) -> Result<Option<Document>, String> {
    match child_named(app, parent, name)? {
        Some(info) => inspect_document(app, tree, &info.uri, cancel).map(Some),
        None => Ok(None),
    }
}
