use std::fmt;
use std::io::Write as _;

use vogls_bits::BitsRef;
use vogls_bits::arithmetic::FvLogicValue;
use vogls_codegen::{Heap, HeapOffset};
use vogls_ir::dyn_format_string::DynFormatString;
use vogls_ir::time::TimeFormat;
use vogls_ir::vcd::VcdVariableKey;
use vogls_ir::{
    Bits, LogicMode, Mode, RandomKind, SCALAR_VSIZE, SignalSlice, VSIZE_32, VSIZE_64, VectorSize,
};
use vogls_runtime::commit::commit;
use vogls_runtime::plugins::Plugins;
use vogls_runtime::{RtSignalKey, RuntimeError, RuntimeState};
use vogls_utils::{NonMaxU16, SecondaryTable};
use vogls_vcd::VcdScopeItem;

use crate::{BytecodeOpcode, ExitReason, MNEMONIC_ALIGN, value_to_heap_ref, write_padded_mnemonic};

use super::reg::{Reg, RegInfo, Regs};
use super::{
    Bytecode, BytecodeEncoder, BytecodeInstruction, BytecodeListeners, ColdContext, InlineNBitSize,
    Schedule,
};

pub struct PushArgument {
    rs: Reg,
    mode: LogicMode,
    size: InlineNBitSize<19>,
}

pub struct Intrinsic {
    rd: Reg,
    id: Option<NonMaxU16>,
}

pub struct ReadMem {
    pub signal: RtSignalKey,
    pub offset: u64,
    pub size: VectorSize,
    pub mode: LogicMode,
    pub inner: vogls_ir::ReadMem,
}

pub enum IntrinsicOp {
    Time,
    Finish,
    Random(RandomKind),
    Display(Box<DynFormatString>),
    Assert(Box<DynFormatString>),
    VcdOpenFile(String),
    VcdAppendModule(
        Box<(
            Vec<VcdScopeItem>,
            SecondaryTable<RtSignalKey, Box<[(VcdVariableKey, Option<SignalSlice>)]>>,
        )>,
    ),
    VcdPause,
    VcdResume,
    TestPlusargs,
    ReadMem(Box<ReadMem>),
    SetTimeFormat(TimeFormat),
}

impl BytecodeInstruction for PushArgument {
    fn extract(v: Bytecode) -> Self {
        debug_assert_eq!(v.opcode(), BytecodeOpcode::PushArgument as u8);
        let v = v.0;
        Self {
            rs: Reg::new_masked(v >> 8),
            mode: match (v >> 12) & 1 {
                0 => LogicMode::TwoValue,
                _ => LogicMode::FourValue,
            },
            size: InlineNBitSize::new_masked(v >> 13),
        }
    }

    fn encode(&self) -> Bytecode {
        Bytecode(
            (BytecodeOpcode::PushArgument as u32)
                | ((self.rs as u32) << 8)
                | ((self.mode as u32) << 12)
                | (self.size.encode() << 13),
        )
    }

    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { size, mode, rs } = self;
        write_padded_mnemonic(f, "push_argument")?;
        write!(f, "{rs}, {mode:?}, {size}")
    }

    fn source_operands(&self, code: &[Bytecode], pc: u64, operands: &mut Vec<RegInfo>) {
        let mut pc = pc + 1;
        let size = self.size.get(&mut pc, code);
        if size <= VSIZE_64 {
            operands.push(RegInfo::register("rs", self.rs, self.mode, Some(size)));
        } else {
            operands.push(RegInfo::heap("rs", self.rs, self.mode, size));
        }
    }

    fn dest_operands(&self, _code: &[Bytecode], _pc: u64, operands: &mut Vec<RegInfo>) {
        _ = operands;
    }

    #[inline(always)]
    fn execute(
        self,
        code: &[Bytecode],
        regs: &mut Regs,
        pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        cldctx: &mut ColdContext,
    ) {
        let Self { size, mode, rs } = self;
        let size = size.get(pc, code);
        cldctx.stack_args.push((size, mode));
        match mode {
            LogicMode::FourValue if size <= VSIZE_64 => {
                let (spc, val) = rs.to_spc_and_val();
                cldctx.stack.push(regs[spc]);
                cldctx.stack.push(regs[val]);
            }
            LogicMode::TwoValue | LogicMode::FourValue => cldctx.stack.push(regs[rs]),
        }
    }
}

impl BytecodeInstruction for Intrinsic {
    fn extract(v: Bytecode) -> Self {
        debug_assert_eq!(v.opcode(), BytecodeOpcode::Intrinsic as u8);
        let v = v.0;
        Self {
            rd: Reg::new_masked(v >> 8),
            id: NonMaxU16::new((v >> 16) as u16),
        }
    }

    fn encode(&self) -> Bytecode {
        Bytecode(
            (BytecodeOpcode::Intrinsic as u32)
                | ((self.rd as u32) << 8)
                | (self.id.map_or(0u32, |v| v.get() as u32) << 16),
        )
    }

    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:<1$}", "intrinsic", MNEMONIC_ALIGN)
    }

    #[inline(always)]
    fn execute(
        self,
        code: &[Bytecode],
        regs: &mut Regs,
        pc: &mut u64,
        state: &mut RuntimeState,
        schedule: &mut Schedule,
        listeners: &mut BytecodeListeners,
        cldctx: &mut ColdContext,
    ) {
        let Self { rd, id } = self;
        let id = id.map_or_else(
            || {
                let low = code[*pc as usize].0;
                let high = code[*pc as usize + 1].0;
                *pc += 2;
                ((high as u64) << 32) | (low as u64)
            },
            |v| v.get() as u64,
        );
        let intrinsic = &cldctx.intrinsics[id as usize];

        if let Err(err) = execute_intrinsic(
            intrinsic, rd, code, regs, pc, state, schedule, listeners, cldctx,
        ) {
            cldctx.exit_reason = Err(err);
            *pc = u64::MAX;
        }
        cldctx.stack_args.clear();
        cldctx.stack.clear();
    }

    fn source_operands(&self, _code: &[Bytecode], _pc: u64, _operands: &mut Vec<RegInfo>) {}
    fn dest_operands(&self, _code: &[Bytecode], _pc: u64, _operands: &mut Vec<RegInfo>) {}
}

/// Views the intrinsic argument of `size` and `mode` at `stack[*stack_offset..]` without copying
/// it, and advances `stack_offset` past it.
///
/// An argument of at most 64 bits is on the stack: `[val]`, or `[spc, val]` for four-value. A
/// wider one is a heap reference, which is word aligned (see [`value_to_heap_ref`]).
fn load_stack_arg<'a>(
    heap: &'a Heap,
    stack: &'a [u64],
    stack_offset: &mut usize,
    size: VectorSize,
    mode: LogicMode,
) -> BitsRef<'a> {
    let offset = *stack_offset;
    let bits_mode = match mode {
        LogicMode::TwoValue => Mode::TwoValue,
        LogicMode::FourValue => Mode::FourValue,
    };
    let data = if size <= VSIZE_64 {
        let nwords = bits_mode.mul_nwords(1);
        *stack_offset += nwords;
        &stack[offset..offset + nwords]
    } else {
        *stack_offset += 1;
        let at = value_to_heap_ref(stack[offset], size, mode);
        let nwords = bits_mode.mul_nwords(size.get().div_ceil(64) as usize);
        heap.get_u64_slice(at.offset, nwords)
    };
    BitsRef::from_borrowed_slice(bits_mode, size, data)
}

#[inline(always)]
fn execute_intrinsic(
    intrinsic: &IntrinsicOp,
    rd: Reg,
    _code: &[Bytecode],
    regs: &mut Regs,
    pc: &mut u64,
    state: &mut RuntimeState,
    schedule: &mut Schedule,
    listeners: &mut BytecodeListeners,
    cldctx: &mut ColdContext,
) -> Result<(), RuntimeError> {
    use IntrinsicOp as O;
    match intrinsic {
        O::Time => regs[rd] = state.time,
        O::Finish => {
            cldctx.exit_reason = Ok(ExitReason::Finish);
            *pc = u64::MAX;
        }
        O::Random(kind) => {
            let mut has_fv = false;
            let mut stack_arg = 0;
            let mut stack_offset = 0;
            macro_rules! get_long {
                () => {{
                    let (size, mode) = cldctx.stack_args[stack_arg];
                    #[allow(unused_assignments)]
                    {
                        stack_arg += 1;
                    }
                    assert_eq!(size, VSIZE_32);
                    match mode {
                        LogicMode::TwoValue => {
                            let value = cldctx.stack[stack_offset] as u32 as i32;
                            #[allow(unused_assignments)]
                            {
                                stack_offset += 1;
                            }
                            value
                        }
                        LogicMode::FourValue => {
                            has_fv = true;
                            let spc = cldctx.stack[stack_offset];
                            let val = cldctx.stack[stack_offset + 1];
                            #[allow(unused_assignments)]
                            {
                                stack_offset += 2;
                            }
                            if spc != u32::MAX as u64 {
                                let (spc, val) = rd.to_spc_and_val();
                                regs[spc] = 0;
                                regs[val] = 0;
                                return Ok(());
                            }
                            val as u32 as i32
                        }
                    }
                }};
            }

            let mut seed = get_long!();
            let mut warning = None;
            let result = match kind {
                RandomKind::Uniform => {
                    let start = get_long!();
                    let end = get_long!();
                    vogls_runtime::random::rtl_dist_uniform(&mut seed, start, end)
                }
                RandomKind::Normal => {
                    let mean = get_long!();
                    let deviation = get_long!();
                    vogls_runtime::random::rtl_dist_normal(&mut seed, mean, deviation)
                }
                RandomKind::Exponential => {
                    let mean = get_long!();
                    vogls_runtime::random::rtl_dist_exponential(&mut seed, mean, &mut warning)
                }
                RandomKind::Poisson => {
                    let mean = get_long!();
                    vogls_runtime::random::rtl_dist_poisson(&mut seed, mean, &mut warning)
                }
                RandomKind::ChiSquare => {
                    let dof = get_long!();
                    vogls_runtime::random::rtl_dist_chi_square(&mut seed, dof, &mut warning)
                }
                RandomKind::T => {
                    let dof = get_long!();
                    vogls_runtime::random::rtl_dist_t(&mut seed, dof, &mut warning)
                }
                RandomKind::Erlang => {
                    let k_stage = get_long!();
                    let mean = get_long!();
                    vogls_runtime::random::rtl_dist_erlang(&mut seed, k_stage, mean, &mut warning)
                }
            };

            // A warning that cannot be written does not end the simulation.
            if let Some(warning) = warning
                && let Ok(mut f) = cldctx.world.runtime_warn()
            {
                _ = writeln!(f, "{}", warning.as_str());
            }

            let result =
                (u64::from(seed.cast_unsigned()) << 32) | u64::from(result.cast_unsigned());
            if has_fv {
                let (spc, val) = rd.to_spc_and_val();
                regs[spc] = u64::MAX;
                regs[val] = result;
            } else {
                regs[rd] = result;
            }
        }
        O::Display(f) => {
            let mut stack_offset = 0;
            let mut buf = Vec::new();
            f.write_to(
                &mut buf,
                cldctx.stack_args.iter().map(|&(size, mode)| match mode {
                    LogicMode::TwoValue if size <= VSIZE_64 => {
                        let value = cldctx.stack[stack_offset];
                        stack_offset += 1;
                        Bits::from_u64(size, value)
                    }
                    LogicMode::TwoValue => {
                        let value = cldctx.stack[stack_offset];
                        let value = value_to_heap_ref(value, size, mode);
                        stack_offset += 1;
                        state.heap.read_bits(value, LogicMode::TwoValue)
                    }
                    LogicMode::FourValue if size <= VSIZE_32 => {
                        let spc = cldctx.stack[stack_offset];
                        let val = cldctx.stack[stack_offset + 1];
                        stack_offset += 2;
                        Bits::from_four_value_u64(size, spc as u32, val as u32)
                    }
                    LogicMode::FourValue if size <= VSIZE_64 => {
                        let spc = cldctx.stack[stack_offset];
                        let val = cldctx.stack[stack_offset + 1];
                        stack_offset += 2;
                        Bits::from_boxed_slice(Mode::FourValue, size, [spc, val].into())
                    }
                    LogicMode::FourValue => {
                        let value = cldctx.stack[stack_offset];
                        let value = value_to_heap_ref(value, size, mode);
                        stack_offset += 1;
                        state.heap.read_bits(value, LogicMode::FourValue)
                    }
                }),
                &state.time_format,
                cldctx.time_resolution,
            )?;
            cldctx.world.stdout().write_all(&buf)?;
        }
        O::Assert(f) => {
            let mut stack_offset = 0usize;
            let (cond_size, cond_mode) = cldctx.stack_args[0];
            assert_eq!(cond_size, SCALAR_VSIZE);
            let condition = match cond_mode {
                LogicMode::TwoValue => {
                    stack_offset += 1;
                    cldctx.stack[0] != 0
                }
                LogicMode::FourValue => {
                    stack_offset += 2;
                    FvLogicValue::from_spc_and_val(cldctx.stack[0] != 0, cldctx.stack[1] != 0)
                        == FvLogicValue::L1
                }
            };

            if !condition {
                let mut buf = Vec::new();
                f.write_to(
                    &mut buf,
                    cldctx.stack_args[1..]
                        .iter()
                        .map(|&(size, mode)| match mode {
                            LogicMode::TwoValue if size <= VSIZE_64 => {
                                let value = cldctx.stack[stack_offset];
                                stack_offset += 1;
                                Bits::from_u64(size, value)
                            }
                            LogicMode::TwoValue => {
                                let value = cldctx.stack[stack_offset];
                                let value = value_to_heap_ref(value, size, mode);
                                stack_offset += 1;
                                state.heap.read_bits(value, LogicMode::TwoValue)
                            }
                            LogicMode::FourValue if size <= VSIZE_32 => {
                                let spc = cldctx.stack[stack_offset];
                                let val = cldctx.stack[stack_offset + 1];
                                stack_offset += 2;
                                Bits::from_four_value_u64(size, spc as u32, val as u32)
                            }
                            LogicMode::FourValue if size <= VSIZE_64 => {
                                let spc = cldctx.stack[stack_offset];
                                let val = cldctx.stack[stack_offset + 1];
                                stack_offset += 2;
                                Bits::from_boxed_slice(Mode::FourValue, size, [spc, val].into())
                            }
                            LogicMode::FourValue => {
                                let value = cldctx.stack[stack_offset];
                                let value = value_to_heap_ref(value, size, mode);
                                stack_offset += 1;
                                state.heap.read_bits(value, LogicMode::FourValue)
                            }
                        }),
                    &state.time_format,
                    cldctx.time_resolution,
                )?;
                cldctx.world.stderr().write_all(&buf)?;
                return Err(RuntimeError::AssertionFailed);
            }
        }
        O::VcdOpenFile(path) => {
            let vcd = vcd_output(cldctx.plugins);
            if !vcd.children.is_empty() {
                return Err(RuntimeError::VcdSecondFile);
            }

            vcd.writer = Box::new(std::fs::File::create(path).unwrap());
        }
        O::VcdAppendModule(v) => {
            let (children, map) = v.as_ref();
            let vcd = vcd_output(cldctx.plugins);

            if vcd.start_ts != state.time {
                return Err(RuntimeError::VcdDumpVarsOverTime);
            }

            for child in children {
                child.extend_into(&mut vcd.tracked, &mut vcd.updated_this_time_step);
            }
            vcd.children = children.clone();
            vcd.map = map.clone();
        }
        O::VcdPause => {
            let vcd = vcd_output(cldctx.plugins);
            vcd.paused = true;
        }
        O::VcdResume => {
            let vcd = vcd_output(cldctx.plugins);
            vcd.paused = false;
        }
        O::TestPlusargs => {
            let (size, mode) = cldctx.stack_args[0];
            let name = load_stack_arg(&state.heap, &cldctx.stack, &mut 0, size, mode);
            let found = vogls_runtime::plusargs::test_plusargs(cldctx.world.plusargs(), name);
            regs[rd] = u64::from(found);
        }
        O::ReadMem(readmem) => {
            let ReadMem {
                signal: rt_signal,
                offset,
                size,
                mode,
                inner: readmem,
            } = readmem.as_ref();
            let signal = HeapOffset {
                bit_offset: *offset as usize,
            }
            .to_ref(*size);

            cldctx.heap_scratch.clear();
            let write = vogls_runtime::readmem::read_mem_write(
                cldctx.world,
                &state.heap.0,
                signal,
                *mode,
                readmem,
                &mut cldctx.heap_scratch,
            )?;
            commit(
                cldctx.watchers.layout(),
                *rt_signal,
                write,
                &cldctx.heap_scratch,
                &mut state.heap.0,
                listeners,
                schedule,
                &mut state.last_active_time,
                state.time,
                cldctx.txs,
            );
        }
        O::SetTimeFormat(fmt) => state.time_format = fmt.clone(),
    }
    Ok(())
}

impl BytecodeEncoder {
    pub fn push_argument(&mut self, size: VectorSize, mode: LogicMode, rs: Reg) {
        let inline_size = InlineNBitSize::new(size);
        self.data.push(
            PushArgument {
                size: inline_size,
                mode,
                rs,
            }
            .encode(),
        );
        if inline_size.0.is_none() {
            self.data.push(Bytecode(size.get()));
        }
    }

    pub fn intrinsic(&mut self, rd: Reg, id: u64) {
        if id >= u16::MAX as u64 {
            self.data.push(Intrinsic { rd, id: None }.encode());
            self.data.push(Bytecode((id & 0xFFFF_FFFF) as u32));
            self.data.push(Bytecode((id >> 32) as u32));
        } else {
            self.data.push(
                Intrinsic {
                    rd,
                    id: NonMaxU16::new(id as u16),
                }
                .encode(),
            );
        }
    }
}

/// The VCD output amongst the runtime plugins. It is always present when the design uses the
/// `$dump*` system tasks.
fn vcd_output(plugins: &mut Plugins) -> &mut vogls_vcd::RtVcdOutput {
    plugins
        .states
        .iter_mut()
        .find_map(|p| (p.as_mut() as &mut dyn std::any::Any).downcast_mut())
        .expect("VCD system task without a VCD plugin")
}
