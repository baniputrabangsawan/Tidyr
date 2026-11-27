//! Android-only storage APIs. Native calls block until completion, including system consent;
//! callers must use a worker thread, never the Android UI thread or an async executor thread.
#![cfg(target_os = "android")]

use serde::{de::DeserializeOwned, Serialize};
use tauri::{
    plugin::{mobile::PluginInvokeError, Builder, PluginHandle, TauriPlugin},
    Manager, Runtime,
};

/// Cloneable, thread-safe native handle. Opened file descriptors transfer ownership to Rust.
/// A successful `openMedia` response must be adopted exactly once with `File::from_raw_fd`.
pub struct Storage<R: Runtime>(PluginHandle<R>);

impl<R: Runtime> Clone for Storage<R> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<R: Runtime> Storage<R> {
    /// Invoke a native method using its camelCase name and JSON-compatible arguments.
    /// Consent success is not proof of individual mutations; reconcile with `inspectMedia`.
    pub fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        payload: impl Serialize,
    ) -> Result<T, PluginInvokeError> {
        self.0.run_mobile_plugin(method, payload)
    }
}

/// Access the registered storage handle from a Tauri application or window.
pub trait StorageExt<R: Runtime> {
    fn storage_android(&self) -> &Storage<R>;
}

impl<R: Runtime, T: Manager<R>> StorageExt<R> for T {
    fn storage_android(&self) -> &Storage<R> {
        self.state::<Storage<R>>().inner()
    }
}

/// Register the Android plugin without exposing frontend invoke handlers.
pub fn init<R: Runtime>() -> TauriPlugin<R> {
    Builder::new("storage-android")
        .setup(|app, api| {
            let handle = api.register_android_plugin("id.tidyr.storage", "StoragePlugin")?;
            app.manage(Storage(handle));
            Ok(())
        })
        .build()
}
