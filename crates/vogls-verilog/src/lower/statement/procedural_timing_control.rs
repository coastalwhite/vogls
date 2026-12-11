use vogls_frontend::symbol_table::SymbolId;
use vogls_ir::bits::arithmetic::FvLogicValue;
use vogls_ir::token_range::TokenRange;
use vogls_ir::{
    BasicBlockBuilder, ProcessBuilder, SCALAR_VSIZE, Signal, SignalFlags, SignalSlice, TIME_VSIZE,
    Time, VariableKey, WatchCondition, WatchEdge,
};
use vogls_utils::OrderedSet;

use crate::ast::expr::Expr;
use crate::ast::statement::{
    DelayControl, DelayValue, EventControl, EventExpressionPrimary, MinTypMaxExpression,
    ProceduralTimingControl, ProceduralTimingControlStatement, StatementOrNull,
};
use crate::ast::{AstId, AstItem};
use crate::elaborate::{VSymbol, VectorTransform};
use crate::lower::addressing::{ConstantAddressingContext, lower_addressing};
use crate::lower::delay::{f64_delay_to_ticks, typed_var_delay_to_ticks, u64_delay_to_ticks};
use crate::lower::expression::{get_used_signals, lower_expr};
use crate::lower::try_resolve_constant;
use crate::lower::try_resolve_hident;
use crate::lower::{Diagnostics, LowerContext, MutLowerContext};

use super::Region;

pub fn lower<'a>(
    ctx: &LowerContext<'a, '_>,
    mctx: &mut MutLowerContext<'a>,
    scope: SymbolId,
    proc_builder: &mut ProcessBuilder,
    mut builder: BasicBlockBuilder,
    ptc_stmt: AstId<'a, ProceduralTimingControlStatement<'a>>,
) -> Result<BasicBlockBuilder, ()> {
    let next_tr = proc_builder.next_temporal_region(mctx.gl());
    match *ptc_stmt.procedural_timing_control {
        ProceduralTimingControl::DelayControl(ast_delay_control) => {
            let delay_control = &*ast_delay_control;
            match delay_control {
                DelayControl::DelayValue(ast_delay_value) => {
                    if let DelayValue::UnsignedNumber(value) = &**ast_delay_value
                        && ctx.arenas.decimals[value.at].as_u64() == Some(0)
                    {
                        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 159
                        //
                        // """
                        // An explicit zero delay (#0) requires that the process be
                        // suspended and added as an inactive event for the current time so
                        // that the process is resumed in the next simulation cycle in the
                        // current time.
                        // """
                        builder.wait_region_to(mctx.gl(), Region::Inactive as u8, next_tr)
                    } else {
                        let delay =
                            evaluate_delay_value_as_ticks(ctx, mctx, scope, *ast_delay_value)?;
                        builder.wait_to(mctx.gl(), Time(delay), next_tr);
                    }
                }
                DelayControl::MinTypMax(min_typ_max) => {
                    let delay =
                        lower_min_typ_max_delay(ctx, mctx, scope, &mut builder, *min_typ_max)?;
                    builder.variable_wait_to(mctx.gl(), delay, next_tr);
                }
            }
        }
        ProceduralTimingControl::EventControl(event_control) => match &*event_control {
            EventControl::Star => {
                let mut ins = OrderedSet::new();
                match *ptc_stmt.statement_or_null {
                    StatementOrNull::Attribute(_) => {}
                    StatementOrNull::Statement(stmt) => {
                        super::get_used_signals(ctx, mctx, scope, &mut ins, stmt)?
                    }
                }

                builder.watch_to(mctx.gl(), ins.items, next_tr);
            }
            EventControl::EventExpression(event_expression) => {
                let mut sensitivity_list = Vec::new();
                let mut preexprs = Vec::new();
                let mut error = false;

                enum Edge {
                    None,
                    Posedge,
                    Negedge,
                }

                let mut has_event = false;
                for ee in event_expression.0.iter() {
                    let &expr = match &*ee {
                        EventExpressionPrimary::Expression(expr) => expr,
                        EventExpressionPrimary::Posedge(expr) => expr,
                        EventExpressionPrimary::Negedge(expr) => expr,
                    };
                    let Expr::Ident(ident, _, _) = &*expr else {
                        continue;
                    };
                    let sid = try_resolve_hident(
                        &mctx.gl,
                        ctx.arenas,
                        &ctx.table,
                        scope,
                        &mut mctx.diagnostics,
                        *ident,
                    )?;
                    has_event |= matches!(ctx.table[sid].content, VSymbol::Event(_));
                }

                for ee in event_expression.0.iter() {
                    let (&expr, condition) = match &*ee {
                        EventExpressionPrimary::Expression(expr) => (expr, Edge::None),
                        EventExpressionPrimary::Posedge(expr) => (expr, Edge::Posedge),
                        EventExpressionPrimary::Negedge(expr) => (expr, Edge::Negedge),
                    };

                    macro_rules! fallback {
                        () => {{
                            if has_event {
                                mctx.diagnostics.not_yet_implemented(
                                    ctx.arenas.get_span(ee),
                                    "cannot handle such watch expressions",
                                );
                                return Err(());
                            }

                            sensitivity_list.clear();

                            let mut signals = OrderedSet::default();
                            for ee in event_expression.0.iter() {
                                let (&expr, condition) = match &*ee {
                                    EventExpressionPrimary::Expression(expr) => (expr, Edge::None),
                                    EventExpressionPrimary::Posedge(expr) => (expr, Edge::Posedge),
                                    EventExpressionPrimary::Negedge(expr) => (expr, Edge::Negedge),
                                };
                                get_used_signals(ctx, mctx, scope, &mut signals, expr)?;
                                preexprs.push((expr, condition));
                            }
                            sensitivity_list.extend(
                                signals
                                    .items
                                    .into_iter()
                                    .map(|s| WatchCondition::entire_signal(&mctx.gl, s)),
                            );

                            break;
                        }};
                    }

                    if !preexprs.is_empty() {
                        fallback!();
                    }

                    let Expr::Ident(ident, exprs, range_expression) = &*expr else {
                        fallback!();
                    };

                    let sid = try_resolve_hident(
                        &mctx.gl,
                        ctx.arenas,
                        &ctx.table,
                        scope,
                        &mut mctx.diagnostics,
                        *ident,
                    )?;

                    let (dims, elem_width, transform, signal) = match &ctx.table[sid].content {
                        VSymbol::Parameter(_) => continue,

                        VSymbol::Signal(s) => (
                            &s.dims,
                            s.ty.bit_length(),
                            s.transform,
                            s.terminals.probe_signal(),
                        ),
                        VSymbol::Event(s) => {
                            (&s.dims, SCALAR_VSIZE, VectorTransform::default(), s.signal)
                        }

                        _ => {
                            mctx.diagnostics.not_yet_implemented(
                                ctx.arenas.get_span(ee),
                                "this symbol is not allowed here",
                            );
                            error = true;
                            continue;
                        }
                    };

                    let mut diagnostics = Diagnostics::default();
                    let Ok(addressing) = lower_addressing(
                        &mut ConstantAddressingContext {
                            gl: &mctx.gl,
                            arenas: ctx.arenas,
                            table: &ctx.table,
                            scope,
                            diagnostics: &mut diagnostics,
                            loc: expr.loc,
                            _pd: std::marker::PhantomData,
                        },
                        elem_width,
                        dims,
                        transform,
                        exprs.iter().map(|e| e.into_constant()),
                        range_expression.map(Into::into),
                    ) else {
                        fallback!();
                    };

                    let elem_offset = addressing.elem_offset.unwrap_or(0);
                    let lsb = match addressing.array {
                        None => elem_offset,
                        Some((_, true)) => fallback!(),
                        Some((array_offset, _)) => array_offset + elem_offset,
                    };

                    let Ok(lsb) = i32::try_from(lsb) else {
                        continue;
                    };

                    let slice = SignalSlice::with_end(mctx.gl.signals[signal].size);
                    let Some((slice, _offset)) = slice.clip_signed(lsb, addressing.output_width)
                    else {
                        continue;
                    };

                    sensitivity_list.push(WatchCondition {
                        signal,
                        edge: match condition {
                            Edge::None => WatchEdge::Any {
                                bit_length: slice.width(),
                            },
                            Edge::Posedge => WatchEdge::Posedge,
                            Edge::Negedge => WatchEdge::Negedge,
                        },
                        offset: slice.lsb(),
                    });
                }

                if error {
                    return Err(());
                }

                if preexprs.is_empty() {
                    builder.watch_conditions_to(mctx.gl(), sensitivity_list, next_tr);
                } else {
                    let start_tr = proc_builder.next_temporal_region(mctx.gl());
                    let middle_tr = proc_builder.next_temporal_region(mctx.gl());

                    builder.temporal_jump_to(mctx.gl(), start_tr);
                    builder.finished_switch_to(mctx.gl(), start_tr.entry());

                    let preexprs_signals = preexprs
                        .iter()
                        .map(|(expr, _edge)| {
                            let (v, _) = lower_expr(ctx, mctx, scope, &mut builder, *expr, None)?;
                            let mut flags = SignalFlags::EMPTY;
                            flags.set(SignalFlags::POKE_T0, v.mode().is_two_value());
                            let before_signal = mctx.gl.signals.insert(Signal {
                                name: format!("EVENT_BEFORE/{}", mctx.gl.signals.len()),
                                size: mctx.gl.vars.size(v),
                                initialize: None,
                                flags,
                                origin: TokenRange::default(),
                                mode: v.mode(),
                            });
                            builder.drive(mctx.gl(), before_signal, v);
                            Ok(before_signal)
                        })
                        .collect::<Result<Vec<_>, ()>>()?;

                    builder.watch_conditions_to(mctx.gl(), sensitivity_list.clone(), middle_tr);
                    builder.finished_switch_to(mctx.gl(), middle_tr.entry());

                    let mut acc = builder.constant_scalar(mctx.gl(), FvLogicValue::L0);
                    for ((expr, edge), signal) in preexprs.iter().zip(&preexprs_signals) {
                        let (v, _) = lower_expr(ctx, mctx, scope, &mut builder, *expr, None)?;
                        let prb = builder.probe(mctx.gl(), *signal);
                        builder.drive(mctx.gl(), *signal, v);
                        let is_changed = match edge {
                            Edge::None => builder.not_case_equals(mctx.gl(), v, prb),
                            Edge::Posedge => {
                                let v = builder.truncate(mctx.gl(), v, SCALAR_VSIZE);
                                let prb = builder.truncate(mctx.gl(), prb, SCALAR_VSIZE);
                                builder.posedge(mctx.gl(), prb, v)
                            }
                            Edge::Negedge => {
                                let v = builder.truncate(mctx.gl(), v, SCALAR_VSIZE);
                                let prb = builder.truncate(mctx.gl(), prb, SCALAR_VSIZE);
                                builder.negedge(mctx.gl(), prb, v)
                            }
                        };
                        acc = builder.or(mctx.gl(), acc, is_changed);
                    }

                    let (mut true_bb, mut false_bb) = builder.double_branch(mctx.gl(), acc);
                    true_bb.temporal_jump_to(mctx.gl(), next_tr);
                    false_bb.watch_conditions_to(mctx.gl(), sensitivity_list, middle_tr);
                }
            }
        },
    }

    builder.finished_switch_to(mctx.gl(), next_tr.entry());
    builder = super::lower_stmts(
        ctx,
        mctx,
        scope,
        proc_builder,
        builder,
        ptc_stmt.statement_or_null.as_id_range(),
    )?;

    Ok(builder)
}

pub fn evaluate_delay_value_as_ticks<'a>(
    ctx: &LowerContext<'a, '_>,
    mctx: &mut MutLowerContext<'a>,
    scope: SymbolId,
    ast_delay_value: AstId<'a, DelayValue>,
) -> Result<u64, ()> {
    let (time_scale, time_resolution) = (ctx.time_scale, ctx.time_resolution);
    Ok(match &*ast_delay_value {
        DelayValue::UnsignedNumber(value) => {
            let value = &ctx.arenas.decimals[value.at];
            u64_delay_to_ticks(value.as_u64().unwrap_or(0), time_scale, time_resolution)
        }
        DelayValue::RealNumber(value) => f64_delay_to_ticks(*value, time_scale, time_resolution),
        DelayValue::Identifier(ident) => {
            let ident = AstItem {
                item: *ident,
                loc: ast_delay_value.loc,
            };
            let value = try_resolve_constant(
                &mctx.gl,
                ctx.arenas,
                &ctx.table,
                scope,
                &mut mctx.diagnostics,
                ident,
            )?;
            value.delay_to_ticks(time_scale, time_resolution)
        }
    })
}

pub fn lower_min_typ_max_delay<'a>(
    ctx: &LowerContext<'a, '_>,
    mctx: &mut MutLowerContext<'a>,
    scope: SymbolId,
    builder: &mut BasicBlockBuilder,
    min_typ_max: AstId<'a, MinTypMaxExpression<'a>>,
) -> Result<VariableKey, ()> {
    let (value, value_ty) = lower_expr(
        ctx,
        mctx,
        scope,
        builder,
        min_typ_max.typical,
        Some(TIME_VSIZE),
    )?;

    Ok(typed_var_delay_to_ticks(
        mctx,
        builder,
        value,
        value_ty,
        ctx.time_scale,
        ctx.time_resolution,
    ))
}
