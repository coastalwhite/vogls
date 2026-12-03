//! The Shannon entropy of the values in an array.

use pyo3::PyResult;
use vogls::utils::IndexMap;

use crate::array::{Array, UIntElement};

/// `-sum(p * log2(p))` over probabilities `p` that already sum to one.
pub(crate) fn prenormalized_entropy(iter: impl Iterator<Item = f64>) -> f64 {
    -iter.map(|v| v * v.log2()).sum::<f64>()
}

/// The entropy, in bits, of the distribution of the values in an unsigned integer array.
pub fn entropy(input: &Array) -> PyResult<f64> {
    let Array::UInts(data) = input else {
        return Err(super::unsupported("entropy", input.data_type()));
    };

    let mut unique_counts = IndexMap::<u64, u64>::default();
    with_match_uint_type!(data.ty(), |$T| {
        for &v in data.as_slice::<$T>() {
            *unique_counts.entry(v.to_u64()).or_default() += 1;
        }
    });

    Ok(prenormalized_entropy(
        unique_counts
            .iter_values()
            .map(|&v| v as f64 / data.len() as f64),
    ))
}
