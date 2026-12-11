use vogls_frontend::symbol_table::SymbolId;
use vogls_ir::token_range::TokenRange;
use vogls_ir::{
    BasicBlockBuilder, Bits, ProcessBuilder, ProcessKind, SCALAR_VSIZE, Signal, SignalFlags,
    SignalKey, SignalSlice, Time, VariableKey, VectorSize, WatchCondition,
};
use vogls_utils::OrderedSet;

use crate::ast::AstId;
use crate::ast::expr::Expr;
use crate::ast::module::{
    CmosSwitchType, EnableGateType, GateInstantiation, MosSwitchType, NInputGateInstance,
    NInputGateInstantiation, NInputGateType, NOutputGateInstance, NOutputGateInstantiation,
    NOutputGateType, NameOfGateInstance,
};
use crate::ast::statement::{Delay2, Delay3, DelayValue, MinTypMaxExpression, NetLValue};
use crate::lower::assign::net_lvalue_bit_length;
use crate::lower::delay::{DelayExpr, try_push_const_delays};
use crate::lower::delay_pointer::DelayPtr;
use crate::lower::drivers::{BidirKind, DelayKind, DriveOutputFn, ExprSource, GateDelay};
use crate::lower::expression::get_expr_type;
use crate::lower::expression::{get_used_signals, lower_expr, truncate_or_extend};
use crate::lower::fuse::{
    RequiredSignalKind, SiteTerminal, SiteType, SourceSite, SourceSiteContent, expr_to_src_sites,
    net_flat_lvalue_to_dsts, slice_dst_sites,
};
use crate::lower::statement::procedural_timing_control::{
    evaluate_delay_value_as_ticks, lower_min_typ_max_delay,
};
use crate::lower::{LowerContext, MutLowerContext, VType, eval_constant_expr};

pub fn lower<'a>(
    ctx: &LowerContext<'a, '_>,
    mctx: &mut MutLowerContext<'a>,
    scope: SymbolId,
    id: AstId<'a, GateInstantiation<'a>>,
) -> Result<(), ()> {
    use GateInstantiation as G;
    match &*id {
        G::Enable(enable_switch) => {
            if enable_switch.drive_strength.is_some() {
                mctx.diagnostics.not_yet_implemented(
                    ctx.arenas.get_span(*enable_switch),
                    "enable gates with drive strength are not yet supported",
                );
                return Err(());
            }
            for (index, i) in enable_switch.instances.iter().enumerate() {
                push_gate(
                    ctx,
                    mctx,
                    scope,
                    (id, index, 0),
                    i.name,
                    i.output_terminal,
                    enable_switch.delay.map(GateDelay::Delay3),
                    [i.enable_terminal, i.input_terminal],
                )?;
            }
        }
        G::Mos(mos_switch) => {
            for (index, i) in mos_switch.instances.iter().enumerate() {
                push_gate(
                    ctx,
                    mctx,
                    scope,
                    (id, index, 0),
                    i.name,
                    i.output_terminal,
                    mos_switch.delay.map(GateDelay::Delay3),
                    [i.enable_terminal, i.input_terminal],
                )?;
            }
        }
        G::Cmos(cmos_switch) => {
            for (index, i) in cmos_switch.instances.iter().enumerate() {
                push_gate(
                    ctx,
                    mctx,
                    scope,
                    (id, index, 0),
                    i.name,
                    i.output_terminal,
                    cmos_switch.delay.map(GateDelay::Delay3),
                    [i.ncontrol_terminal, i.pcontrol_terminal, i.input_terminal],
                )?;
            }
        }
        G::PassSwitch(pass_switch) => {
            for i in pass_switch.instances.iter() {
                lower_pass_switch_instance(ctx, mctx, scope, i.name, i.fst, i.snd)?;
            }
        }
        G::PassEn(_) => {
            mctx.diagnostics.not_yet_implemented(
                ctx.arenas.get_span(id),
                "gate instantiation type not yet implemented",
            );
            return Err(());
        }
        g @ (G::Pullup(pull_gate) | G::Pulldown(pull_gate)) => {
            if pull_gate.pullup_strength.is_some() {
                mctx.diagnostics.not_yet_implemented(
                    ctx.arenas.get_span(*pull_gate),
                    "pulldown/pullup gates with drive strength are not yet supported",
                );
                return Err(());
            }

            for instance in pull_gate.instances.iter() {
                let output_bit_length =
                    net_lvalue_bit_length(ctx, mctx, scope, instance.output_terminal)?;
                // Every instance of an array drives its bit, or all of them the same bit, which is
                // the same as a single instance driving the whole terminal.
                if let Some(len) = gate_array_len(ctx, mctx, scope, instance.name)? {
                    check_gate_array_terminal(
                        mctx,
                        ctx.arenas.get_span(instance.output_terminal),
                        output_bit_length,
                        len,
                    )?;
                }
                let value = if matches!(g, G::Pullup(_)) {
                    Bits::new_ones(output_bit_length)
                } else {
                    Bits::new_zeroed(output_bit_length)
                };
                net_lvalue_to_dsts(ctx, mctx, scope, instance.output_terminal)?;
                mctx.fuse_srcs_scratch.clear();
                mctx.fuse_srcs_scratch.push(SourceSite {
                    content: SourceSiteContent::Constant(value),
                    ty: SiteType::Unsigned,
                });
                mctx.driver_resolution
                    .push_sites(
                        &mctx.gl,
                        &mctx.fuse_srcs_scratch,
                        &mctx.fuse_dsts_scratch,
                        None,
                    )
                    .expect("a constant can always be wired");
            }
        }
        G::NInput(ninput) => {
            let NInputGateInstantiation {
                gatetype: _,
                drive_strength,
                delay2,
                instances,
            } = &**ninput;

            if let Some(drive_strength) = drive_strength {
                mctx.diagnostics.warn_not_yet_implemented(
                    ctx.arenas.get_item_span(*drive_strength),
                    "Drive strength is ignored.",
                );
            }

            for (index, instance) in instances.iter().enumerate() {
                let NInputGateInstance {
                    name,
                    output_terminal,
                    input_terminals,
                } = &*instance;

                assert!(!input_terminals.is_empty());
                push_gate(
                    ctx,
                    mctx,
                    scope,
                    (id, index, 0),
                    *name,
                    *output_terminal,
                    delay2.map(GateDelay::Delay2),
                    input_terminals.iter(),
                )?;
            }
        }
        G::NOutput(noutput) => {
            let NOutputGateInstantiation {
                gatetype: _,
                drive_strength,
                delay2,
                instances,
            } = &**noutput;

            if let Some(drive_strength) = drive_strength {
                mctx.diagnostics.warn_not_yet_implemented(
                    ctx.arenas.get_item_span(*drive_strength),
                    "Drive strength is ignored.",
                );
            }

            for (index, instance) in instances.iter().enumerate() {
                let NOutputGateInstance {
                    name,
                    output_terminals,
                    input_terminal,
                } = &*instance;

                for (output, output_terminal) in output_terminals.iter().enumerate() {
                    push_gate(
                        ctx,
                        mctx,
                        scope,
                        (id, index, output),
                        *name,
                        output_terminal,
                        delay2.map(GateDelay::Delay2),
                        [*input_terminal],
                    )?;
                }
            }
        }
    }

    Ok(())
}

/// The instance `index` of an array of `len` gate instances.
///
/// IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 78
///
/// """
/// - For each port or terminal where the bit length of the instance-array port expression is the
///   same as the bit length of the single-instance port, the instance-array port expression shall
///   be connected to each single-instance port.
/// - If bit lengths are different, each instance shall get a part-select of the port expression as
///   specified in the range, starting with the right-hand index.
/// - Too many or too few bits to connect to all the instances shall be considered an error.
///
/// """
///
/// The terminals of a single gate instance are scalars, so a terminal of an array has either one
/// bit, which is connected to every instance, or `len` bits, of which instance `index` gets bit
/// `index`. As gate instances cannot be referred to, the direction of the range does not matter.
#[derive(Clone, Copy)]
pub struct GateArrayElement {
    pub index: u32,
    pub len: u32,
}

/// The number of instances in the array of gate instances that `name` declares, `None` if it does
/// not declare an array.
fn gate_array_len<'a>(
    ctx: &LowerContext<'a, '_>,
    mctx: &mut MutLowerContext<'a>,
    scope: SymbolId,
    name: Option<AstId<'a, NameOfGateInstance<'a>>>,
) -> Result<Option<u32>, ()> {
    let Some(range) = name.and_then(|name| name.range) else {
        return Ok(None);
    };
    let mut eval = |expr| {
        eval_constant_expr(
            &mctx.gl,
            ctx.arenas,
            &ctx.table,
            scope,
            &mut mctx.diagnostics,
            expr,
            None,
        )
    };
    let msb = eval(range.msb)?;
    let lsb = eval(range.lsb)?;
    let len = match (msb.as_integer(), lsb.as_integer()) {
        (Some(msb), Some(lsb)) => u32::try_from(msb.abs_diff(lsb))
            .ok()
            .and_then(|len| len.checked_add(1)),
        _ => None,
    };
    let Some(len) = len else {
        mctx.diagnostics.not_yet_implemented(
            ctx.arenas.get_span(range),
            "range of an array of gate instances is not an integer",
        );
        return Err(());
    };
    Ok(Some(len))
}

/// Checks that a terminal of `width` bits at `at` can be connected to an array of `len` gate
/// instances.
fn check_gate_array_terminal(
    mctx: &mut MutLowerContext<'_>,
    at: TokenRange,
    width: VectorSize,
    len: u32,
) -> Result<(), ()> {
    if width != SCALAR_VSIZE && width.get() != len {
        mctx.diagnostics
            .gate_array_terminal_width(at, width.get(), len);
        return Err(());
    }
    Ok(())
}

/// Pushes output `output` of instance `index` of `gate`, which drives `output_terminal` after
/// `delay` and is evaluated from `inputs`. If the instance declares an array of instances with
/// `name`, it pushes every instance of the array.
#[allow(clippy::too_many_arguments)]
fn push_gate<'a>(
    ctx: &LowerContext<'a, '_>,
    mctx: &mut MutLowerContext<'a>,
    scope: SymbolId,
    (gate, index, output): (AstId<'a, GateInstantiation<'a>>, usize, usize),
    name: Option<AstId<'a, NameOfGateInstance<'a>>>,
    output_terminal: AstId<'a, NetLValue<'a>>,
    delay: Option<GateDelay<'a>>,
    inputs: impl IntoIterator<Item = AstId<'a, Expr<'a>>>,
) -> Result<(), ()> {
    let inputs: Vec<_> = inputs.into_iter().collect();
    let mut reads = OrderedSet::new();
    for &input in &inputs {
        get_used_signals(ctx, mctx, scope, &mut reads, input)?;
    }

    let output_bit_length = net_lvalue_bit_length(ctx, mctx, scope, output_terminal)?;
    let instance = u32::try_from(index).unwrap();
    let output = u32::try_from(output).unwrap();

    let Some(len) = gate_array_len(ctx, mctx, scope, name)? else {
        let delay = delay
            .map(|delay| gate_delay_kind(ctx, mctx, scope, delay, output_bit_length))
            .transpose()?;
        net_lvalue_to_dsts(ctx, mctx, scope, output_terminal)?;
        let primitive = ExprSource::Gate {
            gate,
            scope,
            instance,
            output,
            element: None,
        };
        mctx.driver_resolution.push_primitive(
            &mut mctx.gl,
            ctx.logic_mode,
            primitive,
            &mctx.fuse_dsts_scratch,
            output_bit_length,
            delay,
            reads.items,
        );
        return Ok(());
    };

    let mut error = check_gate_array_terminal(
        mctx,
        ctx.arenas.get_span(output_terminal),
        output_bit_length,
        len,
    )
    .is_err();
    for &input in &inputs {
        let ty = get_expr_type(
            &mctx.gl,
            ctx.arenas,
            &ctx.table,
            scope,
            &mut mctx.diagnostics,
            input,
        )?;
        error |= check_gate_array_terminal(mctx, ctx.arenas.get_span(input), ty.bit_length(), len)
            .is_err();
    }
    if error {
        return Err(());
    }

    let delay = delay
        .map(|delay| gate_delay_kind(ctx, mctx, scope, delay, SCALAR_VSIZE))
        .transpose()?;
    for index in 0..len {
        net_lvalue_to_dsts(ctx, mctx, scope, output_terminal)?;
        if output_bit_length != SCALAR_VSIZE {
            let bit = SignalSlice::from_width(index, SCALAR_VSIZE).unwrap();
            if slice_dst_sites(&mut mctx.fuse_dsts_scratch, bit).is_err() {
                mctx.diagnostics
                    .output_expr_not_allowed(ctx.arenas.get_span(output_terminal));
                return Err(());
            }
        }
        let primitive = ExprSource::Gate {
            gate,
            scope,
            instance,
            output,
            element: Some(GateArrayElement { index, len }),
        };
        mctx.driver_resolution.push_primitive(
            &mut mctx.gl,
            ctx.logic_mode,
            primitive,
            &mctx.fuse_dsts_scratch,
            SCALAR_VSIZE,
            delay.clone(),
            reads.items.clone(),
        );
    }
    Ok(())
}

/// Lowers the input `terminal` of a gate instance. For an instance of an array of instances, see
/// [`GateArrayElement`], this is its bit of the terminal.
fn lower_terminal<'a>(
    ctx: &LowerContext<'a, '_>,
    mctx: &mut MutLowerContext<'a>,
    scope: SymbolId,
    builder: &mut BasicBlockBuilder,
    terminal: AstId<'a, Expr<'a>>,
    context_width: Option<VectorSize>,
    element: Option<GateArrayElement>,
) -> Result<(VariableKey, VType), ()> {
    let Some(element) = element else {
        return lower_expr(ctx, mctx, scope, builder, terminal, context_width);
    };
    let (value, ty) = lower_expr(ctx, mctx, scope, builder, terminal, None)?;
    if ty.bit_length() == SCALAR_VSIZE {
        return Ok((value, ty));
    }
    let bit = builder.slice_constant(mctx.gl(), value, element.index, SCALAR_VSIZE);
    Ok((bit, VType::UnsignedNet(SCALAR_VSIZE)))
}

/// The bit length of the `output_terminal` of a gate instance, which is a scalar for an instance
/// of an array of instances.
fn gate_output_bit_length<'a>(
    ctx: &LowerContext<'a, '_>,
    mctx: &mut MutLowerContext<'a>,
    scope: SymbolId,
    output_terminal: AstId<'a, NetLValue<'a>>,
    element: Option<GateArrayElement>,
) -> Result<VectorSize, ()> {
    match element {
        Some(_) => Ok(SCALAR_VSIZE),
        None => net_lvalue_bit_length(ctx, mctx, scope, output_terminal),
    }
}

/// Collects the destinations of `output_terminal` into `mctx.fuse_dsts_scratch`, from least to
/// most significant.
pub(crate) fn net_lvalue_to_dsts<'a>(
    ctx: &LowerContext<'a, '_>,
    mctx: &mut MutLowerContext<'a>,
    scope: SymbolId,
    output_terminal: AstId<'a, NetLValue<'a>>,
) -> Result<(), ()> {
    mctx.fuse_dsts_scratch.clear();
    mctx.fuse_srcs_scratch.clear();
    for net_flat_lvalue in output_terminal.0.iter().rev() {
        net_flat_lvalue_to_dsts(
            ctx,
            &mctx.gl,
            &mut mctx.fuse_dsts_scratch,
            &mut mctx.fuse_srcs_scratch,
            &mut mctx.diagnostics,
            scope,
            net_flat_lvalue,
        )?;
    }
    Ok(())
}

/// Lowers output `output` of instance `instance` of `gate` to a process that drives its value
/// with `drive`.
pub(crate) fn lower_gate_primitive<'a>(
    ctx: &LowerContext<'a, '_>,
    mctx: &mut MutLowerContext<'a>,
    scope: SymbolId,
    gate: AstId<'a, GateInstantiation<'a>>,
    instance: u32,
    output: u32,
    element: Option<GateArrayElement>,
    drive: &DriveOutputFn<'a, '_>,
) -> Result<(), ()> {
    let instance = instance as usize;
    let mut sensitivity_list = OrderedSet::new();

    use GateInstantiation as G;
    let (proc_builder, mut bb_builder, value) = match &*gate {
        G::Enable(enable_switch) => {
            let i = enable_switch.instances.get(instance);
            get_used_signals(ctx, mctx, scope, &mut sensitivity_list, i.enable_terminal)?;
            get_used_signals(ctx, mctx, scope, &mut sensitivity_list, i.input_terminal)?;

            let (proc_builder, mut bb_builder) = ProcessBuilder::new(
                mctx.gl(),
                ProcessKind::Udp,
                ctx.arenas.get_span(*enable_switch),
            );

            let (data, _) = lower_terminal(
                ctx,
                mctx,
                scope,
                &mut bb_builder,
                i.input_terminal,
                None,
                element,
            )?;
            let (control, _) = lower_terminal(
                ctx,
                mctx,
                scope,
                &mut bb_builder,
                i.enable_terminal,
                None,
                element,
            )?;

            // @NOTE: We collapse L/H to `x`.
            let data = bb_builder.truncate(mctx.gl(), data, SCALAR_VSIZE);
            let data = bb_builder.z_to_x(mctx.gl(), data);
            let control = bb_builder.truncate(mctx.gl(), control, SCALAR_VSIZE);
            let control = bb_builder.z_to_x(mctx.gl(), control);

            let z = bb_builder.constant(mctx.gl(), Bits::new_high_impedance(SCALAR_VSIZE));
            let out = match enable_switch.gatetype.item {
                EnableGateType::BufIf0 => bb_builder.select_merge(mctx.gl(), control, z, data),
                EnableGateType::BufIf1 => bb_builder.select_merge(mctx.gl(), control, data, z),
                EnableGateType::NotIf0 => {
                    let data = bb_builder.binary_not(mctx.gl(), data);
                    bb_builder.select_merge(mctx.gl(), control, z, data)
                }
                EnableGateType::NotIf1 => {
                    let data = bb_builder.binary_not(mctx.gl(), data);
                    bb_builder.select_merge(mctx.gl(), control, data, z)
                }
            };
            (proc_builder, bb_builder, out)
        }
        G::Mos(mos_switch) => {
            const CONTEXT_WIDTH: Option<VectorSize> = Some(SCALAR_VSIZE);
            let i = mos_switch.instances.get(instance);
            get_used_signals(ctx, mctx, scope, &mut sensitivity_list, i.enable_terminal)?;
            get_used_signals(ctx, mctx, scope, &mut sensitivity_list, i.input_terminal)?;

            let (proc_builder, mut bb_builder) = ProcessBuilder::new(
                mctx.gl(),
                ProcessKind::Udp,
                ctx.arenas.get_span(*mos_switch),
            );

            let (data, _) = lower_terminal(
                ctx,
                mctx,
                scope,
                &mut bb_builder,
                i.input_terminal,
                CONTEXT_WIDTH,
                element,
            )?;
            let (control, _) = lower_terminal(
                ctx,
                mctx,
                scope,
                &mut bb_builder,
                i.enable_terminal,
                CONTEXT_WIDTH,
                element,
            )?;

            let data = bb_builder.truncate(mctx.gl(), data, SCALAR_VSIZE);
            let control = bb_builder.truncate(mctx.gl(), control, SCALAR_VSIZE);

            let z = bb_builder.constant(mctx.gl(), Bits::new_high_impedance(SCALAR_VSIZE));
            let out = match mos_switch.gatetype.item {
                MosSwitchType::NMos | MosSwitchType::RNMos => {
                    let control = bb_builder.binary_not(mctx.gl(), control);
                    bb_builder.select_merge(mctx.gl(), control, z, data)
                }
                MosSwitchType::PMos | MosSwitchType::RPMos => {
                    bb_builder.select_merge(mctx.gl(), control, z, data)
                }
            };
            let data_is_z = bb_builder.case_equals_constant(
                mctx.gl(),
                data,
                Bits::new_high_impedance(SCALAR_VSIZE),
            );
            let out = bb_builder.select(mctx.gl(), data_is_z, z, out);
            (proc_builder, bb_builder, out)
        }
        G::Cmos(cmos_switch) => {
            const CONTEXT_WIDTH: Option<VectorSize> = Some(SCALAR_VSIZE);
            let i = cmos_switch.instances.get(instance);
            get_used_signals(ctx, mctx, scope, &mut sensitivity_list, i.ncontrol_terminal)?;
            get_used_signals(ctx, mctx, scope, &mut sensitivity_list, i.pcontrol_terminal)?;
            get_used_signals(ctx, mctx, scope, &mut sensitivity_list, i.input_terminal)?;

            let (proc_builder, mut bb_builder) = ProcessBuilder::new(
                mctx.gl(),
                ProcessKind::Udp,
                ctx.arenas.get_span(*cmos_switch),
            );

            let (data, _) = lower_terminal(
                ctx,
                mctx,
                scope,
                &mut bb_builder,
                i.input_terminal,
                CONTEXT_WIDTH,
                element,
            )?;
            let (ncontrol, _) = lower_terminal(
                ctx,
                mctx,
                scope,
                &mut bb_builder,
                i.ncontrol_terminal,
                CONTEXT_WIDTH,
                element,
            )?;
            let (pcontrol, _) = lower_terminal(
                ctx,
                mctx,
                scope,
                &mut bb_builder,
                i.pcontrol_terminal,
                CONTEXT_WIDTH,
                element,
            )?;

            let data = bb_builder.truncate(mctx.gl(), data, SCALAR_VSIZE);
            let ncontrol = bb_builder.truncate(mctx.gl(), ncontrol, SCALAR_VSIZE);
            let pcontrol = bb_builder.truncate(mctx.gl(), pcontrol, SCALAR_VSIZE);

            let z = bb_builder.constant(mctx.gl(), Bits::new_high_impedance(SCALAR_VSIZE));
            let out = match cmos_switch.gatetype.item {
                CmosSwitchType::Cmos | CmosSwitchType::Rcmos => {
                    let andn_control = bb_builder.andnot(mctx.gl(), pcontrol, ncontrol);

                    // out = z    (if both OFF)
                    // out = data (otherwise)
                    bb_builder.select_merge(mctx.gl(), andn_control, z, data)
                }
            };
            let data_is_z = bb_builder.case_equals_constant(
                mctx.gl(),
                data,
                Bits::new_high_impedance(SCALAR_VSIZE),
            );
            let out = bb_builder.select(mctx.gl(), data_is_z, z, out);
            (proc_builder, bb_builder, out)
        }
        G::NInput(id) => {
            let NInputGateInstance {
                name: _,
                output_terminal,
                input_terminals,
            } = &*id.instances.get(instance);

            let (proc_builder, mut bb_builder) =
                ProcessBuilder::new(mctx.gl(), ProcessKind::Udp, ctx.arenas.get_span(*id));

            let output_bit_length =
                gate_output_bit_length(ctx, mctx, scope, *output_terminal, element)?;

            let input = input_terminals.first().unwrap();
            get_used_signals(ctx, mctx, scope, &mut sensitivity_list, input)?;
            let (value, value_ty) = lower_terminal(
                ctx,
                mctx,
                scope,
                &mut bb_builder,
                input,
                Some(output_bit_length),
                element,
            )?;
            let mut value = truncate_or_extend(
                mctx.gl(),
                &mut bb_builder,
                value,
                value_ty,
                output_bit_length,
            );
            for input in input_terminals.iter().skip(1) {
                get_used_signals(ctx, mctx, scope, &mut sensitivity_list, input)?;
                let (input, input_ty) = lower_terminal(
                    ctx,
                    mctx,
                    scope,
                    &mut bb_builder,
                    input,
                    Some(output_bit_length),
                    element,
                )?;
                let input = truncate_or_extend(
                    mctx.gl(),
                    &mut bb_builder,
                    input,
                    input_ty,
                    output_bit_length,
                );

                use NInputGateType as T;
                match id.gatetype.item {
                    T::And | T::Nand => value = bb_builder.and(mctx.gl(), value, input),
                    T::Or | T::Nor => value = bb_builder.or(mctx.gl(), value, input),
                    T::Xor | T::Xnor => value = bb_builder.xor(mctx.gl(), value, input),
                }
            }

            if matches!(
                id.gatetype.item,
                NInputGateType::Nand | NInputGateType::Nor | NInputGateType::Xnor
            ) {
                value = bb_builder.binary_not(mctx.gl(), value);
            }
            (proc_builder, bb_builder, value)
        }
        G::NOutput(id) => {
            let NOutputGateInstance {
                name: _,
                output_terminals,
                input_terminal,
            } = &*id.instances.get(instance);
            let output_terminal = output_terminals.get(output as usize);

            let (proc_builder, mut bb_builder) =
                ProcessBuilder::new(mctx.gl(), ProcessKind::Udp, ctx.arenas.get_span(*id));

            get_used_signals(ctx, mctx, scope, &mut sensitivity_list, *input_terminal)?;

            let output_bit_length =
                gate_output_bit_length(ctx, mctx, scope, output_terminal, element)?;
            let (value, value_ty) = lower_terminal(
                ctx,
                mctx,
                scope,
                &mut bb_builder,
                *input_terminal,
                Some(output_bit_length),
                element,
            )?;
            let mut value = truncate_or_extend(
                mctx.gl(),
                &mut bb_builder,
                value,
                value_ty,
                output_bit_length,
            );
            match id.gatetype.item {
                NOutputGateType::Buf => value = bb_builder.z_to_x(mctx.gl(), value),
                NOutputGateType::Not => value = bb_builder.binary_not(mctx.gl(), value),
            }
            (proc_builder, bb_builder, value)
        }
        G::PassSwitch(_) | G::PassEn(_) | G::Pullup(_) | G::Pulldown(_) => {
            unreachable!("only gates with an output process are primitives")
        }
    };

    let entry_tr = proc_builder.entry();
    drive(mctx, &mut bb_builder, 0, value);
    bb_builder.watch_to(mctx.gl(), sensitivity_list.items, entry_tr);
    proc_builder.finalize(mctx.gl());

    Ok(())
}

/// Called with the new output value and the output value that is currently driven.
pub(crate) type GateDelayFn<'a, 'f> = dyn Fn(
        &mut MutLowerContext<'a>,
        &mut BasicBlockBuilder,
        VariableKey,
        VariableKey,
    ) -> Result<VariableKey, ()>
    + 'f;

/// Lowers the terminals of a `tran` / `rtran` switch to bidirectional connections.
///
/// Both terminals must resolve to (slices of) nets of the same width. The terminals are split
/// into pieces wherever either side crosses a signal boundary, e.g. for concatenations.
fn lower_pass_switch_instance<'a>(
    ctx: &LowerContext<'a, '_>,
    mctx: &mut MutLowerContext<'a>,
    scope: SymbolId,
    name: Option<AstId<'a, NameOfGateInstance<'a>>>,
    fst: AstId<'a, Expr<'a>>,
    snd: AstId<'a, Expr<'a>>,
) -> Result<(), ()> {
    let mut fst_sites = Vec::new();
    let mut snd_sites = Vec::new();
    for (terminal, sites) in [(fst, &mut fst_sites), (snd, &mut snd_sites)] {
        expr_to_src_sites(
            ctx,
            &mctx.gl,
            sites,
            scope,
            &mut mctx.diagnostics,
            terminal,
            SiteTerminal::Probe,
            RequiredSignalKind::Net,
        )?;
    }

    let to_slices = |mctx: &mut MutLowerContext<'a>, terminal, sites: Vec<SourceSite>| {
        sites
            .into_iter()
            .map(|site| match site.content {
                // The nets are declared in the drive graph from the start.
                SourceSiteContent::Signal { signal, slice, .. } => Ok((signal, slice)),
                SourceSiteContent::Constant(_)
                | SourceSiteContent::OutOfBounds { .. }
                | SourceSiteContent::Expr { .. } => {
                    mctx.diagnostics.not_yet_implemented(
                        ctx.arenas.get_span(terminal),
                        "only in-bounds nets can be used as a `tran` terminal",
                    );
                    Err(())
                }
            })
            .collect::<Result<Vec<_>, ()>>()
    };
    let fst_slices = to_slices(mctx, fst, fst_sites)?;
    let snd_slices = to_slices(mctx, snd, snd_sites)?;

    let width = |slices: &[(SignalKey, SignalSlice)]| -> u64 {
        slices.iter().map(|(_, s)| u64::from(s.width().get())).sum()
    };

    if let Some(len) = gate_array_len(ctx, mctx, scope, name)? {
        let mut error = false;
        for (terminal, slices) in [(fst, &fst_slices), (snd, &snd_slices)] {
            let terminal_width = u32::try_from(width(slices))
                .ok()
                .and_then(VectorSize::new)
                .unwrap();
            error |=
                check_gate_array_terminal(mctx, ctx.arenas.get_span(terminal), terminal_width, len)
                    .is_err();
        }
        if error {
            return Err(());
        }

        // Every instance connects its bit of both terminals, or the whole terminal if it is a
        // scalar.
        let bit_of = |slices: &[(SignalKey, SignalSlice)], index: u32| {
            if width(slices) == 1 {
                return slices.to_vec();
            }
            let mut offset = 0;
            for &(signal, slice) in slices {
                if index < offset + slice.width().get() {
                    let bit = SignalSlice::from_width(index - offset, SCALAR_VSIZE).unwrap();
                    return vec![(signal, slice.subslice(bit).unwrap())];
                }
                offset += slice.width().get();
            }
            unreachable!("the terminal has `len` bits");
        };
        for index in 0..len {
            mctx.driver_resolution.push_bidirectional_sites(
                &bit_of(&fst_slices, index),
                &bit_of(&snd_slices, index),
                BidirKind::Tran,
            );
        }
        return Ok(());
    }

    if width(&fst_slices) != width(&snd_slices) {
        mctx.diagnostics.not_yet_implemented(
            ctx.arenas.get_span(snd),
            "`tran` terminals of different widths are not yet supported",
        );
        return Err(());
    }

    mctx.driver_resolution
        .push_bidirectional_sites(&fst_slices, &snd_slices, BidirKind::Tran);

    Ok(())
}

pub(crate) fn lower_delay2<'a>(
    ctx: &LowerContext<'a, '_>,
    mctx: &mut MutLowerContext<'a>,
    scope: SymbolId,
    builder: &mut BasicBlockBuilder,
    delay2: AstId<'a, Delay2<'a>>,
    new_value: VariableKey,
    output_bit_length: VectorSize,
) -> Result<VariableKey, ()> {
    match &*delay2 {
        Delay2::Value(value) => lower_delay_value(ctx, mctx, scope, builder, *value),
        Delay2::Tuple(delay, None) => lower_min_typ_max_delay(ctx, mctx, scope, builder, *delay),
        Delay2::Tuple(rise, Some(fall)) => {
            let span = ctx.arenas.get_span(delay2);
            let transitions = TransitionDelays {
                rise: *rise,
                fall: *fall,
                turn_off: None,
            };
            transitions.lower(
                ctx,
                mctx,
                scope,
                builder,
                span,
                new_value,
                output_bit_length,
            )
        }
    }
}

pub(crate) fn lower_delay3<'a>(
    ctx: &LowerContext<'a, '_>,
    mctx: &mut MutLowerContext<'a>,
    scope: SymbolId,
    builder: &mut BasicBlockBuilder,
    delay3: AstId<'a, Delay3<'a>>,
    new_value: VariableKey,
    output_bit_length: VectorSize,
) -> Result<VariableKey, ()> {
    let (rise, fall, turn_off) = match &*delay3 {
        Delay3::Value(value) => return lower_delay_value(ctx, mctx, scope, builder, *value),
        Delay3::Single(delay) => {
            return lower_min_typ_max_delay(ctx, mctx, scope, builder, *delay);
        }
        Delay3::Double(rise, fall) => (*rise, *fall, None),
        Delay3::Triple(rise, fall, turn_off) => (*rise, *fall, Some(*turn_off)),
    };
    let span = ctx.arenas.get_span(delay3);
    let transitions = TransitionDelays {
        rise,
        fall,
        turn_off,
    };
    transitions.lower(
        ctx,
        mctx,
        scope,
        builder,
        span,
        new_value,
        output_bit_length,
    )
}

pub(crate) fn lower_delay_value<'a>(
    ctx: &LowerContext<'a, '_>,
    mctx: &mut MutLowerContext<'a>,
    scope: SymbolId,
    builder: &mut BasicBlockBuilder,
    value: AstId<'a, DelayValue>,
) -> Result<VariableKey, ()> {
    let delay = evaluate_delay_value_as_ticks(ctx, mctx, scope, value)?;
    Ok(builder.constant_u64(mctx.gl(), delay))
}

/// Separate delays for transitions to 1, 0 and `z`.
struct TransitionDelays<'a> {
    rise: AstId<'a, MinTypMaxExpression<'a>>,
    fall: AstId<'a, MinTypMaxExpression<'a>>,
    turn_off: Option<AstId<'a, MinTypMaxExpression<'a>>>,
}

impl<'a> TransitionDelays<'a> {
    fn lower(
        self,
        ctx: &LowerContext<'a, '_>,
        mctx: &mut MutLowerContext<'a>,
        scope: SymbolId,
        builder: &mut BasicBlockBuilder,
        span: TokenRange,
        new_value: VariableKey,
        output_bit_length: VectorSize,
    ) -> Result<VariableKey, ()> {
        if output_bit_length != SCALAR_VSIZE {
            mctx.diagnostics
                .not_yet_implemented(span, "rise and fall delays on non-scalar gate outputs");
            return Err(());
        }

        let rise = lower_min_typ_max_delay(ctx, mctx, scope, builder, self.rise)?;
        let fall = lower_min_typ_max_delay(ctx, mctx, scope, builder, self.fall)?;
        let turn_off = self
            .turn_off
            .map(|t| lower_min_typ_max_delay(ctx, mctx, scope, builder, t))
            .transpose()?;
        Ok(select_gate_delay(
            mctx, builder, rise, fall, turn_off, new_value,
        ))
    }
}

/// The delay of the transition of a scalar gate output to `new_value`, given its `rise`, `fall`
/// and `turn_off` delays.
pub(crate) fn select_gate_delay(
    mctx: &mut MutLowerContext<'_>,
    builder: &mut BasicBlockBuilder,
    rise: VariableKey,
    fall: VariableKey,
    turn_off: Option<VariableKey>,
    new_value: VariableKey,
) -> VariableKey {
    // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 101 (Table 7-9)
    //
    // Transitions to 1 take the rise delay and transitions to 0 take the fall delay. Transitions
    // to z take the turn-off delay, or the smaller of the rise and fall delay when there is none.
    // Transitions to x take the smallest of all delays.
    let min_rise_fall = builder.min(mctx.gl(), rise, fall);
    let (to_z, to_x) = match turn_off {
        None => (min_rise_fall, min_rise_fall),
        Some(turn_off) => (turn_off, builder.min(mctx.gl(), min_rise_fall, turn_off)),
    };

    let is_one = builder.case_equals_constant(mctx.gl(), new_value, Bits::from(true));
    let is_zero = builder.case_equals_constant(mctx.gl(), new_value, Bits::from(false));
    let is_z =
        builder.case_equals_constant(mctx.gl(), new_value, Bits::new_high_impedance(SCALAR_VSIZE));
    let delay = builder.select(mctx.gl(), is_z, to_z, to_x);
    let delay = builder.select(mctx.gl(), is_zero, fall, delay);
    builder.select(mctx.gl(), is_one, rise, delay)
}

/// The delay of an output of `bit_length` bits of a gate in `scope`: constant if all of its delays
/// are (see [`try_push_const_delays`]).
fn gate_delay_kind<'a>(
    ctx: &LowerContext<'a, '_>,
    mctx: &mut MutLowerContext<'a>,
    scope: SymbolId,
    delay: GateDelay<'a>,
    bit_length: VectorSize,
) -> Result<DelayKind<'a>, ()> {
    use DelayExpr as E;
    let (ptr, span) = match delay {
        GateDelay::Delay2(delay2) => {
            let ptr = match &*delay2 {
                Delay2::Value(value) => {
                    try_push_const_delays(ctx, mctx, scope, &[E::Value(*value)])
                }
                Delay2::Tuple(delay, None) => {
                    try_push_const_delays(ctx, mctx, scope, &[E::MinTypMax(*delay)])
                }
                Delay2::Tuple(rise, Some(fall)) => try_push_const_delays(
                    ctx,
                    mctx,
                    scope,
                    &[E::MinTypMax(*rise), E::MinTypMax(*fall)],
                ),
            }?;
            (ptr, ctx.arenas.get_span(delay2))
        }
        GateDelay::Delay3(delay3) => (
            try_push_delay3(ctx, mctx, scope, delay3)?,
            ctx.arenas.get_span(delay3),
        ),
    };
    let Some(delays) = ptr else {
        return Ok(DelayKind::Gate {
            delay,
            scope,
            time_scale: ctx.time_scale,
        });
    };
    if delays.num_delays() > 1 && bit_length != SCALAR_VSIZE {
        mctx.diagnostics
            .not_yet_implemented(span, "rise and fall delays on non-scalar gate outputs");
        return Err(());
    }
    Ok(DelayKind::ConstGate { delays, span })
}

/// Pushes the delays of `delay3` in `scope` if they are constant (see [`try_push_const_delays`]).
pub(crate) fn try_push_delay3<'a>(
    ctx: &LowerContext<'a, '_>,
    mctx: &mut MutLowerContext<'a>,
    scope: SymbolId,
    delay3: AstId<'a, Delay3<'a>>,
) -> Result<Option<DelayPtr>, ()> {
    use DelayExpr as E;
    let exprs: &[DelayExpr<'a>] = match &*delay3 {
        Delay3::Value(value) => &[E::Value(*value)],
        Delay3::Single(delay) => &[E::MinTypMax(*delay)],
        Delay3::Double(rise, fall) => &[E::MinTypMax(*rise), E::MinTypMax(*fall)],
        Delay3::Triple(rise, fall, turn_off) => &[
            E::MinTypMax(*rise),
            E::MinTypMax(*fall),
            E::MinTypMax(*turn_off),
        ],
    };
    try_push_const_delays(ctx, mctx, scope, exprs)
}

/// Lowers the constant delay `ptr` into `delays` of a scalar gate output for its transition to
/// `new_value`. A single delay applies to every transition.
pub(crate) fn lower_const_gate_delay(
    mctx: &mut MutLowerContext<'_>,
    builder: &mut BasicBlockBuilder,
    delays: &[Time],
    ptr: DelayPtr,
    new_value: VariableKey,
) -> VariableKey {
    let mut reader = ptr.reader(delays);
    let mut next = |mctx: &mut MutLowerContext<'_>, builder: &mut BasicBlockBuilder| {
        builder.constant_u64(mctx.gl(), reader.get().0)
    };
    let rise = next(mctx, builder);
    if ptr.num_delays() == 1 {
        return rise;
    }
    let fall = next(mctx, builder);
    let turn_off = (ptr.num_delays() == 3).then(|| next(mctx, builder));
    select_gate_delay(mctx, builder, rise, fall, turn_off, new_value)
}

/// Assigns a value to the output of a [`lower_delay_process`].
pub(crate) type AssignOutputFn<'a, 'f> =
    dyn Fn(&mut MutLowerContext<'a>, &mut BasicBlockBuilder, VariableKey) -> Result<(), ()> + 'f;

/// Builds a process that drives the value of the `input` signal onto an output with `assign`,
/// after the delay that `delay` gives.
pub(crate) fn lower_delay_process<'a>(
    mctx: &mut MutLowerContext<'a>,
    span: TokenRange,
    delay: &GateDelayFn<'a, '_>,
    assign: &AssignOutputFn<'a, '_>,
    input: SignalKey,
    output_bit_length: VectorSize,
) -> Result<(), ()> {
    let (mut delay_proc_builder, mut delay_bb_builder) =
        ProcessBuilder::new(mctx.gl(), ProcessKind::Udp, span);
    let delay_entry_tr = delay_proc_builder.entry();

    let new_value = delay_bb_builder.probe(mctx.gl(), input);

    // The value this process last drove onto the output.
    let mut flags = SignalFlags::EMPTY;
    flags.set(SignalFlags::POKE_T0, new_value.mode().is_two_value());
    let driven = mctx.gl.signals.insert(Signal {
        name: format!("GATE_DELAY_DRIVEN/{}", mctx.gl.signals.len()),
        size: output_bit_length,
        initialize: None,
        flags,
        origin: span,
        mode: new_value.mode(),
    });
    let driven_value = delay_bb_builder.probe(mctx.gl(), driven);

    let delay = delay(mctx, &mut delay_bb_builder, new_value, driven_value)?;

    // Only wait for the time that that is remaining.
    let time = delay_bb_builder.time(mctx.gl());
    let last_update = delay_bb_builder.lupdt(mctx.gl(), input);
    let elapsed = delay_bb_builder.minus(mctx.gl(), time, last_update);
    let elapsed = delay_bb_builder.min(mctx.gl(), elapsed, delay);
    let wait_time = delay_bb_builder.minus(mctx.gl(), delay, elapsed);

    let mut flags = SignalFlags::EMPTY;
    flags.set(SignalFlags::POKE_T0, new_value.mode().is_two_value());
    let scheduled = mctx.gl.signals.insert(Signal {
        name: format!("GATE_DELAY_SCHEDULED/{}", mctx.gl.signals.len()),
        size: output_bit_length,
        initialize: None,
        flags,
        origin: span,
        mode: new_value.mode(),
    });
    delay_bb_builder.drive(mctx.gl(), scheduled, new_value);

    let after_tr = delay_proc_builder.next_temporal_region(mctx.gl());
    delay_bb_builder.variable_wait_to(mctx.gl(), wait_time, after_tr);
    delay_bb_builder.finished_switch_to(mctx.gl(), after_tr.entry());

    // If the input changed, go back to waiting.
    let scheduled = delay_bb_builder.probe(mctx.gl(), scheduled);
    let value = delay_bb_builder.probe(mctx.gl(), input);
    let unchanged = delay_bb_builder.case_equals(mctx.gl(), scheduled, value);
    let mut reschedule_builder;
    (delay_bb_builder, reschedule_builder) = delay_bb_builder.double_branch(mctx.gl(), unchanged);
    reschedule_builder.temporal_jump_to(mctx.gl(), delay_entry_tr);

    assign(mctx, &mut delay_bb_builder, value)?;
    delay_bb_builder.drive(mctx.gl(), driven, value);

    delay_bb_builder.watch_to(mctx.gl(), vec![input], delay_entry_tr);
    let standing = [WatchCondition::entire_signal(&mctx.gl, input)].into();
    delay_proc_builder.set_standing(mctx.gl(), standing);
    delay_proc_builder.finalize(mctx.gl());

    Ok(())
}
