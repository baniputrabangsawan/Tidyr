//! Persistent, bounded scan and reviewed-plan storage in the existing WAL cache.
//! Every public page is capped at PAGE_SIZE; cursors are stable SQLite row IDs.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use rayon::prelude::*;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::backend::{BackendEntry, EntryKind, FileBackend, ListingRoot};
use crate::keeper::{self, KeeperConfig};
use crate::plan::{self, Action, Category, FileSnapshot, Plan, PlanAction, PlanSummary};
use crate::rules::{OrganizeMode, RulesConfig};
use crate::scan::{CancelFlag, FileEntry, ScanProgress};
use crate::source::{ContentReader, SourceId};
use crate::{cache, dedupe, Error, Result};

pub const PAGE_SIZE: usize = 128;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanPage {
    pub plan: Plan,
    pub next: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewPage {
    pub root: PathBuf,
    pub dirs: std::collections::BTreeMap<PathBuf, plan::DirPreview>,
    pub next: Option<i64>,
    pub total_dirs: usize,
}

/// Small CLI review file, bound to one persisted plan revision.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanManifest {
    pub catalog_path: PathBuf,
    pub plan_id: String,
    pub revision: i64,
}

/// Folder that receives files a user explicitly approves from the large/old
/// review tab. Suggestions never quarantine: approving one is a reversible
/// move, so unique files are never removed from the user's tree. Defined once
/// in the plan module and reused here for catalog-side suggestion rows.
pub use crate::plan::REVIEW_FOLDER;

/// Sort order for the large/old review page. Applied by SQLite, never in
/// memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SuggestionSort {
    /// Largest first.
    #[default]
    SizeDesc,
    /// Oldest modification time first.
    MtimeAsc,
    /// Path ascending.
    NameAsc,
}

/// Keyset cursor for one suggestion page. Carries its sort so a cursor can
/// never be replayed against a different ordering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuggestionCursor {
    pub sort: SuggestionSort,
    /// Numeric key: bytes for `size_desc`, mtime for `mtime_asc`, 0 otherwise.
    pub key_num: i64,
    /// Textual key: path for `name_asc`, empty otherwise.
    pub key_text: String,
    /// Stable scan_actions row id used as the final tiebreak.
    pub seq: i64,
}

/// One review suggestion. `id` is the plan action id used by `set_enabled`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SuggestionRow {
    pub seq: i64,
    pub id: String,
    pub path: PathBuf,
    pub size: u64,
    pub mtime: i64,
    pub reason: String,
    pub enabled: bool,
}

/// One bounded page of review suggestions plus the match total.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SuggestionPage {
    pub items: Vec<SuggestionRow>,
    pub next: Option<SuggestionCursor>,
    pub total: usize,
    pub sort: SuggestionSort,
}

/// One scan's exclusion state, bundled so listing and batch insertion share a
/// single borrow instead of three parallel arguments.
struct ScanFilter<'a> {
    folders: &'a [PathBuf],
    exclusions: &'a crate::rules::Exclusions,
    root: Option<&'a Path>,
    listing: Option<&'a SourceId>,
}

impl ScanFilter<'_> {
    fn excludes(&self, relative: &str, canonical: &Path) -> bool {
        self.exclusions.folder_hit(canonical, self.folders)
            || self.exclusions.excludes(relative, canonical, self.folders)
    }
}

/// Total size and count for one file category, derived from the scan rows (F6).
/// `files` counts every row, including ones a plan later removes, so the card
/// describes what is on disk now rather than what a plan would leave behind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryUsage {
    pub category: crate::classify::FileCategory,
    pub files: u64,
    pub bytes: u64,
}

/// Report format for exports (F12). Both are self-describing text; neither is
/// written to a log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportFormat {
    Json,
    Csv,
}

/// One exportable plan row. `path` is present because this IS the export the
/// user asked for; the report is never written to a log.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportPlanRow {
    pub action_id: String,
    pub category: String,
    pub kind: String,
    pub path: String,
    pub destination: Option<String>,
    pub reason: String,
    pub bytes_affected: u64,
    pub enabled: bool,
    pub group_id: Option<String>,
}

/// One exportable history session row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportSessionRow {
    pub session_id: String,
    pub started_at: String,
    pub status: String,
    pub label: String,
    pub files_moved: usize,
    pub files_quarantined: usize,
    pub outcomes: usize,
    pub not_applied: usize,
}

pub const PLAN_CSV_HEADER: &str =
    "action_id,category,kind,path,destination,reason,bytes_affected,enabled,group_id";
pub const SESSION_CSV_HEADER: &str =
    "session_id,started_at,status,label,files_moved,files_quarantined,outcomes,not_applied";

fn csv_escape(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

/// Build export rows for every journal session, counting recorded outcomes.
/// Reads only; nothing is logged.
pub fn export_session_rows(
    journal: &rusqlite::Connection,
    store: &PlanStore,
) -> Result<Vec<ExportSessionRow>> {
    let mut rows = Vec::new();
    for session in crate::journal::list_sessions(journal)? {
        let mut outcomes = 0;
        let mut not_applied = 0;
        let mut after = 0;
        loop {
            let page = store.outcomes_page(&session.id, after, PAGE_SIZE)?;
            for outcome in &page.items {
                outcomes += 1;
                if outcome.status != crate::apply::ActionStatus::Done {
                    not_applied += 1;
                }
            }
            match page.next {
                Some(next) => after = next,
                None => break,
            }
        }
        rows.push(ExportSessionRow {
            session_id: session.id,
            started_at: session.started_at,
            status: serde_json::to_string(&session.status)?
                .trim_matches('"')
                .to_string(),
            label: session.label,
            files_moved: session.files_moved,
            files_quarantined: session.files_quarantined,
            outcomes,
            not_applied,
        });
    }
    Ok(rows)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScanCounts {
    pub files: u64,
    pub bytes: u64,
    pub unreadable: usize,
    pub symlinks: usize,
    pub empty: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogMember {
    pub id: i64,
    pub source: SourceId,
    pub file: FileEntry,
    pub snapshot: FileSnapshot,
    pub entry: BackendEntry,
    pub hash: Option<String>,
    pub group_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupHeader {
    pub cursor: i64,
    pub id: String,
    pub hash: String,
    pub count: usize,
    /// Stable member row ID, not an index into a truncated member page.
    pub keeper: i64,
    pub keeper_member: CatalogMember,
    pub enabled: bool,
    pub reason: String,
    pub reclaimable_bytes: u64,
}

pub struct PlanStore {
    conn: Connection,
    threads: usize,
    batch_size: usize,
}

fn interrupted(cancel: &CancelFlag) -> Result<()> {
    if cancel.is_cancelled() {
        Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "scan cancelled").into())
    } else {
        Ok(())
    }
}

fn bounded(limit: usize) -> usize {
    limit.clamp(1, PAGE_SIZE)
}

impl PlanStore {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = cache::open(path)?;
        conn.execute_batch(
            "PRAGMA temp_store=FILE;
             CREATE TABLE IF NOT EXISTS scan_state (id INTEGER PRIMARY KEY CHECK(id=1), root TEXT NOT NULL, phase TEXT NOT NULL, config TEXT, plan_id TEXT NOT NULL DEFAULT '', revision INTEGER NOT NULL DEFAULT 0, roots TEXT NOT NULL DEFAULT '');
             CREATE TABLE IF NOT EXISTS scan_entries (
               id INTEGER PRIMARY KEY, source_key TEXT NOT NULL UNIQUE, source TEXT NOT NULL,
               path TEXT NOT NULL, file TEXT NOT NULL, size INTEGER NOT NULL, mtime INTEGER NOT NULL,
               alias TEXT NOT NULL, backend TEXT NOT NULL, partial TEXT, full_hash TEXT, group_id TEXT, current_path TEXT, parent TEXT, category TEXT NOT NULL DEFAULT '');
             CREATE INDEX IF NOT EXISTS scan_size ON scan_entries(size, id);
             CREATE INDEX IF NOT EXISTS scan_alias ON scan_entries(alias,id);
             CREATE INDEX IF NOT EXISTS scan_partial ON scan_entries(size,partial,id);
             CREATE INDEX IF NOT EXISTS scan_full ON scan_entries(size,full_hash,id);
             CREATE INDEX IF NOT EXISTS scan_group ON scan_entries(group_id,id);
             CREATE INDEX IF NOT EXISTS scan_path ON scan_entries(path);
             CREATE INDEX IF NOT EXISTS scan_entries_parent ON scan_entries(parent,id);
             CREATE INDEX IF NOT EXISTS scan_entries_category ON scan_entries(category,size);
             CREATE TABLE IF NOT EXISTS scan_dirs (id INTEGER PRIMARY KEY, source_key TEXT UNIQUE NOT NULL, source TEXT NOT NULL, path TEXT NOT NULL, depth INTEGER NOT NULL, visited INTEGER NOT NULL DEFAULT 0, blocked INTEGER NOT NULL DEFAULT 0, identity TEXT, parent TEXT);
             CREATE TABLE IF NOT EXISTS scan_issues (id INTEGER PRIMARY KEY, kind TEXT NOT NULL, path TEXT NOT NULL, reason TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS scan_groups (cursor INTEGER PRIMARY KEY, id TEXT NOT NULL UNIQUE, hash TEXT NOT NULL, size INTEGER NOT NULL, count INTEGER NOT NULL, keeper INTEGER, reason TEXT NOT NULL DEFAULT '');
             CREATE TABLE IF NOT EXISTS scan_actions (seq INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT NOT NULL UNIQUE, action TEXT NOT NULL, enabled INTEGER NOT NULL, category TEXT NOT NULL, group_id TEXT, source_path TEXT, destination TEXT, bytes INTEGER NOT NULL, mtime INTEGER NOT NULL DEFAULT 0);
             CREATE INDEX IF NOT EXISTS scan_action_source ON scan_actions(source_path,enabled);
             CREATE TABLE IF NOT EXISTS scan_outcomes (id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, outcome TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS scan_undo_outcomes (id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, outcome TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS scan_preview (id INTEGER PRIMARY KEY,path TEXT UNIQUE NOT NULL,before_count INTEGER NOT NULL DEFAULT 0,after_count INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE IF NOT EXISTS scan_dir_snapshots (path TEXT PRIMARY KEY, identity TEXT NOT NULL, child_count INTEGER NOT NULL);",
         )?;
        for (table, column, kind) in [
            ("scan_dirs", "identity", "TEXT"),
            ("scan_entries", "parent", "TEXT"),
            ("scan_dirs", "parent", "TEXT"),
            ("scan_dirs", "complete", "INTEGER NOT NULL DEFAULT 0"),
            ("scan_dirs", "backend", "TEXT"),
            // INTEGER affinity: review paging orders by this column, so its
            // numeric type must survive migration of an existing catalog.
            ("scan_actions", "mtime", "INTEGER"),
            ("scan_state", "roots", "TEXT DEFAULT ''"),
            ("scan_entries", "category", "TEXT NOT NULL DEFAULT ''"),
        ] {
            let probe = format!("SELECT {column} FROM {table} LIMIT 0");
            if conn.prepare(&probe).is_err() {
                conn.execute(
                    &format!("ALTER TABLE {table} ADD COLUMN {column} {kind}"),
                    [],
                )?;
            }
        }
        conn.execute(
            "CREATE INDEX IF NOT EXISTS scan_dirs_parent ON scan_dirs(parent,id)",
            [],
        )?;
        conn.execute(
            "CREATE INDEX IF NOT EXISTS scan_dirs_path ON scan_dirs(path)",
            [],
        )?;
        conn.execute(
            "CREATE INDEX IF NOT EXISTS scan_action_review
             ON scan_actions(category,bytes,mtime,source_path,seq)",
            [],
        )?;
        Ok(Self {
            conn,
            threads: 1,
            batch_size: PAGE_SIZE,
        })
    }

    pub fn set_resource_policy(&mut self, policy: crate::device::ResourcePolicy) {
        self.threads = policy.threads.max(1);
        self.batch_size = bounded(policy.batch_size);
    }

    /// SAF selected folders are independent, direct-child scopes, not an
    /// authorization to recursively traverse their descendants.
    pub fn scan_roots<B: FileBackend>(
        &self,
        backend: &B,
        roots: &[SourceId],
        progress: &ScanProgress,
        cancel: &CancelFlag,
    ) -> Result<ScanCounts> {
        self.scan_many(
            backend,
            roots,
            &crate::rules::Exclusions::default(),
            progress,
            cancel,
        )
    }

    /// Scan several folders into one catalog (F4).
    ///
    /// Folders must not nest: an overlapping root would double-count its files
    /// and make the duplicate planner treat one file as two. The first root is
    /// kept as the display root; every root is recorded so mutations stay
    /// bounded to reviewed folders.
    pub fn scan_many<B: FileBackend>(
        &self,
        backend: &B,
        roots: &[SourceId],
        exclusions: &crate::rules::Exclusions,
        progress: &ScanProgress,
        cancel: &CancelFlag,
    ) -> Result<ScanCounts> {
        if roots.is_empty() {
            return Err(Error::ActionFailed("scan-roots-empty".into()));
        }
        exclusions.validate()?;
        let mut canonical_roots: Vec<PathBuf> = Vec::with_capacity(roots.len());
        for root in roots {
            let SourceId::Path { path } = root else {
                return Err(Error::ActionFailed(
                    "multi-root-scan-requires-filesystem-folders".into(),
                ));
            };
            let canonical = crate::safety::canonicalize_best_effort(path);
            if canonical_roots.contains(&canonical) {
                return Err(Error::ActionFailed("scan-roots-must-be-distinct".into()));
            }
            if canonical_roots
                .iter()
                .any(|other| other.starts_with(&canonical) || canonical.starts_with(other))
            {
                return Err(Error::ActionFailed("scan-roots-must-not-nest".into()));
            }
            canonical_roots.push(canonical);
        }
        let tx = self.conn.unchecked_transaction()?;
        tx.execute_batch("DELETE FROM scan_entries; DELETE FROM scan_dirs; DELETE FROM scan_issues; DELETE FROM scan_groups; DELETE FROM scan_actions; DELETE FROM scan_state;")?;
        tx.execute("INSERT INTO scan_state(id,root,phase,plan_id) VALUES(1,'\"\"','scanning',lower(hex(randomblob(16))))",[])?;
        tx.commit()?;
        let display_root = match roots[0] {
            SourceId::Path { ref path } => crate::safety::canonicalize_best_effort(path),
            _ => unreachable!("roots were validated as paths above"),
        };
        let recorded = serde_json::to_string(&canonical_roots)?;
        self.conn.execute(
            "UPDATE scan_state SET root=?1, roots=?2 WHERE id=1",
            [serde_json::to_string(&display_root)?, recorded],
        )?;
        let excluded_folders = exclusions.folders();
        for root in roots {
            interrupted(cancel)?;
            let entry = backend.metadata(root)?;
            if entry.kind != EntryKind::Directory {
                return Err(Error::ActionFailed("scan-root-not-directory".into()));
            }
            // Each root's own directory row is the traversal seed; the
            // recursive loop below walks every descendant exactly once.
            self.insert_directory(&entry)?;
            let root_path = crate::safety::canonicalize_best_effort(&entry.file.path);
            self.conn.execute(
                "UPDATE scan_dirs SET visited=1 WHERE source_key=?1",
                [entry.source.key()],
            )?;
            let filter = ScanFilter {
                folders: &excluded_folders,
                exclusions,
                root: Some(&root_path),
                listing: Some(root),
            };
            let entries = backend.list(ListingRoot::Directory(root), cancel)?;
            self.consume_listing(entries, true, &filter, progress, cancel, &|_| true)?;
        }
        loop {
            interrupted(cancel)?;
            let pending: Option<(i64, String, String)> = self
                .conn
                .query_row(
                    "SELECT id,source,path FROM scan_dirs WHERE visited=0 ORDER BY id LIMIT 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((id, source, path)) = pending else {
                break;
            };
            let source: SourceId = serde_json::from_str(&source)?;
            let owner = canonical_roots
                .iter()
                .find(|root| {
                    crate::safety::canonicalize_best_effort(&PathBuf::from(&path)).starts_with(root)
                })
                .cloned();
            match backend.list(ListingRoot::Directory(&source), cancel) {
                Ok(entries) => {
                    let filter = ScanFilter {
                        folders: &excluded_folders,
                        exclusions,
                        root: owner.as_deref(),
                        listing: Some(&source),
                    };
                    self.consume_listing(entries, true, &filter, progress, cancel, &|_| true)?;
                }
                Err(error) => {
                    self.issue("unreadable", &PathBuf::from(&path), &error.to_string())?;
                    return Err(error.into());
                }
            }
            self.conn
                .execute("UPDATE scan_dirs SET visited=1 WHERE id=?1", [id])?;
        }
        interrupted(cancel)?;
        self.conn
            .execute("UPDATE scan_state SET phase='scanned' WHERE id=1", [])?;
        self.counts()
    }

    /// The reviewed root that contains `path`. Never falls back to the display
    /// root: a file from another root must be organized inside its own folder.
    fn owning_root<'a>(roots: &'a [PathBuf], path: &Path) -> Option<&'a Path> {
        roots
            .iter()
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.components().count())
            .map(PathBuf::as_path)
    }

    /// Every folder this plan was reviewed against (F4). A legacy single-root
    /// catalog returns exactly one entry.
    pub fn roots(&self) -> Result<Vec<PathBuf>> {
        let (root, joined): (String, String) = self.conn.query_row(
            "SELECT root,coalesce(roots,'') FROM scan_state WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let recorded: Vec<PathBuf> = if joined.is_empty() {
            Vec::new()
        } else {
            serde_json::from_str(&joined)?
        };
        if recorded.is_empty() {
            return Ok(vec![serde_json::from_str(&root)?]);
        }
        Ok(recorded)
    }

    /// True when `path` lives inside one of the reviewed roots. Every mutation
    /// must be bounded by this, never by the display root alone.
    pub fn owns(&self, path: &Path) -> Result<bool> {
        let canonical = crate::safety::canonicalize_best_effort(path);
        Ok(self
            .roots()?
            .iter()
            .any(|root| canonical.starts_with(crate::safety::canonicalize_best_effort(root))))
    }

    /// Export the reviewed plan (F12). Bounded pages, no log output.
    pub fn export_plan_rows(&self, cancel: &CancelFlag) -> Result<Vec<ExportPlanRow>> {
        self.require_phase("ready")?;
        let mut rows = Vec::new();
        let mut after = 0;
        loop {
            if cancel.is_cancelled() {
                return Err(Error::ActionFailed("export-cancelled".into()));
            }
            let page = self.page_filtered(after, PAGE_SIZE, None)?;
            for action in &page.plan.actions {
                let (kind, path, destination) = match &action.action {
                    Action::Move { from, to } | Action::Rename { from, to } => {
                        ("move", from, Some(to))
                    }
                    Action::Archive { from, to } => ("archive", from, Some(to)),
                    Action::Quarantine { path, .. } => ("quarantine", path, None),
                    Action::QuarantineEmptyDir { path, .. } => ("quarantine_empty_dir", path, None),
                    Action::DeleteEmptyDir { path } => ("legacy_delete_empty_dir", path, None),
                    Action::TrashMedia { display, .. } => {
                        ("trash_media", &PathBuf::from(display), None)
                    }
                };
                rows.push(ExportPlanRow {
                    action_id: action.id.clone(),
                    category: serde_json::to_string(&action.category)?
                        .trim_matches('"')
                        .to_string(),
                    kind: kind.to_string(),
                    path: path.to_string_lossy().into_owned(),
                    destination: destination.map(|to| to.to_string_lossy().into_owned()),
                    reason: action.reason.clone(),
                    bytes_affected: action.bytes_affected,
                    enabled: action.enabled,
                    group_id: action.group_id.clone(),
                });
            }
            match page.next {
                Some(next) => after = next,
                None => break,
            }
        }
        Ok(rows)
    }

    /// Render already-read plan rows. Pure formatting: no I/O, no logging.
    pub fn render_plan_report(rows: &[ExportPlanRow], format: ExportFormat) -> Result<String> {
        match format {
            ExportFormat::Json => Ok(serde_json::to_string_pretty(rows)?),
            ExportFormat::Csv => {
                let mut out = String::from(PLAN_CSV_HEADER);
                out.push('\n');
                for row in rows {
                    out.push_str(
                        &[
                            csv_escape(&row.action_id),
                            csv_escape(&row.category),
                            csv_escape(&row.kind),
                            csv_escape(&row.path),
                            csv_escape(row.destination.as_deref().unwrap_or("")),
                            csv_escape(&row.reason),
                            row.bytes_affected.to_string(),
                            row.enabled.to_string(),
                            csv_escape(row.group_id.as_deref().unwrap_or("")),
                        ]
                        .join(","),
                    );
                    out.push('\n');
                }
                Ok(out)
            }
        }
    }

    pub fn render_session_report(
        rows: &[ExportSessionRow],
        format: ExportFormat,
    ) -> Result<String> {
        match format {
            ExportFormat::Json => Ok(serde_json::to_string_pretty(rows)?),
            ExportFormat::Csv => {
                let mut out = String::from(SESSION_CSV_HEADER);
                out.push('\n');
                for row in rows {
                    out.push_str(
                        &[
                            csv_escape(&row.session_id),
                            csv_escape(&row.started_at),
                            csv_escape(&row.status),
                            csv_escape(&row.label),
                            row.files_moved.to_string(),
                            row.files_quarantined.to_string(),
                            row.outcomes.to_string(),
                            row.not_applied.to_string(),
                        ]
                        .join(","),
                    );
                    out.push('\n');
                }
                Ok(out)
            }
        }
    }

    /// Storage summary per category, largest first (F6).
    ///
    /// Derived with one aggregate over the existing scan rows: no second pass
    /// over the disk and no whole-file list in memory. Empty categories are
    /// omitted so the UI can render cards without filtering.
    pub fn category_usage(&self) -> Result<Vec<CategoryUsage>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT category,count(*),coalesce(sum(size),0) FROM scan_entries
             WHERE category<>'' GROUP BY category ORDER BY sum(size) DESC,category ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, u64>(1)?,
                r.get::<_, u64>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (raw, files, bytes) = row?;
            // A row written by an older build has no category; skip it rather
            // than invent one, and let the next scan fill it in.
            let Ok(category) = serde_json::from_str::<crate::classify::FileCategory>(&raw) else {
                continue;
            };
            out.push(CategoryUsage {
                category,
                files,
                bytes,
            });
        }
        Ok(out)
    }

    /// Bytes a plan would free if every enabled duplicate/empty action ran.
    /// Kept separate from `category_usage`, which describes what is on disk.
    pub fn reclaimable_bytes(&self) -> Result<u64> {
        self.require_phase("ready")?;
        Ok(self.conn.query_row(
            "SELECT coalesce(sum(bytes),0) FROM scan_actions WHERE enabled=1
               AND json_extract(action,'$.action.kind') IN ('quarantine','quarantine_empty_dir')",
            [],
            |r| r.get(0),
        )?)
    }

    /// Optional byte confirmation of a duplicate group before its quarantine is
    /// planned (F15). Returns the number of pairs actually compared.
    ///
    /// Off by default. When enabled, a group whose bytes disagree is refused
    /// whole rather than silently planned: a false BLAKE3 match must never turn
    /// into a quarantine.
    pub fn verify_duplicate_groups(
        &self,
        reader: &dyn ContentReader,
        policy: &crate::rules::VerifyPolicy,
        cancel: &CancelFlag,
    ) -> Result<usize> {
        if !policy.is_enabled() {
            return Ok(0);
        }
        let mut compared = 0usize;
        let mut after = 0i64;
        loop {
            interrupted(cancel)?;
            let page = self.group_rows(after, PAGE_SIZE)?;
            if page.items.is_empty() {
                break;
            }
            for group in page.items {
                after = group.cursor;
                let mut members_after = 0;
                let mut first: Option<(SourceId, crate::plan::FileSnapshot)> = None;
                loop {
                    let members = self.members_page(&group.id, members_after, PAGE_SIZE)?;
                    if members.items.is_empty() {
                        break;
                    }
                    for member in members.items {
                        members_after = member.id;
                        match &first {
                            None => first = Some((member.source.clone(), member.snapshot.clone())),
                            Some((source, snapshot)) => {
                                // Compare against the first member of the group;
                                // every byte must match for the group to stand.
                                let mut left = reader.open_read(source).map_err(Error::Io)?;
                                let mut right =
                                    reader.open_read(&member.source).map_err(Error::Io)?;
                                let mut a = vec![0u8; 64 * 1024];
                                let mut b = vec![0u8; 64 * 1024];
                                loop {
                                    if cancel.is_cancelled() {
                                        return Err(Error::ActionFailed(
                                            "verification-cancelled".into(),
                                        ));
                                    }
                                    let na = std::io::Read::read(&mut left, &mut a)?;
                                    let nb = std::io::Read::read(&mut right, &mut b)?;
                                    if na != nb || a[..na] != b[..nb] {
                                        return Err(Error::ActionFailed(
                                            "duplicate-bytes-disagree".into(),
                                        ));
                                    }
                                    if na == 0 {
                                        break;
                                    }
                                }
                                compared += 1;
                                let _ = snapshot;
                            }
                        }
                    }
                }
            }
        }
        Ok(compared)
    }

    /// True when `path` is exactly one of the reviewed roots, which are display
    /// scopes and never cleanup candidates themselves.
    fn is_reviewed_root(&self, path: &Path) -> Result<bool> {
        let canonical = crate::safety::canonicalize_best_effort(path);
        Ok(self
            .roots()?
            .iter()
            .any(|root| crate::safety::canonicalize_best_effort(root) == canonical))
    }

    /// The keeper policy used when this plan was reviewed, so a manual keeper
    /// change keeps the same explanation style as the automatic choice.
    fn planned_keeper(&self) -> Result<KeeperConfig> {
        let config: String =
            self.conn
                .query_row("SELECT config FROM scan_state WHERE id=1", [], |r| r.get(0))?;
        let parsed: serde_json::Value = serde_json::from_str(&config)?;
        let len = parsed.as_array().map(|a| a.len()).unwrap_or(0);
        let keeper = if len >= 7 {
            serde_json::from_value::<(
                OrganizeMode,
                RulesConfig,
                KeeperConfig,
                i64,
                crate::rules::LargeOldReviewConfig,
                crate::rules::RuleSet,
                crate::rules::JunkPolicy,
            )>(parsed)?
            .2
        } else if len == 6 {
            serde_json::from_value::<(
                OrganizeMode,
                RulesConfig,
                KeeperConfig,
                i64,
                crate::rules::LargeOldReviewConfig,
                crate::rules::RuleSet,
            )>(parsed)?
            .2
        } else if len == 5 {
            serde_json::from_value::<(
                OrganizeMode,
                RulesConfig,
                KeeperConfig,
                i64,
                crate::rules::LargeOldReviewConfig,
            )>(parsed)?
            .2
        } else {
            serde_json::from_value::<(OrganizeMode, RulesConfig, KeeperConfig, i64)>(parsed)?.2
        };
        Ok(keeper)
    }

    fn require_phase(&self, phase: &str) -> Result<()> {
        let actual: Option<String> = self
            .conn
            .query_row("SELECT phase FROM scan_state WHERE id=1", [], |r| r.get(0))
            .optional()?;
        if actual.as_deref() != Some(phase) {
            return Err(Error::ActionFailed("catalog-not-ready".into()));
        }
        Ok(())
    }

    pub fn root(&self) -> Result<PathBuf> {
        let value: String =
            self.conn
                .query_row("SELECT root FROM scan_state WHERE id=1", [], |r| r.get(0))?;
        Ok(serde_json::from_str(&value)?)
    }

    /// A disk-backed directory work queue, with at most one lazy provider listing
    /// and PAGE_SIZE metadata entries resident. Listing failures are persisted;
    /// non-path providers fail closed rather than approving incomplete coverage.
    pub fn scan<B: FileBackend>(
        &self,
        backend: &B,
        root: ListingRoot<'_>,
        excluded: &[PathBuf],
        progress: &ScanProgress,
        cancel: &CancelFlag,
    ) -> Result<ScanCounts> {
        let exclusions = crate::rules::Exclusions {
            rules: excluded
                .iter()
                .map(|path| crate::rules::ExclusionRule::Folder { path: path.clone() })
                .collect(),
        };
        self.scan_with_exclusions(backend, root, &exclusions, progress, cancel, &|_| true)
    }

    /// Scan with folder prefixes and glob patterns (F3).
    pub fn scan_with_exclusions<B: FileBackend>(
        &self,
        backend: &B,
        root: ListingRoot<'_>,
        exclusions: &crate::rules::Exclusions,
        progress: &ScanProgress,
        cancel: &CancelFlag,
        predicate: &dyn Fn(&BackendEntry) -> bool,
    ) -> Result<ScanCounts> {
        exclusions.validate()?;
        self.scan_filtered(backend, root, exclusions, progress, cancel, predicate)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn scan_filtered<B: FileBackend>(
        &self,
        backend: &B,
        root: ListingRoot<'_>,
        exclusions: &crate::rules::Exclusions,
        progress: &ScanProgress,
        cancel: &CancelFlag,
        predicate: &dyn Fn(&BackendEntry) -> bool,
    ) -> Result<ScanCounts> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute_batch("DELETE FROM scan_entries; DELETE FROM scan_dirs; DELETE FROM scan_issues; DELETE FROM scan_groups; DELETE FROM scan_actions; DELETE FROM scan_state;")?;
        tx.execute("INSERT INTO scan_state(id,root,phase,plan_id) VALUES(1,'\"\"','scanning',lower(hex(randomblob(16))))", [])?;
        tx.commit()?;
        interrupted(cancel)?;
        let strict = !matches!(root, ListingRoot::Directory(SourceId::Path { .. }));
        let excluded_folders = exclusions.folders();
        // Relative matching needs the root now: `scan_state.root` is only
        // written once the first listing has been consumed.
        let scan_root: Option<PathBuf> = match root {
            ListingRoot::Directory(SourceId::Path { path }) => {
                Some(crate::safety::canonicalize_best_effort(path))
            }
            _ => None,
        };
        match root {
            ListingRoot::Directory(source) => {
                let entry = backend.metadata(source)?;
                if entry.kind != EntryKind::Directory {
                    return Err(Error::ActionFailed("scan-root-not-directory".into()));
                }
                self.conn.execute(
                    "UPDATE scan_state SET root=?1 WHERE id=1",
                    [serde_json::to_string(&entry.file.path)?],
                )?;
                self.insert_directory(&entry)?;
            }
            ListingRoot::MediaStore => {
                let entries = backend.list(ListingRoot::MediaStore, cancel)?;
                let filter = ScanFilter {
                    folders: &excluded_folders,
                    exclusions,
                    root: scan_root.as_deref(),
                    listing: None,
                };
                self.consume_listing(entries, strict, &filter, progress, cancel, predicate)?;
            }
        }
        loop {
            interrupted(cancel)?;
            let pending: Option<(i64, String, String)> = self
                .conn
                .query_row(
                    "SELECT id,source,path FROM scan_dirs WHERE visited=0 ORDER BY id LIMIT 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((id, source, path)) = pending else {
                break;
            };
            let source: SourceId = serde_json::from_str(&source)?;
            match backend.list(ListingRoot::Directory(&source), cancel) {
                Ok(entries) => {
                    let filter = ScanFilter {
                        folders: &excluded_folders,
                        exclusions,
                        root: scan_root.as_deref(),
                        listing: Some(&source),
                    };
                    self.consume_listing(entries, strict, &filter, progress, cancel, predicate)?
                }
                Err(error) => {
                    self.issue("unreadable", &PathBuf::from(path), &error.to_string())?;
                    if strict {
                        return Err(error.into());
                    }
                }
            }
            self.conn
                .execute("UPDATE scan_dirs SET visited=1 WHERE id=?1", [id])?;
        }
        interrupted(cancel)?;
        self.conn
            .execute("UPDATE scan_state SET phase='scanned' WHERE id=1", [])?;
        self.counts()
    }

    fn insert_directory(&self, entry: &BackendEntry) -> Result<()> {
        let identity = match &entry.source {
            SourceId::Path { .. } => crate::backend::FsBackend::stable_identity(&entry.file.path)?,
            _ => None,
        };
        self.conn
            .prepare_cached(
                "INSERT OR IGNORE INTO scan_dirs(source_key,source,path,depth,identity,parent,backend) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            )?
            .execute(params![
                entry.source.key(),
                serde_json::to_string(&entry.source)?,
                entry.file.path.to_string_lossy(),
                entry.file.path.components().count() as i64,
                identity,
                entry.file.path.parent().map(|p| p.to_string_lossy().into_owned()),
                serde_json::to_string(entry)?
            ])?;
        Ok(())
    }

    fn consume_listing<'a>(
        &self,
        entries: impl Iterator<Item = std::io::Result<BackendEntry>>,
        strict: bool,
        filter: &ScanFilter<'a>,
        progress: &ScanProgress,
        cancel: &CancelFlag,
        predicate: &dyn Fn(&BackendEntry) -> bool,
    ) -> Result<()> {
        if let Some(source) = filter.listing {
            self.conn.execute(
                "UPDATE scan_dirs SET complete=1 WHERE source_key=?1",
                [source.key()],
            )?;
        }
        let mut batch = Vec::with_capacity(self.batch_size);
        for entry in entries {
            interrupted(cancel)?;
            match entry {
                Ok(entry) if entry.kind == EntryKind::Directory || predicate(&entry) => {
                    batch.push(entry)
                }
                Ok(_) => self.incomplete_listing(filter)?,
                Err(error) => {
                    self.incomplete_listing(filter)?;
                    self.issue("unreadable", Path::new(""), &error.to_string())?;
                    if strict {
                        return Err(error.into());
                    }
                }
            }
            if batch.len() == self.batch_size {
                self.insert_batch(&batch, filter, progress, cancel)?;
                batch.clear();
            }
        }
        self.insert_batch(&batch, filter, progress, cancel)?;
        interrupted(cancel)
    }

    fn incomplete_listing(&self, filter: &ScanFilter<'_>) -> Result<()> {
        if let Some(source) = filter.listing {
            self.conn.execute(
                "UPDATE scan_dirs SET complete=0 WHERE source_key=?1",
                [source.key()],
            )?;
        }
        Ok(())
    }

    fn insert_batch(
        &self,
        batch: &[BackendEntry],
        filter: &ScanFilter<'_>,
        progress: &ScanProgress,
        cancel: &CancelFlag,
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        for entry in batch {
            interrupted(cancel)?;
            if entry.hidden && entry.kind != EntryKind::Symlink {
                self.incomplete_listing(filter)?;
                continue;
            }
            if let SourceId::Path { path } = &entry.source {
                let canonical = crate::safety::canonicalize_best_effort(path);
                let relative = filter
                    .root
                    .and_then(|root| path.strip_prefix(root).ok())
                    .map(|tail| tail.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                if filter.excludes(&relative, &canonical) {
                    self.incomplete_listing(filter)?;
                    continue;
                }
            }
            match entry.kind {
                EntryKind::Directory => self.insert_directory(entry)?,
                EntryKind::Symlink => {
                    self.incomplete_listing(filter)?;
                    self.issue("symlink", &entry.file.path, "never followed")?;
                }
                EntryKind::File => {
                    // Only filesystem inode IDs identify aliases; provider IDs
                    // from different authorities must never collide.
                    let alias = match &entry.source {
                        SourceId::Path { .. } => entry
                            .file
                            .file_id
                            .as_ref()
                            .map(|id| format!("inode:{id}"))
                            .unwrap_or_else(|| entry.source.key()),
                        _ => entry.source.key(),
                    };
                    let category = serde_json::to_string(&crate::classify::classify_by_extension(
                        &entry.file.path,
                    ))?;
                    self.conn.prepare_cached("INSERT OR IGNORE INTO scan_entries(source_key,source,path,file,size,mtime,alias,backend,parent,category) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)")?.execute(params![entry.source.key(),serde_json::to_string(&entry.source)?,entry.file.path.to_string_lossy(),serde_json::to_string(&entry.file)?,entry.file.size as i64,entry.file.mtime,alias,serde_json::to_string(entry)?,entry.file.path.parent().map(|p| p.to_string_lossy().into_owned()),category])?;
                    if entry.file.size > 0 {
                        progress.files_scanned.fetch_add(1, Ordering::Relaxed);
                        progress
                            .bytes_scanned
                            .fetch_add(entry.file.size, Ordering::Relaxed);
                    }
                }
                EntryKind::Other => self.incomplete_listing(filter)?,
            }
        }
        tx.commit()?;
        if let Some(tick) = &progress.on_tick {
            tick(
                progress.files_scanned.load(Ordering::Relaxed),
                progress.bytes_scanned.load(Ordering::Relaxed),
            );
        }
        Ok(())
    }

    fn issue(&self, kind: &str, path: &Path, reason: &str) -> Result<()> {
        self.conn
            .prepare_cached("INSERT INTO scan_issues(kind,path,reason) VALUES(?1,?2,?3)")?
            .execute(params![
                kind,
                path.to_string_lossy(),
                reason.chars().take(120).collect::<String>()
            ])?;
        Ok(())
    }

    pub fn counts(&self) -> Result<ScanCounts> {
        let (files,bytes,empty) = self.conn.query_row("SELECT count(CASE WHEN size>0 THEN 1 END),coalesce(sum(size),0),count(CASE WHEN size=0 THEN 1 END) FROM scan_entries", [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        let count = |kind: &str| -> Result<usize> {
            Ok(self.conn.query_row(
                "SELECT count(*) FROM scan_issues WHERE kind=?1",
                [kind],
                |r| r.get(0),
            )?)
        };
        Ok(ScanCounts {
            files,
            bytes,
            empty,
            unreadable: count("unreadable")?,
            symlinks: count("symlink")?,
        })
    }

    fn member(&self, id: i64) -> Result<CatalogMember> {
        let (source, file, hash, backend, group_id): (
            String,
            String,
            Option<String>,
            String,
            Option<String>,
        ) = self.conn.query_row(
            "SELECT source,file,full_hash,backend,group_id FROM scan_entries WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;
        let file: FileEntry = serde_json::from_str(&file)?;
        Ok(CatalogMember {
            id,
            source: serde_json::from_str(&source)?,
            snapshot: FileSnapshot {
                size: file.size,
                mtime: file.mtime,
                hash: hash.clone(),
            },
            file,
            entry: serde_json::from_str(&backend)?,
            hash,
            group_id,
        })
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn entry(&self, id: i64) -> Result<CatalogMember> {
        self.member(id)
    }

    pub fn entries_page(&self, after: i64, limit: usize) -> Result<Page<CatalogMember>> {
        let ids: Vec<i64> = self
            .conn
            .prepare_cached("SELECT id FROM scan_entries WHERE id>?1 ORDER BY id LIMIT ?2")?
            .query_map(params![after, bounded(limit) as i64], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut items = Vec::with_capacity(ids.len());
        for id in ids {
            items.push(self.member(id)?);
        }
        let last = items.last().map(|m| m.id).unwrap_or(after);
        let more: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM scan_entries WHERE id>?1)",
            [last],
            |r| r.get(0),
        )?;
        Ok(Page {
            items,
            next: more.then_some(last),
        })
    }

    pub fn full_hash_for(&self, source: &SourceId) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT full_hash FROM scan_entries WHERE source_key=?1",
                [source.key()],
                |r| r.get(0),
            )
            .optional()?
            .flatten())
    }

    pub fn duplicate_groups_page(&self, after: i64, limit: usize) -> Result<Page<GroupHeader>> {
        self.group_rows(after, limit)
    }

    /// SQL candidate sets are keyset-paged even for a single enormous size or
    /// hash bucket. Hashing reuses the sole shared streaming implementation.
    pub fn dedupe(
        &self,
        reader: &dyn ContentReader,
        cancel: &CancelFlag,
        progress: &(dyn Fn(u64, u64) + Send + Sync),
    ) -> Result<()> {
        self.require_phase("scanned")?;
        let canonical = "e.id=(SELECT min(a.id) FROM scan_entries a WHERE a.alias=e.alias)";
        let size_candidates = format!("SELECT e.id FROM scan_entries e WHERE e.id>?1 AND e.size>0 AND {canonical} AND EXISTS(SELECT 1 FROM scan_entries b WHERE b.size=e.size AND b.alias<>e.alias) ORDER BY e.id LIMIT 128");
        self.hash_stage(reader, &size_candidates, false, cancel, progress)?;
        let partial_candidates = format!("SELECT e.id FROM scan_entries e WHERE e.id>?1 AND e.partial IS NOT NULL AND {canonical} AND EXISTS(SELECT 1 FROM scan_entries b WHERE b.size=e.size AND b.partial=e.partial AND b.alias<>e.alias) ORDER BY e.id LIMIT 128");
        self.hash_stage(reader, &partial_candidates, true, cancel, progress)?;
        interrupted(cancel)?;
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("UPDATE scan_entries AS e SET full_hash=(SELECT c.full_hash FROM scan_entries c WHERE c.alias=e.alias ORDER BY c.id LIMIT 1) WHERE full_hash IS NULL",[])?;
        tx.execute("INSERT INTO scan_groups(id,hash,size,count) SELECT 'dup-'||min(id),full_hash,size,count(*) FROM scan_entries WHERE full_hash IS NOT NULL GROUP BY size,full_hash HAVING count(*)>1", [])?;
        tx.execute("UPDATE scan_entries SET group_id=(SELECT id FROM scan_groups g WHERE g.size=scan_entries.size AND g.hash=scan_entries.full_hash)", [])?;
        tx.commit()?;
        // Preserve the shared detector's extra byte verification for small
        // collision groups, without ever loading a large same-size bucket.
        let mut after = 0;
        loop {
            interrupted(cancel)?;
            let rows:Vec<(i64,String)>=self.conn.prepare_cached("SELECT cursor,id FROM scan_groups WHERE cursor>?1 AND count<=8 ORDER BY cursor LIMIT 128")?.query_map([after],|r|Ok((r.get(0)?,r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
            if rows.is_empty() {
                break;
            }
            for (cursor, group) in rows {
                after = cursor;
                let members = self.members_page(&group, 0, 8)?;
                if let Some(first) = members.items.first() {
                    for member in members.items.iter().skip(1) {
                        if !dedupe::byte_equal_with(reader, &first.source, &member.source, cancel)?
                        {
                            self.issue(
                                "unreadable",
                                &member.file.path,
                                "content changed during verification",
                            )?;
                            return Err(Error::ChangedSinceScan(member.file.path.clone()));
                        }
                    }
                }
            }
        }
        interrupted(cancel)?;
        self.conn
            .execute("UPDATE scan_state SET phase='deduped' WHERE id=1", [])?;
        Ok(())
    }

    fn hash_stage(
        &self,
        reader: &dyn ContentReader,
        sql: &str,
        full: bool,
        cancel: &CancelFlag,
        progress: &(dyn Fn(u64, u64) + Send + Sync),
    ) -> Result<()> {
        let sql = sql.replace("LIMIT 128", &format!("LIMIT {}", self.batch_size));
        let count_sql = format!(
            "SELECT count(*) FROM ({})",
            sql.split(" ORDER BY").next().unwrap_or(&sql)
        );
        let total: u64 = self.conn.query_row(&count_sql, [0], |r| r.get(0))?;
        if total == 0 {
            progress(0, 0);
            return interrupted(cancel);
        }
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(self.threads)
            .build()
            .map_err(|e| Error::ActionFailed(e.to_string()))?;
        let mut after = 0;
        let mut done = 0;
        progress(0, total);
        loop {
            interrupted(cancel)?;
            let ids: Vec<i64> = self
                .conn
                .prepare_cached(&sql)?
                .query_map([after], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            if ids.is_empty() {
                break;
            }
            let mut candidates = Vec::with_capacity(ids.len());
            for id in ids {
                let member = self.member(id)?;
                let key = member.source.key();
                // Providers may revoke access or change generations without
                // changing mtime. Never trust a prior grant's cached content.
                let trusted_cache = member.source.is_path();
                let mut partial = if trusted_cache {
                    cache::get_partial(&self.conn, &key, member.file.size, member.file.mtime)
                        .filter(|h| h.starts_with(dedupe::PARTIAL_FORMAT))
                } else {
                    None
                };
                let cached = if full && trusted_cache {
                    cache::get_full(&self.conn, &key, member.file.size, member.file.mtime)
                        .filter(|h| !h.is_empty())
                } else if !full {
                    partial
                        .as_ref()
                        .map(|h| h[dedupe::PARTIAL_FORMAT.len()..].to_string())
                } else {
                    None
                };
                if full && partial.is_none() {
                    let value: String = self.conn.query_row(
                        "SELECT partial FROM scan_entries WHERE id=?1",
                        [id],
                        |r| r.get(0),
                    )?;
                    partial = Some(format!("{}{value}", dedupe::PARTIAL_FORMAT));
                }
                after = id;
                candidates.push((member, key, partial, cached));
            }
            let hashed: Vec<_> = pool.install(|| {
                candidates
                    .into_par_iter()
                    .map(|(member, key, partial, cached)| {
                        let value = (|| -> Result<String> {
                            interrupted(cancel)?;
                            if let Some(hash) = cached {
                                return Ok(hash);
                            }
                            if full {
                                let (hash, len) =
                                    dedupe::hash_stream(reader, &member.source, cancel)?;
                                if len != member.file.size {
                                    return Err(Error::ChangedSinceScan(member.file.path.clone()));
                                }
                                Ok(hash)
                            } else {
                                Ok(dedupe::partial_hash_cancellable(
                                    reader,
                                    &member.source,
                                    member.file.size,
                                    cancel,
                                )?)
                            }
                        })();
                        (member, key, partial, value)
                    })
                    .collect()
            });
            interrupted(cancel)?;
            let tx = self.conn.unchecked_transaction()?;
            for (member, key, partial, value) in hashed {
                let value = match value {
                    Ok(value) => value,
                    Err(error) => {
                        tx.rollback()?;
                        self.issue("unreadable", &member.file.path, &error.to_string())?;
                        return Err(error);
                    }
                };
                let (id, size, mtime) = (member.id, member.file.size, member.file.mtime);
                if full {
                    let partial = partial
                        .ok_or_else(|| Error::ActionFailed("partial-hash-missing".into()))?;
                    cache::put(&self.conn, &key, size, mtime, &value, &partial)?;
                    tx.prepare_cached("UPDATE scan_entries SET full_hash=?1 WHERE id=?2")?
                        .execute(params![value, id])?;
                } else {
                    let cached_full =
                        cache::get_full(&self.conn, &key, size, mtime).unwrap_or_default();
                    cache::put(
                        &self.conn,
                        &key,
                        size,
                        mtime,
                        &cached_full,
                        &format!("{}{value}", dedupe::PARTIAL_FORMAT),
                    )?;
                    tx.prepare_cached("UPDATE scan_entries SET partial=?1 WHERE id=?2")?
                        .execute(params![value, id])?;
                }
                done += 1;
            }
            tx.commit()?;
            progress(done, total);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn build_plan(
        &self,
        root: &Path,
        mode: OrganizeMode,
        rules: &RulesConfig,
        config: &KeeperConfig,
        now: i64,
        cancel: &CancelFlag,
    ) -> Result<()> {
        self.build_plan_reviewed(
            root,
            mode,
            rules,
            config,
            &crate::rules::LargeOldReviewConfig::default(),
            now,
            cancel,
        )
    }

    /// Build a plan with an explicit large/old review policy (F2). Suggestions
    /// are always inserted disabled and never enter `Rapikan` selection.
    #[allow(clippy::too_many_arguments)]
    pub fn build_plan_reviewed(
        &self,
        root: &Path,
        mode: OrganizeMode,
        rules: &RulesConfig,
        config: &KeeperConfig,
        review: &crate::rules::LargeOldReviewConfig,
        now: i64,
        cancel: &CancelFlag,
    ) -> Result<()> {
        self.build_plan_with_rules(
            root,
            mode,
            rules,
            config,
            review,
            &crate::rules::RuleSet::default(),
            now,
            cancel,
        )
    }

    /// Build a plan with user rules applied first-match-wins (F8). A matching
    /// rule produces a Move/Rename only; quarantine-backed intentions and
    /// empty-folder cleanup are unaffected.
    #[allow(clippy::too_many_arguments)]
    pub fn build_plan_with_rules(
        &self,
        root: &Path,
        mode: OrganizeMode,
        rules: &RulesConfig,
        config: &KeeperConfig,
        review: &crate::rules::LargeOldReviewConfig,
        rule_set: &crate::rules::RuleSet,
        now: i64,
        cancel: &CancelFlag,
    ) -> Result<()> {
        review.validate()?;
        rule_set.validate()?;
        self.build_plan_with_junk(
            root,
            mode,
            rules,
            config,
            review,
            rule_set,
            &crate::rules::JunkPolicy::default(),
            now,
            cancel,
        )
    }

    /// Full build including the junk policy (F11). Junk becomes quarantine
    /// actions, so it is buried in the retention-controlled quarantine rather
    /// than deleted.
    #[allow(clippy::too_many_arguments)]
    pub fn build_plan_with_junk(
        &self,
        root: &Path,
        mode: OrganizeMode,
        rules: &RulesConfig,
        config: &KeeperConfig,
        review: &crate::rules::LargeOldReviewConfig,
        rule_set: &crate::rules::RuleSet,
        junk: &crate::rules::JunkPolicy,
        now: i64,
        cancel: &CancelFlag,
    ) -> Result<()> {
        junk.validate()?;
        self.require_phase("deduped")?;
        self.conn.execute(
            "UPDATE scan_state SET phase='planning',root=?1,config=?2 WHERE id=1",
            params![
                serde_json::to_string(root)?,
                serde_json::to_string(&(mode, rules, config, now, review, rule_set, junk))?
            ],
        )?;
        let mut cursor = 0;
        loop {
            interrupted(cancel)?;
            let groups = self.group_rows(cursor, PAGE_SIZE)?;
            if groups.items.is_empty() {
                break;
            }
            for group in groups.items {
                cursor = group.cursor;
                let mut after = 0;
                let mut best: Option<(i64, i64, FileEntry)> = None;
                loop {
                    let page = self.members_page(&group.id, after, PAGE_SIZE)?;
                    if page.items.is_empty() {
                        break;
                    }
                    for member in page.items {
                        interrupted(cancel)?;
                        after = member.id;
                        let score = config.rank_for(&member.file, now);
                        if best.as_ref().is_none_or(|(_, s, _)| score > *s) {
                            best = Some((member.id, score, member.file));
                        }
                    }
                }
                let (id, _, file) = best.ok_or(Error::EmptyKeeper)?;
                self.conn.execute(
                    "UPDATE scan_groups SET keeper=?1,reason=?2 WHERE id=?3",
                    params![
                        id,
                        keeper::reason_with_strategy(&file, config.strategy),
                        group.id
                    ],
                )?;
                self.write_group_actions(&group.id, id, cancel)?;
            }
        }
        self.build_empty_files(cancel)?;
        self.build_junk_actions(junk, now, cancel)?;
        // User rules run before review and organization: a rule is an explicit
        // instruction, so it outranks an automatic move. Quarantine-backed
        // intentions were planned first and still win over a rule.
        self.build_rule_actions(root, rule_set, now, cancel)?;
        // Review is planned before organization so an explicit review prompt
        // outranks a cosmetic move; quarantine-backed intentions (duplicates,
        // empty files) were planned first and therefore win.
        self.build_review_suggestions(root, review, now, cancel)?;
        let reviewed_roots = self.roots()?;
        let mut after = 0;
        let mut ordinal = 0;
        loop {
            interrupted(cancel)?;
            let ids:Vec<i64>=self.conn.prepare_cached("SELECT e.id FROM scan_entries e WHERE e.id>?1 AND e.size>0 AND NOT EXISTS(SELECT 1 FROM scan_actions a WHERE a.source_path=e.path) ORDER BY e.id LIMIT 128")?.query_map([after],|r|r.get(0))?.collect::<rusqlite::Result<_>>()?;
            if ids.is_empty() {
                break;
            }
            let tx = self.conn.unchecked_transaction()?;
            for id in ids {
                interrupted(cancel)?;
                after = id;
                let member = self.member(id)?;
                let Some(owner) = Self::owning_root(&reviewed_roots, &member.file.path) else {
                    continue;
                };
                if let Some(action) =
                    plan::organization_action(owner, &member.file, mode, rules, now, ordinal + 1)
                {
                    ordinal += 1;
                    self.insert_action(&action)?;
                }
            }
            tx.commit()?;
        }
        self.build_empty_directories(root, cancel)?;
        interrupted(cancel)?;
        self.conn
            .execute("UPDATE scan_state SET phase='ready' WHERE id=1", [])?;
        Ok(())
    }

    /// Add opt-in ZIP proposals after ordinary desktop planning. Work solely
    /// from reviewed catalog rows; toggles and keeper changes never rerun this.
    pub fn apply_archive_policy(
        &self,
        config: &crate::archive::ArchiveConfig,
        now: i64,
        cancel: &CancelFlag,
    ) -> Result<()> {
        if !config.enabled {
            return Ok(());
        }
        config.validate()?;
        interrupted(cancel)?;
        self.require_phase("ready")?;
        let roots = self.roots()?;
        let tx = self.conn.unchecked_transaction()?;
        let mut after = 0;
        let mut changed = false;
        loop {
            interrupted(cancel)?;
            let ids: Vec<i64> = tx
                .prepare_cached(
                    "SELECT e.id FROM scan_entries e WHERE e.id>?1 AND e.size>0
                       AND e.mtime<>0 AND e.group_id IS NULL
                       AND NOT EXISTS(SELECT 1 FROM scan_actions a WHERE a.source_path=e.path
                         AND NOT (json_extract(a.action,'$.action.kind')='move'
                           AND (a.category IN ('\"rapikan\"','\"installer\"')
                             OR (a.category='\"tinjauan\"' AND a.enabled=0))))
                     ORDER BY e.id LIMIT 128",
                )?
                .query_map([after], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            if ids.is_empty() {
                break;
            }
            for id in ids {
                interrupted(cancel)?;
                after = id;
                let member = self.member(id)?;
                // Filesystem archives are deliberately unavailable to MediaStore.
                if !matches!(member.source, SourceId::Path { .. }) {
                    continue;
                }
                let Some(root) = Self::owning_root(&roots, &member.file.path) else {
                    continue;
                };
                let Some(action) = config.proposal(root, &member.file, now, id) else {
                    continue;
                };
                tx.execute(
                    "DELETE FROM scan_actions WHERE source_path=?1",
                    [member.file.path.to_string_lossy()],
                )?;
                self.insert_action(&action)?;
                // The disabled proposal retains its original for now. Neither
                // its source ancestors nor its future ZIP ancestors may be
                // quarantined by an earlier cosmetic-move cleanup proposal.
                let Action::Archive { from, to } = &action.action else {
                    unreachable!();
                };
                for target in [from, to] {
                    let mut parent = target.parent();
                    while let Some(path) = parent {
                        if path == root || !path.starts_with(root) {
                            break;
                        }
                        tx.execute(
                            "DELETE FROM scan_actions WHERE source_path=?1
                               AND json_extract(action,'$.action.kind')='quarantine_empty_dir'",
                            [path.to_string_lossy()],
                        )?;
                        tx.execute(
                            "DELETE FROM scan_dir_snapshots WHERE path=?1",
                            [path.to_string_lossy()],
                        )?;
                        parent = path.parent();
                    }
                }
                changed = true;
            }
        }
        interrupted(cancel)?;
        if changed {
            tx.execute("UPDATE scan_state SET revision=revision+1 WHERE id=1", [])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Zero-byte files are already indexed; give each one a quarantine action
    /// and the exact BLAKE3 of empty bytes so the executor can verify it.
    fn build_empty_files(&self, cancel: &CancelFlag) -> Result<()> {
        let empty_hash = blake3::hash(&[]).to_hex().to_string();
        let mut after = 0;
        loop {
            interrupted(cancel)?;
            let ids: Vec<i64> = self
                .conn
                .prepare_cached(
                    "SELECT id FROM scan_entries WHERE id>?1 AND size=0
                     AND NOT EXISTS(SELECT 1 FROM scan_actions a WHERE a.source_path=scan_entries.path)
                     ORDER BY id LIMIT 128",
                )?
                .query_map([after], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            if ids.is_empty() {
                break;
            }
            let tx = self.conn.unchecked_transaction()?;
            for id in ids {
                interrupted(cancel)?;
                after = id;
                let member = self.member(id)?;
                tx.prepare_cached("UPDATE scan_entries SET full_hash=?1 WHERE id=?2")?
                    .execute(params![empty_hash, id])?;
                self.insert_action(&crate::plan::empty_file_action(
                    &member.file.path,
                    id as usize,
                ))?;
            }
            tx.commit()?;
        }
        Ok(())
    }

    /// Public insertion for shell-driven, already-validated actions (F10).
    /// Still refuses anything that is not a reviewed plan action.
    pub fn insert_action_public(&self, action: &PlanAction) -> Result<()> {
        self.require_phase("ready")?;
        self.insert_action(action)
    }

    fn insert_action(&self, action: &PlanAction) -> Result<()> {
        let destination = match &action.action {
            Action::Move { to, .. } | Action::Rename { to, .. } | Action::Archive { to, .. } => {
                Some(to.to_string_lossy().into_owned())
            }
            _ => None,
        };
        // `mtime` stays 0 for ordinary actions: it only orders review rows,
        // which are inserted directly with their scanned value.
        self.conn.prepare_cached("INSERT INTO scan_actions(id,action,enabled,category,group_id,source_path,destination,bytes,mtime) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,0)")?.execute(params![action.id,serde_json::to_string(action)?,action.enabled,serde_json::to_string(&action.category)?,action.group_id,action.action.target_path().map(|p|p.to_string_lossy().into_owned()),destination,action.bytes_affected as i64])?;
        Ok(())
    }

    fn write_group_actions(&self, group: &str, keeper_id: i64, cancel: &CancelFlag) -> Result<()> {
        let keeper = self.member(keeper_id)?;
        let mut after = 0;
        let mut ordinal = 0;
        loop {
            interrupted(cancel)?;
            let page = self.members_page(group, after, PAGE_SIZE)?;
            if page.items.is_empty() {
                break;
            }
            let tx = self.conn.unchecked_transaction()?;
            for member in page.items {
                after = member.id;
                if member.id == keeper_id {
                    continue;
                }
                let aliases:usize=self.conn.query_row("SELECT count(*) FROM scan_entries WHERE alias=(SELECT alias FROM scan_entries WHERE id=?1)",[member.id],|r|r.get(0))?;
                if aliases > 1 {
                    continue;
                }
                ordinal += 1;
                self.insert_action(&plan::duplicate_action(
                    group,
                    ordinal,
                    &member.file,
                    &keeper.file,
                ))?;
            }
            tx.commit()?;
        }
        Ok(())
    }

    fn build_empty_directories(&self, root: &Path, cancel: &CancelFlag) -> Result<()> {
        // Rebuilding must not accumulate previous snapshots/actions.
        self.conn.execute("DELETE FROM scan_dir_snapshots", [])?;
        self.conn.execute(
            "DELETE FROM scan_actions WHERE json_extract(action,'$.action.kind')='quarantine_empty_dir'",
            [],
        )?;
        self.conn.execute("UPDATE scan_dirs SET blocked=0", [])?;
        self.conn.execute_batch("CREATE TEMP TABLE IF NOT EXISTS accepted_dirs(path TEXT PRIMARY KEY); DELETE FROM accepted_dirs;")?;
        let mut after = 0;
        loop {
            interrupted(cancel)?;
            let rows:Vec<(i64,String,Option<String>)>=self.conn.prepare_cached("SELECT e.id,e.path,(SELECT destination FROM scan_actions a WHERE a.source_path=e.path AND a.enabled=1 LIMIT 1) FROM scan_entries e WHERE e.id>?1 AND (NOT EXISTS(SELECT 1 FROM scan_actions a WHERE a.source_path=e.path AND a.enabled=1) OR EXISTS(SELECT 1 FROM scan_actions a WHERE a.source_path=e.path AND a.destination IS NOT NULL)) ORDER BY e.id LIMIT 128")?.query_map([after],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
            if rows.is_empty() {
                break;
            }
            let tx = self.conn.unchecked_transaction()?;
            for (id, path, destination) in rows {
                interrupted(cancel)?;
                after = id;
                let target = PathBuf::from(destination.unwrap_or(path));
                let mut parent = target.parent();
                while let Some(path) = parent {
                    if self.is_reviewed_root(path)? || !self.owns(path)? {
                        break;
                    }
                    tx.prepare_cached("UPDATE scan_dirs SET blocked=1 WHERE path=?1")?
                        .execute([path.to_string_lossy()])?;
                    parent = path.parent();
                }
            }
            tx.commit()?;
        }
        // Even disabled destinations must survive a later review toggle.
        let mut destination_cursor = 0;
        loop {
            interrupted(cancel)?;
            let rows: Vec<(i64, String)> = self
                .conn
                .prepare_cached(
                    "SELECT seq,destination FROM scan_actions
                 WHERE seq>?1 AND destination IS NOT NULL ORDER BY seq LIMIT 128",
                )?
                .query_map([destination_cursor], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            if rows.is_empty() {
                break;
            }
            let tx = self.conn.unchecked_transaction()?;
            for (seq, destination) in rows {
                interrupted(cancel)?;
                destination_cursor = seq;
                let destination = PathBuf::from(destination);
                let mut parent = destination.parent();
                while let Some(path) = parent {
                    if self.is_reviewed_root(path)? || !self.owns(path)? {
                        break;
                    }
                    tx.prepare_cached("UPDATE scan_dirs SET blocked=1 WHERE path=?1")?
                        .execute([path.to_string_lossy()])?;
                    parent = path.parent();
                }
            }
            tx.commit()?;
        }
        // A depth/id ordering is persisted as insertion order for safe child-first removal.
        let mut depth = i64::MAX;
        let mut last = 0;
        loop {
            interrupted(cancel)?;
            let rows:Vec<(i64,String,i64,String)>=self.conn.prepare_cached("SELECT id,path,depth,source FROM scan_dirs WHERE blocked=0 AND path<>?1 AND (depth<?2 OR (depth=?2 AND id>?3)) ORDER BY depth DESC,id LIMIT 128")?.query_map(params![root.to_string_lossy(),depth,last],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?.collect::<rusqlite::Result<_>>()?;
            if rows.is_empty() {
                break;
            }
            let tx = self.conn.unchecked_transaction()?;
            for (id, path, d, source) in rows {
                interrupted(cancel)?;
                depth = d;
                last = id;
                let dir = PathBuf::from(path);
                // A directory is empty only when every direct file child has an
                // enabled removal action and every child directory was itself
                // accepted. Unreadable or excluded content fails closed.
                let pending_file: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM scan_entries e WHERE e.parent=?1
                       AND NOT EXISTS(SELECT 1 FROM scan_actions a
                         WHERE a.source_path=e.path AND a.enabled=1))",
                    [dir.to_string_lossy()],
                    |r| r.get(0),
                )?;
                let pending_dir: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM scan_dirs d WHERE d.parent=?1
                       AND NOT EXISTS(SELECT 1 FROM accepted_dirs a WHERE a.path=d.path))",
                    [dir.to_string_lossy()],
                    |r| r.get(0),
                )?;
                if pending_file || pending_dir {
                    continue;
                }
                // The scan skips hidden entries, so counted children alone would
                // call a folder holding `.secret` empty. List the real directory
                // and require every entry to have an approved removal action.
                let source: SourceId = serde_json::from_str(&source)?;
                let SourceId::Path { .. } = &source else {
                    continue;
                };
                let mut children = 0i64;
                let mut approved = true;
                for child in crate::backend::FsBackend::list_directory(&dir, cancel)? {
                    let child = child?;
                    if child.kind == EntryKind::Symlink {
                        approved = false;
                        break;
                    }
                    children += 1;
                    let indexed: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM scan_actions a
                           WHERE a.source_path=?1 AND a.enabled=1)",
                        [child.file.path.to_string_lossy()],
                        |r| r.get(0),
                    )?;
                    let child_dir: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM accepted_dirs a WHERE a.path=?1)",
                        [child.file.path.to_string_lossy()],
                        |r| r.get(0),
                    )?;
                    if !indexed && !child_dir {
                        approved = false;
                        break;
                    }
                }
                if !approved {
                    continue;
                }
                let identity: Option<String> =
                    tx.query_row("SELECT identity FROM scan_dirs WHERE id=?1", [id], |r| {
                        r.get(0)
                    })?;
                let Some(identity) = identity else {
                    continue;
                };
                tx.prepare_cached(
                    "INSERT OR REPLACE INTO scan_dir_snapshots(path,identity,child_count) VALUES(?1,?2,?3)",
                )?
                .execute(params![dir.to_string_lossy(), identity, children])?;
                tx.prepare_cached("INSERT OR IGNORE INTO accepted_dirs(path) VALUES(?1)")?
                    .execute([dir.to_string_lossy()])?;
                self.insert_action(&PlanAction {
                    id: format!("qdir-{id}"),
                    action: Action::QuarantineEmptyDir {
                        path: dir.clone(),
                        reason: "Folder kosong, disimpan di karantina".into(),
                    },
                    category: Category::FolderKosong,
                    reason: "Folder kosong, disimpan di karantina".into(),
                    bytes_affected: 0,
                    enabled: true,
                    group_id: None,
                })?;
            }
            tx.commit()?;
        }
        Ok(())
    }

    pub fn summary(&self) -> Result<PlanSummary> {
        self.require_phase("ready")?;
        let mut summary = PlanSummary {
            files_found: self.counts()?.files as usize,
            ..Default::default()
        };
        summary.duplicate_groups =
            self.conn
                .query_row("SELECT count(*) FROM scan_groups", [], |r| r.get(0))?;
        summary.bytes_reclaimable = self.conn.query_row(
            "SELECT coalesce(sum(bytes),0) FROM scan_actions WHERE group_id IS NOT NULL",
            [],
            |r| r.get(0),
        )?;
        let mut stmt = self.conn.prepare_cached(
            "SELECT category,count(*),sum(enabled) FROM scan_actions GROUP BY category",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, usize>(1)?,
                r.get::<_, usize>(2)?,
            ))
        })?;
        for row in rows {
            let (category, count, enabled) = row?;
            summary.total_actions += count;
            summary.enabled_actions += enabled;
            match serde_json::from_str::<Category>(&category)? {
                Category::Duplikat => summary.duplicate_files = count,
                Category::Installer => summary.installers_archived = count,
                Category::FolderKosong => {}
                Category::Rapikan => {}
                Category::Rules => summary.rule_actions = count,
                Category::Rename => summary.renamed = count,
                Category::Junk => summary.junk = count,
                Category::Tinjauan => summary.suggestions = count,
                Category::Archive => summary.zip_archives = count,
            }
        }
        summary.empty_dirs = self.conn.query_row(
            "SELECT count(*) FROM scan_actions
             WHERE json_extract(action,'$.action.kind')='quarantine_empty_dir'",
            [],
            |r| r.get(0),
        )?;
        summary.empty_files = self.conn.query_row(
            "SELECT count(*) FROM scan_actions
             WHERE category=?1 AND json_extract(action,'$.action.kind')='quarantine' AND bytes=0",
            [serde_json::to_string(&Category::FolderKosong)?],
            |r| r.get(0),
        )?;
        summary.photos_to_move = self.conn.query_row(
            "SELECT count(*) FROM scan_actions WHERE category=?1 AND instr(destination,'Gambar')>0",
            [serde_json::to_string(&Category::Rapikan)?],
            |r| r.get(0),
        )?;
        summary.suggestions_bytes = self.conn.query_row(
            "SELECT coalesce(sum(bytes),0) FROM scan_actions WHERE category=?1",
            [serde_json::to_string(&Category::Tinjauan)?],
            |r| r.get(0),
        )?;
        summary.archive_bytes = self.conn.query_row(
            "SELECT coalesce(sum(bytes),0) FROM scan_actions WHERE category=?1",
            [serde_json::to_string(&Category::Archive)?],
            |r| r.get(0),
        )?;
        Ok(summary)
    }

    pub fn page(&self, after: i64, limit: usize) -> Result<PlanPage> {
        self.page_filtered(after, limit, None)
    }

    pub fn page_filtered(
        &self,
        after: i64,
        limit: usize,
        category: Option<Category>,
    ) -> Result<PlanPage> {
        let mut plan = Plan {
            root: self.root()?,
            roots: self.roots()?,
            summary: self.summary()?,
            ..Default::default()
        };
        let category = category.map(|c| serde_json::to_string(&c)).transpose()?;
        let mut stmt=self.conn.prepare_cached("SELECT seq,action,enabled FROM scan_actions WHERE seq>?1 AND (?2 IS NULL OR category=?2) ORDER BY seq LIMIT ?3")?;
        let rows = stmt.query_map(params![after, category, bounded(limit) as i64], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, bool>(2)?,
            ))
        })?;
        let mut last = after;
        for row in rows {
            let (id, json, enabled) = row?;
            last = id;
            let mut action: PlanAction = serde_json::from_str(&json)?;
            action.enabled = enabled;
            plan.actions.push(action);
        }
        let more:bool=self.conn.query_row("SELECT EXISTS(SELECT 1 FROM scan_actions WHERE seq>?1 AND (?2 IS NULL OR category=?2))",params![last,category],|r|r.get(0))?;
        Ok(PlanPage {
            plan,
            next: more.then_some(last),
        })
    }

    pub(crate) fn action_rows(
        &self,
        after: i64,
        limit: usize,
        enabled_only: bool,
    ) -> Result<Vec<(i64, PlanAction)>> {
        let mut stmt=self.conn.prepare_cached("SELECT seq,action,enabled FROM scan_actions WHERE seq>?1 AND (?2=0 OR enabled=1) ORDER BY seq LIMIT ?3")?;
        let rows = stmt.query_map(params![after, enabled_only, bounded(limit) as i64], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, bool>(2)?,
            ))
        })?;
        let mut result = Vec::with_capacity(bounded(limit));
        for row in rows {
            let (id, json, enabled) = row?;
            let mut action: PlanAction = serde_json::from_str(&json)?;
            action.enabled = enabled;
            result.push((id, action));
        }
        Ok(result)
    }

    fn group_rows(&self, after: i64, limit: usize) -> Result<Page<GroupHeader>> {
        let mut stmt=self.conn.prepare_cached("SELECT cursor,id,hash,count,coalesce(keeper,(SELECT min(e.id) FROM scan_entries e WHERE e.group_id=g.id)),reason FROM scan_groups g WHERE cursor>?1 ORDER BY cursor LIMIT ?2")?;
        let rows = stmt.query_map(params![after, bounded(limit) as i64], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, usize>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        let mut items = Vec::with_capacity(bounded(limit));
        for row in rows {
            let (cursor, id, hash, count, keeper, reason) = row?;
            let (reclaimable_bytes,enabled):(u64,bool)=self.conn.query_row("SELECT coalesce(sum(bytes),0),count(CASE WHEN enabled=0 THEN 1 END)=0 FROM scan_actions WHERE group_id=?1",[&id],|r|Ok((r.get(0)?,r.get(1)?)))?;
            items.push(GroupHeader {
                cursor,
                id,
                hash,
                count,
                keeper,
                keeper_member: self.member(keeper)?,
                reason,
                reclaimable_bytes,
                enabled,
            });
        }
        let last = items.last().map(|g| g.cursor).unwrap_or(after);
        let more: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM scan_groups WHERE cursor>?1)",
            [last],
            |r| r.get(0),
        )?;
        Ok(Page {
            items,
            next: more.then_some(last),
        })
    }

    pub fn groups_page(&self, after: i64, limit: usize) -> Result<Page<GroupHeader>> {
        self.require_phase("ready")?;
        self.group_rows(after, limit)
    }

    pub fn members_page(
        &self,
        group: &str,
        after: i64,
        limit: usize,
    ) -> Result<Page<CatalogMember>> {
        let ids: Vec<i64> = self
            .conn
            .prepare_cached(
                "SELECT id FROM scan_entries WHERE group_id=?1 AND id>?2 ORDER BY id LIMIT ?3",
            )?
            .query_map(params![group, after, bounded(limit) as i64], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut items = Vec::with_capacity(ids.len());
        for id in ids {
            items.push(self.member(id)?);
        }
        let last = items.last().map(|m| m.id).unwrap_or(after);
        let more: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM scan_entries WHERE group_id=?1 AND id>?2)",
            params![group, last],
            |r| r.get(0),
        )?;
        Ok(Page {
            items,
            next: more.then_some(last),
        })
    }

    /// Config persisted by `build_plan`. Catalogs written before the review
    /// policy existed carry a four-element tuple; those get the default
    /// (disabled) policy, so old databases stay readable.
    fn planned_config(
        &self,
    ) -> Result<(
        OrganizeMode,
        RulesConfig,
        i64,
        crate::rules::LargeOldReviewConfig,
    )> {
        let config: String =
            self.conn
                .query_row("SELECT config FROM scan_state WHERE id=1", [], |r| r.get(0))?;
        let parsed: serde_json::Value = serde_json::from_str(&config)?;
        let len = parsed.as_array().map(|a| a.len()).unwrap_or(0);
        if len >= 7 {
            let (mode, rules, _, now, review, _, _) = serde_json::from_value::<(
                OrganizeMode,
                RulesConfig,
                KeeperConfig,
                i64,
                crate::rules::LargeOldReviewConfig,
                crate::rules::RuleSet,
                crate::rules::JunkPolicy,
            )>(parsed)?;
            Ok((mode, rules, now, review))
        } else if len == 6 {
            let (mode, rules, _, now, review, _) = serde_json::from_value::<(
                OrganizeMode,
                RulesConfig,
                KeeperConfig,
                i64,
                crate::rules::LargeOldReviewConfig,
                crate::rules::RuleSet,
            )>(parsed)?;
            Ok((mode, rules, now, review))
        } else if len == 5 {
            let (mode, rules, _, now, review) = serde_json::from_value::<(
                OrganizeMode,
                RulesConfig,
                KeeperConfig,
                i64,
                crate::rules::LargeOldReviewConfig,
            )>(parsed)?;
            Ok((mode, rules, now, review))
        } else {
            let (mode, rules, _, now) =
                serde_json::from_value::<(OrganizeMode, RulesConfig, KeeperConfig, i64)>(parsed)?;
            Ok((
                mode,
                rules,
                now,
                crate::rules::LargeOldReviewConfig::default(),
            ))
        }
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<PlanSummary> {
        self.require_phase("ready")?;
        self.conn.execute(
            "UPDATE scan_actions SET enabled=?1 WHERE id=?2",
            params![enabled, id],
        )?;
        self.conn
            .execute("UPDATE scan_state SET revision=revision+1 WHERE id=1", [])?;
        self.summary()
    }

    pub fn set_all_enabled(
        &self,
        category: Option<Category>,
        enabled: bool,
    ) -> Result<PlanSummary> {
        self.require_phase("ready")?;
        let category = category.map(|c| serde_json::to_string(&c)).transpose()?;
        self.conn.execute(
            "UPDATE scan_actions SET enabled=?1 WHERE ?2 IS NULL OR category=?2",
            params![enabled, category],
        )?;
        self.conn
            .execute("UPDATE scan_state SET revision=revision+1 WHERE id=1", [])?;
        self.summary()
    }

    pub fn set_group_enabled(&self, group: &str, enabled: bool) -> Result<PlanSummary> {
        self.require_phase("ready")?;
        self.conn.execute(
            "UPDATE scan_actions SET enabled=?1 WHERE group_id=?2",
            params![enabled, group],
        )?;
        self.conn
            .execute("UPDATE scan_state SET revision=revision+1 WHERE id=1", [])?;
        self.summary()
    }

    pub fn set_keeper(&self, group: &str, member: i64) -> Result<PlanSummary> {
        self.require_phase("ready")?;
        let valid: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM scan_entries WHERE id=?1 AND group_id=?2)",
            params![member, group],
            |r| r.get(0),
        )?;
        if !valid {
            return Err(Error::EmptyKeeper);
        }
        let file = self.member(member)?.file;
        let (mode, rules, now, review) = self.planned_config()?;
        let keeper_config = self.planned_keeper()?;
        let root = self.root()?;
        self.conn.execute(
            "UPDATE scan_state SET phase='planning',revision=revision+1 WHERE id=1",
            [],
        )?;
        self.conn.execute("DELETE FROM scan_actions WHERE group_id=?1 OR source_path IN (SELECT path FROM scan_entries WHERE group_id=?1)",[group])?;
        self.conn.execute(
            "UPDATE scan_groups SET keeper=?1,reason=?2 WHERE id=?3",
            params![
                member,
                keeper::reason_with_strategy(&file, keeper_config.strategy),
                group
            ],
        )?;
        self.write_group_actions(group, member, &CancelFlag::new())?;
        let mut after = 0;
        loop {
            let page = self.members_page(group, after, PAGE_SIZE)?;
            if page.items.is_empty() {
                break;
            }
            for member in page.items {
                after = member.id;
                let quarantined:bool=self.conn.query_row("SELECT EXISTS(SELECT 1 FROM scan_actions WHERE source_path=?1 AND group_id IS NOT NULL)",[member.file.path.to_string_lossy()],|r|r.get(0))?;
                if !quarantined {
                    if let Some(mut action) = plan::organization_action(
                        &root,
                        &member.file,
                        mode,
                        &rules,
                        now,
                        member.id as usize,
                    ) {
                        action.id = format!("keeper-move-{}", member.id);
                        self.insert_action(&action)?;
                    }
                }
            }
        }
        // Folder actions are rebuilt with new ids, so preserve the user's
        // enable/disable choice by reviewed path, never by the old action id.
        self.conn.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS directory_toggles(
                 category TEXT NOT NULL, source_path TEXT NOT NULL, enabled INTEGER NOT NULL,
                 PRIMARY KEY(category, source_path));
             DELETE FROM directory_toggles;",
        )?;
        self.conn.execute(
            "INSERT INTO directory_toggles SELECT category,source_path,enabled
             FROM scan_actions WHERE category=?1 AND source_path IS NOT NULL",
            [serde_json::to_string(&Category::FolderKosong)?],
        )?;
        self.build_empty_directories(&root, &CancelFlag::new())?;
        self.conn.execute(
            "UPDATE scan_actions SET enabled=coalesce((SELECT enabled FROM directory_toggles d
               WHERE d.category=scan_actions.category AND d.source_path=scan_actions.source_path),
               enabled)
             WHERE category=?1",
            [serde_json::to_string(&Category::FolderKosong)?],
        )?;
        // Review suggestions are rebuilt from the same policy, so keep the
        // user's per-file choice by path exactly as folder actions do.
        self.conn.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS review_toggles(
                 source_path TEXT PRIMARY KEY, enabled INTEGER NOT NULL);
             DELETE FROM review_toggles;",
        )?;
        self.conn.execute(
            "INSERT INTO review_toggles SELECT source_path,enabled FROM scan_actions
               WHERE category=?1 AND source_path IS NOT NULL",
            [serde_json::to_string(&Category::Tinjauan)?],
        )?;
        self.build_review_suggestions(&root, &review, now, &CancelFlag::new())?;
        self.conn.execute(
            "UPDATE scan_actions SET enabled=coalesce(
                 (SELECT enabled FROM review_toggles r WHERE r.source_path=scan_actions.source_path),
                 enabled)
             WHERE category=?1",
            [serde_json::to_string(&Category::Tinjauan)?],
        )?;
        self.conn
            .execute("UPDATE scan_state SET phase='ready' WHERE id=1", [])?;
        self.summary()
    }

    /// Quarantine allowlisted junk (F11). Runs after duplicate/empty planning so
    /// an already-planned file is never claimed twice, and produces the existing
    /// `Quarantine` action, which is reversible for the retention period.
    fn build_junk_actions(
        &self,
        junk: &crate::rules::JunkPolicy,
        now: i64,
        cancel: &CancelFlag,
    ) -> Result<()> {
        self.conn.execute(
            "DELETE FROM scan_actions WHERE category=?1",
            [serde_json::to_string(&Category::Junk)?],
        )?;
        if !junk.enabled {
            return Ok(());
        }
        let mut after = 0i64;
        loop {
            interrupted(cancel)?;
            let ids: Vec<i64> = self
                .conn
                .prepare_cached(
                    "SELECT id FROM scan_entries WHERE id>?1 AND size>0 ORDER BY id LIMIT 128",
                )?
                .query_map([after], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<i64>>>()?;
            if ids.is_empty() {
                break;
            }
            let tx = self.conn.unchecked_transaction()?;
            for id in ids {
                interrupted(cancel)?;
                after = id;
                let member = self.member(id)?;
                let Some(reason) = junk.match_reason(&member.file, now) else {
                    continue;
                };
                // Never double-claim a file the plan already handles.
                let taken: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM scan_actions WHERE source_path=?1)",
                    [member.file.path.to_string_lossy()],
                    |r| r.get(0),
                )?;
                if taken {
                    continue;
                }
                self.insert_action(&PlanAction {
                    id: format!("junk-{id}"),
                    action: Action::Quarantine {
                        path: member.file.path.clone(),
                        reason: reason.clone(),
                    },
                    category: Category::Junk,
                    reason,
                    bytes_affected: member.file.size,
                    enabled: true,
                    // A junk quarantine carries the same duplicate protection as
                    // a group member, so the executor never removes the last
                    // reviewed copy of some content.
                    group_id: Some(format!("junk-{id}")),
                })?;
            }
            tx.commit()?;
        }
        Ok(())
    }

    /// Turn the first matching user rule into a Move/Rename action (F8).
    ///
    /// Rules run after quarantine-backed intentions (duplicates, empty files),
    /// so a rule can never claim a file the plan already removes. Actions are
    /// inserted disabled-or-enabled exactly like organization moves: enabled,
    /// because a rule is an explicit instruction the user wrote.
    fn build_rule_actions(
        &self,
        root: &Path,
        rule_set: &crate::rules::RuleSet,
        now: i64,
        cancel: &CancelFlag,
    ) -> Result<()> {
        self.conn.execute(
            "DELETE FROM scan_actions WHERE json_extract(action,'$.action.kind') IN ('move','rename')
               AND json_extract(action,'$.category')=?1",
            [serde_json::to_string(&Category::Rules)?],
        )?;
        if rule_set.is_empty() {
            return Ok(());
        }
        let mut after = 0i64;
        loop {
            interrupted(cancel)?;
            let ids: Vec<i64> = self
                .conn
                .prepare_cached(
                    "SELECT id FROM scan_entries WHERE id>?1 AND size>0 ORDER BY id LIMIT 128",
                )?
                .query_map([after], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<i64>>>()?;
            if ids.is_empty() {
                break;
            }
            let tx = self.conn.unchecked_transaction()?;
            for id in ids {
                interrupted(cancel)?;
                after = id;
                // A file the plan already quarantines or reviews is taken.
                let path: String =
                    tx.query_row("SELECT path FROM scan_entries WHERE id=?1", [id], |r| {
                        r.get(0)
                    })?;
                // A file the plan already removes is not the rule's to move.
                let taken: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM scan_actions WHERE source_path=?1)",
                    [&path],
                    |r| r.get(0),
                )?;
                if taken {
                    continue;
                }
                let member = self.member(id)?;
                let relative_dir = member
                    .file
                    .path
                    .strip_prefix(root)
                    .ok()
                    .and_then(|tail| tail.parent())
                    .map(|parent| parent.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                let Some(rule) = rule_set.first_match(&member.file, &relative_dir, now) else {
                    continue;
                };
                let Some(action) = Self::rule_plan_action(root, rule, &member.file) else {
                    continue;
                };
                self.insert_action(&action)?;
            }
            tx.commit()?;
        }
        Ok(())
    }

    /// Insert suggest-only review actions for large/old files. Every action is
    /// created disabled: a suggestion is a review prompt, not a removal.
    fn build_review_suggestions(
        &self,
        root: &Path,
        review: &crate::rules::LargeOldReviewConfig,
        now: i64,
        cancel: &CancelFlag,
    ) -> Result<()> {
        self.conn.execute(
            "DELETE FROM scan_actions WHERE category=?1",
            [serde_json::to_string(&Category::Tinjauan)?],
        )?;
        if !review.is_enabled() {
            return Ok(());
        }
        let mut after = 0i64;
        loop {
            interrupted(cancel)?;
            let rows: Vec<i64> = self
                .conn
                .prepare_cached(
                    "SELECT id FROM scan_entries WHERE id>?1 AND size>0 ORDER BY id LIMIT 128",
                )?
                .query_map([after], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            if rows.is_empty() {
                break;
            }
            let tx = self.conn.unchecked_transaction()?;
            for id in rows {
                interrupted(cancel)?;
                after = id;
                let member = self.member(id)?;
                let Some(reason) = review.reason_for(&member.file, now) else {
                    continue;
                };
                // Already filed under the review folder: never suggest it twice.
                if member.file.path.parent() == Some(root.join(REVIEW_FOLDER).as_path()) {
                    continue;
                }
                // Only a removal intention outranks review. An organize move
                // is replaced by the opt-in review suggestion instead of
                // silently suppressing it; organization runs afterwards and
                // skips anything already claimed here.
                let removed: bool = tx.query_row(
                    r#"SELECT EXISTS(SELECT 1 FROM scan_actions WHERE source_path=?1
                       AND (json_extract(action,'$.action.kind')
                           IN ('quarantine','quarantine_empty_dir','archive')
                         OR category IN ('"rules"','"rename"')))"#,
                    [member.file.path.to_string_lossy()],
                    |r| r.get(0),
                )?;
                if removed {
                    continue;
                }
                tx.execute(
                    r#"DELETE FROM scan_actions WHERE source_path=?1
                       AND category IN ('"rapikan"','"installer"')
                       AND json_extract(action,'$.action.kind')='move'"#,
                    [member.file.path.to_string_lossy()],
                )?;
                tx.prepare_cached(
                    "INSERT OR IGNORE INTO scan_actions
                       (id,action,enabled,category,group_id,source_path,destination,bytes,mtime)
                     VALUES(?1,?2,0,?3,NULL,?4,?5,?6,?7)",
                )?
                .execute(params![
                    format!("review-{id}"),
                    serde_json::to_string(&PlanAction {
                        id: format!("review-{id}"),
                        action: Action::Move {
                            from: member.file.path.clone(),
                            to: root.join(REVIEW_FOLDER).join(
                                member
                                    .file
                                    .path
                                    .file_name()
                                    .and_then(|name| name.to_str())
                                    .unwrap_or("file")
                            ),
                        },
                        category: Category::Tinjauan,
                        reason,
                        bytes_affected: member.file.size,
                        enabled: false,
                        group_id: None,
                    })?,
                    serde_json::to_string(&Category::Tinjauan)?,
                    member.file.path.to_string_lossy(),
                    root.join(REVIEW_FOLDER)
                        .join(member.file.path.file_name().unwrap_or_default())
                        .to_string_lossy(),
                    member.file.size as i64,
                    member.file.mtime,
                ])?;
            }
            tx.commit()?;
        }
        Ok(())
    }

    /// Translate one matched rule into the existing action vocabulary. Returns
    /// `None` when the rule would be a no-op (already in place).
    fn rule_plan_action(
        root: &Path,
        rule: &crate::rules::UserRule,
        file: &FileEntry,
    ) -> Option<PlanAction> {
        match &rule.action {
            crate::rules::RuleAction::Move { dest } => {
                let to = root
                    .join(dest.trim_matches('/'))
                    .join(file.path.file_name()?);
                if to == file.path {
                    return None;
                }
                Some(PlanAction {
                    id: format!("rule-{}-{}", rule.id, file.path.to_string_lossy().len()),
                    action: Action::Move {
                        from: file.path.clone(),
                        to,
                    },
                    category: Category::Rules,
                    reason: format!("Aturan Anda: {}", rule.id),
                    bytes_affected: file.size,
                    enabled: true,
                    group_id: None,
                })
            }
            crate::rules::RuleAction::Rename { template } => {
                let rendered = crate::rules::render_rename_template(template, file)?;
                let to = file.path.parent()?.join(rendered);
                if to == file.path {
                    return None;
                }
                Some(PlanAction {
                    id: format!("rule-{}-{}", rule.id, file.path.to_string_lossy().len()),
                    action: Action::Rename {
                        from: file.path.clone(),
                        to,
                    },
                    category: Category::Rules,
                    reason: format!("Aturan Anda: {}", rule.id),
                    bytes_affected: file.size,
                    enabled: true,
                    group_id: None,
                })
            }
        }
    }

    /// One bounded page of large/old review suggestions. Ordering and the
    /// keyset are pushed into SQLite, so no whole-tree list is materialised.
    pub fn suggestions_page(
        &self,
        sort: SuggestionSort,
        after: Option<&SuggestionCursor>,
        limit: usize,
    ) -> Result<SuggestionPage> {
        self.require_phase("ready")?;
        let limit = bounded(limit);
        let category = serde_json::to_string(&Category::Tinjauan)?;
        // A cursor only applies to the ordering that produced it.
        let cursor = after.filter(|cursor| cursor.sort == sort);
        let (order, filter) = match sort {
            SuggestionSort::SizeDesc => (
                "bytes DESC, seq DESC",
                "(?2 IS NULL OR bytes < ?2 OR (bytes = ?2 AND seq < ?3))",
            ),
            SuggestionSort::MtimeAsc => (
                "mtime ASC, seq ASC",
                "(?2 IS NULL OR mtime > ?2 OR (mtime = ?2 AND seq > ?3))",
            ),
            SuggestionSort::NameAsc => (
                "source_path ASC, seq ASC",
                "(?4 IS NULL OR source_path > ?4 OR (source_path = ?4 AND seq > ?3))",
            ),
        };
        // `None` binds SQL NULL, which makes the filter match every row: the
        // first page needs no special case and each sort keeps one stable form.
        let num: Option<i64> = cursor.map(|cursor| cursor.key_num);
        let seq: i64 = cursor.map(|cursor| cursor.seq).unwrap_or(-1);
        let text: Option<String> = cursor.map(|cursor| cursor.key_text.clone());
        let sql = format!(
            "SELECT seq,id,source_path,bytes,mtime,action,enabled FROM scan_actions
             WHERE category=?1 AND {filter} ORDER BY {order} LIMIT ?5"
        );
        let rows: Vec<(i64, String, String, i64, i64, String, bool)> = self
            .conn
            .prepare_cached(&sql)?
            .query_map(params![category, num, seq, text, (limit + 1) as i64], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;

        let has_more = rows.len() > limit;
        let mut items = Vec::with_capacity(limit);
        let mut next = None;
        for (seq, id, path, bytes, mtime, action_json, enabled) in rows.into_iter().take(limit) {
            let action: PlanAction = serde_json::from_str(&action_json)?;
            next = Some(SuggestionCursor {
                sort,
                key_num: match sort {
                    SuggestionSort::SizeDesc => bytes,
                    SuggestionSort::MtimeAsc => mtime,
                    SuggestionSort::NameAsc => 0,
                },
                key_text: match sort {
                    SuggestionSort::NameAsc => path.clone(),
                    _ => String::new(),
                },
                seq,
            });
            items.push(SuggestionRow {
                seq,
                id,
                path: PathBuf::from(path),
                size: bytes.max(0) as u64,
                mtime,
                reason: action.reason,
                enabled,
            });
        }
        if !has_more {
            next = None;
        }
        let total: usize = self.conn.query_row(
            "SELECT count(*) FROM scan_actions WHERE category=?1",
            [category],
            |r| r.get(0),
        )?;
        Ok(SuggestionPage {
            items,
            next,
            total,
            sort,
        })
    }

    pub fn needs_confirmation(&self) -> Result<bool> {
        self.require_phase("ready")?;
        let (quarantines,bytes):(usize,u64)=self.conn.query_row("SELECT count(CASE WHEN json_extract(action,'$.action.kind') IN ('quarantine','quarantine_empty_dir','archive') THEN 1 END),coalesce(sum(bytes),0) FROM scan_actions WHERE enabled=1",[],|r|Ok((r.get(0)?,r.get(1)?)))?;
        Ok(plan::batch_needs_confirmation(quarantines, bytes))
    }

    /// Construct only the reviewed snapshot and one independently verified,
    /// non-quarantined keeper needed by the existing safety executor.
    pub(crate) fn execution_plan(&self, action: &PlanAction) -> Result<Plan> {
        let mut plan = Plan {
            root: self.root()?,
            roots: self.roots()?,
            ..Default::default()
        };
        if let Some(path) = action.action.target_path() {
            let id: Option<i64> = self
                .conn
                .query_row(
                    "SELECT id FROM scan_entries WHERE path=?1 LIMIT 1",
                    [path.to_string_lossy()],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(id) = id {
                let member = self.member(id)?;
                plan.fingerprints
                    .insert(path.to_path_buf(), member.snapshot.clone());
                if let Some(identity) = &member.file.file_id {
                    plan.file_ids.insert(path.to_path_buf(), identity.clone());
                }
                if matches!(
                    action.action,
                    Action::Quarantine { .. } | Action::Archive { .. }
                ) {
                    let mut after = 0;
                    loop {
                        let rows:Vec<(i64,String,String)>=self.conn.prepare_cached("SELECT e.id,e.path,coalesce(e.current_path,e.path) FROM scan_entries e WHERE e.id>?1 AND e.size=?2 AND e.full_hash=?3 AND NOT EXISTS(SELECT 1 FROM scan_actions a WHERE a.source_path=e.path AND a.enabled=1 AND json_extract(a.action,'$.action.kind') IN ('quarantine','archive')) ORDER BY e.id LIMIT 128")?.query_map(params![after,member.file.size as i64,member.snapshot.hash],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
                        if rows.is_empty() {
                            break;
                        }
                        let mut found = false;
                        for (id, original, current) in rows {
                            after = id;
                            let current = PathBuf::from(current);
                            if crate::safety::canonicalize_best_effort(Path::new(&original))
                                == crate::safety::canonicalize_best_effort(path)
                            {
                                continue;
                            }
                            if let Some(hash) = member.snapshot.hash.as_deref() {
                                if crate::quarantine::verify_file(&current, member.file.size, hash)
                                    .is_ok()
                                {
                                    plan.fingerprints.insert(current, member.snapshot.clone());
                                    found = true;
                                    break;
                                }
                            }
                        }
                        if found {
                            break;
                        }
                    }
                }
            }
        }
        if let Action::QuarantineEmptyDir { path, .. } = &action.action {
            let (identity, child_count): (String, usize) = self.conn.query_row(
                "SELECT identity,child_count FROM scan_dir_snapshots WHERE path=?1",
                [path.to_string_lossy()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            plan.directory_snapshots.insert(
                path.clone(),
                plan::DirectorySnapshot {
                    identity,
                    child_count,
                },
            );
        }
        Ok(plan)
    }

    /// Child-first dependency proof for one planned directory quarantine.
    /// The reviewed snapshot stores how many direct children must have
    /// completed; the journal is queried for exactly those rows.
    pub(crate) fn directory_dependencies_completed(
        &self,
        journal: &rusqlite::Connection,
        action: &PlanAction,
        session: &str,
    ) -> Result<bool> {
        let Action::QuarantineEmptyDir { path, .. } = &action.action else {
            return Ok(true);
        };
        let child_count: Option<usize> = self
            .conn
            .query_row(
                "SELECT child_count FROM scan_dir_snapshots WHERE path=?1",
                [path.to_string_lossy()],
                |r| r.get(0),
            )
            .optional()?;
        let Some(child_count) = child_count else {
            return Ok(false);
        };
        // Collect the reviewed direct children from this catalog, then count
        // their completed journal rows (one database each, never cross-queried).
        let mut children = Vec::new();
        {
            let mut stmt = self.conn.prepare_cached(
                "SELECT path FROM scan_entries WHERE parent=?1
                 UNION SELECT path FROM scan_dirs WHERE parent=?1",
            )?;
            let rows = stmt.query_map([path.to_string_lossy()], |r| r.get::<_, String>(0))?;
            for row in rows {
                children.push(row?);
            }
        }
        let done: usize = journal.query_row(
            "SELECT count(*) FROM entries
             WHERE session_id=?1 AND done=1
               AND coalesce(
                     json_extract(action,'$.path'), json_extract(action,'$.from')
                   ) IN (SELECT value FROM json_each(?2))",
            params![session, serde_json::to_string(&children)?],
            |r| r.get(0),
        )?;
        Ok(done >= child_count)
    }

    pub fn manifest(&self, catalog_path: &Path) -> Result<PlanManifest> {
        self.require_phase("ready")?;
        let (plan_id, revision) = self.conn.query_row(
            "SELECT plan_id,revision FROM scan_state WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(PlanManifest {
            catalog_path: catalog_path.to_path_buf(),
            plan_id,
            revision,
        })
    }

    pub fn validate_manifest(&self, manifest: &PlanManifest) -> Result<()> {
        let current = self.manifest(&manifest.catalog_path)?;
        if current.plan_id != manifest.plan_id || current.revision != manifest.revision {
            return Err(Error::ActionFailed("reviewed-plan-revision-changed".into()));
        }
        Ok(())
    }

    pub(crate) fn record_current_path(&self, from: &Path, to: &Path) -> Result<()> {
        self.conn.execute(
            "UPDATE scan_entries SET current_path=?1 WHERE path=?2",
            params![to.to_string_lossy(), from.to_string_lossy()],
        )?;
        Ok(())
    }

    pub(crate) fn record_outcome(
        &self,
        session: &str,
        outcome: &crate::apply::ActionOutcome,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO scan_outcomes(session_id,outcome) VALUES(?1,?2)",
            params![session, serde_json::to_string(outcome)?],
        )?;
        Ok(())
    }

    pub fn outcomes_page(
        &self,
        session: &str,
        after: i64,
        limit: usize,
    ) -> Result<Page<crate::apply::ActionOutcome>> {
        let mut stmt=self.conn.prepare_cached("SELECT id,outcome FROM scan_outcomes WHERE session_id=?1 AND id>?2 ORDER BY id LIMIT ?3")?;
        let rows = stmt.query_map(params![session, after, bounded(limit) as i64], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut items = Vec::with_capacity(bounded(limit));
        let mut last = after;
        for row in rows {
            let (id, json) = row?;
            last = id;
            items.push(serde_json::from_str(&json)?);
        }
        let more: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM scan_outcomes WHERE session_id=?1 AND id>?2)",
            params![session, last],
            |r| r.get(0),
        )?;
        Ok(Page {
            items,
            next: more.then_some(last),
        })
    }

    pub(crate) fn clear_undo_outcomes(&self, session: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM scan_undo_outcomes WHERE session_id=?1",
            [session],
        )?;
        Ok(())
    }

    pub(crate) fn record_undo_outcome(
        &self,
        session: &str,
        outcome: &crate::apply::ActionOutcome,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO scan_undo_outcomes(session_id,outcome) VALUES(?1,?2)",
            params![session, serde_json::to_string(outcome)?],
        )?;
        Ok(())
    }

    pub fn undo_outcomes_page(
        &self,
        session: &str,
        after: i64,
        limit: usize,
    ) -> Result<Page<crate::apply::ActionOutcome>> {
        let mut stmt=self.conn.prepare_cached("SELECT id,outcome FROM scan_undo_outcomes WHERE session_id=?1 AND id>?2 ORDER BY id LIMIT ?3")?;
        let rows = stmt.query_map(params![session, after, bounded(limit) as i64], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut items = Vec::with_capacity(bounded(limit));
        let mut last = after;
        for row in rows {
            let (id, json) = row?;
            last = id;
            items.push(serde_json::from_str(&json)?);
        }
        let more: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM scan_undo_outcomes WHERE session_id=?1 AND id>?2)",
            params![session, last],
            |r| r.get(0),
        )?;
        Ok(Page {
            items,
            next: more.then_some(last),
        })
    }

    pub fn preview_page(&self, after: i64, limit: usize) -> Result<PreviewPage> {
        self.require_phase("ready")?;
        let root = self.root()?;
        let roots = self.roots()?;
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM scan_preview", [])?;
        let mut cursor = 0;
        loop {
            let page = self.entries_page(cursor, PAGE_SIZE)?;
            if page.items.is_empty() {
                break;
            }
            for member in page.items {
                cursor = member.id;
                if let Some(parent) = member.file.path.parent() {
                    if parent == root || Self::owning_root(&roots, parent).is_some() {
                        tx.prepare_cached("INSERT INTO scan_preview(path,before_count,after_count) VALUES(?1,1,1) ON CONFLICT(path) DO UPDATE SET before_count=before_count+1,after_count=after_count+1")?.execute([parent.to_string_lossy()])?;
                    }
                }
            }
        }
        cursor = 0;
        loop {
            let page = self.action_rows(cursor, PAGE_SIZE, true)?;
            if page.is_empty() {
                break;
            }
            for (id, action) in page {
                cursor = id;
                let (source, dest) = match action.action {
                    Action::Move { from, to }
                    | Action::Rename { from, to }
                    | Action::Archive { from, to } => (Some(from), Some(to)),
                    Action::Quarantine { path, .. } => (Some(path), None),
                    Action::QuarantineEmptyDir { .. } => (None, None),
                    Action::DeleteEmptyDir { .. } | Action::TrashMedia { .. } => (None, None),
                };
                if let Some(parent) = source.as_deref().and_then(Path::parent) {
                    tx.prepare_cached(
                        "UPDATE scan_preview SET after_count=max(0,after_count-1) WHERE path=?1",
                    )?
                    .execute([parent.to_string_lossy()])?;
                }
                if let Some(parent) = dest.as_deref().and_then(Path::parent) {
                    if parent == root || Self::owning_root(&roots, parent).is_some() {
                        tx.prepare_cached("INSERT INTO scan_preview(path,after_count) VALUES(?1,1) ON CONFLICT(path) DO UPDATE SET after_count=after_count+1")?.execute([parent.to_string_lossy()])?;
                    }
                }
            }
        }
        tx.commit()?;
        let total_dirs = self
            .conn
            .query_row("SELECT count(*) FROM scan_preview", [], |r| r.get(0))?;
        let mut stmt=self.conn.prepare_cached("SELECT id,path,before_count,after_count FROM scan_preview WHERE id>?1 ORDER BY id LIMIT ?2")?;
        let rows = stmt.query_map(params![after, bounded(limit) as i64], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, u64>(2)?,
                r.get::<_, u64>(3)?,
            ))
        })?;
        let mut dirs = std::collections::BTreeMap::new();
        let mut last = after;
        for row in rows {
            let (id, path, before, after) = row?;
            last = id;
            dirs.insert(
                PathBuf::from(path),
                plan::DirPreview {
                    files_before: before,
                    files_after: after,
                    changed: before != after,
                },
            );
        }
        let more: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM scan_preview WHERE id>?1)",
            [last],
            |r| r.get(0),
        )?;
        Ok(PreviewPage {
            root,
            dirs,
            next: more.then_some(last),
            total_dirs,
        })
    }
}
