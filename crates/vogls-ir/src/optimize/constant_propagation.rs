use slotmap::SlotMap;
use vogls_bits::Bits;
use vogls_bits::arithmetic::FvLogicValue;
use vogls_utils::{VgHashMap, VgHashSet};

use crate::orders::post_order_keys;
use crate::{
    BasicBlockKey, BasicBlockTerminator, BinaryImmOp, BinaryImmOpSimplification, BinaryOp,
    GlobalContext, Instruction, LogicMode, Offset, ProcessKey, ResizeOp, SCALAR_VSIZE,
    SelectImmArm, SelectMerge, ShiftImmOp, ShiftImmOpSimplification, Signal, SignalBounds,
    SignalKey, SignalSlice, Time, UnaryOp, VariableKey, VariableMap, slicex_signed,
};

pub fn constant_propagation(
    gl: &mut GlobalContext,
    process: ProcessKey,

    scratch_stack: &mut Vec<BasicBlockKey>,
    scratch_seen: &mut VgHashSet<BasicBlockKey>,
    scratch_mfr: &mut VgHashSet<BasicBlockKey>,

    // Map from Variable to Possibly constant bits.
    //
    // - not in map = "not yet seen"
    // - None = "seen, but not constant"
    // - Some(Bits) = "seen, constant"
    scratch_map: &mut VgHashMap<VariableKey, Option<Bits>>,
) {
    let mut post_order = Vec::new();
    let mut scratch_stack2 = Vec::new();
    let mut additional = Vec::new();
    let mut altered_cfg = false;
    let mut incoming = VgHashMap::<BasicBlockKey, Vec<Box<[VariableKey]>>>::default();

    scratch_mfr.clear();

    for tr in &gl.processes[process].regions {
        scratch_map.clear();

        post_order_keys(
            tr.entry(),
            &gl.bbs,
            scratch_seen,
            &mut scratch_stack2,
            &mut post_order,
        );
        post_order.reverse();

        scratch_mfr.extend(post_order.iter().copied());

        incoming.clear();
        for &bb_key in &post_order {
            gl.bbs[bb_key]
                .terminator
                .for_each_block_call(|target, args| {
                    if !args.is_empty() {
                        incoming.entry(target).or_default().push(args.into());
                    }
                });
        }

        for bb_key in post_order.drain(..) {
            let bb = &mut gl.bbs[bb_key];
            let bb_incoming = incoming.get(&bb_key).map_or(&[][..], Vec::as_slice);

            // @Performance: Do this in-place where possible.
            let mut output = Vec::with_capacity(bb.instrs.len());
            for i in bb.instrs.drain(..) {
                let result = constant_propagate_instruction(
                    &i,
                    &mut gl.vars,
                    &mut gl.signals,
                    scratch_map,
                    &mut additional,
                    bb_incoming,
                );
                if result.replace {
                    output.append(&mut additional);
                } else {
                    output.push(i);
                }
            }
            bb.instrs = output;

            use BasicBlockTerminator as T;
            match &bb.terminator {
                T::VariableWait(tr, var) => {
                    if let Some(Some(value)) = scratch_map.get(var) {
                        let tr = *tr;
                        if value.contains_special() {
                            bb.terminator = T::Wait(tr, Time(0));
                        } else {
                            let value = value.extract_exact_u64().unwrap();
                            bb.terminator = T::Wait(tr, Time(value));
                        }
                    }
                }
                T::Branch(var, truthy, truthy_args, falsy, falsy_args) => {
                    if let Some(Some(value)) = scratch_map.get(var) {
                        bb.terminator = if value.eq_one() {
                            T::Jump(*truthy, truthy_args.clone())
                        } else {
                            T::Jump(*falsy, falsy_args.clone())
                        };
                        altered_cfg = true;
                    }
                }
                T::Wait(..) | T::WaitRegion(..) | T::Watch(..) | T::Jump(..) | T::Halt => {}
            }
        }
    }

    if altered_cfg {
        let tr = gl.processes[process].regions[0];
        scratch_stack.push(tr.entry());
        scratch_mfr.remove(&tr.entry());

        while let Some(bb) = scratch_stack.pop() {
            gl.bbs[bb].terminator.for_each_temporal_bb(|next| {
                if scratch_mfr.remove(&next) {
                    scratch_stack.push(next);
                }
            });
        }

        let process = &mut gl.processes[process];
        if !scratch_mfr.is_empty() {
            assert!(!scratch_mfr.contains(&process.regions[0].entry()));

            for bb in scratch_mfr.iter() {
                gl.bbs.remove(*bb);
            }
            process
                .regions
                .retain(|tr| !scratch_mfr.contains(&tr.entry()));
        }
    }
}

struct PropagateResult {
    replace: bool,
}

fn constant_propagate_instruction(
    i: &Instruction,
    vars: &mut VariableMap,
    signals: &mut SlotMap<SignalKey, Signal>,
    scratch_map: &mut VgHashMap<VariableKey, Option<Bits>>,
    additional: &mut Vec<Instruction>,
    incoming: &[Box<[VariableKey]>],
) -> PropagateResult {
    use Instruction as I;

    // Skip the instruction if it is already handled.
    if scratch_map.contains_key(&i.get_destination_variable()) {
        return PropagateResult { replace: false };
    }

    macro_rules! get {
        ($var:expr) => {{
            let Some(value) = scratch_map.get($var) else {
                return PropagateResult { replace: false };
            };
            value
        }};
    }
    macro_rules! assign_constant {
        ($dst:expr, $constant:expr) => {{
            let constant: Bits = $constant;
            if cfg!(debug_assertions) && constant.contains_special() {
                assert_eq!($dst.mode(), LogicMode::FourValue);
            }
            scratch_map.insert($dst, Some(constant.clone()));
            additional.push(I::Constant($dst, constant));
            return PropagateResult { replace: true };
        }};

        ($i:expr, $dst:expr, $constant:expr) => {{
            let constant: Bits = $constant;
            if cfg!(debug_assertions) && constant.contains_special() {
                assert_eq!($dst.mode(), LogicMode::FourValue);
            }
            scratch_map.insert($dst, Some(constant.clone()));
            $i = I::Constant($dst, constant);
            return PropagateResult { replace: true };
        }};
    }

    macro_rules! not_constant {
        ($dst:expr) => {{
            scratch_map.insert($dst, None);
            return PropagateResult { replace: false };
        }};
    }

    match i {
        I::Constant(dst, bits) => {
            if cfg!(debug_assertions) && bits.contains_special() {
                assert_eq!(dst.mode(), LogicMode::FourValue);
            }
            _ = scratch_map.insert(*dst, Some(bits.clone()));
            PropagateResult { replace: false }
        }
        I::Unary(dst, op, src) => {
            let src_bits = get!(src);
            let dst = *dst;
            match src_bits {
                None => not_constant!(dst),
                Some(b) => assign_constant!(dst, op.evaluate(b)),
            }
        }
        I::Resize(dst, op, src) => {
            let src_bits = get!(src);
            let dst = *dst;
            match src_bits {
                None => not_constant!(dst),
                Some(b) => assign_constant!(dst, op.evaluate(b, vars.size(dst))),
            }
        }
        I::Binary(dst, op, lhs, rhs) => {
            let (dst, op, lhs, rhs) = (*dst, *op, *lhs, *rhs);
            let lhs_bits_entry = scratch_map.get(&lhs);
            let rhs_bits_entry = scratch_map.get(&rhs);
            let operands_are_complete = lhs_bits_entry.is_some() & rhs_bits_entry.is_some();
            let lhs_bits = lhs_bits_entry.and_then(|v| v.as_ref());
            let rhs_bits = rhs_bits_entry.and_then(|v| v.as_ref());

            macro_rules! simplify_div_mod_imm {
                ($dst:expr, $src:expr, $imm:expr, $op:ident, $constant_is_rhs:expr, $div_by_zero_equals_x:expr) => {{
                    let b: &Bits = $imm;
                    if b.contains_special() {
                        assign_constant!(dst, Bits::new_unknown(b.size()));
                    } else if $constant_is_rhs && b.eq_zero() {
                        if $div_by_zero_equals_x {
                            assign_constant!(dst, Bits::new_unknown(b.size()));
                        } else {
                            assign_constant!(dst, Bits::new_zeroed(b.size()));
                        }
                    }

                    if $constant_is_rhs
                        && $div_by_zero_equals_x
                        && lhs.mode() == LogicMode::TwoValue
                    {
                        let tgt = vars.insert(LogicMode::TwoValue, b.size());
                        additional.push(BI(tgt, IO::$op, lhs, b.clone()));
                        additional.push(I::Unary(dst, UnaryOp::TvToFv, tgt));
                    } else {
                        additional.push(BI(
                            dst,
                            IO::$op,
                            if $constant_is_rhs { lhs } else { rhs },
                            b.clone(),
                        ));
                    }
                }};
            }

            use BinaryImmOp as IO;
            use BinaryOp as O;
            use I::BinaryImm as BI;
            use I::ShiftImm as SI;
            use ShiftImmOp as SO;
            match (op, lhs_bits, rhs_bits) {
                (_, Some(l), Some(r)) => {
                    let value = op.evaluate(l, r, vars.size(dst));
                    assign_constant!(dst, value);
                }
                (_, None, None) => {}

                (O::And, Some(b), _) => additional.push(BI(dst, IO::And, rhs, b.clone())),
                (O::And, _, Some(b)) => additional.push(BI(dst, IO::And, lhs, b.clone())),
                (O::Or, Some(b), _) => additional.push(BI(dst, IO::Or, rhs, b.clone())),
                (O::Or, _, Some(b)) => additional.push(BI(dst, IO::Or, lhs, b.clone())),
                (O::Xor, Some(b), _) => additional.push(BI(dst, IO::Xor, rhs, b.clone())),
                (O::Xor, _, Some(b)) => additional.push(BI(dst, IO::Xor, lhs, b.clone())),

                (O::AndNot, Some(_), _) => {}
                (O::AndNot, _, Some(b)) => additional.push(BI(dst, IO::And, lhs, b.bitwise_not())),
                (O::OrNot, Some(_), _) => {}
                (O::OrNot, _, Some(b)) => additional.push(BI(dst, IO::Or, lhs, b.bitwise_not())),
                (O::Xnor, Some(b), _) => additional.push(BI(dst, IO::Xor, rhs, b.bitwise_not())),
                (O::Xnor, _, Some(b)) => additional.push(BI(dst, IO::Xor, lhs, b.bitwise_not())),

                (O::Add, Some(b), _) => additional.push(BI(dst, IO::Add, rhs, b.clone())),
                (O::Add, _, Some(b)) => additional.push(BI(dst, IO::Add, lhs, b.clone())),
                (O::Sub, Some(b), _) => additional.push(BI(dst, IO::RevSub, rhs, b.clone())),
                (O::Sub, _, Some(b)) => additional.push(BI(dst, IO::Sub, lhs, b.clone())),
                (O::Multiply, Some(b), _) => additional.push(BI(dst, IO::Multiply, rhs, b.clone())),
                (O::Multiply, _, Some(b)) => additional.push(BI(dst, IO::Multiply, lhs, b.clone())),
                (O::Power, Some(b), _) => additional.push(BI(dst, IO::RevPower, rhs, b.clone())),
                (O::Power, _, Some(b)) => additional.push(BI(dst, IO::Power, lhs, b.clone())),
                (O::DivideX, Some(b), _) => {
                    simplify_div_mod_imm!(dst, rhs, b, RevDivideX, false, true)
                }
                (O::DivideX, _, Some(b)) => simplify_div_mod_imm!(dst, lhs, b, Divide, true, true),
                (O::Divide0, Some(b), _) => {
                    simplify_div_mod_imm!(dst, rhs, b, RevDivide0, false, false)
                }
                (O::Divide0, _, Some(b)) => simplify_div_mod_imm!(dst, lhs, b, Divide, true, true),
                (O::ModulusX, Some(b), _) => {
                    simplify_div_mod_imm!(dst, rhs, b, RevModulusX, false, false)
                }
                (O::ModulusX, _, Some(b)) => {
                    simplify_div_mod_imm!(dst, lhs, b, Modulus, true, true)
                }
                (O::Modulus0, Some(b), _) => {
                    simplify_div_mod_imm!(dst, rhs, b, RevModulus0, false, false)
                }
                (O::Modulus0, _, Some(b)) => {
                    simplify_div_mod_imm!(dst, lhs, b, Modulus, true, true)
                }

                (O::UnsignedLessEqual, Some(b), _) => {
                    additional.push(BI(dst, IO::UnsignedGreaterEqual, rhs, b.clone()))
                }
                (O::UnsignedLessEqual, _, Some(b)) => {
                    additional.push(BI(dst, IO::UnsignedLessEqual, lhs, b.clone()))
                }

                (O::LogicalShiftLeft, Some(_), _) => {}
                (O::LogicalShiftLeft, _, Some(b)) => match b.extract_exact_u32() {
                    None => {
                        let value = Bits::new_unknown(vars.size(dst));
                        assign_constant!(dst, value);
                    }
                    Some(offset) => additional.push(SI(dst, SO::LogicalShiftLeft, lhs, offset)),
                },
                (O::LogicalShiftRight, Some(_), _) => {}
                (O::LogicalShiftRight, _, Some(b)) => match b.extract_exact_u32() {
                    None => {
                        let value = Bits::new_unknown(vars.size(dst));
                        assign_constant!(dst, value);
                    }
                    Some(offset) => additional.push(SI(dst, SO::LogicalShiftRight, lhs, offset)),
                },
                (O::ArithmeticShiftRight, Some(_), _) => {}
                (O::ArithmeticShiftRight, _, Some(b)) => match b.extract_exact_u32() {
                    None => {
                        let value = Bits::new_unknown(vars.size(dst));
                        assign_constant!(dst, value);
                    }
                    Some(offset) => additional.push(SI(dst, SO::ArithmeticShiftRight, lhs, offset)),
                },

                (O::Concat, Some(b), _) => additional.push(BI(dst, IO::ConcatLeft, rhs, b.clone())),
                (O::Concat, _, Some(b)) => {
                    additional.push(BI(dst, IO::ConcatRight, lhs, b.clone()))
                }

                (O::CopyX, Some(_), _) => {}
                (O::CopyX, _, Some(_)) => {}
                (O::CopyZ, Some(_), _) => {}
                (O::CopyZ, _, Some(_)) => {}
                (O::ResolveWire, Some(_), _) => {}
                (O::ResolveWire, _, Some(_)) => {}
                (O::ResolveWand, Some(_), _) => {}
                (O::ResolveWand, _, Some(_)) => {}
                (O::ResolveWor, Some(_), _) => {}
                (O::ResolveWor, _, Some(_)) => {}

                (O::Min, Some(b), _) => additional.push(BI(dst, IO::Min, rhs, b.clone())),
                (O::Min, _, Some(b)) => additional.push(BI(dst, IO::Min, lhs, b.clone())),
                (O::Max, Some(b), _) => additional.push(BI(dst, IO::Max, rhs, b.clone())),
                (O::Max, _, Some(b)) => additional.push(BI(dst, IO::Max, lhs, b.clone())),

                (O::CaseEquality, Some(b), _) => {
                    additional.push(BI(dst, IO::CaseEquality, rhs, b.clone()))
                }
                (O::CaseEquality, _, Some(b)) => {
                    additional.push(BI(dst, IO::CaseEquality, lhs, b.clone()))
                }

                (O::Negedge, Some(_), _) => {}
                (O::Negedge, _, Some(_)) => {}

                (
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
                    | O::RealHypot,
                    _,
                    _,
                ) => {}
            };

            // If we managed to convert it to a immediate based operation, we should try to
            // simplify further.
            let i = additional.first_mut();
            if let Some(i) = i {
                match i {
                    I::BinaryImm(dst, op, src, imm) => {
                        let (dst, op, src) = (*dst, *op, *src);
                        use BinaryImmOpSimplification as S;
                        match op.simplify(dst, src, imm) {
                            S::Keep => *i = BI(dst, op, src, imm.clone()),
                            S::Source => *i = I::copy(vars, dst, src),
                            S::Immediate => assign_constant!(*i, dst, imm.clone()),
                            S::Constant(value) => assign_constant!(*i, dst, value),
                            S::Instruction(instr) => *i = instr,
                        }
                    }
                    I::ShiftImm(dst, op, src, amount) => {
                        let (dst, src) = (*dst, *src);
                        use ShiftImmOpSimplification as S;
                        match op.simplify(vars.size(dst), *amount) {
                            S::Keep => {}
                            S::Source => *i = I::copy(vars, dst, src),
                            S::Constant(value) => assign_constant!(*i, dst, value),
                        }
                    }
                    _ => {}
                }
            }

            if operands_are_complete && additional.is_empty() {
                not_constant!(dst);
            }

            if operands_are_complete {
                scratch_map.insert(dst, None);
            }

            PropagateResult {
                replace: !additional.is_empty(),
            }
        }
        I::BinaryImm(dst, op, src, imm) => {
            let src_bits = get!(src);
            let dst = *dst;
            match src_bits.as_ref() {
                None => not_constant!(dst),
                Some(b) => assign_constant!(dst, op.evaluate(b, imm)),
            }
        }
        I::Slice(dst, src, offset) => {
            let (dst, src, offset) = (*dst, *src, *offset);
            let src_bits_entry = scratch_map.get(&src);
            let offset_bits_entry = scratch_map.get(&offset);
            let operands_are_complete = src_bits_entry.is_some() & offset_bits_entry.is_some();
            let src_bits = src_bits_entry.and_then(|b| b.as_ref());
            let offset_bits = offset_bits_entry.and_then(|b| b.as_ref());

            match (src_bits, offset_bits) {
                (Some(l), Some(r)) => {
                    let dst_size = vars.size(dst);
                    let value = match r.extract_exact_i32() {
                        None => Bits::new_unknown(dst_size),
                        Some(offset) => slicex_signed(l, offset, dst_size),
                    };
                    assign_constant!(dst, value);
                }
                (Some(l), None) if l.count_unknown() == l.size().get() => {
                    let dst_size = vars.size(dst);
                    let value = Bits::new_unknown(dst_size);
                    assign_constant!(dst, value);
                }
                (None, Some(offset)) => {
                    let dst_size = vars.size(dst);
                    let Some(offset) = offset.extract_exact_u32() else {
                        let value = Bits::new_unknown(dst_size);
                        assign_constant!(dst, value);
                    };

                    // @NOTE: The offset is a signed 32-bit integer. A negative offset is a huge
                    // `u32`, so it is never folded here.
                    let src_size = vars.size(src);
                    if offset <= src_size.get() - dst_size.get() {
                        fn maybe_cast_mode(
                            dst: VariableKey,
                            src: VariableKey,
                            vars: &mut VariableMap,
                            additional: &mut Vec<Instruction>,
                            mut f: impl FnMut(VariableKey) -> Instruction,
                        ) {
                            if dst.mode() != src.mode() {
                                let dst_size = vars.size(dst);
                                let tgt = vars.insert(src.mode(), dst_size);
                                additional.push(f(tgt));
                                additional.push(I::copy(vars, dst, tgt));
                            } else {
                                additional.push(f(dst));
                            }
                        }

                        if dst_size == src_size {
                            if offset == 0 {
                                additional.push(I::copy(vars, dst, src));
                            } else {
                                maybe_cast_mode(dst, src, vars, additional, |dst| {
                                    I::ShiftImm(dst, ShiftImmOp::LogicalShiftRight, src, offset)
                                });
                            }
                        } else if offset >= src_size.get() {
                            assign_constant!(dst, Bits::new_zeroed(dst_size))
                        } else if offset == 0 {
                            maybe_cast_mode(dst, src, vars, additional, |dst| {
                                I::Resize(dst, ResizeOp::Truncate, src)
                            });
                        } else {
                            maybe_cast_mode(dst, src, vars, additional, |dst| {
                                I::SliceImm(dst, src, offset)
                            });
                        }
                    }
                }

                (None, None) | (Some(_), None) => {}
            };

            if operands_are_complete && additional.is_empty() {
                not_constant!(dst);
            }

            if operands_are_complete {
                scratch_map.insert(dst, None);
            }

            PropagateResult {
                replace: !additional.is_empty(),
            }
        }
        I::SliceImm(dst, src, amount) => {
            let src_bits = get!(src);
            let (dst, amount) = (*dst, *amount);
            match src_bits.as_ref() {
                None => not_constant!(dst),
                Some(b) => {
                    assign_constant!(dst, b.slicez(amount, vars.size(dst)));
                }
            }
        }
        I::ShiftImm(dst, op, src, amount) => {
            let src_bits = get!(src);
            let (dst, amount) = (*dst, *amount);
            match src_bits.as_ref() {
                None => not_constant!(dst),
                Some(b) => assign_constant!(dst, op.evaluate(b, amount)),
            }
        }
        I::Select(dst, cond, truthy, falsy, kind) => {
            let cond_bits_entry = scratch_map.get(cond);
            let truthy_bits_entry = scratch_map.get(truthy);
            let falsy_bits_entry = scratch_map.get(falsy);

            let (dst, truthy, falsy) = (*dst, *truthy, *falsy);

            if let Some(Some(cond)) = cond_bits_entry {
                let (src, bits) = if cond.eq_one() {
                    (truthy, truthy_bits_entry)
                } else if cond.eq_zero() || matches!(kind, SelectMerge::FalseOnSpecial) {
                    (falsy, falsy_bits_entry)
                } else {
                    return PropagateResult { replace: false };
                };

                match bits {
                    Some(Some(bits)) => assign_constant!(dst, bits.clone()),
                    _ => {
                        additional.push(I::copy(vars, dst, src));
                        return PropagateResult { replace: true };
                    }
                }
            }

            // @TODO: This limitation can be lifted by emitting some conversion instructions.
            if cond.mode().is_two_value() && *kind == SelectMerge::FalseOnSpecial {
                match (truthy_bits_entry, falsy_bits_entry) {
                    (Some(Some(t)), Some(Some(f))) if t == f => assign_constant!(dst, t.clone()),
                    (Some(Some(t)), Some(Some(f))) if t.size() == SCALAR_VSIZE => {
                        use FvLogicValue as L;
                        match (t.select_value(0), f.select_value(0)) {
                            (L::L1, L::L0) => {
                                additional.push(I::copy(vars, dst, *cond));
                                return PropagateResult { replace: true };
                            }
                            (L::L0, L::L1) => {
                                additional.push(I::Unary(dst, UnaryOp::Not, *cond));
                                return PropagateResult { replace: true };
                            }
                            _ => {}
                        }
                    }
                    (Some(Some(t)), _)
                        if t.size() == SCALAR_VSIZE && falsy.mode().is_two_value() =>
                    {
                        use FvLogicValue as L;
                        match t.select_value(0) {
                            // select %c, 0, %f  ->   andnot %f, %c
                            L::L0 => {
                                additional.push(I::Binary(dst, BinaryOp::AndNot, falsy, *cond));
                                return PropagateResult { replace: true };
                            }
                            // select %c, 1, %f  ->   or %f, %c
                            L::L1 => {
                                additional.push(I::Binary(dst, BinaryOp::Or, falsy, *cond));
                                return PropagateResult { replace: true };
                            }
                            _ => {}
                        }
                    }
                    (_, Some(Some(f)))
                        if f.size() == SCALAR_VSIZE
                    // @TODO: This limitation can be lifted by emitting some conversion
                    // instructions.
                    && cond.mode().is_two_value() && truthy.mode().is_two_value() =>
                    {
                        use FvLogicValue as L;
                        match f.select_value(0) {
                            // select %c, %t, 0  ->   and %t, %c
                            L::L0 => {
                                additional.push(I::Binary(dst, BinaryOp::And, truthy, *cond));
                                return PropagateResult { replace: true };
                            }
                            // select %c, %t, 1  ->   ornot %t, %c
                            L::L1 => {
                                additional.push(I::Binary(dst, BinaryOp::OrNot, truthy, *cond));
                                return PropagateResult { replace: true };
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }

            // select %c, %t, <constant>  ->  selecti %c, %t, <imm>
            // select %c, <constant>, %f  ->  selecti %c, <imm>, %f
            let (src, imm, arm) = match (truthy_bits_entry, falsy_bits_entry) {
                (_, Some(Some(f))) => (truthy, f.clone(), SelectImmArm::Falsy),
                (Some(Some(t)), _) => (falsy, t.clone(), SelectImmArm::Truthy),
                _ => return PropagateResult { replace: false },
            };
            additional.push(I::SelectImm(dst, *cond, src, imm, arm, *kind));
            PropagateResult { replace: true }
        }
        I::SelectImm(dst, cond, src, imm, arm, kind) => {
            let (dst, cond, src, arm, kind) = (*dst, *cond, *src, *arm, *kind);
            let cond_bits = scratch_map.get(&cond).cloned().flatten();
            let src_bits = scratch_map.get(&src).cloned().flatten();

            if let Some(cond_bits) = cond_bits {
                let take_truthy = cond_bits.eq_one();
                let take_falsy =
                    !take_truthy && (cond_bits.eq_zero() || kind == SelectMerge::FalseOnSpecial);

                if take_truthy || take_falsy {
                    if (arm == SelectImmArm::Truthy) == take_truthy {
                        assign_constant!(dst, imm.clone());
                    }
                    match src_bits {
                        Some(bits) => assign_constant!(dst, bits),
                        None => {
                            additional.push(I::copy(vars, dst, src));
                            return PropagateResult { replace: true };
                        }
                    }
                }

                // The condition is `x` or `z` and the arms are merged.
                if let Some(src_bits) = src_bits {
                    let (truthy, falsy) = arm.arms(&src_bits, imm);
                    assign_constant!(dst, kind.evaluate(&cond_bits, truthy, falsy));
                }
                return PropagateResult { replace: false };
            }

            // @TODO: This limitation can be lifted by emitting some conversion instructions.
            if cond.mode().is_two_value() && kind == SelectMerge::FalseOnSpecial {
                if src_bits.as_ref() == Some(imm) {
                    assign_constant!(dst, imm.clone());
                }

                if vars.size(dst) == SCALAR_VSIZE && src.mode().is_two_value() {
                    use FvLogicValue as L;
                    let op = match (arm, imm.select_value(0)) {
                        // selecti %c, 0, %f  ->  andnot %f, %c
                        (SelectImmArm::Truthy, L::L0) => Some(BinaryOp::AndNot),
                        // selecti %c, 1, %f  ->  or %f, %c
                        (SelectImmArm::Truthy, L::L1) => Some(BinaryOp::Or),
                        // selecti %c, %t, 0  ->  and %t, %c
                        (SelectImmArm::Falsy, L::L0) => Some(BinaryOp::And),
                        // selecti %c, %t, 1  ->  ornot %t, %c
                        (SelectImmArm::Falsy, L::L1) => Some(BinaryOp::OrNot),
                        _ => None,
                    };
                    if let Some(op) = op {
                        additional.push(I::Binary(dst, op, src, cond));
                        return PropagateResult { replace: true };
                    }
                }
            }

            PropagateResult { replace: false }
        }

        I::Intrinsic(dst, ..) | I::LastUpdateTime(dst, ..) => not_constant!(*dst),
        I::Probe(dst, _, Offset::Constant(_), _) => not_constant!(*dst),

        I::Probe(dst, signal, Offset::Variable(offset), bounds) => {
            let (dst, signal, bounds) = (*dst, *signal, *bounds);
            let signal_key = signal;

            if let SignalBounds::Variable {
                offset: bounds_offset,
                bit_length,
            } = bounds
                && let Some(Some(bounds_offset_bits)) = scratch_map.get(&bounds_offset)
            {
                let Some(bounds) = bounds_offset_bits
                    .extract_exact_u32()
                    .and_then(|lsb| SignalSlice::from_width(lsb, bit_length))
                    .filter(|bounds| bounds.overlaps(SignalSlice::with_end(signals[signal].size)))
                else {
                    let dst_size = vars.size(dst);
                    let oob_value = match dst.mode() {
                        LogicMode::TwoValue => Bits::new_zeroed(dst_size),
                        LogicMode::FourValue => Bits::new_unknown(dst_size),
                    };
                    additional.push(I::Constant(dst, oob_value));
                    return PropagateResult { replace: true };
                };

                additional.push(I::Probe(
                    dst,
                    signal,
                    Offset::Variable(*offset),
                    SignalBounds::Constant(bounds),
                ));
                return PropagateResult { replace: true };
            }

            let offset_bits = get!(offset);
            match offset_bits.as_ref() {
                None => {}
                Some(b) => match b.extract_exact_i32() {
                    None => assign_constant!(dst, Bits::new_unknown(vars.size(dst))),
                    Some(offset) => {
                        let SignalBounds::Constant(bounds) = bounds else {
                            return PropagateResult { replace: false };
                        };

                        let dst_size = vars.size(dst);
                        let signal = &signals[signal_key];

                        // Identify what part of the probe is in-bounds.
                        let written = bounds
                            .overlapping_slice(SignalSlice::with_end(signal.size))
                            .and_then(|bounds| bounds.clip_signed(offset, dst_size));

                        let Some((written, _)) = written else {
                            // The probe is entirely out-of-bounds, so nothing is read.
                            let bits = match dst.mode() {
                                LogicMode::TwoValue => Bits::new_zeroed(dst_size),
                                LogicMode::FourValue => Bits::new_unknown(dst_size),
                            };
                            additional.push(I::Constant(dst, bits));
                            return PropagateResult { replace: true };
                        };

                        if written.width() == dst_size {
                            // Entire probe is in-bounds.
                            //
                            // @NOTE: A probe has the mode of its signal, while a slice is always
                            // four-valued.
                            let offset = Offset::Constant(written.lsb());
                            let bounds = SignalBounds::whole(signal.size);
                            if dst.mode() == signal.mode {
                                additional.push(I::Probe(dst, signal_key, offset, bounds));
                            } else {
                                let tgt = vars.insert(signal.mode, dst_size);
                                additional.push(I::Probe(tgt, signal_key, offset, bounds));
                                additional.push(I::copy(vars, dst, tgt));
                            }
                            return PropagateResult { replace: true };
                        }

                        // Only a part of the probe is in-bounds. Just leave it.
                    }
                },
            }
            not_constant!(dst);
        }
        I::Drive(_, _, _, Offset::Constant(_), _)
        | I::ScheduleDrive(_, _, _, Offset::Constant(_), _, _) => {
            PropagateResult { replace: false }
        }
        I::Drive(dst, signal, src, Offset::Variable(offset), bounds)
        | I::ScheduleDrive(dst, signal, src, Offset::Variable(offset), bounds, _) => {
            let (dst, signal, src, bounds) = (*dst, *signal, *src, *bounds);
            let region = match i {
                I::ScheduleDrive(.., region) => Some(*region),
                _ => None,
            };
            let dst_size = vars.size(dst);

            if let SignalBounds::Variable {
                offset: bounds_offset,
                bit_length,
            } = bounds
                && let Some(Some(bounds_offset_bits)) = scratch_map.get(&bounds_offset)
            {
                let Some(bounds) = bounds_offset_bits
                    .extract_exact_u32()
                    .and_then(|lsb| SignalSlice::from_width(lsb, bit_length))
                    .filter(|bounds| bounds.overlaps(SignalSlice::with_end(signals[signal].size)))
                else {
                    additional.push(I::Constant(dst, Bits::new_zeroed(dst_size)));
                    return PropagateResult { replace: true };
                };

                additional.push(I::drive_in(
                    region,
                    dst,
                    signal,
                    src,
                    Offset::Variable(*offset),
                    SignalBounds::Constant(bounds),
                ));
                return PropagateResult { replace: true };
            }

            let offset_bits = get!(offset);
            match offset_bits.as_ref() {
                None => {}
                Some(b) => match b.extract_exact_i32() {
                    None => {}
                    Some(offset) => {
                        let SignalBounds::Constant(bounds) = bounds else {
                            return PropagateResult { replace: false };
                        };

                        let signal_size = signals[signal].size;
                        let src_size = vars.size(src);

                        // Identify what part of the drive is in-bounds.
                        let written = bounds
                            .overlapping_slice(SignalSlice::with_end(signal_size))
                            .and_then(|bounds| bounds.clip_signed(offset, src_size));

                        let Some((written, _)) = written else {
                            // The write is entirely out-of-bounds, so nothing is driven.
                            additional.push(I::Constant(dst, Bits::new_zeroed(dst_size)));
                            return PropagateResult { replace: true };
                        };

                        if written.width() == src_size {
                            // Entire drive is in-bounds.
                            additional.push(I::drive_in(
                                region,
                                dst,
                                signal,
                                src,
                                Offset::Constant(written.lsb()),
                                SignalBounds::whole(signal_size),
                            ));
                            return PropagateResult { replace: true };
                        }

                        // Only a part of the drive is in-bounds. Just leave it.
                    }
                },
            }

            PropagateResult { replace: false }
        }
        I::BlockArg(dst, index) => {
            assert!(!incoming.is_empty());
            let mut acc = None;
            let mut is_all_equal_constant = true;
            let mut is_all_complete = true;
            for src in incoming.iter().map(|args| &args[*index as usize]) {
                let Some(bits) = scratch_map.get(src) else {
                    is_all_complete = false;
                    continue;
                };
                let Some(bits) = bits else {
                    is_all_equal_constant = false;
                    break;
                };
                match acc {
                    None => acc = Some(bits),
                    Some(acc) if acc != bits => {
                        is_all_equal_constant = false;
                        break;
                    }
                    Some(_) => {}
                }
            }

            if !is_all_equal_constant {
                not_constant!(*dst);
            }
            if !is_all_complete {
                return PropagateResult { replace: false };
            }
            assign_constant!(*dst, acc.unwrap().clone());
        }
    }
}
