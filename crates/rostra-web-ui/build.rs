use std::env;
use std::fs::create_dir_all;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=assets");

    println!("cargo:rerun-if-env-changed=ROSTRA_DEV_MODE");
    if env::var("ROSTRA_DEV_MODE").is_err() {
        println!("cargo:rerun-if-changed=assets");
    }

    // This should make it possible for distros to override default location.
    let out_dir = PathBuf::from(
        std::env::var_os("ROSTRA_SHARE_DIR").unwrap_or_else(|| env::var_os("OUT_DIR").unwrap()),
    );
    println!("cargo::rustc-env=ROSTRA_SHARE_DIR={}", out_dir.display());
    println!("cargo:rerun-if-env-changed=ROSTRA_SHARE_DIR");

    let assets_out_dir = out_dir.join("assets");

    std::fs::create_dir_all(&assets_out_dir).expect("Create out assets dir");
    // Do not retain a previously supplied module after a clean native-only
    // build.
    let module_out = assets_out_dir.join("browser-identity.wasm");
    if module_out.exists() {
        std::fs::remove_file(&module_out).expect("Remove stale browser identity module");
    }

    copy_files(&PathBuf::from("assets"), &assets_out_dir);
    for (file, version_env) in [
        ("style.css", "ROSTRA_STYLE_ASSET_VERSION"),
        ("nojs.css", "ROSTRA_NOJS_ASSET_VERSION"),
    ] {
        let mut version = std::collections::hash_map::DefaultHasher::new();
        std::fs::read(assets_out_dir.join(file))
            .expect("Read packaged stylesheet")
            .hash(&mut version);
        println!("cargo:rustc-env={version_env}={:016x}", version.finish());
    }
    println!("cargo:rerun-if-env-changed=ROSTRA_BROWSER_IDENTITY_WASM");
    if let Some(wasm) = env::var_os("ROSTRA_BROWSER_IDENTITY_WASM") {
        println!("cargo:rerun-if-changed={}", Path::new(&wasm).display());
        std::fs::copy(wasm, assets_out_dir.join("browser-identity.wasm"))
            .expect("Copy browser identity WASM");
    }
    if !module_out.exists() {
        println!(
            "cargo:warning=Browser signing WASM is missing. For the web UI run just build-browser-identity before cargo build, or use the Nix package. Native-only builds do not need WASM."
        );
    }
    let mut version = std::collections::hash_map::DefaultHasher::new();
    std::fs::read("assets/browser-identity.js")
        .expect("Read identity glue")
        .hash(&mut version);
    std::fs::read(&module_out)
        .unwrap_or_default()
        .hash(&mut version);
    println!(
        "cargo:rustc-env=ROSTRA_IDENTITY_ASSET_VERSION={:016x}",
        version.finish()
    );
}

fn copy_files(src_dir: &Path, dst_dir: &Path) {
    for entry in std::fs::read_dir(src_dir).expect("failed to read dir") {
        let entry = entry.expect("failed to read entry");
        let path = entry.path();
        let src = path.clone();
        let src_rel = path.strip_prefix(src_dir).expect("Must have prefix");
        let dst = dst_dir.join(src_rel);

        println!("Copying {} to {}", src.display(), dst.display());
        if entry.file_type().unwrap().is_dir() {
            create_dir_all(&dst).expect("Failed to create dst directory");
            copy_files(&src, &dst);
        } else {
            std::fs::copy(src, dst).expect("failed to copy file");
        }
    }
}
