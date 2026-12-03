fn main() {
    // Defining application permissions enables ACL checks for local custom
    // commands as well as for plugins.
    let manifest = tauri_build::AppManifest::new();
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(manifest))
        .expect("build Tauri application permissions")
}
