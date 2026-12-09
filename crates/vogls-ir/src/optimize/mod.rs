use std::ops::{BitAnd, BitAndAssign, BitOr, BitOrAssign, BitXor, BitXorAssign, Not};

use slotmap::SlotMap;
use vogls_bits::{Bits, VectorSize};
use vogls_utils::{VgHashMap, VgHashSet, new_table_key};

pub mod common_subexpr_elim;
pub mod constant_propagation;
pub mod control_flow_graph_dot;
pub mod deadcode_elimination;
// pub mod dominator;
pub mod merge_lone_jump_targets;
pub mod peephole;
pub mod remove_empty_temporal_regions;

use crate::{
    BasicBlock, BasicBlockKey, BasicBlockTerminator, BinaryImmOp, BinaryOp, GlobalContext,
    LogicMode, ProcessKey, ResizeOp, SelectImmArm, SelectMerge, ShiftImmOp, SignalBounds,
    SignalKey, TemporalRegionKey, UnaryOp, VariableKey,
};

#[derive(Default, Clone, Copy)]
pub struct OptFlags(u64);

impl OptFlags {
    pub const ALL: Self = Self(0x3Fu64);
    pub const EMPTY: Self = Self(0u64);

    pub const CONSTANT_PROPAGATION: Self = Self(1u64 << 0);
    pub const DEADCODE_ELIMINATION: Self = Self(1u64 << 1);
    pub const COMMON_SUBEXPR_ELIM: Self = Self(1u64 << 2);
    pub const PEEPHOLE: Self = Self(1u64 << 3);
    pub const MERGE_LONE_JUMP_TARGETS: Self = Self(1u64 << 4);
    pub const REMOVE_EMPTY_TEMPORAL_REGIONS: Self = Self(1u64 << 5);

    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn set(&mut self, flags: OptFlags, do_set: bool) {
        if do_set {
            *self |= flags;
        } else {
            *self &= !flags;
        }
    }
}

impl Not for OptFlags {
    type Output = Self;
    fn not(self) -> Self::Output {
        self ^ Self::ALL
    }
}
impl BitXor<OptFlags> for OptFlags {
    type Output = Self;
    fn bitxor(self, rhs: OptFlags) -> Self::Output {
        Self(self.0 ^ rhs.0)
    }
}
impl BitXorAssign<OptFlags> for OptFlags {
    fn bitxor_assign(&mut self, rhs: OptFlags) {
        self.0 ^= rhs.0;
    }
}
impl BitAnd<OptFlags> for OptFlags {
    type Output = Self;
    fn bitand(self, rhs: OptFlags) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}
impl BitAndAssign<OptFlags> for OptFlags {
    fn bitand_assign(&mut self, rhs: OptFlags) {
        self.0 &= rhs.0;
    }
}
impl BitOr<OptFlags> for OptFlags {
    type Output = Self;
    fn bitor(self, rhs: OptFlags) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}
impl BitOrAssign<OptFlags> for OptFlags {
    fn bitor_assign(&mut self, rhs: OptFlags) {
        self.0 |= rhs.0;
    }
}

#[derive(Default, Clone, Copy)]
pub struct Optimizations {
    pub rounds: u8,
    pub flags: OptFlags,
}

new_table_key! {
    struct ExprKey;
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum CSExpr {
    Constant(LogicMode, Bits),
    Unary(UnaryOp, ExprKey),
    Resize(ResizeOp, VectorSize, ExprKey),
    Binary(BinaryOp, ExprKey, ExprKey),
    Slice(VectorSize, ExprKey, ExprKey),
    BinaryImm(BinaryImmOp, ExprKey, Bits),
    ShiftImm(ShiftImmOp, ExprKey, u32),
    Select(ExprKey, ExprKey, ExprKey, SelectMerge),
    SelectImm(ExprKey, ExprKey, Bits, SelectImmArm, SelectMerge),
    SliceImm(VectorSize, ExprKey, u32),
    Probe(SignalKey, VectorSize, u32),
    ProbeSlice(SignalKey, VectorSize, ExprKey, SignalBounds),
    LastUpdateTime(SignalKey),
}

pub fn optimize_processes(gl: &mut GlobalContext, processes: &[ProcessKey], opts: Optimizations) {
    let mut scratch_stack = Vec::new();
    let mut scratch_seen = VgHashSet::default();
    let mut scratch_mfr = VgHashSet::default();
    let mut scratch_map = VgHashMap::default();
    let mut scratch_num_pred = VgHashMap::default();
    let mut scratch_bb_map = VgHashMap::default();
    for &process in processes {
        if !gl.processes.contains_key(process) {
            continue;
        }

        for _ in 0..opts.rounds {
            if opts.flags.contains(OptFlags::CONSTANT_PROPAGATION) {
                constant_propagation::constant_propagation(
                    gl,
                    process,
                    &mut scratch_stack,
                    &mut scratch_seen,
                    &mut scratch_mfr,
                    &mut scratch_map,
                );
            }
            crate::form::check_process_form(&gl.processes[process], gl);
            if opts.flags.contains(OptFlags::COMMON_SUBEXPR_ELIM) {
                common_subexpr_elim::common_subexpr_elim(
                    gl,
                    process,
                    &mut scratch_stack,
                    &mut scratch_seen,
                );
            }
            crate::form::check_process_form(&gl.processes[process], gl);
            if opts.flags.contains(OptFlags::PEEPHOLE) {
                peephole::peephole(gl, process, &mut scratch_stack, &mut scratch_seen);
            }
            crate::form::check_process_form(&gl.processes[process], gl);
            if opts.flags.contains(OptFlags::DEADCODE_ELIMINATION) {
                deadcode_elimination::deadcode_elimination(
                    gl,
                    process,
                    &mut scratch_stack,
                    &mut scratch_seen,
                );
            }
            if opts.flags.contains(OptFlags::MERGE_LONE_JUMP_TARGETS) {
                merge_lone_jump_targets::merge_lone_jump_targets(
                    gl,
                    process,
                    &mut scratch_stack,
                    &mut scratch_seen,
                    &mut scratch_num_pred,
                );
            }
            if opts.flags.contains(OptFlags::REMOVE_EMPTY_TEMPORAL_REGIONS) {
                remove_empty_temporal_regions::remove_empty_temporal_regions(
                    gl,
                    process,
                    &mut scratch_stack,
                    &mut scratch_seen,
                    &mut scratch_bb_map,
                    &mut scratch_mfr,
                );
            }
            remove_needles_branches(gl, process, &mut scratch_stack, &mut scratch_seen);

            // Remove empty processes
            if gl.processes[process].regions.is_empty() {
                gl.processes.remove(process);
                break;
            }

            if gl.processes[process].regions.len() == 1
                && let Some(tr) = gl.processes[process].regions.first()
            {
                let bb = &gl.bbs[tr.entry()];
                if bb.instrs.is_empty() && matches!(bb.terminator, BasicBlockTerminator::Halt) {
                    gl.processes.remove(process);
                    break;
                }
            }

            crate::form::check_process_form(&gl.processes[process], gl);
        }
    }
}

pub fn remove_needles_branches(
    gl: &mut GlobalContext,
    process: ProcessKey,
    scratch_stack: &mut Vec<BasicBlockKey>,
    scratch_seen: &mut VgHashSet<BasicBlockKey>,
) {
    for tr in &gl.processes[process].regions {
        scratch_stack.clear();
        scratch_seen.clear();

        scratch_stack.push(tr.entry());
        scratch_seen.insert(tr.entry());
        while let Some(bb_key) = scratch_stack.pop() {
            let terminator = &mut gl.bbs[bb_key].terminator;
            if let BasicBlockTerminator::Branch(_, bb1, args1, bb2, args2) = terminator
                && bb1 == bb2
                && args1 == args2
            {
                *terminator = BasicBlockTerminator::Jump(*bb1, std::mem::take(args1));
            }
            terminator.for_each_non_temporal_bb(|bb_key| {
                if scratch_seen.insert(bb_key) {
                    scratch_stack.push(bb_key);
                }
            });
        }
    }
}

pub fn remap_vars(
    bbs: &mut SlotMap<BasicBlockKey, BasicBlock>,
    tr: TemporalRegionKey,
    scratch_stack: &mut Vec<BasicBlockKey>,
    scratch_seen: &mut VgHashSet<BasicBlockKey>,
    var_map: &mut VgHashMap<VariableKey, VariableKey>,
    var_stack: &mut Vec<VariableKey>,
    var_done: &mut VgHashSet<VariableKey>,
) {
    var_done.clear();
    var_stack.clear();
    var_stack.extend(var_map.keys());
    while let Some(src) = var_stack.pop() {
        if var_done.contains(&src) {
            continue;
        }

        let dst = var_map[&src];
        match var_map.get(&dst) {
            None => _ = var_done.insert(src),
            Some(&dst_dst) if var_done.contains(&dst) => {
                var_done.insert(src);
                *var_map.get_mut(&src).unwrap() = dst_dst;
            }
            Some(_) => var_stack.extend_from_slice(&[src, dst]),
        }
    }

    scratch_stack.clear();
    scratch_seen.clear();
    scratch_seen.insert(tr.entry());
    scratch_stack.push(tr.entry());
    while let Some(bb_key) = scratch_stack.pop() {
        let bb = &mut bbs[bb_key];
        bb.instrs.retain_mut(|i| {
            if var_map.contains_key(&i.get_destination_variable()) {
                false
            } else {
                i.map_vars(|v| var_map.get(&v).copied().unwrap_or(v));
                true
            }
        });
        bb.instrs.shrink_to_fit();
        bb.terminator
            .map_vars(|v| var_map.get(&v).copied().unwrap_or(v));

        bb.terminator.for_each_non_temporal_bb(|bb_key| {
            if scratch_seen.insert(bb_key) {
                scratch_stack.push(bb_key);
            }
        });
    }
}
