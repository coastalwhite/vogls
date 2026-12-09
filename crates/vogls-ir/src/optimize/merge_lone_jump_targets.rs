use hashbrown::hash_map::Entry;
use vogls_utils::{VgHashMap, VgHashSet};

use crate::{BasicBlockKey, BasicBlockTerminator, GlobalContext, Instruction, ProcessKey};

pub fn merge_lone_jump_targets(
    gl: &mut GlobalContext,
    process: ProcessKey,
    scratch_stack: &mut Vec<BasicBlockKey>,
    scratch_seen: &mut VgHashSet<BasicBlockKey>,
    scratch_num_pred: &mut VgHashMap<BasicBlockKey, u32>,
) {
    for tr in &gl.processes[process].regions {
        // Create a map of basic blocks to the number of fan-in.
        scratch_stack.clear();
        scratch_num_pred.clear();
        scratch_stack.push(tr.entry());
        scratch_num_pred.insert(tr.entry(), 1);
        while let Some(bb_key) = scratch_stack.pop() {
            gl.bbs[bb_key].terminator.for_each_non_temporal_bb(|tgt| {
                match scratch_num_pred.entry(tgt) {
                    Entry::Occupied(mut entry) => *entry.get_mut() += 1,
                    Entry::Vacant(entry) => {
                        entry.insert(1);
                        scratch_stack.push(tgt);
                    }
                }
            });
        }

        // Find the lone jumps and merge successor into the predecessor.
        scratch_seen.clear();
        scratch_stack.push(tr.entry());
        scratch_seen.insert(tr.entry());
        while let Some(bb_key) = scratch_stack.pop() {
            while let BasicBlockTerminator::Jump(tgt, _) = &gl.bbs[bb_key].terminator
                && let tgt = *tgt
                && scratch_num_pred[&tgt] == 1
            {
                let Some(suc) = gl.bbs.remove(tgt) else {
                    if cfg!(debug_assertions) {
                        panic!("This block should still exist");
                    }
                    break;
                };

                let pred = &mut gl.bbs[bb_key];
                let BasicBlockTerminator::Jump(_, args) =
                    std::mem::replace(&mut pred.terminator, suc.terminator)
                else {
                    unreachable!();
                };

                // The successor is only entered from here, so its block arguments are the
                // variables this jump passes.
                pred.instrs
                    .extend(suc.instrs.into_iter().map(|instr| match instr {
                        Instruction::BlockArg(dst, index) => {
                            Instruction::copy(&gl.vars, dst, args[index as usize])
                        }
                        instr => instr,
                    }));
            }

            gl.bbs[bb_key].terminator.for_each_non_temporal_bb(|tgt| {
                if scratch_seen.insert(tgt) {
                    scratch_stack.push(tgt);
                }
            });
        }
    }
}
