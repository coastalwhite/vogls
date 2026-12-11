use vogls_frontend::symbol_table::SymbolId;
use vogls_ir::bits::arithmetic::FvLogicValue;
use vogls_ir::dyn_format_string::{Base, DynFormatArgument, DynFormatString, Padding};
use vogls_ir::time::{TimeFormat, TimeResolution, TimeSize, TimeUnit};
use vogls_ir::{
    BasicBlockBuilder, Bits, IntrinsicOp, ProcessBuilder, ProcessKind, ReadMem, ReadMemVariant,
    SCALAR_VSIZE, Signal, SignalFlags, VariableKey, WatchCondition,
};
use vogls_utils::{NonMaxU32, OrderedSet};

use crate::ast::AstId;
use crate::ast::expr::{Expr, UnaryOperator};
use crate::ast::statement::SystemTaskEnable;
use crate::elaborate::{SignalKind, VSymbol, determine_module_context};
use crate::lower::expression::{get_expr_type, lower_expr, to_real};
use crate::lower::{
    LowerContext, MonitorSignals, MutLowerContext, Region, eval_constant_expr, try_resolve_hident,
};
use crate::lower::{expression, hident_span, try_resolve_signal};

pub fn lower_system_task_enable<'a>(
    ctx: &LowerContext<'a, '_>,
    mctx: &mut MutLowerContext<'a>,
    scope: SymbolId,
    mut builder: BasicBlockBuilder,
    system_task_enable: AstId<'a, SystemTaskEnable<'a>>,
) -> Result<BasicBlockBuilder, ()> {
    let SystemTaskEnable {
        system_task_identifier,
        expressions,
    } = &*system_task_enable;
    let system_task_ident = &ctx.arenas.ident_table[system_task_identifier.item.0];

    match system_task_ident {
        "display" | "displayb" | "displayo" | "displayh" => {
            let default_base = match system_task_ident {
                "displayb" => Base::Binary,
                "displayo" => Base::Octal,
                "displayh" => Base::Hexadecimal,
                _ => Base::Decimal,
            };
            let (mut format_string_content, format_string_arguments, format_string_args) =
                lower_write_arguments(
                    ctx,
                    mctx,
                    scope,
                    system_task_enable,
                    &mut builder,
                    default_base,
                )?;
            use std::fmt::Write;
            writeln!(&mut format_string_content).unwrap();
            let format_str =
                DynFormatString::new(format_string_content.into(), format_string_arguments.into());
            builder.intrinsic(
                mctx.gl(),
                IntrinsicOp::Display(Box::new(format_str)),
                format_string_args.into(),
            );
        }
        "write" | "writeb" | "writeo" | "writeh" => {
            let default_base = match system_task_ident {
                "writeb" => Base::Binary,
                "writeo" => Base::Octal,
                "writeh" => Base::Hexadecimal,
                _ => Base::Decimal,
            };
            let (format_string_content, format_string_arguments, format_string_args) =
                lower_write_arguments(
                    ctx,
                    mctx,
                    scope,
                    system_task_enable,
                    &mut builder,
                    default_base,
                )?;
            let format_str =
                DynFormatString::new(format_string_content.into(), format_string_arguments.into());
            builder.intrinsic(
                mctx.gl(),
                IntrinsicOp::Display(Box::new(format_str)),
                format_string_args.into(),
            );
        }
        "strobe" | "strobeb" | "strobeo" | "strobeh" => {
            let default_base = match system_task_ident {
                "strobeb" => Base::Binary,
                "strobeo" => Base::Octal,
                "strobeh" => Base::Hexadecimal,
                _ => Base::Decimal,
            };

            let origin = ctx.arenas.get_span(system_task_enable);
            let strobe_trigger = mctx.gl.signals.insert(Signal {
                name: "::STROBE_TRIGGER".into(),
                size: SCALAR_VSIZE,
                initialize: None,
                mode: vogls_ir::LogicMode::TwoValue,
                flags: SignalFlags::EMPTY,
                origin,
            });

            let (mut proc_builder, mut strobe_bb_builder) =
                ProcessBuilder::new(mctx.gl(), ProcessKind::Monitor, origin);
            let watch_conditions = [WatchCondition::entire_signal(&mctx.gl, strobe_trigger)];

            let entry_tr = proc_builder.entry();
            let monitor_tr = proc_builder.next_temporal_region(mctx.gl());
            proc_builder.set_standing(mctx.gl(), watch_conditions.into());

            strobe_bb_builder.wait_region_to(mctx.gl(), Region::Monitor as u8, monitor_tr);
            strobe_bb_builder.finished_switch_to(mctx.gl(), monitor_tr.entry());

            let (mut format_string_content, format_string_arguments, format_string_args) =
                lower_write_arguments(
                    ctx,
                    mctx,
                    scope,
                    system_task_enable,
                    &mut strobe_bb_builder,
                    default_base,
                )?;
            use std::fmt::Write;
            writeln!(&mut format_string_content).unwrap();
            let format_str =
                DynFormatString::new(format_string_content.into(), format_string_arguments.into());
            strobe_bb_builder.intrinsic(
                mctx.gl(),
                IntrinsicOp::Display(Box::new(format_str)),
                format_string_args.into(),
            );

            let zero = strobe_bb_builder.constant(mctx.gl(), FvLogicValue::L0.into());
            strobe_bb_builder.drive(mctx.gl(), strobe_trigger, zero);

            strobe_bb_builder.watch_to(mctx.gl(), [strobe_trigger].into(), entry_tr);

            proc_builder.finalize(mctx.gl());

            let one = builder.constant(mctx.gl(), FvLogicValue::L1.into());
            builder.drive(mctx.gl(), strobe_trigger, one);
        }
        "monitoron" => {
            let monitor = mctx
                .monitor
                .get_or_insert_with(|| MonitorSignals::new(&mut mctx.gl));
            let enabled = monitor.enabled;

            let one = builder.constant(mctx.gl(), FvLogicValue::L1.into());
            builder.drive(mctx.gl(), enabled, one);
        }
        "monitoroff" => {
            let monitor = mctx
                .monitor
                .get_or_insert_with(|| MonitorSignals::new(&mut mctx.gl));
            let enabled = monitor.enabled;

            let zero = builder.constant(mctx.gl(), FvLogicValue::L0.into());
            builder.drive(mctx.gl(), enabled, zero);
        }
        "monitor" | "monitorb" | "monitoro" | "monitorh" => {
            let default_base = match system_task_ident {
                "monitorb" => Base::Binary,
                "monitoro" => Base::Octal,
                "monitorh" => Base::Hexadecimal,
                _ => Base::Decimal,
            };

            let monitor = mctx
                .monitor
                .get_or_insert_with(|| MonitorSignals::new(&mut mctx.gl));
            let monitor_selected = monitor.selected;
            let monitor_enabled = monitor.enabled;
            let idx = monitor.next;
            monitor.next += 1;

            let idxv = builder.constant_u64(mctx.gl(), idx);
            builder.drive(mctx.gl(), monitor_selected, idxv);

            let origin = ctx.arenas.get_span(system_task_enable);
            let (mut proc_builder, mut monitor_bb_builder) =
                ProcessBuilder::new(mctx.gl(), ProcessKind::Monitor, origin);
            let watch_signals = [monitor_selected, monitor_enabled];

            let entry_tr = proc_builder.entry();
            let monitor_tr = proc_builder.next_temporal_region(mctx.gl());
            let watch_conditions = watch_signals
                .iter()
                .map(|s| WatchCondition::entire_signal(&mctx.gl, *s))
                .collect();
            proc_builder.set_standing(mctx.gl(), watch_conditions);

            let monitor_enabledv = monitor_bb_builder.probe(mctx.gl(), monitor_enabled);
            let monitor_selectedv = monitor_bb_builder.probe(mctx.gl(), monitor_selected);
            let do_monitor = monitor_bb_builder.case_equals_constant(
                mctx.gl(),
                monitor_selectedv,
                Bits::new_u64(idx),
            );
            let do_monitor = monitor_bb_builder.and(mctx.gl(), do_monitor, monitor_enabledv);

            let (mut true_bb_builder, mut false_bb_builder) =
                monitor_bb_builder.double_branch(mctx.gl(), do_monitor);
            false_bb_builder.watch_to(mctx.gl(), watch_signals.into(), entry_tr);

            true_bb_builder.wait_region_to(mctx.gl(), Region::Monitor as u8, monitor_tr);

            let monitor_enabledv = monitor_bb_builder.probe(mctx.gl(), monitor_enabled);
            let monitor_selectedv = monitor_bb_builder.probe(mctx.gl(), monitor_selected);
            let do_monitor = monitor_bb_builder.case_equals_constant(
                mctx.gl(),
                monitor_selectedv,
                Bits::new_u64(idx),
            );
            let do_monitor = monitor_bb_builder.and(mctx.gl(), do_monitor, monitor_enabledv);

            let (mut true_bb_builder, mut false_bb_builder) =
                monitor_bb_builder.double_branch(mctx.gl(), do_monitor);
            false_bb_builder.watch_to(mctx.gl(), watch_signals.into(), entry_tr);

            let (mut format_string_content, format_string_arguments, format_string_args) =
                lower_write_arguments(
                    ctx,
                    mctx,
                    scope,
                    system_task_enable,
                    &mut true_bb_builder,
                    default_base,
                )?;
            use std::fmt::Write;
            writeln!(&mut format_string_content).unwrap();
            let format_str =
                DynFormatString::new(format_string_content.into(), format_string_arguments.into());
            true_bb_builder.intrinsic(
                mctx.gl(),
                IntrinsicOp::Display(Box::new(format_str)),
                format_string_args.into(),
            );

            let mut sensitivity_list = OrderedSet::new();
            for expr in expressions.iter() {
                if let Some(expr) = AstId::transpose_option(expr) {
                    expression::get_used_signals(ctx, mctx, scope, &mut sensitivity_list, expr)?;
                }
            }
            sensitivity_list.insert(monitor_enabled);
            sensitivity_list.insert(monitor_selected);

            true_bb_builder.watch_to(mctx.gl(), sensitivity_list.items, entry_tr);

            proc_builder.finalize(mctx.gl());
        }
        "vogls_assert_eq" | "vogls_assert_ne" => {
            if expressions.len() != 2 {
                mctx.diagnostics.not_yet_implemented(
                    ctx.arenas.get_span(system_task_enable),
                    "assertions requires two arguments",
                );
                return Err(());
            }

            let line_number =
                ctx.get_line_number(ctx.arenas.get_item_span(*system_task_identifier).start);

            let lhs = expressions.get(0);
            let rhs = expressions.get(1);

            let (Some(lhs), Some(rhs)) =
                (AstId::transpose_option(lhs), AstId::transpose_option(rhs))
            else {
                mctx.diagnostics.not_yet_implemented(
                    ctx.arenas.get_span(system_task_enable),
                    "assertions requires two arguments",
                );
                return Err(());
            };

            let l_ty = get_expr_type(
                &mctx.gl,
                ctx.arenas,
                &ctx.table,
                scope,
                &mut mctx.diagnostics,
                lhs,
            )?;
            let r_ty = get_expr_type(
                &mctx.gl,
                ctx.arenas,
                &ctx.table,
                scope,
                &mut mctx.diagnostics,
                rhs,
            )?;

            let context_width = l_ty.bit_length().max(r_ty.bit_length());

            let (lhs, lhs_ty) =
                lower_expr(ctx, mctx, scope, &mut builder, lhs, Some(context_width))?;
            let (rhs, rhs_ty) =
                lower_expr(ctx, mctx, scope, &mut builder, rhs, Some(context_width))?;

            let (lhs, _, rhs, _) = expression::coerce_bin_arithmetic(
                mctx.gl(),
                &mut builder,
                lhs,
                lhs_ty,
                rhs,
                rhs_ty,
            );
            static FAILED_STR: &str = "Assertion failed on line .  != \n";
            let (condition, content) = if system_task_ident == "vogls_assert_eq" {
                (builder.case_equals(mctx.gl(), lhs, rhs), FAILED_STR)
            } else {
                (builder.not_case_equals(mctx.gl(), lhs, rhs), FAILED_STR)
            };
            let format_str = DynFormatString::new(
                content.into(),
                [
                    (
                        25,
                        DynFormatArgument {
                            padding: Padding::NoPadding,
                            base: Base::Decimal,
                            precision: None,
                            signed: false,
                            prefix: false,
                            time_unit: ctx.time_scale.unit,
                        },
                    ),
                    (27, DynFormatArgument::default()),
                    (31, DynFormatArgument::default()),
                ]
                .into(),
            );

            let line = builder.constant_u32(mctx.gl(), line_number as u32);
            builder.intrinsic(
                mctx.gl(),
                IntrinsicOp::Assert(Box::new(format_str)),
                [condition, line, lhs, rhs].into(),
            );
        }
        "finish" => _ = builder.intrinsic(mctx.gl(), IntrinsicOp::Finish, Default::default()),

        "printtimescale" => {
            if expressions.len() > 1 {
                mctx.diagnostics.not_yet_implemented(
                    ctx.arenas.get_span(system_task_enable),
                    "only one identifier is allowed",
                );
                return Err(());
            }

            let (sid, module) = match expressions.first() {
                Some(expr) => {
                    let Some(Expr::Ident(ident, exprs, range_expr)) = &*expr else {
                        mctx.diagnostics.not_yet_implemented(
                            ctx.arenas.get_span(system_task_enable),
                            "invalid identifier",
                        );
                        return Err(());
                    };
                    if !exprs.is_empty() || range_expr.is_some() {
                        mctx.diagnostics.not_yet_implemented(
                            ctx.arenas.get_span(system_task_enable),
                            "array elements and ranges not supported yet",
                        );
                        return Err(());
                    }

                    let sid = try_resolve_hident(
                        &mctx.gl,
                        ctx.arenas,
                        &ctx.table,
                        scope,
                        &mut mctx.diagnostics,
                        *ident,
                    )?;

                    let VSymbol::Module(n) = &ctx.table[sid].content else {
                        mctx.diagnostics.not_yet_implemented(
                            hident_span(ctx.arenas, *ident),
                            "symbol is not a module",
                        );
                        return Err(());
                    };

                    (sid, n)
                }
                None => determine_module_context(scope, &ctx.table),
            };

            let name = &ctx.arenas.ident_table[ctx.table[sid].name()];
            let fmt = DynFormatString::from_string(format!(
                "Time scale of ({name}) is {}{} / {}{}\n",
                module.time_scale.unit.size.as_str(),
                module.time_scale.unit.unit.as_str(),
                module.time_scale.precision.size.as_str(),
                module.time_scale.precision.unit.as_str(),
            ));
            builder.intrinsic(mctx.gl(), IntrinsicOp::Display(Box::new(fmt)), [].into());
        }
        "timeformat" => {
            if expressions.len() != 4 {
                mctx.diagnostics.not_yet_implemented(
                    ctx.arenas.get_span(system_task_enable),
                    "timeformat requires 4 arguments",
                );
                return Err(());
            }

            let units_number = expressions.get(0);
            let precision_number = expressions.get(1);
            let suffix_string = expressions.get(2);
            let minimum_field_width = expressions.get(3);

            let (
                Some(units_number),
                Some(precision_number),
                Some(suffix_string),
                Some(minimum_field_width),
            ) = (
                AstId::transpose_option(units_number),
                AstId::transpose_option(precision_number),
                AstId::transpose_option(suffix_string),
                AstId::transpose_option(minimum_field_width),
            )
            else {
                mctx.diagnostics.not_yet_implemented(
                    ctx.arenas.get_span(system_task_enable),
                    "timeformat requires 4 arguments",
                );
                return Err(());
            };

            fn decimal_to_time_resolution(v: i64) -> Option<TimeResolution> {
                use TimeSize as S;
                use TimeUnit as U;
                let (unit, size) = match v {
                    0 => (U::Seconds, S::N1),
                    -1 => (U::Milliseconds, S::N100),
                    -2 => (U::Milliseconds, S::N10),
                    -3 => (U::Milliseconds, S::N1),
                    -4 => (U::Microseconds, S::N100),
                    -5 => (U::Microseconds, S::N10),
                    -6 => (U::Microseconds, S::N1),
                    -7 => (U::Nanoseconds, S::N100),
                    -8 => (U::Nanoseconds, S::N10),
                    -9 => (U::Nanoseconds, S::N1),
                    -10 => (U::Picoseconds, S::N100),
                    -11 => (U::Picoseconds, S::N10),
                    -12 => (U::Picoseconds, S::N1),
                    -13 => (U::Femtoseconds, S::N100),
                    -14 => (U::Femtoseconds, S::N10),
                    -15 => (U::Femtoseconds, S::N1),
                    _ => return None,
                };
                Some(TimeResolution { unit, size })
            }

            let mut neg = false;
            let mut expr = units_number;
            while let Expr::Unary(op @ (UnaryOperator::SignMinus | UnaryOperator::SignPlus), e) =
                &*expr
            {
                neg ^= matches!(op, UnaryOperator::SignMinus);
                expr = *e;
            }
            let Some(units_number) = expr
                .into_decimal_literal()
                .map(|d| &ctx.arenas.decimals[d.at])
                .and_then(|value| {
                    let mut value = value.as_i64()?;
                    if neg {
                        value = -value;
                    }
                    Some(value)
                })
                .and_then(decimal_to_time_resolution)
            else {
                mctx.diagnostics.not_yet_implemented(
                    ctx.arenas.get_span(system_task_enable),
                    "timeformat first argument `units_number` is a decimal between -15 and 0",
                );
                return Err(());
            };
            let Some(precision_number) = precision_number
                .into_decimal_literal()
                .map(|d| &ctx.arenas.decimals[d.at])
                .and_then(Bits::as_unsigned_i64)
                .and_then(|v| u8::try_from(v).ok())
            else {
                mctx.diagnostics.not_yet_implemented(
                    ctx.arenas.get_span(system_task_enable),
                    "timeformat second argument `precision_number` is a decimal between 0 and 255",
                );
                return Err(());
            };
            let Some(suffix_string) = suffix_string.into_str_literal() else {
                mctx.diagnostics.not_yet_implemented(
                    ctx.arenas.get_span(system_task_enable),
                    "timeformat third argument `suffix_string` is a string",
                );
                return Err(());
            };
            let suffix_string = ctx.arenas.get_ident(suffix_string.0).to_string();
            let Some(minimum_field_width) = minimum_field_width
                .into_decimal_literal()
                .map(|d| &ctx.arenas.decimals[d.at])
                .and_then(Bits::as_unsigned_i64)
                .and_then(|v| u32::try_from(v).ok())
            else {
                mctx.diagnostics.not_yet_implemented(
                    ctx.arenas.get_span(system_task_enable),
                    "timeformat fourth argument `minimum_field_width` is an unsigned decimal",
                );
                return Err(());
            };

            let format = TimeFormat {
                time_unit: units_number,
                precision_number,
                suffix_string,
                minimum_field_width,
            };

            builder.intrinsic(mctx.gl(), IntrinsicOp::SetTimeFormat(format), [].into());
        }

        "dumpfile" => {
            assert!(expressions.len() <= 1);
            let path = match expressions
                .first()
                .as_deref()
                .and_then(|e| e.and_then(|e| e.into_str_literal()))
            {
                None => "dump.vcd".to_string(),
                Some(str_literal) => {
                    ctx.arenas.text[str_literal.0.start..str_literal.0.end].to_string()
                }
            };
            builder.intrinsic(mctx.gl(), IntrinsicOp::VcdOpenFile(path), [].into());
        }
        "dumpvars" => {
            if !expressions.is_empty() {
                mctx.diagnostics.warnings.push((
                    ctx.arenas.get_span(system_task_enable),
                    "not yet supported to select subset of hierarchy".to_string(),
                ));
            }
            builder.intrinsic(
                mctx.gl(),
                IntrinsicOp::VcdAppendModule(ctx.vcd_scope(scope, &ctx.arenas.ident_table)),
                [].into(),
            );
        }

        "readmemb" | "readmemh" => {
            if !(2..=4).contains(&expressions.len()) {
                mctx.diagnostics.invalid_num_arguments(
                    ctx.arenas.get_span(system_task_enable),
                    "expected a file, a memory and optionally a start and finish address",
                );
                return Err(());
            }
            let path = match &*expressions.get(0) {
                Some(Expr::String(s)) => ctx.arenas.text[s.0.start..s.0.end].to_string(),
                Some(Expr::Ident(ident, exprs, range_exprs))
                    if exprs.is_empty() && range_exprs.is_none() =>
                {
                    let sid = try_resolve_hident(
                        &mctx.gl,
                        ctx.arenas,
                        &ctx.table,
                        scope,
                        &mut mctx.diagnostics,
                        *ident,
                    )?;
                    let VSymbol::Parameter(v) = &ctx.table[sid].content else {
                        mctx.diagnostics.warnings.push((
                            ctx.arenas.get_span(system_task_enable),
                            "ignored: not yet supported path".to_string(),
                        ));
                        return Ok(builder);
                    };
                    if v.clone().into_bits().count_zeros() != v.ty().bit_length().get() {
                        mctx.diagnostics.warnings.push((
                            ctx.arenas.get_span(system_task_enable),
                            "ignored: not yet supported path".to_string(),
                        ));
                        return Ok(builder);
                    }
                    String::new()
                }
                _ => {
                    mctx.diagnostics.warnings.push((
                        ctx.arenas.get_span(system_task_enable),
                        "ignored: not yet supported path".to_string(),
                    ));
                    return Ok(builder);
                }
            };
            let Some(Expr::Ident(ident, exprs, range_expr)) = &*expressions.get(1) else {
                mctx.diagnostics
                    .not_yet_implemented(ctx.arenas.get_span(system_task_enable), "invalid memory");
                return Err(());
            };
            if !exprs.is_empty() || range_expr.is_some() {
                mctx.diagnostics.not_yet_implemented(
                    ctx.arenas.get_span(system_task_enable),
                    "array elements and ranges not supported yet",
                );
                return Err(());
            }
            let symbol = try_resolve_signal(
                &mctx.gl,
                ctx.arenas,
                &ctx.table,
                scope,
                &mut mctx.diagnostics,
                *ident,
            )?;
            // IEEE Std 1364-2005, 17.2.9: the data is loaded into a memory, which is a variable.
            if symbol.kind != SignalKind::Variable {
                mctx.diagnostics.memory_not_a_variable(
                    hident_span(ctx.arenas, *ident),
                    if system_task_ident == "readmemb" {
                        "$readmemb"
                    } else {
                        "$readmemh"
                    },
                );
                return Err(());
            }
            if symbol.dims.len() != 1 {
                mctx.diagnostics.not_yet_implemented(
                    hident_span(ctx.arenas, *ident),
                    "only single arrays are supported as memory at the moment",
                );
                return Err(());
            }

            // The start and finish addresses.
            let mut addresses = [None, None];
            for (i, address) in addresses.iter_mut().enumerate() {
                let Some(expr) = (expressions.len() > i + 2)
                    .then(|| AstId::transpose_option(expressions.get(i + 2)))
                    .flatten()
                else {
                    continue;
                };
                let value = eval_constant_expr(
                    &mctx.gl,
                    ctx.arenas,
                    &ctx.table,
                    scope,
                    &mut mctx.diagnostics,
                    expr.into_constant(),
                    None,
                )?;
                let Some(value) = value.into_bits().as_i64() else {
                    mctx.diagnostics.not_yet_implemented(
                        ctx.arenas.get_span(expr),
                        "only addresses without x or z are supported",
                    );
                    return Err(());
                };
                *address = Some(value);
            }
            let [start_address, finish_address] = addresses;

            let dim = symbol.dims[0];
            let signal = symbol.terminals.blocking_drive_signal();
            let variant = if system_task_ident == "readmemb" {
                ReadMemVariant::Binary
            } else {
                ReadMemVariant::Hexadecimal
            };
            let readmem = ReadMem {
                path,
                signal,
                offset: 0,
                limit: dim.num_elements.get(),
                stride: symbol.ty.bit_length(),
                variant,
                base_address: dim.offset,
                start_address,
                finish_address,
            };

            builder.intrinsic(
                mctx.gl(),
                IntrinsicOp::ReadMem(Box::new(readmem)),
                [].into(),
            );
        }

        // @Incomplete: Many variants here.
        _ => {
            mctx.diagnostics.not_yet_implemented(
                ctx.arenas.get_span(system_task_enable),
                "system task not yet implemented",
            );
            return Err(());
        }
    }
    Ok(builder)
}

#[expect(clippy::type_complexity)]
pub fn lower_write_arguments<'a>(
    ctx: &LowerContext<'a, '_>,
    mctx: &mut MutLowerContext<'a>,
    scope: SymbolId,
    system_task_enable: AstId<'a, SystemTaskEnable<'a>>,
    builder: &mut BasicBlockBuilder,
    default_base: Base,
) -> Result<(String, Vec<(usize, DynFormatArgument)>, Vec<VariableKey>), ()> {
    let expressions = system_task_enable.expressions;
    let mut format_string_content = String::new();
    let mut format_string_arguments = Vec::new();
    let mut format_string_args = Vec::new();
    let mut required_arguments_left = 0;
    for expr in expressions.iter() {
        let Some(expr) = AstId::transpose_option(expr) else {
            // LRM 17.1.1: Any null argument produces a single space character in the display.
            format_string_content.push(' ');
            continue;
        };

        if let Some(str_literal) = expr.into_str_literal()
            && required_arguments_left == 0
        {
            let str_literal = &ctx.arenas.text[str_literal.0.start..str_literal.0.end];

            let mut at = 0;
            while let Some(next) = str_literal[at..].find('%') {
                format_string_content.push_str(&str_literal[at..at + next]);

                let mut remaining = &str_literal[at + next + 1..];
                at += next + 1;

                // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 279
                // > For each % character (except %m and %%) that appears in a string, a
                // > corresponding expression shall follow the string in the argument list.
                if remaining.starts_with(['m', 'M']) {
                    at += 1;
                    let scope_name = ctx.table[scope].name();
                    format_string_content.push_str(&ctx.arenas.ident_table[scope_name]);
                    continue;
                } else if remaining.starts_with('%') {
                    format_string_content.push('%');
                    at += 1;
                    continue;
                }

                required_arguments_left += 1;

                macro_rules! padding_overflow {
                    () => {{
                        mctx.diagnostics
                            .not_yet_implemented(ctx.arenas.get_span(expr), "padding overflow");
                    }};
                }

                let nums_start_with_zero = remaining.starts_with('0');
                let mut pad_size = None;
                while let Some(&b) = remaining.as_bytes().first()
                    && b.is_ascii_digit()
                {
                    if pad_size.is_some() || !remaining.starts_with('0') {
                        let p = pad_size.get_or_insert(0u32);
                        *p = p.checked_mul(10u32).ok_or_else(|| padding_overflow!())?;
                        *p = p
                            .checked_add((b - b'0') as u32)
                            .ok_or_else(|| padding_overflow!())?;
                    }

                    at += 1;
                    remaining = &remaining[1..];
                }

                macro_rules! precision_overflow {
                    () => {{
                        mctx.diagnostics
                            .not_yet_implemented(ctx.arenas.get_span(expr), "precision overflow");
                    }};
                }

                let mut precision = None;
                if remaining.starts_with('.') {
                    at += 1;
                    remaining = &remaining[1..];

                    let mut p = 0u32;
                    while let Some(&b) = remaining.as_bytes().first()
                        && b.is_ascii_digit()
                    {
                        p = p.checked_mul(10u32).ok_or_else(|| precision_overflow!())?;
                        p = p
                            .checked_add((b - b'0') as u32)
                            .ok_or_else(|| precision_overflow!())?;
                        at += 1;
                        remaining = &remaining[1..];
                    }
                    let p = NonMaxU32::new(p).ok_or_else(|| precision_overflow!())?;
                    precision = Some(p);
                }

                let Some(b) = remaining.as_bytes().first() else {
                    format_string_arguments
                        .push((format_string_content.len(), DynFormatArgument::default()));
                    continue;
                };

                at += 1;
                let base = match b {
                    b'h' | b'H' => Base::Hexadecimal,
                    b'x' | b'X' => Base::Hexadecimal, // @NOTE: Not in spec: but used by Icarus Verilog
                    b'd' | b'D' => Base::Decimal,
                    b'o' | b'O' => Base::Octal,
                    b'b' | b'B' => Base::Binary,
                    b'c' | b'C' => Base::Char,
                    b's' | b'S' => Base::Ascii,
                    b't' | b'T' => Base::Time,
                    b'l' | b'L' | b'v' | b'V' | b'u' | b'U' | b'z' | b'Z' => {
                        mctx.diagnostics.not_yet_implemented(
                            ctx.arenas.get_span(expr),
                            "format specifier not yet supported",
                        );
                        return Err(());
                    }
                    b'e' | b'E' => Base::Exponential,
                    b'f' | b'F' => Base::Float,
                    b'g' | b'G' => Base::FloatAdaptive,
                    _ => {
                        mctx.diagnostics.not_yet_implemented(
                            ctx.arenas.get_span(expr),
                            "unknown format specifier",
                        );
                        return Err(());
                    }
                };

                let padding = if let Some(pad_size) = pad_size {
                    Padding::ZeroPaddedTo(pad_size)
                } else if nums_start_with_zero {
                    Padding::NoPadding
                } else {
                    Padding::ZeroPaddedToSize
                };

                if precision.is_some() && !base.is_fp_representation() {
                    mctx.diagnostics.not_yet_implemented(
                        ctx.arenas.get_span(expr),
                        "cannot have floating point precision for non-float",
                    );
                    return Err(());
                }

                format_string_arguments.push((
                    format_string_content.len(),
                    DynFormatArgument {
                        padding,
                        base,
                        precision,
                        signed: false,
                        prefix: false,
                        // `%t` is scaled relative to the module's time unit.
                        time_unit: ctx.time_scale.unit,
                    },
                ));
            }
            format_string_content.push_str(&str_literal[at..]);
        } else {
            let (mut var, var_ty) = lower_expr(ctx, mctx, scope, builder, expr, None)?;
            if required_arguments_left == 0 {
                format_string_arguments.push((
                    format_string_content.len(),
                    DynFormatArgument {
                        padding: if default_base == Base::Decimal {
                            Padding::NoPadding
                        } else {
                            Padding::ZeroPaddedToSize
                        },
                        base: if var_ty.is_real() {
                            Base::Float
                        } else {
                            default_base
                        },
                        signed: var_ty.is_signed(),
                        precision: None,
                        prefix: false,
                        time_unit: ctx.time_scale.unit,
                    },
                ));
            } else {
                required_arguments_left -= 1;
                let Some((_, dyn_fmt)) = format_string_arguments.get_mut(format_string_args.len())
                else {
                    mctx.diagnostics.not_yet_implemented(
                        ctx.arenas.get_span(system_task_enable),
                        "extra arguments",
                    );
                    return Err(());
                };
                dyn_fmt.signed = var_ty.is_signed();
                // `%t` on a real value (e.g. `$realtime`) needs the real-aware
                // time formatter; the integer path would read the raw f64 bits.
                if dyn_fmt.base == Base::Time && var_ty.is_real() {
                    dyn_fmt.base = Base::TimeReal;
                }
                if dyn_fmt.base.is_fp_representation() {
                    var = to_real(mctx.gl(), builder, var, var_ty);
                }
            }
            format_string_args.push(var);
        }
    }
    if required_arguments_left > 0 {
        mctx.diagnostics.not_yet_implemented(
            ctx.arenas.get_span(system_task_enable),
            "missing or extra arguments",
        );
        return Err(());
    }
    Ok((
        format_string_content,
        format_string_arguments,
        format_string_args,
    ))
}
