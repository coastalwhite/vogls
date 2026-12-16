use std::mem::offset_of;

use vogls_ir::{SignalSlice, VectorSize};

use crate::RtSignalKey;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegionWrite {
    pub signal: RtSignalKey,
    /// The first written bit.
    pub lsb: u32,
    /// The number of written bits, or zero for a write of the whole signal.
    pub width: u32,
}

impl RegionWrite {
    pub const SIGNAL_OFFSET: usize = offset_of!(Self, signal);
    pub const LSB_OFFSET: usize = offset_of!(Self, lsb);
    pub const WIDTH_OFFSET: usize = offset_of!(Self, width);

    #[inline(always)]
    pub fn whole(signal: RtSignalKey) -> Self {
        Self {
            signal,
            lsb: 0,
            width: 0,
        }
    }

    #[inline(always)]
    pub fn partial(signal: RtSignalKey, slice: SignalSlice) -> Self {
        Self {
            signal,
            lsb: slice.lsb(),
            width: slice.width().get(),
        }
    }

    #[inline(always)]
    pub fn slice(&self, signal_size: VectorSize) -> SignalSlice {
        match VectorSize::new(self.width) {
            None => SignalSlice::with_end(signal_size),
            Some(width) => SignalSlice::from_width(self.lsb, width).unwrap(),
        }
    }
}
