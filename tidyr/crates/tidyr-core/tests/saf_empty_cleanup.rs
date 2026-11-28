use rusqlite::Connection;
use tidyr_core::saf::{self, ActionKind, Document, OperationState};
use tidyr_core::saf_catalog;
use tidyr_core::source::SourceId;

const TREE: &str = "content://com.android.externalstorage.documents/tree/primary%3ATest";
const DIRECTORY: &str = "vnd.android.document/directory";

fn uri(path: &str) -> String {
    let suffix = if path.is_empty() {
        String::new()
    } else {
        format!("%2F{}", path.replace('/', "%2F"))
    };
    format!("{TREE}/document/primary%3ATest{suffix}")
}

fn source(path: &str) -> SourceId {
    SourceId::Saf {
        uri: uri(path),
        tree_uri: TREE.into(),
    }
}

fn file(path: &str) -> Document {
    let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
    Document {
        source: source(path),
        parent_uri: uri(parent),
        display_name: name.into(),
        mime_type: "text/plain".into(),
        size: 0,
        mtime: 10,
        flags: saf::FLAG_SUPPORTS_MOVE,
        hash: blake3::hash(b"").to_hex().to_string(),
        empty_directory: false,
    }
}

fn directory(path: &str, empty: bool) -> Document {
    let mut document = file(path);
    document.mime_type = DIRECTORY.into();
    document.hash.clear();
    document.empty_directory = empty;
    document
}

fn target(conn: &Connection) -> String {
    let first = saf::record_folder_intent(conn, "empty", &uri(""), ".Tidyr-quarantine").unwrap();
    saf::complete_folder_intent(conn, first, &uri(".Tidyr-quarantine")).unwrap();
    let next =
        saf::record_folder_intent(conn, "empty", &uri(".Tidyr-quarantine"), "empty").unwrap();
    let target = uri(".Tidyr-quarantine/empty");
    saf::complete_folder_intent(conn, next, &target).unwrap();
    target
}

fn moved(document: &Document) -> Document {
    let mut actual = document.clone();
    actual.source = source(&format!(
        ".Tidyr-quarantine/empty/{}",
        document.display_name
    ));
    actual.parent_uri = uri(".Tidyr-quarantine/empty");
    actual.mtime += 1;
    actual
}

fn complete_file(conn: &Connection, index: usize, original: &Document, target: &str) {
    let operation = saf_catalog::prepare_move(conn, "empty", 1, index, target, 20).unwrap();
    saf::mark_moving(conn, operation.id, original, true, None).unwrap();
    saf::mark_moved(conn, operation.id, &moved(original), 21).unwrap();
}

#[test]
fn zero_byte_documents_need_no_duplicate_keeper_and_remain_reversible() {
    let conn = Connection::open_in_memory().unwrap();
    saf_catalog::begin(&conn, "empty").unwrap();
    let original = file("empty.txt");
    saf_catalog::append(&conn, "empty", 1, original.clone(), false).unwrap();
    saf_catalog::finish(&conn, "empty").unwrap();
    let page = saf_catalog::page(&conn, "empty", 1, 0).unwrap();
    assert_eq!(page.actions[0].kind, ActionKind::QuarantineEmptyFile);
    assert_eq!(
        (page.empty_files, page.selected_count, page.selected_bytes),
        (1, 1, 0)
    );
    saf_catalog::freeze(&conn, "empty", 1).unwrap();
    let target = target(&conn);
    let operation = saf_catalog::prepare_move(&conn, "empty", 1, 1, &target, 20).unwrap();
    assert!(saf::mark_moving(&conn, operation.id, &original, false, None).is_err());
    saf::mark_moving(&conn, operation.id, &original, true, None).unwrap();
    let actual = moved(&original);
    saf::mark_moved(&conn, operation.id, &actual, 21).unwrap();
    assert!(saf::purge_candidate(&conn, operation.id, 21 + 30 * 86_400 - 1, 30).is_err());
    assert!(saf::prepare_restore(&conn, operation.id, &actual, false).is_err());
    saf::prepare_restore(&conn, operation.id, &actual, true).unwrap();
    saf::mark_restored(&conn, operation.id, &original).unwrap();
    assert_eq!(
        saf::load_operation(&conn, operation.id).unwrap().state,
        OperationState::Restored
    );
}

#[test]
fn directory_proof_is_not_a_hash_and_is_required_for_move_restore_and_purge() {
    let conn = Connection::open_in_memory().unwrap();
    saf_catalog::begin(&conn, "empty").unwrap();
    let original = directory("folder", true);
    saf_catalog::directory_candidate(&conn, "empty", 1, &original).unwrap();
    saf_catalog::finish(&conn, "empty").unwrap();
    saf_catalog::freeze(&conn, "empty", 1).unwrap();
    let target = target(&conn);
    let operation =
        saf_catalog::prepare_directory_move(&conn, "empty", 1, 1, &target, &original, 20).unwrap();
    let saved = saf::load_operation(&conn, operation.id).unwrap();
    assert!(saved.original.empty_directory);
    assert!(saved.original.hash.is_empty());
    assert_eq!(saved.kind, ActionKind::QuarantineEmptyDirectory);
    let mut unproven = original.clone();
    unproven.empty_directory = false;
    assert!(saf::mark_moving(&conn, operation.id, &unproven, true, None).is_err());
    let mut fake_hash = original.clone();
    fake_hash.hash = blake3::hash(b"").to_hex().to_string();
    assert!(saf::mark_moving(&conn, operation.id, &fake_hash, true, None).is_err());
    saf::mark_moving(&conn, operation.id, &original, true, None).unwrap();
    let actual = moved(&original);
    saf::mark_moved(&conn, operation.id, &actual, 21).unwrap();
    let mut changed = actual.clone();
    changed.empty_directory = false;
    let expiry = 21 + 30 * 86_400;
    assert!(saf::prepare_restore(&conn, operation.id, &changed, true).is_err());
    assert!(saf::prepare_purge(&conn, operation.id, &changed, expiry, 30).is_err());
    assert!(saf::purge_candidate(&conn, operation.id, expiry, 29).is_err());
    saf::prepare_purge(&conn, operation.id, &actual, expiry, 30).unwrap();
    saf::mark_purged(&conn, operation.id, expiry).unwrap();
    assert_eq!(
        saf::load_operation(&conn, operation.id).unwrap().state,
        OperationState::Purged
    );
}

#[test]
fn cascading_directory_order_depends_on_verified_children_not_row_order() {
    let conn = Connection::open_in_memory().unwrap();
    saf_catalog::begin(&conn, "empty").unwrap();
    let original = file("parent/child/empty.txt");
    saf_catalog::append(&conn, "empty", 1, original.clone(), false).unwrap();
    let parent = directory("parent", false);
    let child = directory("parent/child", false);
    // Deliberately give the parent the earlier stable selection ID.
    saf_catalog::directory_candidate(&conn, "empty", 10, &parent).unwrap();
    saf_catalog::directory_child(&conn, "empty", 10, &child.source).unwrap();
    saf_catalog::directory_candidate(&conn, "empty", 20, &child).unwrap();
    saf_catalog::directory_child(&conn, "empty", 20, &original.source).unwrap();
    saf_catalog::finish(&conn, "empty").unwrap();
    let page = saf_catalog::page(&conn, "empty", 1, 0).unwrap();
    assert_eq!(
        (
            page.files_found,
            page.empty_files,
            page.empty_directories,
            page.selected_count
        ),
        (1, 1, 2, 3)
    );
    assert!(!page.documents[1].empty_directory);
    saf_catalog::freeze(&conn, "empty", 1).unwrap();
    let target = target(&conn);
    assert!(
        saf_catalog::selected_page(&conn, "empty", 1, 0, ActionKind::QuarantineEmptyDirectory)
            .unwrap()
            .items
            .is_empty()
    );
    let mut fresh_child = child.clone();
    fresh_child.empty_directory = true;
    fresh_child.mtime = 30;
    assert!(
        saf_catalog::prepare_directory_move(&conn, "empty", 1, 20, &target, &fresh_child, 30)
            .is_err()
    );
    complete_file(&conn, 1, &original, &target);
    let ready =
        saf_catalog::selected_page(&conn, "empty", 1, 0, ActionKind::QuarantineEmptyDirectory)
            .unwrap();
    assert_eq!(
        ready.items.iter().map(|r| r.index).collect::<Vec<_>>(),
        vec![20]
    );
    let operation =
        saf_catalog::prepare_directory_move(&conn, "empty", 1, 20, &target, &fresh_child, 30)
            .unwrap();
    assert_eq!(operation.original, fresh_child);
    saf::mark_moving(&conn, operation.id, &fresh_child, true, None).unwrap();
    saf::mark_moved(&conn, operation.id, &moved(&fresh_child), 31).unwrap();
    let ready =
        saf_catalog::selected_page(&conn, "empty", 1, 0, ActionKind::QuarantineEmptyDirectory)
            .unwrap();
    assert_eq!(
        ready.items.iter().map(|r| r.index).collect::<Vec<_>>(),
        vec![10]
    );
    let mut fresh_parent = parent.clone();
    fresh_parent.empty_directory = true;
    fresh_parent.mtime = 40;
    let operation =
        saf_catalog::prepare_directory_move(&conn, "empty", 1, 10, &target, &fresh_parent, 40)
            .unwrap();
    saf::mark_moving(&conn, operation.id, &fresh_parent, true, None).unwrap();
    saf::mark_moved(&conn, operation.id, &moved(&fresh_parent), 41).unwrap();
    assert!(
        saf_catalog::selected_page(&conn, "empty", 1, 0, ActionKind::QuarantineEmptyDirectory)
            .unwrap()
            .items
            .is_empty()
    );
}

#[test]
fn hidden_missing_unselected_and_unreadable_descendants_block_ancestors() {
    let conn = Connection::open_in_memory().unwrap();
    saf_catalog::begin(&conn, "empty").unwrap();
    let original = file("cascade/empty.txt");
    saf_catalog::append(&conn, "empty", 1, original.clone(), false).unwrap();
    saf_catalog::directory_candidate(&conn, "empty", 10, &directory("cascade", false)).unwrap();
    saf_catalog::directory_child(&conn, "empty", 10, &original.source).unwrap();
    saf_catalog::directory_candidate(&conn, "empty", 20, &directory("blocked", false)).unwrap();
    saf_catalog::directory_child(&conn, "empty", 20, &source("blocked/.hidden")).unwrap();
    saf_catalog::directory_candidate(&conn, "empty", 30, &directory("unreadable", false)).unwrap();
    saf_catalog::discard_directory(&conn, "empty", 30).unwrap();
    saf_catalog::finish(&conn, "empty").unwrap();
    let page = saf_catalog::page(&conn, "empty", 1, 0).unwrap();
    assert_eq!(
        page.actions.iter().map(|a| a.index).collect::<Vec<_>>(),
        vec![1, 10]
    );
    let revision = saf_catalog::set_selection(&conn, "empty", 1, 1, false, None).unwrap();
    let page = saf_catalog::page(&conn, "empty", revision, 0).unwrap();
    assert_eq!(page.selected_count, 0);
    assert!(!page.actions[1].selected);
    assert!(saf_catalog::set_selection(&conn, "empty", revision, 10, true, None).is_err());
    let revision = saf_catalog::set_selection(&conn, "empty", revision, 1, true, None).unwrap();
    let revision = saf_catalog::set_selection(&conn, "empty", revision, 10, true, None).unwrap();
    assert_eq!(
        saf_catalog::page(&conn, "empty", revision, 0)
            .unwrap()
            .selected_count,
        2
    );
}

#[test]
fn interrupted_directory_move_reconciles_exact_provider_identity_and_empty_proof_without_replay() {
    let fixture = tempfile::tempdir().unwrap();
    let path = fixture.path().join("journal.db");
    let original = directory("folder", true);
    let operation_id;
    {
        let conn = Connection::open(&path).unwrap();
        saf_catalog::begin(&conn, "empty").unwrap();
        saf_catalog::directory_candidate(&conn, "empty", 1, &original).unwrap();
        saf_catalog::finish(&conn, "empty").unwrap();
        saf_catalog::freeze(&conn, "empty", 1).unwrap();
        let target = target(&conn);
        let record =
            saf_catalog::prepare_directory_move(&conn, "empty", 1, 1, &target, &original, 20)
                .unwrap();
        operation_id = record.id;
        saf::mark_moving(&conn, record.id, &original, true, None).unwrap();
    }
    let conn = Connection::open(&path).unwrap();
    saf_catalog::initialize(&conn).unwrap();
    saf::mark_unknown(&conn, operation_id).unwrap();
    let actual = moved(&original);
    let mut wrong = actual.clone();
    wrong.source = source(".Tidyr-quarantine/empty/different");
    assert_eq!(
        saf::reconcile_operation(&conn, operation_id, None, Some(&wrong), 30)
            .unwrap()
            .state,
        OperationState::Unknown
    );
    wrong = actual.clone();
    wrong.empty_directory = false;
    assert_eq!(
        saf::reconcile_operation(&conn, operation_id, None, Some(&wrong), 31)
            .unwrap()
            .state,
        OperationState::Unknown
    );
    assert!(saf::mark_moving(&conn, operation_id, &original, true, None).is_err());
    let target = uri(".Tidyr-quarantine/empty");
    assert!(
        saf_catalog::prepare_directory_move(&conn, "empty", 1, 1, &target, &original, 31).is_err()
    );
    let recovered = saf::reconcile_operation(&conn, operation_id, None, Some(&actual), 32).unwrap();
    assert_eq!(recovered.state, OperationState::Moved);
    assert_eq!(recovered.actual_destination, Some(actual));
    assert_eq!(recovered.moved_at, Some(32));
    assert!(saf::purge_candidate(&conn, operation_id, 32 + 30 * 86_400 - 1, 30).is_err());
}

#[test]
fn empty_rows_keep_bounded_pages_global_counts_and_stable_selection_ids() {
    let conn = Connection::open_in_memory().unwrap();
    saf_catalog::begin(&conn, "empty").unwrap();
    for index in 1..=260 {
        saf_catalog::append(
            &conn,
            "empty",
            index,
            file(&format!("empty-{index}.txt")),
            false,
        )
        .unwrap();
    }
    saf_catalog::directory_candidate(&conn, "empty", 300, &directory("folder", true)).unwrap();
    saf_catalog::finish(&conn, "empty").unwrap();
    let first = saf_catalog::page(&conn, "empty", 1, 0).unwrap();
    let second = saf_catalog::page(&conn, "empty", 1, first.next.unwrap()).unwrap();
    assert_eq!(first.actions.len(), 128);
    assert_eq!(second.actions[0].index, 129);
    assert_eq!(
        (
            second.empty_files,
            second.empty_directories,
            second.selected_count
        ),
        (260, 1, 261)
    );
    let revision = saf_catalog::set_selection(&conn, "empty", 1, 129, false, None).unwrap();
    let page = saf_catalog::page(&conn, "empty", revision, first.next.unwrap()).unwrap();
    assert!(!page.actions[0].selected);
    assert_eq!(page.selected_count, 260);
    assert_eq!(page.selected_bytes, 0);
}

#[test]
fn granted_root_unsupported_moves_and_stale_initially_empty_folder_are_refused() {
    let conn = Connection::open_in_memory().unwrap();
    saf_catalog::begin(&conn, "empty").unwrap();
    let mut root = directory("root", true);
    root.source = source("");
    assert!(saf_catalog::directory_candidate(&conn, "empty", 1, &root).is_err());
    let mut unsupported = directory("folder", true);
    unsupported.flags = 0;
    assert!(saf_catalog::directory_candidate(&conn, "empty", 1, &unsupported).is_err());
    let original = directory("folder", true);
    saf_catalog::directory_candidate(&conn, "empty", 1, &original).unwrap();
    saf_catalog::finish(&conn, "empty").unwrap();
    saf_catalog::freeze(&conn, "empty", 1).unwrap();
    let target = target(&conn);
    let mut changed = original.clone();
    changed.mtime += 1;
    assert!(
        saf_catalog::prepare_directory_move(&conn, "empty", 1, 1, &target, &changed, 20).is_err()
    );
    let mut legacy = serde_json::to_value(file("old.txt")).unwrap();
    legacy.as_object_mut().unwrap().remove("empty_directory");
    assert!(
        !serde_json::from_value::<Document>(legacy)
            .unwrap()
            .empty_directory
    );
}
