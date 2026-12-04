fn main() {
    println!("cargo:rerun-if-env-changed=C6_UI_PREBUILT");
    println!("cargo:rerun-if-env-changed=UI_CARGO_PROFILE");
    // Recheck prebuilt provenance across CI/cache and version boundaries,
    // even when no Rust source or asset bytes changed.
    println!("cargo:rerun-if-env-changed=GITHUB_SHA");
    println!("cargo:rerun-if-env-changed=C6_BUILD_VERSION");
    if std::env::var("C6_UI_PREBUILT").as_deref() == Ok("1") {
        println!("cargo:rerun-if-changed=../c6-ui/ui-manifest.json");
        println!("cargo:rerun-if-changed=../../scripts/ui-artifact.py");
        let status = std::process::Command::new("python3")
            .args(["scripts/ui-artifact.py", "verify"])
            .current_dir("../..")
            .status()
            .expect("prebuilt UI verification requires python3");
        assert!(status.success(), "prebuilt UI is missing or mismatched; refusing to embed it");
    }
    // The web UI is embedded with rust-embed; rebuild when `make ui` changes it.
    // A missing watched path is always dirty in Cargo. Until dist exists,
    // watch its existing parent so creating it still triggers a rebuild.
    let ui = std::path::Path::new("../c6-ui");
    let dist = ui.join("dist");
    let watch = if dist.is_dir() { &dist } else { ui };
    println!("cargo:rerun-if-changed={}", watch.display());
}
