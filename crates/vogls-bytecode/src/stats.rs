use std::fmt;

use vogls_runtime::RuntimeState;

use crate::reg::RegInfo;
use crate::{InlineIndex, safe_additional_slots};

use super::reg::Regs;
use super::{
    Bytecode, BytecodeEncoder, BytecodeInstruction, BytecodeListeners, BytecodeOpcode, ColdContext,
    Schedule, write_padded_mnemonic,
};

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatsKind {
    /// Add `count` to the number of executed VIR instructions.
    VirInstructions = 0,
}

impl StatsKind {
    fn from_bits(v: u32) -> Self {
        match v & 0xF {
            0 => Self::VirInstructions,
            _ => unreachable!("invalid stats kind"),
        }
    }

    fn mnemonic(self) -> &'static str {
        match self {
            Self::VirInstructions => "stats.vir",
        }
    }
}

pub struct Stats {
    pub kind: StatsKind,
    pub data: InlineIndex<20>,
}

impl BytecodeInstruction for Stats {
    fn extract(v: Bytecode) -> Self {
        debug_assert_eq!(v.opcode(), BytecodeOpcode::Stats as u8);
        let v = v.0;
        Self {
            kind: StatsKind::from_bits(v >> 8),
            data: InlineIndex::new_shifted(v, 12),
        }
    }

    fn encode(&self) -> Bytecode {
        Bytecode(
            BytecodeOpcode::Stats as u32 | ((self.kind as u32) << 8) | (self.data.encode() << 12),
        )
    }

    fn num_additional_slots(&self) -> u8 {
        if self.data.is_inline() { 0 } else { 2 }
    }

    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_padded_mnemonic(f, self.kind.mnemonic())?;
        match self.data.0 {
            None => f.write_str("<slot>"),
            Some(data) => fmt::Display::fmt(&data, f),
        }
    }

    #[inline(always)]
    fn execute(
        self,
        code: &[Bytecode],
        _regs: &mut Regs,
        pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        cldctx: &mut ColdContext,
    ) {
        let additional_slots = safe_additional_slots(*pc, code);
        *pc += self.num_additional_slots() as u64;

        let data = self.data.get(&mut 0, &additional_slots[..]);

        match self.kind {
            StatsKind::VirInstructions => cldctx.stats.vir_instructions += data,
        }
    }

    fn source_operands(&self, _code: &[Bytecode], _pc: u64, _operands: &mut Vec<RegInfo>) {}
    fn dest_operands(&self, _code: &[Bytecode], _pc: u64, _operands: &mut Vec<RegInfo>) {}
}

impl BytecodeEncoder {
    fn stats(&mut self, kind: StatsKind, count: u64) {
        let data = InlineIndex::new(count);
        self.data.push(Stats { kind, data }.encode());
        if !data.is_inline() {
            // Same layout as `InlineIndex::get` reads: high word, then low word.
            self.data.push(Bytecode((count >> 32) as u32));
            self.data.push(Bytecode((count & 0xFFFF_FFFF) as u32));
        }
    }

    pub fn stats_vir_instructions(&mut self, count: u64) {
        if count > 0 {
            self.stats(StatsKind::VirInstructions, count);
        }
    }
}
