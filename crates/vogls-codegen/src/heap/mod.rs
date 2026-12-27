//! The `Heap` is the main structure containing:
//! 1. The signal data of a simulation
//! 2. Large constants
//! 3. Any kind of spill area
//!
//! The heap is addressed by an 64-bit offset and a non-zero bit-length. For sections of the heap,
//! the assigned slots are grouped by size to prevent fragmentation.
//!
//! The bit alignment is the number of next power of two of the required storage bits. This
//! alignment and related properties are calculated by the [`HeapAlignment`] enum. For four-valued
//! logic, the special (`spc`) and value plane (`val`) are encoded as `spc | (val << bit_length)`
//! except for bit-lengths larger than 32 where both the special and value planes are encoded as
//! their own words.

use std::cell::Cell;
use std::fmt;
use std::ops::{Deref, DerefMut};

use vogls_bits::util::mask_size_1to64;
use vogls_bits::{BitsDataRef, BitsRef, SixBitSize};
use vogls_ir::{LogicMode, Mode, VectorSize};

mod alignment;
mod builder;

pub use alignment::HeapAlignment;
pub use builder::HeapBuilder;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HeapOffset {
    pub bit_offset: usize,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HeapRef {
    pub offset: HeapOffset,
    pub size: VectorSize,
}
impl HeapRef {
    pub fn to_fv_size(mut self) -> HeapRef {
        self.size = self.size.checked_mul(VectorSize::new(2).unwrap()).unwrap();
        self
    }

    fn is_aligned(&self) -> bool {
        let alignment = self.size.get().next_power_of_two().min(64);
        self.offset.bit_offset.is_multiple_of(alignment as usize)
    }
}

impl HeapOffset {
    pub fn to_ref(self, size: VectorSize) -> HeapRef {
        HeapRef { offset: self, size }
    }
}

impl fmt::Display for HeapOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "t{}", self.bit_offset)
    }
}

#[derive(Clone)]
pub struct Heap(pub Box<[u64]>);

#[repr(transparent)]
pub struct HeapView([u64]);

// SAFETY:
// 1. HeapView is a transparent wrapper around [u64]
// 2. All fields other than the inner are trivially constructable
// 3. No additional alignment requirements
// 4. No functions are overwritten
unsafe impl bytemuck::TransparentWrapper<[u64]> for HeapView {}

impl Deref for Heap {
    type Target = HeapView;
    #[inline(always)]
    fn deref(&self) -> &HeapView {
        use bytemuck::TransparentWrapper;
        HeapView::wrap_ref(self.0.as_ref())
    }
}
impl DerefMut for Heap {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut HeapView {
        use bytemuck::TransparentWrapper;
        HeapView::wrap_mut(self.0.as_mut())
    }
}

impl HeapView {
    pub fn as_words(&self) -> &[u64] {
        &self.0
    }

    pub fn as_mut_words(&mut self) -> &mut [u64] {
        &mut self.0
    }

    pub fn read_bits<'a>(&'a self, at: HeapRef, mode: LogicMode) -> BitsRef<'a> {
        let bm = Mode::from(mode);
        match (mode, bm.inline_size(at.size)) {
            (LogicMode::TwoValue, Some(size)) => {
                let woff = at.offset.bit_offset / 64;
                let boff = at.offset.bit_offset % 64;
                let word = self.0[woff] >> boff;
                BitsRef::from_u64(size.into(), size.mask(word))
            }
            (LogicMode::FourValue, Some(size)) => {
                let woff = at.offset.bit_offset / 64;
                let boff = at.offset.bit_offset % 64;
                let word = self.0[woff] >> boff;
                let mask = size.mask(u64::MAX);
                let spc = word & mask;
                let val = (word >> size as u32) & mask;
                BitsRef::from_four_value_u64(size.into(), spc as u32, val as u32)
            }

            (LogicMode::TwoValue, None) => {
                let woff = at.offset.bit_offset / 64;
                let nwords = at.size.get().div_ceil(64) as usize;
                let words = &self.0[woff..woff + nwords];
                BitsRef::from_borrowed_slice(bm, at.size, words)
            }
            (LogicMode::FourValue, None) => {
                let woff = at.offset.bit_offset / 64;
                let nplanewords = at.size.get().div_ceil(64) as usize;
                let nwords = nplanewords * 2;
                let words = &self.0[woff..woff + nwords];
                BitsRef::from_borrowed_slice(bm, at.size, words)
            }
        }
    }

    pub fn write_bits(&mut self, value: BitsRef<'_>, at: HeapOffset, mode: LogicMode) {
        let size = value.size();
        match (mode, value.as_data_ref()) {
            (LogicMode::TwoValue, BitsDataRef::InlineTv(val)) => {
                let mask = mask_size_1to64(value.size().get());
                let woff = at.bit_offset / 64;
                let boff = at.bit_offset % 64;
                let word = &mut self.0[woff];
                let new_word = *word & !(mask << boff) | (val << boff);
                *word = new_word;
            }
            (LogicMode::TwoValue, BitsDataRef::InlineFv(spc, val)) => {
                let mask = mask_size_1to64(value.size().get());
                let woff = at.bit_offset / 64;
                let boff = at.bit_offset % 64;
                let word = &mut self.0[woff];
                let val = val & spc;
                let new_word = *word & !(mask << boff) | (val << boff);
                *word = new_word;
            }
            (LogicMode::TwoValue, BitsDataRef::SeparateTv(val)) => {
                let woff = at.bit_offset / 64;
                let nwords = value.size().get().div_ceil(64) as usize;
                let words = &mut self.0[woff..woff + nwords];
                words.copy_from_slice(val);
            }
            (LogicMode::TwoValue, BitsDataRef::SeparateFv(data)) => {
                let woff = at.bit_offset / 64;
                let nwords = value.size().get().div_ceil(64) as usize;
                let words = &mut self.0[woff..woff + nwords];
                words
                    .iter_mut()
                    .zip(data[..nwords].iter().zip(&data[nwords..]))
                    .for_each(|(dst, (spc, val))| *dst = *spc & *val);
            }

            (LogicMode::FourValue, BitsDataRef::InlineTv(val)) if size >= Heap::FV_U64_MIN_SIZE => {
                let woff = at.bit_offset / 64;
                let words = &mut self.0[woff..woff + 2];
                words.copy_from_slice(&[mask_size_1to64(size.get()), val]);
            }
            (LogicMode::FourValue, BitsDataRef::InlineTv(val)) => {
                let mask = mask_size_1to64(size.get() * 2);
                let woff = at.bit_offset / 64;
                let boff = at.bit_offset % 64;
                let word = &mut self.0[woff];
                let spc = mask_size_1to64(size.get());
                let data = spc | (val << size.get());
                let new_word = *word & !(mask << boff) | data << boff;
                *word = new_word;
            }
            (LogicMode::FourValue, BitsDataRef::InlineFv(spc, val)) => {
                let mask = mask_size_1to64(size.get() * 2);
                let woff = at.bit_offset / 64;
                let boff = at.bit_offset % 64;
                let word = &mut self.0[woff];
                let data = spc | (val << size.get());
                let new_word = *word & !(mask << boff) | data << boff;
                *word = new_word;
            }
            (LogicMode::FourValue, BitsDataRef::SeparateTv(val)) => {
                let woff = at.bit_offset / 64;
                let nwords = value.size().get().div_ceil(64) as usize;
                let words = &mut self.0[woff..woff + 2 * nwords];
                words[..nwords].fill(u64::MAX);
                if let Some(sbs) = SixBitSize::last_word_size(value.size()) {
                    words[nwords - 1] = sbs.mask(u64::MAX);
                }
                words[nwords..].copy_from_slice(val);
            }
            (LogicMode::FourValue, BitsDataRef::SeparateFv(data)) => {
                let woff = at.bit_offset / 64;
                let nwords = value.size().get().div_ceil(64) as usize;
                let words = &mut self.0[woff..woff + 2 * nwords];
                words.copy_from_slice(data);
            }
        }
    }

    pub fn read_partial_bits(
        &self,
        at: HeapRef,
        spread: VectorSize,
        mode: LogicMode,
    ) -> BitsRef<'_> {
        let bm = Mode::from(mode);
        let spc_off = at.offset.bit_offset;
        let val_off = HeapAlignment::spc_offset_to_val_offset(spread, spc_off as u64) as usize;
        match (mode, bm.inline_size(at.size)) {
            (LogicMode::TwoValue, Some(size)) => {
                BitsRef::from_u64(at.size, self.read_partial_word(spc_off, size))
            }
            (LogicMode::FourValue, Some(size)) => {
                let spc = self.read_partial_word(spc_off, size);
                let val = self.read_partial_word(val_off, size);
                BitsRef::from_four_value_u64(at.size, spc as u32, val as u32)
            }

            (LogicMode::TwoValue, None) => {
                let words = self.read_partial_plane(spc_off, at.size).collect();
                BitsRef::from_boxed_slice(bm, at.size, words)
            }
            (LogicMode::FourValue, None) => {
                let spc = self.read_partial_plane(spc_off, at.size);
                let val = self.read_partial_plane(val_off, at.size);
                BitsRef::from_boxed_slice(bm, at.size, spc.chain(val).collect())
            }
        }
    }

    pub fn write_partial_bits(
        &mut self,
        value: BitsRef<'_>,
        at: HeapOffset,
        spread: VectorSize,
        mode: LogicMode,
    ) {
        let size = value.size();
        let nwords = size.get().div_ceil(64) as usize;
        let spc_off = at.bit_offset;
        let val_off = HeapAlignment::spc_offset_to_val_offset(spread, spc_off as u64) as usize;
        match (mode, value.as_data_ref()) {
            (LogicMode::TwoValue, BitsDataRef::InlineTv(val)) => {
                self.write_partial_plane(spc_off, size, [val]);
            }
            (LogicMode::TwoValue, BitsDataRef::InlineFv(spc, val)) => {
                self.write_partial_plane(spc_off, size, [spc & val]);
            }
            (LogicMode::TwoValue, BitsDataRef::SeparateTv(val)) => {
                self.write_partial_plane(spc_off, size, val.iter().copied());
            }
            (LogicMode::TwoValue, BitsDataRef::SeparateFv(data)) => {
                let (spc, val) = data.split_at(nwords);
                let words = spc.iter().zip(val).map(|(spc, val)| spc & val);
                self.write_partial_plane(spc_off, size, words);
            }

            (LogicMode::FourValue, BitsDataRef::InlineTv(val)) => {
                self.write_partial_plane(spc_off, size, [u64::MAX]);
                self.write_partial_plane(val_off, size, [val]);
            }
            (LogicMode::FourValue, BitsDataRef::InlineFv(spc, val)) => {
                self.write_partial_plane(spc_off, size, [spc]);
                self.write_partial_plane(val_off, size, [val]);
            }
            (LogicMode::FourValue, BitsDataRef::SeparateTv(val)) => {
                self.write_partial_plane(spc_off, size, std::iter::repeat_n(u64::MAX, nwords));
                self.write_partial_plane(val_off, size, val.iter().copied());
            }
            (LogicMode::FourValue, BitsDataRef::SeparateFv(data)) => {
                let (spc, val) = data.split_at(nwords);
                self.write_partial_plane(spc_off, size, spc.iter().copied());
                self.write_partial_plane(val_off, size, val.iter().copied());
            }
        }
    }

    fn read_partial_word(&self, bit_offset: usize, size: SixBitSize) -> u64 {
        let woff = bit_offset / 64;
        let boff = bit_offset % 64;
        let mut word = self.0[woff] >> boff;
        if boff + size as usize > 64 {
            word |= self.0[woff + 1] << (64 - boff);
        }
        size.mask(word)
    }

    fn write_partial_word(&mut self, bit_offset: usize, size: SixBitSize, value: u64) {
        let woff = bit_offset / 64;
        let boff = bit_offset % 64;
        let mask = size.mask(u64::MAX);
        let value = value & mask;
        let word = &mut self.0[woff];
        *word = *word & !(mask << boff) | (value << boff);
        if boff + size as usize > 64 {
            let word = &mut self.0[woff + 1];
            *word = *word & !(mask >> (64 - boff)) | (value >> (64 - boff));
        }
    }

    fn read_partial_plane(
        &self,
        bit_offset: usize,
        size: VectorSize,
    ) -> impl Iterator<Item = u64> + '_ {
        partial_words(bit_offset, size).map(|(offset, size)| self.read_partial_word(offset, size))
    }

    fn write_partial_plane(
        &mut self,
        bit_offset: usize,
        size: VectorSize,
        words: impl IntoIterator<Item = u64>,
    ) {
        for ((offset, size), word) in partial_words(bit_offset, size).zip(words) {
            self.write_partial_word(offset, size, word);
        }
    }
}

fn partial_words(bit_offset: usize, size: VectorSize) -> impl Iterator<Item = (usize, SixBitSize)> {
    (0..size.get()).step_by(64).map(move |i| {
        let size = SixBitSize::new((size.get() - i).min(64) as u8).unwrap();
        (bit_offset + i as usize, size)
    })
}

impl Heap {
    pub const TV_SUBBITS_MAX_SIZE: VectorSize = VectorSize::new(4).unwrap();
    pub const TV_U64_MIN_SIZE: VectorSize = VectorSize::new(65).unwrap();

    pub const FV_SUBBITS_MAX_SIZE: VectorSize = VectorSize::new(2).unwrap();
    pub const FV_U64_MIN_SIZE: VectorSize = VectorSize::new(33).unwrap();

    pub fn get_u64_cell_slices<const N: usize>(
        &mut self,
        slices: [(HeapOffset, usize); N],
    ) -> [&[Cell<u64>]; N] {
        let mut out: [&[Cell<u64>]; N] = [&[]; N];
        let cell_slice = Cell::as_slice_of_cells(Cell::from_mut(&mut self.0));
        for (i, (at, nwords)) in slices.iter().enumerate() {
            debug_assert_eq!(at.bit_offset % 64, 0);
            let word_idx = at.bit_offset / 64;
            out[i] = &cell_slice[word_idx..word_idx + *nwords];
        }
        out
    }

    pub fn get_u64_slice(&self, at: HeapOffset, nwords: usize) -> &[u64] {
        debug_assert_eq!(at.bit_offset % 64, 0);
        &self.0[at.bit_offset / 64..][..nwords]
    }
    pub fn get_mut_u64_slice(&mut self, at: HeapOffset, nwords: usize) -> &mut [u64] {
        debug_assert_eq!(at.bit_offset % 64, 0);
        &mut self.0[at.bit_offset / 64..][..nwords]
    }

    pub fn get_u64(&self, at: HeapOffset) -> u64 {
        self.get_u64_slice(at, 1)[0]
    }
    pub fn get_mut_u64(&mut self, at: HeapOffset) -> &mut u64 {
        &mut self.get_mut_u64_slice(at, 1)[0]
    }

    pub fn load_unaligned_bits<'a>(&'a self, at: HeapRef, logic_mode: LogicMode) -> BitsRef<'a> {
        if at.is_aligned() {
            return self.read_bits(at, logic_mode);
        }

        todo!()
    }
}
