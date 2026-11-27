//! Undo journal (SQLite): every action is recorded BEFORE execution
//! (write-ahead), then marked done. On startup an interrupted session can be
//! rolled back or finished.

use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;

use chrono::Local;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

use crate::plan::{Action, Category};
use crate::{Error, Result};

/// Session lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    InProgress,
    Done,
    Undone,
    RolledBack,
}

impl SessionStatus {
    fn as_str(self) -> &'static str {
        match self {
            SessionStatus::InProgress => "in_progress",
            SessionStatus::Done => "done",
            SessionStatus::Undone => "undone",
            SessionStatus::RolledBack => "rolled_back",
        }
    }
    fn from_str(s: &str) -> Self {
        match s {
            "done" => SessionStatus::Done,
            "undone" => SessionStatus::Undone,
            "rolled_back" => SessionStatus::RolledBack,
            _ => SessionStatus::InProgress,
        }
    }
}

/// One journaled action entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JournalEntry {
    pub id: i64,
    pub action: Action,
    pub category: Category,
    /// Inverse data needed for undo (e.g. quarantine record id).
    pub undo_data: serde_json::Value,
    pub done: bool,
}

/// A session shown on the "Riwayat" screen.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    pub started_at: String,
    pub status: SessionStatus,
    pub files_moved: usize,
    pub files_quarantined: usize,
    pub label: String,
}

/// Open (creating if needed) the journal database.
///
/// Schema history (additive only; old databases keep working):
/// - v1: sessions + entries (desktop filesystem actions).
/// - v2: adds `sessions.platform` ("desktop" default) and
///   `sessions.request_id` (Android system-dialog correlation, NULL until
///   the coordinator submits a batch).
pub fn open(db_path: &Path) -> Result<Connection> {
    if let Some(parent) = db_path.parent() {
        crate::backend::FsBackend::create_dir_all(parent)?;
    }
    let mut conn = Connection::open(db_path)?;
    {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > 2 {
            return Err(Error::ActionFailed(format!(
                "unsupported journal schema version {version}"
            )));
        }
        if version == 0 {
            // Original desktop journals had no user_version. This also
            // recognizes the unversioned additive platform-column draft.
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS sessions (
                    id TEXT PRIMARY KEY,
                    started_at TEXT NOT NULL,
                    status TEXT NOT NULL,
                    files_moved INTEGER NOT NULL DEFAULT 0,
                    files_quarantined INTEGER NOT NULL DEFAULT 0,
                    label TEXT NOT NULL DEFAULT ''
                );
                CREATE TABLE IF NOT EXISTS entries (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    session_id TEXT NOT NULL,
                    action TEXT NOT NULL,
                    category TEXT NOT NULL,
                    undo_data TEXT NOT NULL DEFAULT '{}',
                    done INTEGER NOT NULL DEFAULT 0
                );",
            )?;
        }
        if version < 2 {
            let columns = {
                let mut stmt = tx.prepare("PRAGMA table_info(sessions)")?;
                let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
                rows.collect::<std::result::Result<Vec<_>, _>>()?
            };
            if !columns.iter().any(|name| name == "platform") {
                tx.execute(
                    "ALTER TABLE sessions ADD COLUMN platform TEXT NOT NULL DEFAULT 'desktop'",
                    [],
                )?;
            }
            if !columns.iter().any(|name| name == "request_id") {
                tx.execute("ALTER TABLE sessions ADD COLUMN request_id TEXT", [])?;
            }
        }
        // Validate before marking a migration complete; malformed schemas
        // must leave both their columns and version untouched on rollback.
        tx.prepare("SELECT id, started_at, status, files_moved, files_quarantined, label, platform, request_id FROM sessions LIMIT 0")?;
        tx.prepare(
            "SELECT id, session_id, action, category, undo_data, done FROM entries LIMIT 0",
        )?;
        tx.pragma_update(None, "user_version", 2)?;
        tx.commit()?;
    }
    // WAL NORMAL commits survive process death; sudden power loss is outside
    // this recovery contract. Avoid a device flush for every action record.
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
    Ok(conn)
}

/// Start a session; returns the session id.
pub fn begin_session(conn: &Connection, label: &str) -> Result<String> {
    let id = format!("{}-{}", Local::now().format("%Y%m%d-%H%M%S"), rand_suffix());
    conn.execute(
        "INSERT INTO sessions (id, started_at, status, label) VALUES (?1, ?2, 'in_progress', ?3)",
        params![id, Local::now().to_rfc3339(), label],
    )?;
    Ok(id)
}

/// Start a session tagged with its platform (desktop or android) and an
/// optional system-request id for dialog correlation. Purely additive:
/// desktop callers keep using [`begin_session`].
pub fn begin_session_platform(
    conn: &Connection,
    label: &str,
    platform: &str,
    request_id: Option<&str>,
) -> Result<String> {
    let id = format!("{}-{}", Local::now().format("%Y%m%d-%H%M%S"), rand_suffix());
    conn.execute(
        "INSERT INTO sessions (id, started_at, status, label, platform, request_id)
         VALUES (?1, ?2, 'in_progress', ?3, ?4, ?5)",
        params![id, Local::now().to_rfc3339(), label, platform, request_id],
    )?;
    Ok(id)
}

/// Record an action BEFORE executing it. Returns the entry id.
pub fn record_before(
    conn: &Connection,
    session_id: &str,
    action: &Action,
    category: Category,
    undo_data: &serde_json::Value,
) -> Result<i64> {
    let action_json = serde_json::to_string(action)?;
    let cat = serde_json::to_string(&category)?;
    let undo = undo_data.to_string();
    conn.execute(
        "INSERT INTO entries (session_id, action, category, undo_data) VALUES (?1, ?2, ?3, ?4)",
        params![session_id, action_json, cat, undo],
    )?;
    Ok(conn.last_insert_rowid())
}

fn require_updated_row(changed: usize) -> Result<()> {
    if changed != 1 {
        return Err(Error::Journal(rusqlite::Error::QueryReturnedNoRows));
    }
    Ok(())
}

/// Mark an entry done AFTER successful execution.
pub fn mark_done(conn: &Connection, entry_id: i64) -> Result<()> {
    let changed = conn.execute(
        "UPDATE entries SET done = 1 WHERE id = ?1",
        params![entry_id],
    )?;
    require_updated_row(changed)?;
    Ok(())
}

/// Attach undo data (e.g. quarantine record id) to a specific entry.
/// Always addressed by entry id — never by LIKE matching, which could hit
/// several entries with the same file name in different folders.
pub fn set_undo_data(
    conn: &Connection,
    entry_id: i64,
    undo_data: &serde_json::Value,
) -> Result<()> {
    let changed = conn.execute(
        "UPDATE entries SET undo_data = ?1 WHERE id = ?2",
        params![undo_data.to_string(), entry_id],
    )?;
    require_updated_row(changed)?;
    Ok(())
}

/// Finish a session with counts for the Riwayat screen.
pub fn finish_session(
    conn: &Connection,
    session_id: &str,
    files_moved: usize,
    files_quarantined: usize,
) -> Result<()> {
    let changed = conn.execute(
        "UPDATE sessions SET status = CASE WHEN EXISTS (SELECT 1 FROM entries WHERE session_id = ?3 AND done = 0) THEN 'in_progress' ELSE 'done' END, files_moved = ?1, files_quarantined = ?2 WHERE id = ?3",
        params![files_moved as i64, files_quarantined as i64, session_id],
    )?;
    require_updated_row(changed)?;
    Ok(())
}

/// Mark a session undone / rolled back.
pub fn set_session_status(
    conn: &Connection,
    session_id: &str,
    status: SessionStatus,
) -> Result<()> {
    let changed = conn.execute(
        "UPDATE sessions SET status = ?1 WHERE id = ?2",
        params![status.as_str(), session_id],
    )?;
    require_updated_row(changed)?;
    Ok(())
}

/// Sessions that were interrupted mid-apply (crash recovery).
pub fn interrupted_sessions(conn: &Connection) -> Result<Vec<SessionInfo>> {
    let mut stmt = conn.prepare(
        "SELECT id, started_at, status, files_moved, files_quarantined, label
         FROM sessions WHERE status = 'in_progress' ORDER BY started_at DESC",
    )?;
    query_sessions(&mut stmt)
}

/// All sessions, newest first.
pub fn list_sessions(conn: &Connection) -> Result<Vec<SessionInfo>> {
    let mut stmt = conn.prepare(
        "SELECT id, started_at, status, files_moved, files_quarantined, label
         FROM sessions ORDER BY started_at DESC",
    )?;
    query_sessions(&mut stmt)
}

fn query_sessions(stmt: &mut rusqlite::Statement<'_>) -> Result<Vec<SessionInfo>> {
    let rows = stmt.query_map([], |row| {
        Ok(SessionInfo {
            id: row.get(0)?,
            started_at: row.get(1)?,
            status: SessionStatus::from_str(&row.get::<_, String>(2)?),
            files_moved: row.get::<_, i64>(3)? as usize,
            files_quarantined: row.get::<_, i64>(4)? as usize,
            label: row.get(5)?,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// Entries of a session in execution order (for undo: reverse this).
pub fn session_entries(conn: &Connection, session_id: &str) -> Result<Vec<JournalEntry>> {
    let mut stmt = conn.prepare(
        "SELECT id, action, category, undo_data, done FROM entries WHERE session_id = ?1 ORDER BY id ASC",
    )?;
    let mut rows = stmt.query(params![session_id])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let action_json: String = row.get(1)?;
        let cat_json: String = row.get(2)?;
        let undo_json: String = row.get(3)?;
        out.push(JournalEntry {
            id: row.get(0)?,
            action: serde_json::from_str(&action_json)?,
            category: serde_json::from_str(&cat_json)?,
            undo_data: serde_json::from_str(&undo_json)?,
            done: row.get::<_, i64>(4)? != 0,
        });
    }
    Ok(out)
}

/// Bounded keyset cursor in forward or recovery order. The initial reverse
/// cursor is i64::MAX; subsequent cursors are the last returned entry ID.
pub fn entries_page(
    conn: &Connection,
    session_id: &str,
    after: i64,
    limit: usize,
    descending: bool,
) -> Result<Vec<JournalEntry>> {
    let sql = if descending {
        "SELECT id,action,category,undo_data,done FROM entries WHERE session_id=?1 AND id<?2 ORDER BY id DESC LIMIT ?3"
    } else {
        "SELECT id,action,category,undo_data,done FROM entries WHERE session_id=?1 AND id>?2 ORDER BY id LIMIT ?3"
    };
    let mut stmt = conn.prepare_cached(sql)?;
    let mut rows = stmt.query(params![session_id, after, limit.clamp(1, 128) as i64])?;
    let mut entries = Vec::with_capacity(limit.clamp(1, 128));
    while let Some(row) = rows.next()? {
        entries.push(JournalEntry {
            id: row.get(0)?,
            action: serde_json::from_str(&row.get::<_, String>(1)?)?,
            category: serde_json::from_str(&row.get::<_, String>(2)?)?,
            undo_data: serde_json::from_str(&row.get::<_, String>(3)?)?,
            done: row.get(4)?,
        });
    }
    Ok(entries)
}

fn rand_suffix() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    format!("{n:08x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_sessions_roundtrip_and_migrate() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&dir.path().join("journal.db")).unwrap();
        // Desktop session via the legacy function: platform defaults.
        let desktop = begin_session(&conn, "desktop run").unwrap();
        // Android session with a request id for dialog correlation.
        let android = begin_session_platform(&conn, "scan", "android", Some("req-1")).unwrap();
        assert_ne!(desktop, android);
        // Both sessions are visible as interrupted (nothing marked done).
        let interrupted = interrupted_sessions(&conn).unwrap();
        assert_eq!(interrupted.len(), 2);
    }

    #[test]
    fn legacy_schema_with_entries_migrates_and_reopens() {
        for version in [0, 1] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("legacy.db");
            let old = Connection::open(&path).unwrap();
            old.execute_batch(
                "CREATE TABLE sessions (
                    id TEXT PRIMARY KEY, started_at TEXT NOT NULL, status TEXT NOT NULL,
                    files_moved INTEGER NOT NULL DEFAULT 0,
                    files_quarantined INTEGER NOT NULL DEFAULT 0,
                    label TEXT NOT NULL DEFAULT ''
                );
                CREATE TABLE entries (
                    id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL,
                    action TEXT NOT NULL, category TEXT NOT NULL,
                    undo_data TEXT NOT NULL DEFAULT '{}', done INTEGER NOT NULL DEFAULT 0
                );
                INSERT INTO sessions VALUES ('legacy', '2025-01-01', 'done', 2, 1, 'old');",
            )
            .unwrap();
            old.pragma_update(None, "user_version", version).unwrap();
            let action = Action::Move {
                from: PathBuf::from("/old"),
                to: PathBuf::from("/new"),
            };
            let entry_id = record_before(
                &old,
                "legacy",
                &action,
                Category::Rapikan,
                &serde_json::json!({"kept": true}),
            )
            .unwrap();
            mark_done(&old, entry_id).unwrap();
            drop(old);
            for _ in 0..2 {
                let conn = open(&path).unwrap();
                let version: i64 = conn
                    .pragma_query_value(None, "user_version", |r| r.get(0))
                    .unwrap();
                assert_eq!(version, 2);
                let sessions = list_sessions(&conn).unwrap();
                assert_eq!(sessions.len(), 1);
                assert_eq!(sessions[0].files_moved, 2);
                assert_eq!(sessions[0].status, SessionStatus::Done);
                let entries = session_entries(&conn, "legacy").unwrap();
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].id, entry_id);
                assert_eq!(
                    serde_json::to_value(&entries[0].action).unwrap(),
                    serde_json::to_value(&action).unwrap()
                );
                assert!(entries[0].done);
                assert_eq!(entries[0].undo_data, serde_json::json!({"kept": true}));
                let platform: String = conn
                    .query_row(
                        "SELECT platform FROM sessions WHERE id = 'legacy'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(platform, "desktop");
            }
        }
    }

    #[test]
    fn future_schema_is_rejected_without_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("future.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE sentinel (value TEXT); INSERT INTO sentinel VALUES ('keep'); PRAGMA user_version = 99;").unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(open(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let tables: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 1);
    }

    #[test]
    fn failed_migration_rolls_back_added_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE sessions (id TEXT); PRAGMA user_version = 1;")
            .unwrap();
        assert!(open(&path).is_err());
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, 1);
        let columns: i64 = conn
            .query_row(
                "SELECT count(*) FROM pragma_table_info('sessions')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(columns, 1);
    }

    #[test]
    fn write_ahead_and_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&dir.path().join("journal.db")).unwrap();
        let sid = begin_session(&conn, "test").unwrap();
        // Recorded but never marked done -> simulates a crash mid-apply.
        let action = Action::Move {
            from: PathBuf::from("/a"),
            to: PathBuf::from("/b"),
        };
        record_before(
            &conn,
            &sid,
            &action,
            Category::Rapikan,
            &serde_json::json!({}),
        )
        .unwrap();
        let interrupted = interrupted_sessions(&conn).unwrap();
        assert_eq!(interrupted.len(), 1);
        assert_eq!(interrupted[0].id, sid);
        // Roll back -> no longer interrupted.
        set_session_status(&conn, &sid, SessionStatus::RolledBack).unwrap();
        assert!(interrupted_sessions(&conn).unwrap().is_empty());
    }

    #[test]
    fn entries_roundtrip_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&dir.path().join("j.db")).unwrap();
        let sid = begin_session(&conn, "t").unwrap();
        for i in 0..3 {
            let a = Action::DeleteEmptyDir {
                path: PathBuf::from(format!("/d/{i}")),
            };
            let id = record_before(
                &conn,
                &sid,
                &a,
                Category::FolderKosong,
                &serde_json::json!({}),
            )
            .unwrap();
            mark_done(&conn, id).unwrap();
        }
        let entries = session_entries(&conn, &sid).unwrap();
        assert_eq!(entries.len(), 3);
        assert!(entries.iter().all(|e| e.done));
        finish_session(&conn, &sid, 0, 0).unwrap();
        let all = list_sessions(&conn).unwrap();
        assert_eq!(all[0].status, SessionStatus::Done);
    }
}

#[cfg(test)]
mod safety_regressions {
    use super::*;

    #[test]
    fn safety_updates_require_an_existing_entry_or_session() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&dir.path().join("journal.db")).unwrap();
        assert!(mark_done(&conn, 123).is_err());
        assert!(set_undo_data(&conn, 123, &serde_json::json!({})).is_err());
        assert!(finish_session(&conn, "missing", 0, 0).is_err());
        assert!(set_session_status(&conn, "missing", SessionStatus::Undone).is_err());
    }
}
