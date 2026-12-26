use vogls_bits::BitsDataRef;
use vogls_ir::{Bits, LogicMode, VectorSize};

use crate::HeapAlignment;

use super::{Heap, HeapOffset, HeapRef};

#[derive(Default)]
pub struct HeapBuilder {
    top: usize,
    padding: usize,
    constants: Vec<(HeapOffset, Bits, LogicMode)>,
    /// Constants in the word layout of [`Self::claim_constant_words`], by word index.
    word_constants: Vec<(usize, Bits, LogicMode)>,
}

impl HeapBuilder {
    pub fn new() -> Self {
        Self {
            top: 0,
            padding: 0,
            constants: Vec::new(),
            word_constants: Vec::new(),
        }
    }

    #[inline(always)]
    pub fn shadow_offset(mode: LogicMode, size: VectorSize, offset: u64, index: u32) -> u64 {
        let physical_bits = HeapAlignment::num_phys_bits(size, mode);
        offset + (u64::from(index) + 1) * u64::from(physical_bits.get())
    }

    pub fn claim_with_shadows(
        &mut self,
        mode: LogicMode,
        size: VectorSize,
        num_shadows: u32,
    ) -> HeapRef {
        let signal = self.claim(mode, size);
        for index in 0..num_shadows {
            let shadow = self.claim(mode, size);
            assert_eq!(
                shadow.offset.bit_offset as u64,
                Self::shadow_offset(mode, size, signal.offset.bit_offset as u64, index),
            );
        }
        signal
    }

    pub fn claim(&mut self, mode: LogicMode, size: VectorSize) -> HeapRef {
        let alignment = HeapAlignment::new(size, mode);
        let bit_alignment = 1usize << (alignment as u32);
        let bit_size = HeapAlignment::num_phys_bits(size, mode).get() as usize;

        self.padding += self.top.next_multiple_of(bit_alignment) - self.top;
        self.top = self.top.next_multiple_of(bit_alignment);
        let heap_ref = HeapRef {
            offset: HeapOffset {
                bit_offset: self.top,
            },
            size,
        };
        self.top += bit_size;
        heap_ref
    }

    pub fn claim_constant(&mut self, mode: LogicMode, bits: Bits) -> HeapRef {
        let heap_ref = self.claim(mode, bits.size());
        self.constants.push((heap_ref.offset, bits, mode));
        heap_ref
    }

    /// Claims a constant in whole words.
    pub fn claim_constant_words(&mut self, mode: LogicMode, bits: Bits) -> usize {
        let nwords = bits.size().get().div_ceil(64) as usize;
        let planes = match mode {
            LogicMode::TwoValue => 1,
            LogicMode::FourValue => 2,
        };
        let word = self.claim_words(planes * nwords) / 64;
        self.word_constants.push((word, bits, mode));
        word
    }

    pub fn claim_words(&mut self, num_words: usize) -> usize {
        self.padding += self.top.next_multiple_of(64) - self.top;
        self.top = self.top.next_multiple_of(64);
        let offset = self.top;
        self.top += num_words * 64;
        offset
    }

    pub fn top(&self) -> usize {
        self.top
    }
    pub fn padding(&self) -> usize {
        self.padding
    }

    pub fn finish(self) -> Heap {
        let mut heap = Heap(vec![0u64; self.top.div_ceil(64)].into());
        for (heap_offset, value, mode) in self.constants {
            heap.write_bits(value, heap_offset, mode);
        }
        for (word, value, mode) in self.word_constants {
            let size = value.size();
            let nwords = size.get().div_ceil(64) as usize;
            // Two-valued data is fully known: a special plane of all ones.
            let known = || {
                (0..nwords).map(move |i| {
                    let bits = (size.get() - 64 * i as u32).min(64);
                    u64::MAX >> (64 - bits)
                })
            };
            let words: Vec<u64> = match (value.as_data_ref(), mode) {
                (BitsDataRef::InlineTv(val), LogicMode::TwoValue) => vec![val],
                (BitsDataRef::InlineTv(val), LogicMode::FourValue) => {
                    known().chain([val]).collect()
                }
                (BitsDataRef::InlineFv(_, val), LogicMode::TwoValue) => vec![val],
                (BitsDataRef::InlineFv(spc, val), LogicMode::FourValue) => vec![spc, val],
                (BitsDataRef::SeparateTv(words), LogicMode::TwoValue)
                | (BitsDataRef::SeparateFv(words), LogicMode::FourValue) => words.to_vec(),
                (BitsDataRef::SeparateTv(words), LogicMode::FourValue) => {
                    known().chain(words.iter().copied()).collect()
                }
                (BitsDataRef::SeparateFv(words), LogicMode::TwoValue) => words[nwords..].to_vec(),
            };
            heap.0[word..word + words.len()].copy_from_slice(&words);
        }
        heap
    }
}
