use std::cfg_select;
use std::path::Path;

use libloading::Library;

use crate::runtime::StartupRoutine;

/// A VPI application, its startup routines, and the library that they are in.
///
/// Dropping this unloads the library. A simulation keeps the libraries of its applications until it
/// is dropped.
pub struct VpiLibrary {
    startup: Vec<StartupRoutine>,

    /// Keeps the code of the application loaded. `None` if it is part of this program.
    _lib: Option<Library>,
}

impl VpiLibrary {
    /// Loads the VPI application at `path`.
    ///
    /// # Safety
    ///
    /// This runs the initializers of the library and reads its startup routines, and dropping the
    /// result runs its finalizers and unloads it. The caller must make sure that:
    ///
    /// - The library is a VPI application. This includes `vlog_startup_routines` which is
    ///   a null-terminated array of startup routines.
    /// - Its initializers are sound to run here, and its finalizers on any thread that drops the
    ///   result.
    /// - Nothing uses the library after that. The simulation does not, but threads of the
    ///   application or other libraries could.
    pub unsafe fn load(path: &Path) -> Result<Self, String> {
        let to_err = |error: libloading::Error| {
            // The `Display` of the error is e.g. "dlopen failed", its source is the reason.
            match std::error::Error::source(&error) {
                Some(source) => format!("{}: {error}: {source}", path.display()),
                None => format!("{}: {error}", path.display()),
            }
        };
        let lib: Library = cfg_select! {
            unix => {{
                use libloading::os::unix::{Library, RTLD_GLOBAL, RTLD_NOW};
                // SAFETY: Running the initializers is part of the contract of this function.
                unsafe { Library::open(Some(path), RTLD_NOW | RTLD_GLOBAL) }.map(Into::into)
            }},
            _ => {{
                // SAFETY: As above.
                unsafe { Library::new(path) }
            }},
        }
        .map_err(to_err)?;

        // SAFETY: `vlog_startup_routines` is an array of function pointers that ends with null.
        let routines = unsafe { lib.get(c"vlog_startup_routines") };
        let routines = routines.map_err(to_err)?;
        let routines: *const Option<StartupRoutine> = *routines;

        let mut startup = Vec::new();
        // SAFETY: See above.
        while let Some(routine) = unsafe { routines.add(startup.len()).read() } {
            startup.push(routine);
        }

        Ok(Self {
            startup,
            _lib: Some(lib),
        })
    }

    /// An application that is part of this program, instead of a library that is loaded.
    pub fn from_routines(startup: Vec<StartupRoutine>) -> Self {
        Self {
            startup,
            _lib: None,
        }
    }

    pub(crate) fn startup(&self) -> &[StartupRoutine] {
        &self.startup
    }
}
