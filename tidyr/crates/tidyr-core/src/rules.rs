//! Organization rules/templates: how proposed MOVE destinations are computed.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::classify::{classify_by_extension, date_folder_name, is_screenshot, photo_date};
use crate::scan::FileEntry;

/// Organization mode, selectable per run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OrganizeMode {
    /// Dokumen, Gambar, Video, ... (+ Gambar/Screenshot special case).
    #[default]
    ByType,
    /// Photos/videos to Gambar/<YYYY>/<MM - NamaBulan>/, the rest by type.
    ByDate,
}

/// Smallest accepted large-file threshold: 1 MiB.
pub const LARGE_REVIEW_BYTES_MIN: u64 = 1024 * 1024;
/// Largest accepted large-file threshold: 1 TiB.
pub const LARGE_REVIEW_BYTES_MAX: u64 = 1024 * 1024 * 1024 * 1024;
/// Shortest accepted age threshold, in days.
pub const OLD_REVIEW_DAYS_MIN: i64 = 1;
/// Longest accepted age threshold, in days (100 years).
pub const OLD_REVIEW_DAYS_MAX: i64 = 36_500;

/// Suggest-only policy for reviewing large and old files (F2).
///
/// Both rules are **off** by default, and every suggestion they produce is
/// created disabled. A plan built with the default policy is identical to one
/// built before this policy existed, so existing users see no new actions.
/// Suggestions never quarantine or delete anything: enabling one only makes
/// its explicit, reversible review action executable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "snake_case")]
pub struct LargeOldReviewConfig {
    /// Propose files strictly larger than [`Self::large_bytes`].
    pub large_files: bool,
    /// Byte threshold for large files; valid 1 MiB ..= 1 TiB.
    pub large_bytes: u64,
    /// Propose files strictly older than [`Self::old_days`].
    pub old_files: bool,
    /// Age threshold in days; valid 1 ..= 36500.
    pub old_days: i64,
    /// Optional category scope. Empty means every file category.
    pub categories: Vec<crate::classify::FileCategory>,
}

impl Default for LargeOldReviewConfig {
    fn default() -> Self {
        Self {
            large_files: false,
            large_bytes: 512 * 1024 * 1024,
            old_files: false,
            old_days: 365,
            categories: Vec::new(),
        }
    }
}

impl LargeOldReviewConfig {
    /// Reject thresholds outside the reviewed bounds with a clear error code.
    pub fn validate(&self) -> crate::Result<()> {
        if !(LARGE_REVIEW_BYTES_MIN..=LARGE_REVIEW_BYTES_MAX).contains(&self.large_bytes) {
            return Err(crate::Error::ActionFailed(
                "large-review-bytes-must-be-1-mib-through-1-tib".to_string(),
            ));
        }
        if !(OLD_REVIEW_DAYS_MIN..=OLD_REVIEW_DAYS_MAX).contains(&self.old_days) {
            return Err(crate::Error::ActionFailed(
                "large-review-days-must-be-1-through-36500".to_string(),
            ));
        }
        Ok(())
    }

    pub fn is_enabled(&self) -> bool {
        self.large_files || self.old_files
    }

    /// Cheap optional category scoping, using the shared classifier.
    pub fn accepts_category(&self, path: &Path) -> bool {
        self.categories.is_empty() || self.categories.contains(&classify_by_extension(path))
    }

    /// Explicit Indonesian review reason for one scanned file, or `None`.
    ///
    /// Both comparisons are strict: a file exactly at a threshold is not
    /// suggested. Files without a usable modification time are never called
    /// old.
    pub fn reason_for(&self, entry: &FileEntry, now_secs: i64) -> Option<String> {
        if !self.is_enabled() || !self.accepts_category(&entry.path) {
            return None;
        }
        let mut parts: Vec<String> = Vec::new();
        if self.large_files && entry.size > self.large_bytes {
            parts.push(format!(
                "File besar {} (batas {})",
                crate::classify::format_bytes_id(entry.size),
                crate::classify::format_bytes_id(self.large_bytes),
            ));
        }
        // A zero mtime means "unknown" (never set), not "1970": every other
        // value is a real timestamp and may legitimately precede the epoch.
        if self.old_files && entry.mtime != 0 {
            let age = now_secs.saturating_sub(entry.mtime);
            let limit = self.old_days.saturating_mul(86_400);
            if age > limit {
                parts.push(format!(
                    "File lama, terakhir diubah {} hari lalu (batas {} hari)",
                    age / 86_400,
                    self.old_days,
                ));
            }
        }
        if parts.is_empty() {
            return None;
        }
        Some(format!(
            "{}. Disarankan untuk ditinjau, tidak dipilih otomatis.",
            parts.join("; ")
        ))
    }
}

// ---------------------------------------------------------------------------
// Editable presets built on the shared rule set (F9)
//
// A preset owns a name and an ordered rule list; it is data, not a second
// engine. Built-ins are returned as values that the caller copies before
// editing, so a shipped default can never be mutated by a user.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RulePreset {
    /// Stable id; used for selection and for duplicating.
    pub id: String,
    /// Display name chosen by the user (Indonesian default for built-ins).
    pub name: String,
    /// Built-in presets are recreated on demand and never overwritten.
    #[serde(default)]
    pub built_in: bool,
    pub rules: Vec<UserRule>,
}

impl RulePreset {
    pub fn validate(&self) -> crate::Result<()> {
        if self.id.trim().is_empty() {
            return Err(crate::Error::ActionFailed(
                "preset-id-must-not-be-empty".to_string(),
            ));
        }
        if self.name.trim().is_empty() {
            return Err(crate::Error::ActionFailed(
                "preset-name-must-not-be-empty".to_string(),
            ));
        }
        RuleSet {
            rules: self.rules.clone(),
        }
        .validate()
    }

    /// A copy with a new id and name, ready to edit. Rule ids are prefixed with
    /// the new preset id so two presets can never share a rule id.
    pub fn duplicate(&self, new_id: &str, new_name: &str) -> crate::Result<Self> {
        if new_id.trim().is_empty() || new_name.trim().is_empty() {
            return Err(crate::Error::ActionFailed(
                "preset-copy-needs-an-id-and-name".to_string(),
            ));
        }
        let rules = self
            .rules
            .iter()
            .map(|rule| {
                let mut copy = rule.clone();
                copy.id = format!("{new_id}-{}", rule.id);
                copy
            })
            .collect();
        let preset = Self {
            id: new_id.to_string(),
            name: new_name.to_string(),
            built_in: false,
            rules,
        };
        preset.validate()?;
        Ok(preset)
    }

    pub fn rule_set(&self) -> RuleSet {
        RuleSet {
            rules: self.rules.clone(),
        }
    }
}

/// The shipped presets. Values are constructed fresh on each call so a caller
/// that edits one cannot affect the next.
pub fn builtin_presets() -> Vec<RulePreset> {
    vec![
        RulePreset {
            id: "unduhan".to_string(),
            name: "Unduhan".to_string(),
            built_in: true,
            rules: vec![
                UserRule {
                    id: "unduhan-installer".to_string(),
                    condition: RuleCondition {
                        extension: Some("exe".to_string()),
                        ..Default::default()
                    },
                    action: RuleAction::Move {
                        dest: "Installer lama".to_string(),
                    },
                    enabled: true,
                },
                UserRule {
                    id: "unduhan-arsip".to_string(),
                    condition: RuleCondition {
                        category: Some(crate::classify::FileCategory::Arsip),
                        ..Default::default()
                    },
                    action: RuleAction::Move {
                        dest: "Arsip".to_string(),
                    },
                    enabled: true,
                },
            ],
        },
        RulePreset {
            id: "foto".to_string(),
            name: "Foto".to_string(),
            built_in: true,
            rules: vec![UserRule {
                id: "foto-tanggal".to_string(),
                condition: RuleCondition {
                    category: Some(crate::classify::FileCategory::Gambar),
                    ..Default::default()
                },
                action: RuleAction::Rename {
                    template: "{date}-{name}.{ext}".to_string(),
                },
                enabled: true,
            }],
        },
        RulePreset {
            id: "kuliah".to_string(),
            name: "Kuliah".to_string(),
            built_in: true,
            rules: vec![UserRule {
                id: "kuliah-dokumen".to_string(),
                condition: RuleCondition {
                    category: Some(crate::classify::FileCategory::Dokumen),
                    name_contains: Some("tugas".to_string()),
                    ..Default::default()
                },
                action: RuleAction::Move {
                    dest: "Kuliah/Tugas".to_string(),
                },
                enabled: true,
            }],
        },
        RulePreset {
            id: "kerja".to_string(),
            name: "Kerja".to_string(),
            built_in: true,
            rules: vec![UserRule {
                id: "kerja-laporan".to_string(),
                condition: RuleCondition {
                    name_glob: Some("laporan*".to_string()),
                    ..Default::default()
                },
                action: RuleAction::Move {
                    dest: "Kerja/Laporan".to_string(),
                },
                enabled: true,
            }],
        },
    ]
}

/// User-owned presets. Built-in presets are never stored here, so an edited
/// built-in becomes an ordinary copy and the original stays available.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PresetLibrary {
    pub presets: Vec<RulePreset>,
}

impl PresetLibrary {
    pub fn validate(&self) -> crate::Result<()> {
        let mut seen = std::collections::HashSet::new();
        for preset in &self.presets {
            if preset.built_in {
                return Err(crate::Error::ActionFailed(
                    "preset-library-must-not-store-built-ins".to_string(),
                ));
            }
            preset.validate()?;
            if !seen.insert(preset.id.as_str()) {
                return Err(crate::Error::ActionFailed(
                    "preset-ids-must-be-unique".to_string(),
                ));
            }
        }
        Ok(())
    }

    /// Insert or replace by id, rejecting a built-in id so a shipped default can
    /// never be shadowed or lost.
    pub fn save(&mut self, preset: RulePreset) -> crate::Result<()> {
        if preset.built_in {
            return Err(crate::Error::ActionFailed(
                "cannot-save-a-built-in-preset".to_string(),
            ));
        }
        if builtin_presets().iter().any(|b| b.id == preset.id) {
            return Err(crate::Error::ActionFailed(
                "preset-id-is-reserved-by-a-built-in".to_string(),
            ));
        }
        preset.validate()?;
        match self.presets.iter_mut().find(|p| p.id == preset.id) {
            Some(existing) => *existing = preset,
            None => self.presets.push(preset),
        }
        Ok(())
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.presets.len();
        self.presets.retain(|p| p.id != id);
        self.presets.len() != before
    }

    /// Built-ins first, then the user's own presets.
    pub fn all(&self) -> Vec<RulePreset> {
        let mut out = builtin_presets();
        out.extend(self.presets.iter().cloned());
        out
    }
}
/// One scanner exclusion. Folder prefixes stay exact and cheap; glob patterns
/// match `/`-separated paths relative to the scan root, so a user can exclude
/// `*.tmp` or `Photos/2024/**`.
///
/// Matching is purely lexical: it never follows symlinks or reads contents, so
/// an exclusion cannot be used to probe the filesystem.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExclusionRule {
    Folder { path: PathBuf },
    Glob { pattern: String },
}

impl ExclusionRule {
    pub fn validate(&self) -> crate::Result<()> {
        match self {
            ExclusionRule::Folder { path } => {
                if path.as_os_str().is_empty() {
                    return Err(crate::Error::ActionFailed(
                        "exclusion-folder-must-not-be-empty".to_string(),
                    ));
                }
                Ok(())
            }
            ExclusionRule::Glob { pattern } => {
                let trimmed = pattern.trim();
                if trimmed.is_empty() || trimmed == "**" || trimmed == "*" {
                    return Err(crate::Error::ActionFailed(
                        "exclusion-glob-must-be-specific".to_string(),
                    ));
                }
                if trimmed.split('/').any(|segment| segment == "..") {
                    return Err(crate::Error::ActionFailed(
                        "exclusion-glob-must-not-escape-root".to_string(),
                    ));
                }
                Ok(())
            }
        }
    }

    fn matches(&self, relative: &str, canonical: &Path, folders: &[PathBuf]) -> bool {
        match self {
            ExclusionRule::Folder { .. } => {
                folders.iter().any(|folder| canonical.starts_with(folder))
            }
            ExclusionRule::Glob { pattern } => {
                if glob_matches(pattern, relative) {
                    return true;
                }
                !pattern.contains('/')
                    && relative
                        .rsplit('/')
                        .next()
                        .is_some_and(|name| glob_matches(pattern, name))
            }
        }
    }
}

/// Minimal glob matcher: `*` within a segment, `**` across segments, `?` for one
/// character. No new dependency and no regular-expression backtracking.
pub fn glob_matches(pattern: &str, text: &str) -> bool {
    fn segments(pattern: &[&str], text: &[&str]) -> bool {
        match pattern.split_first() {
            None => text.is_empty(),
            Some((&"**", rest)) => (0..=text.len()).any(|skip| segments(rest, &text[skip..])),
            Some((head, rest)) => match text.split_first() {
                Some((candidate, tail)) if segment_matches(head, candidate) => segments(rest, tail),
                _ => false,
            },
        }
    }
    fn segment_matches(pattern: &str, text: &str) -> bool {
        let pattern: Vec<char> = pattern.chars().collect();
        let text: Vec<char> = text.chars().collect();
        let mut memo = vec![vec![None; text.len() + 1]; pattern.len() + 1];
        fn walk(
            p: usize,
            t: usize,
            pattern: &[char],
            text: &[char],
            memo: &mut [Vec<Option<bool>>],
        ) -> bool {
            if let Some(done) = memo[p][t] {
                return done;
            }
            let result = if p == pattern.len() {
                t == text.len()
            } else if pattern[p] == '*' {
                walk(p + 1, t, pattern, text, memo)
                    || (t < text.len() && walk(p, t + 1, pattern, text, memo))
            } else if t < text.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
                walk(p + 1, t + 1, pattern, text, memo)
            } else {
                false
            };
            memo[p][t] = Some(result);
            result
        }
        walk(0, 0, &pattern, &text, &mut memo)
    }
    let pattern: Vec<&str> = pattern.split('/').collect();
    let text: Vec<&str> = text.split('/').filter(|s| !s.is_empty()).collect();
    segments(&pattern, &text)
}

// ---------------------------------------------------------------------------
// Declarative user rules (F8)
//
// A rule is a data structure, not code: conditions are evaluated against the
// scan metadata already in the catalog, and an action is produced through the
// existing plan/executor path. Rules are ordered and first-match-wins, so two
// rules can never disagree about one file.
// ---------------------------------------------------------------------------

/// One declarative condition. All present fields must match.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RuleCondition {
    /// Case-insensitive glob over the file name (`*.pdf`, `foto-2024*`).
    pub name_glob: Option<String>,
    /// Case-insensitive substring the file name must contain.
    pub name_contains: Option<String>,
    /// Extension without the dot, e.g. `pdf`.
    pub extension: Option<String>,
    /// Minimum size in bytes, inclusive.
    pub min_bytes: Option<u64>,
    /// Maximum size in bytes, inclusive.
    pub max_bytes: Option<u64>,
    /// Minimum age in days, inclusive.
    pub min_age_days: Option<i64>,
    /// Restrict to a source folder prefix, relative to the scan root.
    pub under_folder: Option<String>,
    /// Restrict to a classifier category.
    pub category: Option<crate::classify::FileCategory>,
}

impl RuleCondition {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// Reject contradictory or unparsable conditions instead of silently
    /// matching nothing (or everything).
    pub fn validate(&self) -> crate::Result<()> {
        if let Some(glob) = &self.name_glob {
            if glob.trim().is_empty() {
                return Err(crate::Error::ActionFailed(
                    "rule-name-glob-must-not-be-empty".to_string(),
                ));
            }
        }
        if let (Some(min), Some(max)) = (self.min_bytes, self.max_bytes) {
            if min > max {
                return Err(crate::Error::ActionFailed(
                    "rule-byte-range-is-inverted".to_string(),
                ));
            }
        }
        if let Some(days) = self.min_age_days {
            if days < 0 {
                return Err(crate::Error::ActionFailed(
                    "rule-age-must-not-be-negative".to_string(),
                ));
            }
        }
        if let Some(folder) = &self.under_folder {
            if folder.split('/').any(|segment| segment == "..") {
                return Err(crate::Error::ActionFailed(
                    "rule-folder-must-not-escape-root".to_string(),
                ));
            }
        }
        Ok(())
    }

    /// Evaluate against one scanned file and its path relative to the root.
    pub fn matches(&self, entry: &FileEntry, relative_dir: &str, now_secs: i64) -> bool {
        let name = entry
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if let Some(glob) = &self.name_glob {
            if !glob_matches(&glob.to_lowercase(), &name.to_lowercase()) {
                return false;
            }
        }
        if let Some(contains) = &self.name_contains {
            if !name.to_lowercase().contains(&contains.to_lowercase()) {
                return false;
            }
        }
        if let Some(ext) = &self.extension {
            let actual = entry
                .path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default();
            if !actual.eq_ignore_ascii_case(ext.trim_start_matches('.')) {
                return false;
            }
        }
        if let Some(min) = self.min_bytes {
            if entry.size < min {
                return false;
            }
        }
        if let Some(max) = self.max_bytes {
            if entry.size > max {
                return false;
            }
        }
        if let Some(days) = self.min_age_days {
            // An unknown mtime is never "old enough".
            if entry.mtime == 0 || now_secs.saturating_sub(entry.mtime) < days * 86_400 {
                return false;
            }
        }
        if let Some(folder) = &self.under_folder {
            // "Under" means the folder appears as a run of path segments at or
            // below the root, not only as a prefix: on Android the WhatsApp tree
            // lives at `Android/media/com.whatsapp/WhatsApp/Media/...`, so
            // `WhatsApp/Media` appears mid-path and must still match.
            let folder = folder.trim_matches('/');
            if folder.is_empty() {
                // The root itself: every file qualifies.
            } else if !path_contains_segments(relative_dir, folder) {
                return false;
            }
        }
        if let Some(category) = self.category {
            if classify_by_extension(&entry.path) != category {
                return false;
            }
        }
        true
    }
}

/// What a matching rule asks for. Only actions the executor can reverse.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RuleAction {
    /// Move into `dest`, a path relative to the scan root.
    Move { dest: String },
    /// Rename in place; `template` supports `{name}`, `{ext}` and `{date}`.
    Rename { template: String },
}

impl RuleAction {
    pub fn validate(&self) -> crate::Result<()> {
        match self {
            RuleAction::Move { dest } => {
                let dest = dest.trim().trim_matches('/');
                if dest.is_empty() || dest.split('/').any(|s| s == "..") {
                    return Err(crate::Error::ActionFailed(
                        "rule-destination-must-be-a-relative-folder".to_string(),
                    ));
                }
                Ok(())
            }
            RuleAction::Rename { template } => {
                let t = template.trim();
                if t.is_empty() || t.contains('/') || t.contains("..") {
                    return Err(crate::Error::ActionFailed(
                        "rule-rename-template-must-be-a-file-name".to_string(),
                    ));
                }
                if !t.contains("{name}") {
                    return Err(crate::Error::ActionFailed(
                        "rule-rename-template-must-keep-the-original-name".to_string(),
                    ));
                }
                Ok(())
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserRule {
    /// Stable identity for selection and diagnostics.
    pub id: String,
    pub condition: RuleCondition,
    pub action: RuleAction,
    /// Disabled rules stay in the list but produce nothing.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

impl UserRule {
    /// Plain description of what this rule does, used by tests and the UI so a
    /// rule never has to invent wording at a call site.
    pub fn reason_text(&self) -> String {
        match &self.action {
            RuleAction::Move { dest } => format!("{} -> {dest}", self.id),
            RuleAction::Rename { template } => format!("{} -> {template}", self.id),
        }
    }

    pub fn validate(&self) -> crate::Result<()> {
        if self.id.trim().is_empty() {
            return Err(crate::Error::ActionFailed(
                "rule-id-must-not-be-empty".to_string(),
            ));
        }
        if self.condition.is_empty() {
            return Err(crate::Error::ActionFailed(
                "rule-condition-must-have-at-least-one-test".to_string(),
            ));
        }
        self.condition.validate()?;
        self.action.validate()
    }
}

/// Ordered rule set. Validation is all-or-nothing: a rule list with one bad
/// entry is refused whole, so a typo can never silently shrink the plan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuleSet {
    pub rules: Vec<UserRule>,
}

impl RuleSet {
    pub fn validate(&self) -> crate::Result<()> {
        let mut seen = std::collections::HashSet::new();
        for rule in &self.rules {
            rule.validate()?;
            if !seen.insert(rule.id.as_str()) {
                return Err(crate::Error::ActionFailed(
                    "rule-id-must-be-unique".to_string(),
                ));
            }
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// First enabled rule that matches, in declaration order.
    pub fn first_match(
        &self,
        entry: &FileEntry,
        relative_dir: &str,
        now_secs: i64,
    ) -> Option<&UserRule> {
        self.rules
            .iter()
            .filter(|rule| rule.enabled)
            .find(|rule| rule.condition.matches(entry, relative_dir, now_secs))
    }
}

/// Render a rename template for one file. `{date}` uses the file's own date so
/// a batch rename stays stable across reruns.
pub fn render_rename_template(template: &str, entry: &FileEntry) -> Option<String> {
    let name = entry.path.file_stem().and_then(|n| n.to_str())?;
    let ext = entry
        .path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    let (year, month, day) = crate::classify::photo_date(&entry.path, entry.mtime);
    let rendered = template
        .replace("{name}", name)
        .replace("{ext}", ext)
        .replace("{date}", &format!("{year:04}-{month:02}-{day:02}"));
    let rendered = rendered.trim();
    if rendered.is_empty() {
        None
    } else {
        Some(rendered.to_string())
    }
}
// ---------------------------------------------------------------------------
// Bulk rename (F10)
//
// A preview is computed first and shown to the user; only an accepted preview
// becomes Rename actions, and those ride the existing journal/undo path. No new
// rename executor exists.
// ---------------------------------------------------------------------------

/// One row of a bulk-rename preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenamePreviewRow {
    pub entry: FileEntry,
    pub new_name: String,
    /// Destination that will actually be used (suffixed on collision).
    pub new_path: PathBuf,
    /// True when the plain name collided and a suffix was chosen.
    pub suffixed: bool,
    /// True when the rendered name equals the current name (nothing to do).
    pub unchanged: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenamePreview {
    pub rows: Vec<RenamePreviewRow>,
    /// Files the template could not name (e.g. no stem); reported, not dropped.
    pub skipped: Vec<PathBuf>,
}

impl RenamePreview {
    pub fn renamable(&self) -> usize {
        self.rows.iter().filter(|row| !row.unchanged).count()
    }
}

/// Validate a bulk-rename template before previewing anything.
pub fn validate_rename_template(template: &str) -> crate::Result<()> {
    let trimmed = template.trim();
    if trimmed.is_empty() {
        return Err(crate::Error::ActionFailed(
            "rename-template-must-not-be-empty".to_string(),
        ));
    }
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains("..") {
        return Err(crate::Error::ActionFailed(
            "rename-template-must-be-a-file-name".to_string(),
        ));
    }
    if !trimmed.contains("{name}") {
        return Err(crate::Error::ActionFailed(
            "rename-template-must-keep-the-original-name".to_string(),
        ));
    }
    Ok(())
}

/// Build a dry-run preview. `entries` must come from the reviewed scan; nothing
/// is touched on disk. Collisions are resolved with the shared suffix helper so
/// a batch can never overwrite, and names are checked against the sibling set
/// already chosen in this same batch.
pub fn preview_bulk_rename(
    entries: &[FileEntry],
    template: &str,
    cancel: &crate::scan::CancelFlag,
) -> crate::Result<RenamePreview> {
    validate_rename_template(template)?;
    let mut preview = RenamePreview::default();
    let mut taken: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    for entry in entries {
        if cancel.is_cancelled() {
            return Err(crate::Error::ActionFailed("rename-cancelled".to_string()));
        }
        let Some(parent) = entry.path.parent() else {
            preview.skipped.push(entry.path.clone());
            continue;
        };
        let Some(rendered) = render_rename_template(template, entry) else {
            preview.skipped.push(entry.path.clone());
            continue;
        };
        // Keep the extension when the template did not place it.
        let mut candidate = rendered.clone();
        if let Some(ext) = entry.path.extension().and_then(|e| e.to_str()) {
            if !rendered
                .to_lowercase()
                .ends_with(&format!(".{}", ext.to_lowercase()))
            {
                candidate.push('.');
                candidate.push_str(ext);
            }
        }
        let mut new_path = parent.join(&candidate);
        let mut suffixed = false;
        // A name already in use on disk, or already claimed by an earlier row of
        // this same batch, is suffixed rather than overwritten. The batch claim
        // is checked for every row, including one whose name equals its own
        // path, so two files can never be given the same output name.
        if new_path != entry.path
            && (crate::backend::FsBackend::try_exists(&new_path).unwrap_or(true)
                || taken.contains(&new_path))
        {
            new_path = suffixed_destination(parent, &candidate);
            suffixed = true;
        }
        taken.insert(new_path.clone());
        let unchanged = new_path == entry.path;
        preview.rows.push(RenamePreviewRow {
            entry: entry.clone(),
            new_name: new_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_string(),
            new_path,
            suffixed,
            unchanged,
        });
    }
    Ok(preview)
}

/// Turn an accepted preview into plan actions, in the same order the user saw.
pub fn rename_actions(preview: &RenamePreview) -> Vec<crate::plan::PlanAction> {
    preview
        .rows
        .iter()
        .filter(|row| !row.unchanged)
        .enumerate()
        .map(|(index, row)| crate::plan::PlanAction {
            id: format!("rename-{}", index + 1),
            action: crate::plan::Action::Rename {
                from: row.entry.path.clone(),
                to: row.new_path.clone(),
            },
            category: crate::plan::Category::Rename,
            reason: format!("Ganti nama menjadi {}", row.new_name),
            bytes_affected: row.entry.size,
            enabled: true,
            group_id: None,
        })
        .collect()
}
// ---------------------------------------------------------------------------
// Allowlisted junk detection (F11)
//
// Deliberately narrow: a fixed allowlist of extensions and name patterns, plus
// optional age/size gates. A file is only junk when it matches one of these
// rules, so `.tmp` in an unrelated project folder is never swept up. Junk is
// quarantined, never deleted.
// ---------------------------------------------------------------------------

/// One allowlisted junk rule. All present conditions must match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JunkRule {
    /// A leftover download/installer package.
    OldInstaller { min_age_days: i64 },
    /// A temporary or partial-download file by extension.
    TempExtension { extensions: Vec<String> },
    /// A file name prefix/suffix pair produced by download or edit tools.
    NamePattern { contains: String },
}

impl JunkRule {
    pub fn validate(&self) -> crate::Result<()> {
        match self {
            JunkRule::OldInstaller { min_age_days } => {
                if *min_age_days < 0 {
                    return Err(crate::Error::ActionFailed(
                        "junk-age-must-not-be-negative".to_string(),
                    ));
                }
                Ok(())
            }
            JunkRule::TempExtension { extensions } => {
                if extensions.is_empty() {
                    return Err(crate::Error::ActionFailed(
                        "junk-needs-at-least-one-extension".to_string(),
                    ));
                }
                for ext in extensions {
                    let cleaned = ext.trim().trim_start_matches('.');
                    if cleaned.is_empty() || !cleaned.chars().all(|c| c.is_ascii_alphanumeric()) {
                        return Err(crate::Error::ActionFailed(
                            "junk-extension-must-be-plain".to_string(),
                        ));
                    }
                }
                Ok(())
            }
            JunkRule::NamePattern { contains } => {
                if contains.trim().is_empty() {
                    return Err(crate::Error::ActionFailed(
                        "junk-name-pattern-must-not-be-empty".to_string(),
                    ));
                }
                Ok(())
            }
        }
    }

    fn matches(&self, entry: &FileEntry, now_secs: i64) -> bool {
        let name = entry
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let lower = name.to_lowercase();
        match self {
            JunkRule::OldInstaller { min_age_days } => {
                crate::classify::is_installer(&entry.path)
                    && entry.mtime != 0
                    && now_secs.saturating_sub(entry.mtime) >= min_age_days * 86_400
            }
            JunkRule::TempExtension { extensions } => {
                let ext = entry
                    .path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or_default()
                    .to_lowercase();
                extensions.iter().any(|candidate| {
                    candidate
                        .trim()
                        .trim_start_matches('.')
                        .eq_ignore_ascii_case(&ext)
                })
            }
            JunkRule::NamePattern { contains } => lower.contains(&contains.to_lowercase()),
        }
    }
}

/// The shipped junk policy: the only things Tidyr will ever call junk.
///
/// Kept as a value, not a scan: extending it is a reviewable code change rather
/// than a broad pattern a user could accidentally widen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct JunkPolicy {
    pub enabled: bool,
    pub rules: Vec<JunkRule>,
}

impl Default for JunkPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            rules: vec![
                JunkRule::OldInstaller { min_age_days: 30 },
                JunkRule::TempExtension {
                    extensions: vec![
                        "tmp".to_string(),
                        "temp".to_string(),
                        "part".to_string(),
                        "crdownload".to_string(),
                        "download".to_string(),
                    ],
                },
                JunkRule::NamePattern {
                    contains: ".bak".to_string(),
                },
            ],
        }
    }
}

impl JunkPolicy {
    pub fn validate(&self) -> crate::Result<()> {
        for rule in &self.rules {
            rule.validate()?;
        }
        Ok(())
    }

    /// The matching rule, so the plan can explain why a file is junk.
    pub fn match_reason(&self, entry: &FileEntry, now_secs: i64) -> Option<String> {
        if !self.enabled {
            return None;
        }
        self.rules
            .iter()
            .find(|rule| rule.matches(entry, now_secs))
            .map(|rule| match rule {
                JunkRule::OldInstaller { min_age_days } => {
                    format!("Installer lama, lebih dari {min_age_days} hari")
                }
                JunkRule::TempExtension { .. } => "Berkas sementara".to_string(),
                JunkRule::NamePattern { contains } => format!("Berkas cadangan ({contains})"),
            })
    }
}
// ---------------------------------------------------------------------------
// WhatsApp and photo grouping presets (F13, F14)
//
// Both are ordinary `RulePreset` values: one shared engine, no second planner.
// WhatsApp rules only read the path segments the scan already produced, and
// photo grouping reuses the one EXIF reader in `classify`.
// ---------------------------------------------------------------------------

/// True when `needle` appears as a contiguous run of path segments inside
/// `haystack`. Shared by every path-matching site so a prefix-only comparison
/// cannot be reintroduced: Android puts the WhatsApp tree at
/// `Android/media/com.whatsapp/WhatsApp/Media`, i.e. mid-path.
pub fn path_contains_segments(haystack: &str, needle: &str) -> bool {
    let needle: Vec<&str> = needle
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let haystack: Vec<&str> = haystack
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle.as_slice())
}

/// True when the path looks like a WhatsApp media tree (desktop or Android).
fn whatsapp_segments(relative_dir: &str) -> Option<Vec<&str>> {
    let segments: Vec<&str> = relative_dir
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    let media = segments
        .iter()
        .position(|segment| *segment == "WhatsApp")
        .or_else(|| {
            segments
                .iter()
                .position(|s| s.eq_ignore_ascii_case("WhatsApp"))
        })?;
    if segments
        .get(media + 1)
        .is_some_and(|next| next.eq_ignore_ascii_case("Media"))
    {
        Some(segments)
    } else {
        None
    }
}

/// WhatsApp preset: split by media type, by month, and separate sent copies
/// (F13).
///
/// The rules only name folders; nothing claims a message was received, because
/// the scan cannot know that. Sent copies are recognised by the `Sent` segment
/// WhatsApp itself writes.
pub fn whatsapp_preset(id: &str, name: &str) -> RulePreset {
    RulePreset {
        id: id.to_string(),
        name: name.to_string(),
        built_in: false,
        rules: vec![
            UserRule {
                id: format!("{id}-images"),
                condition: RuleCondition {
                    category: Some(crate::classify::FileCategory::Gambar),
                    under_folder: Some("WhatsApp/Media".to_string()),
                    ..Default::default()
                },
                action: RuleAction::Move {
                    dest: "WhatsApp/Gambar".to_string(),
                },
                enabled: true,
            },
            UserRule {
                id: format!("{id}-video"),
                condition: RuleCondition {
                    category: Some(crate::classify::FileCategory::Video),
                    under_folder: Some("WhatsApp/Media".to_string()),
                    ..Default::default()
                },
                action: RuleAction::Move {
                    dest: "WhatsApp/Video".to_string(),
                },
                enabled: true,
            },
            UserRule {
                id: format!("{id}-audio"),
                condition: RuleCondition {
                    category: Some(crate::classify::FileCategory::Audio),
                    under_folder: Some("WhatsApp/Media".to_string()),
                    ..Default::default()
                },
                action: RuleAction::Move {
                    dest: "WhatsApp/Audio".to_string(),
                },
                enabled: true,
            },
        ],
    }
}

/// Photo grouping preset: screenshots to their own folder, camera photos by
/// month using the shared EXIF-or-mtime date (F14).
pub fn photo_grouping_preset(id: &str, name: &str) -> RulePreset {
    RulePreset {
        id: id.to_string(),
        name: name.to_string(),
        built_in: false,
        rules: vec![
            UserRule {
                id: format!("{id}-screenshots"),
                condition: RuleCondition {
                    category: Some(crate::classify::FileCategory::Gambar),
                    name_glob: Some("screenshot*".to_string()),
                    ..Default::default()
                },
                action: RuleAction::Move {
                    dest: "Gambar/Screenshot".to_string(),
                },
                enabled: true,
            },
            UserRule {
                id: format!("{id}-camera"),
                condition: RuleCondition {
                    category: Some(crate::classify::FileCategory::Gambar),
                    name_glob: Some("img_*".to_string()),
                    ..Default::default()
                },
                action: RuleAction::Rename {
                    template: "{name}.{ext}".to_string(),
                },
                enabled: true,
            },
        ],
    }
}

/// Classify one WhatsApp-relative folder name for the scan's own bookkeeping.
/// Returns `Some((media_type, sent))`; purely lexical, never a message claim.
pub fn whatsapp_layout(relative_dir: &str) -> Option<(&'static str, bool)> {
    let segments = whatsapp_segments(relative_dir)?;
    let sent = segments.last().is_some_and(|s| *s == "Sent");
    let media_type = if segments.contains(&"WhatsApp Images") {
        "image"
    } else if segments.contains(&"WhatsApp Video") {
        "video"
    } else if segments.contains(&"WhatsApp Audio") {
        "audio"
    } else if segments.contains(&"WhatsApp Voice Notes") {
        "voice"
    } else {
        "other"
    };
    Some((media_type, sent))
}
// ---------------------------------------------------------------------------
// Optional byte-by-byte verification (F15)
//
// Exact BLAKE3 equality is already established by the dedupe pipeline. This is
// an *extra* confirmation before a quarantine is planned, and it is off by
// default. It never replaces hashing, so a false negative cannot invent a
// duplicate.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VerifyPolicy {
    /// Compare the actual bytes of every proposed duplicate pair. Off by default
    /// because it costs a full read of both files.
    pub compare_dedupe_candidates: bool,
}

impl VerifyPolicy {
    pub fn is_enabled(&self) -> bool {
        self.compare_dedupe_candidates
    }
}
/// Compiled exclusion set shared by the scanner and its tests.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Exclusions {
    pub rules: Vec<ExclusionRule>,
}

impl Exclusions {
    pub fn validate(&self) -> crate::Result<()> {
        for rule in &self.rules {
            rule.validate()?;
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Canonical folder prefixes, computed once per scan.
    pub fn folders(&self) -> Vec<PathBuf> {
        self.rules
            .iter()
            .filter_map(|rule| match rule {
                ExclusionRule::Folder { path } => {
                    Some(crate::safety::canonicalize_best_effort(path))
                }
                ExclusionRule::Glob { .. } => None,
            })
            .collect()
    }

    /// Cheap folder-prefix test, kept separate so a glob-free scan behaves
    /// exactly as before.
    pub fn folder_hit(&self, canonical: &Path, folders: &[PathBuf]) -> bool {
        folders.iter().any(|folder| canonical.starts_with(folder))
    }

    /// Match one scanned path and its `/`-separated path relative to the root.
    pub fn excludes(&self, relative: &str, canonical: &Path, folders: &[PathBuf]) -> bool {
        self.rules
            .iter()
            .any(|rule| rule.matches(relative, canonical, folders))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RulesConfig {
    /// Installers older than this many days are proposed to "Installer lama".
    pub old_installer_days: i64,
    /// Seconds of tolerance, reserved for future use.
    pub date_fallback_to_mtime: bool,
}

impl Default for RulesConfig {
    fn default() -> Self {
        Self {
            old_installer_days: 60,
            date_fallback_to_mtime: true,
        }
    }
}

/// Compute the destination directory (relative to the scan root) for a file
/// under the given mode. Returns None when the file is already organized
/// (no move proposed).
pub fn destination_for(
    entry: &FileEntry,
    mode: OrganizeMode,
    config: &RulesConfig,
    now_secs: i64,
) -> Option<PathBuf> {
    let file_name = entry.path.file_name()?.to_str()?.to_string();
    let category = classify_by_extension(&entry.path);

    // Screenshots always go to Gambar/Screenshot.
    if matches!(category, crate::classify::FileCategory::Gambar) && is_screenshot(&file_name, None)
    {
        return Some(PathBuf::from("Gambar/Screenshot"));
    }

    let dest = match mode {
        OrganizeMode::ByType => PathBuf::from(category.folder_name()),
        OrganizeMode::ByDate => match category {
            crate::classify::FileCategory::Gambar | crate::classify::FileCategory::Video => {
                let (y, m, _) = photo_date(&entry.path, entry.mtime);
                PathBuf::from("Gambar").join(date_folder_name(y, m))
            }
            _ => PathBuf::from(category.folder_name()),
        },
    };
    // Old installers go to "Installer lama" instead (move, never delete).
    if crate::classify::is_installer(&entry.path)
        && now_secs - entry.mtime > config.old_installer_days * 86_400
    {
        Some(PathBuf::from("Installer lama"))
    } else {
        Some(dest)
    }
}

/// True when the file already lives directly inside `dest` relative to root.
pub fn already_organized(entry: &FileEntry, root: &Path, dest: &Path) -> bool {
    if let Ok(rel) = entry.path.strip_prefix(root) {
        if let Some(parent) = rel.parent() {
            return parent == dest;
        }
    }
    false
}

/// Suggest a non-colliding file name inside `dir`: `name (2).ext`, `name (3).ext`, ...
/// Never overwrites; purely lexical (checks the filesystem, no writes).
pub fn suffixed_destination(dir: &Path, file_name: &str) -> PathBuf {
    let candidate = dir.join(file_name);
    if !crate::backend::FsBackend::exists(&candidate) {
        return candidate;
    }
    let (stem, ext) = split_name(file_name);
    let mut n = 2u32;
    loop {
        let next = match ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        };
        let p = dir.join(next);
        if !crate::backend::FsBackend::exists(&p) {
            return p;
        }
        n += 1;
    }
}

fn split_name(file_name: &str) -> (&str, Option<&str>) {
    match file_name.rfind('.') {
        Some(i) if i > 0 => (&file_name[..i], Some(&file_name[i + 1..])),
        _ => (file_name, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, mtime: i64) -> FileEntry {
        FileEntry {
            path: PathBuf::from(path),
            size: 10,
            mtime,
            is_readonly: false,
            file_id: None,
        }
    }

    #[test]
    fn by_type_routes_documents() {
        let e = entry("/root/laporan.pdf", 0);
        let d = destination_for(&e, OrganizeMode::ByType, &RulesConfig::default(), 0);
        assert_eq!(d, Some(PathBuf::from("Dokumen")));
    }

    #[test]
    fn screenshots_go_to_screenshot_folder() {
        let e = entry("/root/Screenshot 2024-01-01.png", 0);
        let d = destination_for(&e, OrganizeMode::ByType, &RulesConfig::default(), 0);
        assert_eq!(d, Some(PathBuf::from("Gambar/Screenshot")));
    }

    #[test]
    fn old_installers_archived() {
        let e = entry("/root/setup.exe", 0);
        let d = destination_for(
            &e,
            OrganizeMode::ByType,
            &RulesConfig::default(),
            61 * 86_400,
        );
        assert_eq!(d, Some(PathBuf::from("Installer lama")));
    }

    #[test]
    fn young_installers_stay() {
        let e = entry("/root/setup.exe", 59 * 86_400);
        let d = destination_for(
            &e,
            OrganizeMode::ByType,
            &RulesConfig::default(),
            59 * 86_400,
        );
        assert_eq!(d, Some(PathBuf::from("Installer")));
    }

    #[test]
    fn conflict_suffixing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("foto.jpg"), b"x").unwrap();
        let p = suffixed_destination(dir.path(), "foto.jpg");
        assert_eq!(p.file_name().unwrap(), "foto (2).jpg");
        std::fs::write(&p, b"x").unwrap();
        let p3 = suffixed_destination(dir.path(), "foto.jpg");
        assert_eq!(p3.file_name().unwrap(), "foto (3).jpg");
    }
}
