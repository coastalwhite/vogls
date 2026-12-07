use std::cmp;
use std::fmt::{self};
use std::hash::Hash;
use std::marker::PhantomData;
use std::mem::ManuallyDrop;
use std::num::NonZeroU32;
use std::ops::{Bound, RangeBounds};
use std::ptr::NonNull;

use self::arithmetic::{
    FvLogicValue, fv_contains_high_impedance, fv_contains_special, fv_contains_unknown,
};
use self::format::{BitsDisplay, BitsFormatOptions};
use self::leading_trailing::{tv_leading_ones, tv_leading_zeros};
use self::parse::BitsParseError;
use self::set_subslice::set_with_mask;
use self::truncate::{fv_l_truncate, tv_l_truncate};
use self::util::{mask_size_1to64, saturating_rem, wrapping_u64_pow};

pub mod arena;
pub mod arithmetic;
pub mod bitwise_not;
pub mod comparison;
pub mod concat;
pub mod copyxz;
pub mod edge;
pub mod extend;
pub mod format;
pub mod iter;
pub mod leading_trailing;
pub mod load;
pub mod parse;
#[cfg(test)]
pub mod proptest;
#[cfg(feature = "rand")]
pub mod random;
pub mod reduce;
pub mod select;
pub mod select_merge;
pub mod set_subslice;
pub mod shift;
pub mod six_bit_size;
pub mod slice;
pub mod store;
pub mod truncate;
pub mod util;

pub use six_bit_size::SixBitSize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Mode {
    TwoValue,
    FourValue,
}

impl Mode {
    pub fn mul_nwords(self, nwords: usize) -> usize {
        match self {
            Mode::TwoValue => nwords,
            Mode::FourValue => 2 * nwords,
        }
    }

    pub const fn max_inline_size(self) -> VectorSize {
        VectorSize::new(match self {
            Mode::TwoValue => 64,
            Mode::FourValue => 32,
        })
        .unwrap()
    }

    pub const fn inline_size(self, size: VectorSize) -> Option<SixBitSize> {
        match self {
            Mode::TwoValue if size.get() <= 64 => SixBitSize::new(size.get() as u8),
            Mode::FourValue if size.get() <= 32 => SixBitSize::new(size.get() as u8),
            Mode::TwoValue => None,
            Mode::FourValue => None,
        }
    }
}

/// Literal of a non-zero number of bits that owns its data.
///
/// See [`BitsRef`].
pub type Bits = BitsRef<'static>;

/// Literal of a non-zero number of bits, which may borrow its data for `'a`.
///
/// For smaller sizes (64-bits for two-valued logic and 32-bits for four-valued logic), the data is
/// inlined into the struct. Otherwise, it is represented as `size.div_ceil(64)` u64's (or double
/// that for four-valued logic) in a 8 bytes aligned slice, which is either owned (allocated) or
/// borrowed for `'a`.
///
/// A borrowed [`BitsRef`] is copy-on-write and cannot be mutated in place.
pub struct BitsRef<'a> {
    flags: BitsFlags,

    // @Performance: We can use these padding bits for some smarts.
    // - Constant Value
    // - Arc
    _pad: [u8; 2],

    mode: Mode,
    size: VectorSize,

    /// # Safety
    ///
    /// If size > mode.max_inline_size():
    ///   data is `BitsData::ptr`, where the `ptr` is a valid 8 byte aligned pointer to
    ///   `mode.mul_nwords(size.div_ceil(64))` u64's. The bits for in this slice are stored in
    ///   little-endian byte-order, where only the value the `0..size.get()`-th least-significant
    ///   bits may be non-zero.
    ///
    ///   If `flags.contains(BitsFlags::BORROWED)`, valid for reads for `'a`, never written through
    ///     and never freed.
    ///   Otherwise, the pointer is an owned `Box<[u64]>` allocation.
    /// Otherwise:
    ///   data is `BitsData::inline`, where only the bits `0..size.get()`-th least significant bits
    ///   may be non-zero. `flags & FLAG_BORROWED == 0`.
    data: BitsData,

    _marker: PhantomData<&'a [u64]>,
}

#[derive(Default, Clone, Copy, PartialEq, Eq, Hash)]
struct BitsFlags(u8);

impl BitsFlags {
    const EMPTY: Self = Self(0);

    /// The heap data of a [`BitsRef`] is borrowed instead of owned.
    const BORROWED: Self = Self(1 << 0);

    #[inline(always)]
    fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    fn set(&mut self, flags: BitsFlags, to: bool) {
        if to {
            self.0 |= flags.0;
        } else {
            self.0 &= !flags.0;
        }
    }
}

const _: () = assert!(size_of::<Bits>() == 16);
const _: () = assert!(align_of::<Bits>() == 8);

// SAFETY: A `BitsRef` either owns its data (like `Box<[u64]>`) or borrows it (like `&'a [u64]`),
// both of which are `Send + Sync`.
unsafe impl Send for BitsRef<'_> {}
unsafe impl Sync for BitsRef<'_> {}

macro_rules! as_u64_value_slice {
    ($x:expr, $b:expr) => {{
        $x = [0u64];
        match $b.as_data_ref() {
            BitsDataRef::InlineTv(v) => {
                $x[0] = v;
                &$x[..]
            }
            BitsDataRef::InlineFv(_, val) => {
                $x[0] = val.into();
                &$x[..]
            }
            BitsDataRef::SeparateTv(v) => v,
            BitsDataRef::SeparateFv(v) => &v[v.len() / 2..],
        }
    }};
}

#[derive(Clone, Copy)]
union BitsData {
    inline: u64,

    // @NOTE: Since this is 8 byte aligned, we could still use the bottom 3 bits for certain flags.
    /// pointer to `size.div_ceil(64) * 8` bytes
    ptr: NonNull<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BitsDataRef<'a> {
    InlineTv(u64),
    SeparateTv(&'a [u64]),

    InlineFv(u64, u64),
    SeparateFv(&'a [u64]),
}

impl From<bool> for Bits {
    fn from(value: bool) -> Self {
        Self::from_u64(VectorSize::new(1).unwrap(), u64::from(value))
    }
}
impl From<FvLogicValue> for Bits {
    fn from(value: FvLogicValue) -> Self {
        Self::new_fv_constant(VectorSize::new(1).unwrap(), value)
    }
}

impl Drop for BitsRef<'_> {
    fn drop(&mut self) {
        if !self.owns_heap_data() {
            return;
        }

        // SAFETY: The data is an owned heap allocation, and `self` is not used after this.
        drop(unsafe { self.take_owned_box() });
    }
}

impl<'a> Clone for BitsRef<'a> {
    fn clone(&self) -> Self {
        if (self.size <= self.mode.max_inline_size()) | (self.flags.contains(BitsFlags::BORROWED)) {
            // SAFETY:
            // - Inline data is plain bits.
            // - Borrowed data is valid for reads for `'a`.
            return unsafe { Self::from_raw(self.flags, self.mode, self.size, self.data) };
        }

        let data = self.as_u64_slice().into();
        BitsRef::from_boxed_slice(self.mode, self.size, data)
    }
}

impl fmt::Debug for BitsRef<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.as_data_ref() {
            BitsDataRef::InlineTv(v) => f
                .debug_struct("Bits")
                .field("size", &self.size)
                .field("data", &v)
                .finish(),
            BitsDataRef::InlineFv(spc, v) => f
                .debug_struct("Bits")
                .field("size", &self.size)
                .field("spc", &spc)
                .field("value", &v)
                .finish(),
            BitsDataRef::SeparateTv(v) => f
                .debug_struct("Bits")
                .field("size", &self.size)
                .field("data", &v)
                .finish(),
            BitsDataRef::SeparateFv(value) => f
                .debug_struct("Bits")
                .field("size", &self.size)
                .field("data", &value)
                .finish(),
        }
    }
}

impl<'b> PartialEq<BitsRef<'b>> for BitsRef<'_> {
    fn eq(&self, other: &BitsRef<'b>) -> bool {
        if self.size() != other.size() {
            return false;
        }

        use Mode as M;
        match (self.mode, other.mode) {
            (M::TwoValue, M::FourValue) if other.contains_special() => return false,
            (M::FourValue, M::TwoValue) if self.contains_special() => return false,
            _ => {}
        }

        let slf_data = self.as_data_ref();
        let (slf_val, slf_spc) = slf_data.to_u64_slices();
        let other_data = other.as_data_ref();
        let (other_val, other_spc) = other_data.to_u64_slices();

        if self.mode == M::FourValue && other.mode == M::FourValue {
            slf_val == other_val && slf_spc == other_spc
        } else {
            slf_val == other_val
        }
    }
}

impl Eq for BitsRef<'_> {}

impl Hash for BitsRef<'_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let lm = self.as_lower_mode();
        lm.size().hash(state);
        match lm.inline_data() {
            Ok(v) => v.hash(state),
            Err(v) => v.hash(state),
        }
    }
}

const fn size_to_num_words(size: VectorSize) -> usize {
    size.get().div_ceil(64) as usize
}

impl<'a> BitsRef<'a> {
    /// Create a new [`BitsRef`].
    ///
    /// # Safety
    ///
    /// - `data` should follow the safety invariants described in the type with `flags`, `mode`,
    ///   `size` and `'a`.
    const unsafe fn from_raw(
        flags: BitsFlags,
        mode: Mode,
        size: VectorSize,
        data: BitsData,
    ) -> Self {
        Self {
            flags,
            _pad: [0u8; 2],
            mode,
            size,
            data,
            _marker: PhantomData,
        }
    }

    /// The data is a heap allocation owned by `self`.
    #[inline(always)]
    fn owns_heap_data(&self) -> bool {
        self.size > self.mode.max_inline_size() && !self.flags.contains(BitsFlags::BORROWED)
    }

    /// View `data` as bits without copying it.
    ///
    /// `data` has the same layout as for [`BitsRef::from_boxed_slice`]: `size.div_ceil(64)` value
    /// words for [`Mode::TwoValue`], or that many spc words followed by that many value words for
    /// [`Mode::FourValue`]. Sizes that fit inline ([`Mode::max_inline_size`]) are copied instead.
    ///
    /// # Panics
    ///
    /// If `data` has the wrong length, or has non-zero bits above `size` in its last spc or
    /// value word.
    pub fn from_borrowed_slice(mode: Mode, size: VectorSize, data: &'a [u64]) -> Self {
        let nwords = size_to_num_words(size);
        assert_eq!(mode.mul_nwords(nwords), data.len());

        if size <= mode.max_inline_size() {
            return match mode {
                Mode::TwoValue => BitsRef::from_u64(size, data[0]),
                Mode::FourValue => {
                    BitsRef::from_four_value_u64(size, data[0] as u32, data[1] as u32)
                }
            };
        }

        let unused = !util::last_word_mask(size);
        assert_eq!(data[nwords - 1] & unused, 0, "non-zero bits above `size`");
        if mode == Mode::FourValue {
            assert_eq!(
                data[2 * nwords - 1] & unused,
                0,
                "non-zero bits above `size`"
            );
        }

        let ptr = NonNull::from(data).cast();
        // SAFETY:
        // - size > mode.max_inline_size()
        // - `ptr` points to `mode.mul_nwords(nwords)` u64's, valid for reads for `'a`.
        // - All unused bits are zero.
        // - `FLAG_BORROWED` keeps it from being written through or freed.
        unsafe { Self::from_raw(BitsFlags::BORROWED, mode, size, BitsData { ptr }) }
    }

    /// A [`BitsRef`] borrowing the data of `self`, without copying it.
    pub fn borrow(&self) -> BitsRef<'_> {
        let mut flags = BitsFlags::EMPTY;
        flags.set(BitsFlags::BORROWED, self.size > self.mode.max_inline_size());
        // SAFETY: Inline data is plain bits. Heap data (owned or borrowed) is valid for reads for
        // as long as `self` is borrowed, and `FLAG_BORROWED` keeps it from being written through
        // or freed.
        unsafe { BitsRef::from_raw(flags, self.mode, self.size, self.data) }
    }

    /// Turn `self` into an owned [`Bits`], copying the data only if it is borrowed.
    pub fn into_owned(self) -> Bits {
        if self.flags.contains(BitsFlags::BORROWED) {
            return BitsRef::from_boxed_slice(self.mode, self.size, self.as_u64_slice().into());
        }

        let this = ManuallyDrop::new(self);
        // SAFETY: The data is inline or owned, so it does not depend on `'a`. Ownership moves to
        // the new value, as `this` is never dropped.
        unsafe { BitsRef::from_raw(BitsFlags::EMPTY, this.mode, this.size, this.data) }
    }

    /// An owned copy of `self`.
    pub fn to_owned(&self) -> Bits {
        self.borrow().into_owned()
    }

    /// Make the heap data of `self` owned, copying it if it is borrowed.
    fn make_owned(&mut self) {
        if self.flags.contains(BitsFlags::BORROWED) {
            *self = BitsRef::from_boxed_slice(self.mode, self.size, self.as_u64_slice().into());
        }
    }

    /// Create a new non-inlined [`Bits`].
    pub fn from_boxed_slice(mode: Mode, size: VectorSize, mut b: Box<[u64]>) -> Bits {
        assert!(size > mode.max_inline_size());
        let nwords = size_to_num_words(size);
        assert_eq!(mode.mul_nwords(nwords), b.len());
        if !size.get().is_multiple_of(64) {
            b[nwords - 1] &= (1u64 << (size.get() % 64)) - 1;
            if mode == Mode::FourValue {
                b[2 * nwords - 1] &= (1u64 << (size.get() % 64)) - 1;
            }
        }
        let ptr = NonNull::from_mut(Box::leak(b)).cast();
        let data = BitsData { ptr };
        unsafe { BitsRef::from_raw(BitsFlags::EMPTY, mode, size, data) }
    }

    pub const fn from_u64(size: VectorSize, value: u64) -> Bits {
        const MODE: Mode = Mode::TwoValue;
        assert!(size.get() <= MODE.max_inline_size().get());
        let value = value & 1u64.unbounded_shl(size.get()).wrapping_sub(1);

        // SAFETY:
        // - size <= MAX_INLINE_SIZE
        // - All unused bits are zero.
        unsafe { BitsRef::from_raw(BitsFlags::EMPTY, MODE, size, BitsData { inline: value }) }
    }
    pub const fn from_four_value_u64(size: VectorSize, special: u32, value: u32) -> Bits {
        const MODE: Mode = Mode::FourValue;
        assert!(size.get() <= MODE.max_inline_size().get());
        let mask = 1u32.unbounded_shl(size.get()).wrapping_sub(1);
        let special = special & mask;
        let value = value & mask;
        let inline = ((value as u64) << 32) | special as u64;

        // SAFETY:
        // - size <= MAX_INLINE_SIZE
        // - All unused bits are zero.
        unsafe { BitsRef::from_raw(BitsFlags::EMPTY, MODE, size, BitsData { inline }) }
    }

    pub const fn new_u64(value: u64) -> Bits {
        const MODE: Mode = Mode::TwoValue;
        const U64_SIZE: VectorSize = VectorSize::new(64).unwrap();
        const {
            assert!(U64_SIZE.get() <= MODE.max_inline_size().get());
        }

        // SAFETY:
        // - size <= MAX_INLINE_SIZE
        // - All unused bits are zero.
        unsafe { BitsRef::from_raw(BitsFlags::EMPTY, MODE, U64_SIZE, BitsData { inline: value }) }
    }

    pub const fn new_u32(value: u32) -> Bits {
        const MODE: Mode = Mode::TwoValue;
        const U32_SIZE: VectorSize = VectorSize::new(32).unwrap();
        const {
            assert!(U32_SIZE.get() <= MODE.max_inline_size().get());
        }

        let value = value as u64;

        // SAFETY:
        // - size <= MAX_INLINE_SIZE
        // - All unused bits are zero.
        unsafe { BitsRef::from_raw(BitsFlags::EMPTY, MODE, U32_SIZE, BitsData { inline: value }) }
    }

    pub fn as_u64_slice(&self) -> &[u64] {
        const { assert!(cfg!(target_endian = "little")) }

        if self.size <= self.mode.max_inline_size() {
            // SAFETY: size <= MAX_INLINE_SIZE
            let data = unsafe { &self.data.inline };
            std::slice::from_ref(data)
        } else {
            // SAFETY: size > MAX_INLINE_SIZE
            let mut num_words = size_to_num_words(self.size);
            if self.mode == Mode::FourValue {
                num_words *= 2;
            }
            unsafe { std::slice::from_raw_parts(self.data.ptr.as_ptr(), num_words) }
        }
    }

    fn as_mut_u64_slice(&mut self) -> &mut [u64] {
        const { assert!(cfg!(target_endian = "little")) }

        self.make_owned();
        if self.size <= self.mode.max_inline_size() {
            // SAFETY: size <= MAX_INLINE_SIZE
            let data = unsafe { &mut self.data.inline };
            std::slice::from_mut(data)
        } else {
            // SAFETY: size > MAX_INLINE_SIZE
            let mut num_words = size_to_num_words(self.size);
            if self.mode == Mode::FourValue {
                num_words *= 2;
            }
            unsafe { std::slice::from_raw_parts_mut(self.data.ptr.as_ptr(), num_words) }
        }
    }

    pub fn as_slice(&self) -> &[u8] {
        const { assert!(cfg!(target_endian = "little")) }

        let num_bytes = self.size.get().div_ceil(8) as usize;
        if self.size <= self.mode.max_inline_size() {
            // SAFETY: size <= MAX_INLINE_SIZE
            let data = unsafe { &self.data.inline };
            &bytemuck::bytes_of(data)[..num_bytes]
        } else {
            // SAFETY: size > MAX_INLINE_SIZE
            unsafe { std::slice::from_raw_parts(self.data.ptr.as_ptr().cast(), num_bytes) }
        }
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        const { assert!(cfg!(target_endian = "little")) }

        self.make_owned();
        let num_bytes = self.size.get().div_ceil(8) as usize;
        if self.size <= self.mode.max_inline_size() {
            // SAFETY: size <= MAX_INLINE_SIZE
            let data = unsafe { &mut self.data.inline };

            &mut bytemuck::bytes_of_mut(data)[..num_bytes]
        } else {
            // SAFETY: size > MAX_INLINE_SIZE
            unsafe { std::slice::from_raw_parts_mut(self.data.ptr.as_ptr().cast(), num_bytes) }
        }
    }

    pub fn load_from_slice(slice: &[u8], size: VectorSize) -> Bits {
        const MODE: Mode = Mode::TwoValue;
        const { assert!(cfg!(target_endian = "little")) }
        let num_bytes = size.get().div_ceil(8) as usize;
        assert_eq!(slice.len(), num_bytes);

        if size <= MODE.max_inline_size() {
            let mut value = 0u64;
            for (i, &b) in slice[..num_bytes].iter().enumerate() {
                value |= (b as u64) << (i * 8);
            }
            BitsRef::from_u64(size, value)
        } else {
            let data = slice
                .chunks(8)
                .map(|c| {
                    u64::from_le_bytes(c.try_into().unwrap_or_else(|_| {
                        let mut data = [0u8; 8];
                        data[..c.len()].copy_from_slice(c);
                        data
                    }))
                })
                .collect();
            BitsRef::from_boxed_slice(MODE, size, data)
        }
    }

    pub fn load_from_str(s: &str) -> Option<Bits> {
        const VSIZE_8: VectorSize = VectorSize::new(8).unwrap();

        let num_bytes = u32::try_from(s.len()).ok()?;
        let Some(size) = VectorSize::new(num_bytes) else {
            return Some(BitsRef::new_zeroed(VSIZE_8));
        };

        let size = size.checked_mul(VSIZE_8)?;
        let result = if s.len() > 8 {
            let data = s
                .as_bytes()
                .rchunks(8)
                .map(|c| {
                    let mut word = [0u8; 8];
                    word[8 - c.len()..].copy_from_slice(c);
                    u64::from_be_bytes(word)
                })
                .collect();
            BitsRef::from_boxed_slice(Mode::TwoValue, size, data)
        } else {
            let value = s.bytes().fold(0, |acc, b| (acc << 8) | u64::from(b));
            BitsRef::from_u64(size, value)
        };

        Some(result)
    }

    pub fn new_constant(size: VectorSize, value: bool) -> Bits {
        if value {
            BitsRef::new_ones(size)
        } else {
            BitsRef::new_zeroed(size)
        }
    }
    pub fn new_fv_constant(size: VectorSize, value: FvLogicValue) -> Bits {
        match value {
            FvLogicValue::X => BitsRef::new_unknown(size),
            FvLogicValue::Z => BitsRef::new_high_impedance(size),
            FvLogicValue::L0 => BitsRef::new_zeroed(size),
            FvLogicValue::L1 => BitsRef::new_ones(size),
        }
    }

    pub fn new_unknown(size: VectorSize) -> Bits {
        const MODE: Mode = Mode::FourValue;
        if size > MODE.max_inline_size() {
            BitsRef::from_boxed_slice(
                MODE,
                size,
                (0..2 * size_to_num_words(size)).map(|_| 0u64).collect(),
            )
        } else {
            BitsRef::from_four_value_u64(size, 0u32, 0u32)
        }
    }
    pub fn new_high_impedance(size: VectorSize) -> Bits {
        const MODE: Mode = Mode::FourValue;
        if size > MODE.max_inline_size() {
            BitsRef::from_boxed_slice(
                MODE,
                size,
                (0..size_to_num_words(size))
                    .map(|_| 0u64)
                    .chain((0..size_to_num_words(size)).map(|_| u64::MAX))
                    .collect(),
            )
        } else {
            BitsRef::from_four_value_u64(size, 0u32, u32::MAX)
        }
    }

    pub fn new_with_msb_one(size: VectorSize) -> Bits {
        const MODE: Mode = Mode::TwoValue;
        if size > MODE.max_inline_size() {
            let nwords = size_to_num_words(size);
            let mut values = (0..nwords).map(|_| 0u64).collect::<Box<[u64]>>();
            values[nwords - 1] = 1u64 << ((size.get() - 1) % 64);
            BitsRef::from_boxed_slice(MODE, size, values)
        } else {
            BitsRef::from_u64(size, 1u64 << (size.get() - 1))
        }
    }

    pub fn new_zeroed(size: VectorSize) -> Bits {
        const MODE: Mode = Mode::TwoValue;
        if size > MODE.max_inline_size() {
            BitsRef::from_boxed_slice(
                MODE,
                size,
                (0..size_to_num_words(size)).map(|_| 0u64).collect(),
            )
        } else {
            BitsRef::from_u64(size, 0u64)
        }
    }

    pub fn new_ones(size: VectorSize) -> Bits {
        const MODE: Mode = Mode::TwoValue;
        if size > MODE.max_inline_size() {
            // @NOTE: Final masking is done by from_box_slice.
            BitsRef::from_boxed_slice(
                MODE,
                size,
                (0..size_to_num_words(size)).map(|_| u64::MAX).collect(),
            )
        } else {
            let value = 1u64.unbounded_shl(size.get()).wrapping_sub(1);
            BitsRef::from_u64(size, value)
        }
    }

    pub fn size(&self) -> VectorSize {
        self.size
    }

    pub fn as_data_ref(&self) -> BitsDataRef<'_> {
        match (self.mode, self.size() <= self.mode.max_inline_size()) {
            (Mode::TwoValue, true) => BitsDataRef::InlineTv(unsafe { self.data.inline }),
            (Mode::FourValue, true) => {
                let inline = unsafe { self.data.inline };
                BitsDataRef::InlineFv(inline & 0xFFFF_FFFF, inline >> 32)
            }
            (Mode::TwoValue, false) => BitsDataRef::SeparateTv(self.as_u64_slice()),
            (Mode::FourValue, false) => BitsDataRef::SeparateFv(self.as_u64_slice()),
        }
    }

    pub fn truncate_or_sign_extend(self, new_size: VectorSize) -> Bits {
        if self.size() == new_size {
            self.into_owned()
        } else if self.size() < new_size {
            self.sign_extend(new_size)
        } else {
            self.truncate(new_size)
        }
    }

    pub fn truncate_or_zero_extend(self, new_size: VectorSize) -> Bits {
        if self.size() == new_size {
            self.into_owned()
        } else if self.size() < new_size {
            self.zero_extend(new_size)
        } else {
            self.truncate(new_size)
        }
    }

    pub fn truncate(&self, new_size: VectorSize) -> Bits {
        if self.size() == new_size {
            return self.to_owned();
        }

        assert!(self.size() > new_size);
        match self.as_data_ref() {
            BitsDataRef::InlineTv(v) => BitsRef::from_u64(
                new_size,
                v & 1u64.unbounded_shl(new_size.get()).wrapping_sub(1),
            ),
            BitsDataRef::InlineFv(spc, val) => BitsRef::from_four_value_u64(
                new_size,
                (spc as u32) & 1u32.unbounded_shl(new_size.get()).wrapping_sub(1),
                (val as u32) & 1u32.unbounded_shl(new_size.get()).wrapping_sub(1),
            ),
            BitsDataRef::SeparateTv(v) if new_size <= Mode::TwoValue.max_inline_size() => {
                let mut dst = 0u64;
                tv_l_truncate(std::slice::from_mut(&mut dst), v, new_size, self.size());
                BitsRef::from_u64(new_size, dst)
            }
            BitsDataRef::SeparateFv(v) if new_size <= Mode::FourValue.max_inline_size() => {
                let mut dst_s = [0u64, 0u64];
                tv_l_truncate(&mut dst_s, v, new_size, self.size());
                BitsRef::from_four_value_u64(new_size, dst_s[0] as u32, dst_s[1] as u32)
            }
            BitsDataRef::SeparateTv(src) => {
                let mut dst = vec![0u64; size_to_num_words(new_size)];
                tv_l_truncate(&mut dst, src, new_size, self.size());
                BitsRef::from_boxed_slice(Mode::TwoValue, new_size, dst.into())
            }
            BitsDataRef::SeparateFv(src) => {
                let mut dst = vec![0u64; 2 * size_to_num_words(new_size)];
                fv_l_truncate(&mut dst, src, new_size, self.size());
                BitsRef::from_boxed_slice(Mode::FourValue, new_size, dst.into())
            }
        }
    }

    pub fn sign_extend(&self, new_size: VectorSize) -> Bits {
        if self.size() == new_size {
            return self.to_owned();
        }

        let size = self.size;
        assert!(self.size() < new_size);
        match self.as_data_ref() {
            BitsDataRef::InlineTv(v) if new_size <= Mode::TwoValue.max_inline_size() => {
                let sign = self.select_bit(size.get() - 1);
                let mask = u64::from(!sign).wrapping_sub(1);
                let value =
                    (v | (mask << size.get())) & 1u64.unbounded_shl(new_size.get()).wrapping_sub(1);
                BitsRef::from_u64(new_size, value)
            }
            BitsDataRef::InlineTv(_) | BitsDataRef::SeparateTv(_) => {
                let sign = self.select_bit(size.get() - 1);
                let mut out = BitsRef::new_constant(new_size, sign);
                let out_slice = out.as_mut_u64_slice();
                let slf_num_words = size_to_num_words(self.size);
                out_slice[..slf_num_words].copy_from_slice(self.as_u64_slice());
                if !size.get().is_multiple_of(64) {
                    out_slice[slf_num_words - 1] |=
                        u64::from(!sign).wrapping_sub(1) << (size.get() % 64);
                }
                out
            }
            BitsDataRef::InlineFv(spc, val) if new_size <= Mode::FourValue.max_inline_size() => {
                let (spc, val) = extend::fv_w_sign_extend(spc, val, new_size, self.size());
                BitsRef::from_four_value_u64(new_size, spc as u32, val as u32)
            }
            BitsDataRef::InlineFv(spc, val) => {
                let mut out = BitsRef::from_boxed_slice(
                    Mode::FourValue,
                    new_size,
                    (0..size_to_num_words(new_size) * 2).map(|_| 0u64).collect(),
                );
                extend::fv_l_sign_extend(
                    out.as_mut_u64_slice(),
                    &[spc, val],
                    new_size,
                    self.size(),
                );
                out
            }
            BitsDataRef::SeparateFv(items) => {
                let mut out = BitsRef::from_boxed_slice(
                    Mode::FourValue,
                    new_size,
                    (0..size_to_num_words(new_size) * 2).map(|_| 0u64).collect(),
                );
                extend::fv_l_sign_extend(out.as_mut_u64_slice(), items, new_size, self.size());
                out
            }
        }
    }

    pub fn zero_extend(&self, new_size: VectorSize) -> Bits {
        if self.size() == new_size {
            return self.to_owned();
        }

        assert!(self.size() < new_size);
        match self.as_data_ref() {
            BitsDataRef::InlineTv(value) => {
                if new_size > Mode::TwoValue.max_inline_size() {
                    let mut out = BitsRef::new_zeroed(new_size);
                    out.as_mut_u64_slice()[0] = value;
                    out
                } else {
                    BitsRef::from_u64(new_size, value)
                }
            }
            BitsDataRef::SeparateTv(_) => {
                let mut out = BitsRef::new_zeroed(new_size);
                let out_slice = out.as_mut_u64_slice();
                let slf_num_words = size_to_num_words(self.size);
                out_slice[..slf_num_words].copy_from_slice(self.as_u64_slice());
                out
            }
            BitsDataRef::InlineFv(spc, val) if new_size <= Mode::FourValue.max_inline_size() => {
                let (spc, val) = extend::fv_w_zero_extend(spc, val, new_size, self.size());
                BitsRef::from_four_value_u64(new_size, spc as u32, val as u32)
            }
            BitsDataRef::InlineFv(spc, val) => {
                let mut out = BitsRef::from_boxed_slice(
                    Mode::FourValue,
                    new_size,
                    (0..size_to_num_words(new_size) * 2).map(|_| 0u64).collect(),
                );
                extend::fv_l_zero_extend(
                    out.as_mut_u64_slice(),
                    &[spc, val],
                    new_size,
                    self.size(),
                );
                out
            }
            BitsDataRef::SeparateFv(items) => {
                let mut out = BitsRef::from_boxed_slice(
                    Mode::FourValue,
                    new_size,
                    (0..size_to_num_words(new_size) * 2).map(|_| 0u64).collect(),
                );
                extend::fv_l_zero_extend(out.as_mut_u64_slice(), items, new_size, self.size());
                out
            }
        }
    }

    pub fn count_ones(&self) -> u32 {
        match self.as_data_ref() {
            BitsDataRef::InlineTv(v) => v.count_ones(),
            BitsDataRef::SeparateTv(v) => v.iter().map(|v| v.count_ones()).sum(),
            BitsDataRef::InlineFv(spc, val) => (spc & val).count_ones(),
            BitsDataRef::SeparateFv(v) => v[..v.len() / 2]
                .iter()
                .zip(&v[v.len() / 2..])
                .map(|(spc, val)| (spc & val).count_ones())
                .sum(),
        }
    }
    pub fn count_zeros(&self) -> u32 {
        self.size.get() - self.count_ones()
    }
    pub fn count_special(&self) -> u32 {
        match self.as_data_ref() {
            BitsDataRef::InlineTv(..) | BitsDataRef::SeparateTv(..) => 0,
            BitsDataRef::InlineFv(spc, _) => self.size().get() - spc.count_ones(),
            BitsDataRef::SeparateFv(v) => {
                self.size().get()
                    - v[..v.len() / 2]
                        .iter()
                        .map(|spc| spc.count_ones())
                        .sum::<u32>()
            }
        }
    }
    pub fn count_unknown(&self) -> u32 {
        match self.as_data_ref() {
            BitsDataRef::InlineTv(_) => 0,
            BitsDataRef::SeparateTv(_) => 0,
            BitsDataRef::InlineFv(spc, val) => {
                ((!spc & !val) & ((1u64 << self.size().get()) - 1)).count_ones()
            }
            BitsDataRef::SeparateFv(v) => {
                v[..v.len() / 2]
                    .iter()
                    .zip(&v[v.len() / 2..])
                    .map(|(spc, val)| (!spc & !val).count_ones())
                    .sum::<u32>()
                    - (64 - saturating_rem(self.size().get(), 64))
            }
        }
    }
    pub fn count_high_impedance(&self) -> u32 {
        match self.as_data_ref() {
            BitsDataRef::InlineTv(_) => 0,
            BitsDataRef::SeparateTv(_) => 0,
            BitsDataRef::InlineFv(spc, val) => (!spc & val).count_ones(),
            BitsDataRef::SeparateFv(v) => v[..v.len() / 2]
                .iter()
                .zip(&v[v.len() / 2..])
                .map(|(spc, val)| (!spc & val).count_ones())
                .sum::<u32>(),
        }
    }

    pub fn reduce_or(&self) -> FvLogicValue {
        match self.as_data_ref() {
            BitsDataRef::InlineTv(value) => FvLogicValue::from_bool(value != 0),
            BitsDataRef::InlineFv(spc, val) => reduce::fv_reduce_or_elem(spc, val, self.size()),
            BitsDataRef::SeparateTv(slice) => FvLogicValue::from_bool(reduce::tv_reduce_or(slice)),
            BitsDataRef::SeparateFv(slice) => reduce::fv_l_reduce_or(slice, self.size()),
        }
    }
    pub fn reduce_and(&self) -> FvLogicValue {
        match self.as_data_ref() {
            BitsDataRef::InlineTv(value) => {
                FvLogicValue::from_bool(value.count_ones() == self.size().get())
            }
            BitsDataRef::InlineFv(spc, val) => reduce::fv_reduce_and_elem(spc, val, self.size()),
            BitsDataRef::SeparateTv(slice) => {
                FvLogicValue::from_bool(reduce::tv_reduce_and(slice, self.size()))
            }
            BitsDataRef::SeparateFv(slice) => reduce::fv_l_reduce_and(slice, self.size()),
        }
    }
    pub fn reduce_xor(&self) -> FvLogicValue {
        match self.as_data_ref() {
            BitsDataRef::InlineTv(value) => FvLogicValue::from_bool(value.count_ones() % 2 == 1),
            BitsDataRef::InlineFv(spc, val) => reduce::fv_reduce_xor_elem(spc, val, self.size()),
            BitsDataRef::SeparateTv(slice) => FvLogicValue::from_bool(reduce::tv_reduce_xor(slice)),
            BitsDataRef::SeparateFv(slice) => reduce::fv_l_reduce_xor(slice, self.size()),
        }
    }
    pub fn reduce_nor(&self) -> FvLogicValue {
        !self.reduce_or()
    }
    pub fn reduce_nand(&self) -> FvLogicValue {
        !self.reduce_and()
    }
    pub fn reduce_xnor(&self) -> FvLogicValue {
        !self.reduce_xor()
    }

    pub fn bitwise_not(&self) -> Bits {
        match self.as_data_ref() {
            BitsDataRef::InlineTv(value) => BitsRef::from_u64(self.size(), !value),
            BitsDataRef::InlineFv(spc, val) => {
                let (spc, val) = arithmetic::fv_bitwise_inv_elem(spc, val);
                BitsRef::from_four_value_u64(self.size(), spc as u32, val as u32)
            }
            BitsDataRef::SeparateTv(slice) => BitsRef::from_boxed_slice(
                Mode::TwoValue,
                self.size(),
                slice.iter().map(|v| !*v).collect(),
            ),
            BitsDataRef::SeparateFv(slice) => {
                let mut dst = vec![0u64; slice.len()];
                arithmetic::fv_gtu32_bitwise_inv(&mut dst, slice, self.size());
                BitsRef::from_boxed_slice(Mode::FourValue, self.size(), dst.into())
            }
        }
    }

    pub fn eq_zero(&self) -> bool {
        let mut x;
        !self.contains_special() && as_u64_value_slice!(x, self).iter().all(|v| *v == 0)
    }
    pub fn not_eq_zero(&self) -> bool {
        let mut x;
        self.contains_special() || as_u64_value_slice!(x, self).iter().any(|v| *v != 0)
    }
    pub fn eq_one(&self) -> bool {
        if self.contains_special() {
            return false;
        }
        let mut v;
        let (fst, other) = as_u64_value_slice!(v, self).split_first().unwrap();
        *fst == 1 && other.iter().all(|w| *w == 0)
    }

    pub fn concatenate(lhs: &BitsRef<'_>, rhs: &BitsRef<'_>) -> Bits {
        let lhs_size = lhs.size();
        let rhs_size = rhs.size();

        match (lhs.as_data_ref(), rhs.as_data_ref()) {
            (BitsDataRef::InlineTv(lv), BitsDataRef::InlineTv(rv))
                if lhs_size.get() + rhs_size.get() <= Mode::TwoValue.max_inline_size().get() =>
            {
                BitsRef::from_u64(
                    lhs_size.checked_add(rhs_size.get()).unwrap(),
                    (lv << rhs_size.get()) | rv,
                )
            }
            (
                BitsDataRef::InlineTv(_) | BitsDataRef::SeparateTv(_),
                BitsDataRef::InlineTv(_) | BitsDataRef::SeparateTv(_),
            ) => {
                let dst_size = VectorSize::new(lhs.size().get() + rhs.size().get()).unwrap();
                let mut dst = BitsRef::new_zeroed(dst_size);
                concat::tv_concat(
                    dst.as_mut_slice(),
                    lhs.as_slice(),
                    rhs.as_slice(),
                    lhs.size(),
                    rhs.size(),
                );
                dst
            }
            (BitsDataRef::InlineFv(lspc, lval), BitsDataRef::InlineFv(rspc, rval))
                if lhs_size.get() + rhs_size.get() <= Mode::FourValue.max_inline_size().get() =>
            {
                let (spc, val) = concat::fv_w_concat(lspc, lval, rspc, rval, rhs_size);
                BitsRef::from_four_value_u64(
                    lhs_size.checked_add(rhs_size.get()).unwrap(),
                    spc as u32,
                    val as u32,
                )
            }
            (lhs_ref, rhs_ref)
                if lhs_size.get() + rhs_size.get() <= Mode::FourValue.max_inline_size().get() =>
            {
                let (lhs_val, lhs_spc) = lhs_ref.to_u64_slices();
                let (rhs_val, rhs_spc) = rhs_ref.to_u64_slices();

                let dst_size = VectorSize::new(lhs.size().get() + rhs.size().get()).unwrap();
                let mut spc = 0u64;
                let mut val = 0u64;
                let dst_spc = std::slice::from_mut(&mut spc);
                let dst_val = std::slice::from_mut(&mut val);
                match (lhs_spc, rhs_spc) {
                    (None, None) => unreachable!("Handled above"),
                    (Some(lhs_spc), None) => {
                        // @Performance. This uses a temporary buffer. Don't
                        concat::tv_l_concat(
                            dst_spc,
                            lhs_spc,
                            BitsRef::new_ones(rhs_size).as_u64_slice(),
                            lhs.size(),
                            rhs.size(),
                        )
                    }
                    (None, Some(rhs_spc)) => {
                        extend::tv_l_extend_with(dst_spc, rhs_spc, dst_size, rhs_size, true)
                    }
                    (Some(lhs_spc), Some(rhs_spc)) => {
                        concat::tv_l_concat(dst_spc, lhs_spc, rhs_spc, lhs.size(), rhs.size())
                    }
                }
                concat::tv_l_concat(dst_val, lhs_val, rhs_val, lhs.size(), rhs.size());
                BitsRef::from_four_value_u64(dst_size, spc as u32, val as u32)
            }
            (lhs_ref, rhs_ref) => {
                let (lhs_val, lhs_spc) = lhs_ref.to_u64_slices();
                let (rhs_val, rhs_spc) = rhs_ref.to_u64_slices();

                let dst_size = VectorSize::new(lhs.size().get() + rhs.size().get()).unwrap();
                let mut dst = BitsRef::from_boxed_slice(
                    Mode::FourValue,
                    dst_size,
                    (0..size_to_num_words(dst_size) * 2).map(|_| 0u64).collect(),
                );
                let dst_slices = dst.as_mut_u64_slice();
                let (dst_spc, dst_val) = dst_slices.split_at_mut(dst_slices.len() / 2);
                match (lhs_spc, rhs_spc) {
                    (None, None) => unreachable!("Handled above"),
                    (Some(lhs_spc), None) => {
                        // @Performance. This uses a temporary buffer. Don't
                        concat::tv_l_concat(
                            dst_spc,
                            lhs_spc,
                            BitsRef::new_ones(rhs_size).as_u64_slice(),
                            lhs.size(),
                            rhs.size(),
                        )
                    }
                    (None, Some(rhs_spc)) => {
                        extend::tv_l_extend_with(dst_spc, rhs_spc, dst_size, rhs_size, true)
                    }
                    (Some(lhs_spc), Some(rhs_spc)) => {
                        concat::tv_l_concat(dst_spc, lhs_spc, rhs_spc, lhs.size(), rhs.size())
                    }
                }
                concat::tv_l_concat(dst_val, lhs_val, rhs_val, lhs.size(), rhs.size());
                dst
            }
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self.as_data_ref() {
            BitsDataRef::InlineTv(v) => Some(v),
            BitsDataRef::InlineFv(spc, val) => {
                if spc != 1u64.unbounded_shl(self.size().get()).wrapping_sub(1) {
                    None
                } else {
                    Some(val)
                }
            }
            BitsDataRef::SeparateTv(_) | BitsDataRef::SeparateFv(_) => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        self.as_u64().map(|v| {
            let shift = 64 - self.size().get();
            ((v << shift) as i64) >> shift
        })
    }

    fn bitwise_op(
        lhs: &Self,
        rhs: &Self,
        tv_op: impl Fn(u64, u64) -> u64,
        fv_op: impl Fn(u64, u64, u64, u64) -> (u64, u64),
    ) -> Bits {
        assert_eq!(lhs.size(), rhs.size());
        let size = lhs.size();

        match (lhs.as_data_ref(), rhs.as_data_ref()) {
            (BitsDataRef::InlineTv(lhs), BitsDataRef::InlineTv(rhs)) => {
                BitsRef::from_u64(size, tv_op(lhs, rhs))
            }
            (BitsDataRef::SeparateTv(lhs), BitsDataRef::SeparateTv(rhs)) => {
                BitsRef::from_boxed_slice(
                    Mode::TwoValue,
                    size,
                    lhs.iter().zip(rhs).map(|(l, r)| tv_op(*l, *r)).collect(),
                )
            }
            (BitsDataRef::InlineFv(lhs_spc, lhs_val), BitsDataRef::InlineFv(rhs_spc, rhs_val)) => {
                let (spc, val) = fv_op(lhs_spc, lhs_val, rhs_spc, rhs_val);
                BitsRef::from_four_value_u64(size, spc as u32, val as u32)
            }
            (BitsDataRef::InlineTv(lhs), BitsDataRef::InlineFv(rhs_spc, rhs_val))
                if size <= Mode::FourValue.max_inline_size() =>
            {
                let (spc, val) = fv_op(u64::MAX, lhs, rhs_spc, rhs_val);
                BitsRef::from_four_value_u64(size, spc as u32, val as u32)
            }
            (BitsDataRef::InlineFv(lhs_spc, lhs_val), BitsDataRef::InlineTv(rhs))
                if size <= Mode::FourValue.max_inline_size() =>
            {
                let (spc, val) = fv_op(lhs_spc, lhs_val, u64::MAX, rhs);
                BitsRef::from_four_value_u64(size, spc as u32, val as u32)
            }
            (BitsDataRef::SeparateFv(lhs), BitsDataRef::SeparateFv(rhs)) => {
                let nwords = lhs.len() / 2;
                let mut dst = vec![0u64; lhs.len()];
                for i in 0..nwords {
                    (dst[i], dst[nwords + i]) =
                        fv_op(lhs[i], lhs[nwords + i], rhs[i], rhs[nwords + i]);
                }
                BitsRef::from_boxed_slice(Mode::FourValue, size, dst.into())
            }
            (lhs, rhs) => {
                let (lhs_val, lhs_spc) = lhs.to_u64_slices();
                let (rhs_val, rhs_spc) = rhs.to_u64_slices();
                let nwords = lhs_val.len();
                let mut dst = vec![0u64; nwords * 2];
                for i in 0..nwords - 1 {
                    (dst[i], dst[nwords + i]) = fv_op(
                        lhs_spc.map_or(u64::MAX, |s| s[i]),
                        lhs_val[i],
                        rhs_spc.map_or(u64::MAX, |s| s[i]),
                        rhs_val[i],
                    );
                }
                let mask = mask_size_1to64(saturating_rem(size.get(), 64));
                (dst[nwords - 1], dst[2 * nwords - 1]) = fv_op(
                    lhs_spc.map_or(mask, |s| s[nwords - 1]),
                    lhs_val[nwords - 1],
                    rhs_spc.map_or(mask, |s| s[nwords - 1]),
                    rhs_val[nwords - 1],
                );
                BitsRef::from_boxed_slice(Mode::FourValue, size, dst.into())
            }
        }
    }

    fn bitwise_op_output_tv(
        lhs: &Self,
        rhs: &Self,
        tv_op: impl Fn(u64, u64) -> u64,
        fv_op: impl Fn(u64, u64, u64, u64) -> u64,
    ) -> Bits {
        assert_eq!(lhs.size(), rhs.size());
        let size = lhs.size();

        match (lhs.as_data_ref(), rhs.as_data_ref()) {
            (BitsDataRef::InlineTv(lhs), BitsDataRef::InlineTv(rhs)) => {
                BitsRef::from_u64(size, tv_op(lhs, rhs))
            }
            (BitsDataRef::SeparateTv(lhs), BitsDataRef::SeparateTv(rhs)) => {
                BitsRef::from_boxed_slice(
                    Mode::TwoValue,
                    size,
                    lhs.iter().zip(rhs).map(|(l, r)| tv_op(*l, *r)).collect(),
                )
            }
            (BitsDataRef::InlineFv(lhs_spc, lhs_val), BitsDataRef::InlineFv(rhs_spc, rhs_val)) => {
                let val = fv_op(lhs_spc, lhs_val, rhs_spc, rhs_val);
                BitsRef::from_u64(size, val)
            }
            (BitsDataRef::InlineTv(lhs), BitsDataRef::InlineFv(rhs_spc, rhs_val)) => {
                let val = fv_op(u64::MAX, lhs, rhs_spc, rhs_val);
                BitsRef::from_u64(size, val)
            }
            (BitsDataRef::InlineFv(lhs_spc, lhs_val), BitsDataRef::InlineTv(rhs)) => {
                let val = fv_op(lhs_spc, lhs_val, mask_size_1to64(size.get()), rhs);
                BitsRef::from_u64(size, val)
            }
            (BitsDataRef::SeparateFv(lhs), BitsDataRef::SeparateFv(rhs))
                if size <= Mode::TwoValue.max_inline_size() =>
            {
                let val = fv_op(lhs[0], lhs[1], rhs[0], rhs[1]);
                BitsRef::from_u64(size, val)
            }
            (BitsDataRef::SeparateFv(lhs), BitsDataRef::SeparateFv(rhs)) => {
                let nwords = lhs.len() / 2;
                let mut dst = vec![0u64; nwords];
                for i in 0..nwords {
                    dst[i] = fv_op(lhs[i], lhs[nwords + i], rhs[i], rhs[nwords + i]);
                }
                BitsRef::from_boxed_slice(Mode::TwoValue, size, dst.into())
            }
            (lhs, rhs) => {
                let (lhs_val, lhs_spc) = lhs.to_u64_slices();
                let (rhs_val, rhs_spc) = rhs.to_u64_slices();
                let nwords = lhs_val.len();
                let mut dst = vec![0u64; nwords];
                for i in 0..nwords - 1 {
                    dst[i] = fv_op(
                        lhs_val[i],
                        lhs_spc.map_or(u64::MAX, |s| s[i]),
                        rhs_val[i],
                        rhs_spc.map_or(u64::MAX, |s| s[i]),
                    );
                }
                let mask = mask_size_1to64(saturating_rem(size.get(), 64));
                dst[nwords - 1] = fv_op(
                    lhs_val[nwords - 1],
                    lhs_spc.map_or(mask, |s| s[nwords - 1]),
                    rhs_val[nwords - 1],
                    rhs_spc.map_or(mask, |s| s[nwords - 1]),
                );
                if size <= Mode::TwoValue.max_inline_size() {
                    BitsRef::from_u64(size, dst[0])
                } else {
                    BitsRef::from_boxed_slice(Mode::TwoValue, size, dst.into())
                }
            }
        }
    }

    fn bitwise_op_output_fv(
        lhs: &Self,
        rhs: &Self,
        tv_op: impl Fn(u64, u64) -> (u64, u64),
        fv_op: impl Fn(u64, u64, u64, u64) -> (u64, u64),
    ) -> Bits {
        assert_eq!(lhs.size(), rhs.size());
        let size = lhs.size();

        match (lhs.as_data_ref(), rhs.as_data_ref()) {
            (BitsDataRef::InlineTv(lhs), BitsDataRef::InlineTv(rhs))
                if size <= Mode::FourValue.max_inline_size() =>
            {
                let (spc, val) = tv_op(lhs, rhs);
                BitsRef::from_four_value_u64(
                    size,
                    (spc & 0xFFFF_FFFF) as u32,
                    (val & 0xFFFF_FFFF) as u32,
                )
            }
            (BitsDataRef::InlineTv(lhs), BitsDataRef::InlineTv(rhs)) => {
                let (spc, val) = tv_op(lhs, rhs);
                BitsRef::from_boxed_slice(Mode::FourValue, size, [spc, val].into())
            }
            (BitsDataRef::SeparateTv(lhs), BitsDataRef::SeparateTv(rhs)) => {
                let nwords = lhs.len();
                let mut data = vec![0u64; nwords * 2];
                for (i, (l, r)) in lhs.iter().zip(rhs).enumerate() {
                    (data[i], data[nwords + i]) = tv_op(*l, *r);
                }
                BitsRef::from_boxed_slice(Mode::FourValue, size, data.into_boxed_slice())
            }
            (BitsDataRef::InlineFv(lhs_spc, lhs_val), BitsDataRef::InlineFv(rhs_spc, rhs_val)) => {
                let (spc, val) = fv_op(lhs_spc, lhs_val, rhs_spc, rhs_val);
                BitsRef::from_four_value_u64(
                    size,
                    (spc & 0xFFFF_FFFF) as u32,
                    (val & 0xFFFF_FFFF) as u32,
                )
            }
            (BitsDataRef::InlineTv(lhs), BitsDataRef::InlineFv(rhs_spc, rhs_val)) => {
                let (spc, val) = fv_op(mask_size_1to64(size.get()), lhs, rhs_spc, rhs_val);
                BitsRef::from_four_value_u64(
                    size,
                    (spc & 0xFFFF_FFFF) as u32,
                    (val & 0xFFFF_FFFF) as u32,
                )
            }
            (BitsDataRef::InlineFv(lhs_spc, lhs_val), BitsDataRef::InlineTv(rhs)) => {
                let (spc, val) = fv_op(lhs_spc, lhs_val, mask_size_1to64(size.get()), rhs);
                BitsRef::from_four_value_u64(
                    size,
                    (spc & 0xFFFF_FFFF) as u32,
                    (val & 0xFFFF_FFFF) as u32,
                )
            }
            (BitsDataRef::SeparateFv(lhs), BitsDataRef::SeparateFv(rhs)) => {
                let nwords = lhs.len() / 2;
                let mut data = vec![0u64; nwords * 2];
                for i in 0..nwords {
                    (data[i], data[nwords + i]) =
                        fv_op(lhs[i], lhs[nwords + i], rhs[i], rhs[nwords + i]);
                }
                BitsRef::from_boxed_slice(Mode::FourValue, size, data.into_boxed_slice())
            }
            (lhs, rhs) => {
                let (lhs_val, lhs_spc) = lhs.to_u64_slices();
                let (rhs_val, rhs_spc) = rhs.to_u64_slices();
                let nwords = lhs_val.len();
                let mut dst = vec![0u64; nwords * 2];
                for i in 0..nwords - 1 {
                    (dst[i], dst[nwords + i]) = fv_op(
                        lhs_val[i],
                        lhs_spc.map_or(u64::MAX, |s| s[i]),
                        rhs_val[i],
                        rhs_spc.map_or(u64::MAX, |s| s[i]),
                    );
                }
                let mask = mask_size_1to64(saturating_rem(size.get(), 64));
                (dst[nwords - 1], dst[nwords * 2 - 1]) = fv_op(
                    lhs_val[nwords - 1],
                    lhs_spc.map_or(mask, |s| s[nwords - 1]),
                    rhs_val[nwords - 1],
                    rhs_spc.map_or(mask, |s| s[nwords - 1]),
                );
                if size <= Mode::FourValue.max_inline_size() {
                    BitsRef::from_four_value_u64(size, dst[0] as u32, dst[1] as u32)
                } else {
                    BitsRef::from_boxed_slice(Mode::FourValue, size, dst.into())
                }
            }
        }
    }

    pub fn u64_reduce_op<T>(
        lhs: &Self,
        rhs: &Self,
        op: impl Fn(u64, u64) -> T,
        reduce: impl Fn(T, T) -> T,
    ) -> T {
        assert_eq!(lhs.size(), rhs.size());
        let lhs_data = lhs.as_u64_slice();
        let rhs_data = rhs.as_u64_slice();

        let mut value = op(lhs_data[0], rhs_data[0]);
        for (&l, &r) in lhs_data[1..].iter().zip(&rhs_data[1..]) {
            value = reduce(value, op(l, r));
        }
        value
    }

    pub fn bitwise_and(lhs: &Self, rhs: &Self) -> Bits {
        BitsRef::bitwise_op(lhs, rhs, |l, r| l & r, arithmetic::fv_bitwise_and_elem)
    }
    pub fn bitwise_or(lhs: &Self, rhs: &Self) -> Bits {
        BitsRef::bitwise_op(lhs, rhs, |l, r| l | r, arithmetic::fv_bitwise_or_elem)
    }
    /// Resolve two equal-strength drivers of a `wire`.
    pub fn resolve_wire(lhs: &Self, rhs: &Self) -> Bits {
        BitsRef::bitwise_op_output_fv(
            lhs,
            rhs,
            arithmetic::tv_resolve_wire_elem,
            arithmetic::fv_resolve_wire_elem,
        )
    }
    /// Resolve two equal-strength drivers of a `wand`.
    pub fn resolve_wand(lhs: &Self, rhs: &Self) -> Bits {
        BitsRef::bitwise_op(lhs, rhs, |l, r| l & r, arithmetic::fv_resolve_wand_elem)
    }
    /// Resolve two equal-strength drivers of a `wor`.
    pub fn resolve_wor(lhs: &Self, rhs: &Self) -> Bits {
        BitsRef::bitwise_op(lhs, rhs, |l, r| l | r, arithmetic::fv_resolve_wor_elem)
    }
    pub fn bitwise_xor(lhs: &Self, rhs: &Self) -> Bits {
        BitsRef::bitwise_op(lhs, rhs, |l, r| l ^ r, arithmetic::fv_bitwise_xor_elem)
    }
    pub fn bitwise_andnot(lhs: &Self, rhs: &Self) -> Bits {
        BitsRef::bitwise_op(lhs, rhs, |l, r| l & !r, arithmetic::fv_bitwise_andnot_elem)
    }
    pub fn bitwise_ornot(lhs: &Self, rhs: &Self) -> Bits {
        BitsRef::bitwise_op(lhs, rhs, |l, r| l | !r, arithmetic::fv_bitwise_ornot_elem)
    }
    pub fn bitwise_xnor(lhs: &Self, rhs: &Self) -> Bits {
        BitsRef::bitwise_op(lhs, rhs, |l, r| l ^ !r, arithmetic::fv_bitwise_xnor_elem)
    }
    pub fn is_unsigned_leq(lhs: &Self, rhs: &Self) -> FvLogicValue {
        assert_eq!(lhs.size(), rhs.size());
        if lhs.contains_special() || rhs.contains_special() {
            return FvLogicValue::X;
        }

        let size = lhs.size();
        let lhs = lhs.as_data_ref();
        let lhs = lhs.to_u64_slices().0;
        let rhs = rhs.as_data_ref();
        let rhs = rhs.to_u64_slices().0;

        FvLogicValue::from_bool(comparison::tv_gtu64_unsigned_leq(lhs, rhs, size))
    }
    pub fn is_signed_leq(lhs: &Self, rhs: &Self) -> FvLogicValue {
        assert_eq!(lhs.size(), rhs.size());
        if lhs.contains_special() || rhs.contains_special() {
            return FvLogicValue::X;
        }

        let size = lhs.size();
        let lhs = lhs.as_data_ref();
        let lhs = lhs.to_u64_slices().0;
        let rhs = rhs.as_data_ref();
        let rhs = rhs.to_u64_slices().0;

        FvLogicValue::from_bool(comparison::tv_gtu64_signed_leq(lhs, rhs, size))
    }

    pub fn leading_zeroes(&self) -> u32 {
        match self.as_data_ref() {
            BitsDataRef::InlineTv(v) => v.leading_zeros() - (64 - self.size.get()),
            BitsDataRef::SeparateTv(v) => tv_leading_zeros(v, self.size()),
            BitsDataRef::InlineFv(spc, val) => {
                let offset = 64 - self.size().get();
                (spc << offset)
                    .leading_ones()
                    .min((val << offset).leading_zeros())
            }
            BitsDataRef::SeparateFv(v) => {
                let spc_leading_ones = tv_leading_ones(&v[..v.len() / 2], self.size());
                let val_leading_zeros = tv_leading_zeros(&v[v.len() / 2..], self.size());
                spc_leading_ones.min(val_leading_zeros)
            }
        }
    }

    pub fn select_bit(&self, at: u32) -> bool {
        assert!(at < self.size().get());
        (self.as_slice()[(at / 8) as usize] >> (at % 8)) & 1 != 0
    }

    pub fn slicex(&self, offset: u32, size: VectorSize) -> Bits {
        match self.as_data_ref() {
            BitsDataRef::InlineTv(src) if size <= Mode::FourValue.max_inline_size() => {
                let (spc, val) = slice::tv_s_slice(src, offset, size, self.size());
                BitsRef::from_four_value_u64(size, spc as u32, val as u32)
            }
            BitsDataRef::InlineTv(src) => {
                let (spc, val) = slice::tv_s_slice(src, offset, size, self.size());
                BitsRef::from_boxed_slice(Mode::FourValue, size, [spc, val].into())
            }
            BitsDataRef::SeparateTv(src) if size <= Mode::FourValue.max_inline_size() => {
                let (spc, val) = slice::tv_ls_slice(src, offset, size, self.size());
                BitsRef::from_four_value_u64(size, spc as u32, val as u32)
            }
            BitsDataRef::SeparateTv(src) => {
                let mut dst = vec![0u64; size_to_num_words(size) * 2];
                slice::tv_ll_slice(&mut dst, src, offset, size, self.size(), true);
                BitsRef::from_boxed_slice(Mode::FourValue, size, dst.into())
            }
            BitsDataRef::InlineFv(spc, val) => {
                let (spc, val) = slice::fv_s_slice(spc, val, offset, size, self.size(), true);
                BitsRef::from_four_value_u64(size, spc as u32, val as u32)
            }
            BitsDataRef::SeparateFv(src) if size <= Mode::FourValue.max_inline_size() => {
                let (spc, val) = slice::fv_ls_slice(src, offset, size, self.size(), true);
                BitsRef::from_four_value_u64(size, spc as u32, val as u32)
            }
            BitsDataRef::SeparateFv(src) => {
                let mut dst = vec![0u64; size_to_num_words(size) * 2];
                slice::fv_ll_slice(&mut dst, src, offset, size, self.size(), true);
                BitsRef::from_boxed_slice(Mode::FourValue, size, dst.into())
            }
        }
    }
    pub fn slicez(&self, offset: u32, size: VectorSize) -> Bits {
        match self.as_data_ref() {
            BitsDataRef::InlineTv(src) => {
                let (_spc, val) = slice::tv_s_slice(src, offset, size, self.size());
                BitsRef::from_u64(size, val)
            }
            BitsDataRef::SeparateTv(src) if size <= Mode::TwoValue.max_inline_size() => {
                let (_spc, val) = slice::tv_ls_slice(src, offset, size, self.size());
                BitsRef::from_u64(size, val)
            }
            BitsDataRef::SeparateTv(src) => {
                let mut dst = vec![0u64; size_to_num_words(size)];
                slice::tv_ll_slice(&mut dst, src, offset, size, self.size(), false);
                BitsRef::from_boxed_slice(Mode::TwoValue, size, dst.into())
            }
            BitsDataRef::InlineFv(spc, val) => {
                let (spc, val) = slice::fv_s_slice(spc, val, offset, size, self.size(), false);
                BitsRef::from_four_value_u64(size, spc as u32, val as u32)
            }
            BitsDataRef::SeparateFv(src) if size <= Mode::FourValue.max_inline_size() => {
                let (spc, val) = slice::fv_ls_slice(src, offset, size, self.size(), false);
                BitsRef::from_four_value_u64(size, spc as u32, val as u32)
            }
            BitsDataRef::SeparateFv(src) => {
                let mut dst = vec![0u64; size_to_num_words(size) * 2];
                slice::fv_ll_slice(&mut dst, src, offset, size, self.size(), false);
                BitsRef::from_boxed_slice(Mode::FourValue, size, dst.into())
            }
        }
    }

    pub fn extract_u32(&self) -> Option<u32> {
        if self.size().get() > 32 || self.contains_special() {
            return None;
        }
        match self.as_data_ref() {
            BitsDataRef::InlineTv(v) => Some(v as u32),
            BitsDataRef::InlineFv(_spc, val) => Some(val as u32),
            _ => None,
        }
    }
    pub fn extract_u64(&self) -> Option<u64> {
        if self.size().get() > 64 || self.contains_special() {
            return None;
        }
        match self.as_data_ref() {
            BitsDataRef::InlineTv(v) => Some(v),
            BitsDataRef::InlineFv(_spc, val) => Some(val),
            BitsDataRef::SeparateTv(v) => Some(v[0]),
            BitsDataRef::SeparateFv(v) => Some(v[1]),
        }
    }

    pub fn extract_exact_u32(&self) -> Option<u32> {
        assert_eq!(self.size().get(), 32);
        match self.as_data_ref() {
            BitsDataRef::InlineTv(v) => Some(v as u32),
            BitsDataRef::InlineFv(0xFFFF_FFFF, val) => Some(val as u32),
            _ => None,
        }
    }
    pub fn extract_exact_i32(&self) -> Option<i32> {
        self.extract_exact_u32().map(|v| v as i32)
    }
    pub fn extract_exact_u64(&self) -> Option<u64> {
        assert_eq!(self.size().get(), 64);
        match self.as_data_ref() {
            BitsDataRef::InlineTv(v) => Some(v),
            BitsDataRef::SeparateFv(v) if v[0] == 0xFFFF_FFFF_FFFF_FFFF => Some(v[1]),
            _ => None,
        }
    }
    pub fn extract_exact_f64(&self) -> Option<f64> {
        assert_eq!(self.size().get(), 64);
        self.extract_exact_u64().map(f64::from_bits)
    }

    pub fn extract_least_significant_u64(&self) -> Option<u64> {
        if self.contains_special() {
            return None;
        }

        Some(match self.as_data_ref() {
            BitsDataRef::InlineTv(v) => v,
            BitsDataRef::InlineFv(_spc, val) => val,
            BitsDataRef::SeparateTv(v) => v[0],
            BitsDataRef::SeparateFv(v) => v[v.len() / 2],
        })
    }

    pub fn extract_least_u64_planes(&self) -> (u64, Option<u64>) {
        match self.as_data_ref() {
            BitsDataRef::InlineTv(v) => (v, None),
            BitsDataRef::InlineFv(spc, val) => (val, Some(spc)),
            BitsDataRef::SeparateTv(v) => (v[0], None),
            BitsDataRef::SeparateFv(v) => (v[v.len() / 2], Some(v[0])),
        }
    }

    pub fn contains_special(&self) -> bool {
        match self.as_data_ref() {
            BitsDataRef::InlineTv(_) | BitsDataRef::SeparateTv(_) => false,
            BitsDataRef::InlineFv(spc, _) => {
                spc != 1u64.unbounded_shl(self.size().get()).wrapping_sub(1)
            }
            BitsDataRef::SeparateFv(src) => fv_contains_special(src, self.size()),
        }
    }
    pub fn contains_unknown(&self) -> bool {
        match self.as_data_ref() {
            BitsDataRef::InlineTv(_) | BitsDataRef::SeparateTv(_) => false,
            BitsDataRef::InlineFv(spc, val) => {
                !spc & !val & 1u64.unbounded_shl(self.size().get()).wrapping_sub(1) != 0
            }
            BitsDataRef::SeparateFv(src) => fv_contains_unknown(src, self.size()),
        }
    }
    pub fn contains_high_impedance(&self) -> bool {
        match self.as_data_ref() {
            BitsDataRef::InlineTv(_) | BitsDataRef::SeparateTv(_) => false,
            BitsDataRef::InlineFv(spc, val) => {
                !spc & val & 1u64.unbounded_shl(self.size().get()).wrapping_sub(1) != 0
            }
            BitsDataRef::SeparateFv(src) => fv_contains_high_impedance(src, self.size()),
        }
    }

    pub fn add(lhs: &Self, rhs: &Self) -> Bits {
        assert_eq!(lhs.size(), rhs.size());
        if lhs.contains_special() || rhs.contains_special() {
            return BitsRef::new_unknown(lhs.size());
        }

        let size = lhs.size();
        let mut x;
        let mut y;
        let lhs = as_u64_value_slice!(x, lhs);
        let rhs = as_u64_value_slice!(y, rhs);

        if size <= Mode::TwoValue.max_inline_size() {
            return BitsRef::from_u64(size, lhs[0].wrapping_add(rhs[0]));
        }

        let mut dst = vec![0u64; lhs.len()];
        arithmetic::tv_addition(&mut dst, lhs, rhs, size);
        BitsRef::from_boxed_slice(Mode::TwoValue, size, dst.into())
    }

    pub fn subtract(lhs: &Self, rhs: &Self) -> Bits {
        assert_eq!(lhs.size(), rhs.size());
        if lhs.contains_special() || rhs.contains_special() {
            return BitsRef::new_unknown(lhs.size());
        }

        let size = lhs.size();
        let mut x;
        let mut y;
        let lhs = as_u64_value_slice!(x, lhs);
        let rhs = as_u64_value_slice!(y, rhs);

        if size <= Mode::TwoValue.max_inline_size() {
            return BitsRef::from_u64(size, lhs[0].wrapping_sub(rhs[0]));
        }

        let mut dst = vec![0u64; lhs.len()];
        arithmetic::tv_subtraction(&mut dst, lhs, rhs, size);
        BitsRef::from_boxed_slice(Mode::TwoValue, size, dst.into())
    }

    pub fn power(lhs: &Self, rhs: &Self) -> Bits {
        assert_eq!(lhs.size(), rhs.size());
        if lhs.contains_special() || rhs.contains_special() {
            return BitsRef::new_unknown(lhs.size());
        }

        let size = lhs.size();
        let mut x;
        let mut y;
        let lhs = as_u64_value_slice!(x, lhs);
        let rhs = as_u64_value_slice!(y, rhs);

        if size <= Mode::TwoValue.max_inline_size() {
            return BitsRef::from_u64(size, wrapping_u64_pow(lhs[0], rhs[0]));
        }

        let mut dst = vec![0u64; lhs.len()];
        arithmetic::tv_power(&mut dst, lhs, rhs, size);
        BitsRef::from_boxed_slice(Mode::TwoValue, size, dst.into())
    }

    pub fn multiply(lhs: &Self, rhs: &Self) -> Bits {
        assert_eq!(lhs.size(), rhs.size());
        if lhs.contains_special() || rhs.contains_special() {
            return BitsRef::new_unknown(lhs.size());
        }

        let size = lhs.size();
        let mut x;
        let mut y;
        let lhs = as_u64_value_slice!(x, lhs);
        let rhs = as_u64_value_slice!(y, rhs);

        if size <= Mode::TwoValue.max_inline_size() {
            return BitsRef::from_u64(size, lhs[0].wrapping_mul(rhs[0]));
        }

        let mut dst = vec![0u64; lhs.len()];
        arithmetic::tv_multiplication(&mut dst, lhs, rhs, size);
        BitsRef::from_boxed_slice(Mode::TwoValue, size, dst.into())
    }

    pub fn divide_x(lhs: &Self, rhs: &Self) -> Bits {
        BitsRef::euclid_divide(lhs, rhs, true).0
    }
    pub fn remainder_x(lhs: &Self, rhs: &Self) -> Bits {
        BitsRef::euclid_divide(lhs, rhs, true).1
    }
    pub fn divide_0(lhs: &Self, rhs: &Self) -> Bits {
        BitsRef::euclid_divide(lhs, rhs, false).0
    }
    pub fn remainder_0(lhs: &Self, rhs: &Self) -> Bits {
        BitsRef::euclid_divide(lhs, rhs, false).1
    }

    pub fn euclid_divide(lhs: &Self, rhs: &Self, div_by_zero_is_x: bool) -> (Bits, Bits) {
        assert_eq!(lhs.size(), rhs.size());
        if lhs.contains_special() || rhs.contains_special() {
            return (
                BitsRef::new_unknown(lhs.size()),
                BitsRef::new_unknown(rhs.size()),
            );
        }

        let size = lhs.size();
        if rhs.eq_zero() {
            if div_by_zero_is_x {
                return (BitsRef::new_unknown(size), BitsRef::new_unknown(size));
            } else {
                return (BitsRef::new_zeroed(size), BitsRef::new_zeroed(size));
            }
        }

        let mut x;
        let mut y;
        let lhs = as_u64_value_slice!(x, lhs);
        let rhs = as_u64_value_slice!(y, rhs);

        if size <= Mode::TwoValue.max_inline_size() {
            return (
                BitsRef::from_u64(size, lhs[0] / rhs[0]),
                BitsRef::from_u64(size, lhs[0] % rhs[0]),
            );
        }

        let mut quotient = vec![0u64; lhs.len()];
        let mut modulus = vec![0u64; lhs.len()];
        arithmetic::tv_division(&mut quotient, &mut modulus, lhs, rhs, size);
        (
            BitsRef::from_boxed_slice(Mode::TwoValue, size, quotient.into()),
            BitsRef::from_boxed_slice(Mode::TwoValue, size, modulus.into()),
        )
    }

    pub fn bitwise_case_equality(lhs: &Self, rhs: &Self) -> Bits {
        BitsRef::bitwise_op_output_tv(
            lhs,
            rhs,
            |l, r| !(l ^ r),
            |lspc, lval, rspc, rval| !(lspc ^ rspc) & !(lval ^ rval),
        )
    }

    fn copyxz(
        lhs: &Self,
        rhs: &Self,
        word_f: impl Fn(u64, u64, u64, u64) -> (u64, u64),
        tv_f: impl Fn(&mut [u64], &[u64], &[u64], &[u64], VectorSize),
        fv_f: impl Fn(&mut [u64], &[u64], &[u64], &[u64], &[u64]),
    ) -> Bits {
        assert_eq!(lhs.size(), rhs.size());

        let rhs_data_ref = rhs.as_data_ref();
        let (mask_val, Some(mask_spc)) = rhs_data_ref.to_u64_slices() else {
            return lhs.to_owned();
        };

        match lhs.as_data_ref() {
            BitsDataRef::InlineTv(v) if lhs.size() <= Mode::FourValue.max_inline_size() => {
                let (spc, val) = word_f(
                    1u64.unbounded_shl(lhs.size().get()).wrapping_sub(1),
                    v,
                    mask_spc[0],
                    mask_val[0],
                );
                BitsRef::from_four_value_u64(lhs.size(), spc as u32, val as u32)
            }
            BitsDataRef::InlineTv(v) => {
                let (spc, val) = word_f(
                    1u64.unbounded_shl(lhs.size().get()).wrapping_sub(1),
                    v,
                    mask_spc[0],
                    mask_val[0],
                );
                BitsRef::from_boxed_slice(Mode::FourValue, lhs.size(), [spc, val].into())
            }
            BitsDataRef::InlineFv(src_spc, src_val) => {
                let (spc, val) = word_f(src_spc, src_val, mask_spc[0], mask_val[0]);
                BitsRef::from_four_value_u64(lhs.size(), spc as u32, val as u32)
            }
            BitsDataRef::SeparateTv(src) => {
                let mut dst = vec![0u64; src.len() * 2];
                tv_f(&mut dst, src, mask_spc, mask_val, lhs.size());
                BitsRef::from_boxed_slice(Mode::FourValue, lhs.size(), dst.into())
            }
            BitsDataRef::SeparateFv(src) => {
                let mut dst = vec![0u64; src.len()];
                fv_f(
                    &mut dst,
                    &src[..src.len() / 2],
                    &src[src.len() / 2..],
                    mask_spc,
                    mask_val,
                );
                BitsRef::from_boxed_slice(Mode::FourValue, lhs.size(), dst.into())
            }
        }
    }
    pub fn copyx(lhs: &Self, rhs: &Self) -> Bits {
        BitsRef::copyxz(
            lhs,
            rhs,
            copyxz::copy_x,
            copyxz::fv_tv_l_copy_x,
            copyxz::fv_l_copy_x_sep,
        )
    }
    pub fn copyz(lhs: &Self, rhs: &Self) -> Bits {
        BitsRef::copyxz(
            lhs,
            rhs,
            copyxz::copy_z,
            copyxz::fv_tv_l_copy_z,
            copyxz::fv_l_copy_z_sep,
        )
    }

    pub fn min(lhs: &Self, rhs: &Self) -> Bits {
        match BitsRef::is_unsigned_leq(lhs, rhs) {
            FvLogicValue::X | FvLogicValue::Z => BitsRef::new_unknown(lhs.size()),
            FvLogicValue::L0 => rhs.to_owned(),
            FvLogicValue::L1 => lhs.to_owned(),
        }
    }
    pub fn max(lhs: &Self, rhs: &Self) -> Bits {
        match BitsRef::is_unsigned_leq(lhs, rhs) {
            FvLogicValue::X | FvLogicValue::Z => BitsRef::new_unknown(lhs.size()),
            FvLogicValue::L0 => lhs.to_owned(),
            FvLogicValue::L1 => rhs.to_owned(),
        }
    }

    pub fn merge(lhs: &Self, rhs: &Self) -> Bits {
        // @TODO: Better implementation
        let xor = BitsRef::bitwise_xor(lhs, rhs);
        let poison = BitsRef::bitwise_and(&BitsRef::new_unknown(lhs.size()), &xor);
        let and = BitsRef::bitwise_and(lhs, rhs);
        BitsRef::bitwise_or(&and, &poison)
    }

    /// # Safety
    ///
    /// The data must be an owned heap allocation (see [`BitsRef::owns_heap_data`]), and `self`
    /// must not be used or dropped afterwards.
    unsafe fn take_owned_box(&mut self) -> Box<[u64]> {
        debug_assert!(self.owns_heap_data());

        let mut num_words = size_to_num_words(self.size);
        if self.mode == Mode::FourValue {
            num_words *= 2;
        }

        // SAFETY: size > mode.max_inline_siz()
        let ptr = unsafe { self.data.ptr };
        let ptr = unsafe { std::slice::from_raw_parts_mut(ptr.as_ptr(), num_words) };
        let ptr = ptr as *mut [u64];
        unsafe { Box::from_raw(ptr) }
    }

    pub fn select_value(&self, at: u32) -> FvLogicValue {
        if at >= self.size().get() {
            return FvLogicValue::X;
        }

        match self.as_data_ref() {
            BitsDataRef::InlineTv(v) => FvLogicValue::from_bool((v >> at) & 1 != 0),
            BitsDataRef::SeparateTv(items) => {
                let nwords = (at / 64) as usize;
                let off = at % 64;
                FvLogicValue::from_bool((items[nwords] >> off) & 1 != 0)
            }
            BitsDataRef::InlineFv(spc, val) => {
                FvLogicValue::from_spc_and_val((spc >> at) & 1 != 0, (val >> at) & 1 != 0)
            }
            BitsDataRef::SeparateFv(items) => {
                let nwords = (at / 64) as usize;
                let off = at % 64;
                let spc = (items[nwords] >> off) & 1 != 0;
                let val = (items[self.size().get().div_ceil(64) as usize + nwords] >> off) & 1 != 0;
                FvLogicValue::from_spc_and_val(spc, val)
            }
        }
    }

    pub fn value_iter(&self) -> iter::ValueIter<'_> {
        iter::ValueIter {
            bits: self,
            start: 0,
            end: self.size().get(),
        }
    }

    pub fn display<'b>(&'b self, options: &'b BitsFormatOptions) -> BitsDisplay<'b> {
        BitsDisplay {
            bits: self,
            options,
        }
    }

    pub fn parse_binary(s: &str, size: VectorSize) -> Result<Bits, BitsParseError> {
        parse::parse_bits_binary(s, size)
    }
    pub fn parse_hexadecimal(s: &str, size: VectorSize) -> Result<Bits, BitsParseError> {
        parse::parse_bits_hexadecimal(s, size)
    }

    /// Clone a bits and lower the mode to two value if possible.
    pub fn clone_lowering_mode(&self) -> Bits {
        match self.as_data_ref() {
            BitsDataRef::InlineTv(_) | BitsDataRef::SeparateTv(_) => self.to_owned(),
            BitsDataRef::InlineFv(_, _) | BitsDataRef::SeparateFv(_) if self.contains_special() => {
                self.to_owned()
            }
            BitsDataRef::InlineFv(_, val) => BitsRef::from_u64(self.size(), val),
            BitsDataRef::SeparateFv(items) if self.size() <= Mode::TwoValue.max_inline_size() => {
                BitsRef::from_u64(self.size(), items[items.len() / 2])
            }
            BitsDataRef::SeparateFv(items) => BitsRef::from_boxed_slice(
                Mode::TwoValue,
                self.size(),
                items[items.len() / 2..].into(),
            ),
        }
    }

    /// Get a new `Bits` with `TwoValue` mode if it can be presented like that.
    fn as_lower_mode<'b>(&'b self) -> BitsRef<'b> {
        if self.mode == Mode::TwoValue || self.contains_special() {
            return self.borrow();
        }

        let size = self.size;
        match self.inline_data() {
            Ok(data) => BitsRef::from_u64(size, data >> 32),
            Err(data) => {
                BitsRef::from_borrowed_slice(Mode::TwoValue, size, &data[data.len() / 2..])
            }
        }
    }

    pub fn special_to_zero(&self) -> Bits {
        match self.as_data_ref() {
            BitsDataRef::InlineTv(_) | BitsDataRef::SeparateTv(_) => self.to_owned(),
            BitsDataRef::InlineFv(spc, val) => BitsRef::from_u64(self.size(), spc & val),
            BitsDataRef::SeparateFv(v) if self.size() <= Mode::TwoValue.max_inline_size() => {
                BitsRef::from_u64(self.size(), v[0] & v[1])
            }
            BitsDataRef::SeparateFv(v) => BitsRef::from_boxed_slice(
                Mode::TwoValue,
                self.size(),
                v[..v.len() / 2]
                    .iter()
                    .zip(&v[v.len() / 2..])
                    .map(|(spc, val)| spc & val)
                    .collect(),
            ),
        }
    }

    pub fn as_special_to_zero<'b>(&'b self) -> BitsRef<'b> {
        match self.as_data_ref() {
            BitsDataRef::InlineTv(_) | BitsDataRef::SeparateTv(_) => self.borrow(),
            BitsDataRef::InlineFv(spc, val) => BitsRef::from_u64(self.size(), spc & val),
            BitsDataRef::SeparateFv(v) if self.size() <= Mode::TwoValue.max_inline_size() => {
                BitsRef::from_u64(self.size(), v[0] & v[1])
            }
            BitsDataRef::SeparateFv(v) => BitsRef::from_boxed_slice(
                Mode::TwoValue,
                self.size(),
                v[..v.len() / 2]
                    .iter()
                    .zip(&v[v.len() / 2..])
                    .map(|(spc, val)| spc & val)
                    .collect(),
            ),
        }
    }

    pub fn try_lower_mode(mut self) -> Bits {
        if matches!(self.mode, Mode::FourValue) && !self.contains_special() {
            self = self.clone_lowering_mode();
        }
        self.into_owned()
    }

    pub fn clog2(&self) -> Option<u32> {
        if self.contains_special() {
            return None;
        }

        Some(self.size().get() - self.leading_zeroes() - if self.count_ones() == 1 { 1 } else { 0 })
    }

    pub fn logical_equal(&self, other: &BitsRef<'_>) -> FvLogicValue {
        BitsRef::bitwise_xnor(self, other).reduce_and()
    }

    pub fn sign_invert(&self) -> Bits {
        Self::subtract(&BitsRef::new_zeroed(self.size()), self)
    }

    pub fn as_signed_i64(&self) -> Option<i64> {
        if self.contains_special() {
            return None;
        }

        if let Some(value) = self.extract_u64() {
            let shift = 64 - self.size().get();
            return Some(((value << shift) as i64) >> shift);
        }

        if !self
            .slicez(64, VectorSize::new(self.size.get() - 64).unwrap())
            .eq_zero()
        {
            return None;
        }

        Some(
            self.slicez(0, VectorSize::new(64).unwrap())
                .extract_u64()
                .unwrap() as i64,
        )
    }

    pub fn as_unsigned_i64(&self) -> Option<i64> {
        if self.contains_special() {
            return None;
        }

        if let Some(value) = self.extract_u64() {
            return value.try_into().ok();
        }

        if !self
            .slicez(64, VectorSize::new(self.size.get() - 64).unwrap())
            .eq_zero()
        {
            return None;
        }

        self.slicez(0, VectorSize::new(64).unwrap())
            .extract_u64()
            .unwrap()
            .try_into()
            .ok()
    }

    pub fn as_unsigned_f64(&self) -> f64 {
        match self.as_data_ref() {
            BitsDataRef::InlineTv(val) => return val as f64,
            BitsDataRef::InlineFv(spc, val) => return (spc & val) as f64,
            BitsDataRef::SeparateTv(_) | BitsDataRef::SeparateFv(_) => {}
        }

        // @Performance. This is horrendous but who is watching.
        let s = self
            .special_to_zero()
            .display(&BitsFormatOptions {
                prefix: false,
                base: format::BitsFormatBase::Decimal,
                separator: None,
                signed: false,
                align: None,
                fill: '_',
                width: format::BitsFormatWidth::Shrink,
            })
            .to_string();
        s.parse().unwrap_or(0.0)
    }
    pub fn as_signed_f64(&self) -> f64 {
        let slf = self.sign_extend(cmp::max(self.size(), VectorSize::new(64).unwrap()));
        match slf.as_data_ref() {
            BitsDataRef::InlineTv(val) => return val as i64 as f64,
            BitsDataRef::InlineFv(spc, val) => return (spc & val) as i64 as f64,
            BitsDataRef::SeparateTv(_) | BitsDataRef::SeparateFv(_) => {}
        }

        // @Performance. This is horrendous but who is watching.
        let s = slf
            .special_to_zero()
            .display(&BitsFormatOptions {
                prefix: false,
                base: format::BitsFormatBase::Decimal,
                separator: None,
                signed: true,
                align: None,
                fill: '_',
                width: format::BitsFormatWidth::Shrink,
            })
            .to_string();
        s.parse().unwrap_or(0.0)
    }

    pub fn set_slice(&self, offset: u32, src: &BitsRef<'_>) -> Bits {
        use std::borrow::Cow;

        // Ensure that both are using the same mode.
        let (slf, src) = match (self.mode, src.mode) {
            (Mode::TwoValue, Mode::TwoValue) => (Cow::Borrowed(self), Cow::Borrowed(src)),
            (Mode::TwoValue, Mode::FourValue) => (
                Cow::Owned(self.clone().into_four_value()),
                Cow::Borrowed(src),
            ),
            (Mode::FourValue, Mode::TwoValue) => (
                Cow::Borrowed(self),
                Cow::Owned(src.clone().into_four_value()),
            ),
            (Mode::FourValue, Mode::FourValue) => (Cow::Borrowed(self), Cow::Borrowed(src)),
        };

        let mut nwords = slf.size().get().div_ceil(64) as usize;
        let mut spc_nwords = 0;
        if src.mode == Mode::FourValue {
            spc_nwords = nwords;
            nwords *= 2;
        }

        // @Performance. This is not 100% efficient as there could be arms without allocations, but
        // it is fine for now.
        let mut mask = vec![0u64; src.size().get().div_ceil(64) as usize];
        let mut dst = vec![0u64; nwords];

        // Fill with the old value.
        let slf_data = slf.as_data_ref();
        let (slf_val, slf_spc) = slf_data.to_u64_slices();
        dst[spc_nwords..].copy_from_slice(slf_val);
        if let Some(spc) = slf_spc {
            dst[..spc_nwords].copy_from_slice(spc);
        }

        // Update with the new value.
        let src_data = src.as_data_ref();
        let (src_val, src_spc) = src_data.to_u64_slices();
        set_with_mask(
            &mut mask,
            &mut dst[spc_nwords..],
            src_val,
            offset as u64,
            src.size(),
            0,
            slf.size(),
        );
        if let Some(spc) = src_spc {
            set_with_mask(
                &mut mask,
                &mut dst[..spc_nwords],
                spc,
                offset as u64,
                src.size(),
                0,
                slf.size(),
            );
        }

        if slf.size() <= slf.mode.max_inline_size() {
            match slf.mode {
                Mode::TwoValue => Self::from_u64(slf.size(), dst[0]),
                Mode::FourValue => {
                    Self::from_four_value_u64(slf.size(), dst[0] as u32, dst[1] as u32)
                }
            }
        } else {
            Self::from_boxed_slice(slf.mode, slf.size(), dst.into_boxed_slice())
        }
    }

    pub fn be_byte_planes_iter(&self) -> impl ExactSizeIterator<Item = (u8, Option<u8>)> {
        let size = self.size().get();
        let data = self.as_data_ref();
        (0..size.div_ceil(8)).rev().map(move |byte| {
            let (val, spc) = data.to_u64_slices();
            // A byte never straddles a word, as 64 is a multiple of 8.
            let word = (byte / 8) as usize;
            let shift = (byte % 8) * 8;
            let mask = 0xFFu8 >> (8 - (size - byte * 8).min(8));
            let val = (val[word] >> shift) as u8 & mask;
            let spc = spc.map(|spc| (spc[word] >> shift) as u8 | !mask);
            (val, spc)
        })
    }

    fn range_reduce<TVS: Default, FVS: Default>(
        &self,
        range: impl RangeBounds<u32>,
        tv_op: impl Fn(&mut TVS, u64, VectorSize),
        tv_finalize: impl Fn(TVS) -> FvLogicValue,
        fv_op: impl Fn(&mut FVS, u64, u64, VectorSize),
        fv_finalize: impl Fn(FVS) -> FvLogicValue,
    ) -> FvLogicValue {
        let start = match range.start_bound() {
            Bound::Included(v) => *v,
            Bound::Excluded(v) => *v + 1,
            Bound::Unbounded => 0,
        };
        let end = match range.end_bound() {
            Bound::Included(v) => *v + 1,
            Bound::Excluded(v) => *v,
            Bound::Unbounded => self.size.get(),
        };

        let end = end.min(self.size.get());
        let Some(range_size) = VectorSize::new(end.saturating_sub(start)) else {
            return FvLogicValue::L0;
        };

        match self.as_data_ref() {
            BitsDataRef::InlineTv(v) => {
                let mut state = TVS::default();
                tv_op(&mut state, v >> start, range_size);
                tv_finalize(state)
            }
            BitsDataRef::SeparateTv(items) => {
                let fst_word_size = VectorSize::new(64 - (start % 64)).unwrap().min(range_size);
                let mut woff = (start / 64) as usize;
                let boff = start % 64;

                let mut state = TVS::default();
                tv_op(&mut state, items[woff] >> boff, fst_word_size);
                woff += 1;
                let mut rem_bits = range_size.get() - fst_word_size.get();

                const VSIZE_64: VectorSize = VectorSize::new(64).unwrap();

                while rem_bits > 64 {
                    tv_op(&mut state, items[woff], VSIZE_64);
                    woff += 1;
                    rem_bits -= 64;
                }

                if let Some(lst_word_size) = VectorSize::new(rem_bits) {
                    tv_op(&mut state, items[woff], lst_word_size);
                }

                tv_finalize(state)
            }
            BitsDataRef::InlineFv(spc, val) => {
                let mut state = FVS::default();
                fv_op(&mut state, spc >> start, val >> start, range_size);
                fv_finalize(state)
            }
            BitsDataRef::SeparateFv(items) => {
                let fst_word_size = VectorSize::new(64 - (start % 64)).unwrap().min(range_size);
                let mut woff = (start / 64) as usize;
                let boff = start % 64;
                let nwords = items.len() / 2;

                let mut state = FVS::default();
                fv_op(
                    &mut state,
                    items[woff] >> boff,
                    items[nwords + woff] >> boff,
                    fst_word_size,
                );
                woff += 1;
                let mut rem_bits = range_size.get() - fst_word_size.get();

                const VSIZE_64: VectorSize = VectorSize::new(64).unwrap();

                while rem_bits > 64 {
                    fv_op(&mut state, items[woff], items[nwords + woff], VSIZE_64);
                    woff += 1;
                    rem_bits -= 64;
                }

                if let Some(lst_word_size) = VectorSize::new(rem_bits) {
                    fv_op(&mut state, items[woff], items[nwords + woff], lst_word_size);
                }

                fv_finalize(state)
            }
        }
    }

    pub fn range_reduce_or(&self, range: impl RangeBounds<u32>) -> FvLogicValue {
        struct FvState {
            spc_and_reduce: bool,
            val_or_reduce: u64,
        }

        impl Default for FvState {
            fn default() -> Self {
                Self {
                    spc_and_reduce: true,
                    val_or_reduce: 0,
                }
            }
        }

        self.range_reduce::<u64, FvState>(
            range,
            |state, w, size| *state |= w & mask_size_1to64(size.get()),
            |state| FvLogicValue::from_bool(state != 0),
            |state, spc, val, size| {
                let mask = mask_size_1to64(size.get());
                state.spc_and_reduce &= spc & mask == mask;
                state.val_or_reduce |= val & spc & mask;
            },
            |state| {
                if state.val_or_reduce != 0 {
                    FvLogicValue::L1
                } else if state.spc_and_reduce {
                    FvLogicValue::L0
                } else {
                    FvLogicValue::X
                }
            },
        )
    }

    /// Fill the `range` of bits with the given `value`.
    ///
    /// Any index in `range` outside outside `0..bitlength(self)` are ignored.
    pub fn fill_range(&mut self, range: impl RangeBounds<u32>, value: FvLogicValue) {
        let start = match range.start_bound() {
            Bound::Included(v) => *v,
            Bound::Excluded(v) => *v + 1,
            Bound::Unbounded => 0,
        };
        let end = match range.end_bound() {
            Bound::Included(v) => *v + 1,
            Bound::Excluded(v) => *v,
            Bound::Unbounded => self.size.get(),
        };

        let end = end.min(self.size.get());
        let Some(range_size) = VectorSize::new(end.saturating_sub(start)) else {
            return;
        };

        if value.is_special() {
            let slf = std::mem::replace(self, Self::new_u64(0));
            *self = slf.into_four_value();
        }

        let (spc_fill, val_fill) = match value {
            FvLogicValue::X => (0, 0),
            FvLogicValue::Z => (0, u64::MAX),
            FvLogicValue::L0 => (u64::MAX, 0),
            FvLogicValue::L1 => (u64::MAX, u64::MAX),
        };

        #[inline(always)]
        fn fill_masked(word: &mut u64, mask: u64, fill: u64) {
            *word = (*word & !mask) | (fill & mask);
        }

        fn fill_plane(plane: &mut [u64], start: u32, end: u32, fill: u64) {
            let fst_word = (start / 64) as usize;
            let lst_word = ((end - 1) / 64) as usize;
            for (w, word) in plane[fst_word..=lst_word].iter_mut().enumerate() {
                let w = fst_word + w;
                let lo = if w == fst_word { start % 64 } else { 0 };
                let hi = if w == lst_word {
                    (end - 1) % 64 + 1
                } else {
                    64
                };
                fill_masked(word, mask_size_1to64(hi - lo) << lo, fill);
            }
        }

        // @NOTE: Only valid for inline data, where `range_size <= 64`.
        let inline_mask = || mask_size_1to64(range_size.get()) << start;
        let is_inline = self.size <= self.mode.max_inline_size();
        let mode = self.mode;
        let data = self.as_mut_u64_slice();

        match (mode, is_inline) {
            (Mode::TwoValue, true) => fill_masked(&mut data[0], inline_mask(), val_fill),
            (Mode::FourValue, true) => {
                let mask = inline_mask();
                fill_masked(&mut data[0], mask, spc_fill);
                fill_masked(&mut data[0], mask << 32, val_fill);
            }

            (Mode::TwoValue, false) => fill_plane(data, start, end, val_fill),
            (Mode::FourValue, false) => {
                let (spc, val) = data.split_at_mut(data.len() / 2);
                fill_plane(spc, start, end, spc_fill);
                fill_plane(val, start, end, val_fill);
            }
        }
    }

    fn into_four_value(self) -> Bits {
        match self.as_data_ref() {
            BitsDataRef::InlineTv(val) if self.size <= Mode::FourValue.max_inline_size() => {
                Self::from_four_value_u64(
                    self.size,
                    mask_size_1to64(self.size.get()) as u32,
                    val as u32,
                )
            }
            BitsDataRef::InlineTv(val) => Self::from_boxed_slice(
                Mode::FourValue,
                self.size,
                [mask_size_1to64(self.size.get()), val].into(),
            ),
            BitsDataRef::SeparateTv(items) => {
                // @NOTE: Final masking of the spc plane is done by from_boxed_slice.
                let data = std::iter::repeat_n(u64::MAX, items.len())
                    .chain(items.iter().copied())
                    .collect();
                BitsRef::from_boxed_slice(Mode::FourValue, self.size, data)
            }
            BitsDataRef::InlineFv(_, _) => self.into_owned(),
            BitsDataRef::SeparateFv(_) => self.into_owned(),
        }
    }

    /// Try to get the inline data for the bits.
    fn inline_data(&self) -> Result<u64, &[u64]> {
        const { assert!(cfg!(target_endian = "little")) }
        if self.size <= self.mode.max_inline_size() {
            // SAFETY: size <= MAX_INLINE_SIZE
            let data = unsafe { self.data.inline };
            Ok(data)
        } else {
            // SAFETY: size > MAX_INLINE_SIZE
            let mut num_words = size_to_num_words(self.size);
            if self.mode == Mode::FourValue {
                num_words *= 2;
            }
            Err(unsafe { std::slice::from_raw_parts(self.data.ptr.as_ptr(), num_words) })
        }
    }
}

macro_rules! impl_shift {
    ($(($f:ident, $tv_op:ident, $fv_op:ident)),+ $(,)?) => {
        impl<'a> BitsRef<'a> {
        $(
        pub fn $f(&self, amount: u32) -> Bits {
            let data_ref = self.as_data_ref();

            match data_ref {
                BitsDataRef::InlineTv(_) | BitsDataRef::SeparateTv(_) => {
                    let mut shifted = Self::new_zeroed(self.size());
                    crate::shift::$tv_op(
                        shifted.as_mut_u64_slice(),
                        self.as_u64_slice(),
                        amount,
                        self.size(),
                    );
                    shifted
                }
                BitsDataRef::InlineFv(spc, val) => {
                    let mut dst = [0u64, 0u64];
                    crate::shift::$fv_op(
                        &mut dst,
                        &[spc, val],
                        amount,
                        self.size(),
                    );
                    Self::from_four_value_u64(self.size(), dst[0] as u32, dst[1] as u32)
                }
                BitsDataRef::SeparateFv(slice) => {
                    let mut shifted = Self::new_unknown(self.size());
                    crate::shift::$fv_op(
                        shifted.as_mut_u64_slice(),
                        slice,
                        amount,
                        self.size(),
                    );
                    shifted
                }
            }
        }
        )+
        }
    }
}

impl_shift! {
    (logical_shift_left, tv_l_logical_shift_left, fv_l_logical_shift_left),
    (logical_shift_right, tv_l_logical_shift_right, fv_l_logical_shift_right),
    (arithmetic_shift_right, tv_l_arithmetic_shift_right, fv_l_arithmetic_shift_right),
}

impl fmt::Display for BitsRef<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}",
            self.display(&BitsFormatOptions {
                prefix: true,
                base: if self.contains_special() {
                    format::BitsFormatBase::Binary
                } else {
                    format::BitsFormatBase::UpperHex
                },
                separator: Some('_'),
                align: None,
                fill: '0',
                signed: false,
                width: format::BitsFormatWidth::Expand
            })
        )
    }
}

pub type VectorSize = NonZeroU32;

impl<'a> BitsDataRef<'a> {
    pub fn to_u64_slices(&self) -> (&[u64], Option<&[u64]>) {
        match self {
            BitsDataRef::InlineTv(v) => (std::slice::from_ref(v), None),
            BitsDataRef::SeparateTv(v) => (v, None),
            BitsDataRef::InlineFv(spc, val) => {
                (std::slice::from_ref(val), Some(std::slice::from_ref(spc)))
            }
            BitsDataRef::SeparateFv(items) => {
                let nwords = items.len() / 2;
                (&items[nwords..], Some(&items[..nwords]))
            }
        }
    }
}
