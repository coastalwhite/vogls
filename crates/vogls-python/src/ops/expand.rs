//! All pairwise sums of the elements of an array.

use pyo3::PyResult;
use pyo3::exceptions::PyOverflowError;

use crate::array::{Array, Primitive, UIntArray};
use crate::buffer::Buffer;

/// The number of pairs of `size` elements.
fn output_size(size: usize) -> Option<usize> {
    if size == 0 {
        return Some(0);
    }

    Some(size.checked_mul(size - 1)? >> 1)
}

fn expand_primitive<T: Primitive>(data: &[T]) -> PyResult<Buffer<T>> {
    // @TODO: Generalize across degrees

    let output_length = output_size(data.len())
        .ok_or_else(|| PyOverflowError::new_err("expand: too many pairs"))?;
    let mut out = Vec::with_capacity(output_length);

    for (i, &x) in data.iter().enumerate() {
        for &y in &data[i + 1..] {
            let sum = x
                .checked_add(y)
                .ok_or_else(|| PyOverflowError::new_err("expand: a sum overflows the dtype"))?;
            out.push(sum);
        }
    }

    Ok(Buffer::from_vec(out))
}

/// `x[i] + x[j]` for every `i < j`, in order. Narrow unsigned widths are rejected, since their
/// sums would overflow, and a sum that overflows int64 or uint64 is an error.
pub fn expand(input: &Array) -> PyResult<Array> {
    Ok(match input {
        Array::Floats(vs) => Array::Floats(expand_primitive(vs.as_slice())?),
        Array::Ints(vs) => Array::Ints(expand_primitive(vs.as_slice())?),
        Array::UInts(UIntArray::U64(vs)) => {
            Array::UInts(UIntArray::U64(expand_primitive(vs.as_slice())?))
        }
        Array::UInts(_) | Array::Bits(..) => {
            return Err(super::unsupported("expand", input.data_type()));
        }
    })
}
