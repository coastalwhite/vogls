#![cfg_attr(
    all(nightly, feature = "tailcall"),
    feature(rust_preserve_none_cc, explicit_tail_calls)
)]

use std::fmt::{self, Debug};
use std::io::Write as _;
use std::path::PathBuf;

mod control_flow;
mod extend;
mod heap_ops;
mod heap_slice;
mod interrupt;
mod intrinsics;
mod itype_binary;
mod load;
mod load_imm;
pub mod lower;
mod poke;
pub mod profile;
mod real;
mod reg;
mod region_tx;
mod rtype_binary;
mod rtype_unary;
mod set;
mod stack;
mod stats;
#[cfg(all(nightly, feature = "tailcall"))]
mod tailcall;
mod temporal;
mod watch;

use reg::{Reg, Regs};
use vogls_bits::{BitsDataRef, SixBitSize};
use vogls_codegen::{Heap, HeapOffset, HeapRef};
use vogls_ir::time::TimeResolution;
use vogls_ir::{Bits, LogicMode, VSIZE_64, VectorSize};
use vogls_runtime::plugins::Plugins;
use vogls_runtime::schedule::ScheduleLocation;

use vogls_runtime::schedule::Advance;
use vogls_runtime::transactions::Transactions;
use vogls_runtime::watch::WatchTable;
use vogls_runtime::{RtSignalKey, RuntimeError, RuntimeState};
use vogls_utils::{IndexSet, NonMaxU32};

pub use control_flow::*;
pub use extend::*;
pub use heap_ops::*;
pub use heap_slice::*;
pub use interrupt::*;
pub use intrinsics::*;
pub use itype_binary::*;
pub use load::*;
pub use load_imm::*;
pub use poke::*;
pub use real::*;
pub use region_tx::*;
pub use rtype_binary::*;
pub use rtype_unary::*;
pub use set::*;
pub use stack::*;
pub use stats::*;
pub use temporal::*;
use vogls_world::World;
pub use watch::*;

use std::sync::Arc;

use profile::BytecodeDebugInfo;

use self::reg::{RegInfo, RegStorage};

pub struct Design {
    pub bytecode: Vec<Bytecode>,
    pub intrinsics: Vec<IntrinsicOp>,
    pub stack_offset: u64,
    pub itrace: bool,
    /// Run under [`ICountTracer`], which prints a per-opcode histogram.
    pub opcode_histogram: bool,
    pub watchers: BytecodeWatchers,
    pub profile: Option<PathBuf>,
    pub debug_info: Option<Arc<BytecodeDebugInfo>>,
    pub time_resolution: TimeResolution,
}
pub type State = vogls_runtime::state::State<InstructionPtr>;
pub type Schedule = vogls_runtime::schedule::Schedule<InstructionPtr>;

pub enum ExitReason {
    Stop = 0,
    Finish = 1,
}

#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Bytecode(pub u32);

pub struct ColdContext<'a> {
    stack: Vec<u64>,
    stack_args: Vec<(VectorSize, LogicMode)>,

    intrinsics: &'a [IntrinsicOp],

    world: &'a mut dyn World,

    watchers: &'a BytecodeWatchers,
    plugins: &'a mut Plugins,
    heap_scratch: Vec<u64>,

    txs: &'a mut Transactions,
    txs_out: Vec<RtSignalKey>,

    /// The error that ended the simulation.
    exit_reason: Result<ExitReason, RuntimeError>,
    time_resolution: TimeResolution,

    max_time: u64,
}

impl<'a> ColdContext<'a> {
    pub fn new(
        intrinsics: &'a [IntrinsicOp],
        watchers: &'a BytecodeWatchers,
        plugins: &'a mut Plugins,
        world: &'a mut dyn World,
        txs: &'a mut Transactions,
        time_resolution: TimeResolution,
        max_time: u64,
    ) -> Self {
        Self {
            stack: Vec::new(),
            stack_args: Vec::new(),
            intrinsics,
            world,
            watchers,
            heap_scratch: Vec::new(),
            plugins,
            txs,
            txs_out: Vec::new(),
            exit_reason: Ok(ExitReason::Stop),
            time_resolution,
            max_time,
        }
    }
}

impl Bytecode {
    fn opcode(self) -> u8 {
        (self.0 & 0xFF) as u8
    }

    fn num_additional_slots(self) -> u8 {
        (NUM_ADDITIONAL_SLOTS_FNS[self.opcode() as usize])(self)
    }

    fn unwrap_size(self) -> VectorSize {
        debug_assert!(self.0 > 0);
        VectorSize::new(self.0.max(1)).unwrap()
    }
}

pub trait BytecodeInstruction: Sized {
    /// Extract operands for the encoded bytecode instruction.
    fn extract(v: Bytecode) -> Self;
    /// Encode the operands into a bytecode instruction.
    fn encode(&self) -> Bytecode;

    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;

    /// Get all the operands that are used as a source in the instruction.
    fn source_operands(&self, code: &[Bytecode], pc: u64, operands: &mut Vec<RegInfo>);
    /// Get all the operands that are used as a destination in the instruction.
    fn dest_operands(&self, code: &[Bytecode], pc: u64, operands: &mut Vec<RegInfo>);

    /// Get the number additional bytecode slots that are used by the instruction.
    ///
    /// Generally, hot instructions only use 1 slot per instruction. However, certain complex
    /// instructions use more than 1 slot to store operand information such as operand sizes,
    /// limiting ranges or offsets.
    fn num_additional_slots(&self) -> u8 {
        0
    }

    /// Perform the instruction on the given state.
    fn execute(
        self,
        code: &[Bytecode],
        regs: &mut Regs,
        pc: &mut u64,
        state: &mut RuntimeState,
        schedule: &mut Schedule,
        listeners: &mut BytecodeListeners,
        cldctx: &mut ColdContext,
    );
}

fn extract_and_execute<I: BytecodeInstruction>(
    c: Bytecode,
    code: &[Bytecode],
    regs: &mut Regs,
    pc: u64,
    state: &mut RuntimeState,
    schedule: &mut Schedule,
    listeners: &mut BytecodeListeners,
    cldctx: &mut ColdContext,
) -> u64 {
    let slf = I::extract(c);
    let mut pc = pc + 1;
    slf.execute(code, regs, &mut pc, state, schedule, listeners, cldctx);
    pc
}

fn extract_and_source_regs<I: BytecodeInstruction>(
    c: Bytecode,
    code: &[Bytecode],
    pc: u64,
    operands: &mut Vec<RegInfo>,
) {
    operands.clear();
    I::extract(c).source_operands(code, pc, operands);
}

fn extract_and_dest_regs<I: BytecodeInstruction>(
    c: Bytecode,
    code: &[Bytecode],
    pc: u64,
    operands: &mut Vec<RegInfo>,
) {
    operands.clear();
    I::extract(c).dest_operands(code, pc, operands);
}

fn extract_and_num_additional_slots<I: BytecodeInstruction>(c: Bytecode) -> u8 {
    I::extract(c).num_additional_slots()
}

type LoopFn = fn(
    c: Bytecode,
    code: &[Bytecode],
    regs: &mut Regs,
    pc: u64,
    state: &mut RuntimeState,
    schedule: &mut Schedule,
    listeners: &mut BytecodeListeners,
    cldctx: &mut ColdContext,
) -> u64;
type RegFn = fn(c: Bytecode, code: &[Bytecode], pc: u64, operands: &mut Vec<RegInfo>);

macro_rules! opcodes {
    ($($name:ident),+ $(,)?) => {
        #[repr(u8)]
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum BytecodeOpcode {
            $($name,)+
        }

        const NUM_INSTRUCTIONS: usize = {
            0 $(+
            { _ = BytecodeOpcode::$name; 1 }
            )+
        };

        static LOOP_INSTR_FNS: [LoopFn; 256] = const {
            // @NOTE: We pad here to 256 such that indexing into it with an u8, does not need a
            // bounds check.
            let mut arr: [LoopFn; 256] = [extract_and_execute::<Interrupt>; 256];
            #[allow(unused_assignments)]
            {
                let mut i = 0;
                $(arr[i] = extract_and_execute::<$name>; i += 1;)+
            }
            arr
        };
        #[cfg(all(nightly, feature = "tailcall"))]
        static TAILCALL_INSTR_FNS: [tailcall::TailcallFn; 256] = const {
            // @NOTE: We pad here to 256 such that indexing into it with an u8, does not need a
            // bounds check.
            let mut arr: [tailcall::TailcallFn; 256] = [tailcall::extract_and_execute_tailcall::<Interrupt>; 256];
            #[allow(unused_assignments)]
            {
                let mut i = 0;
                $(arr[i] = tailcall::extract_and_execute_tailcall::<$name>; i += 1;)+
            }
            arr
        };

        static NUM_ADDITIONAL_SLOTS_FNS: [fn(c: Bytecode) -> u8; NUM_INSTRUCTIONS] = [$(extract_and_num_additional_slots::<$name>),+];
        static SRC_REGS_FNS: [RegFn; NUM_INSTRUCTIONS] = [$(extract_and_source_regs::<$name>),+];
        static DST_REGS_FNS: [RegFn; NUM_INSTRUCTIONS] = [$(extract_and_dest_regs::<$name>),+];

        impl TryFrom<u8> for BytecodeOpcode {
            type Error = ();
            fn try_from(value: u8) -> Result<Self, Self::Error> {
                match value {
                    $(_ if value == BytecodeOpcode::$name as u8 => Ok(BytecodeOpcode::$name),)*
                    _ => Err(()),
                }
            }
        }

        impl BytecodeOpcode {
            pub fn into_static_str(self) -> &'static str {
                match self {
                    $(Self::$name => stringify!($name),)*
                }
            }
        }

        impl fmt::Display for Bytecode {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                let Ok(kind) = BytecodeOpcode::try_from(self.opcode()) else {
                    return f.write_str("unknown opcode");
                };

                match kind {
                    $(BytecodeOpcode::$name => {
                        let v = <$name as BytecodeInstruction>::extract(*self);
                        BytecodeInstruction::fmt(&v, f)?;
                    })*
                }

                Ok(())
            }
        }

    };
}

opcodes![
    Interrupt,
    TvSelect,
    FvSelect,
    FvSelectMerge,
    TvAnd,
    TvOr,
    TvXor,
    TvAndNot,
    TvOrNot,
    TvXnor,
    TvResolveWire,
    TvCeq,
    TvCne,
    TvAdd,
    TvSub,
    TvMul,
    TvDivX,
    TvDiv0,
    TvModX,
    TvMod0,
    TvPow,
    TvUnsignedLeq,
    TvUnsignedGt,
    TvMin,
    TvMax,
    TvSll,
    TvSlr,
    TvSar,
    TvLeftShiftOr,
    TvCountOnes,
    TvLeadingZeros,
    TvAndi,
    TvOri,
    TvXori,
    TvAddi,
    TvSubi,
    TvMuli,
    TvRevSubi,
    TvMini,
    TvMaxi,
    TvUleqi,
    TvUgeqi,
    TvCeqi,
    TvCnei,
    TvSlli,
    TvSlri,
    TvSari,
    TvSelectITrue,
    TvSelectIFalse,
    FvSelectITrue,
    FvSelectIFalse,
    FvAnd,
    FvOr,
    FvXor,
    FvAndNot,
    FvOrNot,
    FvXnor,
    FvCeq,
    FvCne,
    FvBitwiseCeq,
    FvMerge,
    FvNegedge,
    FvAdd,
    FvSub,
    FvMul,
    FvDivX,
    FvDiv0,
    FvModX,
    FvMod0,
    FvPow,
    FvUnsignedLeq,
    FvUnsignedGt,
    FvMin,
    FvMax,
    FvSll,
    FvSlr,
    FvSar,
    FvSlrx,
    FvLeftShiftOr,
    FvCopyX,
    FvCopyZ,
    FvResolveWire,
    FvResolveWand,
    FvResolveWor,
    FvNot,
    FvReduceAnd,
    FvReduceOr,
    FvReduceXor,
    FvLeadingZeros,
    FvAndi,
    FvOri,
    FvXori,
    FvAddi,
    FvSubi,
    FvMuli,
    FvRevSubi,
    FvMini,
    FvMaxi,
    FvUleqi,
    FvUgeqi,
    FvCeqi,
    FvCnei,
    FvBitwiseCeqi,
    FvSlli,
    FvSlri,
    FvSari,
    PushArgument,
    Intrinsic,
    SignExtend,
    StackOffset,
    StackOffsetReg,
    LoadSlot,
    LoadSlots,
    LoadI20,
    Load2I10,
    Jump,
    RelJump,
    BranchTrue,
    BranchFalse,
    TvSetAligned,
    FvSetAligned,
    TvSetUnaligned,
    FvSetUnaligned,
    TvSetRelative,
    FvSetRelative,
    TvSetRelativeVarBounds,
    FvSetRelativeVarBounds,
    TvSetWholeHeap,
    FvSetWholeHeap,
    TvSetPartialHeap,
    FvSetPartialHeap,
    TvSetHeapRelative,
    FvSetHeapRelative,
    TvLoadAligned,
    TvLoadRelAligned,
    FvLoadAligned,
    LoadUnaligned,
    LoadRelUnaligned,
    LoadHeapAligned,
    LoadHeapUnaligned,
    RescheduleWait,
    RescheduleRegion,
    NextEvent,
    RescheduleListen,
    LastUpdateTime,
    HeapHeapExtend,
    HeapRegExtend,
    HeapHeapTruncate,
    HeapBinaryBitwise,
    HeapBinaryArithmetic,
    HeapBinaryDivMod,
    HeapBinaryCmp,
    HeapBinaryMinMax,
    HeapBinaryShift,
    HeapCaseEq,
    HeapCmov,
    HeapUnary,
    HeapFill,
    HeapConcat,
    HeapSlice,
    HeapSliceBounds,
    HeapSliceVarBounds,
    TvHeapSlice0,
    TvHeapSliceX,
    FvHeapSlice0,
    FvHeapSliceX,
    TvHeapSliceXBounds,
    FvHeapSliceXBounds,
    TvHeapSliceXVarBounds,
    FvHeapSliceXVarBounds,
    RealInstr,
    TvSet1,
    FvSet1,
    FvSet1Spread,
    TvSet1Relative,
    FvSet1Relative,
    TvPokePosedge,
    TvPokeNegedge,
    FvPokePosedge,
    FvPokeNegedge,
    PokeEdgeRelative,
    HeapShiftReduceOr,
    HeapShiftReduceOrRel,
    ShiftReduceOr,
    ShiftReduceOrOutlined,
    Wake,
    SetLastUpdateTime,
    PushTransaction,
    PushTransactionSlot,
    RegionTxConst,
    RegionTxConstPartial,
    RegionTxVar,
    RegionTxVarBounds,
    Stats,
];

#[derive(Clone, Copy)]
pub struct InlineNBitSize<const N: usize>(Option<VectorSize>);

impl<const N: usize> InlineNBitSize<N> {
    #[inline(always)]
    pub fn get(self, pc: &mut u64, code: &[Bytecode]) -> VectorSize {
        match self.0 {
            None => {
                let size = code[*pc as usize].0;
                let size = VectorSize::new(size).expect("Expected non-zero size");
                *pc += 1;
                size
            }
            Some(s) => s,
        }
    }

    #[inline(always)]
    pub fn new_masked(v: u32) -> Self {
        Self(VectorSize::new(
            v & 1u32.unbounded_shl(N as u32).wrapping_sub(1),
        ))
    }

    pub fn encode(self) -> u32 {
        self.0.map_or(0, |v| v.get())
    }

    pub fn new(size: VectorSize) -> Self {
        if size.get() < (1u32 << N) {
            return Self(Some(size));
        }
        Self(None)
    }

    fn is_inline(self) -> bool {
        self.0.is_some()
    }
}

impl<const NBITS: usize> fmt::Display for InlineNBitSize<NBITS> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            None => f.write_str("|...|"),
            Some(size) => fmt::Display::fmt(&size, f),
        }
    }
}

#[derive(Clone, Copy)]
pub struct InlineAddrOffset<const NBITS: usize>(i16);

impl<const NBITS: usize> InlineAddrOffset<NBITS> {
    const ZERO: Self = Self(0);

    #[inline(always)]
    pub fn get(self, base: u64) -> u64 {
        base.wrapping_add_signed(i64::from(self.0))
    }

    #[inline(always)]
    pub fn new_shifted(v: u32, offset: u32) -> Self {
        Self(((v as i32) >> offset) as i16)
    }

    pub fn encode(self) -> u32 {
        i32::from(self.0) as u32 & 1u32.unbounded_shl(NBITS as u32).wrapping_sub(1)
    }

    pub fn new(offset: i64, bce: &mut BytecodeEncoder, addr: Reg, scratch: Reg) -> (Reg, Self) {
        const { assert!(NBITS >= 1 && NBITS <= 16) };
        let min: i64 = const { -(1 << (NBITS - 1)) };
        let max: i64 = const { (1 << (NBITS - 1)) - 1 };

        if (min..=max).contains(&offset) {
            return (addr, Self(offset as i16));
        }

        bce.add_immediate(scratch, addr, offset, scratch);
        (scratch, Self(0))
    }
}

impl<const NBITS: usize> fmt::Display for InlineAddrOffset<NBITS> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

/// An unsigned immediate of `NBITS` bits that is encoded in the instruction when it fits.
///
/// The all-ones value marks an immediate that does not fit, which is then stored in an additional
/// slot instead.
#[derive(Clone, Copy)]
pub struct UnsignedImmediate<const NBITS: usize>(u32);

impl<const NBITS: usize> UnsignedImmediate<NBITS> {
    const OUT_OF_LINE: u32 = 1u32.unbounded_shl(NBITS as u32).wrapping_sub(1);

    pub fn new(value: u32) -> Self {
        const { assert!(NBITS >= 1 && NBITS < 32) };
        Self(value.min(Self::OUT_OF_LINE))
    }

    #[inline(always)]
    pub fn new_masked(v: u32) -> Self {
        Self(v & Self::OUT_OF_LINE)
    }

    pub fn encode(self) -> u32 {
        self.0
    }

    #[inline(always)]
    pub fn is_inline(self) -> bool {
        self.0 != Self::OUT_OF_LINE
    }

    #[inline(always)]
    pub fn get(self, slot: Bytecode) -> u32 {
        if self.is_inline() { self.0 } else { slot.0 }
    }
}

impl<const NBITS: usize> fmt::Display for UnsignedImmediate<NBITS> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_inline() {
            fmt::Display::fmt(&self.0, f)
        } else {
            f.write_str("[slot]")
        }
    }
}

#[derive(Clone, Copy)]
pub struct SignedImmediate<const NBITS: usize>(i32);

impl<const NBITS: usize> SignedImmediate<NBITS> {
    const ZERO: Self = Self(0);
    const MINUS_ONE: Self = Self(-1);

    #[inline(always)]
    pub fn new_shifted(v: u32, offset: u32) -> Self {
        Self((v as i32) >> offset)
    }

    pub fn encode(self) -> u32 {
        (self.0 as u32) & 1u32.unbounded_shl(NBITS as u32).wrapping_sub(1)
    }

    pub fn new(value: i64) -> Option<Self> {
        const { assert!(NBITS >= 1 && NBITS <= 32) };
        let min: i64 = const { -(1 << (NBITS - 1)) };
        let max: i64 = const { (1 << (NBITS - 1)) - 1 };

        if (min..=max).contains(&value) {
            return Some(Self(value as i32));
        }

        None
    }

    pub fn new_from_u64(value: u64) -> Option<Self> {
        Self::new(value as i64)
    }

    pub fn new_from_bits(value: &Bits) -> Option<Self> {
        if value.size() > VSIZE_64 || value.contains_special() {
            return None;
        }

        match value.as_data_ref() {
            BitsDataRef::InlineTv(v) => Self::new_from_u64(v),
            BitsDataRef::InlineFv(_spc, v) => Self::new_from_u64(v),
            _ => None,
        }
    }

    fn get_unsigned(&self) -> u32 {
        self.0 as u32
    }
}

#[derive(Clone, Copy)]
pub struct InlineIndex<const NBITS: usize>(Option<NonMaxU32>);

impl<const NBITS: usize> InlineIndex<NBITS> {
    const MAX: u32 = 1u32.unbounded_shl(NBITS as u32).wrapping_sub(1);

    #[inline(always)]
    pub fn new_shifted(v: u32, offset: u32) -> Self {
        let v = (v >> offset) & Self::MAX;
        Self(if v == Self::MAX {
            None
        } else {
            NonMaxU32::new(v)
        })
    }

    pub fn encode(self) -> u32 {
        self.0
            .map_or(1u32.unbounded_shl(NBITS as u32).wrapping_sub(1), |v| {
                v.get()
            })
    }

    pub fn new(value: u64) -> Self {
        const { assert!(NBITS >= 1 && NBITS <= 32) };
        if value < ((1 << NBITS) - 1) {
            Self(Some(NonMaxU32::new(value as u32).unwrap()))
        } else {
            Self(None)
        }
    }

    #[inline(always)]
    pub fn get(self, pc: &mut u64, code: &[Bytecode]) -> u64 {
        self.0.map_or_else(
            || {
                let items: &[Bytecode; 2] = code[*pc as usize..*pc as usize + 2]
                    .try_into()
                    .expect("Expected more bytecode slots");
                let v = ((items[0].0 as u64) << 32) | (items[1].0 as u64);
                *pc += 2;
                v
            },
            |v| v.get() as u64,
        )
    }

    fn is_inline(&self) -> bool {
        self.0.is_some()
    }
}

impl<const NBITS: usize> fmt::Display for InlineIndex<NBITS> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            None => f.write_str("|...|"),
            Some(n) => fmt::Display::fmt(&n, f),
        }
    }
}

impl<const NBITS: usize> fmt::Display for SignedImmediate<NBITS> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

#[derive(Clone, Copy)]
pub struct InstructionPtr(pub u64);

#[derive(Default)]
pub struct BytecodeEncoder {
    pub data: Vec<Bytecode>,
    pub intrinsics: IndexSet<IntrinsicOpEqWrap>,
}

#[repr(transparent)]
pub struct IntrinsicOpEqWrap(pub IntrinsicOp);

impl std::hash::Hash for IntrinsicOpEqWrap {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::mem::discriminant(&self.0).hash(state);
        match &self.0 {
            IntrinsicOp::Time | IntrinsicOp::Finish | IntrinsicOp::TestPlusargs => {}
            IntrinsicOp::Random(r) => r.hash(state),
            IntrinsicOp::Display(f) | IntrinsicOp::Assert(f) => f.hash(state),
            IntrinsicOp::VcdOpenFile(_) | IntrinsicOp::VcdAppendModule(_) => {}
            IntrinsicOp::VcdPause | IntrinsicOp::VcdResume | IntrinsicOp::ReadMem(_) => {}
            IntrinsicOp::SetTimeFormat(fmt) => fmt.hash(state),
        }
    }
}
impl PartialEq for IntrinsicOpEqWrap {
    fn eq(&self, other: &Self) -> bool {
        if std::mem::discriminant(&self.0) != std::mem::discriminant(&other.0) {
            return false;
        }
        match (&self.0, &other.0) {
            (IntrinsicOp::Time | IntrinsicOp::Finish | IntrinsicOp::TestPlusargs, _) => true,
            (IntrinsicOp::Random(l), IntrinsicOp::Random(r)) => l == r,
            (IntrinsicOp::SetTimeFormat(l), IntrinsicOp::SetTimeFormat(r)) => l == r,
            (
                IntrinsicOp::Display(f) | IntrinsicOp::Assert(f),
                IntrinsicOp::Display(fo) | IntrinsicOp::Assert(fo),
            ) => f == fo,
            (IntrinsicOp::VcdOpenFile(_) | IntrinsicOp::VcdAppendModule(_), _) => false,
            (IntrinsicOp::VcdPause | IntrinsicOp::VcdResume | IntrinsicOp::ReadMem(_), _) => false,
            _ => unreachable!(),
        }
    }
}
impl Eq for IntrinsicOpEqWrap {}

impl BytecodeEncoder {
    pub fn current_ptr(&self) -> InstructionPtr {
        InstructionPtr(self.data.len() as u64)
    }

    pub fn not(&mut self, rd: Reg, rs: Reg, size: SixBitSize) {
        self.xori(rd, rs, SignedImmediate::MINUS_ONE, size);
    }
    pub fn copy(&mut self, rd: Reg, rs: Reg) {
        if rd == rs {
            return;
        }
        self.ori(rd, rs, SignedImmediate::ZERO, SixBitSize::N64);
    }
    pub fn fv_copy(&mut self, rd: Reg, rs: Reg) {
        if rd == rs {
            return;
        }
        let (rdspc, rdval) = rd.to_spc_and_val();
        let (rsspc, rsval) = rs.to_spc_and_val();
        self.copy(rdspc, rsspc);
        self.copy(rdval, rsval);
    }
    pub fn truncate(&mut self, rd: Reg, rs: Reg, size: SixBitSize) {
        self.andi(rd, rs, SignedImmediate::MINUS_ONE, size);
    }
    pub fn load_bits_into_register(&mut self, rd: Reg, mode: LogicMode, value: &Bits) {
        let size = SixBitSize::from_vector_size(value.size()).expect("Does not fit in register");

        if mode.is_two_value() {
            assert!(!value.contains_special());
        }

        let (spc, val) = match value.as_data_ref() {
            BitsDataRef::InlineTv(val) => (size.mask(u64::MAX), val),
            BitsDataRef::InlineFv(spc, val) => (spc, val),
            BitsDataRef::SeparateFv(items) => (items[0], items[1]),

            BitsDataRef::SeparateTv(_) => unreachable!(),
        };

        match mode {
            LogicMode::TwoValue => self.load_u64(rd, val),
            LogicMode::FourValue => self.load_fv(rd, spc, val),
        }
    }
    pub fn mask(&mut self, rd: Reg, rs: Reg, size: SixBitSize) {
        self.andi(rd, rs, SignedImmediate::MINUS_ONE, size)
    }

    pub fn tv_to_fv(&mut self, rd: Reg, rs: Reg, size: SixBitSize) {
        // @Performance: better lowering.
        let (spc, val) = rd.to_spc_and_val();
        self.copy(val, rs);
        self.load_u64(spc, size.mask(u64::MAX));
    }

    fn add_immediate(&mut self, rd: Reg, rs: Reg, offset: i64, scratch: Reg) {
        match SignedImmediate::new(offset) {
            None => {
                self.load_u64(scratch, offset as u64);
                self.add(rd, rs, scratch, SixBitSize::N64);
            }
            Some(imm) => self.addi(rd, rs, imm, SixBitSize::N64),
        }
    }
}

pub trait Tracer {
    fn pre_exec(
        &mut self,
        i: Bytecode,
        code: &[Bytecode],
        regs: &Regs,
        pc: u64,
        state: &RuntimeState,
        schedule: &Schedule,
        listeners: &BytecodeListeners,
    ) {
        _ = (i, code, regs, pc, state, schedule, listeners);
    }
    fn post_exec(
        &mut self,
        i: Bytecode,
        code: &[Bytecode],
        regs: &Regs,
        pc: u64,
        state: &RuntimeState,
        schedule: &Schedule,
        listeners: &BytecodeListeners,
    ) {
        _ = (i, code, regs, pc, state, schedule, listeners);
    }

    fn start(
        &mut self,
        code: &[Bytecode],
        regs: &Regs,
        pc: u64,
        state: &RuntimeState,
        schedule: &Schedule,
        listeners: &BytecodeListeners,
    ) {
        _ = (code, regs, pc, state, schedule, listeners);
    }

    fn finish(
        &mut self,
        code: &[Bytecode],
        regs: &Regs,
        pc: u64,
        state: &RuntimeState,
        schedule: &Schedule,
        listeners: &BytecodeListeners,
    ) {
        _ = (code, regs, pc, state, schedule, listeners);
    }
}

impl Tracer for () {}

struct DisplayWith<'a>(&'a Regs, &'a Heap, &'a [RegInfo]);
impl<'a> fmt::Display for DisplayWith<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_operands(f, self.0, self.1, self.2)
    }
}

pub struct InstructionTracer {
    io: Box<dyn std::io::Write>,
    pc: u64,
    scratch: Vec<RegInfo>,
}

impl InstructionTracer {
    pub fn new_stderr() -> Self {
        Self {
            io: Box::new(std::io::BufWriter::new(std::io::stderr())),
            pc: 0,
            scratch: Vec::new(),
        }
    }
}

impl Tracer for InstructionTracer {
    fn pre_exec(
        &mut self,
        i: Bytecode,
        code: &[Bytecode],
        regs: &Regs,
        pc: u64,
        state: &RuntimeState,
        _schedule: &Schedule,
        _listeners: &BytecodeListeners,
    ) {
        self.pc = pc;
        writeln!(&mut self.io, "[PC={pc:4}]: {i}").unwrap();
        (SRC_REGS_FNS[i.opcode() as usize])(i, code, self.pc, &mut self.scratch);
        write!(
            &mut self.io,
            "{}",
            DisplayWith(regs, &state.heap, &self.scratch)
        )
        .unwrap();
    }

    fn post_exec(
        &mut self,
        i: Bytecode,
        code: &[Bytecode],
        regs: &Regs,
        pc: u64,
        state: &RuntimeState,
        _schedule: &Schedule,
        _listeners: &BytecodeListeners,
    ) {
        _ = pc;
        (DST_REGS_FNS[i.opcode() as usize])(i, code, self.pc, &mut self.scratch);
        write!(
            &mut self.io,
            "{}",
            DisplayWith(regs, &state.heap, &self.scratch)
        )
        .unwrap();
    }
}

pub struct ICountTracer {
    opcode: [u64; 256],
}

impl Default for ICountTracer {
    fn default() -> Self {
        Self {
            opcode: [0u64; 256],
        }
    }
}

impl Tracer for ICountTracer {
    fn pre_exec(
        &mut self,
        i: Bytecode,
        _code: &[Bytecode],
        _regs: &Regs,
        _pc: u64,
        _state: &RuntimeState,
        _schedule: &Schedule,
        _listeners: &BytecodeListeners,
    ) {
        self.opcode[i.opcode() as usize] += 1;
    }

    fn finish(
        &mut self,
        _code: &[Bytecode],
        _regs: &Regs,
        _pc: u64,
        _state: &RuntimeState,
        _schedule: &Schedule,
        _listeners: &BytecodeListeners,
    ) {
        let mut ops = (0..256).collect::<Vec<usize>>();
        ops.sort_by_key(|op| self.opcode[*op]);

        let mut longest_name = 0usize;
        let mut longest_count = 0usize;
        for op in 0u8..=255 {
            let count = self.opcode[op as usize];
            let name = match BytecodeOpcode::try_from(op) {
                Err(_) => "<unknown>",
                Ok(opcode) => opcode.into_static_str(),
            };
            longest_name = longest_name.max(name.len());
            longest_count = if count == 0 {
                longest_count.max(1)
            } else {
                longest_count.max((count.ilog10() + 1) as usize)
            };
        }

        for op in ops.into_iter().rev() {
            let count = self.opcode[op];
            if count == 0 {
                break;
            }
            let name = match BytecodeOpcode::try_from(op as u8) {
                Err(_) => "<unknown>",
                Ok(opcode) => opcode.into_static_str(),
            };
            eprintln!("| {name:<0$} | {count:>1$} |", longest_name, longest_count);
        }
    }
}

impl Design {
    pub fn execute(
        &self,
        state: &mut State,
        max_time: u64,
        world: &mut dyn World,
    ) -> Result<(), RuntimeError> {
        self.execute_with_tracer(&mut (), state, max_time, world)
    }

    pub fn execute_with_tracer(
        &self,
        tracer: &mut impl Tracer,
        state: &mut State,
        max_time: u64,
        world: &mut dyn World,
    ) -> Result<(), RuntimeError> {
        let code = &self.bytecode;
        let mut cldctx = ColdContext::new(
            &self.intrinsics,
            &self.watchers,
            &mut state.plugins,
            world,
            &mut state.txs,
            self.time_resolution,
            max_time,
        );
        let mut listeners = self.watchers.listeners(state.listening.as_mut_slice());
        setup_from_schedule_location(
            &mut state.runtime,
            &mut state.schedule,
            cldctx.plugins,
            &self.watchers,
            &mut listeners,
            cldctx.txs,
            &mut cldctx.txs_out,
        )?;

        let entry = match state.schedule.pop_active() {
            Some(entry) => {
                state.runtime.stats.events += 1;
                Some(entry)
            }
            None => schedule_advance(
                &mut state.schedule,
                &mut state.runtime,
                &mut listeners,
                &mut cldctx,
            ),
        };
        let Some(entry) = entry else {
            let txs_out = cldctx.txs_out;
            return return_exit_reason(cldctx.exit_reason, state, &self.watchers, txs_out);
        };

        let mut pc = entry.0;
        let mut regs = Regs::new(self.stack_offset);

        tracer.start(code, &regs, pc, &state.runtime, &state.schedule, &listeners);

        while let Some(&c) = code.get(pc as usize) {
            let opcode = c.opcode();
            tracer.pre_exec(
                c,
                code,
                &regs,
                pc,
                &state.runtime,
                &state.schedule,
                &listeners,
            );
            let f = LOOP_INSTR_FNS[opcode as usize];
            pc = (f)(
                c,
                code,
                &mut regs,
                pc,
                &mut state.runtime,
                &mut state.schedule,
                &mut listeners,
                &mut cldctx,
            );
            tracer.post_exec(
                c,
                code,
                &regs,
                pc,
                &state.runtime,
                &state.schedule,
                &listeners,
            );
        }

        tracer.finish(code, &regs, pc, &state.runtime, &state.schedule, &listeners);
        let txs_out = cldctx.txs_out;
        return_exit_reason(cldctx.exit_reason, state, &self.watchers, txs_out)
    }

    #[cfg(feature = "tailcall")]
    pub fn execute_inner_tailcall(
        &self,
        state: &mut State,
        max_time: u64,
        world: &mut dyn World,
    ) -> Result<(), RuntimeError> {
        #[cfg(not(nightly))]
        {
            self.execute(state, max_time, world)
        }

        #[cfg(nightly)]
        {
            let code = &self.bytecode;
            let mut cldctx = ColdContext::new(
                &self.intrinsics,
                &self.watchers,
                &mut state.plugins,
                world,
                &mut state.txs,
                self.time_resolution,
                max_time,
            );
            let mut listeners = self.watchers.listeners(state.listening.as_mut_slice());
            setup_from_schedule_location(
                &mut state.runtime,
                &mut state.schedule,
                cldctx.plugins,
                &self.watchers,
                &mut listeners,
                &mut cldctx.txs,
                &mut cldctx.txs_out,
            )?;

            let entry = match state.schedule.pop_active() {
                Some(entry) => {
                    state.runtime.stats.events += 1;
                    Some(entry)
                }
                None => schedule_advance(
                    &mut state.schedule,
                    &mut state.runtime,
                    &mut listeners,
                    &mut cldctx,
                ),
            };
            let Some(entry) = entry else {
                let txs_out = cldctx.txs_out;
                return return_exit_reason(cldctx.exit_reason, state, &self.watchers, txs_out);
            };

            let pc = entry.0;
            let mut regs = Regs::new(self.stack_offset);
            let Some(c) = code.get(pc as usize) else {
                return Ok(());
            };
            let opcode = c.opcode();
            let f = TAILCALL_INSTR_FNS[opcode as usize];
            (f)(
                *c,
                code,
                &mut regs,
                pc,
                &mut state.runtime,
                &mut state.schedule,
                &mut listeners,
                &mut cldctx,
            );

            let txs_out = cldctx.txs_out;
            return_exit_reason(cldctx.exit_reason, state, &self.watchers, txs_out)
        }
    }
}

#[inline(always)]
fn return_exit_reason(
    reason: Result<ExitReason, RuntimeError>,
    state: &mut State,
    watch_table: &WatchTable<InstructionPtr>,
    mut txs_out: Vec<RtSignalKey>,
) -> Result<(), RuntimeError> {
    match &reason {
        Ok(ExitReason::Stop) => state.stop(watch_table),
        Ok(ExitReason::Finish) | Err(_) => state.finish(watch_table, &mut txs_out),
    }
    reason.map(|_| ())
}

#[inline(always)]
fn setup_from_schedule_location(
    state: &mut RuntimeState,
    schedule: &mut Schedule,
    plugins: &mut Plugins,
    watch_table: &WatchTable<InstructionPtr>,
    listeners: &mut BytecodeListeners,
    txs: &mut Transactions,
    txs_out: &mut Vec<RtSignalKey>,
) -> Result<(), RuntimeError> {
    match schedule.location {
        ScheduleLocation::BeforeStart => {
            plugins.start(state, watch_table, listeners, schedule, txs, txs_out)
        }
        ScheduleLocation::BetweenTimestep => {
            plugins.begin_timestep(state, watch_table, listeners, schedule, txs, txs_out)
        }
        ScheduleLocation::InTimestep => {}
        ScheduleLocation::Finish => {
            return Err(RuntimeError::RestartFinished);
        }
    }
    schedule.location = ScheduleLocation::InTimestep;
    Ok(())
}

fn value_to_heap_ref(value: u64, size: VectorSize, mode: LogicMode) -> HeapRef {
    let alignment = match mode {
        LogicMode::TwoValue => size.get().next_power_of_two().min(64),
        LogicMode::FourValue => (size.get() * 2).next_power_of_two().min(64),
    } as u64;
    assert_eq!(
        value % alignment,
        0,
        "bit_offset ({value}) is not aligned to {alignment}"
    );
    let bit_offset = value as usize;
    HeapOffset { bit_offset }.to_ref(size)
}

const MNEMONIC_ALIGN: usize = 22;
const EXEC_ITRACE_INDENT: &str = "  ";

fn write_padded_mnemonic(f: &mut fmt::Formatter<'_>, mnemonic: &str) -> fmt::Result {
    write!(f, "{mnemonic:<0$}", MNEMONIC_ALIGN)
}

fn write_register(
    f: &mut fmt::Formatter<'_>,
    regs: &Regs,
    name: &str,
    reg: Reg,
    mode: LogicMode,
) -> fmt::Result {
    match mode {
        LogicMode::TwoValue => write!(f, "{name} = 0x{:x}", regs[reg])?,
        LogicMode::FourValue => {
            let (spc, val) = reg.to_spc_and_val();
            let spc = regs[spc];
            let val = regs[val];
            let bits =
                Bits::from_boxed_slice(vogls_ir::Mode::FourValue, VSIZE_64, [spc, val].into());
            write!(f, "{name} = {bits} (0x{spc:x}, 0x{val:x})")?;
        }
    }

    Ok(())
}

fn write_operands(
    f: &mut fmt::Formatter<'_>,
    regs: &Regs,
    heap: &Heap,
    operands: &[RegInfo],
) -> fmt::Result {
    if operands.is_empty() {
        return Ok(());
    }

    f.write_str(EXEC_ITRACE_INDENT)?;
    for (i, operand) in operands.iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }

        let reg = operand.reg();
        match operand.storage() {
            RegStorage::Register => write_register(f, regs, operand.name(), reg, operand.mode())?,
            RegStorage::Heap => {
                write!(f, "{} = heap[0x{:x}]", operand.name(), regs[reg],)?;
                if let Some(size) = operand.size() {
                    let value = heap.load_bits(
                        HeapOffset {
                            bit_offset: regs[reg] as usize,
                        }
                        .to_ref(size),
                        operand.mode(),
                    );
                    write!(
                        f,
                        ": {}",
                        value.display(&vogls_bits::format::BitsFormatOptions {
                            prefix: true,
                            base: vogls_bits::format::BitsFormatBase::UpperHex,
                            separator: Some('_'),
                            signed: false,
                            align: None,
                            fill: '0',
                            width: vogls_bits::format::BitsFormatWidth::Shrink
                        })
                    )?;
                }
            }
        }
    }
    writeln!(f)
}

#[inline(always)]
fn safe_additional_slots(pc: u64, code: &[Bytecode]) -> &[Bytecode; 16] {
    // @NOTE: We ensured the code buffer is padded with at least 16 elements.
    code.get(pc as usize..)
        .and_then(<[_]>::first_chunk)
        .expect("Should be padded")
}

#[inline(always)]
pub fn encode_bytecode_u64(bce: &mut BytecodeEncoder, v: u64) {
    bce.data.push(Bytecode((v & 0xFFFF_FFFF) as u32));
    bce.data.push(Bytecode((v >> 32) as u32));
}

#[inline(always)]
pub fn decode_bytecode_u64(slots: &[Bytecode]) -> u64 {
    u64::from(slots[0].0) | (u64::from(slots[1].0) << 32)
}

/// Refill the empty active region and take the next event from it. Callers first try
/// [`Schedule::pop_active`] themselves and only call this when the active region is empty.
#[cold]
#[inline(never)]
fn schedule_advance(
    schedule: &mut Schedule,
    state: &mut RuntimeState,
    listeners: &mut BytecodeListeners,
    cldctx: &mut ColdContext<'_>,
) -> Option<InstructionPtr> {
    let max_time = cldctx.max_time;
    let advance = schedule.advance(
        state,
        cldctx.watchers,
        listeners,
        cldctx.plugins,
        cldctx.txs,
        &mut cldctx.txs_out,
        max_time,
    );

    match advance {
        Advance::Region | Advance::Timestep | Advance::Done => {}
        Advance::MaxTime => cldctx.exit_reason = Ok(ExitReason::Stop),
        Advance::TimeOverflow => cldctx.exit_reason = Err(RuntimeError::TimeOverflow),
    }

    if advance.has_no_new_events() {
        return None;
    }

    let next = schedule.pop_active();
    state.stats.events += u64::from(next.is_some());
    next
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_index_roundtrip() {
        const MAX: u64 = (1 << 20) - 1;
        for value in [
            0,
            1,
            MAX - 1,
            MAX,
            MAX + 1,
            u64::from(u32::MAX),
            u64::MAX >> 1,
        ] {
            let index = InlineIndex::<20>::new(value);
            let encoded = index.encode() << 12 | 0xABC;
            let decoded = InlineIndex::<20>::new_shifted(encoded, 12);
            assert_eq!(decoded.is_inline(), value < MAX, "{value}");

            let code = [Bytecode((value >> 32) as u32), Bytecode(value as u32)];
            let mut pc = 0;
            assert_eq!(decoded.get(&mut pc, &code), value);
        }
    }
}
