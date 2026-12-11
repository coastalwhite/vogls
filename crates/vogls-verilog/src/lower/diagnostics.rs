use std::fmt;

use vogls_ir::token_range::TokenRange;

use crate::ast::{AstItem, Identifier};
use crate::elaborate::ModuleSymbol;
use crate::elaborate::NetResolution;
use crate::parser::{AstArenas, ReportKind, SpanError};
use crate::tokenizer::Tokenized;
use vogls_frontend::ident_table::IdentId;

use super::VType;

#[derive(Clone, Debug)]
pub enum LowerErrorReason {
    VariableNotFound(IdentId),
    PortNotFound(IdentId),
    PortNotDefined(IdentId),
    NotYetImplemented(&'static str),
    OutputExprNotAllowed,
    InvalidNumArguments(String),
    DuplicateDefinition(IdentId),
    ModuleNotFound(IdentId),
    UdpNotFound(IdentId),
    NetWidthOverflow,
    ZeroWidthNet,
    IfnoneWithUnconditionalPath,
    GenvarNotInteger,
    GenvarValueRepeated(i64),
    /// A hierarchical name continues into an array of instances without selecting one.
    ScopeIndexRequired(IdentId),
    /// A hierarchical name indexes a scope that is not an array of instances.
    ScopeNotIndexable(IdentId),
    ScopeIndexOutOfRange(IdentId, i64),
    ScopeIndexNotInteger,
    /// An ordered parameter value assignment has more values than the module has parameters.
    TooManyParameterValues {
        values: usize,
        parameters: usize,
    },
    /// A terminal of an array of `instances` gate instances has `width` bits, not `1` or
    /// `instances`.
    GateArrayTerminalWidth {
        width: u32,
        instances: u32,
    },
    MixedNetResolution(NetResolution, NetResolution),
    UwireMultipleDrivers,
    MemoryNotAVariable(&'static str),
    SdfParse(String, String),
    SdfNotAnInstance(String),
    SdfCelltypeMismatch(String, IdentId, IdentId),
    SdfDividerMismatch(char, char),
    SdfUnknownScope(String),
    SdfPortSelectOutOfRange(String),
}

#[derive(Debug, Default)]
pub struct Diagnostics {
    pub errors: Vec<(TokenRange, LowerErrorReason, Vec<String>)>,
    pub warnings: Vec<(TokenRange, String)>,
}

impl Diagnostics {
    pub fn var_not_found(&mut self, arenas: &AstArenas, ident: AstItem<Identifier>) {
        self.errors.push((
            arenas.get_item_span(ident),
            LowerErrorReason::VariableNotFound(ident.item.0),
            Vec::new(),
        ));
    }

    pub fn port_not_found(
        &mut self,
        arenas: &AstArenas,
        _io: &ModuleSymbol,
        ident: AstItem<Identifier>,
    ) {
        // @TODO
        // let context = format!(
        //     "available ports: {:?}",
        //     io.ports
        //         .iter()
        //         .map(|(i, _)| *s)
        //         .collect::<Vec<&str>>()
        // );
        self.errors.push((
            arenas.get_item_span(ident),
            LowerErrorReason::PortNotFound(ident.item.0),
            vec![],
        ));
    }

    pub fn not_yet_implemented(&mut self, tr: TokenRange, reason: &'static str) {
        self.errors
            .push((tr, LowerErrorReason::NotYetImplemented(reason), Vec::new()));
    }
    pub fn invalid_num_arguments(&mut self, tr: TokenRange, reason: impl Into<String>) {
        self.errors.push((
            tr,
            LowerErrorReason::InvalidNumArguments(reason.into()),
            Vec::new(),
        ));
    }

    pub fn warn_not_yet_implemented(&mut self, tr: TokenRange, reason: &'static str) {
        self.warnings
            .push((tr, format!("not yet implemented: {reason}")));
    }

    pub fn warn_assign_type_mismatch(&mut self, tr: TokenRange, dst: VType, src: VType) {
        self.warnings
            .push((tr, format!("assign type mismatch: {dst:?} <- {src:?}")));
    }

    pub fn output_expr_not_allowed(&mut self, tr: TokenRange) {
        self.errors
            .push((tr, LowerErrorReason::OutputExprNotAllowed, Vec::new()));
    }

    pub fn port_not_defined(&mut self, arenas: &AstArenas, port_ident: AstItem<Identifier>) {
        self.errors.push((
            arenas.get_item_span(port_ident),
            LowerErrorReason::PortNotDefined(port_ident.item.0),
            Vec::new(),
        ));
    }

    pub fn duplicate_definition(&mut self, arenas: &AstArenas, ident: AstItem<Identifier>) {
        self.errors.push((
            arenas.get_item_span(ident),
            LowerErrorReason::DuplicateDefinition(ident.item.0),
            Vec::new(),
        ));
    }

    pub fn module_not_found(&mut self, arenas: &AstArenas, ident: AstItem<Identifier>) {
        self.errors.push((
            arenas.get_item_span(ident),
            LowerErrorReason::ModuleNotFound(ident.item.0),
            Vec::new(),
        ));
    }

    pub fn udp_not_found(&mut self, arenas: &AstArenas, ident: AstItem<Identifier>) {
        self.errors.push((
            arenas.get_item_span(ident),
            LowerErrorReason::UdpNotFound(ident.item.0),
            Vec::new(),
        ));
    }

    pub fn net_width_overflow(&mut self, at: TokenRange) {
        self.errors
            .push((at, LowerErrorReason::NetWidthOverflow, Vec::new()));
    }
    pub fn zero_width_net(&mut self, at: TokenRange) {
        self.errors
            .push((at, LowerErrorReason::ZeroWidthNet, Vec::new()));
    }
    /// A net resolved as `net` is connected bidirectionally to nets resolved as `other`.
    pub fn mixed_net_resolution(
        &mut self,
        at: TokenRange,
        net: NetResolution,
        other: NetResolution,
    ) {
        self.errors.push((
            at,
            LowerErrorReason::MixedNetResolution(net, other),
            Vec::new(),
        ));
    }
    pub fn uwire_multiple_drivers(&mut self, at: TokenRange) {
        self.errors
            .push((at, LowerErrorReason::UwireMultipleDrivers, Vec::new()));
    }
    pub fn memory_not_a_variable(&mut self, at: TokenRange, task: &'static str) {
        self.errors
            .push((at, LowerErrorReason::MemoryNotAVariable(task), Vec::new()));
    }
    pub fn genvar_not_integer(&mut self, at: TokenRange) {
        self.errors
            .push((at, LowerErrorReason::GenvarNotInteger, Vec::new()));
    }
    pub fn genvar_value_repeated(&mut self, at: TokenRange, value: i64) {
        self.errors
            .push((at, LowerErrorReason::GenvarValueRepeated(value), Vec::new()));
    }
    pub fn scope_index_required(&mut self, arenas: &AstArenas, ident: AstItem<Identifier>) {
        self.errors.push((
            arenas.get_item_span(ident),
            LowerErrorReason::ScopeIndexRequired(ident.item.0),
            Vec::new(),
        ));
    }
    pub fn scope_not_indexable(&mut self, arenas: &AstArenas, ident: AstItem<Identifier>) {
        self.errors.push((
            arenas.get_item_span(ident),
            LowerErrorReason::ScopeNotIndexable(ident.item.0),
            Vec::new(),
        ));
    }
    pub fn scope_index_out_of_range(&mut self, at: TokenRange, ident: IdentId, index: i64) {
        self.errors.push((
            at,
            LowerErrorReason::ScopeIndexOutOfRange(ident, index),
            Vec::new(),
        ));
    }
    pub fn scope_index_not_integer(&mut self, at: TokenRange) {
        self.errors
            .push((at, LowerErrorReason::ScopeIndexNotInteger, Vec::new()));
    }
    pub fn too_many_parameter_values(&mut self, at: TokenRange, values: usize, parameters: usize) {
        self.errors.push((
            at,
            LowerErrorReason::TooManyParameterValues { values, parameters },
            Vec::new(),
        ));
    }
    pub fn gate_array_terminal_width(&mut self, at: TokenRange, width: u32, instances: u32) {
        self.errors.push((
            at,
            LowerErrorReason::GateArrayTerminalWidth { width, instances },
            Vec::new(),
        ));
    }
    pub fn ifnone_with_unconditional_path(&mut self, at: TokenRange) {
        self.errors.push((
            at,
            LowerErrorReason::IfnoneWithUnconditionalPath,
            Vec::new(),
        ));
    }

    pub fn report<'a>(
        &'a self,
        tokens: &'a Tokenized,
        arenas: &'a AstArenas,
    ) -> DiagnosticsReport<'a> {
        DiagnosticsReport(self, tokens, arenas)
    }

    pub fn report_warnings<'a>(&'a self, tokens: &'a Tokenized) -> WarningsReport<'a> {
        WarningsReport::new(&self.warnings, tokens)
    }
}

pub struct WarningsReport<'a>(&'a [(TokenRange, String)], &'a Tokenized);

impl<'a> WarningsReport<'a> {
    pub fn new(warnings: &'a [(TokenRange, String)], tokens: &'a Tokenized) -> Self {
        Self(warnings, tokens)
    }
}

impl<'a> fmt::Display for WarningsReport<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (location, warning) in self.0 {
            SpanError {
                spans: &self.1.spans,
                file_idxs: &self.1.file_idxs,
                paths: &self.1.paths,
                contents: &self.1.contents,
                error: warning,
                kind: ReportKind::Warning,
                code: None,
                location: *location,
            }
            .fmt(f)?;
        }

        Ok(())
    }
}

pub struct DiagnosticsReport<'a>(&'a Diagnostics, &'a Tokenized, &'a AstArenas);

impl<'a> fmt::Display for DiagnosticsReport<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.report_warnings(self.1).fmt(f)?;

        for (location, err, _context) in &self.0.errors {
            SpanError {
                spans: &self.1.spans,
                file_idxs: &self.1.file_idxs,
                paths: &self.1.paths,
                contents: &self.1.contents,
                error: LowerErrorDisplay {
                    error: err,
                    arenas: self.2,
                },
                kind: ReportKind::Error,
                code: None,
                location: *location,
            }
            .fmt(f)?;
        }

        Ok(())
    }
}

struct LowerErrorDisplay<'a> {
    error: &'a LowerErrorReason,
    arenas: &'a AstArenas,
}

impl<'a> fmt::Display for LowerErrorDisplay<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ident_table = &self.arenas.ident_table;
        match self.error {
            LowerErrorReason::VariableNotFound(iid) => {
                write!(f, "variable `{}` not found", &ident_table[*iid])
            }
            LowerErrorReason::PortNotFound(iid) => {
                write!(f, "port `{}` not found", &ident_table[*iid])
            }
            LowerErrorReason::PortNotDefined(iid) => {
                write!(f, "port `{}` is not defined", &ident_table[*iid])
            }
            LowerErrorReason::NotYetImplemented(reason) => {
                write!(f, "not yet implemented or no specialized error: {reason}")
            }
            LowerErrorReason::OutputExprNotAllowed => write!(f, "not allowed as output expression"),
            LowerErrorReason::InvalidNumArguments(_) => write!(f, "invalid number of arguments"),
            LowerErrorReason::DuplicateDefinition(iid) => {
                write!(f, "duplication definition of `{}`", &ident_table[*iid])
            }
            LowerErrorReason::ModuleNotFound(iid) => {
                write!(f, "module `{}` is not found", &ident_table[*iid])
            }
            LowerErrorReason::UdpNotFound(iid) => {
                write!(f, "UDP `{}` is not found", &ident_table[*iid])
            }
            LowerErrorReason::NetWidthOverflow => write!(f, "bit length overflow"),
            LowerErrorReason::ZeroWidthNet => write!(f, "zero bit length"),
            LowerErrorReason::IfnoneWithUnconditionalPath => write!(
                f,
                "`ifnone` path combined with an unconditional path for the same module path"
            ),
            LowerErrorReason::GenvarNotInteger => {
                write!(f, "genvar is not an integer, it contains `x` or `z` bits")
            }
            LowerErrorReason::GenvarValueRepeated(value) => {
                write!(f, "genvar takes the value `{value}` more than once")
            }
            LowerErrorReason::ScopeIndexRequired(iid) => write!(
                f,
                "`{}` is an array of instances, select an instance with an index",
                &ident_table[*iid]
            ),
            LowerErrorReason::ScopeNotIndexable(iid) => {
                write!(f, "`{}` is not an array of instances", &ident_table[*iid])
            }
            LowerErrorReason::ScopeIndexOutOfRange(iid, index) => write!(
                f,
                "`{}` has no instance with index `{index}`",
                &ident_table[*iid]
            ),
            LowerErrorReason::ScopeIndexNotInteger => {
                write!(f, "instance index is not an integer")
            }
            LowerErrorReason::TooManyParameterValues { values, parameters } => write!(
                f,
                "{values} parameter values given, but the module has only {parameters} parameters"
            ),
            LowerErrorReason::GateArrayTerminalWidth { width, instances } => write!(
                f,
                "a terminal of {width} bits cannot be connected to an array of {instances} instances, it must have 1 or {instances} bits"
            ),
            LowerErrorReason::MixedNetResolution(net, other) => write!(
                f,
                "this `{net}` net is connected bidirectionally to a `{other}` net, nets of different types cannot be resolved together"
            ),
            LowerErrorReason::UwireMultipleDrivers => {
                write!(f, "a `uwire` net cannot have multiple drivers")
            }
            LowerErrorReason::MemoryNotAVariable(task) => {
                write!(f, "the memory of `{task}` must be a variable, not a net")
            }
            LowerErrorReason::SdfParse(path, error) => {
                write!(f, "failed to parse SDF file `{path}`: {error}")
            }
            LowerErrorReason::SdfNotAnInstance(path) => {
                write!(f, "SDF instance `{path}` is not a module instance")
            }
            LowerErrorReason::SdfCelltypeMismatch(path, celltype, module) => write!(
                f,
                "SDF instance `{path}` has CELLTYPE `{}`, but is an instance of module `{}`",
                &ident_table[*celltype], &ident_table[*module]
            ),
            LowerErrorReason::SdfDividerMismatch(expected, found) => write!(
                f,
                "SDF hierarchical path uses divider `{found}`, but the header DIVIDER is `{expected}`"
            ),
            LowerErrorReason::SdfPortSelectOutOfRange(port) => {
                write!(f, "SDF port `{port}` selects bits outside of the net")
            }
            LowerErrorReason::SdfUnknownScope(scope) => {
                write!(
                    f,
                    "SDF scope `{scope}` is not a module instance in the design"
                )
            }
        }
    }
}
