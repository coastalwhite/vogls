use vogls_bits::arithmetic::FvLogicValue;
use vogls_bits::{Bits, BitsDataRef, SixBitSize};
use vogls_codegen::lsra::{Slot, StackOffsets, StackTracker};
use vogls_codegen::{HeapAlignment, HeapBuilder, HeapRef, insert_bb_arg_copies};
use vogls_ir::watchers::{ProcessStart, WatchMap};
use vogls_ir::{
    BasicBlockKey, BasicBlockTerminator, BinaryImmOp, BinaryOp, ContextFormat, DisplayContext,
    GlobalContext, Instruction, IntrinsicOp, LabelDisplay, LogicMode, Offset, ProcessKey, ResizeOp,
    SCALAR_VSIZE, SelectImmArm, SelectMerge, ShiftImmOp, SignalBounds, SignalFlags, SignalKey,
    SignalSlice, UnaryOp, VSIZE_64, VariableKey, VariableMap, WatchEdge,
};
use vogls_runtime::RtSignalKey;
use vogls_runtime::watch::WatchLayout;
use vogls_utils::{VgHashMap, VgHashSet};

use crate::profile::BytecodeDebugInfo;
use crate::{
    BytecodeEncoder, BytecodeInstruction, InlineAddrOffset, InstructionPtr, IntrinsicOpEqWrap,
    Jump, Reg, Schedule, SignedImmediate,
};

use super::{BranchFalse, BranchTrue, RescheduleListen, RescheduleRegion, RescheduleWait};

enum JumpKind {
    Jump,
    BranchTrue(Reg),
    BranchFalse(Reg),
    Wait(Reg),
    WaitRegion(u8),
    Listen(u64),
}

pub struct LowerBytecodeOptions {
    pub emit: bool,
    pub has_plugins: bool,
    /// Collect a PC -> VIR -> temporal-region mapping into the `debug` argument
    /// of [`lower_process_to_bytecode`] for the sampling profiler.
    pub collect_debug: bool,
    /// Instrument the code to collect [`vogls_runtime::RuntimeStatistics`].
    pub stats: bool,
}

pub fn lower_process_to_bytecode(
    process: ProcessKey,
    gl: &GlobalContext,
    stack_tracker: &mut StackTracker,
    heap: &mut HeapBuilder,
    max_stack_words: &mut usize,
    watch_map: &WatchMap,
    watch_layout: &WatchLayout,
    schedule: &mut Schedule,
    watch_targets: &mut [InstructionPtr],
    signals: &[HeapRef],
    io_signals: &VgHashMap<SignalKey, RtSignalKey>,
    lupdt_indexes: &VgHashMap<RtSignalKey, u64>,
    bytecode: &mut BytecodeEncoder,
    options: &LowerBytecodeOptions,
    process_index: usize,
    mut debug: Option<&mut BytecodeDebugInfo>,
) {
    let process = &gl.processes[process];

    let debug_ctx = debug.is_some().then(|| {
        let mut ctx = DisplayContext::new(gl);
        for tr in &process.regions {
            ctx.prepare_process(tr.entry());
        }
        ctx
    });

    let mut bb_stack = Vec::new();
    let mut bb_stack2 = Vec::new();
    let mut bb_seen = VgHashSet::<BasicBlockKey>::default();
    let mut bb_arg_copies = VgHashMap::<BasicBlockKey, Vec<(VariableKey, VariableKey)>>::default();

    let mut assignment = VgHashMap::default();

    let mut post_order = Vec::<BasicBlockKey>::new();
    let start_offset = bytecode.data.len();
    let mut bb_offsets = VgHashMap::<BasicBlockKey, usize>::default();
    let mut emit_sizes = Vec::<u8>::new();
    let mut jump_targets = Vec::<(usize, BasicBlockKey, JumpKind)>::new();

    insert_bb_arg_copies(
        &process.regions,
        gl,
        &mut bb_stack2,
        &mut bb_seen,
        &mut bb_arg_copies,
    );

    // Standing processes are not scheduled in the active queue, instead their listeners are armed
    // right at the start.
    match watch_map.process_start(gl, process) {
        ProcessStart::Armed(_) | ProcessStart::Never => {}
        ProcessStart::Scheduled => schedule.push_active(InstructionPtr(bytecode.data.len() as u64)),
    }

    for tr in &process.regions {
        let debug_region = debug.as_deref_mut().map(|dbg| {
            let ctx = debug_ctx.as_ref().unwrap();
            let entry = format!(
                "{}",
                LabelDisplay {
                    include_prefix: true,
                    angles: false,
                    bb: tr.entry(),
                }
                .display(ctx)
            );
            let global_id = dbg.regions.len();
            dbg.push_region(format!(
                "TR{global_id}  proc[{process_index}] {} {entry}",
                process.kind.into_static_str(),
            ))
        });

        bb_seen.clear();
        assignment.clear();
        post_order.clear();

        vogls_ir::orders::post_order_keys(
            tr.entry(),
            &gl.bbs,
            &mut bb_seen,
            &mut bb_stack,
            &mut post_order,
        );

        vogls_codegen::lsra::linear_scan_register_allocation(
            &post_order,
            &gl.vars,
            &gl.bbs,
            heap,
            &mut assignment,
            stack_tracker,
            10,
        );

        let stack_offsets = stack_tracker.offsets();
        *max_stack_words = usize::max(*max_stack_words, stack_tracker.num_words());

        post_order.reverse();
        for (order_i, &bb_key) in post_order.iter().enumerate() {
            macro_rules! jump_to_if_not_next {
                ($target:expr) => {
                    let target: BasicBlockKey = $target;
                    if post_order.get(order_i + 1).copied() != Some(target) {
                        jump_targets.push((bytecode.data.len(), target, JumpKind::Jump));
                        bytecode.panic();
                    }
                };
            }

            bb_offsets.insert(bb_key, bytecode.data.len());

            let bb = &gl.bbs[bb_key];

            if options.stats {
                let offset = bytecode.data.len();
                bytecode.stats_vir_instructions(bb.num_non_block_arg_instructions());
                if options.emit {
                    emit_sizes.push((bytecode.data.len() - offset) as u8);
                }
            }

            for i in &bb.instrs {
                let offset = bytecode.data.len();
                lower_instruction(
                    gl,
                    bytecode,
                    &assignment,
                    heap,
                    &stack_offsets,
                    watch_map,
                    watch_layout,
                    signals,
                    io_signals,
                    lupdt_indexes,
                    i,
                    options,
                );
                if options.emit {
                    emit_sizes.push((bytecode.data.len() - offset) as u8);
                }
                if let (Some(dbg), Some(ctx), Some(region)) =
                    (debug.as_deref_mut(), debug_ctx.as_ref(), debug_region)
                {
                    let end = bytecode.data.len();
                    dbg.push_instr(region, format!("{}", i.display(ctx)), offset, end);
                }
            }

            if let Some(copies) = bb_arg_copies.get(&bb_key) {
                for (dst, src) in copies {
                    let offset = bytecode.data.len();
                    let size = gl.vars.size(*dst);
                    let dslot = assignment[dst];
                    let rd = to_reg(bytecode, *dst, &gl.vars, dslot, &stack_offsets, T0, true);
                    let rs = to_reg(
                        bytecode,
                        *src,
                        &gl.vars,
                        assignment[src],
                        &stack_offsets,
                        T2,
                        false,
                    );
                    use LogicMode as M;
                    match (dst.mode(), SixBitSize::from_vector_size(size)) {
                        (M::TwoValue, None) => bytecode.heap_tv_copy(rd, rs, size),
                        (M::TwoValue, Some(_)) => bytecode.copy(rd, rs),
                        (M::FourValue, None) => bytecode.heap_fv_copy(rd, rs, size),
                        (M::FourValue, Some(_)) => bytecode.fv_copy(rd, rs),
                    }
                    store_back(bytecode, &gl.vars, &stack_offsets, *dst, dslot, rd, T2);
                    if options.emit {
                        emit_sizes.push((bytecode.data.len() - offset) as u8);
                    }
                    if let (Some(dbg), Some(ctx), Some(region)) =
                        (debug.as_deref_mut(), debug_ctx.as_ref(), debug_region)
                    {
                        let end = bytecode.data.len();
                        if end > offset {
                            let text = format!(
                                "%t{} = blockarg.copy %t{}",
                                ctx.get_var_name(*dst).unwrap(),
                                ctx.get_var_name(*src).unwrap()
                            );
                            dbg.push_instr(region, text, offset, end);
                        }
                    }
                }
            }

            let offset = bytecode.data.len();
            use BasicBlockTerminator as T;
            match &bb.terminator {
                T::Wait(target, time) => {
                    let time = time.0;

                    if time == 0 {
                        jump_to_if_not_next!(target.entry());
                    } else {
                        bytecode.load_u64(T0, time);
                        jump_targets.push((
                            bytecode.data.len(),
                            target.entry(),
                            JumpKind::Wait(T0),
                        ));
                        bytecode.panic();
                    }
                }
                T::VariableWait(target, src) => {
                    let mut rtime = to_reg(
                        bytecode,
                        *src,
                        &gl.vars,
                        assignment[src],
                        &stack_offsets,
                        T0,
                        false,
                    );

                    match src.mode() {
                        LogicMode::TwoValue => {}
                        LogicMode::FourValue => {
                            let (rtimespc, rtimeval) = rtime.to_spc_and_val();
                            bytecode.contains_no_special(T2, rtimespc, SixBitSize::N64);
                            bytecode.sign_extend(T2, T2, SixBitSize::N64, SixBitSize::N1);
                            bytecode.and(T2, rtimeval, T2);
                            rtime = T2;
                        }
                    }

                    jump_targets.push((bytecode.data.len(), target.entry(), JumpKind::Wait(rtime)));
                    bytecode.panic();
                }
                T::WaitRegion(target, region) => {
                    jump_targets.push((
                        bytecode.data.len(),
                        target.entry(),
                        JumpKind::WaitRegion(*region),
                    ));
                    bytecode.panic();
                }
                T::Watch(target, _) => {
                    let index = watch_map.get_watch_index(bb_key);
                    jump_targets.push((
                        bytecode.data.len(),
                        target.entry(),
                        JumpKind::Listen(index as u64),
                    ));
                    bytecode.panic();
                }
                T::Jump(target, _) => {
                    jump_to_if_not_next!(*target);
                }
                T::Branch(cond, truthy, _, falsy, _) => {
                    let mut rcond = to_reg(
                        bytecode,
                        *cond,
                        &gl.vars,
                        assignment[cond],
                        &stack_offsets,
                        T0,
                        false,
                    );
                    match cond.mode() {
                        LogicMode::TwoValue => {}
                        LogicMode::FourValue => {
                            bytecode.fv_ceqi(T0, rcond, SignedImmediate::MINUS_ONE, SixBitSize::N1);
                            rcond = T0;
                        }
                    }

                    let next_bb = post_order.get(order_i + 1).copied();
                    if next_bb == Some(*truthy) {
                        jump_targets.push((
                            bytecode.data.len(),
                            *falsy,
                            JumpKind::BranchFalse(rcond),
                        ));
                        bytecode.panic();
                    } else if next_bb == Some(*falsy) {
                        jump_targets.push((
                            bytecode.data.len(),
                            *truthy,
                            JumpKind::BranchTrue(rcond),
                        ));
                        bytecode.panic();
                    } else {
                        jump_targets.push((
                            bytecode.data.len(),
                            *truthy,
                            JumpKind::BranchTrue(rcond),
                        ));
                        bytecode.panic();
                        jump_targets.push((bytecode.data.len(), *falsy, JumpKind::Jump));
                        bytecode.panic();
                    }
                }
                T::Halt => {
                    bytecode.next_event();
                }
            }

            if options.emit {
                emit_sizes.push((bytecode.data.len() - offset) as u8);
            }
            if let (Some(dbg), Some(ctx), Some(region)) =
                (debug.as_deref_mut(), debug_ctx.as_ref(), debug_region)
            {
                let end = bytecode.data.len();
                if end > offset {
                    dbg.push_instr(
                        region,
                        format!("{}", bb.terminator.display(ctx)),
                        offset,
                        end,
                    );
                }
            }
        }
    }

    for (offset, target, kind) in jump_targets {
        let target_offset = bb_offsets[&target];
        let imm = target_offset.abs_diff(offset);
        let mut imm = imm as i64;
        if target_offset < offset {
            imm = -imm;
        }
        imm -= 1;
        bytecode.data[offset] = match kind {
            JumpKind::Jump => {
                let imm = SignedImmediate::new(imm).unwrap();
                Jump(imm).encode()
            }
            JumpKind::BranchTrue(rcond) => {
                let imm = SignedImmediate::new(imm).unwrap();
                BranchTrue { rcond, imm }.encode()
            }
            JumpKind::BranchFalse(rcond) => {
                let imm = SignedImmediate::new(imm).unwrap();
                BranchFalse { rcond, imm }.encode()
            }
            JumpKind::Wait(rtime) => {
                let offset = SignedImmediate::new(imm).unwrap();
                RescheduleWait { rtime, offset }.encode()
            }
            JumpKind::WaitRegion(region) => {
                let offset = SignedImmediate::new(imm).unwrap();
                RescheduleRegion { region, offset }.encode()
            }
            JumpKind::Listen(index) => {
                watch_targets[index as usize] = InstructionPtr(target_offset as u64);
                RescheduleListen {
                    index: index as u32,
                }
                .encode()
            }
        };
    }

    if options.emit {
        eprintln!("proc {} {{", process.kind.into_static_str());

        let mut ctx = DisplayContext::new(gl);
        for tr in &process.regions {
            ctx.prepare_process(tr.entry());
        }

        let mut offset = start_offset;
        let mut j = 0;

        macro_rules! print_current_bytecode {
            () => {
                let size = emit_sizes[j] as usize;
                let mut k = 0;
                while k < size {
                    let c = bytecode.data[offset + k];
                    eprintln!("  {}", c);
                    k += 1;

                    for _ in 0..c.num_additional_slots() {
                        eprintln!("  <data 0x{:08X}>", bytecode.data[offset + k].0);
                        k += 1;
                    }
                }
                offset += size;
                j += 1;
            };
        }

        for tr in &process.regions {
            bb_seen.clear();
            assignment.clear();
            post_order.clear();

            vogls_ir::orders::post_order_keys(
                tr.entry(),
                &gl.bbs,
                &mut bb_seen,
                &mut bb_stack,
                &mut post_order,
            );

            post_order.reverse();

            for &bb_key in &post_order {
                let bb = &gl.bbs[bb_key];

                let lbl = LabelDisplay {
                    include_prefix: true,
                    angles: false,
                    bb: bb_key,
                };
                let lbl = lbl.display(&ctx);
                eprintln!("{lbl}:");

                if options.stats {
                    print_current_bytecode!();
                }

                for instr in &bb.instrs {
                    eprintln!("{}", instr.display(&ctx));
                    print_current_bytecode!();
                }

                if let Some(copies) = bb_arg_copies.get(&bb_key) {
                    for (dst, src) in copies {
                        eprintln!(
                            "%t{} = blockarg.copy %t{}",
                            ctx.get_var_name(*dst).unwrap(),
                            ctx.get_var_name(*src).unwrap()
                        );
                        print_current_bytecode!();
                    }
                }

                eprintln!("{}", bb.terminator.display(&ctx));
                print_current_bytecode!();
            }
        }
        eprintln!("}}");
        eprintln!();
    }
}

const T0: Reg = Reg::X10;
const T1: Reg = Reg::X11;
const T2: Reg = Reg::X12;
const T3: Reg = Reg::X13;
const T4: Reg = Reg::X14;
const T5: Reg = Reg::X15;

fn lower_instruction(
    gl: &GlobalContext,
    bce: &mut BytecodeEncoder,
    assignment: &VgHashMap<VariableKey, Slot>,
    heap_builder: &mut HeapBuilder,
    stack_offsets: &StackOffsets,
    watch_map: &WatchMap,
    watch_layout: &WatchLayout,
    signals: &[HeapRef],
    io_signals: &VgHashMap<SignalKey, RtSignalKey>,
    lupdt_indexes: &VgHashMap<RtSignalKey, u64>,
    instr: &Instruction,
    options: &LowerBytecodeOptions,
) {
    use Instruction as I;
    match instr {
        I::Constant(dst, value) => {
            // Temporary Register Allocation:
            // T0:    RD (VAL / SPC)
            // T1:    RD (VAL)
            // T2:    Scratch for store back.
            // T3-T5: -

            // @NOTE:
            // Constants with size greater than 64 are stored on the heap and referenced on there.
            // Therefore, nothing needs to happen for them; the information is in the slot
            // assignment.
            if value.size() <= VSIZE_64 {
                let dslot = assignment[dst];
                if !matches!(dslot, Slot::Constant(..)) {
                    let rd = to_reg(bce, *dst, &gl.vars, dslot, stack_offsets, T0, true);
                    bce.load_bits_into_register(rd, dst.mode(), value);
                    store_back(bce, &gl.vars, stack_offsets, *dst, dslot, rd, T3);
                }
            }
        }
        I::Unary(dst, op, src) => {
            // Temporary Register Allocation:
            // T0:    RD (ADDR / VAL / SPC)
            // T1:    RD (VAL)
            // T2:    RS (ADDR / VAL / SPC)
            // T3:    RS (VAL)
            // T4:    Scratch for addresses and store back.
            // T5:    -
            let dslot = assignment[dst];
            let rd = to_reg(bce, *dst, &gl.vars, dslot, stack_offsets, T0, true);
            let rs = to_reg(
                bce,
                *src,
                &gl.vars,
                assignment[src],
                stack_offsets,
                T2,
                false,
            );

            let src_size = gl.vars.size(*src);

            use LogicMode as M;
            use UnaryOp as O;
            match (
                op,
                dst.mode(),
                src.mode(),
                SixBitSize::from_vector_size(src_size),
            ) {
                (O::Not, M::TwoValue, _, Some(src_size)) => bce.not(rd, rs, src_size),
                (O::Not, M::TwoValue, _, None) => bce.heap_tv_not(rd, rs, src_size),
                (O::Not, M::FourValue, _, Some(_)) => bce.fv_not(rd, rs),
                (O::Not, M::FourValue, _, None) => bce.heap_fv_not(rd, rs, src_size),
                (O::ReduceOr, M::TwoValue, _, Some(src_size)) => {
                    bce.cnei(rd, rs, SignedImmediate::ZERO, src_size)
                }
                (O::ReduceOr, M::TwoValue, _, None) => bce.heap_tv_reduce_or(rd, rs, src_size),
                (O::ReduceOr, M::FourValue, _, Some(src_size)) => {
                    bce.fv_reduce_or(rd, rs, src_size)
                }
                (O::ReduceOr, M::FourValue, _, None) => bce.heap_fv_reduce_or(rd, rs, src_size),
                (O::ReduceAnd, M::TwoValue, _, Some(src_size)) => {
                    bce.ceqi(rd, rs, SignedImmediate::MINUS_ONE, src_size)
                }
                (O::ReduceAnd, M::TwoValue, _, None) => bce.heap_tv_reduce_and(rd, rs, src_size),
                (O::ReduceAnd, M::FourValue, _, Some(src_size)) => {
                    bce.fv_reduce_and(rd, rs, src_size)
                }
                (O::ReduceAnd, M::FourValue, _, None) => bce.heap_fv_reduce_and(rd, rs, src_size),
                (O::ReduceXor, M::TwoValue, _, Some(_)) => {
                    bce.count_ones(rd, rs);
                    bce.truncate(rd, rd, SixBitSize::N1);
                }
                (O::ReduceXor, M::TwoValue, _, None) => bce.heap_tv_reduce_xor(rd, rs, src_size),
                (O::ReduceXor, M::FourValue, _, Some(src_size)) => {
                    bce.fv_reduce_xor(rd, rs, src_size)
                }
                (O::ReduceXor, M::FourValue, _, None) => bce.heap_fv_reduce_xor(rd, rs, src_size),
                (O::LeadingZeros, _, M::TwoValue, Some(size)) => bce.leading_zeros(rd, rs, size),
                (O::LeadingZeros, _, M::TwoValue, None) => {
                    bce.heap_tv_leading_zeros(rd, rs, src_size)
                }
                (O::LeadingZeros, _, M::FourValue, Some(size)) => {
                    bce.fv_leading_zeros(rd, rs, size)
                }
                (O::LeadingZeros, _, M::FourValue, None) => {
                    bce.heap_fv_leading_zeros(rd, rs, src_size)
                }
                (O::TvToFv, _, _, Some(src_size)) => bce.tv_to_fv(rd, rs, src_size),
                (O::TvToFv, _, _, None) => {
                    // @Performance: better lowering.
                    let offset = HeapAlignment::spc_offset_to_val_offset(src_size, 0);
                    let val = T4;
                    match SignedImmediate::new_from_u64(offset) {
                        None => {
                            bce.load_u64(val, offset);
                            bce.add(val, rd, val, SixBitSize::N64);
                        }
                        Some(imm) => bce.addi(val, rd, imm, SixBitSize::N64),
                    }
                    bce.heap_tv_copy(val, rs, src_size);

                    bce.tv_heap_fill(rd, true, src_size);
                }
                (O::FvToTv, _, _, Some(_)) => {
                    let (spc, val) = rs.to_spc_and_val();
                    bce.and(rd, spc, val)
                }
                (O::FvToTv, _, _, None) => {
                    let num_words = src_size.get().div_ceil(64) as u64;
                    let spc = rs;
                    let val = T4;
                    match SignedImmediate::new_from_u64(num_words * 64) {
                        None => {
                            bce.load_u64(val, num_words * 64);
                            bce.add(val, rs, val, SixBitSize::N64);
                        }
                        Some(imm) => bce.addi(val, rs, imm, SixBitSize::N64),
                    }
                    bce.heap_tv_and(rd, spc, val, src_size);
                }

                (O::RealToI64, _, _, _) => bce.real_to_i64(rd, rs),
                (O::RealToU64, _, _, _) => bce.real_to_u64(rd, rs),
                (O::RealFromUnsignedDecimal, _, M::TwoValue, _) => {
                    bce.real_from_tv_unsigned(rd, rs, src_size)
                }
                (O::RealFromUnsignedDecimal, _, M::FourValue, _) => {
                    bce.real_from_fv_unsigned(rd, rs, src_size)
                }
                (O::RealFromSignedDecimal, _, M::TwoValue, _) => {
                    bce.real_from_tv_signed(rd, rs, src_size)
                }
                (O::RealFromSignedDecimal, _, M::FourValue, _) => {
                    bce.real_from_fv_signed(rd, rs, src_size)
                }
                (O::RealToLogical, _, _, _) => bce.real_to_logical(rd, rs),
                (O::RealNeg, _, _, _) => bce.real_neg(rd, rs),
                (O::RealTruncate, _, _, _) => bce.real_truncate(rd, rs),
                (O::RealLn, _, _, _) => bce.real_ln(rd, rs),
                (O::RealLog10, _, _, _) => bce.real_log10(rd, rs),
                (O::RealExp, _, _, _) => bce.real_exp(rd, rs),
                (O::RealSqrt, _, _, _) => bce.real_sqrt(rd, rs),
                (O::RealFloor, _, _, _) => bce.real_floor(rd, rs),
                (O::RealCeil, _, _, _) => bce.real_ceil(rd, rs),
                (O::RealSin, _, _, _) => bce.real_sin(rd, rs),
                (O::RealCos, _, _, _) => bce.real_cos(rd, rs),
                (O::RealTan, _, _, _) => bce.real_tan(rd, rs),
                (O::RealASin, _, _, _) => bce.real_asin(rd, rs),
                (O::RealACos, _, _, _) => bce.real_acos(rd, rs),
                (O::RealATan, _, _, _) => bce.real_atan(rd, rs),
                (O::RealSinH, _, _, _) => bce.real_sinh(rd, rs),
                (O::RealCosH, _, _, _) => bce.real_cosh(rd, rs),
                (O::RealTanH, _, _, _) => bce.real_tanh(rd, rs),
                (O::RealASinH, _, _, _) => bce.real_asinh(rd, rs),
                (O::RealACosH, _, _, _) => bce.real_acosh(rd, rs),
                (O::RealATanH, _, _, _) => bce.real_atanh(rd, rs),
            }

            store_back(bce, &gl.vars, stack_offsets, *dst, dslot, rd, T4);
        }
        I::Resize(dst, op, src) => {
            // Temporary Register Allocation:
            // T0:    RD (ADDR / VAL / SPC)
            // T1:    RD (VAL)
            // T2:    RS (ADDR / VAL / SPC)
            // T3:    RS (VAL)
            // T4:    Scratch for addresses and store back.
            // T5:    -

            let dslot = assignment[dst];
            let rd = to_reg(bce, *dst, &gl.vars, dslot, stack_offsets, T0, true);
            let rs = to_reg(
                bce,
                *src,
                &gl.vars,
                assignment[src],
                stack_offsets,
                T2,
                false,
            );

            let dst_size = gl.vars.size(*dst);
            let src_size = gl.vars.size(*src);

            use LogicMode as M;
            use ResizeOp as O;
            match (
                op,
                src.mode(),
                SixBitSize::from_vector_size(dst_size),
                SixBitSize::from_vector_size(src_size),
            ) {
                (O::Truncate, M::TwoValue, Some(dst_size), Some(_)) => {
                    bce.truncate(rd, rs, dst_size);
                }
                (O::Truncate, M::TwoValue, Some(dst_size), None) => {
                    bce.load_rel_unaligned(rd, rs, InlineAddrOffset::ZERO, dst_size);
                }
                (O::Truncate, M::TwoValue, None, None) => {
                    bce.heapheap_tv_truncate(rd, rs, dst_size, src_size);
                }
                (O::Truncate, M::FourValue, Some(dst_size), Some(_)) => {
                    // @Performance: One instruction maybe?
                    let (rdspc, rdval) = rd.to_spc_and_val();
                    let (rsspc, rsval) = rs.to_spc_and_val();
                    bce.truncate(rdspc, rsspc, dst_size);
                    bce.truncate(rdval, rsval, dst_size);
                }
                (O::Truncate, M::FourValue, Some(dst_size), None) => {
                    let offset = HeapAlignment::spc_offset_to_val_offset(src_size, 0);
                    let (rdspc, rdval) = rd.to_spc_and_val();
                    bce.load_rel_unaligned(rdspc, rs, InlineAddrOffset::ZERO, dst_size);
                    let (addr, offset) = InlineAddrOffset::new(offset as i64, bce, rs, T4);
                    bce.load_rel_unaligned(rdval, addr, offset, dst_size);
                }
                (O::Truncate, M::FourValue, None, None) => {
                    bce.heapheap_fv_truncate(rd, rs, dst_size, src_size);
                }
                (O::ZeroExtend, M::TwoValue, Some(_), Some(_)) => {
                    bce.copy(rd, rs);
                }
                (O::ZeroExtend, M::FourValue, Some(dst_size), Some(src_size)) => {
                    // @Performance: One instruction maybe?
                    let (rsspc, rsval) = rs.to_spc_and_val();
                    let (rdspc, rdval) = rd.to_spc_and_val();
                    let mask = dst_size.mask(u64::MAX) ^ src_size.mask(u64::MAX);
                    match SignedImmediate::new_from_u64(mask) {
                        None => {
                            bce.load_u64(T4, mask);
                            bce.or(rdspc, rsspc, T4);
                        }
                        Some(imm) => {
                            bce.ori(rdspc, rsspc, imm, dst_size);
                        }
                    }
                    bce.copy(rdval, rsval);
                }
                (O::ZeroExtend, M::TwoValue, None, Some(src_size)) => {
                    bce.heapreg_tv_zero_extend(rd, rs, dst_size, src_size);
                }
                (O::ZeroExtend, M::FourValue, None, Some(src_size)) => {
                    bce.heapreg_fv_zero_extend(rd, rs, dst_size, src_size);
                }

                (O::ZeroExtend, M::TwoValue, None, None) => {
                    bce.heapheap_tv_zero_extend(rd, rs, dst_size, src_size);
                }
                (O::ZeroExtend, M::FourValue, None, None) => {
                    bce.heapheap_fv_zero_extend(rd, rs, dst_size, src_size);
                }

                (O::SignExtend, M::TwoValue, Some(dst_size), Some(src_size)) => {
                    bce.sign_extend(rd, rs, dst_size, src_size);
                }
                (O::SignExtend, M::FourValue, Some(dst_size), Some(src_size)) => {
                    // @Performance: One instruction maybe?
                    let (rsspc, rsval) = rs.to_spc_and_val();
                    let (rdspc, rdval) = rd.to_spc_and_val();
                    bce.sign_extend(rdspc, rsspc, dst_size, src_size);
                    bce.sign_extend(rdval, rsval, dst_size, src_size);
                }
                (O::SignExtend, M::TwoValue, None, Some(src_size)) => {
                    bce.heapreg_tv_sign_extend(rd, rs, dst_size, src_size);
                }
                (O::SignExtend, M::FourValue, None, Some(src_size)) => {
                    bce.heapreg_fv_sign_extend(rd, rs, dst_size, src_size);
                }

                (O::SignExtend, M::TwoValue, None, None) => {
                    bce.heapheap_tv_sign_extend(rd, rs, dst_size, src_size);
                }
                (O::SignExtend, M::FourValue, None, None) => {
                    bce.heapheap_fv_sign_extend(rd, rs, dst_size, src_size);
                }

                (O::Truncate, _, None, Some(_)) => unreachable!(),
                (O::ZeroExtend, _, Some(_), None) => unreachable!(),
                (O::SignExtend, _, Some(_), None) => unreachable!(),
            }

            store_back(bce, &gl.vars, stack_offsets, *dst, dslot, rd, T4);
        }
        I::Binary(dst, op, lhs, rhs) => {
            // Temporary Register Allocation:
            // T0:    RD  (ADDR / VAL / SPC)
            // T1:    RD  (VAL)  /  Scratch if DST is address
            // T2:    RS1 (ADDR / VAL / SPC)
            // T3:    RS1 (VAL)
            // T4:    RS2 (ADDR / VAL / SPC)
            // T5:    RS2 (VAL)
            let dslot = assignment[dst];
            let rd = to_reg(bce, *dst, &gl.vars, dslot, stack_offsets, T0, true);
            let rs1 = to_reg(
                bce,
                *lhs,
                &gl.vars,
                assignment[lhs],
                stack_offsets,
                T2,
                false,
            );
            let rs2 = to_reg(
                bce,
                *rhs,
                &gl.vars,
                assignment[rhs],
                stack_offsets,
                T4,
                false,
            );

            let dst_size = gl.vars.size(*dst);
            let lhs_size = gl.vars.size(*lhs);
            let rhs_size = gl.vars.size(*rhs);

            use BinaryOp as O;
            use LogicMode as M;
            match (
                op,
                dst.mode(),
                SixBitSize::from_vector_size(lhs_size),
                lhs.mode(),
                rhs.mode(),
            ) {
                (O::And, M::TwoValue, Some(_), _, _) => bce.and(rd, rs1, rs2),
                (O::And, M::TwoValue, None, _, _) => bce.heap_tv_and(rd, rs1, rs2, dst_size),
                (O::And, M::FourValue, Some(_), _, _) => bce.fv_and(rd, rs1, rs2),
                (O::And, M::FourValue, None, _, _) => bce.heap_fv_and(rd, rs1, rs2, dst_size),
                (O::Or, M::TwoValue, Some(_), _, _) => bce.or(rd, rs1, rs2),
                (O::Or, M::TwoValue, None, _, _) => bce.heap_tv_or(rd, rs1, rs2, dst_size),
                (O::Or, M::FourValue, Some(_), _, _) => bce.fv_or(rd, rs1, rs2),
                (O::Or, M::FourValue, None, _, _) => bce.heap_fv_or(rd, rs1, rs2, dst_size),
                (O::Xor, M::TwoValue, Some(_), _, _) => bce.xor(rd, rs1, rs2),
                (O::Xor, M::TwoValue, None, _, _) => bce.heap_tv_xor(rd, rs1, rs2, dst_size),
                (O::Xor, M::FourValue, Some(_), _, _) => bce.fv_xor(rd, rs1, rs2),
                (O::Xor, M::FourValue, None, _, _) => bce.heap_fv_xor(rd, rs1, rs2, dst_size),

                (O::AndNot, M::TwoValue, Some(size), _, _) => bce.andnot(rd, rs1, rs2, size),
                (O::AndNot, M::TwoValue, None, _, _) => bce.heap_tv_andnot(rd, rs1, rs2, dst_size),
                (O::AndNot, M::FourValue, Some(_), _, _) => bce.fv_andnot(rd, rs1, rs2),
                (O::AndNot, M::FourValue, None, _, _) => bce.heap_fv_andnot(rd, rs1, rs2, dst_size),
                (O::OrNot, M::TwoValue, Some(size), _, _) => bce.ornot(rd, rs1, rs2, size),
                (O::OrNot, M::TwoValue, None, _, _) => bce.heap_tv_ornot(rd, rs1, rs2, dst_size),
                (O::OrNot, M::FourValue, Some(_), _, _) => bce.fv_ornot(rd, rs1, rs2),
                (O::OrNot, M::FourValue, None, _, _) => bce.heap_fv_ornot(rd, rs1, rs2, dst_size),
                (O::Xnor, M::TwoValue, Some(size), _, _) => bce.xnor(rd, rs1, rs2, size),
                (O::Xnor, M::TwoValue, None, _, _) => bce.heap_tv_xnor(rd, rs1, rs2, dst_size),
                (O::Xnor, M::FourValue, Some(_), _, _) => bce.fv_xnor(rd, rs1, rs2),
                (O::Xnor, M::FourValue, None, _, _) => bce.heap_fv_xnor(rd, rs1, rs2, dst_size),

                (O::Add, M::TwoValue, Some(size), _, _) => bce.add(rd, rs1, rs2, size),
                (O::Add, M::TwoValue, None, _, _) => bce.heap_tv_add(rd, rs1, rs2, dst_size),
                (O::Add, M::FourValue, Some(size), _, _) => bce.fv_add(rd, rs1, rs2, size),
                (O::Add, M::FourValue, None, _, _) => bce.heap_fv_add(rd, rs1, rs2, dst_size),
                (O::Sub, M::TwoValue, Some(size), _, _) => bce.sub(rd, rs1, rs2, size),
                (O::Sub, M::TwoValue, None, _, _) => bce.heap_tv_sub(rd, rs1, rs2, dst_size),
                (O::Sub, M::FourValue, Some(size), _, _) => bce.fv_sub(rd, rs1, rs2, size),
                (O::Sub, M::FourValue, None, _, _) => bce.heap_fv_sub(rd, rs1, rs2, dst_size),
                (O::Multiply, M::TwoValue, Some(size), _, _) => bce.mul(rd, rs1, rs2, size),
                (O::Multiply, M::TwoValue, None, _, _) => bce.heap_tv_mul(rd, rs1, rs2, dst_size),
                (O::Multiply, M::FourValue, Some(size), _, _) => bce.fv_mul(rd, rs1, rs2, size),
                (O::Multiply, M::FourValue, None, _, _) => bce.heap_fv_mul(rd, rs1, rs2, dst_size),
                (O::DivideX, _, Some(size), M::TwoValue, _) => bce.divx(rd, rs1, rs2, size),
                (O::DivideX, _, None, M::TwoValue, _) => bce.heap_tv_divx(rd, rs1, rs2, dst_size),
                (O::DivideX, _, Some(size), M::FourValue, _) => bce.fv_divx(rd, rs1, rs2, size),
                (O::DivideX, _, None, M::FourValue, _) => bce.heap_fv_divx(rd, rs1, rs2, dst_size),
                (O::Divide0, M::TwoValue, Some(size), _, _) => bce.div0(rd, rs1, rs2, size),
                (O::Divide0, M::TwoValue, None, _, _) => bce.heap_tv_div0(rd, rs1, rs2, dst_size),
                (O::Divide0, M::FourValue, Some(size), _, _) => bce.fv_div0(rd, rs1, rs2, size),
                (O::Divide0, M::FourValue, None, _, _) => bce.heap_fv_div0(rd, rs1, rs2, dst_size),
                (O::ModulusX, _, Some(size), M::TwoValue, _) => bce.modx(rd, rs1, rs2, size),
                (O::ModulusX, _, None, M::TwoValue, _) => bce.heap_tv_modx(rd, rs1, rs2, dst_size),
                (O::ModulusX, _, Some(size), M::FourValue, _) => bce.fv_modx(rd, rs1, rs2, size),
                (O::ModulusX, _, None, M::FourValue, _) => bce.heap_fv_modx(rd, rs1, rs2, dst_size),
                (O::Modulus0, M::TwoValue, Some(size), _, _) => bce.mod0(rd, rs1, rs2, size),
                (O::Modulus0, M::TwoValue, None, _, _) => bce.heap_tv_mod0(rd, rs1, rs2, dst_size),
                (O::Modulus0, M::FourValue, Some(size), _, _) => bce.fv_mod0(rd, rs1, rs2, size),
                (O::Modulus0, M::FourValue, None, _, _) => bce.heap_fv_mod0(rd, rs1, rs2, dst_size),
                (O::Power, M::TwoValue, Some(size), _, _) => bce.pow(rd, rs1, rs2, size),
                (O::Power, M::TwoValue, None, _, _) => bce.heap_tv_pow(rd, rs1, rs2, dst_size),
                (O::Power, M::FourValue, Some(size), _, _) => bce.fv_pow(rd, rs1, rs2, size),
                (O::Power, M::FourValue, None, _, _) => bce.heap_fv_pow(rd, rs1, rs2, dst_size),

                (O::UnsignedLessEqual, _, Some(_), M::TwoValue, _) => bce.uleq(rd, rs1, rs2),
                (O::UnsignedLessEqual, _, None, M::TwoValue, _) => {
                    bce.heap_tv_unsigned_leq(rd, rs1, rs2, lhs_size)
                }
                (O::UnsignedLessEqual, _, Some(size), M::FourValue, _) => {
                    bce.fv_uleq(rd, rs1, rs2, size)
                }
                (O::UnsignedLessEqual, _, None, M::FourValue, _) => {
                    bce.heap_fv_unsigned_leq(rd, rs1, rs2, lhs_size)
                }
                (O::LogicalShiftLeft, M::TwoValue, Some(size), _, _) => bce.sll(rd, rs1, rs2, size),
                (O::LogicalShiftLeft, M::TwoValue, None, _, _) => {
                    bce.heap_tv_sll(rd, rs1, rs2, dst_size)
                }
                (O::LogicalShiftLeft, M::FourValue, Some(size), _, _) => {
                    bce.fv_sll(rd, rs1, rs2, size, rhs.mode())
                }
                (O::LogicalShiftLeft, M::FourValue, None, _, _) => {
                    bce.heap_fv_sll(rd, rs1, rs2, dst_size)
                }
                (O::LogicalShiftRight, M::TwoValue, Some(size), _, _) => {
                    bce.slr(rd, rs1, rs2, size)
                }
                (O::LogicalShiftRight, M::TwoValue, None, _, _) => {
                    bce.heap_tv_slr(rd, rs1, rs2, dst_size)
                }
                (O::LogicalShiftRight, M::FourValue, Some(size), _, _) => {
                    bce.fv_slr(rd, rs1, rs2, size, rhs.mode())
                }
                (O::LogicalShiftRight, M::FourValue, None, _, _) => {
                    bce.heap_fv_slr(rd, rs1, rs2, dst_size)
                }
                (O::ArithmeticShiftRight, M::TwoValue, Some(size), _, _) => {
                    bce.sar(rd, rs1, rs2, size)
                }
                (O::ArithmeticShiftRight, M::TwoValue, None, _, _) => {
                    bce.heap_tv_sar(rd, rs1, rs2, dst_size)
                }
                (O::ArithmeticShiftRight, M::FourValue, Some(size), _, _) => {
                    bce.fv_sar(rd, rs1, rs2, size, rhs.mode())
                }
                (O::ArithmeticShiftRight, M::FourValue, None, _, _) => {
                    bce.heap_fv_sar(rd, rs1, rs2, dst_size)
                }

                (O::Concat, M::TwoValue, _, _, _)
                    if SixBitSize::from_vector_size(dst_size).is_some() =>
                {
                    let rhs_size = SixBitSize::from_vector_size(rhs_size).unwrap();
                    bce.lsor(rd, rs1, rs2, rhs_size)
                }
                (O::Concat, M::TwoValue, _, _, _) => {
                    bce.tv_heap_concat(rd, rs1, lhs_size, rs2, rhs_size);
                }
                (O::Concat, M::FourValue, _, _, _)
                    if SixBitSize::from_vector_size(dst_size).is_some() =>
                {
                    let rhs_size = SixBitSize::from_vector_size(rhs_size).unwrap();
                    bce.fv_lsor(rd, rs1, rs2, rhs_size)
                }
                (O::Concat, M::FourValue, _, _, _) => {
                    bce.fv_heap_concat(rd, rs1, lhs_size, rs2, rhs_size);
                }
                (O::CopyX, _, Some(_), M::TwoValue, _) => bce.copy(rd, rs1),
                (O::CopyX, _, None, M::TwoValue, _) => bce.heap_tv_copy(rd, rs1, lhs_size),
                (O::CopyX, _, Some(size), M::FourValue, _) => bce.fv_copyx(rd, rs1, rs2, size),
                (O::CopyX, _, None, M::FourValue, _) => bce.heap_fv_copyx(rd, rs1, rs2, lhs_size),
                (O::CopyZ, _, Some(_), M::TwoValue, _) => bce.copy(rd, rs1),
                (O::CopyZ, _, None, M::TwoValue, _) => bce.heap_tv_copy(rd, rs1, lhs_size),
                (O::CopyZ, _, Some(size), M::FourValue, _) => bce.fv_copyz(rd, rs1, rs2, size),
                (O::CopyZ, _, None, M::FourValue, _) => bce.heap_fv_copyz(rd, rs1, rs2, lhs_size),

                (O::ResolveWire, _, Some(size), M::TwoValue, _) => {
                    bce.tv_resolve_wire(rd, rs1, rs2, size)
                }
                (O::ResolveWire, _, None, M::TwoValue, _) => {
                    bce.heap_tv_resolve_wire(rd, rs1, rs2, dst_size)
                }
                (O::ResolveWire, _, Some(_), M::FourValue, _) => bce.fv_resolve_wire(rd, rs1, rs2),
                (O::ResolveWire, _, None, M::FourValue, _) => {
                    bce.heap_fv_resolve_wire(rd, rs1, rs2, dst_size)
                }

                // Two-valued drivers can never be `z`, so `wand` resolves to `and`.
                (O::ResolveWand, M::TwoValue, Some(_), _, _) => bce.and(rd, rs1, rs2),
                (O::ResolveWand, M::TwoValue, None, _, _) => {
                    bce.heap_tv_and(rd, rs1, rs2, dst_size)
                }
                (O::ResolveWand, M::FourValue, Some(_), _, _) => bce.fv_resolve_wand(rd, rs1, rs2),
                (O::ResolveWand, M::FourValue, None, _, _) => {
                    bce.heap_fv_resolve_wand(rd, rs1, rs2, dst_size)
                }

                // Two-valued drivers can never be `z`, so `wor` resolves to `or`.
                (O::ResolveWor, M::TwoValue, Some(_), _, _) => bce.or(rd, rs1, rs2),
                (O::ResolveWor, M::TwoValue, None, _, _) => bce.heap_tv_or(rd, rs1, rs2, dst_size),
                (O::ResolveWor, M::FourValue, Some(_), _, _) => bce.fv_resolve_wor(rd, rs1, rs2),
                (O::ResolveWor, M::FourValue, None, _, _) => {
                    bce.heap_fv_resolve_wor(rd, rs1, rs2, dst_size)
                }

                (O::Min, _, Some(_), M::TwoValue, _) => bce.min(rd, rs1, rs2),
                (O::Min, _, None, M::TwoValue, _) => bce.heap_tv_min(rd, rs1, rs2, lhs_size),
                (O::Min, _, Some(size), M::FourValue, _) => bce.fv_min(rd, rs1, rs2, size),
                (O::Min, _, None, M::FourValue, _) => bce.heap_fv_min(rd, rs1, rs2, lhs_size),
                (O::Max, _, Some(_), M::TwoValue, _) => bce.max(rd, rs1, rs2),
                (O::Max, _, None, M::TwoValue, _) => bce.heap_tv_max(rd, rs1, rs2, lhs_size),
                (O::Max, _, Some(size), M::FourValue, _) => bce.fv_max(rd, rs1, rs2, size),
                (O::Max, _, None, M::FourValue, _) => bce.heap_fv_max(rd, rs1, rs2, lhs_size),

                (O::CaseEquality, _, Some(_), M::TwoValue, _) => bce.ceq(rd, rs1, rs2),
                (O::CaseEquality, _, None, M::TwoValue, _) => {
                    bce.heap_tv_ceq(rd, rs1, rs2, lhs_size)
                }
                (O::CaseEquality, _, Some(_), M::FourValue, _) => bce.fv_ceq(rd, rs1, rs2),
                (O::CaseEquality, _, None, M::FourValue, _) => {
                    bce.heap_fv_ceq(rd, rs1, rs2, lhs_size)
                }

                (O::Negedge, _, _, M::TwoValue, _) => bce.andnot(rd, rs1, rs2, SixBitSize::N1),
                (O::Negedge, _, _, M::FourValue, _) => bce.fv_negedge(rd, rs1, rs2),

                (O::RealAdd, _, _, _, _) => bce.real_add(rd, rs1, rs2),
                (O::RealSub, _, _, _, _) => bce.real_sub(rd, rs1, rs2),
                (O::RealMul, _, _, _, _) => bce.real_mul(rd, rs1, rs2),
                (O::RealDiv, _, _, _, _) => bce.real_div(rd, rs1, rs2),
                (O::RealPow, _, _, _, _) => bce.real_pow(rd, rs1, rs2),
                (O::RealEq, _, _, _, _) => bce.real_eq(rd, rs1, rs2),
                (O::RealNe, _, _, _, _) => bce.real_ne(rd, rs1, rs2),
                (O::RealLt, _, _, _, _) => bce.real_lt(rd, rs1, rs2),
                (O::RealLeq, _, _, _, _) => bce.real_leq(rd, rs1, rs2),
                (O::RealGt, _, _, _, _) => bce.real_gt(rd, rs1, rs2),
                (O::RealGeq, _, _, _, _) => bce.real_geq(rd, rs1, rs2),
                (O::RealATan2, _, _, _, _) => bce.real_atan2(rd, rs1, rs2),
                (O::RealHypot, _, _, _, _) => bce.real_hypot(rd, rs1, rs2),
            }

            // At this point, T2 - T4 are no longer used. We can use any of them.
            store_back(bce, &gl.vars, stack_offsets, *dst, dslot, rd, T2);
        }
        I::BinaryImm(dst, op, src, imm) => {
            // Temporary Register Allocation:
            // T0:    RD  (ADDR / VAL / SPC)
            // T1:    RD  (VAL)
            // T2:    RS  (ADDR / VAL / SPC)
            // T3:    RS  (VAL)
            // T4:    IMM (ADDR / VAL / SPC) / Scratch
            // T5:    IMM (VAL)
            let dslot = assignment[dst];
            let rd = to_reg(bce, *dst, &gl.vars, dslot, stack_offsets, T0, true);
            let rs = to_reg(
                bce,
                *src,
                &gl.vars,
                assignment[src],
                stack_offsets,
                T2,
                false,
            );

            let dst_size = gl.vars.size(*dst);
            let src_size = gl.vars.size(*src);

            use BinaryImmOp as O;
            use LogicMode as M;
            match (
                op,
                dst.mode(),
                SixBitSize::from_vector_size(dst_size),
                src.mode(),
                imm.contains_special(),
                SixBitSize::from_vector_size(src_size),
            ) {
                (O::And, M::TwoValue, Some(size), _, _, _) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::TwoValue, imm);
                            bce.and(rd, rs, T4);
                        }
                        Some(imm) => bce.andi(rd, rs, imm, size),
                    }
                }
                (O::And, M::TwoValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::TwoValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_tv_and(rd, rs, T4, src_size);
                }
                (O::And, M::FourValue, Some(size), _, _, _) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::FourValue, imm);
                            bce.fv_and(rd, rs, T4);
                        }
                        Some(imm) => bce.fv_andi(rd, rs, imm, size),
                    }
                }
                (O::And, M::FourValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::FourValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_fv_and(rd, rs, T4, src_size);
                }
                (O::Or, M::TwoValue, Some(size), _, _, _) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::TwoValue, imm);
                            bce.or(rd, rs, T4);
                        }
                        Some(imm) => bce.ori(rd, rs, imm, size),
                    }
                }
                (O::Or, M::TwoValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::TwoValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_tv_or(rd, rs, T4, src_size);
                }
                (O::Or, M::FourValue, Some(size), _, _, _) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::FourValue, imm);
                            bce.fv_or(rd, rs, T4);
                        }
                        Some(imm) => bce.fv_ori(rd, rs, imm, size),
                    }
                }
                (O::Or, M::FourValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::FourValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_fv_or(rd, rs, T4, src_size);
                }
                (O::Xor, M::TwoValue, Some(size), _, _, _) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::TwoValue, imm);
                            bce.xor(rd, rs, T4);
                        }
                        Some(imm) => bce.xori(rd, rs, imm, size),
                    }
                }
                (O::Xor, M::TwoValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::TwoValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_tv_xor(rd, rs, T4, src_size);
                }
                (O::Xor, M::FourValue, Some(size), _, _, _) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::FourValue, imm);
                            bce.fv_xor(rd, rs, T4);
                        }
                        Some(imm) => bce.fv_xori(rd, rs, imm, size),
                    }
                }
                (O::Xor, M::FourValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::FourValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_fv_xor(rd, rs, T4, src_size);
                }
                (O::Add, M::TwoValue, Some(size), _, _, _) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::TwoValue, imm);
                            bce.add(rd, rs, T4, size);
                        }
                        Some(imm) => bce.addi(rd, rs, imm, size),
                    }
                }
                (O::Add, M::TwoValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::TwoValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_tv_add(rd, rs, T4, src_size);
                }
                (O::Add, M::FourValue, Some(size), _, _, _) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::FourValue, imm);
                            bce.fv_add(rd, rs, T4, size);
                        }
                        Some(imm) => bce.fv_addi(rd, rs, imm, size),
                    }
                }
                (O::Add, M::FourValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::FourValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_fv_add(rd, rs, T4, src_size);
                }
                (O::Sub, M::TwoValue, Some(size), _, _, _) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::TwoValue, imm);
                            bce.sub(rd, rs, T4, size);
                        }
                        Some(imm) => bce.subi(rd, rs, imm, size),
                    }
                }
                (O::Sub, M::TwoValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::TwoValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_tv_sub(rd, rs, T4, src_size);
                }
                (O::Sub, M::FourValue, Some(size), _, _, _) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::FourValue, imm);
                            bce.fv_sub(rd, rs, T4, size);
                        }
                        Some(imm) => bce.fv_subi(rd, rs, imm, size),
                    }
                }
                (O::Sub, M::FourValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::FourValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_fv_sub(rd, rs, T4, src_size);
                }
                (O::Multiply, M::TwoValue, Some(size), _, _, _) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::TwoValue, imm);
                            bce.mul(rd, rs, T4, size);
                        }
                        Some(imm) => bce.muli(rd, rs, imm, size),
                    }
                }
                (O::Multiply, M::TwoValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::TwoValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_tv_mul(rd, rs, T4, src_size);
                }
                (O::Multiply, M::FourValue, Some(size), _, _, _) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::FourValue, imm);
                            bce.fv_mul(rd, rs, T4, size);
                        }
                        Some(imm) => bce.fv_muli(rd, rs, imm, size),
                    }
                }
                (O::Multiply, M::FourValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::FourValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_fv_mul(rd, rs, T4, src_size);
                }
                (O::Power, M::TwoValue, Some(size), _, _, _) => {
                    bce.load_bits_into_register(T4, M::TwoValue, imm);
                    bce.pow(rd, rs, T4, size);
                }
                (O::Power, M::TwoValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::TwoValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_tv_pow(rd, rs, T4, src_size);
                }
                (O::Power, M::FourValue, Some(size), _, _, _) => {
                    bce.load_bits_into_register(T4, M::FourValue, imm);
                    bce.fv_pow(rd, rs, T4, size);
                }
                (O::Power, M::FourValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::FourValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_fv_pow(rd, rs, T4, src_size);
                }
                (O::Divide, M::TwoValue, Some(size), _, _, _) => {
                    bce.load_bits_into_register(T4, M::TwoValue, imm);
                    bce.div0(rd, rs, T4, size);
                }
                (O::Divide, M::TwoValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::TwoValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_tv_div0(rd, rs, T4, src_size);
                }
                (O::Divide, M::FourValue, Some(size), _, _, _) => {
                    bce.load_bits_into_register(T4, M::FourValue, imm);
                    bce.fv_div0(rd, rs, T4, size);
                }
                (O::Divide, M::FourValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::FourValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_fv_div0(rd, rs, T4, src_size);
                }
                (O::Modulus, M::TwoValue, Some(size), _, _, _) => {
                    bce.load_bits_into_register(T4, M::TwoValue, imm);
                    bce.mod0(rd, rs, T4, size);
                }
                (O::Modulus, M::TwoValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::TwoValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_tv_mod0(rd, rs, T4, src_size);
                }
                (O::Modulus, M::FourValue, Some(size), _, _, _) => {
                    bce.load_bits_into_register(T4, M::FourValue, imm);
                    bce.fv_mod0(rd, rs, T4, size);
                }
                (O::Modulus, M::FourValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::FourValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_fv_mod0(rd, rs, T4, src_size);
                }
                (O::RevSub, M::TwoValue, Some(size), _, _, _) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::TwoValue, imm);
                            bce.sub(rd, T4, rs, size);
                        }
                        Some(imm) => bce.revsubi(rd, rs, imm, size),
                    }
                }
                (O::RevSub, M::TwoValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::TwoValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_tv_sub(rd, T4, rs, src_size);
                }
                (O::RevSub, M::FourValue, Some(size), _, _, _) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::FourValue, imm);
                            bce.fv_sub(rd, T4, rs, size);
                        }
                        Some(imm) => bce.fv_revsubi(rd, rs, imm, size),
                    }
                }
                (O::RevSub, M::FourValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::FourValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_fv_sub(rd, T4, rs, src_size);
                }
                (O::RevPower, M::TwoValue, Some(size), _, _, _) => {
                    bce.load_bits_into_register(T4, M::TwoValue, imm);
                    bce.pow(rd, T4, rs, size);
                }
                (O::RevPower, M::TwoValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::TwoValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_tv_pow(rd, T4, rs, src_size);
                }
                (O::RevPower, M::FourValue, Some(size), _, _, _) => {
                    bce.load_bits_into_register(T4, M::FourValue, imm);
                    bce.fv_pow(rd, T4, rs, size);
                }
                (O::RevPower, M::FourValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::FourValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_fv_pow(rd, T4, rs, src_size);
                }
                (O::RevDivideX, _, Some(size), M::TwoValue, _, _) => {
                    bce.load_bits_into_register(T4, M::TwoValue, imm);
                    bce.divx(rd, T4, rs, size);
                }
                (O::RevDivideX, _, None, M::TwoValue, _, _) => {
                    let imm = heap_builder.claim_constant(M::TwoValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_tv_divx(rd, T4, rs, src_size);
                }
                (O::RevDivideX, _, Some(size), M::FourValue, _, _) => {
                    bce.load_bits_into_register(T4, M::FourValue, imm);
                    bce.fv_divx(rd, T4, rs, size);
                }
                (O::RevDivideX, _, None, M::FourValue, _, _) => {
                    let imm = heap_builder.claim_constant(M::FourValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_fv_divx(rd, T4, rs, src_size);
                }
                (O::RevDivide0, M::TwoValue, Some(size), _, _, _) => {
                    bce.load_bits_into_register(T4, M::TwoValue, imm);
                    bce.div0(rd, T4, rs, size);
                }
                (O::RevDivide0, M::TwoValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::TwoValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_tv_div0(rd, T4, rs, src_size);
                }
                (O::RevDivide0, M::FourValue, Some(size), _, _, _) => {
                    bce.load_bits_into_register(T4, M::FourValue, imm);
                    bce.fv_div0(rd, T4, rs, size);
                }
                (O::RevDivide0, M::FourValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::FourValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_fv_div0(rd, T4, rs, src_size);
                }
                (O::RevModulusX, _, Some(size), M::TwoValue, _, _) => {
                    bce.load_bits_into_register(T4, M::TwoValue, imm);
                    bce.modx(rd, T4, rs, size);
                }
                (O::RevModulusX, _, None, M::TwoValue, _, _) => {
                    let imm = heap_builder.claim_constant(M::TwoValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_tv_modx(rd, T4, rs, src_size);
                }
                (O::RevModulusX, _, Some(size), M::FourValue, _, _) => {
                    bce.load_bits_into_register(T4, M::FourValue, imm);
                    bce.fv_modx(rd, T4, rs, size);
                }
                (O::RevModulusX, _, None, M::FourValue, _, _) => {
                    let imm = heap_builder.claim_constant(M::FourValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_fv_modx(rd, T4, rs, src_size);
                }
                (O::RevModulus0, M::TwoValue, Some(size), _, _, _) => {
                    bce.load_bits_into_register(T4, M::TwoValue, imm);
                    bce.mod0(rd, T4, rs, size);
                }
                (O::RevModulus0, M::TwoValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::TwoValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_tv_mod0(rd, T4, rs, src_size);
                }
                (O::RevModulus0, M::FourValue, Some(size), _, _, _) => {
                    bce.load_bits_into_register(T4, M::FourValue, imm);
                    bce.fv_mod0(rd, T4, rs, size);
                }
                (O::RevModulus0, M::FourValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::FourValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_fv_mod0(rd, T4, rs, src_size);
                }
                (O::UnsignedLessEqual, M::TwoValue, _, _, _, Some(size)) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::TwoValue, imm);
                            bce.uleq(rd, rs, T4);
                        }
                        Some(imm) => bce.uleqi(rd, rs, imm, size),
                    }
                }
                (O::UnsignedLessEqual, M::TwoValue, _, _, _, None) => {
                    let imm = heap_builder.claim_constant(M::TwoValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_tv_unsigned_leq(rd, rs, T4, src_size);
                }
                (O::UnsignedLessEqual, M::FourValue, _, _, _, Some(size)) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::FourValue, imm);
                            bce.fv_uleq(rd, rs, T4, size);
                        }
                        Some(imm) => bce.fv_uleqi(rd, rs, imm, size),
                    }
                }
                (O::UnsignedLessEqual, M::FourValue, _, _, _, None) => {
                    let imm = heap_builder.claim_constant(M::FourValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_fv_unsigned_leq(rd, rs, T4, src_size);
                }
                (O::UnsignedGreaterEqual, M::TwoValue, _, _, _, Some(size)) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::TwoValue, imm);
                            bce.ugeq(rd, rs, T4);
                        }
                        Some(imm) => bce.ugeqi(rd, rs, imm, size),
                    }
                }
                (O::UnsignedGreaterEqual, M::TwoValue, _, _, _, None) => {
                    let imm = heap_builder.claim_constant(M::TwoValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_tv_unsigned_geq(rd, rs, T4, src_size);
                }
                (O::UnsignedGreaterEqual, M::FourValue, _, _, _, Some(size)) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::FourValue, imm);
                            bce.fv_ugeq(rd, rs, T4, size);
                        }
                        Some(imm) => bce.fv_ugeqi(rd, rs, imm, size),
                    }
                }
                (O::UnsignedGreaterEqual, M::FourValue, _, _, _, None) => {
                    let imm = heap_builder.claim_constant(M::FourValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_fv_unsigned_geq(rd, rs, T4, src_size);
                }
                (O::ConcatLeft, M::TwoValue, Some(_), _, _, _) => {
                    // @Performance. There is likely space here for a left_shift_or_immediate
                    bce.load_bits_into_register(T4, M::TwoValue, imm);
                    bce.lsor(rd, T4, rs, SixBitSize::from_vector_size(src_size).unwrap());
                }
                (O::ConcatLeft, M::TwoValue, None, _, _, _) => {
                    match SixBitSize::from_vector_size(imm.size()) {
                        None => {
                            let imm = heap_builder.claim_constant(M::TwoValue, imm.clone());
                            bce.load_u64(T4, imm.offset.bit_offset as u64);
                        }
                        Some(_) => bce.load_bits_into_register(T4, M::TwoValue, imm),
                    }
                    bce.tv_heap_concat(rd, T4, imm.size(), rs, src_size);
                }
                (O::ConcatLeft, M::FourValue, Some(_), _, _, _) => {
                    // @Performance. There is likely space here for a fv_left_shift_or_immediate
                    bce.load_bits_into_register(T4, M::FourValue, imm);
                    bce.fv_lsor(rd, T4, rs, SixBitSize::from_vector_size(src_size).unwrap());
                }
                (O::ConcatLeft, M::FourValue, None, _, _, _) => {
                    match SixBitSize::from_vector_size(imm.size()) {
                        None => {
                            let imm = heap_builder.claim_constant(M::FourValue, imm.clone());
                            bce.load_u64(T4, imm.offset.bit_offset as u64);
                        }
                        Some(_) => bce.load_bits_into_register(T4, M::FourValue, imm),
                    }
                    bce.fv_heap_concat(rd, T4, imm.size(), rs, src_size);
                }
                (O::ConcatRight, M::TwoValue, Some(_), _, _, _) => {
                    // @Performance. There is likely space here for a left_shift_or_immediate
                    bce.load_bits_into_register(T4, M::TwoValue, imm);
                    bce.lsor(
                        rd,
                        rs,
                        T4,
                        SixBitSize::from_vector_size(imm.size()).unwrap(),
                    );
                }
                (O::ConcatRight, M::TwoValue, None, _, _, _) => {
                    match SixBitSize::from_vector_size(imm.size()) {
                        None => {
                            let imm = heap_builder.claim_constant(M::TwoValue, imm.clone());
                            bce.load_u64(T4, imm.offset.bit_offset as u64);
                        }
                        Some(_) => bce.load_bits_into_register(T4, M::TwoValue, imm),
                    }
                    bce.tv_heap_concat(rd, rs, src_size, T4, imm.size());
                }
                (O::ConcatRight, M::FourValue, Some(_), _, _, _) => {
                    // @Performance. There is likely space here for a fv_left_shift_or_immediate
                    bce.load_bits_into_register(T4, M::FourValue, imm);
                    bce.fv_lsor(
                        rd,
                        rs,
                        T4,
                        SixBitSize::from_vector_size(imm.size()).unwrap(),
                    );
                }
                (O::ConcatRight, M::FourValue, None, _, _, _) => {
                    match SixBitSize::from_vector_size(imm.size()) {
                        None => {
                            let imm = heap_builder.claim_constant(M::FourValue, imm.clone());
                            bce.load_u64(T4, imm.offset.bit_offset as u64);
                        }
                        Some(_) => bce.load_bits_into_register(T4, M::FourValue, imm),
                    }
                    bce.fv_heap_concat(rd, rs, src_size, T4, imm.size());
                }
                (O::Min, M::TwoValue, Some(size), _, _, _) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::TwoValue, imm);
                            bce.min(rd, rs, T4);
                        }
                        Some(imm) => bce.mini(rd, rs, imm, size),
                    }
                }
                (O::Min, M::TwoValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::TwoValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_tv_min(rd, rs, T4, src_size);
                }
                (O::Min, M::FourValue, Some(size), _, _, _) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::FourValue, imm);
                            bce.fv_min(rd, rs, T4, size);
                        }
                        Some(imm) => bce.fv_mini(rd, rs, imm, size),
                    }
                }
                (O::Min, M::FourValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::FourValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_fv_min(rd, rs, T4, src_size);
                }
                (O::Max, M::TwoValue, Some(size), _, _, _) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::TwoValue, imm);
                            bce.max(rd, rs, T4);
                        }
                        Some(imm) => bce.maxi(rd, rs, imm, size),
                    }
                }
                (O::Max, M::TwoValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::TwoValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_tv_max(rd, rs, T4, src_size);
                }
                (O::Max, M::FourValue, Some(size), _, _, _) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::FourValue, imm);
                            bce.fv_max(rd, rs, T4, size);
                        }
                        Some(imm) => bce.fv_maxi(rd, rs, imm, size),
                    }
                }
                (O::Max, M::FourValue, None, _, _, _) => {
                    let imm = heap_builder.claim_constant(M::FourValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_fv_max(rd, rs, T4, src_size);
                }
                (O::CaseEquality, _, _, M::TwoValue, _, Some(src_size)) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::TwoValue, imm);
                            bce.ceq(rd, rs, T4);
                        }
                        Some(imm) => bce.ceqi(rd, rs, imm, src_size),
                    }
                }
                (O::CaseEquality, _, _, M::TwoValue, _, None) => {
                    let imm = heap_builder.claim_constant(M::TwoValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_tv_ceq(rd, rs, T4, src_size);
                }
                (O::CaseEquality, _, _, M::FourValue, _, Some(src_size)) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::FourValue, imm);
                            bce.fv_ceq(rd, rs, T4);
                        }
                        Some(imm) => bce.fv_ceqi(rd, rs, imm, src_size),
                    }
                }
                (O::CaseEquality, _, _, M::FourValue, _, None) => {
                    let imm = heap_builder.claim_constant(M::FourValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_fv_ceq(rd, rs, T4, src_size);
                }
                (O::CaseInequality, _, _, M::TwoValue, _, Some(src_size)) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::TwoValue, imm);
                            bce.cne(rd, rs, T4);
                        }
                        Some(imm) => bce.cnei(rd, rs, imm, src_size),
                    }
                }
                (O::CaseInequality, _, _, M::TwoValue, _, None) => {
                    let imm = heap_builder.claim_constant(M::TwoValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_tv_cne(rd, rs, T4, src_size);
                }
                (O::CaseInequality, _, _, M::FourValue, _, Some(src_size)) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::FourValue, imm);
                            bce.fv_cne(rd, rs, T4);
                        }
                        Some(imm) => bce.fv_cnei(rd, rs, imm, src_size),
                    }
                }
                (O::CaseInequality, _, _, M::FourValue, _, None) => {
                    let imm = heap_builder.claim_constant(M::FourValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_fv_cne(rd, rs, T4, src_size);
                }
                (O::BitwiseCaseEquality, _, _, M::TwoValue, _, Some(src_size)) => {
                    match SignedImmediate::new_from_bits(&imm.bitwise_not()) {
                        None => {
                            bce.load_bits_into_register(T4, M::TwoValue, imm);
                            bce.xnor(rd, rs, T4, src_size);
                        }
                        Some(imm) => bce.xori(rd, rs, imm, src_size),
                    }
                }
                (O::BitwiseCaseEquality, _, _, M::TwoValue, _, None) => {
                    let imm = heap_builder.claim_constant(M::TwoValue, imm.bitwise_not());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_tv_xor(rd, rs, T4, src_size);
                }
                (O::BitwiseCaseEquality, _, _, M::FourValue, _, Some(src_size)) => {
                    match SignedImmediate::new_from_bits(imm) {
                        None => {
                            bce.load_bits_into_register(T4, M::FourValue, imm);
                            bce.fv_bitwise_ceq(rd, rs, T4, src_size);
                        }
                        Some(imm) => bce.fv_bitwise_ceqi(rd, rs, imm, src_size),
                    }
                }
                (O::BitwiseCaseEquality, _, _, M::FourValue, _, None) => {
                    let imm = heap_builder.claim_constant(M::FourValue, imm.clone());
                    bce.load_u64(T4, imm.offset.bit_offset as u64);
                    bce.heap_fv_bitwise_ceq(rd, rs, T4, src_size);
                }
            }

            store_back(bce, &gl.vars, stack_offsets, *dst, dslot, rd, T5);
        }
        I::Slice(dst, src, imm) => {
            // Temporary Register Allocation:
            // T0:    RD  (ADDR / VAL / SPC)
            // T1:    RD  (VAL)
            // T2:    SRC (ADDR / VAL / SPC)
            // T3:    SRC (VAL) / Scratch if src_size > 64
            // T4:    IMM (ADDR / VAL / SPC)
            // T5:    IMM (VAL)

            // The offset is a signed 32-bit integer. Bits outside of the source are `x`.
            let dst_size = gl.vars.size(*dst);
            let src_size = gl.vars.size(*src);

            let dslot = assignment[dst];
            let rd = to_reg(bce, *dst, &gl.vars, dslot, stack_offsets, T0, true);
            let rs = to_reg(
                bce,
                *src,
                &gl.vars,
                assignment[src],
                stack_offsets,
                T2,
                false,
            );
            let mut rimm = to_reg(
                bce,
                *imm,
                &gl.vars,
                assignment[imm],
                stack_offsets,
                T4,
                false,
            );

            let mut jump_offset: Option<usize> = None;
            use LogicMode as M;
            match imm.mode() {
                M::TwoValue => {}
                M::FourValue => {
                    assert_eq!(dst.mode(), LogicMode::FourValue);
                    let imm_size = SixBitSize::from_vector_size(gl.vars.size(*imm)).unwrap();
                    let (rimmspc, rimmval) = rimm.to_spc_and_val();

                    // TempReg: Destructs IMM (SPC). No longer assessible.
                    bce.contains_no_special(T4, rimmspc, imm_size);

                    let branch_offset = bce.data.len();
                    bce.panic();

                    // If IMM contains special values, the output should be all `x`.
                    if dst_size > VSIZE_64 {
                        bce.fv_heap_fill(rd, FvLogicValue::X, dst_size);
                    } else {
                        let (rdspc, rdval) = rd.to_spc_and_val();
                        bce.load_u64(rdspc, 0);
                        bce.load_u64(rdval, 0);
                    }

                    jump_offset = Some(bce.data.len());
                    bce.panic();

                    bce.data[branch_offset] = BranchTrue {
                        rcond: T4,
                        imm: SignedImmediate::new((bce.data.len() - branch_offset) as i64 - 1)
                            .unwrap(),
                    }
                    .encode();
                    rimm = rimmval;
                }
            }

            match (
                src.mode(),
                SixBitSize::from_vector_size(dst_size),
                SixBitSize::from_vector_size(src_size),
            ) {
                (M::TwoValue, Some(dst_size), Some(src_size)) => {
                    bce.copy(T1, rs);
                    bce.ori(T0, T0, SignedImmediate::MINUS_ONE, src_size);
                    bce.fv_slrx(rd, T0, rimm, dst_size, LogicMode::TwoValue);
                }
                (M::FourValue, Some(dst_size), Some(_)) => {
                    bce.fv_slrx(rd, rs, rimm, dst_size, LogicMode::TwoValue);
                }
                (M::TwoValue, Some(dst_size), None) => {
                    bce.tv_heap_slicex(rd, rs, rimm, dst_size, src_size);
                }
                (M::FourValue, Some(dst_size), None) => {
                    bce.fv_heap_slicex(rd, rs, rimm, dst_size, src_size);
                }
                (M::TwoValue, None, None) => {
                    bce.heap_slice(rd, rs, rimm, dst_size, src_size, false, true);
                }
                (M::FourValue, None, None) => {
                    bce.heap_slice(rd, rs, rimm, dst_size, src_size, true, true);
                }
                (_, None, Some(_)) => todo!(),
            }

            if let Some(jump_offset) = jump_offset {
                bce.data[jump_offset] =
                    Jump(SignedImmediate::new((bce.data.len() - jump_offset) as i64 - 1).unwrap())
                        .encode();
            }

            store_back(bce, &gl.vars, stack_offsets, *dst, dslot, rd, T2);
        }
        I::SliceImm(dst, src, offset) => {
            // Temporary Register Allocation:
            // T0:    RD  (ADDR / VAL / SPC)
            // T1:    RD  (VAL)
            // T2:    SRC (ADDR / VAL / SPC)
            // T3:    SRC (VAL)
            // T4:    Scratch
            // T5:    Scratch

            let dst_size = gl.vars.size(*dst);
            let src_size = gl.vars.size(*src);

            let dslot = assignment[dst];
            let rd = to_reg(bce, *dst, &gl.vars, dslot, stack_offsets, T0, true);
            let rs = to_reg(
                bce,
                *src,
                &gl.vars,
                assignment[src],
                stack_offsets,
                T2,
                false,
            );

            use LogicMode as M;
            match (
                src.mode(),
                SixBitSize::from_vector_size(dst_size),
                SixBitSize::from_vector_size(src_size),
            ) {
                (M::TwoValue, Some(dst_size), Some(_)) => {
                    match SignedImmediate::new_from_u64(*offset as u64) {
                        None => bce.load_u64(rd, 0),
                        Some(shift) => bce.slri(rd, rs, shift, dst_size),
                    }
                }
                (M::FourValue, Some(dst_size), Some(_)) => {
                    let (rdspc, rdval) = rd.to_spc_and_val();
                    let (rsspc, rsval) = rs.to_spc_and_val();
                    match SignedImmediate::new_from_u64(*offset as u64) {
                        None => {
                            bce.load_u64(rdspc, 0);
                            bce.load_u64(rdval, 0);
                        }
                        Some(shift) => {
                            // @Incorrect. out-of-bounds reads should return one.
                            bce.slri(rdspc, rsspc, shift, dst_size);
                            bce.slri(rdval, rsval, shift, dst_size);
                        }
                    }
                }
                (M::TwoValue, Some(dst_size), None) => {
                    // @Incorrect. Deal with out-of-bounds reads.
                    let (addr, offset) = InlineAddrOffset::new(i64::from(*offset), bce, rs, T4);
                    bce.load_rel_unaligned(rd, addr, offset, dst_size);
                }
                (M::FourValue, Some(dst_size), None) => {
                    // @Incorrect. Deal with out-of-bounds reads.
                    let (rdspc, rdval) = rd.to_spc_and_val();

                    let (addr, spc_offset) = InlineAddrOffset::new(i64::from(*offset), bce, rs, T4);
                    bce.load_rel_unaligned(rdspc, addr, spc_offset, dst_size);

                    let num_words = HeapAlignment::spc_offset_to_val_offset(src_size, 0);
                    let (addr, val_offset) = InlineAddrOffset::new(
                        (*offset as u64).wrapping_add(num_words) as i64,
                        bce,
                        rs,
                        T4,
                    );
                    bce.load_rel_unaligned(rdval, addr, val_offset, dst_size);
                }
                (M::TwoValue, None, None) => {
                    bce.load_u64(T4, *offset as u64);
                    bce.heap_slice(rd, rs, T4, dst_size, src_size, false, false);
                }
                (M::FourValue, None, None) => {
                    bce.load_u64(T4, *offset as u64);
                    bce.heap_slice(rd, rs, T4, dst_size, src_size, true, false);
                }
                (M::TwoValue, None, Some(_)) => unreachable!(),
                (M::FourValue, None, Some(_)) => unreachable!(),
            }
            store_back(bce, &gl.vars, stack_offsets, *dst, dslot, rd, T2);
        }
        I::ShiftImm(dst, op, src, imm) => {
            // Temporary Register Allocation:
            // T0:    RD  (ADDR / VAL / SPC)
            // T1:    RD  (VAL)
            // T2:    SRC (ADDR / VAL / SPC)
            // T3:    SRC (VAL)
            // T4:    Scratch
            // T5:    x

            let size = gl.vars.size(*dst);
            let dslot = assignment[dst];
            let rd = to_reg(bce, *dst, &gl.vars, dslot, stack_offsets, T0, true);
            let rs = to_reg(
                bce,
                *src,
                &gl.vars,
                assignment[src],
                stack_offsets,
                T2,
                false,
            );

            use LogicMode as M;
            use ShiftImmOp as O;
            // @Incorrect: Deal with overflowing shifts
            match (op, SixBitSize::from_vector_size(size), src.mode()) {
                (O::LogicalShiftLeft, Some(size), M::TwoValue) => {
                    let imm = SignedImmediate::new_from_u64(*imm as u64).unwrap();
                    bce.slli(rd, rs, imm, size);
                }
                (O::LogicalShiftLeft, Some(size), M::FourValue) => {
                    let imm = SignedImmediate::new_from_u64(*imm as u64).unwrap();
                    bce.fv_slli(rd, rs, imm, size);
                }
                (O::LogicalShiftLeft, None, M::TwoValue) => {
                    bce.load_u64(T4, *imm as u64);
                    bce.heap_tv_sll(rd, rs, T4, size);
                }
                (O::LogicalShiftLeft, None, M::FourValue) => {
                    let (spc, val) = T4.to_spc_and_val();
                    bce.load_u64(spc, u32::MAX as u64);
                    bce.load_u64(val, *imm as u64);
                    bce.heap_fv_sll(rd, rs, T4, size);
                }

                (O::LogicalShiftRight, Some(size), M::TwoValue) => {
                    let imm = SignedImmediate::new_from_u64(*imm as u64).unwrap();
                    bce.slri(rd, rs, imm, size);
                }
                (O::LogicalShiftRight, Some(size), M::FourValue) => {
                    let imm = SignedImmediate::new_from_u64(*imm as u64).unwrap();
                    bce.fv_slri(rd, rs, imm, size);
                }
                (O::LogicalShiftRight, None, M::TwoValue) => {
                    bce.load_u64(T4, *imm as u64);
                    bce.heap_tv_slr(rd, rs, T4, size);
                }
                (O::LogicalShiftRight, None, M::FourValue) => {
                    let (spc, val) = T4.to_spc_and_val();
                    bce.load_u64(spc, u32::MAX as u64);
                    bce.load_u64(val, *imm as u64);
                    bce.heap_fv_slr(rd, rs, T4, size);
                }

                (O::ArithmeticShiftRight, Some(size), M::TwoValue) => {
                    let imm = SignedImmediate::new_from_u64(*imm as u64).unwrap();
                    bce.sari(rd, rs, imm, size);
                }
                (O::ArithmeticShiftRight, Some(size), M::FourValue) => {
                    let imm = SignedImmediate::new_from_u64(*imm as u64).unwrap();
                    bce.fv_sari(rd, rs, imm, size);
                }
                (O::ArithmeticShiftRight, None, M::TwoValue) => {
                    bce.load_u64(T4, *imm as u64);
                    bce.heap_tv_sar(rd, rs, T4, size);
                }
                (O::ArithmeticShiftRight, None, M::FourValue) => {
                    let (spc, val) = T4.to_spc_and_val();
                    bce.load_u64(spc, u32::MAX as u64);
                    bce.load_u64(val, *imm as u64);
                    bce.heap_fv_sar(rd, rs, T4, size);
                }
            }
            store_back(bce, &gl.vars, stack_offsets, *dst, dslot, rd, T2);
        }
        I::Select(dst, cond, truthy, falsy, kind) => lower_select(
            gl,
            bce,
            assignment,
            heap_builder,
            stack_offsets,
            *dst,
            *cond,
            SelectOperand::Var(*truthy),
            SelectOperand::Var(*falsy),
            *kind,
        ),
        I::SelectImm(dst, cond, src, imm, arm, kind) => {
            if !lower_select_imm_inline(
                gl,
                bce,
                assignment,
                stack_offsets,
                *dst,
                *cond,
                *src,
                imm,
                *arm,
                *kind,
            ) {
                let (truthy, falsy) = arm.arms(SelectOperand::Var(*src), SelectOperand::Imm(imm));
                lower_select(
                    gl,
                    bce,
                    assignment,
                    heap_builder,
                    stack_offsets,
                    *dst,
                    *cond,
                    truthy,
                    falsy,
                    *kind,
                );
            }
        }
        I::Intrinsic(dst, op, items) if matches!(op.as_ref(), IntrinsicOp::BlackBox) => {
            let size = gl.vars.size(*dst);
            let dslot = assignment[dst];
            let rd = to_reg(bce, *dst, &gl.vars, dslot, stack_offsets, T0, true);
            let rs = to_reg(
                bce,
                items[0],
                &gl.vars,
                assignment[&items[0]],
                stack_offsets,
                T2,
                false,
            );
            match (dst.mode(), SixBitSize::from_vector_size(size)) {
                (LogicMode::TwoValue, Some(_)) => bce.copy(rd, rs),
                (LogicMode::FourValue, Some(_)) => bce.fv_copy(rd, rs),
                (LogicMode::TwoValue, None) => bce.heap_tv_copy(rd, rs, size),
                (LogicMode::FourValue, None) => bce.heap_fv_copy(rd, rs, size),
            };
            store_back(bce, &gl.vars, stack_offsets, *dst, dslot, rd, T2);
        }
        I::Intrinsic(dst, op, items) => {
            // Temporary Register Allocation:
            // T0:    RD  (ADDR / VAL / SPC)
            // T1:    RD  (VAL)
            // T2:    ITEM (VAL / SPC)
            // T3:    ITEM (VAL)
            // T4:    ID
            // T5:    -

            let dslot = assignment[dst];
            let rd = to_reg(bce, *dst, &gl.vars, dslot, stack_offsets, T0, true);

            for item in items {
                let reg = to_reg(
                    bce,
                    *item,
                    &gl.vars,
                    assignment[item],
                    stack_offsets,
                    T2,
                    false,
                );
                bce.push_argument(gl.vars.size(*item), item.mode(), reg);
            }
            let intrinsic_id = bce
                .intrinsics
                .insert_index(IntrinsicOpEqWrap(convert_intrinsic(
                    gl,
                    signals,
                    io_signals,
                    op.as_ref(),
                )));
            bce.intrinsic(rd, intrinsic_id as u64);

            store_back(bce, &gl.vars, stack_offsets, *dst, dslot, rd, T2);
        }
        I::ScheduleDrive(_dst, signal, src, offset, bounds, region) => {
            // Temporary Register Allocation:
            // T0:    RS   (ADDR / VAL / SPC)
            // T1:    RS   (VAL)
            // T2:    ROFF (VAL / SPC), then the condition to skip the write
            // T3:    ROFF (VAL)
            // T4:    RLB  (VAL / SPC), then the condition to skip the write
            // T5:    RLB  (VAL)
            //
            // The dummy `dst` is never read, so it is not written.

            let src_size = gl.vars.size(*src);
            let signal_size = gl.signals[*signal].size;
            let rt_signal = io_signals[signal];
            let rs = to_reg(
                bce,
                *src,
                &gl.vars,
                assignment[src],
                stack_offsets,
                T0,
                false,
            );

            let offset = match offset {
                Offset::Constant(offset) => {
                    match SixBitSize::from_vector_size(src_size) {
                        Some(size) => {
                            bce.region_write(src.mode(), rs, size, *region, rt_signal, *offset)
                        }
                        None => bce.region_write_heap(
                            src.mode(),
                            rs,
                            rs,
                            rs,
                            super::RegionWriteHeapKind::Constant,
                            *region,
                            rt_signal,
                            src_size,
                            [*offset, 0],
                        ),
                    }
                    return;
                }
                Offset::Variable(offset) => *offset,
            };

            // Constant bounds are clipped to the signal here. Bounds outside of the signal never
            // write anything.
            let const_bounds = match bounds {
                SignalBounds::Constant(bounds) => {
                    if bounds.lsb() >= signal_size.get() {
                        return;
                    }
                    Some((bounds.lsb(), bounds.msb().min(signal_size.get() - 1)))
                }
                SignalBounds::Variable { .. } => None,
            };

            // An `x` or `z` in the offset or the bounds offset writes nothing.
            let mut skip_cond: Option<Reg> = None;
            let mut roff = to_reg(
                bce,
                offset,
                &gl.vars,
                assignment[&offset],
                stack_offsets,
                T2,
                false,
            );
            if offset.mode().is_four_value() {
                let offset_size = SixBitSize::from_vector_size(gl.vars.size(offset)).unwrap();
                let (roffspc, roffval) = roff.to_spc_and_val();
                bce.contains_special(T2, roffspc, offset_size);
                skip_cond = Some(T2);
                roff = roffval;
            }
            let mut rlb = T4;
            if let SignalBounds::Variable {
                offset: bounds_offset,
                ..
            } = bounds
            {
                rlb = to_reg(
                    bce,
                    *bounds_offset,
                    &gl.vars,
                    assignment[bounds_offset],
                    stack_offsets,
                    T4,
                    false,
                );
                if bounds_offset.mode().is_four_value() {
                    let size = SixBitSize::from_vector_size(gl.vars.size(*bounds_offset)).unwrap();
                    let (rlbspc, rlbval) = rlb.to_spc_and_val();
                    bce.contains_special(T4, rlbspc, size);
                    if let Some(rcond) = skip_cond {
                        bce.or(T4, T4, rcond);
                    }
                    skip_cond = Some(T4);
                    rlb = rlbval;
                }
            }
            let branch = skip_cond.map(|rcond| {
                let at = bce.data.len();
                bce.panic();
                (rcond, at)
            });

            match (SixBitSize::from_vector_size(src_size), bounds, const_bounds) {
                (Some(size), _, Some((lower, upper))) => bce.region_write_rel(
                    src.mode(),
                    rs,
                    roff,
                    size,
                    *region,
                    rt_signal,
                    lower,
                    upper,
                ),
                (Some(size), SignalBounds::Variable { bit_length, .. }, None) => bce
                    .region_write_rel_varbounds(
                        src.mode(),
                        rs,
                        roff,
                        rlb,
                        size,
                        *region,
                        rt_signal,
                        *bit_length,
                        signal_size,
                    ),
                (None, _, Some((lower, upper))) => bce.region_write_heap(
                    src.mode(),
                    rs,
                    roff,
                    rlb,
                    super::RegionWriteHeapKind::Relative,
                    *region,
                    rt_signal,
                    src_size,
                    [lower, upper],
                ),
                (None, SignalBounds::Variable { bit_length, .. }, None) => bce.region_write_heap(
                    src.mode(),
                    rs,
                    roff,
                    rlb,
                    super::RegionWriteHeapKind::RelativeVarBounds,
                    *region,
                    rt_signal,
                    src_size,
                    [bit_length.get(), signal_size.get()],
                ),
                (_, SignalBounds::Constant(_), None) => unreachable!(),
            }

            if let Some((rcond, at)) = branch {
                bce.data[at] = BranchTrue {
                    rcond,
                    imm: SignedImmediate::new((bce.data.len() - at) as i64 - 1).unwrap(),
                }
                .encode();
            }
        }
        I::LastUpdateTime(dst, signal) => {
            // Temporary Register Allocation:
            // T0:    RD  (ADDR / VAL / SPC)
            // T1:    RD  (VAL)
            // T2:    -
            // T3:    -
            // T4:    -
            // T5:    IDX

            let dslot = assignment[dst];
            let rd = to_reg(bce, *dst, &gl.vars, dslot, stack_offsets, T0, true);
            let rt_key = io_signals[signal];
            bce.last_update_time(rd, lupdt_indexes[&rt_key]);
            store_back(bce, &gl.vars, stack_offsets, *dst, dslot, rd, T2);
        }
        I::Probe(dst, signal, Offset::Constant(offset), _) => {
            // Temporary Register Allocation:
            // T0:    RD  (ADDR / VAL / SPC)
            // T1:    RD  (VAL)
            // T2:    Signal (ADDR)
            // T3:    Scratch
            // T4:    Scratch
            // T5:    -

            let dslot = assignment[dst];
            let rd = to_reg(bce, *dst, &gl.vars, dslot, stack_offsets, T0, true);

            let dst_size = gl.vars.size(*dst);
            let signal_size = gl.signals[*signal].size;
            assert!(dst_size <= signal_size);

            let rsignal = T2;
            let signal_addr = signal_address(*signal, signals, io_signals);

            if *offset != 0 || dst_size != signal_size {
                match (dst.mode(), SixBitSize::from_vector_size(dst_size)) {
                    (LogicMode::TwoValue, None) => {
                        // @Performance: Better lowering.
                        bce.load_u64(rsignal, signal_addr);
                        bce.load_u64(T4, *offset as u64);
                        bce.heap_slice(rd, rsignal, T4, dst_size, signal_size, false, false);
                    }
                    (LogicMode::TwoValue, Some(size)) => {
                        let offset = signal_addr.wrapping_add(*offset as u64);
                        bce.load_unaligned(rd, offset, size);
                    }
                    (LogicMode::FourValue, None) => {
                        // @Performance: Better lowering.
                        bce.load_u64(rsignal, signal_addr);
                        bce.load_u64(T4, *offset as u64);
                        bce.heap_slice(rd, rsignal, T4, dst_size, signal_size, true, false);
                    }
                    (LogicMode::FourValue, Some(size)) => {
                        let (rdspc, rdval) = rd.to_spc_and_val();
                        let spc_offset = signal_addr.wrapping_add(*offset as u64);
                        let val_offset =
                            HeapAlignment::spc_offset_to_val_offset(signal_size, spc_offset);
                        bce.load_unaligned(rdspc, spc_offset, size);
                        bce.load_unaligned(rdval, val_offset, size);
                    }
                }
            } else {
                match (dst.mode(), SixBitSize::from_vector_size(signal_size)) {
                    (LogicMode::TwoValue, None) => {
                        bce.load_u64(rsignal, signal_addr);
                        bce.load_heap_aligned(rd, rsignal, signal_size.get().div_ceil(64));
                    }
                    (LogicMode::TwoValue, Some(signal_size)) => {
                        bce.tv_load_aligned(rd, signal_addr, signal_size)
                    }
                    (LogicMode::FourValue, None) => {
                        bce.load_u64(rsignal, signal_addr);
                        bce.load_heap_aligned(rd, rsignal, signal_size.get().div_ceil(64) * 2);
                    }
                    (LogicMode::FourValue, Some(signal_size)) => {
                        bce.load_u64(rsignal, signal_addr);
                        bce.fv_load_aligned(rd, rsignal, InlineAddrOffset::ZERO, signal_size)
                    }
                }
            }

            store_back(bce, &gl.vars, stack_offsets, *dst, dslot, rd, T2);
        }
        I::Probe(dst, signal, Offset::Variable(offset), bounds) => {
            // Temporary Register Allocation:
            // T0:    RD      (ADDR / VAL / SPC)
            // T1:    RD      (VAL) / Scratch if dst_size > 64
            // T2:    ROFFSET (ADDR / VAL / SPC)
            // T3:    ROFFSET (VAL)
            // T4:    Signal Address (Offset and Not Offset)
            // T5:    Scratch

            let dslot = assignment[dst];
            let rd = to_reg(bce, *dst, &gl.vars, dslot, stack_offsets, T0, true);
            let mut roffset = to_reg(
                bce,
                *offset,
                &gl.vars,
                assignment[offset],
                stack_offsets,
                T2,
                false,
            );

            let dst_size = gl.vars.size(*dst);
            let signal_size = gl.signals[*signal].size;

            let mut branch_offset: Option<Reg> = None;
            let mut rbounds_offset = match bounds {
                SignalBounds::Constant(_) => T4,
                SignalBounds::Variable {
                    offset: bounds_offset,
                    bit_length: _,
                } => to_reg(
                    bce,
                    *bounds_offset,
                    &gl.vars,
                    assignment[bounds_offset],
                    stack_offsets,
                    T4,
                    false,
                ),
            };

            use LogicMode as M;
            if offset.mode().is_four_value() {
                let offset_size = SixBitSize::from_vector_size(gl.vars.size(*offset)).unwrap();
                let (roffsetspc, roffsetval) = roffset.to_spc_and_val();

                // TempReg: Destructs OFFSET (SPC). No longer assessible.
                bce.contains_special(T2, roffsetspc, offset_size);

                branch_offset = Some(T2);
                roffset = roffsetval;
            }

            if let SignalBounds::Variable {
                offset: bounds_offset,
                ..
            } = bounds
                && bounds_offset.mode().is_four_value()
            {
                let bounds_offset_size =
                    SixBitSize::from_vector_size(gl.vars.size(*bounds_offset)).unwrap();
                let (rbounds_offsetspc, rbounds_offsetval) = rbounds_offset.to_spc_and_val();

                // TempReg: Destructs ELEM_OFFSET (SPC). No longer assessible.
                bce.contains_special(T4, rbounds_offsetspc, bounds_offset_size);

                if let Some(rcond) = branch_offset {
                    bce.or(T4, T4, rcond);
                }
                branch_offset = Some(T4);
                rbounds_offset = rbounds_offsetval;
            }

            let branch_offset = branch_offset.map(|rcond| {
                let offset = bce.data.len();
                bce.panic();
                (rcond, offset)
            });

            const LOWER_BOUND_SCRATCH: Reg = T5;
            // @NOTE: The bounds offset may live in T4, so load the lower bound before the signal
            // address is loaded into it.
            if let SignalBounds::Variable { .. } = bounds {
                load_lower_bound(bce, LOWER_BOUND_SCRATCH, rbounds_offset);
            }

            let rsignal = T4;
            let signal_addr = signal_address(*signal, signals, io_signals);
            // @Performance: Better lowering.
            bce.load_u64(rsignal, signal_addr);

            match (
                gl.signals[*signal].mode,
                SixBitSize::from_vector_size(dst_size),
                bounds,
            ) {
                (mode, None, SignalBounds::Constant(bounds)) => {
                    bce.heap_slice_bounds(
                        rd,
                        rsignal,
                        roffset,
                        dst_size,
                        signal_size,
                        mode.is_four_value(),
                        bounds.lsb()..=bounds.msb(),
                    );
                }
                (
                    mode,
                    None,
                    SignalBounds::Variable {
                        offset: _,
                        bit_length,
                    },
                ) => {
                    bce.heap_slice_varbounds(
                        rd,
                        rsignal,
                        roffset,
                        LOWER_BOUND_SCRATCH,
                        dst_size,
                        signal_size,
                        mode.is_four_value(),
                        *bit_length,
                    );
                }
                (M::TwoValue, Some(size), SignalBounds::Constant(bounds)) => {
                    bce.tv_heap_slicex_bounds(
                        rd,
                        rsignal,
                        roffset,
                        size,
                        signal_size,
                        bounds.lsb()..=bounds.msb(),
                    );
                }
                (M::FourValue, Some(size), SignalBounds::Constant(bounds)) => {
                    bce.fv_heap_slicex_bounds(
                        rd,
                        rsignal,
                        roffset,
                        size,
                        signal_size,
                        bounds.lsb()..=bounds.msb(),
                    );
                }
                (
                    M::TwoValue,
                    Some(size),
                    SignalBounds::Variable {
                        offset: _,
                        bit_length,
                    },
                ) => {
                    bce.tv_heap_slicex_varbounds(
                        rd,
                        rsignal,
                        roffset,
                        LOWER_BOUND_SCRATCH,
                        size,
                        signal_size,
                        *bit_length,
                    );
                }
                (
                    M::FourValue,
                    Some(size),
                    SignalBounds::Variable {
                        offset: _,
                        bit_length,
                    },
                ) => {
                    bce.fv_heap_slicex_varbounds(
                        rd,
                        rsignal,
                        roffset,
                        LOWER_BOUND_SCRATCH,
                        size,
                        signal_size,
                        *bit_length,
                    );
                }
            }

            if let Some((rcond, branch_offset)) = branch_offset {
                // An offset containing X or Z slices to all X.
                let jump_offset = bce.data.len();
                bce.panic();

                bce.data[branch_offset] = BranchTrue {
                    rcond,
                    imm: SignedImmediate::new((bce.data.len() - branch_offset) as i64 - 1).unwrap(),
                }
                .encode();

                match SixBitSize::from_vector_size(dst_size) {
                    None => bce.fv_heap_fill(rd, FvLogicValue::X, dst_size),
                    Some(_) => {
                        let (rdspc, rdval) = rd.to_spc_and_val();
                        bce.xor(rdspc, rdspc, rdspc);
                        bce.xor(rdval, rdval, rdval);
                    }
                }

                bce.data[jump_offset] =
                    Jump(SignedImmediate::new((bce.data.len() - jump_offset) as i64 - 1).unwrap())
                        .encode();
            }

            store_back(bce, &gl.vars, stack_offsets, *dst, dslot, rd, T3);
        }
        I::Drive(dst, signal, src, Offset::Constant(partial), _) => {
            // Temporary Register Allocation:
            // T0:    RS       (ADDR / VAL / SPC)
            // T1:    RS       (VAL)
            // T2:    ROFF     (ADDR / VAL / SPC)
            // T3:    RPOKE    (ADDR / VAL)
            // T4:    RPARTIAL (ADDR / VAL / SPC)
            // T5:    RPARTIAL (VAL)

            use LogicMode as M;

            let rd = to_reg(
                bce,
                *dst,
                &gl.vars,
                assignment[dst],
                stack_offsets,
                T3,
                true,
            );
            let rs = to_reg(
                bce,
                *src,
                &gl.vars,
                assignment[src],
                stack_offsets,
                T0,
                false,
            );

            let signal_size = gl.signals[*signal].size;
            let src_size = gl.vars.size(*src);

            let signal_addr = signal_address(*signal, signals, io_signals);

            if let Some(watcher_range) = watch_map.map().get(signal) {
                let watchers = watch_map.watchers();
                let mut range_offset = 0;
                for slice in vogls_utils::IterSliceContinguous::new(
                    &watchers[watcher_range.clone()],
                    |(c, _)| c,
                ) {
                    let start = watch_layout.signal_start(io_signals[signal]) + range_offset as u64;
                    let end = start + slice.len() as u64;
                    range_offset += slice.len();

                    let (condition, _) = slice[0];

                    const ROFF: Reg = T5;
                    const SCRATCH: Reg = T4;
                    match condition.edge {
                        WatchEdge::Any { bit_length: _ } => continue,
                        WatchEdge::Posedge | WatchEdge::Negedge
                            if !(*partial..*partial + src_size.get())
                                .contains(&condition.offset) =>
                        {
                            continue;
                        }
                        WatchEdge::Posedge
                            if src_size == SCALAR_VSIZE && signal_size == SCALAR_VSIZE =>
                        {
                            match src.mode() {
                                M::TwoValue => {
                                    bce.tv_poke_posedge(rs, signal_addr, 0, start, end, SCRATCH)
                                }
                                M::FourValue => {
                                    bce.fv_poke_posedge(rs, signal_addr, 0, start, end, SCRATCH)
                                }
                            }
                        }
                        WatchEdge::Negedge
                            if src_size == SCALAR_VSIZE && signal_size == SCALAR_VSIZE =>
                        {
                            match src.mode() {
                                M::TwoValue => {
                                    bce.tv_poke_negedge(rs, signal_addr, 0, start, end, SCRATCH)
                                }
                                M::FourValue => {
                                    bce.fv_poke_negedge(rs, signal_addr, 0, start, end, SCRATCH)
                                }
                            }
                        }
                        WatchEdge::Posedge => {
                            bce.load_u64(ROFF, *partial as u64);
                            match src.mode() {
                                M::TwoValue => bce.tv_poke_posedge_rel(
                                    rs,
                                    ROFF,
                                    signal_addr,
                                    condition.offset,
                                    signal_size,
                                    src_size,
                                    start,
                                    end,
                                ),
                                M::FourValue => bce.fv_poke_posedge_rel(
                                    rs,
                                    ROFF,
                                    signal_addr,
                                    condition.offset,
                                    signal_size,
                                    src_size,
                                    start,
                                    end,
                                ),
                            }
                        }
                        WatchEdge::Negedge => {
                            bce.load_u64(ROFF, *partial as u64);
                            match src.mode() {
                                M::TwoValue => bce.tv_poke_negedge_rel(
                                    rs,
                                    ROFF,
                                    signal_addr,
                                    condition.offset,
                                    signal_size,
                                    src_size,
                                    start,
                                    end,
                                ),
                                M::FourValue => bce.fv_poke_negedge_rel(
                                    rs,
                                    ROFF,
                                    signal_addr,
                                    condition.offset,
                                    signal_size,
                                    src_size,
                                    start,
                                    end,
                                ),
                            }
                        }
                    }
                }
            }

            if src_size == SCALAR_VSIZE {
                let addr = signal_addr + *partial as u64;

                const SCRATCH: Reg = T2;
                match (src.mode(), signal_size == SCALAR_VSIZE) {
                    (M::TwoValue, _) => {
                        bce.tv_set1(rd, rs, addr, SCRATCH);
                    }
                    (M::FourValue, true) => {
                        bce.fv_set1(rd, rs, addr, SCRATCH);
                    }
                    (M::FourValue, false) => {
                        bce.fv_set1spread(
                            rd,
                            rs,
                            signal_addr,
                            *partial as u64,
                            signal_size,
                            SCRATCH,
                        );
                    }
                }
            } else {
                const SCRATCH: Reg = T2;
                let is_partial = *partial != 0 || signal_size != src_size;

                match (
                    src.mode(),
                    SixBitSize::from_vector_size(src_size),
                    is_partial,
                ) {
                    (M::TwoValue, None, false) => {
                        bce.tv_set_whole_heap(rd, rs, signal_addr, src_size);
                    }
                    (M::FourValue, None, false) => {
                        bce.fv_set_whole_heap(rd, rs, signal_addr, src_size);
                    }
                    (M::TwoValue, None, true) => {
                        bce.tv_set_partial_heap(
                            Some(rd),
                            rs,
                            signal_addr,
                            src_size,
                            signal_size,
                            *partial,
                        );
                    }
                    (M::FourValue, None, true) => {
                        bce.fv_set_partial_heap(
                            Some(rd),
                            rs,
                            signal_addr,
                            src_size,
                            signal_size,
                            *partial,
                        );
                    }
                    (M::TwoValue, Some(size), false) => {
                        bce.tv_set_aligned(Some(rd), rs, signal_addr, size, 0, SCRATCH)
                    }
                    (M::FourValue, Some(size), false) => {
                        bce.fv_set_aligned(Some(rd), rs, signal_addr, size, signal_size, 0, SCRATCH)
                    }
                    (M::TwoValue, Some(size), true) => bce.tv_set_unaligned(
                        Some(rd),
                        rs,
                        size,
                        signal_addr,
                        u64::from(*partial),
                        SCRATCH,
                    ),
                    (M::FourValue, Some(size), true) => bce.fv_set_unaligned(
                        Some(rd),
                        rs,
                        size,
                        signal_addr,
                        signal_size,
                        u64::from(*partial),
                        SCRATCH,
                    ),
                }
            }

            let rt_signal = io_signals[signal];
            let lupdt_index = lupdt_indexes.get(&rt_signal).copied();
            let plugin_rt_index = (options.has_plugins
                && gl.signals[*signal].flags.contains(SignalFlags::EXT_PROBE))
            .then_some(rt_signal);
            let drive_slice = SignalSlice::from_width(*partial, src_size).unwrap();

            const SCRATCH1: Reg = T0;
            const SCRATCH2: Reg = T2;
            let mask_any = match SixBitSize::from_vector_size(src_size) {
                None => {
                    bce.heap_tv_reduce_or(SCRATCH1, rd, src_size);
                    SCRATCH1
                }
                Some(_) => rd,
            };

            if let Some(index) = lupdt_index {
                bce.set_lupdt(mask_any, index);
            }
            if let Some(rt_signal) = plugin_rt_index {
                bce.push_transaction(mask_any, rt_signal);
            }
            if let Some(watcher_range) = watch_map.map().get(signal) {
                let watchers = watch_map.watchers();
                let mut range_offset = 0;
                for slice in vogls_utils::IterSliceContinguous::new(
                    &watchers[watcher_range.clone()],
                    |(c, _)| c,
                ) {
                    let start = watch_layout.signal_start(io_signals[signal]) + range_offset as u64;
                    let end = start + slice.len() as u64;
                    range_offset += slice.len();

                    let (condition, _) = slice[0];
                    if condition.edge.is_directed() {
                        continue;
                    }
                    let Some(rel_slice) = condition.slice().overlapping_slice(drive_slice) else {
                        continue;
                    };

                    match SixBitSize::from_vector_size(src_size) {
                        Some(_) => bce.wake(
                            rd,
                            (rel_slice.lsb() - *partial) as u8,
                            SixBitSize::from_vector_size(rel_slice.width()).unwrap(),
                            start,
                            end,
                        ),
                        None if condition.offset == 0 && signal_size == condition.bit_length() => {
                            bce.wake(mask_any, 0, SixBitSize::N64, start, end)
                        }
                        None => {
                            bce.heap_shift_reduce_or(
                                SCRATCH2,
                                rd,
                                rel_slice.width(),
                                rel_slice.lsb() - *partial,
                            );
                            bce.wake(SCRATCH2, 0, SixBitSize::N64, start, end);
                        }
                    }
                }
            }
        }
        I::Drive(dst, signal, src, Offset::Variable(partial), bounds) => {
            // Temporary Register Allocation:
            // T0:    RS       (ADDR / VAL / SPC)
            // T1:    RS       (VAL)
            // T3:    RPOKE    (BOOL)
            // T4:    RPARTIAL (ADDR / VAL / SPC)
            // T5:    RPARTIAL (VAL)

            let rs = to_reg(
                bce,
                *src,
                &gl.vars,
                assignment[src],
                stack_offsets,
                T0,
                false,
            );

            let signal_size = gl.signals[*signal].size;
            let src_size = gl.vars.size(*src);

            let signal_addr = signal_address(*signal, signals, io_signals);
            let watchers = watch_map.map().get(signal);

            let base_addr = signal_addr;
            let base_size = signal_size;

            let mut branch_offset: Option<(Reg, usize)> = None;
            let mut rpartial = to_reg(
                bce,
                *partial,
                &gl.vars,
                assignment[partial],
                stack_offsets,
                T2,
                false,
            );

            let mut rbounds_offset = match bounds {
                SignalBounds::Constant(_) => T4,
                SignalBounds::Variable {
                    offset: bounds_offset,
                    bit_length: _,
                } => to_reg(
                    bce,
                    *bounds_offset,
                    &gl.vars,
                    assignment[bounds_offset],
                    stack_offsets,
                    T4,
                    false,
                ),
            };

            use LogicMode as M;
            if partial.mode().is_four_value() {
                let partial_size = SixBitSize::from_vector_size(gl.vars.size(*partial)).unwrap();
                let (rpartialspc, rpartialval) = rpartial.to_spc_and_val();

                // TempReg: Destructs PARTIAL (SPC). No longer assessible.
                bce.contains_special(T2, rpartialspc, partial_size);

                branch_offset = Some((T2, bce.data.len()));
                rpartial = rpartialval;
            }

            if let SignalBounds::Variable {
                offset: bounds_offset,
                ..
            } = bounds
                && bounds_offset.mode().is_four_value()
            {
                let bounds_offset_size =
                    SixBitSize::from_vector_size(gl.vars.size(*bounds_offset)).unwrap();
                let (rbounds_offsetspc, rbounds_offsetval) = rbounds_offset.to_spc_and_val();

                // TempReg: Destructs ELEM_OFFSET (SPC). No longer assessible.
                bce.contains_special(T4, rbounds_offsetspc, bounds_offset_size);

                if let Some((rcond, _)) = branch_offset {
                    bce.or(T4, T4, rcond);
                }
                branch_offset = Some((T4, bce.data.len()));

                // Make space for the RD.
                rbounds_offset = if rbounds_offsetval == T5 {
                    match partial.mode() {
                        M::TwoValue => {
                            bce.copy(T3, rbounds_offsetval);
                            T3
                        }
                        M::FourValue => {
                            bce.copy(T2, rbounds_offsetval);
                            T2
                        }
                    }
                } else {
                    rbounds_offsetval
                };
            }

            let dslot = assignment[dst];
            let rd = to_reg(bce, *dst, &gl.vars, dslot, stack_offsets, T5, true);

            // @NOTE: The placeholder for the branch is only emitted here, after the RD and the
            // bounds have been loaded, so this is where the branch is patched in.
            let branch_offset = branch_offset.map(|(rcond, _)| {
                let offset = bce.data.len();
                bce.panic();
                (rcond, offset)
            });

            const LOWER_BOUND_SCRATCH: Reg = T4;
            if let SignalBounds::Variable { .. } = bounds {
                load_lower_bound(bce, LOWER_BOUND_SCRATCH, rbounds_offset);
            }

            // The `rd` may clobber the `rpartial`, but we still need the `rpartial` if we have
            // watchers. The wake checks also use `T2` as scratch, which is the backup register
            // of `rpartial`. `T3` is free here: `rbounds_offset` has been consumed above.
            if watchers.is_some() && (rd == rpartial || rpartial == T2) {
                bce.copy(T3, rpartial);
                rpartial = T3;
            }

            if let Some(watcher_range) = watch_map.map().get(signal) {
                let watchers = watch_map.watchers();
                let mut range_offset = 0;
                for slice in vogls_utils::IterSliceContinguous::new(
                    &watchers[watcher_range.clone()],
                    |(c, _)| c,
                ) {
                    let start = watch_layout.signal_start(io_signals[signal]) + range_offset as u64;
                    let end = start + slice.len() as u64;
                    range_offset += slice.len();

                    let (condition, _) = slice[0];

                    match condition.edge {
                        WatchEdge::Any { bit_length: _ } => continue,
                        WatchEdge::Posedge => match src.mode() {
                            M::TwoValue => bce.tv_poke_posedge_rel(
                                rs,
                                rpartial,
                                signal_addr,
                                condition.offset,
                                signal_size,
                                src_size,
                                start,
                                end,
                            ),
                            M::FourValue => bce.fv_poke_posedge_rel(
                                rs,
                                rpartial,
                                signal_addr,
                                condition.offset,
                                signal_size,
                                src_size,
                                start,
                                end,
                            ),
                        },
                        WatchEdge::Negedge => match src.mode() {
                            M::TwoValue => bce.tv_poke_negedge_rel(
                                rs,
                                rpartial,
                                signal_addr,
                                condition.offset,
                                signal_size,
                                src_size,
                                start,
                                end,
                            ),
                            M::FourValue => bce.fv_poke_negedge_rel(
                                rs,
                                rpartial,
                                signal_addr,
                                condition.offset,
                                signal_size,
                                src_size,
                                start,
                                end,
                            ),
                        },
                    }
                }
            }

            match (src.mode(), SixBitSize::from_vector_size(src_size), bounds) {
                (M::TwoValue, None, bounds) => {
                    let bound_width = match bounds {
                        SignalBounds::Constant(bounds) => {
                            bce.load_u64(LOWER_BOUND_SCRATCH, bounds.lsb() as u64);
                            bounds.width()
                        }
                        SignalBounds::Variable {
                            offset: _,
                            bit_length,
                        } => *bit_length,
                    };
                    bce.tv_set_heaprel(
                        Some(rd),
                        rs,
                        rpartial,
                        InlineAddrOffset::ZERO,
                        LOWER_BOUND_SCRATCH,
                        bound_width,
                        base_addr,
                        src_size,
                        base_size,
                    );
                }
                (M::FourValue, None, bounds) => {
                    let bound_width = match bounds {
                        SignalBounds::Constant(bounds) => {
                            bce.load_u64(LOWER_BOUND_SCRATCH, bounds.lsb() as u64);
                            bounds.width()
                        }
                        SignalBounds::Variable {
                            offset: _,
                            bit_length,
                        } => *bit_length,
                    };
                    bce.fv_set_heaprel(
                        Some(rd),
                        rs,
                        rpartial,
                        InlineAddrOffset::ZERO,
                        LOWER_BOUND_SCRATCH,
                        bound_width,
                        base_addr,
                        src_size,
                        signal_size,
                    );
                }
                (M::TwoValue, Some(size), SignalBounds::Constant(bounds)) => {
                    bce.tv_setrel(
                        Some(rd),
                        rs,
                        rpartial,
                        signal_addr,
                        bounds.lsb()..=bounds.msb(),
                        size,
                    );
                }
                (M::FourValue, Some(size), SignalBounds::Constant(bounds)) => {
                    bce.fv_setrel(
                        Some(rd),
                        rs,
                        rpartial,
                        base_addr,
                        bounds.lsb()..=bounds.msb(),
                        size,
                        signal_size,
                    );
                }
                (
                    M::TwoValue,
                    Some(size),
                    SignalBounds::Variable {
                        offset: _,
                        bit_length,
                    },
                ) => {
                    bce.tv_setrel_varbounds(
                        Some(rd),
                        rs,
                        rpartial,
                        signal_addr,
                        LOWER_BOUND_SCRATCH,
                        *bit_length,
                        size,
                    );
                }
                (
                    M::FourValue,
                    Some(size),
                    SignalBounds::Variable {
                        offset: _,
                        bit_length,
                    },
                ) => {
                    bce.fv_setrel_varbounds(
                        Some(rd),
                        rs,
                        rpartial,
                        base_addr,
                        LOWER_BOUND_SCRATCH,
                        *bit_length,
                        size,
                        signal_size,
                    );
                }
            }

            let rt_signal = io_signals[signal];
            let lupdt_index = lupdt_indexes.get(&rt_signal).copied();
            let plugin_rt_index = (options.has_plugins
                && gl.signals[*signal].flags.contains(SignalFlags::EXT_PROBE))
            .then_some(rt_signal);

            const SCRATCH1: Reg = T0;
            const SCRATCH2: Reg = T2;
            let mask_any = match SixBitSize::from_vector_size(src_size) {
                None => {
                    bce.heap_tv_reduce_or(SCRATCH1, rd, src_size);
                    SCRATCH1
                }
                Some(_) => rd,
            };

            if let Some(index) = lupdt_index {
                bce.set_lupdt(mask_any, index);
            }
            if let Some(rt_signal) = plugin_rt_index {
                bce.push_transaction(mask_any, rt_signal);
            }
            if let Some(watcher_range) = watchers {
                let watchers = watch_map.watchers();
                let mut range_offset = 0;
                for slice in vogls_utils::IterSliceContinguous::new(
                    &watchers[watcher_range.clone()],
                    |(c, _)| c,
                ) {
                    let start = watch_layout.signal_start(io_signals[signal]) + range_offset as u64;
                    let end = start + slice.len() as u64;
                    range_offset += slice.len();

                    let (condition, _) = slice[0];
                    if condition.edge.is_directed() {
                        continue;
                    }

                    match SixBitSize::from_vector_size(src_size) {
                        _ if condition.offset == 0 && signal_size == condition.bit_length() => {
                            bce.wake(mask_any, 0, SixBitSize::N64, start, end)
                        }
                        Some(_) => {
                            bce.shift_reduce_or(
                                SCRATCH2,
                                rd,
                                rpartial,
                                condition.slice().to_range_inclusive(),
                            );
                            bce.wake(SCRATCH2, 0, SixBitSize::N64, start, end);
                        }
                        None => {
                            bce.heap_shift_reduce_or_rel(
                                SCRATCH2,
                                rd,
                                rpartial,
                                src_size,
                                condition.slice().to_range_inclusive(),
                            );
                            bce.wake(SCRATCH2, 0, SixBitSize::N64, start, end);
                        }
                    }
                }
            }

            if let Some((rcond, branch_offset)) = branch_offset {
                // A drive to an offset containing X or Z is ignored, so nothing is updated.
                let jump_offset = bce.data.len();
                bce.panic();

                bce.data[branch_offset] = BranchTrue {
                    rcond,
                    imm: SignedImmediate::new((bce.data.len() - branch_offset) as i64 - 1).unwrap(),
                }
                .encode();

                match SixBitSize::from_vector_size(src_size) {
                    None => bce.tv_heap_fill(rd, false, src_size),
                    Some(_) => bce.xor(rd, rd, rd),
                }

                bce.data[jump_offset] =
                    Jump(SignedImmediate::new((bce.data.len() - jump_offset) as i64 - 1).unwrap())
                        .encode();
            }

            store_back(bce, &gl.vars, stack_offsets, *dst, dslot, rd, T0);
        }
        I::BlockArg(..) => {
            // These are copied into by the predecessors, see `insert_bb_arg_copies`.
        }
    }
}

#[derive(Clone, Copy)]
enum SelectOperand<'a> {
    Var(VariableKey),
    Imm(&'a Bits),
}

#[derive(Clone, Copy)]
enum PlacedSelectOperand<'a> {
    Var(VariableKey),
    RegImm(&'a Bits),
    HeapImm(u64),
}

impl<'a> PlacedSelectOperand<'a> {
    fn place(op: SelectOperand<'a>, mode: LogicMode, heap_builder: &mut HeapBuilder) -> Self {
        match op {
            SelectOperand::Var(var) => Self::Var(var),
            SelectOperand::Imm(bits) if bits.size() <= VSIZE_64 => Self::RegImm(bits),
            SelectOperand::Imm(bits) => {
                let imm = heap_builder.claim_constant(mode, bits.clone());
                Self::HeapImm(imm.offset.bit_offset as u64)
            }
        }
    }

    fn to_reg(
        self,
        bce: &mut BytecodeEncoder,
        gl: &GlobalContext,
        assignment: &VgHashMap<VariableKey, Slot>,
        stack_offsets: &StackOffsets,
        mode: LogicMode,
        backup: Reg,
    ) -> Reg {
        match self {
            Self::Var(var) => to_reg(
                bce,
                var,
                &gl.vars,
                assignment[&var],
                stack_offsets,
                backup,
                false,
            ),
            Self::RegImm(bits) => {
                bce.load_bits_into_register(backup, mode, bits);
                backup
            }
            Self::HeapImm(addr) => {
                bce.load_u64(backup, addr);
                backup
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn lower_select(
    gl: &GlobalContext,
    bce: &mut BytecodeEncoder,
    assignment: &VgHashMap<VariableKey, Slot>,
    heap_builder: &mut HeapBuilder,
    stack_offsets: &StackOffsets,
    dst: VariableKey,
    cond: VariableKey,
    truthy: SelectOperand,
    falsy: SelectOperand,
    kind: SelectMerge,
) {
    let size = gl.vars.size(dst);
    let mode = dst.mode();
    let truthy = PlacedSelectOperand::place(truthy, mode, heap_builder);
    let falsy = PlacedSelectOperand::place(falsy, mode, heap_builder);

    let dslot = assignment[&dst];
    let rd = to_reg(bce, dst, &gl.vars, dslot, stack_offsets, T0, true);
    let rcond = to_reg(
        bce,
        cond,
        &gl.vars,
        assignment[&cond],
        stack_offsets,
        T2,
        false,
    );

    if SixBitSize::from_vector_size(size).is_some() {
        // Temporary Register Allocation:
        // T0:    RD / FALSY  (VAL / SPC)
        // T1:    RD / FALSY  (VAL)
        // T2:    COND        (VAL / SPC)
        // T3:    COND        (VAL)
        // T4:    TRUTHY      (VAL / SPC)
        // T5:    TRUTHY      (VAL)
        //
        // A select reads all of its operands before it writes `rd`, so `rd` may alias any
        // of them, and falsy can share the temporaries of `rd`.
        let rtruthy = truthy.to_reg(bce, gl, assignment, stack_offsets, mode, T4);
        let rfalsy = falsy.to_reg(bce, gl, assignment, stack_offsets, mode, T0);

        match (cond.mode(), kind, mode) {
            (LogicMode::TwoValue, _, LogicMode::TwoValue) => {
                bce.tv_select(rd, rcond, rtruthy, rfalsy);
            }
            (LogicMode::TwoValue, _, LogicMode::FourValue) => {
                bce.fv_select(rd, rcond, rtruthy, rfalsy);
            }
            (LogicMode::FourValue, SelectMerge::Merge, LogicMode::FourValue) => {
                bce.fv_select_merge(rd, rcond, rtruthy, rfalsy);
            }
            (LogicMode::FourValue, SelectMerge::Merge, LogicMode::TwoValue) => {
                unreachable!("A select that merges on x or z has a four-valued result")
            }
            (LogicMode::FourValue, SelectMerge::FalseOnSpecial, mode) => {
                let (rcondspc, rcondval) = rcond.to_spc_and_val();
                bce.and(T2, rcondspc, rcondval);
                match mode {
                    LogicMode::TwoValue => bce.tv_select(rd, T2, rtruthy, rfalsy),
                    LogicMode::FourValue => bce.fv_select(rd, T2, rtruthy, rfalsy),
                }
            }
        }
    } else {
        // Temporary Register Allocation:
        // T0:    RD     (ADDR)
        // T2:    COND   (VAL / SPC)
        // T3:    COND   (VAL)
        // T4:    TRUTHY / FALSY (ADDR)
        let mut rcond = rcond;
        let mut jump_offset = None;
        match (cond.mode(), kind) {
            (LogicMode::TwoValue, _) => {}
            (LogicMode::FourValue, SelectMerge::Merge) => {
                bce.contains_special(T4, rcond, SixBitSize::N1);

                let branch_offset = bce.data.len();
                bce.panic();

                let rfalsy = falsy.to_reg(bce, gl, assignment, stack_offsets, mode, T2);
                let rtruthy = truthy.to_reg(bce, gl, assignment, stack_offsets, mode, T4);
                bce.heap_merge(rd, rtruthy, rfalsy, size);

                jump_offset = Some(bce.data.len());
                bce.panic();

                let offset = bce.data.len() - branch_offset - 1;
                let offset = SignedImmediate::new_from_u64(offset as u64).unwrap();
                bce.data[branch_offset] = BranchFalse {
                    rcond: T4,
                    imm: offset,
                }
                .encode();

                bce.fv_ceqi(T2, rcond, SignedImmediate::MINUS_ONE, SixBitSize::N1);
                rcond = T2;
            }
            (LogicMode::FourValue, SelectMerge::FalseOnSpecial) => {
                let (rcondspc, rcondval) = rcond.to_spc_and_val();
                bce.and(T2, rcondspc, rcondval);
                rcond = T2;
            }
        }

        let rfalsy = falsy.to_reg(bce, gl, assignment, stack_offsets, mode, T4);
        match mode {
            LogicMode::TwoValue => bce.heap_tv_cnmov(rd, rcond, rfalsy, size),
            LogicMode::FourValue => bce.heap_fv_cnmov(rd, rcond, rfalsy, size),
        }

        let rtruthy = truthy.to_reg(bce, gl, assignment, stack_offsets, mode, T4);
        match mode {
            LogicMode::TwoValue => bce.heap_tv_cmov(rd, rcond, rtruthy, size),
            LogicMode::FourValue => bce.heap_fv_cmov(rd, rcond, rtruthy, size),
        }

        if let Some(jump_offset) = jump_offset {
            let offset = bce.data.len() - jump_offset - 1;
            let offset = SignedImmediate::new_from_u64(offset as u64).unwrap();
            bce.data[jump_offset] = Jump(offset).encode();
        }
    }

    store_back(bce, &gl.vars, stack_offsets, dst, dslot, rd, T2);
}

fn masked_signed_immediate<const N: usize>(
    value: u64,
    size: SixBitSize,
) -> Option<SignedImmediate<N>> {
    let shift = 64 - size as u32;
    let sign_extended = ((value << shift) as i64) >> shift;
    SignedImmediate::new(sign_extended)
}

#[allow(clippy::too_many_arguments)]
fn lower_select_imm_inline(
    gl: &GlobalContext,
    bce: &mut BytecodeEncoder,
    assignment: &VgHashMap<VariableKey, Slot>,
    stack_offsets: &StackOffsets,
    dst: VariableKey,
    cond: VariableKey,
    src: VariableKey,
    imm: &Bits,
    arm: SelectImmArm,
    kind: SelectMerge,
) -> bool {
    let Some(size) = SixBitSize::from_vector_size(gl.vars.size(dst)) else {
        return false;
    };
    if cond.mode().is_four_value() && kind == SelectMerge::Merge {
        return false;
    }

    let (imm_spc, imm_val) = match imm.as_data_ref() {
        BitsDataRef::InlineTv(val) => (size.mask(u64::MAX), val),
        BitsDataRef::InlineFv(spc, val) => (spc, val),
        BitsDataRef::SeparateFv(items) => (items[0], items[1]),
        BitsDataRef::SeparateTv(items) => (size.mask(u64::MAX), items[0]),
    };

    enum InlineImm {
        Tv(SignedImmediate<6>),
        Fv(SignedImmediate<3>, SignedImmediate<3>),
    }
    let imm = match dst.mode() {
        LogicMode::TwoValue => {
            let Some(imm6) = masked_signed_immediate::<6>(imm_val, size) else {
                return false;
            };
            InlineImm::Tv(imm6)
        }
        LogicMode::FourValue => {
            let (Some(spc_imm3), Some(val_imm3)) = (
                masked_signed_immediate::<3>(imm_spc, size),
                masked_signed_immediate::<3>(imm_val, size),
            ) else {
                return false;
            };
            InlineImm::Fv(spc_imm3, val_imm3)
        }
    };

    // Temporary Register Allocation:
    // T0:    RD   (VAL / SPC)
    // T1:    RD   (VAL)
    // T2:    COND (VAL / SPC)
    // T3:    COND (VAL)
    // T4:    SRC  (VAL / SPC)
    // T5:    SRC  (VAL)
    let dslot = assignment[&dst];
    let rd = to_reg(bce, dst, &gl.vars, dslot, stack_offsets, T0, true);
    let mut rcond = to_reg(
        bce,
        cond,
        &gl.vars,
        assignment[&cond],
        stack_offsets,
        T2,
        false,
    );
    let rsrc = to_reg(
        bce,
        src,
        &gl.vars,
        assignment[&src],
        stack_offsets,
        T4,
        false,
    );

    if cond.mode().is_four_value() {
        // A `x` or `z` condition is falsy.
        let (rcondspc, rcondval) = rcond.to_spc_and_val();
        bce.and(T2, rcondspc, rcondval);
        rcond = T2;
    }

    // The `selecti.true` variants select `src` when the condition is true, so they take the
    // immediate in the falsy arm.
    match (imm, arm) {
        (InlineImm::Tv(imm6), SelectImmArm::Falsy) => {
            bce.tv_selecti_true(rd, rcond, rsrc, imm6, size)
        }
        (InlineImm::Tv(imm6), SelectImmArm::Truthy) => {
            bce.tv_selecti_false(rd, rcond, rsrc, imm6, size)
        }
        (InlineImm::Fv(spc, val), SelectImmArm::Falsy) => {
            bce.fv_selecti_true(rd, rcond, rsrc, spc, val, size)
        }
        (InlineImm::Fv(spc, val), SelectImmArm::Truthy) => {
            bce.fv_selecti_false(rd, rcond, rsrc, spc, val, size)
        }
    }

    store_back(bce, &gl.vars, stack_offsets, dst, dslot, rd, T2);
    true
}

fn to_reg(
    bytecode: &mut BytecodeEncoder,
    var: VariableKey,
    vars: &VariableMap,
    slot: Slot,
    stack_offsets: &StackOffsets,
    backup: Reg,
    is_dst: bool,
) -> Reg {
    match slot {
        Slot::Heap(offset) => {
            bytecode.load_u64(backup, offset);
            backup
        }
        Slot::Constant(bits) => {
            let size = SixBitSize::from_vector_size(vars.size(var))
                .expect("a constant slot fits a register");

            let (spc, val) = bits.into_planes(size);
            match var.mode() {
                LogicMode::TwoValue => bytecode.load_u64(backup, val),
                LogicMode::FourValue => bytecode.load_fv(backup, spc, val),
            }
            backup
        }
        Slot::Stack(kind, offset) => {
            let size = vars.size(var);
            if !is_dst || size > VSIZE_64 {
                let kind_offset = match kind {
                    HeapAlignment::B1 => 0,
                    HeapAlignment::B2 => stack_offsets.b2,
                    HeapAlignment::B4 => stack_offsets.b4,
                    HeapAlignment::B8 => stack_offsets.b8,
                    HeapAlignment::B16 => stack_offsets.b16,
                    HeapAlignment::B32 => stack_offsets.b32,
                    HeapAlignment::B64 => stack_offsets.b64,
                };
                let offset = kind_offset as u64 + offset as u64;
                match SignedImmediate::new_from_u64(offset) {
                    None => {
                        bytecode.load_u64(backup, offset);
                        bytecode.stack_offset_register(backup, kind, backup);
                    }
                    Some(offset) => bytecode.stack_offset(backup, kind, offset),
                }
            }

            if !is_dst && let Some(size) = SixBitSize::from_vector_size(size) {
                match var.mode() {
                    LogicMode::TwoValue => {
                        bytecode.tv_load_rel_aligned(backup, backup, InlineAddrOffset::ZERO, size)
                    }
                    LogicMode::FourValue => {
                        bytecode.fv_load_aligned(backup, backup, InlineAddrOffset::ZERO, size)
                    }
                }
            }
            backup
        }
        Slot::Register(reg) => Reg::new_masked(reg),
    }
}

fn signal_address(
    signal: SignalKey,
    signals: &[HeapRef],
    io_signals: &VgHashMap<SignalKey, RtSignalKey>,
) -> u64 {
    let signal = io_signals[&signal];
    let at = signals[signal.as_usize()];
    at.offset.bit_offset as u64
}

fn store_back(
    bytecode: &mut BytecodeEncoder,
    vars: &VariableMap,
    stack_offsets: &StackOffsets,
    var: VariableKey,
    slot: Slot,
    value: Reg,
    scratch: Reg,
) {
    match slot {
        Slot::Heap(..) | Slot::Constant(..) => unreachable!(),
        Slot::Stack(kind, offset) => {
            if let Some(size) = SixBitSize::from_vector_size(vars.size(var)) {
                let kind_offset = match kind {
                    HeapAlignment::B1 => 0,
                    HeapAlignment::B2 => stack_offsets.b2,
                    HeapAlignment::B4 => stack_offsets.b4,
                    HeapAlignment::B8 => stack_offsets.b8,
                    HeapAlignment::B16 => stack_offsets.b16,
                    HeapAlignment::B32 => stack_offsets.b32,
                    HeapAlignment::B64 => stack_offsets.b64,
                };
                let offset = kind_offset as u64 + offset as u64;
                match SignedImmediate::new_from_u64(offset) {
                    None => {
                        bytecode.load_u64(scratch, offset);
                        bytecode.stack_offset_register(scratch, kind, scratch);
                    }
                    Some(offset) => bytecode.stack_offset(scratch, kind, offset),
                }

                // @NOTE: This writes to the stack rather than to a signal, so no update mask is
                // needed and nothing has to be poked.
                match var.mode() {
                    LogicMode::TwoValue => {
                        bytecode.tv_setrel(None, value, scratch, 0, 0..=u32::MAX, size)
                    }
                    LogicMode::FourValue => bytecode.fv_setrel(
                        None,
                        value,
                        scratch,
                        0,
                        0..=u32::MAX,
                        size,
                        size.to_vector_size(),
                    ),
                }
            }
        }
        Slot::Register(rd) => {
            let rd = Reg::new_masked(rd);
            bytecode.copy(rd, value);
        }
    }
}

fn convert_intrinsic(
    gl: &GlobalContext,
    signals: &[HeapRef],
    io_signals: &VgHashMap<SignalKey, RtSignalKey>,
    op: &IntrinsicOp,
) -> super::IntrinsicOp {
    use super::IntrinsicOp as VO;
    use IntrinsicOp as O;
    match op {
        O::Time => VO::Time,
        O::Finish => VO::Finish,
        O::Random(kind) => VO::Random(*kind),
        O::Display(f) => VO::Display(f.clone()),
        O::Assert(f) => VO::Assert(f.clone()),
        O::VcdOpenFile(f) => VO::VcdOpenFile(f.clone()),
        O::VcdAppendModule(v) => {
            let (children, map) = vogls_vcd::VcdScope::lower(v, io_signals);
            VO::VcdAppendModule(Box::new((children, map)))
        }
        O::VcdPause => VO::VcdPause,
        O::VcdResume => VO::VcdResume,
        O::SetTimeFormat(fmt) => VO::SetTimeFormat(fmt.clone()),
        O::BlackBox => unreachable!(),
        O::TestPlusargs => VO::TestPlusargs,
        O::ReadMem(readmem) => VO::ReadMem(Box::new(super::ReadMem {
            signal: io_signals[&readmem.signal],
            offset: signal_address(readmem.signal, signals, io_signals),
            size: gl.signals[readmem.signal].size,
            mode: gl.signals[readmem.signal].mode,
            inner: readmem.as_ref().clone(),
        })),
    }
}

/// Load the lower bound `offset` into `rd`.
fn load_lower_bound(bce: &mut BytecodeEncoder, rd: Reg, offset: Reg) {
    if rd != offset {
        bce.copy(rd, offset);
    }
}
