fn main() {
    // No frontend invoke commands: only the approved-plan Rust coordinator calls native APIs.
    tauri_plugin::Builder::new(&[])
        .android_path("android")
        .build();
}
