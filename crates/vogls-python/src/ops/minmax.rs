//! The extremes of an array.

use std::cmp::Ordering;
use std::num::NonZeroU32;

use vogls::Bits;

use crate::array::{Array, UIntElement, Value};

/// The smallest and largest item of `items`, or `None` if it is empty.
fn minmax<T: Copy + PartialOrd>(mut items: impl Iterator<Item = T>) -> Option<(T, T)> {
    let first = items.next()?;
    Some(items.fold((first, first), |(lo, hi), v| {
        (if v < lo { v } else { lo }, if v > hi { v } else { hi })
    }))
}

/// The extremes of a packed bit-vector array, compared as unsigned magnitudes.
///
/// Elements containing `x` or `z` are skipped: a value that is not fully known
/// has no place in a min/max, and skipping them keeps the result fully known, so
/// callers can convert it to a number. `None` when no element qualifies.
fn bits_extremes(bits: &Bits, stride: NonZeroU32, len: usize) -> Option<(Bits, Bits)> {
    let mut extremes: Option<(Bits, Bits)> = None;

    for i in 0..len {
        let item = bits.slicex(i as u32 * stride.get(), stride);
        if item.contains_special() {
            continue;
        }

        extremes = Some(match extremes {
            None => (item.clone(), item),
            Some((lo, hi)) => {
                // Both operands are fully known, so neither comparison is ever
                // undetermined; `None` is treated as "keep what we have".
                let lo = match item.unsigned_cmp(&lo) {
                    Some(Ordering::Less) => item.clone(),
                    _ => lo,
                };
                let hi = match item.unsigned_cmp(&hi) {
                    Some(Ordering::Greater) => item,
                    _ => hi,
                };
                (lo, hi)
            }
        });
    }

    extremes
}

impl Array {
    /// The smallest and largest value in a single pass, or `None` when there is none.
    pub fn minmax(&self) -> Option<(Value, Value)> {
        match self {
            Array::Floats(items) => {
                minmax(items.iter().copied()).map(|(lo, hi)| (Value::Float(lo), Value::Float(hi)))
            }
            Array::Ints(items) => {
                minmax(items.iter().copied()).map(|(lo, hi)| (Value::Int(lo), Value::Int(hi)))
            }
            Array::UInts(items) => with_match_uint_type!(items.ty(), |$T| {
                minmax(items.as_slice::<$T>().iter().copied()).map(|(lo, hi)| {
                    (Value::UInt(lo.into_uint_value()), Value::UInt(hi.into_uint_value()))
                })
            }),
            Array::Bits(bits, stride) => bits_extremes(bits, *stride, self.len())
                .map(|(lo, hi)| (Value::Bits(lo), Value::Bits(hi))),
        }
    }
}
