//! The data behind the Python `Array` and `Value`: numeric arrays and scalars of a fixed dtype.

use std::fmt;
use std::num::NonZeroU32;

use vogls::Bits;

use crate::buffer::Buffer;

/// The storage width of an unsigned integer dtype.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum UIntType {
    U8,
    U16,
    U32,
    U64,
}

/// The type of the elements of an [`Array`], or of a [`Value`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DataType {
    Float,
    Int,
    UInt(UIntType),
    /// Bit vectors of the given width.
    Bits(NonZeroU32),
}

impl UIntType {
    pub const fn max_value(&self) -> u64 {
        match self {
            Self::U8 => u8::MAX as u64,
            Self::U16 => u16::MAX as u64,
            Self::U32 => u32::MAX as u64,
            Self::U64 => u64::MAX,
        }
    }

    /// The numpy `typestr` for this width.
    pub fn type_str(&self) -> &'static str {
        match self {
            Self::U8 => "|u1",
            Self::U16 => "<u2",
            Self::U32 => "<u4",
            Self::U64 => "<u8",
        }
    }
}

impl DataType {
    /// The numpy `typestr`, or `None` for bit vectors, which numpy has no dtype for.
    pub fn type_str(&self) -> Option<&'static str> {
        match self {
            DataType::Float => Some("<f8"),
            DataType::Int => Some("<i8"),
            DataType::UInt(width) => Some(width.type_str()),
            DataType::Bits(_) => None,
        }
    }
}

impl fmt::Display for DataType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DataType::Float => f.write_str("float64"),
            DataType::Int => f.write_str("int64"),
            DataType::UInt(UIntType::U8) => f.write_str("uint8"),
            DataType::UInt(UIntType::U16) => f.write_str("uint16"),
            DataType::UInt(UIntType::U32) => f.write_str("uint32"),
            DataType::UInt(UIntType::U64) => f.write_str("uint64"),
            DataType::Bits(width) => write!(f, "{width}-bit vector"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Array {
    Floats(Buffer<f64>),
    Ints(Buffer<i64>),
    UInts(UIntArray),
    /// The elements packed back to back, each the given number of bits wide.
    Bits(Bits, NonZeroU32),
}

/// Width-tagged unsigned integer storage.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum UIntArray {
    U8(Buffer<u8>),
    U16(Buffer<u16>),
    U32(Buffer<u32>),
    U64(Buffer<u64>),
}

pub trait UIntElement: Copy {
    fn to_u64(self) -> u64;

    /// Get a value from a `u64`.
    fn from_u64(value: u64) -> Self;

    /// The buffer of a [`UIntArray`] whose width is `Self`, else `None`.
    fn from_uint_array(array: &UIntArray) -> Option<&Buffer<Self>>;

    fn into_uint_array(buffer: Buffer<Self>) -> UIntArray;

    fn into_uint_value(self) -> UIntValue;
}

// The widening and narrowing expressions are passed in rather than written as
// `as` casts in the macro body, so that the `u64` arm does not become an
// `unnecessary_cast`.
macro_rules! impl_uint_element {
    ($t:ty, $variant:ident, |$slf:ident| $to_u64:expr, |$value:ident| $from_u64:expr) => {
        impl UIntElement for $t {
            #[inline(always)]
            fn to_u64($slf) -> u64 {
                $to_u64
            }
            #[inline(always)]
            fn from_u64($value: u64) -> Self {
                let narrowed = $from_u64;
                debug_assert_eq!(
                    <Self as UIntElement>::to_u64(narrowed),
                    $value,
                    "value does not fit the target width"
                );
                narrowed
            }
            fn from_uint_array(array: &UIntArray) -> Option<&Buffer<Self>> {
                match array {
                    UIntArray::$variant(items) => Some(items),
                    _ => None,
                }
            }
            fn into_uint_array(buffer: Buffer<Self>) -> UIntArray {
                UIntArray::$variant(buffer)
            }
            #[inline(always)]
            fn into_uint_value(self) -> UIntValue {
                UIntValue::$variant(self)
            }
        }
    };
}
impl_uint_element!(u8, U8, |self| self as u64, |value| value as u8);
impl_uint_element!(u16, U16, |self| self as u64, |value| value as u16);
impl_uint_element!(u32, U32, |self| self as u64, |value| value as u32);
impl_uint_element!(u64, U64, |self| self, |value| value);

impl UIntArray {
    pub fn len(&self) -> usize {
        match self {
            Self::U8(items) => items.len(),
            Self::U16(items) => items.len(),
            Self::U32(items) => items.len(),
            Self::U64(items) => items.len(),
        }
    }

    pub fn zeros(ty: UIntType, len: usize) -> Self {
        with_match_uint_type!(ty, |$T| {
            <$T as UIntElement>::into_uint_array(Buffer::from_vec(vec![0; len]))
        })
    }

    /// The backing slice at a statically-known width.
    ///
    /// Panics if `T` is not this array's width.
    pub fn as_slice<T: UIntElement>(&self) -> &[T] {
        T::from_uint_array(self)
            .expect("as_slice called with a width other than the array's own")
            .as_slice()
    }

    pub fn ty(&self) -> UIntType {
        match self {
            Self::U8(_) => UIntType::U8,
            Self::U16(_) => UIntType::U16,
            Self::U32(_) => UIntType::U32,
            Self::U64(_) => UIntType::U64,
        }
    }

    pub fn as_byte_ptr(&self) -> *const u8 {
        match self {
            Self::U8(items) => items.as_ptr().cast(),
            Self::U16(items) => items.as_ptr().cast(),
            Self::U32(items) => items.as_ptr().cast(),
            Self::U64(items) => items.as_ptr().cast(),
        }
    }

    pub fn get(&self, idx: usize) -> UIntValue {
        match self {
            Self::U8(items) => UIntValue::U8(items[idx]),
            Self::U16(items) => UIntValue::U16(items[idx]),
            Self::U32(items) => UIntValue::U32(items[idx]),
            Self::U64(items) => UIntValue::U64(items[idx]),
        }
    }
}

/// A numeric element type that can be added, for [`crate::ops::expand`].
pub trait Primitive: Copy {
    /// `self + other`, or `None` if it overflows.
    fn checked_add(self, other: Self) -> Option<Self>;
}
impl Primitive for f64 {
    fn checked_add(self, other: Self) -> Option<Self> {
        Some(self + other)
    }
}
impl Primitive for i64 {
    fn checked_add(self, other: Self) -> Option<Self> {
        i64::checked_add(self, other)
    }
}
impl Primitive for u64 {
    fn checked_add(self, other: Self) -> Option<Self> {
        u64::checked_add(self, other)
    }
}

impl Array {
    pub fn len(&self) -> usize {
        match self {
            Self::Floats(items) => items.len(),
            Self::Ints(items) => items.len(),
            Self::UInts(items) => items.len(),
            Self::Bits(bits, stride) => (bits.size().get() / stride.get()) as usize,
        }
    }

    pub fn as_byte_ptr(&self) -> *const u8 {
        match self {
            Array::Floats(vs) => vs.as_ptr().cast(),
            Array::Ints(vs) => vs.as_ptr().cast(),
            Array::UInts(vs) => vs.as_byte_ptr(),
            Array::Bits(vs, _) => vs.as_u64_slice().as_ptr().cast(),
        }
    }

    /// The element at `idx`, which must be in bounds.
    pub fn get(&self, idx: usize) -> Value {
        match self {
            Array::Floats(i) => Value::Float(i[idx]),
            Array::Ints(i) => Value::Int(i[idx]),
            Array::UInts(i) => Value::UInt(i.get(idx)),
            Array::Bits(i, stride) => Value::Bits(i.slicex(idx as u32 * stride.get(), *stride)),
        }
    }

    pub fn data_type(&self) -> DataType {
        match self {
            Self::Floats(..) => DataType::Float,
            Self::Ints(..) => DataType::Int,
            Self::UInts(d) => DataType::UInt(d.ty()),
            Self::Bits(.., stride) => DataType::Bits(*stride),
        }
    }
}

/// An unsigned integer together with its storage width.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UIntValue {
    U8(u8),
    U16(u16),
    U32(u32),
    U64(u64),
}

impl UIntValue {
    pub fn to_u64(self) -> u64 {
        match self {
            Self::U8(v) => v as u64,
            Self::U16(v) => v as u64,
            Self::U32(v) => v as u64,
            Self::U64(v) => v,
        }
    }

    pub fn ty(self) -> UIntType {
        match self {
            Self::U8(_) => UIntType::U8,
            Self::U16(_) => UIntType::U16,
            Self::U32(_) => UIntType::U32,
            Self::U64(_) => UIntType::U64,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Float(f64),
    Int(i64),
    UInt(UIntValue),
    Bits(Bits),
}

impl Value {
    /// An array of `n` copies of this value.
    pub fn repeat(&self, n: usize) -> Array {
        match self {
            Self::Float(v) => Array::Floats(Buffer::from_vec(vec![*v; n])),
            Self::Int(v) => Array::Ints(Buffer::from_vec(vec![*v; n])),
            Self::UInt(v) => Array::UInts(match *v {
                UIntValue::U8(v) => UIntArray::U8(Buffer::from_vec(vec![v; n])),
                UIntValue::U16(v) => UIntArray::U16(Buffer::from_vec(vec![v; n])),
                UIntValue::U32(v) => UIntArray::U32(Buffer::from_vec(vec![v; n])),
                UIntValue::U64(v) => UIntArray::U64(Buffer::from_vec(vec![v; n])),
            }),
            Self::Bits(v) => {
                // @Performance: This is horrendous.
                let mut acc = v.clone();
                for _ in 1..n {
                    acc = Bits::concatenate(&acc, v);
                }
                Array::Bits(acc, v.size())
            }
        }
    }

    pub fn data_type(&self) -> DataType {
        match self {
            Self::Float(_) => DataType::Float,
            Self::Int(_) => DataType::Int,
            Self::UInt(v) => DataType::UInt(v.ty()),
            Self::Bits(bits) => DataType::Bits(bits.size()),
        }
    }
}
