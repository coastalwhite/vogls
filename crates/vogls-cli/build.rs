fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // The VPI libraries that `--vpi` loads call the `vpi_*` functions of the executable.
    if std::env::var_os("CARGO_FEATURE_VPI").is_some() {
        println!("cargo:rustc-link-arg-bins=-rdynamic");
    }
}
