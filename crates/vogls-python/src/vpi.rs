//! The entry point of the launcher, see `launcher/main.rs`.
//!
//! The extension also exports the `vpi_*` functions of `vogls-vpi`, for the VPI application.

use std::ffi::{CStr, OsStr, c_char, c_int};
use std::os::unix::ffi::OsStrExt;

/// Runs the command-line interface with the arguments `argv`, and returns its exit code.
///
/// This does not use Python: the interpreter is not running, unless the VPI application starts it.
///
/// # Safety
///
/// `argv` must point to `argc` C strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vogls_vpi_main(argc: c_int, argv: *const *const c_char) -> c_int {
    let args = (0..argc as usize).map(|i| {
        // SAFETY: Guaranteed by the caller.
        let arg = unsafe { CStr::from_ptr(*argv.add(i)) };
        OsStr::from_bytes(arg.to_bytes()).to_os_string()
    });
    vogls_cli::main(args)
}
