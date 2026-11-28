//! SAF coordinator: native document inspection, folder intents, and journaled
//! moves inside one persisted local tree grant.
//!
//! Every mutation is authorized by tidyr-core's `saf` module: the coordinator
//! inspects and hashes immediately before each transition, persists the
//! intent, and reconciles an uncertain native result instead of replaying it.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter, Manager};
use tidyr_core::backend::{
    BackendDestination, BackendEntry, EntryKind, FileBackend, ListingRoot, MutationSource,
    QuarantineReceipt, QuarantineTarget,
};
use tidyr_core::catalog::{Page, PlanStore, PAGE_SIZE};
use tidyr_core::dedupe;
use tidyr_core::saf::{self, ActionKind, Document, MoveRecord, OperationState};
use tidyr_core::saf_catalog::{self, ActionRow, SafPlanPage};
use tidyr_core::scan::{CancelFlag, ScanProgress};
use tidyr_core::source::SourceId;

use crate::android::{database, scan_policy, worker, GuardedReader};
use crate::android_backend::{entry_name, SafBackend};

const QUARANTINE_DIR: &str = ".Tidyr-quarantine";

fn hash_document(
    app: &AppHandle,
    source: &SourceId,
    cancel: &CancelFlag,
) -> Result<String, String> {
    let reader = SafBackend(app.clone());
    dedupe::full_hash_with_cancellable(&reader, source, cancel).map_err(|e| e.to_string())
}

/// Inspect one document and hash its current bytes.
fn inspect_document(
    app: &AppHandle,
    tree_uri: &str,
    uri: &str,
    cancel: &CancelFlag,
) -> Result<Document, String> {
    let source = saf_source(tree_uri, uri);
    let info = SafBackend(app.clone())
        .metadata(&source)
        .map_err(|e| e.to_string())?;
    document_from_entry(app, info, cancel)
}

fn saf_source(tree: &str, uri: &str) -> SourceId {
    SourceId::Saf {
        uri: uri.to_owned(),
        tree_uri: tree.to_owned(),
    }
}

fn source_uri(source: &SourceId) -> Result<&str, String> {
    match source {
        SourceId::Saf { uri, .. } => Ok(uri),
        _ => Err("Dokumen bukan sumber SAF.".into()),
    }
}

fn document_from_entry(
    app: &AppHandle,
    info: BackendEntry,
    cancel: &CancelFlag,
) -> Result<Document, String> {
    let hash = if info.kind == EntryKind::Directory {
        let backend = SafBackend(app.clone());
        let mut children = backend
            .list(ListingRoot::Directory(&info.source), cancel)
            .map_err(|e| e.to_string())?;
        if let Some(child) = children.next() {
            child.map_err(|e| e.to_string())?;
            return Err("Folder tidak kosong, termasuk isi tersembunyi.".into());
        }
        String::new()
    } else {
        hash_document(app, &info.source, cancel)?
    };
    let mut document = snapshot_from_entry(info, hash)?;
    document.empty_directory = document.mime_type == "vnd.android.document/directory";
    Ok(document)
}

fn snapshot_from_entry(info: BackendEntry, hash: String) -> Result<Document, String> {
    let parent_uri = source_uri(
        info.parent
            .as_ref()
            .ok_or("Folder induk dokumen tidak berada dalam izin yang diberikan.")?,
    )?
    .to_owned();
    let display_name = entry_name(&info).map_err(|e| e.to_string())?.to_owned();
    if !matches!(info.kind, EntryKind::File | EntryKind::Directory) {
        return Err("Dokumen bukan berkas atau folder biasa.".into());
    }
    Ok(Document {
        source: info.source,
        parent_uri,
        display_name,
        mime_type: info.mime_type,
        size: info.file.size,
        mtime: info.file.mtime,
        flags: info.flags,
        hash,
        empty_directory: false,
    })
}

fn child_named(
    app: &AppHandle,
    tree: &str,
    parent_uri: &str,
    name: &str,
    cancel: &CancelFlag,
) -> Result<Option<BackendEntry>, String> {
    let backend = SafBackend(app.clone());
    let parent = saf_source(tree, parent_uri);
    for child in backend
        .list(ListingRoot::Directory(&parent), cancel)
        .map_err(|e| e.to_string())?
    {
        let child = child.map_err(|e| e.to_string())?;
        if entry_name(&child)
            .map_err(|e| e.to_string())?
            .eq_ignore_ascii_case(name)
        {
            return Ok(Some(child));
        }
    }
    Ok(None)
}

/// Ensure a directory exists under `parent_uri`, journaling the intent first.
fn ensure_folder(
    conn: &rusqlite::Connection,
    app: &AppHandle,
    plan_id: &str,
    parent_uri: &str,
    name: &str,
    tree: &str,
    cancel: &CancelFlag,
) -> Result<String, String> {
    let intent =
        saf::record_folder_intent(conn, plan_id, parent_uri, name).map_err(|e| e.to_string())?;
    if let Some(existing) = child_named(app, tree, parent_uri, name, cancel)? {
        if existing.kind != EntryKind::Directory {
            return Err(format!("Nama {name} sudah dipakai berkas, bukan folder."));
        }
        let uri = source_uri(&existing.source)?;
        saf::complete_folder_intent(conn, intent, uri).map_err(|e| e.to_string())?;
        return Ok(uri.to_owned());
    }
    if cancel.is_cancelled() {
        return Err(crate::SCAN_CANCELLED.into());
    }
    let created = SafBackend(app.clone())
        .create_dir(&BackendDestination {
            parent: saf_source(tree, parent_uri),
            name: name.to_owned(),
        })
        .map_err(|e| e.to_string())?;
    let uri = source_uri(&created)?.to_owned();
    saf::complete_folder_intent(conn, intent, &uri).map_err(|e| e.to_string())?;
    Ok(uri)
}

fn emit_progress(app: &AppHandle, tick: &Mutex<Instant>, phase: &str, done: u64, total: u64) {
    if let Ok(mut last) = tick.lock() {
        if last.elapsed() >= Duration::from_millis(100) {
            let _ = app.emit(
                "tidyr://mobile-progress",
                serde_json::json!({"phase":phase,"done":done,"total":total}),
            );
            *last = Instant::now();
        }
    }
}

/// Resolve only one bounded action's folders after the entire reviewed
/// selection has been committed. Existing folder intents remain the authority.
fn action_destination(
    conn: &rusqlite::Connection,
    app: &AppHandle,
    plan_id: &str,
    row: &ActionRow,
    cancel: &CancelFlag,
) -> Result<String, String> {
    let root = saf::tree_root_document_uri(&row.document.source).map_err(|e| e.to_string())?;
    let tree = tree_uri_of(&row.document)?;
    match row.action.kind {
        ActionKind::Quarantine
        | ActionKind::QuarantineEmptyFile
        | ActionKind::QuarantineEmptyDirectory => {
            let quarantine =
                ensure_folder(conn, app, plan_id, &root, QUARANTINE_DIR, tree, cancel)?;
            ensure_folder(conn, app, plan_id, &quarantine, plan_id, tree, cancel)
        }
        ActionKind::Organize => {
            let name = row
                .action
                .destination_by_type
                .as_deref()
                .ok_or("Tujuan rapikan tidak diketahui.")?;
            ensure_folder(conn, app, plan_id, &root, name, tree, cancel)
        }
    }
}

#[tauri::command]
pub async fn saf_scan(
    app: AppHandle,
    tree_uri: String,
    parents: Vec<String>,
    organize: bool,
) -> Result<SafPlanPage, String> {
    worker(app, move |app, _, cancel| {
        if parents.is_empty() || parents.len() > 200 {
            return Err("Pilih 1–200 folder sumber.".into());
        }
        scan_policy(app)?;
        let backend = SafBackend(app.clone());
        let sources: Vec<_> = parents
            .iter()
            .map(|parent| saf_source(&tree_uri, parent))
            .collect();
        let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
        let mut catalog = PlanStore::open(&dir.join("saf-scan.db")).map_err(|e| e.to_string())?;
        catalog.set_resource_policy(scan_policy(app)?);
        let reader = GuardedReader::new(app, cancel);
        let scan_reader = reader.clone();
        let tick = Arc::new(Mutex::new(Instant::now()));
        let scan_app = app.clone();
        let scan_tick = tick.clone();
        let progress = ScanProgress {
            on_tick: Some(Box::new(move |done, _| {
                let _ = scan_reader.check();
                emit_progress(&scan_app, &scan_tick, "memindai", done, 0);
            })),
            ..Default::default()
        };
        let counts = catalog
            .scan_roots(&backend, &sources, &progress, cancel)
            .map_err(|e| reader.error(e))?;
        // Empty-only selected scopes are valid; directory rows come from the
        // same shared scan catalog, not a second traversal/plan engine.
        catalog
            .dedupe(&reader, cancel, &|done, total| {
                let _ = reader.check();
                emit_progress(app, &tick, "mencari-duplikat", done, total);
            })
            .map_err(|e| reader.error(e))?;
        let conn = database(app)?;
        saf_catalog::initialize(&conn).map_err(|e| e.to_string())?;
        // SQLite randomness prevents same-second scans from sharing authority.
        let plan_id: String = conn
            .query_row("SELECT lower(hex(randomblob(16)))", [], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        saf_catalog::begin(&conn, &plan_id).map_err(|e| e.to_string())?;
        let mut after = 0;
        loop {
            scan_policy(app)?;
            let page = catalog
                .entries_page(after, PAGE_SIZE)
                .map_err(|e| e.to_string())?;
            if page.items.is_empty() {
                break;
            }
            let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
            for member in page.items {
                if cancel.is_cancelled() {
                    return Err(crate::SCAN_CANCELLED.into());
                }
                after = member.id;
                let empty = member.entry.file.size == 0;
                let hash = match member.hash {
                    Some(hash) => hash,
                    None if organize || empty => {
                        dedupe::full_hash_with_cancellable(&reader, &member.entry.source, cancel)
                            .map_err(|e| reader.error(e))?
                    }
                    None => String::new(),
                };
                let document = snapshot_from_entry(member.entry, hash)?;
                saf_catalog::append(&tx, &plan_id, member.id, document, organize)
                    .map_err(|e| e.to_string())?;
                emit_progress(app, &tick, "menyiapkan-rencana", after as u64, counts.files);
            }
            tx.commit().map_err(|e| e.to_string())?;
        }
        let file_max: i64 = catalog.connection().query_row(
            "SELECT coalesce(max(id),0) FROM scan_entries", [], |r| r.get(0)
        ).map_err(|e| e.to_string())?;
        let mut directory_after = 0;
        loop {
            let rows: Vec<(i64,String)> = catalog.connection().prepare_cached(
                "SELECT id,source FROM scan_dirs WHERE id>?1 ORDER BY id LIMIT 128"
            ).map_err(|e|e.to_string())?.query_map([directory_after],|r|Ok((r.get(0)?,r.get(1)?)))
                .map_err(|e|e.to_string())?.collect::<rusqlite::Result<_>>().map_err(|e|e.to_string())?;
            if rows.is_empty() { break; }
            for (directory_id,source) in rows {
                directory_after = directory_id;
                if cancel.is_cancelled() { return Err(crate::SCAN_CANCELLED.into()); }
                let source: SourceId = serde_json::from_str(&source).map_err(|e|e.to_string())?;
                let index = file_max.checked_add(directory_id).ok_or("Terlalu banyak dokumen.")?;
                let info = backend.metadata(&source).map_err(|e|e.to_string())?;
                let mut document = snapshot_from_entry(info, String::new())?;
                // Never target the granted root, even if it was selected as a
                // child scope. Unsupported directories stay outside the plan.
                if saf::tree_root_document_uri(&source).map_err(|e|e.to_string())? == source_uri(&source)? {
                    continue;
                }
                let result = (|| {
                    saf_catalog::directory_candidate(&conn,&plan_id,index,&document).map_err(|e|e.to_string())?;
                    let mut has_children = false;
                    for child in backend.list(ListingRoot::Directory(&source),cancel).map_err(|e|e.to_string())? {
                        let child = child.map_err(|e|e.to_string())?;
                        has_children = true;
                        // Listing is unfiltered. Hidden or unselected children
                        // have no selected indexed row and block the folder.
                        saf_catalog::directory_child(&conn,&plan_id,index,&child.source).map_err(|e|e.to_string())?;
                    }
                    document.empty_directory = !has_children;
                    // Persist the true scan-time proof (false for cascades).
                    conn.execute("UPDATE saf_directory_candidates SET document=?1 WHERE plan_id=?2 AND idx=?3",
                        rusqlite::params![serde_json::to_string(&document).map_err(|e|e.to_string())?,plan_id,index]).map_err(|e|e.to_string())?;
                    Ok::<_,String>(())
                })();
                if result.is_err() {
                    saf_catalog::discard_directory(&conn,&plan_id,index).map_err(|e|e.to_string())?;
                    if cancel.is_cancelled() { return Err(crate::SCAN_CANCELLED.into()); }
                }
            }
        }
        saf_catalog::finish(&conn, &plan_id).map_err(|e| e.to_string())?;
        saf_catalog::page(&conn, &plan_id, 1, 0).map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
pub async fn saf_plan_page(
    app: AppHandle,
    plan_id: String,
    revision: u64,
    after: Option<i64>,
) -> Result<SafPlanPage, String> {
    worker(app, move |app, _, _| {
        let conn = database(app)?;
        saf_catalog::initialize(&conn).map_err(|e| e.to_string())?;
        saf_catalog::page(&conn, &plan_id, revision, after.unwrap_or(0)).map_err(|e| e.to_string())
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
    after: Option<i64>,
) -> Result<SafPlanPage, String> {
    worker(app, move |app, _, cancel| {
        let conn = database(app)?;
        saf_catalog::initialize(&conn).map_err(|e| e.to_string())?;
        let original = saf_catalog::document(&conn, &plan_id, revision, action_index)
            .map_err(|e| e.to_string())?;
        let snapshot = if selected
            && original.hash.is_empty()
            && original.mime_type != "vnd.android.document/directory"
        {
            Some(inspect_document(
                app,
                tree_uri_of(&original)?,
                uri_of(&original)?,
                cancel,
            )?)
        } else {
            None
        };
        let revision = saf_catalog::set_selection(
            &conn,
            &plan_id,
            revision,
            action_index,
            selected,
            snapshot.as_ref(),
        )
        .map_err(|e| e.to_string())?;
        saf_catalog::page(&conn, &plan_id, revision, after.unwrap_or(0)).map_err(|e| e.to_string())
    })
    .await
}

fn fresh_keeper(
    conn: &rusqlite::Connection,
    app: &AppHandle,
    id: &str,
    revision: u64,
    index: usize,
    cancel: &CancelFlag,
) -> Result<Option<Document>, String> {
    let mut after = 0;
    loop {
        let page = saf_catalog::keepers_page(conn, id, revision, index, after)
            .map_err(|e| e.to_string())?;
        if page.items.is_empty() {
            return Ok(None);
        }
        for (cursor, expected) in page.items {
            after = cursor;
            if cancel.is_cancelled() {
                return Err(crate::SCAN_CANCELLED.into());
            }
            if let Ok(current) =
                inspect_document(app, tree_uri_of(&expected)?, uri_of(&expected)?, cancel)
            {
                if saf::verify_snapshot(&expected, &current).is_ok() {
                    return Ok(Some(current));
                }
            }
        }
    }
}

#[tauri::command]
pub async fn saf_apply(
    app: AppHandle,
    plan_id: String,
    revision: u64,
    confirmed_large_batch: bool,
) -> Result<Page<MoveRecord>, String> {
    worker(app, move |app, _, cancel| {
        let conn = database(app)?;
        saf_catalog::initialize(&conn).map_err(|e|e.to_string())?;
        let summary=saf_catalog::page(&conn,&plan_id,revision,0).map_err(|e|e.to_string())?;
        if tidyr_core::plan::batch_needs_confirmation(summary.quarantine_count,summary.selected_bytes) && !confirmed_large_batch {
            return Err("large-batch-confirmation-required".into());
        }
        drop(summary);
        if cancel.is_cancelled() { return Err(crate::SCAN_CANCELLED.into()); }
        saf_catalog::freeze(&conn,&plan_id,revision).map_err(|e|e.to_string())?;
        // Keep reviewed originals at their scanned identities until every
        // quarantine has a freshly verified retained copy.
        for kind in [ActionKind::Quarantine,ActionKind::QuarantineEmptyFile,ActionKind::Organize,ActionKind::QuarantineEmptyDirectory] {
            let mut after=0;
            loop {
                let page=saf_catalog::selected_page(&conn,&plan_id,revision,if kind==ActionKind::QuarantineEmptyDirectory {0} else {after},kind).map_err(|e|e.to_string())?;
                if page.items.is_empty() { break; }
                for row in page.items {
                    if cancel.is_cancelled() { return Err(crate::SCAN_CANCELLED.into()); }
                    after=row.index as i64;
                    let target=action_destination(&conn,app,&plan_id,&row,cancel)?;
                    let planned=&row.document;
                    let current=inspect_document(app,tree_uri_of(planned)?,uri_of(planned)?,cancel)?;
                    let now=tidyr_core::quarantine::now_secs();
                    let record=if kind==ActionKind::QuarantineEmptyDirectory {
                        saf_catalog::prepare_directory_move(&conn,&plan_id,revision,row.index,&target,&current,now)
                    } else {
                        saf_catalog::prepare_move(&conn,&plan_id,revision,row.index,&target,now)
                    }.map_err(|e|e.to_string())?;
                    let vacant=child_named(app,tree_uri_of(planned)?,&target,&current.display_name,cancel)?.is_none();
                    if !vacant {
                        saf::mark_unknown(&conn,record.id).map_err(|e|e.to_string())?;
                        return Err(format!("Nama {} sudah ada di folder tujuan; tidak ada berkas yang ditimpa.",current.display_name));
                    }
                    let keeper=if kind==ActionKind::Quarantine {fresh_keeper(&conn,app,&plan_id,revision,row.index,cancel)?} else {None};
                    saf::mark_moving(&conn,record.id,&current,true,keeper.as_ref()).map_err(|e|e.to_string())?;
                    if cancel.is_cancelled() { return Err(crate::SCAN_CANCELLED.into()); }
                    let backend=SafBackend(app.clone());
                    let source_parent=saf_source(tree_uri_of(planned)?,&current.parent_uri);
                    let destination=BackendDestination {parent:saf_source(tree_uri_of(planned)?,&target),name:current.display_name.clone()};
                    let source=MutationSource {id:&current.source,parent:Some(&source_parent)};
                    let moved=if kind.is_quarantine() {
                        backend.quarantine(&[source],QuarantineTarget::Managed(&destination),cancel).and_then(|receipt|match receipt {
                            QuarantineReceipt::Moved(source)=>Ok(source),
                            QuarantineReceipt::Consent{..}=>Err(std::io::Error::other("unexpected system consent receipt")),
                        })
                    } else { backend.move_entry(source,&destination,cancel) };
                    let moved=match moved {
                        Ok(value)=>value,
                        Err(error)=>{
                            saf::mark_unknown(&conn,record.id).map_err(|e|e.to_string())?;
                            return Err(format!("Hasil pemindahan tidak diketahui; periksa riwayat sebelum mencoba lagi. {error}"));
                        }
                    };
                    let actual=inspect_document(app,tree_uri_of(planned)?,source_uri(&moved)?,&CancelFlag::new())?;
                    saf::mark_moved(&conn,record.id,&actual,tidyr_core::quarantine::now_secs()).map_err(|e|e.to_string())?;
                }
            }
        }
        saf::operations_page(&conn,0,true,None).map_err(|e|e.to_string())
    }).await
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
            tree,
            &record.original.parent_uri,
            &record.original.display_name,
            cancel,
        )?
        .is_none();
        if !vacant {
            return Err("Nama asli sudah dipakai; pemulihan tidak menimpa berkas.".into());
        }
        saf::prepare_restore(&conn, operation_id, &current, true).map_err(|e| e.to_string())?;
        if cancel.is_cancelled() {
            return Err(crate::SCAN_CANCELLED.into());
        }
        let source_parent = saf_source(tree, &actual.parent_uri);
        let destination = BackendDestination {
            parent: saf_source(tree, &record.original.parent_uri),
            name: record.original.display_name.clone(),
        };
        let moved = SafBackend(app.clone()).restore(
            &[MutationSource {
                id: &current.source,
                parent: Some(&source_parent),
            }],
            QuarantineTarget::Managed(&destination),
            cancel,
        );
        let moved = match moved {
            Ok(QuarantineReceipt::Moved(source)) => source,
            Ok(QuarantineReceipt::Consent { .. }) => {
                return Err("Hasil pemulihan SAF tidak valid.".into())
            }
            Err(error) => {
                let _ = saf::mark_unknown(&conn, operation_id);
                return Err(format!(
                    "Hasil pemulihan tidak diketahui; periksa riwayat sebelum mencoba lagi. {error}"
                ));
            }
        };
        let restored = inspect_document(app, tree, source_uri(&moved)?, &CancelFlag::new())?;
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
        let root = saf_source(
            tree_uri_of(&candidate.original)?,
            &candidate.target_parent_uri,
        );
        let result = SafBackend(app.clone()).purge(&actual.source, &root, cancel);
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
pub async fn saf_operations(
    app: AppHandle,
    before: Option<i64>,
) -> Result<Page<MoveRecord>, String> {
    worker(app, move |app, _, cancel| {
        let conn = database(app)?;
        saf::init_schema(&conn).map_err(|e| e.to_string())?;
        let records = saf::operations_page(&conn, before.unwrap_or(0), true, None)
            .map_err(|e| e.to_string())?;
        for record in &records.items {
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
        saf::operations_page(&conn, before.unwrap_or(0), true, None).map_err(|e| e.to_string())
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
    match child_named(app, tree, parent, name, cancel)? {
        Some(info) => inspect_document(app, tree, source_uri(&info.source)?, cancel).map(Some),
        None => Ok(None),
    }
}
