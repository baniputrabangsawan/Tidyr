import { invoke } from "@tauri-apps/api/core";

export interface Access { images: boolean; videos: boolean; partial: boolean }
export interface SourceId {
  kind: "media_store";
  uri: string;
  media_id: number;
}
export interface MediaItem {
  source: SourceId;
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
}
export interface Operation {
  id: string;
  started_at: number;
  state: string;
  items: { id: number; item: MediaItem; state: string; expires_at: number | null }[];
}
export interface Progress { phase: string; done: number; total: number }
export const android = {
  permissions: (request = false) => invoke<Access>("mobile_permissions", { request }),
  scan: (rules: CleanupRules, scope: string) => invoke<{ plan: MediaPlan; access: Access }>("mobile_scan", { rules, scope }),
  cancel: () => invoke<void>("mobile_cancel"),
  select: (id: string, enabled: boolean) => invoke<MediaPlan>("mobile_select", { id, enabled }),
  selectAll: (category: string, enabled: boolean) => invoke<MediaPlan>("mobile_select_all", { category, enabled }),
  keeper: (groupId: string, index: number) => invoke<MediaPlan>("mobile_keeper", { groupId, index }),
  apply: (planId: string, revision: number) => invoke<Operation>("mobile_apply", { planId, revision }),
  history: () => invoke<Operation[]>("mobile_history"),
  undo: (operationId: string) => invoke<Operation>("mobile_undo", { operationId }),
  pickDocuments: (tree: boolean) => invoke<{ uris: string[]; tree: boolean }>("mobile_pick_documents", { tree }),
};
