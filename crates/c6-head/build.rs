fn main() {
    println!("cargo:rerun-if-env-changed=C6_UI_PREBUILT");
    println!("cargo:rerun-if-env-changed=C6_UI_PLACEHOLDER");
    println!("cargo:rerun-if-env-changed=UI_CARGO_PROFILE");
    // Recheck prebuilt provenance across CI/cache and version boundaries,
    // even when no Rust source or asset bytes changed.
    println!("cargo:rerun-if-env-changed=GITHUB_SHA");
    println!("cargo:rerun-if-env-changed=C6_BUILD_VERSION");
    let placeholder = std::env::var("C6_UI_PLACEHOLDER").as_deref() == Ok("1");
    let prebuilt = std::env::var("C6_UI_PREBUILT").as_deref() == Ok("1");
    assert!(!(placeholder && prebuilt), "placeholder and prebuilt UI modes are mutually exclusive");
    // This is an integrity gate, not a size gate. scripts/ui-size.sh only
    // reports measurements; byte growth must never prevent embedding a UI.
    if prebuilt || placeholder {
        println!("cargo:rerun-if-changed=../c6-ui/ui-manifest.json");
        println!("cargo:rerun-if-changed=../../scripts/ui-artifact.py");
        let status = std::process::Command::new("python3")
            .args(["scripts/ui-artifact.py", if placeholder { "placeholder-verify" } else { "verify" }])
            .current_dir("../..")
            .status()
            .expect("prebuilt UI verification requires python3");
        assert!(status.success(), "UI is missing or mismatched for the selected mode; refusing to embed it");
    } else {
        assert!(!std::path::Path::new("../c6-ui/dist/.c6-ui-placeholder").exists(), "placeholder UI requires explicit placeholder mode");
    }
    // The web UI is embedded with rust-embed; rebuild when `make ui` changes it.
    // A missing watched path is always dirty in Cargo. Until dist exists,
    // watch its existing parent so creating it still triggers a rebuild.
    let ui = std::path::Path::new("../c6-ui");
    let dist = ui.join("dist");
    let watch = if dist.is_dir() { &dist } else { ui };
    println!("cargo:rerun-if-changed={}", watch.display());
    if dist.is_dir() {
        watch_files(&dist);
    }
}

fn watch_files(dir: &std::path::Path) {
    for entry in std::fs::read_dir(dir).expect("read embedded UI directory") {
        let path = entry.expect("read embedded UI entry").path();
        println!("cargo:rerun-if-changed={}", path.display());
        if path.is_dir() {
            watch_files(&path);
        }
    }
}
