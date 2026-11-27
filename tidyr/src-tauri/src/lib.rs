//! Thin platform shells over tidyr-core. Desktop and Android expose only
//! commands that can honor their platform's storage and consent contracts.

#[cfg(target_os = "android")]
mod android;
#[cfg(target_os = "android")]
mod android_backend;
#[cfg(target_os = "android")]
mod android_saf;
#[cfg(desktop)]
mod desktop;

pub const SCAN_CANCELLED: &str = "__tidyr_scan_cancelled__";

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(desktop)]
    desktop::run();

    #[cfg(target_os = "android")]
    tauri::Builder::default()
        .manage(android::MobileTasks::default())
        .plugin(tauri_plugin_storage_android::init())
        .invoke_handler(tauri::generate_handler![
            android::mobile_permissions,
            android::mobile_scan,
            android::media_plan_page,
            android::mobile_cancel,
            android::mobile_select,
            android::mobile_select_all,
            android::mobile_keeper,
            android::mobile_apply,
            android::mobile_history,
            android::media_operation_page,
            android::mobile_undo,
            android::mobile_pick_documents,
            android_saf::saf_scan,
            android_saf::saf_plan_page,
            android_saf::saf_set_selection,
            android_saf::saf_apply,
            android_saf::saf_undo,
            android_saf::saf_purge,
            android_saf::saf_operations,
        ])
        .run(tauri::generate_context!())
        .expect("failed to start Tidyr Android");
}
