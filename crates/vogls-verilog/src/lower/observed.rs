//! Finds the signals that procedural code observes, before it is lowered.
//!
//! Procedural code, including the bodies of functions and tasks, is lowered after the drive graph
//! is resolved, so their probes, watches and last update times must be known beforehand.

use vogls_frontend::symbol_table::SymbolId;

use vogls_ir::{GlobalContext, IntrinsicOp, SignalKey, SignalSlice};
use vogls_utils::OrderedSet;

use crate::ast::expr::{BitSlice, Expr};
use crate::ast::statement::{
    BlockingAssignment, CaseItemPattern, DelayControl, EventControl, EventExpressionPrimary,
    LoopStatementVariant, MinTypMaxExpression, NonBlockingAssignment, ProceduralTimingControl,
    Statement, StatementContent, StatementOrNull, VariableLValue,
};
use crate::ast::{AstId, AstIdRange, HIdent};
use crate::elaborate::VSymbol;

use super::fuse::{RequiredSignalKind, SiteTerminal, SourceSiteContent, ident_to_src_sites};
use super::statement::get_used_signals_stmt_or_null;
use super::{Diagnostics, LowerContext, MutLowerContext, expression, resolve_hident};

#[derive(Default)]
pub struct Scan {
    /// The bits of the signals that are probed. A select with an index that is not constant
    /// probes the whole signal.
    pub probed: Vec<(SignalKey, SignalSlice)>,
    pub watched: OrderedSet<SignalKey>,
    pub lupdt: OrderedSet<SignalKey>,
    pub calls: OrderedSet<SymbolId>,
}

impl Scan {
    pub fn clear(&mut self) {
        self.probed.clear();
        self.watched.clear();
        self.lupdt.clear();
        self.calls.clear();
    }

    /// Scans the body of the function or task `sid`.
    pub fn subroutine<'a>(
        &mut self,
        ctx: &LowerContext<'a, '_>,
        mctx: &mut MutLowerContext<'a>,
        sid: SymbolId,
    ) {
        match &ctx.table[sid].content {
            VSymbol::Function(f) => {
                let statement = ctx.table_ast_refs.fns[f.ast_id].statement;
                self.stmt(ctx, mctx, sid, statement);
            }
            VSymbol::Task(t) => {
                let statement_or_null = ctx.table_ast_refs.tasks[t.ast_id].statement_or_null;
                self.stmt_or_null(ctx, mctx, sid, statement_or_null);
            }
            _ => unreachable!("not a function or task"),
        }
    }

    pub fn observe(&self, mctx: &mut MutLowerContext<'_>) {
        mctx.driver_resolution.observe_probes(self.probed.clone());
        for &signal in &self.watched.items {
            mctx.driver_resolution.observe_watch(signal);
        }
        for &signal in &self.lupdt.items {
            mctx.driver_resolution.observe_lupdt(signal);
        }
    }

    fn stmt_or_null<'a>(
        &mut self,
        ctx: &LowerContext<'a, '_>,
        mctx: &mut MutLowerContext<'a>,
        scope: SymbolId,
        stmt: AstId<'a, StatementOrNull<'a>>,
    ) {
        match &*stmt {
            StatementOrNull::Attribute(_) => {}
            StatementOrNull::Statement(stmt) => self.stmt(ctx, mctx, scope, *stmt),
        }
    }

    pub fn stmt<'a>(
        &mut self,
        ctx: &LowerContext<'a, '_>,
        mctx: &mut MutLowerContext<'a>,
        scope: SymbolId,
        stmt: AstId<'a, Statement<'a>>,
    ) {
        match stmt.content {
            StatementContent::CaseStatement(id) => {
                self.expr(ctx, &mctx.gl, scope, id.expr);
                for item in id.items.iter() {
                    if let CaseItemPattern::Expressions(exprs) = item.pattern.item {
                        exprs
                            .iter()
                            .for_each(|e| self.expr(ctx, &mctx.gl, scope, e));
                    }
                    self.stmt_or_null(ctx, mctx, scope, item.statement_or_null);
                }
            }
            StatementContent::ConditionalStatement(id) => {
                for branch in std::iter::once(id.if_branch).chain(id.else_ifs.iter().map(|b| *b)) {
                    self.expr(ctx, &mctx.gl, scope, branch.condition);
                    self.stmt_or_null(ctx, mctx, scope, branch.statement);
                }
                if let Some(else_branch) = id.else_branch {
                    self.stmt_or_null(ctx, mctx, scope, else_branch);
                }
            }
            StatementContent::LoopStatement(id) => {
                match id.variant {
                    LoopStatementVariant::Forever => {}
                    LoopStatementVariant::Repeat(expr) | LoopStatementVariant::While(expr) => {
                        self.expr(ctx, &mctx.gl, scope, expr)
                    }
                    LoopStatementVariant::For(initialization, condition, step) => {
                        for assignment in [initialization, step] {
                            self.lvalue(ctx, &mctx.gl, scope, assignment.lvalue);
                            self.expr(ctx, &mctx.gl, scope, assignment.expr);
                        }
                        self.expr(ctx, &mctx.gl, scope, condition);
                    }
                }
                self.stmt(ctx, mctx, scope, id.statement);
            }
            StatementContent::BlockingAssignment(id) => {
                // Intra-assignment timing controls are not lowered.
                let BlockingAssignment {
                    variable_lvalue,
                    delay_or_event_control: _,
                    expression,
                } = *id;
                self.lvalue(ctx, &mctx.gl, scope, variable_lvalue);
                self.expr(ctx, &mctx.gl, scope, expression);
            }
            StatementContent::NonBlockingAssignment(id) => {
                let NonBlockingAssignment {
                    variable_lvalue,
                    delay_or_event_control: _,
                    expression,
                } = *id;
                self.lvalue(ctx, &mctx.gl, scope, variable_lvalue);
                self.expr(ctx, &mctx.gl, scope, expression);
            }
            StatementContent::ProceduralTimingControlStatement(id) => {
                match &*id.procedural_timing_control {
                    ProceduralTimingControl::DelayControl(delay) => match &**delay {
                        DelayControl::DelayValue(_) => {}
                        DelayControl::MinTypMax(id) => {
                            let MinTypMaxExpression { min_max, typical } = **id;
                            self.expr(ctx, &mctx.gl, scope, typical);
                            if let Some((min, max)) = min_max {
                                self.expr(ctx, &mctx.gl, scope, min);
                                self.expr(ctx, &mctx.gl, scope, max);
                            }
                        }
                    },
                    ProceduralTimingControl::EventControl(event_control) => {
                        match &**event_control {
                            EventControl::Star => {
                                _ = get_used_signals_stmt_or_null(
                                    ctx,
                                    mctx,
                                    scope,
                                    &mut self.watched,
                                    id.statement_or_null,
                                );
                            }
                            EventControl::EventExpression(event_expression) => {
                                for primary in event_expression.0.iter() {
                                    let (EventExpressionPrimary::Expression(expr)
                                    | EventExpressionPrimary::Posedge(expr)
                                    | EventExpressionPrimary::Negedge(expr)) = *primary;
                                    // Only plain identifiers are lowered.
                                    if let Expr::Ident(ident, exprs, None) = &*expr
                                        && exprs.is_empty()
                                        && let Some(signal) =
                                            resolve_signal(ctx, &mctx.gl, scope, *ident)
                                    {
                                        self.watched.insert(signal);
                                    }
                                }
                            }
                        }
                    }
                }
                self.stmt_or_null(ctx, mctx, scope, id.statement_or_null);
            }
            StatementContent::SeqBlock(id) => {
                let scope = match id.block {
                    None => Some(scope),
                    Some(block) => resolve_hident(
                        &mctx.gl,
                        ctx.arenas,
                        &ctx.table,
                        scope,
                        block.block_identifier,
                    ),
                };
                if let Some(scope) = scope {
                    for s in id.statements.iter() {
                        self.stmt(ctx, mctx, scope, s);
                    }
                }
            }
            StatementContent::ParBlock(id) => {
                let scope = match id.block {
                    None => Some(scope),
                    Some(block) => resolve_hident(
                        &mctx.gl,
                        ctx.arenas,
                        &ctx.table,
                        scope,
                        block.block_identifier,
                    ),
                };
                if let Some(scope) = scope {
                    for s in id.statements.iter() {
                        self.stmt(ctx, mctx, scope, s);
                    }
                }
            }
            StatementContent::SystemTaskEnable(id) => {
                let name = &ctx.arenas.ident_table[id.system_task_identifier.item.0];
                let exprs = id.expressions.iter().filter_map(AstId::transpose_option);
                match name {
                    "monitor" | "monitorb" | "monitoro" | "monitorh" => {
                        for expr in exprs {
                            self.expr(ctx, &mctx.gl, scope, expr);
                            _ = expression::get_used_signals(
                                ctx,
                                mctx,
                                scope,
                                &mut self.watched,
                                expr,
                            );
                        }
                    }
                    // The path is a string or a parameter, the memory is written and the addresses
                    // are constant.
                    "readmemb" | "readmemh" => {}
                    // Probes every signal of the design, see `IntrinsicOp::VcdAppendModule`.
                    "dumpvars" => {
                        let module = ctx.vcd_scope(scope, &ctx.arenas.ident_table);
                        IntrinsicOp::VcdAppendModule(module).for_each_read_signal(|signal| {
                            let slice = SignalSlice::with_end(mctx.gl.signals[signal].size);
                            self.probed.push((signal, slice));
                        });
                    }
                    // E.g. `$display`, `$strobe` and `$vogls_assert_eq`, which only probe their
                    // arguments.
                    _ => exprs.for_each(|expr| self.expr(ctx, &mctx.gl, scope, expr)),
                }
            }
            StatementContent::TaskEnable(id) => {
                if let Some(sid) = resolve_hident(&mctx.gl, ctx.arenas, &ctx.table, scope, id.ident)
                    && matches!(ctx.table[sid].content, VSymbol::Task(_))
                {
                    self.calls.insert(sid);
                }
                id.exprs
                    .iter()
                    .for_each(|e| self.expr(ctx, &mctx.gl, scope, e));
            }
            StatementContent::WaitStatement(id) => {
                self.expr(ctx, &mctx.gl, scope, id.expression);
                _ = expression::get_used_signals(
                    ctx,
                    mctx,
                    scope,
                    &mut self.watched,
                    id.expression,
                );
                self.stmt_or_null(ctx, mctx, scope, id.statement_or_null);
            }
            StatementContent::EventTrigger(id) => {
                for expr in id.exprs.iter() {
                    _ = expression::get_used_signals(ctx, mctx, scope, &mut self.watched, expr);
                }
            }
            // Not lowered.
            StatementContent::DisableStatement
            | StatementContent::ProceduralContinuousAssignments => {}
        }
    }

    /// Scans the expressions that select the bits of an lvalue.
    fn lvalue<'a>(
        &mut self,
        ctx: &LowerContext<'a, '_>,
        gl: &GlobalContext,
        scope: SymbolId,
        lvalue: AstId<'a, VariableLValue<'a>>,
    ) {
        for flat in lvalue.0.iter() {
            flat.exprs.iter().for_each(|e| self.expr(ctx, gl, scope, e));
            if let Some(range_expression) = flat.range_expression {
                match &*range_expression {
                    BitSlice::PlusWidth(base, width) | BitSlice::MinusWidth(base, width) => {
                        self.expr(ctx, gl, scope, *base);
                        self.expr(ctx, gl, scope, width.into_expr());
                    }
                    BitSlice::MsbLsb(msb, lsb) => {
                        self.expr(ctx, gl, scope, msb.into_expr());
                        self.expr(ctx, gl, scope, lsb.into_expr());
                    }
                }
            }
        }
    }

    fn expr<'a>(
        &mut self,
        ctx: &LowerContext<'a, '_>,
        gl: &GlobalContext,
        scope: SymbolId,
        expr: AstId<'a, Expr<'a>>,
    ) {
        let mut stack = vec![expr];
        while let Some(expr) = stack.pop() {
            match &*expr {
                Expr::Unary(_, c) => stack.push(*c),
                Expr::Binary(_, l, r) => stack.extend([*l, *r]),
                Expr::Ternary(c, t, f) => stack.extend([*c, *t, *f]),
                Expr::Concatenation(exprs) => stack.extend(exprs.iter()),
                Expr::FunctionCall(ident, exprs) => {
                    if let Some(sid) = resolve_hident(gl, ctx.arenas, &ctx.table, scope, *ident)
                        && matches!(ctx.table[sid].content, VSymbol::Function(_))
                    {
                        self.calls.insert(sid);
                    }
                    stack.extend(exprs.iter())
                }
                Expr::Replication(replication) => {
                    stack.push(replication.constant_expr.into_expr());
                    stack.extend(replication.exprs.iter())
                }
                Expr::SystemFunctionCall(ident, arguments) => {
                    let Some(arguments) = arguments else {
                        continue;
                    };
                    if &ctx.arenas.ident_table[ident.item.0] == "vogls_lupdt"
                        && arguments.len() == 1
                        && let Expr::Ident(arg, exprs, None) = &*arguments.get(0)
                        && exprs.is_empty()
                        && let Some(signal) = resolve_signal(ctx, gl, scope, *arg)
                    {
                        self.lupdt.insert(signal);
                        continue;
                    }
                    stack.extend(arguments.iter());
                }
                Expr::Ident(ident, exprs, range_expression) => {
                    self.ident(ctx, gl, scope, expr, *ident, *exprs, *range_expression);
                    stack.extend(exprs.iter());
                    match range_expression {
                        Some(
                            BitSlice::PlusWidth(base, width) | BitSlice::MinusWidth(base, width),
                        ) => stack.extend([*base, width.into_expr()]),
                        Some(BitSlice::MsbLsb(msb, lsb)) => {
                            stack.extend([msb.into_expr(), lsb.into_expr()])
                        }
                        None => {}
                    }
                }
                Expr::Real(_) | Expr::Decimal(_) | Expr::Sized(_) | Expr::String(_) => {}
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn ident<'a>(
        &mut self,
        ctx: &LowerContext<'a, '_>,
        gl: &GlobalContext,
        scope: SymbolId,
        expr: AstId<'a, Expr<'a>>,
        ident: HIdent<'a>,
        exprs: AstIdRange<'a, Expr<'a>>,
        range: Option<BitSlice<'a>>,
    ) {
        let mut sites = Vec::new();
        let result = ident_to_src_sites(
            ctx,
            gl,
            &mut sites,
            scope,
            &mut Diagnostics::default(),
            Some(expr),
            ident,
            exprs.into_constant(),
            range,
            SiteTerminal::Probe,
            RequiredSignalKind::None,
        );

        let mut is_whole = result.is_err();
        for site in sites {
            match site.content {
                SourceSiteContent::Signal { signal, slice, .. } => {
                    self.probed.push((signal, slice))
                }
                SourceSiteContent::Expr { .. } => is_whole = true,
                SourceSiteContent::Constant(_) | SourceSiteContent::OutOfBounds { .. } => {}
            }
        }
        if is_whole && let Some(signal) = resolve_signal(ctx, gl, scope, ident) {
            self.probed
                .push((signal, SignalSlice::with_end(gl.signals[signal].size)));
        }
    }
}

/// The signal that probing the identifier `ident` in `scope` reads, if it names a signal.
fn resolve_signal<'a>(
    ctx: &LowerContext<'a, '_>,
    gl: &GlobalContext,
    scope: SymbolId,
    ident: HIdent<'a>,
) -> Option<SignalKey> {
    let sid = resolve_hident(gl, ctx.arenas, &ctx.table, scope, ident)?;
    match &ctx.table[sid].content {
        VSymbol::Signal(symbol) => Some(symbol.terminals.probe_signal()),
        _ => None,
    }
}
