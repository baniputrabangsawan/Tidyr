//! Durable MediaStore policy layered over the shared indexed scan and hash engine.
use rusqlite::{params, Connection, OptionalExtension};

use crate::catalog::{PlanStore, PAGE_SIZE};
use crate::mobile::{
    self, CleanupRules, MediaAction, MediaGroup, MediaItem, MediaPlan, MediaTotals,
};
use crate::scan::CancelFlag;
use crate::source::{ContentReader, SourceId};
use crate::{Error, Result};

pub struct MediaCatalog<'a> {
    store: &'a PlanStore,
}

const ACTION: &str =
    "e.category IS NOT NULL AND NOT EXISTS(SELECT 1 FROM media_plan_groups g WHERE g.keeper=e.id)";

fn interrupted(cancel: &CancelFlag) -> Result<()> {
    if cancel.is_cancelled() {
        Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "cancelled").into())
    } else {
        Ok(())
    }
}

impl<'a> MediaCatalog<'a> {
    pub fn new(store: &'a PlanStore) -> Result<Self> {
        store.connection().execute_batch(
            "PRAGMA synchronous=FULL;
             CREATE TABLE IF NOT EXISTS media_plan(id TEXT PRIMARY KEY,revision INTEGER NOT NULL,rules TEXT NOT NULL,now_secs INTEGER NOT NULL,state TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS media_plan_entries(id INTEGER PRIMARY KEY,snapshot TEXT NOT NULL,size INTEGER NOT NULL,group_id TEXT,category TEXT,reason TEXT,enabled INTEGER NOT NULL DEFAULT 0,default_enabled INTEGER NOT NULL DEFAULT 0);
             CREATE INDEX IF NOT EXISTS media_plan_category ON media_plan_entries(category,id);
             CREATE INDEX IF NOT EXISTS media_plan_selected ON media_plan_entries(enabled,id);
             CREATE INDEX IF NOT EXISTS media_plan_group ON media_plan_entries(group_id,id);
             CREATE TABLE IF NOT EXISTS media_plan_groups(id TEXT PRIMARY KEY,keeper INTEGER NOT NULL,exact INTEGER NOT NULL,reason TEXT NOT NULL);"
        )?;
        Ok(Self { store })
    }

    fn conn(&self) -> &Connection {
        self.store.connection()
    }

    pub fn invalidate(&self) -> Result<()> {
        self.conn()
            .execute("UPDATE media_plan SET state='invalid'", [])?;
        Ok(())
    }

    pub fn descriptor(&self) -> Result<Option<(String, u64)>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT id,revision FROM media_plan WHERE state='ready'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    pub fn require(&self, id: &str, revision: u64) -> Result<()> {
        let matches: bool = self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM media_plan WHERE id=?1 AND revision=?2 AND state='ready')",
            params![id, revision],
            |r| r.get(0),
        )?;
        if !matches {
            return Err(Error::ActionFailed("stale-plan".into()));
        }
        Ok(())
    }

    /// Copy only bounded metadata pages. Duplicate identities and hashes remain
    /// the shared PlanStore's responsibility, never a second hash/index engine.
    pub fn build(&self, rules: CleanupRules, now: i64, cancel: &CancelFlag) -> Result<String> {
        mobile::validate_rules(&rules)?;
        self.invalidate()?;
        let id = mobile::operation_id();
        let tx = self.conn().unchecked_transaction()?;
        tx.execute_batch("DELETE FROM media_plan; DELETE FROM media_plan_entries; DELETE FROM media_plan_groups;")?;
        tx.execute(
            "INSERT INTO media_plan VALUES(?1,1,?2,?3,'building')",
            params![id, serde_json::to_string(&rules)?, now],
        )?;
        let mut after = 0;
        loop {
            interrupted(cancel)?;
            let page = self.store.entries_page(after, PAGE_SIZE)?;
            if page.items.is_empty() {
                break;
            }
            for member in page.items {
                interrupted(cancel)?;
                after = member.id;
                if member.file.size == 0 {
                    continue;
                }
                if !matches!(member.source, SourceId::MediaStore { .. }) {
                    return Err(Error::ActionFailed("invalid-media-source".into()));
                }
                let entry = member.entry;
                let item = MediaItem {
                    source: member.source,
                    display_name: member
                        .file
                        .path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .ok_or_else(|| Error::ActionFailed("invalid-media-name".into()))?
                        .into(),
                    relative_path: entry.relative_path,
                    size: member.file.size,
                    mtime: member.file.mtime,
                    original_verified: entry.mime_type.starts_with("video/"),
                    mime_type: entry.mime_type,
                    favorite: entry.favorite,
                    generation: entry.generation,
                    provider_version: entry.provider_version,
                    hash: member.snapshot.hash,
                };
                tx.prepare_cached(
                    "INSERT INTO media_plan_entries(id,snapshot,size,group_id) VALUES(?1,?2,?3,?4)",
                )?
                .execute(params![
                    member.id,
                    serde_json::to_string(&item)?,
                    item.size as i64,
                    member.group_id
                ])?;
            }
        }
        let mut group_after = 0;
        loop {
            interrupted(cancel)?;
            let groups: Vec<(i64, String)> = tx
                .prepare_cached(
                    "SELECT cursor,id FROM scan_groups WHERE cursor>?1 ORDER BY cursor LIMIT 128",
                )?
                .query_map([group_after], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            if groups.is_empty() {
                break;
            }
            for (cursor, group) in groups {
                group_after = cursor;
                let mut best: Option<(i64, MediaItem)> = None;
                let mut exact = true;
                let mut member_after = 0;
                loop {
                    interrupted(cancel)?;
                    let members = self.rows(member_after, Some(&group), false)?;
                    if members.is_empty() {
                        break;
                    }
                    for (row, item) in members {
                        member_after = row;
                        exact &= item.original_verified;
                        if best.as_ref().is_none_or(|(old_id, old)| {
                            mobile::keeper_key(&item, row) < mobile::keeper_key(old, *old_id)
                        }) {
                            best = Some((row, item));
                        }
                    }
                }
                let (keeper, item) = best.ok_or(Error::EmptyKeeper)?;
                tx.execute(
                    "INSERT INTO media_plan_groups VALUES(?1,?2,?3,?4)",
                    params![
                        group,
                        keeper,
                        exact,
                        mobile::group_reason(exact, item.favorite == Some(true))
                    ],
                )?;
            }
        }
        let mut after = 0;
        loop {
            interrupted(cancel)?;
            let rows = self.rows(after, None, false)?;
            if rows.is_empty() {
                break;
            }
            for (row, item) in rows {
                after = row;
                let group:Option<(i64,bool)>=tx.query_row("SELECT g.keeper,g.exact FROM media_plan_entries e JOIN media_plan_groups g ON g.id=e.group_id WHERE e.id=?1",[row],|r| Ok((r.get(0)?,r.get(1)?))).optional()?;
                if let Some((category, reason, enabled)) = mobile::rule_candidate(
                    &item,
                    &rules,
                    now,
                    group.is_some(),
                    group.is_none_or(|(_, exact)| exact),
                ) {
                    tx.execute("UPDATE media_plan_entries SET category=?1,reason=?2,enabled=?3,default_enabled=?4 WHERE id=?5",params![category,reason,enabled && group.is_none_or(|(keeper,_)|keeper!=row),enabled,row])?;
                }
            }
        }
        interrupted(cancel)?;
        tx.commit()?;
        Ok(id)
    }

    /// Rule-only candidates need a full BLAKE3 snapshot too. Use the shared
    /// streaming hasher, not a second hashing implementation.
    pub fn hash_candidates(&self, reader: &dyn ContentReader, cancel: &CancelFlag) -> Result<()> {
        let mut after = 0;
        loop {
            interrupted(cancel)?;
            let rows = self.rows(after, None, false)?;
            if rows.is_empty() {
                break;
            }
            for (id, mut item) in rows {
                after = id;
                let candidate: bool = self.conn().query_row(
                    "SELECT category IS NOT NULL FROM media_plan_entries WHERE id=?1",
                    [id],
                    |r| r.get(0),
                )?;
                if candidate && item.hash.is_none() {
                    let (hash, size) = crate::dedupe::hash_stream(reader, &item.source, cancel)?;
                    if size != item.size {
                        return Err(Error::ActionFailed("media-changed-since-scan".into()));
                    }
                    item.hash = Some(hash);
                    self.conn().execute(
                        "UPDATE media_plan_entries SET snapshot=?1 WHERE id=?2",
                        params![serde_json::to_string(&item)?, id],
                    )?;
                }
            }
        }
        interrupted(cancel)?;
        self.finish()
    }

    /// For fixtures/already fully hashed catalogs, readiness is established by
    /// the same missing-snapshot check used before journaling.
    pub fn finish(&self) -> Result<()> {
        let missing:bool=self.conn().query_row("SELECT EXISTS(SELECT 1 FROM media_plan_entries WHERE category IS NOT NULL AND length(coalesce(json_extract(snapshot,'$.hash'),''))<>64)",[],|r|r.get(0))?;
        if missing {
            return Err(Error::ActionFailed("missing-media-snapshot".into()));
        }
        self.conn().execute(
            "UPDATE media_plan SET state='ready' WHERE state='building'",
            [],
        )?;
        Ok(())
    }

    fn item(&self, id: i64) -> Result<MediaItem> {
        let snapshot: String = self.conn().query_row(
            "SELECT snapshot FROM media_plan_entries WHERE id=?1",
            [id],
            |r| r.get(0),
        )?;
        Ok(serde_json::from_str(&snapshot)?)
    }

    /// Streaming verification page includes every selected source and its
    /// freshly verified keeper, even when that keeper is on another UI page.
    pub fn rows(
        &self,
        after: i64,
        group: Option<&str>,
        verification: bool,
    ) -> Result<Vec<(i64, MediaItem)>> {
        let sql = if verification {
            format!("SELECT e.id,e.snapshot FROM media_plan_entries e WHERE e.id>?1 AND ((e.enabled=1 AND {ACTION}) OR EXISTS(SELECT 1 FROM media_plan_groups g WHERE g.keeper=e.id AND EXISTS(SELECT 1 FROM media_plan_entries a WHERE a.group_id=g.id AND a.enabled=1 AND a.id<>g.keeper))) ORDER BY e.id LIMIT 128")
        } else {
            "SELECT e.id,e.snapshot FROM media_plan_entries e WHERE e.id>?1 AND (?2 IS NULL OR e.group_id=?2) ORDER BY e.id LIMIT 128".into()
        };
        let mut stmt = self.conn().prepare_cached(&sql)?;
        let decode = |r: &rusqlite::Row<'_>| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?));
        let rows = if verification {
            stmt.query_map(params![after], decode)?
        } else {
            stmt.query_map(params![after, group], decode)?
        };
        let mut items = Vec::with_capacity(PAGE_SIZE);
        for row in rows {
            let (id, snapshot) = row?;
            items.push((id, serde_json::from_str(&snapshot)?));
        }
        Ok(items)
    }

    pub fn totals(&self) -> Result<MediaTotals> {
        let items = self
            .conn()
            .query_row("SELECT count(*) FROM media_plan_entries", [], |r| r.get(0))?;
        let (actions,selected,selected_bytes)=self.conn().query_row(&format!("SELECT count(*),count(CASE WHEN enabled=1 THEN 1 END),coalesce(sum(CASE WHEN enabled=1 THEN size ELSE 0 END),0) FROM media_plan_entries e WHERE {ACTION}"),[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        Ok(MediaTotals {
            items,
            actions,
            selected,
            selected_bytes,
        })
    }

    pub fn page(
        &self,
        id: &str,
        revision: u64,
        after: i64,
        category: Option<&str>,
    ) -> Result<MediaPlan> {
        self.require(id, revision)?;
        let (rules, now_secs): (String, i64) = self.conn().query_row(
            "SELECT rules,now_secs FROM media_plan WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let sql=format!("SELECT e.id,e.category,e.reason,e.enabled,e.group_id FROM media_plan_entries e WHERE e.id>?1 AND (?2 IS NULL OR e.category=?2) AND {ACTION} ORDER BY e.id LIMIT 65");
        let mut rows: Vec<(i64, String, String, bool, Option<String>)> = self
            .conn()
            .prepare(&sql)?
            .query_map(params![after, category], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let next_cursor = (rows.len() > 64).then(|| rows[63].0);
        rows.truncate(64);
        let previous_cursor = if after > 0 {
            Some(self.conn().query_row(
                &format!("SELECT e.id FROM media_plan_entries e WHERE e.id<=?1 AND (?2 IS NULL OR e.category=?2) AND {ACTION} ORDER BY e.id DESC LIMIT 1 OFFSET 64"),
                params![after,category], |r|r.get(0),
            ).optional()?.unwrap_or(0))
        } else {
            None
        };
        let mut plan = MediaPlan {
            id: id.into(),
            revision,
            items: Vec::with_capacity(PAGE_SIZE),
            item_ids: Vec::with_capacity(PAGE_SIZE),
            groups: Vec::new(),
            actions: Vec::with_capacity(64),
            rules: serde_json::from_str(&rules)?,
            now_secs,
            totals: self.totals()?,
            after,
            next_cursor,
            previous_cursor,
            category: category.map(str::to_owned),
        };
        for (row, category, reason, enabled, group) in rows {
            let index = plan.items.len();
            plan.items.push(self.item(row)?);
            plan.item_ids.push(row);
            plan.actions.push(MediaAction {
                id: format!("{id}:{row}"),
                index,
                category,
                reason,
                enabled,
            });
            if let Some(group) = group {
                if let Some(existing) = plan.groups.iter_mut().find(|g| g.id == group) {
                    existing.indices.push(index);
                } else {
                    let (keeper, exact, reason): (i64, bool, String) = self.conn().query_row(
                        "SELECT keeper,exact,reason FROM media_plan_groups WHERE id=?1",
                        [&group],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )?;
                    // At most 64 actions + 64 keepers, never an unbounded group.
                    let keeper_index = plan.items.len();
                    plan.items.push(self.item(keeper)?);
                    plan.item_ids.push(keeper);
                    plan.groups.push(MediaGroup {
                        id: group,
                        indices: vec![keeper_index, index],
                        keeper: keeper_index,
                        reason,
                        exact,
                    });
                }
            }
        }
        Ok(plan)
    }

    fn revision(&self, id: &str) -> Result<u64> {
        self.conn().execute(
            "UPDATE media_plan SET revision=revision+1 WHERE id=?1",
            [id],
        )?;
        Ok(self
            .conn()
            .query_row("SELECT revision FROM media_plan WHERE id=?1", [id], |r| {
                r.get(0)
            })?)
    }

    pub fn select(&self, id: &str, revision: u64, action: &str, enabled: bool) -> Result<u64> {
        self.require(id, revision)?;
        let row = action
            .strip_prefix(&format!("{id}:"))
            .and_then(|n| n.parse::<i64>().ok())
            .ok_or_else(|| Error::ActionFailed("unknown-action".into()))?;
        let tx = self.conn().unchecked_transaction()?;
        if tx.execute(
            &format!("UPDATE media_plan_entries AS e SET enabled=?1 WHERE id=?2 AND {ACTION}"),
            params![enabled, row],
        )? != 1
        {
            return Err(Error::ActionFailed("unknown-action".into()));
        }
        let revision = self.revision(id)?;
        tx.commit()?;
        Ok(revision)
    }

    pub fn select_all(
        &self,
        id: &str,
        revision: u64,
        category: &str,
        enabled: bool,
    ) -> Result<u64> {
        self.require(id, revision)?;
        if !matches!(category, "duplikat" | "screenshot" | "whatsapp" | "saran") {
            return Err(Error::ActionFailed("unknown-category".into()));
        }
        let tx = self.conn().unchecked_transaction()?;
        tx.execute(
            &format!(
                "UPDATE media_plan_entries AS e SET enabled=?1 WHERE category=?2 AND {ACTION}"
            ),
            params![enabled, category],
        )?;
        let revision = self.revision(id)?;
        tx.commit()?;
        Ok(revision)
    }

    pub fn keeper(&self, id: &str, revision: u64, group: &str, item: i64) -> Result<u64> {
        self.require(id, revision)?;
        let tx = self.conn().unchecked_transaction()?;
        let previous:i64=tx.query_row("SELECT keeper FROM media_plan_groups WHERE id=?1 AND EXISTS(SELECT 1 FROM media_plan_entries WHERE id=?2 AND group_id=?1)",params![group,item],|r|r.get(0))?;
        tx.execute("UPDATE media_plan_groups SET keeper=?1,reason='Salinan yang dipertahankan dipilih oleh Anda.' WHERE id=?2",params![item,group])?;
        if previous != item {
            tx.execute(
                "UPDATE media_plan_entries SET enabled=default_enabled WHERE id=?1",
                [previous],
            )?;
            tx.execute(
                "UPDATE media_plan_entries SET enabled=0 WHERE id=?1",
                [item],
            )?;
        }
        let revision = self.revision(id)?;
        tx.commit()?;
        Ok(revision)
    }

    /// All inverse rows are committed before the first system Trash dialog.
    /// SQLite reads one bounded page while inserting into the durable journal.
    pub fn prepare_operation(
        &self,
        journal: &mut Connection,
        id: &str,
        revision: u64,
    ) -> Result<String> {
        self.require(id, revision)?;
        if self.totals()?.selected == 0 {
            return Err(Error::ActionFailed("empty-selection".into()));
        }
        let operation = mobile::operation_id();
        let tx = journal.transaction()?;
        tx.execute(
            "INSERT INTO mobile_operations VALUES(?1,?2,'prepared')",
            params![operation, crate::quarantine::now_secs()],
        )?;
        let mut after = 0;
        loop {
            let rows:Vec<(i64,String)>=self.conn().prepare(&format!("SELECT e.id,e.snapshot FROM media_plan_entries e WHERE e.id>?1 AND e.enabled=1 AND {ACTION} ORDER BY e.id LIMIT 128"))?.query_map([after],|r|Ok((r.get(0)?,r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
            if rows.is_empty() {
                break;
            }
            for (row, snapshot) in rows {
                after = row;
                let item: MediaItem = serde_json::from_str(&snapshot)?;
                if !matches!(item.source, SourceId::MediaStore { .. })
                    || item.hash.as_ref().is_none_or(|h| h.len() != 64)
                {
                    return Err(Error::ActionFailed("missing-media-snapshot".into()));
                }
                tx.prepare_cached("INSERT INTO mobile_items(operation_id,snapshot,state) VALUES(?1,?2,'prepared')")?.execute(params![operation,snapshot])?;
            }
        }
        self.require(id, revision)?;
        tx.commit()?;
        self.invalidate()?;
        Ok(operation)
    }
}
