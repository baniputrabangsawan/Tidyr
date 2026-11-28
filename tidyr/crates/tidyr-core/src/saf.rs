//! Reversible local SAF planning and write-ahead authority. No platform I/O.
//!
//! The coordinator must inspect and hash immediately before each transition,
//! persist the transition before native mutation, and reconcile uncertain native
//! results rather than replaying them. URI strings are provider identities, not
//! filesystem paths. All times are Unix seconds; retention is at least 30 days.

use std::collections::HashSet;
use std::path::Path;

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

use crate::classify::classify_by_extension;
use crate::source::SourceId;
use crate::{Error, Result};

pub const SCHEMA_VERSION: u32 = 1;
pub const MIN_RETENTION_DAYS: u32 = 30;
pub const FLAG_SUPPORTS_MOVE: u64 = 1 << 8;
const AUTHORITY: &str = "content://com.android.externalstorage.documents";
const DIRECTORY_MIME: &str = "vnd.android.document/directory";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Document {
    pub source: SourceId,
    pub parent_uri: String,
    pub display_name: String,
    pub mime_type: String,
    pub size: u64,
    pub mtime: i64,
    pub flags: u64,
    pub hash: String,
    /// Provider listing proved there are no children, including hidden entries.
    /// Directories never have a content hash.
    #[serde(default)]
    pub empty_directory: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    Organize,
    Quarantine,
    QuarantineEmptyFile,
    QuarantineEmptyDirectory,
}

impl ActionKind {
    pub fn is_quarantine(self) -> bool {
        self != Self::Organize
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SafAction {
    pub document_index: usize,
    pub kind: ActionKind,
    pub selected: bool,
    pub destination_by_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SafPlan {
    pub schema_version: u32,
    pub id: String,
    pub revision: u64,
    pub documents: Vec<Document>,
    pub actions: Vec<SafAction>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationState {
    Prepared,
    Moving,
    Moved,
    RestorePending,
    Restored,
    NotApplied,
    Unknown,
    PurgePending,
    Purged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveRecord {
    pub id: i64,
    pub plan_id: String,
    pub revision: u64,
    pub action_index: usize,
    pub kind: ActionKind,
    pub original: Document,
    pub target_parent_uri: String,
    pub actual_destination: Option<Document>,
    pub restored_document: Option<Document>,
    pub state: OperationState,
    /// Preserve the interrupted direction; legacy unknown records remain uncertain.
    #[serde(default)]
    pub uncertain_from: Option<OperationState>,
    pub prepared_at: i64,
    pub moved_at: Option<i64>,
    pub purged_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderIntent {
    pub id: i64,
    pub plan_id: String,
    pub parent_uri: String,
    pub name: String,
    pub actual_uri: Option<String>,
}

fn reject(message: impl Into<String>) -> Error {
    Error::ActionFailed(message.into())
}

fn valid_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name != "."
        && name != ".."
        && name.chars().count() <= 200
        && !name.chars().any(|c| matches!(c, '/' | '\\' | '\0'))
}

fn decode_id(value: &str) -> Result<String> {
    let mut bytes = Vec::with_capacity(value.len());
    let mut input = value.bytes();
    while let Some(byte) = input.next() {
        if byte == b'%' {
            let digit =
                |byte: Option<u8>| byte.and_then(|v| (v as char).to_digit(16)).map(|v| v as u8);
            let high = digit(input.next()).ok_or_else(|| reject("Invalid SAF URI escape"))?;
            let low = digit(input.next()).ok_or_else(|| reject("Invalid SAF URI escape"))?;
            bytes.push(high * 16 + low);
        } else {
            bytes.push(byte);
        }
    }
    let id = String::from_utf8(bytes).map_err(|_| reject("Invalid SAF document identity"))?;
    if id.is_empty() || id.contains('\0') || !id.contains(':') {
        return Err(reject("Unsupported local SAF document identity"));
    }
    Ok(id)
}

// Parse only the fixed DocumentsContract URI structure. Decoded IDs remain
// opaque; in particular no filepath or treePath is accepted as authority.
fn identity(uri: &str) -> Result<(String, Option<String>)> {
    let suffix = uri
        .strip_prefix(AUTHORITY)
        .ok_or_else(|| reject("SAF mutations require local ExternalStorageProvider"))?;
    if suffix.contains('?') || suffix.contains('#') {
        return Err(reject("Invalid SAF URI"));
    }
    let parts: Vec<_> = suffix.split('/').collect();
    match parts.as_slice() {
        ["", "tree", tree] if !tree.is_empty() => Ok((decode_id(tree)?, None)),
        ["", "tree", tree, "document", document] if !tree.is_empty() && !document.is_empty() => {
            Ok((decode_id(tree)?, Some(decode_id(document)?)))
        }
        _ => Err(reject("A persisted local tree URI is required")),
    }
}

pub(crate) fn source_identity(source: &SourceId) -> Result<(String, String)> {
    let SourceId::Saf { uri, tree_uri } = source else {
        return Err(reject("Expected a SAF document"));
    };
    let (tree, document) = identity(uri)?;
    let (grant_tree, _) = identity(tree_uri)?;
    if tree != grant_tree {
        return Err(reject("Document and tree grant identities differ"));
    }
    let document = document.ok_or_else(|| reject("Expected a document URI, not a tree URI"))?;
    if tree.split(':').next() != document.split(':').next() {
        return Err(reject("Document and tree grant volumes differ"));
    }
    Ok((tree, document))
}

pub fn tree_root_document_uri(source: &SourceId) -> Result<String> {
    source_identity(source)?;
    let SourceId::Saf { tree_uri, .. } = source else {
        unreachable!()
    };
    let suffix = tree_uri
        .strip_prefix(AUTHORITY)
        .ok_or_else(|| reject("Invalid tree URI"))?;
    let encoded_tree = suffix
        .split('/')
        .nth(2)
        .ok_or_else(|| reject("Invalid tree URI"))?;
    Ok(format!(
        "{AUTHORITY}/tree/{encoded_tree}/document/{encoded_tree}"
    ))
}

fn same_document(left: &str, right: &str) -> Result<bool> {
    let (_, left_id) = identity(left)?;
    let (_, right_id) = identity(right)?;
    Ok(left_id.is_some() && left_id == right_id)
}

fn validate_document_metadata(document: &Document) -> Result<()> {
    let (tree, _) = source_identity(&document.source)?;
    let (parent_tree, parent) = identity(&document.parent_uri)?;
    // Name the failing document and field so an unsupported provider is
    // diagnosable instead of failing as one vague message.
    let who = document.display_name.as_str();
    if parent_tree != tree {
        return Err(reject(format!("{who}: parent is outside the granted tree")));
    }
    if parent.is_none() {
        return Err(reject(format!("{who}: parent URI is not a document")));
    }
    if !valid_name(&document.display_name) {
        return Err(reject(format!(
            "{who}: name is not a valid single path component"
        )));
    }
    if document.mime_type.is_empty() {
        return Err(reject(format!("{who}: MIME type is missing")));
    }
    let (_, source_id) = source_identity(&document.source)?;
    if source_id == tree {
        return Err(reject(format!("{who}: the granted root is never a target")));
    }
    if document.flags & FLAG_SUPPORTS_MOVE == 0 {
        return Err(reject(format!(
            "{who}: provider does not advertise FLAG_SUPPORTS_MOVE (flags={:#x}); \
             moving would not be reversible, so it is refused",
            document.flags
        )));
    }
    if document.mtime < 0 {
        return Err(reject(format!("{who}: modification time is unavailable")));
    }
    if document.size > i64::MAX as u64 {
        return Err(reject(format!("{who}: size exceeds the supported range")));
    }
    Ok(())
}

fn validate_document(document: &Document) -> Result<()> {
    validate_document_metadata(document)?;
    if document.mime_type == DIRECTORY_MIME {
        if !document.empty_directory || !document.hash.is_empty() || document.size != 0 {
            return Err(reject(
                "Directory snapshot requires explicit empty-listing proof, not a hash",
            ));
        }
        return Ok(());
    }
    if document.empty_directory {
        return Err(reject("A file cannot carry directory proof"));
    }
    let who = document.display_name.as_str();
    if document.hash.len() != 64 || !document.hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(reject(format!(
            "{who}: content hash is not a BLAKE3 hex digest"
        )));
    }
    Ok(())
}

pub(crate) fn empty_action(document: &Document) -> Result<SafAction> {
    validate_document(document)?;
    let kind = if document.mime_type == DIRECTORY_MIME {
        ActionKind::QuarantineEmptyDirectory
    } else if document.size == 0 {
        ActionKind::QuarantineEmptyFile
    } else {
        return Err(reject(
            "Empty cleanup requires a zero-byte file or empty directory",
        ));
    };
    Ok(SafAction {
        document_index: 0,
        kind,
        selected: true,
        destination_by_type: None,
    })
}

/// Unselected organization suggestions need metadata only. Selection must
/// materialize the exact full hash before it can become mutation authority.
pub(crate) fn organization_action(document: &Document, selected: bool) -> Result<SafAction> {
    validate_document_metadata(document)?;
    if document.mime_type == DIRECTORY_MIME {
        return Err(reject("Directories are not organization suggestions"));
    }
    if selected {
        validate_document(document)?;
    }
    Ok(SafAction {
        document_index: 0,
        kind: ActionKind::Organize,
        selected,
        destination_by_type: Some(
            classify_by_extension(Path::new(&document.display_name))
                .folder_name()
                .to_owned(),
        ),
    })
}

/// Groups must contain distinct, verified, byte-identical documents. The first
/// explicit group member is the keeper. A document cannot appear in two groups.
/// Organize is opt-in; it never targets a duplicate already sent to quarantine.
pub fn build_plan(
    id: &str,
    revision: u64,
    documents: Vec<Document>,
    duplicate_groups: &[Vec<usize>],
    organize: bool,
) -> Result<SafPlan> {
    if !valid_name(id) || revision > i64::MAX as u64 {
        return Err(reject("Invalid SAF plan identity"));
    }
    let mut identities = HashSet::with_capacity(documents.len());
    for document in &documents {
        validate_document(document)?;
        let (_, identity) = source_identity(&document.source)?;
        if !identities.insert(identity) {
            return Err(reject("A source document is aliased more than once"));
        }
    }
    let mut grouped = HashSet::new();
    let mut quarantined = HashSet::new();
    let mut actions = Vec::new();
    for group in duplicate_groups {
        if group.len() < 2 {
            return Err(reject("Duplicate group must retain a keeper"));
        }
        let keeper = documents
            .get(group[0])
            .ok_or_else(|| reject("Invalid duplicate index"))?;
        for (position, &index) in group.iter().enumerate() {
            let document = documents
                .get(index)
                .ok_or_else(|| reject("Invalid duplicate index"))?;
            if document.mime_type == DIRECTORY_MIME
                || keeper.mime_type == DIRECTORY_MIME
                || !grouped.insert(index)
                || document.size != keeper.size
                || document.hash != keeper.hash
            {
                return Err(reject(
                    "Duplicate groups overlap or hashes/sizes do not match",
                ));
            }
            if position > 0 {
                quarantined.insert(index);
                actions.push(SafAction {
                    document_index: index,
                    kind: ActionKind::Quarantine,
                    selected: true,
                    destination_by_type: None,
                });
            }
        }
    }
    for (index, document) in documents.iter().enumerate() {
        if !quarantined.contains(&index)
            && (document.mime_type == DIRECTORY_MIME || document.size == 0)
        {
            let mut action = empty_action(document)?;
            action.document_index = index;
            actions.push(action);
            continue;
        }
        if !quarantined.contains(&index) {
            actions.push(SafAction {
                document_index: index,
                kind: ActionKind::Organize,
                selected: organize,
                destination_by_type: Some(
                    classify_by_extension(Path::new(&document.display_name))
                        .folder_name()
                        .to_owned(),
                ),
            });
        }
    }
    Ok(SafPlan {
        schema_version: SCHEMA_VERSION,
        id: id.to_owned(),
        revision,
        documents,
        actions,
    })
}

pub fn verify_snapshot(expected: &Document, current: &Document) -> Result<()> {
    validate_document(current)?;
    if source_identity(&expected.source)? != source_identity(&current.source)?
        || !same_document(&expected.parent_uri, &current.parent_uri)?
        || expected.display_name != current.display_name
        || expected.mime_type != current.mime_type
        || expected.size != current.size
        || expected.mtime != current.mtime
        || expected.hash != current.hash
        || expected.empty_directory != current.empty_directory
    {
        return Err(reject("SAF document changed since the recorded snapshot"));
    }
    Ok(())
}

/// Additive namespace on the existing SQLite journal connection; does not
/// replace the desktop journal's user_version or migration history.
pub fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS saf_schema (version INTEGER PRIMARY KEY);
        INSERT OR IGNORE INTO saf_schema(version) VALUES (1);
        CREATE TABLE IF NOT EXISTS saf_plans (
            id TEXT NOT NULL, revision INTEGER NOT NULL, payload TEXT NOT NULL,
            PRIMARY KEY(id, revision));
        CREATE TABLE IF NOT EXISTS saf_operations (
            id INTEGER PRIMARY KEY, plan_id TEXT NOT NULL, revision INTEGER NOT NULL,
            action_index INTEGER NOT NULL, state TEXT NOT NULL, payload TEXT NOT NULL,
            UNIQUE(plan_id, revision, action_index));
        CREATE TABLE IF NOT EXISTS saf_folders (
            id INTEGER PRIMARY KEY, plan_id TEXT NOT NULL, parent_uri TEXT NOT NULL,
            name TEXT NOT NULL, actual_uri TEXT,
            UNIQUE(plan_id, parent_uri, name));",
    )?;
    let version: u32 =
        conn.query_row("SELECT MAX(version) FROM saf_schema", [], |row| row.get(0))?;
    if version != SCHEMA_VERSION {
        return Err(reject("Unsupported SAF journal schema"));
    }
    Ok(())
}

pub fn save_plan(conn: &Connection, plan: &SafPlan) -> Result<()> {
    if plan.schema_version != SCHEMA_VERSION {
        return Err(reject("Unsupported SAF plan schema"));
    }
    // Rebuild invariants that must remain true even for a deserialized plan.
    let mut seen = HashSet::new();
    let mut selected = HashSet::new();
    if !valid_name(&plan.id) || plan.revision > i64::MAX as u64 {
        return Err(reject("Invalid plan identity"));
    }
    for document in &plan.documents {
        validate_document(document)?;
        if !seen.insert(source_identity(&document.source)?.1) {
            return Err(reject("Aliased SAF document"));
        }
    }
    for action in &plan.actions {
        let document = plan
            .documents
            .get(action.document_index)
            .ok_or_else(|| reject("Invalid action index"))?;
        if !selected.insert(action.document_index) {
            return Err(reject("More than one action addresses the same document"));
        }
        match action.kind {
            ActionKind::Organize => {
                let category =
                    classify_by_extension(Path::new(&document.display_name)).folder_name();
                if action.destination_by_type.as_deref() != Some(category) {
                    return Err(reject("Invalid organize destination"));
                }
            }
            ActionKind::Quarantine => {
                if document.mime_type == DIRECTORY_MIME {
                    return Err(reject("Directories cannot be duplicate candidates"));
                }
                if action.destination_by_type.is_some() {
                    return Err(reject("Invalid quarantine destination"));
                }
                let keeper_exists = keeper_candidates(plan, action.document_index)
                    .next()
                    .is_some();
                if !keeper_exists {
                    return Err(Error::EmptyKeeper);
                }
            }
            ActionKind::QuarantineEmptyFile | ActionKind::QuarantineEmptyDirectory => {
                if empty_action(document)?.kind != action.kind
                    || action.destination_by_type.is_some()
                {
                    return Err(reject("Empty cleanup action differs from snapshot kind"));
                }
            }
        }
    }
    let payload = serde_json::to_string(plan)?;
    conn.execute(
        "INSERT OR IGNORE INTO saf_plans(id,revision,payload) VALUES (?1,?2,?3)",
        params![plan.id, plan.revision, payload],
    )?;
    let saved = load_plan(conn, &plan.id, plan.revision)?;
    if saved != *plan {
        return Err(reject("A saved SAF plan revision is immutable"));
    }
    Ok(())
}

/// Reviewed copies that are not selected for quarantine in any category.
pub fn keeper_candidates(plan: &SafPlan, document_index: usize) -> impl Iterator<Item = &Document> {
    let original = plan.documents.get(document_index);
    plan.documents
        .iter()
        .enumerate()
        .filter(move |(index, keeper)| {
            *index != document_index
                && original.is_some_and(|document| {
                    document.mime_type != DIRECTORY_MIME
                        && keeper.mime_type != DIRECTORY_MIME
                        && keeper.size == document.size
                        && keeper.hash == document.hash
                })
                && !plan.actions.iter().any(|action| {
                    action.document_index == *index
                        && action.selected
                        && action.kind.is_quarantine()
                })
        })
        .map(|(_, document)| document)
}

pub fn load_plan(conn: &Connection, id: &str, revision: u64) -> Result<SafPlan> {
    let payload: String = conn.query_row(
        "SELECT payload FROM saf_plans WHERE id=?1 AND revision=?2",
        params![id, revision],
        |row| row.get(0),
    )?;
    let plan: SafPlan = serde_json::from_str(&payload)?;
    if plan.schema_version != SCHEMA_VERSION {
        return Err(reject("Unsupported SAF plan schema"));
    }
    Ok(plan)
}

pub fn record_folder_intent(
    conn: &Connection,
    plan_id: &str,
    parent_uri: &str,
    name: &str,
) -> Result<i64> {
    if !valid_name(name) || identity(parent_uri)?.1.is_none() {
        return Err(reject("Invalid folder intent"));
    }
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM saf_plans WHERE id=?1)",
        [plan_id],
        |row| row.get(0),
    )?;
    if !exists {
        let root = crate::saf_catalog::frozen_root(conn, plan_id)?
            .ok_or_else(|| reject("Folder intent requires a saved plan"))?;
        if identity(&root)?.0 != identity(parent_uri)?.0 {
            return Err(reject("Folder intent is outside the reviewed tree"));
        }
    }
    conn.execute(
        "INSERT OR IGNORE INTO saf_folders(plan_id,parent_uri,name) VALUES (?1,?2,?3)",
        params![plan_id, parent_uri, name],
    )?;
    Ok(conn.query_row(
        "SELECT id FROM saf_folders WHERE plan_id=?1 AND parent_uri=?2 AND name=?3",
        params![plan_id, parent_uri, name],
        |row| row.get(0),
    )?)
}

pub fn complete_folder_intent(conn: &Connection, id: i64, actual_uri: &str) -> Result<()> {
    let parent: String = conn.query_row(
        "SELECT parent_uri FROM saf_folders WHERE id=?1",
        [id],
        |row| row.get(0),
    )?;
    let (parent_tree, _) = identity(&parent)?;
    let (actual_tree, actual_doc) = identity(actual_uri)?;
    if parent_tree != actual_tree || actual_doc.is_none() || same_document(&parent, actual_uri)? {
        return Err(reject("Folder result does not match the granted tree"));
    }
    let changed = conn.execute("UPDATE saf_folders SET actual_uri=?1 WHERE id=?2 AND (actual_uri IS NULL OR actual_uri=?1)",
        params![actual_uri, id])?;
    if changed != 1 {
        return Err(reject("Folder result is already bound to another identity"));
    }
    Ok(())
}

pub fn list_folders(conn: &Connection, plan_id: &str) -> Result<Vec<FolderIntent>> {
    let mut statement = conn.prepare(
        "SELECT id,parent_uri,name,actual_uri FROM saf_folders WHERE plan_id=?1 ORDER BY id",
    )?;
    let rows = statement.query_map([plan_id], |row| {
        Ok(FolderIntent {
            id: row.get(0)?,
            plan_id: plan_id.to_owned(),
            parent_uri: row.get(1)?,
            name: row.get(2)?,
            actual_uri: row.get(3)?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Error::from)
}

pub(crate) fn validate_target(
    conn: &Connection,
    plan: &SafPlan,
    action: &SafAction,
    target: &str,
) -> Result<()> {
    let document = &plan.documents[action.document_index];
    let (tree, _) = source_identity(&document.source)?;
    let (target_tree, target_id) = identity(target)?;
    if tree != target_tree || target_id.is_none() || same_document(&document.parent_uri, target)? {
        return Err(reject(
            "SAF target must be a different folder inside the source tree",
        ));
    }
    let root = tree_root_document_uri(&document.source)?;
    let folders = list_folders(conn, &plan.id)?;
    let folder = folders
        .iter()
        .find(|folder| folder.actual_uri.as_deref() == Some(target))
        .ok_or_else(|| reject("Move target has no completed folder intent"))?;
    match action.kind {
        ActionKind::Organize => {
            if action.destination_by_type.as_deref() != Some(folder.name.as_str())
                || !same_document(&folder.parent_uri, &root)?
            {
                return Err(reject("Organize destination differs from plan"));
            }
        }
        ActionKind::Quarantine
        | ActionKind::QuarantineEmptyFile
        | ActionKind::QuarantineEmptyDirectory => {
            let quarantine = folders
                .iter()
                .find(|candidate| {
                    candidate.actual_uri.as_deref() == Some(folder.parent_uri.as_str())
                        && candidate.name == ".Tidyr-quarantine"
                })
                .ok_or_else(|| reject("Quarantine root has no completed folder intent"))?;
            if folder.name != plan.id || !same_document(&quarantine.parent_uri, &root)? {
                return Err(reject(
                    "Quarantine must be inside the granted tree's per-session directory",
                ));
            }
        }
    }
    Ok(())
}

pub fn prepare_move(
    conn: &Connection,
    plan: &SafPlan,
    action_index: usize,
    target_parent: &str,
    now: i64,
) -> Result<MoveRecord> {
    if now < 0 || load_plan(conn, &plan.id, plan.revision)? != *plan {
        return Err(reject("Plan revision or snapshot no longer matches"));
    }
    prepare_reviewed_move(conn, plan, action_index, action_index, target_parent, now)
}

/// Shared write-ahead transition for a validated, durable reviewed action.
pub(crate) fn prepare_reviewed_move(
    conn: &Connection,
    plan: &SafPlan,
    local_index: usize,
    action_index: usize,
    target_parent: &str,
    now: i64,
) -> Result<MoveRecord> {
    if now < 0 {
        return Err(reject("Invalid operation time"));
    }
    let action = plan
        .actions
        .get(local_index)
        .ok_or_else(|| reject("Invalid action index"))?;
    if !action.selected {
        return Err(reject("Action is not selected"));
    }
    validate_target(conn, plan, action, target_parent)?;
    let original = plan.documents[action.document_index].clone();
    validate_document(&original)?;
    // Prevent moving the same provider identity under a newer plan/revision while
    // any old operation remains unresolved. Restored operations are safe to scan anew.
    let mut after = 0;
    loop {
        let page = operations_page(conn, after, false, None)?;
        if page.items.is_empty() {
            break;
        }
        for record in page.items {
            after = record.id;
            if source_identity(&record.original.source)?.1 == source_identity(&original.source)?.1
                && !matches!(
                    record.state,
                    OperationState::Restored | OperationState::NotApplied
                )
            {
                return Err(reject("Document already has a journaled operation"));
            }
        }
    }
    let mut record = MoveRecord {
        id: 0,
        plan_id: plan.id.clone(),
        revision: plan.revision,
        action_index,
        kind: action.kind,
        original,
        target_parent_uri: target_parent.to_owned(),
        actual_destination: None,
        restored_document: None,
        state: OperationState::Prepared,
        uncertain_from: None,
        prepared_at: now,
        moved_at: None,
        purged_at: None,
    };
    let transaction = conn.unchecked_transaction()?;
    transaction.execute("INSERT INTO saf_operations(plan_id,revision,action_index,state,payload) VALUES (?1,?2,?3,'prepared',?4)",
        params![record.plan_id, record.revision, record.action_index as i64, serde_json::to_string(&record)?])?;
    record.id = transaction.last_insert_rowid();
    transaction.execute(
        "UPDATE saf_operations SET payload=?1 WHERE id=?2",
        params![serde_json::to_string(&record)?, record.id],
    )?;
    transaction.commit()?;
    Ok(record)
}

pub fn load_operation(conn: &Connection, id: i64) -> Result<MoveRecord> {
    let payload: String = conn.query_row(
        "SELECT payload FROM saf_operations WHERE id=?1",
        [id],
        |row| row.get(0),
    )?;
    Ok(serde_json::from_str(&payload)?)
}

pub fn list_all_operations(conn: &Connection) -> Result<Vec<MoveRecord>> {
    let mut statement = conn.prepare("SELECT payload FROM saf_operations ORDER BY id")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut records = Vec::new();
    for row in rows {
        records.push(serde_json::from_str(&row?)?);
    }
    Ok(records)
}

pub fn list_operations(conn: &Connection, plan_id: &str) -> Result<Vec<MoveRecord>> {
    let mut statement =
        conn.prepare("SELECT payload FROM saf_operations WHERE plan_id=?1 ORDER BY id")?;
    let rows = statement.query_map([plan_id], |row| row.get::<_, String>(0))?;
    let mut records = Vec::new();
    for row in rows {
        records.push(serde_json::from_str(&row?)?);
    }
    Ok(records)
}

/// Keyset-paged history and recovery; never materialize the entire journal.
pub fn operations_page(
    conn: &Connection,
    cursor: i64,
    descending: bool,
    plan_id: Option<&str>,
) -> Result<crate::catalog::Page<MoveRecord>> {
    let sql = if descending {
        "SELECT payload FROM saf_operations WHERE (?1=0 OR id<?1) AND (?2 IS NULL OR plan_id=?2) ORDER BY id DESC LIMIT 128"
    } else {
        "SELECT payload FROM saf_operations WHERE id>?1 AND (?2 IS NULL OR plan_id=?2) ORDER BY id LIMIT 128"
    };
    let mut statement = conn.prepare_cached(sql)?;
    let rows = statement.query_map(params![cursor, plan_id], |row| row.get::<_, String>(0))?;
    let mut items = Vec::new();
    for row in rows {
        items.push(serde_json::from_str::<MoveRecord>(&row?)?);
    }
    let next = if items.len() == crate::catalog::PAGE_SIZE {
        items.last().map(|record| record.id)
    } else {
        None
    };
    Ok(crate::catalog::Page { items, next })
}

fn state_name(state: OperationState) -> &'static str {
    match state {
        OperationState::Prepared => "prepared",
        OperationState::Moving => "moving",
        OperationState::Moved => "moved",
        OperationState::RestorePending => "restore_pending",
        OperationState::Restored => "restored",
        OperationState::NotApplied => "not_applied",
        OperationState::Unknown => "unknown",
        OperationState::PurgePending => "purge_pending",
        OperationState::Purged => "purged",
    }
}

fn transition(conn: &Connection, record: &MoveRecord, from: OperationState) -> Result<()> {
    let changed = conn.execute(
        "UPDATE saf_operations SET state=?1,payload=?2 WHERE id=?3 AND state=?4",
        params![
            state_name(record.state),
            serde_json::to_string(record)?,
            record.id,
            state_name(from)
        ],
    )?;
    if changed != 1 {
        return Err(reject(
            "SAF operation state changed; reconcile before retrying",
        ));
    }
    Ok(())
}

pub fn mark_moving(
    conn: &Connection,
    id: i64,
    current: &Document,
    destination_vacant: bool,
    live_keeper: Option<&Document>,
) -> Result<()> {
    let mut record = load_operation(conn, id)?;
    if record.state != OperationState::Prepared {
        return Err(reject("Only a prepared operation may move"));
    }
    verify_snapshot(&record.original, current)?;
    if !destination_vacant {
        return Err(reject("Destination exists; refusing to overwrite"));
    }
    if record.kind == ActionKind::Quarantine {
        let keeper = live_keeper.ok_or(Error::EmptyKeeper)?;
        if crate::saf_catalog::is_indexed(conn, &record.plan_id)? {
            crate::saf_catalog::verify_keeper(
                conn,
                &record.plan_id,
                record.revision,
                record.action_index,
                keeper,
            )?;
        } else {
            let plan = load_plan(conn, &record.plan_id, record.revision)?;
            let action = plan
                .actions
                .get(record.action_index)
                .ok_or(Error::EmptyKeeper)?;
            if !keeper_candidates(&plan, action.document_index)
                .any(|expected| verify_snapshot(expected, keeper).is_ok())
            {
                return Err(Error::EmptyKeeper);
            }
        }
    }
    record.state = OperationState::Moving;
    transition(conn, &record, OperationState::Prepared)
}

fn verify_move_result(original: &Document, actual: &Document, parent_uri: &str) -> Result<()> {
    validate_document(actual)?;
    if original.mime_type == DIRECTORY_MIME {
        let (_, parent) = identity(parent_uri)?;
        let expected_id = format!(
            "{}/{}",
            parent.ok_or_else(|| reject("Missing directory parent identity"))?,
            original.display_name
        );
        if source_identity(&actual.source)?.1 != expected_id {
            return Err(reject(
                "Moved directory provider identity differs from the expected local target",
            ));
        }
    }
    let (tree, _) = source_identity(&original.source)?;
    if source_identity(&actual.source)?.0 != tree
        || !same_document(&actual.parent_uri, parent_uri)?
        || original.display_name != actual.display_name
        || original.mime_type != actual.mime_type
        || original.size != actual.size
        || original.hash != actual.hash
        || original.empty_directory != actual.empty_directory
    {
        return Err(reject(
            "Moved document identity, name, location or bytes failed verification",
        ));
    }
    Ok(())
}

pub fn mark_moved(conn: &Connection, id: i64, actual: &Document, now: i64) -> Result<()> {
    let mut record = load_operation(conn, id)?;
    if record.state != OperationState::Moving || now < record.prepared_at {
        return Err(reject(
            "Operation is not moving or completion time is invalid",
        ));
    }
    verify_move_result(&record.original, actual, &record.target_parent_uri)?;
    record.actual_destination = Some(actual.clone());
    record.moved_at = Some(now);
    record.state = OperationState::Moved;
    transition(conn, &record, OperationState::Moving)
}

pub fn prepare_restore(
    conn: &Connection,
    id: i64,
    current: &Document,
    destination_vacant: bool,
) -> Result<()> {
    let mut record = load_operation(conn, id)?;
    if record.state != OperationState::Moved {
        return Err(reject("Only a verified moved document can be restored"));
    }
    let actual = record
        .actual_destination
        .as_ref()
        .ok_or_else(|| reject("Missing actual destination identity"))?;
    verify_snapshot(actual, current)?;
    if !destination_vacant {
        return Err(reject(
            "Original name is occupied; restore never overwrites",
        ));
    }
    record.state = OperationState::RestorePending;
    transition(conn, &record, OperationState::Moved)
}

pub fn mark_restored(conn: &Connection, id: i64, actual: &Document) -> Result<()> {
    let mut record = load_operation(conn, id)?;
    if record.state != OperationState::RestorePending {
        return Err(reject("Restore intent was not journaled"));
    }
    verify_move_result(&record.original, actual, &record.original.parent_uri)?;
    record.restored_document = Some(actual.clone());
    record.state = OperationState::Restored;
    transition(conn, &record, OperationState::RestorePending)
}

/// Unknown is a durable stop, not permission to retry a potentially completed
/// move. The coordinator must reconcile source and destination identities.
pub fn mark_unknown(conn: &Connection, id: i64) -> Result<()> {
    let mut record = load_operation(conn, id)?;
    if matches!(
        record.state,
        OperationState::Restored | OperationState::NotApplied | OperationState::Purged
    ) {
        return Err(reject("A completed operation cannot become unknown"));
    }
    let previous = record.state;
    if previous != OperationState::Unknown {
        record.uncertain_from = Some(previous);
    }
    record.state = OperationState::Unknown;
    transition(conn, &record, previous)
}

/// Reconcile an interrupted mutation using authoritative provider observations.
///
/// `None` means a successful listing proved the location vacant, never an access
/// failure. This function authorizes no I/O and never replays a native mutation.
pub fn reconcile_operation(
    conn: &Connection,
    id: i64,
    original: Option<&Document>,
    destination: Option<&Document>,
    now: i64,
) -> Result<MoveRecord> {
    let mut record = load_operation(conn, id)?;
    let previous = record.state;
    if matches!(
        previous,
        OperationState::Moved
            | OperationState::Restored
            | OperationState::NotApplied
            | OperationState::Purged
    ) {
        return Ok(record);
    }
    if now < record.prepared_at {
        return Err(reject("saf-recovery-clock-invalid"));
    }
    let direction = record.uncertain_from.unwrap_or(previous);
    let original_matches = original.is_some_and(|actual| {
        verify_move_result(&record.original, actual, &record.original.parent_uri).is_ok()
    });
    let destination_matches = destination.is_some_and(|actual| {
        if let Some(expected) = &record.actual_destination {
            verify_snapshot(expected, actual).is_ok()
        } else {
            verify_move_result(&record.original, actual, &record.target_parent_uri).is_ok()
        }
    });
    record.state = OperationState::Unknown;
    match direction {
        OperationState::Prepared => {
            // Native move authority was never committed.
            if original.is_some_and(|actual| verify_snapshot(&record.original, actual).is_ok()) {
                record.state = OperationState::NotApplied;
            }
        }
        OperationState::Moving | OperationState::Unknown => {
            if original.is_none() && destination_matches {
                record.actual_destination = destination.cloned();
                // Recovery time is conservative: it cannot shorten quarantine retention.
                record.moved_at = Some(record.moved_at.unwrap_or(now));
                record.state = OperationState::Moved;
            } else if original_matches && destination.is_none() {
                if record.actual_destination.is_some() {
                    record.restored_document = original.cloned();
                    record.state = OperationState::Restored;
                } else if original
                    .is_some_and(|actual| verify_snapshot(&record.original, actual).is_ok())
                {
                    record.state = OperationState::NotApplied;
                }
            }
        }
        OperationState::RestorePending => {
            if original_matches && destination.is_none() {
                record.restored_document = original.cloned();
                record.state = OperationState::Restored;
            } else if original.is_none() && destination_matches {
                record.state = OperationState::Moved;
            }
        }
        OperationState::PurgePending => {
            if record.kind.is_quarantine() && record.actual_destination.is_some() {
                if destination.is_none() {
                    record.state = OperationState::Purged;
                    record.purged_at = Some(now);
                } else if destination_matches {
                    record.state = OperationState::Moved;
                }
            }
        }
        OperationState::Moved
        | OperationState::Restored
        | OperationState::NotApplied
        | OperationState::Purged => {}
    }
    record.uncertain_from = if record.state == OperationState::Unknown {
        Some(direction)
    } else {
        None
    };
    transition(conn, &record, previous)?;
    Ok(record)
}

pub fn purge_candidate(
    conn: &Connection,
    id: i64,
    now: i64,
    minimum_retention_days: u32,
) -> Result<MoveRecord> {
    let record = load_operation(conn, id)?;
    if minimum_retention_days < MIN_RETENTION_DAYS
        || !record.kind.is_quarantine()
        || record.state != OperationState::Moved
        || record.actual_destination.is_none()
    {
        return Err(reject(
            "Only verified quarantine items with at least 30-day retention may be purged",
        ));
    }
    let moved_at = record
        .moved_at
        .ok_or_else(|| reject("Missing verified quarantine time"))?;
    let retention = i64::from(minimum_retention_days) * 86_400;
    if now.checked_sub(moved_at).is_none_or(|age| age < retention) {
        return Err(reject("Quarantine retention has not expired"));
    }
    Ok(record)
}

pub fn prepare_purge(
    conn: &Connection,
    id: i64,
    current: &Document,
    now: i64,
    minimum_retention_days: u32,
) -> Result<()> {
    let mut record = purge_candidate(conn, id, now, minimum_retention_days)?;
    verify_snapshot(
        record
            .actual_destination
            .as_ref()
            .ok_or_else(|| reject("Missing quarantine identity"))?,
        current,
    )?;
    record.state = OperationState::PurgePending;
    transition(conn, &record, OperationState::Moved)
}

pub fn mark_purged(conn: &Connection, id: i64, now: i64) -> Result<()> {
    let mut record = load_operation(conn, id)?;
    if record.state != OperationState::PurgePending || record.moved_at.is_none_or(|time| now < time)
    {
        return Err(reject("A validated purge intent is required"));
    }
    record.state = OperationState::Purged;
    record.purged_at = Some(now);
    transition(conn, &record, OperationState::PurgePending)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uri(id: &str) -> String {
        format!("{AUTHORITY}/tree/primary%3ATest/document/primary%3ATest%2F{id}")
    }
    fn document(id: &str) -> Document {
        Document {
            source: SourceId::Saf {
                uri: uri(id),
                tree_uri: format!("{AUTHORITY}/tree/primary%3ATest"),
            },
            parent_uri: format!("{AUTHORITY}/tree/primary%3ATest/document/primary%3ATest"),
            display_name: format!("{id}.txt"),
            mime_type: "text/plain".to_owned(),
            size: 3,
            mtime: 100,
            flags: FLAG_SUPPORTS_MOVE,
            hash: blake3::hash(b"abc").to_hex().to_string(),
            empty_directory: false,
        }
    }
    fn setup() -> (Connection, SafPlan, String) {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let plan = build_plan(
            "session-1",
            1,
            vec![document("keeper"), document("duplicate")],
            &[vec![0, 1]],
            false,
        )
        .unwrap();
        save_plan(&conn, &plan).unwrap();
        let root = tree_root_document_uri(&plan.documents[0].source).unwrap();
        let quarantine = uri(".Tidyr-quarantine");
        let first = record_folder_intent(&conn, &plan.id, &root, ".Tidyr-quarantine").unwrap();
        complete_folder_intent(&conn, first, &quarantine).unwrap();
        let target = uri(".Tidyr-quarantine%2Fsession-1");
        let second = record_folder_intent(&conn, &plan.id, &quarantine, &plan.id).unwrap();
        complete_folder_intent(&conn, second, &target).unwrap();
        (conn, plan, target)
    }
    fn move_item(conn: &Connection, plan: &SafPlan, target: &str) -> (i64, Document) {
        let record = prepare_move(conn, plan, 0, target, 1000).unwrap();
        mark_moving(
            conn,
            record.id,
            &record.original,
            true,
            Some(&plan.documents[0]),
        )
        .unwrap();
        let mut actual = record.original.clone();
        actual.source = SourceId::Saf {
            uri: uri(".Tidyr-quarantine%2Fsession-1%2Fduplicate"),
            tree_uri: format!("{AUTHORITY}/tree/primary%3ATest"),
        };
        actual.parent_uri = target.to_owned();
        actual.mtime = 101;
        mark_moved(conn, record.id, &actual, 1001).unwrap();
        (record.id, actual)
    }
    #[test]
    fn defaults_keep_one_and_organize_is_opt_in() {
        let (_, plan, _) = setup();
        assert_eq!(plan.actions.iter().filter(|a| a.selected).count(), 1);
        assert_eq!(plan.actions[0].document_index, 1);
        assert_eq!(plan.actions[0].kind, ActionKind::Quarantine);
        assert!(!plan.actions[1].selected);
    }
    #[test]
    fn duplicate_groups_reject_aliases_overlap_and_mismatched_bytes() {
        let first = document("a");
        assert!(build_plan(
            "s",
            1,
            vec![first.clone(), first.clone()],
            &[vec![0, 1]],
            false
        )
        .is_err());
        assert!(build_plan(
            "s",
            1,
            vec![first.clone(), document("b")],
            &[vec![0, 1], vec![0, 1]],
            false
        )
        .is_err());
        let mut changed = document("b");
        changed.size += 1;
        assert!(build_plan("s", 1, vec![first, changed], &[vec![0, 1]], false).is_err());
    }
    #[test]
    fn persisted_revision_and_folder_identity_cannot_be_overwritten() {
        let (conn, mut plan, _) = setup();
        plan.actions[0].selected = false;
        assert!(save_plan(&conn, &plan).is_err());
        let folders = list_folders(&conn, &plan.id).unwrap();
        assert!(complete_folder_intent(&conn, folders[0].id, &uri("different")).is_err());
    }
    #[test]
    fn stale_snapshot_and_occupied_target_block_native_move_authority() {
        let (conn, plan, target) = setup();
        let record = prepare_move(&conn, &plan, 0, &target, 1000).unwrap();
        assert!(mark_moving(
            &conn,
            record.id,
            &record.original,
            false,
            Some(&plan.documents[0])
        )
        .is_err());
        let mut changed = record.original.clone();
        changed.mtime += 1;
        assert!(mark_moving(&conn, record.id, &changed, true, Some(&plan.documents[0])).is_err());
        assert_eq!(
            load_operation(&conn, record.id).unwrap().state,
            OperationState::Prepared
        );
    }
    #[test]
    fn move_result_must_verify_bytes_and_actual_destination() {
        let (conn, plan, target) = setup();
        let record = prepare_move(&conn, &plan, 0, &target, 1000).unwrap();
        mark_moving(
            &conn,
            record.id,
            &record.original,
            true,
            Some(&plan.documents[0]),
        )
        .unwrap();
        assert!(mark_moved(&conn, record.id, &record.original, 1001).is_err());
        let mut wrong = record.original.clone();
        wrong.parent_uri = target;
        wrong.hash = blake3::hash(b"xyz").to_hex().to_string();
        assert!(mark_moved(&conn, record.id, &wrong, 1001).is_err());
        mark_unknown(&conn, record.id).unwrap();
        assert!(mark_moving(
            &conn,
            record.id,
            &record.original,
            true,
            Some(&plan.documents[0])
        )
        .is_err());
    }
    #[test]
    fn restore_never_overwrites_and_preserves_returned_identity() {
        let (conn, plan, target) = setup();
        let (id, actual) = move_item(&conn, &plan, &target);
        assert!(prepare_restore(&conn, id, &actual, false).is_err());
        prepare_restore(&conn, id, &actual, true).unwrap();
        let restored = plan.documents[1].clone();
        mark_restored(&conn, id, &restored).unwrap();
        assert_eq!(
            load_operation(&conn, id).unwrap().restored_document,
            Some(restored)
        );
    }
    #[test]
    fn purge_requires_thirty_days_and_exact_quarantined_snapshot() {
        let (conn, plan, target) = setup();
        let (id, actual) = move_item(&conn, &plan, &target);
        let expiry = 1001 + 30 * 86_400;
        assert!(purge_candidate(&conn, id, expiry, 29).is_err());
        assert!(purge_candidate(&conn, id, expiry - 1, 30).is_err());
        assert!(purge_candidate(&conn, id, i64::MIN, 30).is_err());
        let mut changed = actual.clone();
        changed.size += 1;
        assert!(prepare_purge(&conn, id, &changed, expiry, 30).is_err());
        prepare_purge(&conn, id, &actual, expiry, 30).unwrap();
        assert!(prepare_restore(&conn, id, &actual, true).is_err());
        mark_purged(&conn, id, expiry).unwrap();
        assert_eq!(
            load_operation(&conn, id).unwrap().state,
            OperationState::Purged
        );
    }
    #[test]
    fn unjournaled_or_wrong_tree_targets_are_rejected() {
        let (conn, plan, _) = setup();
        assert!(prepare_move(&conn, &plan, 0, &uri("arbitrary"), 1000).is_err());
        let target =
            uri(".Tidyr-quarantine%2Fsession-1").replace("primary%3ATest", "primary%3AOther");
        assert!(prepare_move(&conn, &plan, 0, &target, 1000).is_err());
    }

    #[test]
    fn interrupted_move_is_recovered_without_replaying_or_shortening_retention() {
        let (conn, plan, target) = setup();
        let record = prepare_move(&conn, &plan, 0, &target, 1000).unwrap();
        mark_moving(
            &conn,
            record.id,
            &record.original,
            true,
            Some(&plan.documents[0]),
        )
        .unwrap();
        let mut actual = record.original.clone();
        actual.source = SourceId::Saf {
            uri: uri(".Tidyr-quarantine%2Fsession-1%2Fduplicate"),
            tree_uri: format!("{AUTHORITY}/tree/primary%3ATest"),
        };
        actual.parent_uri = target;
        let recovered = reconcile_operation(&conn, record.id, None, Some(&actual), 2000).unwrap();
        assert_eq!(recovered.state, OperationState::Moved);
        assert_eq!(recovered.actual_destination, Some(actual));
        assert!(purge_candidate(&conn, record.id, 2000 + 30 * 86_400 - 1, 30).is_err());
    }

    #[test]
    fn ambiguous_or_changed_provider_observations_never_authorize_restore() {
        let (conn, plan, target) = setup();
        let record = prepare_move(&conn, &plan, 0, &target, 1000).unwrap();
        mark_moving(
            &conn,
            record.id,
            &record.original,
            true,
            Some(&plan.documents[0]),
        )
        .unwrap();
        let mut other = record.original.clone();
        other.parent_uri = target;
        other.hash = blake3::hash(b"xyz").to_hex().to_string();
        let recovered = reconcile_operation(&conn, record.id, None, Some(&other), 2000).unwrap();
        assert_eq!(recovered.state, OperationState::Unknown);
        assert!(prepare_restore(&conn, record.id, &other, true).is_err());
        let recovered =
            reconcile_operation(&conn, record.id, Some(&record.original), Some(&other), 2001)
                .unwrap();
        assert_eq!(recovered.state, OperationState::Unknown);
    }

    #[test]
    fn interrupted_restore_and_denied_move_recover_from_verified_locations() {
        let (conn, plan, target) = setup();
        let (id, actual) = move_item(&conn, &plan, &target);
        prepare_restore(&conn, id, &actual, true).unwrap();
        mark_unknown(&conn, id).unwrap();
        let recovered =
            reconcile_operation(&conn, id, Some(&plan.documents[1]), None, 2000).unwrap();
        assert_eq!(recovered.state, OperationState::Restored);
        assert_eq!(recovered.restored_document, Some(plan.documents[1].clone()));

        let fresh = prepare_move(&conn, &plan, 0, &target, 2001);
        // A plan action is immutable and cannot be reused for another operation.
        assert!(fresh.is_err());
        let (conn, plan, target) = setup();
        let record = prepare_move(&conn, &plan, 0, &target, 1000).unwrap();
        mark_moving(
            &conn,
            record.id,
            &record.original,
            true,
            Some(&plan.documents[0]),
        )
        .unwrap();
        let recovered =
            reconcile_operation(&conn, record.id, Some(&record.original), None, 2000).unwrap();
        assert_eq!(recovered.state, OperationState::NotApplied);
    }

    #[test]
    fn interrupted_purge_requires_a_preexisting_validated_purge_intent() {
        let (conn, plan, target) = setup();
        let (id, actual) = move_item(&conn, &plan, &target);
        let expiry = 1001 + 30 * 86_400;
        prepare_purge(&conn, id, &actual, expiry, 30).unwrap();
        let recovered = reconcile_operation(&conn, id, None, None, expiry + 1).unwrap();
        assert_eq!(recovered.state, OperationState::Purged);

        let (conn, plan, target) = setup();
        let record = prepare_move(&conn, &plan, 0, &target, 1000).unwrap();
        mark_moving(
            &conn,
            record.id,
            &record.original,
            true,
            Some(&plan.documents[0]),
        )
        .unwrap();
        let recovered = reconcile_operation(&conn, record.id, None, None, expiry + 1).unwrap();
        assert_eq!(recovered.state, OperationState::Unknown);
    }

    #[test]
    fn missing_or_changed_keeper_blocks_quarantine_before_mutation_authority() {
        let (conn, plan, target) = setup();
        let record = prepare_move(&conn, &plan, 0, &target, 1000).unwrap();
        assert!(mark_moving(&conn, record.id, &record.original, true, None).is_err());
        let mut changed = plan.documents[0].clone();
        changed.hash = blake3::hash(b"xyz").to_hex().to_string();
        assert!(mark_moving(&conn, record.id, &record.original, true, Some(&changed)).is_err());
        assert_eq!(
            load_operation(&conn, record.id).unwrap().state,
            OperationState::Prepared
        );
        mark_moving(
            &conn,
            record.id,
            &record.original,
            true,
            Some(&plan.documents[0]),
        )
        .unwrap();
    }
}
