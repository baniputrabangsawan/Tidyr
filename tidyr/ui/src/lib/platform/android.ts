import { invoke } from "@tauri-apps/api/core";
import type { SourceId } from "../api";

export interface Access { images: boolean; videos: boolean; partial: boolean }
export interface MediaItem {
  source: Extract<SourceId, { kind: "media_store" }>;
  display_name: string;
  relative_path: string;
  size: number;
  mtime: number;
  mime_type: string;
  favorite: boolean | null;
  generation: number | null;
  hash: string | null;
  original_verified: boolean;
  provider_version: string | null;
}
export interface CleanupRules {
  duplicates: boolean;
  screenshots: boolean;
  screenshot_days: number;
  whatsapp_sent: boolean;
  old_whatsapp_video: boolean;
  large_videos: boolean;
  video_days: number;
  video_megabytes: number;
}
export interface MediaAction {
  id: string;
  index: number;
  category: "duplikat" | "screenshot" | "whatsapp" | "saran";
  reason: string;
  enabled: boolean;
}
export interface MediaPlan {
  id: string;
  revision: number;
  items: MediaItem[];
  groups: { id: string; indices: number[]; keeper: number; reason: string; exact: boolean }[];
  actions: MediaAction[];
  rules: CleanupRules;
  now_secs: number;
  item_ids: number[];
  totals: { items: number; actions: number; selected: number; selected_bytes: number };
  after: number;
  next_cursor: number | null;
  previous_cursor: number | null;
  category: string | null;
}
export interface Operation {
  id: string;
  started_at: number;
  state: string;
  items: { id: number; item: MediaItem; state: string; expires_at: number | null }[];
  total_items: number;
  trashed_items: number;
  next_cursor: number | null;
  previous_cursor: number | null;
}
export interface OperationPage { items: Operation[]; next_cursor: string | null; previous_cursor: string | null }
export interface Progress { phase: string; done: number; total: number }
export const android = {
  permissions: (request = false) => invoke<Access>("mobile_permissions", { request }),
  scan: (rules: CleanupRules, scope: string) => invoke<{ plan: MediaPlan; access: Access }>("mobile_scan", { rules, scope }),
  cancel: () => invoke<void>("mobile_cancel"),
  page: (plan: MediaPlan, after = 0, category: string | null = plan.category) => invoke<MediaPlan>("media_plan_page", { planId: plan.id, revision: plan.revision, after, category }),
  savedPlan: () => invoke<MediaPlan | null>("media_plan_page", { planId: null, revision: null, after: 0, category: null }),
  select: (plan: MediaPlan, id: string, enabled: boolean) => invoke<MediaPlan>("mobile_select", { planId: plan.id, revision: plan.revision, id, enabled, after: plan.after, category: plan.category }),
  selectAll: (plan: MediaPlan, category: string, enabled: boolean) => invoke<MediaPlan>("mobile_select_all", { planId: plan.id, revision: plan.revision, category, enabled, after: plan.after }),
  keeper: (plan: MediaPlan, groupId: string, itemId: number) => invoke<MediaPlan>("mobile_keeper", { planId: plan.id, revision: plan.revision, groupId, itemId, after: plan.after, category: plan.category }),
  apply: (planId: string, revision: number, confirmedLargeBatch = false) => invoke<Operation>("mobile_apply", { planId, revision, confirmedLargeBatch }),
  history: (after: string | null = null) => invoke<OperationPage>("mobile_history", { after }),
  operationPage: (operationId: string, after = 0) => invoke<Operation>("media_operation_page", { operationId, after }),
  undo: (operationId: string) => invoke<Operation>("mobile_undo", { operationId }),
  pickDocuments: (tree: boolean) => invoke<{ uris: string[]; tree: boolean }>("mobile_pick_documents", { tree }),
};

export interface SafDocument {
  source: Extract<SourceId, { kind: "saf" }>;
  parent_uri: string;
  display_name: string;
  mime_type: string;
  size: number;
  mtime: number;
  flags: number;
  hash: string;
  empty_directory: boolean;
}
export type SafActionKind = "organize" | "quarantine" | "quarantine_empty_file" | "quarantine_empty_directory";
export interface SafPlan {
  id: string;
  revision: number;
  files_found: number;
  action_count: number;
  selected_count: number;
  selected_bytes: number;
  quarantine_count: number;
  empty_files: number;
  empty_directories: number;
  next: number | null;
  documents: SafDocument[];
  actions: {
    index: number;
    document_index: number;
    kind: SafActionKind;
    selected: boolean;
    destination_by_type: string | null;
  }[];
}
export interface SafOperation {
  id: number;
  plan_id: string;
  revision: number;
  action_index: number;
  kind: SafActionKind;
  original: SafDocument;
  target_parent_uri: string;
  actual_destination: SafDocument | null;
  restored_document: SafDocument | null;
  state:
    | "prepared"
    | "moving"
    | "moved"
    | "restore_pending"
    | "restored"
    | "not_applied"
    | "unknown"
    | "purge_pending"
    | "purged";
  prepared_at: number;
  moved_at: number | null;
  purged_at: number | null;
}
export interface SafOperationPage {
  items: SafOperation[];
  next: number | null;
}
export const saf = {
  scan: (treeUri: string, parents: string[], organize: boolean) =>
    invoke<SafPlan>("saf_scan", { treeUri, parents, organize }),
  page: (planId: string, revision: number, after: number | null = null) =>
    invoke<SafPlan>("saf_plan_page", { planId, revision, after }),
  setSelection: (planId: string, revision: number, actionIndex: number, selected: boolean, after: number | null = null) =>
    invoke<SafPlan>("saf_set_selection", { planId, revision, actionIndex, selected, after }),
  apply: (planId: string, revision: number, confirmedLargeBatch = false) =>
    invoke<SafOperationPage>("saf_apply", { planId, revision, confirmedLargeBatch }),
  undo: (operationId: number) => invoke<SafOperation>("saf_undo", { operationId }),
  purge: (operationId: number, retentionDays: number) =>
    invoke<SafOperation>("saf_purge", { operationId, retentionDays }),
  operations: (before: number | null = null) => invoke<SafOperationPage>("saf_operations", { before }),
};
