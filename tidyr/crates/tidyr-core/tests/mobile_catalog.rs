use rusqlite::params;
use tidyr_core::backend::{BackendEntry, EntryKind};
use tidyr_core::catalog::PlanStore;
use tidyr_core::mobile::{self, CleanupRules, MediaState};
use tidyr_core::mobile_catalog::MediaCatalog;
use tidyr_core::scan::{CancelFlag, FileEntry};
use tidyr_core::source::SourceId;

fn fixture(store: &PlanStore, count: i64) {
    let conn = store.connection();
    conn.execute(
        "INSERT INTO scan_state(id,root,phase) VALUES(1,'\"\"','deduped')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO scan_groups(id,hash,size,count) VALUES('dup-1',?1,10,?2)",
        params!["a".repeat(64), count],
    )
    .unwrap();
    for id in 1..=count {
        let source = SourceId::MediaStore {
            uri: format!("content://media/external/video/media/{id}"),
            media_id: id,
        };
        let file = FileEntry {
            path: format!("Movies/{id}.mp4").into(),
            size: 10,
            mtime: 10,
            is_readonly: false,
            file_id: None,
        };
        let entry = BackendEntry {
            source: source.clone(),
            file: file.clone(),
            kind: EntryKind::File,
            parent: None,
            hidden: false,
            mime_type: "video/mp4".into(),
            flags: 0,
            created_at: None,
            relative_path: "Movies/".into(),
            favorite: Some(id == count),
            generation: None,
            provider_version: Some("v1".into()),
        };
        conn.execute("INSERT INTO scan_entries(id,source_key,source,path,file,size,mtime,alias,backend,full_hash,group_id) VALUES(?1,?2,?3,?4,?5,10,10,?2,?6,?7,'dup-1')",params![id,source.key(),serde_json::to_string(&source).unwrap(),file.path.to_string_lossy(),serde_json::to_string(&file).unwrap(),serde_json::to_string(&entry).unwrap(),"a".repeat(64)]).unwrap();
    }
}

#[test]
fn enormous_group_keeps_last_page_favorite_visible_and_selection_durable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("catalog.db");
    let store = PlanStore::open(&path).unwrap();
    fixture(&store, 300);
    let catalog = MediaCatalog::new(&store).unwrap();
    let id = catalog
        .build(CleanupRules::default(), 4_000_000, &CancelFlag::new())
        .unwrap();
    catalog.finish().unwrap();
    let first = catalog.page(&id, 1, 0, Some("duplikat")).unwrap();
    assert!(first.items.len() <= 128);
    assert_eq!(first.item_ids[first.groups[0].keeper], 300);
    assert_eq!(first.totals.selected, 299);
    assert!(first.next_cursor.is_some());
    catalog.select(&id, 1, &first.actions[0].id, false).unwrap();
    drop(store);
    let store = PlanStore::open(&path).unwrap();
    let catalog = MediaCatalog::new(&store).unwrap();
    assert_eq!(catalog.descriptor().unwrap(), Some((id.clone(), 2)));
    let page = catalog.page(&id, 2, 0, Some("duplikat")).unwrap();
    assert!(!page.actions[0].enabled);
    assert_eq!(page.totals.selected, 298);
    assert!(catalog.page(&id, 1, 0, None).is_err());
    assert!(catalog
        .select("stale-id", 2, &page.actions[0].id, true)
        .is_err());
    catalog.select_all(&id, 2, "duplikat", false).unwrap();
    let page = catalog.page(&id, 3, 0, Some("duplikat")).unwrap();
    assert_eq!(page.totals.selected, 0);
    let next = catalog
        .page(&id, 3, page.next_cursor.unwrap(), Some("duplikat"))
        .unwrap();
    assert!(next.actions.iter().all(|a| !a.enabled));
    let previous = catalog
        .page(&id, 3, next.previous_cursor.unwrap(), Some("duplikat"))
        .unwrap();
    assert_eq!(previous.after, 0);
    let chosen = next.item_ids[next.actions[0].index];
    catalog.keeper(&id, 3, "dup-1", chosen).unwrap();
    let changed = catalog.page(&id, 4, next.after, Some("duplikat")).unwrap();
    assert_eq!(changed.item_ids[changed.groups[0].keeper], chosen);
    assert!(changed
        .actions
        .iter()
        .all(|a| changed.item_ids[a.index] != chosen));
    assert!(catalog.keeper(&id, 4, "dup-1", 301).is_err());
}

#[test]
fn operation_pages_preserve_all_rows_and_denied_consent_is_not_success() {
    let dir = tempfile::tempdir().unwrap();
    let store = PlanStore::open(&dir.path().join("catalog.db")).unwrap();
    fixture(&store, 300);
    let catalog = MediaCatalog::new(&store).unwrap();
    let id = catalog
        .build(CleanupRules::default(), 4_000_000, &CancelFlag::new())
        .unwrap();
    catalog.finish().unwrap();
    let mut journal = rusqlite::Connection::open_in_memory().unwrap();
    mobile::initialize_operations(&journal).unwrap();
    let operation = catalog.prepare_operation(&mut journal, &id, 1).unwrap();
    let first = mobile::get_operation(&journal, &operation).unwrap();
    assert_eq!(first.total_items, 299);
    assert_eq!(first.items.len(), 128);
    let ids: Vec<_> = first.items.iter().map(|i| i.id).collect();
    mobile::awaiting_consent(&mut journal, &operation, &ids, false).unwrap();
    let observations: Vec<_> = first
        .items
        .iter()
        .map(|i| MediaState {
            uri: match &i.item.source {
                SourceId::MediaStore { uri, .. } => uri.clone(),
                _ => unreachable!(),
            },
            state: "active".into(),
            size: Some(10),
            mtime: Some(10),
            generation: None,
            expires_at: None,
            provider_version: Some("v1".into()),
        })
        .collect();
    let reconciled = mobile::reconcile(&mut journal, &operation, &observations).unwrap();
    assert_ne!(reconciled.state, "done");
    assert!(reconciled.items.iter().all(|i| i.state == "not_applied"));
    let mut seen = 0;
    let mut after = 0;
    loop {
        let page = mobile::operation_page(&journal, &operation, after, 128).unwrap();
        seen += page.items.len();
        match page.next_cursor {
            Some(next) => after = next,
            None => break,
        }
    }
    assert_eq!(seen, 299);
}

#[test]
fn history_pages_expose_every_operation_without_retaining_all_items() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    mobile::initialize_operations(&conn).unwrap();
    for id in 0..35 {
        conn.execute(
            "INSERT INTO mobile_operations VALUES(?1,?2,'prepared')",
            params![format!("operation-{id}"), id],
        )
        .unwrap();
    }
    let first = mobile::operations_page(&conn, None).unwrap();
    assert_eq!(first.items.len(), 16);
    let second = mobile::operations_page(&conn, first.next_cursor.as_deref()).unwrap();
    assert_eq!(second.items.len(), 16);
    let previous = mobile::operations_page(&conn, second.previous_cursor.as_deref()).unwrap();
    assert_eq!(previous.items[0].id, first.items[0].id);
    let last = mobile::operations_page(&conn, second.next_cursor.as_deref()).unwrap();
    assert_eq!(last.items.len(), 3);
    assert!(last.next_cursor.is_none());
}

#[test]
fn redacted_photo_groups_remain_unselected_and_cancellation_never_publishes_plan() {
    let dir = tempfile::tempdir().unwrap();
    let store = PlanStore::open(&dir.path().join("catalog.db")).unwrap();
    fixture(&store, 130);
    store
        .connection()
        .execute(
            "UPDATE scan_entries SET backend=json_set(backend,'$.mime_type','image/jpeg')",
            [],
        )
        .unwrap();
    let catalog = MediaCatalog::new(&store).unwrap();
    let id = catalog
        .build(CleanupRules::default(), 4_000_000, &CancelFlag::new())
        .unwrap();
    catalog.finish().unwrap();
    let page = catalog.page(&id, 1, 0, Some("saran")).unwrap();
    assert_eq!(page.totals.selected, 0);
    assert_eq!(page.totals.actions, 129);
    assert!(!page.groups[0].exact);
    assert_eq!(page.item_ids[page.groups[0].keeper], 130);
    assert!(page.actions.iter().all(|action| !action.enabled));
    catalog.invalidate().unwrap();
    let cancel = CancelFlag::new();
    cancel.cancel();
    assert!(catalog
        .build(CleanupRules::default(), 4_000_000, &cancel)
        .is_err());
    assert!(catalog.descriptor().unwrap().is_none());
}
