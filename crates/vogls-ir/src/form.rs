use std::cmp::Ordering;

use vogls_bits::VectorSize;
use vogls_utils::{VgHashMap, VgHashSet};

use crate::token_range::TokenRange;
use crate::{
    BasicBlockKey, BasicBlockTerminator, GlobalContext, Instruction, IntrinsicOp, LogicMode,
    Offset, Process, ProcessKind, ResizeOp, SCALAR_VSIZE, SelectMerge, TIME_VSIZE,
    TemporalRegionKey, VSIZE_32, VariableKey, WatchCondition,
};

struct Fail {
    bb: BasicBlockKey,
    instr: Option<usize>,
    reason: FailReason,
}

enum FailReason {
    SizeCombination {
        fst: VectorSize,
        snd: VectorSize,
    },
    SizeMismatch {
        expected: VectorSize,
        given: VectorSize,
    },
    Mode {
        expected: LogicMode,
        given: LogicMode,
    },
    InvalidInputMode {
        given: LogicMode,
    },
    NonCanonicalWatchConditions,
    NonCanonicalStandingConditions,
    /// A [`Instruction::BlockArg`] reads beyond the parameters of its basic block.
    BlockArgIndex {
        index: u64,
        num_args: usize,
    },
    /// A jump passes a different number of block arguments than the target has parameters.
    BlockArgCount {
        target: BasicBlockKey,
        expected: usize,
        given: usize,
    },
    /// The entry of a temporal region has parameters.
    TemporalRegionArgs,
    /// A branch passes different block arguments to the same target.
    BranchArgsDiverge,
}

impl FailReason {
    pub fn assert_mode(expected: LogicMode, given: LogicMode) -> Result<(), FailReason> {
        if expected != given {
            return Err(FailReason::Mode { expected, given });
        }
        Ok(())
    }
    pub fn assert_size(expected: VectorSize, given: VectorSize) -> Result<(), FailReason> {
        if expected != given {
            return Err(FailReason::SizeMismatch { expected, given });
        }
        Ok(())
    }
}

pub fn check_process_form(process: &Process, gl: &GlobalContext) {
    check_form(&process.regions, process.standing.as_deref(), gl);
}

pub fn check_ir_form(regions: &[TemporalRegionKey], gl: &GlobalContext) {
    check_form(regions, None, gl);
}

fn check_form(
    regions: &[TemporalRegionKey],
    standing: Option<&[WatchCondition]>,
    gl: &GlobalContext,
) {
    let mut var_region = VgHashMap::<VariableKey, TemporalRegionKey>::default();

    let mut stack = Vec::<BasicBlockKey>::new();
    let mut seen = VgHashSet::<BasicBlockKey>::default();

    let mut fails = Vec::new();

    if let Some(standing) = standing
        && !WatchCondition::is_canonical(standing)
    {
        fails.push(Fail {
            bb: regions[0].entry(),
            instr: None,
            reason: FailReason::NonCanonicalStandingConditions,
        });
    }

    for &tr in regions {
        seen.clear();

        stack.push(tr.entry());
        seen.insert(tr.entry());

        while let Some(bb_key) = stack.pop() {
            let bb = &gl.bbs[bb_key];

            bb.terminator.for_each_non_temporal_bb(|next_bb| {
                if seen.insert(next_bb) {
                    stack.push(next_bb);
                }
            });

            assert_eq!(bb.region, tr);

            if bb_key == tr.entry() && !bb.args.is_empty() {
                fails.push(Fail {
                    bb: bb_key,
                    instr: None,
                    reason: FailReason::TemporalRegionArgs,
                });
            }

            for (i, instr) in bb.instrs.iter().enumerate() {
                let result = check_instruction(gl, tr, instr, &mut var_region)
                    .and_then(|()| check_block_arg(gl, &bb.args, instr));
                match result {
                    Ok(()) => {}
                    Err(reason) => fails.push(Fail {
                        bb: bb_key,
                        instr: Some(i),
                        reason,
                    }),
                }
            }

            bb.terminator.for_each_block_call(|target, args| {
                if let Err(reason) = check_block_call(gl, target, args) {
                    fails.push(Fail {
                        bb: bb_key,
                        instr: None,
                        reason,
                    });
                }
            });

            use BasicBlockTerminator as T;
            match &bb.terminator {
                T::Wait(..) => {}
                T::VariableWait(_, delay) => {
                    assert_eq!(gl.vars.size(*delay), TIME_VSIZE);
                }
                T::WaitRegion(..) => {}
                T::Watch(_, conditions) => {
                    if !WatchCondition::is_canonical(conditions) {
                        fails.push(Fail {
                            bb: bb_key,
                            instr: None,
                            reason: FailReason::NonCanonicalWatchConditions,
                        });
                    }
                }
                T::Jump(..) => {}
                T::Branch(_, truthy, truthy_args, falsy, falsy_args) => {
                    // Both arms copy their block arguments before the branch, so they cannot
                    // pass different values to the same block.
                    if truthy == falsy && truthy_args != falsy_args {
                        fails.push(Fail {
                            bb: bb_key,
                            instr: None,
                            reason: FailReason::BranchArgsDiverge,
                        });
                    }
                }
                T::Halt => {}
            }
        }
    }

    if !fails.is_empty() {
        let process = Process {
            standing: None,
            kind: ProcessKind::Other,
            regions: regions.to_vec(),
            origin: TokenRange::default(),
        };
        eprintln!("{}", process.display(gl));
        for fail in fails {
            let Fail { bb, instr, reason } = fail;
            match instr {
                None => {}
                Some(instr) => {
                    eprint!("[{instr}]: {:?}. Reason: ", gl.bbs[bb].instrs[instr])
                }
            }
            match reason {
                FailReason::SizeCombination { fst, snd } => {
                    eprintln!("size-combination. {fst}, {snd}.")
                }
                FailReason::SizeMismatch { expected, given } => {
                    eprintln!("size-mismatch. Expected {expected}, given: {given}.")
                }
                FailReason::Mode { expected, given } => {
                    eprintln!("mode-mismatch. Expected {expected:?}, given: {given:?}.")
                }
                FailReason::InvalidInputMode { given } => {
                    eprintln!("invalid-input-mode. {given:?}.")
                }
                FailReason::NonCanonicalWatchConditions => {
                    eprintln!(
                        "non-canonical-watch-conditions. {:?}.",
                        gl.bbs[bb].terminator
                    )
                }
                FailReason::NonCanonicalStandingConditions => {
                    eprintln!("non-canonical-standing-conditions. {standing:?}.")
                }
                FailReason::BlockArgIndex { index, num_args } => {
                    eprintln!("block-arg-index. Index {index}, but only {num_args} parameters.")
                }
                FailReason::BlockArgCount {
                    target,
                    expected,
                    given,
                } => {
                    eprintln!(
                        "block-arg-count. {:?}. Expected {expected}, given: {given}.",
                        gl.bbs[bb].terminator
                    );
                    eprintln!("  target: {target:?}");
                }
                FailReason::TemporalRegionArgs => {
                    eprintln!("temporal-region-args. {:?}.", gl.bbs[bb].args)
                }
                FailReason::BranchArgsDiverge => {
                    eprintln!("branch-args-diverge. {:?}.", gl.bbs[bb].terminator)
                }
            }
        }
        panic!("IR shape is incorrect. This is a bug in Vogls, please report this as a bug.");
    }
}

fn check_block_arg(
    gl: &GlobalContext,
    params: &[(VectorSize, LogicMode)],
    instr: &Instruction,
) -> Result<(), FailReason> {
    let Instruction::BlockArg(dst, index) = instr else {
        return Ok(());
    };
    let Some(&(size, mode)) = params.get(*index as usize) else {
        return Err(FailReason::BlockArgIndex {
            index: *index,
            num_args: params.len(),
        });
    };
    FailReason::assert_size(size, gl.vars.size(*dst))?;
    FailReason::assert_mode(mode, dst.mode())
}

fn check_block_call(
    gl: &GlobalContext,
    target: BasicBlockKey,
    args: &[VariableKey],
) -> Result<(), FailReason> {
    let params = &gl.bbs[target].args;
    if params.len() != args.len() {
        return Err(FailReason::BlockArgCount {
            target,
            expected: params.len(),
            given: args.len(),
        });
    }
    // The modes may differ: the lowering converts between them when it copies the arguments.
    for (&(size, _), &arg) in params.iter().zip(args) {
        FailReason::assert_size(size, gl.vars.size(arg))?;
    }
    Ok(())
}

fn check_instruction(
    gl: &GlobalContext,
    tr: TemporalRegionKey,
    instr: &Instruction,
    var_region: &mut VgHashMap<VariableKey, TemporalRegionKey>,
) -> Result<(), FailReason> {
    instr.for_each_var(|v| {
        assert_eq!(*var_region.entry(v).or_insert(tr), tr);
    });

    use Instruction as I;
    match instr {
        I::Constant(dst, bits) => {
            FailReason::assert_size(bits.size(), gl.vars.size(*dst))?;
        }
        I::Unary(dst, op, src) => {
            let expected_size = op.output_size(gl.vars.size(*src));
            let dst_size = gl.vars.size(*dst);
            FailReason::assert_size(expected_size, dst_size)?;
            let Some(expected_mode) = op.output_mode(src.mode()) else {
                return Err(FailReason::InvalidInputMode { given: src.mode() });
            };
            FailReason::assert_mode(expected_mode, dst.mode())?;
        }
        I::Resize(dst, op, src) => {
            FailReason::assert_mode(src.mode(), dst.mode())?;

            let dst_size = gl.vars.size(*dst);
            let src_size = gl.vars.size(*src);
            let fail_cmp = match op {
                ResizeOp::Truncate => Ordering::Greater,
                ResizeOp::ZeroExtend => Ordering::Less,
                ResizeOp::SignExtend => Ordering::Less,
            };

            if dst_size.cmp(&src_size) == fail_cmp {
                return Err(FailReason::SizeCombination {
                    fst: src_size,
                    snd: dst_size,
                });
            }
        }
        I::Binary(dst, op, lhs, rhs) => {
            let output_mode = op.output_mode(lhs.mode(), rhs.mode());
            FailReason::assert_mode(lhs.mode(), output_mode.lhs)?;
            FailReason::assert_mode(rhs.mode(), output_mode.rhs)?;
            FailReason::assert_mode(dst.mode(), output_mode.dst)?;
            assert_eq!(
                gl.vars.size(*dst),
                op.output_size(gl.vars.size(*lhs), gl.vars.size(*rhs))
                    .unwrap()
            );
        }
        I::BinaryImm(dst, op, src, imm) => {
            let imm_mode = if imm.contains_special() {
                LogicMode::FourValue
            } else {
                LogicMode::TwoValue
            };
            let output_mode = op.output_mode(src.mode(), imm_mode);
            assert_eq!(src.mode(), output_mode.src);
            assert_eq!(dst.mode(), output_mode.dst);
            assert_eq!(
                gl.vars.size(*dst),
                op.output_size(gl.vars.size(*src), imm.size()).unwrap()
            );
        }
        I::Slice(dst, _, offset) => {
            assert_eq!(dst.mode(), LogicMode::FourValue);
            // A signed 32-bit offset.
            assert_eq!(gl.vars.size(*offset), VSIZE_32);
        }
        I::SliceImm(dst, src, _) => {
            assert_eq!(dst.mode(), src.mode());
        }
        I::ShiftImm(dst, _, src, _) => {
            assert_eq!(dst.mode(), src.mode());
        }
        I::Select(dst, cond, truthy, falsy, kind) => {
            assert_eq!(truthy.mode(), falsy.mode());
            match kind {
                SelectMerge::FalseOnSpecial => {
                    assert_eq!(dst.mode(), truthy.mode());
                }
                SelectMerge::Merge => {
                    // @TODO: Remove the limitation of
                    assert_eq!(dst.mode(), truthy.mode().max(cond.mode()));
                    if cond.mode().is_four_value() {
                        assert_eq!(truthy.mode(), LogicMode::FourValue);
                    }
                }
            }
        }
        I::SelectImm(dst, cond, src, imm, _, kind) => {
            assert_eq!(gl.vars.size(*cond), SCALAR_VSIZE);
            assert_eq!(gl.vars.size(*dst), gl.vars.size(*src));
            assert_eq!(gl.vars.size(*dst), imm.size());
            if imm.contains_special() {
                assert_eq!(src.mode(), LogicMode::FourValue);
            }
            match kind {
                SelectMerge::FalseOnSpecial => {
                    assert_eq!(dst.mode(), src.mode());
                }
                SelectMerge::Merge => {
                    assert_eq!(dst.mode(), src.mode().max(cond.mode()));
                    if cond.mode().is_four_value() {
                        assert_eq!(src.mode(), LogicMode::FourValue);
                    }
                }
            }
        }
        I::Intrinsic(_, op, items) => match &**op {
            IntrinsicOp::Assert(_) => {
                assert_eq!(gl.vars.size(items[0]), SCALAR_VSIZE);
            }
            IntrinsicOp::Time => {}
            IntrinsicOp::Finish => {}
            IntrinsicOp::Random(_) => {}
            IntrinsicOp::Display(_) => {}
            IntrinsicOp::VcdOpenFile(_) => {}
            IntrinsicOp::VcdAppendModule(_) => {}
            IntrinsicOp::VcdPause => {}
            IntrinsicOp::VcdResume => {}
            IntrinsicOp::SetTimeFormat(_) => {}
            IntrinsicOp::TestPlusargs => {}
            IntrinsicOp::BlackBox => {}
            IntrinsicOp::ReadMem(_) => {}
        },
        I::LastUpdateTime(dst, _) => {
            assert_eq!(dst.mode(), LogicMode::TwoValue);
            assert_eq!(gl.vars.size(*dst), TIME_VSIZE);
        }
        I::Probe(dst, signal, Offset::Constant(_), _) => {
            assert_eq!(dst.mode(), gl.signals[*signal].mode);
        }
        I::Probe(dst, _, Offset::Variable(offset), _) => {
            assert_eq!(dst.mode(), LogicMode::FourValue);
            // A signed 32-bit offset.
            assert_eq!(gl.vars.size(*offset), VSIZE_32);
        }
        I::Drive(dst, signal, src, Offset::Constant(_), _) => {
            FailReason::assert_mode(gl.signals[*signal].mode, src.mode())?;
            FailReason::assert_size(gl.vars.size(*dst), gl.vars.size(*src))?;
        }
        I::Drive(dst, signal, src, Offset::Variable(offset), _) => {
            FailReason::assert_mode(gl.signals[*signal].mode, src.mode())?;
            // A signed 32-bit offset.
            FailReason::assert_size(VSIZE_32, gl.vars.size(*offset))?;
            FailReason::assert_size(gl.vars.size(*dst), gl.vars.size(*src))?;
        }
        I::ScheduleDrive(dst, signal, src, offset, _, region) => {
            assert!(
                region.accepts_scheduled_drives(),
                "drive scheduled into {region:?}"
            );
            FailReason::assert_mode(gl.signals[*signal].mode, src.mode())?;
            FailReason::assert_mode(LogicMode::TwoValue, dst.mode())?;
            FailReason::assert_size(gl.vars.size(*dst), gl.vars.size(*src))?;
            if let Offset::Variable(offset) = offset {
                // A signed 32-bit offset.
                FailReason::assert_size(VSIZE_32, gl.vars.size(*offset))?;
            }
        }
        I::BlockArg(..) => {}
    }

    Ok(())
}
