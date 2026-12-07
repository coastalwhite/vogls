use vogls_bits::edge::{fv_negedge, fv_posedge};
use vogls_bits::{Mode, SixBitSize};
use vogls_codegen::{HeapAlignment, HeapRef};
use vogls_ir::{Bits, SignalSlice, WatchCondition, WatchEdge};

/// The transition a [`PokeCondition`] waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PokeEdge {
    /// Any change of any bit of the slice.
    Any,
    /// A positive edge of the bit.
    Posedge,
    /// A negative edge of the bit.
    Negedge,
}

/// A watch on a slice of a signal, as the runtime checks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PokeCondition {
    pub slice: SignalSlice,
    pub edge: PokeEdge,
}

impl From<WatchCondition> for PokeCondition {
    fn from(condition: WatchCondition) -> Self {
        let edge = match condition.edge {
            WatchEdge::Any { .. } => PokeEdge::Any,
            WatchEdge::Posedge => PokeEdge::Posedge,
            WatchEdge::Negedge => PokeEdge::Negedge,
        };
        Self {
            slice: condition.slice(),
            edge,
        }
    }
}

/// A slice of a signal on the heap, as it was before a write to it.
pub struct SignalPoke {
    signal: HeapRef,
    mode: Mode,
    slice: SignalSlice,
    before: Bits,
}

impl SignalPoke {
    /// Remembers `slice` of the signal at `signal`, which is about to be written.
    pub fn before(heap: &[u64], signal: HeapRef, mode: Mode, slice: SignalSlice) -> Self {
        Self {
            signal,
            mode,
            slice,
            before: load_slice(heap, signal, mode, slice),
        }
    }

    /// The slice of the signal that is written.
    pub fn slice(&self) -> SignalSlice {
        self.slice
    }

    /// Compares the slice to its value on `heap`, after the write.
    ///
    /// Calls `wake` with the position in `conditions` of every condition that the change
    /// triggers, and returns whether any bit of the slice changed.
    pub fn after(
        &self,
        heap: &[u64],
        conditions: impl IntoIterator<Item = PokeCondition>,
        mut wake: impl FnMut(usize),
    ) -> bool {
        let after = load_slice(heap, self.signal, self.mode, self.slice);
        if after == self.before {
            return false;
        }

        for (index, condition) in conditions.into_iter().enumerate() {
            let Some(overlap) = condition.slice.overlapping_slice(self.slice) else {
                continue;
            };
            let lo = overlap.lsb() - self.slice.lsb();
            let triggered = match condition.edge {
                PokeEdge::Any => {
                    let width = overlap.width();
                    self.before.slicez(lo, width) != after.slicez(lo, width)
                }
                PokeEdge::Posedge => {
                    fv_posedge(self.before.select_value(lo), after.select_value(lo))
                }
                PokeEdge::Negedge => {
                    fv_negedge(self.before.select_value(lo), after.select_value(lo))
                }
            };
            if triggered {
                wake(index);
            }
        }
        true
    }
}

/// Loads `slice` of the signal at `signal`.
fn load_slice(heap: &[u64], signal: HeapRef, mode: Mode, slice: SignalSlice) -> Bits {
    assert!(
        slice.msb() < signal.size.get(),
        "slice is outside of its signal"
    );
    let size = slice.width();
    let spc_base = signal.offset.bit_offset as u64 + u64::from(slice.lsb());
    let nwords = size.get().div_ceil(64) as usize;
    let plane = |base: u64| {
        (0..nwords).map(move |i| {
            let n = SixBitSize::new((size.get() - 64 * i as u32).min(64) as u8).unwrap();
            read_bits(heap, base + 64 * i as u64, n)
        })
    };

    match (mode, mode.inline_size(size)) {
        (Mode::TwoValue, Some(size)) => {
            Bits::from_u64(size.to_vector_size(), read_bits(heap, spc_base, size))
        }
        (Mode::FourValue, Some(size)) => {
            let val_base = HeapAlignment::spc_offset_to_val_offset(signal.size, spc_base);
            let spc = read_bits(heap, spc_base, size);
            let val = read_bits(heap, val_base, size);
            Bits::from_four_value_u64(size.to_vector_size(), spc as u32, val as u32)
        }

        (Mode::TwoValue, None) => Bits::from_boxed_slice(mode, size, plane(spc_base).collect()),
        (Mode::FourValue, None) => {
            let val_base = HeapAlignment::spc_offset_to_val_offset(signal.size, spc_base);
            Bits::from_boxed_slice(mode, size, plane(spc_base).chain(plane(val_base)).collect())
        }
    }
}

fn read_bits(heap: &[u64], bit: u64, size: SixBitSize) -> u64 {
    let (w, sh) = ((bit / 64) as usize, (bit % 64) as u32);
    let mut value = heap[w] >> sh;
    if sh + size as u32 > 64 {
        value |= heap[w + 1] << (64 - sh);
    }
    size.mask(value)
}
