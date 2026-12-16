//! Keeper recommendation: exactly one file per duplicate group is kept,
//! with a human-readable Indonesian reason.
//!
//! Scoring signals (documented, configurable, unit-tested):
//! 1. Located in an already well-organized folder beats messy locations.
//! 2. Cleaner filename wins over `copy`, `(1)`, `- Copy`, `salinan`, etc.
//! 3. Older mtime wins (the original is usually the oldest).
//! 4. Shorter path depth as a mild tiebreaker.
//!
//! Hard invariant: at least one file in every group is always kept.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::dedupe::DuplicateGroup;
use crate::scan::FileEntry;
use crate::{Error, Result};

/// Explicit keeper strategy (F5). `Weighted` is the historical behaviour and
/// stays the default, so an unconfigured run ranks files exactly as before.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum KeeperStrategy {
    /// Documented weighted signals: organized location, clean name, age, depth.
    #[default]
    Weighted,
    /// Keep the oldest file (the original is usually written first).
    Oldest,
    /// Keep the newest file.
    Newest,
    /// Keep the shortest path, then the least nested file.
    ShortestPath,
    /// Keep a file inside a user-chosen folder when one is present.
    PreferredFolder,
}

/// Tunable weights for keeper scoring.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct KeeperConfig {
    pub organized_bonus: i64,
    pub clean_name_bonus: i64,
    pub messy_name_penalty: i64,
    pub age_bonus_per_day: i64,
    pub depth_penalty_per_level: i64,
    /// Which keeper policy applies. See [`KeeperStrategy`].
    pub strategy: KeeperStrategy,
    /// Folder that wins under [`KeeperStrategy::PreferredFolder`]. Compared
    /// after canonicalization; an empty value makes the strategy inert.
    pub preferred_folder: Option<PathBuf>,
}

impl Default for KeeperConfig {
    fn default() -> Self {
        Self {
            organized_bonus: 100,
            clean_name_bonus: 20,
            messy_name_penalty: 50,
            age_bonus_per_day: 1,
            depth_penalty_per_level: 2,
            strategy: KeeperStrategy::default(),
            preferred_folder: None,
        }
    }
}

impl KeeperConfig {
    /// Reject a `PreferredFolder` strategy with no folder: silently ranking by
    /// nothing would present an arbitrary choice as the user's preference.
    pub fn validate(&self) -> crate::Result<()> {
        if self.strategy == KeeperStrategy::PreferredFolder
            && self
                .preferred_folder
                .as_ref()
                .is_none_or(|folder| folder.as_os_str().is_empty())
        {
            return Err(crate::Error::ActionFailed(
                "preferred-folder-strategy-requires-a-folder".to_string(),
            ));
        }
        Ok(())
    }

    /// Public ranking entry point, used by the paged catalog so SQLite-built
    /// plans honour the same strategy as the in-memory helper.
    pub fn rank_for(&self, entry: &FileEntry, now_secs: i64) -> i64 {
        self.rank(entry, now_secs)
    }

    /// Score under the configured strategy, in the same units as [`score`] so
    /// callers keep comparing one number.
    fn rank(&self, entry: &FileEntry, now_secs: i64) -> i64 {
        match self.strategy {
            KeeperStrategy::Weighted => score(entry, self, now_secs),
            KeeperStrategy::Oldest => -entry.mtime,
            KeeperStrategy::Newest => entry.mtime,
            KeeperStrategy::ShortestPath => {
                -(entry.path.components().count() as i64) * 1_000_000
                    - entry.path.as_os_str().len() as i64
            }
            KeeperStrategy::PreferredFolder => {
                let preferred = self
                    .preferred_folder
                    .as_ref()
                    .map(|folder| crate::safety::canonicalize_best_effort(folder));
                let here = crate::safety::canonicalize_best_effort(&entry.path);
                let inside = preferred.is_some_and(|folder| here.starts_with(folder));
                i64::from(inside) * 1_000_000 + score(entry, self, now_secs)
            }
        }
    }
}

/// Folder names considered "messy" (downloads, desktop, temp, ...).
fn messy_segments() -> &'static [&'static str] {
    &[
        "downloads",
        "unduhan",
        "download",
        "desktop",
        "temp",
        "tmp",
        "sampah",
        "trash",
        "whatsapp",
    ]
}

/// Filename fragments that mark a probable copy.
fn messy_name_markers() -> &'static [&'static str] {
    &[
        "(1)", "(2)", "(3)", "(4)", "(5)", "(6)", "(7)", "(8)", "(9)", "copy", "salinan", "- copy",
        "_copy", " copy ", "img_", "vid_",
    ]
}

/// Score a candidate keeper. Higher wins. Pure function of the entry.
pub fn score(entry: &FileEntry, config: &KeeperConfig, now_secs: i64) -> i64 {
    let mut s = 0i64;
    let lower_path = entry.path.to_string_lossy().to_lowercase();
    let messy_here = messy_segments()
        .iter()
        .any(|seg| lower_path.split(['/', '\\']).any(|part| part == *seg));
    if messy_here {
        // No bonus; organized locations get the bonus below.
    } else {
        s += config.organized_bonus;
    }
    if let Some(name) = entry.path.file_name().and_then(|n| n.to_str()) {
        let lower = name.to_lowercase();
        if messy_name_markers().iter().any(|m| lower.contains(m)) {
            s -= config.messy_name_penalty;
        } else {
            s += config.clean_name_bonus;
        }
        // Trailing-number pattern like `foto 1.jpg`, `doc (12).pdf` is messy.
        if has_trailing_number(name) {
            s -= config.messy_name_penalty / 2;
        }
    }
    // Older original wins: days of age add up.
    let age_days = (now_secs - entry.mtime).max(0) / 86_400;
    s += age_days * config.age_bonus_per_day;
    // Shorter path depth wins mildly.
    let depth = entry.path.components().count() as i64;
    s -= depth * config.depth_penalty_per_level;
    s
}

fn has_trailing_number(name: &str) -> bool {
    let stem = match name.rfind('.') {
        Some(i) if i > 0 => &name[..i],
        _ => name,
    };
    let mut t = stem.trim_end();
    let has_closing = if t.ends_with(')') {
        t = &t[..t.len() - 1];
        Some('(')
    } else if t.ends_with(']') {
        t = &t[..t.len() - 1];
        Some('[')
    } else {
        None
    };
    let prefix = t.trim_end_matches(|c: char| c.is_ascii_digit());
    if prefix.len() == t.len() {
        return false;
    }
    if let Some(opener) = has_closing {
        prefix.ends_with(opener)
    } else {
        prefix.ends_with([' ', '-', '_', '.'])
    }
}

/// Recommend the keeper: index into `group.files`, plus Indonesian reason(s).
/// Never returns None for a non-empty group (invariant).
pub fn recommend(
    group: &DuplicateGroup,
    config: &KeeperConfig,
    now_secs: i64,
) -> Result<(usize, String)> {
    if group.files.is_empty() {
        return Err(Error::EmptyKeeper);
    }
    config.validate()?;
    let mut best = 0usize;
    let mut best_score = i64::MIN;
    for (i, f) in group.files.iter().enumerate() {
        let sc = config.rank(f, now_secs);
        // Strict greater-than keeps the earliest file on a tie, so a rerun never
        // flip-flops the keeper and every group still keeps exactly one file.
        if sc > best_score {
            best_score = sc;
            best = i;
        }
    }
    Ok((
        best,
        reason_with_strategy(&group.files[best], config.strategy),
    ))
}

/// Reason text that names the active strategy, so the badge explains the
/// choice the user actually selected rather than the default weighting.
pub fn reason_with_strategy(keeper: &FileEntry, strategy: KeeperStrategy) -> String {
    let base = reason_for(keeper);
    let why = match strategy {
        KeeperStrategy::Weighted => return base,
        KeeperStrategy::Oldest => "Dipilih karena paling lama (paling awal diubah)",
        KeeperStrategy::Newest => "Dipilih karena paling baru diubah",
        KeeperStrategy::ShortestPath => "Dipilih karena lokasinya paling pendek",
        KeeperStrategy::PreferredFolder => "Dipilih karena berada di folder pilihan Anda",
    };
    format!("{why}; {base}")
}

/// Build the Indonesian explanation for why `keeper` was chosen.
pub fn reason_for(keeper: &FileEntry) -> String {
    let mut parts = Vec::new();
    let path = keeper.path.to_string_lossy();
    // Friendly folder hint: parent folder name.
    if let Some(parent) = keeper.path.parent().and_then(|p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_string())
    }) {
        let lower = parent.to_lowercase();
        let messy = messy_segments().contains(&lower.as_str());
        if messy {
            parts.push("namanya paling rapi di antara file kembar".to_string());
        } else {
            parts.push(format!("berada di folder {parent}"));
        }
    }
    if let Some(name) = keeper.path.file_name().and_then(|n| n.to_str()) {
        let lower = name.to_lowercase();
        if !messy_name_markers().iter().any(|m| lower.contains(m)) {
            parts.push("namanya tidak mengandung '(1)' atau 'copy'".to_string());
        }
    }
    let _ = path;
    format!("Dipertahankan karena {}.", parts.join(" dan "))
}

/// Validate the invariant: every group in `keepers` keeps exactly one file
/// and no group keeps zero. `keepers` maps group index -> keeper index.
pub fn validate_keepers(groups: &[DuplicateGroup], keepers: &[usize]) -> Result<()> {
    if groups.len() != keepers.len() {
        return Err(Error::EmptyKeeper);
    }
    for (g, k) in groups.iter().zip(keepers.iter()) {
        if g.files.is_empty() || *k >= g.files.len() {
            return Err(Error::EmptyKeeper);
        }
    }
    Ok(())
}

#[allow(dead_code)]
fn _path_hint(_p: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dedupe::fixture_entry;
    use std::path::PathBuf;

    fn group(paths: &[&str]) -> DuplicateGroup {
        DuplicateGroup {
            hash: "h".into(),
            files: paths
                .iter()
                .map(|p| fixture_entry(PathBuf::from(p), 10))
                .collect(),
            is_hardlink_set: false,
            reclaimable_bytes: 10,
        }
    }

    #[test]
    fn organized_clean_name_wins() {
        let g = group(&[
            "/home/u/Downloads/laporan (1).pdf",
            "/home/u/Dokumen/Kuliah/laporan.pdf",
        ]);
        let (idx, reason) = recommend(&g, &KeeperConfig::default(), 1_000_000).unwrap();
        assert_eq!(idx, 1);
        assert!(reason.contains("Dipertahankan karena"));
    }

    #[test]
    fn older_original_wins_tiebreak() {
        let mut g = group(&["/d/a.txt", "/d/b.txt"]);
        // Same folder/name quality; make b older.
        g.files[1].mtime = 100;
        g.files[0].mtime = 900_000;
        let (idx, _) = recommend(&g, &KeeperConfig::default(), 1_000_001).unwrap();
        assert_eq!(idx, 1);
    }

    #[test]
    fn empty_group_is_error() {
        let g = DuplicateGroup {
            hash: "h".into(),
            files: vec![],
            is_hardlink_set: false,
            reclaimable_bytes: 0,
        };
        assert!(recommend(&g, &KeeperConfig::default(), 0).is_err());
    }

    #[test]
    fn validate_keepers_enforces_invariant() {
        let groups = vec![group(&["/d/a.txt", "/d/b.txt"])];
        assert!(validate_keepers(&groups, &[0]).is_ok());
        assert!(validate_keepers(&groups, &[2]).is_err());
        assert!(validate_keepers(&groups, &[]).is_err());
    }

    #[test]
    fn reason_example_format() {
        let e = fixture_entry(PathBuf::from("/home/u/Dokumen/Kuliah/tugas.pdf"), 10);
        let r = reason_for(&e);
        assert!(r.starts_with("Dipertahankan karena berada di folder Kuliah"));
    }

    #[test]
    fn unicode_names_preserve_numbered_copy_scoring() {
        let config = KeeperConfig::default();
        for stem in ["café", "e\u{301}", "照片", "📷"] {
            let original = format!("/d/{stem}.txt");
            let copy = format!("/d/{stem} 12.txt");
            let g = group(&[&copy, &original]);
            let (keeper, _) = recommend(&g, &config, 1_000_000).unwrap();
            assert_eq!(keeper, 1, "{stem}");
            assert_eq!(
                score(&g.files[1], &config, 1_000_000) - score(&g.files[0], &config, 1_000_000),
                config.messy_name_penalty / 2,
                "{stem}"
            );
            for (name, expected) in [
                (stem.to_string(), false),
                (format!("{stem}.txt"), false),
                (format!("{stem}1.txt"), false),
                (format!("{stem} 12.txt"), true),
                (format!("{stem} (12).txt"), true),
                (format!("{stem} [12].txt"), true),
                (format!("{stem}-12.txt"), true),
                (format!("{stem}_12.txt"), true),
                (format!("{stem}.12.txt"), true),
                (format!("{stem}１２.txt"), false),
                (format!("{stem} 12.txt \u{2003}"), true),
                (format!("{stem} 12\u{2003}.txt"), true),
            ] {
                assert_eq!(has_trailing_number(&name), expected, "{name:?}");
            }
        }
    }

    #[test]
    fn has_trailing_number_detects_patterns() {
        assert!(has_trailing_number("foto 1.jpg"));
        assert!(has_trailing_number("doc (12).pdf"));
        assert!(has_trailing_number("scan [3].png"));
        assert!(has_trailing_number("backup-02.zip"));
        assert!(has_trailing_number("file.1.txt"));
        assert!(!has_trailing_number("normal.pdf"));
        assert!(!has_trailing_number("win32.dll"));
        assert!(!has_trailing_number("document.pdf"));
    }
}
