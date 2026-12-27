mod extern_fns;
mod ffi;
mod load;
mod objects;
mod pattern;
mod plugin;
mod runtime;
mod tree;
mod value;

use std::ffi::CStr;

pub use load::VpiLibrary;
pub use plugin::VpiPlugin;
pub use runtime::StartupRoutine;

pub(crate) const PRODUCT: &CStr = c"Vogls";
pub(crate) const VERSION: &CStr = c"0.1.0";
