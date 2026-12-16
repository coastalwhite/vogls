mod builder;
pub mod dyn_format_string;
pub mod evaluation;
mod form;
mod format;
pub mod optimize;
pub mod orders;
pub mod parse;
pub mod time;
pub mod token_range;
mod variable;
pub mod vcd;
pub mod watchers;

use std::num::NonZeroU32;
use std::ops::{BitAnd, BitAndAssign, BitOr, BitOrAssign, BitXor, BitXorAssign, Not};
use std::{cmp, fmt};
pub use vogls_bits as bits;
pub use vogls_bits::{Bits, Mode, VectorSize};

pub use builder::{BasicBlockBuilder, BranchRef, ProcessBuilder};
pub use format::{ContextFormat, DisplayContext, LabelDisplay};
use slotmap::{SlotMap, new_key_type};
use vogls_utils::NonMaxU32;

use self::dyn_format_string::DynFormatString;
use self::time::TimeFormat;
use self::token_range::TokenRange;
pub use self::variable::{VariableKey, VariableMap};
use self::vcd::VcdOutput;

new_key_type! { pub struct ProcessKey; }
new_key_type! { pub struct BasicBlockKey; }
new_key_type! { pub struct SignalKey; }

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct TemporalRegionKey(BasicBlockKey);

impl TemporalRegionKey {
    pub fn from_entry(key: BasicBlockKey) -> Self {
        Self(key)
    }

    pub fn entry(self) -> BasicBlockKey {
        self.0
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Time(pub u64);

/// A condition for which a [`BasicBlockTerminator::Watch`] triggers.
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
pub struct WatchCondition {
    pub signal: SignalKey,
    pub edge: WatchEdge,
    pub offset: u32,
}

#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub enum WatchEdge {
    Any { bit_length: VectorSize },
    Posedge,
    Negedge,
}

impl WatchCondition {
    pub fn to_ord(self) -> impl Ord {
        (self.signal, self.offset, self.edge)
    }

    /// Put conditions in the canonical order.
    pub fn canonicalize(conditions: &mut Vec<Self>) {
        conditions.sort_unstable_by_key(|c| c.to_ord());
        conditions.dedup();
    }

    /// Are conditions in canonical order?
    pub fn is_canonical(conditions: &[Self]) -> bool {
        conditions.windows(2).all(|w| w[0].to_ord() < w[1].to_ord())
    }

    pub fn entire_signal(gl: &GlobalContext, signal: SignalKey) -> Self {
        Self {
            signal,
            edge: WatchEdge::Any {
                bit_length: gl.signals[signal].size,
            },
            offset: 0,
        }
    }

    /// This same watch, once its signal has been fused into `part_select` of `to`.
    ///
    /// The edge and the width carry over untouched -- a rename does not change which transition of
    /// which bits the process is waiting for -- and only the offset moves, to where those bits now
    /// sit within the signal they were folded into.
    pub fn fused_into(self, to: SignalKey, part_select: Option<SignalSlice>) -> Self {
        Self {
            signal: to,
            edge: self.edge,
            offset: self.offset + part_select.map_or(0, |p| p.lsb()),
        }
    }

    pub fn is_poked_t0(self, gl: &GlobalContext) -> bool {
        matches!(self.edge, WatchEdge::Any { .. })
            && gl.signals[self.signal].flags.contains(SignalFlags::POKE_T0)
    }

    pub fn slice(self) -> SignalSlice {
        SignalSlice::from_width(self.offset, self.bit_length()).expect("Invalid slice")
    }

    pub fn bit_length(self) -> VectorSize {
        self.edge.bit_length()
    }
}

impl WatchEdge {
    /// Does this watch ask for one direction of transition, rather than any change?
    #[inline(always)]
    pub fn is_directed(self) -> bool {
        matches!(self, WatchEdge::Posedge | WatchEdge::Negedge)
    }

    #[inline(always)]
    pub fn bit_length(self) -> VectorSize {
        match self {
            WatchEdge::Any { bit_length } => bit_length,
            WatchEdge::Posedge | WatchEdge::Negedge => SCALAR_VSIZE,
        }
    }
}

#[derive(Debug, Clone)]
pub enum BasicBlockTerminator {
    Wait(TemporalRegionKey, Time),
    VariableWait(TemporalRegionKey, VariableKey),
    WaitRegion(TemporalRegionKey, u8),
    /// The conditions are canonical. See [`WatchCondition::canonicalize`].
    Watch(TemporalRegionKey, Vec<WatchCondition>),

    /// (target, block arguments)
    Jump(BasicBlockKey, Box<[VariableKey]>),
    /// (condition, if_true, if_true block arguments, if_false, if_false block arguments)
    Branch(
        VariableKey,
        BasicBlockKey,
        Box<[VariableKey]>,
        BasicBlockKey,
        Box<[VariableKey]>,
    ),
    Halt,
}

#[derive(Debug, Clone)]
pub struct BasicBlock {
    pub instrs: Vec<Instruction>,
    pub region: TemporalRegionKey,
    pub terminator: BasicBlockTerminator,
    /// The parameters of this basic block. Every non-temporal jump to this basic block passes one
    /// variable per parameter, which [`Instruction::BlockArg`] reads. The entry of a temporal
    /// region has no parameters.
    pub args: Box<[(VectorSize, LogicMode)]>,
}
impl BasicBlock {
    /// A basic block without instructions or parameters that halts.
    pub fn empty(region: TemporalRegionKey) -> Self {
        Self {
            instrs: Vec::new(),
            region,
            terminator: BasicBlockTerminator::Halt,
            args: Box::default(),
        }
    }

    /// The number of instructions that are not [`Instruction::BlockArg`], plus the terminator.
    pub fn num_non_block_arg_instructions(&self) -> u64 {
        let block_args = self
            .instrs
            .iter()
            .filter(|i| matches!(i, Instruction::BlockArg(..)))
            .count();
        (self.instrs.len() - block_args + 1) as u64
    }

    pub fn map_temporal_bbs(&mut self, mut f: impl FnMut(BasicBlockKey) -> BasicBlockKey) {
        self.region = TemporalRegionKey(f(self.region.entry()));
        self.terminator.map_temporal_bb(f);
    }
    pub fn map_non_temporal_bbs(&mut self, f: impl FnMut(BasicBlockKey) -> BasicBlockKey) {
        self.terminator.map_non_temporal_bb(f);
    }

    pub fn map_vars(&mut self, mut f: impl FnMut(VariableKey) -> VariableKey) {
        for i in &mut self.instrs {
            i.map_vars(&mut f);
        }
        self.terminator.map_vars(f);
    }

    pub fn for_each_var(&self, mut f: impl FnMut(VariableKey)) {
        for i in &self.instrs {
            i.for_each_var(&mut f);
        }
        self.terminator.for_each_var_src(f);
    }

    pub fn try_for_each_dst_var<E>(
        &self,
        mut f: impl FnMut(VariableKey) -> Result<(), E>,
    ) -> Result<(), E> {
        for i in &self.instrs {
            f(i.get_destination_variable())?;
        }
        Ok(())
    }

    pub fn for_each_dst_var(&self, mut f: impl FnMut(VariableKey)) {
        for i in &self.instrs {
            f(i.get_destination_variable());
        }
    }

    pub fn map_signals(&mut self, mut f: impl FnMut(SignalKey) -> SignalKey) {
        for i in &mut self.instrs {
            i.map_signals(&mut f);
        }
        self.terminator.map_signal(f);
    }
}

impl BasicBlockTerminator {
    pub fn for_each_temporal_bb(&self, mut f: impl FnMut(BasicBlockKey)) {
        match self {
            Self::Wait(bb, ..)
            | Self::VariableWait(bb, ..)
            | Self::WaitRegion(bb, ..)
            | Self::Watch(bb, ..) => f(bb.entry()),

            Self::Jump(bb, _) => {
                f(*bb);
            }
            Self::Branch(_, true_bb, _, false_bb, _) => {
                f(*true_bb);
                f(*false_bb);
            }
            Self::Halt => {}
        }
    }
    pub fn for_each_non_temporal_bb(&self, mut f: impl FnMut(BasicBlockKey)) {
        match self {
            Self::Wait(..) | Self::VariableWait(..) | Self::WaitRegion(..) | Self::Watch(..) => {}

            Self::Jump(bb, _) => {
                f(*bb);
            }
            Self::Branch(_, true_bb, _, false_bb, _) => {
                f(*true_bb);
                f(*false_bb);
            }
            Self::Halt => {}
        }
    }

    /// Call `f` for every non-temporal target and the block arguments passed to it.
    pub fn for_each_block_call<'a>(&'a self, mut f: impl FnMut(BasicBlockKey, &'a [VariableKey])) {
        match self {
            Self::Wait(..) | Self::VariableWait(..) | Self::WaitRegion(..) | Self::Watch(..) => {}
            Self::Jump(bb, args) => f(*bb, args),
            Self::Branch(_, true_bb, true_args, false_bb, false_args) => {
                f(*true_bb, true_args);
                f(*false_bb, false_args);
            }
            Self::Halt => {}
        }
    }

    /// Call `f` for every variable operand, including the block arguments.
    pub fn for_each_var_src(&self, mut f: impl FnMut(VariableKey)) {
        match self {
            Self::VariableWait(_, v) => f(*v),
            Self::Jump(_, args) => args.iter().copied().for_each(f),
            Self::Branch(v, _, true_args, _, false_args) => {
                f(*v);
                true_args.iter().copied().for_each(&mut f);
                false_args.iter().copied().for_each(f);
            }
            Self::Wait(..) | Self::WaitRegion(..) | Self::Watch(..) | Self::Halt => {}
        }
    }

    /// Map every variable operand, including the block arguments.
    fn map_vars(&mut self, mut f: impl FnMut(VariableKey) -> VariableKey) {
        match self {
            Self::VariableWait(_, v) => *v = f(*v),
            Self::Jump(_, args) => args.iter_mut().for_each(|v| *v = f(*v)),
            Self::Branch(v, _, true_args, _, false_args) => {
                *v = f(*v);
                true_args.iter_mut().for_each(|v| *v = f(*v));
                false_args.iter_mut().for_each(|v| *v = f(*v));
            }
            Self::Wait(..) | Self::WaitRegion(..) | Self::Watch(..) | Self::Halt => {}
        }
    }

    pub fn map_temporal_bb(&mut self, mut f: impl FnMut(BasicBlockKey) -> BasicBlockKey) {
        match self {
            BasicBlockTerminator::Wait(tr, _)
            | BasicBlockTerminator::VariableWait(tr, _)
            | BasicBlockTerminator::WaitRegion(tr, _)
            | BasicBlockTerminator::Watch(tr, _) => {
                tr.0 = f(tr.0);
            }

            BasicBlockTerminator::Jump(bb, _) => {
                *bb = f(*bb);
            }
            BasicBlockTerminator::Branch(_, bb1, _, bb2, _) => {
                *bb1 = f(*bb1);
                *bb2 = f(*bb2);
            }
            BasicBlockTerminator::Halt => {}
        }
    }
    pub fn map_non_temporal_bb(&mut self, mut f: impl FnMut(BasicBlockKey) -> BasicBlockKey) {
        match self {
            BasicBlockTerminator::Wait(..)
            | BasicBlockTerminator::VariableWait(..)
            | BasicBlockTerminator::WaitRegion(..)
            | BasicBlockTerminator::Watch(..) => {}

            BasicBlockTerminator::Jump(bb, _) => {
                *bb = f(*bb);
            }
            BasicBlockTerminator::Branch(_, bb1, _, bb2, _) => {
                *bb1 = f(*bb1);
                *bb2 = f(*bb2);
            }
            BasicBlockTerminator::Halt => {}
        }
    }

    pub fn for_each_signal(&self, mut f: impl FnMut(SignalKey)) {
        match self {
            Self::Branch(..)
            | Self::VariableWait(..)
            | Self::Wait(..)
            | Self::WaitRegion(..)
            | Self::Jump(..)
            | Self::Halt => {}
            Self::Watch(_, signals) => signals.iter().copied().for_each(|c| f(c.signal)),
        }
    }
    pub fn map_signal(&mut self, mut f: impl FnMut(SignalKey) -> SignalKey) {
        match self {
            Self::Branch(..)
            | Self::Wait(..)
            | Self::VariableWait(..)
            | Self::WaitRegion(..)
            | Self::Jump(..)
            | Self::Halt => {}
            Self::Watch(_, conditions) => {
                conditions.iter_mut().for_each(|c| c.signal = f(c.signal));
                WatchCondition::canonicalize(conditions);
            }
        }
    }

    pub fn is_temporal(&self) -> bool {
        matches!(
            self,
            Self::Wait(..) | Self::VariableWait(..) | Self::WaitRegion(..) | Self::Watch(..)
        )
    }
}

#[derive(Clone, Copy)]
pub struct SignalFlags(u8);

impl SignalFlags {
    pub const ALL: Self = Self(0b0111u8);
    pub const EMPTY: Self = Self(0b0000u8);

    pub const EXT_DRIVE: Self = Self(0b0001u8);
    pub const EXT_PROBE: Self = Self(0b0010u8);

    /// Poke standing watchers at the start of the simulation, and count the start of the
    /// simulation as the last update of the signal. Only watchers of any change are poked (see
    /// [`WatchCondition::is_poked_t0`]).
    pub const POKE_T0: Self = Self(0b0100u8);

    pub fn contains(self, rhs: Self) -> bool {
        self.0 & rhs.0 == rhs.0
    }

    pub fn set(&mut self, flags: SignalFlags, do_set: bool) {
        if do_set {
            *self |= flags;
        } else {
            *self &= !flags;
        }
    }
}

impl Not for SignalFlags {
    type Output = Self;
    fn not(self) -> Self::Output {
        self ^ Self::ALL
    }
}

impl BitOr<Self> for SignalFlags {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}
impl BitOrAssign<Self> for SignalFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}
impl BitAnd<Self> for SignalFlags {
    type Output = Self;
    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}
impl BitAndAssign<Self> for SignalFlags {
    fn bitand_assign(&mut self, rhs: Self) {
        self.0 &= rhs.0;
    }
}
impl BitXor<Self> for SignalFlags {
    type Output = Self;
    fn bitxor(self, rhs: Self) -> Self::Output {
        Self(self.0 ^ rhs.0)
    }
}
impl BitXorAssign<Self> for SignalFlags {
    fn bitxor_assign(&mut self, rhs: Self) {
        self.0 ^= rhs.0;
    }
}

impl fmt::Debug for SignalFlags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignalFlags")
            .field("drive", &self.contains(Self::EXT_DRIVE))
            .field("probe", &self.contains(Self::EXT_PROBE))
            .field("poke_t0", &self.contains(Self::POKE_T0))
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct Signal {
    pub name: String,
    pub size: VectorSize,
    pub initialize: Option<Bits>,
    pub mode: LogicMode,
    pub flags: SignalFlags,
    pub origin: TokenRange,
}

pub const SCALAR_VSIZE: VectorSize = NonZeroU32::new(1).unwrap();
pub const VSIZE_8: VectorSize = NonZeroU32::new(8).unwrap();
pub const VSIZE_16: VectorSize = NonZeroU32::new(16).unwrap();
pub const VSIZE_32: VectorSize = NonZeroU32::new(32).unwrap();
pub const VSIZE_64: VectorSize = NonZeroU32::new(64).unwrap();

pub const INTEGER_VSIZE: VectorSize = VSIZE_32;
pub const TIME_VSIZE: VectorSize = VSIZE_64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RandomKind {
    Uniform,
    Normal,
    Exponential,
    Poisson,
    ChiSquare,
    T,
    Erlang,
}

#[derive(Debug, Clone)]
pub enum IntrinsicOp {
    Time,
    Finish,
    /// Random returns a 64-bit number containing (new_seed, result) packed as two 32-bit numbers.
    Random(RandomKind),
    Display(Box<DynFormatString>),
    Assert(Box<DynFormatString>),
    VcdOpenFile(String),
    VcdAppendModule(VcdOutput),
    VcdPause,
    VcdResume,

    SetTimeFormat(TimeFormat),

    TestPlusargs,

    /// This is a no-op instruction that prevents optimization through it.
    BlackBox,

    ReadMem(Box<ReadMem>),
}

impl IntrinsicOp {
    /// Calls `f` for every signal that the intrinsic writes directly, i.e. not through its
    /// destination variable.
    pub fn for_each_write_signal(&self, mut f: impl FnMut(SignalKey)) {
        match self {
            Self::Time
            | Self::Finish
            | Self::Random(_)
            | Self::Display(_)
            | Self::Assert(_)
            | Self::VcdOpenFile(_)
            | Self::VcdAppendModule(_)
            | Self::VcdPause
            | Self::VcdResume
            | Self::SetTimeFormat(_)
            | Self::TestPlusargs
            | Self::BlackBox => {}
            Self::ReadMem(read_mem) => f(read_mem.signal),
        }
    }

    /// Calls `f` for every signal that the intrinsic reads directly, i.e. not through its source
    /// variables. A signal may be passed more than once.
    pub fn for_each_read_signal(&self, mut f: impl FnMut(SignalKey)) {
        match self {
            Self::Time
            | Self::Finish
            | Self::Random(_)
            | Self::Display(_)
            | Self::Assert(_)
            | Self::VcdOpenFile(_)
            | Self::VcdPause
            | Self::VcdResume
            | Self::SetTimeFormat(_)
            | Self::BlackBox
            | Self::TestPlusargs
            | Self::ReadMem(_) => {}
            Self::VcdAppendModule(module) => {
                for variable in module.table.values() {
                    match &variable.value {
                        vcd::VcdValue::Signal(signal, _) => f(*signal),
                        vcd::VcdValue::Constant(_) => {}
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum ReadMemVariant {
    Binary,
    Hexadecimal,
}

#[derive(Debug, Clone)]
pub struct ReadMem {
    pub path: String,
    pub signal: SignalKey,
    pub offset: u32,
    pub limit: u32,
    pub stride: VectorSize,
    pub variant: ReadMemVariant,

    pub base_address: i64,
    pub start_address: Option<i64>,
    pub finish_address: Option<i64>,
}

impl ReadMemVariant {
    pub fn task_name(self) -> &'static str {
        match self {
            Self::Binary => "$readmemb",
            Self::Hexadecimal => "$readmemh",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnaryOp {
    /// Bitwise inversion.
    ///
    /// ```text
    /// ~ | x  z  1  0
    /// --+-----------
    ///   | x  x  0  1
    /// ```
    Not,

    /// OR bits into a single bit.
    ///
    /// The value is decided by the following questions, in order:
    /// 1. If any bit is `1`,        -> result is `1`.
    /// 2. If any bit is `x` or `z`, -> result is `x`.
    /// 3. Otherwise,                -> result is `0`.
    ReduceOr,

    /// AND bits into a single bit.
    ///
    /// The value is decided by the following questions, in order:
    /// 1. If any bit is `0`,        -> result is `0`.
    /// 2. If any bit is `x` or `z`, -> result is `x`.
    /// 3. Otherwise,                -> result is `0`.
    ReduceAnd,

    /// XOR bits into a single bit.
    ///
    /// The value is decided by the following questions, in order:
    /// 1. If any bit is `x` or `z`,          -> result is `x`.
    /// 2. If the number of `1` bits is even, -> result is `0`.
    /// 3. Otherwise,                         -> result is `1`.
    ReduceXor,

    /// Number of consecutive `0` bits starting at the most-significant bit.
    ///
    /// Always outputs a 32-bit number.
    LeadingZeros,

    /// Identity, but input variable is two-valued and output variable is four-valued.
    TvToFv,

    /// Turn all four-valued bits into `0`.
    ///
    /// ```text
    ///   | x  z  1  0
    /// --+-----------
    ///   | 0  0  0  1
    /// ```
    FvToTv,

    // Operations on reals (i.e. f64s)
    RealToLogical,
    RealToU64,
    RealToI64,
    RealFromSignedDecimal,
    RealFromUnsignedDecimal,
    RealNeg,
    RealTruncate,
    RealLn,
    RealLog10,
    RealExp,
    RealSqrt,
    RealFloor,
    RealCeil,
    RealSin,
    RealCos,
    RealTan,
    RealASin,
    RealACos,
    RealATan,
    RealSinH,
    RealCosH,
    RealTanH,
    RealASinH,
    RealACosH,
    RealATanH,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResizeOp {
    /// Extract the least-significant bits from the source.
    Truncate,
    /// Extend the source with `0` bits.
    ZeroExtend,
    /// Extend the source with the most-significant bit.
    SignExtend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BinaryOp {
    /// A bitwise-and operator.
    ///
    /// Takes two operands of equal size and outputs equal size.
    ///
    /// Results are calculated according to the following truth-table.
    ///
    /// ```text
    /// & | x  z  1  0
    /// --+-----------
    /// x | x  x  x  0
    /// z | x  x  x  0
    /// 1 | x  x  1  0
    /// 0 | 0  0  0  0
    /// ```
    And,

    /// A bitwise-or operator.
    ///
    /// Takes two operands of equal size and outputs equal size.
    ///
    /// Results are calculated according to the following truth-table.
    ///
    /// ```text
    /// | | x  z  1  0
    /// --+-----------
    /// x | x  x  1  x
    /// z | x  x  1  x
    /// 1 | 1  1  1  1
    /// 0 | x  x  1  0
    /// ```
    Or,

    /// A bitwise exclusive-or operator.
    ///
    /// Takes two operands of equal size and outputs equal size.
    ///
    /// Results are calculated according to the following truth-table.
    ///
    /// ```text
    /// ^ | x  z  1  0
    /// --+-----------
    /// x | x  x  x  x
    /// z | x  x  x  x
    /// 1 | x  x  0  1
    /// 0 | x  x  1  0
    /// ```
    Xor,

    /// Wrapping arithmetic addition operator.
    ///
    /// Takes two operands of equal size and outputs equal size.
    ///
    /// If either operands contains an unknown `x` or high-impedance `z` bit, the result is all
    /// unknown bits.
    Add,
    /// Wrapping arithmetic subtraction operator.
    ///
    /// Takes two operands of equal size and outputs equal size.
    ///
    /// If either operands contains an unknown `x` or high-impedance `z` bit, the result is all
    /// unknown bits.
    Sub,
    /// Wrapping arithmetic power operator.
    ///
    /// Takes two operands of equal size and outputs equal size.
    ///
    /// If either operands contains an unknown `x` or high-impedance `z` bit, the result is all
    /// unknown bits.
    Power,
    /// Wrapping arithmetic multiplication operator.
    ///
    /// Takes two operands of equal size and outputs equal size.
    ///
    /// If either operands contains an unknown `x` or high-impedance `z` bit, the result is all
    /// unknown bits.
    Multiply,
    /// Wrapping arithmetic division operator.
    ///
    /// Takes two operands of equal size and outputs equal size.
    ///
    /// If either operands contains an unknown `x` or high-impedance `z` bit, the result is all
    /// unknown bits.
    ///
    /// Division by zero equals X.
    DivideX,
    /// Wrapping arithmetic division operator.
    ///
    /// Takes two operands of equal size and outputs equal size.
    ///
    /// If either operands contains an unknown `x` or high-impedance `z` bit, the result is all
    /// unknown bits.
    ///
    /// Division by zero equals 0.
    Divide0,
    /// Wrapping arithmetic modulus operator.
    ///
    /// Takes two operands of equal size and outputs equal size.
    ///
    /// If either operands contains an unknown `x` or high-impedance `z` bit, the result is all
    /// unknown bits.
    ///
    /// Modulus by zero equals X.
    ModulusX,
    /// Wrapping arithmetic modulus operator.
    ///
    /// Takes two operands of equal size and outputs equal size.
    ///
    /// If either operands contains an unknown `x` or high-impedance `z` bit, the result is all
    /// unknown bits.
    ///
    /// Modulus by zero equals 0.
    Modulus0,

    /// Unsigned relational less-than equals operator.
    ///
    /// Takes two operands of equal size and outputs a single bit.
    ///
    /// If either operands contains an unknown `x` or high-impedance `z` bit, the result is all
    /// unknown bits.
    UnsignedLessEqual,

    LogicalShiftLeft,
    LogicalShiftRight,
    ArithmeticShiftRight,
    Concat,

    /// Copy X from rhs into lhs
    CopyX,
    /// Copy Z from rhs into lhs
    CopyZ,

    /// Resolution of two equal-strength drivers of a `wire`.
    /// Per IEEE Std 1364-2005 table 7-2,
    ///
    /// ```text
    ///   | x  z  1  0
    /// --+-----------
    /// x | x  x  x  x
    /// z | x  z  1  0
    /// 1 | x  1  1  x
    /// 0 | x  0  x  0
    /// ```
    ResolveWire,
    /// Resolution of two equal-strength drivers of a `wand`.
    /// Per IEEE Std 1364-2005 table 4-3,
    ///
    /// ```text
    ///   | x  z  1  0
    /// --+-----------
    /// x | x  x  x  0
    /// z | x  z  1  0
    /// 1 | x  1  1  0
    /// 0 | 0  0  0  0
    /// ````
    ResolveWand,
    /// Resolution of two equal-strength drivers of a `wor`.
    /// Per IEEE Std 1364-2005 table 4-4,
    ///
    /// ```text
    ///   | x  z  1  0
    /// --+-----------
    /// x | x  x  1  x
    /// z | x  z  1  0
    /// 1 | 1  1  1  1
    /// 0 | x  0  1  0
    /// ```
    ResolveWor,

    /// Minimum of lhs and rhs
    Min,
    /// Maximum of lhs and rhs
    Max,

    /// Exact bitpattern equality
    CaseEquality,
    /// Negedge edge
    Negedge,

    /// ANDNOT(a, b) = AND(a, NOT(b))
    AndNot,
    /// ORNOT(a, b) = OR(a, NOT(b))
    OrNot,
    /// XNOR(a, b) = XOR(a, NOT(b)) = NOT(XOR(a, b))
    Xnor,

    // Operations on reals (i.e. f64s)
    RealAdd,
    RealSub,
    RealMul,
    RealDiv,
    RealPow,
    RealEq,
    RealNe,
    RealLt,
    RealLeq,
    RealGt,
    RealGeq,
    RealATan2,
    RealHypot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BinaryImmOp {
    And,
    Or,
    Xor,

    Add,
    /// Operand - Imm
    Sub,
    /// Operand ** Imm
    Power,
    Multiply,
    /// Operand / Imm
    ///
    /// Division by zero equals 0.
    Divide,
    /// Operand % Imm
    ///
    /// Division by zero equals 0.
    Modulus,

    /// Imm - Operand
    RevSub,
    /// Imm ** Operand
    RevPower,
    /// Imm / Operand
    ///
    /// Division by zero equals X.
    RevDivideX,
    /// Imm / Operand
    ///
    /// Division by zero equals 0.
    RevDivide0,
    /// Imm % Operand
    ///
    /// Division by zero equals X
    RevModulusX,
    /// Imm % Operand
    ///
    /// Division by zero equals 0
    RevModulus0,

    /// Operand <= Imm
    UnsignedLessEqual,
    /// Imm <= Operand
    UnsignedGreaterEqual,

    /// { Operand, Imm }
    ConcatRight,
    /// { Imm, Operand }
    ConcatLeft,

    /// The unsigned minimum.
    Min,
    /// The unsigned maximum.
    Max,

    /// Exact equality per bit.
    ///
    /// Output is always two-valued.
    ///
    /// ```text
    ///   | x  z  1  0
    /// --+-----------
    /// x | 1  0  0  0
    /// z | 0  1  0  0
    /// 1 | 0  0  1  0
    /// 0 | 0  0  0  1
    /// ```
    BitwiseCaseEquality,

    /// Exact reduced equality.
    ///
    /// Output is always two-valued.
    CaseEquality,

    /// Exact reduced inequality.
    ///
    /// Output is always two-valued.
    CaseInequality,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShiftImmOp {
    /// Operand << Imm
    LogicalShiftLeft,
    /// Operand >> Imm
    LogicalShiftRight,
    /// Operand >>> Imm
    ArithmeticShiftRight,
}

/// A Verilog scheduling region of a time step.
///
/// The number is the one used by [`BasicBlockTerminator::WaitRegion`]: `Active` is the active
/// event queue itself and the others are 1-based indices into the runtime's region queues.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Region {
    Active = 0,
    Inactive = 1,
    NonBlocking = 2,
    Monitor = 3,
}

impl Region {
    pub const ALL: [Self; 4] = [
        Self::Active,
        Self::Inactive,
        Self::NonBlocking,
        Self::Monitor,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Inactive => "inactive",
            Self::NonBlocking => "nba",
            Self::Monitor => "monitor",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.name() == name)
    }

    /// Whether a [`Instruction::ScheduleDrive`] may target this region. Writes into the active
    /// region are plain [`Instruction::Drive`]s, and the monitor region is read-only.
    pub fn accepts_scheduled_drives(self) -> bool {
        matches!(self, Self::Inactive | Self::NonBlocking)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Offset {
    /// A constant offset.
    Constant(u32),
    /// A signed 32-bit offset variable.
    Variable(VariableKey),
}
impl Offset {
    #[must_use]
    fn map_var(self, f: impl FnOnce(VariableKey) -> VariableKey) -> Self {
        match self {
            Self::Constant(o) => Self::Constant(o),
            Self::Variable(v) => Self::Variable(f(v)),
        }
    }

    fn foreach_var(self, f: impl FnOnce(VariableKey)) {
        if let Self::Variable(v) = self {
            f(v);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SignalBounds {
    /// Probe or drive is a constant lower and upper bound.
    Constant(SignalSlice),

    /// Probe or drive is bounded by a variable lower bound and a constant width.
    ///
    /// `bounds = offset .. offset + bit_length`
    Variable {
        offset: VariableKey,
        bit_length: VectorSize,
    },
}
impl SignalBounds {
    #[must_use]
    fn map_var(self, mut f: impl FnMut(VariableKey) -> VariableKey) -> Self {
        match self {
            Self::Constant(s) => Self::Constant(s),
            Self::Variable { offset, bit_length } => Self::Variable {
                offset: f(offset),
                bit_length,
            },
        }
    }

    /// Bounds that cover a whole signal of `signal_size` bits.
    pub fn whole(signal_size: VectorSize) -> Self {
        Self::Constant(SignalSlice::with_end(signal_size))
    }

    fn foreach_var(self, mut f: impl FnMut(VariableKey)) {
        if let Self::Variable {
            offset,
            bit_length: _,
        } = self
        {
            f(offset);
        }
    }
}

#[derive(Debug, Clone)]
pub enum Instruction {
    /// Load an immediate into a variable.
    Constant(VariableKey, Bits),

    Unary(VariableKey, UnaryOp, VariableKey),
    Resize(VariableKey, ResizeOp, VariableKey),
    Binary(VariableKey, BinaryOp, VariableKey, VariableKey),
    BinaryImm(VariableKey, BinaryImmOp, VariableKey, Bits),

    /// Slice the `src` starting at the `offset` to the size of `dst`.  
    ///
    /// Any out-of-bounds bits are filled with `x` (as opposed to [`Instruction::SliceImm`] which
    /// fills with `0`). If the `offset` contains `x` or `z`, the output is full `x`.
    ///
    /// The `offset` variable is a signed 32-bit integer, so the slice may start before `src`.
    ///
    /// (dst, src, offset)
    Slice(VariableKey, VariableKey, VariableKey),

    /// Slice the `src` starting at the `offset` to the size of `dst`.  
    ///
    /// Any out-of-bounds bits are filled with `0` (as opposed to [`Instruction::Slice`] which
    /// fills with `x`).
    ///
    /// (dst, src, offset)
    SliceImm(VariableKey, VariableKey, u32),
    ShiftImm(VariableKey, ShiftImmOp, VariableKey, u32),

    /// Select between a truthy and falsy value depending on a condition.
    ///
    /// The `kind` describes the behavior when the `condition` contains a `x` or `z`.
    ///
    /// (dst, condition, truthy, falsy, kind)
    Select(
        VariableKey,
        VariableKey,
        VariableKey,
        VariableKey,
        SelectMerge,
    ),

    /// Select between a variable and an immediate depending on a condition.
    ///
    /// (dst, condition, src, imm, arm, kind)
    SelectImm(
        VariableKey,
        VariableKey,
        VariableKey,
        Bits,
        SelectImmArm,
        SelectMerge,
    ),

    Intrinsic(VariableKey, Box<IntrinsicOp>, Box<[VariableKey]>),
    /// Store the 64-bit simulation time when a signal was last updated.
    LastUpdateTime(VariableKey, SignalKey),
    /// Probe the size of `dst` bits of a signal starting at the `offset`.
    ///
    /// With an [`Offset::Variable`], the offset is a signed 32-bit integer, so the probe may
    /// start before the signal. Bits outside of the signal or outside of the `bounds` read as
    /// `x`. If the offset contains `x` or `z`, the output is full `x`. `dst` is four-valued.
    ///
    /// (dst, signal, offset, bounds)
    Probe(VariableKey, SignalKey, Offset, SignalBounds),

    /// Drive `src` into a signal starting at the `offset`, poking it if the value is different than
    /// before. `dst` receives the mask of the bits that changed.
    ///
    /// (dst, signal, src, offset, bounds)
    Drive(VariableKey, SignalKey, VariableKey, Offset, SignalBounds),

    /// Schedule a write of `src` into a signal starting at the `offset`, to be applied when the
    /// scheduler enters `region`, like a non-blocking assignment. The signal is not changed by
    /// this instruction, so a probe after it still reads the old value.
    ///
    /// The `src`, `offset` and `bounds` are evaluated when the instruction executes and follow
    /// the [`Instruction::Drive`] rules: bits outside of the bounds or the signal are not
    /// written, and an `x` or `z` offset writes nothing. `dst` is the mask of the bits of `src`
    /// that differ from what was last scheduled for the signal, as for [`Instruction::Drive`].
    ///
    /// (dst, signal, src, offset, bounds, region)
    ScheduleDrive(
        VariableKey,
        SignalKey,
        VariableKey,
        Offset,
        SignalBounds,
        Region,
    ),

    /// Read the block argument at an index of the parameters of the basic block it is in.
    ///
    /// (dst, index)
    BlockArg(VariableKey, u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SelectMerge {
    /// The result is calculated as follows:
    /// - `condition == 0` then `dst = falsy`
    /// - `condition == 1` then `dst = truthy`
    /// - `condition in {x, z}`, `truthy == falsy` and `truthy in {0, 1}` then `dst = truthy`
    /// - otherwise `dst = x`.
    Merge,

    /// The result is calculated as follows:
    /// - `condition in {0, x, z}` then `dst = falsy`
    /// - `condition == 1` then `dst = truthy`
    FalseOnSpecial,
}

impl SelectMerge {
    pub fn evaluate(self, cond: &Bits, truthy: &Bits, falsy: &Bits) -> Bits {
        if cond.eq_one() {
            truthy.clone()
        } else if cond.eq_zero() || matches!(self, Self::FalseOnSpecial) {
            falsy.clone()
        } else {
            Bits::merge(truthy, falsy)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SelectImmArm {
    Truthy,
    Falsy,
}

impl SelectImmArm {
    /// The arm when the condition is inverted.
    #[must_use]
    pub fn flip(self) -> Self {
        match self {
            Self::Truthy => Self::Falsy,
            Self::Falsy => Self::Truthy,
        }
    }

    /// Order the `src` and `imm` operands as `(truthy, falsy)`.
    pub fn arms<T>(self, src: T, imm: T) -> (T, T) {
        match self {
            Self::Truthy => (imm, src),
            Self::Falsy => (src, imm),
        }
    }
}

impl Instruction {
    pub fn copy(vars: &VariableMap, dst: VariableKey, src: VariableKey) -> Self {
        assert_eq!(vars.size(dst), vars.size(src));
        use LogicMode as M;
        match (dst.mode(), src.mode()) {
            (M::TwoValue, M::FourValue) => Instruction::Unary(dst, UnaryOp::FvToTv, src),
            (M::FourValue, M::TwoValue) => Instruction::Unary(dst, UnaryOp::TvToFv, src),
            (M::TwoValue, M::TwoValue) | (M::FourValue, M::FourValue) => {
                Instruction::Resize(dst, ResizeOp::Truncate, src)
            }
        }
    }

    pub fn get_destination_variable(&self) -> VariableKey {
        match self {
            Self::Constant(dst, _)
            | Self::Unary(dst, _, _)
            | Self::Resize(dst, _, _)
            | Self::Binary(dst, _, _, _)
            | Self::BinaryImm(dst, _, _, _)
            | Self::Slice(dst, _, _)
            | Self::SliceImm(dst, _, _)
            | Self::ShiftImm(dst, _, _, _)
            | Self::Select(dst, _, _, _, _)
            | Self::SelectImm(dst, ..)
            | Self::BlockArg(dst, _)
            | Self::LastUpdateTime(dst, _)
            | Self::Probe(dst, ..)
            | Self::Intrinsic(dst, _, _)
            | Self::Drive(dst, ..)
            | Self::ScheduleDrive(dst, ..) => *dst,
        }
    }

    pub fn get_destination_variable_mut(&mut self) -> Option<&mut VariableKey> {
        match self {
            Self::Constant(dst, _)
            | Self::Unary(dst, _, _)
            | Self::Resize(dst, _, _)
            | Self::Binary(dst, _, _, _)
            | Self::BinaryImm(dst, _, _, _)
            | Self::Slice(dst, _, _)
            | Self::SliceImm(dst, _, _)
            | Self::ShiftImm(dst, _, _, _)
            | Self::Select(dst, _, _, _, _)
            | Self::SelectImm(dst, ..)
            | Self::BlockArg(dst, _)
            | Self::LastUpdateTime(dst, _)
            | Self::Probe(dst, ..)
            | Self::Intrinsic(dst, _, _)
            | Self::Drive(dst, ..)
            | Self::ScheduleDrive(dst, ..) => Some(dst),
        }
    }

    pub fn has_side_effects_on_call(&self) -> bool {
        match self {
            Self::Constant(..)
            | Self::Unary(..)
            | Self::Resize(..)
            | Self::Binary(..)
            | Self::BinaryImm(..)
            | Self::Slice(_, _, _)
            | Self::SliceImm(_, _, _)
            | Self::ShiftImm(_, _, _, _)
            | Self::Select(..)
            | Self::SelectImm(..)
            | Self::BlockArg(..)
            | Self::LastUpdateTime(..)
            | Self::Probe(..) => false,
            Self::Drive(..) | Self::ScheduleDrive(..) | Self::Intrinsic(..) => true,
        }
    }

    fn map_vars(&mut self, mut f: impl FnMut(VariableKey) -> VariableKey) {
        match self {
            Self::Unary(dst, _, src)
            | Self::Resize(dst, _, src)
            | Self::BinaryImm(dst, _, src, _)
            | Self::SliceImm(dst, src, _)
            | Self::ShiftImm(dst, _, src, _) => {
                *dst = f(*dst);
                *src = f(*src);
            }
            Self::Probe(dst, _, offset, bounds) => {
                *dst = f(*dst);
                *offset = offset.map_var(&mut f);
                *bounds = bounds.map_var(&mut f);
            }
            Self::Binary(dst, _, src1, src2) | Self::Slice(dst, src1, src2) => {
                *dst = f(*dst);
                *src1 = f(*src1);
                *src2 = f(*src2);
            }
            Self::Intrinsic(dst, _, srcs) => {
                *dst = f(*dst);
                for s in srcs {
                    *s = f(*s);
                }
            }
            Self::Drive(dst, _, src, offset, bounds)
            | Self::ScheduleDrive(dst, _, src, offset, bounds, _) => {
                *dst = f(*dst);
                *src = f(*src);
                *offset = offset.map_var(&mut f);
                *bounds = bounds.map_var(&mut f);
            }
            Self::Select(dst, cond, truthy, falsy, _) => {
                *dst = f(*dst);
                *cond = f(*cond);
                *truthy = f(*truthy);
                *falsy = f(*falsy);
            }
            Self::SelectImm(dst, cond, src, _, _, _) => {
                *dst = f(*dst);
                *cond = f(*cond);
                *src = f(*src);
            }
            Self::Constant(dst, _) | Self::LastUpdateTime(dst, _) | Self::BlockArg(dst, _) => {
                *dst = f(*dst);
            }
        }
    }
    fn for_each_var(&self, mut f: impl FnMut(VariableKey)) {
        match self {
            Self::Unary(dst, _, src)
            | Self::Resize(dst, _, src)
            | Self::BinaryImm(dst, _, src, _)
            | Self::SliceImm(dst, src, _)
            | Self::ShiftImm(dst, _, src, _) => {
                f(*dst);
                f(*src)
            }
            Self::Probe(dst, _, offset, bounds) => {
                f(*dst);
                offset.foreach_var(&mut f);
                bounds.foreach_var(&mut f);
            }
            Self::Binary(dst, _, src1, src2) | Self::Slice(dst, src1, src2) => {
                f(*dst);
                f(*src1);
                f(*src2);
            }
            Self::Intrinsic(dst, _, srcs) => {
                f(*dst);
                for s in srcs {
                    f(*s);
                }
            }
            Self::Drive(dst, _, src, offset, bounds)
            | Self::ScheduleDrive(dst, _, src, offset, bounds, _) => {
                f(*dst);
                f(*src);
                offset.foreach_var(&mut f);
                bounds.foreach_var(&mut f);
            }
            Self::Select(dst, cond, truthy, falsy, _) => {
                f(*dst);
                f(*cond);
                f(*truthy);
                f(*falsy);
            }
            Self::SelectImm(dst, cond, src, _, _, _) => {
                f(*dst);
                f(*cond);
                f(*src);
            }
            Self::Constant(dst, _) | Self::LastUpdateTime(dst, _) | Self::BlockArg(dst, _) => {
                f(*dst);
            }
        }
    }

    pub fn for_each_src(&self, mut f: impl FnMut(VariableKey)) {
        match self {
            Self::Unary(_, _, src)
            | Self::Resize(_, _, src)
            | Self::BinaryImm(_, _, src, _)
            | Self::SliceImm(_, src, _)
            | Self::ShiftImm(_, _, src, _) => f(*src),
            Self::Probe(_, _, offset, bounds) => {
                offset.foreach_var(&mut f);
                bounds.foreach_var(&mut f);
            }
            Self::Binary(_, _, src1, src2) | Self::Slice(_, src1, src2) => {
                f(*src1);
                f(*src2);
            }
            Self::Intrinsic(_, _, srcs) => {
                for s in srcs {
                    f(*s);
                }
            }
            Self::Drive(_dst, _, src, offset, bounds)
            | Self::ScheduleDrive(_dst, _, src, offset, bounds, _) => {
                f(*src);
                offset.foreach_var(&mut f);
                bounds.foreach_var(&mut f);
            }
            Self::Select(_, cond, truthy, falsy, _) => {
                f(*cond);
                f(*truthy);
                f(*falsy);
            }
            Self::SelectImm(_, cond, src, _, _, _) => {
                f(*cond);
                f(*src);
            }
            Self::Constant(_, _) | Self::LastUpdateTime(_, _) | Self::BlockArg(_, _) => {}
        }
    }

    fn map_signals(&mut self, mut f: impl FnMut(SignalKey) -> SignalKey) {
        match self {
            Instruction::Probe(_, s, _, _)
            | Instruction::Drive(_, s, _, _, _)
            | Instruction::ScheduleDrive(_, s, _, _, _, _)
            | Instruction::LastUpdateTime(_, s) => *s = f(*s),
            Instruction::Constant(..)
            | Instruction::Unary(..)
            | Instruction::Resize(..)
            | Instruction::Binary(..)
            | Instruction::BinaryImm(..)
            | Instruction::Slice(..)
            | Instruction::SliceImm(..)
            | Instruction::ShiftImm(..)
            | Instruction::Select(..)
            | Instruction::SelectImm(..)
            | Instruction::Intrinsic(..)
            | Instruction::BlockArg(..) => {}
        }
    }

    pub fn for_each_bits(&self, mut f: impl FnMut(&Bits)) {
        match self {
            Instruction::Constant(_, bits)
            | Instruction::BinaryImm(_, _, _, bits)
            | Instruction::SelectImm(_, _, _, bits, _, _) => f(bits),
            Instruction::Unary(..)
            | Instruction::Resize(..)
            | Instruction::Binary(..)
            | Instruction::Slice(..)
            | Instruction::SliceImm(..)
            | Instruction::ShiftImm(..)
            | Instruction::Select(..)
            | Instruction::Intrinsic(..)
            | Instruction::BlockArg(..)
            | Instruction::Probe(..)
            | Instruction::Drive(..)
            | Instruction::ScheduleDrive(..)
            | Instruction::LastUpdateTime(..) => {}
        }
    }

    pub fn map_drive_signals(&mut self, mut f: impl FnMut(SignalKey) -> SignalKey) {
        match self {
            Self::Constant(..)
            | Self::Unary(..)
            | Self::Resize(..)
            | Self::Binary(..)
            | Self::BinaryImm(..)
            | Self::Slice(..)
            | Self::SliceImm(..)
            | Self::ShiftImm(..)
            | Self::Select(..)
            | Self::SelectImm(..)
            | Self::Intrinsic(..)
            | Self::LastUpdateTime(..)
            | Self::Probe(..)
            | Self::BlockArg(..) => {}
            Self::Drive(_, s, _, _, _) | Self::ScheduleDrive(_, s, _, _, _, _) => *s = f(*s),
        }
    }

    /// The region of a [`Instruction::ScheduleDrive`], `None` for any other instruction.
    pub fn scheduled_region(&self) -> Option<Region> {
        match self {
            Self::ScheduleDrive(.., region) => Some(*region),
            _ => None,
        }
    }

    /// Builds a [`Instruction::Drive`] (`region` is `None`) or a [`Instruction::ScheduleDrive`].
    pub fn drive_in(
        region: Option<Region>,
        dst: VariableKey,
        signal: SignalKey,
        src: VariableKey,
        offset: Offset,
        bounds: SignalBounds,
    ) -> Self {
        match region {
            None => Self::Drive(dst, signal, src, offset, bounds),
            Some(region) => Self::ScheduleDrive(dst, signal, src, offset, bounds, region),
        }
    }
}

impl UnaryOp {
    pub fn evaluate(self, src: &Bits) -> Bits {
        use UnaryOp as O;
        match self {
            O::Not => src.bitwise_not(),
            O::ReduceOr => Bits::from(src.reduce_or()),
            O::ReduceAnd => Bits::from(src.reduce_and()),
            O::ReduceXor => Bits::from(src.reduce_xor()),
            O::TvToFv => src.clone(),
            O::FvToTv => src.special_to_zero(),
            O::LeadingZeros => {
                if src.contains_special() {
                    return Bits::new_unknown(INTEGER_VSIZE);
                }

                Bits::new_u32(src.leading_zeroes())
            }
            O::RealToLogical => Bits::from(f64::from_bits(src.extract_exact_u64().unwrap()) != 0.0),
            O::RealToU64 => {
                Bits::new_u64(f64::from_bits(src.extract_exact_u64().unwrap()).round() as u64)
            }
            O::RealToI64 => Bits::new_u64(
                f64::from_bits(src.extract_exact_u64().unwrap()).round() as i64 as u64
            ),
            O::RealFromSignedDecimal => Bits::new_u64(src.as_signed_f64().to_bits()),
            O::RealFromUnsignedDecimal => Bits::new_u64(src.as_unsigned_f64().to_bits()),
            O::RealNeg => {
                Bits::new_u64((-f64::from_bits(src.extract_exact_u64().unwrap())).to_bits())
            }
            O::RealTruncate => Bits::new_u64(
                f64::from_bits(src.extract_exact_u64().unwrap())
                    .trunc()
                    .to_bits(),
            ),
            O::RealLn => Bits::new_u64(
                f64::from_bits(src.extract_exact_u64().unwrap())
                    .ln()
                    .to_bits(),
            ),
            O::RealLog10 => Bits::new_u64(
                f64::from_bits(src.extract_exact_u64().unwrap())
                    .log10()
                    .to_bits(),
            ),
            O::RealExp => Bits::new_u64(
                f64::from_bits(src.extract_exact_u64().unwrap())
                    .exp()
                    .to_bits(),
            ),
            O::RealSqrt => Bits::new_u64(
                f64::from_bits(src.extract_exact_u64().unwrap())
                    .sqrt()
                    .to_bits(),
            ),
            O::RealFloor => Bits::new_u64(
                f64::from_bits(src.extract_exact_u64().unwrap())
                    .floor()
                    .to_bits(),
            ),
            O::RealCeil => Bits::new_u64(
                f64::from_bits(src.extract_exact_u64().unwrap())
                    .ceil()
                    .to_bits(),
            ),
            O::RealSin => Bits::new_u64(
                f64::from_bits(src.extract_exact_u64().unwrap())
                    .sin()
                    .to_bits(),
            ),
            O::RealCos => Bits::new_u64(
                f64::from_bits(src.extract_exact_u64().unwrap())
                    .cos()
                    .to_bits(),
            ),
            O::RealTan => Bits::new_u64(
                f64::from_bits(src.extract_exact_u64().unwrap())
                    .tan()
                    .to_bits(),
            ),
            O::RealASin => Bits::new_u64(
                f64::from_bits(src.extract_exact_u64().unwrap())
                    .asin()
                    .to_bits(),
            ),
            O::RealACos => Bits::new_u64(
                f64::from_bits(src.extract_exact_u64().unwrap())
                    .acos()
                    .to_bits(),
            ),
            O::RealATan => Bits::new_u64(
                f64::from_bits(src.extract_exact_u64().unwrap())
                    .atan()
                    .to_bits(),
            ),
            O::RealSinH => Bits::new_u64(
                f64::from_bits(src.extract_exact_u64().unwrap())
                    .sinh()
                    .to_bits(),
            ),
            O::RealCosH => Bits::new_u64(
                f64::from_bits(src.extract_exact_u64().unwrap())
                    .cosh()
                    .to_bits(),
            ),
            O::RealTanH => Bits::new_u64(
                f64::from_bits(src.extract_exact_u64().unwrap())
                    .tanh()
                    .to_bits(),
            ),
            O::RealASinH => Bits::new_u64(
                f64::from_bits(src.extract_exact_u64().unwrap())
                    .asinh()
                    .to_bits(),
            ),
            O::RealACosH => Bits::new_u64(
                f64::from_bits(src.extract_exact_u64().unwrap())
                    .acosh()
                    .to_bits(),
            ),
            O::RealATanH => Bits::new_u64(
                f64::from_bits(src.extract_exact_u64().unwrap())
                    .atanh()
                    .to_bits(),
            ),
        }
    }

    fn simplify(self, src_size: VectorSize, src_mode: LogicMode) -> UnaryOpSimplification {
        use UnaryOp as O;
        match self {
            O::ReduceOr | O::ReduceAnd | O::ReduceXor
                if src_mode == LogicMode::TwoValue && src_size == SCALAR_VSIZE =>
            {
                UnaryOpSimplification::Source
            }
            O::Not
            | O::ReduceOr
            | O::ReduceAnd
            | O::ReduceXor
            | O::LeadingZeros
            | O::TvToFv
            | O::FvToTv
            | O::RealToU64
            | O::RealToI64
            | O::RealFromSignedDecimal
            | O::RealFromUnsignedDecimal
            | O::RealToLogical
            | O::RealNeg
            | O::RealTruncate
            | O::RealLn
            | O::RealLog10
            | O::RealExp
            | O::RealSqrt
            | O::RealFloor
            | O::RealCeil
            | O::RealSin
            | O::RealCos
            | O::RealTan
            | O::RealASin
            | O::RealACos
            | O::RealATan
            | O::RealSinH
            | O::RealCosH
            | O::RealTanH
            | O::RealASinH
            | O::RealACosH
            | O::RealATanH => UnaryOpSimplification::Keep,
        }
    }

    fn output_size(self, size: VectorSize) -> VectorSize {
        match self {
            UnaryOp::Not | UnaryOp::TvToFv | UnaryOp::FvToTv => size,
            UnaryOp::RealToLogical
            | UnaryOp::ReduceOr
            | UnaryOp::ReduceAnd
            | UnaryOp::ReduceXor => SCALAR_VSIZE,
            UnaryOp::LeadingZeros => VSIZE_32,
            UnaryOp::RealToU64
            | UnaryOp::RealToI64
            | UnaryOp::RealFromSignedDecimal
            | UnaryOp::RealFromUnsignedDecimal
            | UnaryOp::RealNeg
            | UnaryOp::RealTruncate
            | UnaryOp::RealLn
            | UnaryOp::RealLog10
            | UnaryOp::RealExp
            | UnaryOp::RealSqrt
            | UnaryOp::RealFloor
            | UnaryOp::RealCeil
            | UnaryOp::RealSin
            | UnaryOp::RealCos
            | UnaryOp::RealTan
            | UnaryOp::RealASin
            | UnaryOp::RealACos
            | UnaryOp::RealATan
            | UnaryOp::RealSinH
            | UnaryOp::RealCosH
            | UnaryOp::RealTanH
            | UnaryOp::RealASinH
            | UnaryOp::RealACosH
            | UnaryOp::RealATanH => VSIZE_64,
        }
    }

    pub fn output_mode(self, src: LogicMode) -> Option<LogicMode> {
        use UnaryOp as O;
        match self {
            O::Not | O::ReduceOr | O::ReduceAnd | O::ReduceXor | O::LeadingZeros => Some(src),
            O::TvToFv if src == LogicMode::TwoValue => Some(LogicMode::FourValue),
            O::FvToTv if src == LogicMode::FourValue => Some(LogicMode::TwoValue),
            O::TvToFv | O::FvToTv => None,
            O::RealToLogical
            | O::RealToU64
            | O::RealToI64
            | O::RealFromSignedDecimal
            | O::RealFromUnsignedDecimal
            | O::RealNeg
            | O::RealTruncate
            | O::RealLn
            | O::RealLog10
            | O::RealExp
            | O::RealSqrt
            | O::RealFloor
            | O::RealCeil
            | O::RealSin
            | O::RealCos
            | O::RealTan
            | O::RealASin
            | O::RealACos
            | O::RealATan
            | O::RealSinH
            | O::RealCosH
            | O::RealTanH
            | O::RealASinH
            | O::RealACosH
            | O::RealATanH => Some(LogicMode::TwoValue),
        }
    }

    fn supports_tv_pushdown(&self) -> bool {
        use UnaryOp as O;
        match self {
            O::Not | O::ReduceOr | O::ReduceAnd | O::ReduceXor | O::LeadingZeros => true,
            O::TvToFv | O::FvToTv => false,
            O::RealToLogical
            | O::RealToU64
            | O::RealToI64
            | O::RealFromSignedDecimal
            | O::RealFromUnsignedDecimal
            | O::RealNeg
            | O::RealTruncate
            | O::RealLn
            | O::RealLog10
            | O::RealExp
            | O::RealSqrt
            | O::RealFloor
            | O::RealCeil
            | O::RealSin
            | O::RealCos
            | O::RealTan
            | O::RealASin
            | O::RealACos
            | O::RealATan
            | O::RealSinH
            | O::RealCosH
            | O::RealTanH
            | O::RealASinH
            | O::RealACosH
            | O::RealATanH => false,
        }
    }
}

impl ResizeOp {
    pub fn evaluate(self, src: &Bits, dst_size: VectorSize) -> Bits {
        use ResizeOp as O;
        match self {
            O::Truncate => src.truncate(dst_size),
            O::ZeroExtend => src.zero_extend(dst_size),
            O::SignExtend => src.sign_extend(dst_size),
        }
    }

    fn simplify(
        self,
        dst_size: VectorSize,
        src_size: VectorSize,
        mode: LogicMode,
    ) -> ResizeOpSimplification {
        _ = mode;
        if dst_size == src_size {
            ResizeOpSimplification::Source
        } else {
            ResizeOpSimplification::Keep
        }
    }

    fn output_mode(self, src: LogicMode) -> LogicMode {
        src
    }
}

impl BinaryOp {
    fn evaluate(self, lhs: &Bits, rhs: &Bits, dst_size: VectorSize) -> Bits {
        use BinaryOp as O;
        match self {
            O::And => Bits::bitwise_and(lhs, rhs),
            O::Or => Bits::bitwise_or(lhs, rhs),
            O::Xor => Bits::bitwise_xor(lhs, rhs),
            O::AndNot => Bits::bitwise_andnot(lhs, rhs),
            O::OrNot => Bits::bitwise_ornot(lhs, rhs),
            O::Xnor => Bits::bitwise_xnor(lhs, rhs),
            O::Add => Bits::add(lhs, rhs),
            O::Sub => Bits::subtract(lhs, rhs),
            O::Power => Bits::power(lhs, rhs),
            O::Multiply => Bits::multiply(lhs, rhs),
            O::DivideX => Bits::divide_x(lhs, rhs),
            O::Divide0 => Bits::divide_0(lhs, rhs),
            O::ModulusX => Bits::remainder_x(lhs, rhs),
            O::Modulus0 => Bits::remainder_0(lhs, rhs),

            O::UnsignedLessEqual => Bits::from(Bits::is_unsigned_leq(lhs, rhs)),
            O::CaseEquality => Bits::from(lhs == rhs),
            O::LogicalShiftLeft => match rhs.extract_exact_u32() {
                None => Bits::new_unknown(dst_size),
                Some(amount) => lhs.logical_shift_left(amount),
            },
            O::LogicalShiftRight => match rhs.extract_exact_u32() {
                None => Bits::new_unknown(dst_size),
                Some(amount) => lhs.logical_shift_right(amount),
            },
            O::ArithmeticShiftRight => match rhs.extract_exact_u32() {
                None => Bits::new_unknown(dst_size),
                Some(amount) => lhs.arithmetic_shift_right(amount),
            },
            O::Concat => Bits::concatenate(lhs, rhs),
            O::CopyX => Bits::copyx(lhs, rhs),
            O::CopyZ => Bits::copyz(lhs, rhs),
            O::ResolveWire => Bits::resolve_wire(lhs, rhs),
            O::ResolveWand => Bits::resolve_wand(lhs, rhs),
            O::ResolveWor => Bits::resolve_wor(lhs, rhs),

            O::Min => Bits::min(lhs, rhs),
            O::Max => Bits::max(lhs, rhs),

            O::Negedge => Bits::from(vogls_bits::edge::fv_negedge(
                lhs.select_value(0),
                rhs.select_value(0),
            )),

            O::RealAdd => {
                let lhs = f64::from_bits(lhs.extract_exact_u64().expect("Should be 64 bits"));
                let rhs = f64::from_bits(rhs.extract_exact_u64().expect("Should be 64 bits"));
                Bits::new_u64((lhs + rhs).to_bits())
            }
            O::RealSub => {
                let lhs = f64::from_bits(lhs.extract_exact_u64().expect("Should be 64 bits"));
                let rhs = f64::from_bits(rhs.extract_exact_u64().expect("Should be 64 bits"));
                Bits::new_u64((lhs - rhs).to_bits())
            }
            O::RealMul => {
                let lhs = f64::from_bits(lhs.extract_exact_u64().expect("Should be 64 bits"));
                let rhs = f64::from_bits(rhs.extract_exact_u64().expect("Should be 64 bits"));
                Bits::new_u64((lhs * rhs).to_bits())
            }
            O::RealDiv => {
                let lhs = f64::from_bits(lhs.extract_exact_u64().expect("Should be 64 bits"));
                let rhs = f64::from_bits(rhs.extract_exact_u64().expect("Should be 64 bits"));
                Bits::new_u64((lhs / rhs).to_bits())
            }
            O::RealPow => {
                let lhs = f64::from_bits(lhs.extract_exact_u64().expect("Should be 64 bits"));
                let rhs = f64::from_bits(rhs.extract_exact_u64().expect("Should be 64 bits"));
                Bits::new_u64(lhs.powf(rhs).to_bits())
            }
            O::RealEq => {
                let lhs = f64::from_bits(lhs.extract_exact_u64().expect("Should be 64 bits"));
                let rhs = f64::from_bits(rhs.extract_exact_u64().expect("Should be 64 bits"));
                Bits::from(lhs == rhs)
            }
            O::RealNe => {
                let lhs = f64::from_bits(lhs.extract_exact_u64().expect("Should be 64 bits"));
                let rhs = f64::from_bits(rhs.extract_exact_u64().expect("Should be 64 bits"));
                Bits::from(lhs != rhs)
            }
            O::RealLt => {
                let lhs = f64::from_bits(lhs.extract_exact_u64().expect("Should be 64 bits"));
                let rhs = f64::from_bits(rhs.extract_exact_u64().expect("Should be 64 bits"));
                Bits::from(lhs < rhs)
            }
            O::RealLeq => {
                let lhs = f64::from_bits(lhs.extract_exact_u64().expect("Should be 64 bits"));
                let rhs = f64::from_bits(rhs.extract_exact_u64().expect("Should be 64 bits"));
                Bits::from(lhs <= rhs)
            }
            O::RealGt => {
                let lhs = f64::from_bits(lhs.extract_exact_u64().expect("Should be 64 bits"));
                let rhs = f64::from_bits(rhs.extract_exact_u64().expect("Should be 64 bits"));
                Bits::from(lhs > rhs)
            }
            O::RealGeq => {
                let lhs = f64::from_bits(lhs.extract_exact_u64().expect("Should be 64 bits"));
                let rhs = f64::from_bits(rhs.extract_exact_u64().expect("Should be 64 bits"));
                Bits::from(lhs >= rhs)
            }
            O::RealATan2 => {
                let lhs = f64::from_bits(lhs.extract_exact_u64().expect("Should be 64 bits"));
                let rhs = f64::from_bits(rhs.extract_exact_u64().expect("Should be 64 bits"));
                Bits::new_u64(lhs.atan2(rhs).to_bits())
            }
            O::RealHypot => {
                let lhs = f64::from_bits(lhs.extract_exact_u64().expect("Should be 64 bits"));
                let rhs = f64::from_bits(rhs.extract_exact_u64().expect("Should be 64 bits"));
                Bits::new_u64(lhs.hypot(rhs).to_bits())
            }
        }
    }

    pub fn always_outputs_bool(&self) -> bool {
        matches!(self, Self::CaseEquality | Self::Negedge)
    }

    pub fn always_outputs_four_value(&self) -> bool {
        // matches!(self, Self::Divide | Self::Modulus)
        false
    }

    pub fn output_size(self, lhs: VectorSize, rhs: VectorSize) -> Option<VectorSize> {
        use BinaryOp as O;
        match self {
            O::And
            | O::Or
            | O::Xor
            | O::AndNot
            | O::OrNot
            | O::Xnor
            | O::Add
            | O::Sub
            | O::Power
            | O::Multiply
            | O::DivideX
            | O::Divide0
            | O::ModulusX
            | O::Modulus0
            | O::CopyX
            | O::CopyZ
            | O::ResolveWire
            | O::ResolveWand
            | O::ResolveWor
            | O::Min
            | O::Max => {
                if lhs != rhs {
                    return None;
                }
                Some(lhs)
            }
            O::UnsignedLessEqual | O::CaseEquality => {
                if lhs != rhs {
                    return None;
                }
                Some(SCALAR_VSIZE)
            }
            O::LogicalShiftLeft | O::LogicalShiftRight | O::ArithmeticShiftRight => {
                if rhs != INTEGER_VSIZE {
                    return None;
                }
                Some(lhs)
            }
            O::Concat => lhs.checked_add(rhs.get()),
            O::Negedge => {
                if lhs != SCALAR_VSIZE || rhs != SCALAR_VSIZE {
                    return None;
                }
                Some(SCALAR_VSIZE)
            }
            O::RealAdd
            | O::RealSub
            | O::RealMul
            | O::RealDiv
            | O::RealPow
            | O::RealATan2
            | O::RealHypot => {
                if lhs != VSIZE_64 || rhs != VSIZE_64 {
                    return None;
                }
                Some(VSIZE_64)
            }
            O::RealEq | O::RealNe | O::RealLt | O::RealLeq | O::RealGt | O::RealGeq => {
                if lhs != VSIZE_64 || rhs != VSIZE_64 {
                    return None;
                }
                Some(SCALAR_VSIZE)
            }
        }
    }

    pub fn output_mode(self, lhs: LogicMode, rhs: LogicMode) -> BinaryOutputMode {
        use BinaryOp as O;
        match self {
            O::And
            | O::Or
            | O::Xor
            | O::AndNot
            | O::OrNot
            | O::Xnor
            | O::Add
            | O::Sub
            | O::Power
            | O::Divide0
            | O::Modulus0
            | O::Multiply
            | O::Concat
            | O::CopyX
            | O::CopyZ
            | O::ResolveWand
            | O::ResolveWor
            | O::Min
            | O::Max
            | O::UnsignedLessEqual
            | O::LogicalShiftLeft
            | O::LogicalShiftRight
            | O::ArithmeticShiftRight => {
                let dst_mode = lhs.max(rhs);
                BinaryOutputMode {
                    dst: dst_mode,
                    lhs: dst_mode,
                    rhs: dst_mode,
                }
            }
            O::DivideX | O::ModulusX | O::ResolveWire => {
                let convert_mode = lhs.max(rhs);
                BinaryOutputMode {
                    dst: LogicMode::FourValue,
                    lhs: convert_mode,
                    rhs: convert_mode,
                }
            }
            O::CaseEquality | O::Negedge => {
                let convert_mode = lhs.max(rhs);
                BinaryOutputMode {
                    dst: LogicMode::TwoValue,
                    lhs: convert_mode,
                    rhs: convert_mode,
                }
            }
            O::RealAdd
            | O::RealSub
            | O::RealMul
            | O::RealDiv
            | O::RealPow
            | O::RealEq
            | O::RealNe
            | O::RealLt
            | O::RealLeq
            | O::RealGt
            | O::RealGeq
            | O::RealATan2
            | O::RealHypot => BinaryOutputMode {
                dst: LogicMode::TwoValue,
                lhs: LogicMode::TwoValue,
                rhs: LogicMode::TwoValue,
            },
        }
    }

    fn tv_pushdown_variant(self) -> Option<TvPushdownVariant> {
        match self {
            Self::And
            | Self::Or
            | Self::Xor
            | Self::AndNot
            | Self::OrNot
            | Self::Xnor
            | Self::Add
            | Self::Sub
            | Self::Power
            | Self::Multiply
            | Self::UnsignedLessEqual
            | Self::Min
            | Self::Max
            | Self::Concat
            | Self::Divide0
            | Self::Modulus0
            | Self::CopyX
            | Self::ResolveWand
            | Self::ResolveWor
            | Self::CopyZ => Some(TvPushdownVariant::CastOutput),

            Self::CaseEquality | Self::Negedge => Some(TvPushdownVariant::KeepOutput),

            Self::DivideX | Self::ModulusX => None,
            Self::LogicalShiftLeft | Self::LogicalShiftRight | Self::ArithmeticShiftRight => None,

            // `fvtotv(resolve(a, b)) != resolve(tv(a), tv(b))`
            Self::ResolveWire => None,

            Self::RealAdd
            | Self::RealSub
            | Self::RealMul
            | Self::RealDiv
            | Self::RealPow
            | Self::RealEq
            | Self::RealNe
            | Self::RealLt
            | Self::RealLeq
            | Self::RealGt
            | Self::RealGeq
            | Self::RealATan2
            | Self::RealHypot => Some(TvPushdownVariant::TvOnly),
        }
    }
}

enum TvPushdownVariant {
    KeepOutput,
    CastOutput,
    TvOnly,
}

pub struct BinaryOutputMode {
    pub dst: LogicMode,
    pub lhs: LogicMode,
    pub rhs: LogicMode,
}

pub struct BinaryImmOutputMode {
    pub dst: LogicMode,
    pub src: LogicMode,
}

impl BinaryImmOp {
    fn evaluate(self, src: &Bits, imm: &Bits) -> Bits {
        use BinaryImmOp as O;
        match self {
            O::And => Bits::bitwise_and(src, imm),
            O::Or => Bits::bitwise_or(src, imm),
            O::Xor => Bits::bitwise_xor(src, imm),
            O::Add => Bits::add(src, imm),
            O::Sub => Bits::subtract(src, imm),
            O::Power => Bits::power(src, imm),
            O::Multiply => Bits::multiply(src, imm),
            O::Divide => Bits::divide_0(src, imm),
            O::Modulus => Bits::remainder_0(src, imm),

            O::RevSub => Bits::subtract(imm, src),
            O::RevPower => Bits::power(imm, src),
            O::RevDivideX => Bits::divide_x(imm, src),
            O::RevDivide0 => Bits::divide_0(imm, src),
            O::RevModulusX => Bits::remainder_x(imm, src),
            O::RevModulus0 => Bits::remainder_0(imm, src),

            O::UnsignedLessEqual => Bits::from(Bits::is_unsigned_leq(src, imm)),
            O::UnsignedGreaterEqual => Bits::from(Bits::is_unsigned_leq(imm, src)),
            O::BitwiseCaseEquality => Bits::bitwise_case_equality(src, imm),
            O::CaseEquality => Bits::from(src == imm),
            O::CaseInequality => Bits::from(src != imm),
            O::ConcatLeft => Bits::concatenate(imm, src),
            O::ConcatRight => Bits::concatenate(src, imm),

            O::Min => Bits::min(src, imm),
            O::Max => Bits::max(src, imm),
        }
    }

    pub fn always_outputs_bool(&self) -> bool {
        matches!(self, Self::CaseEquality)
    }

    pub fn always_outputs_four_value(&self) -> bool {
        false
        // matches!(self, Self::RevDivide | Self::RevModulus)
    }

    fn simplify(self, dst: VariableKey, src: VariableKey, imm: &Bits) -> BinaryImmOpSimplification {
        use BinaryImmOp as O;
        use BinaryImmOpSimplification as S;
        match self {
            O::And => {
                let num_special = imm.count_special();
                let num_ones = imm.count_ones();
                if num_ones == imm.size().get() && src.mode() == LogicMode::TwoValue {
                    return S::Source;
                } else if num_special == 0 && num_ones == 0 {
                    return S::Immediate;
                }

                S::Keep
            }
            O::Or => {
                let num_special = imm.count_special();
                let num_ones = imm.count_ones();
                if num_ones == imm.size().get() {
                    return S::Immediate;
                } else if num_special == 0 && num_ones == 0 && src.mode() == LogicMode::TwoValue {
                    return S::Source;
                }

                S::Keep
            }
            O::Xor => {
                let num_special = imm.count_special();
                if num_special == imm.size().get() {
                    return S::Constant(Bits::new_unknown(imm.size()));
                }

                let num_ones = imm.count_ones();
                if num_ones == imm.size().get() {
                    return S::Instruction(Instruction::Unary(dst, UnaryOp::Not, src));
                } else if num_special == 0 && num_ones == 0 && src.mode() == LogicMode::TwoValue {
                    return S::Source;
                }

                S::Keep
            }

            O::UnsignedLessEqual | O::UnsignedGreaterEqual if imm.contains_special() => {
                S::Constant(Bits::new_unknown(SCALAR_VSIZE))
            }

            O::Add
            | O::Sub
            | O::Power
            | O::Multiply
            | O::Divide
            | O::Modulus
            | O::RevSub
            | O::RevPower
            | O::RevDivideX
            | O::RevModulusX
            | O::RevDivide0
            | O::RevModulus0
            | O::Min
            | O::Max
                if imm.contains_special() =>
            {
                S::Constant(Bits::new_unknown(imm.size()))
            }

            O::Add | O::Sub => {
                if src.mode() == LogicMode::FourValue {
                    S::Keep
                } else if imm.eq_zero() && src.mode() == LogicMode::TwoValue {
                    S::Source
                } else {
                    S::Keep
                }
            }
            O::Power => {
                if src.mode() == LogicMode::FourValue {
                    S::Keep
                } else if imm.eq_one() {
                    S::Source
                } else {
                    S::Keep
                }
            }
            O::Multiply => {
                if src.mode() == LogicMode::FourValue {
                    S::Keep
                } else if imm.eq_zero() {
                    S::Immediate
                } else if imm.eq_one() {
                    S::Source
                } else {
                    S::Keep
                }
            }
            O::Divide => {
                if src.mode() == LogicMode::FourValue {
                    S::Keep
                } else if imm.eq_zero() {
                    S::Constant(Bits::new_ones(imm.size()))
                } else if imm.eq_one() {
                    S::Source
                } else {
                    S::Keep
                }
            }
            O::Modulus => {
                if src.mode() == LogicMode::TwoValue && (imm.eq_zero() || imm.eq_one()) {
                    S::Constant(Bits::new_zeroed(imm.size()))
                } else {
                    S::Keep
                }
            }
            O::RevSub => S::Keep,
            O::RevPower => {
                if src.mode() == LogicMode::TwoValue && imm.eq_one() {
                    S::Immediate
                } else {
                    S::Keep
                }
            }
            O::RevDivideX | O::RevDivide0 | O::RevModulusX | O::RevModulus0 => S::Keep,
            O::UnsignedLessEqual => S::Keep,
            O::UnsignedGreaterEqual => S::Keep,

            O::ConcatRight => S::Keep,
            O::ConcatLeft => {
                if imm.eq_zero() {
                    S::Instruction(Instruction::Resize(dst, ResizeOp::ZeroExtend, src))
                } else {
                    S::Keep
                }
            }
            O::Min => {
                if src.mode() == LogicMode::FourValue {
                    S::Keep
                } else if imm.eq_zero() {
                    S::Immediate
                } else if imm.count_ones() == imm.size().get() {
                    S::Source
                } else {
                    S::Keep
                }
            }
            O::Max => {
                if src.mode() == LogicMode::FourValue {
                    S::Keep
                } else if imm.count_ones() == imm.size().get() {
                    S::Immediate
                } else if imm.eq_zero() {
                    S::Source
                } else {
                    S::Keep
                }
            }
            O::CaseEquality | O::CaseInequality if src.mode().is_two_value() && src.is_scalar() => {
                let is_equality = self == O::CaseEquality;
                if imm.contains_special() {
                    S::Constant(Bits::from(!is_equality))
                } else if imm.eq_zero() == is_equality {
                    S::Instruction(Instruction::Unary(dst, UnaryOp::Not, src))
                } else {
                    S::Source
                }
            }
            O::CaseEquality | O::CaseInequality => S::Keep,
            O::BitwiseCaseEquality if src.mode().is_two_value() => {
                S::Instruction(Instruction::BinaryImm(dst, O::Xor, src, imm.bitwise_not()))
            }
            O::BitwiseCaseEquality => S::Keep,
        }
    }

    fn output_size(&self, src_size: VectorSize, imm_size: VectorSize) -> Option<VectorSize> {
        use BinaryImmOp as O;
        match self {
            O::And
            | O::Or
            | O::Xor
            | O::Add
            | O::Sub
            | O::Power
            | O::Multiply
            | O::Divide
            | O::Modulus
            | O::RevSub
            | O::RevPower
            | O::RevDivideX
            | O::RevDivide0
            | O::RevModulusX
            | O::RevModulus0
            | O::Min
            | O::Max
            | O::BitwiseCaseEquality => {
                if src_size != imm_size {
                    return None;
                }
                Some(src_size)
            }
            O::UnsignedLessEqual
            | O::UnsignedGreaterEqual
            | O::CaseEquality
            | O::CaseInequality => {
                if src_size != imm_size {
                    return None;
                }
                Some(SCALAR_VSIZE)
            }
            O::ConcatLeft | O::ConcatRight => src_size.checked_add(imm_size.get()),
        }
    }

    pub fn output_mode(&self, src: LogicMode, imm: LogicMode) -> BinaryImmOutputMode {
        use BinaryImmOp as O;
        match self {
            O::And
            | O::Or
            | O::Xor
            | O::Add
            | O::Sub
            | O::Power
            | O::RevSub
            | O::RevPower
            | O::RevDivide0
            | O::RevModulus0
            | O::Multiply
            | O::ConcatLeft
            | O::ConcatRight
            | O::Min
            | O::Max
            | O::UnsignedLessEqual
            | O::UnsignedGreaterEqual
            | O::Divide
            | O::Modulus => {
                let dst_mode = src.max(imm);
                BinaryImmOutputMode {
                    dst: dst_mode,
                    src: dst_mode,
                }
            }
            O::RevDivideX | O::RevModulusX => {
                let convert = src.max(imm);
                BinaryImmOutputMode {
                    dst: LogicMode::FourValue,
                    src: convert,
                }
            }
            O::CaseEquality | O::CaseInequality | O::BitwiseCaseEquality => {
                let convert = src.max(imm);
                BinaryImmOutputMode {
                    dst: LogicMode::TwoValue,
                    src: convert,
                }
            }
        }
    }

    fn tv_pushdown_variant(self) -> Option<TvPushdownVariant> {
        match self {
            Self::And
            | Self::Or
            | Self::Xor
            | Self::Add
            | Self::Sub
            | Self::Power
            | Self::Multiply
            | Self::Divide
            | Self::Modulus
            | Self::RevSub
            | Self::ConcatRight
            | Self::ConcatLeft
            | Self::RevDivide0
            | Self::RevModulus0
            | Self::RevPower
            | Self::UnsignedLessEqual
            | Self::UnsignedGreaterEqual
            | Self::Min
            | Self::Max => Some(TvPushdownVariant::CastOutput),

            Self::BitwiseCaseEquality | Self::CaseInequality | Self::CaseEquality => {
                Some(TvPushdownVariant::KeepOutput)
            }
            Self::RevDivideX | Self::RevModulusX => None,
        }
    }
}

impl ShiftImmOp {
    fn evaluate(self, src: &Bits, amount: u32) -> Bits {
        match self {
            ShiftImmOp::LogicalShiftLeft => src.logical_shift_left(amount),
            ShiftImmOp::LogicalShiftRight => src.logical_shift_right(amount),
            ShiftImmOp::ArithmeticShiftRight => src.arithmetic_shift_right(amount),
        }
    }

    fn simplify(self, size: VectorSize, amount: u32) -> ShiftImmOpSimplification {
        use ShiftImmOp as O;
        use ShiftImmOpSimplification as S;
        match self {
            O::LogicalShiftLeft | O::LogicalShiftRight | O::ArithmeticShiftRight if amount == 0 => {
                S::Source
            }
            O::LogicalShiftLeft | O::LogicalShiftRight if amount >= size.get() => {
                S::Constant(Bits::new_zeroed(size))
            }
            O::LogicalShiftLeft | O::LogicalShiftRight | O::ArithmeticShiftRight => S::Keep,
        }
    }
}

enum ResizeOpSimplification {
    Keep,
    Source,
}

enum UnaryOpSimplification {
    Keep,
    Source,
}

enum BinaryImmOpSimplification {
    Keep,
    Source,
    Immediate,
    Constant(Bits),
    Instruction(Instruction),
}

enum ShiftImmOpSimplification {
    Keep,
    Source,
    Constant(Bits),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionDirection {
    In,
    Out,
    Both,
}

#[derive(Debug)]
pub struct Connection {
    pub signal: SignalKey,
    pub direction: ConnectionDirection,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum LogicMode {
    #[default]
    TwoValue,
    FourValue,
}
impl LogicMode {
    pub fn other(self) -> LogicMode {
        match self {
            Self::TwoValue => Self::FourValue,
            Self::FourValue => Self::TwoValue,
        }
    }

    #[inline(always)]
    pub fn is_two_value(self) -> bool {
        matches!(self, Self::TwoValue)
    }

    #[inline(always)]
    pub fn is_four_value(self) -> bool {
        matches!(self, Self::FourValue)
    }

    /// Number of bit planes a value of this mode occupies.
    #[inline(always)]
    pub fn num_planes(self) -> usize {
        match self {
            Self::TwoValue => 1,
            Self::FourValue => 2,
        }
    }
}

impl From<Mode> for LogicMode {
    fn from(value: Mode) -> Self {
        match value {
            Mode::TwoValue => Self::TwoValue,
            Mode::FourValue => Self::FourValue,
        }
    }
}
impl From<LogicMode> for Mode {
    fn from(value: LogicMode) -> Self {
        match value {
            LogicMode::TwoValue => Self::TwoValue,
            LogicMode::FourValue => Self::FourValue,
        }
    }
}

#[derive(Default, Clone)]
pub struct GlobalContext {
    pub global_seed: Option<SignalKey>,
    pub enabled_monitor: Option<SignalKey>,
    pub processes: SlotMap<ProcessKey, Process>,
    pub bbs: SlotMap<BasicBlockKey, BasicBlock>,
    pub signals: SlotMap<SignalKey, Signal>,
    pub vars: VariableMap,
}

macro_rules! define_process_kinds {
    ($($kind:ident => $mnem:literal),+ $(,)?) => {
        #[derive(Debug, Clone, Copy)]
        pub enum ProcessKind {
            $($kind,)+
        }

        impl ProcessKind {
            pub const NUM_KINDS: usize = 0 $( + { _ = Self::$kind; 1 } )+;
            pub const KINDS: [Self; Self::NUM_KINDS] = [$(Self::$kind),+];
            pub fn into_static_str(self) -> &'static str {
                match self {
                    $(Self::$kind => $mnem,)+
                }
            }
        }
    };
}

define_process_kinds! {
    Assign => "assign",
    Always => "always",
    Initial => "initial",
    Fuse => "fuse",
    Specify => "specify",
    NonBlockingAssignment => "nba",
    Udp => "udp",
    Port => "port",
    Fork => "fork",
    Monitor => "monitor",
    Other => "other",
}

#[derive(Debug, Clone)]
pub struct Process {
    pub kind: ProcessKind,

    /// A process can be "standing", meaning that is semantically always gets scheduled before
    /// other processes as a watcher of certain signals. In the real world, this means that we arm
    /// the listeners before the simulation begins and move the watch to the end of the process.
    ///
    /// This is a _street smarts_ trick and solves a quirk of Verilog todo with combinational
    /// logic. Theoretically, `always (*)` can be scheduled at the end of the `t=0` active region,
    /// but in reality everyone assumes it gets scheduled before everything else. This solves that
    /// problem.
    ///
    /// The armed watch is the one that resumes into the first temporal region of the process and
    /// listens to exactly these conditions. The process may have any number of other temporal
    /// regions and watches. See [`watchers::WatchMap::find_watch_index`].
    ///
    /// The process is only armed if none of the conditions is poked at `t=0`. Otherwise, it is
    /// scheduled at `t=0` like any other process. See [`WatchCondition::is_poked_t0`].
    ///
    /// The conditions are canonical. See [`WatchCondition::canonicalize`].
    pub standing: Option<Box<[WatchCondition]>>,

    // @Performance: Use UnitVec here.
    pub regions: Vec<TemporalRegionKey>,

    pub origin: TokenRange,
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct SignalSlice {
    width: VectorSize,
    lsb: NonMaxU32,
}

impl fmt::Debug for SignalSlice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SignalSlice({}:{})", self.msb(), self.lsb())
    }
}

impl SignalSlice {
    /// The offset of the width, a `u32`.
    pub const WIDTH_OFFSET: usize = std::mem::offset_of!(Self, width);
    /// The offset of the lsb, a `u32` that holds `lsb + 1` (see [`NonMaxU32`]).
    pub const LSB_OFFSET: usize = std::mem::offset_of!(Self, lsb);

    pub fn new(msb: u32, lsb: u32) -> Option<Self> {
        let lsb = NonMaxU32::new(lsb)?;
        let width = VectorSize::new(msb.checked_sub(lsb.get())?.checked_add(1)?)?;
        Some(Self { width, lsb })
    }

    pub fn with_end(width: VectorSize) -> Self {
        Self {
            lsb: NonMaxU32::ZERO,
            width,
        }
    }
    pub fn from_width(lsb: u32, width: VectorSize) -> Option<Self> {
        lsb.checked_add(width.get())?;
        let lsb = NonMaxU32::new(lsb)?;
        Some(Self { width, lsb })
    }
    pub fn from_range(range: std::ops::Range<u32>) -> Option<Self> {
        Self::from_width(range.start, VectorSize::new(range.end - range.start)?)
    }

    pub fn width(self) -> VectorSize {
        self.width
    }
    pub fn lsb(self) -> u32 {
        self.lsb.get()
    }
    pub fn msb(self) -> u32 {
        self.lsb.get() + (self.width.get() - 1)
    }

    pub fn shift(self, amount: u32) -> Option<SignalSlice> {
        self.msb().checked_add(amount)?;
        Some(Self {
            lsb: NonMaxU32::new(self.lsb.get() + amount).unwrap(),
            width: self.width,
        })
    }

    pub fn shift_back(self, amount: u32) -> Option<SignalSlice> {
        Some(Self {
            lsb: NonMaxU32::new(self.lsb().checked_sub(amount)?).unwrap(),
            width: self.width,
        })
    }

    pub fn relative_slice(self, subslice: SignalSlice) -> Option<SignalSlice> {
        if subslice.lsb() < self.lsb() || subslice.msb() > self.msb() {
            return None;
        }
        subslice.shift_back(self.lsb())
    }

    #[must_use]
    pub fn subslice(self, s: SignalSlice) -> Option<SignalSlice> {
        if s.msb() >= self.width().get() {
            return None;
        }
        Self::from_width(self.lsb() + s.lsb(), s.width())
    }

    pub fn concat(self, other: SignalSlice) -> Option<SignalSlice> {
        if self.lsb.get() + self.width.get() != other.lsb.get() {
            return None;
        }
        Some(Self {
            lsb: self.lsb,
            width: self.width.checked_add(other.width().get()).unwrap(),
        })
    }

    pub fn overlaps(self, other: Self) -> bool {
        self.lsb() <= other.msb() && other.lsb() <= self.msb()
    }

    /// Clip the `width` bits starting at the signed `offset` to this slice.
    ///
    /// Returns the bits that fall within this slice and the offset of the first of those bits
    /// relative to `offset`, or `None` if none of the bits fall within this slice.
    pub fn clip_signed(self, offset: i32, width: VectorSize) -> Option<(SignalSlice, u32)> {
        let offset = i64::from(offset);
        let lsb = i64::from(self.lsb());
        let start = cmp::max(offset, lsb);
        let end = cmp::min(
            offset + i64::from(width.get()),
            lsb + i64::from(self.width().get()),
        );
        if start >= end {
            return None;
        }

        let width = VectorSize::new((end - start) as u32)?;
        let clipped = SignalSlice::from_width(start as u32, width)?;
        Some((clipped, (start - offset) as u32))
    }

    pub fn overlapping_slice(self, other: Self) -> Option<SignalSlice> {
        Self::new(self.msb().min(other.msb()), self.lsb().max(other.lsb()))
    }

    pub fn contains(self, idx: u32) -> bool {
        (self.lsb()..=self.msb()).contains(&idx)
    }

    pub fn to_range_inclusive(&self) -> std::ops::RangeInclusive<u32> {
        self.lsb()..=self.msb()
    }
}

/// Slice `width` bits of `src` starting at the signed `offset`. Bits outside of `src` are `x`.
pub fn slicex_signed(src: &Bits, offset: i32, width: VectorSize) -> Bits {
    match SignalSlice::with_end(src.size()).clip_signed(offset, width) {
        None => Bits::new_unknown(width),
        Some((in_bounds, 0)) if in_bounds.width() == width => src.slicex(in_bounds.lsb(), width),
        Some((in_bounds, rel_offset)) => Bits::new_unknown(width)
            .set_slice(rel_offset, &src.slicex(in_bounds.lsb(), in_bounds.width())),
    }
}
