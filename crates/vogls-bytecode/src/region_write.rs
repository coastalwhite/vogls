use std::fmt;

use vogls_bits::{BitsRef, Mode, SixBitSize};
use vogls_ir::{LogicMode, SignalSlice, VSIZE_32, VectorSize};
use vogls_runtime::{RtSignalKey, RuntimeState};
use vogls_runtime::region_writes::{RegionWrite, RegionWriteTable};
use vogls_utils::TableKey;

use crate::reg::{Reg, RegInfo, Regs};
use crate::{
    Bytecode, BytecodeEncoder, BytecodeInstruction, BytecodeListeners, BytecodeOpcode, ColdContext,
    Schedule, UnsignedImmediate, decode_bytecode_u64, encode_bytecode_u64, safe_additional_slots,
    write_padded_mnemonic,
};

struct RegionWriteConst {
    rs: Reg,
    size: SixBitSize,
    region: u8,
    offset: UnsignedImmediate<12>,
}
struct RegionWriteRel {
    rs: Reg,
    roff: Reg,
    size: SixBitSize,
    region: u8,
    // 8 bits unused
}
struct RegionWriteRelVarBounds {
    rs: Reg,
    roff: Reg,
    rlb: Reg,
    size: SixBitSize,
    region: u8,
    // 4 bits unused
}

pub struct RegionWriteTv(RegionWriteConst);
pub struct RegionWriteFv(RegionWriteConst);
pub struct RegionWriteTvRelative(RegionWriteRel);
pub struct RegionWriteFvRelative(RegionWriteRel);
pub struct RegionWriteTvRelativeVarBounds(RegionWriteRelVarBounds);
pub struct RegionWriteFvRelativeVarBounds(RegionWriteRelVarBounds);

pub struct RegionWriteHeap {
    rs: Reg,
    roff: Reg,
    rlb: Reg,
    region: u8,
    is_fv: bool,
    kind: RegionWriteHeapKind,
    // 5 bits unused
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RegionWriteHeapKind {
    /// A constant offset: `[offset, -]`.
    Constant = 0,
    /// An offset in `roff`, within constant bounds: `[lower, upper]`, inclusive.
    Relative = 1,
    /// An offset in `roff`, within the bounds starting at `rlb`: `[bound_width, signal_size]`.
    RelativeVarBounds = 2,
}

impl RegionWriteConst {
    #[inline(always)]
    fn extract(c: Bytecode, opcode: BytecodeOpcode) -> Self {
        debug_assert_eq!(c.opcode(), opcode as u8);
        let v = c.0;
        Self {
            rs: Reg::new_masked(v >> 8),
            size: SixBitSize::new_masked(v >> 12),
            region: ((v >> 18) & 0b11) as u8,
            offset: UnsignedImmediate::new_masked(v >> 20),
        }
    }
    #[inline(always)]
    fn encode(&self, opcode: BytecodeOpcode) -> Bytecode {
        Bytecode(
            opcode as u32
                | ((self.rs as u32) << 8)
                | (self.size.encode() << 12)
                | (u32::from(self.region) << 18)
                | (self.offset.encode() << 20),
        )
    }
    fn num_additional_slots(&self) -> u8 {
        let mut slots = 2; // Signal.
        if !self.offset.is_inline() {
            slots += 1; // Offset.
        }
        slots
    }
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            rs,
            size,
            region,
            offset,
        } = self;
        write!(f, "{rs}, |{size}|, r{region}, {offset}")
    }
}

impl RegionWriteRel {
    #[inline(always)]
    fn extract(c: Bytecode, opcode: BytecodeOpcode) -> Self {
        debug_assert_eq!(c.opcode(), opcode as u8);
        let v = c.0;
        Self {
            rs: Reg::new_masked(v >> 8),
            roff: Reg::new_masked(v >> 12),
            size: SixBitSize::new_masked(v >> 16),
            region: ((v >> 22) & 0b11) as u8,
        }
    }
    #[inline(always)]
    fn encode(&self, opcode: BytecodeOpcode) -> Bytecode {
        Bytecode(
            opcode as u32
                | ((self.rs as u32) << 8)
                | ((self.roff as u32) << 12)
                | (self.size.encode() << 16)
                | (u32::from(self.region) << 22),
        )
    }
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            rs,
            roff,
            size,
            region,
        } = self;
        write!(f, "{rs}, {roff}, |{size}|, r{region}")
    }
}

impl RegionWriteRelVarBounds {
    #[inline(always)]
    fn extract(c: Bytecode, opcode: BytecodeOpcode) -> Self {
        debug_assert_eq!(c.opcode(), opcode as u8);
        let v = c.0;
        Self {
            rs: Reg::new_masked(v >> 8),
            roff: Reg::new_masked(v >> 12),
            rlb: Reg::new_masked(v >> 16),
            size: SixBitSize::new_masked(v >> 20),
            region: ((v >> 26) & 0b11) as u8,
        }
    }
    #[inline(always)]
    fn encode(&self, opcode: BytecodeOpcode) -> Bytecode {
        Bytecode(
            opcode as u32
                | ((self.rs as u32) << 8)
                | ((self.roff as u32) << 12)
                | ((self.rlb as u32) << 16)
                | (self.size.encode() << 20)
                | (u32::from(self.region) << 26),
        )
    }
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            rs,
            roff,
            rlb,
            size,
            region,
        } = self;
        write!(f, "{rs}, {roff}, {rlb}, |{size}|, r{region}")
    }
}

/// The part `lsb..lsb + bit_length` of a write of `size` bits at the signed `offset` that falls within
/// the inclusive range `lower..=upper`, and the bit `rel` of the source it starts at.
#[derive(Clone, Copy)]
struct Clipped {
    lsb: u32,
    rel: u32,
    bit_length: SixBitSize,
}

/// Clip a write of `size` bits at the signed `offset` to the inclusive range `lower..=upper`.
///
/// Returns `None` if nothing is left.
#[inline(always)]
fn clip(offset: i32, size: SixBitSize, lower: u32, upper: u32) -> Option<Clipped> {
    let offset = i64::from(offset);
    let lo = offset.max(i64::from(lower));
    let hi = (offset + size as i64 - 1).min(i64::from(upper));
    if lo > hi {
        return None;
    }
    Some(Clipped {
        lsb: lo as u32,
        rel: (lo - offset) as u32,
        // At most `size` bits are left.
        bit_length: SixBitSize::new((hi - lo + 1) as u8).unwrap(),
    })
}

/// The inclusive range of variable bounds starting at `lower`, within a signal of `signal_size`.
///
/// Returns `None` if the bounds lie outside of the signal.
#[inline(always)]
fn var_bounds(lower: u32, bound_width: u32, signal_size: u32) -> Option<(u32, u32)> {
    if lower >= signal_size {
        return None;
    }
    let upper = lower.saturating_add(bound_width - 1).min(signal_size - 1);
    Some((lower, upper))
}

/// Append two-valued data that fits inline.
#[inline(always)]
fn push_tv(table: &mut RegionWriteTable, signal: RtSignalKey, lsb: u32, width: SixBitSize, data: u64) {
    table.txs.push(RegionWrite {
        data,
        signal,
        slice: SignalSlice::from_width(lsb, width.to_vector_size()).unwrap(),
    });
}

/// Append four-valued data of up to 64 bits, inline or spilled (see [`RegionWrite::data`]).
#[inline(always)]
fn push_fv(
    table: &mut RegionWriteTable,
    signal: RtSignalKey,
    lsb: u32,
    width: SixBitSize,
    spc: u64,
    val: u64,
) {
    let data = if width as u32 <= 32 {
        spc | (val << 32)
    } else {
        let index = table.spill.len() as u64;
        table.spill.push(spc);
        table.spill.push(val);
        index
    };
    table.txs.push(RegionWrite {
        data,
        signal,
        slice: SignalSlice::from_width(lsb, width.to_vector_size()).unwrap(),
    });
}

impl BytecodeInstruction for RegionWriteTv {
    fn num_additional_slots(&self) -> u8 {
        self.0.num_additional_slots()
    }

    fn extract(v: Bytecode) -> Self {
        Self(RegionWriteConst::extract(v, BytecodeOpcode::RegionWriteTv))
    }

    fn encode(&self) -> Bytecode {
        self.0.encode(BytecodeOpcode::RegionWriteTv)
    }

    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_padded_mnemonic(f, "tv.regionwrite")?;
        self.0.fmt(f)
    }

    fn source_operands(&self, _code: &[Bytecode], _pc: u64, operands: &mut Vec<RegInfo>) {
        operands.push(RegInfo::register(
            "rs",
            self.0.rs,
            LogicMode::TwoValue,
            Some(self.0.size.to_vector_size()),
        ));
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
        let Self(RegionWriteConst {
            rs,
            size,
            region,
            offset,
        }) = self;
        let slots = safe_additional_slots(*pc, code);
        *pc += self.num_additional_slots() as u64;

        let signal = RtSignalKey::from_u64(decode_bytecode_u64(&slots[..])).unwrap();
        let offset = offset.get(slots[2]);
        let value = regs[rs];
        let data = size.mask(value);
        push_tv(
            &mut schedule.regions[usize::from(region)].writes,
            signal,
            offset,
            size,
            data,
        );
    }
}

impl BytecodeInstruction for RegionWriteFv {
    fn num_additional_slots(&self) -> u8 {
        self.0.num_additional_slots()
    }

    fn extract(v: Bytecode) -> Self {
        Self(RegionWriteConst::extract(v, BytecodeOpcode::RegionWriteFv))
    }

    fn encode(&self) -> Bytecode {
        self.0.encode(BytecodeOpcode::RegionWriteFv)
    }

    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_padded_mnemonic(f, "fv.regionwrite")?;
        self.0.fmt(f)
    }

    fn source_operands(&self, _code: &[Bytecode], _pc: u64, operands: &mut Vec<RegInfo>) {
        operands.push(RegInfo::register(
            "rs",
            self.0.rs,
            LogicMode::FourValue,
            Some(self.0.size.to_vector_size()),
        ));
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
        let Self(RegionWriteConst {
            rs,
            size,
            region,
            offset,
        }) = self;
        let slots = safe_additional_slots(*pc, code);
        *pc += self.num_additional_slots() as u64;

        let signal = RtSignalKey::from_u64(decode_bytecode_u64(&slots[..])).unwrap();
        let offset = offset.get(slots[2]);
        let (rsspc, rsval) = rs.to_spc_and_val();
        let (spc, val) = (regs[rsspc], regs[rsval]);
        let spc = size.mask(spc);
        let val = size.mask(val);
        push_fv(
            &mut schedule.regions[usize::from(region)].writes,
            signal,
            offset,
            size,
            spc,
            val,
        );
    }
}

impl BytecodeInstruction for RegionWriteTvRelative {
    fn num_additional_slots(&self) -> u8 {
        4 // Signal (2), lower bound, upper bound.
    }

    fn extract(v: Bytecode) -> Self {
        Self(RegionWriteRel::extract(
            v,
            BytecodeOpcode::RegionWriteTvRelative,
        ))
    }

    fn encode(&self) -> Bytecode {
        self.0.encode(BytecodeOpcode::RegionWriteTvRelative)
    }

    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_padded_mnemonic(f, "tv.regionwriterel")?;
        self.0.fmt(f)
    }

    fn source_operands(&self, _code: &[Bytecode], _pc: u64, operands: &mut Vec<RegInfo>) {
        operands.extend([
            RegInfo::register(
                "rs",
                self.0.rs,
                LogicMode::TwoValue,
                Some(self.0.size.to_vector_size()),
            ),
            RegInfo::register("roff", self.0.roff, LogicMode::TwoValue, Some(VSIZE_32)),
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
        let Self(RegionWriteRel {
            rs,
            roff,
            size,
            region,
        }) = self;
        let slots = safe_additional_slots(*pc, code);
        *pc += self.num_additional_slots() as u64;

        let signal = RtSignalKey::from_u64(decode_bytecode_u64(&slots[..])).unwrap();
        let lower = slots[2].0;
        let upper = slots[3].0;
        let off = regs[roff] as u32 as i32;
        let value = regs[rs];

        let Some(clipped) = clip(off, size, lower, upper) else {
            return;
        };
        let data = clipped.bit_length.mask(value >> clipped.rel);
        push_tv(
            &mut schedule.regions[usize::from(region)].writes,
            signal,
            clipped.lsb,
            clipped.bit_length,
            data,
        );
    }
}

impl BytecodeInstruction for RegionWriteFvRelative {
    fn num_additional_slots(&self) -> u8 {
        4 // Signal (2), lower bound, upper bound.
    }

    fn extract(v: Bytecode) -> Self {
        Self(RegionWriteRel::extract(
            v,
            BytecodeOpcode::RegionWriteFvRelative,
        ))
    }

    fn encode(&self) -> Bytecode {
        self.0.encode(BytecodeOpcode::RegionWriteFvRelative)
    }

    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_padded_mnemonic(f, "fv.regionwriterel")?;
        self.0.fmt(f)
    }

    fn source_operands(&self, _code: &[Bytecode], _pc: u64, operands: &mut Vec<RegInfo>) {
        operands.extend([
            RegInfo::register(
                "rs",
                self.0.rs,
                LogicMode::FourValue,
                Some(self.0.size.to_vector_size()),
            ),
            RegInfo::register("roff", self.0.roff, LogicMode::TwoValue, Some(VSIZE_32)),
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
        let Self(RegionWriteRel {
            rs,
            roff,
            size,
            region,
        }) = self;
        let slots = safe_additional_slots(*pc, code);
        *pc += self.num_additional_slots() as u64;

        let signal = RtSignalKey::from_u64(decode_bytecode_u64(&slots[..])).unwrap();
        let lower = slots[2].0;
        let upper = slots[3].0;
        let off = regs[roff] as u32 as i32;
        let (rsspc, rsval) = rs.to_spc_and_val();
        let (spc, val) = (regs[rsspc], regs[rsval]);

        let Some(Clipped {
            lsb,
            rel,
            bit_length,
        }) = clip(off, size, lower, upper)
        else {
            return;
        };
        let spc = bit_length.mask(spc >> rel);
        let val = bit_length.mask(val >> rel);
        push_fv(
            &mut schedule.regions[usize::from(region)].writes,
            signal,
            lsb,
            bit_length,
            spc,
            val,
        );
    }
}

impl BytecodeInstruction for RegionWriteTvRelativeVarBounds {
    fn num_additional_slots(&self) -> u8 {
        4 // Signal (2), bound width, signal size.
    }

    fn extract(v: Bytecode) -> Self {
        Self(RegionWriteRelVarBounds::extract(
            v,
            BytecodeOpcode::RegionWriteTvRelativeVarBounds,
        ))
    }

    fn encode(&self) -> Bytecode {
        self.0
            .encode(BytecodeOpcode::RegionWriteTvRelativeVarBounds)
    }

    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_padded_mnemonic(f, "tv.regionwriterel_varbounds")?;
        self.0.fmt(f)
    }

    fn source_operands(&self, _code: &[Bytecode], _pc: u64, operands: &mut Vec<RegInfo>) {
        operands.extend([
            RegInfo::register(
                "rs",
                self.0.rs,
                LogicMode::TwoValue,
                Some(self.0.size.to_vector_size()),
            ),
            RegInfo::register("roff", self.0.roff, LogicMode::TwoValue, Some(VSIZE_32)),
            RegInfo::register("rlb", self.0.rlb, LogicMode::TwoValue, Some(VSIZE_32)),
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
        let Self(RegionWriteRelVarBounds {
            rs,
            roff,
            rlb,
            size,
            region,
        }) = self;
        let slots = safe_additional_slots(*pc, code);
        *pc += self.num_additional_slots() as u64;

        let signal = RtSignalKey::from_u64(decode_bytecode_u64(&slots[..])).unwrap();
        let bound_width = slots[2].0;
        let signal_size = slots[3].0;
        let off = regs[roff] as u32 as i32;
        let lb = regs[rlb] as u32;
        let value = regs[rs];

        let Some((lower, upper)) = var_bounds(lb, bound_width, signal_size) else {
            return;
        };
        let Some(Clipped {
            lsb,
            rel,
            bit_length,
        }) = clip(off, size, lower, upper)
        else {
            return;
        };
        let data = bit_length.mask(value >> rel);
        push_tv(
            &mut schedule.regions[usize::from(region)].writes,
            signal,
            lsb,
            bit_length,
            data,
        );
    }
}

impl BytecodeInstruction for RegionWriteFvRelativeVarBounds {
    fn num_additional_slots(&self) -> u8 {
        4 // Signal (2), bound width, signal size.
    }

    fn extract(v: Bytecode) -> Self {
        Self(RegionWriteRelVarBounds::extract(
            v,
            BytecodeOpcode::RegionWriteFvRelativeVarBounds,
        ))
    }

    fn encode(&self) -> Bytecode {
        self.0
            .encode(BytecodeOpcode::RegionWriteFvRelativeVarBounds)
    }

    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_padded_mnemonic(f, "fv.regionwriterel_varbounds")?;
        self.0.fmt(f)
    }

    fn source_operands(&self, _code: &[Bytecode], _pc: u64, operands: &mut Vec<RegInfo>) {
        operands.extend([
            RegInfo::register(
                "rs",
                self.0.rs,
                LogicMode::FourValue,
                Some(self.0.size.to_vector_size()),
            ),
            RegInfo::register("roff", self.0.roff, LogicMode::TwoValue, Some(VSIZE_32)),
            RegInfo::register("rlb", self.0.rlb, LogicMode::TwoValue, Some(VSIZE_32)),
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
        let Self(RegionWriteRelVarBounds {
            rs,
            roff,
            rlb,
            size,
            region,
        }) = self;
        let slots = safe_additional_slots(*pc, code);
        *pc += self.num_additional_slots() as u64;

        let signal = RtSignalKey::from_u64(decode_bytecode_u64(&slots[..])).unwrap();
        let bound_width = slots[2].0;
        let signal_size = slots[3].0;
        let off = regs[roff] as u32 as i32;
        let lb = regs[rlb] as u32;
        let (rsspc, rsval) = rs.to_spc_and_val();
        let (spc, val) = (regs[rsspc], regs[rsval]);

        let Some((lower, upper)) = var_bounds(lb, bound_width, signal_size) else {
            return;
        };
        let Some(Clipped {
            lsb,
            rel,
            bit_length,
        }) = clip(off, size, lower, upper)
        else {
            return;
        };
        let spc = bit_length.mask(spc >> rel);
        let val = bit_length.mask(val >> rel);
        push_fv(
            &mut schedule.regions[usize::from(region)].writes,
            signal,
            lsb,
            bit_length,
            spc,
            val,
        );
    }
}

impl BytecodeInstruction for RegionWriteHeap {
    fn num_additional_slots(&self) -> u8 {
        5 // Signal (2), source size, and two slots that depend on the kind.
    }

    fn extract(v: Bytecode) -> Self {
        debug_assert_eq!(v.opcode(), BytecodeOpcode::RegionWriteHeap as u8);
        let v = v.0;
        Self {
            rs: Reg::new_masked(v >> 8),
            roff: Reg::new_masked(v >> 12),
            rlb: Reg::new_masked(v >> 16),
            region: ((v >> 20) & 0b11) as u8,
            is_fv: (v >> 22) & 1 != 0,
            kind: match (v >> 23) & 0b11 {
                0 => RegionWriteHeapKind::Constant,
                1 => RegionWriteHeapKind::Relative,
                _ => RegionWriteHeapKind::RelativeVarBounds,
            },
        }
    }

    fn encode(&self) -> Bytecode {
        Bytecode(
            BytecodeOpcode::RegionWriteHeap as u32
                | ((self.rs as u32) << 8)
                | ((self.roff as u32) << 12)
                | ((self.rlb as u32) << 16)
                | (u32::from(self.region) << 20)
                | (u32::from(self.is_fv) << 22)
                | ((self.kind as u32) << 23),
        )
    }

    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            rs,
            roff,
            rlb,
            region,
            is_fv,
            kind,
        } = self;
        let mnemonic = if *is_fv {
            "fv.regionwrite_heap"
        } else {
            "tv.regionwrite_heap"
        };
        write_padded_mnemonic(f, mnemonic)?;
        match kind {
            RegionWriteHeapKind::Constant => write!(f, "{rs}, r{region}"),
            RegionWriteHeapKind::Relative => write!(f, "{rs}, {roff}, r{region}"),
            RegionWriteHeapKind::RelativeVarBounds => {
                write!(f, "{rs}, {roff}, {rlb}, r{region}")
            }
        }
    }

    fn source_operands(&self, code: &[Bytecode], pc: u64, operands: &mut Vec<RegInfo>) {
        let mode = if self.is_fv {
            LogicMode::FourValue
        } else {
            LogicMode::TwoValue
        };
        let src_size = VectorSize::new(code[pc as usize + 3].0).unwrap();
        operands.push(RegInfo::heap("rs", self.rs, mode, src_size));
        if self.kind != RegionWriteHeapKind::Constant {
            operands.push(RegInfo::register(
                "roff",
                self.roff,
                LogicMode::TwoValue,
                Some(VSIZE_32),
            ));
        }
        if self.kind == RegionWriteHeapKind::RelativeVarBounds {
            operands.push(RegInfo::register(
                "rlb",
                self.rlb,
                LogicMode::TwoValue,
                Some(VSIZE_32),
            ));
        }
    }

    fn dest_operands(&self, _code: &[Bytecode], _pc: u64, _operands: &mut Vec<RegInfo>) {}

    #[inline(always)]
    fn execute(
        self,
        code: &[Bytecode],
        regs: &mut Regs,
        pc: &mut u64,
        state: &mut RuntimeState,
        schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let slots = safe_additional_slots(*pc, code);
        *pc += self.num_additional_slots() as u64;

        let signal = RtSignalKey::from_u64(decode_bytecode_u64(&slots[..])).unwrap();
        let src_size = VectorSize::new(slots[2].0).unwrap();
        let slot_a = slots[3].0;
        let slot_b = slots[4].0;
        let off = regs[self.roff] as u32 as i32;
        let lb = regs[self.rlb] as u32;
        let addr = regs.get_as_addr(self.rs);

        // The written bits of the signal, and the bit of the source they start at.
        let clipped = match self.kind {
            RegionWriteHeapKind::Constant => {
                let offset = slot_a;
                SignalSlice::from_width(offset, src_size).map(|written| (written, 0))
            }
            RegionWriteHeapKind::Relative => {
                let (lower, upper) = (slot_a, slot_b);
                SignalSlice::from_range(lower..upper + 1)
                    .and_then(|bounds| bounds.clip_signed(off, src_size))
            }
            RegionWriteHeapKind::RelativeVarBounds => {
                let (bound_width, signal_size) = (slot_a, slot_b);
                let signal_slice = SignalSlice::with_end(VectorSize::new(signal_size).unwrap());
                VectorSize::new(bound_width)
                    .and_then(|bound_width| SignalSlice::from_width(lb, bound_width))
                    .and_then(|bounds| bounds.overlapping_slice(signal_slice))
                    .and_then(|bounds| bounds.clip_signed(off, src_size))
            }
        };
        let Some((written, rel)) = clipped else {
            return;
        };

        let mode = if self.is_fv {
            Mode::FourValue
        } else {
            Mode::TwoValue
        };
        let nwords = mode.mul_nwords(src_size.get().div_ceil(64) as usize);
        let src =
            BitsRef::from_borrowed_slice(mode, src_size, state.heap.get_u64_slice(addr, nwords));

        let table = &mut schedule.regions[usize::from(self.region)].writes;
        if written.width() == src_size {
            table.push(signal, written.lsb(), &src);
        } else {
            // `slicez` keeps the mode of the source, which `slicex` does not. The slice is always
            // within the source.
            table.push(signal, written.lsb(), &src.slicez(rel, written.width()));
        }
    }
}

impl BytecodeEncoder {
    /// The region index of an encoded region write: the index into the `regions` of the
    /// [`Schedule`], which is the IR region minus one.
    fn region_index(region: vogls_ir::Region) -> u8 {
        let index = region as u8 - 1;
        assert!(index <= 0b11);
        index
    }

    /// Append a write of a register to `signal` at a constant `offset`.
    pub fn region_write(
        &mut self,
        mode: LogicMode,
        rs: Reg,
        size: SixBitSize,
        region: vogls_ir::Region,
        signal: RtSignalKey,
        offset: u32,
    ) {
        let inline_offset = UnsignedImmediate::new(offset);
        let op = RegionWriteConst {
            rs,
            size,
            region: Self::region_index(region),
            offset: inline_offset,
        };
        self.data.push(match mode {
            LogicMode::TwoValue => RegionWriteTv(op).encode(),
            LogicMode::FourValue => RegionWriteFv(op).encode(),
        });
        encode_bytecode_u64(self, signal.as_u64());
        if !inline_offset.is_inline() {
            self.data.push(Bytecode(offset));
        }
    }

    /// Append a write of a register to `signal` at the offset in `roff`, clipped to the inclusive
    /// range `lower..=upper` of the signal.
    #[expect(clippy::too_many_arguments)]
    pub fn region_write_rel(
        &mut self,
        mode: LogicMode,
        rs: Reg,
        roff: Reg,
        size: SixBitSize,
        region: vogls_ir::Region,
        signal: RtSignalKey,
        lower: u32,
        upper: u32,
    ) {
        let op = RegionWriteRel {
            rs,
            roff,
            size,
            region: Self::region_index(region),
        };
        self.data.push(match mode {
            LogicMode::TwoValue => RegionWriteTvRelative(op).encode(),
            LogicMode::FourValue => RegionWriteFvRelative(op).encode(),
        });
        encode_bytecode_u64(self, signal.as_u64());
        self.data.push(Bytecode(lower));
        self.data.push(Bytecode(upper));
    }

    /// Append a write of a register to `signal` at the offset in `roff`, clipped to the
    /// `bound_width` bits from `rlb` and to the signal.
    #[expect(clippy::too_many_arguments)]
    pub fn region_write_rel_varbounds(
        &mut self,
        mode: LogicMode,
        rs: Reg,
        roff: Reg,
        rlb: Reg,
        size: SixBitSize,
        region: vogls_ir::Region,
        signal: RtSignalKey,
        bound_width: VectorSize,
        signal_size: VectorSize,
    ) {
        let op = RegionWriteRelVarBounds {
            rs,
            roff,
            rlb,
            size,
            region: Self::region_index(region),
        };
        self.data.push(match mode {
            LogicMode::TwoValue => RegionWriteTvRelativeVarBounds(op).encode(),
            LogicMode::FourValue => RegionWriteFvRelativeVarBounds(op).encode(),
        });
        encode_bytecode_u64(self, signal.as_u64());
        self.data.push(Bytecode(bound_width.get()));
        self.data.push(Bytecode(signal_size.get()));
    }

    /// Append a write of the value wider than a register at the heap address in `rs`. The last
    /// two slots depend on the `kind`, see [`RegionWriteHeapKind`].
    #[expect(clippy::too_many_arguments)]
    pub fn region_write_heap(
        &mut self,
        mode: LogicMode,
        rs: Reg,
        roff: Reg,
        rlb: Reg,
        kind: RegionWriteHeapKind,
        region: vogls_ir::Region,
        signal: RtSignalKey,
        src_size: VectorSize,
        slots: [u32; 2],
    ) {
        self.data.push(
            RegionWriteHeap {
                rs,
                roff,
                rlb,
                region: Self::region_index(region),
                is_fv: mode.is_four_value(),
                kind,
            }
            .encode(),
        );
        encode_bytecode_u64(self, signal.as_u64());
        self.data.push(Bytecode(src_size.get()));
        self.data.push(Bytecode(slots[0]));
        self.data.push(Bytecode(slots[1]));
    }
}
