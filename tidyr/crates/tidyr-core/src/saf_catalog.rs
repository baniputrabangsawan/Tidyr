//! Disk-indexed SAF review rows feeding the existing SAF journal/state machine.
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::catalog::{Page, PAGE_SIZE};
use crate::saf::{self, ActionKind, Document, MoveRecord, SafAction, SafPlan};
use crate::{Error, Result};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionRow {
    /// Stable persisted index; never the position in a response page.
    pub index: usize,
    pub document: Document,
    pub action: SafAction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageAction {
    pub index: usize,
    pub document_index: usize,
    pub kind: ActionKind,
    pub selected: bool,
    pub destination_by_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafPlanPage {
    pub id: String,
    pub revision: u64,
    pub documents: Vec<Document>,
    pub actions: Vec<PageAction>,
    pub next: Option<i64>,
    pub files_found: usize,
    pub action_count: usize,
    pub selected_count: usize,
    pub selected_bytes: u64,
    pub quarantine_count: usize,
}

fn reject(message: &str) -> Error {
    Error::ActionFailed(message.into())
}

pub fn initialize(conn: &Connection) -> Result<()> {
    saf::init_schema(conn)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS saf_catalog_plans (
            id TEXT PRIMARY KEY, revision INTEGER NOT NULL, status TEXT NOT NULL, root TEXT);
         CREATE TABLE IF NOT EXISTS saf_catalog_rows (
            plan_id TEXT NOT NULL, idx INTEGER NOT NULL, source_key TEXT NOT NULL,
            size INTEGER NOT NULL, hash TEXT NOT NULL, document TEXT NOT NULL,
            kind TEXT NOT NULL, selected INTEGER NOT NULL, action TEXT NOT NULL,
            PRIMARY KEY(plan_id,idx), UNIQUE(plan_id,source_key));
         CREATE INDEX IF NOT EXISTS saf_catalog_hash ON saf_catalog_rows(plan_id,size,hash,idx);
         CREATE INDEX IF NOT EXISTS saf_catalog_selected ON saf_catalog_rows(plan_id,selected,kind,idx);
         CREATE TABLE IF NOT EXISTS saf_reviewed_rows (
            plan_id TEXT NOT NULL, revision INTEGER NOT NULL, idx INTEGER NOT NULL,
            document TEXT NOT NULL, action TEXT NOT NULL,
            PRIMARY KEY(plan_id,revision,idx));"
    )?;
    Ok(())
}

pub(crate) fn is_indexed(conn: &Connection, id: &str) -> Result<bool> {
    let exists: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='saf_catalog_plans')", [], |r|r.get(0))?;
    if !exists {
        return Ok(false);
    }
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM saf_catalog_plans WHERE id=?1)",
        [id],
        |r| r.get(0),
    )?)
}
pub(crate) fn frozen_root(conn: &Connection, id: &str) -> Result<Option<String>> {
    if !is_indexed(conn, id)? {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            "SELECT root FROM saf_catalog_plans WHERE id=?1 AND status='frozen'",
            [id],
            |row| row.get(0),
        )
        .optional()?
        .flatten())
}

fn require(conn: &Connection, id: &str, revision: u64, statuses: &[&str]) -> Result<()> {
    let (actual, status): (u64, String) = conn.query_row(
        "SELECT revision,status FROM saf_catalog_plans WHERE id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if revision != actual || !statuses.contains(&status.as_str()) {
        return Err(reject("SAF reviewed revision is stale or not ready"));
    }
    Ok(())
}

pub fn begin(conn: &Connection, id: &str) -> Result<()> {
    initialize(conn)?;
    // Reuse the sole SAF identity and document validation policy.
    saf::build_plan(id, 1, Vec::new(), &[], false)?;
    conn.execute(
        "INSERT INTO saf_catalog_plans(id,revision,status) VALUES(?1,1,'building')",
        [id],
    )?;
    Ok(())
}

/// Append one validated original snapshot. Duplicate decisions are delegated to
/// build_plan with a constant-size keeper/candidate pair, not reimplemented.
pub fn append(
    conn: &Connection,
    id: &str,
    index: i64,
    document: Document,
    organize: bool,
) -> Result<()> {
    require(conn, id, 1, &["building"])?;
    if index <= 0 {
        return Err(reject("Invalid SAF row index"));
    }
    let root = saf::tree_root_document_uri(&document.source)?;
    let previous_root: Option<String> = conn.query_row(
        "SELECT root FROM saf_catalog_plans WHERE id=?1",
        [id],
        |r| r.get(0),
    )?;
    if previous_root.as_ref().is_some_and(|saved| saved != &root) {
        return Err(reject("SAF documents belong to different tree grants"));
    }
    let keeper: Option<String> = conn.query_row(
        "SELECT document FROM saf_catalog_rows WHERE plan_id=?1 AND size=?2 AND hash=?3 AND hash<>'' ORDER BY idx LIMIT 1",
        params![id,document.size as i64,document.hash], |r|r.get(0),
    ).optional()?;
    let mut action = if let Some(keeper) = keeper {
        let pair = saf::build_plan(
            id,
            1,
            vec![serde_json::from_str(&keeper)?, document.clone()],
            &[vec![0, 1]],
            organize,
        )?;
        pair.actions
            .into_iter()
            .find(|a| a.kind == ActionKind::Quarantine)
            .ok_or(Error::EmptyKeeper)?
    } else {
        saf::organization_action(&document, organize)?
    };
    action.document_index = 0;
    let kind = match action.kind {
        ActionKind::Organize => "organize",
        ActionKind::Quarantine => "quarantine",
    };
    conn.execute("INSERT INTO saf_catalog_rows(plan_id,idx,source_key,size,hash,document,kind,selected,action) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![id,index,saf::source_identity(&document.source)?.1,document.size as i64,document.hash,serde_json::to_string(&document)?,kind,action.selected,serde_json::to_string(&action)?])?;
    conn.execute(
        "UPDATE saf_catalog_plans SET root=?1 WHERE id=?2 AND root IS NULL",
        params![root, id],
    )?;
    Ok(())
}

pub fn finish(conn: &Connection, id: &str) -> Result<()> {
    require(conn, id, 1, &["building"])?;
    conn.execute(
        "UPDATE saf_catalog_plans SET status='ready' WHERE id=?1",
        [id],
    )?;
    Ok(())
}

pub fn page(conn: &Connection, id: &str, revision: u64, after: i64) -> Result<SafPlanPage> {
    require(conn, id, revision, &["ready", "frozen"])?;
    let mut statement = conn.prepare_cached("SELECT idx,document,action FROM saf_catalog_rows WHERE plan_id=?1 AND idx>?2 ORDER BY idx LIMIT 128")?;
    let rows = statement.query_map(params![id, after], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut documents = Vec::new();
    let mut actions = Vec::new();
    let mut last = after;
    for row in rows {
        let (index, document, action) = row?;
        let action: SafAction = serde_json::from_str(&action)?;
        last = index;
        actions.push(PageAction {
            index: index as usize,
            document_index: documents.len(),
            kind: action.kind,
            selected: action.selected,
            destination_by_type: action.destination_by_type,
        });
        documents.push(serde_json::from_str(&document)?);
    }
    let more: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM saf_catalog_rows WHERE plan_id=?1 AND idx>?2)",
        params![id, last],
        |r| r.get(0),
    )?;
    let (files_found,selected_count,selected_bytes,quarantine_count) = conn.query_row(
        "SELECT count(*),coalesce(sum(selected),0),coalesce(sum(CASE WHEN selected=1 THEN size ELSE 0 END),0),coalesce(sum(CASE WHEN selected=1 AND kind='quarantine' THEN 1 ELSE 0 END),0) FROM saf_catalog_rows WHERE plan_id=?1",[id],
        |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
    Ok(SafPlanPage {
        id: id.into(),
        revision,
        documents,
        actions,
        next: more.then_some(last),
        files_found,
        action_count: files_found,
        selected_count,
        selected_bytes,
        quarantine_count,
    })
}

pub fn set_selection(
    conn: &Connection,
    id: &str,
    revision: u64,
    index: usize,
    selected: bool,
    snapshot: Option<&Document>,
) -> Result<u64> {
    let tx = conn.unchecked_transaction()?;
    require(&tx, id, revision, &["ready"])?;
    if selected {
        let payload: String = tx.query_row(
            "SELECT document FROM saf_catalog_rows WHERE plan_id=?1 AND idx=?2",
            params![id, index as i64],
            |r| r.get(0),
        )?;
        let mut expected: Document = serde_json::from_str(&payload)?;
        if expected.hash.is_empty() {
            let current =
                snapshot.ok_or_else(|| reject("Selected SAF action requires a full snapshot"))?;
            expected.hash = current.hash.clone();
            saf::verify_snapshot(&expected, current)?;
            tx.execute(
                "UPDATE saf_catalog_rows SET document=?1,hash=?2 WHERE plan_id=?3 AND idx=?4",
                params![
                    serde_json::to_string(current)?,
                    current.hash,
                    id,
                    index as i64
                ],
            )?;
        }
        saf::verify_snapshot(&expected, &expected)?;
    }
    let payload: String = tx.query_row(
        "SELECT action FROM saf_catalog_rows WHERE plan_id=?1 AND idx=?2",
        params![id, index as i64],
        |r| r.get(0),
    )?;
    let mut action: SafAction = serde_json::from_str(&payload)?;
    action.selected = selected;

    tx.execute(
        "UPDATE saf_catalog_rows SET selected=?1,action=?2 WHERE plan_id=?3 AND idx=?4",
        params![selected, serde_json::to_string(&action)?, id, index as i64],
    )?;
    tx.execute(
        "UPDATE saf_catalog_plans SET revision=revision+1 WHERE id=?1",
        [id],
    )?;
    tx.commit()?;
    Ok(revision + 1)
}
pub fn document(conn: &Connection, id: &str, revision: u64, index: usize) -> Result<Document> {
    require(conn, id, revision, &["ready"])?;
    let payload: String = conn.query_row(
        "SELECT document FROM saf_catalog_rows WHERE plan_id=?1 AND idx=?2",
        params![id, index as i64],
        |r| r.get(0),
    )?;
    Ok(serde_json::from_str(&payload)?)
}

/// One transaction makes every selected full original/action snapshot durable
/// before even folder creation is allowed. A frozen plan can never be replayed.
pub fn freeze(conn: &Connection, id: &str, revision: u64) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    require(&tx, id, revision, &["ready"])?;
    tx.execute("INSERT INTO saf_reviewed_rows(plan_id,revision,idx,document,action) SELECT plan_id,?1,idx,document,action FROM saf_catalog_rows WHERE plan_id=?2 AND selected=1",params![revision,id])?;
    tx.execute(
        "UPDATE saf_catalog_plans SET status='frozen' WHERE id=?1",
        [id],
    )?;
    tx.commit()?;
    Ok(())
}

pub fn selected_page(
    conn: &Connection,
    id: &str,
    revision: u64,
    after: i64,
    kind: ActionKind,
) -> Result<Page<ActionRow>> {
    require(conn, id, revision, &["frozen"])?;
    let kind = match kind {
        ActionKind::Quarantine => "quarantine",
        ActionKind::Organize => "organize",
    };
    let mut statement = conn.prepare_cached("SELECT r.idx,r.document,r.action FROM saf_reviewed_rows r JOIN saf_catalog_rows a ON a.plan_id=r.plan_id AND a.idx=r.idx WHERE r.plan_id=?1 AND r.revision=?2 AND r.idx>?3 AND a.kind=?4 ORDER BY r.idx LIMIT 128")?;
    let rows = statement.query_map(params![id, revision, after, kind], |r| {
        Ok((
            r.get::<_, usize>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut items = Vec::new();
    for row in rows {
        let (index, document, action) = row?;
        items.push(ActionRow {
            index,
            document: serde_json::from_str(&document)?,
            action: serde_json::from_str(&action)?,
        });
    }
    let next = if items.len() == PAGE_SIZE {
        items.last().map(|r| r.index as i64)
    } else {
        None
    };
    Ok(Page { items, next })
}

pub fn keepers_page(
    conn: &Connection,
    id: &str,
    revision: u64,
    index: usize,
    after: i64,
) -> Result<Page<(i64, Document)>> {
    require(conn, id, revision, &["frozen"])?;
    let mut statement=conn.prepare_cached(
        "SELECT k.idx,k.document FROM saf_catalog_rows original JOIN saf_catalog_rows k ON k.plan_id=original.plan_id AND k.size=original.size AND k.hash=original.hash WHERE original.plan_id=?1 AND original.idx=?2 AND k.idx<>original.idx AND k.idx>?3 AND NOT(k.selected=1 AND k.kind='quarantine') ORDER BY k.idx LIMIT 128")?;
    let rows = statement.query_map(params![id, index as i64, after], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut items = Vec::new();
    for row in rows {
        let (index, payload) = row?;
        items.push((index, serde_json::from_str(&payload)?));
    }
    let next = if items.len() == PAGE_SIZE {
        items.last().map(|r| r.0)
    } else {
        None
    };
    Ok(Page { items, next })
}

pub(crate) fn verify_keeper(
    conn: &Connection,
    id: &str,
    revision: u64,
    index: usize,
    keeper: &Document,
) -> Result<()> {
    require(conn, id, revision, &["frozen"])?;
    let payload: Option<String> = conn.query_row(
        "SELECT k.document FROM saf_catalog_rows original JOIN saf_catalog_rows k ON k.plan_id=original.plan_id AND k.size=original.size AND k.hash=original.hash WHERE original.plan_id=?1 AND original.idx=?2 AND k.idx<>original.idx AND k.source_key=?3 AND NOT(k.selected=1 AND k.kind='quarantine')",
        params![id,index as i64,saf::source_identity(&keeper.source)?.1],|r|r.get(0),
    ).optional()?;
    let expected: Document = serde_json::from_str(&payload.ok_or(Error::EmptyKeeper)?)?;
    saf::verify_snapshot(&expected, keeper)
}

pub fn prepare_move(
    conn: &Connection,
    id: &str,
    revision: u64,
    index: usize,
    target: &str,
    now: i64,
) -> Result<MoveRecord> {
    require(conn, id, revision, &["frozen"])?;
    let (document, action): (String, String) = conn.query_row(
        "SELECT document,action FROM saf_reviewed_rows WHERE plan_id=?1 AND revision=?2 AND idx=?3",
        params![id, revision, index as i64],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let plan = SafPlan {
        schema_version: saf::SCHEMA_VERSION,
        id: id.into(),
        revision,
        documents: vec![serde_json::from_str(&document)?],
        actions: vec![serde_json::from_str(&action)?],
    };
    saf::prepare_reviewed_move(conn, &plan, 0, index, target, now)
}
