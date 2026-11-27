//! Hash cache (SQLite): keyed by (source key, size, mtime) so a second scan
//! is fast and Android sources (content URIs) cache alongside paths.
//!
//! Stores full BLAKE3 hashes plus versioned size/head/tail partial hashes.
//! Desktop databases created before the source-key change keep working: the
//! `path` column is reused verbatim as the key column, and path keys are
//! prefixed `path:` only on write, so old rows simply miss and rehash once.

use std::path::Path;

use rusqlite::{params, Connection};

use crate::Result;

/// Open (creating if needed) the cache database at `db_path`.
pub fn open(db_path: &Path) -> Result<Connection> {
    if let Some(parent) = db_path.parent() {
        crate::backend::FsBackend::create_dir_all(parent)?;
    }
    let conn = Connection::open(db_path)?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        CREATE TABLE IF NOT EXISTS hashes (
            path TEXT NOT NULL,
            size INTEGER NOT NULL,
            mtime INTEGER NOT NULL,
            full_hash TEXT NOT NULL,
            partial_hash TEXT NOT NULL DEFAULT '',
            PRIMARY KEY (path, size, mtime)
        );",
    )?;
    // Migrate only when the column is absent; do not swallow real SQL errors.
    let has_partial: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('hashes') WHERE name = 'partial_hash')",
        [],
        |row| row.get(0),
    )?;
    if !has_partial {
        conn.execute(
            "ALTER TABLE hashes ADD COLUMN partial_hash TEXT NOT NULL DEFAULT ''",
            [],
        )?;
    }
    Ok(conn)
}

/// Look up a cached full hash. Returns None on any miss.
pub fn get_full(conn: &Connection, key: &str, size: u64, mtime: i64) -> Option<String> {
    conn.prepare_cached("SELECT full_hash FROM hashes WHERE path = ?1 AND size = ?2 AND mtime = ?3")
        .ok()?
        .query_row(params![key, size as i64, mtime], |row| {
            row.get::<_, String>(0)
        })
        .ok()
}

/// Look up a cached partial hash. Returns None on any miss.
pub fn get_partial(conn: &Connection, key: &str, size: u64, mtime: i64) -> Option<String> {
    let s: String = conn
        .prepare_cached(
            "SELECT partial_hash FROM hashes WHERE path = ?1 AND size = ?2 AND mtime = ?3",
        )
        .ok()?
        .query_row(params![key, size as i64, mtime], |row| row.get(0))
        .ok()?;
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Insert or replace a hash record.
pub fn put(
    conn: &Connection,
    key: &str,
    size: u64,
    mtime: i64,
    full_hash: &str,
    partial_hash: &str,
) -> Result<()> {
    conn.prepare_cached(
        "INSERT OR REPLACE INTO hashes (path, size, mtime, full_hash, partial_hash)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![key, size as i64, mtime, full_hash, partial_hash])?;
    Ok(())
}

/// Validate the DB handle is usable; maps rusqlite errors into [`Error`].
pub fn ping(conn: &Connection) -> Result<()> {
    conn.query_row("SELECT 1", [], |_| Ok(()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_mtime_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("cache.db");
        let conn = open(&db).unwrap();
        let k = "path:/x/a.txt";
        assert!(get_full(&conn, k, 5, 100).is_none());
        put(&conn, k, 5, 100, "abc", "par").unwrap();
        assert_eq!(get_full(&conn, k, 5, 100).as_deref(), Some("abc"));
        assert_eq!(get_partial(&conn, k, 5, 100).as_deref(), Some("par"));
        // Changed mtime invalidates.
        assert!(get_full(&conn, k, 5, 101).is_none());
        ping(&conn).unwrap();
    }
}

#[cfg(test)]
mod migration_tests {
    use super::*;

    #[test]
    fn legacy_cache_keeps_full_hashes_and_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE hashes (
                path TEXT NOT NULL, size INTEGER NOT NULL, mtime INTEGER NOT NULL,
                full_hash TEXT NOT NULL, PRIMARY KEY (path, size, mtime)
            );
            INSERT INTO hashes VALUES ('path:/a', 4, 7, 'full');",
        )
        .unwrap();
        drop(conn);
        for _ in 0..2 {
            let conn = open(&path).unwrap();
            assert_eq!(get_full(&conn, "path:/a", 4, 7).as_deref(), Some("full"));
            assert!(get_partial(&conn, "path:/a", 4, 7).is_none());
        }
    }
}
