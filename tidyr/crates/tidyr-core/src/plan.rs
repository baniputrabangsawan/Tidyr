//! Plan: typed actions with per-action toggle, summary, and before/after preview.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::classify::format_bytes_id;
use crate::dedupe::DuplicateGroup;
use crate::keeper::{self, KeeperConfig};
use crate::rules::{self, LargeOldReviewConfig, OrganizeMode, RulesConfig};
use crate::scan::FileEntry;
use crate::{Error, Result};

/// Category shown as a tab in the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Duplikat,
    Rapikan,
    Installer,
    FolderKosong,
    /// Actions produced by the user's declarative rules (F8).
    Rules,
    /// Bulk-rename actions the user previewed and accepted (F10).
    Rename,
    /// Allowlisted junk headed for quarantine (F11).
    Junk,
    /// Suggest-only review entries for large or old files (F2). Deliberately
    /// separate from `Rapikan` so "enable all Rapikan" can never turn a
    /// suggestion into an executable removal, and the UI can show review as
    /// its own tab.
    Tinjauan,
    /// Opt-in ZIP proposals; originals remain under quarantine retention.
    Archive,
}

impl Category {
    pub fn label_id(self) -> &'static str {
        match self {
            Category::Duplikat => "Duplikat",
            Category::Rapikan => "Rapikan",
            Category::Installer => "Installer lama",
            Category::FolderKosong => "Folder kosong",
            Category::Rules => "Aturan Anda",
            Category::Rename => "Ganti nama",
            Category::Junk => "Sampah",
            Category::Tinjauan => "Tinjauan besar/lama",
            Category::Archive => "Arsip ZIP",
        }
    }
}

/// Folder that receives a file the user explicitly approves from the large/old
/// review tab. Approving a suggestion is a reversible move, never a
/// quarantine: a unique file stays inside the user's tree.
pub const REVIEW_FOLDER: &str = "Tinjauan";

/// One proposed filesystem change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    Archive {
        from: PathBuf,
        to: PathBuf,
    },
    Move {
        from: PathBuf,
        to: PathBuf,
    },
    Quarantine {
        path: PathBuf,
        reason: String,
    },
    QuarantineEmptyDir {
        path: PathBuf,
        reason: String,
    },
    /// Historical journal compatibility only; never emitted by new plans.
    DeleteEmptyDir {
        path: PathBuf,
    },
    Rename {
        from: PathBuf,
        to: PathBuf,
    },
    /// Android only: move one media item to the system Trash via
    /// `MediaStore.createTrashRequest` (docs/ANDROID.md D1). `source` is the
    /// typed identity (URI + media id); `display` is the human-readable
    /// relative path shown in the UI and journal. There is deliberately NO
    /// `DeleteMedia` variant: permanent deletion never enters the plan.
    TrashMedia {
        source: crate::source::SourceId,
        display: String,
        reason: String,
    },
}

impl Action {
    /// A media identity must never masquerade as an empty filesystem path.
    pub fn target_path(&self) -> Option<&Path> {
        match self {
            Action::Move { from, .. }
            | Action::Rename { from, .. }
            | Action::Archive { from, .. } => Some(from),
            Action::Quarantine { path, .. }
            | Action::QuarantineEmptyDir { path, .. }
            | Action::DeleteEmptyDir { path } => Some(path),
            Action::TrashMedia { .. } => None,
        }
    }

    /// Display identity for UI and journaling (path when there is one).
    pub fn display_target(&self) -> String {
        match self {
            Action::Move { from, .. }
            | Action::Rename { from, .. }
            | Action::Archive { from, .. } => from.display().to_string(),
            Action::Quarantine { path, .. }
            | Action::QuarantineEmptyDir { path, .. }
            | Action::DeleteEmptyDir { path } => path.display().to_string(),
            Action::TrashMedia { display, .. } => display.clone(),
        }
    }
}

/// A plan action with UI metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanAction {
    pub id: String,
    pub action: Action,
    pub category: Category,
    /// Human-readable Indonesian reason.
    pub reason: String,
    pub bytes_affected: u64,
    pub enabled: bool,
    /// For duplicate groups: which group this belongs to (for group toggles).
    pub group_id: Option<String>,
}

/// Duplicate group info carried in the plan for the group view.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanDupGroup {
    pub id: String,
    pub hash: String,
    pub files: Vec<FileEntry>,
    /// Index of the recommended keeper into `files`.
    pub keeper: usize,
    pub reason: String,
    pub reclaimable_bytes: u64,
}

/// Summary numbers for the summary card.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlanSummary {
    pub files_found: usize,
    pub duplicate_files: usize,
    pub duplicate_groups: usize,
    pub bytes_reclaimable: u64,
    pub photos_to_move: usize,
    pub installers_archived: usize,
    pub empty_dirs: usize,
    #[serde(default)]
    pub empty_files: usize,
    pub total_actions: usize,
    pub enabled_actions: usize,
    /// Actions produced by the user's declarative rules (F8).
    #[serde(default)]
    pub rule_actions: usize,
    /// Bulk-rename actions (F10).
    #[serde(default)]
    pub renamed: usize,
    /// Allowlisted junk headed for quarantine (F11).
    #[serde(default)]
    pub junk: usize,
    /// Disabled large/old review suggestions (never enabled by the planner).
    #[serde(default)]
    pub suggestions: usize,
    /// Total bytes covered by those suggestions.
    #[serde(default)]
    pub suggestions_bytes: u64,
    /// Eligible source files, not an estimate of compression savings.
    #[serde(default)]
    pub zip_archives: usize,
    #[serde(default)]
    pub archive_bytes: u64,
}

impl PlanSummary {
    /// Plain-Indonesian one-liner for the summary card.
    pub fn sentence_id(&self) -> String {
        format!(
            "{} file ditemukan. {} duplikat (hemat {}), {} foto dipindah ke folder per bulan, {} installer lama diarsipkan. {} usulan ZIP ({} sumber, bukan estimasi penghematan).",
            self.files_found,
            self.duplicate_files,
            format_bytes_id(self.bytes_reclaimable),
            self.photos_to_move,
            self.installers_archived,
            self.zip_archives,
            format_bytes_id(self.archive_bytes),
        )
    }
}

/// Scan-reviewed metadata, plus the full hash already established for duplicate
/// candidates. Unique files are hashed only immediately before approved mutation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileSnapshot {
    pub size: u64,
    pub mtime: i64,
    pub hash: Option<String>,
}

/// Stable directory identity and count of original direct children proven to
/// have selected removal actions before this directory's quarantine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectorySnapshot {
    pub identity: String,
    pub child_count: usize,
}

/// A complete, approvable plan. Dry-run by construction: building it only
/// reads the filesystem (plus the hash cache).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Plan {
    /// Display/preview root: the first reviewed folder, or the common ancestor
    /// of every reviewed folder. Actions may live under any of `roots`.
    pub root: PathBuf,
    /// Every folder this plan was reviewed against (F4). `serde(default)` keeps
    /// older persisted plans readable.
    #[serde(default)]
    pub roots: Vec<PathBuf>,
    pub actions: Vec<PlanAction>,
    pub dup_groups: Vec<PlanDupGroup>,
    pub summary: PlanSummary,
    #[serde(default)]
    pub fingerprints: BTreeMap<PathBuf, FileSnapshot>,
    #[serde(default)]
    pub file_ids: BTreeMap<PathBuf, String>,
    #[serde(default)]
    pub directory_snapshots: BTreeMap<PathBuf, DirectorySnapshot>,
}

impl Plan {
    pub fn enabled_actions(&self) -> impl Iterator<Item = &PlanAction> {
        self.actions.iter().filter(|a| a.enabled)
    }

    pub fn set_enabled(&mut self, id: &str, enabled: bool) {
        if let Some(a) = self.actions.iter_mut().find(|a| a.id == id) {
            a.enabled = enabled;
        }
        self.refresh_summary_counts();
    }

    pub fn set_all_enabled(&mut self, category: Option<Category>, enabled: bool) {
        for a in self.actions.iter_mut() {
            if category.map(|c| c == a.category).unwrap_or(true) {
                a.enabled = enabled;
            }
        }
        self.refresh_summary_counts();
    }

    /// Change the keeper for a duplicate group (one click in the UI).
    /// Rebuilds that group's quarantine actions, keeping the invariant.
    pub fn set_keeper(&mut self, group_id: &str, keeper: usize) -> Result<()> {
        let g = self
            .dup_groups
            .iter_mut()
            .find(|g| g.id == group_id)
            .ok_or(Error::EmptyKeeper)?;
        if keeper >= g.files.len() || g.files.is_empty() {
            return Err(Error::EmptyKeeper);
        }
        g.keeper = keeper;
        g.reason = keeper::reason_for(&g.files[keeper]);
        // Drop old quarantine actions for this group, add fresh ones.
        self.actions.retain(|a| {
            a.group_id.as_deref() != Some(group_id)
                && !g.files.iter().enumerate().any(|(index, file)| {
                    index != keeper && a.action.target_path() == Some(file.path.as_path())
                })
        });
        let mut n = 0usize;
        for (i, f) in g.files.iter().enumerate() {
            if i == keeper {
                continue;
            }
            n += 1;
            self.actions
                .push(duplicate_action(group_id, n, f, &g.files[keeper]));
        }
        self.refresh_summary_counts();
        Ok(())
    }

    fn refresh_summary_counts(&mut self) {
        self.summary.enabled_actions = self.actions.iter().filter(|a| a.enabled).count();
        self.summary.total_actions = self.actions.len();
        self.summary.zip_archives = self
            .actions
            .iter()
            .filter(|a| matches!(a.action, Action::Archive { .. }))
            .count();
        self.summary.archive_bytes = self
            .actions
            .iter()
            .filter(|a| matches!(a.action, Action::Archive { .. }))
            .fold(0u64, |bytes, a| bytes.saturating_add(a.bytes_affected));
    }
}

/// Build a plan from a scan: duplicates + organization + empty dirs.
///
/// `dirs` is every directory the scan traversed under `root`; it is what lets
/// the plan propose removing folders that were already empty before the run,
/// not only the ones left empty by moving files out.
#[allow(clippy::too_many_arguments)]
pub fn build_plan(
    root: &Path,
    files: &[FileEntry],
    empty_files: &[PathBuf],
    dirs: &[PathBuf],
    groups: &[DuplicateGroup],
    mode: OrganizeMode,
    rules: &RulesConfig,
    keeper_config: &KeeperConfig,
    now_secs: i64,
) -> Result<Plan> {
    build_plan_with_review(
        root,
        files,
        empty_files,
        dirs,
        groups,
        mode,
        rules,
        keeper_config,
        &LargeOldReviewConfig::default(),
        now_secs,
    )
}

/// Same as [`build_plan`], with an explicit large/old review policy.
///
/// The policy only adds `Category::Tinjauan` actions that start disabled, so
/// enabling it can never start a mutation by itself. A file already covered by
/// an executable action is never suggested twice.
#[allow(clippy::too_many_arguments)]
pub fn build_plan_with_review(
    root: &Path,
    files: &[FileEntry],
    empty_files: &[PathBuf],
    dirs: &[PathBuf],
    groups: &[DuplicateGroup],
    mode: OrganizeMode,
    rules: &RulesConfig,
    keeper_config: &KeeperConfig,
    review: &LargeOldReviewConfig,
    now_secs: i64,
) -> Result<Plan> {
    review.validate()?;
    let mut plan = Plan {
        root: root.to_path_buf(),
        ..Default::default()
    };
    for file in files {
        // Planning does not read file contents: dedupe owns candidate hashing.
        plan.fingerprints.insert(
            file.path.clone(),
            FileSnapshot {
                size: file.size,
                mtime: file.mtime,
                hash: None,
            },
        );
        if let Some(id) = file
            .file_id
            .clone()
            .or(crate::backend::FsBackend::stable_identity(&file.path)
                .ok()
                .flatten())
        {
            plan.file_ids.insert(file.path.clone(), id);
        }
    }

    // Duplicate groups -> quarantine actions for non-keepers.
    let mut keepers = Vec::with_capacity(groups.len());
    for (gi, g) in groups.iter().enumerate() {
        for file in &g.files {
            if let Some(snapshot) = plan.fingerprints.get_mut(&file.path) {
                if snapshot.size == file.size && snapshot.mtime == file.mtime {
                    snapshot.hash = Some(g.hash.clone());
                }
            }
        }
        let (keeper, reason) = keeper::recommend(g, keeper_config, now_secs)?;
        keepers.push(keeper);
        let gid = format!("dup-{gi}");
        plan.dup_groups.push(PlanDupGroup {
            id: gid.clone(),
            hash: g.hash.clone(),
            files: g.files.clone(),
            keeper,
            reason,
            reclaimable_bytes: g.reclaimable_bytes,
        });
        let mut n = 0usize;
        for (i, f) in g.files.iter().enumerate() {
            if i == keeper {
                continue;
            }
            // Hardlink sets free no space: skip proposing them.
            if g.is_hardlink_set {
                continue;
            }
            n += 1;
            plan.actions
                .push(duplicate_action(&gid, n, f, &g.files[keeper]));
        }
    }
    keeper::validate_keepers(groups, &keepers)?;

    // Organization moves. Skip files already covered by quarantine actions

    for (ordinal, path) in empty_files.iter().enumerate() {
        let entry = crate::backend::FileBackend::metadata(
            &crate::backend::FsBackend,
            &crate::source::SourceId::from(path.clone()),
        )?;
        if entry.kind != crate::backend::EntryKind::File || entry.file.size != 0 {
            return Err(Error::ChangedSinceScan(path.clone()));
        }
        plan.fingerprints.insert(
            path.clone(),
            FileSnapshot {
                size: 0,
                mtime: entry.file.mtime,
                hash: Some(blake3::hash(&[]).to_hex().to_string()),
            },
        );
        if let Some(id) = crate::backend::FsBackend::stable_identity(path)? {
            plan.file_ids.insert(path.clone(), id);
        }
        plan.actions.push(empty_file_action(path, ordinal + 1));
    }
    // and files already in place.
    let quarantined: BTreeSet<PathBuf> = plan
        .actions
        .iter()
        .filter_map(|a| match &a.action {
            Action::Quarantine { path, .. } => Some(path.clone()),
            _ => None,
        })
        .collect();
    // Large/old review (F2): built before organization so an explicit review
    // prompt outranks a cosmetic move, and always disabled so nothing can be
    // applied without the user enabling it. Quarantine-backed intentions above
    // (duplicates, empty files) always win.
    let review_dir = root.join(REVIEW_FOLDER);
    let mut suggested = 0usize;
    let mut suggested_bytes = 0u64;
    let mut suggested_paths: BTreeSet<PathBuf> = BTreeSet::new();
    for f in files {
        let Some(reason) = review.reason_for(f, now_secs) else {
            continue;
        };
        if quarantined.contains(&f.path)
            || suggested_paths.contains(&f.path)
            || f.path.parent() == Some(review_dir.as_path())
        {
            continue;
        }
        let Some(name) = f.path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        suggested += 1;
        suggested_bytes = suggested_bytes.saturating_add(f.size);
        suggested_paths.insert(f.path.clone());
        plan.actions.push(PlanAction {
            id: format!("review-{suggested}"),
            action: Action::Move {
                from: f.path.clone(),
                to: review_dir.join(name),
            },
            category: Category::Tinjauan,
            reason,
            bytes_affected: f.size,
            enabled: false,
            group_id: None,
        });
    }
    let mut move_n = 0usize;
    for f in files {
        if quarantined.contains(&f.path) || suggested_paths.contains(&f.path) {
            continue;
        }
        if let Some(action) = organization_action(root, f, mode, rules, now_secs, move_n + 1) {
            move_n += 1;
            plan.actions.push(action);
        }
    }

    // Empty dirs: any dir under root left without files after enabled moves.
    let moved_or_quarantined: BTreeSet<&Path> = plan
        .enabled_actions()
        .filter_map(|a| match &a.action {
            Action::Move { from, .. }
            | Action::Rename { from, .. }
            | Action::Archive { from, .. } => Some(from.as_path()),
            Action::Quarantine { path, .. } => Some(path.as_path()),
            _ => None,
        })
        .collect();

    let mut dirs_with_remaining_files: BTreeSet<PathBuf> = BTreeSet::new();
    for f in files {
        if !moved_or_quarantined.contains(f.path.as_path()) {
            let mut p = f.path.as_path();
            while let Some(parent) = p.parent() {
                if parent == root || !parent.starts_with(root) {
                    break;
                }
                dirs_with_remaining_files.insert(parent.to_path_buf());
                p = parent;
            }
        }
    }

    let mut dest_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    for a in &plan.actions {
        if let Action::Move { to, .. } | Action::Rename { to, .. } | Action::Archive { to, .. } =
            &a.action
        {
            let mut p = to.as_path();
            while let Some(parent) = p.parent() {
                if parent == root || !parent.starts_with(root) {
                    break;
                }
                dest_dirs.insert(parent.to_path_buf());
                p = parent;
            }
        }
    }

    // Candidate dirs: parents of scanned files (which may become empty once
    // their files move out) plus every dir the scan actually visited, so
    // folders that were already empty are offered for cleanup too.
    let mut all_source_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    for f in files {
        let mut p = f.path.as_path();
        while let Some(parent) = p.parent() {
            if parent == root || !parent.starts_with(root) {
                break;
            }
            all_source_dirs.insert(parent.to_path_buf());
            p = parent;
        }
    }
    for d in dirs {
        if d != root && d.starts_with(root) {
            all_source_dirs.insert(d.clone());
        }
    }

    let mut empty_dirs: Vec<PathBuf> = all_source_dirs
        .into_iter()
        .filter(|d| !dirs_with_remaining_files.contains(d) && !dest_dirs.contains(d))
        .collect();
    empty_dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for (idx, dir) in empty_dirs.into_iter().enumerate() {
        let Some(identity) = crate::backend::FsBackend::stable_identity(&dir)? else {
            continue;
        };
        let cancel = crate::scan::CancelFlag::new();
        let mut child_count = 0;
        let mut approved = true;
        for child in crate::backend::FsBackend::list_directory(&dir, &cancel)? {
            let child = child?.file.path;
            child_count += 1;
            if !plan
                .actions
                .iter()
                .any(|a| a.enabled && a.action.target_path() == Some(child.as_path()))
            {
                approved = false;
                break;
            }
        }
        if !approved {
            continue;
        }
        plan.directory_snapshots.insert(
            dir.clone(),
            DirectorySnapshot {
                identity,
                child_count,
            },
        );
        plan.actions.push(PlanAction {
            id: format!("rmdir-{}", idx + 1),
            action: Action::QuarantineEmptyDir {
                path: dir,
                reason: "Folder kosong, disimpan di karantina".into(),
            },
            category: Category::FolderKosong,
            reason: "Folder kosong, disimpan di karantina".to_string(),
            bytes_affected: 0,
            enabled: true,
            group_id: None,
        });
    }

    plan.summary = PlanSummary {
        files_found: files.len(),
        duplicate_files: plan
            .actions
            .iter()
            .filter(|a| a.category == Category::Duplikat)
            .count(),
        duplicate_groups: groups.len(),
        bytes_reclaimable: groups.iter().map(|g| g.reclaimable_bytes).sum(),
        photos_to_move: plan
            .actions
            .iter()
            .filter(|a| {
                a.category == Category::Rapikan
                    && matches!(&a.action, Action::Move { to, .. } if to.to_string_lossy().contains("Gambar"))
            })
            .count(),
        installers_archived: plan
            .actions
            .iter()
            .filter(|a| a.category == Category::Installer)
            .count(),
        rule_actions: 0,
        renamed: 0,
        junk: 0,
        empty_dirs: plan.directory_snapshots.len(),
        empty_files: empty_files.len(),
        total_actions: plan.actions.len(),
        enabled_actions: plan.actions.iter().filter(|a| a.enabled).count(),
        suggestions: suggested,
        suggestions_bytes: suggested_bytes,
        zip_archives: 0,
        archive_bytes: 0,
    };
    Ok(plan)
}

/// Shared policy used by both the in-memory test helper and paged catalog.
pub(crate) fn duplicate_action(
    group_id: &str,
    ordinal: usize,
    file: &FileEntry,
    keeper: &FileEntry,
) -> PlanAction {
    PlanAction {
        id: format!("{group_id}-q{ordinal}"),
        action: Action::Quarantine {
            path: file.path.clone(),
            reason: format!("Duplikat dari {}", keeper.path.display()),
        },
        category: Category::Duplikat,
        reason: format!("File kembar; yang dipertahankan: {}", keeper.path.display()),
        bytes_affected: file.size,
        enabled: true,
        group_id: Some(group_id.to_string()),
    }
}

pub(crate) fn empty_file_action(path: &Path, ordinal: usize) -> PlanAction {
    let reason = "File kosong (0 byte), disimpan di karantina".to_string();
    PlanAction {
        id: format!("empty-file-{ordinal}"),
        action: Action::Quarantine {
            path: path.to_path_buf(),
            reason: reason.clone(),
        },
        category: Category::FolderKosong,
        reason,
        bytes_affected: 0,
        enabled: true,
        // Empty files carry a group id so the executor applies the same
        // "never remove the last reviewed copy" protection.
        group_id: Some(format!("empty-{ordinal}")),
    }
}

pub(crate) fn organization_action(
    root: &Path,
    file: &FileEntry,
    mode: OrganizeMode,
    config: &RulesConfig,
    now: i64,
    ordinal: usize,
) -> Option<PlanAction> {
    // Files the user already filed under the review folder are sorted on
    // purpose; reorganizing them would fight the review decision.
    if file.path.parent() == Some(root.join(REVIEW_FOLDER).as_path()) {
        return None;
    }
    let dest_dir = rules::destination_for(file, mode, config, now)?;
    let name = file.path.file_name()?.to_str()?;
    let to = root.join(&dest_dir).join(name);
    if to == file.path {
        return None;
    }
    let category =
        if crate::classify::is_installer(&file.path) && dest_dir == Path::new("Installer lama") {
            Category::Installer
        } else {
            Category::Rapikan
        };
    Some(PlanAction {
        id: format!("move-{ordinal}"),
        action: Action::Move {
            from: file.path.clone(),
            to,
        },
        category,
        reason: if category == Category::Installer {
            "Installer lama, diarsipkan (tidak dihapus)".to_string()
        } else {
            format!("Dirapikan ke folder {}", dest_dir.display())
        },
        bytes_affected: file.size,
        enabled: true,
        group_id: None,
    })
}

/// Before/after preview tree: maps each directory to (before_count, after_count).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PreviewTree {
    pub root: PathBuf,
    pub dirs: BTreeMap<PathBuf, DirPreview>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DirPreview {
    pub files_before: u64,
    pub files_after: u64,
    pub changed: bool,
}

/// Build the before/after preview from the current file list + enabled actions.
///
/// `files_before` counts the files that currently sit directly in each
/// directory (not recursively: this is a per-folder view). `files_after` is
/// that count after simulating every enabled action, so removing a file
/// decrements exactly one directory and moving it increments exactly one.
/// Only directories inside `root` are reported; root's own file count is
/// included so the user can see the folder as a whole.
pub fn preview_tree(root: &Path, files: &[FileEntry], plan: &Plan) -> PreviewTree {
    let mut dirs: BTreeMap<PathBuf, DirPreview> = BTreeMap::new();
    for path in plan.directory_snapshots.keys() {
        dirs.entry(path.clone()).or_default();
    }

    // Every file currently present contributes one to its own directory.
    let mut counts: BTreeMap<PathBuf, u64> = BTreeMap::new();
    for f in files {
        if let Some(parent) = f.path.parent() {
            *counts.entry(parent.to_path_buf()).or_default() += 1;
        }
    }

    for path in plan
        .fingerprints
        .keys()
        .filter(|path| !files.iter().any(|file| &file.path == *path))
    {
        if let Some(parent) = path.parent() {
            *counts.entry(parent.to_path_buf()).or_default() += 1;
        }
    }
    // Simulate enabled actions over a working copy of those counts.
    let mut after = counts.clone();
    for a in plan.enabled_actions() {
        match &a.action {
            Action::Move { from, to }
            | Action::Rename { from, to }
            | Action::Archive { from, to } => {
                if let Some(p) = from.parent() {
                    if let Some(c) = after.get_mut(p) {
                        *c = c.saturating_sub(1);
                    }
                }
                if let Some(p) = to.parent() {
                    *after.entry(p.to_path_buf()).or_default() += 1;
                }
            }
            Action::Quarantine { path, .. } => {
                if let Some(p) = path.parent() {
                    if let Some(c) = after.get_mut(p) {
                        *c = c.saturating_sub(1);
                    }
                }
            }
            // Removing an empty directory does not change any file count.
            Action::DeleteEmptyDir { .. } | Action::QuarantineEmptyDir { .. } => {}
            // Trashed media leaves its folder; it does not reappear inside
            // the plan root, so only the source directory decrements. The
            // display string is the review identity used to locate the
            // folder for preview purposes only.
            Action::TrashMedia { display, .. } => {
                if let Some(parent) = Path::new(display).parent() {
                    if let Some(c) = after.get_mut(parent) {
                        *c = c.saturating_sub(1);
                    }
                }
            }
        }
    }

    // Report every directory that existed before or gains files afterwards.
    for (dir, before) in &counts {
        let after_count = after.get(dir).copied().unwrap_or(0);
        dirs.insert(
            dir.clone(),
            DirPreview {
                files_before: *before,
                files_after: after_count,
                changed: *before != after_count,
            },
        );
    }
    for (dir, after_count) in &after {
        if !counts.contains_key(dir) && *after_count > 0 {
            dirs.insert(
                dir.clone(),
                DirPreview {
                    files_before: 0,
                    files_after: *after_count,
                    changed: true,
                },
            );
        }
    }

    // Keep the map scoped to the plan root (plus the root itself).
    dirs.retain(|d, _| {
        d == root || d.starts_with(root) || plan.roots.iter().any(|scope| d.starts_with(scope))
    });

    PreviewTree {
        root: root.to_path_buf(),
        dirs,
    }
}

/// Large destructive batches need explicit confirmation:
/// > 50 quarantine actions or > 1 GB affected.
pub fn needs_confirmation(plan: &Plan) -> bool {
    let mut quarantines = 0usize;
    let mut bytes = 0u64;
    for action in plan.enabled_actions() {
        if matches!(
            action.action,
            Action::Quarantine { .. } | Action::QuarantineEmptyDir { .. } | Action::Archive { .. }
        ) {
            quarantines += 1;
        }
        let recorded = action
            .action
            .target_path()
            .and_then(|path| plan.fingerprints.get(path))
            .map(|snapshot| snapshot.size)
            .unwrap_or(0);
        bytes = bytes.saturating_add(action.bytes_affected.max(recorded));
    }
    batch_needs_confirmation(quarantines, bytes)
}

pub fn batch_needs_confirmation(quarantines: usize, affected_bytes: u64) -> bool {
    quarantines > 50 || affected_bytes > 1024 * 1024 * 1024
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dedupe::fixture_entry;
    use std::fs;

    fn now() -> i64 {
        1_700_000_000
    }

    #[test]
    fn summary_sentence_is_indonesian() {
        let s = PlanSummary {
            files_found: 1240,
            duplicate_files: 85,
            bytes_reclaimable: 2_100_000_000,
            photos_to_move: 310,
            installers_archived: 40,
            ..Default::default()
        };
        let t = s.sentence_id();
        assert!(t.contains("file ditemukan"));
        assert!(t.contains("diarsipkan"));
    }

    #[test]
    fn build_plan_matches_ground_truth() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.pdf"), b"doc-content-12345").unwrap();
        fs::write(root.join("foto.jpg"), b"photo-bytes-1234567").unwrap();
        fs::write(root.join("setup.exe"), b"installer-payload!!").unwrap();
        let files = vec![
            FileEntry {
                path: root.join("a.pdf"),
                size: 15,
                mtime: now(),
                is_readonly: false,
                file_id: None,
            },
            FileEntry {
                path: root.join("foto.jpg"),
                size: 17,
                mtime: now(),
                is_readonly: false,
                file_id: None,
            },
            FileEntry {
                path: root.join("setup.exe"),
                size: 19,
                mtime: 0, // very old -> archived
                is_readonly: false,
                file_id: None,
            },
        ];
        let plan = build_plan(
            root,
            &files,
            &[],
            &[],
            &[],
            OrganizeMode::ByType,
            &RulesConfig::default(),
            &KeeperConfig::default(),
            now(),
        )
        .unwrap();
        assert_eq!(plan.summary.files_found, 3);
        assert_eq!(plan.summary.installers_archived, 1);
        assert_eq!(plan.actions.len(), 3);
    }

    #[test]
    fn empty_dirs_proposes_rmdir_when_files_moved_away() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let sub = root.join("OldSubfolder");
        fs::create_dir_all(&sub).unwrap();
        let f = sub.join("doc.pdf");
        fs::write(&f, b"hello").unwrap();
        let files = vec![FileEntry {
            path: f,
            size: 5,
            mtime: now(),
            is_readonly: false,
            file_id: None,
        }];
        let plan = build_plan(
            root,
            &files,
            &[],
            &[],
            &[],
            OrganizeMode::ByType,
            &RulesConfig::default(),
            &KeeperConfig::default(),
            now(),
        )
        .unwrap();
        // 1 move action + 1 rmdir action for OldSubfolder
        assert_eq!(plan.summary.empty_dirs, 1);
        let rmdir_action = plan
            .actions
            .iter()
            .find(|a| a.category == Category::FolderKosong);
        assert!(rmdir_action.is_some());
        let action = &rmdir_action.unwrap().action;
        assert!(
            matches!(action, Action::QuarantineEmptyDir { path, .. } if *path == sub),
            "empty folders are quarantined, never removed: {action:?}"
        );
    }

    #[test]
    fn already_empty_dirs_are_proposed_for_cleanup() {
        // Regression: a folder that was empty BEFORE the scan must still be
        // offered for removal. Previously only parents of moved files were
        // considered, so a purely empty folder was invisible to the plan.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let empty = root.join("a").join("b").join("c");
        fs::create_dir_all(&empty).unwrap();
        let dirs = vec![root.join("a"), root.join("a/b"), root.join("a/b/c")];
        let plan = build_plan(
            root,
            &[],
            &[],
            &dirs,
            &[],
            OrganizeMode::ByType,
            &RulesConfig::default(),
            &KeeperConfig::default(),
            now(),
        )
        .unwrap();
        assert_eq!(plan.summary.empty_dirs, 3);
        // Deepest first, so removal never fails on a non-empty parent.
        let proposed: Vec<PathBuf> = plan
            .actions
            .iter()
            .filter_map(|a| match &a.action {
                Action::QuarantineEmptyDir { path, .. } => Some(path.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            proposed,
            vec![root.join("a/b/c"), root.join("a/b"), root.join("a")]
        );
    }

    #[test]
    fn set_keeper_rebuilds_group_actions() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("x1.txt"), b"12345678901234567890").unwrap();
        fs::write(dir.path().join("x2.txt"), b"12345678901234567890").unwrap();
        let files = vec![
            fixture_entry(dir.path().join("x1.txt"), 20),
            fixture_entry(dir.path().join("x2.txt"), 20),
        ];
        let groups = crate::dedupe::find_duplicates(&files, None);
        assert_eq!(groups.len(), 1);
        let mut plan = build_plan(
            dir.path(),
            &files,
            &[],
            &[],
            &groups,
            OrganizeMode::ByType,
            &RulesConfig::default(),
            &KeeperConfig::default(),
            now(),
        )
        .unwrap();
        let gid = plan.dup_groups[0].id.clone();
        let first_keeper = plan.dup_groups[0].keeper;
        plan.set_keeper(&gid, 1 - first_keeper).unwrap();
        assert_eq!(plan.dup_groups[0].keeper, 1 - first_keeper);
        // Still exactly one quarantine action for the 2-file group.
        let qs: Vec<_> = plan
            .actions
            .iter()
            .filter(|a| a.group_id.as_deref() == Some(gid.as_str()))
            .collect();
        assert_eq!(qs.len(), 1);
    }

    fn mk_action(id: &str, action: Action, category: Category) -> PlanAction {
        PlanAction {
            id: id.to_string(),
            action,
            category,
            reason: String::new(),
            bytes_affected: 0,
            enabled: true,
            group_id: None,
        }
    }

    #[test]
    fn preview_tree_counts_before_and_after_per_directory() {
        // Regression: the previous implementation dropped untouched folders to
        // zero, so a folder with one unplanned file previewed as "1 -> 0".
        let root = Path::new("/root");
        let files = vec![
            fixture_entry(PathBuf::from("/root/Downloads/a.pdf"), 10),
            fixture_entry(PathBuf::from("/root/Downloads/b.pdf"), 10),
            fixture_entry(PathBuf::from("/root/Desktop/c.jpg"), 20),
        ];
        let plan = Plan {
            root: root.to_path_buf(),
            actions: vec![
                mk_action(
                    "m1",
                    Action::Move {
                        from: PathBuf::from("/root/Downloads/a.pdf"),
                        to: PathBuf::from("/root/Dokumen/a.pdf"),
                    },
                    Category::Rapikan,
                ),
                mk_action(
                    "m2",
                    Action::Move {
                        from: PathBuf::from("/root/Downloads/b.pdf"),
                        to: PathBuf::from("/root/Dokumen/b.pdf"),
                    },
                    Category::Rapikan,
                ),
            ],
            ..Default::default()
        };

        let tree = preview_tree(root, &files, &plan);
        let dl = &tree.dirs[Path::new("/root/Downloads")];
        assert_eq!((dl.files_before, dl.files_after), (2, 0));
        assert!(dl.changed);

        let dok = &tree.dirs[Path::new("/root/Dokumen")];
        assert_eq!((dok.files_before, dok.files_after), (0, 2));
        assert!(dok.changed);

        // Untouched folder must be unchanged, not emptied.
        let desk = &tree.dirs[Path::new("/root/Desktop")];
        assert_eq!((desk.files_before, desk.files_after), (1, 1));
        assert!(
            !desk.changed,
            "a folder with no planned action is unchanged"
        );
    }

    #[test]
    fn preview_tree_honours_quarantine_and_disabled_actions() {
        let root = Path::new("/root");
        let files = vec![
            fixture_entry(PathBuf::from("/root/Downloads/keep.pdf"), 10),
            fixture_entry(PathBuf::from("/root/Downloads/dup.pdf"), 10),
        ];
        let mut quarantine = mk_action(
            "q1",
            Action::Quarantine {
                path: PathBuf::from("/root/Downloads/dup.pdf"),
                reason: String::new(),
            },
            Category::Duplikat,
        );
        let plan = Plan {
            root: root.to_path_buf(),
            actions: vec![quarantine.clone()],
            ..Default::default()
        };
        let tree = preview_tree(root, &files, &plan);
        let dl = &tree.dirs[Path::new("/root/Downloads")];
        assert_eq!((dl.files_before, dl.files_after), (2, 1));

        // A disabled action must not change the preview.
        quarantine.enabled = false;
        let plan_off = Plan {
            root: root.to_path_buf(),
            actions: vec![quarantine],
            ..Default::default()
        };
        let tree_off = preview_tree(root, &files, &plan_off);
        let dl_off = &tree_off.dirs[Path::new("/root/Downloads")];
        assert_eq!((dl_off.files_before, dl_off.files_after), (2, 2));
        assert!(!dl_off.changed);
    }

    #[test]
    fn confirmation_threshold() {
        let mut plan = Plan::default();
        for i in 0..51 {
            plan.actions.push(PlanAction {
                id: format!("q{i}"),
                action: Action::Quarantine {
                    path: PathBuf::from(format!("/x/{i}")),
                    reason: String::new(),
                },
                category: Category::Duplikat,
                reason: String::new(),
                bytes_affected: 1,
                enabled: true,
                group_id: None,
            });
        }
        assert!(needs_confirmation(&plan));
    }
}
