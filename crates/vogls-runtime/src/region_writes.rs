use std::mem::offset_of;

use vogls_bits::{BitsDataRef, BitsRef};
use vogls_ir::SignalSlice;
use vogls_utils::FfiVec;

use crate::RtSignalKey;
use crate::commit::WriteTx;

#[repr(C)]
#[derive(Default, Clone)]
pub struct RegionWriteTable {
    pub txs: FfiVec<RegionWrite>,
    /// The data of the writes that does not fit inline.
    pub spill: FfiVec<u64>,
}

/// One scheduled write into a slice of a signal.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegionWrite {
    /// The data
    /// - inline if #bits <= 64 for TV, if #bits <= 32 for FV
    /// - otherwise, outlined in `spill`
    pub data: u64,
    pub signal: RtSignalKey,
    pub slice: SignalSlice,
}

impl RegionWrite {
    pub const DATA_OFFSET: usize = offset_of!(Self, data);
    pub const SIGNAL_OFFSET: usize = offset_of!(Self, signal);
    pub const SLICE_OFFSET: usize = offset_of!(Self, slice);

    #[inline(always)]
    pub fn tx(&self) -> WriteTx {
        WriteTx {
            data: self.data,
            slice: self.slice,
        }
    }
}

impl RegionWriteTable {
    pub const TXS_OFFSET: usize = offset_of!(Self, txs);
    pub const SPILL_OFFSET: usize = offset_of!(Self, spill);

    pub fn is_empty(&self) -> bool {
        self.txs.is_empty()
    }

    pub fn len(&self) -> usize {
        self.txs.len()
    }

    /// Appends a write of `bits` into `signal` at `offset`. The write must lie within the signal,
    /// and `bits` must have the mode of the signal.
    pub fn push(&mut self, signal: RtSignalKey, offset: u32, bits: &BitsRef<'_>) {
        let data = match bits.as_data_ref() {
            BitsDataRef::InlineTv(value) => value,
            BitsDataRef::InlineFv(spc, val) => spc | (val << 32),
            BitsDataRef::SeparateTv(words) | BitsDataRef::SeparateFv(words) => {
                let index = self.spill.len() as u64;
                for &word in words {
                    self.spill.push(word);
                }
                index
            }
        };
        self.txs.push(RegionWrite {
            data,
            signal,
            slice: SignalSlice::from_width(offset, bits.size()).unwrap(),
        });
    }

    /// Hands every write to `commit` in the order they were appended, with the spill that a
    /// spilled write indexes, and clears the table, keeping its capacity.
    pub fn drain(&mut self, mut commit: impl FnMut(RtSignalKey, WriteTx, &[u64])) {
        for write in self.txs.as_slice() {
            commit(write.signal, write.tx(), self.spill.as_slice());
        }
        self.txs.clear();
        self.spill.clear();
    }
}
