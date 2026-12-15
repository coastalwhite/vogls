//! Lowering of Vogls IR to Cranelift IR + in-process JIT compilation.
//!
//! One Cranelift function per Temporal Region (TR), using the `tail` calling
//! convention so active-region draining chains via guaranteed tail calls.
//! Schedule manipulation is emitted as internal CLIF helpers operating on the
//! `#[repr(C)]` ABI structs from [`crate::runtime`]; nothing is bound through
//! host symbols (the module stays cacheable).
//!
//! Coverage: every IR instruction is lowered — two-value and four-value, any
//! width (values above `WIDE_HEAP_THRESHOLD_WORDS` live in a heap scratch
//! region, the rest in stack slots). Wide / cold arithmetic is delegated to the
//! `vogls-bits` word-slice routines via the `wide_binop` shim. The only IR the
//! backend does not emit is the VCD dump family (`$dumpfile`/`$dumpvars`, a
//! bytecode-only feature), which fails cleanly at compile time.

mod drive;
mod terminator;
mod tr;

use std::io;
use std::mem::offset_of;
use std::sync::{Arc, Mutex};

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    AbiParam, Block, FuncRef, InstBuilder, MemFlagsData, Signature, StackSlot, StackSlotData,
    StackSlotKind, Type, UserFuncName, Value, types,
};
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_jit::{ArenaMemoryProvider, JITBuilder, JITModule};
use cranelift_module::{FuncId, Linkage, Module, default_libcall_names};

use vogls_bits::SixBitSize;
use vogls_codegen::{HeapBuilder, HeapRef};
use vogls_ir::dyn_format_string::DynFormatString;
use vogls_ir::time::{TimeFormat, TimeResolution};
use vogls_ir::watchers::{ProcessStart, WatchMap};
use vogls_ir::{
    BasicBlockKey, GlobalContext, LogicMode, ShiftImmOp, SignalKey, TemporalRegionKey, VariableKey,
    VectorSize,
};
use vogls_runtime::RtSignalKey;
use vogls_utils::{FfiVec, VgHashMap};

use crate::runtime::{ClifReadMem, ColdContextT, EventT, Schedule, layout};
use vogls_runtime::watch::{Listening, WatchLayout};

use self::tr::TrBuilder;

#[repr(C)]
pub struct Params {
    pub heap_ptr: Value,
    pub schedule: Value,
    pub time: Value,
    pub listening: Value,
    pub last_active_time: Value,
    pub cldctx: Value,
}

impl Params {
    pub fn from_block_params(b: &mut FunctionBuilder, blk: Block) -> Self {
        let blk_params = b.block_params(blk);
        assert_eq!(blk_params.len(), 6);
        Self {
            heap_ptr: blk_params[0],
            schedule: blk_params[1],
            time: blk_params[2],
            listening: blk_params[3],
            last_active_time: blk_params[4],
            cldctx: blk_params[5],
        }
    }

    fn as_slice(&self) -> &[Value] {
        unsafe { std::mem::transmute::<&Self, &[Value; 6]>(self) }.as_slice()
    }
}

const I64: Type = types::I64;
const F64: Type = types::F64;

/// Address space reserved for the code and data of one compiled design. Under
/// 2 GiB, so every PC-relative reference within it stays in range.
const JIT_ARENA_SIZE: usize = 1 << 30;

fn mem() -> MemFlagsData {
    MemFlagsData::trusted()
}

fn mem_ro() -> MemFlagsData {
    MemFlagsData::trusted().with_readonly()
}

fn cast() -> MemFlagsData {
    MemFlagsData::new()
}

/// Signal/heap information the lowering needs (built from `prepare_codegen`).
pub struct SignalInfo<'a> {
    /// Heap location per signal, indexed by `RtSignalKey::as_usize`.
    pub signal_to_heap: &'a [HeapRef],
    pub rt_signal_map: &'a VgHashMap<SignalKey, RtSignalKey>,
    /// Logic mode per signal, indexed by `RtSignalKey::as_usize`.
    pub signal_mode: &'a [LogicMode],
    /// `last_active_time` slot per signal that has a `LastUpdateTime` reader.
    pub lupdt_indexes: &'a VgHashMap<RtSignalKey, u64>,
}

impl SignalInfo<'_> {
    fn heap_ref(&self, sig: SignalKey) -> (HeapRef, RtSignalKey, LogicMode) {
        let rt = self.rt_signal_map[&sig];
        (
            self.signal_to_heap[rt.as_usize()],
            rt,
            self.signal_mode[rt.as_usize()],
        )
    }
}

// ---------------------------------------------------------------------------
// Signatures
// ---------------------------------------------------------------------------

struct Sigs {
    event: Signature,
    entry: Signature,
    grow: Signature,
    fmt: Signature,
}

impl Sigs {
    fn new(ptr: Type) -> Self {
        let sysv = |params: &[Type], ret: Option<Type>| {
            let mut s = Signature::new(CallConv::SystemV);
            s.params.extend(params.iter().copied().map(AbiParam::new));
            if let Some(r) = ret {
                s.returns.push(AbiParam::new(r));
            }
            s
        };
        let mut event = sysv(&[ptr, ptr, I64, ptr, ptr, ptr], Some(types::I32));
        event.call_conv = CallConv::Tail;
        Self {
            event,
            entry: sysv(&[ptr, ptr, I64, ptr, ptr, ptr], Some(types::I32)),
            grow: sysv(&[ptr], None),
            fmt: sysv(&[ptr, I64, ptr], None),
        }
    }
}

// ---------------------------------------------------------------------------
// Compiler
// ---------------------------------------------------------------------------

pub struct Compiled {
    pub module: JITModule,
    pub entry: FuncId,
    pub procs: Vec<FuncId>,
    pub watch_layout: WatchLayout,
    /// The listeners as they are before the simulation begins.
    pub listening: Listening,
    /// The temporal region each watch resumes into, by watch index. `None` for a watch whose
    /// region no process lists: nothing can arm it.
    pub watch_targets: Vec<Option<FuncId>>,
    pub dyn_fmt_strs: Vec<DynFormatString>,
    pub read_mems: Vec<ClifReadMem>,
    pub time_fmts: Vec<TimeFormat>,
    pub standing_procs: vogls_utils::VgHashSet<usize>,
}

impl Compiled {
    pub fn into_design(
        self,
        time_resolution: TimeResolution,
        heap_wide_ptr: u64,
        num_regions: u8,
    ) -> (crate::runtime::ClifDesign, Listening) {
        use crate::runtime::{ClifDesign, EmptyActiveEventQueueFn, EventT};
        let Compiled {
            module,
            entry: entry_id,
            procs: proc_ids,
            watch_layout,
            listening,
            watch_targets,
            dyn_fmt_strs,
            read_mems,
            time_fmts,
            standing_procs,
        } = self;
        let entry: EmptyActiveEventQueueFn =
            unsafe { std::mem::transmute(module.get_finalized_function(entry_id)) };
        let procs = proc_ids
            .iter()
            .map(|&id| EventT::from_ptr(module.get_finalized_function(id)))
            .collect();
        let targets = watch_targets
            .iter()
            .map(|id| match id {
                Some(id) => EventT::from_ptr(module.get_finalized_function(*id)),
                None => EventT::from_ptr(std::ptr::null()),
            })
            .collect();
        let watchers = watch_layout.with_targets(targets);
        let design = ClifDesign::from_parts(
            module,
            entry,
            procs,
            watchers,
            dyn_fmt_strs,
            read_mems,
            time_fmts,
            time_resolution,
            heap_wide_ptr,
            num_regions,
            standing_procs,
        );
        (design, listening)
    }
}

/// Wide (>64-bit) values with at most this many u64 words are stored in a
/// Cranelift stack slot; larger ones would blow the machine stack, so they are
/// placed in a compile-time-reserved scratch region of the runtime heap.
const WIDE_HEAP_THRESHOLD_WORDS: usize = 256;

/// Where a wide (>64-bit) value's words live within a TR. `Slot` is a Cranelift
/// stack slot (the common case); `Heap` is an absolute u64-word offset into the
/// runtime heap's scratch region (for values above `WIDE_HEAP_THRESHOLD_WORDS`).
/// The scratch region is reused across TRs (only one TR runs at a time), sized
/// to the largest TR's spilled footprint.
#[derive(Clone, Copy)]
enum WideLoc {
    Slot(StackSlot),
    Heap(u32),
}

impl WideLoc {
    fn addr(self, b: &mut FunctionBuilder, ptr: Type, cldctx: Value, word: u32) -> Value {
        match self {
            WideLoc::Slot(s) => b.ins().stack_addr(ptr, s, (word * 8) as i32),
            WideLoc::Heap(base) => {
                let heap_wide_ptr = b.ins().load(
                    ptr,
                    mem_ro(),
                    cldctx,
                    offset_of!(ColdContextT, heap_wide_ptr) as i32,
                );
                b.ins()
                    .iadd_imm_u(heap_wide_ptr, i64::from(base + word) * 8)
            }
        }
    }
}

type WideMap = VgHashMap<VariableKey, WideLoc>;

/// Load word `word` of a wide value, resolving its base through [`WideLoc::addr`]
/// (stack slot, or the cold-context wide-scratch pointer for a heap location).
fn wide_load(b: &mut FunctionBuilder, ptr: Type, cldctx: Value, loc: WideLoc, word: u32) -> Value {
    let a = loc.addr(b, ptr, cldctx, word);
    b.ins().load(I64, mem(), a, 0)
}
/// Store `val` into word `word` of a wide value (see [`wide_load`] for addressing).
fn wide_store(
    b: &mut FunctionBuilder,
    ptr: Type,
    cldctx: Value,
    loc: WideLoc,
    word: u32,
    val: Value,
) {
    let a = loc.addr(b, ptr, cldctx, word);
    b.ins().store(mem(), val, a, 0);
}

/// Max over all TRs of the total spilled-word footprint (vars above the heap
/// threshold), assuming every spilled var is live for the whole TR (no liveness
/// analysis). This sizes the heap scratch region; each TR reuses it from 0.
pub fn max_scratch_words(gl: &GlobalContext) -> usize {
    let mut max = 0usize;
    for (_pk, process) in gl.processes.iter() {
        for tr in process.regions.iter() {
            let mut seen = vogls_utils::VgHashSet::default();
            let mut visited = vogls_utils::VgHashSet::default();
            let mut total = 0usize;
            visited.insert(tr.entry());
            let mut stack = vec![tr.entry()];
            while let Some(k) = stack.pop() {
                let _ = gl.bbs[k].try_for_each_dst_var(|v| {
                    if seen.insert(v) {
                        let words = var_words(gl.vars.size(v), v.mode());
                        if words > WIDE_HEAP_THRESHOLD_WORDS {
                            total += words;
                        }
                    }
                    Ok::<(), ()>(())
                });
                gl.bbs[k].terminator.for_each_non_temporal_bb(|s| {
                    if visited.insert(s) {
                        stack.push(s);
                    }
                });
            }
            max = max.max(total);
        }
    }
    max
}

struct Compiler<'a> {
    module: JITModule,
    ptr: Type,
    fe: TargetFrontendConfig,
    sigs: Sigs,
    entry: FuncId,
    tr_funcs: VgHashMap<TemporalRegionKey, FuncId>,

    // Tailcall-able functions that first grow the target region or schedule queue, push an entry
    // and then go to the next event.
    //
    // Making this a tailcall-able function ensures that no stackframe is required in the hotpath.
    wait_region_grow: Option<FuncId>,
    wait_time_grow: Option<FuncId>,
    /// A `preserve_all` function that grows the `txs` of a region write table, so the hot path of
    /// a scheduled drive needs neither a call nor any saved registers.
    region_write_grow: Option<FuncId>,

    /// The IR's watch map, shared with the bytecode backend: it numbers every watch and groups
    /// them by signal, so neither backend invents its own idea of what a watch covers.
    watch_map: WatchMap,
    num_plugins: usize,
    dyn_fmt_strs: Vec<DynFormatString>,
    read_mems: Vec<ClifReadMem>,
    time_fmts: Vec<TimeFormat>,
    /// Process indices that are "standing": their listeners are armed at startup
    /// but their body must NOT run at t=0, so they are not seeded into the
    /// active region (mirrors the bytecode backend).
    standing_procs: vogls_utils::VgHashSet<usize>,
    /// Base u64-word offset into the runtime heap of the wide-value scratch
    /// region (for vars above `WIDE_HEAP_THRESHOLD_WORDS`).
    scratch_base: u32,
    /// Instrument the code to collect [`vogls_runtime::RuntimeStatistics`].
    stats: bool,

    gl: &'a GlobalContext,
    info: SignalInfo<'a>,
    heap_builder: &'a mut HeapBuilder,

    emit_clif: Option<Arc<Mutex<dyn io::Write + Send + Sync>>>,
    emit_disassembly: Option<Arc<Mutex<dyn io::Write + Send + Sync>>>,
}

impl<'a> Compiler<'a> {
    fn new(
        num_plugins: usize,
        watch_map: WatchMap,
        gl: &'a GlobalContext,
        info: SignalInfo<'a>,
        heap_builder: &'a mut HeapBuilder,
        emit_clif: Option<Arc<Mutex<dyn io::Write + Send + Sync>>>,
        emit_disassembly: Option<Arc<Mutex<dyn io::Write + Send + Sync>>>,
    ) -> Self {
        let mut fb = settings::builder();
        fb.set("opt_level", "speed").unwrap();
        // Cranelift's tail-call convention (used for temporal-region dispatch)
        // currently requires frame pointers to be preserved.
        fb.set("preserve_frame_pointers", "true").unwrap();
        let flags = settings::Flags::new(fb);
        let isa = cranelift_native::builder()
            .expect("unsupported host")
            .finish(flags)
            .expect("failed to build ISA");
        let mut builder = JITBuilder::with_isa(isa, default_libcall_names());
        // Functions of one module call each other with 32-bit PC-relative
        // offsets. The default provider maps every function separately, and
        // in a process with a crowded address space (a webview, say) two of
        // those maps can land over 2 GiB apart, which panics while linking.
        // One reserved region keeps all of the code and data within reach.
        // Only address space is reserved; pages are committed as they fill.
        builder.memory_provider(Box::new(
            ArenaMemoryProvider::new_with_size(JIT_ARENA_SIZE)
                .expect("failed to reserve address space for JIT code"),
        ));
        let module = JITModule::new(builder);
        let ptr = module.target_config().pointer_type();
        let fe = module.target_config();
        let sigs = Sigs::new(ptr);
        Self {
            module,
            ptr,
            fe,
            sigs,
            entry: FuncId::from_u32(0),
            tr_funcs: VgHashMap::default(),
            wait_region_grow: None,
            wait_time_grow: None,
            region_write_grow: None,
            watch_map,
            num_plugins,
            dyn_fmt_strs: Vec::new(),
            read_mems: Vec::new(),
            time_fmts: Vec::new(),
            standing_procs: vogls_utils::VgHashSet::default(),
            scratch_base: 0,
            stats: false,
            gl,
            info,
            heap_builder,
            emit_clif,
            emit_disassembly,
        }
    }

    fn active_mask(&self) -> i64 {
        (Schedule::active_capacity(self.gl.processes.len()) - 1) as i64
    }

    /// Add `n` to the runtime statistics counter at `offset` in the cold context.
    /// The mask of the active ring. The runtime sizes the ring from the same process count (see
    /// [`Schedule::active_capacity`]) and checks that it matches before running.
    fn emit_stats_add(&self, b: &mut FunctionBuilder, cldctx: Value, offset: usize, n: u64) {
        debug_assert!(self.stats);
        let count = b.ins().load(I64, mem(), cldctx, offset as i32);
        let count = b.ins().iadd_imm_u(count, n as i64);
        b.ins().store(mem(), count, cldctx, offset as i32);
    }

    fn declare(&mut self, name: &str, sig: &Signature) -> FuncId {
        self.module
            .declare_function(name, Linkage::Local, sig)
            .unwrap()
    }

    // --- schedule helpers (see runtime.rs layout) ---------------------------

    /// Push `event` onto `vec` inline, assuming spare capacity: no capacity
    /// check and no grow `call_indirect`.
    ///
    /// For the *active* region that holds unconditionally: it is pre-sized to
    /// the process count and never grows (see `ClifDesign::run`'s drain-based
    /// region advance and `new_state`'s reservation). For the other regions the
    /// `WaitRegion` site checks capacity first and diverts a full region to its
    /// `grow_and_push_in_region_then_next_event` helper. Either way no call is
    /// left on the hot path, which is what lets an inlined-drive or
    /// `WaitRegion` TR stay leaf (no frame / callee-save prologue).
    fn emit_push_inline(&mut self, b: &mut FunctionBuilder, vec: Value, event: Value) {
        let len = b
            .ins()
            .load(I64, mem(), vec, FfiVec::<EventT>::LEN_OFFSET as i32);
        self.emit_push_inline_at(b, vec, event, len);
    }

    /// As [`Self::emit_push_inline`], for a caller that has already loaded
    /// `vec.length` (the `WaitRegion` capacity check).
    fn emit_push_inline_at(
        &mut self,
        b: &mut FunctionBuilder,
        vec: Value,
        event: Value,
        len: Value,
    ) {
        let data = b
            .ins()
            .load(self.ptr, mem(), vec, FfiVec::<EventT>::PTR_OFFSET as i32);
        let esize = b.ins().iconst(self.ptr, layout::EVENT_SIZE as i64);
        let off = b.ins().imul(len, esize);
        let elem = b.ins().iadd(data, off);
        b.ins().store(mem(), event, elem, 0);
        let one = b.ins().iconst(I64, 1);
        let nl = b.ins().iadd(len, one);
        b.ins()
            .store(mem(), nl, vec, FfiVec::<EventT>::LEN_OFFSET as i32);
    }

    /// The `preserve_all` function that grows an [`FfiVec`] of a region write table.
    fn region_write_grow_ref(&mut self, b: &mut FunctionBuilder) -> FuncRef {
        let grow = match self.region_write_grow {
            Some(id) => id,
            None => {
                let mut sig = Signature::new(CallConv::PreserveAll);
                sig.params.push(AbiParam::new(self.ptr));
                let id = self.declare("grow_region_writes", &sig);
                self.region_write_grow = Some(id);
                id
            }
        };
        self.module.declare_func_in_func(grow, b.func)
    }

    /// Copy the `width` bits from bit `rel` of each of the `planes` planes at `src` (of
    /// `src_nwords` words each) to the end of the `spill` of the region write table at
    /// `region_index`, as [`RegionWrite::data`] expects spilled data. Returns the index of the
    /// first copied word.
    ///
    /// [`RegionWrite::data`]: vogls_runtime::region_writes::RegionWrite::data
    #[expect(clippy::too_many_arguments)]
    pub(super) fn emit_region_write_spill(
        &mut self,
        b: &mut FunctionBuilder,
        schedule: Value,
        region_index: usize,
        src: Value,
        src_nwords: u32,
        planes: u32,
        rel: Value,
        width: Value,
    ) -> Value {
        use vogls_runtime::region_writes::RegionWriteTable;
        use vogls_runtime::schedule::RegionEvents;

        // spill = &schedule->regions[region_index].writes.spill
        let regions_base = b
            .ins()
            .load(self.ptr, mem(), schedule, layout::SCHED_REGIONS as i32);
        let spill = b.ins().iadd_imm_u(
            regions_base,
            (region_index * layout::REGION_EVENTS_SIZE
                + RegionEvents::<EventT>::WRITES_OFFSET
                + RegionWriteTable::SPILL_OFFSET) as i64,
        );

        // Words per plane, and in total.
        let nwords = b.ins().iadd_imm_u(width, 63);
        let nwords = b.ins().ushr_imm_u(nwords, 6);
        let total = b.ins().imul_imm_u(nwords, i64::from(planes));

        // Grow until the words fit. Growing at least doubles the capacity.
        let check_bb = b.create_block();
        let grow_bb = b.create_block();
        let copy_bb = b.create_block();
        b.set_cold_block(grow_bb);
        b.ins().jump(check_bb, &[]);

        b.switch_to_block(check_bb);
        let len = b
            .ins()
            .load(I64, mem(), spill, FfiVec::<u64>::LEN_OFFSET as i32);
        let cap = b
            .ins()
            .load(I64, mem(), spill, FfiVec::<u64>::CAP_OFFSET as i32);
        let end = b.ins().iadd(len, total);
        let full = b.ins().icmp(IntCC::UnsignedGreaterThan, end, cap);
        b.ins().brif(full, grow_bb, &[], copy_bb, &[]);

        b.switch_to_block(grow_bb);
        let grow_ref = self.region_write_grow_ref(b);
        b.ins().call(grow_ref, &[spill]);
        b.ins().jump(check_bb, &[]);

        b.switch_to_block(copy_bb);
        let words = b
            .ins()
            .load(self.ptr, mem(), spill, FfiVec::<u64>::PTR_OFFSET as i32);
        let base = b.ins().ishl_imm_u(len, 3);
        let dst = b.ins().iadd(words, base);
        for plane in 0..planes {
            let plane_src = b.ins().iadd_imm_u(src, i64::from(plane * src_nwords * 8));
            let plane_dst = if plane == 0 {
                dst
            } else {
                let off = b.ins().ishl_imm_u(nwords, 3);
                b.ins().iadd(dst, off)
            };
            emit_copy_bits(b, plane_dst, plane_src, src_nwords, rel, nwords);
        }
        b.ins()
            .store(mem(), end, spill, FfiVec::<u64>::LEN_OFFSET as i32);
        len
    }

    /// Append a [`RegionWrite`] to the region write table at `region_index` of the schedule.
    ///
    /// With spare capacity, this is all inline. A full table calls the `preserve_all` grow
    /// function in a cold block, which keeps the hot path free of a call and of saved registers.
    ///
    /// [`RegionWrite`]: vogls_runtime::region_writes::RegionWrite
    #[expect(clippy::too_many_arguments)]
    pub(super) fn emit_region_write_push(
        &mut self,
        b: &mut FunctionBuilder,
        schedule: Value,
        region_index: usize,
        data: Value,
        signal: RtSignalKey,
        lsb: Value,
        width: Value,
    ) {
        use vogls_ir::SignalSlice;
        use vogls_runtime::region_writes::{RegionWrite, RegionWriteTable};
        use vogls_runtime::schedule::RegionEvents;

        // txs = &schedule->regions[region_index].writes.txs
        let regions_base = b
            .ins()
            .load(self.ptr, mem(), schedule, layout::SCHED_REGIONS as i32);
        let txs = b.ins().iadd_imm_u(
            regions_base,
            (region_index * layout::REGION_EVENTS_SIZE
                + RegionEvents::<EventT>::WRITES_OFFSET
                + RegionWriteTable::TXS_OFFSET) as i64,
        );

        let len = b
            .ins()
            .load(I64, mem(), txs, FfiVec::<RegionWrite>::LEN_OFFSET as i32);
        let cap = b
            .ins()
            .load(I64, mem(), txs, FfiVec::<RegionWrite>::CAP_OFFSET as i32);
        let grow_bb = b.create_block();
        let push_bb = b.create_block();
        b.set_cold_block(grow_bb);
        let full = b.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, len, cap);
        b.ins().brif(full, grow_bb, &[], push_bb, &[]);

        b.switch_to_block(grow_bb);
        let grow_ref = self.region_write_grow_ref(b);
        b.ins().call(grow_ref, &[txs]);
        b.ins().jump(push_bb, &[]);

        b.switch_to_block(push_bb);
        // Growing keeps the length.
        let data_ptr = b.ins().load(
            self.ptr,
            mem(),
            txs,
            FfiVec::<RegionWrite>::PTR_OFFSET as i32,
        );
        let off = b.ins().imul_imm_u(len, layout::REGION_WRITE_SIZE as i64);
        let elem = b.ins().iadd(data_ptr, off);
        b.ins()
            .store(mem(), data, elem, RegionWrite::DATA_OFFSET as i32);
        let signal = b.ins().iconst(I64, signal.to_bits() as i64);
        b.ins()
            .store(mem(), signal, elem, RegionWrite::SIGNAL_OFFSET as i32);
        // The lsb of a `SignalSlice` is a `NonMaxU32`, which holds `lsb + 1`.
        let lsb = b.ins().ireduce(types::I32, lsb);
        let lsb = b.ins().iadd_imm_u(lsb, 1);
        let slice_lsb = RegionWrite::SLICE_OFFSET + SignalSlice::LSB_OFFSET;
        b.ins().store(mem(), lsb, elem, slice_lsb as i32);
        let width = b.ins().ireduce(types::I32, width);
        let slice_width = RegionWrite::SLICE_OFFSET + SignalSlice::WIDTH_OFFSET;
        b.ins().store(mem(), width, elem, slice_width as i32);
        let new_len = b.ins().iadd_imm_u(len, 1);
        b.ins().store(
            mem(),
            new_len,
            txs,
            FfiVec::<RegionWrite>::LEN_OFFSET as i32,
        );
    }

    /// Schedule `event` at `time` on the future queue, then continue to the
    /// next active event.
    ///
    /// The `WaitRegion` treatment, for `Wait`/`VariableWait`: with spare
    /// capacity the timed event is stored inline, and a full queue hands
    /// `(event, time)` to `grow_and_push_future_then_next_event` through the
    /// cold context and tail-calls it. Growing is the only part that needs a
    /// call, so the TR keeps none on its hot path.
    fn emit_schedule_future_event(
        &mut self,
        b: &mut FunctionBuilder,
        params: &Params,
        event: Value,
        time: Value,
    ) {
        let future = ioff(b, self.ptr, params.schedule, layout::SCHED_FUTURE);

        let grow_bb = b.create_block();
        let push_bb = b.create_block();
        b.set_cold_block(grow_bb);

        let len = b
            .ins()
            .load(I64, mem(), future, FfiVec::<EventT>::LEN_OFFSET as i32);
        let cap = b
            .ins()
            .load(I64, mem(), future, FfiVec::<EventT>::CAP_OFFSET as i32);
        let full = b.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, len, cap);
        b.ins().brif(full, grow_bb, &[], push_bb, &[]);

        b.switch_to_block(grow_bb);
        b.ins().store(
            mem(),
            event,
            params.cldctx,
            layout::CTX_PENDING_EVENT as i32,
        );
        b.ins()
            .store(mem(), time, params.cldctx, layout::CTX_PENDING_TIME as i32);
        let helper = match self.wait_time_grow {
            None => {
                let id = self.declare(
                    "grow_and_push_future_then_next_event",
                    &self.sigs.event.clone(),
                );
                self.wait_time_grow = Some(id);
                id
            }
            Some(id) => id,
        };
        let helper_ref = self.module.declare_func_in_func(helper, b.func);
        b.ins().return_call(helper_ref, params.as_slice());

        b.switch_to_block(push_bb);
        self.emit_push_future_inline_at(b, params.schedule, future, event, time, len);
        self.tail_pop_next_or_return(b, params);
    }

    /// Store the timed event `(event, time)` at `future[len]` and bump the
    /// length, assuming spare capacity, then fold `time` into
    /// `schedule->next_time`.
    fn emit_push_future_inline_at(
        &mut self,
        b: &mut FunctionBuilder,
        schedule: Value,
        future: Value,
        event: Value,
        time: Value,
        len: Value,
    ) {
        let data = b
            .ins()
            .load(self.ptr, mem(), future, FfiVec::<EventT>::PTR_OFFSET as i32);
        let off = b.ins().imul_imm_u(len, layout::TIMED_EVENT_SIZE as i64);
        let elem = b.ins().iadd(data, off);
        b.ins()
            .store(mem(), event, elem, layout::TIMED_EVENT_EVENT as i32);
        b.ins()
            .store(mem(), time, elem, layout::TIMED_EVENT_TIME as i32);
        let nl = b.ins().iadd_imm_s(len, 1);
        b.ins()
            .store(mem(), nl, future, FfiVec::<EventT>::LEN_OFFSET as i32);
        // next_time = min(next_time, time); relies on invariant
        // "future empty => next_time == u64::MAX" (maintained by the driver).
        let nt = b
            .ins()
            .load(I64, mem(), schedule, layout::SCHED_NEXT_TIME as i32);
        let new_nt = b.ins().umin(nt, time);
        b.ins()
            .store(mem(), new_nt, schedule, layout::SCHED_NEXT_TIME as i32);
    }

    fn build_entry(&mut self, fb: &mut FunctionBuilderContext) {
        let mut ctx = self.module.make_context();
        ctx.func.signature = self.sigs.entry.clone();
        ctx.func.name = UserFuncName::user(0, self.entry.as_u32());
        {
            let mut b = FunctionBuilder::new(&mut ctx.func, fb);
            let entry = b.create_block();
            b.append_block_params_for_function_params(entry);
            b.switch_to_block(entry);
            let params = Params::from_block_params(&mut b, entry);

            self.pop_next_or_return(&mut b, &params, false);
            b.seal_all_blocks();
            b.finalize(self.fe);
        }
        if let Some(writer) = self.emit_clif.as_mut() {
            let mut writer = writer.lock().unwrap();
            writeln!(writer, "=== entry ===\n{}", ctx.func.display()).unwrap();
        }
        self.module.define_function(self.entry, &mut ctx).unwrap();
        self.module.clear_context(&mut ctx);
    }

    fn build_tr(
        &mut self,
        fb: &mut FunctionBuilderContext,
        process_idx: usize,
        tr_idx: usize,
        entry_bb: BasicBlockKey,
        bb_arg_copies: &VgHashMap<BasicBlockKey, Vec<(VariableKey, VariableKey)>>,
    ) {
        let func_id = self.tr_funcs[&TemporalRegionKey::from_entry(entry_bb)];
        let mut ctx = self.module.make_context();
        let mut builder = TrBuilder::new(&mut ctx, self, fb, func_id, entry_bb);
        builder.lower(bb_arg_copies);
        builder.finalize();
        if let Some(writer) = self.emit_clif.as_mut() {
            let mut writer = writer.lock().unwrap();
            writeln!(
                writer,
                "=== tr {process_idx}_{tr_idx} ===\n{}",
                ctx.func.display()
            )
            .unwrap();
        }
        self.module.define_function(func_id, &mut ctx).unwrap();
        if let Some(writer) = self.emit_disassembly.as_mut() {
            let mut writer = writer.lock().unwrap();
            if let Some(cc) = ctx.compiled_code() {
                if let Some(d) = cc.vcode.as_ref() {
                    writeln!(writer, "=== tr {process_idx}_{tr_idx} ===\n{d}",).unwrap();
                }
            }
        }
        self.module.clear_context(&mut ctx);
    }

    fn intern_fmt(&mut self, fmt: &DynFormatString) -> usize {
        let idx = self.dyn_fmt_strs.len();
        self.dyn_fmt_strs.push(fmt.clone());
        idx
    }

    /// Emit `(cldctx->fn_table.fmt)(cldctx->stdout, fmt_strs + i*sizeof, args)`,
    /// building a `bits_ref_t[]` on the stack. Two-value args occupy one word;
    /// four-value args are packed `spc|(val<<size)` for size<=32, or two words
    /// (spc then val) for size 33..=64 (matching the heap / `fmt` decoding).
    #[expect(clippy::too_many_arguments)]
    fn emit_fmt_call(
        &mut self,
        b: &mut FunctionBuilder,
        params: &Params,
        vmap: &VgHashMap<VariableKey, Variable>,
        spc_map: &VgHashMap<VariableKey, Variable>,
        wide_map: &WideMap,
        items: &[VariableKey],
        fmt_index: usize,
    ) {
        let n = items.len().max(1);
        // Per-arg value-slot byte offsets. Wide (>64) args live in their own
        // stack slot (heap layout), so they don't consume a value slot here.
        let mut offsets = Vec::with_capacity(items.len());
        let mut total = 0usize;
        for item in items {
            offsets.push(total);
            if self.gl.vars.size(*item).get() > 64 {
                continue;
            }
            let fv = item.mode() == LogicMode::FourValue;
            total += if fv && self.gl.vars.size(*item).get() > 32 {
                16
            } else {
                8
            };
        }
        let val_slot = b.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            total.max(8) as u32,
            3,
        ));
        let arr_slot = b.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            (n * layout::BITSREF_SIZEOF) as u32,
            3,
        ));
        for (i, item) in items.iter().enumerate() {
            let off = offsets[i] as i32;
            let size = self.gl.vars.size(*item).get();
            let fv = item.mode() == LogicMode::FourValue;
            // Pointer to this arg's bits: the wide slot (already in heap layout)
            // for >64, otherwise a freshly packed word in `val_slot`.
            let arg_ptr = if size > 64 {
                wide_map[item].addr(b, self.ptr, params.cldctx, 0)
            } else {
                if !fv {
                    let v = b.use_var(vmap[item]);
                    b.ins().stack_store(self.ptr, v, val_slot, off);
                } else if size <= 32 {
                    let v = b.use_var(vmap[item]);
                    let s = b.use_var(spc_map[item]);
                    let vh = b.ins().ishl_imm_u(v, size as i64);
                    let packed = b.ins().bor(vh, s);
                    b.ins().stack_store(self.ptr, packed, val_slot, off);
                } else {
                    let v = b.use_var(vmap[item]);
                    let s = b.use_var(spc_map[item]);
                    b.ins().stack_store(self.ptr, s, val_slot, off);
                    b.ins().stack_store(self.ptr, v, val_slot, off + 8);
                }
                b.ins().stack_addr(self.ptr, val_slot, off)
            };
            let szc = b.ins().iconst(types::I32, size as i64);
            b.ins().stack_store(
                self.ptr,
                szc,
                arr_slot,
                (i * layout::BITSREF_SIZEOF + layout::BITSREF_SIZE_OFF) as i32,
            );
            let modec = b.ins().iconst(types::I8, if fv { 1 } else { 0 });
            b.ins().stack_store(
                self.ptr,
                modec,
                arr_slot,
                (i * layout::BITSREF_SIZEOF + layout::BITSREF_MODE_OFF) as i32,
            );
            let p = arg_ptr;
            b.ins().stack_store(
                self.ptr,
                p,
                arr_slot,
                (i * layout::BITSREF_SIZEOF + layout::BITSREF_PTR_OFF) as i32,
            );
        }
        let cldctx = params.cldctx;
        let fmt_ptr = b.ins().load(
            self.ptr,
            mem(),
            cldctx,
            (layout::CTX_FN_TABLE + layout::FN_FMT) as i32,
        );
        let fmt_index = b.ins().iconst(I64, fmt_index as i64);
        let args_ptr = b.ins().stack_addr(self.ptr, arr_slot, 0);
        let sig = b.import_signature(self.sigs.fmt.clone());
        b.ins()
            .call_indirect(sig, fmt_ptr, &[cldctx, fmt_index, args_ptr]);
    }

    /// Pointer to a value's heap-layout words: the wide stack slot for >64
    /// values, or a freshly spilled temp ([spc, val] for four-value) for <=64.
    fn value_words_ptr(
        &mut self,
        b: &mut FunctionBuilder,
        key: VariableKey,
        vmap: &VgHashMap<VariableKey, Variable>,
        spc_map: &VgHashMap<VariableKey, Variable>,
        wide_map: &WideMap,
        cldctx: Value,
    ) -> Value {
        let size = self.gl.vars.size(key).get();
        if size > 64 {
            return wide_map[&key].addr(b, self.ptr, cldctx, 0);
        }
        let fv = key.mode() == LogicMode::FourValue;
        let words = if fv { 2 } else { 1 };
        let slot = b.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            words * 8,
            3,
        ));
        if fv {
            let spc = b.use_var(spc_map[&key]);
            let val = b.use_var(vmap[&key]);
            b.ins().stack_store(self.ptr, spc, slot, 0);
            b.ins().stack_store(self.ptr, val, slot, 8);
        } else {
            let val = b.use_var(vmap[&key]);
            b.ins().stack_store(self.ptr, val, slot, 0);
        }
        b.ins().stack_addr(self.ptr, slot, 0)
    }

    /// A signal as the source of a [`clif_wide_slice`].
    ///
    /// A signal of at most 64 bits need not start at a word boundary, and a four-value
    /// signal of at most 32 bits is packed as `spc | val << size` into one word. Those are
    /// loaded into registers.
    fn signal_slice_src(
        &mut self,
        b: &mut FunctionBuilder,
        heap: Value,
        href: HeapRef,
        mode: LogicMode,
    ) -> SliceSrc {
        let size = href.size.get();
        let word = href.offset.bit_offset / 64;
        let byte = (word * 8) as i32;
        let shift = (href.offset.bit_offset % 64) as i64;
        if size > 64 {
            return SliceSrc::Words(b.ins().iadd_imm_u(heap, i64::from(byte)));
        }
        match mode {
            LogicMode::TwoValue => {
                let loaded = b.ins().load(I64, mem(), heap, byte);
                let val = b.ins().ushr_imm_u(loaded, shift);
                SliceSrc::Narrow { spc: None, val }
            }
            LogicMode::FourValue if size <= 32 => {
                let loaded = b.ins().load(I64, mem(), heap, byte);
                let spc = b.ins().ushr_imm_u(loaded, shift);
                let val = b.ins().ushr_imm_u(loaded, shift + i64::from(size));
                SliceSrc::Narrow {
                    spc: Some(spc),
                    val,
                }
            }
            // A SPC word followed by a VAL word.
            LogicMode::FourValue => {
                debug_assert_eq!(shift, 0);
                let spc = b.ins().load(I64, mem(), heap, byte);
                let val = b.ins().load(I64, mem(), heap, byte + 8);
                SliceSrc::Narrow {
                    spc: Some(spc),
                    val,
                }
            }
        }
    }

    /// A variable as the source of a [`clif_wide_slice`]: its wide words, or its
    /// registers for at most 64 bits.
    fn value_slice_src(
        &mut self,
        b: &mut FunctionBuilder,
        key: VariableKey,
        vmap: &VgHashMap<VariableKey, Variable>,
        spc_map: &VgHashMap<VariableKey, Variable>,
        wide_map: &WideMap,
        cldctx: Value,
    ) -> SliceSrc {
        if self.gl.vars.size(key).get() > 64 {
            return SliceSrc::Words(wide_map[&key].addr(b, self.ptr, cldctx, 0));
        }
        let val = b.use_var(vmap[&key]);
        let spc = (key.mode() == LogicMode::FourValue).then(|| b.use_var(spc_map[&key]));
        SliceSrc::Narrow { spc, val }
    }

    /// Base pointers (heap-layout words) for a wide concat with a constant
    /// operand: the dst wide slot, the src operand (spilled to a temp slot if it
    /// is register-width — concat operand widths differ), and the immediate
    /// reserved in the runtime heap via `claim_constant` (baked in at init, so it
    /// is loaded rather than materialized as `iconst`s).
    #[expect(clippy::too_many_arguments)]
    fn concat_operand_ptrs(
        &mut self,
        b: &mut FunctionBuilder,
        dst: VariableKey,
        src: VariableKey,
        imm: &vogls_bits::Bits,
        vmap: &VgHashMap<VariableKey, Variable>,
        spc_map: &VgHashMap<VariableKey, Variable>,
        wide_map: &WideMap,
        params: &Params,
    ) -> (Value, Value, Value) {
        let dst_base = wide_map[&dst].addr(b, self.ptr, params.cldctx, 0);
        let src_base = self.value_words_ptr(b, src, vmap, spc_map, wide_map, params.cldctx);
        // `clif_concat` reads whole words per plane.
        let imm_word = self
            .heap_builder
            .claim_constant_words(dst.mode(), imm.clone());
        let imm_base = b.ins().iadd_imm_u(params.heap_ptr, (imm_word * 8) as i64);
        (dst_base, src_base, imm_base)
    }

    /// Operand pointers for a wide binary-immediate reduction: the source's wide
    /// stack slot (the caller's op has a narrow arm, so `src` is always >64), and
    /// the immediate reserved as a heap constant (same `[spc, val]` layout the
    /// reduction reads).
    fn binop_imm_ptrs(
        &mut self,
        b: &mut FunctionBuilder,
        src: VariableKey,
        imm: &vogls_bits::Bits,
        mode: LogicMode,
        wide_map: &WideMap,
        params: &Params,
    ) -> (Value, Value) {
        let src_ptr = wide_map[&src].addr(b, self.ptr, params.cldctx, 0);
        let imm_ref = self.heap_builder.claim_constant(mode, imm.clone());
        let imm_ptr = b
            .ins()
            .iadd_imm_u(params.heap_ptr, (imm_ref.offset.bit_offset / 8) as i64);
        (src_ptr, imm_ptr)
    }

    /// Store an immediate's words to a temp slot (heap layout) and return a ptr.
    /// Used for the cold narrow `Power`/`RevPower` shim path, where the immediate
    /// is <= 64 bits: `claim_constant` would pack a small four-value value into a
    /// single word, but the shim reads the `[spc-word, val-word]` layout this
    /// always produces.
    fn materialize_imm_slot(
        &mut self,
        b: &mut FunctionBuilder,
        imm: &vogls_bits::Bits,
        is_fv: bool,
    ) -> Value {
        // The wide_binop shim reads four-value operands in `[spc-words,
        // val-words]` layout. A two-value immediate is fully known, so in a
        // four-value op it must be materialized with a leading all-ones spc
        // plane (masked to size) — otherwise the shim reads spc=0 => the whole
        // immediate is x, corrupting the result (e.g. `2**i` => x).
        let words: Vec<u64> = match imm.as_data_ref() {
            vogls_bits::BitsDataRef::InlineTv(v) => {
                if is_fv {
                    vec![mask_u64(imm.size().get()), v]
                } else {
                    vec![v]
                }
            }
            vogls_bits::BitsDataRef::SeparateTv(wds) => {
                if is_fv {
                    let sz = imm.size().get() as usize;
                    let mut out: Vec<u64> = (0..wds.len())
                        .map(|i| {
                            let bits = sz.saturating_sub(64 * i).min(64);
                            if bits >= 64 {
                                u64::MAX
                            } else {
                                (1u64 << bits) - 1
                            }
                        })
                        .collect();
                    out.extend_from_slice(wds);
                    out
                } else {
                    wds.to_vec()
                }
            }
            vogls_bits::BitsDataRef::InlineFv(spc, val) => vec![spc, val],
            vogls_bits::BitsDataRef::SeparateFv(wds) => wds.to_vec(),
        };
        let slot = b.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            (words.len().max(1) * 8) as u32,
            3,
        ));
        for (i, &wd) in words.iter().enumerate() {
            let c = b.ins().iconst(I64, wd as i64);
            b.ins().stack_store(self.ptr, c, slot, (i * 8) as i32);
        }
        b.ins().stack_addr(self.ptr, slot, 0)
    }

    /// `ShiftImm` (constant amount) via the `wide_binop` shim — handles any
    /// width and logic mode, including arithmetic shift right. The shim reads the
    /// amount as a `[known, amount]` word pair.
    #[expect(clippy::too_many_arguments)]
    fn emit_wide_shift_imm(
        &mut self,
        b: &mut FunctionBuilder,
        params: &Params,
        gl: &GlobalContext,
        op: ShiftImmOp,
        dst: VariableKey,
        src: VariableKey,
        amount: u32,
        vmap: &VgHashMap<VariableKey, Variable>,
        spc_map: &VgHashMap<VariableKey, Variable>,
        wide_map: &WideMap,
    ) {
        use crate::runtime::WideCode;
        let wcode = match op {
            ShiftImmOp::LogicalShiftLeft => WideCode::Lsl,
            ShiftImmOp::LogicalShiftRight => WideCode::Lsr,
            ShiftImmOp::ArithmeticShiftRight => WideCode::Asr,
        };
        let is_fv = dst.mode() == LogicMode::FourValue;
        let dsize = gl.vars.size(dst).get();
        let ssize = gl.vars.size(src).get();
        let src_ptr = self.value_words_ptr(b, src, vmap, spc_map, wide_map, params.cldctx);
        // amount operand: [known = 1, amount].
        let amt_slot =
            b.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 16, 3));
        let one = b.ins().iconst(I64, 1);
        let amtc = b.ins().iconst(I64, amount as i64);
        b.ins().stack_store(self.ptr, one, amt_slot, 0);
        b.ins().stack_store(self.ptr, amtc, amt_slot, 8);
        let amt_ptr = b.ins().stack_addr(self.ptr, amt_slot, 0);

        let dst_wide = dsize > 64;
        let dst_slot = if dst_wide {
            wide_map[&dst]
        } else {
            let words = if is_fv { 2 } else { 1 };
            WideLoc::Slot(b.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                words * 8,
                3,
            )))
        };
        let dst_ptr = dst_slot.addr(b, self.ptr, params.cldctx, 0);

        let cldctx = params.cldctx;
        let fnp = b.ins().load(
            self.ptr,
            mem(),
            cldctx,
            (layout::CTX_FN_TABLE + layout::FN_WIDE_BINOP) as i32,
        );
        let mut sig = Signature::new(CallConv::SystemV);
        sig.params.extend(
            [
                types::I32,
                self.ptr,
                self.ptr,
                self.ptr,
                types::I32,
                types::I32,
            ]
            .map(AbiParam::new),
        );
        let sr = b.import_signature(sig);
        let opc = b.ins().iconst(types::I32, wcode.encode(is_fv) as i64);
        let dsc = b.ins().iconst(types::I32, dsize as i64);
        let ssc = b.ins().iconst(types::I32, ssize as i64);
        b.ins()
            .call_indirect(sr, fnp, &[opc, dst_ptr, src_ptr, amt_ptr, dsc, ssc]);

        if !dst_wide {
            if is_fv {
                let spc = wide_load(b, self.ptr, params.cldctx, dst_slot, 0);
                let val = wide_load(b, self.ptr, params.cldctx, dst_slot, 1);
                b.def_var(spc_map[&dst], spc);
                b.def_var(vmap[&dst], val);
            } else {
                let val = wide_load(b, self.ptr, params.cldctx, dst_slot, 0);
                b.def_var(vmap[&dst], val);
            }
        }
    }

    /// Lower a full-width `Drive`: poke-if-changed then store.
    /// Call the `real_op` transcendental shim via the FnTable.
    fn real_shim(
        &self,
        b: &mut FunctionBuilder,
        params: &Params,
        code: u32,
        a: Value,
        b2: Value,
    ) -> Value {
        let cldctx = params.cldctx;
        let fn_ptr = b.ins().load(
            self.ptr,
            mem(),
            cldctx,
            (layout::CTX_FN_TABLE + layout::FN_REAL_OP) as i32,
        );
        let code_c = b.ins().iconst(types::I32, code as i64);
        let mut sig = Signature::new(CallConv::SystemV);
        sig.params.extend([types::I32, I64, I64].map(AbiParam::new));
        sig.returns.push(AbiParam::new(I64));
        let sr = b.import_signature(sig);
        let call = b.ins().call_indirect(sr, fn_ptr, &[code_c, a, b2]);
        b.inst_results(call)[0]
    }

    /// Extract `d_size` bits at bit `offset` from a wide source (pointed to by
    /// `src_ptr`, `s_size` bits) into `dst`, with an inline word loop. Used for
    /// wide Slice / SliceImm / Probe. `fill_with_x` (Slice) forces a four-value
    /// dst; an unknown offset yields all-x.
    #[expect(clippy::too_many_arguments)]
    fn emit_wide_slice(
        &mut self,
        b: &mut FunctionBuilder,
        params: &Params,
        dst: VariableKey,
        src: SliceSrc,
        offset: Value,
        off_known: Value,
        s_size: u32,
        src_is_fv: bool,
        fill_with_x: bool,
        bounds: Option<(Value, Value)>,
        vmap: &VgHashMap<VariableKey, Variable>,
        spc_map: &VgHashMap<VariableKey, Variable>,
        wide_map: &WideMap,
    ) {
        let d_size = self.gl.vars.size(dst).get();
        let dst_is_fv = src_is_fv || fill_with_x;
        let dst_wide = d_size > 64;

        let do_bb = b.create_block();
        let zero_bb = b.create_block();
        let merge = b.create_block();
        b.ins().brif(off_known, do_bb, &[], zero_bb, &[]);

        b.switch_to_block(do_bb);
        // The offset is a signed 32-bit integer and the inclusive bounds are unsigned 32-bit
        // integers, `0..=u32::MAX` meaning unbounded.
        let off = b.ins().ireduce(types::I32, offset);
        let off = b.ins().sextend(I64, off);
        let (lower, end_bound) = match bounds {
            Some((lower, upper)) => {
                let lower = b.ins().ireduce(types::I32, lower);
                let lower = b.ins().uextend(I64, lower);
                let upper = b.ins().ireduce(types::I32, upper);
                let upper = b.ins().uextend(I64, upper);
                (lower, b.ins().iadd_imm_u(upper, 1))
            }
            None => (
                b.ins().iconst(I64, 0),
                b.ins().iconst(I64, i64::from(u32::MAX) + 1),
            ),
        };
        let slice_dst = if dst_wide {
            SliceDst::Words(wide_map[&dst].addr(b, self.ptr, params.cldctx, 0))
        } else {
            SliceDst::Narrow
        };
        let narrow = clif_wide_slice(
            b,
            slice_dst,
            src,
            off,
            lower,
            end_bound,
            d_size,
            s_size,
            src_is_fv,
            fill_with_x,
        );
        if let Some((spc, val)) = narrow {
            b.def_var(vmap[&dst], val);
            if let Some(spc) = spc {
                b.def_var(spc_map[&dst], spc);
            }
        }
        b.ins().jump(merge, &[]);

        // Unknown offset -> all x (zero all dst words).
        b.switch_to_block(zero_bb);
        if dst_wide {
            let mode = if dst_is_fv {
                LogicMode::FourValue
            } else {
                LogicMode::TwoValue
            };
            tr::wide_fill(
                b,
                self.ptr,
                params.cldctx,
                wide_map[&dst],
                d_size,
                mode,
                vogls_bits::arithmetic::FvLogicValue::X,
            );
        } else {
            let z = b.ins().iconst(I64, 0);
            b.def_var(vmap[&dst], z);
            if dst_is_fv {
                b.def_var(spc_map[&dst], z);
            }
        }
        b.ins().jump(merge, &[]);
        b.switch_to_block(merge);
    }

    /// Inline instructions for "get next event or return" as a tailcall.
    fn tail_pop_next_or_return(&mut self, b: &mut FunctionBuilder, params: &Params) {
        self.pop_next_or_return(b, params, true);
    }

    /// Inline instructions for "get next event or return".
    ///
    /// It is important to do this inline as it is very hot and out-of-line may force preserving
    /// tail-ABI args in the prologue of each TR.
    fn pop_next_or_return(&mut self, b: &mut FunctionBuilder, params: &Params, tail: bool) {
        let blk_pop = b.create_block();
        let blk_return = b.create_block();
        b.set_cold_block(blk_return);

        // The active region is a FIFO ring: pop from `head`, stop when `head == tail`.
        let ring_head = b.ins().load(
            I64,
            mem(),
            params.schedule,
            layout::SCHED_ACTIVE_HEAD as i32,
        );
        let ring_tail = b.ins().load(
            I64,
            mem(),
            params.schedule,
            layout::SCHED_ACTIVE_TAIL as i32,
        );
        let non_empty = b.ins().icmp(IntCC::NotEqual, ring_head, ring_tail);
        b.ins().brif(non_empty, blk_pop, &[], blk_return, &[]);

        b.switch_to_block(blk_pop);
        if self.stats {
            self.emit_stats_add(b, params.cldctx, layout::CTX_STATS_EVENTS, 1);
        }
        // active.head += 1;
        let new_head = b.ins().iadd_imm_s(ring_head, 1);
        b.ins().store(
            mem(),
            new_head,
            params.schedule,
            layout::SCHED_ACTIVE_HEAD as i32,
        );

        // next_event = active.ptr[head & mask]
        let active_ptr = b.ins().load(
            self.ptr,
            mem(),
            params.schedule,
            layout::SCHED_ACTIVE_PTR as i32,
        );
        let slot = b.ins().band_imm_u(ring_head, self.active_mask());
        let off = b
            .ins()
            .ishl_imm_u(slot, size_of::<EventT>().trailing_zeros() as i64);
        let elem = b.ins().iadd(active_ptr, off);
        let next_event = b.ins().load(self.ptr, mem(), elem, 0);

        let signature = b.import_signature(self.sigs.event.clone());
        if tail {
            b.ins()
                .return_call_indirect(signature, next_event, params.as_slice());
        } else {
            let call = b
                .ins()
                .call_indirect(signature, next_event, params.as_slice());
            let r = b.inst_results(call)[0];
            b.ins().return_(&[r]);
        }

        // No new active events, return.
        b.switch_to_block(blk_return);
        let zero = b.ins().iconst(types::I32, 0);
        b.ins().return_(&[zero]);
    }
}

// ---------------------------------------------------------------------------
// Value helpers
// ---------------------------------------------------------------------------

fn mask_u64(size: u32) -> u64 {
    if size >= 64 {
        u64::MAX
    } else {
        (1u64 << size) - 1
    }
}

/// Number of 64-bit words needed for `size` bits.
fn nwords(size: u32) -> u32 {
    size.div_ceil(64)
}

/// The bits `j` of a 64-bit word starting at (signed) bit `pos` for which
/// `start <= pos + j < end`, as a mask.
fn clif_range_mask(b: &mut FunctionBuilder, pos: Value, start: Value, end: Value) -> Value {
    let zero = b.ins().iconst(I64, 0);
    let c64 = b.ins().iconst(I64, 64);

    // Drop `start - pos` low bits and `pos + 64 - end` high bits, each clamped into 0..=64.
    let drop_lo = b.ins().isub(start, pos);
    let drop_lo = b.ins().smax(drop_lo, zero);
    let drop_lo = b.ins().smin(drop_lo, c64);
    let hi = b.ins().iadd_imm_u(pos, 64);
    let drop_hi = b.ins().isub(hi, end);
    let drop_hi = b.ins().smax(drop_hi, zero);
    let drop_hi = b.ins().smin(drop_hi, c64);

    // mask = (~0 >> (drop_lo + drop_hi)) << drop_lo, zero when nothing is kept. Shifts are
    // modulo 64, so the `keep <= 0` case must be selected away.
    let drop = b.ins().iadd(drop_lo, drop_hi);
    let keep_any = b.ins().icmp_imm_u(IntCC::SignedLessThan, drop, 64);
    let ones = b.ins().iconst(I64, -1);
    let mask = b.ins().ushr(ones, drop);
    let mask = b.ins().ishl(mask, drop_lo);
    b.ins().select(keep_any, mask, zero)
}

/// Load the 64 bits starting at the signed bit `pos` of the `nwords`-word plane at
/// `plane_ptr`. Words outside the plane are not read: their bits are garbage, which the
/// caller must mask away.
fn clif_load_bits_at(b: &mut FunctionBuilder, plane_ptr: Value, pos: Value, nwords: u32) -> Value {
    let zero = b.ins().iconst(I64, 0);
    let last = b.ins().iconst(I64, i64::from(nwords) - 1);

    let widx = b.ins().sshr_imm_u(pos, 6);
    let boff = b.ins().band_imm_u(pos, 63);

    let lo_idx = b.ins().smax(widx, zero);
    let lo_idx = b.ins().smin(lo_idx, last);
    let hi_idx = b.ins().iadd_imm_u(widx, 1);
    let hi_idx = b.ins().smax(hi_idx, zero);
    let hi_idx = b.ins().smin(hi_idx, last);

    let lo_byte = b.ins().ishl_imm_u(lo_idx, 3);
    let lo_ptr = b.ins().iadd(plane_ptr, lo_byte);
    let lo = b.ins().load(I64, mem(), lo_ptr, 0);
    let hi_byte = b.ins().ishl_imm_u(hi_idx, 3);
    let hi_ptr = b.ins().iadd(plane_ptr, hi_byte);
    let hi = b.ins().load(I64, mem(), hi_ptr, 0);

    // (lo >> boff) | (hi << (64 - boff)), where the high part is empty for boff == 0
    // (a shift by 64 is a no-op in CLIF).
    let lo = b.ins().ushr(lo, boff);
    let c64 = b.ins().iconst(I64, 64);
    let hi_shift = b.ins().isub(c64, boff);
    let hi = b.ins().ishl(hi, hi_shift);
    let hi = b.ins().select(boff, hi, zero);
    b.ins().bor(lo, hi)
}

/// The source of a [`clif_wide_slice`], in the layout of `vogls_bits`: SPC and VAL planes of
/// whole words.
#[derive(Clone, Copy)]
enum SliceSrc {
    /// The words of a source of more than 64 bits, the SPC plane first for four-value.
    Words(Value),
    /// A source of at most 64 bits, held in registers. Bits past its size may be garbage.
    Narrow { spc: Option<Value>, val: Value },
}

/// The 64 bits starting at the signed bit `pos` of the one-word plane `word`. Bits outside
/// the word are garbage, which the caller must mask away.
fn clif_shift_bits_at(b: &mut FunctionBuilder, word: Value, pos: Value) -> Value {
    // pos < 0 shifts left by -pos, else right by pos. Shift amounts of 64 or more wrap, but
    // then the bits all lie outside the word.
    let neg = b.ins().icmp_imm_u(IntCC::SignedLessThan, pos, 0);
    let npos = b.ins().ineg(pos);
    let left = b.ins().ishl(word, npos);
    let right = b.ins().ushr(word, pos);
    b.ins().select(neg, left, right)
}

/// The SPC (four-value destination only) and VAL plane of the destination word starting at
/// slice bit `dpos`. See [`clif_wide_slice`].
#[expect(clippy::too_many_arguments)]
fn clif_slice_word(
    b: &mut FunctionBuilder,
    src: SliceSrc,
    snw: u32,
    off: Value,
    dpos: Value,
    start: Value,
    end: Value,
    d_size: u32,
    src_is_fv: bool,
    fill_with_x: bool,
) -> (Option<Value>, Value) {
    let dst_is_fv = src_is_fv || fill_with_x;

    // This destination word holds the slice bits `dpos..dpos + 64`, read from the source
    // bits `pos..pos + 64`.
    let pos = b.ins().iadd(off, dpos);
    let valid = clif_range_mask(b, pos, start, end);

    let (src_spc, src_val) = match src {
        SliceSrc::Words(ptr) => {
            let val_ptr = if src_is_fv {
                b.ins().iadd_imm_u(ptr, i64::from(snw) * 8)
            } else {
                ptr
            };
            let val = clif_load_bits_at(b, val_ptr, pos, snw);
            let spc = src_is_fv.then(|| clif_load_bits_at(b, ptr, pos, snw));
            (spc, val)
        }
        SliceSrc::Narrow { spc, val } => {
            let val = clif_shift_bits_at(b, val, pos);
            let spc = spc.map(|spc| clif_shift_bits_at(b, spc, pos));
            (spc, val)
        }
    };
    debug_assert_eq!(src_spc.is_some(), src_is_fv);

    let val = b.ins().band(src_val, valid);
    if !dst_is_fv {
        return (None, val);
    }
    let spc = match src_spc {
        Some(spc) => {
            let spc = b.ins().band(spc, valid);
            if fill_with_x {
                spc
            } else {
                // The unread bits within the slice are 0: SPC without VAL.
                let zero = b.ins().iconst(I64, 0);
                let d_size_c = b.ins().iconst(I64, i64::from(d_size));
                let in_dst = clif_range_mask(b, dpos, zero, d_size_c);
                let unread = b.ins().band_not(in_dst, valid);
                b.ins().bor(spc, unread)
            }
        }
        // A two-value source is known wherever it is read, and x elsewhere.
        None => valid,
    };
    (Some(spc), val)
}

/// Where a [`clif_wide_slice`] puts its result.
enum SliceDst {
    /// The words of a destination of more than 64 bits, the SPC plane first for
    /// four-value. Filled by a loop over the words.
    Words(Value),
    /// A destination of at most 64 bits: its SPC and VAL are returned.
    Narrow,
}

/// Slice `d_size` bits starting at the signed bit `off` out of the `s_size`-bit `src`.
///
/// Only the source bits inside `lower..end_bound` and inside the source are read. All other
/// bits of the slice are X when `fill_with_x`, and 0 otherwise. A four-value source or
/// `fill_with_x` gives a SPC and VAL plane, each `d_size` bits.
///
/// This mirrors [`vogls_bits::slice::ll_slice_bounded`]. It needs no stack memory: a wide
/// destination is written by a loop, and a narrow source or destination stays in registers.
#[expect(clippy::too_many_arguments)]
fn clif_wide_slice(
    b: &mut FunctionBuilder,
    dst: SliceDst,
    src: SliceSrc,
    off: Value,
    lower: Value,
    end_bound: Value,
    d_size: u32,
    s_size: u32,
    src_is_fv: bool,
    fill_with_x: bool,
) -> Option<(Option<Value>, Value)> {
    let snw = nwords(s_size);
    let dnw = nwords(d_size);
    let dst_is_fv = src_is_fv || fill_with_x;

    // The source bits which can be read, as the range `start..end`. An empty range masks
    // everything away.
    let start = b.ins().smax(off, lower);
    let end = b.ins().iadd_imm_u(off, i64::from(d_size));
    let end = b.ins().smin(end, end_bound);
    let s_size_c = b.ins().iconst(I64, i64::from(s_size));
    let end = b.ins().smin(end, s_size_c);

    let dst_ptr = match dst {
        SliceDst::Narrow => {
            debug_assert_eq!(dnw, 1);
            let dpos = b.ins().iconst(I64, 0);
            return Some(clif_slice_word(
                b,
                src,
                snw,
                off,
                dpos,
                start,
                end,
                d_size,
                src_is_fv,
                fill_with_x,
            ));
        }
        SliceDst::Words(ptr) => ptr,
    };

    let (dst_spc, dst_val) = if dst_is_fv {
        let val = b.ins().iadd_imm_u(dst_ptr, i64::from(dnw) * 8);
        (Some(dst_ptr), val)
    } else {
        (None, dst_ptr)
    };

    let loop_bb = b.create_block();
    let post_bb = b.create_block();

    // Destination word index.
    b.append_block_param(loop_bb, I64);

    let zero = b.ins().iconst(I64, 0);
    b.ins().jump(loop_bb, &[zero.into()]);
    b.switch_to_block(loop_bb);

    let widx = b.block_params(loop_bb)[0];
    let dpos = b.ins().ishl_imm_u(widx, 6);
    let (spc, val) = clif_slice_word(
        b,
        src,
        snw,
        off,
        dpos,
        start,
        end,
        d_size,
        src_is_fv,
        fill_with_x,
    );

    let byte = b.ins().ishl_imm_u(widx, 3);
    let val_ptr = b.ins().iadd(dst_val, byte);
    b.ins().store(mem(), val, val_ptr, 0);
    if let (Some(dst_spc), Some(spc)) = (dst_spc, spc) {
        let spc_ptr = b.ins().iadd(dst_spc, byte);
        b.ins().store(mem(), spc, spc_ptr, 0);
    }

    let next_widx = b.ins().iadd_imm_u(widx, 1);
    let is_lt = b
        .ins()
        .icmp_imm_u(IntCC::UnsignedLessThan, next_widx, i64::from(dnw));
    b.ins()
        .brif(is_lt, loop_bb, &[next_widx.into()], post_bb, &[]);

    b.switch_to_block(post_bb);
    b.seal_block(loop_bb);
    b.seal_block(post_bb);
    None
}

fn var_words(size: VectorSize, mode: LogicMode) -> usize {
    let words = nwords(size.get()) as usize;
    match mode {
        LogicMode::TwoValue => words,
        LogicMode::FourValue => words * 2,
    }
}

/// Mask (as i64) for the top (most-significant) word of a `size`-bit value.
fn top_i64(size: u32) -> i64 {
    let r = size % 64;
    (if r == 0 { u64::MAX } else { (1u64 << r) - 1 }) as i64
}

fn mask_of(size: u32) -> i64 {
    mask_u64(size) as i64
}
fn maskv(b: &mut FunctionBuilder, v: Value, size: u32) -> Value {
    if size >= 64 {
        v
    } else {
        b.ins().band_imm_u(v, mask_of(size))
    }
}
fn maskvsbs(b: &mut FunctionBuilder, v: Value, size: SixBitSize) -> Value {
    if size == SixBitSize::N64 {
        v
    } else {
        b.ins().band_imm_u(v, size.mask(u64::MAX) as i64)
    }
}
/// [`maskvsbs`] for a `size` of 1 to 64 that is only known at runtime.
fn maskv_dyn(b: &mut FunctionBuilder, v: Value, size: Value) -> Value {
    let c64 = b.ins().iconst(I64, 64);
    let shift = b.ins().isub(c64, size);
    let ones = b.ins().iconst(I64, -1);
    let mask = b.ins().ushr(ones, shift);
    b.ins().band(v, mask)
}

fn ioff(b: &mut FunctionBuilder, _ptr: Type, base: Value, off: usize) -> Value {
    if off == 0 {
        base
    } else {
        b.ins().iadd_imm_u(base, off as i64)
    }
}

/// Extract a `d_size`-bit four-value field at runtime bit offset `off` from a
/// source held as `src_nwords` value words at `val_ptr` (and, for four-value
/// sources, `src_nwords` special words at `spc_ptr`). Bits at or past `s_size`,
/// and the whole field when `off_known` is false, read as x. Shared by the
/// variable-offset `Slice` (wide source) and `Probe` (heap source); mirrors
/// `vogls-codegen-c/src/slice.rs`. dst is always four-value.
#[expect(clippy::too_many_arguments)]
fn dyn_slice_read(
    b: &mut FunctionBuilder,
    val_ptr: Value,
    spc_ptr: Option<Value>,
    off: Value,
    off_known: Value,
    s_size: u32,
    d_size: u32,
    base_bit: u32,
) -> (Value, Value) {
    let d_mask = mask_of(d_size);
    // Bit 0 of the field sits `base_bit` bits into the first word (a signal need
    // not be 64-bit-word-aligned), so logical offset `off` reads at absolute bit
    // `off + base_bit`; the source spans `span` words from `base`.
    let span = nwords(base_bit + s_size);
    let maxw = b.ins().iconst(I64, (span - 1) as i64);
    // Funnel-read a 64-bit window at bit offset `off` from words at `base`.
    let funnel = |b: &mut FunctionBuilder, base: Value| -> Value {
        // Clamp the word index so an out-of-range `off` (e.g. a negative index
        // such as `a[-1]` => off = 0xFFFF_FFFF) can never load out of bounds.
        // The `oob` select at the end turns the (then-garbage) result into x.
        let pos = if base_bit == 0 {
            off
        } else {
            b.ins().iadd_imm_u(off, base_bit as i64)
        };
        let word_raw = b.ins().ushr_imm_u(pos, 6); // (off + base_bit) / 64
        let word = b.ins().umin(word_raw, maxw); // clamp into [0, span-1]
        let bit = b.ins().band_imm_u(pos, 63); // (off + base_bit) % 64
        let byte = b.ins().ishl_imm_u(word, 3); // word * 8
        let lo_addr = b.ins().iadd(base, byte);
        let lo = b.ins().load(I64, mem(), lo_addr, 0);
        // Next word, also clamped into range so the load never goes out of bounds.
        let next = b.ins().iadd_imm_u(word, 1);
        let clamped = b.ins().umin(next, maxw);
        let nbyte = b.ins().ishl_imm_u(clamped, 3);
        let hi_addr = b.ins().iadd(base, nbyte);
        let hi = b.ins().load(I64, mem(), hi_addr, 0);
        let lo_sh = b.ins().ushr(lo, bit);
        let c64 = b.ins().iconst(I64, 64);
        let inv = b.ins().isub(c64, bit);
        let hi_sh = b.ins().ishl(hi, inv);
        // Only fold in the high word when bit != 0 and the next word is in range.
        let bit_nz = b.ins().icmp_imm_u(IntCC::NotEqual, bit, 0);
        let in_b = b
            .ins()
            .icmp_imm_u(IntCC::UnsignedLessThan, next, span as i64);
        let cond = b.ins().band(bit_nz, in_b);
        let zero = b.ins().iconst(I64, 0);
        let hi_c = b.ins().select(cond, hi_sh, zero);
        b.ins().bor(lo_sh, hi_c)
    };
    // The bits of the window that are inside of the source, which are the low
    // `min(d_size, s_size - off)` bits: `off <= diff ? mask : mask >> (off - diff)`. The window may
    // be wider than the source, so `diff` is signed. Bits outside of the source are `x`.
    let diff = i64::from(s_size) - i64::from(d_size);
    let le = b.ins().icmp_imm_s(IntCC::SignedLessThanOrEqual, off, diff);
    let mc = b.ins().iconst(I64, d_mask);
    let over = b.ins().iadd_imm_s(off, -diff);
    let sh = b.ins().ushr(mc, over);
    let in_range = b.ins().select(le, mc, sh);

    let val_raw = funnel(b, val_ptr);
    let val_m = b.ins().band(val_raw, in_range);
    let spc_raw = if let Some(sp) = spc_ptr {
        let f = funnel(b, sp);
        b.ins().band(f, in_range)
    } else {
        // A two-value source is known wherever it is in range.
        in_range
    };
    let zero = b.ins().iconst(I64, 0);
    let oob = b
        .ins()
        .icmp_imm_u(IntCC::UnsignedGreaterThanOrEqual, off, s_size as i64);
    let v1 = b.ins().select(oob, zero, val_m);
    let val = b.ins().select(off_known, v1, zero);
    let s1 = b.ins().select(oob, zero, spc_raw);
    let spc = b.ins().select(off_known, s1, zero);
    (val, spc)
}

// ---------------------------------------------------------------------------
// Four-value helpers — (val, spc) pair. spc bit = 1 means KNOWN; spc=0 special.
// (0,0)=x  (0,1)=z  (1,0)=0  (1,1)=1.  Inputs are assumed masked to `size`.
// ---------------------------------------------------------------------------

/// Load a four-value signal from the heap into `(val, spc)`.
fn fv_load(b: &mut FunctionBuilder, heap: Value, href: HeapRef, size: u32) -> (Value, Value) {
    let word = href.offset.bit_offset / 64;
    let shift = href.offset.bit_offset % 64;
    if size <= 32 {
        let loaded = b.ins().load(I64, mem(), heap, (word * 8) as i32);
        let shifted = if shift == 0 {
            loaded
        } else {
            b.ins().ushr_imm_u(loaded, shift as i64)
        };
        let field = maskv(b, shifted, 2 * size);
        let spc = maskv(b, field, size);
        let valh = b.ins().ushr_imm_u(field, size as i64);
        let val = maskv(b, valh, size);
        (val, spc)
    } else {
        let ws = b.ins().load(I64, mem(), heap, (word * 8) as i32);
        let spc = maskv(b, ws, size);
        let wv = b.ins().load(I64, mem(), heap, ((word + 1) * 8) as i32);
        let val = maskv(b, wv, size);
        (val, spc)
    }
}

pub fn compile<'a>(
    gl: &'a GlobalContext,
    info: SignalInfo<'a>,
    heap_builder: &'a mut HeapBuilder,
    num_plugins: usize,
    stats: bool,
    emit_clif: Option<Arc<Mutex<dyn io::Write + Send + Sync>>>,
    emit_disassembly: Option<Arc<Mutex<dyn io::Write + Send + Sync>>>,
) -> Result<Compiled, String> {
    let mut c = Compiler::new(
        num_plugins,
        WatchMap::new(&gl.bbs),
        gl,
        info,
        heap_builder,
        emit_clif,
        emit_disassembly,
    );
    c.stats = stats;
    // drive_fn ids, filled below.
    let mut fb = FunctionBuilderContext::new();

    c.entry = c.declare("empty_active_event_queue", &c.sigs.entry.clone());

    let event_sig = c.sigs.event.clone();
    let mut procs = Vec::new();
    for (pi, (_k, process)) in gl.processes.iter().enumerate() {
        let mut fst = None;
        for (ti, tr) in process.regions.iter().enumerate() {
            let fid = c.declare(&format!("tr_{pi}_{ti}"), &event_sig);
            fst.get_or_insert(fid);
            c.tr_funcs.insert(*tr, fid);
        }
        procs.push(fst.unwrap());
    }
    c.build_entry(&mut fb);

    // A standing process is armed at its standing watch instead of being run at t=0.
    for (pi, process) in gl.processes.values().enumerate() {
        match c.watch_map.process_start(gl, process) {
            ProcessStart::Scheduled => {}
            ProcessStart::Armed(_) | ProcessStart::Never => {
                c.standing_procs.insert(pi);
            }
        }
    }

    // Lower TR bodies.
    for (pi, (_k, process)) in gl.processes.iter().enumerate() {
        let mut bb_arg_copies = VgHashMap::default();
        let mut stack = Vec::new();
        let mut seen = vogls_utils::VgHashSet::default();
        vogls_codegen::insert_bb_arg_copies(
            &process.regions,
            gl,
            &mut stack,
            &mut seen,
            &mut bb_arg_copies,
        );
        for (ti, tr) in process.regions.iter().enumerate() {
            c.build_tr(&mut fb, pi, ti, tr.entry(), &bb_arg_copies);
        }
    }

    // These functions provide tailcall-able variants for `Wait`, `VariableWait` and `WaitRegion`
    // when the event doesn't fit in the capacity anymore.
    if let Some(func_id) = c.wait_region_grow {
        let grow_sig = c.sigs.grow.clone();
        let mut ctx = c.module.make_context();
        ctx.func.signature = c.sigs.event.clone();
        ctx.func.name = UserFuncName::user(0, func_id.as_u32());
        {
            let mut b = FunctionBuilder::new(&mut ctx.func, &mut fb);
            let entry = b.create_block();
            b.append_block_params_for_function_params(entry);
            b.switch_to_block(entry);
            let params = Params::from_block_params(&mut b, entry);

            // region_vec = &schedule->regions[pending_region - 1].events
            let region = b
                .ins()
                .load(I64, mem(), params.cldctx, layout::CTX_PENDING_REGION as i32);
            let regions_base =
                b.ins()
                    .load(c.ptr, mem(), params.schedule, layout::SCHED_REGIONS as i32);
            let idx = b.ins().iadd_imm_s(region, -1);
            let off = b.ins().imul_imm_u(idx, layout::REGION_EVENTS_SIZE as i64);
            let region = b.ins().iadd(regions_base, off);
            let region_vec = b.ins().iadd_imm_u(
                region,
                vogls_runtime::schedule::RegionEvents::<EventT>::EVENTS_OFFSET as i64,
            );

            // (*region_vec->grow)(region_vec)
            let grow_fn = b.ins().load(
                c.ptr,
                mem(),
                region_vec,
                FfiVec::<EventT>::GROW_OFFSET as i32,
            );
            let gr = b.import_signature(grow_sig);
            b.ins().call_indirect(gr, grow_fn, &[region_vec]);

            let event = b.ins().load(
                c.ptr,
                mem(),
                params.cldctx,
                layout::CTX_PENDING_EVENT as i32,
            );
            c.emit_push_inline(&mut b, region_vec, event);

            c.tail_pop_next_or_return(&mut b, &params);
            b.seal_all_blocks();
            b.finalize(c.fe);
        }
        if let Some(writer) = c.emit_clif.as_mut() {
            let mut writer = writer.lock().unwrap();
            writeln!(
                writer,
                "=== grow_and_push_in_region_then_next_event ===\n{}",
                ctx.func.display()
            )
            .unwrap();
        }
        c.module.define_function(func_id, &mut ctx).unwrap();
        c.module.clear_context(&mut ctx);
    }
    if let Some(func_id) = c.region_write_grow {
        use vogls_runtime::region_writes::RegionWrite;

        let grow_sig = c.sigs.grow.clone();
        let mut ctx = c.module.make_context();
        ctx.func.signature = Signature::new(CallConv::PreserveAll);
        ctx.func.signature.params.push(AbiParam::new(c.ptr));
        ctx.func.name = UserFuncName::user(0, func_id.as_u32());
        {
            let mut b = FunctionBuilder::new(&mut ctx.func, &mut fb);
            let entry = b.create_block();
            b.append_block_params_for_function_params(entry);
            b.switch_to_block(entry);
            let vec = b.block_params(entry)[0];

            // (*vec->grow)(vec)
            let grow_fn =
                b.ins()
                    .load(c.ptr, mem(), vec, FfiVec::<RegionWrite>::GROW_OFFSET as i32);
            let gr = b.import_signature(grow_sig);
            b.ins().call_indirect(gr, grow_fn, &[vec]);
            b.ins().return_(&[]);
            b.seal_all_blocks();
            b.finalize(c.fe);
        }
        if let Some(writer) = c.emit_clif.as_mut() {
            let mut writer = writer.lock().unwrap();
            writeln!(writer, "=== grow_region_writes ===\n{}", ctx.func.display()).unwrap();
        }
        c.module.define_function(func_id, &mut ctx).unwrap();
        c.module.clear_context(&mut ctx);
    }
    if let Some(func_id) = c.wait_time_grow {
        let grow_sig = c.sigs.grow.clone();
        let mut ctx = c.module.make_context();
        ctx.func.signature = c.sigs.event.clone();
        ctx.func.name = UserFuncName::user(0, func_id.as_u32());
        {
            let mut b = FunctionBuilder::new(&mut ctx.func, &mut fb);
            let entry = b.create_block();
            b.append_block_params_for_function_params(entry);
            b.switch_to_block(entry);
            let params = Params::from_block_params(&mut b, entry);

            let future = ioff(&mut b, c.ptr, params.schedule, layout::SCHED_FUTURE);

            // (*future->grow)(future)
            let grow_fn = b
                .ins()
                .load(c.ptr, mem(), future, FfiVec::<EventT>::GROW_OFFSET as i32);
            let gr = b.import_signature(grow_sig);
            b.ins().call_indirect(gr, grow_fn, &[future]);

            let event = b.ins().load(
                c.ptr,
                mem(),
                params.cldctx,
                layout::CTX_PENDING_EVENT as i32,
            );
            let time = b
                .ins()
                .load(I64, mem(), params.cldctx, layout::CTX_PENDING_TIME as i32);
            let len = b
                .ins()
                .load(I64, mem(), future, FfiVec::<EventT>::LEN_OFFSET as i32);
            c.emit_push_future_inline_at(&mut b, params.schedule, future, event, time, len);

            c.tail_pop_next_or_return(&mut b, &params);
            b.seal_all_blocks();
            b.finalize(c.fe);
        }
        if let Some(writer) = c.emit_clif.as_mut() {
            let mut writer = writer.lock().unwrap();
            writeln!(
                writer,
                "=== grow_and_push_future_then_next_event ===\n{}",
                ctx.func.display()
            )
            .unwrap();
        }
        c.module.define_function(func_id, &mut ctx).unwrap();
        c.module.clear_context(&mut ctx);
    }
    c.module.finalize_definitions().unwrap();

    let (watch_layout, listening) = WatchLayout::new(
        gl,
        &c.watch_map,
        c.info.rt_signal_map,
        c.info.signal_to_heap,
        c.info.signal_mode,
        c.info.lupdt_indexes,
        c.num_plugins > 0,
    );
    // @NOTE: The watch map covers every block in the slot map, and some belong to no process.
    let watch_targets = (0..c.watch_map.num_watches())
        .map(|index| c.tr_funcs.get(&c.watch_map.watch_target(index)).copied())
        .collect();

    Ok(Compiled {
        module: c.module,
        entry: c.entry,
        procs,
        watch_layout,
        listening,
        watch_targets,
        dyn_fmt_strs: c.dyn_fmt_strs,
        read_mems: c.read_mems,
        time_fmts: c.time_fmts,
        standing_procs: c.standing_procs,
    })
}

/// Read the 64 bits from the dynamic bit offset `bit` of the `nwords` words at `src`.
///
/// Bits past the last word are undefined, so the caller masks or ignores them.
pub(super) fn emit_load_bits(
    b: &mut FunctionBuilder,
    src: Value,
    nwords: u32,
    bit: Value,
) -> Value {
    let word = b.ins().ushr_imm_u(bit, 6);
    let shift = b.ins().band_imm_u(bit, 63);
    let next = b.ins().iadd_imm_u(word, 1);
    let last = b.ins().iconst(I64, i64::from(nwords - 1));
    let next = b.ins().umin(next, last);

    let lo_addr = b.ins().ishl_imm_u(word, 3);
    let lo_addr = b.ins().iadd(src, lo_addr);
    let lo = b.ins().load(I64, mem(), lo_addr, 0);
    let hi_addr = b.ins().ishl_imm_u(next, 3);
    let hi_addr = b.ins().iadd(src, hi_addr);
    let hi = b.ins().load(I64, mem(), hi_addr, 0);

    // `hi << (64 - shift)`, split in two so that a zero shift gives zero instead of `hi`.
    let lo = b.ins().ushr(lo, shift);
    let hi = b.ins().ishl_imm_u(hi, 1);
    let inv = b.ins().bxor_imm_u(shift, 63);
    let hi = b.ins().ishl(hi, inv);
    b.ins().bor(lo, hi)
}

/// Copy the `nwords` words that start at the dynamic bit offset `rel` of the `src_nwords` words at
/// `src` to the words at `dst`.
fn emit_copy_bits(
    b: &mut FunctionBuilder,
    dst: Value,
    src: Value,
    src_nwords: u32,
    rel: Value,
    nwords: Value,
) {
    // nwords >= 1, so this is a `do { ... } while ()` loop.
    let loop_bb = b.create_block();
    let post_bb = b.create_block();
    let i = b.append_block_param(loop_bb, I64);
    let zero = b.ins().iconst(I64, 0);
    b.ins().jump(loop_bb, &[zero.into()]);

    b.switch_to_block(loop_bb);
    let off = b.ins().ishl_imm_u(i, 6);
    let bit = b.ins().iadd(rel, off);
    let word = emit_load_bits(b, src, src_nwords, bit);
    let dst_off = b.ins().ishl_imm_u(i, 3);
    let dst_addr = b.ins().iadd(dst, dst_off);
    b.ins().store(mem(), word, dst_addr, 0);
    let next = b.ins().iadd_imm_u(i, 1);
    let more = b.ins().icmp(IntCC::UnsignedLessThan, next, nwords);
    b.ins().brif(more, loop_bb, &[next.into()], post_bb, &[]);

    b.switch_to_block(post_bb);
}
