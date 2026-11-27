// The native shell is required: a mobile web preview must not masquerade as
// Android storage access or use desktop mocks as device media.
export function isAndroid(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window &&
    /Android/i.test(navigator.userAgent);
}
