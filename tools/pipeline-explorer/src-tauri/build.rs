fn main() {
    // Read with `option_env!` in `main.rs`; set by the flake's dev shell.
    println!("cargo:rerun-if-env-changed=PIPELINE_EXPLORER_GSETTINGS_DIRS");
    tauri_build::build();
}
