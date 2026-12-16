// Typed wrappers for Tauri commands. Mirrors tidyr-core types serialized
// with serde (snake_case variants, tagged Action unions).

import { invoke } from "@tauri-apps/api/core";

export type Category = "duplikat" | "rapikan" | "installer" | "folder_kosong" | "archive";

export type SourceId =
  | { kind: "path"; path: string }
  | { kind: "media_store"; uri: string; media_id: number }
  | { kind: "saf"; uri: string; tree_uri: string };

export type Action =
  | { kind: "move"; from: string; to: string }
  | { kind: "archive"; from: string; to: string }
  | { kind: "quarantine"; path: string; reason: string }
  | { kind: "quarantine_empty_dir"; path: string; reason: string }
  | { kind: "delete_empty_dir"; path: string }
  | { kind: "rename"; from: string; to: string }
  | { kind: "trash_media"; source: SourceId; display: string; reason: string };

export interface FileEntry {
  path: string;
  size: number;
  mtime: number;
  is_readonly: boolean;
  file_id: string | null;
}

export interface ArchiveConfig { enabled: boolean; min_age_days: number }
export interface DiagnosticsConfig { enabled: boolean }
export interface DiagnosticsSummary { enabled: boolean; checked: number; skipped: number; findings: number; truncated: boolean }
export type DiagnosticKind = "broken_symlink" | "unresolved_symlink" | "filename_control" | "filename_reserved" | "filename_characters" | "filename_trailing" | "filename_length" | "signature_mismatch";
export interface DiagnosticFinding { id: number; path: string; kind: DiagnosticKind; expected: string | null; detected: string | null }
export interface DiagnosticsPage { items: DiagnosticFinding[]; next: number | null; total: number }

export interface SimilarityConfig { enabled: boolean }
export interface SimilaritySummary {
  enabled: boolean;
  processed: number;
  skipped: number;
  pairs: number;
  truncated: boolean;
}
export interface SimilarityPair {
  id: number;
  left: FileEntry;
  right: FileEntry;
  distance: number;
}
export interface SimilarityPage {
  items: SimilarityPair[];
  next: number | null;
  total: number;
}

export interface FolderDuplicatesConfig { enabled: boolean }
export interface FolderDuplicatesSummary { enabled: boolean; checked: number; skipped: number; groups: number; truncated: boolean }
/** Files and logical bytes are per tree, not reclaimable space. */
export interface FolderDuplicateGroup { id: number; folders: number; files: number; bytes: number }
export interface FolderDuplicateMember { id: number; path: string }
export interface FolderDuplicateGroupsPage { items: FolderDuplicateGroup[]; next: number | null; total: number }
export interface FolderDuplicateMembersPage { items: FolderDuplicateMember[]; next: number | null; total: number }

export interface PlanAction {
  id: string;
  action: Action;
  category: Category;
  reason: string;
  bytes_affected: number;
  enabled: boolean;
  group_id: string | null;
}

export interface PlanDupGroup {
  id: string;
  hash: string;
  files: FileEntry[];
  keeper: number;
  reason: string;
  reclaimable_bytes: number;
  member_ids?: number[];
  member_count?: number;
  member_next?: number | null;
  member_after?: number;
  member_previous?: number[];
  keeper_member?: CatalogMember;
  enabled?: boolean;
}

export interface PlanSummary {
  empty_files?: number;
  files_found: number;
  duplicate_files: number;
  duplicate_groups: number;
  bytes_reclaimable: number;
  photos_to_move: number;
  installers_archived: number;
  zip_archives?: number;
  /** Logical source bytes eligible for ZIP creation, not estimated savings. */
  archive_bytes?: number;
  empty_dirs: number;
  total_actions: number;
  enabled_actions: number;
}

export interface Plan {
  root: string;
  fingerprints: Record<string, { size: number; mtime: number; hash: string | null }>;
  actions: PlanAction[];
  dup_groups: PlanDupGroup[];
  summary: PlanSummary;
  catalog?: boolean;
  action_next?: number | null;
}

export interface DirPreview {
  files_before: number;
  files_after: number;
  changed: boolean;
}

export interface PreviewTree {
  root: string;
  /** Keyed by absolute directory path (serialized from a Rust BTreeMap). */
  dirs: Record<string, DirPreview>;
  next?: number | null;
  total_dirs?: number;
}

export interface DetectedFolder {
  key: string;
  label: string;
  description: string;
  path: string;
  file_count: number | null;
  bytes: number | null;
  last_used: boolean;
}

/** Per-category storage totals derived from the scan rows (F6). */
export type UsageCategory =
  | "dokumen" | "gambar" | "video" | "audio" | "arsip" | "installer" | "lainnya";
export interface CategoryUsage {
  category: UsageCategory;
  files: number;
  bytes: number;
}

export interface ScanOutcome {
  plan: Plan;
  unreadable_count: number;
  symlink_count: number;
  empty_count: number;
  similarity?: SimilaritySummary;
  diagnostics?: DiagnosticsSummary;
  folder_duplicates?: FolderDuplicatesSummary;
}
export interface CatalogPage<T> { items: T[]; next: number | null }
export interface CatalogMember {
  id: number;
  source: SourceId;
  file: FileEntry;
  snapshot: { size: number; mtime: number; hash: string | null };
}
export interface CatalogGroupHeader {
  cursor: number;
  id: string;
  hash: string;
  count: number;
  keeper: number;
  keeper_member: CatalogMember;
  enabled: boolean;
  reason: string;
  reclaimable_bytes: number;
}
export interface PlanPage { plan: Plan; next: number | null }
export interface UndoResult { outcomes: ActionOutcome[]; failed_count: number; next: number | null }

export interface ActionOutcome {
  action_id: string;
  path: string;
  status: "done" | "skipped" | "failed";
  note: string;
}

export interface ApplyResult {
  session_id: string;
  outcomes: ActionOutcome[];
  files_moved: number;
  files_quarantined: number;
  cancelled: boolean;
  outcome_next?: number | null;
  not_applied_count?: number;
}

export type SessionStatus = "in_progress" | "done" | "undone" | "rolled_back";

export interface SessionInfo {
  id: string;
  started_at: string;
  status: SessionStatus;
  files_moved: number;
  files_quarantined: number;
  label: string;
}

/** Explicit keeper strategy (F5); `weighted` is the historical default. */
export type KeeperStrategy = "weighted" | "oldest" | "newest" | "shortest_path" | "preferred_folder";
export interface KeeperSettings {
  strategy: KeeperStrategy;
  preferred_folder: string | null;
  organized_bonus: number;
  clean_name_bonus: number;
  messy_name_penalty: number;
  age_bonus_per_day: number;
  depth_penalty_per_level: number;
}

export interface QuarantineRecord {
  id: number;
  original_path: string;
  stored_path: string;
  size: number;
  mtime: number;
  hash: string;
  session_id: string;
  quarantined_at: number;
  kind?: "file" | "empty_directory";
  identity?: string | null;
}

export interface PurgeReport {
  count: number;
  bytes: number;
  purged_paths: string[];
}
export interface Settings {
  // quarantine_dir: omitted by design — quarantine is app-managed in app_data_dir/quarantine
  retention_days: number;
  excluded_folders: string[];
  excluded_globs: string[];
  keeper: KeeperSettings;
  auto_update_check: boolean;
  language: string;
  theme: string;
  last_update_check_secs: number;
  skipped_version: string | null;
  /** Folder from the previous session; drives preselect + "Analisis ulang". */
  last_folder: string | null;
  /** Opt-in folder watching (F16). Off by default. */
  watch?: WatchSettings;
  /** Opt-in scheduled review (F17). Off by default. */
  schedule?: ScheduleSettings;
  similarity?: SimilarityConfig;
  diagnostics?: DiagnosticsConfig;
  folder_duplicates?: FolderDuplicatesConfig;
  archive?: ArchiveConfig;
}

export interface WatchRootSettings {
  path: string;
  auto_move: boolean;
}

export interface WatchSettings {
  enabled: boolean;
  roots: WatchRootSettings[];
  settle_secs: number;
  max_pending_plans: number;
  max_files_per_pass: number;
  paused: boolean;
}

export type ScheduleCadence = "weekly" | "monthly";

export interface ScheduleSettings {
  enabled: boolean;
  cadence: ScheduleCadence;
  root: string | null;
  last_run_secs: number | null;
  day: number;
  hour: number;
}

export interface InboxEntry {
  from: string;
  to: string;
  size: number;
}

/** A proposal from watching or a schedule. Review it like any other plan. */
export interface InboxPlan {
  id: string;
  kind: "watch" | "schedule";
  created_at: number;
  root: string;
  entries: InboxEntry[];
  auto_applied: boolean;
}

export interface QuarantineInfo {
  path: string;
  total_bytes: number;
  count: number;
}

function actionTarget(a: Action): string {
  switch (a.kind) {
    case "move":
    case "rename":
    case "archive":
      return a.from;
    case "quarantine":
    case "quarantine_empty_dir":
      return a.path;
    case "delete_empty_dir":
      return a.path;
    case "trash_media":
      return a.display;
  }
}

export { actionTarget };

export function isTauri(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

// Must match `SCAN_CANCELLED` in src-tauri/src/lib.rs.
export const SCAN_CANCELLED = "__tidyr_scan_cancelled__";

function delay(ms: number): Promise<void> {
  return new Promise((resolve) => {
    setTimeout(resolve, ms);
  });
}

let mockPlan: Plan | null = null;
let mockSettings: Settings = {
  archive: { enabled: false, min_age_days: 365 },
  retention_days: 30,
  excluded_folders: [],
  excluded_globs: [],
  keeper: {
    strategy: "weighted",
    preferred_folder: null,
    organized_bonus: 100,
    clean_name_bonus: 20,
    messy_name_penalty: 50,
    age_bonus_per_day: 1,
    depth_penalty_per_level: 2,
  },
  auto_update_check: true,
  last_update_check_secs: null,
  skipped_version: null,
  language: "id",
  theme: "system",
  last_folder: null,
};

try {
  const saved = localStorage.getItem("tidyr-mock-settings");
  if (saved) mockSettings = { ...mockSettings, ...JSON.parse(saved) };
} catch {
  /* ignore */
}

function createSamplePlan(root: string): Plan {
  return {
    root,
    fingerprints: {},
    actions: [
      {
        id: "dup-0-q1",
        action: {
          kind: "quarantine",
          path: `${root}/laporan (1).pdf`,
          reason: `Duplikat dari ${root}/laporan.pdf`,
        },
        category: "duplikat",
        reason: `File kembar; yang dipertahankan: ${root}/laporan.pdf`,
        bytes_affected: 2048500,
        enabled: true,
        group_id: "dup-0",
      },
      {
        id: "dup-1-q1",
        action: {
          kind: "quarantine",
          path: `${root}/salinan_foto.jpg`,
          reason: `Duplikat dari ${root}/foto_liburan.jpg`,
        },
        category: "duplikat",
        reason: `File kembar; yang dipertahankan: ${root}/foto_liburan.jpg`,
        bytes_affected: 4500000,
        enabled: true,
        group_id: "dup-1",
      },
      {
        id: "move-1",
        action: {
          kind: "move",
          from: `${root}/skripsi_bab1.docx`,
          to: `${root}/Dokumen/skripsi_bab1.docx`,
        },
        category: "rapikan",
        reason: "Dirapikan ke folder Dokumen",
        bytes_affected: 51200,
        enabled: true,
        group_id: null,
      },
      {
        id: "move-2",
        action: {
          kind: "move",
          from: `${root}/Screenshot 2026-10-25.png`,
          to: `${root}/Gambar/Screenshot/Screenshot 2026-10-25.png`,
        },
        category: "rapikan",
        reason: "Dirapikan ke folder Gambar/Screenshot",
        bytes_affected: 1200000,
        enabled: true,
        group_id: null,
      },
      {
        id: "move-3",
        action: {
          kind: "move",
          from: `${root}/old_setup.exe`,
          to: `${root}/Installer lama/old_setup.exe`,
        },
        category: "installer",
        reason: "Installer lama, diarsipkan (tidak dihapus)",
        bytes_affected: 45000000,
        enabled: true,
        group_id: null,
      },
      {
        id: "rmdir-1",
        action: {
          kind: "quarantine_empty_dir",
          path: `${root}/Folder Kosong Lama`,
          reason: "Folder kosong disimpan di karantina",
        },
        category: "folder_kosong",
        reason: "Folder kosong disimpan di karantina; bisa dipulihkan",
        bytes_affected: 0,
        enabled: true,
        group_id: null,
      },
    ],
    dup_groups: [
      {
        id: "dup-0",
        hash: "blake3_mock_hash_1",
        files: [
          {
            path: `${root}/laporan.pdf`,
            size: 2048500,
            mtime: 1700000000,
            is_readonly: false,
            file_id: "1",
          },
          {
            path: `${root}/laporan (1).pdf`,
            size: 2048500,
            mtime: 1700005000,
            is_readonly: false,
            file_id: "2",
          },
        ],
        keeper: 0,
        reason: "Dipertahankan karena nama berkas lebih rapi",
        reclaimable_bytes: 2048500,
      },
      {
        id: "dup-1",
        hash: "blake3_mock_hash_2",
        files: [
          {
            path: `${root}/foto_liburan.jpg`,
            size: 4500000,
            mtime: 1690000000,
            is_readonly: false,
            file_id: "3",
          },
          {
            path: `${root}/salinan_foto.jpg`,
            size: 4500000,
            mtime: 1695000000,
            is_readonly: false,
            file_id: "4",
          },
        ],
        keeper: 0,
        reason: "Dipertahankan karena berada di folder utama",
        reclaimable_bytes: 4500000,
      },
    ],
    summary: {
      files_found: 6,
      duplicate_files: 2,
      duplicate_groups: 2,
      bytes_reclaimable: 6548500,
      photos_to_move: 1,
      installers_archived: 1,
      empty_dirs: 1,
      total_actions: 6,
      enabled_actions: 6,
    },
  };
}

export const api = {
  getArchiveSettings: async (): Promise<ArchiveConfig> => {
    if (isTauri()) return invoke<ArchiveConfig>("get_archive_settings");
    return { enabled: mockSettings.archive?.enabled ?? false, min_age_days: mockSettings.archive?.min_age_days ?? 365 };
  },
  saveArchiveSettings: async (config: ArchiveConfig): Promise<void> => {
    if (isTauri()) return invoke<void>("save_archive_settings", { config });
    mockSettings = { ...mockSettings, archive: { ...config } };
    try { localStorage.setItem("tidyr-mock-settings", JSON.stringify(mockSettings)); } catch { /* private mode */ }
  },
  getFolderDuplicatesSettings: async (): Promise<FolderDuplicatesConfig> => {
    if (isTauri()) return invoke<FolderDuplicatesConfig>("get_folder_duplicates_settings");
    return { enabled: mockSettings.folder_duplicates?.enabled ?? false };
  },
  saveFolderDuplicatesSettings: async (config: FolderDuplicatesConfig): Promise<void> => {
    if (isTauri()) return invoke<void>("save_folder_duplicates_settings", { config });
    mockSettings = { ...mockSettings, folder_duplicates: { ...config } };
    try { localStorage.setItem("tidyr-mock-settings", JSON.stringify(mockSettings)); } catch { /* private mode */ }
  },
  folderDuplicateGroupsPage: async (after = 0, limit = 8): Promise<FolderDuplicateGroupsPage> => {
    if (isTauri()) return invoke<FolderDuplicateGroupsPage>("folder_duplicate_groups_page", { after, limit });
    return { items: [], next: null, total: 0 };
  },
  folderDuplicateMembersPage: async (groupId: number, after = 0, limit = 20): Promise<FolderDuplicateMembersPage> => {
    if (isTauri()) return invoke<FolderDuplicateMembersPage>("folder_duplicate_members_page", { groupId, after, limit });
    return { items: [], next: null, total: 0 };
  },
  getDiagnosticsSettings: async (): Promise<DiagnosticsConfig> => {
    if (isTauri()) return invoke<DiagnosticsConfig>("get_diagnostics_settings");
    return { enabled: mockSettings.diagnostics?.enabled ?? false };
  },
  saveDiagnosticsSettings: async (config: DiagnosticsConfig): Promise<void> => {
    if (isTauri()) return invoke<void>("save_diagnostics_settings", { config });
    mockSettings = { ...mockSettings, diagnostics: { ...config } };
    try { localStorage.setItem("tidyr-mock-settings", JSON.stringify(mockSettings)); } catch { /* private mode */ }
  },
  diagnosticsPage: async (after = 0, limit = 50): Promise<DiagnosticsPage> => {
    if (isTauri()) return invoke<DiagnosticsPage>("diagnostics_page", { after, limit });
    return { items: [], next: null, total: 0 };
  },
  getSimilaritySettings: async (): Promise<SimilarityConfig> => {
    if (isTauri()) return invoke<SimilarityConfig>("get_similarity_settings");
    return { enabled: mockSettings.similarity?.enabled ?? false };
  },
  saveSimilaritySettings: async (config: SimilarityConfig): Promise<void> => {
    if (isTauri()) return invoke<void>("save_similarity_settings", { config });
    mockSettings = { ...mockSettings, similarity: { ...config } };
    try { localStorage.setItem("tidyr-mock-settings", JSON.stringify(mockSettings)); } catch { /* private mode */ }
  },
  similarImagesPage: async (after = 0, limit = 50): Promise<SimilarityPage> => {
    if (isTauri()) return invoke<SimilarityPage>("similar_images_page", { after, limit });
    return { items: [], next: null, total: 0 };
  },
  detectFolders: async (): Promise<DetectedFolder[]> => {
    if (isTauri()) return invoke<DetectedFolder[]>("detect_folders");
    // Web preview: mirror what a typical machine detects, so the flow and the
    // empty-WhatsApp case can both be exercised without a desktop shell.
    await delay(120);
    return [
      {
        key: "downloads",
        label: "Unduhan",
        description: "Berkas yang Anda unduh dari internet",
        path: "/home/user/Downloads",
        file_count: 1284,
        bytes: 3_820_000_000,
        last_used: true,
      },
      {
        key: "desktop",
        label: "Desktop",
        description: "Berkas yang berserakan di layar utama",
        path: "/home/user/Desktop",
        file_count: 96,
        bytes: 214_000_000,
        last_used: false,
      },
      {
        key: "pictures",
        label: "Gambar",
        description: "Foto dan tangkapan layar",
        path: "/home/user/Pictures",
        file_count: 3120,
        bytes: 12_400_000_000,
        last_used: false,
      },
    ];
  },
  pickFolder: async (): Promise<string | null> => {
    if (isTauri()) return invoke<string | null>("pick_folder");
    return "/home/user/Downloads";
  },
  validateFolder: async (path: string): Promise<string> => {
    if (isTauri()) return invoke<string>("validate_folder", { path });
    return path;
  },
  scanFolder: async (path: string, mode: string, paths?: string[]): Promise<ScanOutcome> => {
    if (isTauri()) {
      const result = await invoke<ScanOutcome & { next: number | null }>("scan_folder_cmd", { path, mode, paths });
      return { ...result, plan: { ...result.plan, catalog: true, action_next: result.next } };
    }
    await delay(600);
    mockPlan = createSamplePlan(path);
    return {
      plan: mockPlan,
      unreadable_count: 0,
      symlink_count: 0,
      empty_count: 0,
      similarity: { enabled: mockSettings.similarity?.enabled ?? false, processed: 0, skipped: 0, pairs: 0, truncated: false },
      diagnostics: { enabled: mockSettings.diagnostics?.enabled ?? false, checked: 0, skipped: 0, findings: 0, truncated: false },
      folder_duplicates: { enabled: mockSettings.folder_duplicates?.enabled ?? false, checked: 0, skipped: 0, groups: 0, truncated: false },
    };
  },
  cancelScan: async (): Promise<void> => {
    if (isTauri()) return invoke<void>("cancel_scan");
  },
  cancelApply: async (): Promise<void> => {
    if (isTauri()) return invoke<void>("cancel_apply");
  },
  setActionEnabled: async (id: string, enabled: boolean): Promise<PlanSummary> => {
    if (isTauri()) return invoke<PlanSummary>("set_action_enabled", { id, enabled });
    if (mockPlan) {
      mockPlan.actions = mockPlan.actions.map((a) =>
        a.id === id ? { ...a, enabled } : a,
      );
      mockPlan.summary.enabled_actions = mockPlan.actions.filter((a) => a.enabled).length;
      return mockPlan.summary;
    }
    return {
      files_found: 0,
      duplicate_files: 0,
      duplicate_groups: 0,
      bytes_reclaimable: 0,
      photos_to_move: 0,
      installers_archived: 0,
      empty_dirs: 0,
      total_actions: 0,
      enabled_actions: 0,
    };
  },
  setAllEnabled: async (
    category: Category | null,
    enabled: boolean,
  ): Promise<PlanSummary> => {
    if (isTauri()) return invoke<PlanSummary>("set_all_enabled", { category, enabled });
    if (mockPlan) {
      mockPlan.actions = mockPlan.actions.map((a) =>
        category === null || a.category === category ? { ...a, enabled } : a,
      );
      mockPlan.summary.enabled_actions = mockPlan.actions.filter((a) => a.enabled).length;
      return mockPlan.summary;
    }
    return {
      files_found: 0,
      duplicate_files: 0,
      duplicate_groups: 0,
      bytes_reclaimable: 0,
      photos_to_move: 0,
      installers_archived: 0,
      empty_dirs: 0,
      total_actions: 0,
      enabled_actions: 0,
    };
  },
  setKeeper: async (groupId: string, keeper: number): Promise<PlanSummary> => {
    if (isTauri()) return invoke<PlanSummary>("set_keeper", { groupId, keeper });
    if (mockPlan) {
      const g = mockPlan.dup_groups.find((grp) => grp.id === groupId);
      if (g) g.keeper = keeper;
      return mockPlan.summary;
    }
    throw new Error("No mock plan");
  },
  categoryUsage: (): Promise<CategoryUsage[]> =>
    invoke<CategoryUsage[]>("category_usage"),
  planPage: (after = 0, category: Category | null = null): Promise<PlanPage> =>
    invoke<PlanPage>("plan_page", { after, limit: 128, category }),
  duplicateGroupsPage: (after = 0): Promise<CatalogPage<CatalogGroupHeader>> =>
    invoke<CatalogPage<CatalogGroupHeader>>("duplicate_groups_page", { after, limit: 8 }),
  duplicateMembersPage: (groupId: string, after = 0): Promise<CatalogPage<CatalogMember>> =>
    invoke<CatalogPage<CatalogMember>>("duplicate_members_page", { groupId, after, limit: 5 }),
  setGroupEnabled: (groupId: string, enabled: boolean): Promise<PlanSummary> =>
    invoke<PlanSummary>("set_group_enabled", { groupId, enabled }),
  outcomesPage: (sessionId: string, after = 0): Promise<CatalogPage<ActionOutcome>> =>
    invoke<CatalogPage<ActionOutcome>>("apply_outcomes_page", { sessionId, after, limit: 128 }),
  planNeedsConfirmation: async (): Promise<boolean> => {
    if (isTauri()) return invoke<boolean>("plan_needs_confirmation");
    return false;
  },

  previewTree: async (after = 0): Promise<PreviewTree> => {
    if (isTauri()) return invoke<PreviewTree>("preview_tree_cmd", { after, limit: 12 });
    // Web preview: derive the same before/after numbers the Rust engine would
    // produce from the plan currently on screen, so the demo cannot drift.
    const p = mockPlan;
    if (!p) return { root: "", dirs: {} };
    const counts: Record<string, number> = {};
    // Inlined per the repo style rules: trivial, single-use helpers.
    const bump = (dir: string, by: number) => {
      counts[dir] = Math.max(0, (counts[dir] ?? 0) + by);
    };
    const dirOf = (path: string) => path.slice(0, path.lastIndexOf("/")) || "/";

    // "Before" = every file currently sitting in a directory: duplicate-group
    // members plus the sources of move actions (their files are in the plan
    // but not necessarily in a group).
    const seen = new Set<string>();
    for (const g of p.dup_groups) {
      for (const f of g.files) {
        if (seen.has(f.path)) continue;
        seen.add(f.path);
        bump(dirOf(f.path), 1);
      }
    }
    for (const a of p.actions) {
      const act = a.action;
      if ((act.kind === "move" || act.kind === "rename" || act.kind === "archive") && !seen.has(act.from)) {
        seen.add(act.from);
        bump(dirOf(act.from), 1);
      }
      if (act.kind === "quarantine" && !seen.has(act.path)) {
        seen.add(act.path);
        bump(dirOf(act.path), 1);
      }
    }

    const before = { ...counts };
    for (const a of p.actions) {
      if (!a.enabled) continue;
      const act = a.action;
      if (act.kind === "move" || act.kind === "rename" || act.kind === "archive") {
        bump(dirOf(act.from), -1);
        bump(dirOf(act.to), 1);
      } else if (act.kind === "quarantine") {
        bump(dirOf(act.path), -1);
      }
    }
    const dirs: Record<string, DirPreview> = {};
    for (const dir of new Set([...Object.keys(before), ...Object.keys(counts)])) {
      const b = before[dir] ?? 0;
      const a = counts[dir] ?? 0;
      if (b === 0 && a === 0) continue;
      dirs[dir] = { files_before: b, files_after: a, changed: b !== a };
    }
    return { root: p.root, dirs };
  },
  applyPlan: async (confirmedLargeBatch = false): Promise<ApplyResult> => {
    if (isTauri()) return invoke<ApplyResult>("apply_plan_cmd", { confirmedLargeBatch });
    await delay(800);
    return {
      session_id: "demo-session-web",
      outcomes: [
        {
          action_id: "dup-0-q1",
          path: "/home/user/Downloads/laporan (1).pdf",
          status: "done",
          note: "File kembar diamankan ke karantina",
        },
        {
          action_id: "move-1",
          path: "/home/user/Downloads/laporan.pdf",
          status: "done",
          note: "Dipindahkan ke Dokumen",
        },
        {
          action_id: "move-3",
          path: "/home/user/Downloads/skripsi_bab1.docx",
          status: "skipped",
          note: "Dilewati: file berubah sejak dipindai",
        },
      ],
      files_moved: 3,
      files_quarantined: 2,
      cancelled: false,
    };
  },
  listSessions: async (): Promise<SessionInfo[]> => {
    if (isTauri()) return invoke<SessionInfo[]>("list_sessions");
    return [
      {
        id: "demo-session-web-1",
        started_at: new Date().toISOString(),
        status: "done",
        files_moved: 3,
        files_quarantined: 2,
        label: "Simulasi Sesi Perapian",
      },
    ];
  },
  undoSession: async (sessionId: string): Promise<UndoResult> => {
    if (isTauri()) return invoke<UndoResult>("undo_session_cmd", { sessionId });
    return { failed_count: 0, next: null, outcomes: [
      {
        action_id: "demo-1",
        path: "/home/user/Downloads/laporan.pdf",
        status: "done",
        note: "Dipulihkan kembali ke folder semula",
      },
    ] };
  },
  undoOutcomesPage: (sessionId: string, after = 0): Promise<CatalogPage<ActionOutcome>> =>
    invoke<CatalogPage<ActionOutcome>>("undo_outcomes_page", { sessionId, after, limit: 128 }),
  interruptedSessions: async (): Promise<SessionInfo[]> => {
    if (isTauri()) return invoke<SessionInfo[]>("interrupted_sessions");
    return [];
  },
  restoreQuarantined: async (id: number): Promise<string> => {
    if (isTauri()) return invoke<string>("restore_quarantined", { id });
    return "/home/user/Downloads/laporan.pdf";
  },
  listQuarantined: async (): Promise<QuarantineRecord[]> => {
    if (isTauri()) return invoke<QuarantineRecord[]>("list_quarantined");
    // 250 rows on purpose: the preview exists to prove the list is no longer
    // capped at 100, so scrolling past 100 must be demonstrable here.
    const base = Math.floor(Date.now() / 1000);
    return Array.from({ length: 250 }, (_, i) => ({
      id: i + 1,
      original_path: `/home/user/Downloads/berkas_lama_${String(i + 1).padStart(3, "0")}.pdf`,
      stored_path: `/home/user/.local/share/id.tidyr.app/quarantine/${i + 1}.pdf`,
      size: 2048500,
      mtime: 1700005000,
      hash: `blake3_mock_hash_${i + 1}`,
      session_id: "demo-session-web-1",
      quarantined_at: base - 86400 * 3,
    }));
  },
  purgeQuarantine: async (retentionDays: number): Promise<PurgeReport> => {
    if (isTauri()) return invoke<PurgeReport>("purge_quarantine", { retentionDays });
    return { count: 0, bytes: 0, purged_paths: [] };
  },
  getSettings: async (): Promise<Settings> => {
    if (isTauri()) return invoke<Settings>("get_settings");
    return mockSettings;
  },
  /** True only while the OS watcher is actually registered. */
  watchStatus: async (): Promise<boolean> => {
    if (isTauri()) return invoke<boolean>("watch_status");
    return false;
  },
  /**
   * Apply watch/schedule settings and restart the watcher. Passing `paused`
   * stops the thread and clears the inbox, so a pause leaves nothing stale.
   */
  applyWatchSettings: async (settings: Settings): Promise<void> => {
    if (isTauri()) return invoke<void>("watch_apply_settings", { settings });
    mockSettings = { ...settings, similarity: mockSettings.similarity, diagnostics: mockSettings.diagnostics, folder_duplicates: mockSettings.folder_duplicates, archive: mockSettings.archive };
  },
  /**
   * Ask the shell to prepare a scheduled plan if one is due. Call on launch and
   * on focus; there is no timer process. Returns the new proposal id, if any.
   */
  scheduleRunIfDue: async (): Promise<string | null> => {
    if (isTauri()) return invoke<string | null>("schedule_run_if_due");
    return null;
  },
  /** Seconds until the next scheduled run, or null when off. */
  scheduleNextRun: async (): Promise<number | null> => {
    if (isTauri()) return invoke<number | null>("schedule_next_run");
    return null;
  },
  inboxList: async (limit = 20): Promise<InboxPlan[]> => {
    if (isTauri()) return invoke<InboxPlan[]>("inbox_list", { limit });
    return [];
  },
  inboxDismiss: async (id: string): Promise<void> => {
    if (isTauri()) return invoke<void>("inbox_dismiss", { id });
  },
  /** Load a proposal as a reviewed plan. Never applies it. */
  inboxReview: async (id: string): Promise<Plan> => {
    if (isTauri()) return invoke<Plan>("inbox_review", { id });
    throw new Error("Kotak masuk hanya tersedia di aplikasi desktop");
  },
  saveSettings: async (settings: Settings): Promise<void> => {
    if (isTauri()) return invoke<void>("save_settings", { settings });
    mockSettings = { ...settings, similarity: mockSettings.similarity, diagnostics: mockSettings.diagnostics, folder_duplicates: mockSettings.folder_duplicates, archive: mockSettings.archive };
    try {
      localStorage.setItem("tidyr-mock-settings", JSON.stringify(mockSettings));
    } catch {
      /* ignore */
    }
  },
  getQuarantineInfo: async (): Promise<QuarantineInfo> => {
    if (isTauri()) return invoke<QuarantineInfo>("get_quarantine_info");
    return {
      path: "/home/user/.local/share/id.tidyr.app/quarantine",
      count: 1,
      total_bytes: 2048500,
    };
  },
  openQuarantineFolder: async (): Promise<void> => {
    if (isTauri()) return invoke<void>("open_quarantine_folder");
    alert(
      "Folder karantina berada di ~/.local/share/id.tidyr.app/quarantine (Akses native ini aktif pada aplikasi desktop).",
    );
  },
};

export function formatBytes(n: number): string {
  const units = ["B", "KB", "MB", "GB", "TB"];
  let v = n;
  let u = 0;
  while (v >= 1024 && u < units.length - 1) {
    v /= 1024;
    u++;
  }
  const s = u === 0 ? v.toFixed(0) : v.toFixed(1);
  return `${s.replace(".", ",")} ${units[u]}`;
}
