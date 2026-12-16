//! Opt-in exact folder review. Logical tree sizes are not reclaimable savings.
//! Metadata-keyed hash reuse is not an atomic filesystem snapshot: same-size,
//! same-mtime edits can evade the catalog cache, just as in ordinary dedupe.
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::backend::{BackendEntry, EntryKind, FileBackend};
use crate::catalog::{PlanStore, PAGE_SIZE};
use crate::rules::Exclusions;
use crate::safety::{same_entry, scope_owned, source_metadata_checked, Scope};
use crate::scan::CancelFlag;
use crate::source::{ContentReader, SourceId};
use crate::Result;

const MAX_FILES: usize = 20_000;
const MAX_DIRS: usize = 10_000;
const MAX_DEPTH: usize = 128;
const MAX_BYTES: u64 = 256 * 1024 * 1024;
const MAX_GROUPS: usize = 2_048;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FolderDuplicatesConfig {
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderDuplicatesSummary {
    pub enabled: bool,
    pub checked: usize,
    pub skipped: usize,
    pub groups: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderDuplicateGroup {
    pub id: i64,
    pub folders: usize,
    /// Files per tree, not across all members.
    pub files: usize,
    /// Logical bytes per tree; never a savings estimate.
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderDuplicateMember {
    pub id: i64,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FolderDuplicateGroupsPage {
    pub items: Vec<FolderDuplicateGroup>,
    pub next: Option<i64>,
    pub total: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FolderDuplicateMembersPage {
    pub items: Vec<FolderDuplicateMember>,
    pub next: Option<i64>,
    pub total: usize,
}

fn check_cancel(cancel: &CancelFlag) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "folder review cancelled").into());
    }
    Ok(())
}

fn has_results(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='folder_duplicate_groups' AND type='table')",
        [], |row| row.get(0),
    )?)
}

// The shared source guard checks components before probing descendants. Scanned
// ancestors must additionally match their snapshots, not merely remain dirs.
fn unchanged<B: FileBackend>(
    conn: &Connection,
    backend: &B,
    scope: &Scope<'_>,
    recorded: &BackendEntry,
    cancel: &CancelFlag,
) -> Result<bool> {
    if !matches!(recorded.source, SourceId::Path { .. }) {
        return Ok(false);
    }
    let observed =
        source_metadata_checked(backend, scope, &recorded.file.path, cancel, &|entry| {
            if entry.kind != EntryKind::Directory {
                return Ok(true);
            }
            let snapshot: Option<Option<String>> = conn
                .query_row(
                    "SELECT backend FROM scan_dirs WHERE path=?1",
                    [entry.file.path.to_string_lossy()],
                    |row| row.get(0),
                )
                .optional()?;
            match snapshot {
                Some(Some(json)) => Ok(same_entry(&serde_json::from_str(&json)?, entry)),
                Some(None) => Ok(false),
                None => Ok(!scope.allows(&entry.file.path)),
            }
        })?;
    Ok(observed.is_some_and(|entry| same_entry(recorded, &entry)))
}

struct BoundedReader<'a, B> {
    backend: &'a B,
    limit: u64,
}
impl<B: FileBackend> ContentReader for BoundedReader<'_, B> {
    fn open_read(&self, source: &SourceId) -> io::Result<Box<dyn Read + Send>> {
        // An unchanged regular zero-byte file has no content to read. Still
        // use the sole full hasher, with before/after source guards.
        if self.limit == 0 {
            return Ok(Box::new(io::empty()));
        }
        Ok(Box::new(self.backend.open_read(source)?.take(self.limit)))
    }
}

fn name(path: &Path) -> Option<&[u8]> {
    path.file_name().map(|part| part.as_encoded_bytes())
}

fn relative_depth(scope: &Scope<'_>, path: &Path) -> Option<usize> {
    let path = crate::safety::scope_path(path);
    scope
        .roots
        .iter()
        .filter_map(|root| {
            path.strip_prefix(root)
                .ok()
                .map(|tail| tail.components().count())
        })
        .min()
}

impl PlanStore {
    pub fn detect_duplicate_folders<B: FileBackend>(
        &self,
        backend: &B,
        config: &FolderDuplicatesConfig,
        cancel: &CancelFlag,
    ) -> Result<FolderDuplicatesSummary> {
        let conn = self.connection();
        // Outside the transaction: a failed/cancelled attempt cannot revive old results.
        if has_results(conn)? {
            conn.execute_batch(
                "DELETE FROM folder_duplicate_members; DELETE FROM folder_duplicate_groups;
                DELETE FROM folder_duplicate_files; DELETE FROM folder_duplicate_nodes;",
            )?;
        }
        if !config.enabled {
            return Ok(FolderDuplicatesSummary::default());
        }
        check_cancel(cancel)?;
        let plan_id: String = conn.query_row(
            "SELECT plan_id FROM scan_state WHERE id=1 AND phase='ready'",
            [],
            |row| row.get(0),
        )?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS folder_duplicate_nodes (
                id INTEGER PRIMARY KEY,path TEXT UNIQUE NOT NULL,parent TEXT,name BLOB NOT NULL,
                digest TEXT,files INTEGER NOT NULL DEFAULT 0,bytes INTEGER NOT NULL DEFAULT 0);
             CREATE INDEX IF NOT EXISTS folder_duplicate_node_parent ON folder_duplicate_nodes(parent,name,id);
             CREATE INDEX IF NOT EXISTS folder_duplicate_digest ON folder_duplicate_nodes(digest,id);
             CREATE TABLE IF NOT EXISTS folder_duplicate_files (
                id INTEGER PRIMARY KEY,parent TEXT,name BLOB NOT NULL,alias TEXT NOT NULL,
                size INTEGER NOT NULL,mtime INTEGER NOT NULL,hash TEXT);
             CREATE INDEX IF NOT EXISTS folder_duplicate_file_parent ON folder_duplicate_files(parent,name,id);
             CREATE INDEX IF NOT EXISTS folder_duplicate_alias ON folder_duplicate_files(alias,size,mtime);
             CREATE TABLE IF NOT EXISTS folder_duplicate_groups (
                id INTEGER PRIMARY KEY AUTOINCREMENT,plan_id TEXT NOT NULL,digest TEXT NOT NULL,
                folders INTEGER NOT NULL,files INTEGER NOT NULL,bytes INTEGER NOT NULL);
             CREATE INDEX IF NOT EXISTS folder_duplicate_plan ON folder_duplicate_groups(plan_id,id);
             CREATE TABLE IF NOT EXISTS folder_duplicate_members (
                id INTEGER PRIMARY KEY AUTOINCREMENT,group_id INTEGER NOT NULL,path TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS folder_duplicate_member_group ON folder_duplicate_members(group_id,id);",
        )?;
        let tx = conn.unchecked_transaction()?;
        let mut summary = FolderDuplicatesSummary {
            enabled: true,
            ..Default::default()
        };
        let files: usize =
            tx.query_row("SELECT count(*) FROM scan_entries", [], |row| row.get(0))?;
        let dirs: usize = tx.query_row("SELECT count(*) FROM scan_dirs", [], |row| row.get(0))?;
        if files > MAX_FILES || dirs > MAX_DIRS {
            summary.skipped = dirs;
            summary.truncated = true;
            tx.commit()?;
            return Ok(summary);
        }
        let exclusions = Exclusions::default();
        let scope = Scope {
            roots: self.roots()?.into_iter().map(scope_owned).collect(),
            exclusions: &exclusions,
            folders: Vec::new(),
        };
        // Seed all nodes, including invalid ones: absent children must never look
        // like an empty listing. Old catalogs have complete=0 and no snapshot.
        let mut after = 0;
        loop {
            let mut statement = tx.prepare_cached(
                "SELECT id,path,parent,backend FROM scan_dirs WHERE id>?1 ORDER BY id LIMIT 128",
            )?;
            let rows = statement.query_map([after], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })?;
            let mut count = 0;
            for row in rows {
                check_cancel(cancel)?;
                let (id, path, parent, snapshot) = row?;
                after = id;
                count += 1;
                let pathbuf = snapshot
                    .as_deref()
                    .map(serde_json::from_str::<BackendEntry>)
                    .transpose()?
                    .map(|entry| entry.file.path)
                    .unwrap_or_else(|| PathBuf::from(&path));
                tx.execute(
                    "INSERT INTO folder_duplicate_nodes(id,path,parent,name) VALUES(?1,?2,?3,?4)",
                    params![id, path, parent, name(&pathbuf).unwrap_or_default()],
                )?;
            }
            if count < PAGE_SIZE {
                break;
            }
        }
        let mut budget = MAX_BYTES;
        after = 0;
        loop {
            let mut statement = tx.prepare_cached("SELECT id,backend,full_hash,alias,parent FROM scan_entries WHERE id>?1 ORDER BY id LIMIT 128")?;
            let rows = statement.query_map([after], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            })?;
            let mut count = 0;
            for row in rows {
                check_cancel(cancel)?;
                let (id, json, known, alias, parent) = row?;
                after = id;
                count += 1;
                let entry: BackendEntry = serde_json::from_str(&json)?;
                let mut hash = None;
                let depth = entry
                    .file
                    .path
                    .parent()
                    .and_then(|parent| relative_depth(&scope, parent));
                if depth.is_some_and(|value| value > MAX_DEPTH) {
                    summary.truncated = true;
                }
                if entry.kind == EntryKind::File
                    && depth.is_some_and(|value| value <= MAX_DEPTH)
                    && unchanged(&tx, backend, &scope, &entry, cancel)?
                {
                    hash = known.filter(|value| blake3::Hash::from_hex(value).is_ok());
                    if hash.is_none() {
                        hash = tx.query_row("SELECT hash FROM folder_duplicate_files WHERE alias=?1 AND size=?2 AND mtime=?3 AND hash IS NOT NULL LIMIT 1", params![alias,entry.file.size,entry.file.mtime], |row| row.get(0)).optional()?;
                    }
                    if hash.is_none() {
                        let limit = if entry.file.size == 0 {
                            0
                        } else {
                            entry.file.size.saturating_add(1)
                        };
                        if limit > budget {
                            summary.truncated = true;
                        } else {
                            // Reserve even on failed reads; never exceed the global cap.
                            budget -= limit;
                            let reader = BoundedReader { backend, limit };
                            match crate::dedupe::hash_stream(&reader, &entry.source, cancel) {
                                Ok((value, length)) if length == entry.file.size => {
                                    hash = Some(value)
                                }
                                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                                    return Err(error.into())
                                }
                                _ => {}
                            }
                        }
                    }
                    if !unchanged(&tx, backend, &scope, &entry, cancel)? {
                        hash = None;
                    }
                }
                tx.execute("INSERT INTO folder_duplicate_files(id,parent,name,alias,size,mtime,hash) VALUES(?1,?2,?3,?4,?5,?6,?7)", params![id,parent,name(&entry.file.path).unwrap_or_default(),alias,entry.file.size,entry.file.mtime,hash])?;
            }
            if count < PAGE_SIZE {
                break;
            }
        }
        // Revalidate after all reads so a later read changing an earlier file
        // cannot preserve that earlier digest. No claim of atomicity is made.
        after = 0;
        loop {
            let mut statement = tx.prepare_cached("SELECT e.id,e.backend FROM scan_entries e JOIN folder_duplicate_files f ON f.id=e.id WHERE e.id>?1 AND f.hash IS NOT NULL ORDER BY e.id LIMIT 128")?;
            let rows = statement.query_map([after], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut count = 0;
            for row in rows {
                let (id, json) = row?;
                after = id;
                count += 1;
                if !unchanged(&tx, backend, &scope, &serde_json::from_str(&json)?, cancel)? {
                    tx.execute(
                        "UPDATE folder_duplicate_files SET hash=NULL WHERE id=?1",
                        [id],
                    )?;
                }
            }
            if count < PAGE_SIZE {
                break;
            }
        }
        // Only direct children are aggregated. Each digest is computed once,
        // then indexed; ancestors never copy or rehash descendant contents.
        let mut depth = i64::MAX;
        after = 0;
        loop {
            let mut statement = tx.prepare_cached("SELECT id,depth,complete,backend,path FROM scan_dirs WHERE depth<?1 OR (depth=?1 AND id>?2) ORDER BY depth DESC,id LIMIT 128")?;
            let rows = statement.query_map(params![depth, after], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })?;
            let mut count = 0;
            for row in rows {
                check_cancel(cancel)?;
                let (id, node_depth, complete, json, path) = row?;
                depth = node_depth;
                after = id;
                count += 1;
                let Some(json) = json else {
                    summary.skipped += 1;
                    continue;
                };
                let entry: BackendEntry = serde_json::from_str(&json)?;
                let relative_depth = relative_depth(&scope, &entry.file.path);
                if relative_depth.is_some_and(|value| value > MAX_DEPTH) {
                    summary.truncated = true;
                }
                if !complete
                    || !relative_depth.is_some_and(|value| value <= MAX_DEPTH)
                    || entry.kind != EntryKind::Directory
                    || !unchanged(&tx, backend, &scope, &entry, cancel)?
                {
                    summary.skipped += 1;
                    continue;
                }
                if let Some((digest, files, bytes)) = manifest(&tx, &path, cancel)? {
                    if unchanged(&tx, backend, &scope, &entry, cancel)? {
                        tx.execute("UPDATE folder_duplicate_nodes SET digest=?1,files=?2,bytes=?3 WHERE id=?4", params![digest,files,bytes,id])?;
                        summary.checked += 1;
                    } else {
                        summary.skipped += 1;
                    }
                } else {
                    summary.skipped += 1;
                }
            }
            if count < PAGE_SIZE {
                break;
            }
        }
        let mut statement = tx.prepare_cached("SELECT digest,count(*),min(files),min(bytes) FROM folder_duplicate_nodes WHERE digest IS NOT NULL GROUP BY digest HAVING count(*)>1 ORDER BY digest LIMIT ?1")?;
        let rows = statement.query_map([MAX_GROUPS + 1], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, usize>(1)?,
                row.get::<_, usize>(2)?,
                row.get::<_, u64>(3)?,
            ))
        })?;
        for row in rows {
            check_cancel(cancel)?;
            let (digest, folders, files, bytes) = row?;
            if summary.groups == MAX_GROUPS {
                summary.truncated = true;
                break;
            }
            tx.execute("INSERT INTO folder_duplicate_groups(plan_id,digest,folders,files,bytes) VALUES(?1,?2,?3,?4,?5)", params![plan_id,digest,folders,files,bytes])?;
            let group_id = tx.last_insert_rowid();
            tx.execute("INSERT INTO folder_duplicate_members(group_id,path) SELECT ?1,d.path FROM folder_duplicate_nodes n JOIN scan_dirs d ON d.id=n.id WHERE n.digest=?2 ORDER BY d.id", params![group_id,digest])?;
            summary.groups += 1;
        }
        drop(statement);
        check_cancel(cancel)?;
        tx.commit()?;
        Ok(summary)
    }

    pub fn folder_duplicate_groups_page(
        &self,
        after: i64,
        limit: usize,
    ) -> Result<FolderDuplicateGroupsPage> {
        let conn = self.connection();
        if !has_results(conn)? {
            return Ok(FolderDuplicateGroupsPage::default());
        }
        let total = conn.query_row("SELECT count(*) FROM folder_duplicate_groups g JOIN scan_state s ON s.id=1 AND s.plan_id=g.plan_id", [], |row| row.get(0))?;
        let mut statement = conn.prepare_cached("SELECT g.id,g.folders,g.files,g.bytes FROM folder_duplicate_groups g JOIN scan_state s ON s.id=1 AND s.plan_id=g.plan_id WHERE g.id>?1 ORDER BY g.id LIMIT ?2")?;
        let items = statement
            .query_map(params![after, limit.clamp(1, PAGE_SIZE)], |row| {
                Ok(FolderDuplicateGroup {
                    id: row.get(0)?,
                    folders: row.get(1)?,
                    files: row.get(2)?,
                    bytes: row.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let last = items.last().map_or(after, |item| item.id);
        let more: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM folder_duplicate_groups g JOIN scan_state s ON s.id=1 AND s.plan_id=g.plan_id WHERE g.id>?1)", [last], |row| row.get(0))?;
        Ok(FolderDuplicateGroupsPage {
            items,
            next: more.then_some(last),
            total,
        })
    }

    pub fn folder_duplicate_members_page(
        &self,
        group_id: i64,
        after: i64,
        limit: usize,
    ) -> Result<FolderDuplicateMembersPage> {
        let conn = self.connection();
        if !has_results(conn)? {
            return Ok(FolderDuplicateMembersPage::default());
        }
        let total = conn.query_row("SELECT count(*) FROM folder_duplicate_members m JOIN folder_duplicate_groups g ON g.id=m.group_id JOIN scan_state s ON s.id=1 AND s.plan_id=g.plan_id WHERE g.id=?1", [group_id], |row| row.get(0))?;
        let mut statement = conn.prepare_cached("SELECT m.id,m.path FROM folder_duplicate_members m JOIN folder_duplicate_groups g ON g.id=m.group_id JOIN scan_state s ON s.id=1 AND s.plan_id=g.plan_id WHERE g.id=?1 AND m.id>?2 ORDER BY m.id LIMIT ?3")?;
        let items = statement
            .query_map(params![group_id, after, limit.clamp(1, PAGE_SIZE)], |row| {
                Ok(FolderDuplicateMember {
                    id: row.get(0)?,
                    path: PathBuf::from(row.get::<_, String>(1)?),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let last = items.last().map_or(after, |item| item.id);
        let more: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM folder_duplicate_members m JOIN folder_duplicate_groups g ON g.id=m.group_id JOIN scan_state s ON s.id=1 AND s.plan_id=g.plan_id WHERE g.id=?1 AND m.id>?2)", params![group_id,last], |row| row.get(0))?;
        Ok(FolderDuplicateMembersPage {
            items,
            next: more.then_some(last),
            total,
        })
    }
}

fn manifest(
    conn: &Connection,
    parent: &str,
    cancel: &CancelFlag,
) -> Result<Option<(String, usize, u64)>> {
    let mut hasher = blake3::Hasher::new_derive_key("Tidyr F20 exact directory manifest v1");
    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut previous: Option<Vec<u8>> = None;
    loop {
        let mut statement = conn.prepare_cached(
            "SELECT name,kind,digest,files,bytes FROM (
                SELECT name,0 AS kind,hash AS digest,1 AS files,size AS bytes FROM folder_duplicate_files WHERE parent=?1
                UNION ALL SELECT name,1,digest,files,bytes FROM folder_duplicate_nodes WHERE parent=?1)
             WHERE ?2 IS NULL OR name>?2 ORDER BY name,kind LIMIT 128",
        )?;
        let rows = statement.query_map(params![parent, previous], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, u8>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, usize>(3)?,
                row.get::<_, u64>(4)?,
            ))
        })?;
        let mut count = 0;
        for row in rows {
            check_cancel(cancel)?;
            let (name, kind, digest, child_files, child_bytes) = row?;
            let Some(digest) = digest else {
                return Ok(None);
            };
            if previous.as_ref() == Some(&name) {
                return Ok(None);
            }
            hasher.update(&[kind]);
            hasher.update(&(name.len() as u64).to_le_bytes());
            hasher.update(&name);
            if kind == 0 {
                hasher.update(&child_bytes.to_le_bytes());
            }
            hasher.update(&(digest.len() as u64).to_le_bytes());
            hasher.update(digest.as_bytes());
            files += child_files;
            let Some(total) = bytes
                .checked_add(child_bytes)
                .filter(|value| *value <= i64::MAX as u64)
            else {
                return Ok(None);
            };
            bytes = total;
            previous = Some(name);
            count += 1;
        }
        if count < PAGE_SIZE {
            break;
        }
    }
    Ok(Some((hasher.finalize().to_hex().to_string(), files, bytes)))
}
