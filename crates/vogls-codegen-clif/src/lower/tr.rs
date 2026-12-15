use std::cmp;
use std::mem::offset_of;

use cranelift_codegen::Context;
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::types::{self, I32};
use cranelift_codegen::ir::{
    AbiParam, Block, BlockArg, InstBuilder, Signature, StackSlotData, StackSlotKind, Type,
    UserFuncName, Value,
};
use cranelift_codegen::isa::CallConv;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_module::{FuncId, Module};
use vogls_bits::SixBitSize;
use vogls_bits::arithmetic::FvLogicValue;
use vogls_codegen::HeapAlignment;
use vogls_ir::{
    BasicBlockKey, BasicBlockTerminator, BinaryImmOp, BinaryOp, Instruction, IntrinsicOp,
    LogicMode, Offset, ResizeOp, SCALAR_VSIZE, SelectMerge, ShiftImmOp, SignalBounds, SignalFlags,
    SignalSlice, UnaryOp, VSIZE_32, VSIZE_64, VariableKey, VectorSize, WatchEdge,
};
use vogls_runtime::RtSignalKey;
use vogls_utils::{FfiVec, VgHashMap};

use crate::lower::drive::{load_bit, load_fv_bit, load_var_bit};
use crate::lower::{
    F64, I64, Params, WIDE_HEAP_THRESHOLD_WORDS, WideLoc, cast, dyn_slice_read, fv_load, mask_of,
    maskv, maskv_dyn, maskvsbs, mem, nwords, var_words,
};
use crate::runtime::{ClifReadMem, ColdContextT, EventT, FnTable, Schedule, layout};

use super::{Compiler, WideMap, wide_load, wide_store};

pub struct TrBuilder<'a, 'b> {
    compiler: &'a mut Compiler<'b>,
    b: FunctionBuilder<'a>,

    blocks: VgHashMap<BasicBlockKey, Block>,
    order: Vec<BasicBlockKey>,

    vmap: VgHashMap<VariableKey, Variable>,
    spc_map: VgHashMap<VariableKey, Variable>,
    wide_map: WideMap,

    params: Params,
}

impl<'a, 'b> TrBuilder<'a, 'b> {
    pub fn new(
        ctx: &'a mut Context,
        compiler: &'a mut Compiler<'b>,
        fb: &'a mut FunctionBuilderContext,
        func_id: FuncId,
        entry_bb: BasicBlockKey,
    ) -> Self {
        if compiler.emit_disassembly.is_some() {
            ctx.set_disasm(true);
        }

        ctx.func.signature = compiler.sigs.event.clone();
        ctx.func.name = UserFuncName::user(0, func_id.as_u32());
        let mut b = FunctionBuilder::new(&mut ctx.func, fb);

        // Discover reachable blocks in this TR.
        let mut blocks: VgHashMap<BasicBlockKey, Block> = VgHashMap::default();
        let cl_entry = b.create_block();
        b.append_block_params_for_function_params(cl_entry);
        blocks.insert(entry_bb, cl_entry);
        let mut order = vec![entry_bb];
        let mut stack = vec![entry_bb];
        while let Some(k) = stack.pop() {
            compiler.gl.bbs[k].terminator.for_each_non_temporal_bb(|s| {
                if !blocks.contains_key(&s) {
                    blocks.insert(s, b.create_block());
                    order.push(s);
                    stack.push(s);
                }
            });
        }

        // Narrow (<=64) dst vars get Cranelift Variables (value word + a
        // `spc` word for four-value). Wide (>64) dst vars get a stack slot:
        // TV = n words; FV = n spc-words then n val-words (heap layout).
        let mut vmap: VgHashMap<VariableKey, Variable> = VgHashMap::default();
        let mut spc_map: VgHashMap<VariableKey, Variable> = VgHashMap::default();
        let mut wide_map: WideMap = WideMap::default();
        let scratch_base = compiler.scratch_base;
        // TR-local cursor into the heap scratch region; reset per TR (only one
        // TR runs at a time so the region is reused).
        let mut scratch_cursor: u32 = 0;
        for &k in &order {
            compiler.gl.bbs[k].for_each_dst_var(|v| {
                debug_assert!(!vmap.contains_key(&v));
                debug_assert!(!wide_map.contains_key(&v));

                let size = compiler.gl.vars.size(v);
                match SixBitSize::from_vector_size(size) {
                    Some(_) => {
                        vmap.insert(v, b.declare_var(I64));
                        if v.mode() == LogicMode::FourValue {
                            spc_map.insert(v, b.declare_var(I64));
                        }
                    }
                    None => {
                        let words = var_words(size, v.mode());
                        let loc = if words > WIDE_HEAP_THRESHOLD_WORDS {
                            // Too large for a stack slot: place in the heap scratch
                            // region at a TR-local offset.
                            let off = scratch_base + scratch_cursor;
                            scratch_cursor += words as u32;
                            WideLoc::Heap(off)
                        } else {
                            let slot = b.create_sized_stack_slot(StackSlotData::new(
                                StackSlotKind::ExplicitSlot,
                                words as u32 * 8,
                                3,
                            ));
                            WideLoc::Slot(slot)
                        };
                        wide_map.insert(v, loc);
                    }
                }
            });
        }

        let params = Params::from_block_params(&mut b, cl_entry);

        Self {
            compiler,
            b,
            order,
            blocks,
            vmap,
            spc_map,
            wide_map,
            params,
        }
    }

    pub fn lower(
        &mut self,
        bb_arg_copies: &VgHashMap<BasicBlockKey, Vec<(VariableKey, VariableKey)>>,
    ) {
        for &k in &self.order {
            self.b.switch_to_block(self.blocks[&k]);
            let bb = &self.compiler.gl.bbs[k];
            if self.compiler.stats {
                self.compiler.emit_stats_add(
                    &mut self.b,
                    self.params.cldctx,
                    layout::CTX_STATS_VIR_INSTRUCTIONS,
                    bb.num_non_block_arg_instructions(),
                );
            }
            for instr in &bb.instrs {
                if matches!(instr, Instruction::BlockArg(..)) {
                    continue;
                }

                let b = &mut self.b;
                let gl = self.compiler.gl;
                let info = &self.compiler.info;
                let ptr = self.compiler.ptr;
                let params = &mut self.params;
                let vmap = &mut self.vmap;
                let spc_map = &mut self.spc_map;
                let heap = params.heap_ptr;
                let wide_map = &self.wide_map;

                let get = |b: &mut FunctionBuilder, v: VariableKey| b.use_var(vmap[&v]);
                // A two-value operand used in a four-value op is fully known (spc = mask).
                let spc_get = |b: &mut FunctionBuilder, v: VariableKey| {
                    debug_assert_eq!(v.mode(), LogicMode::FourValue);
                    b.use_var(spc_map[&v])
                };

                let cldctx = params.cldctx;
                let sz = |v: VariableKey| gl.vars.size(v).get();
                let is_fv = |v: VariableKey| v.mode() == LogicMode::FourValue;
                let rv = |b: &mut FunctionBuilder, v: VariableKey, i: u32| -> Value {
                    let size = gl.vars.size(v).get();
                    if size > 64 {
                        let off = if v.mode() == LogicMode::FourValue {
                            nwords(size) + i
                        } else {
                            i
                        };
                        wide_load(b, ptr, cldctx, wide_map[&v], off)
                    } else {
                        b.use_var(vmap[&v])
                    }
                };
                let rs = |b: &mut FunctionBuilder, v: VariableKey, i: u32| -> Value {
                    let size = gl.vars.size(v).get();
                    if size > 64 {
                        wide_load(b, ptr, cldctx, wide_map[&v], i)
                    } else if v.mode() == LogicMode::FourValue {
                        b.use_var(spc_map[&v])
                    } else {
                        b.ins().iconst(I64, mask_of(size))
                    }
                };
                let wv = |b: &mut FunctionBuilder, v: VariableKey, i: u32, val: Value| {
                    let size = gl.vars.size(v).get();
                    if size > 64 {
                        let off = if v.mode() == LogicMode::FourValue {
                            nwords(size) + i
                        } else {
                            i
                        };
                        wide_store(b, ptr, cldctx, wide_map[&v], off, val);
                    } else {
                        b.def_var(vmap[&v], val);
                    }
                };
                let ws = |b: &mut FunctionBuilder, v: VariableKey, i: u32, val: Value| {
                    let size = gl.vars.size(v).get();
                    if size > 64 {
                        wide_store(b, ptr, cldctx, wide_map[&v], i, val);
                    } else {
                        b.def_var(spc_map[&v], val);
                    }
                };

                match instr {
                    // Block arguments are realized by the copies emitted at the end of each
                    // predecessor block, so the instruction itself is a no-op.
                    Instruction::BlockArg(..) => {}
                    Instruction::Constant(dst, bits) => {
                        // Normalize the constant representation such that
                        //   contains_special() => representation is fv
                        let bits = bits.clone_lowering_mode();

                        debug_assert!(!bits.contains_special() || dst.mode().is_four_value());

                        let dst_size = gl.vars.size(*dst);

                        use vogls_bits::BitsDataRef as R;
                        match bits.as_data_ref() {
                            R::InlineTv(v) => {
                                let val = b.ins().iconst(I64, v as i64);
                                b.def_var(vmap[dst], val);
                                if dst.mode().is_four_value() {
                                    let spc = b.ins().iconst(I64, mask_of(dst_size.get()));
                                    b.def_var(spc_map[dst], spc);
                                }
                            }
                            R::InlineFv(spc, val) => {
                                let val = b.ins().iconst(I64, val as i64);
                                let spc = b.ins().iconst(I64, spc as i64);
                                b.def_var(vmap[dst], val);
                                b.def_var(spc_map[dst], spc);
                            }
                            // Four-value data with size 33..=64.
                            R::SeparateFv(s) if dst_size.get() <= 64 => {
                                let spc = b.ins().iconst(I64, s[0] as i64);
                                let val = b.ins().iconst(I64, s[1] as i64);
                                b.def_var(vmap[dst], val);
                                b.def_var(spc_map[dst], spc);
                            }

                            // @TODO: Don't inline the value. Instead put it on the heap and
                            // memcpy it.
                            R::SeparateTv(_) | R::SeparateFv(_) => {
                                let offset = self
                                    .compiler
                                    .heap_builder
                                    .claim_constant(dst.mode(), bits.clone());
                                let dst_ptr = wide_map[dst].addr(b, ptr, params.cldctx, 0);
                                let src_ptr = b
                                    .ins()
                                    .iadd_imm_u(heap, offset.offset.bit_offset as i64 / 8);
                                let n = var_words(dst_size, dst.mode());
                                wide_copy(b, dst_ptr, src_ptr, n as u32);
                            }
                        }
                    }
                    Instruction::Unary(dst, op, src) => {
                        macro_rules! map {
                            ($val:ident => @tv $blk:expr) => {{
                                let $val = get(b, *src);
                                let val = $blk;
                                b.def_var(vmap[dst], val);
                            }};
                            ($val:ident => @fv $blk:expr) => {{
                                let $val = get(b, *src);
                                let (val, spc) = $blk;
                                b.def_var(vmap[dst], val);
                                b.def_var(spc_map[dst], spc);
                            }};
                            ($val:ident, $spc:ident => @tv $blk:expr) => {{
                                let $val = get(b, *src);
                                let $spc = spc_get(b, *src);
                                let val = $blk;
                                b.def_var(vmap[dst], val);
                            }};
                            ($val:ident, $spc:ident => @fv $blk:expr) => {{
                                let $val = get(b, *src);
                                let $spc = spc_get(b, *src);
                                let (val, spc) = $blk;
                                b.def_var(vmap[dst], val);
                                b.def_var(spc_map[dst], spc);
                            }};
                        }

                        let dst_size = gl.vars.size(*dst);
                        let src_size = gl.vars.size(*src);

                        let native =
                            |b: &mut FunctionBuilder, x: Value| b.ins().bitcast(I64, cast(), x);

                        use crate::runtime::real_code as rc;
                        use LogicMode as M;
                        use UnaryOp as O;
                        match (
                            op,
                            dst.mode(),
                            SixBitSize::from_vector_size(dst_size),
                            SixBitSize::from_vector_size(src_size),
                        ) {
                            (O::TvToFv, _, Some(_), Some(_)) => {
                                map!(val => @fv { (val, b.ins().iconst(I64, mask_of(src_size.get()))) })
                            }
                            (O::TvToFv, _, _, _) => {
                                let dst_base = wide_map[dst].addr(b, ptr, params.cldctx, 0);
                                let src_base = wide_map[src].addr(b, ptr, params.cldctx, 0);

                                clif_unary_bitwise(
                                    b,
                                    dst_size,
                                    dst_base,
                                    src_base,
                                    TvFvFn {
                                        iter: |b: &mut FunctionBuilder, src| {
                                            let all_one = b.ins().iconst(I64, -1);
                                            (src, all_one)
                                        },
                                        spc_mask: true,
                                        val_mask: false,
                                    },
                                );
                            }
                            (O::FvToTv, _, Some(_), Some(_)) => {
                                map!(val, spc => @tv { b.ins().band(val, spc) })
                            }
                            (O::FvToTv, _, _, _) => {
                                let dst_base = wide_map[dst].addr(b, ptr, params.cldctx, 0);
                                let src_base = wide_map[src].addr(b, ptr, params.cldctx, 0);

                                clif_unary_bitwise(
                                    b,
                                    dst_size,
                                    dst_base,
                                    src_base,
                                    FvTvFn {
                                        iter: |b: &mut FunctionBuilder, val, spc| {
                                            b.ins().band(val, spc)
                                        },
                                        mask: false,
                                    },
                                );
                            }
                            (O::Not, M::TwoValue, Some(_), Some(_)) => map!(val => @tv {
                                let n = b.ins().bnot(val);
                                maskv(b, n, dst_size.get())
                            }),
                            (O::Not, M::FourValue, Some(_), Some(_)) => {
                                map!(val, spc => @fv clif_fv_not(b, val, spc))
                            }
                            (O::Not, M::TwoValue, _, _) => {
                                let dst_base = wide_map[dst].addr(b, ptr, params.cldctx, 0);
                                let src_base = wide_map[src].addr(b, ptr, params.cldctx, 0);
                                clif_unary_bitwise(
                                    b,
                                    dst_size,
                                    dst_base,
                                    src_base,
                                    TvTvFn {
                                        iter: |b: &mut FunctionBuilder, src| b.ins().bnot(src),
                                        mask: true,
                                    },
                                );
                            }
                            (O::Not, M::FourValue, _, _) => {
                                let dst_base = wide_map[dst].addr(b, ptr, params.cldctx, 0);
                                let src_base = wide_map[src].addr(b, ptr, params.cldctx, 0);
                                clif_unary_bitwise(
                                    b,
                                    dst_size,
                                    dst_base,
                                    src_base,
                                    FvFvFn {
                                        iter: clif_fv_not,
                                        spc_mask: false,
                                        val_mask: false,
                                    },
                                );
                            }
                            (O::ReduceOr, M::TwoValue, _, Some(_)) => map!(val => @tv {
                                let c = b.ins().icmp_imm_u(IntCC::NotEqual, val, 0);
                                b.ins().uextend(I64, c)
                            }),
                            (O::ReduceOr, M::FourValue, _, Some(_)) => map!(val, spc => @fv {
                                // See fv_reduce_or_elem.
                                let sandv = b.ins().band(spc, val);
                                let z0 = b.ins().icmp_imm_u(IntCC::NotEqual, sandv, 0);
                                let allk = b.ins().icmp_imm_u(IntCC::Equal, spc, mask_of(src_size.get()));
                                let z1 = b.ins().bor(allk, z0);
                                let val = b.ins().uextend(I64, z0);
                                let spc = b.ins().uextend(I64, z1);
                                (val, spc)
                            }),
                            (O::ReduceAnd, M::TwoValue, _, Some(_)) => map!(val => @tv {
                                let m = mask_of(src_size.get());
                                let c = b.ins().icmp_imm_u(IntCC::Equal, val, m);
                                b.ins().uextend(I64, c)
                            }),
                            (O::ReduceAnd, M::FourValue, _, Some(_)) => map!(val, spc => @fv {
                                // See fv_reduce_and_elem.
                                let m = mask_of(src_size.get());
                                let allk = b.ins().icmp_imm_u(IntCC::Equal, spc, m);
                                let nsv = b.ins().bnot(val);
                                let ssnv = b.ins().band(spc, nsv);
                                let known0 = b.ins().icmp_imm_u(IntCC::NotEqual, ssnv, 0);
                                let z1 = b.ins().bor(allk, known0);
                                let allval = b.ins().icmp_imm_u(IntCC::Equal, val, m);
                                let z0 = b.ins().band(allk, allval);
                                let val = b.ins().uextend(I64, z0);
                                let spc = b.ins().uextend(I64, z1);
                                (val, spc)
                            }),
                            (O::ReduceXor, M::TwoValue, _, Some(_)) => map!(val => @tv {
                                let p = b.ins().popcnt(val);
                                b.ins().band_imm_u(p, 1)
                            }),
                            (O::ReduceXor, M::FourValue, _, Some(_)) => map!(val, spc => @fv {
                                // See fv_reduce_xor_elem.
                                let allk = b.ins().icmp_imm_u(IntCC::Equal, spc, mask_of(src_size.get()));
                                let pc = b.ins().popcnt(val);
                                let par = b.ins().band_imm_u(pc, 1);
                                let parb = b.ins().icmp_imm_u(IntCC::NotEqual, par, 0);
                                let z0 = b.ins().band(allk, parb);
                                let val = b.ins().uextend(I64, z0);
                                let spc = b.ins().uextend(I64, allk);
                                (val, spc)
                            }),
                            (O::ReduceOr, M::TwoValue, _, None) => {
                                let src_base = wide_map[src].addr(b, ptr, cldctx, 0);
                                let acc0 = b.ins().iconst(I64, 0);
                                clif_unary_reduce(
                                    b,
                                    src_size,
                                    acc0,
                                    src_base,
                                    TvUnaryReduce {
                                        // Any nonzero word settles it.
                                        step: |b: &mut FunctionBuilder, _mask, _acc, w| {
                                            let nz = b.ins().icmp_imm_u(IntCC::NotEqual, w, 0);
                                            (b.ins().uextend(I64, nz), nz)
                                        },
                                        finish: |b: &mut FunctionBuilder, acc| wv(b, *dst, 0, acc),
                                    },
                                );
                            }
                            (O::ReduceAnd, M::TwoValue, _, None) => {
                                let src_base = wide_map[src].addr(b, ptr, cldctx, 0);
                                let acc0 = b.ins().iconst(I64, 1);
                                clif_unary_reduce(
                                    b,
                                    src_size,
                                    acc0,
                                    src_base,
                                    TvUnaryReduce {
                                        // Any word that is not all ones settles it.
                                        step: |b: &mut FunctionBuilder, mask, _acc, w| {
                                            let ones = b.ins().icmp(IntCC::Equal, w, mask);
                                            let not_ones = b.ins().bxor_imm_u(ones, 1);
                                            (b.ins().uextend(I64, ones), not_ones)
                                        },
                                        finish: |b: &mut FunctionBuilder, acc| wv(b, *dst, 0, acc),
                                    },
                                );
                            }
                            (O::ReduceXor, M::TwoValue, _, None) => {
                                let src_base = wide_map[src].addr(b, ptr, cldctx, 0);
                                let acc0 = b.ins().iconst(I64, 0);
                                clif_unary_reduce(
                                    b,
                                    src_size,
                                    acc0,
                                    src_base,
                                    TvUnaryReduce {
                                        // Fold the words; the parity of the fold is the result.
                                        step: |b: &mut FunctionBuilder, _mask, acc, w| {
                                            let no_exit = b.ins().iconst(types::I8, 0);
                                            (b.ins().bxor(acc, w), no_exit)
                                        },
                                        finish: |b: &mut FunctionBuilder, acc| {
                                            let pc = b.ins().popcnt(acc);
                                            let par = b.ins().band_imm_u(pc, 1);
                                            wv(b, *dst, 0, par);
                                        },
                                    },
                                );
                            }
                            (O::ReduceOr, M::FourValue, _, None) => {
                                let src_base = wide_map[src].addr(b, ptr, cldctx, 0);
                                let acc0 = b.ins().iconst(I64, 0);
                                clif_unary_reduce(
                                    b,
                                    src_size,
                                    acc0,
                                    src_base,
                                    FvUnaryReduce {
                                        // Flag: a known 1 was seen, which settles it.
                                        step: |b: &mut FunctionBuilder, mask, acc, val, spc| {
                                            let k1 = b.ins().band(spc, val);
                                            let has1 = b.ins().icmp_imm_u(IntCC::NotEqual, k1, 0);
                                            let acc = fv_reduce_acc(b, mask, acc, spc, has1);
                                            (acc, has1)
                                        },
                                        finish: |b: &mut FunctionBuilder, acc| {
                                            // 1 on a known 1, else 0 when all known, else x.
                                            let has1 = b.ins().band_imm_u(acc, 0b01);
                                            let unk = b.ins().band_imm_u(acc, 0b10);
                                            let all_known =
                                                b.ins().icmp_imm_u(IntCC::Equal, unk, 0);
                                            let all_known = b.ins().uextend(I64, all_known);
                                            let spc = b.ins().bor(all_known, has1);
                                            wv(b, *dst, 0, has1);
                                            ws(b, *dst, 0, spc);
                                        },
                                    },
                                );
                            }
                            (O::ReduceAnd, M::FourValue, _, None) => {
                                let src_base = wide_map[src].addr(b, ptr, cldctx, 0);
                                let acc0 = b.ins().iconst(I64, 0);
                                clif_unary_reduce(
                                    b,
                                    src_size,
                                    acc0,
                                    src_base,
                                    FvUnaryReduce {
                                        // Flag: a known 0 was seen, which settles it.
                                        step: |b: &mut FunctionBuilder, mask, acc, val, spc| {
                                            let k0 = b.ins().band_not(spc, val);
                                            let has0 = b.ins().icmp_imm_u(IntCC::NotEqual, k0, 0);
                                            let acc = fv_reduce_acc(b, mask, acc, spc, has0);
                                            (acc, has0)
                                        },
                                        finish: |b: &mut FunctionBuilder, acc| {
                                            // 1 when every bit is a known 1 (acc == 0), 0 on a
                                            // known 0, else x.
                                            let all1 = b.ins().icmp_imm_u(IntCC::Equal, acc, 0);
                                            let val = b.ins().uextend(I64, all1);
                                            let has0 = b.ins().band_imm_u(acc, 0b01);
                                            let spc = b.ins().bor(val, has0);
                                            wv(b, *dst, 0, val);
                                            ws(b, *dst, 0, spc);
                                        },
                                    },
                                );
                            }
                            (O::ReduceXor, M::FourValue, _, None) => {
                                let src_base = wide_map[src].addr(b, ptr, cldctx, 0);
                                let acc0 = b.ins().iconst(I64, 0);
                                clif_unary_reduce(
                                    b,
                                    src_size,
                                    acc0,
                                    src_base,
                                    FvUnaryReduce {
                                        // Flag: running parity. Any unknown bit settles it (x).
                                        step: |b: &mut FunctionBuilder, mask, acc, val, spc| {
                                            let pc = b.ins().popcnt(val);
                                            let par = b.ins().band_imm_u(pc, 1);
                                            let acc = b.ins().bxor(acc, par);
                                            let unk = b.ins().band_not(mask, spc);
                                            let has_unk =
                                                b.ins().icmp_imm_u(IntCC::NotEqual, unk, 0);
                                            let unk_bit = b.ins().uextend(I64, has_unk);
                                            let unk_bit = b.ins().ishl_imm_u(unk_bit, 1);
                                            (b.ins().bor(acc, unk_bit), has_unk)
                                        },
                                        finish: |b: &mut FunctionBuilder, acc| {
                                            // The parity when all known, else x.
                                            let unk = b.ins().band_imm_u(acc, 0b10);
                                            let all_known =
                                                b.ins().icmp_imm_u(IntCC::Equal, unk, 0);
                                            let spc = b.ins().uextend(I64, all_known);
                                            let par = b.ins().band_imm_u(acc, 0b01);
                                            let val = b.ins().band(par, spc);
                                            wv(b, *dst, 0, val);
                                            ws(b, *dst, 0, spc);
                                        },
                                    },
                                );
                            }
                            (O::LeadingZeros, M::TwoValue, _, Some(_)) => map!(val => @tv {
                                let shifted = if src_size.get() < 64 {
                                    b.ins().ishl_imm_u(val, (64 - src_size.get()) as i64)
                                } else {
                                    val
                                };
                                let c = b.ins().clz(shifted);
                                let is_zero = b.ins().icmp_imm_u(IntCC::Equal, val, 0);
                                let full = b.ins().iconst(I64, src_size.get() as i64);
                                let sel = b.ins().select(is_zero, full, c);
                                maskv(b, sel, dst_size.get())
                            }),
                            (O::LeadingZeros, M::FourValue, _, Some(_)) => map!(val, spc => @fv {
                                // vogls-bits::fv_leading_zeros: any x/z bit anywhere makes the whole
                                // result x; otherwise it is the two-value leading-zeros of the value
                                // plane (mirrors the two-value arm in lower_unary).
                                let known = b.ins().icmp_imm_u(IntCC::Equal, spc, mask_of(src_size.get()));
                                let shifted = if src_size.get() < 64 {
                                    b.ins().ishl_imm_u(val, (64 - src_size.get()) as i64)
                                } else {
                                    val
                                };
                                let c = b.ins().clz(shifted);
                                let is_zero = b.ins().icmp_imm_u(IntCC::Equal, val, 0);
                                let full = b.ins().iconst(I64, src_size.get() as i64);
                                let lz = b.ins().select(is_zero, full, c);
                                let lz = maskv(b, lz, dst_size.get());
                                let zero = b.ins().iconst(I64, 0);
                                let val = b.ins().select(known, lz, zero);
                                let spc_full = b.ins().iconst(I64, mask_of(dst_size.get()));
                                let spc = b.ins().select(known, spc_full, zero);
                                (val, spc)
                            }),
                            (O::LeadingZeros, M::TwoValue, _, None) => {
                                let pad = nwords(src_size.get()) * 64 - src_size.get();
                                let src_base = wide_map[src].addr(b, ptr, cldctx, 0);
                                let acc0 = b.ins().iconst(I64, 0);
                                clif_unary_reduce(
                                    b,
                                    src_size,
                                    acc0,
                                    src_base,
                                    TvUnaryReduce {
                                        // The first nonzero word settles it.
                                        step: |b: &mut FunctionBuilder, _mask, acc, w| {
                                            let c = b.ins().clz(w);
                                            let nz = b.ins().icmp_imm_u(IntCC::NotEqual, w, 0);
                                            (b.ins().iadd(acc, c), nz)
                                        },
                                        finish: |b: &mut FunctionBuilder, acc| {
                                            let lz = b.ins().iadd_imm_s(acc, -i64::from(pad));
                                            let r = maskv(b, lz, dst_size.get());
                                            wv(b, *dst, 0, r);
                                        },
                                    },
                                );
                            }
                            (O::LeadingZeros, M::FourValue, _, None) => {
                                const FOUND: i64 = 1 << 63;
                                const UNKNOWN: i64 = 1 << 62;
                                let pad = nwords(src_size.get()) * 64 - src_size.get();
                                let src_base = wide_map[src].addr(b, ptr, cldctx, 0);
                                let acc0 = b.ins().iconst(I64, 0);
                                clif_unary_reduce(
                                    b,
                                    src_size,
                                    acc0,
                                    src_base,
                                    FvUnaryReduce {
                                        step: |b: &mut FunctionBuilder, mask, acc, val, spc| {
                                            let found =
                                                b.ins().icmp_imm_s(IntCC::SignedLessThan, acc, 0);
                                            let c = b.ins().clz(val);
                                            let zero = b.ins().iconst(I64, 0);
                                            let add = b.ins().select(found, zero, c);
                                            let acc = b.ins().iadd(acc, add);

                                            let nz = b.ins().icmp_imm_u(IntCC::NotEqual, val, 0);
                                            let found_bit = b.ins().uextend(I64, nz);
                                            let found_bit = b.ins().ishl_imm_u(found_bit, 63);
                                            let unk = b.ins().band_not(mask, spc);
                                            let has_unk =
                                                b.ins().icmp_imm_u(IntCC::NotEqual, unk, 0);
                                            let unk_bit = b.ins().uextend(I64, has_unk);
                                            let unk_bit = b.ins().ishl_imm_u(unk_bit, 62);
                                            let flags = b.ins().bor(found_bit, unk_bit);
                                            (b.ins().bor(acc, flags), has_unk)
                                        },
                                        finish: |b: &mut FunctionBuilder, acc| {
                                            // The count when all known, else x.
                                            let unk = b.ins().band_imm_u(acc, UNKNOWN);
                                            let known = b.ins().icmp_imm_u(IntCC::Equal, unk, 0);
                                            let count = b.ins().band_imm_u(acc, !(FOUND | UNKNOWN));
                                            let lz = b.ins().iadd_imm_s(count, -i64::from(pad));
                                            let r = maskv(b, lz, dst_size.get());
                                            let zero = b.ins().iconst(I64, 0);
                                            let val = b.ins().select(known, r, zero);
                                            let spcmask =
                                                b.ins().iconst(I64, mask_of(dst_size.get()));
                                            let spc = b.ins().select(known, spcmask, zero);
                                            wv(b, *dst, 0, val);
                                            ws(b, *dst, 0, spc);
                                        },
                                    },
                                );
                            }

                            (O::RealNeg, _, _, _) => {
                                map!(val => @tv { let fs = b.ins().bitcast(F64, cast(), val); let r = b.ins().fneg(fs); native(b, r) })
                            }
                            (O::RealSqrt, _, _, _) => {
                                map!(val => @tv { let fs = b.ins().bitcast(F64, cast(), val); let r = b.ins().sqrt(fs); native(b, r) })
                            }
                            (O::RealFloor, _, _, _) => {
                                map!(val => @tv { let fs = b.ins().bitcast(F64, cast(), val); let r = b.ins().floor(fs); native(b, r) })
                            }
                            (O::RealCeil, _, _, _) => {
                                map!(val => @tv { let fs = b.ins().bitcast(F64, cast(), val); let r = b.ins().ceil(fs); native(b, r) })
                            }
                            (O::RealTruncate, _, _, _) => {
                                map!(val => @tv { let fs = b.ins().bitcast(F64, cast(), val); let r = b.ins().trunc(fs); native(b, r) })
                            }
                            (O::RealToLogical, _, _, _) => map!(val => @tv {
                                let fs = b.ins().bitcast(F64, cast(), val);
                                let z = b.ins().f64const(0.0);
                                let c = b.ins().fcmp(FloatCC::NotEqual, fs, z);
                                b.ins().uextend(I64, c)
                            }),
                            (O::RealToU64 | O::RealToI64, _, _, _) => map!(val => @tv {
                                // Verilog real->int rounds half AWAY from zero (bytecode uses
                                // f64::round()); CLIF has no such instr, so bias by +/-0.5 then
                                // truncate toward zero. (CLIF `nearest` is round-half-to-EVEN,
                                // which would give 2.5 -> 2, so it can't be used.)
                                let fs = b.ins().bitcast(F64, cast(), val);
                                let z = b.ins().f64const(0.0);
                                let half = b.ins().f64const(0.5);
                                let neg_half = b.ins().f64const(-0.5);
                                let is_neg = b.ins().fcmp(FloatCC::LessThan, fs, z);
                                let bias = b.ins().select(is_neg, neg_half, half);
                                let biased = b.ins().fadd(fs, bias);
                                let rounded = b.ins().trunc(biased);
                                if matches!(op, O::RealToU64) {
                                    b.ins().fcvt_to_uint_sat(I64, rounded)
                                } else {
                                    b.ins().fcvt_to_sint_sat(I64, rounded)
                                }
                            }),
                            (O::RealFromSignedDecimal, _, _, _) => map!(val => @tv {
                                // Sign-extend from the operand's declared width before the
                                // signed convert; the value word is only zero-extended to i64.
                                let se = if src_size.get() >= 64 {
                                    val
                                } else {
                                    let shb = (64 - src_size.get()) as i64;
                                    let up = b.ins().ishl_imm_u(val, shb);
                                    b.ins().sshr_imm_u(up, shb)
                                };
                                let x = b.ins().fcvt_from_sint(F64, se);
                                native(b, x)
                            }),
                            (O::RealFromUnsignedDecimal, _, _, _) => map!(val => @tv {
                                let x = b.ins().fcvt_from_uint(F64, val);
                                native(b, x)
                            }),
                            (O::RealLn, _, _, _) => {
                                map!(val => @tv self.compiler.real_shim(b, params, rc::LN, val, val))
                            }
                            (O::RealLog10, _, _, _) => {
                                map!(val => @tv self.compiler.real_shim(b, params, rc::LOG10, val, val))
                            }
                            (O::RealExp, _, _, _) => {
                                map!(val => @tv self.compiler.real_shim(b, params, rc::EXP, val, val))
                            }
                            (O::RealSin, _, _, _) => {
                                map!(val => @tv self.compiler.real_shim(b, params, rc::SIN, val, val))
                            }
                            (O::RealCos, _, _, _) => {
                                map!(val => @tv self.compiler.real_shim(b, params, rc::COS, val, val))
                            }
                            (O::RealTan, _, _, _) => {
                                map!(val => @tv self.compiler.real_shim(b, params, rc::TAN, val, val))
                            }
                            (O::RealASin, _, _, _) => {
                                map!(val => @tv self.compiler.real_shim(b, params, rc::ASIN, val, val))
                            }
                            (O::RealACos, _, _, _) => {
                                map!(val => @tv self.compiler.real_shim(b, params, rc::ACOS, val, val))
                            }
                            (O::RealATan, _, _, _) => {
                                map!(val => @tv self.compiler.real_shim(b, params, rc::ATAN, val, val))
                            }
                            (O::RealSinH, _, _, _) => {
                                map!(val => @tv self.compiler.real_shim(b, params, rc::SINH, val, val))
                            }
                            (O::RealCosH, _, _, _) => {
                                map!(val => @tv self.compiler.real_shim(b, params, rc::COSH, val, val))
                            }
                            (O::RealTanH, _, _, _) => {
                                map!(val => @tv self.compiler.real_shim(b, params, rc::TANH, val, val))
                            }
                            (O::RealASinH, _, _, _) => {
                                map!(val => @tv self.compiler.real_shim(b, params, rc::ASINH, val, val))
                            }
                            (O::RealACosH, _, _, _) => {
                                map!(val => @tv self.compiler.real_shim(b, params, rc::ACOSH, val, val))
                            }
                            (O::RealATanH, _, _, _) => {
                                map!(val => @tv self.compiler.real_shim(b, params, rc::ATANH, val, val))
                            }
                        }
                    }
                    Instruction::Binary(dst, op, lhs, rhs) => {
                        let dst_size = gl.vars.size(*dst);
                        let lhs_size = gl.vars.size(*lhs);
                        let rhs_size = gl.vars.size(*rhs);

                        macro_rules! map {
                            ($lval:ident, $rval:ident => @tv $blk:expr) => {{
                                let $lval = get(b, *lhs);
                                let $rval = get(b, *rhs);
                                let val = $blk;
                                b.def_var(vmap[dst], val);
                            }};
                            ($lval:ident, $rval:ident => @real $blk:expr) => {{
                                let $lval = get(b, *lhs);
                                let $rval = get(b, *rhs);
                                let $lval = b.ins().bitcast(F64, cast(), $lval);
                                let $rval = b.ins().bitcast(F64, cast(), $rval);
                                let val = $blk;
                                let val = b.ins().bitcast(I64, cast(), val);
                                b.def_var(vmap[dst], val);
                            }};
                            ($lval:ident, $rval:ident => @fv $blk:expr) => {{
                                let $lval = get(b, *lhs);
                                let $rval = get(b, *rhs);
                                let (val, spc) = $blk;
                                b.def_var(vmap[dst], val);
                                b.def_var(spc_map[dst], spc);
                            }};
                            // Four-Value shifts.
                            ($lval:ident, $lspc:ident, $amt:ident = $amtexpr:expr => @fv_shift $blk:expr) => {{
                                let $lval = get(b, *lhs);
                                let $lspc = spc_get(b, *lhs);
                                let ($amt, amt_known) = $amtexpr;
                                let (val, spc) = $blk;
                                let zero = b.ins().iconst(I64, 0);
                                let val = b.ins().select(amt_known, val, zero);
                                let spc = b.ins().select(amt_known, spc, zero);
                                b.def_var(vmap[dst], val);
                                b.def_var(spc_map[dst], spc);
                            }};
                            (($lval:ident, $lspc:ident), ($rval:ident, $rspc:ident) => @tv $blk:expr) => {{
                                let $lval = get(b, *lhs);
                                let $rval = get(b, *rhs);
                                let $lspc = spc_get(b, *lhs);
                                let $rspc = spc_get(b, *rhs);
                                let val = $blk;
                                b.def_var(vmap[dst], val);
                            }};
                            (($lval:ident, $lspc:ident), ($rval:ident, $rspc:ident) => @fv $blk:expr) => {{
                                let $lval = get(b, *lhs);
                                let $rval = get(b, *rhs);
                                let $lspc = spc_get(b, *lhs);
                                let $rspc = spc_get(b, *rhs);
                                let (val, spc) = $blk;
                                b.def_var(vmap[dst], val);
                                b.def_var(spc_map[dst], spc);
                            }};
                        }
                        macro_rules! bin_arith {
                            ($lhs:ident, $rhs:ident => $blk:expr, $mask:literal) => {{
                                let $lhs = get(b, *lhs);
                                let $rhs = get(b, *rhs);

                                let mut result = $blk;
                                if $mask {
                                    result = maskv(b, result, dst_size.get());
                                }

                                match lhs.mode() {
                                    LogicMode::TwoValue => b.def_var(vmap[dst], result),
                                    LogicMode::FourValue => {
                                        let lspc = spc_get(b, *lhs);
                                        let rspc = spc_get(b, *rhs);
                                        let (val, spc) = clif_fv_arith(
                                            b,
                                            result,
                                            lspc,
                                            lhs_size.get(),
                                            rspc,
                                            rhs_size.get(),
                                            dst_size.get(),
                                            None,
                                        );
                                        b.def_var(vmap[dst], val);
                                        b.def_var(spc_map[dst], spc);
                                    }
                                }
                            }};
                        }

                        let real_cmp = |b: &mut FunctionBuilder, cc: FloatCC| {
                            let lval = get(b, *lhs);
                            let rval = get(b, *rhs);
                            let lval = b.ins().bitcast(F64, cast(), lval);
                            let rval = b.ins().bitcast(F64, cast(), rval);
                            let val = b.ins().fcmp(cc, lval, rval);
                            let val = b.ins().uextend(I64, val);
                            b.def_var(vmap[dst], val);
                        };

                        // Emulate u64::unbounded_shl/shr: a shift amount >= 64 yields 0
                        // (CLIF ishl/ushr mask the amount mod 64, so guard explicitly).
                        let ushl = |b: &mut FunctionBuilder, v: Value, amt: Value| {
                            let sh = b.ins().ishl(v, amt);
                            let zero = b.ins().iconst(I64, 0);
                            let big =
                                b.ins()
                                    .icmp_imm_u(IntCC::UnsignedGreaterThanOrEqual, amt, 64);
                            b.ins().select(big, zero, sh)
                        };
                        let ushr = |b: &mut FunctionBuilder, v: Value, amt: Value| {
                            let sh = b.ins().ushr(v, amt);
                            let zero = b.ins().iconst(I64, 0);
                            let big =
                                b.ins()
                                    .icmp_imm_u(IntCC::UnsignedGreaterThanOrEqual, amt, 64);
                            b.ins().select(big, zero, sh)
                        };
                        // 1u64.unbounded_shl(amt).wrapping_sub(1): a low mask of `amt`
                        // ones, saturating to all-ones at amt >= 64.
                        let low_mask = |b: &mut FunctionBuilder, amt: Value| {
                            let one = b.ins().iconst(I64, 1);
                            let bit = ushl(b, one, amt);
                            b.ins().iadd_imm_u(bit, -1)
                        };
                        // Arithmetic shift right of a `size`-wide value by `amt`:
                        // ((v << unused) as i64).unbounded_shr(unused + amt). Sign bit is
                        // moved to bit 63, then shifted back; the count is clamped to 63
                        // so an out-of-range amount fills entirely with the sign bit.
                        // The result is not masked (callers mask).
                        let ashr = |b: &mut FunctionBuilder, v: Value, amt: Value, size: u32| {
                            let unused = (64 - size) as i64;
                            let up = b.ins().ishl_imm_u(v, unused);
                            let total = b.ins().iadd_imm_u(amt, unused);
                            let cap = b.ins().iconst(I64, 63);
                            let camt = b.ins().umin(total, cap);
                            b.ins().sshr(up, camt)
                        };
                        // Four-value shift amount: use the value word, but the whole shift
                        // collapses to all-x if the amount isn't fully known. Returns
                        // (amount, known-flag). A two-value amount is always known.
                        let shift_amount = |b: &mut FunctionBuilder,
                                            v: VariableKey,
                                            size: u32|
                         -> (Value, Value) {
                            let amt = get(b, v);
                            match v.mode() {
                                LogicMode::TwoValue => (amt, b.ins().iconst(I64, 1)),
                                LogicMode::FourValue => {
                                    let spc = spc_get(b, v);
                                    let known =
                                        b.ins().icmp_imm_u(IntCC::Equal, spc, mask_of(size));
                                    (amt, known)
                                }
                            }
                        };

                        use crate::runtime::WideCode;
                        use crate::runtime::real_code as rc;
                        use BinaryOp as O;
                        use LogicMode as M;
                        // The wide (>64 dst/lhs/rhs) path for each op runs the `wide_binop`
                        // shim over heap-layout words; the per-op arms below supply the shim
                        // opcode base and whether the rhs is a shift amount.
                        let wide_binop =
                            |compiler: &mut Compiler,
                             b: &mut FunctionBuilder,
                             wbase: WideCode,
                             is_shift: bool,
                             mode: LogicMode| {
                                let is_fv = mode.is_four_value();
                                let dsize = gl.vars.size(*dst).get();
                                let ssize = gl.vars.size(*lhs).get();

                                let lhs_ptr = compiler.value_words_ptr(
                                    b,
                                    *lhs,
                                    vmap,
                                    spc_map,
                                    wide_map,
                                    params.cldctx,
                                );
                                let rhs_ptr = if is_shift {
                                    // Pass `[amt_known, amt_val]`; a four-value amount that
                                    // isn't fully known makes the shim produce all-x. `amt` is
                                    // the low value word of the (possibly wide) shift amount.
                                    let amt = {
                                        let size = gl.vars.size(*rhs).get();
                                        if size > 64 {
                                            let off = if rhs.mode() == LogicMode::FourValue {
                                                nwords(size)
                                            } else {
                                                0
                                            };
                                            wide_load(b, ptr, params.cldctx, wide_map[rhs], off)
                                        } else {
                                            b.use_var(vmap[rhs])
                                        }
                                    };
                                    let known = if rhs.mode() == LogicMode::FourValue {
                                        let s2size = gl.vars.size(*rhs).get().min(64);
                                        let spc = if gl.vars.size(*rhs).get() > 64 {
                                            wide_load(b, ptr, params.cldctx, wide_map[rhs], 0)
                                        } else {
                                            b.use_var(spc_map[rhs])
                                        };
                                        let k =
                                            b.ins().icmp_imm_u(IntCC::Equal, spc, mask_of(s2size));
                                        b.ins().uextend(I64, k)
                                    } else {
                                        b.ins().iconst(I64, 1)
                                    };
                                    let slot = b.create_sized_stack_slot(StackSlotData::new(
                                        StackSlotKind::ExplicitSlot,
                                        16,
                                        3,
                                    ));
                                    b.ins().stack_store(ptr, known, slot, 0);
                                    b.ins().stack_store(ptr, amt, slot, 8);
                                    b.ins().stack_addr(ptr, slot, 0)
                                } else {
                                    compiler.value_words_ptr(
                                        b,
                                        *rhs,
                                        vmap,
                                        spc_map,
                                        wide_map,
                                        params.cldctx,
                                    )
                                };

                                let dst_wide = dsize > 64;
                                let dst_slot = if dst_wide {
                                    wide_map[dst]
                                } else {
                                    let words = if is_fv { 2 } else { 1 };
                                    WideLoc::Slot(b.create_sized_stack_slot(StackSlotData::new(
                                        StackSlotKind::ExplicitSlot,
                                        words * 8,
                                        3,
                                    )))
                                };
                                let dst_ptr = dst_slot.addr(b, ptr, params.cldctx, 0);

                                let cldctx = params.cldctx;
                                let fnp = b.ins().load(
                                    ptr,
                                    mem(),
                                    cldctx,
                                    (layout::CTX_FN_TABLE + layout::FN_WIDE_BINOP) as i32,
                                );
                                let mut sig = Signature::new(CallConv::SystemV);
                                sig.params.extend(
                                    [types::I32, ptr, ptr, ptr, types::I32, types::I32]
                                        .map(AbiParam::new),
                                );
                                let sr = b.import_signature(sig);
                                let opc = b.ins().iconst(types::I32, wbase.encode(is_fv) as i64);
                                let dsc = b.ins().iconst(types::I32, dsize as i64);
                                let ssc = b.ins().iconst(types::I32, ssize as i64);
                                b.ins().call_indirect(
                                    sr,
                                    fnp,
                                    &[opc, dst_ptr, lhs_ptr, rhs_ptr, dsc, ssc],
                                );

                                if !dst_wide {
                                    if is_fv {
                                        let spc = wide_load(b, ptr, params.cldctx, dst_slot, 0);
                                        let val = wide_load(b, ptr, params.cldctx, dst_slot, 1);
                                        b.def_var(spc_map[dst], spc);
                                        b.def_var(vmap[dst], val);
                                    } else {
                                        let val = wide_load(b, ptr, params.cldctx, dst_slot, 0);
                                        b.def_var(vmap[dst], val);
                                    }
                                }
                            };
                        match (
                            op,
                            dst.mode(),
                            lhs.mode(),
                            SixBitSize::from_vector_size(dst_size),
                            SixBitSize::from_vector_size(lhs_size),
                            SixBitSize::from_vector_size(rhs_size),
                        ) {
                            (O::And, M::TwoValue, _, Some(_), _, _) => {
                                map!(lhs, rhs => @tv b.ins().band(lhs, rhs))
                            }
                            (O::Or, M::TwoValue, _, Some(_), _, _) => {
                                map!(lhs, rhs => @tv b.ins().bor(lhs, rhs))
                            }
                            (O::Xor, M::TwoValue, _, Some(_), _, _) => {
                                map!(lhs, rhs => @tv b.ins().bxor(lhs, rhs))
                            }
                            (O::AndNot, M::TwoValue, _, Some(_), _, _) => {
                                map!(lhs, rhs => @tv {
                                    let and_not = b.ins().band_not(lhs, rhs);
                                    maskv(b, and_not, dst_size.get())
                                })
                            }
                            (O::OrNot, M::TwoValue, _, Some(_), _, _) => {
                                map!(lhs, rhs => @tv {
                                    let or_not = b.ins().bor_not(lhs, rhs);
                                    maskv(b, or_not, dst_size.get())
                                })
                            }
                            (O::Xnor, M::TwoValue, _, Some(_), _, _) => {
                                map!(lhs, rhs => @tv {
                                    let xnor = b.ins().bxor_not(lhs, rhs);
                                    maskv(b, xnor, dst_size.get())
                                })
                            }

                            (O::And, M::FourValue, _, Some(_), _, _) => {
                                map!((lval, lspc), (rval, rspc) => @fv {
                                    clif_fv_and(b, lval, lspc, rval, rspc)
                                })
                            }
                            (O::Or, M::FourValue, _, Some(_), _, _) => {
                                map!((lval, lspc), (rval, rspc) => @fv {
                                    clif_fv_or(b, lval, lspc, rval, rspc)
                                })
                            }
                            (O::Xor, M::FourValue, _, Some(_), _, _) => {
                                map!((lval, lspc), (rval, rspc) => @fv {
                                    clif_fv_xor(b, lval, lspc, rval, rspc)
                                })
                            }
                            (O::AndNot, M::FourValue, _, Some(size), _, _) => {
                                map!((lval, lspc), (rval, rspc) => @fv {
                                    let (val, spc) = clif_fv_andnot(b, lval, lspc, rval, rspc);
                                    let val = maskvsbs(b, val, size);
                                    let spc = maskvsbs(b, spc, size);
                                    (val, spc)
                                })
                            }
                            (O::OrNot, M::FourValue, _, Some(size), _, _) => {
                                map!((lval, lspc), (rval, rspc) => @fv {
                                    let (val, spc) = clif_fv_ornot(b, lval, lspc, rval, rspc);
                                    let val = maskvsbs(b, val, size);
                                    let spc = maskvsbs(b, spc, size);
                                    (val, spc)
                                })
                            }
                            (O::Xnor, M::FourValue, _, Some(size), _, _) => {
                                map!((lval, lspc), (rval, rspc) => @fv {
                                    let (val, spc) = clif_fv_xnor(b, lval, lspc, rval, rspc);
                                    let val = maskvsbs(b, val, size);
                                    let spc = maskvsbs(b, spc, size);
                                    (val, spc)
                                })
                            }

                            (O::And, _, _, _, _, _) => wide_binary_bitwise(
                                b,
                                wide_map,
                                dst_size,
                                ptr,
                                params,
                                *dst,
                                *lhs,
                                *rhs,
                                |b, l, r| b.ins().band(l, r),
                                clif_fv_and,
                                false,
                            ),
                            (O::Or, _, _, _, _, _) => wide_binary_bitwise(
                                b,
                                wide_map,
                                dst_size,
                                ptr,
                                params,
                                *dst,
                                *lhs,
                                *rhs,
                                |b, l, r| b.ins().bor(l, r),
                                clif_fv_or,
                                false,
                            ),
                            (O::Xor, _, _, _, _, _) => wide_binary_bitwise(
                                b,
                                wide_map,
                                dst_size,
                                ptr,
                                params,
                                *dst,
                                *lhs,
                                *rhs,
                                |b, l, r| b.ins().bxor(l, r),
                                clif_fv_xor,
                                false,
                            ),
                            (O::AndNot, _, _, _, _, _) => wide_binary_bitwise(
                                b,
                                wide_map,
                                dst_size,
                                ptr,
                                params,
                                *dst,
                                *lhs,
                                *rhs,
                                |b, l, r| b.ins().band_not(l, r),
                                clif_fv_andnot,
                                false,
                            ),
                            (O::OrNot, _, _, _, _, _) => wide_binary_bitwise(
                                b,
                                wide_map,
                                dst_size,
                                ptr,
                                params,
                                *dst,
                                *lhs,
                                *rhs,
                                |b, l, r| b.ins().bor_not(l, r),
                                clif_fv_ornot,
                                false,
                            ),
                            (O::Xnor, _, _, _, _, _) => wide_binary_bitwise(
                                b,
                                wide_map,
                                dst_size,
                                ptr,
                                params,
                                *dst,
                                *lhs,
                                *rhs,
                                |b, l, r| b.ins().bxor_not(l, r),
                                clif_fv_xnor,
                                false,
                            ),
                            (O::CopyX, M::TwoValue, _, Some(_), _, _) => {
                                map!(lhs, _rhs => @tv lhs)
                            }
                            (O::CopyX, M::FourValue, _, Some(size), _, _) => {
                                map!((lval, lspc), (rval, rspc) => @fv {
                                    let (val, spc) = clif_fv_copyx(b, lval, lspc, rval, rspc);
                                    let val = maskvsbs(b, val, size);
                                    let spc = maskvsbs(b, spc, size);
                                    (val, spc)
                                })
                            }
                            (O::CopyX, _, _, _, _, _) => wide_binary_bitwise(
                                b,
                                wide_map,
                                dst_size,
                                ptr,
                                params,
                                *dst,
                                *lhs,
                                *rhs,
                                |_b, l, _r| l,
                                clif_fv_copyx,
                                false,
                            ),
                            (O::CopyZ, M::TwoValue, _, Some(_), _, _) => {
                                map!(lhs, _rhs => @tv lhs)
                            }
                            (O::CopyZ, M::FourValue, _, Some(size), _, _) => {
                                map!((lval, lspc), (rval, rspc) => @fv {
                                    let (val, spc) = clif_fv_copyz(b, lval, lspc, rval, rspc);
                                    let val = maskvsbs(b, val, size);
                                    let spc = maskvsbs(b, spc, size);
                                    (val, spc)
                                })
                            }
                            (O::CopyZ, _, _, _, _, _) => wide_binary_bitwise(
                                b,
                                wide_map,
                                dst_size,
                                ptr,
                                params,
                                *dst,
                                *lhs,
                                *rhs,
                                |_b, l, _r| l,
                                clif_fv_copyz,
                                false,
                            ),

                            (O::ResolveWire, _, M::TwoValue, Some(size), _, _) => {
                                map!(lhs, rhs => @fv clif_tv_resolve_wire(b, lhs, rhs, size))
                            }
                            (O::ResolveWire, _, M::FourValue, Some(_), _, _) => {
                                map!((lval, lspc), (rval, rspc) => @fv
                                    clif_fv_resolve_wire(b, lval, lspc, rval, rspc)
                                )
                            }
                            (O::ResolveWire, _, M::TwoValue, None, _, _) => {
                                let dst_base = wide_map[dst].addr(b, ptr, params.cldctx, 0);
                                let lhs_base = wide_map[lhs].addr(b, ptr, params.cldctx, 0);
                                let rhs_base = wide_map[rhs].addr(b, ptr, params.cldctx, 0);
                                clif_binary_bitwise(
                                    b,
                                    dst_size,
                                    dst_base,
                                    lhs_base,
                                    rhs_base,
                                    TvFvFn {
                                        iter: |b: &mut FunctionBuilder, l, r| {
                                            clif_tv_resolve_wire(b, l, r, SixBitSize::N64)
                                        },
                                        spc_mask: true, // SPC is a xnor.
                                        val_mask: false,
                                    },
                                )
                            }
                            (O::ResolveWire, _, M::FourValue, None, _, _) => {
                                let dst_base = wide_map[dst].addr(b, ptr, params.cldctx, 0);
                                let lhs_base = wide_map[lhs].addr(b, ptr, params.cldctx, 0);
                                let rhs_base = wide_map[rhs].addr(b, ptr, params.cldctx, 0);
                                clif_binary_bitwise(
                                    b,
                                    dst_size,
                                    dst_base,
                                    lhs_base,
                                    rhs_base,
                                    FvFvFn {
                                        iter: clif_fv_resolve_wire,
                                        spc_mask: false,
                                        val_mask: false,
                                    },
                                )
                            }

                            // Two-valued drivers can never be `z`, so `wand` resolves to `and`.
                            (O::ResolveWand, M::TwoValue, _, Some(_), _, _) => {
                                map!(lhs, rhs => @tv b.ins().band(lhs, rhs))
                            }
                            (O::ResolveWand, M::FourValue, _, Some(_), _, _) => {
                                map!((lval, lspc), (rval, rspc) => @fv
                                    clif_fv_resolve_wand(b, lval, lspc, rval, rspc)
                                )
                            }
                            (O::ResolveWand, _, _, _, _, _) => wide_binary_bitwise(
                                b,
                                wide_map,
                                dst_size,
                                ptr,
                                params,
                                *dst,
                                *lhs,
                                *rhs,
                                |b, l, r| b.ins().band(l, r),
                                clif_fv_resolve_wand,
                                false,
                            ),

                            // Two-valued drivers can never be `z`, so `wor` resolves to `or`.
                            (O::ResolveWor, M::TwoValue, _, Some(_), _, _) => {
                                map!(lhs, rhs => @tv b.ins().bor(lhs, rhs))
                            }
                            (O::ResolveWor, M::FourValue, _, Some(_), _, _) => {
                                map!((lval, lspc), (rval, rspc) => @fv
                                    clif_fv_resolve_wor(b, lval, lspc, rval, rspc)
                                )
                            }
                            (O::ResolveWor, _, _, _, _, _) => wide_binary_bitwise(
                                b,
                                wide_map,
                                dst_size,
                                ptr,
                                params,
                                *dst,
                                *lhs,
                                *rhs,
                                |b, l, r| b.ins().bor(l, r),
                                clif_fv_resolve_wor,
                                false,
                            ),

                            (O::Add, _, _, Some(_), _, _) => {
                                bin_arith!(lhs, rhs => b.ins().iadd(lhs, rhs), true)
                            }
                            (O::Sub, _, _, Some(_), _, _) => {
                                bin_arith!(lhs, rhs => b.ins().isub(lhs, rhs), true)
                            }
                            (O::Multiply, _, _, Some(_), _, _) => {
                                bin_arith!(lhs, rhs => b.ins().imul(lhs, rhs), true)
                            }
                            (O::Min, _, _, Some(_), _, _) => {
                                bin_arith!(lhs, rhs => b.ins().umin(lhs, rhs), false)
                            }
                            (O::Max, _, _, Some(_), _, _) => {
                                bin_arith!(lhs, rhs => b.ins().umax(lhs, rhs), false)
                            }
                            (O::Min, M::TwoValue, _, _, _, _)
                            | (O::Max, M::TwoValue, _, _, _, _) => {
                                let is_max = matches!(op, O::Max);
                                let dst_base = wide_map[dst].addr(b, ptr, params.cldctx, 0);
                                let lhs_ptr = wide_map[lhs].addr(b, ptr, params.cldctx, 0);
                                let rhs_ptr = wide_map[rhs].addr(b, ptr, params.cldctx, 0);
                                let one = b.ins().iconst(I64, 1);
                                clif_binary_reduce(
                                    b,
                                    dst_size,
                                    one,
                                    lhs_ptr,
                                    rhs_ptr,
                                    TvReduce {
                                        step: clif_tv_leq_reduce_step,
                                        finish:
                                            |b: &mut FunctionBuilder,
                                             size: VectorSize,
                                             lhs_base,
                                             rhs_base,
                                             acc| {
                                                tv_wide_minmax(
                                                    b, size, is_max, dst_base, lhs_base, rhs_base,
                                                    acc,
                                                )
                                            },
                                    },
                                );
                            }
                            (O::Min, M::FourValue, _, _, _, _)
                            | (O::Max, M::FourValue, _, _, _, _) => {
                                let is_max = matches!(op, O::Max);
                                let dst_base = wide_map[dst].addr(b, ptr, params.cldctx, 0);
                                let lhs_ptr = wide_map[lhs].addr(b, ptr, params.cldctx, 0);
                                let rhs_ptr = wide_map[rhs].addr(b, ptr, params.cldctx, 0);
                                let acc0 = b.ins().iconst(I64, FV_CMP_ACC0);
                                clif_binary_reduce(
                                    b,
                                    dst_size,
                                    acc0,
                                    lhs_ptr,
                                    rhs_ptr,
                                    FvReduce {
                                        step: clif_fv_leq_reduce_step,
                                        finish:
                                            |b: &mut FunctionBuilder,
                                             size: VectorSize,
                                             lhs_base,
                                             rhs_base,
                                             acc| {
                                                fv_wide_minmax(
                                                    b, size, is_max, dst_base, lhs_base, rhs_base,
                                                    acc,
                                                )
                                            },
                                    },
                                );
                            }

                            // Negedge only ever has size-1 operands, so it is always narrow.
                            (O::Negedge, _, M::TwoValue, _, _, _) => {
                                map!(lhs, rhs => @tv {
                                    let and_not = b.ins().band_not(lhs, rhs);
                                    maskv(b, and_not, dst_size.get())
                                })
                            }
                            (O::Negedge, _, M::FourValue, _, _, _) => {
                                map!((lval, lspc), (rval, rspc) => @tv {
                                    clif_fv_negedge(b, lval, lspc, rval, rspc)
                                })
                            }
                            (O::CaseEquality, _, M::TwoValue, _, Some(_), _) => {
                                map!(lhs, rhs => @tv {
                                    let eq = b.ins().icmp(IntCC::Equal, lhs, rhs);
                                    b.ins().uextend(I64, eq)
                                })
                            }
                            (O::CaseEquality, _, M::TwoValue, _, _, _) => {
                                let lhs_ptr = wide_map[lhs].addr(b, ptr, params.cldctx, 0);
                                let rhs_ptr = wide_map[rhs].addr(b, ptr, params.cldctx, 0);
                                let one = b.ins().iconst(I64, 1);
                                let r = clif_binary_reduce(
                                    b,
                                    lhs_size,
                                    one,
                                    lhs_ptr,
                                    rhs_ptr,
                                    TvReduce {
                                        step: |b: &mut FunctionBuilder, acc, l, r| {
                                            let eq = b.ins().icmp(IntCC::Equal, l, r);
                                            let eq = b.ins().uextend(I64, eq);
                                            let acc = b.ins().band(acc, eq);
                                            let differ = b.ins().icmp_imm_u(IntCC::Equal, acc, 0);
                                            (acc, differ)
                                        },
                                        finish:
                                            |_b: &mut FunctionBuilder,
                                             _s: VectorSize,
                                             _l,
                                             _r,
                                             _a| {},
                                    },
                                );
                                wv(b, *dst, 0, r);
                            }
                            (O::CaseEquality, _, M::FourValue, _, Some(_), _) => {
                                map!((lval, lspc), (rval, rspc) => @tv {
                                    let vm = b.ins().icmp(IntCC::Equal, lval, rval);
                                    let sm = b.ins().icmp(IntCC::Equal, lspc, rspc);
                                    let eq = b.ins().band(vm, sm);
                                    b.ins().uextend(I64, eq)
                                })
                            }
                            (O::CaseEquality, _, M::FourValue, _, _, _) => {
                                let lhs_ptr = wide_map[lhs].addr(b, ptr, params.cldctx, 0);
                                let rhs_ptr = wide_map[rhs].addr(b, ptr, params.cldctx, 0);
                                let one = b.ins().iconst(I64, 1);
                                let r = clif_binary_reduce(
                                    b,
                                    lhs_size,
                                    one,
                                    lhs_ptr,
                                    rhs_ptr,
                                    FvReduce {
                                        step: |b: &mut FunctionBuilder,
                                               _valid_mask,
                                               acc,
                                               lv,
                                               ls,
                                               rv,
                                               rs| {
                                            let ve = b.ins().icmp(IntCC::Equal, lv, rv);
                                            let se = b.ins().icmp(IntCC::Equal, ls, rs);
                                            let both = b.ins().band(ve, se);
                                            let both = b.ins().uextend(I64, both);
                                            let acc = b.ins().band(acc, both);
                                            let differ = b.ins().icmp_imm_u(IntCC::Equal, acc, 0);
                                            (acc, differ)
                                        },
                                        finish:
                                            |_b: &mut FunctionBuilder,
                                             _s: VectorSize,
                                             _l,
                                             _r,
                                             _a| {},
                                    },
                                );
                                wv(b, *dst, 0, r);
                            }
                            // DivideX/ModulusX: operands are known; div-by-zero yields x,
                            // so gate the four-value dst on a non-zero divisor.
                            (O::DivideX, _, M::TwoValue, Some(_), _, _) => {
                                map!(lhs, rhs => @fv {
                                    let (raw, nz) = clif_tv_divx(b, lhs, rhs);
                                    clif_divx_gate(b, raw, nz, dst_size.get())
                                })
                            }
                            (O::DivideX, _, M::FourValue, Some(_), _, _) => {
                                map!((lval, lspc), (rval, rspc) => @fv {
                                    let (raw, nz) = clif_tv_divx(b, lval, rval);
                                    clif_fv_arith(b, raw, lspc, lhs_size.get(), rspc, rhs_size.get(), dst_size.get(), Some(nz))
                                })
                            }
                            (O::ModulusX, _, M::TwoValue, Some(_), _, _) => {
                                map!(lhs, rhs => @fv {
                                    let (raw, nz) = clif_tv_modx(b, lhs, rhs);
                                    clif_divx_gate(b, raw, nz, dst_size.get())
                                })
                            }
                            (O::ModulusX, _, M::FourValue, Some(_), _, _) => {
                                map!((lval, lspc), (rval, rspc) => @fv {
                                    let (raw, nz) = clif_tv_modx(b, lval, rval);
                                    clif_fv_arith(b, raw, lspc, lhs_size.get(), rspc, rhs_size.get(), dst_size.get(), Some(nz))
                                })
                            }
                            (O::Divide0, _, M::TwoValue, Some(_), _, _) => {
                                map!(lhs, rhs => @tv clif_tv_div0(b, lhs, rhs))
                            }
                            (O::Divide0, _, M::FourValue, Some(_), _, _) => {
                                map!((lval, lspc), (rval, rspc) => @fv {
                                    let raw = clif_tv_div0(b, lval, rval);
                                    clif_fv_arith(b, raw, lspc, lhs_size.get(), rspc, rhs_size.get(), dst_size.get(), None)
                                })
                            }
                            (O::Modulus0, _, M::TwoValue, Some(_), _, _) => {
                                map!(lhs, rhs => @tv clif_tv_mod0(b, lhs, rhs))
                            }
                            (O::Modulus0, _, M::FourValue, Some(_), _, _) => {
                                map!((lval, lspc), (rval, rspc) => @fv {
                                    let raw = clif_tv_mod0(b, lval, rval);
                                    clif_fv_arith(b, raw, lspc, lhs_size.get(), rspc, rhs_size.get(), dst_size.get(), None)
                                })
                            }
                            (O::UnsignedLessEqual, M::TwoValue, _, _, Some(_), Some(_)) => {
                                map!(lhs, rhs => @tv {
                                    let c = b.ins().icmp(IntCC::UnsignedLessThanOrEqual, lhs, rhs);
                                    b.ins().uextend(I64, c)
                                })
                            }
                            (O::UnsignedLessEqual, M::TwoValue, _, _, _, _) => {
                                let lhs_ptr = wide_map[lhs].addr(b, ptr, params.cldctx, 0);
                                let rhs_ptr = wide_map[rhs].addr(b, ptr, params.cldctx, 0);
                                let one = b.ins().iconst(I64, 1);
                                let r = clif_binary_reduce(
                                    b,
                                    lhs_size,
                                    one,
                                    lhs_ptr,
                                    rhs_ptr,
                                    TvReduce {
                                        step: clif_tv_leq_reduce_step,
                                        finish: noop_finalize,
                                    },
                                );
                                wv(b, *dst, 0, r);
                            }
                            (O::UnsignedLessEqual, M::FourValue, _, _, Some(_), Some(_)) => {
                                map!((lval, lspc), (rval, rspc) => @fv {
                                    let cmp = b.ins().icmp(IntCC::UnsignedLessThanOrEqual, lval, rval);
                                    let cmpv = b.ins().uextend(I64, cmp);
                                    clif_fv_arith(b, cmpv, lspc, lhs_size.get(), rspc, rhs_size.get(), dst_size.get(), None)
                                })
                            }
                            (O::UnsignedLessEqual, M::FourValue, _, _, _, _) => {
                                let lhs_ptr = wide_map[lhs].addr(b, ptr, params.cldctx, 0);
                                let rhs_ptr = wide_map[rhs].addr(b, ptr, params.cldctx, 0);
                                let acc0 = b.ins().iconst(I64, FV_CMP_ACC0);
                                let r = clif_binary_reduce(
                                    b,
                                    lhs_size,
                                    acc0,
                                    lhs_ptr,
                                    rhs_ptr,
                                    FvReduce {
                                        step: clif_fv_leq_reduce_step,
                                        finish:
                                            |_b: &mut FunctionBuilder,
                                             _s: VectorSize,
                                             _l,
                                             _r,
                                             _a| {},
                                    },
                                );
                                let (val, spc) = fv_cmp_result(b, r);
                                wv(b, *dst, 0, val);
                                ws(b, *dst, 0, spc);
                            }
                            (O::LogicalShiftLeft, M::TwoValue, _, Some(_), _, _) => {
                                map!(lhs, rhs => @tv {
                                    let sh = ushl(b, lhs, rhs);
                                    maskv(b, sh, dst_size.get())
                                })
                            }
                            (O::LogicalShiftRight, M::TwoValue, _, Some(_), _, _) => {
                                map!(lhs, rhs => @tv {
                                    // rhs is canonical, so the shifted value stays canonical.
                                    ushr(b, lhs, rhs)
                                })
                            }
                            (O::ArithmeticShiftRight, M::TwoValue, _, Some(_), _, _) => {
                                map!(lhs, rhs => @tv {
                                    let sh = ashr(b, lhs, rhs, dst_size.get());
                                    maskv(b, sh, dst_size.get())
                                })
                            }

                            (O::LogicalShiftLeft, M::FourValue, _, Some(_), _, _) => {
                                map!(lval, lspc, amt = shift_amount(b, *rhs, rhs_size.get()) => @fv_shift {
                                    // Shifted-in low bits are known zeros.
                                    let sv = ushl(b, lspc, amt);
                                    let low = low_mask(b, amt);
                                    let spc0 = b.ins().bor(sv, low);
                                    let vv = ushl(b, lval, amt);
                                    let spc = maskv(b, spc0, dst_size.get());
                                    let val = maskv(b, vv, dst_size.get());
                                    (val, spc)
                                })
                            }
                            (O::LogicalShiftRight, M::FourValue, _, Some(_), _, _) => {
                                map!(lval, lspc, amt = shift_amount(b, *rhs, rhs_size.get()) => @fv_shift {
                                    // Shifted-in high bits (the top `amt` bits of the size
                                    // window) are known zeros: low_mask(amt) << (size - amt),
                                    // with size - amt saturating to 0 so amt >= size marks
                                    // the whole window known.
                                    let sv = ushr(b, lspc, amt);
                                    let sz = b.ins().iconst(I64, dst_size.get() as i64);
                                    let diff = b.ins().isub(sz, amt);
                                    let zero = b.ins().iconst(I64, 0);
                                    let ge = b.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, amt, sz);
                                    let rem = b.ins().select(ge, zero, diff);
                                    let lm = low_mask(b, amt);
                                    let hi = ushl(b, lm, rem);
                                    let spc0 = b.ins().bor(sv, hi);
                                    let vv = ushr(b, lval, amt);
                                    let spc = maskv(b, spc0, dst_size.get());
                                    let val = maskv(b, vv, dst_size.get());
                                    (val, spc)
                                })
                            }
                            (O::ArithmeticShiftRight, M::FourValue, _, Some(_), _, _) => {
                                map!(lval, lspc, amt = shift_amount(b, *rhs, rhs_size.get()) => @fv_shift {
                                    let ssh = ashr(b, lspc, amt, dst_size.get());
                                    let spc = maskv(b, ssh, dst_size.get());
                                    let vsh = ashr(b, lval, amt, dst_size.get());
                                    let val = maskv(b, vsh, dst_size.get());
                                    (val, spc)
                                })
                            }

                            (O::Concat, M::TwoValue, _, Some(_), _, _) => {
                                map!(lhs, rhs => @tv {
                                    let hi = b.ins().ishl_imm_u(lhs, rhs_size.get() as i64);
                                    b.ins().bor(hi, rhs)
                                })
                            }
                            (O::Concat, M::FourValue, _, Some(_), _, _) => {
                                map!((lval, lspc), (rval, rspc) => @fv {
                                    let vh = b.ins().ishl_imm_u(lval, rhs_size.get() as i64);
                                    let val = b.ins().bor(vh, rval);
                                    let sh = b.ins().ishl_imm_u(lspc, rhs_size.get() as i64);
                                    let spc = b.ins().bor(sh, rspc);
                                    (val, spc)
                                })
                            }
                            // Wide `{ lhs, rhs }`: `rhs` in the low bits, `lhs` starting at
                            // bit `|rhs|`. The dst is wide; operands may be narrow (a wide
                            // result of two narrow halves), so spill via `value_words_ptr`.
                            (O::Concat, _, _, _, _, _) => {
                                let dst_base = wide_map[dst].addr(b, ptr, params.cldctx, 0);
                                let lhs_base = self.compiler.value_words_ptr(
                                    b,
                                    *lhs,
                                    vmap,
                                    spc_map,
                                    wide_map,
                                    params.cldctx,
                                );
                                let rhs_base = self.compiler.value_words_ptr(
                                    b,
                                    *rhs,
                                    vmap,
                                    spc_map,
                                    wide_map,
                                    params.cldctx,
                                );
                                clif_concat(
                                    b,
                                    is_fv(*dst),
                                    dst_base,
                                    dst_size,
                                    rhs_base,
                                    rhs_size,
                                    lhs_base,
                                    lhs_size,
                                );
                            }
                            // Real* ops are always 64-bit, so never wide.
                            (O::RealAdd, _, _, _, _, _) => {
                                map!(lhs, rhs => @real b.ins().fadd(lhs, rhs))
                            }
                            (O::RealSub, _, _, _, _, _) => {
                                map!(lhs, rhs => @real b.ins().fsub(lhs, rhs))
                            }
                            (O::RealMul, _, _, _, _, _) => {
                                map!(lhs, rhs => @real b.ins().fmul(lhs, rhs))
                            }
                            (O::RealDiv, _, _, _, _, _) => {
                                map!(lhs, rhs => @real b.ins().fdiv(lhs, rhs))
                            }
                            (O::RealPow, _, _, _, _, _) => {
                                map!(lhs, rhs => @tv self.compiler.real_shim(b, params, rc::POW, lhs, rhs))
                            }
                            (O::RealEq, _, _, _, _, _) => real_cmp(b, FloatCC::Equal),
                            (O::RealNe, _, _, _, _, _) => real_cmp(b, FloatCC::NotEqual),
                            (O::RealLt, _, _, _, _, _) => real_cmp(b, FloatCC::LessThan),
                            (O::RealLeq, _, _, _, _, _) => real_cmp(b, FloatCC::LessThanOrEqual),
                            (O::RealGt, _, _, _, _, _) => real_cmp(b, FloatCC::GreaterThan),
                            (O::RealGeq, _, _, _, _, _) => real_cmp(b, FloatCC::GreaterThanOrEqual),
                            (O::RealATan2, _, _, _, _, _) => {
                                map!(lhs, rhs => @tv self.compiler.real_shim(b, params, rc::ATAN2, lhs, rhs))
                            }
                            (O::RealHypot, _, _, _, _, _) => {
                                map!(lhs, rhs => @tv self.compiler.real_shim(b, params, rc::HYPOT, lhs, rhs))
                            }
                            (O::Add, _, _, _, _, _) => {
                                wide_binop(self.compiler, b, WideCode::Add, false, dst.mode())
                            }
                            (O::Sub, _, _, _, _, _) => {
                                wide_binop(self.compiler, b, WideCode::Sub, false, dst.mode())
                            }
                            (O::Multiply, _, _, _, _, _) => {
                                wide_binop(self.compiler, b, WideCode::Mul, false, dst.mode())
                            }
                            (O::Power, _, _, _, _, _) => {
                                wide_binop(self.compiler, b, WideCode::Pow, false, dst.mode())
                            }
                            (O::DivideX, _, _, _, _, _) => {
                                wide_binop(self.compiler, b, WideCode::DivX, false, lhs.mode())
                            }
                            (O::Divide0, _, _, _, _, _) => {
                                wide_binop(self.compiler, b, WideCode::Div0, false, lhs.mode())
                            }
                            (O::ModulusX, _, _, _, _, _) => {
                                wide_binop(self.compiler, b, WideCode::ModX, false, lhs.mode())
                            }
                            (O::Modulus0, _, _, _, _, _) => {
                                wide_binop(self.compiler, b, WideCode::Mod0, false, lhs.mode())
                            }
                            (O::LogicalShiftLeft, _, _, _, _, _) => {
                                wide_binop(self.compiler, b, WideCode::Lsl, true, dst.mode())
                            }
                            (O::LogicalShiftRight, _, _, _, _, _) => {
                                wide_binop(self.compiler, b, WideCode::Lsr, true, dst.mode())
                            }
                            (O::ArithmeticShiftRight, _, _, _, _, _) => {
                                wide_binop(self.compiler, b, WideCode::Asr, true, dst.mode())
                            }
                        }
                    }
                    Instruction::BinaryImm(dst, op, src, imm) => {
                        let dst_size = gl.vars.size(*dst);
                        let src_size = gl.vars.size(*src);
                        let imm_size = imm.size();

                        // Materialize the immediate's value and special-plane words as
                        // constants. A two-value immediate is fully known (spc = mask).
                        use vogls_bits::BitsDataRef as R;
                        let (iv, is) = match imm.as_data_ref() {
                            R::InlineTv(v) => (v as i64, mask_of(imm_size.get())),
                            R::InlineFv(spc, val) => (val as i64, spc as i64),
                            R::SeparateFv(s) => (s[1] as i64, s[0] as i64),
                            R::SeparateTv(s) => (s[0] as i64, mask_of(imm_size.get())),
                        };

                        // Like `map!` for Binary, but the rhs operand is the immediate:
                        // `$sval`/`$sspc` read the src register, `$ival`/`$ispc` are the
                        // immediate constants.
                        macro_rules! imap {
                            ($sval:ident, $ival:ident => @tv $blk:expr) => {{
                                let $sval = get(b, *src);
                                let $ival = b.ins().iconst(I64, iv);
                                let val = $blk;
                                b.def_var(vmap[dst], val);
                            }};
                            (($sval:ident, $sspc:ident), ($ival:ident, $ispc:ident) => @fv $blk:expr) => {{
                                let $sval = get(b, *src);
                                let $sspc = spc_get(b, *src);
                                let $ival = b.ins().iconst(I64, iv);
                                let $ispc = b.ins().iconst(I64, is);
                                let (val, spc) = $blk;
                                b.def_var(vmap[dst], val);
                                b.def_var(spc_map[dst], spc);
                            }};
                            // Plain two-value operand + immediate, four-value dst (for the
                            // x-injecting variants with two-value operands).
                            ($sval:ident, $ival:ident => @fv $blk:expr) => {{
                                let $sval = get(b, *src);
                                let $ival = b.ins().iconst(I64, iv);
                                let (val, spc) = $blk;
                                b.def_var(vmap[dst], val);
                                b.def_var(spc_map[dst], spc);
                            }};
                            // Four-value operand + immediate, two-value dst (for the
                            // case-equality ops, which reduce both planes to a known bit).
                            (($sval:ident, $sspc:ident), ($ival:ident, $ispc:ident) => @tv $blk:expr) => {{
                                let $sval = get(b, *src);
                                let $sspc = spc_get(b, *src);
                                let $ival = b.ins().iconst(I64, iv);
                                let $ispc = b.ins().iconst(I64, is);
                                let val = $blk;
                                b.def_var(vmap[dst], val);
                            }};
                        }

                        let mut wide_ptrs = |b: &mut FunctionBuilder| {
                            let dst_base = wide_map[dst].addr(b, ptr, params.cldctx, 0);
                            let lhs_base = wide_map[src].addr(b, ptr, params.cldctx, 0);
                            let rhs = self
                                .compiler
                                .heap_builder
                                .claim_constant(dst.mode(), imm.clone());
                            let rhs_base = b
                                .ins()
                                .iadd_imm_u(params.heap_ptr, (rhs.offset.bit_offset / 8) as i64);
                            (dst_base, lhs_base, rhs_base)
                        };

                        use crate::runtime::WideCode;
                        use BinaryImmOp as O;
                        use LogicMode as M;
                        // The wide (>64 dst/src/imm) path for each op runs the `wide_binop`
                        // shim over heap-layout words; the per-op arms below supply the shim
                        // opcode base and operand order (`swap` => the immediate is the lhs).
                        let wide_binop_imm =
                            |compiler: &mut Compiler,
                             b: &mut FunctionBuilder,
                             wbase: WideCode,
                             swap: bool,
                             mode: LogicMode| {
                                let is_fv = mode.is_four_value();
                                let dsize = gl.vars.size(*dst).get();
                                let ssize = gl.vars.size(*src).get();
                                let src_ptr = compiler.value_words_ptr(
                                    b,
                                    *src,
                                    vmap,
                                    spc_map,
                                    wide_map,
                                    params.cldctx,
                                );
                                // A wide (>64) immediate is reserved in the runtime
                                // heap (baked in at init) rather than materialized
                                // as `iconst`s into a temp stack slot. The narrow
                                // `Power`/`RevPower` path keeps the stack slot: the
                                // heap packs a small four-value constant into one
                                // word, but the shim reads the `[spc, val]` layout.
                                let imm_ptr = if ssize > 64 {
                                    let imm_ref = compiler
                                        .heap_builder
                                        .claim_constant(dst.mode(), imm.clone());
                                    b.ins().iadd_imm_u(
                                        params.heap_ptr,
                                        (imm_ref.offset.bit_offset / 8) as i64,
                                    )
                                } else {
                                    compiler.materialize_imm_slot(b, imm, is_fv)
                                };
                                let (lhs_ptr, rhs_ptr) = if swap {
                                    (imm_ptr, src_ptr)
                                } else {
                                    (src_ptr, imm_ptr)
                                };

                                let dst_wide = dsize > 64;
                                let dst_slot = if dst_wide {
                                    wide_map[dst]
                                } else {
                                    let words = if is_fv { 2 } else { 1 };
                                    WideLoc::Slot(b.create_sized_stack_slot(StackSlotData::new(
                                        StackSlotKind::ExplicitSlot,
                                        words * 8,
                                        3,
                                    )))
                                };
                                let dst_ptr = dst_slot.addr(b, ptr, params.cldctx, 0);

                                let cldctx = params.cldctx;
                                let fnp = b.ins().load(
                                    ptr,
                                    mem(),
                                    cldctx,
                                    (layout::CTX_FN_TABLE + layout::FN_WIDE_BINOP) as i32,
                                );
                                let mut sig = Signature::new(CallConv::SystemV);
                                sig.params.extend(
                                    [types::I32, ptr, ptr, ptr, types::I32, types::I32]
                                        .map(AbiParam::new),
                                );
                                let sr = b.import_signature(sig);
                                let opc = b.ins().iconst(types::I32, wbase.encode(is_fv) as i64);
                                let dsc = b.ins().iconst(types::I32, dsize as i64);
                                let ssc = b.ins().iconst(types::I32, ssize as i64);
                                b.ins().call_indirect(
                                    sr,
                                    fnp,
                                    &[opc, dst_ptr, lhs_ptr, rhs_ptr, dsc, ssc],
                                );

                                if !dst_wide {
                                    if is_fv {
                                        let spc = wide_load(b, ptr, params.cldctx, dst_slot, 0);
                                        let val = wide_load(b, ptr, params.cldctx, dst_slot, 1);
                                        b.def_var(spc_map[dst], spc);
                                        b.def_var(vmap[dst], val);
                                    } else {
                                        let val = wide_load(b, ptr, params.cldctx, dst_slot, 0);
                                        b.def_var(vmap[dst], val);
                                    }
                                }
                            };
                        match (
                            op,
                            dst.mode(),
                            src.mode(),
                            SixBitSize::from_vector_size(dst_size),
                            SixBitSize::from_vector_size(src_size),
                            SixBitSize::from_vector_size(imm_size),
                        ) {
                            (O::And, M::TwoValue, _, Some(_), _, _) => {
                                imap!(sval, ival => @tv b.ins().band(sval, ival))
                            }
                            (O::And, M::FourValue, _, Some(_), _, _) => {
                                imap!((sval, sspc), (ival, ispc) => @fv {
                                    clif_fv_and(b, sval, sspc, ival, ispc)
                                })
                            }
                            (O::And, M::TwoValue, _, _, _, _) => {
                                let (dst_base, lhs_base, rhs_base) = wide_ptrs(b);
                                clif_binary_bitwise(
                                    b,
                                    dst_size,
                                    dst_base,
                                    lhs_base,
                                    rhs_base,
                                    TvTvFn {
                                        iter: |b: &mut FunctionBuilder, l, r| b.ins().band(l, r),
                                        mask: false,
                                    },
                                );
                            }
                            (O::And, M::FourValue, _, _, _, _) => {
                                let (dst_base, lhs_base, rhs_base) = wide_ptrs(b);
                                clif_binary_bitwise(
                                    b,
                                    dst_size,
                                    dst_base,
                                    lhs_base,
                                    rhs_base,
                                    FvFvFn {
                                        iter: clif_fv_and,
                                        val_mask: false,
                                        spc_mask: false,
                                    },
                                );
                            }
                            (O::Or, M::TwoValue, _, Some(_), _, _) => {
                                imap!(sval, ival => @tv b.ins().bor(sval, ival))
                            }
                            (O::Or, M::FourValue, _, Some(_), _, _) => {
                                imap!((sval, sspc), (ival, ispc) => @fv {
                                    clif_fv_or(b, sval, sspc, ival, ispc)
                                })
                            }
                            (O::Or, M::TwoValue, _, _, _, _) => {
                                let (dst_base, lhs_base, rhs_base) = wide_ptrs(b);
                                clif_binary_bitwise(
                                    b,
                                    dst_size,
                                    dst_base,
                                    lhs_base,
                                    rhs_base,
                                    TvTvFn {
                                        iter: |b: &mut FunctionBuilder, l, r| b.ins().bor(l, r),
                                        mask: false,
                                    },
                                );
                            }
                            (O::Or, M::FourValue, _, _, _, _) => {
                                let (dst_base, lhs_base, rhs_base) = wide_ptrs(b);
                                clif_binary_bitwise(
                                    b,
                                    dst_size,
                                    dst_base,
                                    lhs_base,
                                    rhs_base,
                                    FvFvFn {
                                        iter: clif_fv_or,
                                        val_mask: false,
                                        spc_mask: false,
                                    },
                                );
                            }
                            (O::Xor, M::TwoValue, _, Some(_), _, _) => {
                                imap!(sval, ival => @tv b.ins().bxor(sval, ival))
                            }
                            (O::Xor, M::FourValue, _, Some(_), _, _) => {
                                imap!((sval, sspc), (ival, ispc) => @fv {
                                    clif_fv_xor(b, sval, sspc, ival, ispc)
                                })
                            }
                            (O::Xor, M::TwoValue, _, _, _, _) => {
                                let (dst_base, lhs_base, rhs_base) = wide_ptrs(b);
                                clif_binary_bitwise(
                                    b,
                                    dst_size,
                                    dst_base,
                                    lhs_base,
                                    rhs_base,
                                    TvTvFn {
                                        iter: |b: &mut FunctionBuilder, l, r| b.ins().bxor(l, r),
                                        mask: false,
                                    },
                                );
                            }
                            (O::Xor, M::FourValue, _, _, _, _) => {
                                let (dst_base, lhs_base, rhs_base) = wide_ptrs(b);
                                clif_binary_bitwise(
                                    b,
                                    dst_size,
                                    dst_base,
                                    lhs_base,
                                    rhs_base,
                                    FvFvFn {
                                        iter: clif_fv_xor,
                                        val_mask: false,
                                        spc_mask: false,
                                    },
                                );
                            }

                            (O::Add, M::TwoValue, _, Some(_), _, _) => imap!(sval, ival => @tv {
                                let r = b.ins().iadd(sval, ival);
                                maskv(b, r, dst_size.get())
                            }),
                            (O::Add, M::FourValue, _, Some(_), _, _) => {
                                imap!((sval, sspc), (ival, ispc) => @fv {
                                    let raw = b.ins().iadd(sval, ival);
                                    clif_fv_arith(b, raw, sspc, src_size.get(), ispc, imm_size.get(), dst_size.get(), None)
                                })
                            }
                            (O::Add, _, _, _, _, _) => {
                                wide_binop_imm(self.compiler, b, WideCode::Add, false, dst.mode())
                            }
                            // Sub: Operand - Imm.
                            (O::Sub, M::TwoValue, _, Some(_), _, _) => imap!(sval, ival => @tv {
                                let r = b.ins().isub(sval, ival);
                                maskv(b, r, dst_size.get())
                            }),
                            (O::Sub, M::FourValue, _, Some(_), _, _) => {
                                imap!((sval, sspc), (ival, ispc) => @fv {
                                    let raw = b.ins().isub(sval, ival);
                                    clif_fv_arith(b, raw, sspc, src_size.get(), ispc, imm_size.get(), dst_size.get(), None)
                                })
                            }
                            (O::Sub, _, _, _, _, _) => {
                                wide_binop_imm(self.compiler, b, WideCode::Sub, false, dst.mode())
                            }
                            // RevSub: Imm - Operand.
                            (O::RevSub, M::TwoValue, _, Some(_), _, _) => imap!(sval, ival => @tv {
                                let r = b.ins().isub(ival, sval);
                                maskv(b, r, dst_size.get())
                            }),
                            (O::RevSub, M::FourValue, _, Some(_), _, _) => {
                                imap!((sval, sspc), (ival, ispc) => @fv {
                                    let raw = b.ins().isub(ival, sval);
                                    clif_fv_arith(b, raw, sspc, src_size.get(), ispc, imm_size.get(), dst_size.get(), None)
                                })
                            }
                            (O::RevSub, _, _, _, _, _) => {
                                wide_binop_imm(self.compiler, b, WideCode::Sub, true, dst.mode())
                            }
                            (O::Multiply, M::TwoValue, _, Some(_), _, _) => {
                                imap!(sval, ival => @tv {
                                    let r = b.ins().imul(sval, ival);
                                    maskv(b, r, dst_size.get())
                                })
                            }
                            (O::Multiply, M::FourValue, _, Some(_), _, _) => {
                                imap!((sval, sspc), (ival, ispc) => @fv {
                                    let raw = b.ins().imul(sval, ival);
                                    clif_fv_arith(b, raw, sspc, src_size.get(), ispc, imm_size.get(), dst_size.get(), None)
                                })
                            }
                            (O::Multiply, _, _, _, _, _) => {
                                wide_binop_imm(self.compiler, b, WideCode::Mul, false, dst.mode())
                            }
                            // Divide/Modulus: Operand / Imm, div-by-zero yields 0.
                            (O::Divide, M::TwoValue, _, Some(_), _, _) => {
                                imap!(sval, ival => @tv clif_tv_div0(b, sval, ival))
                            }
                            (O::Divide, M::FourValue, _, Some(_), _, _) => {
                                imap!((sval, sspc), (ival, ispc) => @fv {
                                    let raw = clif_tv_div0(b, sval, ival);
                                    clif_fv_arith(b, raw, sspc, src_size.get(), ispc, imm_size.get(), dst_size.get(), None)
                                })
                            }
                            (O::Divide, _, _, _, _, _) => {
                                wide_binop_imm(self.compiler, b, WideCode::Div0, false, dst.mode())
                            }
                            (O::Modulus, M::TwoValue, _, Some(_), _, _) => {
                                imap!(sval, ival => @tv clif_tv_mod0(b, sval, ival))
                            }
                            (O::Modulus, M::FourValue, _, Some(_), _, _) => {
                                imap!((sval, sspc), (ival, ispc) => @fv {
                                    let raw = clif_tv_mod0(b, sval, ival);
                                    clif_fv_arith(b, raw, sspc, src_size.get(), ispc, imm_size.get(), dst_size.get(), None)
                                })
                            }
                            (O::Modulus, _, _, _, _, _) => {
                                wide_binop_imm(self.compiler, b, WideCode::Mod0, false, dst.mode())
                            }
                            // RevDivide0/RevModulus0: Imm / Operand, div-by-zero yields 0.
                            (O::RevDivide0, M::TwoValue, _, Some(_), _, _) => {
                                imap!(sval, ival => @tv clif_tv_div0(b, ival, sval))
                            }
                            (O::RevDivide0, M::FourValue, _, Some(_), _, _) => {
                                imap!((sval, sspc), (ival, ispc) => @fv {
                                    let raw = clif_tv_div0(b, ival, sval);
                                    clif_fv_arith(b, raw, sspc, src_size.get(), ispc, imm_size.get(), dst_size.get(), None)
                                })
                            }
                            (O::RevDivide0, _, _, _, _, _) => {
                                wide_binop_imm(self.compiler, b, WideCode::Div0, true, dst.mode())
                            }
                            (O::RevModulus0, M::TwoValue, _, Some(_), _, _) => {
                                imap!(sval, ival => @tv clif_tv_mod0(b, ival, sval))
                            }
                            (O::RevModulus0, M::FourValue, _, Some(_), _, _) => {
                                imap!((sval, sspc), (ival, ispc) => @fv {
                                    let raw = clif_tv_mod0(b, ival, sval);
                                    clif_fv_arith(b, raw, sspc, src_size.get(), ispc, imm_size.get(), dst_size.get(), None)
                                })
                            }
                            (O::RevModulus0, _, _, _, _, _) => {
                                wide_binop_imm(self.compiler, b, WideCode::Mod0, true, dst.mode())
                            }
                            // RevDivideX/RevModulusX: Imm / Operand, div-by-zero yields x.
                            // dst is always four-value; gate on a non-zero divisor (the
                            // operand). Two-value operands are fully known.
                            (O::RevDivideX, _, M::TwoValue, Some(_), _, _) => {
                                imap!(sval, ival => @fv {
                                    let (raw, nz) = clif_tv_divx(b, ival, sval);
                                    clif_divx_gate(b, raw, nz, dst_size.get())
                                })
                            }
                            (O::RevDivideX, _, M::FourValue, Some(_), _, _) => {
                                imap!((sval, sspc), (ival, ispc) => @fv {
                                    let (raw, nz) = clif_tv_divx(b, ival, sval);
                                    clif_fv_arith(b, raw, sspc, src_size.get(), ispc, imm_size.get(), dst_size.get(), Some(nz))
                                })
                            }
                            (O::RevDivideX, _, _, _, _, _) => {
                                wide_binop_imm(self.compiler, b, WideCode::DivX, true, src.mode())
                            }
                            (O::RevModulusX, _, M::TwoValue, Some(_), _, _) => {
                                imap!(sval, ival => @fv {
                                    let (raw, nz) = clif_tv_modx(b, ival, sval);
                                    clif_divx_gate(b, raw, nz, dst_size.get())
                                })
                            }
                            (O::RevModulusX, _, M::FourValue, Some(_), _, _) => {
                                imap!((sval, sspc), (ival, ispc) => @fv {
                                    let (raw, nz) = clif_tv_modx(b, ival, sval);
                                    clif_fv_arith(b, raw, sspc, src_size.get(), ispc, imm_size.get(), dst_size.get(), Some(nz))
                                })
                            }
                            (O::RevModulusX, _, _, _, _, _) => {
                                wide_binop_imm(self.compiler, b, WideCode::ModX, true, src.mode())
                            }
                            // UnsignedLessEqual: Operand <= Imm (dst is one bit).
                            (O::UnsignedLessEqual, M::TwoValue, _, _, Some(_), _) => {
                                imap!(sval, ival => @tv {
                                    let c = b.ins().icmp(IntCC::UnsignedLessThanOrEqual, sval, ival);
                                    b.ins().uextend(I64, c)
                                })
                            }
                            (O::UnsignedLessEqual, M::FourValue, _, _, Some(_), _) => {
                                imap!((sval, sspc), (ival, ispc) => @fv {
                                    let c = b.ins().icmp(IntCC::UnsignedLessThanOrEqual, sval, ival);
                                    let cmpv = b.ins().uextend(I64, c);
                                    clif_fv_arith(b, cmpv, sspc, src_size.get(), ispc, imm_size.get(), dst_size.get(), None)
                                })
                            }
                            // Wide `src <= imm` via the reduction construct.
                            (O::UnsignedLessEqual, M::TwoValue, _, _, _, _) => {
                                let (src_ptr, imm_ptr) = self.compiler.binop_imm_ptrs(
                                    b,
                                    *src,
                                    imm,
                                    dst.mode(),
                                    wide_map,
                                    params,
                                );
                                let one = b.ins().iconst(I64, 1);
                                let r = clif_binary_reduce(
                                    b,
                                    src_size,
                                    one,
                                    src_ptr,
                                    imm_ptr,
                                    TvReduce {
                                        step: |b: &mut FunctionBuilder, acc, l, r| {
                                            clif_tv_leq_reduce_step(b, acc, l, r)
                                        },
                                        finish:
                                            |_b: &mut FunctionBuilder,
                                             _s: VectorSize,
                                             _l,
                                             _r,
                                             _a| {},
                                    },
                                );
                                wv(b, *dst, 0, r);
                            }
                            (O::UnsignedLessEqual, M::FourValue, _, _, _, _) => {
                                let (src_ptr, imm_ptr) = self.compiler.binop_imm_ptrs(
                                    b,
                                    *src,
                                    imm,
                                    dst.mode(),
                                    wide_map,
                                    params,
                                );
                                let acc0 = b.ins().iconst(I64, FV_CMP_ACC0);
                                let r = clif_binary_reduce(
                                    b,
                                    src_size,
                                    acc0,
                                    src_ptr,
                                    imm_ptr,
                                    FvReduce {
                                        step: clif_fv_leq_reduce_step,
                                        finish:
                                            |_b: &mut FunctionBuilder,
                                             _s: VectorSize,
                                             _l,
                                             _r,
                                             _a| {},
                                    },
                                );
                                let (val, spc) = fv_cmp_result(b, r);
                                wv(b, *dst, 0, val);
                                ws(b, *dst, 0, spc);
                            }
                            // UnsignedGreaterEqual: Imm <= Operand, i.e. Operand >= Imm.
                            (O::UnsignedGreaterEqual, M::TwoValue, _, _, Some(_), _) => {
                                imap!(sval, ival => @tv {
                                    let c = b.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, sval, ival);
                                    b.ins().uextend(I64, c)
                                })
                            }
                            (O::UnsignedGreaterEqual, M::FourValue, _, _, Some(_), _) => {
                                imap!((sval, sspc), (ival, ispc) => @fv {
                                    let c = b.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, sval, ival);
                                    let cmpv = b.ins().uextend(I64, c);
                                    clif_fv_arith(b, cmpv, sspc, src_size.get(), ispc, imm_size.get(), dst_size.get(), None)
                                })
                            }
                            // Wide `src >= imm`, i.e. `imm <= src` (operands swapped).
                            (O::UnsignedGreaterEqual, M::TwoValue, _, _, _, _) => {
                                let (src_ptr, imm_ptr) = self.compiler.binop_imm_ptrs(
                                    b,
                                    *src,
                                    imm,
                                    dst.mode(),
                                    wide_map,
                                    params,
                                );
                                let one = b.ins().iconst(I64, 1);
                                let r = clif_binary_reduce(
                                    b,
                                    src_size,
                                    one,
                                    imm_ptr,
                                    src_ptr,
                                    TvReduce {
                                        step: clif_tv_leq_reduce_step,
                                        finish: noop_finalize,
                                    },
                                );
                                wv(b, *dst, 0, r);
                            }
                            (O::UnsignedGreaterEqual, M::FourValue, _, _, _, _) => {
                                let (src_ptr, imm_ptr) = self.compiler.binop_imm_ptrs(
                                    b,
                                    *src,
                                    imm,
                                    dst.mode(),
                                    wide_map,
                                    params,
                                );
                                let acc0 = b.ins().iconst(I64, FV_CMP_ACC0);
                                let r = clif_binary_reduce(
                                    b,
                                    src_size,
                                    acc0,
                                    imm_ptr,
                                    src_ptr,
                                    FvReduce {
                                        step: clif_fv_leq_reduce_step,
                                        finish: noop_finalize,
                                    },
                                );
                                let (val, spc) = fv_cmp_result(b, r);
                                wv(b, *dst, 0, val);
                                ws(b, *dst, 0, spc);
                            }
                            (O::Min, M::TwoValue, _, Some(_), _, _) => {
                                imap!(sval, ival => @tv b.ins().umin(sval, ival))
                            }
                            (O::Min, M::FourValue, _, Some(_), _, _) => {
                                imap!((sval, sspc), (ival, ispc) => @fv {
                                    let raw = b.ins().umin(sval, ival);
                                    clif_fv_arith(b, raw, sspc, src_size.get(), ispc, imm_size.get(), dst_size.get(), None)
                                })
                            }
                            // Wide `min(src, imm)` via the reduction construct.
                            (O::Min, M::TwoValue, _, _, _, _) => {
                                let dst_base = wide_map[dst].addr(b, ptr, params.cldctx, 0);
                                let (src_ptr, imm_ptr) = self.compiler.binop_imm_ptrs(
                                    b,
                                    *src,
                                    imm,
                                    dst.mode(),
                                    wide_map,
                                    params,
                                );
                                let one = b.ins().iconst(I64, 1);
                                clif_binary_reduce(
                                    b,
                                    dst_size,
                                    one,
                                    src_ptr,
                                    imm_ptr,
                                    TvReduce {
                                        step: clif_tv_leq_reduce_step,
                                        finish:
                                            |b: &mut FunctionBuilder,
                                             size: VectorSize,
                                             lhs_base,
                                             rhs_base,
                                             acc| {
                                                tv_wide_minmax(
                                                    b, size, false, dst_base, lhs_base, rhs_base,
                                                    acc,
                                                )
                                            },
                                    },
                                );
                            }
                            (O::Min, M::FourValue, _, _, _, _) => {
                                let dst_base = wide_map[dst].addr(b, ptr, params.cldctx, 0);
                                let (src_ptr, imm_ptr) = self.compiler.binop_imm_ptrs(
                                    b,
                                    *src,
                                    imm,
                                    dst.mode(),
                                    wide_map,
                                    params,
                                );
                                let acc0 = b.ins().iconst(I64, FV_CMP_ACC0);
                                clif_binary_reduce(
                                    b,
                                    dst_size,
                                    acc0,
                                    src_ptr,
                                    imm_ptr,
                                    FvReduce {
                                        step: clif_fv_leq_reduce_step,
                                        finish:
                                            |b: &mut FunctionBuilder,
                                             size: VectorSize,
                                             lhs_base,
                                             rhs_base,
                                             acc| {
                                                fv_wide_minmax(
                                                    b, size, false, dst_base, lhs_base, rhs_base,
                                                    acc,
                                                )
                                            },
                                    },
                                );
                            }
                            (O::Max, M::TwoValue, _, Some(_), _, _) => {
                                imap!(sval, ival => @tv b.ins().umax(sval, ival))
                            }
                            (O::Max, M::FourValue, _, Some(_), _, _) => {
                                imap!((sval, sspc), (ival, ispc) => @fv {
                                    let raw = b.ins().umax(sval, ival);
                                    clif_fv_arith(b, raw, sspc, src_size.get(), ispc, imm_size.get(), dst_size.get(), None)
                                })
                            }
                            // Wide `max(src, imm)` via the reduction construct.
                            (O::Max, M::TwoValue, _, _, _, _) => {
                                let dst_base = wide_map[dst].addr(b, ptr, params.cldctx, 0);
                                let (src_ptr, imm_ptr) = self.compiler.binop_imm_ptrs(
                                    b,
                                    *src,
                                    imm,
                                    dst.mode(),
                                    wide_map,
                                    params,
                                );
                                let one = b.ins().iconst(I64, 1);
                                clif_binary_reduce(
                                    b,
                                    dst_size,
                                    one,
                                    src_ptr,
                                    imm_ptr,
                                    TvReduce {
                                        step: clif_tv_leq_reduce_step,
                                        finish:
                                            |b: &mut FunctionBuilder,
                                             size: VectorSize,
                                             lhs_base,
                                             rhs_base,
                                             acc| {
                                                tv_wide_minmax(
                                                    b, size, true, dst_base, lhs_base, rhs_base,
                                                    acc,
                                                )
                                            },
                                    },
                                );
                            }
                            (O::Max, M::FourValue, _, _, _, _) => {
                                let dst_base = wide_map[dst].addr(b, ptr, params.cldctx, 0);
                                let (src_ptr, imm_ptr) = self.compiler.binop_imm_ptrs(
                                    b,
                                    *src,
                                    imm,
                                    dst.mode(),
                                    wide_map,
                                    params,
                                );
                                let acc0 = b.ins().iconst(I64, FV_CMP_ACC0);
                                clif_binary_reduce(
                                    b,
                                    dst_size,
                                    acc0,
                                    src_ptr,
                                    imm_ptr,
                                    FvReduce {
                                        step: clif_fv_leq_reduce_step,
                                        finish:
                                            |b: &mut FunctionBuilder,
                                             size: VectorSize,
                                             lhs_base,
                                             rhs_base,
                                             acc| {
                                                fv_wide_minmax(
                                                    b, size, true, dst_base, lhs_base, rhs_base,
                                                    acc,
                                                )
                                            },
                                    },
                                );
                            }

                            // ConcatRight: { Operand, Imm } — operand high, imm low.
                            (O::ConcatRight, M::TwoValue, _, Some(_), _, _) => {
                                imap!(sval, ival => @tv {
                                    let hi = b.ins().ishl_imm_u(sval, imm_size.get() as i64);
                                    b.ins().bor(hi, ival)
                                })
                            }
                            (O::ConcatRight, M::FourValue, _, Some(_), _, _) => {
                                imap!((sval, sspc), (ival, ispc) => @fv {
                                    let vh = b.ins().ishl_imm_u(sval, imm_size.get() as i64);
                                    let val = b.ins().bor(vh, ival);
                                    let sh = b.ins().ishl_imm_u(sspc, imm_size.get() as i64);
                                    let spc = b.ins().bor(sh, ispc);
                                    (val, spc)
                                })
                            }
                            // Wide ConcatRight { src (high), imm (low) }: the
                            // immediate is reserved in the heap via claim_constant
                            // and concatenated word-by-word from heap-layout pointers.
                            (O::ConcatRight, _, _, _, _, _) => {
                                let (dst_base, src_base, imm_base) =
                                    self.compiler.concat_operand_ptrs(
                                        b, *dst, *src, imm, vmap, spc_map, wide_map, params,
                                    );
                                clif_concat(
                                    b,
                                    dst.mode() == M::FourValue,
                                    dst_base,
                                    dst_size,
                                    imm_base,
                                    imm_size,
                                    src_base,
                                    src_size,
                                );
                            }
                            // ConcatLeft: { Imm, Operand } — imm high, operand low.
                            (O::ConcatLeft, M::TwoValue, _, Some(_), _, _) => {
                                imap!(sval, ival => @tv {
                                    let hi = b.ins().ishl_imm_u(ival, src_size.get() as i64);
                                    b.ins().bor(hi, sval)
                                })
                            }
                            (O::ConcatLeft, M::FourValue, _, Some(_), _, _) => {
                                imap!((sval, sspc), (ival, ispc) => @fv {
                                    let vh = b.ins().ishl_imm_u(ival, src_size.get() as i64);
                                    let val = b.ins().bor(vh, sval);
                                    let sh = b.ins().ishl_imm_u(ispc, src_size.get() as i64);
                                    let spc = b.ins().bor(sh, sspc);
                                    (val, spc)
                                })
                            }
                            // Wide ConcatLeft { imm (high), src (low) }.
                            (O::ConcatLeft, _, _, _, _, _) => {
                                let (dst_base, src_base, imm_base) =
                                    self.compiler.concat_operand_ptrs(
                                        b, *dst, *src, imm, vmap, spc_map, wide_map, params,
                                    );
                                clif_concat(
                                    b,
                                    dst.mode() == M::FourValue,
                                    dst_base,
                                    dst_size,
                                    src_base,
                                    src_size,
                                    imm_base,
                                    imm_size,
                                );
                            }

                            // CaseEquality (===): whole-word compare of both planes; the
                            // result is a fully-known single bit (dst is one bit).
                            (O::CaseEquality, _, M::TwoValue, _, Some(_), _) => {
                                imap!(sval, ival => @tv {
                                    let eq = b.ins().icmp(IntCC::Equal, sval, ival);
                                    b.ins().uextend(I64, eq)
                                })
                            }
                            (O::CaseEquality, _, M::FourValue, _, Some(_), _) => {
                                imap!((sval, sspc), (ival, ispc) => @tv {
                                    let vm = b.ins().icmp(IntCC::Equal, sval, ival);
                                    let sm = b.ins().icmp(IntCC::Equal, sspc, ispc);
                                    let eq = b.ins().band(vm, sm);
                                    b.ins().uextend(I64, eq)
                                })
                            }
                            // Wide `src === imm`: AND-fold word equality of the operand
                            // against the heap-reserved immediate, early-exiting.
                            (O::CaseEquality, _, M::TwoValue, _, _, _) => {
                                let (src_ptr, imm_ptr) = self.compiler.binop_imm_ptrs(
                                    b,
                                    *src,
                                    imm,
                                    src.mode(),
                                    wide_map,
                                    params,
                                );
                                let one = b.ins().iconst(I64, 1);
                                let r = clif_binary_reduce(
                                    b,
                                    src_size,
                                    one,
                                    src_ptr,
                                    imm_ptr,
                                    TvReduce {
                                        step: clif_tv_caseeq_reduce_step,
                                        finish: noop_finalize,
                                    },
                                );
                                wv(b, *dst, 0, r);
                            }
                            (O::CaseEquality, _, M::FourValue, _, _, _) => {
                                let (src_ptr, imm_ptr) = self.compiler.binop_imm_ptrs(
                                    b,
                                    *src,
                                    imm,
                                    src.mode(),
                                    wide_map,
                                    params,
                                );
                                let one = b.ins().iconst(I64, 1);
                                let r = clif_binary_reduce(
                                    b,
                                    src_size,
                                    one,
                                    src_ptr,
                                    imm_ptr,
                                    FvReduce {
                                        step: clif_fv_caseeq_reduce_step,
                                        finish: noop_finalize,
                                    },
                                );
                                wv(b, *dst, 0, r);
                            }
                            (O::CaseInequality, _, M::TwoValue, _, Some(_), _) => {
                                imap!(sval, ival => @tv {
                                    let eq = b.ins().icmp(IntCC::NotEqual, sval, ival);
                                    b.ins().uextend(I64, eq)
                                })
                            }
                            (O::CaseInequality, _, M::FourValue, _, Some(_), _) => {
                                imap!((sval, sspc), (ival, ispc) => @tv {
                                    let vm = b.ins().icmp(IntCC::NotEqual, sval, ival);
                                    let sm = b.ins().icmp(IntCC::NotEqual, sspc, ispc);
                                    let eq = b.ins().bor(vm, sm);
                                    b.ins().uextend(I64, eq)
                                })
                            }
                            // Wide `src !== imm`: the negation of `===`.
                            (O::CaseInequality, _, M::TwoValue, _, _, _) => {
                                let (src_ptr, imm_ptr) = self.compiler.binop_imm_ptrs(
                                    b,
                                    *src,
                                    imm,
                                    src.mode(),
                                    wide_map,
                                    params,
                                );
                                let one = b.ins().iconst(I64, 1);
                                let r = clif_binary_reduce(
                                    b,
                                    src_size,
                                    one,
                                    src_ptr,
                                    imm_ptr,
                                    TvReduce {
                                        step: clif_tv_caseeq_reduce_step,
                                        finish: noop_finalize,
                                    },
                                );
                                let ne = b.ins().bxor_imm_u(r, 1);
                                wv(b, *dst, 0, ne);
                            }
                            (O::CaseInequality, _, M::FourValue, _, _, _) => {
                                let (src_ptr, imm_ptr) = self.compiler.binop_imm_ptrs(
                                    b,
                                    *src,
                                    imm,
                                    src.mode(),
                                    wide_map,
                                    params,
                                );
                                let one = b.ins().iconst(I64, 1);
                                let r = clif_binary_reduce(
                                    b,
                                    src_size,
                                    one,
                                    src_ptr,
                                    imm_ptr,
                                    FvReduce {
                                        step: clif_fv_caseeq_reduce_step,
                                        finish: noop_finalize,
                                    },
                                );
                                let ne = b.ins().bxor_imm_u(r, 1);
                                wv(b, *dst, 0, ne);
                            }
                            // BitwiseCaseEquality (per-bit ===): bit = 1 iff operand and
                            // immediate agree in BOTH planes. Same-width, fully-known,
                            // two-value result.
                            (O::BitwiseCaseEquality, _, M::TwoValue, Some(dst_size), _, _) => {
                                imap!(sval, ival => @tv {
                                    let veq = b.ins().bxor_not(sval, ival);
                                    maskvsbs(b, veq, dst_size)
                                })
                            }
                            (O::BitwiseCaseEquality, _, M::FourValue, Some(dst_size), _, _) => {
                                imap!((sval, sspc), (ival, ispc) => @tv {
                                    let out = clif_fv_bitwise_ceq(b, sval, sspc, ival, ispc);
                                    maskvsbs(b, out, dst_size)
                                })
                            }
                            (O::BitwiseCaseEquality, M::TwoValue, _, _, _, _) => {
                                let (dst_base, lhs_base, rhs_base) = wide_ptrs(b);
                                clif_binary_bitwise(
                                    b,
                                    dst_size,
                                    dst_base,
                                    lhs_base,
                                    rhs_base,
                                    TvTvFn {
                                        iter: |b: &mut FunctionBuilder, l, r| {
                                            b.ins().bxor_not(l, r)
                                        },
                                        mask: true,
                                    },
                                );
                            }
                            (O::BitwiseCaseEquality, M::FourValue, _, _, _, _) => {
                                let (dst_base, lhs_base, rhs_base) = wide_ptrs(b);
                                clif_binary_bitwise(
                                    b,
                                    dst_size,
                                    dst_base,
                                    lhs_base,
                                    rhs_base,
                                    FvTvFn {
                                        iter: clif_fv_bitwise_ceq,
                                        mask: true,
                                    },
                                );
                            }
                            (O::Power, _, _, _, _, _) => {
                                wide_binop_imm(self.compiler, b, WideCode::Pow, false, dst.mode())
                            }
                            (O::RevPower, _, _, _, _, _) => {
                                wide_binop_imm(self.compiler, b, WideCode::Pow, true, dst.mode())
                            }
                        }
                    }
                    Instruction::Resize(dst, op, src) => {
                        macro_rules! map {
                            ($val:ident => @tv $blk:expr) => {{
                                let $val = get(b, *src);
                                let val = $blk;
                                b.def_var(vmap[dst], val);
                            }};
                            ($val:ident, $spc:ident => @fv $blk:expr) => {{
                                let $val = get(b, *src);
                                let $spc = spc_get(b, *src);
                                let (val, spc) = $blk;
                                b.def_var(vmap[dst], val);
                                b.def_var(spc_map[dst], spc);
                            }};
                        }

                        let dst_size = gl.vars.size(*dst);
                        let src_size = gl.vars.size(*src);
                        // Byte offset of the val plane of a wide four-value dst / src.
                        let dst_val_off = i64::from(nwords(dst_size.get()) * 8);
                        let src_val_off = i64::from(nwords(src_size.get()) * 8);

                        use LogicMode as M;
                        use ResizeOp as O;
                        match (
                            op,
                            dst.mode(),
                            SixBitSize::from_vector_size(dst_size),
                            SixBitSize::from_vector_size(src_size),
                        ) {
                            (O::Truncate, M::TwoValue, Some(dst_size), Some(_)) => {
                                map!(val => @tv maskvsbs(b, val, dst_size))
                            }
                            (O::Truncate, M::FourValue, Some(dst_size), Some(_)) => {
                                map!(val, spc => @fv {
                                    (maskvsbs(b, val, dst_size), maskvsbs(b, spc, dst_size))
                                })
                            }
                            (O::ZeroExtend, LogicMode::TwoValue, Some(_), Some(_)) => {
                                map!(val => @tv val)
                            }
                            (O::ZeroExtend, M::FourValue, Some(dst_size), Some(src_size)) => {
                                map!(val, spc => @fv {
                                    let extension_mask = dst_size.mask(u64::MAX) & !src_size.mask(u64::MAX);
                                    let spc = b.ins().bor_imm_u(spc, extension_mask as i64);
                                    (val, spc)
                                })
                            }
                            (O::SignExtend, M::TwoValue, Some(dst_size), Some(src_size)) => {
                                map!(val => @tv sign_extend(b, val, dst_size, src_size))
                            }
                            (O::SignExtend, M::FourValue, Some(dst_size), Some(src_size)) => {
                                map!(val, spc => @fv {
                                    let val = sign_extend(b, val, dst_size, src_size);
                                    let spc = sign_extend(b, spc, dst_size, src_size);
                                    (val, spc)
                                })
                            }
                            // Wide resizes, plane by plane. Four-value planes: spc words
                            // first, then val words, in both src and dst.
                            (O::Truncate, M::TwoValue, Some(dst_six), None) => {
                                let val = rv(b, *src, 0);
                                let val = maskvsbs(b, val, dst_six);
                                b.def_var(vmap[dst], val);
                            }
                            (O::Truncate, M::FourValue, Some(dst_six), None) => {
                                let val = rv(b, *src, 0);
                                let spc = rs(b, *src, 0);
                                let val = maskvsbs(b, val, dst_six);
                                let spc = maskvsbs(b, spc, dst_six);
                                b.def_var(vmap[dst], val);
                                b.def_var(spc_map[dst], spc);
                            }
                            (O::Truncate, M::TwoValue, None, None) => {
                                let dst_ptr = wide_map[dst].addr(b, ptr, cldctx, 0);
                                let src_ptr = wide_map[src].addr(b, ptr, cldctx, 0);
                                wide_truncate_plane(b, dst_ptr, dst_size.get(), src_ptr);
                            }
                            (O::Truncate, M::FourValue, None, None) => {
                                let dst_spc = wide_map[dst].addr(b, ptr, cldctx, 0);
                                let src_spc = wide_map[src].addr(b, ptr, cldctx, 0);
                                let dst_val = b.ins().iadd_imm_u(dst_spc, dst_val_off);
                                let src_val = b.ins().iadd_imm_u(src_spc, src_val_off);
                                wide_truncate_plane(b, dst_spc, dst_size.get(), src_spc);
                                wide_truncate_plane(b, dst_val, dst_size.get(), src_val);
                            }
                            // Extends from a narrow src: extend word 0 in registers, then
                            // fill the words above it.
                            (O::ZeroExtend, M::TwoValue, None, Some(_)) => {
                                let dst_ptr = wide_map[dst].addr(b, ptr, cldctx, 0);
                                let val = get(b, *src);
                                b.ins().store(mem(), val, dst_ptr, 0);
                                let zero = b.ins().iconst(I64, 0);
                                wide_fill_tail(b, dst_ptr, dst_size.get(), 1, zero);
                            }
                            (O::ZeroExtend, M::FourValue, None, Some(src_six)) => {
                                // Extended with known 0s: val 0, spc 1.
                                let dst_spc = wide_map[dst].addr(b, ptr, cldctx, 0);
                                let dst_val = b.ins().iadd_imm_u(dst_spc, dst_val_off);
                                let spc = spc_get(b, *src);
                                let spc = b.ins().bor_imm_u(spc, !src_six.mask(u64::MAX) as i64);
                                let val = get(b, *src);
                                b.ins().store(mem(), spc, dst_spc, 0);
                                b.ins().store(mem(), val, dst_val, 0);
                                let ones = b.ins().iconst(I64, -1);
                                let zero = b.ins().iconst(I64, 0);
                                wide_fill_tail(b, dst_spc, dst_size.get(), 1, ones);
                                wide_fill_tail(b, dst_val, dst_size.get(), 1, zero);
                            }
                            (O::SignExtend, M::TwoValue, None, Some(src_six)) => {
                                let dst_ptr = wide_map[dst].addr(b, ptr, cldctx, 0);
                                let val = get(b, *src);
                                let val = sign_extend(b, val, SixBitSize::N64, src_six);
                                b.ins().store(mem(), val, dst_ptr, 0);
                                let fill = b.ins().sshr_imm_u(val, 63);
                                wide_fill_tail(b, dst_ptr, dst_size.get(), 1, fill);
                            }
                            (O::SignExtend, M::FourValue, None, Some(src_six)) => {
                                // Both planes replicate their own top bit, so an x/z sign
                                // bit extends as x/z.
                                let dst_spc = wide_map[dst].addr(b, ptr, cldctx, 0);
                                let dst_val = b.ins().iadd_imm_u(dst_spc, dst_val_off);
                                let spc = spc_get(b, *src);
                                let spc = sign_extend(b, spc, SixBitSize::N64, src_six);
                                let val = get(b, *src);
                                let val = sign_extend(b, val, SixBitSize::N64, src_six);
                                b.ins().store(mem(), spc, dst_spc, 0);
                                b.ins().store(mem(), val, dst_val, 0);
                                let spc_fill = b.ins().sshr_imm_u(spc, 63);
                                let val_fill = b.ins().sshr_imm_u(val, 63);
                                wide_fill_tail(b, dst_spc, dst_size.get(), 1, spc_fill);
                                wide_fill_tail(b, dst_val, dst_size.get(), 1, val_fill);
                            }
                            // Extends from a wide src.
                            (O::ZeroExtend, M::TwoValue, None, None) => {
                                let dst_ptr = wide_map[dst].addr(b, ptr, cldctx, 0);
                                let src_ptr = wide_map[src].addr(b, ptr, cldctx, 0);
                                let zero = b.ins().iconst(I64, 0);
                                wide_extend_plane(
                                    b,
                                    dst_ptr,
                                    dst_size.get(),
                                    src_ptr,
                                    src_size.get(),
                                    zero,
                                );
                            }
                            (O::ZeroExtend, M::FourValue, None, None) => {
                                // Extended with known 0s: val 0, spc 1.
                                let dst_spc = wide_map[dst].addr(b, ptr, cldctx, 0);
                                let src_spc = wide_map[src].addr(b, ptr, cldctx, 0);
                                let dst_val = b.ins().iadd_imm_u(dst_spc, dst_val_off);
                                let src_val = b.ins().iadd_imm_u(src_spc, src_val_off);
                                let ones = b.ins().iconst(I64, -1);
                                let zero = b.ins().iconst(I64, 0);
                                wide_extend_plane(
                                    b,
                                    dst_spc,
                                    dst_size.get(),
                                    src_spc,
                                    src_size.get(),
                                    ones,
                                );
                                wide_extend_plane(
                                    b,
                                    dst_val,
                                    dst_size.get(),
                                    src_val,
                                    src_size.get(),
                                    zero,
                                );
                            }
                            (O::SignExtend, M::TwoValue, None, None) => {
                                let dst_ptr = wide_map[dst].addr(b, ptr, cldctx, 0);
                                let src_ptr = wide_map[src].addr(b, ptr, cldctx, 0);
                                let fill = wide_sign_fill(b, src_ptr, src_size.get());
                                wide_extend_plane(
                                    b,
                                    dst_ptr,
                                    dst_size.get(),
                                    src_ptr,
                                    src_size.get(),
                                    fill,
                                );
                            }
                            (O::SignExtend, M::FourValue, None, None) => {
                                // Both planes replicate their own top bit, so an x/z sign
                                // bit extends as x/z.
                                let dst_spc = wide_map[dst].addr(b, ptr, cldctx, 0);
                                let src_spc = wide_map[src].addr(b, ptr, cldctx, 0);
                                let dst_val = b.ins().iadd_imm_u(dst_spc, dst_val_off);
                                let src_val = b.ins().iadd_imm_u(src_spc, src_val_off);
                                let spc_fill = wide_sign_fill(b, src_spc, src_size.get());
                                let val_fill = wide_sign_fill(b, src_val, src_size.get());
                                wide_extend_plane(
                                    b,
                                    dst_spc,
                                    dst_size.get(),
                                    src_spc,
                                    src_size.get(),
                                    spc_fill,
                                );
                                wide_extend_plane(
                                    b,
                                    dst_val,
                                    dst_size.get(),
                                    src_val,
                                    src_size.get(),
                                    val_fill,
                                );
                            }
                            (O::Truncate, _, None, Some(_))
                            | (O::ZeroExtend | O::SignExtend, _, Some(_), None) => {
                                unreachable!("{op:?} from {src_size:?} to {dst_size:?} bits")
                            }
                        }
                    }
                    Instruction::ShiftImm(dst, op, src, amount) => {
                        macro_rules! map {
                            ($val:ident => @tv $blk:expr) => {{
                                let $val = get(b, *src);
                                let val = $blk;
                                b.def_var(vmap[dst], val);
                            }};
                            ($val:ident, $spc:ident => @fv $blk:expr) => {{
                                let $val = get(b, *src);
                                let $spc = spc_get(b, *src);
                                let (val, spc) = $blk;
                                b.def_var(vmap[dst], val);
                                b.def_var(spc_map[dst], spc);
                            }};
                        }

                        // Shifts preserve width, so dst_size == src_size. The amount is a
                        // compile-time constant: all width comparisons fold away.
                        let size = gl.vars.size(*dst).get();
                        let amount = *amount;

                        use LogicMode as M;
                        use ShiftImmOp as S;
                        // Wide (>64) shifts delegate to the multi-word lowering; each op
                        // has a `(.., _)` fallback below.
                        match (
                            op,
                            dst.mode(),
                            SixBitSize::from_vector_size(gl.vars.size(*dst)),
                        ) {
                            (S::LogicalShiftLeft, M::TwoValue, Some(_)) => map!(sv => @tv {
                                if amount >= 64 {
                                    b.ins().iconst(I64, 0)
                                } else {
                                    let sh = b.ins().ishl_imm_u(sv, amount as i64);
                                    maskv(b, sh, size)
                                }
                            }),
                            (S::LogicalShiftLeft, M::FourValue, Some(_)) => map!(sv, ss => @fv {
                                if amount >= size {
                                    // Everything shifted out: all known zeros.
                                    let z = b.ins().iconst(I64, 0);
                                    let m = b.ins().iconst(I64, mask_of(size));
                                    (z, m)
                                } else {
                                    let shv = b.ins().ishl_imm_u(sv, amount as i64);
                                    let val = maskv(b, shv, size);
                                    // Shifted-in low bits are known zeros.
                                    let shs = b.ins().ishl_imm_u(ss, amount as i64);
                                    let low = ((1u64 << amount) - 1) as i64;
                                    let s0 = b.ins().bor_imm_u(shs, low);
                                    let spc = maskv(b, s0, size);
                                    (val, spc)
                                }
                            }),
                            (S::LogicalShiftLeft, _, _) => self.compiler.emit_wide_shift_imm(
                                b, params, gl, *op, *dst, *src, amount, vmap, spc_map, wide_map,
                            ),
                            (S::LogicalShiftRight, M::TwoValue, Some(_)) => map!(sv => @tv {
                                if amount >= 64 {
                                    b.ins().iconst(I64, 0)
                                } else {
                                    b.ins().ushr_imm_u(sv, amount as i64)
                                }
                            }),
                            (S::LogicalShiftRight, M::FourValue, Some(_)) => map!(sv, ss => @fv {
                                if amount >= size {
                                    let z = b.ins().iconst(I64, 0);
                                    let m = b.ins().iconst(I64, mask_of(size));
                                    (z, m)
                                } else {
                                    let val = b.ins().ushr_imm_u(sv, amount as i64);
                                    // Shifted-in high bits are known zeros.
                                    let shs = b.ins().ushr_imm_u(ss, amount as i64);
                                    let high = (((1u64 << amount) - 1) << (size - amount)) as i64;
                                    let s0 = b.ins().bor_imm_u(shs, high);
                                    let spc = maskv(b, s0, size);
                                    (val, spc)
                                }
                            }),
                            (S::LogicalShiftRight, _, _) => self.compiler.emit_wide_shift_imm(
                                b, params, gl, *op, *dst, *src, amount, vmap, spc_map, wide_map,
                            ),
                            (S::ArithmeticShiftRight, M::TwoValue, Some(_)) => map!(sv => @tv {
                                let sh = sign_shift_right(b, sv, amount, size);
                                maskv(b, sh, size)
                            }),
                            (S::ArithmeticShiftRight, M::FourValue, Some(_)) => {
                                map!(sv, ss => @fv {
                                    // Arithmetic shift both planes (the special plane's sign
                                    // bit replicates, matching fv_shift_arith_right).
                                    let vsh = sign_shift_right(b, sv, amount, size);
                                    let val = maskv(b, vsh, size);
                                    let ssh = sign_shift_right(b, ss, amount, size);
                                    let spc = maskv(b, ssh, size);
                                    (val, spc)
                                })
                            }
                            (S::ArithmeticShiftRight, _, _) => self.compiler.emit_wide_shift_imm(
                                b, params, gl, *op, *dst, *src, amount, vmap, spc_map, wide_map,
                            ),
                        }
                    }
                    Instruction::Select(dst, cond, ..) | Instruction::SelectImm(dst, cond, ..) => {
                        let size = gl.vars.size(*dst);
                        let (truthy, falsy, kind) = match instr {
                            Instruction::Select(_, _, truthy, falsy, kind) => (
                                SelectOperand::Var(*truthy),
                                SelectOperand::Var(*falsy),
                                kind,
                            ),
                            Instruction::SelectImm(_, _, src, imm, arm, kind) => {
                                let (truthy, falsy) =
                                    arm.arms(SelectOperand::Var(*src), SelectOperand::Imm(imm));
                                (truthy, falsy, kind)
                            }
                            _ => unreachable!(),
                        };

                        // Wide immediates are read from the constant section of the heap.
                        let imm_byte_offset = match (truthy, falsy) {
                            (SelectOperand::Imm(bits), _) | (_, SelectOperand::Imm(bits))
                                if SixBitSize::from_vector_size(size).is_none() =>
                            {
                                let imm = self
                                    .compiler
                                    .heap_builder
                                    .claim_constant(dst.mode(), bits.clone());
                                Some(imm.offset.bit_offset as i64 / 8)
                            }
                            _ => None,
                        };

                        macro_rules! op_val {
                            ($op:expr) => {
                                match $op {
                                    SelectOperand::Var(v) => get(b, v),
                                    SelectOperand::Imm(bits) => {
                                        b.ins().iconst(I64, register_planes(bits).1 as i64)
                                    }
                                }
                            };
                        }
                        macro_rules! op_spc {
                            ($op:expr) => {
                                match $op {
                                    SelectOperand::Var(v) => spc_get(b, v),
                                    SelectOperand::Imm(bits) => {
                                        b.ins().iconst(I64, register_planes(bits).0 as i64)
                                    }
                                }
                            };
                        }
                        macro_rules! op_ptr {
                            ($op:expr) => {
                                match $op {
                                    SelectOperand::Var(v) => {
                                        wide_map[&v].addr(b, ptr, params.cldctx, 0)
                                    }
                                    SelectOperand::Imm(_) => {
                                        b.ins().iadd_imm_u(heap, imm_byte_offset.unwrap())
                                    }
                                }
                            };
                        }

                        // Condition is truthy i.f.f. it is `1`.
                        let mut jump_target = None;

                        let mut cond_val = get(b, *cond);
                        if cond.mode().is_four_value() {
                            let cond_spc = spc_get(b, *cond);

                            match kind {
                                SelectMerge::Merge => {
                                    let merge_bb = b.create_block();
                                    let no_merge_bb = b.create_block();
                                    let after_bb = b.create_block();

                                    b.ins().brif(cond_spc, no_merge_bb, &[], merge_bb, &[]);
                                    b.switch_to_block(merge_bb);
                                    b.set_cold_block(merge_bb);

                                    match SixBitSize::from_vector_size(size) {
                                        None => {
                                            let truthy_ptr = op_ptr!(truthy);
                                            let falsy_ptr = op_ptr!(falsy);
                                            let dst_ptr =
                                                wide_map[dst].addr(b, ptr, params.cldctx, 0);
                                            clif_binary_bitwise(
                                                b,
                                                size,
                                                dst_ptr,
                                                truthy_ptr,
                                                falsy_ptr,
                                                FvFvFn {
                                                    iter: clif_select_merge,
                                                    spc_mask: false,
                                                    val_mask: false,
                                                },
                                            );
                                        }
                                        Some(_) => {
                                            let truthy_val = op_val!(truthy);
                                            let truthy_spc = op_spc!(truthy);
                                            let falsy_val = op_val!(falsy);
                                            let falsy_spc = op_spc!(falsy);

                                            let (merge_val, merge_spc) = clif_select_merge(
                                                b, truthy_val, truthy_spc, falsy_val, falsy_spc,
                                            );

                                            b.def_var(vmap[dst], merge_val);
                                            b.def_var(spc_map[dst], merge_spc);
                                        }
                                    }

                                    b.ins().jump(after_bb, &[]);
                                    jump_target = Some(after_bb);

                                    b.switch_to_block(no_merge_bb);
                                }
                                SelectMerge::FalseOnSpecial => {
                                    cond_val = b.ins().band(cond_val, cond_spc)
                                }
                            }
                        }

                        match SixBitSize::from_vector_size(size) {
                            Some(_) => {
                                let truthy_val = op_val!(truthy);
                                let falsy_val = op_val!(falsy);
                                let val = b.ins().select(cond_val, truthy_val, falsy_val);
                                b.def_var(vmap[dst], val);
                                if dst.mode().is_four_value() {
                                    let truthy_spc = op_spc!(truthy);
                                    let falsy_spc = op_spc!(falsy);
                                    let spc = b.ins().select(cond_val, truthy_spc, falsy_spc);
                                    b.def_var(spc_map[dst], spc);
                                }
                            }
                            None => {
                                let truthy_ptr = op_ptr!(truthy);
                                let falsy_ptr = op_ptr!(falsy);
                                let src_ptr = b.ins().select(cond_val, truthy_ptr, falsy_ptr);
                                let dst_ptr = wide_map[dst].addr(b, ptr, params.cldctx, 0);
                                let words = var_words(size, dst.mode()) as u32;
                                wide_copy(b, dst_ptr, src_ptr, words);
                            }
                        }

                        if let Some(jump_target) = jump_target {
                            b.ins().jump(jump_target, &[]);
                            b.switch_to_block(jump_target);
                        }
                    }
                    // Constant-offset slice: extract dst-width bits of src at `offset`.
                    Instruction::SliceImm(dst, src, offset) => {
                        let dst_size = gl.vars.size(*dst);
                        let src_size = gl.vars.size(*src);

                        // Over-sliced. All destination bits are zero.
                        let Some(rem_src_bits) =
                            VectorSize::new(src_size.get().saturating_sub(*offset))
                        else {
                            match SixBitSize::from_vector_size(dst_size) {
                                Some(_) => {
                                    let zero = b.ins().iconst(I64, 0);
                                    b.def_var(vmap[dst], zero);
                                    if dst.mode().is_four_value() {
                                        let all_one = b.ins().iconst(I64, mask_of(dst_size.get()));
                                        b.def_var(spc_map[dst], all_one);
                                    }
                                }
                                None => wide_fill(
                                    b,
                                    ptr,
                                    params.cldctx,
                                    wide_map[dst],
                                    dst_size.get(),
                                    dst.mode(),
                                    vogls_bits::arithmetic::FvLogicValue::L0,
                                ),
                            }
                            continue;
                        };

                        let (Some(dst_size), Some(src_size)) = (
                            SixBitSize::from_vector_size(dst_size),
                            SixBitSize::from_vector_size(src_size),
                        ) else {
                            let s_size = sz(*src);
                            let slice_src = self.compiler.value_slice_src(
                                b,
                                *src,
                                vmap,
                                spc_map,
                                wide_map,
                                params.cldctx,
                            );
                            let offc = b.ins().iconst(I64, *offset as i64);
                            let one = b.ins().iconst(types::I8, 1);
                            self.compiler.emit_wide_slice(
                                b,
                                params,
                                *dst,
                                slice_src,
                                offc,
                                one,
                                s_size,
                                is_fv(*src),
                                false,
                                None,
                                vmap,
                                spc_map,
                                wide_map,
                            );
                            continue;
                        };

                        // Truncation / Zero-extend.
                        let val = get(b, *src);
                        if *offset == 0 {
                            let mut val = val;
                            if dst_size < src_size {
                                val = maskvsbs(b, val, dst_size);
                            }

                            b.def_var(vmap[dst], val);
                            if dst.mode().is_four_value() {
                                let spc = spc_get(b, *src);
                                let spc = match dst_size.cmp(&src_size) {
                                    // Truncate.
                                    cmp::Ordering::Less => maskvsbs(b, spc, dst_size),
                                    // Zero Extend.
                                    cmp::Ordering::Greater => {
                                        let fill =
                                            dst_size.mask(u64::MAX) & !src_size.mask(u64::MAX);
                                        b.ins().bor_imm_u(spc, fill as i64)
                                    }

                                    cmp::Ordering::Equal => spc,
                                };

                                b.def_var(spc_map[dst], spc);
                            }
                            continue;
                        }

                        let mut shifted_val = b.ins().ushr_imm_u(val, *offset as i64);
                        if rem_src_bits > VectorSize::from(dst_size) {
                            shifted_val = maskvsbs(b, shifted_val, dst_size);
                        }
                        b.def_var(vmap[dst], shifted_val);
                        if dst.mode().is_four_value() {
                            let spc = spc_get(b, *src);
                            let shifted_spc = b.ins().ushr_imm_u(spc, *offset as i64);
                            let shifted_spc = match dst_size.to_vector_size().cmp(&rem_src_bits) {
                                // Truncate to dst size.
                                cmp::Ordering::Less => maskvsbs(b, shifted_spc, dst_size),
                                // Extend with zeros to dst size.
                                cmp::Ordering::Greater => {
                                    let fill = dst_size.mask(u64::MAX) as i64
                                        & !mask_of(rem_src_bits.get());
                                    b.ins().bor_imm_u(shifted_spc, fill)
                                }
                                cmp::Ordering::Equal => shifted_spc,
                            };
                            b.def_var(spc_map[dst], shifted_spc);
                        }
                    }
                    Instruction::Slice(dst, src, offset) => {
                        let dst_size = gl.vars.size(*dst);
                        let src_size = gl.vars.size(*src);

                        // The offset is a signed 32-bit integer.
                        let offset_val = get(b, *offset);
                        let offset_val = sext_offset(b, offset_val);

                        // Guard (predictable branch) and fill destination with `x` if
                        // - no bit of the slice is in range (which guards against shift
                        //   overflow)
                        // - `offset` contains `x` or `z`.
                        let all_x = slice_misses(b, offset_val, src_size.get(), dst_size.get());
                        let all_x = match offset.mode() {
                            LogicMode::TwoValue => all_x,
                            LogicMode::FourValue => {
                                let offset_spc = spc_get(b, *offset);
                                let special = b.ins().icmp_imm_u(
                                    IntCC::NotEqual,
                                    offset_spc,
                                    mask_of(VSIZE_32.get()),
                                );
                                b.ins().bor(all_x, special)
                            }
                        };

                        let all_x_bb = b.create_block();
                        let slice_guarded_bb = b.create_block();
                        let done_bb = b.create_block();
                        b.ins().brif(all_x, all_x_bb, &[], slice_guarded_bb, &[]);

                        b.switch_to_block(slice_guarded_bb);
                        let (read_off, lshift) = split_signed_offset(b, offset_val);
                        match (
                            SixBitSize::from_vector_size(dst_size),
                            SixBitSize::from_vector_size(src_size),
                        ) {
                            (Some(_), Some(_)) => {
                                // Value plane.
                                let src_val = get(b, *src);
                                let dst_val = b.ins().ushr(src_val, read_off);
                                let dst_val = shift_into_place(b, dst_val, lshift, dst_size.get());
                                b.def_var(vmap[dst], dst_val);
                                // Special plane.
                                let src_spc = match src.mode() {
                                    LogicMode::TwoValue => {
                                        b.ins().iconst(I64, mask_of(src_size.get()))
                                    }
                                    LogicMode::FourValue => spc_get(b, *src),
                                };
                                let dst_spc = b.ins().ushr(src_spc, read_off);
                                let dst_spc = shift_into_place(b, dst_spc, lshift, dst_size.get());
                                b.def_var(spc_map[dst], dst_spc);
                            }
                            _ => {
                                if sz(*dst) > 64 {
                                    let s_size = sz(*src);
                                    let off = rv(b, *offset, 0);
                                    let off_known = if is_fv(*offset) {
                                        let os = rs(b, *offset, 0);
                                        b.ins().icmp_imm_u(IntCC::Equal, os, mask_of(sz(*offset)))
                                    } else {
                                        b.ins().iconst(types::I8, 1)
                                    };
                                    let slice_src = self.compiler.value_slice_src(
                                        b,
                                        *src,
                                        vmap,
                                        spc_map,
                                        wide_map,
                                        params.cldctx,
                                    );
                                    self.compiler.emit_wide_slice(
                                        b,
                                        params,
                                        *dst,
                                        slice_src,
                                        off,
                                        off_known,
                                        s_size,
                                        is_fv(*src),
                                        true,
                                        None,
                                        vmap,
                                        spc_map,
                                        wide_map,
                                    );
                                } else {
                                    let d_size = sz(*dst);
                                    let s_size = sz(*src);
                                    let src_nwords = nwords(s_size);
                                    let loc = wide_map[src];
                                    let off_known = if is_fv(*offset) {
                                        let os = rs(b, *offset, 0);
                                        b.ins().icmp_imm_u(IntCC::Equal, os, mask_of(sz(*offset)))
                                    } else {
                                        b.ins().iconst(types::I8, 1)
                                    };
                                    let (val_ptr, spc_ptr) = if is_fv(*src) {
                                        let vp = loc.addr(b, ptr, params.cldctx, src_nwords);
                                        let sp = loc.addr(b, ptr, params.cldctx, 0);
                                        (vp, Some(sp))
                                    } else {
                                        let vp = loc.addr(b, ptr, params.cldctx, 0);
                                        (vp, None)
                                    };
                                    let (val, spc) = dyn_slice_read(
                                        b, val_ptr, spc_ptr, read_off, off_known, s_size, d_size, 0,
                                    );
                                    let val = shift_into_place(b, val, lshift, d_size);
                                    let spc = shift_into_place(b, spc, lshift, d_size);
                                    wv(b, *dst, 0, val);
                                    ws(b, *dst, 0, spc);
                                }
                            }
                        }
                        b.ins().jump(done_bb, &[]);

                        // Guard condition. Output is all `x`.
                        b.switch_to_block(all_x_bb);
                        match SixBitSize::from_vector_size(dst_size) {
                            Some(_) => {
                                let zero = b.ins().iconst(I64, 0);
                                b.def_var(vmap[dst], zero);
                                b.def_var(spc_map[dst], zero);
                            }
                            None => wide_fill(
                                b,
                                ptr,
                                params.cldctx,
                                wide_map[dst],
                                dst_size.get(),
                                dst.mode(),
                                FvLogicValue::X,
                            ),
                        }
                        b.ins().jump(done_bb, &[]);

                        b.switch_to_block(done_bb);
                    }
                    Instruction::LastUpdateTime(dst, signal) => {
                        let rt = info.rt_signal_map[signal];
                        let &idx = self
                            .compiler
                            .info
                            .lupdt_indexes
                            .get(&rt)
                            .expect("Should have been populated in a prepass.");
                        let lat = params.last_active_time;
                        let t = b.ins().load(I64, mem(), lat, (idx * 8) as i32);
                        b.def_var(vmap[dst], t);
                    }
                    Instruction::Intrinsic(dst, op, items) => {
                        let dst_size = gl.vars.size(*dst);
                        match op.as_ref() {
                            IntrinsicOp::Time => {
                                let t = params.time;
                                b.def_var(vmap[dst], t);
                            }
                            IntrinsicOp::Finish => {
                                let one = b.ins().iconst(I32, 1);
                                b.ins().return_(&[one]);
                                // Subsequent (dead) instructions land in a fresh block.
                                let dead = b.create_block();
                                b.switch_to_block(dead);
                            }
                            IntrinsicOp::Display(fmt) => {
                                let idx = self.compiler.intern_fmt(fmt);
                                self.compiler
                                    .emit_fmt_call(b, params, vmap, spc_map, wide_map, items, idx);
                                let z = b.ins().iconst(I64, 0);
                                b.def_var(vmap[dst], z);
                            }
                            IntrinsicOp::Assert(fmt) => {
                                let cond = if items[0].mode() == LogicMode::FourValue {
                                    let cv = b.use_var(vmap[&items[0]]);
                                    let cs = b.use_var(spc_map[&items[0]]);
                                    b.ins().band(cs, cv)
                                } else {
                                    b.use_var(vmap[&items[0]])
                                };
                                let fail = b.create_block();
                                let cont = b.create_block();
                                b.ins().brif(cond, cont, &[], fail, &[]);
                                b.switch_to_block(fail);
                                let idx = self.compiler.intern_fmt(fmt);
                                self.compiler.emit_fmt_call(
                                    b,
                                    params,
                                    vmap,
                                    spc_map,
                                    wide_map,
                                    &items[1..],
                                    idx,
                                );
                                let two = b.ins().iconst(I32, 2);
                                b.ins().return_(&[two]);
                                b.switch_to_block(cont);
                                let z = b.ins().iconst(I64, 0);
                                b.def_var(vmap[dst], z);
                            }
                            IntrinsicOp::Random(kind) => {
                                use vogls_ir::RandomKind as RK;
                                let off = match kind {
                                    RK::Uniform => layout::FN_RTL_UNIFORM,
                                    RK::Normal => layout::FN_RTL_NORMAL,
                                    RK::Exponential => layout::FN_RTL_EXPONENTIAL,
                                    RK::Poisson => layout::FN_RTL_POISSON,
                                    RK::ChiSquare => layout::FN_RTL_CHI_SQUARE,
                                    RK::T => layout::FN_RTL_T,
                                    RK::Erlang => layout::FN_RTL_ERLANG,
                                };
                                let cldctx = params.cldctx;
                                let fn_ptr = b.ins().load(
                                    ptr,
                                    mem(),
                                    cldctx,
                                    (layout::CTX_FN_TABLE + off) as i32,
                                );
                                let world =
                                    b.ins().load(ptr, mem(), cldctx, layout::CTX_WORLD as i32);
                                // seed + distribution params, each passed as i32, then the io ptr.
                                let mut args = Vec::new();
                                let mut sig = Signature::new(CallConv::SystemV);
                                for item in items.iter() {
                                    let v = get(b, *item);
                                    let v32 = b.ins().ireduce(I32, v);
                                    args.push(v32);
                                    sig.params.push(AbiParam::new(I32));
                                }
                                args.push(world);
                                sig.params.push(AbiParam::new(ptr));
                                sig.returns.push(AbiParam::new(I64));
                                let sr = b.import_signature(sig);
                                let call = b.ins().call_indirect(sr, fn_ptr, &args);
                                let r = b.inst_results(call)[0];
                                b.def_var(vmap[dst], r);
                                // The shim returns a fully-known packed result; for a
                                // four-value dst mark the whole value known (else spc stays
                                // 0 => the draw reads back as all-x).
                                if dst.mode().is_four_value() {
                                    let known = b.ins().iconst(I64, mask_of(dst_size.get()));
                                    b.def_var(spc_map[dst], known);
                                }
                            }
                            IntrinsicOp::ReadMem(rm) => {
                                let (heap_ref, signal, mode) = info.heap_ref(rm.signal);
                                let idx = self.compiler.read_mems.len();
                                self.compiler.read_mems.push(ClifReadMem {
                                    heap_ref,
                                    signal,
                                    inner: (**rm).clone(),
                                });
                                let cldctx = params.cldctx;
                                let heap = params.heap_ptr;
                                let heap_len =
                                    b.ins()
                                        .load(I64, mem(), cldctx, layout::CTX_HEAP_LEN as i32);
                                let mode_c = b
                                    .ins()
                                    .iconst(types::I8, i64::from(mode == LogicMode::FourValue));
                                let base =
                                    b.ins()
                                        .load(ptr, mem(), cldctx, layout::CTX_READMEMS as i32);
                                let entry = b
                                    .ins()
                                    .iadd_imm_u(base, (idx * layout::READMEM_ENTRY_SIZE) as i64);
                                let readmem_ptr =
                                    b.ins().load(ptr, mem(), cldctx, layout::CTX_READMEM as i32);
                                let mut sig = Signature::new(CallConv::SystemV);
                                sig.params.extend(
                                    [ptr, I64, types::I8, ptr, ptr, ptr, ptr, ptr, I64]
                                        .map(AbiParam::new),
                                );
                                sig.returns.push(AbiParam::new(types::I8));
                                let sr = b.import_signature(sig);
                                let call = b.ins().call_indirect(
                                    sr,
                                    readmem_ptr,
                                    &[
                                        heap,
                                        heap_len,
                                        mode_c,
                                        entry,
                                        cldctx,
                                        params.schedule,
                                        params.listening,
                                        params.last_active_time,
                                        params.time,
                                    ],
                                );
                                // The shim stored the error in the cold context: end the
                                // simulation with an error.
                                let failed = b.inst_results(call)[0];
                                let fail = b.create_block();
                                let cont = b.create_block();
                                b.ins().brif(failed, fail, &[], cont, &[]);
                                b.switch_to_block(fail);
                                let two = b.ins().iconst(I32, 2);
                                b.ins().return_(&[two]);
                                b.switch_to_block(cont);
                                let z = b.ins().iconst(I64, 0);
                                b.def_var(vmap[dst], z);
                            }
                            IntrinsicOp::BlackBox => {
                                let size = gl.vars.size(*dst);
                                match SixBitSize::from_vector_size(size) {
                                    Some(_) => {
                                        let v = get(b, items[0]);
                                        b.def_var(vmap[dst], v);
                                        if dst.mode().is_four_value() {
                                            let s = spc_get(b, items[0]);
                                            b.def_var(spc_map[dst], s);
                                        }
                                    }
                                    None => {
                                        let dst_ptr = wide_map[dst].addr(b, ptr, params.cldctx, 0);
                                        let src_ptr =
                                            wide_map[&items[0]].addr(b, ptr, params.cldctx, 0);
                                        let nwords = var_words(size, dst.mode()) as u32;
                                        wide_copy(b, dst_ptr, src_ptr, nwords);
                                    }
                                }
                            }
                            IntrinsicOp::SetTimeFormat(fmt) => {
                                let idx = self.compiler.time_fmts.len();
                                self.compiler.time_fmts.push(fmt.clone());
                                let cldctx = params.cldctx;
                                let idx = b.ins().iconst(types::I64, idx as u64 as i64);
                                let off = offset_of!(ColdContextT, fn_table)
                                    + offset_of!(FnTable, set_time_format);
                                let fn_ptr = b.ins().load(ptr, mem(), cldctx, off as i32);
                                let mut sig = Signature::new(CallConv::SystemV);
                                sig.params.extend([ptr, I64].map(AbiParam::new));
                                let sr = b.import_signature(sig);
                                b.ins().call_indirect(sr, fn_ptr, &[cldctx, idx]);
                                let z = b.ins().iconst(I64, 0);
                                b.def_var(vmap[dst], z);
                            }

                            IntrinsicOp::TestPlusargs => {
                                let cldctx = params.cldctx;
                                let name = items[0];
                                let name_ptr = self
                                    .compiler
                                    .value_words_ptr(b, name, vmap, spc_map, wide_map, cldctx);
                                let size = gl.vars.size(name).get();
                                let size = b.ins().iconst(I64, i64::from(size));
                                let four_value = b
                                    .ins()
                                    .iconst(I64, i64::from(name.mode() == LogicMode::FourValue));
                                let off = offset_of!(ColdContextT, fn_table)
                                    + offset_of!(FnTable, test_plusargs);
                                let fn_ptr = b.ins().load(ptr, mem(), cldctx, off as i32);
                                let mut sig = Signature::new(CallConv::SystemV);
                                sig.params.extend([ptr, ptr, I64, I64].map(AbiParam::new));
                                sig.returns.push(AbiParam::new(I64));
                                let sr = b.import_signature(sig);
                                let call = b.ins().call_indirect(
                                    sr,
                                    fn_ptr,
                                    &[cldctx, name_ptr, size, four_value],
                                );
                                let found = b.inst_results(call)[0];
                                b.def_var(vmap[dst], found);
                            }

                            // VCD dump intrinsics ($dumpfile/$dumpvars/$dumpoff/$dumpon) are
                            // a bytecode-only feature; the compiled backends (this one and
                            // the C transpiler) do not emit VCD. Fail cleanly at compile
                            // time rather than executing a machine trap.
                            IntrinsicOp::VcdOpenFile(_)
                            | IntrinsicOp::VcdAppendModule(_)
                            | IntrinsicOp::VcdPause
                            | IntrinsicOp::VcdResume => {
                                panic!("cranelift backend: VCD dump intrinsics are not supported")
                            }
                        }
                    }
                    Instruction::Probe(dst, signal, Offset::Constant(offset), _) => {
                        let dst_size = gl.vars.size(*dst);
                        let signal_size = gl.signals[*signal].size;

                        // A wide dst needs the multi-word extraction; the inline path
                        // below reads into a single-word (<=64) dst.
                        if SixBitSize::from_vector_size(dst_size).is_none() {
                            let (href, _rt, mode) = info.heap_ref(*signal);
                            let heap = params.heap_ptr;
                            let base = href.offset.bit_offset / 64;
                            let s_size = gl.signals[*signal].size.get();
                            let d_size = sz(*dst);
                            if *offset == 0 && d_size == s_size {
                                let n = nwords(d_size);
                                let words = if is_fv(*dst) { 2 * n } else { n };
                                let src_ptr = b.ins().iadd_imm_u(heap, (base * 8) as i64);
                                let dst_ptr = wide_map[dst].addr(b, ptr, params.cldctx, 0);
                                wide_copy(b, dst_ptr, src_ptr, words);
                            } else {
                                let slice_src = self.compiler.signal_slice_src(
                                    b,
                                    heap,
                                    href.offset.to_ref(signal_size),
                                    mode,
                                );
                                let offc = b.ins().iconst(I64, *offset as i64);
                                let one = b.ins().iconst(types::I8, 1);
                                let src_is_fv = mode == LogicMode::FourValue;
                                self.compiler.emit_wide_slice(
                                    b, params, *dst, slice_src, offc, one, s_size, src_is_fv,
                                    false, None, vmap, spc_map, wide_map,
                                );
                            }
                            continue;
                        }

                        let (href, _rt, mode) = info.heap_ref(*signal);
                        let heap = params.heap_ptr;
                        if mode == LogicMode::TwoValue {
                            let bit = href.offset.bit_offset + *offset as usize;
                            let word = bit / 64;
                            let shift = bit % 64;
                            let loaded = b.ins().load(I64, mem(), heap, (word * 8) as i32);
                            let shifted = if shift == 0 {
                                loaded
                            } else {
                                b.ins().ushr_imm_u(loaded, shift as i64)
                            };
                            // The slice may straddle a 64-bit word boundary (e.g. a
                            // 64-bit probe at offset 2 of a 66-bit signal): pull the
                            // high bits from the next word. shift > 0 here, so the
                            // left shift (64 - shift) is in 1..=63.
                            let shifted = if shift + dst_size.get() as usize > 64 {
                                let next = b.ins().load(I64, mem(), heap, ((word + 1) * 8) as i32);
                                let hi = b.ins().ishl_imm_u(next, (64 - shift) as i64);
                                b.ins().bor(shifted, hi)
                            } else {
                                shifted
                            };
                            let r = maskv(b, shifted, dst_size.get());
                            b.def_var(vmap[dst], r);
                        } else if *offset == 0 && dst_size == signal_size {
                            // Whole-signal probe: dst width matches the signal's storage.
                            let (val, spc) = fv_load(b, heap, href, dst_size.get());
                            b.def_var(vmap[dst], val);
                            b.def_var(spc_map[dst], spc);
                        } else {
                            // Four-value probe at a constant bit offset. The heap layout
                            // depends on the signal's own size: packed (<=32), split
                            // spc/val words (33..=64), or separate spc/val regions (>64).
                            let s_size = signal_size.get();
                            let d_mask = mask_of(dst_size.get());
                            let off = *offset as usize;
                            let base = href.offset.bit_offset;
                            if s_size <= 32 {
                                let word = base / 64;
                                let shift = base % 64;
                                let loaded = b.ins().load(I64, mem(), heap, (word * 8) as i32);
                                let s0 = b.ins().ushr_imm_u(loaded, (shift + off) as i64);
                                let spc = b.ins().band_imm_u(s0, d_mask);
                                let v0 = b
                                    .ins()
                                    .ushr_imm_u(loaded, (shift + s_size as usize + off) as i64);
                                let val = b.ins().band_imm_u(v0, d_mask);
                                b.def_var(vmap[dst], val);
                                b.def_var(spc_map[dst], spc);
                            } else if s_size <= 64 {
                                let word = base / 64;
                                let sw = b.ins().load(I64, mem(), heap, (word * 8) as i32);
                                let vw = b.ins().load(I64, mem(), heap, ((word + 1) * 8) as i32);
                                let s0 = b.ins().ushr_imm_u(sw, off as i64);
                                let spc = b.ins().band_imm_u(s0, d_mask);
                                let v0 = b.ins().ushr_imm_u(vw, off as i64);
                                let val = b.ins().band_imm_u(v0, d_mask);
                                b.def_var(vmap[dst], val);
                                b.def_var(spc_map[dst], spc);
                            } else {
                                let src_nwords = nwords(s_size);
                                let base_ptr = b.ins().iadd_imm_u(heap, ((base / 64) * 8) as i64);
                                let val_ptr = b
                                    .ins()
                                    .iadd_imm_u(base_ptr, (src_nwords as usize * 8) as i64);
                                let one = b.ins().iconst(types::I8, 1);
                                let offc = b.ins().iconst(I64, off as i64);
                                let (val, spc) = dyn_slice_read(
                                    b,
                                    val_ptr,
                                    Some(base_ptr),
                                    offc,
                                    one,
                                    s_size,
                                    dst_size.get(),
                                    0,
                                );
                                b.def_var(vmap[dst], val);
                                b.def_var(spc_map[dst], spc);
                            }
                        }
                    }
                    Instruction::Probe(dst, signal, Offset::Variable(offset), bounds) => {
                        let dst_size = gl.vars.size(*dst);
                        let signal_size = gl.signals[*signal].size;
                        let offset_size = gl.vars.size(*offset);

                        let (href, _rt, mode) = info.heap_ref(*signal);
                        let heap = params.heap_ptr;
                        let src_nwords = nwords(signal_size.get());
                        let base_word = href.offset.bit_offset / 64;
                        // The offset is a signed 32-bit integer.
                        let off = get(b, *offset);
                        let off = sext_offset(b, off);

                        let elem = match bounds {
                            SignalBounds::Constant(_) => None,
                            SignalBounds::Variable {
                                offset: elem_offset,
                                ..
                            } => {
                                let elem = get(b, *elem_offset);
                                let known = if elem_offset.mode().is_four_value() {
                                    let es = spc_get(b, *elem_offset);
                                    let mask = mask_of(gl.vars.size(*elem_offset).get());
                                    Some(b.ins().icmp_imm_u(IntCC::Equal, es, mask))
                                } else {
                                    None
                                };
                                Some((elem, known))
                            }
                        };
                        let slice_bounds = clif_slice_bounds(b, *bounds, signal_size, elem);

                        // Like Slice: the whole result is x if the offset is fully out of
                        // range, or (four-value offset) the offset has any x/z bit. Guard
                        // it with an explicit (predictable) branch so the in-range extract
                        // needs no per-read oob/known selects.
                        let all_x = slice_misses(b, off, signal_size.get(), dst_size.get());
                        let all_x = if offset.mode().is_four_value() {
                            let os = spc_get(b, *offset);
                            let special =
                                b.ins()
                                    .icmp_imm_u(IntCC::NotEqual, os, mask_of(offset_size.get()));
                            b.ins().bor(all_x, special)
                        } else {
                            all_x
                        };
                        // Also all `x` if the slice misses the bounds.
                        let all_x = match slice_bounds {
                            Some((lower, end)) => {
                                let slice_end = b.ins().iadd_imm_s(off, dst_size.get() as i64);
                                let below =
                                    b.ins().icmp(IntCC::SignedLessThanOrEqual, slice_end, lower);
                                let above = b.ins().icmp(IntCC::SignedGreaterThanOrEqual, off, end);
                                let empty =
                                    b.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, lower, end);
                                let missed = b.ins().bor(below, above);
                                let missed = b.ins().bor(missed, empty);
                                b.ins().bor(all_x, missed)
                            }
                            None => all_x,
                        };

                        let all_x_bb = b.create_block();
                        let probe_bb = b.create_block();
                        let done_bb = b.create_block();
                        b.ins().brif(all_x, all_x_bb, &[], probe_bb, &[]);

                        // Offset in range: read dst_size bits at `off`. The guard is
                        // shared, but a wide dst needs the multi-word extraction.
                        b.switch_to_block(probe_bb);
                        let (read_off, lshift) = split_signed_offset(b, off);
                        if SixBitSize::from_vector_size(dst_size).is_none() {
                            let slice_src = self.compiler.signal_slice_src(
                                b,
                                heap,
                                href.offset.to_ref(signal_size),
                                mode,
                            );
                            let off_known = if is_fv(*offset) {
                                let os = rs(b, *offset, 0);
                                b.ins().icmp_imm_u(IntCC::Equal, os, mask_of(sz(*offset)))
                            } else {
                                b.ins().iconst(types::I8, 1)
                            };
                            let src_is_fv = mode == LogicMode::FourValue;
                            // The shim takes inclusive bounds.
                            let wide_bounds = slice_bounds
                                .map(|(lower, end)| (lower, b.ins().iadd_imm_s(end, -1)));
                            self.compiler.emit_wide_slice(
                                b,
                                params,
                                *dst,
                                slice_src,
                                off,
                                off_known,
                                signal_size.get(),
                                src_is_fv,
                                true,
                                wide_bounds,
                                vmap,
                                spc_map,
                                wide_map,
                            );
                        } else if mode == LogicMode::FourValue && signal_size.get() <= 32 {
                            // Packed four-value signal: spc | (val << s_size) in one word.
                            // val/spc share the word, so a plain shift past the field pulls
                            // in the other plane's bits; mask any partial overhang past
                            // s_size to x (spc=0) with the in-range mask.
                            let d_mask = mask_of(dst_size.get());
                            let bshift = (href.offset.bit_offset % 64) as i64;
                            let word = href.offset.bit_offset / 64;
                            let loaded = b.ins().load(I64, mem(), heap, (word * 8) as i32);
                            let base_off = b.ins().iadd_imm_u(read_off, bshift);
                            let s0 = b.ins().ushr(loaded, base_off);
                            let spc_raw = b.ins().band_imm_u(s0, d_mask);
                            let val_off = b
                                .ins()
                                .iadd_imm_u(read_off, bshift + signal_size.get() as i64);
                            let v0 = b.ins().ushr(loaded, val_off);
                            let val_raw = b.ins().band_imm_u(v0, d_mask);
                            // in-range mask: off<=diff ? mask : mask>>(off-diff). The read may
                            // be wider than the signal, so `diff` is signed.
                            let diff = i64::from(signal_size.get()) - i64::from(dst_size.get());
                            let le =
                                b.ins()
                                    .icmp_imm_s(IntCC::SignedLessThanOrEqual, read_off, diff);
                            let mc = b.ins().iconst(I64, d_mask);
                            let over = b.ins().iadd_imm_s(read_off, -diff);
                            let sh = b.ins().ushr(mc, over);
                            let inr = b.ins().select(le, mc, sh);
                            let val = b.ins().band(val_raw, inr);
                            let spc = b.ins().band(spc_raw, inr);
                            let val = shift_into_place(b, val, lshift, dst_size.get());
                            let spc = shift_into_place(b, spc, lshift, dst_size.get());
                            b.def_var(vmap[dst], val);
                            b.def_var(spc_map[dst], spc);
                        } else {
                            let base_ptr = b.ins().iadd_imm_u(heap, (base_word * 8) as i64);
                            let (val_ptr, spc_ptr) = if mode == LogicMode::FourValue {
                                let vp = b
                                    .ins()
                                    .iadd_imm_u(base_ptr, (src_nwords as usize * 8) as i64);
                                (vp, Some(base_ptr))
                            } else {
                                (base_ptr, None)
                            };
                            // The branch already handled a fully-out-of-range/unknown
                            // offset, so read with off_known = true.
                            let known = b.ins().iconst(types::I8, 1);
                            let (val, spc) = dyn_slice_read(
                                b,
                                val_ptr,
                                spc_ptr,
                                read_off,
                                known,
                                signal_size.get(),
                                dst_size.get(),
                                (href.offset.bit_offset % 64) as u32,
                            );
                            let val = shift_into_place(b, val, lshift, dst_size.get());
                            let spc = shift_into_place(b, spc, lshift, dst_size.get());
                            b.def_var(vmap[dst], val);
                            b.def_var(spc_map[dst], spc);
                        }
                        if let (Some((lower, end)), Some(_)) =
                            (slice_bounds, SixBitSize::from_vector_size(dst_size))
                        {
                            // The bits of the slice outside the bounds are `x`. The guard
                            // ensured the slice overlaps the bounds, so `1 <= width <= 64`.
                            let start = b.ins().smax(lower, off);
                            let slice_end = b.ins().iadd_imm_s(off, dst_size.get() as i64);
                            let stop = b.ins().smin(end, slice_end);
                            let lo = b.ins().isub(start, off);
                            let width = b.ins().isub(stop, start);
                            let ones = b.ins().iconst(I64, -1);
                            let c64 = b.ins().iconst(I64, 64);
                            let inv_width = b.ins().isub(c64, width);
                            let in_bounds = b.ins().ushr(ones, inv_width);
                            let in_bounds = b.ins().ishl(in_bounds, lo);
                            let val = b.use_var(vmap[dst]);
                            let spc = b.use_var(spc_map[dst]);
                            let val = b.ins().band(val, in_bounds);
                            let spc = b.ins().band(spc, in_bounds);
                            b.def_var(vmap[dst], val);
                            b.def_var(spc_map[dst], spc);
                        }
                        b.ins().jump(done_bb, &[]);

                        // Guard condition. Output is all `x`.
                        b.switch_to_block(all_x_bb);
                        match SixBitSize::from_vector_size(dst_size) {
                            Some(_) => {
                                let zero = b.ins().iconst(I64, 0);
                                b.def_var(vmap[dst], zero);
                                b.def_var(spc_map[dst], zero);
                            }
                            None => wide_fill(
                                b,
                                ptr,
                                params.cldctx,
                                wide_map[dst],
                                dst_size.get(),
                                dst.mode(),
                                vogls_bits::arithmetic::FvLogicValue::X,
                            ),
                        }
                        b.ins().jump(done_bb, &[]);

                        b.switch_to_block(done_bb);
                    }
                    Instruction::ScheduleDrive(dst, signal, src, offset, bounds, region) => {
                        use LogicMode as M;

                        // The dummy result.
                        let zero = b.ins().iconst(I64, 0);
                        b.def_var(vmap[dst], zero);

                        let src_size = gl.vars.size(*src);
                        let signal_size = gl.signals[*signal].size;
                        let (_, rt, _) = info.heap_ref(*signal);
                        let region_index = *region as usize - 1;
                        let done = b.create_block();

                        // The written bits `lsb..lsb + width` of the signal, which are the bits
                        // `rel..rel + width` of the source.
                        let (lsb, width, rel) = match offset {
                            Offset::Constant(offset) => (
                                b.ins().iconst(I64, i64::from(*offset)),
                                b.ins().iconst(I64, i64::from(src_size.get())),
                                b.ins().iconst(I64, 0),
                            ),
                            Offset::Variable(offset_key) => {
                                // The offset is a signed 32-bit integer, so the write may start
                                // before the signal.
                                let offset = get(b, *offset_key);
                                let offset = sext_offset(b, offset);
                                let elem = match bounds {
                                    SignalBounds::Constant(_) => None,
                                    SignalBounds::Variable {
                                        offset: elem_offset,
                                        ..
                                    } => {
                                        let elem = get(b, *elem_offset);
                                        let known = if elem_offset.mode().is_four_value() {
                                            let es = spc_get(b, *elem_offset);
                                            let mask = mask_of(gl.vars.size(*elem_offset).get());
                                            Some(b.ins().icmp_imm_u(IntCC::Equal, es, mask))
                                        } else {
                                            None
                                        };
                                        Some((elem, known))
                                    }
                                };
                                let (lower, end) =
                                    match clif_slice_bounds(b, *bounds, signal_size, elem) {
                                        Some(bounds) => bounds,
                                        None => (
                                            b.ins().iconst(I64, 0),
                                            b.ins().iconst(I64, signal_size.get() as i64),
                                        ),
                                    };
                                let drive_end = b.ins().iadd_imm_s(offset, src_size.get() as i64);
                                let lo = b.ins().smax(offset, lower);
                                let hi = b.ins().smin(drive_end, end);
                                let empty = b.ins().icmp(IntCC::SignedGreaterThanOrEqual, lo, hi);
                                let skip = if offset_key.mode().is_four_value() {
                                    let os = spc_get(b, *offset_key);
                                    let mask = mask_of(gl.vars.size(*offset_key).get());
                                    let special = b.ins().icmp_imm_u(IntCC::NotEqual, os, mask);
                                    b.ins().bor(empty, special)
                                } else {
                                    empty
                                };
                                let write = b.create_block();
                                b.ins().brif(skip, done, &[], write, &[]);
                                b.switch_to_block(write);

                                let width = b.ins().isub(hi, lo);
                                let rel = b.ins().isub(lo, offset);
                                (lo, width, rel)
                            }
                        };

                        // Inline data, see `RegionWrite::data`, holds no bits above the width:
                        // the commit compares and detects edges on whole words. A constant offset
                        // writes the whole source, a variable one a clipped part of it.
                        let mask_to_width = |b: &mut FunctionBuilder, v| match offset {
                            Offset::Constant(_) => match SixBitSize::from_vector_size(src_size) {
                                Some(size) => maskvsbs(b, v, size),
                                None => unreachable!("a constant offset writes all of a wide source"),
                            },
                            Offset::Variable(_) => maskv_dyn(b, v, width),
                        };

                        match (src.mode(), SixBitSize::from_vector_size(src_size)) {
                            (M::TwoValue, Some(_)) => {
                                let value = get(b, *src);
                                let data = b.ins().ushr(value, rel);
                                let data = mask_to_width(b, data);
                                self.compiler.emit_region_write_push(
                                    b,
                                    params.schedule,
                                    region_index,
                                    data,
                                    rt,
                                    lsb,
                                    width,
                                );
                            }
                            (M::FourValue, Some(_)) if src_size.get() <= 32 => {
                                let spc = spc_get(b, *src);
                                let spc = b.ins().ushr(spc, rel);
                                let spc = mask_to_width(b, spc);
                                let val = get(b, *src);
                                let val = b.ins().ushr(val, rel);
                                let val = mask_to_width(b, val);
                                let val = b.ins().ishl_imm_u(val, 32);
                                let data = b.ins().bor(spc, val);
                                self.compiler.emit_region_write_push(
                                    b,
                                    params.schedule,
                                    region_index,
                                    data,
                                    rt,
                                    lsb,
                                    width,
                                );
                            }
                            _ => {
                                // The source is in words: two-valued data wider than a register,
                                // or four-valued data wider than the inline 32 bits. A variable
                                // offset can clip it down to inline data.
                                let is_fv = src.mode().is_four_value();
                                let src_nwords = nwords(src_size.get());
                                let src_ptr = self
                                    .compiler
                                    .value_words_ptr(b, *src, vmap, spc_map, wide_map, cldctx);
                                let inline_limit = if is_fv { 32 } else { 64 };

                                let inline_bb = b.create_block();
                                let spill_bb = b.create_block();
                                let push_bb = b.create_block();
                                let data = b.append_block_param(push_bb, I64);
                                let fits = b.ins().icmp_imm_u(
                                    IntCC::UnsignedLessThanOrEqual,
                                    width,
                                    inline_limit,
                                );
                                b.ins().brif(fits, inline_bb, &[], spill_bb, &[]);

                                // Only a clipped write, of a dynamic width, fits inline.
                                b.switch_to_block(inline_bb);
                                let word = super::emit_load_bits(b, src_ptr, src_nwords, rel);
                                let word = maskv_dyn(b, word, width);
                                let inline = if is_fv {
                                    let val_ptr =
                                        b.ins().iadd_imm_u(src_ptr, i64::from(src_nwords * 8));
                                    let val = super::emit_load_bits(b, val_ptr, src_nwords, rel);
                                    let val = maskv_dyn(b, val, width);
                                    let spc = word;
                                    let val = b.ins().ishl_imm_u(val, 32);
                                    b.ins().bor(spc, val)
                                } else {
                                    word
                                };
                                b.ins().jump(push_bb, &[inline.into()]);

                                b.switch_to_block(spill_bb);
                                let index = self.compiler.emit_region_write_spill(
                                    b,
                                    params.schedule,
                                    region_index,
                                    src_ptr,
                                    src_nwords,
                                    if is_fv { 2 } else { 1 },
                                    rel,
                                    width,
                                );
                                b.ins().jump(push_bb, &[index.into()]);

                                b.switch_to_block(push_bb);
                                self.compiler.emit_region_write_push(
                                    b,
                                    params.schedule,
                                    region_index,
                                    data,
                                    rt,
                                    lsb,
                                    width,
                                );
                            }
                        }
                        b.ins().jump(done, &[]);
                        b.switch_to_block(done);
                    }
                    Instruction::Drive(dst, signal, src, Offset::Constant(offset), _) => {
                        let src_size = gl.vars.size(*src);
                        let signal_size = gl.signals[*signal].size;

                        let (heap_ref, rt, _mode) = info.heap_ref(*signal);
                        let base_offset = heap_ref.offset.bit_offset;
                        let heap_ptr = params.heap_ptr;
                        let heap_offset = base_offset + *offset as usize;
                        let woff = heap_offset / 64;
                        let boff = heap_offset % 64;

                        let conditions = self
                            .compiler
                            .watch_map
                            .map()
                            .get(signal)
                            .cloned()
                            .unwrap_or_default();

                        // Wake all the edge listeners, group-by-group.
                        // Since watchers is pre-sorted, the conditions are the same in contiguous
                        // chunks.
                        let mut prev_condition = None;
                        let mut condition_index = conditions.start;
                        while condition_index < conditions.end {
                            let (condition, _) =
                                self.compiler.watch_map.watchers()[condition_index];
                            if Some(condition) == prev_condition {
                                condition_index += 1;
                                continue;
                            }
                            prev_condition = Some(condition);

                            match condition.edge {
                                WatchEdge::Any { .. } => {
                                    condition_index += 1;
                                    continue;
                                }
                                WatchEdge::Posedge | WatchEdge::Negedge
                                    if condition.offset < *offset
                                        || condition.offset >= *offset + src_size.get() =>
                                {
                                    condition_index += 1;
                                    continue;
                                }

                                WatchEdge::Posedge | WatchEdge::Negedge => {
                                    let relative_offset = condition.offset - *offset;

                                    let cond = match src.mode() {
                                        M::TwoValue => {
                                            let old_value = load_bit(
                                                b,
                                                heap_ptr,
                                                base_offset as u64 + condition.offset as u64,
                                            );

                                            let new_value =
                                                match SixBitSize::from_vector_size(src_size) {
                                                    None => {
                                                        let src_ptr = wide_map[src].addr(
                                                            b,
                                                            ptr,
                                                            params.cldctx,
                                                            0,
                                                        );
                                                        load_bit(b, src_ptr, relative_offset.into())
                                                    }
                                                    Some(size) => {
                                                        let value = get(b, *src);
                                                        extract_value_bit(
                                                            b,
                                                            value,
                                                            size,
                                                            relative_offset as u8,
                                                        )
                                                    }
                                                };

                                            if condition.edge == WatchEdge::Posedge {
                                                b.ins().band_not(new_value, old_value)
                                            } else {
                                                b.ins().band_not(old_value, new_value)
                                            }
                                        }
                                        M::FourValue => {
                                            let (old_spc, old_val) = load_fv_bit(
                                                b,
                                                signal_size,
                                                heap_ptr,
                                                base_offset as u64 + condition.offset as u64,
                                            );

                                            let (new_spc, new_val) =
                                                match SixBitSize::from_vector_size(src_size) {
                                                    None => {
                                                        let src_ptr = wide_map[src].addr(
                                                            b,
                                                            ptr,
                                                            params.cldctx,
                                                            0,
                                                        );
                                                        let spc_bit = relative_offset as u64;
                                                        let val_bit =
                                                            HeapAlignment::spc_offset_to_val_offset(
                                                                src_size, spc_bit,
                                                            );
                                                        (
                                                            load_bit(b, src_ptr, spc_bit),
                                                            load_bit(b, src_ptr, val_bit),
                                                        )
                                                    }
                                                    Some(size) => {
                                                        let new_spc = spc_get(b, *src);
                                                        let new_val = get(b, *src);
                                                        let new_spc = extract_value_bit(
                                                            b,
                                                            new_spc,
                                                            size,
                                                            relative_offset as u8,
                                                        );
                                                        let new_val = extract_value_bit(
                                                            b,
                                                            new_val,
                                                            size,
                                                            relative_offset as u8,
                                                        );
                                                        (new_spc, new_val)
                                                    }
                                                };

                                            if condition.edge == WatchEdge::Posedge {
                                                clif_fv_negedge(
                                                    b, new_val, new_spc, old_val, old_spc,
                                                )
                                            } else {
                                                clif_fv_negedge(
                                                    b, old_val, old_spc, new_val, new_spc,
                                                )
                                            }
                                        }
                                    };

                                    clif_conditional_wake_listeners(
                                        self.compiler,
                                        params,
                                        b,
                                        cond,
                                        &mut condition_index,
                                    );
                                }
                            }
                        }

                        let is_entire_signal = *offset == 0 && src_size == signal_size;

                        use LogicMode as M;
                        let mask = match (src.mode(), SixBitSize::from_vector_size(src_size)) {
                            (M::TwoValue, Some(size)) => {
                                let new_value = get(b, *src);
                                clif_constant_misaligned_sbs_drive(
                                    b,
                                    new_value,
                                    heap_ptr,
                                    heap_offset as u64,
                                    size,
                                )
                            }
                            (M::FourValue, Some(size))
                                if is_entire_signal && size <= SixBitSize::N32 =>
                            {
                                let old_word =
                                    b.ins().load(I64, mem(), heap_ptr, (woff * 8) as i32);
                                let mut old_value = old_word;
                                if boff != 0 {
                                    old_value = b.ins().ushr_imm_u(old_value, boff as i64);
                                }

                                let val_offset =
                                    HeapAlignment::spc_offset_to_val_offset(size.into(), 0);
                                let component_mask = (1u64 << size as u32) - 1;
                                let old_spc = b.ins().band_imm_u(old_value, component_mask as i64);
                                let old_val = b.ins().ushr_imm_u(old_value, val_offset as i64);
                                let old_val = b.ins().band_imm_u(old_val, component_mask as i64);

                                let vsrc_spc = spc_get(b, *src);
                                let vsrc_val = get(b, *src);

                                let mask_spc = b.ins().bxor(vsrc_spc, old_spc);
                                let mask_val = b.ins().bxor(vsrc_val, old_val);
                                let mask = b.ins().bor(mask_spc, mask_val);

                                let word_mask = 1u64.unbounded_shl(size as u32 * 2).wrapping_sub(1);
                                let old_word_masked =
                                    b.ins().band_imm_u(old_word, (!(word_mask << boff)) as i64);
                                let vsrc_spc_shifted = if boff == 0 {
                                    vsrc_spc
                                } else {
                                    b.ins().ishl_imm_u(vsrc_spc, boff as i64)
                                };
                                let vsrc_val_shifted = b
                                    .ins()
                                    .ishl_imm_u(vsrc_val, (boff + val_offset as usize) as i64);
                                let new_word = b.ins().bor(old_word_masked, vsrc_spc_shifted);
                                let new_word = b.ins().bor(new_word, vsrc_val_shifted);
                                b.ins().store(mem(), new_word, heap_ptr, (woff * 8) as i32);
                                mask
                            }
                            (M::FourValue, Some(_)) if is_entire_signal => {
                                assert_eq!(boff, 0);

                                let old_spc = b.ins().load(I64, mem(), heap_ptr, (woff * 8) as i32);
                                let old_val = b.ins().load(
                                    I64,
                                    mem(),
                                    params.heap_ptr,
                                    ((woff + 1) * 8) as i32,
                                );

                                let vsrc_spc = spc_get(b, *src);
                                let vsrc_val = get(b, *src);

                                let mask_spc = b.ins().bxor(vsrc_spc, old_spc);
                                let mask_val = b.ins().bxor(vsrc_val, old_val);
                                let mask = b.ins().bor(mask_spc, mask_val);

                                b.ins().store(mem(), vsrc_spc, heap_ptr, (woff * 8) as i32);
                                b.ins().store(
                                    mem(),
                                    vsrc_val,
                                    params.heap_ptr,
                                    ((woff + 1) * 8) as i32,
                                );
                                mask
                            }
                            (M::FourValue, Some(size)) => {
                                let vsrc_val = get(b, *src);
                                let vsrc_spc = spc_get(b, *src);
                                let spc_mask = clif_constant_misaligned_sbs_drive(
                                    b,
                                    vsrc_spc,
                                    heap_ptr,
                                    heap_offset as u64,
                                    size,
                                );
                                let val_offset = HeapAlignment::spc_offset_to_val_offset(
                                    signal_size,
                                    heap_offset as u64,
                                );
                                let val_mask = clif_constant_misaligned_sbs_drive(
                                    b, vsrc_val, heap_ptr, val_offset, size,
                                );
                                b.ins().bor(spc_mask, val_mask)
                            }
                            (M::TwoValue | M::FourValue, None)
                                if *offset % 64 == 0
                                    && (*offset + src_size.get() == signal_size.get()
                                        || src_size.get().is_multiple_of(64)) =>
                            {
                                let ptr = self.compiler.ptr;
                                let post_bb = b.create_block();
                                let loop_bb = b.create_block();

                                // (heap_ptr, val_ptr, mask_ptr)
                                b.append_block_param(loop_bb, ptr);
                                b.append_block_param(loop_bb, ptr);
                                b.append_block_param(loop_bb, ptr);

                                let src_nwords = src_size.get().div_ceil(64);
                                let signal_nwords = signal_size.get().div_ceil(64);
                                let start_heap_ptr =
                                    b.ins().iadd_imm_u(heap_ptr, (heap_offset / 8) as i64);
                                let start_val_ptr = wide_map[src].addr(b, ptr, params.cldctx, 0);
                                let start_mask_ptr = wide_map[dst].addr(b, ptr, params.cldctx, 0);
                                let end_heap_ptr =
                                    b.ins().iadd_imm_u(start_heap_ptr, (src_nwords * 8) as i64);

                                b.ins().jump(
                                    loop_bb,
                                    &[
                                        start_heap_ptr.into(),
                                        start_val_ptr.into(),
                                        start_mask_ptr.into(),
                                    ],
                                );

                                b.switch_to_block(loop_bb);
                                let cur_heap_ptr = b.block_params(loop_bb)[0];
                                let cur_val_ptr = b.block_params(loop_bb)[1];
                                let cur_mask_ptr = b.block_params(loop_bb)[2];

                                let mask = match src.mode() {
                                    M::TwoValue => {
                                        // signal[i] = src[i]
                                        let old_word = b.ins().load(I64, mem(), cur_heap_ptr, 0);
                                        let new_word = b.ins().load(I64, mem(), cur_val_ptr, 0);
                                        b.ins().store(mem(), new_word, cur_heap_ptr, 0);

                                        // dst[i] = signal[i] ^ src[i]
                                        b.ins().bxor(old_word, new_word)
                                    }
                                    M::FourValue => {
                                        // signal[i] = src[i]
                                        let old_spc = b.ins().load(I64, mem(), cur_heap_ptr, 0);
                                        let old_val = b.ins().load(
                                            I64,
                                            mem(),
                                            cur_heap_ptr,
                                            (signal_nwords * 8) as i32,
                                        );
                                        let new_spc = b.ins().load(I64, mem(), cur_val_ptr, 0);
                                        let new_val = b.ins().load(
                                            I64,
                                            mem(),
                                            cur_val_ptr,
                                            (src_nwords * 8) as i32,
                                        );
                                        b.ins().store(mem(), new_spc, cur_heap_ptr, 0);
                                        b.ins().store(
                                            mem(),
                                            new_val,
                                            cur_heap_ptr,
                                            (signal_nwords * 8) as i32,
                                        );

                                        // dst[i] = signal[i] ^ src[i]
                                        let mask_spc = b.ins().bxor(old_spc, new_spc);
                                        let mask_val = b.ins().bxor(old_val, new_val);
                                        b.ins().bor(mask_spc, mask_val)
                                    }
                                };

                                b.ins().store(mem(), mask, cur_mask_ptr, 0);

                                // {heap,val,mask}_ptr += 1
                                let next_heap_ptr = b.ins().iadd_imm_u(cur_heap_ptr, 8);
                                let next_val_ptr = b.ins().iadd_imm_u(cur_val_ptr, 8);
                                let next_mask_ptr = b.ins().iadd_imm_u(cur_mask_ptr, 8);

                                // continue if cur_ptr < end_ptr
                                let is_lt = b.ins().icmp(
                                    IntCC::UnsignedLessThan,
                                    next_heap_ptr,
                                    end_heap_ptr,
                                );
                                b.ins().brif(
                                    is_lt,
                                    loop_bb,
                                    &[
                                        next_heap_ptr.into(),
                                        next_val_ptr.into(),
                                        next_mask_ptr.into(),
                                    ],
                                    post_bb,
                                    &[],
                                );

                                b.switch_to_block(post_bb);

                                start_mask_ptr
                            }
                            (M::TwoValue | M::FourValue, None) => {
                                let ptr = self.compiler.ptr;
                                let post_bb = b.create_block();
                                let loop_bb = b.create_block();

                                // (heap_ptr, val_ptr, mask_ptr)
                                b.append_block_param(loop_bb, ptr);
                                b.append_block_param(loop_bb, ptr);
                                b.append_block_param(loop_bb, ptr);

                                let src_nwords = src_size.get().div_ceil(64);
                                let src_full_nwords = src_size.get() / 64;
                                let start_heap_ptr =
                                    b.ins().iadd_imm_u(heap_ptr, (woff * 8) as i64);
                                let start_val_ptr = wide_map[src].addr(b, ptr, params.cldctx, 0);
                                let start_mask_ptr = wide_map[dst].addr(b, ptr, params.cldctx, 0);
                                let end_heap_ptr = b
                                    .ins()
                                    .iadd_imm_u(start_heap_ptr, (src_full_nwords * 8) as i64);

                                b.ins().jump(
                                    loop_bb,
                                    &[
                                        start_heap_ptr.into(),
                                        start_val_ptr.into(),
                                        start_mask_ptr.into(),
                                    ],
                                );

                                b.switch_to_block(loop_bb);
                                let cur_heap_ptr = b.block_params(loop_bb)[0];
                                let cur_val_ptr = b.block_params(loop_bb)[1];
                                let cur_mask_ptr = b.block_params(loop_bb)[2];

                                let mask = match src.mode() {
                                    M::TwoValue => {
                                        let new_value = b.ins().load(I64, mem(), cur_val_ptr, 0);
                                        clif_constant_misaligned_sbs_drive(
                                            b,
                                            new_value,
                                            cur_heap_ptr,
                                            boff as u64,
                                            SixBitSize::N64,
                                        )
                                    }
                                    M::FourValue => {
                                        let new_spc = b.ins().load(I64, mem(), cur_val_ptr, 0);
                                        let new_val = b.ins().load(
                                            I64,
                                            mem(),
                                            cur_val_ptr,
                                            (src_nwords * 8) as i32,
                                        );
                                        let spc_mask = clif_constant_misaligned_sbs_drive(
                                            b,
                                            new_spc,
                                            cur_heap_ptr,
                                            boff as u64,
                                            SixBitSize::N64,
                                        );
                                        let val_offset = HeapAlignment::spc_offset_to_val_offset(
                                            signal_size,
                                            boff as u64,
                                        );
                                        let val_mask = clif_constant_misaligned_sbs_drive(
                                            b,
                                            new_val,
                                            cur_heap_ptr,
                                            val_offset,
                                            SixBitSize::N64,
                                        );
                                        b.ins().bor(spc_mask, val_mask)
                                    }
                                };

                                b.ins().store(mem(), mask, cur_mask_ptr, 0);

                                // {heap,val,mask}_ptr += 1
                                let next_heap_ptr = b.ins().iadd_imm_u(cur_heap_ptr, 8);
                                let next_val_ptr = b.ins().iadd_imm_u(cur_val_ptr, 8);
                                let next_mask_ptr = b.ins().iadd_imm_u(cur_mask_ptr, 8);

                                // continue if cur_ptr < end_ptr
                                let is_lt = b.ins().icmp(
                                    IntCC::UnsignedLessThan,
                                    next_heap_ptr,
                                    end_heap_ptr,
                                );
                                b.ins().brif(
                                    is_lt,
                                    loop_bb,
                                    &[
                                        next_heap_ptr.into(),
                                        next_val_ptr.into(),
                                        next_mask_ptr.into(),
                                    ],
                                    post_bb,
                                    &[],
                                );

                                b.switch_to_block(post_bb);

                                if let Some(rem_size) = SixBitSize::last_word_size(src_size) {
                                    let cur_val_ptr = b
                                        .ins()
                                        .iadd_imm_u(start_val_ptr, (src_full_nwords * 8) as i64);
                                    let cur_heap_ptr = b
                                        .ins()
                                        .iadd_imm_u(start_heap_ptr, (src_full_nwords * 8) as i64);
                                    let cur_mask_ptr = b
                                        .ins()
                                        .iadd_imm_u(start_mask_ptr, (src_full_nwords * 8) as i64);

                                    let mask = match src.mode() {
                                        M::TwoValue => {
                                            let new_value =
                                                b.ins().load(I64, mem(), cur_val_ptr, 0);
                                            clif_constant_misaligned_sbs_drive(
                                                b,
                                                new_value,
                                                cur_heap_ptr,
                                                boff as u64,
                                                rem_size,
                                            )
                                        }
                                        M::FourValue => {
                                            let new_spc = b.ins().load(I64, mem(), cur_val_ptr, 0);
                                            let new_val = b.ins().load(
                                                I64,
                                                mem(),
                                                cur_val_ptr,
                                                (src_nwords * 8) as i32,
                                            );
                                            let spc_mask = clif_constant_misaligned_sbs_drive(
                                                b,
                                                new_spc,
                                                cur_heap_ptr,
                                                boff as u64,
                                                rem_size,
                                            );
                                            let val_offset =
                                                HeapAlignment::spc_offset_to_val_offset(
                                                    signal_size,
                                                    boff as u64,
                                                );
                                            let val_mask = clif_constant_misaligned_sbs_drive(
                                                b,
                                                new_val,
                                                cur_heap_ptr,
                                                val_offset,
                                                rem_size,
                                            );
                                            b.ins().bor(spc_mask, val_mask)
                                        }
                                    };

                                    b.ins().store(mem(), mask, cur_mask_ptr, 0);
                                }

                                start_mask_ptr
                            }
                        };

                        if src_size.get() <= 64 {
                            b.def_var(vmap[dst], mask);
                        }

                        let push_tx = self.compiler.num_plugins > 0
                            && self.compiler.gl.signals[*signal]
                                .flags
                                .contains(SignalFlags::EXT_PROBE);
                        let lupdt = self.compiler.info.lupdt_indexes.get(&rt).copied();

                        if push_tx || lupdt.is_some() {
                            let cond = if src_size <= VSIZE_64 {
                                mask
                            } else {
                                clif_wide_tv_reduce_or(b, self.compiler.ptr, mask, src_size)
                            };

                            let poke_bb = b.create_block();
                            let post_bb = b.create_block();

                            b.ins().brif(cond, poke_bb, &[], post_bb, &[]);
                            b.switch_to_block(poke_bb);

                            if push_tx {
                                emit_push_tx(b, self.compiler.ptr, cldctx, rt);
                            }

                            if let Some(li) = lupdt {
                                b.ins().store(
                                    mem(),
                                    params.time,
                                    params.last_active_time,
                                    (li * 8) as i32,
                                );
                            }

                            b.ins().jump(post_bb, &[]);
                            b.switch_to_block(post_bb);
                        }

                        // Wake all the slice listeners, group-by-group. Since watchers is
                        // pre-sorted, the conditions are the same in contiguous chunks.
                        let mut condition_index = conditions.start;
                        let cur_slice = SignalSlice::from_width(*offset, src_size).unwrap();
                        while let Some((condition, _)) =
                            self.compiler.watch_map.watchers().get(condition_index)
                            && condition.signal == *signal
                        {
                            let vcond = match condition.edge {
                                WatchEdge::Posedge | WatchEdge::Negedge => {
                                    condition_index += 1;
                                    continue;
                                }
                                WatchEdge::Any { .. } => {
                                    let condition_slice = condition.slice();
                                    let Some(overlap_slice) =
                                        condition_slice.overlapping_slice(cur_slice)
                                    else {
                                        condition_index += 1;
                                        continue;
                                    };

                                    if overlap_slice == cur_slice {
                                        if src_size <= VSIZE_64 {
                                            mask
                                        } else {
                                            clif_wide_tv_reduce_or(
                                                b,
                                                self.compiler.ptr,
                                                mask,
                                                src_size,
                                            )
                                        }
                                    } else {
                                        let relative_offset = overlap_slice.lsb() - cur_slice.lsb();
                                        if src_size <= VSIZE_64 {
                                            let mut cond = mask;
                                            if relative_offset > 0 {
                                                cond = b
                                                    .ins()
                                                    .ushr_imm_u(cond, relative_offset as i64);
                                            }
                                            if overlap_slice.msb() < cur_slice.msb() {
                                                cond = b.ins().band_imm_u(
                                                    cond,
                                                    1u64.unbounded_shl(overlap_slice.width().get())
                                                        .wrapping_sub(1)
                                                        as i64,
                                                );
                                            }
                                            cond
                                        } else {
                                            clif_wide_tv_slice_reduce_or(
                                                b,
                                                self.compiler.ptr,
                                                mask,
                                                relative_offset,
                                                overlap_slice.width(),
                                            )
                                        }
                                    }
                                }
                            };

                            clif_conditional_wake_listeners(
                                self.compiler,
                                params,
                                b,
                                vcond,
                                &mut condition_index,
                            );
                        }
                    }
                    Instruction::Drive(dst, signal, src, Offset::Variable(offset), bounds) => {
                        use LogicMode as M;

                        let src_size = gl.vars.size(*src);
                        let signal_size = gl.signals[*signal].size;

                        let (heap_ref, rt, mode) = info.heap_ref(*signal);
                        let base_offset = heap_ref.offset.bit_offset as u64;
                        let heap_ptr = params.heap_ptr;

                        let conditions = self
                            .compiler
                            .watch_map
                            .map()
                            .get(signal)
                            .cloned()
                            .unwrap_or_default();

                        let full_oob = b.create_block();
                        let post_oob_check = b.create_block();
                        let post_drive = b.create_block();

                        // The offset is a signed 32-bit integer, so the drive may start before
                        // the signal.
                        let offset_key = *offset;
                        let offset = get(b, offset_key);
                        let offset = sext_offset(b, offset);

                        // The bits that may be written, as `lower..end`.
                        let elem = match bounds {
                            SignalBounds::Constant(_) => None,
                            SignalBounds::Variable {
                                offset: elem_offset,
                                ..
                            } => {
                                let elem = get(b, *elem_offset);
                                let known = if elem_offset.mode().is_four_value() {
                                    let es = spc_get(b, *elem_offset);
                                    let mask = mask_of(gl.vars.size(*elem_offset).get());
                                    Some(b.ins().icmp_imm_u(IntCC::Equal, es, mask))
                                } else {
                                    None
                                };
                                Some((elem, known))
                            }
                        };
                        let (lower, end) = match clif_slice_bounds(b, *bounds, signal_size, elem) {
                            Some(bounds) => bounds,
                            None => (
                                b.ins().iconst(I64, 0),
                                b.ins().iconst(I64, signal_size.get() as i64),
                            ),
                        };

                        let drive_end = b.ins().iadd_imm_s(offset, src_size.get() as i64);
                        let below_lower_bound =
                            b.ins().icmp(IntCC::SignedLessThanOrEqual, drive_end, lower);
                        let above_upper_bound =
                            b.ins().icmp(IntCC::SignedGreaterThanOrEqual, offset, end);
                        let is_empty = b.ins().icmp(IntCC::SignedGreaterThanOrEqual, lower, end);
                        let is_fully_oob = b.ins().bor(below_lower_bound, above_upper_bound);
                        let is_fully_oob = b.ins().bor(is_fully_oob, is_empty);

                        let is_fully_oob = if offset_key.mode().is_four_value() {
                            let os = spc_get(b, offset_key);
                            let mask = mask_of(gl.vars.size(offset_key).get());
                            let special = b.ins().icmp_imm_u(IntCC::NotEqual, os, mask);
                            b.ins().bor(is_fully_oob, special)
                        } else {
                            is_fully_oob
                        };
                        b.ins()
                            .brif(is_fully_oob, full_oob, &[], post_oob_check, &[]);

                        b.switch_to_block(full_oob);
                        b.set_cold_block(full_oob);
                        match SixBitSize::from_vector_size(src_size) {
                            Some(_) => {
                                let zero = b.ins().iconst(I64, 0);
                                b.def_var(vmap[dst], zero);
                            }
                            None => wide_fill(
                                b,
                                ptr,
                                params.cldctx,
                                wide_map[dst],
                                gl.vars.size(*dst).get(),
                                dst.mode(),
                                vogls_bits::arithmetic::FvLogicValue::L0,
                            ),
                        }
                        b.ins().jump(post_drive, &[]);

                        b.switch_to_block(post_oob_check);

                        // Wake all the edge listeners, group-by-group.
                        // Since watchers is pre-sorted, the conditions are the same in contiguous
                        // chunks.
                        let mut condition_start = conditions.start;
                        while condition_start < conditions.end {
                            let watchers = self.compiler.watch_map.watchers();
                            let condition = watchers[condition_start].0;

                            // Advance past the whole contiguous run sharing this condition.
                            let mut chunk_end = condition_start + 1;
                            while chunk_end < conditions.end && watchers[chunk_end].0 == condition {
                                chunk_end += 1;
                            }

                            let mut condition_index = condition_start;
                            condition_start = chunk_end;

                            let is_posedge = match condition.edge {
                                WatchEdge::Any { .. } => continue,
                                WatchEdge::Posedge => true,
                                WatchEdge::Negedge => false,
                            };

                            // An edge outside the bounds is never written.
                            if let SignalBounds::Constant(slice) = bounds
                                && !slice.contains(condition.offset)
                            {
                                continue;
                            }

                            let in_bounds_bb = b.create_block();
                            let post_bb = b.create_block();

                            // Check whether the edge is even in the active range of the drive.
                            let condition_v = if src_size == SCALAR_VSIZE {
                                b.ins()
                                    .icmp_imm_u(IntCC::Equal, offset, condition.offset as i64)
                            } else {
                                // The drive writes `offset..offset + src_size`.
                                let lb = b.ins().icmp_imm_s(
                                    IntCC::SignedLessThanOrEqual,
                                    offset,
                                    condition.offset as i64 - src_size.get() as i64,
                                );
                                let ub = b.ins().icmp_imm_s(
                                    IntCC::SignedGreaterThan,
                                    offset,
                                    condition.offset as i64,
                                );
                                let oob = b.ins().bor(lb, ub);
                                b.ins().bnot(oob)
                            };
                            let condition_v = if let SignalBounds::Variable { .. } = bounds {
                                let bit = b.ins().iconst(I64, condition.offset as i64);
                                let above =
                                    b.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, bit, lower);
                                let below = b.ins().icmp(IntCC::UnsignedLessThan, bit, end);
                                let in_bounds = b.ins().band(above, below);
                                b.ins().band(condition_v, in_bounds)
                            } else {
                                condition_v
                            };
                            b.ins().brif(condition_v, in_bounds_bb, &[], post_bb, &[]);
                            b.switch_to_block(in_bounds_bb);

                            let condition_offset = b.ins().iconst(I64, condition.offset as i64);
                            let rel_offset = b.ins().isub(condition_offset, offset);
                            let condition = match mode {
                                M::TwoValue => {
                                    let before = load_bit(
                                        b,
                                        heap_ptr,
                                        base_offset + condition.offset as u64,
                                    );
                                    let after = match SixBitSize::from_vector_size(src_size) {
                                        None => {
                                            let src_ptr = get(b, *src);
                                            load_var_bit(b, src_ptr, rel_offset)
                                        }
                                        Some(src_size) => {
                                            let v = get(b, *src);
                                            extract_value_bit_dyn(b, v, src_size, rel_offset)
                                        }
                                    };

                                    if is_posedge {
                                        b.ins().band_not(after, before)
                                    } else {
                                        b.ins().band_not(before, after)
                                    }
                                }
                                M::FourValue => {
                                    let (old_spc, old_val) = load_fv_bit(
                                        b,
                                        signal_size,
                                        heap_ptr,
                                        base_offset + condition.offset as u64,
                                    );
                                    let (new_spc, new_val) =
                                        match SixBitSize::from_vector_size(src_size) {
                                            None => {
                                                let src_ptr = get(b, *src);
                                                let rel_val_offset = b.ins().iadd_imm_u(
                                                    rel_offset,
                                                    HeapAlignment::spc_offset_to_val_offset(
                                                        src_size, 0,
                                                    )
                                                        as i64,
                                                );
                                                (
                                                    load_var_bit(b, src_ptr, rel_offset),
                                                    load_var_bit(b, src_ptr, rel_val_offset),
                                                )
                                            }
                                            Some(src_size) => {
                                                let val = get(b, *src);
                                                let spc = spc_get(b, *src);
                                                (
                                                    extract_value_bit_dyn(
                                                        b, spc, src_size, rel_offset,
                                                    ),
                                                    extract_value_bit_dyn(
                                                        b, val, src_size, rel_offset,
                                                    ),
                                                )
                                            }
                                        };

                                    if is_posedge {
                                        clif_fv_negedge(b, new_val, new_spc, old_val, old_spc)
                                    } else {
                                        clif_fv_negedge(b, old_val, old_spc, new_val, new_spc)
                                    }
                                }
                            };

                            clif_conditional_wake_listeners(
                                self.compiler,
                                params,
                                b,
                                condition,
                                &mut condition_index,
                            );
                            b.ins().jump(post_bb, &[]);
                            b.switch_to_block(post_bb);
                        }

                        let mask = match (src.mode(), SixBitSize::from_vector_size(src_size)) {
                            (M::TwoValue, Some(size)) => {
                                let new_value = get(b, *src);
                                clif_sbs_drive(
                                    b,
                                    new_value,
                                    heap_ptr,
                                    base_offset,
                                    offset,
                                    lower,
                                    end,
                                    size,
                                )
                            }
                            (M::FourValue, Some(size)) => {
                                let vsrc_val = get(b, *src);
                                let vsrc_spc = spc_get(b, *src);
                                let spc_mask = clif_sbs_drive(
                                    b,
                                    vsrc_spc,
                                    heap_ptr,
                                    base_offset,
                                    offset,
                                    lower,
                                    end,
                                    size,
                                );
                                let val_base_offset = HeapAlignment::spc_offset_to_val_offset(
                                    signal_size,
                                    base_offset,
                                );
                                let val_mask = clif_sbs_drive(
                                    b,
                                    vsrc_val,
                                    heap_ptr,
                                    val_base_offset,
                                    offset,
                                    lower,
                                    end,
                                    size,
                                );
                                b.ins().bor(spc_mask, val_mask)
                            }
                            (M::TwoValue | M::FourValue, None) => {
                                let ptr = self.compiler.ptr;

                                let src_nwords = src_size.get().div_ceil(64);
                                let start_val_ptr = wide_map[src].addr(b, ptr, params.cldctx, 0);
                                let start_mask_ptr = wide_map[dst].addr(b, ptr, params.cldctx, 0);

                                let val_base_offset = HeapAlignment::spc_offset_to_val_offset(
                                    signal_size,
                                    base_offset,
                                );

                                // One pass over the source's words. Each iteration
                                // writes exactly one word of the change mask, so the
                                // mask needs no separate zeroing pass, and both logic
                                // planes are spliced while that word is in hand.
                                //
                                // Iterating the source (rather than the clipped
                                // overlap) keeps the source loads word-aligned and puts
                                // mask word `i` at source word `i`, which is what the
                                // caller expects.
                                let loop_bb = b.create_block();
                                let overlap_bb = b.create_block();
                                let no_overlap_bb = b.create_block();
                                let store_bb = b.create_block();
                                let post_bb = b.create_block();

                                // (word index)
                                b.append_block_param(loop_bb, I64);
                                // (mask word)
                                b.append_block_param(store_bb, I64);

                                let zero = b.ins().iconst(I64, 0);
                                let c64 = b.ins().iconst(I64, 64);
                                let ones = b.ins().iconst(I64, -1);
                                let lb = lower;
                                let ub1 = end;
                                let src_bits = b.ins().iconst(I64, src_size.get() as i64);

                                b.ins().jump(loop_bb, &[zero.into()]);

                                b.switch_to_block(loop_bb);
                                let i = b.block_params(loop_bb)[0];

                                // Source word `i` holds source bits `[i*64, i*64 + 64)`,
                                // which land on the signal starting at `chunk_start`.
                                let i_bits = b.ins().ishl_imm_u(i, 6);
                                let chunk_start = b.ins().iadd(offset, i_bits);

                                // The part of this word that is inside both the signal
                                // and the source, as bit positions within the word.
                                // Signed throughout: `offset` may be negative, which has
                                // to clamp up to `lower` rather than wrap.
                                let lo_rel = b.ins().isub(lb, chunk_start);
                                let lo_i = b.ins().smax(lo_rel, zero);
                                let lo_i = b.ins().smin(lo_i, c64);

                                let hi_rel = b.ins().isub(ub1, chunk_start);
                                let src_rem = b.ins().isub(src_bits, i_bits);
                                let hi_i = b.ins().smin(hi_rel, src_rem);
                                let hi_i = b.ins().smin(hi_i, c64);
                                let hi_i = b.ins().smax(hi_i, zero);

                                let width = b.ins().isub(hi_i, lo_i);
                                let has_overlap =
                                    b.ins().icmp(IntCC::SignedGreaterThan, width, zero);
                                b.ins()
                                    .brif(has_overlap, overlap_bb, &[], no_overlap_bb, &[]);

                                // Entirely outside the signal: nothing written, nothing
                                // changed.
                                b.switch_to_block(no_overlap_bb);
                                b.ins().jump(store_bb, &[zero.into()]);

                                b.switch_to_block(overlap_bb);
                                // `1 <= width <= 64`, so `64 - width` stays in `0..=63`.
                                let inv_width = b.ins().isub(c64, width);
                                let width_mask = b.ins().ushr(ones, inv_width);

                                let sbyte = b.ins().ishl_imm_u(i, 3);
                                let sptr = b.ins().iadd(start_val_ptr, sbyte);
                                let bit = b.ins().iadd(chunk_start, lo_i);

                                // The special plane, then the value plane for four-value
                                // sources; both splice the same window of the same source
                                // word, only from a different plane base.
                                let mut mask_word = zero;
                                let planes: &[(u64, i32)] = if src.mode() == M::FourValue {
                                    &[(base_offset, 0), (val_base_offset, (src_nwords * 8) as i32)]
                                } else {
                                    &[(base_offset, 0)]
                                };

                                for &(plane_base, plane_word_offset) in planes {
                                    // Word-aligned, so no funnel read on the source side.
                                    let src_word =
                                        b.ins().load(I64, mem(), sptr, plane_word_offset);
                                    let value = b.ins().ushr(src_word, lo_i);
                                    let value = b.ins().band(value, width_mask);

                                    // Read-modify-write the heap window at `bit`.
                                    let d = b.ins().iadd_imm_u(bit, plane_base as i64);
                                    let dw = b.ins().ushr_imm_u(d, 6);
                                    let db = b.ins().band_imm_u(d, 63);
                                    let dbyte = b.ins().ishl_imm_u(dw, 3);
                                    let dptr = b.ins().iadd(heap_ptr, dbyte);
                                    let old_lo = b.ins().load(I64, mem(), dptr, 0);

                                    // The second word is only touched when the window
                                    // straddles a word boundary; otherwise the pointer
                                    // folds back onto the first, so the access stays in
                                    // bounds and its patch is zero.
                                    let db_nz = b.ins().icmp_imm_u(IntCC::NotEqual, db, 0);
                                    let inv_db = b.ins().isub(c64, db);
                                    let reach = b.ins().iadd(db, width);
                                    let straddles =
                                        b.ins().icmp(IntCC::SignedGreaterThan, reach, c64);
                                    let step = b.ins().select(straddles, c64, zero);
                                    let step = b.ins().ushr_imm_u(step, 3);
                                    let dptr2 = b.ins().iadd(dptr, step);
                                    let old_hi = b.ins().load(I64, mem(), dptr2, 0);

                                    let olo = b.ins().ushr(old_lo, db);
                                    let ohi = b.ins().ishl(old_hi, inv_db);
                                    let ohi = b.ins().select(db_nz, ohi, zero);
                                    let ohi = b.ins().select(straddles, ohi, zero);
                                    let old_value = b.ins().bor(olo, ohi);

                                    let diff = b.ins().bxor(value, old_value);
                                    let changed = b.ins().band(diff, width_mask);

                                    let patch_lo = b.ins().ishl(changed, db);
                                    let new_lo = b.ins().bxor(old_lo, patch_lo);
                                    b.ins().store(mem(), new_lo, dptr, 0);

                                    // `dptr2` aliases `dptr` when the window does not
                                    // straddle, so re-read rather than reusing `old_hi`,
                                    // which predates the store above.
                                    let patch_hi = b.ins().ushr(changed, inv_db);
                                    let patch_hi = b.ins().select(db_nz, patch_hi, zero);
                                    let patch_hi = b.ins().select(straddles, patch_hi, zero);
                                    let cur_hi = b.ins().load(I64, mem(), dptr2, 0);
                                    let new_hi = b.ins().bxor(cur_hi, patch_hi);
                                    b.ins().store(mem(), new_hi, dptr2, 0);

                                    // Back into the source word's own bit positions.
                                    let changed = b.ins().ishl(changed, lo_i);
                                    mask_word = b.ins().bor(mask_word, changed);
                                }

                                b.ins().jump(store_bb, &[mask_word.into()]);

                                b.switch_to_block(store_bb);
                                let mask_word = b.block_params(store_bb)[0];
                                let mbyte = b.ins().ishl_imm_u(i, 3);
                                let mptr = b.ins().iadd(start_mask_ptr, mbyte);
                                b.ins().store(mem(), mask_word, mptr, 0);

                                let next_i = b.ins().iadd_imm_u(i, 1);
                                let more = b.ins().icmp_imm_u(
                                    IntCC::SignedLessThan,
                                    next_i,
                                    src_nwords as i64,
                                );
                                b.ins().brif(more, loop_bb, &[next_i.into()], post_bb, &[]);

                                b.switch_to_block(post_bb);
                                b.seal_block(loop_bb);
                                b.seal_block(overlap_bb);
                                b.seal_block(no_overlap_bb);
                                b.seal_block(store_bb);
                                b.seal_block(post_bb);

                                start_mask_ptr
                            }
                        };

                        if src_size.get() <= 64 {
                            b.def_var(vmap[dst], mask);
                        }

                        let push_tx = self.compiler.num_plugins > 0
                            && self.compiler.gl.signals[*signal]
                                .flags
                                .contains(SignalFlags::EXT_PROBE);
                        let lupdt = self.compiler.info.lupdt_indexes.get(&rt).copied();

                        if push_tx || lupdt.is_some() {
                            let cond = if src_size <= VSIZE_64 {
                                mask
                            } else {
                                clif_wide_tv_reduce_or(b, self.compiler.ptr, mask, src_size)
                            };

                            let poke_bb = b.create_block();
                            let post_bb = b.create_block();

                            b.ins().brif(cond, poke_bb, &[], post_bb, &[]);
                            b.switch_to_block(poke_bb);

                            if push_tx {
                                emit_push_tx(b, self.compiler.ptr, cldctx, rt);
                            }

                            if let Some(li) = lupdt {
                                b.ins().store(
                                    mem(),
                                    params.time,
                                    params.last_active_time,
                                    (li * 8) as i32,
                                );
                            }

                            b.ins().jump(post_bb, &[]);
                            b.switch_to_block(post_bb);
                        }

                        // Wake all the slice listeners, group-by-group. Since watchers is
                        // pre-sorted, the conditions are the same in contiguous chunks.
                        let mut condition_index = conditions.start;
                        // The written slice is only known at runtime, so the overlap with
                        // each condition slice is computed with runtime arithmetic below.
                        let write_lsb = offset;
                        while let Some((condition, _)) =
                            self.compiler.watch_map.watchers().get(condition_index)
                            && condition.signal == *signal
                        {
                            let vcond = match condition.edge {
                                WatchEdge::Posedge | WatchEdge::Negedge => {
                                    condition_index += 1;
                                    continue;
                                }
                                WatchEdge::Any { .. } => {
                                    let condition_slice = condition.slice();

                                    // rel   = max(c_lsb - write_lsb, 0)
                                    // width = min(c_msb + 1 - write_lsb, src_size) - rel
                                    // width <= 0 means no overlap, forced to zero below.
                                    let c_lsb = b.ins().iconst(I64, condition_slice.lsb() as i64);
                                    let c_end =
                                        b.ins().iconst(I64, condition_slice.msb() as i64 + 1);
                                    let zero = b.ins().iconst(I64, 0);
                                    let src_end = b.ins().iconst(I64, src_size.get() as i64);

                                    let rel_raw = b.ins().isub(c_lsb, write_lsb);
                                    let rel_neg =
                                        b.ins().icmp(IntCC::SignedLessThan, rel_raw, zero);
                                    let rel = b.ins().select(rel_neg, zero, rel_raw);

                                    let end_raw = b.ins().isub(c_end, write_lsb);
                                    let end_gt =
                                        b.ins().icmp(IntCC::SignedGreaterThan, end_raw, src_end);
                                    let end = b.ins().select(end_gt, src_end, end_raw);

                                    let width = b.ins().isub(end, rel);
                                    let has_overlap =
                                        b.ins().icmp(IntCC::SignedGreaterThan, width, zero);

                                    let cond = if src_size <= VSIZE_64 {
                                        let shifted = b.ins().ushr(mask, rel);

                                        let ones = b.ins().iconst(I64, -1);
                                        let c64 = b.ins().iconst(I64, 64);
                                        let inv = b.ins().isub(c64, width);
                                        let wmask = b.ins().ushr(ones, inv);
                                        let is_full = b.ins().icmp(
                                            IntCC::SignedGreaterThanOrEqual,
                                            width,
                                            c64,
                                        );
                                        let wmask = b.ins().select(is_full, ones, wmask);

                                        b.ins().band(shifted, wmask)
                                    } else {
                                        clif_wide_tv_dyn_slice_reduce_or(
                                            b, mask, rel, width, src_size,
                                        )
                                    };

                                    b.ins().select(has_overlap, cond, zero)
                                }
                            };

                            clif_conditional_wake_listeners(
                                self.compiler,
                                params,
                                b,
                                vcond,
                                &mut condition_index,
                            );
                        }

                        // Join the fully-out-of-bounds path, which skipped the drive
                        // and the listener wakeups entirely.
                        b.ins().jump(post_drive, &[]);
                        b.switch_to_block(post_drive);
                        b.seal_block(full_oob);
                        b.seal_block(post_oob_check);
                        b.seal_block(post_drive);
                    }
                }
            }
            // Block argument copies for successors, emitted at the end of this
            // (predecessor) block before the terminator.
            if let Some(copies) = bb_arg_copies.get(&k) {
                for (dst, src) in copies {
                    let size = self.compiler.gl.vars.size(*dst);
                    match SixBitSize::from_vector_size(size) {
                        Some(_) => {
                            let sv = self.b.use_var(self.vmap[src]);
                            self.b.def_var(self.vmap[dst], sv);
                            if dst.mode() == LogicMode::FourValue {
                                let ss = self.b.use_var(self.spc_map[src]);
                                self.b.def_var(self.spc_map[dst], ss);
                            }
                        }
                        None => {
                            let (ptr, cldctx) = (self.compiler.ptr, self.params.cldctx);
                            let dst_ptr = self.wide_map[dst].addr(&mut self.b, ptr, cldctx, 0);
                            let src_ptr = self.wide_map[src].addr(&mut self.b, ptr, cldctx, 0);
                            let words = var_words(size, dst.mode()) as u32;
                            wide_copy(&mut self.b, dst_ptr, src_ptr, words);
                        }
                    }
                }
            }

            let b = &mut self.b;
            let params = &mut self.params;
            let blocks = &mut self.blocks;
            let vmap = &mut self.vmap;
            let spc_map = &mut self.spc_map;

            use BasicBlockTerminator as T;
            match &bb.terminator {
                T::Halt => self.compiler.tail_pop_next_or_return(b, params),
                T::Jump(t, _) => _ = b.ins().jump(blocks[t], &[]),
                T::Branch(cond, t, _, f, _) => {
                    let c = match cond.mode() {
                        LogicMode::TwoValue => b.use_var(vmap[cond]),
                        LogicMode::FourValue => {
                            let val = b.use_var(vmap[cond]);
                            let spc = b.use_var(spc_map[cond]);
                            b.ins().band(spc, val)
                        }
                    };

                    b.ins().brif(c, blocks[t], &[], blocks[f], &[]);
                }

                T::Wait(tr, time) => {
                    let next_tr = self.compiler.tr_funcs[tr];
                    let next_tr_ref = self.compiler.module.declare_func_in_func(next_tr, b.func);

                    if time.0 == 0 {
                        b.ins().return_call(next_tr_ref, params.as_slice());
                    } else {
                        let next_time = b.ins().iadd_imm_u(params.time, time.0 as i64);
                        let next_tr_addr = b.ins().func_addr(self.compiler.ptr, next_tr_ref);
                        self.compiler.emit_schedule_future_event(
                            b,
                            params,
                            next_tr_addr,
                            next_time,
                        );
                    }
                }
                T::VariableWait(tr, delay) => {
                    let next_tr = self.compiler.tr_funcs[tr];
                    let next_tr_ref = self.compiler.module.declare_func_in_func(next_tr, b.func);

                    let now_bb = b.create_block();
                    let later_bb = b.create_block();

                    let d = match delay.mode() {
                        LogicMode::TwoValue => b.use_var(vmap[delay]),
                        LogicMode::FourValue => {
                            // Unknown delay collapses to 0 (matches bytecode semantics).
                            let dv = b.use_var(vmap[delay]);
                            let ds = b.use_var(spc_map[delay]);
                            let known = b.ins().icmp_imm_u(IntCC::Equal, ds, -1);
                            let zero = b.ins().iconst(I64, 0);
                            b.ins().select(known, dv, zero)
                        }
                    };

                    // if delay == 0: Continue to the next TR
                    b.ins().brif(d, later_bb, &[], now_bb, &[]);
                    b.switch_to_block(now_bb);
                    b.ins().return_call(next_tr_ref, params.as_slice());

                    // if delay != 0: Push and continue to the next active event.
                    b.switch_to_block(later_bb);
                    let next_time = b.ins().iadd(params.time, d);
                    let next_tr_addr = b.ins().func_addr(self.compiler.ptr, next_tr_ref);
                    self.compiler
                        .emit_schedule_future_event(b, params, next_tr_addr, next_time);
                }
                T::WaitRegion(tr, region) => {
                    let next_tr = self.compiler.tr_funcs[tr];
                    let next_tr_ref = self.compiler.module.declare_func_in_func(next_tr, b.func);

                    if *region == 0 {
                        b.ins().return_call(next_tr_ref, params.as_slice());
                    } else {
                        // regions_base = &schedule->regions
                        let regions_base = b.ins().load(
                            self.compiler.ptr,
                            mem(),
                            params.schedule,
                            offset_of!(Schedule, regions) as i32,
                        );
                        // region_vec = &schedule->regions[region - 1].events
                        let region_vec = b.ins().iadd_imm_u(
                            regions_base,
                            ((*region as usize - 1) * layout::REGION_EVENTS_SIZE
                                + vogls_runtime::schedule::RegionEvents::<EventT>::EVENTS_OFFSET)
                                as i64,
                        );

                        // Attempt to push into the target region, if there is not enough capacity
                        // tailcall into a function that first grows the target region and then
                        // pushes the event.
                        let grow_bb = b.create_block();
                        let push_bb = b.create_block();
                        b.set_cold_block(grow_bb);

                        let len = b.ins().load(
                            I64,
                            mem(),
                            region_vec,
                            FfiVec::<EventT>::LEN_OFFSET as i32,
                        );
                        let cap = b.ins().load(
                            I64,
                            mem(),
                            region_vec,
                            FfiVec::<EventT>::CAP_OFFSET as i32,
                        );
                        let full = b.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, len, cap);
                        b.ins().brif(full, grow_bb, &[], push_bb, &[]);

                        b.switch_to_block(grow_bb);
                        let cold_tr_addr = b.ins().func_addr(self.compiler.ptr, next_tr_ref);
                        b.ins().store(
                            mem(),
                            cold_tr_addr,
                            params.cldctx,
                            layout::CTX_PENDING_EVENT as i32,
                        );
                        let region_idx = b.ins().iconst(I64, i64::from(*region));
                        b.ins().store(
                            mem(),
                            region_idx,
                            params.cldctx,
                            layout::CTX_PENDING_REGION as i32,
                        );
                        let helper = match self.compiler.wait_region_grow {
                            None => {
                                let id = self.compiler.declare(
                                    "grow_and_push_in_region_then_next_event",
                                    &self.compiler.sigs.event.clone(),
                                );
                                self.compiler.wait_region_grow = Some(id);
                                id
                            }
                            Some(id) => id,
                        };
                        let helper_ref = self.compiler.module.declare_func_in_func(helper, b.func);
                        b.ins().return_call(helper_ref, params.as_slice());

                        b.switch_to_block(push_bb);
                        let next_tr_addr = b.ins().func_addr(self.compiler.ptr, next_tr_ref);
                        self.compiler
                            .emit_push_inline_at(b, region_vec, next_tr_addr, len);
                        self.compiler.tail_pop_next_or_return(b, params);
                    }
                }
                T::Watch(_tr, _signals) => {
                    // The watch map numbers the watch; `WatchLayout` holds its target and its
                    // conditions. Here we only arm the listener bit.
                    let offset = self.compiler.watch_map.get_watch_index(k) as u32;
                    // Arm the listener: set the bit in `listening`.
                    let w = b
                        .ins()
                        .load(I64, mem(), params.listening, ((offset / 64) * 8) as i32);
                    let set = b.ins().bor_imm_u(w, 1i64 << (offset % 64));
                    b.ins()
                        .store(mem(), set, params.listening, ((offset / 64) * 8) as i32);
                    self.compiler.tail_pop_next_or_return(b, params);
                }
            }
        }
    }

    pub fn finalize(mut self) {
        self.b.seal_all_blocks();
        self.b.finalize(self.compiler.fe);
    }
}

fn emit_push_tx(b: &mut FunctionBuilder, ptr: Type, cldctx: Value, rt: RtSignalKey) {
    let index = rt.as_usize();
    let offset = ((index / 64) * 8) as i32;
    let words = b
        .ins()
        .load(ptr, mem(), cldctx, layout::CTX_TXS_WORDS as i32);
    let w = b.ins().load(I64, mem(), words, offset);
    let set = b.ins().bor_imm_u(w, 1i64 << (index % 64));
    b.ins().store(mem(), set, words, offset);

    let dirty = b
        .ins()
        .load(ptr, mem(), cldctx, layout::CTX_TXS_DIRTY as i32);
    let dirty_offset = ((index / 4096) * 8) as i32;
    let d = b.ins().load(I64, mem(), dirty, dirty_offset);
    let set = b.ins().bor_imm_u(d, 1i64 << ((index / 64) % 64));
    b.ins().store(mem(), set, dirty, dirty_offset);
}

fn extract_value_bit_dyn(
    b: &mut FunctionBuilder,
    value: Value,
    size: SixBitSize,
    offset: Value,
) -> Value {
    if size == SixBitSize::N1 {
        return value;
    }

    let v = b.ins().ushr(value, offset);
    b.ins().band_imm_u(v, 1)
}

fn extract_value_bit(
    b: &mut FunctionBuilder,
    mut value: Value,
    size: SixBitSize,
    offset: u8,
) -> Value {
    debug_assert!(offset < 64);
    if offset > 0 {
        value = b.ins().ushr_imm_u(value, offset as i64);
    }
    if offset < size as u8 - 1 {
        value = b.ins().band_imm_u(value, 1);
    }
    value
}

fn clif_wide_tv_reduce_or(
    b: &mut FunctionBuilder,
    ptr: Type,
    src_ptr: Value,
    size: VectorSize,
) -> Value {
    let acc = b.ins().iconst(I64, 0);
    let end_ptr = b
        .ins()
        .iadd_imm_u(src_ptr, (size.get().div_ceil(64) * 8) as i64);

    let loop_bb = b.create_block();
    let post_bb = b.create_block();

    b.append_block_param(loop_bb, ptr);
    b.append_block_param(loop_bb, I64);

    b.ins().jump(loop_bb, &[src_ptr.into(), acc.into()]);

    b.switch_to_block(loop_bb);
    let cur_ptr = b.block_params(loop_bb)[0];
    let cur_acc = b.block_params(loop_bb)[1];

    let acc = b.ins().load(I64, mem(), cur_ptr, 0);
    let new_acc = b.ins().bor(cur_acc, acc);

    let next_ptr = b.ins().iadd_imm_u(cur_ptr, 8);
    let is_lt = b.ins().icmp(IntCC::UnsignedLessThan, next_ptr, end_ptr);
    b.ins().brif(
        is_lt,
        loop_bb,
        &[next_ptr.into(), new_acc.into()],
        post_bb,
        &[],
    );

    b.switch_to_block(post_bb);
    new_acc
}

fn clif_wide_tv_slice_reduce_or(
    b: &mut FunctionBuilder,
    ptr: Type,
    src_ptr: Value,
    offset: u32,
    size: VectorSize,
) -> Value {
    let woff = offset / 64;
    let boff = offset % 64;

    let mut acc = b.ins().load(I64, mem(), src_ptr, (woff * 8) as i32);
    if boff > 0 {
        acc = b.ins().ushr_imm_u(acc, boff as i64);
    }
    if size.get() < 64 - boff {
        acc = b
            .ins()
            .band_imm_u(acc, 1u64.unbounded_shl(size.get()).wrapping_sub(1) as i64);
    }

    let rem_size = size.get().saturating_sub(64 - boff);
    let Some(rem_size) = VectorSize::new(rem_size) else {
        return acc;
    };

    let start_ptr = b.ins().iadd_imm_u(src_ptr, ((woff + 1) * 8) as i64);
    let end_ptr = b
        .ins()
        .iadd_imm_u(start_ptr, ((rem_size.get() / 64) * 8) as i64);

    if rem_size.get() >= 64 {
        let loop_bb = b.create_block();
        let post_bb = b.create_block();

        b.append_block_param(loop_bb, ptr);
        b.append_block_param(loop_bb, I64);

        b.ins().jump(loop_bb, &[start_ptr.into(), acc.into()]);
        b.switch_to_block(loop_bb);

        let cur_ptr = b.block_params(loop_bb)[0];
        let cur_acc = b.block_params(loop_bb)[1];

        let iter_acc = b.ins().load(I64, mem(), cur_ptr, 0);
        let new_acc = b.ins().bor(cur_acc, iter_acc);

        let next_ptr = b.ins().iadd_imm_u(cur_ptr, 8);
        let is_lt = b.ins().icmp(IntCC::UnsignedLessThan, next_ptr, end_ptr);
        b.ins().brif(
            is_lt,
            loop_bb,
            &[next_ptr.into(), new_acc.into()],
            post_bb,
            &[],
        );

        b.switch_to_block(post_bb);
        acc = new_acc;
    }

    if let Some(last_word_size) = SixBitSize::last_word_size(rem_size) {
        let last_word = b.ins().load(I64, mem(), end_ptr, 0);
        let last_word = b
            .ins()
            .band_imm_u(last_word, last_word_size.mask(u64::MAX) as i64);
        acc = b.ins().bor(acc, last_word);
    }

    acc
}

fn clif_wide_tv_dyn_slice_reduce_or(
    b: &mut FunctionBuilder,
    src_ptr: Value,
    rel: Value,
    width: Value,
    size: VectorSize,
) -> Value {
    let nwords = size.get().div_ceil(64) as i64;

    let loop_bb = b.create_block();
    let post_bb = b.create_block();

    // (word_index, acc)
    b.append_block_param(loop_bb, I64);
    b.append_block_param(loop_bb, I64);
    b.append_block_param(post_bb, I64);

    let zero = b.ins().iconst(I64, 0);
    let ones = b.ins().iconst(I64, -1);
    let c64 = b.ins().iconst(I64, 64);

    // Bit range [rel, end), clamped to the mask's own width.
    let end = b.ins().iadd(rel, width);

    b.ins().jump(loop_bb, &[zero.into(), zero.into()]);
    b.switch_to_block(loop_bb);

    let widx = b.block_params(loop_bb)[0];
    let acc = b.block_params(loop_bb)[1];

    let byte = b.ins().ishl_imm_u(widx, 3);
    let word_ptr = b.ins().iadd(src_ptr, byte);
    let word = b.ins().load(I64, mem(), word_ptr, 0);

    // This word covers bits [lo, lo + 64).
    let lo = b.ins().ishl_imm_u(widx, 6);

    // Keep bits [rel, end) within this word: drop `rel - lo` low bits and
    // `lo + 64 - end` high bits, each clamped into 0..=64.
    let drop_lo = b.ins().isub(rel, lo);
    let drop_lo_neg = b.ins().icmp(IntCC::SignedLessThan, drop_lo, zero);
    let drop_lo = b.ins().select(drop_lo_neg, zero, drop_lo);

    let hi = b.ins().iadd_imm_u(lo, 64);
    let drop_hi = b.ins().isub(hi, end);
    let drop_hi_neg = b.ins().icmp(IntCC::SignedLessThan, drop_hi, zero);
    let drop_hi = b.ins().select(drop_hi_neg, zero, drop_hi);

    let drop = b.ins().iadd(drop_lo, drop_hi);
    let keep = b.ins().isub(c64, drop);
    let keep_pos = b.ins().icmp(IntCC::SignedGreaterThan, keep, zero);

    // word_mask = ((~0 >> drop) << drop_lo), zero when nothing is kept.
    let wmask = b.ins().ushr(ones, drop);
    let wmask = b.ins().ishl(wmask, drop_lo);
    let wmask = b.ins().select(keep_pos, wmask, zero);

    let masked = b.ins().band(word, wmask);
    let new_acc = b.ins().bor(acc, masked);

    let next_widx = b.ins().iadd_imm_u(widx, 1);
    let is_lt = b
        .ins()
        .icmp_imm_u(IntCC::UnsignedLessThan, next_widx, nwords);
    b.ins().brif(
        is_lt,
        loop_bb,
        &[next_widx.into(), new_acc.into()],
        post_bb,
        &[new_acc.into()],
    );

    b.switch_to_block(post_bb);
    b.seal_block(loop_bb);
    b.seal_block(post_bb);

    b.block_params(post_bb)[0]
}

fn clif_conditional_wake_listeners(
    compiler: &mut Compiler,
    params: &Params,
    b: &mut FunctionBuilder,
    cond: Value,
    condition_idx: &mut usize,
) {
    let watchers = compiler.watch_map.watchers();
    let (cur_condition, _) = watchers[*condition_idx];

    let wake_bb = b.create_block();
    let post_bb = b.create_block();

    b.ins().brif(cond, wake_bb, &[], post_bb, &[]);

    b.switch_to_block(wake_bb);

    // log2(size_of(ptr))
    let ptr_shift = compiler.ptr.bytes().trailing_zeros() as i64;
    let mask = compiler.active_mask();

    // The active region is a FIFO ring, which requires us to push at the tail.
    let active_ptr = b
        .ins()
        .load(I64, mem(), params.schedule, layout::SCHED_ACTIVE_PTR as i32);
    let mut tail = b.ins().load(
        I64,
        mem(),
        params.schedule,
        layout::SCHED_ACTIVE_TAIL as i32,
    );

    while let Some((condition, idx)) = watchers.get(*condition_idx)
        && *condition == cur_condition
    {
        let Some(&target) = compiler
            .tr_funcs
            .get(&compiler.watch_map.watch_target(*idx))
        else {
            *condition_idx += 1;
            continue;
        };

        let woff = idx / 64;
        let boff = idx % 64;
        let current_word = b
            .ins()
            .load(I64, mem(), params.listening, (woff * 8) as i32);

        let mut is_listening = current_word;
        if boff > 0 {
            is_listening = b.ins().ushr_imm_u(is_listening, boff as i64);
        }
        if boff < 63 {
            is_listening = b.ins().band_imm_u(is_listening, 1);
        }
        let cleared = b.ins().band_imm_u(current_word, (!(1u64 << boff)) as i64);
        b.ins()
            .store(mem(), cleared, params.listening, (woff * 8) as i32);
        let fr = compiler.module.declare_func_in_func(target, b.func);
        let ta = b.ins().func_addr(compiler.ptr, fr);
        let slot = b.ins().band_imm_u(tail, mask);
        let slot_offset = b.ins().ishl_imm_u(slot, ptr_shift);
        let slot_ptr = b.ins().iadd(active_ptr, slot_offset);
        b.ins().store(mem(), ta, slot_ptr, 0);

        tail = b.ins().iadd(tail, is_listening);

        *condition_idx += 1;
    }

    b.ins().store(
        mem(),
        tail,
        params.schedule,
        layout::SCHED_ACTIVE_TAIL as i32,
    );

    b.ins().jump(post_bb, &[]);
    b.switch_to_block(post_bb);
}

fn clif_constant_single_word_sbs_drive(
    b: &mut FunctionBuilder,
    new_value: Value,
    heap_ptr: Value,
    heap_offset: u64,
    size: SixBitSize,
) -> Value {
    let woff = heap_offset / 64;
    let boff = heap_offset % 64;

    assert!(boff + size as u64 <= 64);

    let old_word = b.ins().load(I64, mem(), heap_ptr, (woff * 8) as i32);
    let mut old_value = old_word;
    if boff != 0 {
        old_value = b.ins().ushr_imm_u(old_value, boff as i64);
    }
    if boff + (size as u64) < 64 {
        old_value = maskvsbs(b, old_value, size);
    }

    let mask = b.ins().bxor(new_value, old_value);

    let old_word_masked = b
        .ins()
        .band_imm_u(old_word, (!(size.mask(u64::MAX) << boff)) as i64);
    let mut new_value_shifted = new_value;
    if boff != 0 {
        new_value_shifted = b.ins().ishl_imm_u(new_value_shifted, boff as i64)
    }
    let new_word = b.ins().bor(old_word_masked, new_value_shifted);
    b.ins().store(mem(), new_word, heap_ptr, (woff * 8) as i32);
    mask
}

fn clif_constant_misaligned_sbs_drive(
    b: &mut FunctionBuilder,
    new_value: Value,
    heap_ptr: Value,
    heap_offset: u64,
    size: SixBitSize,
) -> Value {
    let woff = heap_offset / 64;
    let boff = heap_offset % 64;

    if boff + size as u64 <= 64 {
        return clif_constant_single_word_sbs_drive(b, new_value, heap_ptr, heap_offset, size);
    }

    let old_fst_word = b.ins().load(I64, mem(), heap_ptr, (woff * 8) as i32);
    let old_snd_word = b.ins().load(I64, mem(), heap_ptr, ((woff + 1) * 8) as i32);

    let old_fst_word_shifted = b.ins().ushr_imm_u(old_fst_word, boff as i64);
    let old_snd_word_shifted = b.ins().ishl_imm_u(old_snd_word, 64 - boff as i64);
    let mut old_word = b.ins().bor(old_fst_word_shifted, old_snd_word_shifted);
    if size < SixBitSize::N64 {
        old_word = b.ins().band_imm_u(old_word, size.mask(u64::MAX) as i64);
    }

    let mask = b.ins().bxor(new_value, old_word);

    let old_fst_word_masked = b
        .ins()
        .band_imm_u(old_fst_word, (!(size.mask(u64::MAX) << boff)) as i64);
    let vsrc_fst = b.ins().ishl_imm_u(new_value, boff as i64);
    let new_fst_word = b.ins().bor(old_fst_word_masked, vsrc_fst);
    b.ins()
        .store(mem(), new_fst_word, heap_ptr, (woff * 8) as i32);

    let old_snd_word_masked = b
        .ins()
        .band_imm_u(old_snd_word, (!(size.mask(u64::MAX) >> (64 - boff))) as i64);
    let vsrc_snd = b.ins().ushr_imm_u(new_value, (64 - boff) as i64);
    let new_snd_word = b.ins().bor(old_snd_word_masked, vsrc_snd);
    b.ins()
        .store(mem(), new_snd_word, heap_ptr, ((woff + 1) * 8) as i32);

    mask
}

/// The bits a slice of a `signal_size`-bit signal may touch, as the I64 range `lower..end`,
/// clamped into the signal. `None` if that is the whole signal.
///
/// `elem` is the value of a variable bound's element offset, together with whether it is fully
/// known. An element offset with an X or Z bit gives an empty range.
fn clif_slice_bounds(
    b: &mut FunctionBuilder,
    bounds: SignalBounds,
    signal_size: VectorSize,
    elem: Option<(Value, Option<Value>)>,
) -> Option<(Value, Value)> {
    let size = u64::from(signal_size.get());
    match bounds {
        SignalBounds::Constant(slice) => {
            let lower = u64::from(slice.lsb()).min(size);
            let end = (u64::from(slice.msb()) + 1).min(size);
            if lower == 0 && end == size {
                return None;
            }
            Some((
                b.ins().iconst(I64, lower as i64),
                b.ins().iconst(I64, end as i64),
            ))
        }
        SignalBounds::Variable { bit_length, .. } => {
            let (lower, elem_known) = elem.expect("variable bounds need an offset");
            // A 32-bit offset plus a 32-bit length cannot overflow 64 bits.
            let end = b.ins().iadd_imm_s(lower, i64::from(bit_length.get()));
            let size = b.ins().iconst(I64, size as i64);
            let mut lower = b.ins().umin(lower, size);
            let mut end = b.ins().umin(end, size);
            if let Some(known) = elem_known {
                lower = b.ins().select(known, lower, size);
                end = b.ins().select(known, end, size);
            }
            Some((lower, end))
        }
    }
}

/// Drive a [`SixBitSize`]d value into the heap at a dynamic offset.
///
/// The driven values only take effect if they fall in the range `lower..end`, with the invariant
/// that at least 1 bit is in that range.
fn clif_sbs_drive(
    b: &mut FunctionBuilder,
    new_value: Value,
    heap_ptr: Value,
    base_offset: u64,
    offset: Value,
    lower: Value,
    end: Value,
    size: SixBitSize,
) -> Value {
    // Fast path: 1-bit drive.
    //
    // Since the function has the invariant that at least one bit falls within the bounds, we don't
    // have to do a bounds check. Additionally, 1 bit can never span more than one word, so we can
    // also ignore that.
    if size == SixBitSize::N1 {
        let abs_offset = b.ins().iadd_imm_u(offset, base_offset as i64);
        let woff = b.ins().ushr_imm_u(abs_offset, 6);
        let boff = b.ins().band_imm_u(abs_offset, 0x3F);

        let woff_byte = b.ins().ishl_imm_u(woff, 3);
        let wptr = b.ins().iadd(heap_ptr, woff_byte);
        let old_word = b.ins().load(I64, mem(), wptr, 0);

        let old_value = extract_value_bit_dyn(b, old_word, SixBitSize::N64, boff);
        let update_mask = b.ins().bxor(new_value, old_value);

        let one = b.ins().iconst(I64, 1);
        let bit_mask = b.ins().ishl(one, boff);
        let new_word = b.ins().band_not(old_word, bit_mask);
        let new_value_shifted = b.ins().ishl(new_value, boff);
        let new_word = b.ins().bor(new_word, new_value_shifted);

        b.ins().store(mem(), new_word, wptr, 0);

        return update_mask;
    }

    fn single_word(
        b: &mut FunctionBuilder,
        wptr: Value,
        boff: Value,
        mask: Value,
        value: Value,
    ) -> Value {
        let old_word = b.ins().load(I64, mem(), wptr, 0);
        let old_shifted = b.ins().ushr(old_word, boff);
        let prev = b.ins().band(mask, old_shifted);

        let mask_shifted = b.ins().ishl(mask, boff);
        let cleared = b.ins().band_not(old_word, mask_shifted);
        let value_shifted = b.ins().ishl(value, boff);
        let new_word = b.ins().bor(cleared, value_shifted);
        b.ins().store(mem(), new_word, wptr, 0);

        b.ins().bxor(prev, value)
    }

    fn double_word(
        b: &mut FunctionBuilder,
        wptr: Value,
        boff: Value,
        mask: Value,
        value: Value,
    ) -> Value {
        let tgt0 = b.ins().load(I64, mem(), wptr, 0);
        let tgt1 = b.ins().load(I64, mem(), wptr, 8);
        let c64 = b.ins().iconst(I64, 64);
        let inv_boff = b.ins().isub(c64, boff);

        let tgt0_shifted = b.ins().ushr(tgt0, boff);
        let tgt1_shifted = b.ins().ishl(tgt1, inv_boff);
        let combined = b.ins().bor(tgt0_shifted, tgt1_shifted);
        let prev = b.ins().band(mask, combined);

        // First word.
        let mask_lo = b.ins().ishl(mask, boff);
        let tgt0_cleared = b.ins().band_not(tgt0, mask_lo);
        let value_lo = b.ins().ishl(value, boff);
        let new_tgt0 = b.ins().bor(tgt0_cleared, value_lo);
        b.ins().store(mem(), new_tgt0, wptr, 0);

        // Second word.
        let mask_hi = b.ins().ushr(mask, inv_boff);
        let tgt1_cleared = b.ins().band_not(tgt1, mask_hi);
        let value_hi = b.ins().ushr(value, inv_boff);
        let new_tgt1 = b.ins().bor(tgt1_cleared, value_hi);
        b.ins().store(mem(), new_tgt1, wptr, 8);

        b.ins().bxor(prev, value)
    }

    let in_bounds_bb = b.create_block();
    let single_word_bb = b.create_block();
    let two_word_bb = b.create_block();
    let partial_bb = b.create_block();
    let part_single_word_bb = b.create_block();
    let part_two_word_bb = b.create_block();
    let post_bb = b.create_block();
    b.append_block_param(post_bb, I64);

    // Fully contained iff `lower <= offset` and `offset + size <= end`.
    // Signed, because `offset` is a signed index that may be negative.
    let above_lower = b.ins().icmp(IntCC::SignedGreaterThanOrEqual, offset, lower);
    let drive_end = b.ins().iadd_imm_s(offset, size as i64);
    let below_upper = b.ins().icmp(IntCC::SignedLessThanOrEqual, drive_end, end);
    let is_in_bounds = b.ins().band(above_lower, below_upper);
    b.ins()
        .brif(is_in_bounds, in_bounds_bb, &[], partial_bb, &[]);

    // Hot path: drive is fully in bounds.
    {
        b.switch_to_block(in_bounds_bb);
        let abs_offset = b.ins().iadd_imm_u(offset, base_offset as i64);
        let size_mask = b.ins().iconst(I64, size.mask(u64::MAX) as i64);
        let end_offset = b.ins().iadd_imm_u(abs_offset, size as i64 - 1);

        let word = b.ins().ushr_imm_u(abs_offset, 6);
        let boff = b.ins().band_imm_u(abs_offset, 0x3F);
        let endword = b.ins().ushr_imm_u(end_offset, 6);

        let word_byte = b.ins().ishl_imm_u(word, 3);
        let wptr = b.ins().iadd(heap_ptr, word_byte);

        let is_single_word = b.ins().icmp(IntCC::Equal, word, endword);
        b.ins()
            .brif(is_single_word, single_word_bb, &[], two_word_bb, &[]);

        // In bounds, single-word.
        b.switch_to_block(single_word_bb);
        let single_word_mask = single_word(b, wptr, boff, size_mask, new_value);
        b.ins().jump(post_bb, &[single_word_mask.into()]);

        // In-bounds, double-word.
        b.switch_to_block(two_word_bb);
        let two_word_mask = double_word(b, wptr, boff, size_mask, new_value);
        b.ins().jump(post_bb, &[two_word_mask.into()]);
    }

    // Cold path: only part of the drive should be done.
    {
        b.switch_to_block(partial_bb);
        b.set_cold_block(partial_bb);

        // First written bit `lo` and one-past-the-last `hi`, clamped into the signal.
        // The caller's invariant guarantees `lo < hi`.
        let drive_end = b.ins().iadd_imm_u(offset, size as i64);
        // Signed: a negative `offset` must clamp up to `lower`, not wrap to a huge unsigned
        // value.
        let lo = b.ins().smax(offset, lower);
        let hi = b.ins().smin(drive_end, end);

        let shift = b.ins().isub(lo, offset);
        let overlap = b.ins().isub(hi, lo);

        // mask = (1 << overlap) - 1. Reaching this path means the write was clipped
        // on at least one side, so `1 <= overlap < size <= 64` and the shift amount
        // stays in `1..=63`; `overlap == 64` cannot occur.
        let ones = b.ins().iconst(I64, -1);
        let c64 = b.ins().iconst(I64, 64);
        let inv_overlap = b.ins().isub(c64, overlap);
        let part_mask = b.ins().ushr(ones, inv_overlap);

        // Drop the clipped-off low bits, then the bits past the overlap, so the
        // splices below can OR the value in directly.
        let part_value = b.ins().ushr(new_value, shift);
        let part_value = b.ins().band(part_value, part_mask);

        // Same splice as the in-bounds path, with a runtime mask. `lo` and `hi` are
        // already clamped into the signal, so every word touched is in range.
        let part_bit = b.ins().iadd_imm_u(lo, base_offset as i64);
        // Last written bit: `part_bit + overlap - 1`, which is just `hi` rebased.
        let part_end = b.ins().iadd_imm_u(hi, base_offset as i64 - 1);

        let part_word = b.ins().ushr_imm_u(part_bit, 6);
        let part_boff = b.ins().band_imm_u(part_bit, 0x3F);
        let part_endword = b.ins().ushr_imm_u(part_end, 6);

        let part_word_byte = b.ins().ishl_imm_u(part_word, 3);
        let part_wptr = b.ins().iadd(heap_ptr, part_word_byte);

        let part_is_single_word = b.ins().icmp(IntCC::Equal, part_word, part_endword);
        b.ins().brif(
            part_is_single_word,
            part_single_word_bb,
            &[],
            part_two_word_bb,
            &[],
        );

        // Partial, single-word.
        b.switch_to_block(part_single_word_bb);
        b.set_cold_block(part_single_word_bb);
        let part_written = single_word(b, part_wptr, part_boff, part_mask, part_value);
        let part_written = b.ins().ishl(part_written, shift);
        b.ins().jump(post_bb, &[part_written.into()]);

        // Partial, double-word.
        b.switch_to_block(part_two_word_bb);
        b.set_cold_block(part_two_word_bb);
        let part_written = double_word(b, part_wptr, part_boff, part_mask, part_value);
        let part_written = b.ins().ishl(part_written, shift);
        b.ins().jump(post_bb, &[part_written.into()]);
    }

    b.switch_to_block(post_bb);
    b.seal_block(in_bounds_bb);
    b.seal_block(single_word_bb);
    b.seal_block(two_word_bb);
    b.seal_block(partial_bb);
    b.seal_block(part_single_word_bb);
    b.seal_block(part_two_word_bb);
    b.seal_block(post_bb);

    b.block_params(post_bb)[0]
}

/// Four-value bitwise AND of two operands given as `(val, spc)` planes,
/// returning the result `(val, spc)`. Shared by the `Binary` and `BinaryImm`
/// lowerings.
fn clif_fv_and(
    b: &mut FunctionBuilder,
    lval: Value,
    lspc: Value,
    rval: Value,
    rspc: Value,
) -> (Value, Value) {
    let a = b.ins().band(lspc, lval);
    let c = b.ins().band(rspc, rval);
    let val = b.ins().band(a, c);
    let nlv = b.ins().bnot(lval);
    let t1 = b.ins().band(lspc, nlv);
    let nrv = b.ins().bnot(rval);
    let t2 = b.ins().band(rspc, nrv);
    let t3 = b.ins().bor(t1, t2);
    let spc = b.ins().bor(t3, val);
    (val, spc)
}

/// Four-value bitwise OR of two operands given as `(val, spc)` planes.
/// Shared by the `Binary` and `BinaryImm` lowerings.
fn clif_fv_or(
    b: &mut FunctionBuilder,
    lval: Value,
    lspc: Value,
    rval: Value,
    rspc: Value,
) -> (Value, Value) {
    let a = b.ins().band(lspc, lval);
    let c = b.ins().band(rspc, rval);
    let val = b.ins().bor(a, c);
    let lsrs = b.ins().band(lspc, rspc);
    let spc = b.ins().bor(val, lsrs);
    (val, spc)
}

fn clif_fv_not(b: &mut FunctionBuilder, val: Value, spc: Value) -> (Value, Value) {
    let nsv = b.ins().bnot(val);
    let val = b.ins().band(spc, nsv);
    (val, spc)
}

/// Four-value bitwise XOR of two operands given as `(val, spc)` planes.
/// Shared by the `Binary` and `BinaryImm` lowerings.
fn clif_fv_xor(
    b: &mut FunctionBuilder,
    lval: Value,
    lspc: Value,
    rval: Value,
    rspc: Value,
) -> (Value, Value) {
    let spc = b.ins().band(lspc, rspc);
    let xv = b.ins().bxor(lval, rval);
    let val = b.ins().band(spc, xv);
    (val, spc)
}

fn clif_fv_andnot(
    b: &mut FunctionBuilder,
    lval: Value,
    lspc: Value,
    rval: Value,
    rspc: Value,
) -> (Value, Value) {
    let a = b.ins().band(lspc, lval);
    let nrv = b.ins().bnot(rval);
    let c = b.ins().band(rspc, nrv);
    let val = b.ins().band(a, c);
    let nlv = b.ins().bnot(lval);
    let t1 = b.ins().band(lspc, nlv);
    let t2 = b.ins().band(rspc, rval);
    let t3 = b.ins().bor(t1, t2);
    let spc = b.ins().bor(t3, val);
    (val, spc)
}

fn clif_fv_ornot(
    b: &mut FunctionBuilder,
    lval: Value,
    lspc: Value,
    rval: Value,
    rspc: Value,
) -> (Value, Value) {
    let a = b.ins().band(lspc, lval);
    let nrv = b.ins().bnot(rval);
    let c = b.ins().band(rspc, nrv);
    let val = b.ins().bor(a, c);
    let lsrs = b.ins().band(lspc, rspc);
    let spc = b.ins().bor(val, lsrs);
    (val, spc)
}

fn clif_fv_xnor(
    b: &mut FunctionBuilder,
    lval: Value,
    lspc: Value,
    rval: Value,
    rspc: Value,
) -> (Value, Value) {
    let spc = b.ins().band(lspc, rspc);
    let xv = b.ins().bxor(lval, rval);
    let nxv = b.ins().bnot(xv);
    let val = b.ins().band(spc, nxv);
    (val, spc)
}

fn clif_fv_bitwise_ceq(
    b: &mut FunctionBuilder,
    lval: Value,
    lspc: Value,
    rval: Value,
    rspc: Value,
) -> Value {
    let spc = b.ins().bxor_not(lspc, rspc);
    let val = b.ins().bxor_not(lval, rval);
    b.ins().band(spc, val)
}

fn clif_fv_copyx(
    b: &mut FunctionBuilder,
    lval: Value,
    lspc: Value,
    rval: Value,
    rspc: Value,
) -> (Value, Value) {
    let nrs = b.ins().bnot(rspc);
    let nrv = b.ins().bnot(rval);
    let cm0 = b.ins().band(nrs, nrv);
    let ncm = b.ins().bnot(cm0);
    let spc = b.ins().band(lspc, ncm);
    let val = b.ins().band(lval, ncm);
    (val, spc)
}

fn clif_fv_copyz(
    b: &mut FunctionBuilder,
    lval: Value,
    lspc: Value,
    rval: Value,
    rspc: Value,
) -> (Value, Value) {
    let nrs = b.ins().bnot(rspc);
    let cm0 = b.ins().band(nrs, rval);
    let ncm = b.ins().bnot(cm0);
    let spc = b.ins().band(lspc, ncm);
    let val = b.ins().bor(lval, cm0);
    (val, spc)
}

fn clif_fv_resolve_wire(
    b: &mut FunctionBuilder,
    lval: Value,
    lspc: Value,
    rval: Value,
    rspc: Value,
) -> (Value, Value) {
    // val = lval & rval
    // spc = (lspc & (rspc ^ rval)) ^ (lval & rspc)
    let val = b.ins().band(lval, rval);
    let rhs_differs = b.ins().bxor(rspc, rval);
    let from_lspc = b.ins().band(lspc, rhs_differs);
    let from_rspc = b.ins().band(lval, rspc);
    let spc = b.ins().bxor(from_lspc, from_rspc);
    (val, spc)
}

fn clif_fv_resolve_wand(
    b: &mut FunctionBuilder,
    lval: Value,
    lspc: Value,
    rval: Value,
    rspc: Value,
) -> (Value, Value) {
    // val = lval & rval
    // spc = (lspc & (rval | !lval)) | (rspc & (lval | !rval))
    let val = b.ins().band(lval, rval);
    let lhs_keeps = b.ins().bor_not(rval, lval);
    let from_lspc = b.ins().band(lspc, lhs_keeps);
    let rhs_keeps = b.ins().bor_not(lval, rval);
    let from_rspc = b.ins().band(rspc, rhs_keeps);
    let spc = b.ins().bor(from_lspc, from_rspc);
    (val, spc)
}

fn clif_fv_resolve_wor(
    b: &mut FunctionBuilder,
    lval: Value,
    lspc: Value,
    rval: Value,
    rspc: Value,
) -> (Value, Value) {
    // val = (lval & (rval | lspc)) | (rval & rspc)
    // spc = (lspc & (lval | (rspc ^ rval))) | (rspc & (rval | (lspc ^ lval)))
    let rval_or_lspc = b.ins().bor(rval, lspc);
    let lhs_val = b.ins().band(lval, rval_or_lspc);
    let rhs_one = b.ins().band(rval, rspc);
    let val = b.ins().bor(lhs_val, rhs_one);

    let rhs_zero_or_z = b.ins().bxor(rspc, rval);
    let lhs_keeps = b.ins().bor(lval, rhs_zero_or_z);
    let from_lspc = b.ins().band(lspc, lhs_keeps);
    let lhs_zero_or_z = b.ins().bxor(lspc, lval);
    let rhs_keeps = b.ins().bor(rval, lhs_zero_or_z);
    let from_rspc = b.ins().band(rspc, rhs_keeps);
    let spc = b.ins().bor(from_lspc, from_rspc);
    (val, spc)
}

fn clif_tv_resolve_wire(
    b: &mut FunctionBuilder,
    lhs: Value,
    rhs: Value,
    size: SixBitSize,
) -> (Value, Value) {
    let val = b.ins().band(lhs, rhs);
    let differ = b.ins().bxor(lhs, rhs);
    let spc = b.ins().bnot(differ);
    let spc = maskvsbs(b, spc, size);
    (val, spc)
}

fn clif_fv_negedge(
    b: &mut FunctionBuilder,
    lval: Value,
    lspc: Value,
    rval: Value,
    rspc: Value,
) -> Value {
    // Negedge: (xspc & xval & (!yspc | !yval)) | (!xspc & yspc & !yval)
    let nxspc = b.ins().bnot(lspc);
    let nyspc = b.ins().bnot(rspc);
    let nyval = b.ins().bnot(rval);
    let t0 = b.ins().band(lspc, lval);
    let t1 = b.ins().bor(nyspc, nyval);
    let a = b.ins().band(t0, t1);
    let t2 = b.ins().band(nxspc, rspc);
    let c = b.ins().band(t2, nyval);
    b.ins().bor(a, c)
}

fn sign_extend(
    b: &mut FunctionBuilder,
    val: Value,
    dst_size: SixBitSize,
    src_size: SixBitSize,
) -> Value {
    debug_assert!(dst_size >= src_size);
    if dst_size == src_size {
        return val;
    }

    let sh = 64 - src_size as i64;
    let up = b.ins().ishl_imm_u(val, sh);
    let sext = b.ins().sshr_imm_u(up, sh);
    maskvsbs(b, sext, dst_size)
}

/// Arithmetic shift right of a `size`-wide value by a compile-time constant
/// `amount`: sign-extend bit `size-1` up to i64, arithmetic-shift by `amount`
/// (clamped to 63 so a shift >= width fills with the sign bit), then re-mask is
/// left to the caller. Shared by the two- and four-value `ShiftImm` lowerings.
fn sign_shift_right(b: &mut FunctionBuilder, s: Value, amount: u32, size: u32) -> Value {
    let shb = (64 - size) as i64;
    let up = b.ins().ishl_imm_u(s, shb);
    let se = b.ins().sshr_imm_u(up, shb);
    let amt = amount.min(63) as i64;
    b.ins().sshr_imm_u(se, amt)
}

/// Bitwise four-value merge of two same-width values, one 64-bit word at a time:
/// a result bit is known only where both inputs are known and agree, and is `x`
/// (`spc` clear, `val` clear) everywhere else. The Cranelift mirror of
/// [`vogls_bits::select_merge::select_merge`], used for a `Select` whose
/// condition is `x`/`z` and so picks neither arm.
///
/// Returns `(val, spc)`. Bits above the value's width stay zero in both planes
/// as long as they are zero in the inputs.
fn clif_select_merge(
    b: &mut FunctionBuilder,
    lval: Value,
    lspc: Value,
    rval: Value,
    rspc: Value,
) -> (Value, Value) {
    let both_known = b.ins().band(lspc, rspc);
    let differ = b.ins().bxor(lval, rval);
    let agree = b.ins().bnot(differ);
    let spc = b.ins().band(both_known, agree);
    let val = b.ins().band(lval, spc);
    (val, spc)
}

/// Word counts below this are emitted as straight-line loads/stores.
const WIDE_COPY_UNROLL_LIMIT: u32 = 3;

/// Copy `words` 64-bit words from `src_ptr` to `dst_ptr`.
fn wide_copy(b: &mut FunctionBuilder, dst_ptr: Value, src_ptr: Value, words: u32) {
    // For small amount, we use a manually unrolled version.
    if words < WIDE_COPY_UNROLL_LIMIT {
        for i in 0..words {
            let off = (i * 8) as i32;
            let w = b.ins().load(I64, mem(), src_ptr, off);
            b.ins().store(mem(), w, dst_ptr, off);
        }
        return;
    }

    // words >= 1 here, so we can use a `do { ... } while ()` loop.
    let ptr_ty = b.func.dfg.value_type(dst_ptr);
    let loop_bb = b.create_block();
    let post_bb = b.create_block();
    b.append_block_param(loop_bb, ptr_ty);

    let zero = b.ins().iconst(ptr_ty, 0);
    b.ins().jump(loop_bb, &[zero.into()]);

    b.switch_to_block(loop_bb);
    let off = b.block_params(loop_bb)[0];
    let src = b.ins().iadd(src_ptr, off);
    let dst = b.ins().iadd(dst_ptr, off);
    let w = b.ins().load(I64, mem(), src, 0);
    b.ins().store(mem(), w, dst, 0);
    let next = b.ins().iadd_imm_u(off, 8);
    let more = b
        .ins()
        .icmp_imm_u(IntCC::UnsignedLessThan, next, i64::from(words) * 8);
    b.ins().brif(more, loop_bb, &[next.into()], post_bb, &[]);

    b.switch_to_block(post_bb);
    b.seal_block(loop_bb);
    b.seal_block(post_bb);
}

/// Like [`wide_copy`], but each dst word straddles two src words: `dst[i] =
/// (src[i + 1] << shift) | (src[i] >> (64 - shift))` for `0 < shift < 64`.
/// Reads `src[0..=words]`.
fn wide_copy_shifted(
    b: &mut FunctionBuilder,
    dst_ptr: Value,
    src_ptr: Value,
    words: u32,
    shift: u32,
) {
    debug_assert!(0 < shift && shift < 64);
    let word = |b: &mut FunctionBuilder, src: Value, off: i32| {
        let lo = b.ins().load(I64, mem(), src, off);
        let hi = b.ins().load(I64, mem(), src, off + 8);
        let lo = b.ins().ushr_imm_u(lo, i64::from(64 - shift));
        let hi = b.ins().ishl_imm_u(hi, i64::from(shift));
        b.ins().bor(hi, lo)
    };

    // For small amount, we use a manually unrolled version.
    if words < WIDE_COPY_UNROLL_LIMIT {
        for i in 0..words {
            let off = (i * 8) as i32;
            let w = word(b, src_ptr, off);
            b.ins().store(mem(), w, dst_ptr, off);
        }
        return;
    }

    // words >= 1 here, so we can use a `do { ... } while ()` loop.
    let ptr_ty = b.func.dfg.value_type(dst_ptr);
    let loop_bb = b.create_block();
    let post_bb = b.create_block();
    b.append_block_param(loop_bb, ptr_ty);

    let zero = b.ins().iconst(ptr_ty, 0);
    b.ins().jump(loop_bb, &[zero.into()]);

    b.switch_to_block(loop_bb);
    let off = b.block_params(loop_bb)[0];
    let src = b.ins().iadd(src_ptr, off);
    let dst = b.ins().iadd(dst_ptr, off);
    let w = word(b, src, 0);
    b.ins().store(mem(), w, dst, 0);
    let next = b.ins().iadd_imm_u(off, 8);
    let more = b
        .ins()
        .icmp_imm_u(IntCC::UnsignedLessThan, next, i64::from(words) * 8);
    b.ins().brif(more, loop_bb, &[next.into()], post_bb, &[]);

    b.switch_to_block(post_bb);
    b.seal_block(loop_bb);
    b.seal_block(post_bb);
}

/// Store `val` into `words` consecutive 64-bit words starting at `dst_ptr`.
/// Unrolled below [`WIDE_COPY_UNROLL_LIMIT`] words, a loop otherwise.
fn wide_splat(b: &mut FunctionBuilder, dst_ptr: Value, val: Value, words: u32) {
    // For small amount, we use a manually unrolled version.
    if words < WIDE_COPY_UNROLL_LIMIT {
        for i in 0..words {
            b.ins().store(mem(), val, dst_ptr, (i * 8) as i32);
        }
        return;
    }

    // words >= 1 here, so we can use a `do { ... } while ()` loop.
    let ptr_ty = b.func.dfg.value_type(dst_ptr);
    let loop_bb = b.create_block();
    let post_bb = b.create_block();
    b.append_block_param(loop_bb, ptr_ty);

    let zero = b.ins().iconst(ptr_ty, 0);
    b.ins().jump(loop_bb, &[zero.into()]);

    b.switch_to_block(loop_bb);
    let off = b.block_params(loop_bb)[0];
    let dst = b.ins().iadd(dst_ptr, off);
    b.ins().store(mem(), val, dst, 0);
    let next = b.ins().iadd_imm_u(off, 8);
    let more = b
        .ins()
        .icmp_imm_u(IntCC::UnsignedLessThan, next, i64::from(words) * 8);
    b.ins().brif(more, loop_bb, &[next.into()], post_bb, &[]);

    b.switch_to_block(post_bb);
    b.seal_block(loop_bb);
    b.seal_block(post_bb);
}

/// Truncate one plane: the low `dsize` bits of the wide plane at `src_ptr` into
/// the wide plane at `dst_ptr`.
fn wide_truncate_plane(b: &mut FunctionBuilder, dst_ptr: Value, dsize: u32, src_ptr: Value) {
    let whole = dsize / 64;
    wide_copy(b, dst_ptr, src_ptr, whole);
    if !dsize.is_multiple_of(64) {
        let off = (whole * 8) as i32;
        let w = b.ins().load(I64, mem(), src_ptr, off);
        let w = b.ins().band_imm_u(w, super::top_i64(dsize));
        b.ins().store(mem(), w, dst_ptr, off);
    }
}

/// The top bit (bit `size - 1`) of the wide plane at `src_ptr`, replicated
/// over a whole word.
fn wide_sign_fill(b: &mut FunctionBuilder, src_ptr: Value, size: u32) -> Value {
    let top = b
        .ins()
        .load(I64, mem(), src_ptr, ((nwords(size) - 1) * 8) as i32);
    let bit = (size - 1) % 64;
    let up = b.ins().ishl_imm_u(top, i64::from(63 - bit));
    b.ins().sshr_imm_u(up, 63)
}

/// Extend one plane: the wide `ssize`-bit plane at `src_ptr` into the wide
/// `dsize`-bit plane at `dst_ptr`, with every bit from `ssize` up taken from
/// `fill` (a whole-word pattern) and the top word masked.
fn wide_extend_plane(
    b: &mut FunctionBuilder,
    dst_ptr: Value,
    dsize: u32,
    src_ptr: Value,
    ssize: u32,
    fill: Value,
) {
    let (sn, dn) = (nwords(ssize), nwords(dsize));

    // The whole src words.
    wide_copy(b, dst_ptr, src_ptr, ssize / 64);

    // The partial src top word, with the fill above the src bits.
    let partial = ssize % 64;
    if partial != 0 {
        let off = ((sn - 1) * 8) as i32;
        let w = b.ins().load(I64, mem(), src_ptr, off);
        let ext = b.ins().band_imm_u(fill, !((1u64 << partial) - 1) as i64);
        let mut w = b.ins().bor(w, ext);
        if sn == dn {
            w = b.ins().band_imm_u(w, super::top_i64(dsize));
        }
        b.ins().store(mem(), w, dst_ptr, off);
    }

    wide_fill_tail(b, dst_ptr, dsize, sn, fill);
}

/// Fill words `[from, dn)` of the wide `dsize`-bit plane at `dst_ptr` with
/// `fill`, masking the top word.
fn wide_fill_tail(b: &mut FunctionBuilder, dst_ptr: Value, dsize: u32, from: u32, fill: Value) {
    let dn = nwords(dsize);
    if from >= dn {
        return;
    }
    let fill_ptr = b.ins().iadd_imm_u(dst_ptr, i64::from(from * 8));
    wide_splat(b, fill_ptr, fill, dsize / 64 - from);
    if !dsize.is_multiple_of(64) {
        let top = b.ins().band_imm_u(fill, super::top_i64(dsize));
        b.ins().store(mem(), top, dst_ptr, ((dn - 1) * 8) as i32);
    }
}

/// Fill a wide (>64) value's word block with a single four-value logic value
/// (every bit set to `value`), masking the top word. For a four-value dst the
/// heap layout is n spc words then n val words.
pub(super) fn wide_fill(
    b: &mut FunctionBuilder,
    ptr: Type,
    cldctx: Value,
    loc: WideLoc,
    size: u32,
    mode: LogicMode,
    value: vogls_bits::arithmetic::FvLogicValue,
) {
    let n = nwords(size);
    let pattern = |bit: bool| if bit { -1i64 } else { 0 };

    let base_ptr = loc.addr(b, ptr, cldctx, 0);

    let (val_off, spc) = match mode {
        LogicMode::TwoValue => (0, None),
        LogicMode::FourValue => ((n * 8) as i32, Some(value.spc())),
    };

    if n < WIDE_COPY_UNROLL_LIMIT {
        // Unrolled: each word is masked to the bits of the value it holds,
        // which is only a partial mask for the top word.
        for i in 0..n {
            let bits = cmp::min(size - i * 64, 64);
            let mask = (u64::MAX >> (64 - bits)) as i64;
            let off = (i * 8) as i32;
            let val_w = b.ins().iconst(I64, pattern(value.val()) & mask);
            b.ins().store(mem(), val_w, base_ptr, val_off + off);
            if let Some(bit) = spc {
                let spc_w = b.ins().iconst(I64, pattern(bit) & mask);
                b.ins().store(mem(), spc_w, base_ptr, off);
            }
        }
        return;
    }

    // Loop over every word not cut off by the value's size; full_words >= 1
    // here, so we can use a `do { ... } while ()` loop.
    let full_words = size / 64;
    let val_full = b.ins().iconst(I64, pattern(value.val()));
    let spc_full = spc.map(|bit| b.ins().iconst(I64, pattern(bit)));

    let loop_bb = b.create_block();
    let post_bb = b.create_block();
    b.append_block_param(loop_bb, ptr);

    let zero = b.ins().iconst(ptr, 0);
    b.ins().jump(loop_bb, &[zero.into()]);

    b.switch_to_block(loop_bb);
    let off = b.block_params(loop_bb)[0];
    let dst = b.ins().iadd(base_ptr, off);
    b.ins().store(mem(), val_full, dst, val_off);
    if let Some(spc_full) = spc_full {
        b.ins().store(mem(), spc_full, dst, 0);
    }
    let next = b.ins().iadd_imm_u(off, 8);
    let more = b
        .ins()
        .icmp_imm_u(IntCC::UnsignedLessThan, next, i64::from(full_words) * 8);
    b.ins().brif(more, loop_bb, &[next.into()], post_bb, &[]);

    b.switch_to_block(post_bb);
    b.seal_block(loop_bb);
    b.seal_block(post_bb);

    // A partial top word of each plane is masked to the value's size.
    if !size.is_multiple_of(64) {
        let top_mask = (u64::MAX >> (64 - size % 64)) as i64;
        let top_off = (full_words * 8) as i32;
        let val_top = b.ins().iconst(I64, pattern(value.val()) & top_mask);
        b.ins().store(mem(), val_top, base_ptr, val_off + top_off);
        if let Some(bit) = spc {
            let spc_top = b.ins().iconst(I64, pattern(bit) & top_mask);
            b.ins().store(mem(), spc_top, base_ptr, top_off);
        }
    }
}

/// Two-value unsigned divide with div-by-zero yielding 0 (substitute a divisor
/// of 1 to avoid a hardware trap, then force the result to 0). Shared by the
/// `Binary` and `BinaryImm` lowerings.
fn clif_tv_div0(b: &mut FunctionBuilder, l: Value, r: Value) -> Value {
    let is_zero = b.ins().icmp_imm_u(IntCC::Equal, r, 0);
    let one = b.ins().iconst(I64, 1);
    let safe = b.ins().select(is_zero, one, r);
    let q = b.ins().udiv(l, safe);
    let zero = b.ins().iconst(I64, 0);
    b.ins().select(is_zero, zero, q)
}

/// Two-value unsigned remainder with mod-by-zero yielding 0. See [`clif_tv_div0`].
fn clif_tv_mod0(b: &mut FunctionBuilder, l: Value, r: Value) -> Value {
    let is_zero = b.ins().icmp_imm_u(IntCC::Equal, r, 0);
    let one = b.ins().iconst(I64, 1);
    let safe = b.ins().select(is_zero, one, r);
    let q = b.ins().urem(l, safe);
    let zero = b.ins().iconst(I64, 0);
    b.ins().select(is_zero, zero, q)
}

/// Two-value unsigned divide for the x-on-div-by-zero variants. Substitutes a
/// divisor of 1 to avoid a hardware trap and returns `(quotient, nz)` where `nz`
/// is the non-zero-divisor flag; the caller injects x when `nz` is false (a
/// four-value dst). Shared by the `Binary` and `BinaryImm` lowerings.
fn clif_tv_divx(b: &mut FunctionBuilder, l: Value, r: Value) -> (Value, Value) {
    let nz = b.ins().icmp_imm_u(IntCC::NotEqual, r, 0);
    let one = b.ins().iconst(I64, 1);
    let safe = b.ins().select(nz, r, one);
    let q = b.ins().udiv(l, safe);
    (q, nz)
}

/// Two-value unsigned remainder for the x-on-mod-by-zero variants. See
/// [`clif_tv_divx`].
fn clif_tv_modx(b: &mut FunctionBuilder, l: Value, r: Value) -> (Value, Value) {
    let nz = b.ins().icmp_imm_u(IntCC::NotEqual, r, 0);
    let one = b.ins().iconst(I64, 1);
    let safe = b.ins().select(nz, r, one);
    let q = b.ins().urem(l, safe);
    (q, nz)
}

/// Gate an x-on-div-by-zero result (`raw`, `nz` from [`clif_tv_divx`]/
/// [`clif_tv_modx`]) for a four-value dst with fully-known operands: the result
/// is `raw` masked to `dsize` when the divisor is non-zero, else all-x. Shared
/// by the two-value-operand `Binary` and `BinaryImm` x-division lowerings.
fn clif_divx_gate(b: &mut FunctionBuilder, raw: Value, nz: Value, dsize: u32) -> (Value, Value) {
    let rawm = maskv(b, raw, dsize);
    let zero = b.ins().iconst(I64, 0);
    let mfull = b.ins().iconst(I64, mask_of(dsize));
    let val = b.ins().select(nz, rawm, zero);
    let spc = b.ins().select(nz, mfull, zero);
    (val, spc)
}

/// Gate a four-value arithmetic result on both operands being fully known:
/// if either operand has an x/z bit (or the optional `extra_known` flag is
/// false) the whole result is x, else it is `raw` masked to `dsize` with a
/// full special plane. Shared by the `Binary` and `BinaryImm` lowerings.
#[expect(clippy::too_many_arguments)]
fn clif_fv_arith(
    b: &mut FunctionBuilder,
    raw: Value,
    lspc: Value,
    lsize: u32,
    rspc: Value,
    rsize: u32,
    dsize: u32,
    extra_known: Option<Value>,
) -> (Value, Value) {
    let a = b.ins().icmp_imm_u(IntCC::Equal, lspc, mask_of(lsize));
    let c = b.ins().icmp_imm_u(IntCC::Equal, rspc, mask_of(rsize));
    let bk = b.ins().band(a, c);
    let gate = match extra_known {
        Some(x) => b.ins().band(bk, x),
        None => bk,
    };
    let rawm = maskv(b, raw, dsize);
    let zero = b.ins().iconst(I64, 0);
    let mfull = b.ins().iconst(I64, mask_of(dsize));
    let val = b.ins().select(gate, rawm, zero);
    let spc = b.ins().select(gate, mfull, zero);
    (val, spc)
}

fn wide_binary_bitwise(
    b: &mut FunctionBuilder,
    wide_map: &WideMap,
    size: VectorSize,
    ptr: Type,
    params: &Params,
    dst: VariableKey,
    lhs: VariableKey,
    rhs: VariableKey,
    tv: impl Fn(&mut FunctionBuilder, Value, Value) -> Value,
    fv: impl Fn(&mut FunctionBuilder, Value, Value, Value, Value) -> (Value, Value),
    needs_mask: bool,
) {
    let dst_base = wide_map[&dst].addr(b, ptr, params.cldctx, 0);
    let lhs_base = wide_map[&lhs].addr(b, ptr, params.cldctx, 0);
    let rhs_base = wide_map[&rhs].addr(b, ptr, params.cldctx, 0);

    match dst.mode() {
        LogicMode::TwoValue => {
            clif_binary_bitwise(
                b,
                size,
                dst_base,
                lhs_base,
                rhs_base,
                TvTvFn {
                    iter: tv,
                    mask: needs_mask,
                },
            );
        }
        LogicMode::FourValue => {
            clif_binary_bitwise(
                b,
                size,
                dst_base,
                lhs_base,
                rhs_base,
                FvFvFn {
                    iter: fv,
                    val_mask: needs_mask,
                    spc_mask: needs_mask,
                },
            );
        }
    }
}

trait UnaryLowerFn {
    fn lower(&mut self, b: &mut FunctionBuilder, size: VectorSize, dst_ptr: Value, src_ptr: Value);
    fn finish(&mut self, b: &mut FunctionBuilder, size: VectorSize, dst_ptr: Value);
}
trait BinaryLowerFn {
    fn lower(
        &mut self,
        b: &mut FunctionBuilder,
        size: VectorSize,
        dst_ptr: Value,
        lhs_ptr: Value,
        rhs_ptr: Value,
    );
    fn finish(&mut self, b: &mut FunctionBuilder, size: VectorSize, dst_ptr: Value);
}

struct TvTvFn<F> {
    iter: F,
    mask: bool,
}
struct TvFvFn<F> {
    iter: F,
    spc_mask: bool,
    val_mask: bool,
}
struct FvFvFn<F> {
    iter: F,
    spc_mask: bool,
    val_mask: bool,
}
struct FvTvFn<F> {
    iter: F,
    mask: bool,
}

impl<F: FnMut(&mut FunctionBuilder, Value) -> Value> UnaryLowerFn for TvTvFn<F> {
    fn lower(
        &mut self,
        b: &mut FunctionBuilder,
        _size: VectorSize,
        dst_ptr: Value,
        src_ptr: Value,
    ) {
        let src = b.ins().load(I64, mem(), src_ptr, 0);
        let out = (self.iter)(b, src);
        b.ins().store(mem(), out, dst_ptr, 0);
    }

    fn finish(&mut self, b: &mut FunctionBuilder, size: VectorSize, dst_ptr: Value) {
        if self.mask
            && let Some(mask_size) = SixBitSize::last_word_size(size)
        {
            let last_word = b.ins().load(I64, mem(), dst_ptr, 0);
            let masked = maskvsbs(b, last_word, mask_size);
            b.ins().store(mem(), masked, dst_ptr, 0);
        }
    }
}
impl<F: FnMut(&mut FunctionBuilder, Value) -> (Value, Value)> UnaryLowerFn for TvFvFn<F> {
    fn lower(&mut self, b: &mut FunctionBuilder, size: VectorSize, dst_ptr: Value, src_ptr: Value) {
        let val_offset = (HeapAlignment::spc_offset_to_val_offset(size, 0) / 8) as i32;
        let src = b.ins().load(I64, mem(), src_ptr, 0);
        let (val, spc) = (self.iter)(b, src);
        b.ins().store(mem(), spc, dst_ptr, 0);
        b.ins().store(mem(), val, dst_ptr, val_offset);
    }

    fn finish(&mut self, b: &mut FunctionBuilder, size: VectorSize, dst_ptr: Value) {
        if (self.spc_mask || self.val_mask)
            && let Some(mask_size) = SixBitSize::last_word_size(size)
        {
            let val_offset = (HeapAlignment::spc_offset_to_val_offset(size, 0) / 8) as i32;
            if self.spc_mask {
                let last_word_spc = b.ins().load(I64, mem(), dst_ptr, 0);
                let masked_spc = maskvsbs(b, last_word_spc, mask_size);
                b.ins().store(mem(), masked_spc, dst_ptr, 0);
            }
            if self.val_mask {
                let last_word_val = b.ins().load(I64, mem(), dst_ptr, val_offset);
                let masked_val = maskvsbs(b, last_word_val, mask_size);
                b.ins().store(mem(), masked_val, dst_ptr, val_offset);
            }
        }
    }
}
impl<F: FnMut(&mut FunctionBuilder, Value, Value) -> Value> UnaryLowerFn for FvTvFn<F> {
    fn lower(&mut self, b: &mut FunctionBuilder, size: VectorSize, dst_ptr: Value, src_ptr: Value) {
        let val_offset = (HeapAlignment::spc_offset_to_val_offset(size, 0) / 8) as i32;
        let spc = b.ins().load(I64, mem(), src_ptr, 0);
        let val = b.ins().load(I64, mem(), src_ptr, val_offset);
        let out = (self.iter)(b, val, spc);
        b.ins().store(mem(), out, dst_ptr, 0);
    }

    fn finish(&mut self, b: &mut FunctionBuilder, size: VectorSize, dst_ptr: Value) {
        if self.mask
            && let Some(mask_size) = SixBitSize::last_word_size(size)
        {
            let last_word = b.ins().load(I64, mem(), dst_ptr, 0);
            let masked = maskvsbs(b, last_word, mask_size);
            b.ins().store(mem(), masked, dst_ptr, 0);
        }
    }
}
impl<F: FnMut(&mut FunctionBuilder, Value, Value) -> (Value, Value)> UnaryLowerFn for FvFvFn<F> {
    fn lower(&mut self, b: &mut FunctionBuilder, size: VectorSize, dst_ptr: Value, src_ptr: Value) {
        let val_offset = (HeapAlignment::spc_offset_to_val_offset(size, 0) / 8) as i32;
        let spc = b.ins().load(I64, mem(), src_ptr, 0);
        let val = b.ins().load(I64, mem(), src_ptr, val_offset);
        let (val, spc) = (self.iter)(b, val, spc);
        b.ins().store(mem(), spc, dst_ptr, 0);
        b.ins().store(mem(), val, dst_ptr, val_offset);
    }

    fn finish(&mut self, b: &mut FunctionBuilder, size: VectorSize, dst_ptr: Value) {
        if (self.spc_mask || self.val_mask)
            && let Some(mask_size) = SixBitSize::last_word_size(size)
        {
            let val_offset = (HeapAlignment::spc_offset_to_val_offset(size, 0) / 8) as i32;
            if self.spc_mask {
                let last_word_spc = b.ins().load(I64, mem(), dst_ptr, 0);
                let masked_spc = maskvsbs(b, last_word_spc, mask_size);
                b.ins().store(mem(), masked_spc, dst_ptr, 0);
            }
            if self.val_mask {
                let last_word_val = b.ins().load(I64, mem(), dst_ptr, val_offset);
                let masked_val = maskvsbs(b, last_word_val, mask_size);
                b.ins().store(mem(), masked_val, dst_ptr, val_offset);
            }
        }
    }
}

impl<F: FnMut(&mut FunctionBuilder, Value, Value) -> Value> BinaryLowerFn for TvTvFn<F> {
    fn lower(
        &mut self,
        b: &mut FunctionBuilder,
        _size: VectorSize,
        dst_ptr: Value,
        lhs_ptr: Value,
        rhs_ptr: Value,
    ) {
        let lhs = b.ins().load(I64, mem(), lhs_ptr, 0);
        let rhs = b.ins().load(I64, mem(), rhs_ptr, 0);
        let out = (self.iter)(b, lhs, rhs);
        b.ins().store(mem(), out, dst_ptr, 0);
    }

    fn finish(&mut self, b: &mut FunctionBuilder, size: VectorSize, dst_ptr: Value) {
        if self.mask
            && let Some(mask_size) = SixBitSize::last_word_size(size)
        {
            let last_word = b.ins().load(I64, mem(), dst_ptr, 0);
            let masked = maskvsbs(b, last_word, mask_size);
            b.ins().store(mem(), masked, dst_ptr, 0);
        }
    }
}
impl<F: FnMut(&mut FunctionBuilder, Value, Value) -> (Value, Value)> BinaryLowerFn for TvFvFn<F> {
    fn lower(
        &mut self,
        b: &mut FunctionBuilder,
        size: VectorSize,
        dst_ptr: Value,
        lhs_ptr: Value,
        rhs_ptr: Value,
    ) {
        let val_offset = (HeapAlignment::spc_offset_to_val_offset(size, 0) / 8) as i32;
        let lhs = b.ins().load(I64, mem(), lhs_ptr, 0);
        let rhs = b.ins().load(I64, mem(), rhs_ptr, 0);
        let (val, spc) = (self.iter)(b, lhs, rhs);
        b.ins().store(mem(), spc, dst_ptr, 0);
        b.ins().store(mem(), val, dst_ptr, val_offset);
    }

    fn finish(&mut self, b: &mut FunctionBuilder, size: VectorSize, dst_ptr: Value) {
        if (self.spc_mask || self.val_mask)
            && let Some(mask_size) = SixBitSize::last_word_size(size)
        {
            let val_offset = (HeapAlignment::spc_offset_to_val_offset(size, 0) / 8) as i32;
            if self.spc_mask {
                let last_word_spc = b.ins().load(I64, mem(), dst_ptr, 0);
                let masked_spc = maskvsbs(b, last_word_spc, mask_size);
                b.ins().store(mem(), masked_spc, dst_ptr, 0);
            }
            if self.val_mask {
                let last_word_val = b.ins().load(I64, mem(), dst_ptr, val_offset);
                let masked_val = maskvsbs(b, last_word_val, mask_size);
                b.ins().store(mem(), masked_val, dst_ptr, val_offset);
            }
        }
    }
}
impl<F: FnMut(&mut FunctionBuilder, Value, Value, Value, Value) -> Value> BinaryLowerFn
    for FvTvFn<F>
{
    fn lower(
        &mut self,
        b: &mut FunctionBuilder,
        size: VectorSize,
        dst_ptr: Value,
        lhs_ptr: Value,
        rhs_ptr: Value,
    ) {
        let val_offset = (HeapAlignment::spc_offset_to_val_offset(size, 0) / 8) as i32;
        let lhs_spc = b.ins().load(I64, mem(), lhs_ptr, 0);
        let lhs_val = b.ins().load(I64, mem(), lhs_ptr, val_offset);
        let rhs_spc = b.ins().load(I64, mem(), rhs_ptr, 0);
        let rhs_val = b.ins().load(I64, mem(), rhs_ptr, val_offset);
        let out = (self.iter)(b, lhs_val, lhs_spc, rhs_val, rhs_spc);
        b.ins().store(mem(), out, dst_ptr, 0);
    }

    fn finish(&mut self, b: &mut FunctionBuilder, size: VectorSize, dst_ptr: Value) {
        if self.mask
            && let Some(mask_size) = SixBitSize::last_word_size(size)
        {
            let last_word = b.ins().load(I64, mem(), dst_ptr, 0);
            let masked = maskvsbs(b, last_word, mask_size);
            b.ins().store(mem(), masked, dst_ptr, 0);
        }
    }
}
impl<F: FnMut(&mut FunctionBuilder, Value, Value, Value, Value) -> (Value, Value)> BinaryLowerFn
    for FvFvFn<F>
{
    fn lower(
        &mut self,
        b: &mut FunctionBuilder,
        size: VectorSize,
        dst_ptr: Value,
        lhs_ptr: Value,
        rhs_ptr: Value,
    ) {
        let val_offset = (HeapAlignment::spc_offset_to_val_offset(size, 0) / 8) as i32;
        let lhs_spc = b.ins().load(I64, mem(), lhs_ptr, 0);
        let lhs_val = b.ins().load(I64, mem(), lhs_ptr, val_offset);
        let rhs_spc = b.ins().load(I64, mem(), rhs_ptr, 0);
        let rhs_val = b.ins().load(I64, mem(), rhs_ptr, val_offset);
        let (out_val, out_spc) = (self.iter)(b, lhs_val, lhs_spc, rhs_val, rhs_spc);
        b.ins().store(mem(), out_spc, dst_ptr, 0);
        b.ins().store(mem(), out_val, dst_ptr, val_offset);
    }

    fn finish(&mut self, b: &mut FunctionBuilder, size: VectorSize, dst_ptr: Value) {
        if (self.spc_mask || self.val_mask)
            && let Some(mask_size) = SixBitSize::last_word_size(size)
        {
            let val_offset = (HeapAlignment::spc_offset_to_val_offset(size, 0) / 8) as i32;
            if self.spc_mask {
                let last_word_spc = b.ins().load(I64, mem(), dst_ptr, 0);
                let masked_spc = maskvsbs(b, last_word_spc, mask_size);
                b.ins().store(mem(), masked_spc, dst_ptr, 0);
            }
            if self.val_mask {
                let last_word_val = b.ins().load(I64, mem(), dst_ptr, val_offset);
                let masked_val = maskvsbs(b, last_word_val, mask_size);
                b.ins().store(mem(), masked_val, dst_ptr, val_offset);
            }
        }
    }
}

fn clif_unary_bitwise(
    b: &mut FunctionBuilder,
    size: VectorSize,
    dst_base: Value,
    src_base: Value,
    mut f: impl UnaryLowerFn,
) {
    let nwords = nwords(size.get());

    let bitwise_bb = b.create_block();
    let done_bb = b.create_block();
    let it = b.append_block_param(bitwise_bb, I64);

    let zero = b.ins().iconst(I64, 0);
    b.ins().jump(bitwise_bb, &[BlockArg::from(zero)]);

    b.switch_to_block(bitwise_bb);
    let dst_ptr = b.ins().iadd(dst_base, it);
    let src_ptr = b.ins().iadd(src_base, it);
    f.lower(b, size, dst_ptr, src_ptr);

    let next = b.ins().iadd_imm_u(it, 8);
    let lt = b
        .ins()
        .icmp_imm_u(IntCC::UnsignedLessThan, next, (nwords * 8) as i64);
    b.ins()
        .brif(lt, bitwise_bb, &[BlockArg::from(next)], done_bb, &[]);

    b.switch_to_block(done_bb);
    let last = b.ins().iadd_imm_u(dst_base, ((nwords - 1) * 8) as i64);
    f.finish(b, size, last);
}

/// Wide concat `{ high, low }` into `dst`, all pointing at heap-layout word
/// arrays (four-value: `n` special words then `n` value words). `low` occupies
/// bits `[0, low_size)`, `high` starts at bit `low_size`. Fully unrolled — the
/// per-word shift depends on `low_size % 64`, so a runtime word loop wouldn't
/// help. Operand words are read straight from their heap-layout pointers (the
/// immediate lives in a heap-reserved constant), never materialized as `iconst`s.
#[expect(clippy::too_many_arguments)]
fn clif_concat(
    b: &mut FunctionBuilder,
    is_fv: bool,
    dst_base: Value,
    dst_size: VectorSize,
    low_base: Value,
    low_size: VectorSize,
    high_base: Value,
    high_size: VectorSize,
) {
    let dn = nwords(dst_size.get());
    let low_n = nwords(low_size.get());
    let high_n = nwords(high_size.get());
    let ws = low_size.get() / 64;
    let bs = low_size.get() % 64;

    // Byte offsets of each plane in (dst, low, high): spc plane first, then val.
    let planes = [(0, 0, 0), (dn * 8, low_n * 8, high_n * 8)];
    let planes = if is_fv { &planes[..] } else { &planes[..1] };

    for &(d, l, h) in planes {
        let dst = b.ins().iadd_imm_u(dst_base, i64::from(d));
        let low = b.ins().iadd_imm_u(low_base, i64::from(l));
        let high = b.ins().iadd_imm_u(high_base, i64::from(h));

        // The whole low words.
        wide_copy(b, dst, low, ws);

        let dst_high = b.ins().iadd_imm_u(dst, i64::from(ws * 8));
        if bs == 0 {
            wide_copy(b, dst_high, high, high_n);
            continue;
        }

        // Boundary word: the partial low[ws] under the bottom of high[0]. The bits of low[ws]
        // above `bs` are not part of the value, and nothing guarantees that they are zero.
        let low_top = b.ins().load(I64, mem(), low, (ws * 8) as i32);
        let low_top = b.ins().band_imm_u(low_top, ((1u64 << bs) - 1) as i64);
        let high0 = b.ins().load(I64, mem(), high, 0);
        let high0 = b.ins().ishl_imm_u(high0, i64::from(bs));
        let w = b.ins().bor(low_top, high0);
        b.ins().store(mem(), w, dst_high, 0);

        // The words above it straddle two high words each.
        let dst_shifted = b.ins().iadd_imm_u(dst_high, 8);
        wide_copy_shifted(b, dst_shifted, high, high_n - 1, bs);

        // What spills out of high's top word, if the dst has a word for it.
        if ws + high_n < dn {
            let top = b.ins().load(I64, mem(), high, ((high_n - 1) * 8) as i32);
            let spill = b.ins().ushr_imm_u(top, i64::from(64 - bs));
            b.ins()
                .store(mem(), spill, dst_shifted, ((high_n - 1) * 8) as i32);
        }
    }
}

fn clif_binary_bitwise(
    b: &mut FunctionBuilder,
    size: VectorSize,
    dst_base: Value,
    lhs_base: Value,
    rhs_base: Value,
    mut f: impl BinaryLowerFn,
) {
    let nwords = nwords(size.get());

    let bitwise_bb = b.create_block();
    let done_bb = b.create_block();
    let it = b.append_block_param(bitwise_bb, I64);

    let zero = b.ins().iconst(I64, 0);
    b.ins().jump(bitwise_bb, &[BlockArg::from(zero)]);

    b.switch_to_block(bitwise_bb);
    let dst_ptr = b.ins().iadd(dst_base, it);
    let lhs_ptr = b.ins().iadd(lhs_base, it);
    let rhs_ptr = b.ins().iadd(rhs_base, it);
    f.lower(b, size, dst_ptr, lhs_ptr, rhs_ptr);

    let next = b.ins().iadd_imm_u(it, 8);
    let lt = b
        .ins()
        .icmp_imm_u(IntCC::UnsignedLessThan, next, (nwords * 8) as i64);
    b.ins()
        .brif(lt, bitwise_bb, &[BlockArg::from(next)], done_bb, &[]);

    b.switch_to_block(done_bb);
    let last = b.ins().iadd_imm_u(dst_base, ((nwords - 1) * 8) as i64);
    f.finish(b, size, last);
}

trait BinaryReduceFn {
    fn reduce(
        &mut self,
        b: &mut FunctionBuilder,
        size: VectorSize,
        valid_mask: Value,
        acc: Value,
        lhs_ptr: Value,
        rhs_ptr: Value,
    ) -> (Value, Value);

    fn finish(
        &mut self,
        b: &mut FunctionBuilder,
        size: VectorSize,
        lhs_base: Value,
        rhs_base: Value,
        acc: Value,
    );
}

fn clif_binary_reduce(
    b: &mut FunctionBuilder,
    size: VectorSize,
    acc0: Value,
    lhs_base: Value,
    rhs_base: Value,
    mut f: impl BinaryReduceFn,
) -> Value {
    let nwords = nwords(size.get());

    let reduce_bb = b.create_block();
    let done_bb = b.create_block();
    let it = b.append_block_param(reduce_bb, I64);
    let acc_in = b.append_block_param(reduce_bb, I64);
    let acc_out = b.append_block_param(done_bb, I64);

    let top = b.ins().iconst(I64, ((nwords - 1) * 8) as i64);
    b.ins()
        .jump(reduce_bb, &[BlockArg::from(top), BlockArg::from(acc0)]);

    b.switch_to_block(reduce_bb);
    let lhs_ptr = b.ins().iadd(lhs_base, it);
    let rhs_ptr = b.ins().iadd(rhs_base, it);
    // Live-bit mask of the current word: the top word is partial, the rest full.
    let is_top = b
        .ins()
        .icmp_imm_u(IntCC::Equal, it, ((nwords - 1) * 8) as i64);
    let top_mask = b.ins().iconst(I64, super::top_i64(size.get()));
    let all_ones = b.ins().iconst(I64, -1);
    let valid_mask = b.ins().select(is_top, top_mask, all_ones);
    let (acc, early_exit) = f.reduce(b, size, valid_mask, acc_in, lhs_ptr, rhs_ptr);

    // Continue to the next-lower word unless the fold settled or we ran out.
    let at_bottom = b.ins().icmp_imm_u(IntCC::Equal, it, 0);
    let stop = b.ins().bor(early_exit, at_bottom);
    let next = b.ins().iadd_imm_u(it, -8);
    b.ins().brif(
        stop,
        done_bb,
        &[BlockArg::from(acc)],
        reduce_bb,
        &[BlockArg::from(next), BlockArg::from(acc)],
    );

    b.switch_to_block(done_bb);
    f.finish(b, size, lhs_base, rhs_base, acc_out);
    acc_out
}

trait UnaryReduceFn {
    fn reduce(
        &mut self,
        b: &mut FunctionBuilder,
        size: VectorSize,
        valid_mask: Value,
        acc: Value,
        src_ptr: Value,
    ) -> (Value, Value);

    fn finish(&mut self, b: &mut FunctionBuilder, size: VectorSize, acc: Value);
}

/// Fold the words of the wide value at `src_base` into an I64 accumulator,
/// from the top word down, stopping early once `f.reduce` says the result is
/// settled. Mirrors [`clif_binary_reduce`].
fn clif_unary_reduce(
    b: &mut FunctionBuilder,
    size: VectorSize,
    acc0: Value,
    src_base: Value,
    mut f: impl UnaryReduceFn,
) -> Value {
    let nwords = nwords(size.get());

    let reduce_bb = b.create_block();
    let done_bb = b.create_block();
    let it = b.append_block_param(reduce_bb, I64);
    let acc_in = b.append_block_param(reduce_bb, I64);
    let acc_out = b.append_block_param(done_bb, I64);

    let top = b.ins().iconst(I64, ((nwords - 1) * 8) as i64);
    b.ins()
        .jump(reduce_bb, &[BlockArg::from(top), BlockArg::from(acc0)]);

    b.switch_to_block(reduce_bb);
    let src_ptr = b.ins().iadd(src_base, it);
    // Live-bit mask of the current word: the top word is partial, the rest full.
    let is_top = b
        .ins()
        .icmp_imm_u(IntCC::Equal, it, ((nwords - 1) * 8) as i64);
    let top_mask = b.ins().iconst(I64, super::top_i64(size.get()));
    let all_ones = b.ins().iconst(I64, -1);
    let valid_mask = b.ins().select(is_top, top_mask, all_ones);
    let (acc, early_exit) = f.reduce(b, size, valid_mask, acc_in, src_ptr);

    // Continue to the next-lower word unless the fold settled or we ran out.
    let at_bottom = b.ins().icmp_imm_u(IntCC::Equal, it, 0);
    let stop = b.ins().bor(early_exit, at_bottom);
    let next = b.ins().iadd_imm_u(it, -8);
    b.ins().brif(
        stop,
        done_bb,
        &[BlockArg::from(acc)],
        reduce_bb,
        &[BlockArg::from(next), BlockArg::from(acc)],
    );

    b.switch_to_block(done_bb);
    b.seal_block(reduce_bb);
    b.seal_block(done_bb);
    f.finish(b, size, acc_out);
    acc_out
}

struct TvUnaryReduce<S, F> {
    step: S,
    finish: F,
}
struct FvUnaryReduce<S, F> {
    step: S,
    finish: F,
}

impl<
    S: FnMut(&mut FunctionBuilder, Value, Value, Value) -> (Value, Value),
    F: FnMut(&mut FunctionBuilder, Value),
> UnaryReduceFn for TvUnaryReduce<S, F>
{
    fn reduce(
        &mut self,
        b: &mut FunctionBuilder,
        _size: VectorSize,
        valid_mask: Value,
        acc: Value,
        src_ptr: Value,
    ) -> (Value, Value) {
        let w = b.ins().load(I64, mem(), src_ptr, 0);
        (self.step)(b, valid_mask, acc, w)
    }
    fn finish(&mut self, b: &mut FunctionBuilder, _size: VectorSize, acc: Value) {
        (self.finish)(b, acc);
    }
}

impl<
    S: FnMut(&mut FunctionBuilder, Value, Value, Value, Value) -> (Value, Value),
    F: FnMut(&mut FunctionBuilder, Value),
> UnaryReduceFn for FvUnaryReduce<S, F>
{
    fn reduce(
        &mut self,
        b: &mut FunctionBuilder,
        size: VectorSize,
        valid_mask: Value,
        acc: Value,
        src_ptr: Value,
    ) -> (Value, Value) {
        let val_offset = (HeapAlignment::spc_offset_to_val_offset(size, 0) / 8) as i32;
        let spc = b.ins().load(I64, mem(), src_ptr, 0);
        let val = b.ins().load(I64, mem(), src_ptr, val_offset);
        (self.step)(b, valid_mask, acc, val, spc)
    }
    fn finish(&mut self, b: &mut FunctionBuilder, _size: VectorSize, acc: Value) {
        (self.finish)(b, acc);
    }
}

fn fv_reduce_acc(
    b: &mut FunctionBuilder,
    valid_mask: Value,
    acc: Value,
    spc: Value,
    flag: Value,
) -> Value {
    let unk = b.ins().band_not(valid_mask, spc);
    let has_unk = b.ins().icmp_imm_u(IntCC::NotEqual, unk, 0);
    let unk_bit = b.ins().uextend(I64, has_unk);
    let unk_bit = b.ins().ishl_imm_u(unk_bit, 1);
    let flag_bit = b.ins().uextend(I64, flag);
    let bits = b.ins().bor(flag_bit, unk_bit);
    b.ins().bor(acc, bits)
}

/// Per-word step of an unsigned `lhs <= rhs`: the most-significant differing
/// word decides, so it early-exits there. `acc` starts at 1 (all words equal so
/// far => `<=` holds) and holds the running answer as an `I64` 0/1.
fn clif_tv_leq_reduce_step(
    b: &mut FunctionBuilder,
    acc: Value,
    lhs: Value,
    rhs: Value,
) -> (Value, Value) {
    let differ = b.ins().icmp(IntCC::NotEqual, lhs, rhs);
    let lt = b.ins().icmp(IntCC::UnsignedLessThan, lhs, rhs);
    let lt = b.ins().uextend(I64, lt);
    let acc = b.ins().select(differ, lt, acc);
    (acc, differ)
}

fn noop_finalize(
    _b: &mut FunctionBuilder,
    _size: VectorSize,
    _acc: Value,
    _lhs: Value,
    _rhs: Value,
) {
}

/// Seed for [`fv_cmp_word_step`]: `<=` holds (equal), nothing decided yet, all
/// known so far.
const FV_CMP_ACC0: i64 = 0b101;

/// Per-word step of a four-value unsigned comparison. A relational op is `x`
/// whenever either operand has an unknown bit, so the fold both walks the value
/// planes most-significant word first for `lhs <= rhs` (bit 0, decided at the
/// first differing word — bit 1) and ANDs "fully known" across every word
/// (bit 2). The first not-fully-known word settles the result to `x`, so it
/// early-exits there.
fn clif_fv_leq_reduce_step(
    b: &mut FunctionBuilder,
    valid_mask: Value,
    acc: Value,
    lval: Value,
    lspc: Value,
    rval: Value,
    rspc: Value,
) -> (Value, Value) {
    let settled = b.ins().band_imm_u(acc, 0b010);
    let settled_b = b.ins().icmp_imm_u(IntCC::NotEqual, settled, 0);
    let not_settled = b.ins().icmp_imm_u(IntCC::Equal, settled, 0);
    let leq = b.ins().band_imm_u(acc, 0b001);
    let known = b.ins().band_imm_u(acc, 0b100);
    let known_b = b.ins().icmp_imm_u(IntCC::NotEqual, known, 0);

    // Both operands fully known in this word's live bits.
    let lk = b.ins().icmp(IntCC::Equal, lspc, valid_mask);
    let rk = b.ins().icmp(IntCC::Equal, rspc, valid_mask);
    let word_known = b.ins().band(lk, rk);
    let new_known = b.ins().band(known_b, word_known);

    // MSW-first `<=`: the first differing value word decides.
    let differ = b.ins().icmp(IntCC::NotEqual, lval, rval);
    let lt = b.ins().icmp(IntCC::UnsignedLessThan, lval, rval);
    let lt = b.ins().uextend(I64, lt);
    let do_update = b.ins().band(differ, not_settled);
    let new_leq = b.ins().select(do_update, lt, leq);
    let new_settled = b.ins().bor(differ, settled_b);

    let s = b.ins().uextend(I64, new_settled);
    let s = b.ins().ishl_imm_u(s, 1);
    let k = b.ins().uextend(I64, new_known);
    let k = b.ins().ishl_imm_u(k, 2);
    let acc = b.ins().bor(new_leq, s);
    let acc = b.ins().bor(acc, k);

    // A not-fully-known word forces the whole result to `x`, so stop.
    let exit = b.ins().icmp_imm_u(IntCC::Equal, k, 0);
    (acc, exit)
}

/// Per-word step of a two-value bit-exact `===`: AND-fold word equality, early-
/// exiting once the running answer (`acc`, `I64` 0/1) drops to 0.
fn clif_tv_caseeq_reduce_step(
    b: &mut FunctionBuilder,
    acc: Value,
    lhs: Value,
    rhs: Value,
) -> (Value, Value) {
    let eq = b.ins().icmp(IntCC::Equal, lhs, rhs);
    let eq = b.ins().uextend(I64, eq);
    let acc = b.ins().band(acc, eq);
    let differ = b.ins().icmp_imm_u(IntCC::Equal, acc, 0);
    (acc, differ)
}

/// Per-word step of a four-value bit-exact `===`: both planes must match word by
/// word, early-exiting at the first difference.
fn clif_fv_caseeq_reduce_step(
    b: &mut FunctionBuilder,
    _valid_mask: Value,
    acc: Value,
    lval: Value,
    lspc: Value,
    rval: Value,
    rspc: Value,
) -> (Value, Value) {
    let ve = b.ins().icmp(IntCC::Equal, lval, rval);
    let se = b.ins().icmp(IntCC::Equal, lspc, rspc);
    let both = b.ins().band(ve, se);
    let both = b.ins().uextend(I64, both);
    let acc = b.ins().band(acc, both);
    let differ = b.ins().icmp_imm_u(IntCC::Equal, acc, 0);
    (acc, differ)
}

/// Turn the packed accumulator from [`fv_cmp_word_step`] into a 1-bit four-value
/// result `(val, spc)`: the comparison when both operands are fully known, else `x`.
fn fv_cmp_result(b: &mut FunctionBuilder, acc: Value) -> (Value, Value) {
    let known = b.ins().band_imm_u(acc, 0b100);
    let known_b = b.ins().icmp_imm_u(IntCC::NotEqual, known, 0);
    let leq = b.ins().band_imm_u(acc, 0b001);
    let zero = b.ins().iconst(I64, 0);
    let one = b.ins().iconst(I64, 1);
    let val = b.ins().select(known_b, leq, zero);
    let spc = b.ins().select(known_b, one, zero);
    (val, spc)
}

/// `min`/`max` finalize for a two-value reduction: copy the winning operand's
/// words into `dst_base` (`min` keeps `lhs` when `lhs <= rhs`, i.e. `acc != 0`).
fn tv_wide_minmax(
    b: &mut FunctionBuilder,
    size: VectorSize,
    is_max: bool,
    dst_base: Value,
    lhs_base: Value,
    rhs_base: Value,
    acc: Value,
) {
    // @Performance. There is likely something better that can be done here. A
    // scan+copy into a pure copy, but wide minmax is quite rare.
    clif_binary_bitwise(
        b,
        size,
        dst_base,
        lhs_base,
        rhs_base,
        TvTvFn {
            iter: |b: &mut FunctionBuilder, l, r| {
                if is_max {
                    b.ins().select(acc, r, l)
                } else {
                    b.ins().select(acc, l, r)
                }
            },
            // Both operands are already masked, so the winner is too.
            mask: false,
        },
    );
}

/// `min`/`max` finalize for a four-value reduction (acc from [`fv_cmp_word_step`]):
/// copy the winning operand's two planes, or fill `x` when either operand had an
/// unknown bit.
fn fv_wide_minmax(
    b: &mut FunctionBuilder,
    size: VectorSize,
    is_max: bool,
    dst_base: Value,
    lhs_base: Value,
    rhs_base: Value,
    acc: Value,
) {
    let known = b.ins().band_imm_u(acc, 0b100);
    let known_b = b.ins().icmp_imm_u(IntCC::NotEqual, known, 0);
    let leq = b.ins().band_imm_u(acc, 0b001);
    let leq_b = b.ins().icmp_imm_u(IntCC::NotEqual, leq, 0);
    let zero = b.ins().iconst(I64, 0);
    // Pick the winner's word from each plane, or 0 (x) when not fully known.
    let pick = move |b: &mut FunctionBuilder, l: Value, r: Value| {
        let win = if is_max {
            b.ins().select(leq_b, r, l)
        } else {
            b.ins().select(leq_b, l, r)
        };
        b.ins().select(known_b, win, zero)
    };
    clif_binary_bitwise(
        b,
        size,
        dst_base,
        lhs_base,
        rhs_base,
        FvFvFn {
            iter: |b: &mut FunctionBuilder, lval, lspc, rval, rspc| {
                (pick(b, lval, rval), pick(b, lspc, rspc))
            },
            // Both operands are already masked, so the winner (or 0) is too.
            spc_mask: false,
            val_mask: false,
        },
    );
}

/// Two-value reduction: `step(acc, lhs_word, rhs_word) -> (acc, early_exit)`.
struct TvReduce<S, F> {
    step: S,
    finish: F,
}
/// Four-value reduction: `step(acc, lhs_val, lhs_spc, rhs_val, rhs_spc) ->
/// (acc, early_exit)`, reading both planes at each word (like [`FvFvFn`]).
struct FvReduce<S, F> {
    step: S,
    finish: F,
}

impl<
    S: FnMut(&mut FunctionBuilder, Value, Value, Value) -> (Value, Value),
    F: FnMut(&mut FunctionBuilder, VectorSize, Value, Value, Value),
> BinaryReduceFn for TvReduce<S, F>
{
    fn reduce(
        &mut self,
        b: &mut FunctionBuilder,
        _size: VectorSize,
        _valid_mask: Value,
        acc: Value,
        lhs_ptr: Value,
        rhs_ptr: Value,
    ) -> (Value, Value) {
        let lhs = b.ins().load(I64, mem(), lhs_ptr, 0);
        let rhs = b.ins().load(I64, mem(), rhs_ptr, 0);
        (self.step)(b, acc, lhs, rhs)
    }
    fn finish(
        &mut self,
        b: &mut FunctionBuilder,
        size: VectorSize,
        lhs_base: Value,
        rhs_base: Value,
        acc: Value,
    ) {
        (self.finish)(b, size, lhs_base, rhs_base, acc);
    }
}

impl<
    S: FnMut(&mut FunctionBuilder, Value, Value, Value, Value, Value, Value) -> (Value, Value),
    F: FnMut(&mut FunctionBuilder, VectorSize, Value, Value, Value),
> BinaryReduceFn for FvReduce<S, F>
{
    fn reduce(
        &mut self,
        b: &mut FunctionBuilder,
        size: VectorSize,
        valid_mask: Value,
        acc: Value,
        lhs_ptr: Value,
        rhs_ptr: Value,
    ) -> (Value, Value) {
        let val_offset = (HeapAlignment::spc_offset_to_val_offset(size, 0) / 8) as i32;
        let lhs_spc = b.ins().load(I64, mem(), lhs_ptr, 0);
        let lhs_val = b.ins().load(I64, mem(), lhs_ptr, val_offset);
        let rhs_spc = b.ins().load(I64, mem(), rhs_ptr, 0);
        let rhs_val = b.ins().load(I64, mem(), rhs_ptr, val_offset);
        (self.step)(b, valid_mask, acc, lhs_val, lhs_spc, rhs_val, rhs_spc)
    }
    fn finish(
        &mut self,
        b: &mut FunctionBuilder,
        size: VectorSize,
        lhs_base: Value,
        rhs_base: Value,
        acc: Value,
    ) {
        (self.finish)(b, size, lhs_base, rhs_base, acc);
    }
}

/// An operand of a select: either a variable or an immediate.
#[derive(Clone, Copy)]
enum SelectOperand<'a> {
    Var(VariableKey),
    Imm(&'a vogls_bits::Bits),
}

/// The `(spc, val)` planes of an immediate that fits in a register.
fn register_planes(bits: &vogls_bits::Bits) -> (u64, u64) {
    use vogls_bits::BitsDataRef as R;
    let mask = mask_of(bits.size().get()) as u64;
    match bits.as_data_ref() {
        R::InlineTv(val) => (mask, val),
        R::InlineFv(spc, val) => (spc, val),
        R::SeparateFv(items) => (items[0], items[1]),
        R::SeparateTv(items) => (mask, items[0]),
    }
}

/// Sign-extend the signed 32-bit offset held in the low bits of a 64-bit value.
fn sext_offset(b: &mut FunctionBuilder, off: Value) -> Value {
    let off = b.ins().ireduce(types::I32, off);
    b.ins().sextend(I64, off)
}

/// Whether a slice of `width` bits at the signed offset `off` misses all `size` bits.
fn slice_misses(b: &mut FunctionBuilder, off: Value, size: u32, width: u32) -> Value {
    let after = b
        .ins()
        .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, off, i64::from(size));
    let end = b.ins().iadd_imm_s(off, i64::from(width));
    let before = b.ins().icmp_imm_s(IntCC::SignedLessThanOrEqual, end, 0);
    b.ins().bor(after, before)
}

/// Split a signed offset into the non-negative offset to read at and the number of bits to shift
/// the read value left by to put it in place. A negative offset reads at zero.
fn split_signed_offset(b: &mut FunctionBuilder, off: Value) -> (Value, Value) {
    let zero = b.ins().iconst(I64, 0);
    let read_off = b.ins().smax(off, zero);
    let neg = b.ins().ineg(off);
    let lshift = b.ins().smax(neg, zero);
    (read_off, lshift)
}

/// Shift a value read at a clamped offset into place and mask it to `width` bits.
///
/// The bits that are shifted in are zero in both planes, which is `x`. `lshift` must be less than
/// `width`, as guaranteed by [`slice_misses`].
fn shift_into_place(b: &mut FunctionBuilder, v: Value, lshift: Value, width: u32) -> Value {
    let v = b.ins().ishl(v, lshift);
    maskv(b, v, width)
}
