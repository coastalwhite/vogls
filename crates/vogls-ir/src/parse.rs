use std::fmt;
use std::num::NonZeroU32;

use hashbrown::hash_map::Entry;
use vogls_bits::{Bits, VectorSize};
use vogls_utils::{VgHashMap, VgHashSet};

use crate::dyn_format_string::{DynFormatArgument, DynFormatString};
use crate::token_range::TokenRange;
use crate::{
    BasicBlock, BasicBlockKey, BasicBlockTerminator, BinaryImmOp, BinaryOp, GlobalContext,
    Instruction, IntrinsicOp, LogicMode, Offset, ProcessKey, ProcessKind, Region, ResizeOp,
    SCALAR_VSIZE, SelectImmArm, SelectMerge, ShiftImmOp, Signal, SignalBounds, SignalFlags,
    SignalKey, SignalSlice, TIME_VSIZE, TemporalRegionKey, Time, UnaryOp, VariableKey,
    WatchCondition, WatchEdge,
};

#[derive(Debug)]
pub struct ParseError {
    at: usize,
    error: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { at, error } = self;
        write!(f, "{at}: {error}")
    }
}
impl std::error::Error for ParseError {}

pub struct Cursor<'a> {
    content: &'a str,
    offset: usize,
}

impl<'a> Cursor<'a> {
    pub const fn new(content: &'a str) -> Self {
        Self { content, offset: 0 }
    }

    pub fn trim_cursor(&mut self) {
        let bs = self.content.as_bytes();
        while self.offset < bs.len() {
            while bs
                .get(self.offset)
                .is_some_and(|&b| b.is_ascii_whitespace())
            {
                self.offset += 1;
            }
            if !bs[self.offset..].starts_with(b"//") {
                break;
            }
            self.offset += 2;
            let rem = &bs[self.offset..];
            self.offset += rem.iter().position(|b| *b == b'\n').unwrap_or(rem.len());
        }
    }

    fn starts_with(&self, pat: &str) -> bool {
        self.content[self.offset..].starts_with(pat)
    }

    fn is_empty(&self) -> bool {
        self.offset >= self.content.len()
    }
    fn expect_keyword(&mut self, keyword: &str) -> Result<(), Box<ParseError>> {
        let start_offset = self.offset;
        if take_ident(self.content, &mut self.offset).is_none_or(|ident| ident != keyword) {
            return Err(Box::new(ParseError {
                at: start_offset,
                error: format!(
                    "expected '{keyword}', got: '{:?}'",
                    self.content[self.offset..].chars().next()
                ),
            }));
        }
        Ok(())
    }

    fn take_ident(&mut self) -> Result<&'a str, Box<ParseError>> {
        take_ident(self.content, &mut self.offset).ok_or_else(|| {
            Box::new(ParseError {
                at: self.offset,
                error: format!(
                    "expected ident, got: '{:?}'",
                    self.content[self.offset..].chars().next()
                ),
            })
        })
    }

    fn expect_char(&mut self, c: char) -> Result<(), Box<ParseError>> {
        self.next_if_equals(c).then_some(()).ok_or_else(|| {
            Box::new(ParseError {
                at: self.offset,
                error: format!(
                    "expected '{c}', got: '{:?}'",
                    self.content[self.offset..].chars().next()
                ),
            })
        })
    }

    fn next_if_equals(&mut self, c: char) -> bool {
        if self.content[self.offset..].starts_with(c) {
            self.offset += c.len_utf8();
            true
        } else {
            false
        }
    }

    fn is_next_equal_to(&self, c: char) -> bool {
        self.content[self.offset..].starts_with(c)
    }
}

impl ParseError {
    pub fn expected_keyword(at: usize, keyword: &'static str) -> Self {
        Self {
            at,
            error: format!("expected keyword: {keyword}"),
        }
    }

    fn overflow(at: usize) -> ParseError {
        Self {
            at,
            error: "overflow".to_string(),
        }
    }
}

fn take_ident<'a>(s: &'a str, offset: &mut usize) -> Option<&'a str> {
    let start = *offset;
    let bs = s.as_bytes();
    if !bs
        .get(*offset)
        .is_some_and(|b| b.is_ascii_alphabetic() || matches!(b, b'_'))
    {
        return None;
    }
    *offset += 1;
    while bs
        .get(*offset)
        .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'/' | b'-' | b'.'))
    {
        *offset += 1;
    }

    Some(&s[start..*offset])
}

pub fn parse(s: &str, gl: &mut GlobalContext) -> Result<(), Box<ParseError>> {
    let c = &mut Cursor::new(s);
    let mut symbols = Symbols {
        variables: Default::default(),
        signals: Default::default(),
        bbs: Default::default(),
        var_sizes: Default::default(),
    };

    c.trim_cursor();
    while c.starts_with("signal") {
        parse_signal_definition(c, &mut symbols, gl)?;
        c.trim_cursor();
    }

    while !c.is_empty() {
        parse_process(c, &mut symbols, gl)?;
        c.trim_cursor();
    }

    Ok(())
}

#[derive(Debug)]
enum VarSize {
    Unresolved(Instruction),
    Resolved(LogicMode, VectorSize),
}

struct Symbols<'a> {
    variables: VgHashMap<&'a str, (bool, VariableKey)>,
    signals: VgHashMap<&'a str, SignalKey>,
    bbs: VgHashMap<&'a str, (bool, BasicBlockKey)>,
    var_sizes: VgHashMap<u64, VarSize>,
}

fn parse_signal_definition<'a>(
    c: &mut Cursor<'a>,
    symbols: &mut Symbols<'a>,
    gl: &mut GlobalContext,
) -> Result<(), Box<ParseError>> {
    c.trim_cursor();
    c.expect_keyword("signal")?;
    c.expect_char('[')?;
    let mode;
    if c.starts_with("tv") {
        mode = LogicMode::TwoValue;
        _ = c.expect_keyword("tv");
    } else if c.starts_with("fv") {
        mode = LogicMode::FourValue;
        _ = c.expect_keyword("fv");
    } else {
        return Err(Box::new(ParseError {
            at: c.offset,
            error: "signal does not have a mode.".to_string(),
        }));
    }
    c.expect_char(']')?;

    c.trim_cursor();
    let name = c.take_ident()?;
    c.trim_cursor();
    c.expect_char(':')?;
    c.trim_cursor();
    let size = parse_nonzero_u32(c)?;

    c.trim_cursor();
    let mut initialize = None;
    if c.next_if_equals('=') {
        c.trim_cursor();
        initialize = Some(parse_imm(c)?);
    }

    // The flags that cannot be derived from the definition, e.g. `signal[tv] a: 8 @probe @drive`.
    let mut flags = SignalFlags::EMPTY;
    c.trim_cursor();
    // An `@[` is not a flag, but the attribute of the process that follows the signals.
    while c.is_next_equal_to('@') && !c.starts_with("@[") {
        let at = c.offset;
        c.expect_char('@')?;
        let flag = match c.take_ident()? {
            "probe" => SignalFlags::EXT_PROBE,
            "drive" => SignalFlags::EXT_DRIVE,
            flag => {
                return Err(Box::new(ParseError {
                    at,
                    error: format!("unknown signal flag '@{flag}'"),
                }));
            }
        };
        flags.set(flag, true);
        c.trim_cursor();
    }
    flags.set(
        SignalFlags::POKE_T0,
        mode.is_two_value()
            || initialize
                .as_ref()
                .is_some_and(|v| v.count_unknown() != v.size().get()),
    );

    if symbols
        .signals
        .insert(
            name,
            gl.signals.insert(Signal {
                name: name.to_string(),
                size,
                flags,
                initialize,
                mode,
                origin: TokenRange::default(),
            }),
        )
        .is_some()
    {
        return Err(Box::new(ParseError {
            at: c.offset,
            error: "duplicate signal".to_string(),
        }));
    }
    Ok(())
}

fn parse_process<'a>(
    c: &mut Cursor<'a>,
    symbols: &mut Symbols<'a>,
    gl: &mut GlobalContext,
) -> Result<ProcessKey, Box<ParseError>> {
    // The conditions of a standing process, as an attribute: `@[standing($a, $b)]`.
    c.trim_cursor();
    let mut standing = None;
    if c.next_if_equals('@') {
        c.expect_char('[')?;
        c.trim_cursor();
        c.expect_keyword("standing")?;
        c.trim_cursor();
        c.expect_char('(')?;
        c.trim_cursor();
        let mut conditions = Vec::new();
        if !c.is_next_equal_to(')') {
            conditions.push(parse_watch_condition(c, symbols, gl)?);
            c.trim_cursor();
            while c.next_if_equals(',') {
                c.trim_cursor();
                conditions.push(parse_watch_condition(c, symbols, gl)?);
                c.trim_cursor();
            }
        }
        c.expect_char(')')?;
        c.trim_cursor();
        c.expect_char(']')?;
        WatchCondition::canonicalize(&mut conditions);
        standing = Some(conditions.into_boxed_slice());
    }

    c.trim_cursor();
    c.expect_keyword("proc")?;

    c.trim_cursor();
    let kind = match c.take_ident()? {
        "assign" => ProcessKind::Assign,
        "always" => ProcessKind::Always,
        "initial" => ProcessKind::Initial,
        "fuse" => ProcessKind::Fuse,
        "specify" => ProcessKind::Specify,
        _ => ProcessKind::Other,
    };

    c.trim_cursor();
    c.expect_char('{')?;

    c.trim_cursor();

    let mut regions = Vec::new();

    symbols.bbs.clear();
    symbols.variables.clear();
    symbols.var_sizes.clear();

    let mut current_tr = TemporalRegionKey::default();

    while !c.next_if_equals('}') {
        let (ident, is_new_temporal_region) = if c.next_if_equals('*') {
            (c.take_ident()?, true)
        } else if c.next_if_equals('.') {
            (c.take_ident()?, false)
        } else {
            return Err(Box::new(ParseError {
                at: c.offset,
                error: "expected '*' or '.'".to_string(),
            }));
        };

        if symbols.bbs.is_empty() && !is_new_temporal_region {
            return Err(Box::new(ParseError {
                at: c.offset,
                error: format!("first basic block '{ident}' should define a temporal region"),
            }));
        }

        let bb_key = match symbols.bbs.entry(ident) {
            Entry::Occupied(mut entry) => {
                if entry.get().0 {
                    return Err(Box::new(ParseError {
                        at: c.offset,
                        error: "basic block '{ident}' is defined twice".to_string(),
                    }));
                }
                entry.get_mut().0 = true;
                let bb_key = entry.get().1;
                if !is_new_temporal_region && gl.bbs[bb_key].region == TemporalRegionKey(bb_key) {
                    return Err(Box::new(ParseError {
                        at: c.offset,
                        error: format!(
                            "basic block '{ident}' is waited on, so it should define a temporal region"
                        ),
                    }));
                }
                // A temporal region that was referred to before it is defined.
                if is_new_temporal_region {
                    current_tr = TemporalRegionKey(bb_key);
                    regions.push(current_tr);
                }
                gl.bbs[bb_key].region = current_tr;
                bb_key
            }
            Entry::Vacant(entry) => {
                let bb_key = gl
                    .bbs
                    .insert(BasicBlock::empty(TemporalRegionKey::default()));
                if is_new_temporal_region {
                    current_tr = TemporalRegionKey(bb_key);
                    regions.push(current_tr);
                }
                gl.bbs[bb_key].region = current_tr;
                entry.insert((true, bb_key));
                bb_key
            }
        };
        let params = parse_block_params(c)?;
        c.expect_char(':')?;

        parse_bb(c, symbols, gl, bb_key, params)?;
        c.trim_cursor();
    }

    if regions.is_empty() {
        return Err(Box::new(ParseError {
            at: c.offset,
            error: "missing entry basic block".to_string(),
        }));
    }

    for (k, (is_defined, _)) in &symbols.variables {
        if !*is_defined {
            return Err(Box::new(ParseError {
                at: c.offset,
                error: format!("variable '{k}' is used but never defined"),
            }));
        }
    }
    for (k, (is_defined, _)) in &symbols.bbs {
        if !*is_defined {
            return Err(Box::new(ParseError {
                at: c.offset,
                error: format!("basic block '{k}' is used but never defined"),
            }));
        }
    }

    let mut num_unresolved_vars = symbols
        .var_sizes
        .values()
        .filter(|s| matches!(s, VarSize::Unresolved(..)))
        .count();
    while num_unresolved_vars > 0 {
        // @Performance. This is an abomination.
        let keys = symbols
            .var_sizes
            .iter()
            .filter(|(_, s)| matches!(s, VarSize::Unresolved(..)))
            .map(|(k, _)| k)
            .copied()
            .collect::<Vec<_>>();
        let start_length = num_unresolved_vars;
        for key in keys {
            let VarSize::Unresolved(i) = &symbols.var_sizes[&key] else {
                unreachable!();
            };
            use Instruction as I;
            match i {
                I::Constant(..) => unreachable!(),
                I::Unary(_, op, src) => {
                    if let VarSize::Resolved(src_mode, src_size) =
                        symbols.var_sizes[&src.identifier()]
                    {
                        let Some(dst_mode) = op.output_mode(src_mode) else {
                            return Err(Box::new(ParseError {
                                at: c.offset,
                                error: format!("invalid input mode: {src_mode:?}"),
                            }));
                        };
                        symbols
                            .var_sizes
                            .insert(key, VarSize::Resolved(dst_mode, op.output_size(src_size)));
                        num_unresolved_vars -= 1;
                    }
                }
                I::Resize(..) => unreachable!(),
                I::Binary(_, op, lhs, rhs) => {
                    if let VarSize::Resolved(lhs_mode, lhs_size) =
                        symbols.var_sizes[&lhs.identifier()]
                        && let VarSize::Resolved(rhs_mode, rhs_size) =
                            symbols.var_sizes[&rhs.identifier()]
                    {
                        let dst_mode = op.output_mode(lhs_mode, rhs_mode).dst;
                        let Some(dst_size) = op.output_size(lhs_size, rhs_size) else {
                            return Err(Box::new(ParseError {
                                at: c.offset,
                                error: format!("invalid size combination: {lhs_size}, {rhs_size}"),
                            }));
                        };
                        symbols
                            .var_sizes
                            .insert(key, VarSize::Resolved(dst_mode, dst_size));
                        num_unresolved_vars -= 1;
                    }
                }
                I::Select(_, _cond, lhs, rhs, _kind) => {
                    if let VarSize::Resolved(lhs_mode, lhs_size) =
                        symbols.var_sizes[&lhs.identifier()]
                        && let VarSize::Resolved(rhs_mode, rhs_size) =
                            symbols.var_sizes[&rhs.identifier()]
                    {
                        if lhs_mode != rhs_mode {
                            return Err(Box::new(ParseError {
                                at: c.offset,
                                error: format!(
                                    "invalid mode combination: {lhs_mode:?}, {rhs_mode:?}"
                                ),
                            }));
                        };
                        if lhs_size != rhs_size {
                            return Err(Box::new(ParseError {
                                at: c.offset,
                                error: format!("invalid size combination: {lhs_size}, {rhs_size}"),
                            }));
                        };
                        symbols
                            .var_sizes
                            .insert(key, VarSize::Resolved(lhs_mode, lhs_size));
                        num_unresolved_vars -= 1;
                    }
                }
                I::SelectImm(_, cond, src, imm, _, kind) => {
                    if let Some(mode) = select_imm_mode(symbols, *cond, *src, *kind) {
                        symbols
                            .var_sizes
                            .insert(key, VarSize::Resolved(mode, imm.size()));
                        num_unresolved_vars -= 1;
                    }
                }
                I::BinaryImm(_, op, lhs, rhs) => {
                    if let VarSize::Resolved(lhs_mode, lhs_size) =
                        symbols.var_sizes[&lhs.identifier()]
                    {
                        let rhs_size = rhs.size();
                        let rhs_mode = if rhs.contains_special() {
                            LogicMode::FourValue
                        } else {
                            LogicMode::TwoValue
                        };
                        let dst_mode = op.output_mode(lhs_mode, rhs_mode).dst;
                        let Some(dst_size) = op.output_size(lhs_size, rhs_size) else {
                            return Err(Box::new(ParseError {
                                at: c.offset,
                                error: format!("invalid size combination: {lhs_size}, {rhs_size}"),
                            }));
                        };
                        symbols
                            .var_sizes
                            .insert(key, VarSize::Resolved(dst_mode, dst_size));
                        num_unresolved_vars -= 1;
                    }
                }
                I::Slice(..) => unreachable!(),
                I::SliceImm(dst, src, _) => {
                    if let VarSize::Resolved(src_mode, _) = symbols.var_sizes[&src.identifier()] {
                        let dst_size = gl.vars.size(*dst);
                        symbols
                            .var_sizes
                            .insert(key, VarSize::Resolved(src_mode, dst_size));
                        num_unresolved_vars -= 1;
                    }
                }
                I::ShiftImm(_, _, src, _) => {
                    if let VarSize::Resolved(src_mode, src_size) =
                        symbols.var_sizes[&src.identifier()]
                    {
                        symbols
                            .var_sizes
                            .insert(key, VarSize::Resolved(src_mode, src_size));
                        num_unresolved_vars -= 1;
                    }
                }
                I::Intrinsic(_, op, items) => match op.as_ref() {
                    IntrinsicOp::BlackBox => {
                        if let VarSize::Resolved(src_mode, src_size) =
                            symbols.var_sizes[&items[0].identifier()]
                        {
                            symbols
                                .var_sizes
                                .insert(key, VarSize::Resolved(src_mode, src_size));
                            num_unresolved_vars -= 1;
                        }
                    }
                    _ => todo!(),
                },
                I::LastUpdateTime(..) => unreachable!(),
                I::Probe(..) => unreachable!(),
                I::Drive(_, _, src, _, _) | I::ScheduleDrive(_, _, src, ..) => {
                    if let VarSize::Resolved(_, src_size) = symbols.var_sizes[&src.identifier()] {
                        symbols
                            .var_sizes
                            .insert(key, VarSize::Resolved(LogicMode::TwoValue, src_size));
                        num_unresolved_vars -= 1;
                    }
                }
                I::BlockArg(..) => unreachable!(),
            }
        }
        assert!(num_unresolved_vars < start_length);
    }

    // @Performance: Scratchpad these.
    let mut bb_stack = Vec::new();
    let mut bb_seen = VgHashSet::default();

    for tr in &regions {
        // Map each variable to the correct size.
        bb_stack.push(tr.entry());
        bb_seen.insert(tr.entry());
        while let Some(bb_key) = bb_stack.pop() {
            let bb = &mut gl.bbs[bb_key];
            bb.terminator.for_each_non_temporal_bb(|bb| {
                if bb_seen.insert(bb) {
                    bb_stack.push(bb);
                }
            });

            bb.map_vars(|mut v| {
                let VarSize::Resolved(mode, size) = symbols.var_sizes[&v.identifier()] else {
                    unreachable!()
                };
                gl.vars.update(&mut v, mode, size);
                v
            });
        }
    }

    let process = gl.processes.insert(crate::Process {
        standing,
        kind,
        regions,
        origin: TokenRange::default(),
    });

    Ok(process)
}

fn parse_bb<'a>(
    c: &mut Cursor<'a>,
    symbols: &mut Symbols<'a>,
    gl: &mut GlobalContext,
    bb_key: BasicBlockKey,
    params: Box<[(VectorSize, LogicMode)]>,
) -> Result<(), Box<ParseError>> {
    let mut terminator: Option<BasicBlockTerminator> = None;
    let mut instrs: Vec<Instruction> = Vec::new();
    let region = gl.bbs[bb_key].region;

    loop {
        c.trim_cursor();
        if c.is_next_equal_to('}') {
            break;
        }

        let dst = if c.next_if_equals('%') {
            if terminator.is_some() {
                return Err(Box::new(ParseError {
                    at: c.offset,
                    error: "already saw terminator".to_string(),
                }));
            }

            let dst = c.take_ident()?;
            let dst = match symbols.variables.entry(dst) {
                Entry::Occupied(mut entry) => {
                    if entry.get().0 {
                        return Err(Box::new(ParseError {
                            at: c.offset,
                            error: format!("variable '{dst}' is defined twice"),
                        }));
                    }
                    entry.get_mut().0 = true;
                    entry.get().1
                }
                Entry::Vacant(entry) => {
                    let var = gl.vars.insert(LogicMode::TwoValue, SCALAR_VSIZE);
                    entry.insert((true, var));
                    var
                }
            };

            c.trim_cursor();
            c.expect_char('=')?;

            dst
        } else {
            if c.is_next_equal_to('.') || c.is_next_equal_to('*') {
                break;
            }

            gl.vars.insert(LogicMode::TwoValue, SCALAR_VSIZE)
        };

        if let Some(i) = parse_instr(c, symbols, gl, dst, region, &params, &mut terminator)? {
            symbols
                .var_sizes
                .entry(dst.identifier())
                .or_insert_with(|| VarSize::Unresolved(i.clone()));
            instrs.push(i);
        }
    }

    let Some(terminator) = terminator else {
        return Err(Box::new(ParseError {
            at: c.offset,
            error: "missing terminator".to_string(),
        }));
    };
    gl.bbs[bb_key] = crate::BasicBlock {
        instrs,
        terminator,
        region,
        args: params,
    };

    Ok(())
}

fn parse_instr<'a>(
    c: &mut Cursor<'a>,
    symbols: &mut Symbols<'a>,
    gl: &mut GlobalContext,
    dst: VariableKey,
    region: TemporalRegionKey,
    params: &[(VectorSize, LogicMode)],
    terminator: &mut Option<BasicBlockTerminator>,
) -> Result<Option<Instruction>, Box<ParseError>> {
    c.trim_cursor();
    let iname = c.take_ident()?;

    use BasicBlockTerminator as T;
    use BinaryImmOp as BI;
    use BinaryOp as B;
    use ResizeOp as R;
    use ShiftImmOp as SI;
    use UnaryOp as UO;
    let i = match iname {
        "tv.const" => {
            c.trim_cursor();
            let imm = parse_imm(c)?;
            symbols.var_sizes.insert(
                dst.identifier(),
                VarSize::Resolved(LogicMode::TwoValue, imm.size()),
            );
            Instruction::Constant(dst, imm)
        }
        "fv.const" => {
            c.trim_cursor();
            let imm = parse_imm(c)?;
            symbols.var_sizes.insert(
                dst.identifier(),
                VarSize::Resolved(LogicMode::FourValue, imm.size()),
            );
            Instruction::Constant(dst, imm)
        }

        // Unary
        "not" => parse_unary(c, symbols, gl, dst, UO::Not)?,
        "reduce_or" => parse_unary(c, symbols, gl, dst, UO::ReduceOr)?,
        "reduce_and" => parse_unary(c, symbols, gl, dst, UO::ReduceAnd)?,
        "reduce_xor" => parse_unary(c, symbols, gl, dst, UO::ReduceXor)?,
        "leading_zeros" => parse_unary(c, symbols, gl, dst, UO::LeadingZeros)?,
        "tvtofv" => parse_unary(c, symbols, gl, dst, UO::TvToFv)?,
        "fvtotv" => parse_unary(c, symbols, gl, dst, UO::FvToTv)?,

        // Resize
        "truncate" => parse_resize(c, symbols, gl, dst, R::Truncate)?,
        "sign_extend" => parse_resize(c, symbols, gl, dst, R::SignExtend)?,
        "zero_extend" => parse_resize(c, symbols, gl, dst, R::ZeroExtend)?,

        // Binary
        "and" => parse_binary(c, symbols, gl, dst, B::And)?,
        "or" => parse_binary(c, symbols, gl, dst, B::Or)?,
        "xor" => parse_binary(c, symbols, gl, dst, B::Xor)?,
        "andnot" => parse_binary(c, symbols, gl, dst, B::AndNot)?,
        "ornot" => parse_binary(c, symbols, gl, dst, B::OrNot)?,
        "xnor" => parse_binary(c, symbols, gl, dst, B::Xnor)?,
        "add" => parse_binary(c, symbols, gl, dst, B::Add)?,
        "sub" => parse_binary(c, symbols, gl, dst, B::Sub)?,
        "mul" => parse_binary(c, symbols, gl, dst, B::Multiply)?,
        "pow" => parse_binary(c, symbols, gl, dst, B::Power)?,
        "divx" => parse_binary(c, symbols, gl, dst, B::DivideX)?,
        "div0" => parse_binary(c, symbols, gl, dst, B::Divide0)?,
        "remx" => parse_binary(c, symbols, gl, dst, B::ModulusX)?,
        "rem0" => parse_binary(c, symbols, gl, dst, B::Modulus0)?,
        "ule" => parse_binary(c, symbols, gl, dst, B::UnsignedLessEqual)?,
        "lsl" => parse_binary(c, symbols, gl, dst, B::LogicalShiftLeft)?,
        "lsr" => parse_binary(c, symbols, gl, dst, B::LogicalShiftRight)?,
        "asr" => parse_binary(c, symbols, gl, dst, B::ArithmeticShiftRight)?,
        "concat" => parse_binary(c, symbols, gl, dst, B::Concat)?,
        "copyx" => parse_binary(c, symbols, gl, dst, B::CopyX)?,
        "copyz" => parse_binary(c, symbols, gl, dst, B::CopyZ)?,
        "resolvewire" => parse_binary(c, symbols, gl, dst, B::ResolveWire)?,
        "resolvewand" => parse_binary(c, symbols, gl, dst, B::ResolveWand)?,
        "resolvewor" => parse_binary(c, symbols, gl, dst, B::ResolveWor)?,
        "min" => parse_binary(c, symbols, gl, dst, B::Min)?,
        "max" => parse_binary(c, symbols, gl, dst, B::Max)?,
        "ceq" => parse_binary(c, symbols, gl, dst, B::CaseEquality)?,
        "negedge" => parse_binary(c, symbols, gl, dst, B::Negedge)?,

        // BinaryImm
        "andi" => parse_binary_imm(c, symbols, gl, dst, BI::And)?,
        "ori" => parse_binary_imm(c, symbols, gl, dst, BI::Or)?,
        "xori" => parse_binary_imm(c, symbols, gl, dst, BI::Xor)?,
        "addi" => parse_binary_imm(c, symbols, gl, dst, BI::Add)?,
        "subi" => parse_binary_imm(c, symbols, gl, dst, BI::Sub)?,
        "muli" => parse_binary_imm(c, symbols, gl, dst, BI::Multiply)?,
        "powi" => parse_binary_imm(c, symbols, gl, dst, BI::Power)?,
        "divi" => parse_binary_imm(c, symbols, gl, dst, BI::Divide)?,
        "remi" => parse_binary_imm(c, symbols, gl, dst, BI::Modulus)?,
        "revsubi" => parse_binary_imm(c, symbols, gl, dst, BI::RevSub)?,
        "revpowi" => parse_binary_imm(c, symbols, gl, dst, BI::RevPower)?,
        "revdivxi" => parse_binary_imm(c, symbols, gl, dst, BI::RevDivideX)?,
        "revdiv0i" => parse_binary_imm(c, symbols, gl, dst, BI::RevDivide0)?,
        "revremxi" => parse_binary_imm(c, symbols, gl, dst, BI::RevModulusX)?,
        "revrem0i" => parse_binary_imm(c, symbols, gl, dst, BI::RevModulus0)?,
        "ulei" => parse_binary_imm(c, symbols, gl, dst, BI::UnsignedLessEqual)?,
        "ugei" => parse_binary_imm(c, symbols, gl, dst, BI::UnsignedGreaterEqual)?,
        "concati_left" => parse_binary_imm(c, symbols, gl, dst, BI::ConcatLeft)?,
        "concati_right" => parse_binary_imm(c, symbols, gl, dst, BI::ConcatRight)?,
        "mini" => parse_binary_imm(c, symbols, gl, dst, BI::Min)?,
        "maxi" => parse_binary_imm(c, symbols, gl, dst, BI::Max)?,
        "ceqi" => parse_binary_imm(c, symbols, gl, dst, BI::CaseEquality)?,
        "cnei" => parse_binary_imm(c, symbols, gl, dst, BI::CaseInequality)?,

        "slice" => {
            c.trim_cursor();
            let size = parse_braced_size(c)?;
            symbols.var_sizes.insert(
                dst.identifier(),
                VarSize::Resolved(LogicMode::FourValue, size),
            );

            c.trim_cursor();
            let lhs = parse_var(c, symbols, gl)?;

            c.trim_cursor();
            c.expect_char(',')?;

            c.trim_cursor();
            let rhs = parse_var(c, symbols, gl)?;
            Instruction::Slice(dst, lhs, rhs)
        }
        "slicei" => {
            c.trim_cursor();
            let size = parse_braced_size(c)?;
            let mut dst = dst;
            gl.vars.update(&mut dst, LogicMode::TwoValue, size);

            c.trim_cursor();
            let lhs = parse_var(c, symbols, gl)?;

            c.trim_cursor();
            c.expect_char(',')?;

            c.trim_cursor();
            let rhs = parse_u32(c)?;
            Instruction::SliceImm(dst, lhs, rhs)
        }

        "lsli" => parse_shift_imm(c, symbols, gl, dst, SI::LogicalShiftLeft)?,
        "lsri" => parse_shift_imm(c, symbols, gl, dst, SI::LogicalShiftRight)?,
        "asri" => parse_shift_imm(c, symbols, gl, dst, SI::ArithmeticShiftRight)?,

        "select" => {
            c.trim_cursor();
            let cond = parse_var(c, symbols, gl)?;
            c.trim_cursor();
            c.expect_char(',')?;

            c.trim_cursor();
            let truthy = parse_var(c, symbols, gl)?;
            c.trim_cursor();
            c.expect_char(',')?;

            c.trim_cursor();
            let falsy = parse_var(c, symbols, gl)?;

            if let Some(VarSize::Resolved(_, cond_size)) = symbols.var_sizes.get(&cond.identifier())
                && *cond_size != SCALAR_VSIZE
            {
                return Err(Box::new(ParseError {
                    at: c.offset,
                    error: format!("invalid condition: {}", cond_size),
                }));
            }

            if let Some(VarSize::Resolved(truthy_mode, truthy_size)) =
                symbols.var_sizes.get(&truthy.identifier())
                && let Some(VarSize::Resolved(falsy_mode, falsy_size)) =
                    symbols.var_sizes.get(&falsy.identifier())
            {
                if truthy_mode != falsy_mode {
                    return Err(Box::new(ParseError {
                        at: c.offset,
                        error: format!("invalid mode combination: {truthy_mode:?}, {falsy_mode:?}"),
                    }));
                }
                if truthy_size != falsy_size {
                    return Err(Box::new(ParseError {
                        at: c.offset,
                        error: format!("invalid size combination: {truthy_size}, {falsy_size}"),
                    }));
                };
                symbols.var_sizes.insert(
                    dst.identifier(),
                    VarSize::Resolved(*truthy_mode, *truthy_size),
                );
            }

            Instruction::Select(dst, cond, truthy, falsy, SelectMerge::FalseOnSpecial)
        }

        "selecti" | "selecti.merge" => {
            let kind = match iname {
                "selecti.merge" => SelectMerge::Merge,
                _ => SelectMerge::FalseOnSpecial,
            };

            c.trim_cursor();
            let cond = parse_var(c, symbols, gl)?;
            c.trim_cursor();
            c.expect_char(',')?;

            // Exactly one of the arms is an immediate.
            c.trim_cursor();
            let (src, imm, arm) = if c.is_next_equal_to('%') {
                let src = parse_var(c, symbols, gl)?;
                c.trim_cursor();
                c.expect_char(',')?;
                c.trim_cursor();
                (src, parse_imm(c)?, SelectImmArm::Falsy)
            } else {
                let imm = parse_imm(c)?;
                c.trim_cursor();
                c.expect_char(',')?;
                c.trim_cursor();
                (parse_var(c, symbols, gl)?, imm, SelectImmArm::Truthy)
            };

            if let Some(VarSize::Resolved(_, src_size)) = symbols.var_sizes.get(&src.identifier())
                && *src_size != imm.size()
            {
                return Err(Box::new(ParseError {
                    at: c.offset,
                    error: format!("invalid size combination: {src_size}, {}", imm.size()),
                }));
            }

            if let Some(mode) = select_imm_mode(symbols, cond, src, kind) {
                symbols
                    .var_sizes
                    .insert(dst.identifier(), VarSize::Resolved(mode, imm.size()));
            }

            Instruction::SelectImm(dst, cond, src, imm, arm, kind)
        }

        "lupdt" => {
            c.trim_cursor();
            let signal = parse_signal(c, symbols)?;
            symbols.var_sizes.insert(
                dst.identifier(),
                VarSize::Resolved(LogicMode::TwoValue, TIME_VSIZE),
            );
            Instruction::LastUpdateTime(dst, signal)
        }

        "prb" => {
            let mut size = None;
            if c.is_next_equal_to('[') {
                size = Some(parse_braced_size(c)?);
            }
            c.trim_cursor();
            let signal = parse_signal(c, symbols)?;
            let gl_signal = &gl.signals[signal];
            let size = size.unwrap_or(gl_signal.size);
            symbols
                .var_sizes
                .insert(dst.identifier(), VarSize::Resolved(gl_signal.mode, size));

            c.trim_cursor();
            let offset = if c.next_if_equals(',') {
                c.trim_cursor();
                if c.is_next_equal_to('%') {
                    let offset = parse_var(c, symbols, gl)?;
                    symbols.var_sizes.insert(
                        dst.identifier(),
                        VarSize::Resolved(LogicMode::FourValue, size),
                    );
                    Offset::Variable(offset)
                } else {
                    Offset::Constant(parse_u32(c)?)
                }
            } else {
                Offset::Constant(0)
            };
            Instruction::Probe(
                dst,
                signal,
                offset,
                SignalBounds::Constant(SignalSlice::with_end(VectorSize::MAX)),
            )
        }
        "drv" | "drv.inactive" | "drv.nba" => {
            let region = iname
                .strip_prefix("drv.")
                .map(|r| Region::from_name(r).unwrap());
            c.trim_cursor();
            let signal = parse_signal(c, symbols)?;

            c.trim_cursor();
            c.expect_char(',')?;

            c.trim_cursor();
            let src = parse_var(c, symbols, gl)?;

            c.trim_cursor();
            let offset = if c.next_if_equals(',') {
                c.trim_cursor();
                if c.is_next_equal_to('%') {
                    Offset::Variable(parse_var(c, symbols, gl)?)
                } else {
                    Offset::Constant(parse_u32(c)?)
                }
            } else {
                Offset::Constant(0)
            };
            Instruction::drive_in(
                region,
                dst,
                signal,
                src,
                offset,
                SignalBounds::Constant(SignalSlice::with_end(VectorSize::MAX)),
            )
        }

        "vogls.black_box" => {
            c.trim_cursor();
            let src = parse_var(c, symbols, gl)?;
            let op = IntrinsicOp::BlackBox;
            Instruction::Intrinsic(dst, Box::new(op), [src].into())
        }
        "vogls.assert" => {
            c.trim_cursor();
            let dyn_format_string = parse_dyn_format_string(c)?;
            let args = (0..dyn_format_string.arguments().len() + 1)
                .map(|_| {
                    c.trim_cursor();
                    c.expect_char(',')?;
                    c.trim_cursor();
                    parse_var(c, symbols, gl)
                })
                .collect::<Result<Box<[_]>, _>>()?;
            let op = IntrinsicOp::Assert(Box::new(dyn_format_string));

            symbols.var_sizes.insert(
                dst.identifier(),
                VarSize::Resolved(LogicMode::TwoValue, SCALAR_VSIZE),
            );
            Instruction::Intrinsic(dst, Box::new(op), args)
        }
        "vogls.display" => {
            c.trim_cursor();
            let dyn_format_string = parse_dyn_format_string(c)?;
            let args = (0..dyn_format_string.arguments().len())
                .map(|_| {
                    c.trim_cursor();
                    c.expect_char(',')?;
                    c.trim_cursor();
                    parse_var(c, symbols, gl)
                })
                .collect::<Result<Box<[_]>, _>>()?;
            let op = IntrinsicOp::Display(Box::new(dyn_format_string));

            symbols.var_sizes.insert(
                dst.identifier(),
                VarSize::Resolved(LogicMode::TwoValue, SCALAR_VSIZE),
            );
            Instruction::Intrinsic(dst, Box::new(op), args)
        }
        "vogls.finish" => {
            let op = IntrinsicOp::Finish;
            symbols.var_sizes.insert(
                dst.identifier(),
                VarSize::Resolved(LogicMode::TwoValue, SCALAR_VSIZE),
            );
            Instruction::Intrinsic(dst, Box::new(op), [].into())
        }

        "blockarg" => {
            c.trim_cursor();
            let at = c.offset;
            let index = parse_u64(c)?;
            let Some(&(size, mode)) = params.get(index as usize) else {
                return Err(Box::new(ParseError {
                    at,
                    error: format!(
                        "block argument {index} is out of range for {} parameters",
                        params.len()
                    ),
                }));
            };
            symbols
                .var_sizes
                .insert(dst.identifier(), VarSize::Resolved(mode, size));
            Instruction::BlockArg(dst, index)
        }

        "wait" | "varwait" | "waitregion" | "watch" | "jump" | "branch" | "halt"
            if terminator.is_some() =>
        {
            return Err(Box::new(ParseError {
                at: c.offset,
                error: "already saw terminator".to_string(),
            }));
        }

        "wait" => {
            c.trim_cursor();
            c.expect_char('#')?;
            let time = parse_u64(c)?;
            c.trim_cursor();
            c.expect_char(',')?;
            c.trim_cursor();
            let next = parse_temporal_label_ref(c, symbols, gl)?;
            let tr = gl.bbs[next].region;
            if tr.entry() != next {
                return Err(Box::new(ParseError {
                    at: c.offset,
                    error: "Can only wait to root of temporal region.".to_string(),
                }));
            }
            *terminator = Some(T::Wait(tr, Time(time)));
            return Ok(None);
        }
        "varwait" => {
            c.trim_cursor();
            let time = parse_var(c, symbols, gl)?;
            c.trim_cursor();
            c.expect_char(',')?;
            c.trim_cursor();
            let next = parse_temporal_label_ref(c, symbols, gl)?;
            let tr = gl.bbs[next].region;
            if tr.entry() != next {
                return Err(Box::new(ParseError {
                    at: c.offset,
                    error: "Can only wait to root of temporal region.".to_string(),
                }));
            }
            *terminator = Some(T::VariableWait(tr, time));
            return Ok(None);
        }
        "waitregion" => {
            c.trim_cursor();
            let waitregion = parse_u8(c)?;
            c.trim_cursor();
            c.expect_char(',')?;
            c.trim_cursor();
            let next = parse_temporal_label_ref(c, symbols, gl)?;
            let tr = gl.bbs[next].region;
            if tr.entry() != next {
                return Err(Box::new(ParseError {
                    at: c.offset,
                    error: "Can only wait to root of temporal region.".to_string(),
                }));
            }
            *terminator = Some(T::WaitRegion(tr, waitregion));
            return Ok(None);
        }
        "watch" => {
            c.trim_cursor();

            let mut signals = Vec::new();
            c.expect_char('[')?;
            signals.push(parse_watch_condition(c, symbols, gl)?);
            c.trim_cursor();
            while c.next_if_equals(',') {
                signals.push(parse_watch_condition(c, symbols, gl)?);
                c.trim_cursor();
            }
            c.expect_char(']')?;
            c.trim_cursor();

            c.expect_char(',')?;
            c.trim_cursor();
            let next = parse_temporal_label_ref(c, symbols, gl)?;
            let tr = gl.bbs[next].region;
            if tr.entry() != next {
                return Err(Box::new(ParseError {
                    at: c.offset,
                    error: "Can only wait to root of temporal region.".to_string(),
                }));
            }
            WatchCondition::canonicalize(&mut signals);
            *terminator = Some(T::Watch(tr, signals));
            return Ok(None);
        }
        "jump" => {
            c.trim_cursor();
            let next = parse_label_ref(c, symbols, gl, region)?;
            let args = parse_block_args(c, symbols, gl)?;
            *terminator = Some(T::Jump(next, args));
            return Ok(None);
        }
        "branch" => {
            let condition = parse_var(c, symbols, gl)?;
            c.trim_cursor();
            c.expect_char(',')?;
            c.trim_cursor();
            let truthy = parse_label_ref(c, symbols, gl, region)?;
            let truthy_args = parse_block_args(c, symbols, gl)?;
            c.trim_cursor();
            c.expect_char(',')?;
            c.trim_cursor();
            let falsy = parse_label_ref(c, symbols, gl, region)?;
            let falsy_args = parse_block_args(c, symbols, gl)?;
            *terminator = Some(T::Branch(condition, truthy, truthy_args, falsy, falsy_args));
            return Ok(None);
        }
        "halt" => {
            *terminator = Some(T::Halt);
            return Ok(None);
        }
        _ => {
            return Err(Box::new(ParseError {
                at: c.offset,
                error: format!("unknown instruction: '{iname}'"),
            }));
        }
    };
    Ok(Some(i))
}

fn parse_var<'a>(
    c: &mut Cursor<'a>,
    symbols: &mut Symbols<'a>,
    gl: &mut GlobalContext,
) -> Result<VariableKey, Box<ParseError>> {
    c.trim_cursor();
    c.expect_char('%')?;
    let ident = c.take_ident()?;
    let var = symbols
        .variables
        .entry(ident)
        .or_insert_with(|| (false, gl.vars.insert(LogicMode::TwoValue, SCALAR_VSIZE)))
        .1;
    Ok(var)
}

fn parse_signal<'a>(
    c: &mut Cursor<'a>,
    symbols: &Symbols<'a>,
) -> Result<SignalKey, Box<ParseError>> {
    c.trim_cursor();
    c.expect_char('$')?;
    let start_offset = c.offset;
    let ident = c.take_ident()?;
    Ok(*symbols.signals.get(ident).ok_or_else(|| {
        Box::new(ParseError {
            at: start_offset,
            error: format!("unknown signal: '{ident}'"),
        })
    })?)
}

/// Parse one entry of a watch list: a signal, optionally narrowed to `[msb:lsb]` or directed
/// with `[posedge]` / `[negedge]` (plus a bit offset, where the signal is not a scalar).
fn parse_watch_condition<'a>(
    c: &mut Cursor<'a>,
    symbols: &Symbols<'a>,
    gl: &GlobalContext,
) -> Result<WatchCondition, Box<ParseError>> {
    let signal = parse_signal(c, symbols)?;
    if !c.next_if_equals('[') {
        return Ok(WatchCondition::entire_signal(gl, signal));
    }

    c.trim_cursor();
    let directed = if c.starts_with("posedge") {
        Some(WatchEdge::Posedge)
    } else if c.starts_with("negedge") {
        Some(WatchEdge::Negedge)
    } else {
        None
    };

    let condition = match directed {
        Some(edge) => {
            c.expect_keyword(if edge == WatchEdge::Posedge {
                "posedge"
            } else {
                "negedge"
            })?;
            c.trim_cursor();
            // @NOTE: The offset is only spelled out where it is not implied, which is to say for
            // an edge on a single bit of a wider signal.
            let offset = if c.is_next_equal_to(']') {
                0
            } else {
                parse_u32(c)?
            };
            WatchCondition {
                signal,
                edge,
                offset,
            }
        }
        None => {
            let msb = parse_u32(c)?;
            c.trim_cursor();
            c.expect_char(':')?;
            let lsb = parse_u32(c)?;
            let Some(bit_length) = msb.checked_sub(lsb).and_then(|w| VectorSize::new(w + 1)) else {
                return Err(Box::new(ParseError {
                    at: c.offset,
                    error: format!("watch part select [{msb}:{lsb}] is not a valid range"),
                }));
            };
            WatchCondition {
                signal,
                edge: WatchEdge::Any { bit_length },
                offset: lsb,
            }
        }
    };

    c.trim_cursor();
    c.expect_char(']')?;
    Ok(condition)
}

fn parse_imm(c: &mut Cursor) -> Result<Bits, Box<ParseError>> {
    let size = parse_nonzero_u32(c)?;
    c.expect_char('\'')?;
    match c.content.as_bytes()[c.offset] {
        b'h' | b'H' | b'x' | b'X' => {
            c.offset += 1;
            let s = &c.content[c.offset..];
            let length = s
                .find(|c| !matches!(c, 'a'..='f' | 'A'..='F' | 'x' | 'z' | '0'..='9' | '_'))
                .unwrap_or(s.len());
            c.offset += length;
            Bits::parse_hexadecimal(&s[..length], size).map_err(|_| {
                Box::new(ParseError {
                    at: c.offset,
                    error: "invalid hex".to_string(),
                })
            })
        }
        b'b' | b'B' => {
            c.offset += 1;
            let s = &c.content[c.offset..];
            let length = s
                .find(|c| !matches!(c, '0' | '1' | 'x' | 'z' | '_'))
                .unwrap_or(s.len());
            c.offset += length;
            Bits::parse_binary(&s[..length], size).map_err(|_| {
                Box::new(ParseError {
                    at: c.offset,
                    error: "invalid binary".to_string(),
                })
            })
        }
        _ => Err(Box::new(ParseError {
            at: c.offset,
            error: "invalid base".to_string(),
        })),
    }
}

fn parse_u8(c: &mut Cursor) -> Result<u8, Box<ParseError>> {
    c.trim_cursor();
    let start_offset = c.offset;
    let bs = c.content.as_bytes();
    if !bs[c.offset].is_ascii_digit() {
        return Err(Box::new(ParseError {
            at: c.offset,
            error: format!("expected digit, got '{}'", char::from(bs[c.offset])),
        }));
    }

    let mut current = bs[c.offset] - b'0';
    c.offset += 1;
    while bs[c.offset].is_ascii_digit() {
        current = current
            .checked_mul(10)
            .ok_or_else(|| Box::new(ParseError::overflow(start_offset)))?;
        current = current
            .checked_add(bs[c.offset] - b'0')
            .ok_or_else(|| Box::new(ParseError::overflow(start_offset)))?;
        c.offset += 1;
    }
    Ok(current)
}

fn parse_u32(c: &mut Cursor) -> Result<u32, Box<ParseError>> {
    c.trim_cursor();
    let start_offset = c.offset;
    let bs = c.content.as_bytes();
    if !bs[c.offset].is_ascii_digit() {
        return Err(Box::new(ParseError {
            at: c.offset,
            error: format!("expected digit, got '{}'", char::from(bs[c.offset])),
        }));
    }

    let mut current = (bs[c.offset] - b'0') as u32;
    c.offset += 1;
    while bs[c.offset].is_ascii_digit() {
        current = current
            .checked_mul(10)
            .ok_or_else(|| Box::new(ParseError::overflow(start_offset)))?;
        current = current
            .checked_add((bs[c.offset] - b'0') as u32)
            .ok_or_else(|| Box::new(ParseError::overflow(start_offset)))?;
        c.offset += 1;
    }
    Ok(current)
}

fn parse_u64(c: &mut Cursor) -> Result<u64, Box<ParseError>> {
    c.trim_cursor();
    let start_offset = c.offset;
    let bs = c.content.as_bytes();
    if !bs[c.offset].is_ascii_digit() {
        return Err(Box::new(ParseError {
            at: c.offset,
            error: format!("expected digit, got '{}'", char::from(bs[c.offset])),
        }));
    }

    let mut current = (bs[c.offset] - b'0') as u64;
    c.offset += 1;
    while bs[c.offset].is_ascii_digit() {
        current = current
            .checked_mul(10)
            .ok_or_else(|| Box::new(ParseError::overflow(start_offset)))?;
        current = current
            .checked_add((bs[c.offset] - b'0') as u64)
            .ok_or_else(|| Box::new(ParseError::overflow(start_offset)))?;
        c.offset += 1;
    }
    Ok(current)
}

fn parse_nonzero_u32(c: &mut Cursor) -> Result<NonZeroU32, Box<ParseError>> {
    let start_offset = c.offset;
    let num = parse_u32(c)?;
    NonZeroU32::new(num).ok_or_else(|| {
        Box::new(ParseError {
            at: start_offset,
            error: format!("Expected non-zero, got {num}"),
        })
    })
}

fn parse_braced_size(c: &mut Cursor) -> Result<NonZeroU32, Box<ParseError>> {
    c.trim_cursor();
    c.expect_char('[')?;
    c.trim_cursor();
    let size = parse_nonzero_u32(c)?;
    c.trim_cursor();
    c.expect_char(']')?;
    Ok(size)
}

/// Parse the optional parameters of a basic block: `(tv[1], fv[8])`.
fn parse_block_params(
    c: &mut Cursor<'_>,
) -> Result<Box<[(VectorSize, LogicMode)]>, Box<ParseError>> {
    let mut params = Vec::new();
    if !c.next_if_equals('(') {
        return Ok(params.into());
    }
    c.trim_cursor();
    while !c.next_if_equals(')') {
        if !params.is_empty() {
            c.expect_char(',')?;
            c.trim_cursor();
        }
        let at = c.offset;
        let mode = match c.take_ident()? {
            "tv" => LogicMode::TwoValue,
            "fv" => LogicMode::FourValue,
            mode => {
                return Err(Box::new(ParseError {
                    at,
                    error: format!("expected 'tv' or 'fv', got '{mode}'"),
                }));
            }
        };
        let size = parse_braced_size(c)?;
        params.push((size, mode));
        c.trim_cursor();
    }
    Ok(params.into())
}

/// Parse the optional block arguments after the target of a jump: `(%t0, %t1)`.
fn parse_block_args<'a>(
    c: &mut Cursor<'a>,
    symbols: &mut Symbols<'a>,
    gl: &mut GlobalContext,
) -> Result<Box<[VariableKey]>, Box<ParseError>> {
    let mut args = Vec::new();
    if !c.next_if_equals('(') {
        return Ok(args.into());
    }
    c.trim_cursor();
    while !c.next_if_equals(')') {
        if !args.is_empty() {
            c.expect_char(',')?;
            c.trim_cursor();
        }
        args.push(parse_var(c, symbols, gl)?);
        c.trim_cursor();
    }
    Ok(args.into())
}

fn parse_label_ref<'a>(
    c: &mut Cursor<'a>,
    symbols: &mut Symbols<'a>,
    gl: &mut GlobalContext,
    region: TemporalRegionKey,
) -> Result<BasicBlockKey, Box<ParseError>> {
    c.trim_cursor();
    c.expect_char('<')?;
    let name = c.take_ident()?;
    c.expect_char('>')?;
    Ok(symbols
        .bbs
        .entry(name)
        .or_insert_with(|| (false, gl.bbs.insert(BasicBlock::empty(region))))
        .1)
}

/// A reference to the entry of a temporal region. It may be defined later on: it is then created
/// as the entry of its own temporal region.
fn parse_temporal_label_ref<'a>(
    c: &mut Cursor<'a>,
    symbols: &mut Symbols<'a>,
    gl: &mut GlobalContext,
) -> Result<BasicBlockKey, Box<ParseError>> {
    c.trim_cursor();
    c.expect_char('<')?;
    let name = c.take_ident()?;
    c.expect_char('>')?;
    Ok(symbols
        .bbs
        .entry(name)
        .or_insert_with(|| {
            let bb_key = gl
                .bbs
                .insert(BasicBlock::empty(TemporalRegionKey::default()));
            gl.bbs[bb_key].region = TemporalRegionKey(bb_key);
            (false, bb_key)
        })
        .1)
}

fn parse_unary<'a>(
    c: &mut Cursor<'a>,
    symbols: &mut Symbols<'a>,
    gl: &mut GlobalContext,
    dst: VariableKey,
    op: UnaryOp,
) -> Result<Instruction, Box<ParseError>> {
    c.trim_cursor();
    let src = parse_var(c, symbols, gl)?;
    Ok(Instruction::Unary(dst, op, src))
}

fn parse_resize<'a>(
    c: &mut Cursor<'a>,
    symbols: &mut Symbols<'a>,
    gl: &mut GlobalContext,
    mut dst: VariableKey,
    op: ResizeOp,
) -> Result<Instruction, Box<ParseError>> {
    let size = parse_braced_size(c)?;
    c.trim_cursor();
    let src = parse_var(c, symbols, gl)?;
    gl.vars.update(&mut dst, LogicMode::TwoValue, size);
    Ok(Instruction::Resize(dst, op, src))
}

fn parse_binary<'a>(
    c: &mut Cursor<'a>,
    symbols: &mut Symbols<'a>,
    gl: &mut GlobalContext,
    dst: VariableKey,
    op: BinaryOp,
) -> Result<Instruction, Box<ParseError>> {
    c.trim_cursor();
    let lhs = parse_var(c, symbols, gl)?;

    c.trim_cursor();
    c.expect_char(',')?;

    c.trim_cursor();
    let rhs = parse_var(c, symbols, gl)?;

    if let Some(VarSize::Resolved(lhs_mode, lhs_size)) = symbols.var_sizes.get(&lhs.identifier())
        && let Some(VarSize::Resolved(rhs_mode, rhs_size)) =
            symbols.var_sizes.get(&rhs.identifier())
    {
        let dst_mode = op.output_mode(*lhs_mode, *rhs_mode).dst;
        let Some(dst_size) = op.output_size(*lhs_size, *rhs_size) else {
            return Err(Box::new(ParseError {
                at: c.offset,
                error: format!("invalid size combination: {lhs_size}, {rhs_size}"),
            }));
        };
        symbols
            .var_sizes
            .insert(dst.identifier(), VarSize::Resolved(dst_mode, dst_size));
    }

    Ok(Instruction::Binary(dst, op, lhs, rhs))
}

fn parse_binary_imm<'a>(
    c: &mut Cursor<'a>,
    symbols: &mut Symbols<'a>,
    gl: &mut GlobalContext,
    dst: VariableKey,
    op: BinaryImmOp,
) -> Result<Instruction, Box<ParseError>> {
    c.trim_cursor();
    let src = parse_var(c, symbols, gl)?;

    c.trim_cursor();
    c.expect_char(',')?;

    c.trim_cursor();
    let imm = parse_imm(c)?;
    Ok(Instruction::BinaryImm(dst, op, src, imm))
}

/// The mode of a [`Instruction::SelectImm`] destination, if the operand modes are known.
fn select_imm_mode(
    symbols: &Symbols<'_>,
    cond: VariableKey,
    src: VariableKey,
    kind: SelectMerge,
) -> Option<LogicMode> {
    let Some(VarSize::Resolved(src_mode, _)) = symbols.var_sizes.get(&src.identifier()) else {
        return None;
    };
    match kind {
        SelectMerge::FalseOnSpecial => Some(*src_mode),
        SelectMerge::Merge => match symbols.var_sizes.get(&cond.identifier()) {
            Some(VarSize::Resolved(cond_mode, _)) => Some((*src_mode).max(*cond_mode)),
            _ => None,
        },
    }
}

fn parse_shift_imm<'a>(
    c: &mut Cursor<'a>,
    symbols: &mut Symbols<'a>,
    gl: &mut GlobalContext,
    dst: VariableKey,
    op: ShiftImmOp,
) -> Result<Instruction, Box<ParseError>> {
    c.trim_cursor();
    let src = parse_var(c, symbols, gl)?;

    c.trim_cursor();
    c.expect_char(',')?;

    c.trim_cursor();
    let amount = parse_u32(c)?;
    Ok(Instruction::ShiftImm(dst, op, src, amount))
}

fn parse_dyn_format_string(c: &mut Cursor) -> Result<DynFormatString, Box<ParseError>> {
    c.trim_cursor();
    let start = c.offset;
    c.expect_char('"')?;

    let mut last_copy = c.offset;
    let mut args = Vec::new();
    let mut content = String::new();
    let mut is_escaped = false;
    while let Some(&b) = c.content.as_bytes().get(c.offset)
        && (is_escaped || b != b'"')
    {
        match b {
            b'{' if c.content.as_bytes().get(c.offset + 1) == Some(&b'{') => {
                content.push_str(&c.content[last_copy..c.offset + 1]);
                last_copy = c.offset + 2;
                c.offset += 1;
            }
            b'{' => {
                let Some(end) = c.content[c.offset + 1..].find('}') else {
                    return Err(Box::new(ParseError {
                        at: start,
                        error: "unclosed format arg".to_string(),
                    }));
                };

                let options = parse_format_options(&c.content[c.offset + 1..][..end])?;

                content.push_str(&c.content[last_copy..c.offset]);
                args.push((content.len(), options));
                c.offset += 1 + end;
                last_copy = c.offset + 1;
            }
            b'\\' | b'"' if is_escaped => {
                content.push_str(&c.content[last_copy..c.offset - 1]);
                last_copy = c.offset;
            }

            b'n' if is_escaped => {
                content.push_str(&c.content[last_copy..c.offset - 1]);
                content.push('\n');
                last_copy = c.offset + 1;
            }
            b't' if is_escaped => {
                content.push_str(&c.content[last_copy..c.offset - 1]);
                content.push('\t');
                last_copy = c.offset + 1;
            }
            b'r' if is_escaped => {
                content.push_str(&c.content[last_copy..c.offset - 1]);
                content.push('\r');
                last_copy = c.offset + 1;
            }
            _ => {}
        }

        is_escaped = !is_escaped && b == b'\\';
        c.offset += 1;
    }

    if c.is_empty() {
        return Err(Box::new(ParseError {
            at: start,
            error: "unclosed string".to_string(),
        }));
    }

    content.push_str(&c.content[last_copy..c.offset]);
    c.offset += 1;

    Ok(DynFormatString::new(content.into(), args.into()))
}

fn parse_format_options(s: &str) -> Result<DynFormatArgument, Box<ParseError>> {
    if s.is_empty() {
        return Ok(DynFormatArgument::default());
    }

    todo!()
}
