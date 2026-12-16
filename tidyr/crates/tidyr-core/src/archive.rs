//! Opt-in ZIP proposals over reviewed catalog entries; never a scanner or executor.

use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

use crate::plan::{Action, Category, PlanAction};
use crate::scan::FileEntry;
use crate::{Error, Result};

pub(crate) mod codec;

pub const ARCHIVE_FOLDER: &str = "Arsip ZIP";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ArchiveConfig {
    pub enabled: bool,
    pub min_age_days: u32,
}

impl Default for ArchiveConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min_age_days: 365,
        }
    }
}

impl ArchiveConfig {
    pub fn validate(&self) -> Result<()> {
        if !(1..=3650).contains(&self.min_age_days) {
            return Err(Error::ActionFailed(
                "archive-days-must-be-1-through-3650".into(),
            ));
        }
        if self.enabled && !cfg!(feature = "zip-archive") {
            return Err(Error::ActionFailed("zip-archive-feature-disabled".into()));
        }
        Ok(())
    }

    pub(crate) fn proposal(
        &self,
        root: &Path,
        file: &FileEntry,
        now: i64,
        ordinal: i64,
    ) -> Option<PlanAction> {
        if !self.enabled
            || file.size == 0
            || file.mtime == 0
            || now.saturating_sub(file.mtime) <= i64::from(self.min_age_days) * 86_400
            || file.path.starts_with(root.join(ARCHIVE_FOLDER))
            || file
                .path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
        {
            return None;
        }
        let relative = file.path.strip_prefix(root).ok()?;
        if !relative
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
        {
            return None;
        }
        // ZIP entry names must remain a single portable basename, not a path.
        let name = relative.file_name()?.to_str()?;
        if name.is_empty()
            || name.contains(['/', '\\', ':', '\0', '<', '>', '"', '|', '?', '*'])
            || name.chars().any(char::is_control)
            || name.ends_with(['.', ' '])
        {
            return None;
        }
        let mut destination = root.join(ARCHIVE_FOLDER).join(relative);
        destination.set_file_name(format!("{name}.zip"));
        Some(PlanAction {
            id: format!("archive-{ordinal}"),
            action: Action::Archive {
                from: file.path.clone(),
                to: destination,
            },
            category: Category::Archive,
            reason: format!(
                "File lebih lama dari {} hari. Buat ZIP; asli disimpan di karantina selama masa retensi. Tidak dipilih otomatis.",
                self.min_age_days
            ),
            bytes_affected: file.size,
            enabled: false,
            group_id: None,
        })
    }
}
