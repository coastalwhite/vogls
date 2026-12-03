//! The operations on arrays, computed eagerly.

use pyo3::PyErr;
use pyo3::exceptions::PyValueError;

use crate::array::DataType;

pub mod entropy;
pub mod expand;
pub mod minmax;
pub mod noise;
pub mod quantize;
pub mod stats;
pub mod window_sum;

/// The error for `op` on an array of a dtype it does not support.
pub(crate) fn unsupported(op: &str, data: DataType) -> PyErr {
    PyValueError::new_err(format!("{op} does not support an array of {data}"))
}
