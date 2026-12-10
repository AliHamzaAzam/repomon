include!("src/app_commands.rs");

fn main() {
    println!("cargo:rerun-if-changed=src/app_commands.rs");
    // Declaring the app's commands turns on Tauri's access control for them. Without a manifest
    // Tauri answers an app command from whatever page is loaded in the webview.
    let mut attributes = tauri_build::Attributes::new()
        .app_manifest(tauri_build::AppManifest::new().commands(APP_COMMANDS));
    if links_with_msvc() {
        // Tauri puts the Windows application manifest in the app's resources, which only the
        // app binary gets. A test binary that reaches Tauri's windowing code then fails to load
        // (STATUS_ENTRYPOINT_NOT_FOUND), because it asks for version 6 of the common controls
        // without declaring it. Handing the same manifest to the linker covers every binary
        // this crate builds, tests included.
        attributes = attributes
            .windows_attributes(tauri_build::WindowsAttributes::new_without_app_manifest());
        let manifest = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap())
            .join("windows-app-manifest.xml");
        println!("cargo:rerun-if-changed={}", manifest.display());
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg=/MANIFESTINPUT:{}", manifest.display());
    }
    tauri_build::try_build(attributes).expect("failed to run tauri-build");
}

/// Whether the target is Windows with Microsoft's linker, the only one that takes these
/// arguments. A build script runs on the host, so this reads the target from Cargo.
fn links_with_msvc() -> bool {
    std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
}
