//! URI-backed cleanup decisions and write-ahead operation records.
//! Android APIs live in the shell; this module never opens a URI or mutates media.

use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::dedupe::SourceDuplicateGroup;
use crate::source::SourceId;
use crate::{Error, Result};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaItem {
    pub source: SourceId,
    pub display_name: String,
    pub relative_path: String,
    pub size: u64,
    /// Provider timestamp, in seconds, not a last-viewed timestamp.
    pub mtime: i64,
    pub mime_type: String,
    pub favorite: Option<bool>,
    pub generation: Option<i64>,
    pub hash: Option<String>,
    /// False for photo streams whose EXIF bytes Android may redact.
    #[serde(default)]
    pub original_verified: bool,
    #[serde(default)]
    pub provider_version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CleanupRules {
    pub duplicates: bool,
    pub screenshots: bool,
    pub screenshot_days: u32,
    pub whatsapp_sent: bool,
    pub old_whatsapp_video: bool,
    pub large_videos: bool,
    pub video_days: u32,
    pub video_megabytes: u32,
}

impl Default for CleanupRules {
    fn default() -> Self {
        Self {
            duplicates: true,
            screenshots: true,
            screenshot_days: 30,
            whatsapp_sent: false,
            old_whatsapp_video: false,
            large_videos: false,
            video_days: 90,
            video_megabytes: 100,
        }
    }
}

/// True when this relative path is inside a WhatsApp media tree.
///
/// Uses the shared segment matcher instead of string prefixes: the tree can sit
/// mid-path (`Android/media/com.whatsapp/WhatsApp/Media/...`) and a prefix test
/// silently missed it.
pub fn is_whatsapp_path(path: &str) -> bool {
    crate::rules::path_contains_segments(path, "WhatsApp/Media")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaGroup {
    pub id: String,
    pub indices: Vec<usize>,
    pub keeper: usize,
    pub reason: String,
    pub exact: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaAction {
    pub id: String,
    pub index: usize,
    pub category: String,
    pub reason: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaPlan {
    pub id: String,
    pub revision: u64,
    pub items: Vec<MediaItem>,
    pub groups: Vec<MediaGroup>,
    pub actions: Vec<MediaAction>,
    pub rules: CleanupRules,
    pub now_secs: i64,
    #[serde(default)]
    pub item_ids: Vec<i64>,
    #[serde(default)]
    pub totals: MediaTotals,
    #[serde(default)]
    pub after: i64,
    #[serde(default)]
    pub next_cursor: Option<i64>,
    #[serde(default)]
    pub previous_cursor: Option<i64>,
    #[serde(default)]
    pub category: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MediaTotals {
    pub items: usize,
    pub actions: usize,
    pub selected: usize,
    pub selected_bytes: u64,
}

pub(crate) fn operation_id() -> String {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{nanos:x}-{:x}",
        SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

pub fn build_plan(
    items: Vec<MediaItem>,
    duplicates: &[SourceDuplicateGroup],
    rules: CleanupRules,
    now_secs: i64,
) -> Result<MediaPlan> {
    validate_rules(&rules)?;
    let identities: HashSet<_> = items.iter().map(|i| &i.source).collect();
    if identities.len() != items.len() {
        return Err(Error::ActionFailed("duplicate-source-identity".into()));
    }
    let mut groups = Vec::new();
    let mut grouped = HashSet::new();
    for (n, duplicate) in duplicates.iter().enumerate() {
        if duplicate.is_hardlink_set {
            continue;
        }
        if duplicate.indices.len() < 2
            || duplicate
                .indices
                .iter()
                .any(|&i| i >= items.len() || !grouped.insert(i))
        {
            return Err(Error::EmptyKeeper);
        }
        // Byte-identical files do not have different photographic quality.
        // Prefer an explicitly favorited item, then oldest mtime, then input order.
        let keeper = *duplicate
            .indices
            .iter()
            .min_by_key(|&&i| keeper_key(&items[i], i as i64))
            .ok_or(Error::EmptyKeeper)?;
        groups.push(MediaGroup {
            id: format!("dup-{n}"),
            indices: duplicate.indices.clone(),
            keeper,
            exact: duplicate
                .indices
                .iter()
                .all(|&i| items[i].original_verified),
            reason: group_reason(
                duplicate
                    .indices
                    .iter()
                    .all(|&i| items[i].original_verified),
                items[keeper].favorite == Some(true),
            )
            .into(),
        });
    }
    let mut plan = MediaPlan {
        id: operation_id(),
        revision: 1,
        items,
        groups,
        actions: Vec::new(),
        rules,
        now_secs,
        item_ids: Vec::new(),
        totals: MediaTotals::default(),
        after: 0,
        next_cursor: None,
        previous_cursor: None,
        category: None,
    };
    plan.rebuild_actions();
    Ok(plan)
}

impl MediaPlan {
    fn rebuild_actions(&mut self) {
        let previous: HashMap<_, _> = self.actions.iter().map(|a| (a.index, a.enabled)).collect();
        let keepers: HashSet<_> = self.groups.iter().map(|g| g.keeper).collect();
        let nonkeepers: HashSet<_> = self
            .groups
            .iter()
            .flat_map(|g| g.indices.iter().copied().filter(|i| *i != g.keeper))
            .collect();
        let unverified: HashSet<_> = self
            .groups
            .iter()
            .filter(|g| !g.exact)
            .flat_map(|g| g.indices.iter().copied())
            .collect();
        self.actions.clear();
        for (index, item) in self.items.iter().enumerate() {
            // Keeper protection spans ALL categories, including screenshots/Sent.
            if keepers.contains(&index) {
                continue;
            }
            let proposal = rule_candidate(
                item,
                &self.rules,
                self.now_secs,
                nonkeepers.contains(&index),
                !unverified.contains(&index),
            );
            if let Some((category, reason, default_enabled)) = proposal {
                self.actions.push(MediaAction {
                    id: format!("media-{index}"),
                    index,
                    category: category.into(),
                    reason: reason.into(),
                    enabled: previous.get(&index).copied().unwrap_or(default_enabled),
                });
            }
        }
    }

    pub fn set_keeper(&mut self, group_id: &str, index: usize) -> Result<()> {
        let group = self
            .groups
            .iter_mut()
            .find(|g| g.id == group_id)
            .ok_or(Error::EmptyKeeper)?;
        if !group.indices.contains(&index) {
            return Err(Error::EmptyKeeper);
        }
        group.keeper = index;
        group.reason = "Salinan yang dipertahankan dipilih oleh Anda.".into();
        self.rebuild_actions();
        self.revision += 1;
        Ok(())
    }

    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> Result<()> {
        let action = self
            .actions
            .iter_mut()
            .find(|a| a.id == id)
            .ok_or_else(|| Error::ActionFailed("unknown-action".into()))?;
        action.enabled = enabled;
        self.revision += 1;
        self.validate()
    }

    pub fn set_all_enabled(&mut self, category: &str, enabled: bool) -> Result<()> {
        for action in self.actions.iter_mut().filter(|a| a.category == category) {
            action.enabled = enabled;
        }
        self.revision += 1;
        self.validate()
    }

    pub fn validate(&self) -> Result<()> {
        let mut selected = HashSet::new();
        for action in self.actions.iter().filter(|a| a.enabled) {
            if action.index >= self.items.len() || !selected.insert(action.index) {
                return Err(Error::ActionFailed("invalid-selection".into()));
            }
        }
        for group in &self.groups {
            if !group.indices.contains(&group.keeper)
                || selected.contains(&group.keeper)
                || group.indices.iter().all(|i| selected.contains(i))
            {
                return Err(Error::EmptyKeeper);
            }
        }
        Ok(())
    }
}

pub(crate) fn validate_rules(rules: &CleanupRules) -> Result<()> {
    if !(1..=36_500).contains(&rules.screenshot_days)
        || !(1..=36_500).contains(&rules.video_days)
        || !(1..=100_000).contains(&rules.video_megabytes)
    {
        return Err(Error::ActionFailed("invalid-cleanup-rules".into()));
    }
    Ok(())
}

pub(crate) fn keeper_key(item: &MediaItem, id: i64) -> (bool, i64, i64) {
    (item.favorite != Some(true), item.mtime, id)
}

pub(crate) fn group_reason(exact: bool, favorite: bool) -> &'static str {
    if !exact {
        "Data foto yang dapat dibaca cocok; byte asli belum terverifikasi karena pembatasan metadata Android. Tinjau sebagai saran."
    } else if favorite {
        "Dipertahankan karena ditandai favorit di MediaStore."
    } else {
        "Dipertahankan sebagai salinan tertua; isi berkas identik."
    }
}

pub(crate) fn rule_candidate(
    item: &MediaItem,
    rules: &CleanupRules,
    now: i64,
    duplicate: bool,
    exact: bool,
) -> Option<(&'static str, &'static str, bool)> {
    let old =
        |days: u32| item.mtime >= 0 && item.mtime < now.saturating_sub(i64::from(days) * 86_400);
    let whatsapp = is_whatsapp_path(&item.relative_path);
    let mut segments = item.relative_path.split('/').filter(|s| !s.is_empty());
    let sent = whatsapp
        && segments.clone().next_back() == Some("Sent")
        && segments
            .clone()
            .any(|s| matches!(s, "WhatsApp Images" | "WhatsApp Video"));
    let video = item.mime_type.starts_with("video/");
    if rules.duplicates && duplicate && !exact {
        Some(("saran", "Stream foto yang diizinkan cocok, tetapi byte asli belum terverifikasi. Tidak dipilih otomatis.", false))
    } else if rules.duplicates && duplicate {
        Some((
            "duplikat",
            "Salinan identik; satu salinan tetap dipertahankan.",
            true,
        ))
    } else if rules.screenshots
        && item.mime_type.starts_with("image/")
        && segments.any(|s| s.eq_ignore_ascii_case("Screenshots"))
        && old(rules.screenshot_days)
    {
        Some((
            "screenshot",
            "Screenshot lebih lama dari batas tanggal perubahan yang Anda pilih.",
            true,
        ))
    } else if rules.whatsapp_sent && sent {
        Some((
            "whatsapp",
            "Salinan di folder WhatsApp Sent; status penerimaan tidak diketahui.",
            true,
        ))
    } else if rules.old_whatsapp_video
        && whatsapp
        && video
        && item.favorite == Some(false)
        && old(rules.video_days)
    {
        Some((
            "saran",
            "Video WhatsApp lama berdasarkan tanggal perubahan, bukan waktu terakhir dibuka.",
            false,
        ))
    } else if rules.large_videos
        && video
        && item.favorite == Some(false)
        && item.size > u64::from(rules.video_megabytes) * 1_000_000
        && old(rules.video_days)
    {
        Some((
            "saran",
            "Video besar dan lama berdasarkan aturan Anda; tinjau sebelum memilih.",
            false,
        ))
    } else {
        None
    }
}

/// A query observation, not a claim inferred from a dialog result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaState {
    pub uri: String,
    pub state: String,
    pub size: Option<u64>,
    pub mtime: Option<i64>,
    pub generation: Option<i64>,
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub provider_version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperationItem {
    pub id: i64,
    pub item: MediaItem,
    pub state: String,
    pub expires_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Operation {
    pub id: String,
    pub started_at: i64,
    pub state: String,
    pub items: Vec<OperationItem>,
    pub total_items: usize,
    pub trashed_items: usize,
    pub next_cursor: Option<i64>,
    pub previous_cursor: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperationPage {
    pub items: Vec<Operation>,
    pub next_cursor: Option<String>,
    pub previous_cursor: Option<String>,
}

pub fn initialize_operations(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "PRAGMA synchronous = FULL; PRAGMA foreign_keys = ON;
    CREATE TABLE IF NOT EXISTS mobile_operations (
        id TEXT PRIMARY KEY, started_at INTEGER NOT NULL, state TEXT NOT NULL
    ); CREATE TABLE IF NOT EXISTS mobile_items (
        id INTEGER PRIMARY KEY, operation_id TEXT NOT NULL REFERENCES mobile_operations(id),
        snapshot TEXT NOT NULL, state TEXT NOT NULL, expires_at INTEGER
    ); CREATE INDEX IF NOT EXISTS mobile_items_operation ON mobile_items(operation_id);
    CREATE INDEX IF NOT EXISTS mobile_items_uri ON mobile_items(operation_id,json_extract(snapshot,'$.source.uri'));",
    )?;
    Ok(())
}

/// Commit a complete inverse record BEFORE asking Android to mutate anything.
pub fn prepare_operation(conn: &mut Connection, plan: &MediaPlan, revision: u64) -> Result<String> {
    plan.validate()?;
    if revision != plan.revision {
        return Err(Error::ActionFailed("stale-plan".into()));
    }
    let selected: Vec<_> = plan.actions.iter().filter(|a| a.enabled).collect();
    if selected.is_empty() {
        return Err(Error::ActionFailed("empty-selection".into()));
    }
    let id = operation_id();
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT INTO mobile_operations (id,started_at,state) VALUES (?1,?2,'prepared')",
        params![id, crate::quarantine::now_secs()],
    )?;
    for action in selected {
        let item = &plan.items[action.index];
        if !matches!(&item.source, SourceId::MediaStore { .. })
            || item.hash.as_ref().is_none_or(|h| h.len() != 64)
        {
            return Err(Error::ActionFailed("missing-media-snapshot".into()));
        }
        tx.execute(
            "INSERT INTO mobile_items (operation_id,snapshot,state) VALUES (?1,?2,'prepared')",
            params![id, serde_json::to_string(item)?],
        )?;
    }
    tx.commit()?;
    Ok(id)
}

pub fn operations_page(conn: &Connection, after: Option<&str>) -> Result<OperationPage> {
    let cursor = after
        .map(str::parse::<i64>)
        .transpose()
        .map_err(|_| Error::ActionFailed("invalid-history-cursor".into()))?
        .unwrap_or(i64::MAX);
    let rows: Vec<(i64, String)> = conn
        .prepare(
            "SELECT rowid,id FROM mobile_operations WHERE rowid<?1 ORDER BY rowid DESC LIMIT 17",
        )?
        .query_map([cursor], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let next_cursor = (rows.len() > 16).then(|| rows[15].0.to_string());
    let previous_cursor =
        if after.is_some() {
            conn.query_row(
            "SELECT rowid FROM mobile_operations WHERE rowid>?1 ORDER BY rowid LIMIT 1 OFFSET 15",
            [cursor], |r| r.get::<_,i64>(0),
        ).optional()?.map(|id| id.to_string())
        } else {
            None
        };
    let mut items = Vec::with_capacity(16);
    for (_, id) in rows.into_iter().take(16) {
        items.push(operation_page(conn, &id, 0, 8)?);
    }
    Ok(OperationPage {
        items,
        next_cursor,
        previous_cursor,
    })
}

pub fn get_operation(conn: &Connection, id: &str) -> Result<Operation> {
    operation_page(conn, id, 0, crate::catalog::PAGE_SIZE)
}

pub fn operation_page(conn: &Connection, id: &str, after: i64, limit: usize) -> Result<Operation> {
    let limit = limit.clamp(1, crate::catalog::PAGE_SIZE);
    let (started_at, state) = conn.query_row(
        "SELECT started_at,state FROM mobile_operations WHERE id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (total_items, trashed_items) = conn.query_row(
        "SELECT count(*),count(CASE WHEN state='trashed' THEN 1 END) FROM mobile_items WHERE operation_id=?1",
        [id], |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let crate::catalog::Page {
        items,
        next: next_cursor,
    } = operation_rows(conn, id, after, limit)?;
    let previous_cursor = if after > 0 {
        Some(conn.query_row(
            "SELECT id FROM mobile_items WHERE operation_id=?1 AND id<=?2 ORDER BY id DESC LIMIT 1 OFFSET ?3",
            params![id,after,limit as i64], |r|r.get(0),
        ).optional()?.unwrap_or(0))
    } else {
        None
    };
    Ok(Operation {
        id: id.into(),
        started_at,
        state,
        items,
        total_items,
        trashed_items,
        next_cursor,
        previous_cursor,
    })
}

/// Internal processing pages omit whole-operation aggregates so streaming
/// reconciliation stays linear rather than recounting the journal per batch.
pub fn operation_rows(
    conn: &Connection,
    id: &str,
    after: i64,
    limit: usize,
) -> Result<crate::catalog::Page<OperationItem>> {
    let limit = limit.clamp(1, crate::catalog::PAGE_SIZE);
    let mut stmt = conn.prepare(
        "SELECT id,snapshot,state,expires_at FROM mobile_items WHERE operation_id=?1 AND id>?2 ORDER BY id LIMIT ?3",
    )?;
    let rows = stmt.query_map(params![id, after, limit as i64], |r| {
        Ok((r.get(0)?, r.get::<_, String>(1)?, r.get(2)?, r.get(3)?))
    })?;
    let mut items = Vec::with_capacity(limit);
    for row in rows {
        let (id, snapshot, state, expires_at) = row?;
        items.push(OperationItem {
            id,
            item: serde_json::from_str(&snapshot)?,
            state,
            expires_at,
        });
    }
    let last = items.last().map(|item| item.id).unwrap_or(after);
    let more: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM mobile_items WHERE operation_id=?1 AND id>?2)",
        params![id, last],
        |r| r.get(0),
    )?;
    Ok(crate::catalog::Page {
        items,
        next: more.then_some(last),
    })
}

/// Persist consent direction for exactly this batch. A restarted process never
/// replays an uncertain request; it only queries and reconciles observations.
pub fn awaiting_consent(
    conn: &mut Connection,
    operation: &str,
    entries: &[i64],
    restore: bool,
) -> Result<()> {
    if entries.is_empty() || entries.len() > 2000 {
        return Err(Error::ActionFailed("invalid-batch".into()));
    }
    let tx = conn.transaction()?;
    let state = if restore {
        "restore_pending"
    } else {
        "trash_pending"
    };
    for id in entries {
        let current: Option<String> = tx
            .query_row(
                "SELECT state FROM mobile_items WHERE id=?1 AND operation_id=?2",
                params![id, operation],
                |r| r.get(0),
            )
            .optional()?;
        let allowed = matches!(current.as_deref(), Some("prepared")) && !restore
            || matches!(current.as_deref(), Some("trashed")) && restore;
        if !allowed {
            return Err(Error::ActionFailed("invalid-operation-transition".into()));
        }
        tx.execute(
            "UPDATE mobile_items SET state=?1 WHERE id=?2 AND operation_id=?3",
            params![state, id, operation],
        )?;
    }
    tx.execute(
        "UPDATE mobile_operations SET state='pending' WHERE id=?1",
        [operation],
    )?;
    tx.commit()?;
    Ok(())
}

/// Only provider state determines success. Inaccessible is unknown, not missing.
pub fn reconcile_observations(
    conn: &mut Connection,
    id: &str,
    observations: &[MediaState],
) -> Result<()> {
    if observations.len() > crate::catalog::PAGE_SIZE {
        return Err(Error::ActionFailed("oversized-observation-page".into()));
    }
    let tx = conn.transaction()?;
    for actual in observations {
        let row: Option<(i64, String)> = tx.query_row(
            "SELECT id,state FROM mobile_items WHERE operation_id=?1 AND json_extract(snapshot,'$.source.uri')=?2",
            params![id,actual.uri], |r| Ok((r.get(0)?,r.get(1)?)),
        ).optional()?;
        let Some((entry_id, previous)) = row else {
            continue;
        };
        let state = match (previous.as_str(), actual.state.as_str()) {
            ("not_applied", _) => "not_applied",
            ("trash_pending" | "trash_unknown" | "prepared" | "trashed", "trashed") => "trashed",
            ("trash_pending" | "trash_unknown" | "prepared", "active") => "not_applied",
            ("restore_pending" | "restore_unknown", "active") => "restored",
            ("restore_pending" | "restore_unknown", "trashed") => "trashed",
            ("trashed" | "unknown", "active") => "restored",
            ("unknown", "trashed") => "trashed",
            (_, "missing") => "missing",
            ("trash_pending" | "trash_unknown" | "prepared", "inaccessible") => "trash_unknown",
            ("restore_pending" | "restore_unknown", "inaccessible") => "restore_unknown",
            (_, "inaccessible") => "unknown",
            _ => continue,
        };
        tx.execute(
            "UPDATE mobile_items SET state=?1,expires_at=?2 WHERE id=?3 AND operation_id=?4",
            params![state, actual.expires_at, entry_id, id],
        )?;
    }
    tx.commit()?;
    Ok(())
}

pub fn reconcile(
    conn: &mut Connection,
    id: &str,
    observations: &[MediaState],
) -> Result<Operation> {
    reconcile_observations(conn, id, observations)?;
    let tx = conn.transaction()?;
    let pending: i64 = tx.query_row("SELECT COUNT(*) FROM mobile_items WHERE operation_id=?1 AND state IN ('prepared','trash_pending','restore_pending','unknown','trash_unknown','restore_unknown')", [id], |r| r.get(0))?;
    let trashed: i64 = tx.query_row(
        "SELECT COUNT(*) FROM mobile_items WHERE operation_id=?1 AND state='trashed'",
        [id],
        |r| r.get(0),
    )?;
    let other: i64 = tx.query_row("SELECT COUNT(*) FROM mobile_items WHERE operation_id=?1 AND state NOT IN ('trashed','restored')", [id], |r| r.get(0))?;
    let state = if pending > 0 {
        "pending"
    } else if other > 0 {
        "partial"
    } else if trashed > 0 {
        "done"
    } else {
        "restored"
    };
    tx.execute(
        "UPDATE mobile_operations SET state=?1 WHERE id=?2",
        params![state, id],
    )?;
    tx.commit()?;
    get_operation(conn, id)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn item(id: i64) -> MediaItem {
        MediaItem {
            source: SourceId::MediaStore {
                uri: format!("content://media/external/images/media/{id}"),
                media_id: id,
            },
            display_name: format!("{id}.png"),
            relative_path: "Pictures/Screenshots/".into(),
            size: 10,
            mtime: 10,
            mime_type: "image/png".into(),
            favorite: Some(false),
            generation: None,
            hash: Some("a".repeat(64)),
            original_verified: true,
            provider_version: Some("test-provider-v1".into()),
        }
    }
    fn plan() -> MediaPlan {
        build_plan(
            vec![item(1), item(2)],
            &[SourceDuplicateGroup {
                hash: "a".repeat(64),
                indices: vec![0, 1],
                is_hardlink_set: false,
                reclaimable_bytes: 10,
            }],
            CleanupRules::default(),
            4_000_000,
        )
        .unwrap()
    }
    #[test]
    fn redacted_photo_matches_are_not_selected_as_exact_duplicates() {
        let mut p = plan();
        p.items[0].original_verified = false;
        let groups = vec![SourceDuplicateGroup {
            hash: "a".repeat(64),
            indices: vec![0, 1],
            is_hardlink_set: false,
            reclaimable_bytes: 10,
        }];
        let p = build_plan(p.items, &groups, CleanupRules::default(), 4_000_000).unwrap();
        assert!(!p.groups[0].exact);
        assert_eq!(p.actions[0].category, "saran");
        assert!(!p.actions[0].enabled);
    }
    #[test]
    fn screenshot_rule_cannot_delete_duplicate_keeper() {
        let mut p = plan();
        assert_eq!(
            p.actions.iter().map(|a| a.index).collect::<Vec<_>>(),
            vec![1]
        );
        p.set_keeper("dup-0", 1).unwrap();
        assert_eq!(
            p.actions.iter().map(|a| a.index).collect::<Vec<_>>(),
            vec![0]
        );
        p.validate().unwrap();
        p.actions.push(MediaAction {
            id: "unsafe".into(),
            index: 1,
            category: "screenshot".into(),
            reason: String::new(),
            enabled: true,
        });
        assert!(p.validate().is_err());
    }
    #[test]
    fn journal_failure_rolls_back_and_unknown_is_not_success() {
        let mut conn = Connection::open_in_memory().unwrap();
        initialize_operations(&conn).unwrap();
        let mut p = plan();
        p.items[1].hash = None;
        assert!(prepare_operation(&mut conn, &p, p.revision).is_err());
        assert!(operations_page(&conn, None).unwrap().items.is_empty());
        p.items[1].hash = Some("a".repeat(64));
        assert!(prepare_operation(&mut conn, &p, p.revision + 1).is_err());
        let id = prepare_operation(&mut conn, &p, p.revision).unwrap();
        let operation = get_operation(&conn, &id).unwrap();
        awaiting_consent(&mut conn, &id, &[operation.items[0].id], false).unwrap();
        let mut state = MediaState {
            uri: "content://media/external/images/media/2".into(),
            state: "inaccessible".into(),
            size: None,
            mtime: None,
            generation: None,
            expires_at: None,
            provider_version: Some("test-provider-v1".into()),
        };
        assert_eq!(
            reconcile(&mut conn, &id, &[state.clone()]).unwrap().state,
            "pending"
        );
        // Recover an uncertain consent result by observing, never replaying.
        state.state = "trashed".into();
        assert_eq!(reconcile(&mut conn, &id, &[state]).unwrap().state, "done");
    }
    #[test]
    fn consent_denial_and_partial_restore_are_truthful() {
        let mut conn = Connection::open_in_memory().unwrap();
        initialize_operations(&conn).unwrap();
        let p = plan();
        let id = prepare_operation(&mut conn, &p, p.revision).unwrap();
        let entry = get_operation(&conn, &id).unwrap().items[0].id;
        awaiting_consent(&mut conn, &id, &[entry], false).unwrap();
        let mut s = MediaState {
            uri: "content://media/external/images/media/2".into(),
            state: "trashed".into(),
            size: Some(10),
            mtime: Some(10),
            generation: None,
            expires_at: Some(99),
            provider_version: Some("test-provider-v1".into()),
        };
        assert_eq!(
            reconcile(&mut conn, &id, &[s.clone()]).unwrap().state,
            "done"
        );
        awaiting_consent(&mut conn, &id, &[entry], true).unwrap();
        assert_eq!(
            reconcile(&mut conn, &id, &[s.clone()]).unwrap().items[0].state,
            "trashed"
        );
        awaiting_consent(&mut conn, &id, &[entry], true).unwrap();
        s.state = "active".into();
        assert_eq!(reconcile(&mut conn, &id, &[s]).unwrap().state, "restored");
    }
}
