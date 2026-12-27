//! Compiles the launcher into `OUT_DIR`, from where maturin adds it to the wheel, see
//! `tool.maturin.include` in `pyproject.toml`. Maturin only builds the library of this crate.

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=launcher/main.rs");
    if env::var_os("CARGO_CFG_UNIX").is_none() {
        return;
    }

    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("vogls-launcher");
    let mut rustc = Command::new(env::var_os("RUSTC").unwrap());
    rustc
        .args(["--edition=2024", "--crate-name=vogls_launcher"])
        .args(["-Copt-level=s", "-Cpanic=abort", "-Cstrip=symbols"])
        .arg("--target")
        .arg(env::var_os("TARGET").unwrap())
        .arg("-o")
        .arg(out)
        .arg("launcher/main.rs");
    if let Some(linker) = env::var_os("RUSTC_LINKER") {
        let mut arg = std::ffi::OsString::from("-Clinker=");
        arg.push(linker);
        rustc.arg(arg);
    }
    let status = rustc.status().expect("failed to run rustc");
    assert!(status.success(), "failed to compile the launcher");
}
