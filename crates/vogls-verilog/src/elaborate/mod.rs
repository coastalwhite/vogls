use core::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;

use vogls_frontend::ident_table::IdentId;
use vogls_frontend::symbol_table::SymbolId;
use vogls_ir::{
    BasicBlockBuilder, BasicBlockKey, Bits, ConnectionDirection, GlobalContext, LogicMode,
    ProcessKey, SCALAR_VSIZE, Signal, SignalBounds, SignalFlags, SignalKey, SignalSlice,
    VariableKey, VectorSize,
};
use vogls_utils::{Entry, IndexMap, IndexSet, Table, VgHashMap, new_table_key};

use crate::ast::module::{
    Dimension, FunctionDeclaration, ModuleOrGenerateItem, NetType, OutputNet, PortDeclaration,
    Range, TaskDeclaration, TimeScale,
};
use crate::ast::{AstId, AstIdRange, AstItem, Identifier};
use crate::lower::{Diagnostics, VType, VValue, create_nba_process, eval_constant_expr};
use crate::parser::{AstArenas, DefaultNettype};

pub mod defparam;
pub mod function;
pub mod next;

pub type VSymbolTable = vogls_frontend::symbol_table::SymbolTable<VSymbol>;

new_table_key! { pub struct AstGenBlockKey; }
new_table_key! { pub struct AstFnDeclKey; }
new_table_key! { pub struct AstTaskDeclKey; }

#[derive(Default, Clone)]
pub struct SymbolAstRefs<'a> {
    pub gen_blocks: Table<AstGenBlockKey, AstIdRange<'a, ModuleOrGenerateItem<'a>>>,
    pub fns: Table<AstFnDeclKey, AstId<'a, FunctionDeclaration<'a>>>,
    pub tasks: Table<AstTaskDeclKey, AstId<'a, TaskDeclaration<'a>>>,
}

#[derive(Clone)]
pub enum VSymbol {
    Module(ModuleSymbol),
    Parameter(VValue),
    Signal(SignalSymbol),
    NamedBlock,
    GenerateBlock(AstGenBlockKey),
    GenVar,
    Task(TaskSymbol),
    Function(FunctionSymbol),
    Event(EventSymbol),

    /// The array of generate block instances of a loop generate construct. Its children are the
    /// instances, in elaboration order.
    GenerateBlocks(GenBlocksMapping),
    /// An array of module instances. Its children are the instances, from the lowest to the
    /// highest index.
    ModuleRange(ModuleSymbol, VectorTransform),
}

/// Maps the index of a generate block instance, i.e. the value of the genvar, to its child.
///
/// IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 183
///
/// """
/// If the generate block is named, it is a declaration of an array of generate block instances.
/// The index values in this array are the values assumed by the genvar during elaboration. This can
/// be a sparse array because the genvar values do not have to form a contiguous range of integers.
/// """
#[derive(Clone, Debug)]
pub enum GenBlocksMapping {
    /// The child at position `i` has the index at position `i`.
    Sparse(IndexSet<i64>),
    /// The child at position `i` has index `lsb + i`.
    Dense { lsb: i64 },
}

impl Default for GenBlocksMapping {
    fn default() -> Self {
        Self::Dense { lsb: 0 }
    }
}

impl GenBlocksMapping {
    /// Add the `index` of the next instance, after `num_children` instances. The mapping stays
    /// dense as long as the indices count up by one.
    ///
    /// Returns `false` if an instance with `index` already exists.
    #[must_use]
    pub fn push(&mut self, index: i64, num_children: usize) -> bool {
        let Self::Dense { lsb } = *self else {
            let Self::Sparse(indices) = self else {
                unreachable!()
            };
            return indices.insert(index);
        };

        if num_children == 0 {
            *self = Self::Dense { lsb: index };
            return true;
        }
        if self.child_position(index, num_children).is_some() {
            return false;
        }
        if i64::try_from(num_children)
            .ok()
            .and_then(|n| lsb.checked_add(n))
            == Some(index)
        {
            return true;
        }

        let mut indices = IndexSet::new();
        indices.reserve(num_children + 1);
        for i in 0..num_children as i64 {
            indices.insert(lsb + i);
        }
        indices.insert(index);
        *self = Self::Sparse(indices);
        true
    }

    /// The position of the child with the given `index` among `num_children` children.
    pub fn child_position(&self, index: i64, num_children: usize) -> Option<usize> {
        match self {
            Self::Sparse(indices) => indices.get_index(&index),
            Self::Dense { lsb } => index
                .checked_sub(*lsb)
                .and_then(|i| usize::try_from(i).ok())
                .filter(|&i| i < num_children),
        }
    }
}

impl VectorTransform {
    /// The position of the instance with the given `index` among an array of `num_children`
    /// instances.
    pub fn child_position(&self, index: i64, num_children: usize) -> Option<usize> {
        index
            .checked_sub(self.lsb)
            .and_then(|i| usize::try_from(i).ok())
            .filter(|&i| i < num_children)
    }
}

impl VSymbol {
    pub fn as_signal(&self) -> Option<&SignalSymbol> {
        match self {
            VSymbol::Signal(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_module(&self) -> Option<&ModuleSymbol> {
        match self {
            VSymbol::Module(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_param(&self) -> Option<&VValue> {
        match self {
            VSymbol::Parameter(s) => Some(s),
            _ => None,
        }
    }
}

impl fmt::Debug for VSymbol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            VSymbol::Module(_) => "module",
            VSymbol::Parameter(_) => "param",
            VSymbol::Signal(s) => match s.kind {
                SignalKind::Net(_) => "net",
                SignalKind::Variable => "variable",
            },
            VSymbol::NamedBlock => "named_block",
            VSymbol::GenerateBlock(_) => "generate_block",
            VSymbol::GenVar => "genvar",
            VSymbol::Task(_) => "task",
            VSymbol::Function(_) => "function",
            VSymbol::Event(_) => "event",
            VSymbol::GenerateBlocks(_) => "generate_blocks",
            VSymbol::ModuleRange(..) => "module_range",
        })
    }
}

#[derive(Clone)]
pub struct ModuleSymbol {
    pub module: IdentId,

    pub ports: Vec<(SymbolId, ConnectionDirection)>,
    pub parameters: Vec<SymbolId>,

    pub parameter_overrides: Arc<VgHashMap<IdentId, usize>>,
    pub parameter_override_values: Arc<Vec<VValue>>,

    pub contains_specify: bool,
    pub time_scale: TimeScale,
}

#[derive(Clone)]
pub struct EventSymbol {
    pub signal: SignalKey,
    pub dims: Vec<ArrayDim>,
}

#[derive(Clone)]
pub struct Terminals {
    width: VectorSize,
    /// The proxy that procedural code drives instead of an output with path delays, which is set
    /// when the drivers are resolved (see `DriverResolution::finalize`).
    pub specify: Option<SignalKey>,
    pub ba: SignalKey,
    pub nba: Option<(ProcessKey, SignalKey, Option<SignalKey>)>,
}

impl Terminals {
    pub fn set_specify(&mut self, value: SignalKey) -> Option<SignalKey> {
        self.specify.replace(value)
    }

    pub fn probe_signal(&self) -> SignalKey {
        self.ba
    }

    pub fn blocking_drive_signal(&self) -> SignalKey {
        match self.specify {
            None => self.probe_signal(),
            Some(signal) => signal,
        }
    }

    pub fn non_blocking_drive_signal(&self) -> (SignalKey, Option<SignalKey>) {
        let (_, value, mask) = self.nba.unwrap();
        (value, mask)
    }

    pub fn probe(&self, gl: &mut GlobalContext, bbb: &mut BasicBlockBuilder) -> VariableKey {
        bbb.probe(gl, self.probe_signal())
    }

    pub fn probe_slice(
        &self,
        gl: &mut GlobalContext,
        bbb: &mut BasicBlockBuilder,
        slice: SignalSlice,
    ) -> VariableKey {
        bbb.probe_slice_constant(gl, self.probe_signal(), slice.lsb(), slice.width())
    }

    /// Probe `width` bits starting at `offset`. Bits outside of `bounds` read as X.
    pub fn probe_bounded_slice(
        &self,
        gl: &mut GlobalContext,
        bbb: &mut BasicBlockBuilder,
        offset: VariableKey,
        width: VectorSize,
        bounds: SignalBounds,
    ) -> VariableKey {
        bbb.probe_slice(gl, self.probe_signal(), offset, width, bounds)
    }

    pub fn drive_blocking(
        &self,
        gl: &mut GlobalContext,
        bbb: &mut BasicBlockBuilder,
        src: VariableKey,
        partial: Option<(VariableKey, SignalBounds)>,
    ) -> VariableKey {
        bbb.drive_opt_bounded_partial(gl, self.blocking_drive_signal(), src, partial)
    }
    pub fn drive_non_blocking(
        &self,
        gl: &mut GlobalContext,
        nbas: &mut IndexMap<SignalKey, (ProcessKey, SignalKey, Option<SignalKey>)>,
        bbb: &mut BasicBlockBuilder,
        src: VariableKey,
        partial: Option<(VariableKey, SignalBounds)>,
    ) {
        let blocking_signal = self.blocking_drive_signal();
        let (_, value, mask) = match nbas.entry(blocking_signal) {
            Entry::Vacant(entry) => *entry
                .insert(create_nba_process(gl, blocking_signal, true))
                .get(),
            Entry::Occupied(mut entry) => *entry.get(),
        };
        bbb.drive_opt_bounded_partial(gl, value, src, partial);
        if let Some(mask) = mask {
            let size = gl.vars.size(src);
            let mask_value = bbb.constant(gl, Bits::new_ones(size));
            bbb.drive_opt_bounded_partial(gl, mask, mask_value, partial);
        }
    }

    pub fn width(&self) -> VectorSize {
        self.width
    }
}

/// Verilog nets can have any positive, negative or zero MSB and LSB for their vector. We want to
/// make that into 0 to size everywhere. This transform tells us how to do that.
// @Optimize: lsb is actually 33 bits so this could fit in 64 bits. Now it is 128-bits.
#[derive(Default, Clone, Copy)]
pub struct VectorTransform {
    /// Nets can be defined as [8:4] in which case the least-significant bit starts at `4` not at
    /// `0`.
    pub lsb: i64,

    /// Nets can be defined as [0:7] in which case the addressing flips around, i.e. getting bit
    /// `0` actually gets the most-significant bit.
    pub bit_reversed: bool,
}

impl VectorTransform {
    pub fn from_msb_lsb(msb: i64, lsb: i64) -> Option<Self> {
        const MIN: i64 = -(u32::MAX as i64);
        const MAX: i64 = u32::MAX as i64;
        if !(MIN..=MAX).contains(&msb) || !(MIN..=MAX).contains(&lsb) {
            return None;
        }
        let bit_reversed = msb < lsb;
        let lsb = if bit_reversed { msb } else { lsb };
        Some(Self { lsb, bit_reversed })
    }
}

/// Verilog arrays can have any positive, negative or zero upper and lower bound. We make that into
/// 0..length everywhere.
#[derive(Clone, Copy)]
pub struct ArrayDim {
    /// The lower bound on the array.
    pub offset: i64,
    /// The number of elements in the array.
    pub num_elements: NonZeroU32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalKind {
    /// Verilog nets.
    ///
    /// For instance, `wire`, ports or `tri`.
    Net(NetResolution),

    /// Verilog variables.
    ///
    /// For instance, `reg`, `time` or `real`.
    Variable,
}

impl SignalKind {
    pub fn is_net(self) -> bool {
        matches!(self, Self::Net(_))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NetResolution {
    /// `wire` and `tri`.
    Wire,
    /// `wand` and `triand`.
    Wand,
    /// `wor` and `trior`.
    Wor,
    /// `tri0`: undriven bits are `0`.
    Tri0,
    /// `tri1`: undriven bits are `1`.
    Tri1,
    /// `supply0`: always `0`.
    Supply0,
    /// `supply1`: always `1`.
    Supply1,
    /// `uwire`: at most one driver per bit.
    Uwire,
}

impl NetResolution {
    pub fn from_net_type(net_type: NetType) -> Self {
        match net_type {
            NetType::Wire | NetType::Tri => Self::Wire,
            NetType::WAnd | NetType::TriAnd => Self::Wand,
            NetType::WOr | NetType::TriOr => Self::Wor,
            NetType::Tri0 => Self::Tri0,
            NetType::Tri1 => Self::Tri1,
            NetType::Supply0 => Self::Supply0,
            NetType::Supply1 => Self::Supply1,
            NetType::Uwire => Self::Uwire,
        }
    }

    pub fn from_default_nettype(net_type: DefaultNettype) -> Option<Self> {
        match net_type {
            DefaultNettype::Wire | DefaultNettype::Tri => Some(Self::Wire),
            DefaultNettype::Wand | DefaultNettype::Triand => Some(Self::Wand),
            DefaultNettype::Wor | DefaultNettype::Trior => Some(Self::Wor),
            DefaultNettype::Tri0 => Some(Self::Tri0),
            DefaultNettype::Tri1 => Some(Self::Tri1),
            DefaultNettype::Uwire => Some(Self::Uwire),
            DefaultNettype::Trireg => None,
        }
    }
}

impl fmt::Display for NetResolution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Wire => "wire",
            Self::Wand => "wand",
            Self::Wor => "wor",
            Self::Tri0 => "tri0",
            Self::Tri1 => "tri1",
            Self::Supply0 => "supply0",
            Self::Supply1 => "supply1",
            Self::Uwire => "uwire",
        })
    }
}

#[derive(Clone)]
pub struct SignalSymbol {
    pub kind: SignalKind,
    pub ty: VType,
    pub dims: Vec<ArrayDim>,
    pub transform: VectorTransform,
    pub terminals: Terminals,
    pub port_idx: Option<usize>,
    pub ext: ExtHandleOptions,
}

/// How a signal is accessed from outside of the design, through a signal handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ExtHandleOptions(u8);

impl ExtHandleOptions {
    pub const EMPTY: Self = Self(0b00);
    /// The signal is written from outside of the design.
    pub const DRIVE: Self = Self(0b01);
    /// The signal is probed from outside of the design.
    pub const PROBE: Self = Self(0b10);

    #[inline(always)]
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    #[inline(always)]
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl std::ops::BitOr for ExtHandleOptions {
    type Output = Self;

    #[inline(always)]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for ExtHandleOptions {
    #[inline(always)]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

#[derive(Clone)]
pub struct FunctionSymbol {
    pub ast_id: AstFnDeclKey,
    pub inputs: Vec<(SignalKey, VType)>,
    pub output: SignalKey,
    pub output_ty: VType,
    pub lowered: Option<LoweredFunction>,
}

#[derive(Clone)]
pub struct TaskSymbol {
    pub ast_id: AstTaskDeclKey,
    pub io: Vec<(SignalKey, ConnectionDirection, VType)>,
    pub lowered: Option<LoweredTask>,
}

#[derive(Clone)]
pub struct LoweredFunction {
    pub entry: BasicBlockKey,
    pub terminate: BasicBlockKey,
}

#[derive(Clone)]
pub struct LoweredTask {
    pub entry: BasicBlockKey,
    pub terminate: BasicBlockKey,
}

pub fn determine_module_context(
    mut sid: SymbolId,
    table: &VSymbolTable,
) -> (SymbolId, &ModuleSymbol) {
    loop {
        if let VSymbol::Module(ms) = &table[sid].content {
            return (sid, ms);
        };
        sid = table[sid].parent().expect("top-level should be a module");
    }
}

pub fn try_table_insert(
    arenas: &AstArenas,
    table: &mut VSymbolTable,
    parent: SymbolId,
    name: AstItem<Identifier>,
    content: VSymbol,
    diagnostics: &mut Diagnostics,
) -> Result<SymbolId, ()> {
    let Ok(symid) = table.insert(name.item.0, parent, arenas.get_item_span(name), content) else {
        diagnostics.duplicate_definition(arenas, name);
        return Err(());
    };

    Ok(symid)
}

pub fn evaluate_net_msb_lsb<'a>(
    gl: &mut GlobalContext,
    arenas: &AstArenas,

    id: AstId<'a, Range<'a>>,

    scope: SymbolId,
    table: &VSymbolTable,
    diagnostics: &mut Diagnostics,
) -> Result<(VectorTransform, VectorSize), ()> {
    let (msb, lsb, size) = eval_constant_range(gl, arenas, scope, table, diagnostics, id)?;
    let Some(transform) = VectorTransform::from_msb_lsb(msb, lsb) else {
        diagnostics.not_yet_implemented(arenas.get_span(id), "msb or lsb out-of-range");
        return Err(());
    };
    Ok((transform, size))
}

pub fn port_declaration_to_info<'a>(
    gl: &mut GlobalContext,
    arenas: &'a AstArenas,

    id: AstId<'a, PortDeclaration<'a>>,

    parent: SymbolId,
    table: &VSymbolTable,
    diagnostics: &mut Diagnostics,
) -> Result<
    (
        SignalKind,
        VType,
        VectorTransform,
        ConnectionDirection,
        AstIdRange<'a, Identifier>,
    ),
    (),
> {
    use ConnectionDirection as D;
    let net_kind = |net_type: Option<NetType>| {
        SignalKind::Net(net_type.map_or(NetResolution::Wire, NetResolution::from_net_type))
    };
    let (kind, direction, range, signed, identifiers) = match &*id {
        PortDeclaration::Inout(inout) => (
            net_kind(inout.net_type.map(|net_type| net_type.item)),
            D::Both,
            inout.range,
            inout.signed,
            inout.port_identifiers,
        ),
        PortDeclaration::Input(input) => (
            net_kind(input.net_type.map(|net_type| net_type.item)),
            D::In,
            input.range,
            input.signed,
            input.port_identifiers,
        ),
        PortDeclaration::Output(output) => {
            // `output reg`, `output integer` and `output time` declare a variable, every other
            // port form declares a net.
            let kind = match output.net.map(|net| net.item) {
                Some(OutputNet::Register | OutputNet::Integer | OutputNet::Time) => {
                    SignalKind::Variable
                }
                Some(OutputNet::NetType(net_type)) => net_kind(Some(net_type)),
                None => net_kind(None),
            };
            (
                kind,
                D::Out,
                output.range,
                output.signed,
                output.identifiers,
            )
        }
    };

    let (transform, size) = match range {
        None => (VectorTransform::default(), SCALAR_VSIZE),
        Some(range) => evaluate_net_msb_lsb(gl, arenas, range, parent, table, diagnostics)?,
    };

    let ty = VType::net(size, signed);
    Ok((kind, ty, transform, direction, identifiers))
}

fn new_terminals(
    gl: &mut GlobalContext,
    mode: LogicMode,
    arenas: &AstArenas,
    ty: &VType,
    dims: &[ArrayDim],
    name: AstItem<Identifier>,
    initialize: Option<VValue>,
    kind: SignalKind,
) -> Terminals {
    let mut size = ty.bit_length();
    for dim in dims {
        size = size.checked_mul(dim.num_elements).unwrap();
    }
    let origin = arenas.get_item_span(name);
    let name = arenas.ident_table[name.item.0].to_string();

    let name = format!("{name}/{}", gl.signals.len());

    let initialize = initialize.map(|i| i.into_bits());
    // The initial value of a net is decided by the driver resolution.
    let mut flags = SignalFlags::EMPTY;
    flags.set(
        SignalFlags::POKE_T0,
        kind == SignalKind::Variable
            && (mode.is_two_value()
                || initialize
                    .as_ref()
                    .is_some_and(|v| v.count_unknown() != v.size().get())),
    );

    let signal = gl.signals.insert(Signal {
        name,
        size,
        initialize,
        flags,
        mode,
        origin,
    });

    Terminals {
        width: size,
        specify: None,
        ba: signal,
        nba: None,
    }
}

pub fn eval_constant_range<'a>(
    gl: &GlobalContext,
    arenas: &'a AstArenas,
    scope: SymbolId,
    table: &VSymbolTable,
    diagnostics: &mut Diagnostics,
    ast_range: AstId<'a, Range<'a>>,
) -> Result<(i64, i64, VectorSize), ()> {
    let range = ast_range;
    let msb = eval_constant_expr(gl, arenas, table, scope, diagnostics, range.msb, None);
    let lsb = eval_constant_expr(gl, arenas, table, scope, diagnostics, range.lsb, None);

    let (
        Ok(VValue::UnsignedNet(msb) | VValue::SignedNet(msb)),
        Ok(VValue::UnsignedNet(lsb) | VValue::SignedNet(lsb)),
    ) = (msb, lsb)
    else {
        diagnostics.not_yet_implemented(arenas.get_span(ast_range), "Invalid input type for range");
        return Err(());
    };
    let msb = msb.as_i64().unwrap();
    let lsb = lsb.as_i64().unwrap();
    let width = u32::try_from(msb.abs_diff(lsb)).ok();
    let width = width.and_then(|w| w.checked_add(1));
    let width = width.and_then(VectorSize::new);
    let Some(width) = width else {
        let tr = arenas.get_span(range.msb) | arenas.get_span(range.lsb);
        diagnostics.net_width_overflow(tr);
        return Err(());
    };
    Ok((msb, lsb, width))
}

pub fn dims_to_array_elab<'a>(
    gl: &GlobalContext,
    arenas: &'a AstArenas,
    scope: SymbolId,
    table: &VSymbolTable,
    diagnostics: &mut Diagnostics,
    dimensions: AstIdRange<'a, Dimension<'a>>,
) -> Result<Vec<ArrayDim>, ()> {
    let mut dims = Vec::with_capacity(dimensions.len());
    for dim in dimensions.iter() {
        let Dimension { lhs, rhs } = &*dim;
        let lhs = eval_constant_expr(gl, arenas, table, scope, diagnostics, *lhs, None);
        let rhs = eval_constant_expr(gl, arenas, table, scope, diagnostics, *rhs, None);

        let lhs = lhs?.into_bits().as_i64().unwrap();
        let rhs = rhs?.into_bits().as_i64().unwrap();

        let offset = lhs.min(rhs);
        let num_elements = lhs.abs_diff(rhs) + 1;
        let Some(num_elements) = u32::try_from(num_elements).ok().and_then(VectorSize::new) else {
            diagnostics.not_yet_implemented(arenas.get_span(dim), "array overflow");
            return Err(());
        };
        dims.push(ArrayDim {
            offset,
            num_elements,
        });
    }
    Ok(dims)
}
