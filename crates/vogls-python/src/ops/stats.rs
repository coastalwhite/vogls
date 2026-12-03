//! Statistics between two unsigned integer arrays.

use pyo3::PyResult;
use pyo3::exceptions::PyValueError;
use vogls::utils::IndexMap;

use crate::array::{Array, UIntArray, UIntElement};
use crate::ops::entropy::prenormalized_entropy;

/// Both inputs as unsigned integer arrays, else an error naming `op`.
fn uint_pair<'a>(
    op: &str,
    lhs: &'a Array,
    rhs: &'a Array,
) -> PyResult<(&'a UIntArray, &'a UIntArray)> {
    match (lhs, rhs) {
        (Array::UInts(l), Array::UInts(r)) => Ok((l, r)),
        (Array::UInts(_), other) | (other, _) => Err(super::unsupported(op, other.data_type())),
    }
}

/// Both inputs, which must be paired element by element, as unsigned integer arrays.
fn paired_uints<'a>(
    op: &str,
    lhs: &'a Array,
    rhs: &'a Array,
) -> PyResult<(&'a UIntArray, &'a UIntArray)> {
    let (l, r) = uint_pair(op, lhs, rhs)?;
    if l.len() != r.len() {
        return Err(PyValueError::new_err(format!(
            "{op} needs arrays of the same length, got {} and {}",
            l.len(),
            r.len()
        )));
    }
    Ok((l, r))
}

/// The mean and the sum of squared deviations of the samples, preprocessed for a t-test of
/// the given `order`.
///
/// Generic over the element width, so `with_match_uint_type!` monomorphizes one copy per width
/// and the three passes below run over a concrete `&[uN]`.
fn moment_stats<T: UIntElement>(data: &[T], order: u32) -> (f64, f64) {
    let n = data.len() as f64;
    let mean = data.iter().map(|&v| v.to_u64() as f64).sum::<f64>() / n;

    // Standard deviation is only needed to standardise orders >= 3.
    let std = if order >= 3 {
        let var = data
            .iter()
            .map(|&v| (v.to_u64() as f64 - mean).powi(2))
            .sum::<f64>()
            / n;
        var.sqrt()
    } else {
        1.0
    };

    // Pre-process each raw sample into the statistic whose group means we
    // ultimately compare with the t-test.
    let preprocess = |v: u64| -> f64 {
        let centered = v as f64 - mean;
        match order {
            1 => v as f64,
            2 => centered * centered,
            d => (centered / std).powi(d as i32),
        }
    };

    let preprocessed: Vec<f64> = data.iter().map(|&v| preprocess(v.to_u64())).collect();
    let pmean = preprocessed.iter().sum::<f64>() / n;
    let psumsq = preprocessed
        .iter()
        .map(|&t| (t - pmean).powi(2))
        .sum::<f64>();
    (pmean, psumsq)
}

/// Welch's t-test between the two groups of samples, for the statistical moment `order`.
pub fn welch_t_test(lhs: &Array, rhs: &Array, order: u32) -> PyResult<f64> {
    if order < 1 {
        return Err(PyValueError::new_err(format!(
            "`order` must be >= 1, got {order}"
        )));
    }
    let (ldata, rdata) = uint_pair("welch_t_test", lhs, rhs)?;

    let (lmean, lsumsq) =
        with_match_uint_type!(ldata.ty(), |$T| moment_stats(ldata.as_slice::<$T>(), order));
    let (rmean, rsumsq) =
        with_match_uint_type!(rdata.ty(), |$T| moment_stats(rdata.as_slice::<$T>(), order));

    let numerator = lmean - rmean;
    let denominator =
        (lsumsq / (ldata.len() as f64).powi(2) + rsumsq / (rdata.len() as f64).powi(2)).sqrt();
    Ok(numerator / denominator)
}

const NUM_BREAKS: usize = 64;

/// The index of the equal-width bin, out of [`NUM_BREAKS`], of each element.
fn cut<T: UIntElement>(data: &[T]) -> Vec<u64> {
    let (Some(min), Some(max)) = (
        data.iter().map(|&v| v.to_u64()).min(),
        data.iter().map(|&v| v.to_u64()).max(),
    ) else {
        return Vec::new();
    };

    let min = min as f64;
    let max = max as f64;
    let width = (max - min) / (NUM_BREAKS as f64);

    data.iter()
        .map(|&v| {
            let v = v.to_u64() as f64;
            if v.is_nan() || v.is_infinite() {
                return 0;
            }

            let idx = ((v - min) / width).floor() as u64;
            idx.min(NUM_BREAKS as u64 - 1)
        })
        .collect()
}

/// The mutual information, in bits, between the paired elements of the two arrays, each
/// binned into [`NUM_BREAKS`] equal-width bins.
pub fn mutual_information(lhs: &Array, rhs: &Array) -> PyResult<f64> {
    let (lhs, rhs) = paired_uints("mutual_information", lhs, rhs)?;

    let bins_a = with_match_uint_type!(lhs.ty(), |$T| cut(lhs.as_slice::<$T>()));
    let bins_b = with_match_uint_type!(rhs.ty(), |$T| cut(rhs.as_slice::<$T>()));

    let mut da = IndexMap::<u64, u64>::default();
    let mut db = IndexMap::<u64, u64>::default();
    let mut dab = IndexMap::<(u64, u64), u64>::default();
    for (&a, &b) in bins_a.iter().zip(&bins_b) {
        *da.entry(a).or_default() += 1;
        *db.entry(b).or_default() += 1;
        *dab.entry((a, b)).or_default() += 1;
    }

    // Rely on the fact:
    // I(X, Y)
    //   = H(X) - H(X|Y)
    //   = H(X) + H(Y) - H(X,Y)
    let length_f = lhs.len() as f64;
    let dae = prenormalized_entropy(da.iter_values().map(|&v| v as f64 / length_f));
    let dbe = prenormalized_entropy(db.iter_values().map(|&v| v as f64 / length_f));
    let dabe = prenormalized_entropy(dab.iter_values().map(|&v| v as f64 / length_f));
    Ok(dae + dbe - dabe)
}

fn mean<T: UIntElement>(data: &[T]) -> f64 {
    data.iter().map(|&v| v.to_u64() as f64).sum::<f64>() / data.len() as f64
}

fn centered_norm<T: UIntElement>(data: &[T], mean: f64) -> f64 {
    data.iter()
        .map(|&v| (v.to_u64() as f64 - mean).powi(2))
        .sum::<f64>()
        .sqrt()
}

/// The only two-array loop here, hence the one use of the 16-arm pair macro.
fn centered_covariance<T: UIntElement, U: UIntElement>(
    lhs: &[T],
    rhs: &[U],
    lmean: f64,
    rmean: f64,
) -> f64 {
    lhs.iter()
        .zip(rhs.iter())
        .map(|(&l, &r)| (l.to_u64() as f64 - lmean) * (r.to_u64() as f64 - rmean))
        .sum::<f64>()
}

/// The Pearson correlation coefficient between the paired elements of the two arrays.
pub fn pearson_corr(lhs: &Array, rhs: &Array) -> PyResult<f64> {
    let (ldata, rdata) = paired_uints("pearson_corr", lhs, rhs)?;

    let lmean = with_match_uint_type!(ldata.ty(), |$T| mean(ldata.as_slice::<$T>()));
    let rmean = with_match_uint_type!(rdata.ty(), |$T| mean(rdata.as_slice::<$T>()));

    let lstd = with_match_uint_type!(ldata.ty(), |$T| centered_norm(ldata.as_slice::<$T>(), lmean));
    let rstd = with_match_uint_type!(rdata.ty(), |$T| centered_norm(rdata.as_slice::<$T>(), rmean));

    let covar = with_match_uint_type_pair!(ldata.ty(), rdata.ty(), |$T, $U| {
        centered_covariance(
            ldata.as_slice::<$T>(),
            rdata.as_slice::<$U>(),
            lmean,
            rmean,
        )
    });

    Ok(covar / (lstd * rstd))
}
