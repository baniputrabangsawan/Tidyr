use rusqlite::Connection;
use tidyr_core::saf::{self, ActionKind, Document, OperationState};
use tidyr_core::saf_catalog;
use tidyr_core::source::SourceId;

const AUTHORITY: &str = "content://com.android.externalstorage.documents";

fn uri(id: &str) -> String {
    format!("{AUTHORITY}/tree/primary%3ADownload/document/primary%3ADownload%2F{id}")
}

fn document(index: usize) -> Document {
    Document {
        source: SourceId::Saf {
            uri: uri(&format!("file-{index}.txt")),
            tree_uri: format!("{AUTHORITY}/tree/primary%3ADownload"),
        },
        parent_uri: format!("{AUTHORITY}/tree/primary%3ADownload/document/primary%3ADownload"),
        display_name: format!("file-{index}.txt"),
        mime_type: "text/plain".into(),
        size: 32,
        mtime: 10,
        flags: saf::FLAG_SUPPORTS_MOVE,
        hash: blake3::hash(b"identical original payload")
            .to_hex()
            .to_string(),
        empty_directory: false,
    }
}

fn populate(conn: &Connection) {
    saf_catalog::begin(conn, "reviewed").unwrap();
    for index in 1..=260 {
        saf_catalog::append(conn, "reviewed", index as i64, document(index), false).unwrap();
    }
    saf_catalog::finish(conn, "reviewed").unwrap();
}

fn quarantine(conn: &Connection) -> String {
    let root = document(1).parent_uri;
    let quarantine = uri(".Tidyr-quarantine");
    let target = uri(".Tidyr-quarantine%2Freviewed");
    let root_intent =
        saf::record_folder_intent(conn, "reviewed", &root, ".Tidyr-quarantine").unwrap();
    saf::complete_folder_intent(conn, root_intent, &quarantine).unwrap();
    let session_intent =
        saf::record_folder_intent(conn, "reviewed", &quarantine, "reviewed").unwrap();
    saf::complete_folder_intent(conn, session_intent, &target).unwrap();
    target
}

#[test]
fn late_page_uses_global_retained_keeper_and_stable_selection_identity() {
    let conn = Connection::open_in_memory().unwrap();
    populate(&conn);
    let first = saf_catalog::page(&conn, "reviewed", 1, 0).unwrap();
    let cursor = first.next.unwrap();
    let second = saf_catalog::page(&conn, "reviewed", 1, cursor).unwrap();
    assert_eq!(first.files_found, 260);
    assert_eq!(first.selected_count, 259);
    assert_eq!(second.actions[0].index, 129);
    assert!(!second
        .documents
        .iter()
        .any(|d| d.source == document(1).source));
    let revision = saf_catalog::set_selection(&conn, "reviewed", 1, 129, false, None).unwrap();
    assert!(saf_catalog::set_selection(&conn, "reviewed", 1, 130, false, None).is_err());
    let second = saf_catalog::page(&conn, "reviewed", revision, cursor).unwrap();
    assert!(!second.actions[0].selected);
    assert_eq!(second.selected_count, 258);
    saf_catalog::freeze(&conn, "reviewed", revision).unwrap();
    let keepers = saf_catalog::keepers_page(&conn, "reviewed", revision, 260, 0).unwrap();
    assert_eq!(
        keepers.items.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        vec![1, 129]
    );
    let target = quarantine(&conn);
    let record = saf_catalog::prepare_move(&conn, "reviewed", revision, 260, &target, 20).unwrap();
    assert_eq!(record.action_index, 260);
    assert_eq!(record.original, document(260));
    // A selected duplicate is not a keeper even when byte-identical.
    assert!(
        saf::mark_moving(&conn, record.id, &document(260), true, Some(&document(200))).is_err()
    );
    saf::mark_moving(&conn, record.id, &document(260), true, Some(&document(1))).unwrap();
    assert_eq!(
        saf::load_operation(&conn, record.id).unwrap().state,
        OperationState::Moving
    );
    // Traversal covers all selected snapshots once, across several bounded pages.
    let mut after = 0;
    let mut identities = std::collections::HashSet::new();
    loop {
        let page =
            saf_catalog::selected_page(&conn, "reviewed", revision, after, ActionKind::Quarantine)
                .unwrap();
        assert!(page.items.len() <= 128);
        if page.items.is_empty() {
            break;
        }
        for row in page.items {
            after = row.index as i64;
            assert!(identities.insert(row.index));
            assert_eq!(row.document, document(row.index));
        }
    }
    assert_eq!(identities.len(), 258);
    assert!(!identities.contains(&129));
    assert!(identities.contains(&260));
}

#[test]
fn reopen_preserves_full_review_and_unknown_move_cannot_be_replayed() {
    let fixture = tempfile::tempdir().unwrap();
    let path = fixture.path().join("journal.db");
    let operation_id;
    {
        let conn = Connection::open(&path).unwrap();
        populate(&conn);
        saf_catalog::freeze(&conn, "reviewed", 1).unwrap();
        // Every selected original is durable even before any operation exists.
        let persisted: i64 = conn
            .query_row("SELECT count(*) FROM saf_reviewed_rows", [], |r| r.get(0))
            .unwrap();
        assert_eq!(persisted, 259);
        let target = quarantine(&conn);
        let record = saf_catalog::prepare_move(&conn, "reviewed", 1, 260, &target, 20).unwrap();
        operation_id = record.id;
        saf::mark_moving(&conn, record.id, &document(260), true, Some(&document(1))).unwrap();
    }
    let conn = Connection::open(&path).unwrap();
    saf_catalog::initialize(&conn).unwrap();
    let record = saf::load_operation(&conn, operation_id).unwrap();
    assert_eq!(record.original.source, document(260).source);
    assert_eq!(record.action_index, 260);
    assert!(saf_catalog::freeze(&conn, "reviewed", 1).is_err());
    assert!(saf_catalog::set_selection(&conn, "reviewed", 1, 260, false, None).is_err());
    saf::mark_unknown(&conn, operation_id).unwrap();
    assert!(saf::mark_moving(
        &conn,
        operation_id,
        &document(260),
        true,
        Some(&document(1))
    )
    .is_err());
    assert!(
        saf_catalog::prepare_move(&conn, "reviewed", 1, 260, &record.target_parent_uri, 21)
            .is_err()
    );
    // Reconciliation observes the moved identity but performs no native move.
    let mut actual = document(260);
    actual.source = SourceId::Saf {
        uri: uri(".Tidyr-quarantine%2Freviewed%2Ffile-260.txt"),
        tree_uri: format!("{AUTHORITY}/tree/primary%3ADownload"),
    };
    actual.parent_uri = record.target_parent_uri;
    let recovered = saf::reconcile_operation(&conn, operation_id, None, Some(&actual), 30).unwrap();
    assert_eq!(recovered.state, OperationState::Moved);
    assert_eq!(recovered.actual_destination, Some(actual));
    assert_eq!(recovered.original, document(260));
    let page = saf::operations_page(&conn, 0, true, None).unwrap();
    assert_eq!(page.items[0].id, operation_id);
    assert_eq!(page.items[0].original, document(260));
}

#[test]
fn metadata_only_suggestion_requires_matching_full_snapshot_when_selected() {
    let conn = Connection::open_in_memory().unwrap();
    saf_catalog::begin(&conn, "metadata").unwrap();
    let mut metadata = document(1);
    metadata.hash.clear();
    saf_catalog::append(&conn, "metadata", 1, metadata, false).unwrap();
    saf_catalog::finish(&conn, "metadata").unwrap();
    assert_eq!(
        saf_catalog::page(&conn, "metadata", 1, 0)
            .unwrap()
            .selected_count,
        0
    );
    assert!(saf_catalog::set_selection(&conn, "metadata", 1, 1, true, None).is_err());
    let mut changed = document(1);
    changed.mtime += 1;
    assert!(saf_catalog::set_selection(&conn, "metadata", 1, 1, true, Some(&changed)).is_err());
    let current = document(1);
    let revision =
        saf_catalog::set_selection(&conn, "metadata", 1, 1, true, Some(&current)).unwrap();
    saf_catalog::freeze(&conn, "metadata", revision).unwrap();
    let selected =
        saf_catalog::selected_page(&conn, "metadata", revision, 0, ActionKind::Organize).unwrap();
    assert_eq!(selected.items[0].document, current);
}

#[test]
fn folder_mutation_requires_frozen_review_in_the_same_granted_tree() {
    let conn = Connection::open_in_memory().unwrap();
    saf_catalog::begin(&conn, "reviewed").unwrap();
    let original = document(1);
    saf_catalog::append(&conn, "reviewed", 1, original.clone(), false).unwrap();
    assert!(saf::record_folder_intent(&conn, "reviewed", &original.parent_uri, "Folder").is_err());
    saf_catalog::finish(&conn, "reviewed").unwrap();
    assert!(saf::record_folder_intent(&conn, "reviewed", &original.parent_uri, "Folder").is_err());
    saf_catalog::freeze(&conn, "reviewed", 1).unwrap();
    let other = original
        .parent_uri
        .replace("primary%3ADownload", "primary%3AOther");
    assert!(saf::record_folder_intent(&conn, "reviewed", &other, "Folder").is_err());
    saf::record_folder_intent(&conn, "reviewed", &original.parent_uri, "Folder").unwrap();
}
