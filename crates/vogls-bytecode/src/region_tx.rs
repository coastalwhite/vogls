use std::fmt;

use vogls_ir::{LogicMode, SignalSlice, VSIZE_32, VSIZE_64, VectorSize};
use vogls_runtime::region_writes::RegionWrite;
use vogls_runtime::{RtSignalKey, RuntimeState};
use vogls_utils::TableKey;

use crate::reg::{Reg, RegInfo, Regs};
use crate::{
    Bytecode, BytecodeEncoder, BytecodeInstruction, BytecodeListeners, BytecodeOpcode, ColdContext,
    InlineNBitSize, Schedule, UnsignedImmediate, decode_bytecode_u64, encode_bytecode_u64,
    safe_additional_slots, write_padded_mnemonic,
};

pub struct RegionTxConst {
    rcond: Reg,
    region: u8,
    // 18 bits unused
}

pub struct RegionTxConstPartial {
    rcond: Reg,
    region: u8,
    offset: UnsignedImmediate<10>,
    width: InlineNBitSize<8>,
}

pub struct RegionTxVar {
    rcond: Reg,
    roff: Reg,
    region: u8,
    width: InlineNBitSize<14>,
}

pub struct RegionTxVarBounds {
    rcond: Reg,
    roff: Reg,
    rlb: Reg,
    region: u8,
    width: InlineNBitSize<10>,
}

/// The number of slots that the signal of a scheduled write takes up.
const SIGNAL_SLOTS: u8 = 2;

fn condition_operand(rcond: Reg) -> RegInfo {
    RegInfo::register("rcond", rcond, LogicMode::TwoValue, Some(VSIZE_64))
}

fn offset_operand(name: &'static str, reg: Reg) -> RegInfo {
    RegInfo::register(name, reg, LogicMode::TwoValue, Some(VSIZE_32))
}

impl BytecodeInstruction for RegionTxConst {
    fn num_additional_slots(&self) -> u8 {
        SIGNAL_SLOTS
    }

    fn extract(v: Bytecode) -> Self {
        debug_assert_eq!(v.opcode(), BytecodeOpcode::RegionTxConst as u8);
        let v = v.0;
        Self {
            rcond: Reg::new_masked(v >> 8),
            region: ((v >> 12) & 0b11) as u8,
        }
    }

    fn encode(&self) -> Bytecode {
        Bytecode(
            BytecodeOpcode::RegionTxConst as u32
                | ((self.rcond as u32) << 8)
                | (u32::from(self.region) << 12),
        )
    }

    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { rcond, region } = self;
        write_padded_mnemonic(f, "regiontx")?;
        write!(f, "{rcond}, r{region}")
    }

    fn source_operands(&self, _code: &[Bytecode], _pc: u64, operands: &mut Vec<RegInfo>) {
        operands.push(condition_operand(self.rcond));
    }

    fn dest_operands(&self, _code: &[Bytecode], _pc: u64, _operands: &mut Vec<RegInfo>) {}

    #[inline(always)]
    fn execute(
        self,
        code: &[Bytecode],
        regs: &mut Regs,
        pc: &mut u64,
        _state: &mut RuntimeState,
        schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let slots = safe_additional_slots(*pc, code);
        *pc += self.num_additional_slots() as u64;
        if regs[self.rcond] == 0 {
            return;
        }

        let signal = RtSignalKey::from_u64(decode_bytecode_u64(&slots[..])).unwrap();
        schedule.regions[usize::from(self.region)]
            .writes
            .push(RegionWrite::whole(signal));
    }
}

impl BytecodeInstruction for RegionTxConstPartial {
    fn num_additional_slots(&self) -> u8 {
        SIGNAL_SLOTS + u8::from(!self.width.is_inline()) + u8::from(!self.offset.is_inline())
    }

    fn extract(v: Bytecode) -> Self {
        debug_assert_eq!(v.opcode(), BytecodeOpcode::RegionTxConstPartial as u8);
        let v = v.0;
        Self {
            rcond: Reg::new_masked(v >> 8),
            region: ((v >> 12) & 0b11) as u8,
            offset: UnsignedImmediate::new_masked(v >> 14),
            width: InlineNBitSize::new_masked(v >> 24),
        }
    }

    fn encode(&self) -> Bytecode {
        Bytecode(
            BytecodeOpcode::RegionTxConstPartial as u32
                | ((self.rcond as u32) << 8)
                | (u32::from(self.region) << 12)
                | (self.offset.encode() << 14)
                | (self.width.encode() << 24),
        )
    }

    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            rcond,
            region,
            offset,
            width,
        } = self;
        write_padded_mnemonic(f, "regiontxpartial")?;
        write!(f, "{rcond}, {offset}, |{width}|, r{region}")
    }

    fn source_operands(&self, _code: &[Bytecode], _pc: u64, operands: &mut Vec<RegInfo>) {
        operands.push(condition_operand(self.rcond));
    }

    fn dest_operands(&self, _code: &[Bytecode], _pc: u64, _operands: &mut Vec<RegInfo>) {}

    #[inline(always)]
    fn execute(
        self,
        code: &[Bytecode],
        regs: &mut Regs,
        pc: &mut u64,
        _state: &mut RuntimeState,
        schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let slots = safe_additional_slots(*pc, code);
        *pc += self.num_additional_slots() as u64;
        if regs[self.rcond] == 0 {
            return;
        }

        let signal = RtSignalKey::from_u64(decode_bytecode_u64(&slots[..])).unwrap();
        // A width that is not inline is in the slot after the signal.
        let mut at = u64::from(SIGNAL_SLOTS);
        let width = self.width.get(&mut at, slots);
        let slots = &slots[at as usize..];
        let written = SignalSlice::from_width(self.offset.get(slots[0]), width).unwrap();
        schedule.regions[usize::from(self.region)]
            .writes
            .push(RegionWrite::partial(signal, written));
    }
}

impl BytecodeInstruction for RegionTxVar {
    fn num_additional_slots(&self) -> u8 {
        SIGNAL_SLOTS + u8::from(!self.width.is_inline()) + 2
    }

    fn extract(v: Bytecode) -> Self {
        debug_assert_eq!(v.opcode(), BytecodeOpcode::RegionTxVar as u8);
        let v = v.0;
        Self {
            rcond: Reg::new_masked(v >> 8),
            roff: Reg::new_masked(v >> 12),
            region: ((v >> 16) & 0b11) as u8,
            width: InlineNBitSize::new_masked(v >> 18),
        }
    }

    fn encode(&self) -> Bytecode {
        Bytecode(
            BytecodeOpcode::RegionTxVar as u32
                | ((self.rcond as u32) << 8)
                | ((self.roff as u32) << 12)
                | (u32::from(self.region) << 16)
                | (self.width.encode() << 18),
        )
    }

    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            rcond,
            roff,
            region,
            width,
        } = self;
        write_padded_mnemonic(f, "regiontxvar")?;
        write!(f, "{rcond}, {roff}, |{width}|, r{region}")
    }

    fn source_operands(&self, _code: &[Bytecode], _pc: u64, operands: &mut Vec<RegInfo>) {
        operands.extend([
            condition_operand(self.rcond),
            offset_operand("roff", self.roff),
        ]);
    }

    fn dest_operands(&self, _code: &[Bytecode], _pc: u64, _operands: &mut Vec<RegInfo>) {}

    #[inline(always)]
    fn execute(
        self,
        code: &[Bytecode],
        regs: &mut Regs,
        pc: &mut u64,
        _state: &mut RuntimeState,
        schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let slots = safe_additional_slots(*pc, code);
        *pc += self.num_additional_slots() as u64;
        if regs[self.rcond] == 0 {
            return;
        }

        let signal = RtSignalKey::from_u64(decode_bytecode_u64(&slots[..])).unwrap();
        let (lower, upper) = (slots[2].0, slots[3].0);
        // A width that is not inline is in the slot after the slots that are always there.
        let mut at = u64::from(SIGNAL_SLOTS) + 2;
        let width = self.width.get(&mut at, slots);
        // The offset is a signed 32-bit integer, so the write may start before the signal.
        let offset = regs[self.roff] as u32 as i32;

        let written = SignalSlice::from_range(lower..upper + 1)
            .and_then(|bounds| bounds.clip_signed(offset, width));
        let Some((written, _)) = written else {
            return;
        };
        schedule.regions[usize::from(self.region)]
            .writes
            .push(RegionWrite::partial(signal, written));
    }
}

impl BytecodeInstruction for RegionTxVarBounds {
    fn num_additional_slots(&self) -> u8 {
        SIGNAL_SLOTS + u8::from(!self.width.is_inline()) + 2
    }

    fn extract(v: Bytecode) -> Self {
        debug_assert_eq!(v.opcode(), BytecodeOpcode::RegionTxVarBounds as u8);
        let v = v.0;
        Self {
            rcond: Reg::new_masked(v >> 8),
            roff: Reg::new_masked(v >> 12),
            rlb: Reg::new_masked(v >> 16),
            region: ((v >> 20) & 0b11) as u8,
            width: InlineNBitSize::new_masked(v >> 22),
        }
    }

    fn encode(&self) -> Bytecode {
        Bytecode(
            BytecodeOpcode::RegionTxVarBounds as u32
                | ((self.rcond as u32) << 8)
                | ((self.roff as u32) << 12)
                | ((self.rlb as u32) << 16)
                | (u32::from(self.region) << 20)
                | (self.width.encode() << 22),
        )
    }

    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            rcond,
            roff,
            rlb,
            region,
            width,
        } = self;
        write_padded_mnemonic(f, "regiontxvarbounds")?;
        write!(f, "{rcond}, {roff}, {rlb}, |{width}|, r{region}")
    }

    fn source_operands(&self, _code: &[Bytecode], _pc: u64, operands: &mut Vec<RegInfo>) {
        operands.extend([
            condition_operand(self.rcond),
            offset_operand("roff", self.roff),
            offset_operand("rlb", self.rlb),
        ]);
    }

    fn dest_operands(&self, _code: &[Bytecode], _pc: u64, _operands: &mut Vec<RegInfo>) {}

    #[inline(always)]
    fn execute(
        self,
        code: &[Bytecode],
        regs: &mut Regs,
        pc: &mut u64,
        _state: &mut RuntimeState,
        schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let slots = safe_additional_slots(*pc, code);
        *pc += self.num_additional_slots() as u64;
        if regs[self.rcond] == 0 {
            return;
        }

        let signal = RtSignalKey::from_u64(decode_bytecode_u64(&slots[..])).unwrap();
        let (bound_width, signal_size) = (slots[2].0, slots[3].0);
        // A width that is not inline is in the slot after the slots that are always there.
        let mut at = u64::from(SIGNAL_SLOTS) + 2;
        let width = self.width.get(&mut at, slots);
        // The offset is a signed 32-bit integer, so the write may start before the signal.
        let offset = regs[self.roff] as u32 as i32;
        let lower = regs[self.rlb] as u32;

        let signal_slice = SignalSlice::with_end(VectorSize::new(signal_size).unwrap());
        let written = VectorSize::new(bound_width)
            .and_then(|bound_width| SignalSlice::from_width(lower, bound_width))
            .and_then(|bounds| bounds.overlapping_slice(signal_slice))
            .and_then(|bounds| bounds.clip_signed(offset, width));
        let Some((written, _)) = written else {
            return;
        };
        schedule.regions[usize::from(self.region)]
            .writes
            .push(RegionWrite::partial(signal, written));
    }
}

fn region_index(region: vogls_ir::Region) -> u8 {
    let index = region as u8 - 1;
    assert!(index <= 0b11);
    index
}

impl BytecodeEncoder {
    /// If `rcond` is not zero, schedule a write of the whole `signal`.
    pub fn region_tx(&mut self, rcond: Reg, region: vogls_ir::Region, signal: RtSignalKey) {
        let region = region_index(region);
        self.data.push(RegionTxConst { rcond, region }.encode());
        encode_bytecode_u64(self, signal.as_u64());
    }

    /// If `rcond` is not zero, schedule a write of the `width` bits from `offset` of `signal`.
    pub fn region_tx_partial(
        &mut self,
        rcond: Reg,
        region: vogls_ir::Region,
        signal: RtSignalKey,
        offset: u32,
        width: VectorSize,
    ) {
        let inline_offset = UnsignedImmediate::new(offset);
        let inline_width = InlineNBitSize::new(width);
        let op = RegionTxConstPartial {
            rcond,
            region: region_index(region),
            offset: inline_offset,
            width: inline_width,
        };
        self.data.push(op.encode());
        encode_bytecode_u64(self, signal.as_u64());
        if !inline_width.is_inline() {
            self.data.push(Bytecode(width.get()));
        }
        if !inline_offset.is_inline() {
            self.data.push(Bytecode(offset));
        }
    }

    /// If `rcond` is not zero, schedule a write of the `width` bits from the offset in `roff` of
    /// `signal`, clipped to the inclusive `bounds`, which lie within the signal.
    pub fn region_tx_var(
        &mut self,
        rcond: Reg,
        roff: Reg,
        region: vogls_ir::Region,
        signal: RtSignalKey,
        width: VectorSize,
        bounds: std::ops::RangeInclusive<u32>,
    ) {
        let inline = InlineNBitSize::new(width);
        let op = RegionTxVar {
            rcond,
            roff,
            region: region_index(region),
            width: inline,
        };
        self.data.push(op.encode());
        encode_bytecode_u64(self, signal.as_u64());
        self.data.push(Bytecode(*bounds.start()));
        self.data.push(Bytecode(*bounds.end()));
        if !inline.is_inline() {
            self.data.push(Bytecode(width.get()));
        }
    }

    /// If `rcond` is not zero, schedule a write of the `width` bits from the offset in `roff` of
    /// `signal`, clipped to the signal and to the `bound_width` bits from the lower bound in
    /// `rlb`.
    #[expect(clippy::too_many_arguments)]
    pub fn region_tx_var_bounds(
        &mut self,
        rcond: Reg,
        roff: Reg,
        rlb: Reg,
        region: vogls_ir::Region,
        signal: RtSignalKey,
        width: VectorSize,
        bound_width: VectorSize,
        signal_size: VectorSize,
    ) {
        let inline = InlineNBitSize::new(width);
        let op = RegionTxVarBounds {
            rcond,
            roff,
            rlb,
            region: region_index(region),
            width: inline,
        };
        self.data.push(op.encode());
        encode_bytecode_u64(self, signal.as_u64());
        self.data.push(Bytecode(bound_width.get()));
        self.data.push(Bytecode(signal_size.get()));
        if !inline.is_inline() {
            self.data.push(Bytecode(width.get()));
        }
    }
}
