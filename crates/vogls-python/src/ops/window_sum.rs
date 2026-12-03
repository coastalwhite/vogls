//! Sums of the values of an array over windows of the times in another.

use pyo3::PyResult;
use pyo3::exceptions::{PyOverflowError, PyValueError};

use crate::array::{Array, UIntArray};
use crate::buffer::Buffer;

/// The sum of `on[i]` over each window of `by[i]`: `[start + k * width, start + (k + 1) * width)`,
/// with the last window cut off at `end`. `by` must be sorted, as the times of a trace are.
pub fn window_sum(on: &Array, by: &Array, width: u64, start: u64, end: u64) -> PyResult<Array> {
    let (Array::UInts(UIntArray::U64(on)), Array::UInts(UIntArray::U64(by))) = (on, by) else {
        // `sum += on[i]` accumulates, so a narrower dtype would overflow.
        let other = if matches!(on, Array::UInts(UIntArray::U64(_))) {
            by
        } else {
            on
        };
        return Err(super::unsupported("window_sum", other.data_type()));
    };
    if width == 0 {
        return Err(PyValueError::new_err("window_sum width must be positive"));
    }
    if start > end {
        return Err(PyValueError::new_err(format!(
            "window_sum start ({start}) is after end ({end})"
        )));
    }
    if on.len() != by.len() {
        return Err(PyValueError::new_err(format!(
            "window_sum needs arrays of the same length, got {} and {}",
            on.len(),
            by.len()
        )));
    }
    if !by.is_sorted() {
        return Err(PyValueError::new_err("window_sum needs sorted times"));
    }

    let num_windows = (end - start).div_ceil(width);
    // Skip everything before the first window.
    let mut i = by.partition_point(|&t| t < start);
    let sums = (1..=num_windows)
        .map(|k| {
            // Saturates where `start + k * width` would overflow, which is past `end` anyway.
            let window_end = width.saturating_mul(k).saturating_add(start).min(end);
            let mut sum = 0u64;
            while let Some(&t) = by.get(i)
                && t < window_end
            {
                sum = sum.checked_add(on[i]).ok_or_else(|| {
                    PyOverflowError::new_err("window_sum: a sum overflows uint64")
                })?;
                i += 1;
            }
            Ok(sum)
        })
        .collect::<PyResult<Buffer<u64>>>()?;

    Ok(Array::UInts(UIntArray::U64(sums)))
}
