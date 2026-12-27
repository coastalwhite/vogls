//! This is a trampoline for CocoTB to use the Python Extension library to simulate.
//!
//! A VPI application such as cocotb starts its own interpreter, so it cannot run inside `python`.
//! It also needs the `vpi_*` functions to be global symbols. This loads the libpython that the
//! extension needs, then the extension, and calls its `vogls_vpi_main`.
//!
//! The paths of the two libraries are in `$VOGLS_LIBPYTHON` and `$VOGLS_EXTENSION`, which
//! `vogls.__main__` sets.

use std::error::Error;
use std::ffi::{CStr, CString, OsStr, c_char, c_int, c_void};
use std::process::ExitCode;

cfg_select! {
    unix => {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
    }
    _ => {
        compile_error!("the launcher is only supported on Unix");
    }
}

const RTLD_NOW: c_int = 2;
const RTLD_GLOBAL: c_int = if cfg!(target_vendor = "apple") {
    0x8
} else {
    0x100
};

unsafe extern "C" {
    fn dlopen(path: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(library: *mut c_void, name: *const c_char) -> *mut c_void;
    fn dlerror() -> *const c_char;
}

type VpiMain = unsafe extern "C" fn(c_int, *const *const c_char) -> c_int;

/// Loads the library at `path` with its symbols visible to the libraries loaded after it.
fn load(path: &OsStr) -> Result<*mut c_void, Box<dyn Error>> {
    let path = CString::new(path.as_bytes())?;
    // SAFETY: Runs the initializers of libpython or of the extension, which are sound to run.
    let library = unsafe { dlopen(path.as_ptr(), RTLD_NOW | RTLD_GLOBAL) };
    if library.is_null() {
        // SAFETY: `dlopen` just failed, so there is an error, which is a C string.
        let error = unsafe { CStr::from_ptr(dlerror()) };
        return Err(error.to_string_lossy().into());
    }
    Ok(library)
}

fn main() -> Result<ExitCode, Box<dyn Error>> {
    let libpython = std::env::var_os("VOGLS_LIBPYTHON")
        .ok_or("VOGLS_LIBPYTHON is not set: run `vogls` instead of this launcher")?;
    load(&libpython)?;

    let extension = std::env::var_os("VOGLS_EXTENSION")
        .ok_or("VOGLS_EXTENSION is not set: run `vogls` instead of this launcher")?;
    let extension = load(&extension)?;
    // SAFETY: `extension` is a loaded library, and the name is a C string.
    let entry = unsafe { dlsym(extension, c"vogls_vpi_main".as_ptr()) };
    if entry.is_null() {
        return Err("the extension has no `vogls_vpi_main`".into());
    }
    // SAFETY: The extension defines `vogls_vpi_main` with this signature.
    let entry = unsafe { std::mem::transmute::<*mut c_void, VpiMain>(entry) };

    // Add the NULL-terminator byte.
    let args = std::env::args_os()
        .map(|arg| CString::new(arg.into_vec()))
        .collect::<Result<Vec<_>, _>>()?;
    let argv: Vec<_> = args.iter().map(|arg| arg.as_ptr()).collect();

    // SAFETY: `argv` has `argv.len()` C strings, which live until after the call.
    let code = unsafe { entry(argv.len() as c_int, argv.as_ptr()) };

    // As with `exit`, only the low byte reaches the parent process.
    Ok(ExitCode::from(code as u8))
}
