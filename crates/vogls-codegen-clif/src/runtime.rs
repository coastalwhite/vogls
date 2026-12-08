use std::ffi::c_void;
use std::io::Write as _;
use std::mem::ManuallyDrop;
use std::ptr::NonNull;

use cranelift_jit::JITModule;
use vogls_bits::BitsRef;
use vogls_codegen::HeapRef;
use vogls_ir::dyn_format_string::DynFormatString;
use vogls_ir::time::{TimeFormat, TimeResolution};
use vogls_ir::{Bits, GlobalContext, Mode, ReadMem, VectorSize};
use vogls_runtime::plugins::RuntimePluginState;
use vogls_runtime::poke::{PokeCondition, SignalPoke};
use vogls_runtime::schedule::Advance;
use vogls_runtime::transactions::Transactions;
use vogls_runtime::{RtSignalKey, RuntimeError, RuntimeState, RuntimeStatistics};
use vogls_utils::{Bitset, FfiVec, SyncWrapper};
use vogls_world::World;

pub type Schedule = vogls_runtime::schedule::Schedule<EventT>;

type Time = u64;
type HeapPtr = Option<NonNull<u64>>;
type Listening = Option<NonNull<u64>>;
type LastActiveTime = Option<NonNull<u64>>;

/// Field offsets / sizes of the `#[repr(C)]` ABI structs, computed from the
/// actual layouts so the JIT lowering can emit struct field accesses without
/// hard-coding (and without drifting from the Rust definitions). A child module
/// can read the private fields of its ancestor module, so `offset_of!` works
/// here even though the struct fields are private.
pub mod layout {
    use vogls_runtime::schedule::Timed;

    use vogls_utils::FfiRing;

    use super::{ColdContextT, EventT, FnTable, Schedule};
    use std::mem::{offset_of, size_of};

    /// Pointer / word size in bytes on the target (JIT == host == 64-bit here).
    pub const WORD: usize = size_of::<usize>();

    pub const EVENT_SIZE: usize = size_of::<EventT>();
    pub const TIMED_EVENT_SIZE: usize = size_of::<Timed<EventT>>();
    pub const TIMED_EVENT_EVENT: usize = offset_of!(Timed::<EventT>, event);
    pub const TIMED_EVENT_TIME: usize = offset_of!(Timed::<EventT>, time);

    pub const SCHED_ACTIVE: usize = offset_of!(Schedule, active);
    pub const SCHED_ACTIVE_PTR: usize = SCHED_ACTIVE + FfiRing::<EventT>::PTR_OFFSET;
    pub const SCHED_ACTIVE_HEAD: usize = SCHED_ACTIVE + FfiRing::<EventT>::HEAD_OFFSET;
    pub const SCHED_ACTIVE_TAIL: usize = SCHED_ACTIVE + FfiRing::<EventT>::TAIL_OFFSET;
    pub const SCHED_REGIONS: usize = offset_of!(Schedule, regions);
    pub const SCHED_FUTURE: usize = offset_of!(Schedule, future);
    pub const SCHED_NEXT_TIME: usize = offset_of!(Schedule, next_time);

    pub const CTX_FN_TABLE: usize = offset_of!(ColdContextT, fn_table);
    pub const CTX_FMT_STRS: usize = offset_of!(ColdContextT, fmt_strs);
    pub const CTX_TXS: usize = offset_of!(ColdContextT, txs);
    pub const CTX_PENDING_TXS: usize = offset_of!(ColdContextT, txs_pending);
    pub const CTX_HEAP_LEN: usize = offset_of!(ColdContextT, heap_len);
    pub const CTX_READMEMS: usize = offset_of!(ColdContextT, readmems);
    pub const CTX_READMEM: usize = offset_of!(ColdContextT, readmem);
    pub const CTX_STATS_VIR_INSTRUCTIONS: usize = offset_of!(ColdContextT, stats)
        + offset_of!(vogls_runtime::RuntimeStatistics, vir_instructions);
    pub const CTX_STATS_EVENTS: usize =
        offset_of!(ColdContextT, stats) + offset_of!(vogls_runtime::RuntimeStatistics, events);
    pub const CTX_PENDING_EVENT: usize = offset_of!(ColdContextT, pending_event);
    pub const CTX_PENDING_REGION: usize = offset_of!(ColdContextT, pending_region);
    pub const CTX_PENDING_TIME: usize = offset_of!(ColdContextT, pending_time);
    pub const CTX_WORLD: usize = offset_of!(ColdContextT, world);

    pub const BITSREF_SIZEOF: usize = size_of::<super::BitsRefT>();
    pub const BITSREF_SIZE_OFF: usize = offset_of!(super::BitsRefT, size);
    pub const BITSREF_MODE_OFF: usize = offset_of!(super::BitsRefT, mode);
    pub const BITSREF_PTR_OFF: usize = offset_of!(super::BitsRefT, ptr);
    pub const DYN_FMT_STRING_SIZEOF: usize =
        size_of::<vogls_ir::dyn_format_string::DynFormatString>();

    pub const FN_FMT: usize = offset_of!(FnTable, fmt);
    pub const FN_RTL_UNIFORM: usize = offset_of!(FnTable, rtl_dist_uniform);
    pub const FN_RTL_NORMAL: usize = offset_of!(FnTable, rtl_dist_normal);
    pub const FN_RTL_EXPONENTIAL: usize = offset_of!(FnTable, rtl_dist_exponential);
    pub const FN_RTL_POISSON: usize = offset_of!(FnTable, rtl_dist_poisson);
    pub const FN_RTL_CHI_SQUARE: usize = offset_of!(FnTable, rtl_dist_chi_square);
    pub const FN_RTL_T: usize = offset_of!(FnTable, rtl_dist_t);
    pub const FN_RTL_ERLANG: usize = offset_of!(FnTable, rtl_dist_erlang);
    pub const FN_REAL_OP: usize = offset_of!(FnTable, real_op);
    pub const FN_WIDE_BINOP: usize = offset_of!(FnTable, wide_binop);
    pub const FN_WIDE_DRIVE: usize = offset_of!(FnTable, wide_drive);
    pub const FN_TXS_RESERVE: usize = offset_of!(FnTable, txs_reserve);

    /// Size of one entry in the transactions vector: the raw `RtSignalKey` representation.
    pub const TX_SIZE: usize = size_of::<vogls_runtime::RtSignalKey>();

    /// Size of a `readmems` entry.
    pub const READMEM_ENTRY_SIZE: usize = size_of::<super::ClifReadMem>();
}

/// Return value of a compiled event/entry function.
///
/// * `0`: keep running (bail out to the driver loop).
/// * `1..=255`: exit the simulation with code `value - 1`.
#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct ReturnValue(std::ffi::c_int);

impl ReturnValue {
    pub const CONTINUE: Self = Self(0);
    pub const STOP: Self = Self(1);
    /// Exit with an error, which is stored in the cold context.
    pub const ERROR: Self = Self(2);

    fn should_exit(self) -> bool {
        self.0 > 0
    }

    fn is_ok(self) -> bool {
        self.0 <= 1
    }
}

/// The entry trampoline: pops one event off the active region and runs it (the
/// compiled code chains the rest itself via tail calls).
pub type EmptyActiveEventQueueFn = extern "C" fn(
    HeapPtr,
    NonNull<Schedule>,
    Time,
    Listening,
    LastActiveTime,
    NonNull<ColdContextT>,
) -> ReturnValue;

#[repr(C)]
pub struct BitsRefT {
    size: u32,
    mode: u8,
    ptr: NonNull<u64>,
}

#[repr(C)]
pub struct FnTable {
    fmt: extern "C" fn(NonNull<ColdContextT>, fmt_index: i64, *const BitsRefT),

    rtl_dist_uniform:
        extern "C" fn(seed: i32, start: i32, end: i32, world: NonNull<&mut dyn World>) -> u64,
    rtl_dist_normal:
        extern "C" fn(seed: i32, mean: i32, df: i32, world: NonNull<&mut dyn World>) -> u64,
    rtl_dist_exponential:
        extern "C" fn(seed: i32, mean: i32, world: NonNull<&mut dyn World>) -> u64,
    rtl_dist_poisson: extern "C" fn(seed: i32, mean: i32, world: NonNull<&mut dyn World>) -> u64,
    rtl_dist_chi_square: extern "C" fn(seed: i32, dof: i32, world: NonNull<&mut dyn World>) -> u64,
    rtl_dist_t: extern "C" fn(seed: i32, dof: i32, world: NonNull<&mut dyn World>) -> u64,
    rtl_dist_erlang:
        extern "C" fn(seed: i32, k_stage: i32, mean: i32, world: NonNull<&mut dyn World>) -> u64,

    /// Transcendental real ops, dispatched by [`real_code`] on the f64 bit
    /// patterns `a`/`b` (b unused for unary ops).
    real_op: extern "C" fn(u32, u64, u64) -> u64,

    /// Wide / cold binary ops, dispatched by [`WideCode`] on heap-layout word
    /// arrays. `(op, dst, lhs, rhs, dsize, ssize)`.
    wide_binop: extern "C" fn(u32, *mut u64, *const u64, *const u64, u32, u32),

    /// Partial write into a wide signal: (heap, base_word, src, dsize, offset, ssize, is_fv) -> changed.
    wide_drive: extern "C" fn(*mut u64, u32, *const u64, u32, u32, u32, u32) -> u64,

    pub set_time_format: extern "C" fn(cldctx: NonNull<ColdContextT>, idx: i64),

    pub test_plusargs: extern "C" fn(
        cldctx: NonNull<ColdContextT>,
        name: NonNull<u64>,
        size: i64,
        four_value: i64,
    ) -> i64,

    /// Deduplicate the transactions vector and make room for at least `additional` more pushes.
    txs_reserve: extern "C" fn(cldctx: NonNull<ColdContextT>, additional: u64),
}

/// Op codes for the [`real_op`] shim, shared with the lowering.
pub mod real_code {
    pub const POW: u32 = 0;
    pub const LN: u32 = 1;
    pub const LOG10: u32 = 2;
    pub const EXP: u32 = 3;
    pub const SIN: u32 = 4;
    pub const COS: u32 = 5;
    pub const TAN: u32 = 6;
    pub const ASIN: u32 = 7;
    pub const ACOS: u32 = 8;
    pub const ATAN: u32 = 9;
    pub const SINH: u32 = 10;
    pub const COSH: u32 = 11;
    pub const TANH: u32 = 12;
    pub const ASINH: u32 = 13;
    pub const ACOSH: u32 = 14;
    pub const ATANH: u32 = 15;
    pub const ATAN2: u32 = 16;
    pub const HYPOT: u32 = 17;
}

extern "C" fn real_op(op: u32, a: u64, b: u64) -> u64 {
    use real_code as c;
    let x = f64::from_bits(a);
    let y = f64::from_bits(b);
    let r = match op {
        c::POW => x.powf(y),
        c::LN => x.ln(),
        c::LOG10 => x.log10(),
        c::EXP => x.exp(),
        c::SIN => x.sin(),
        c::COS => x.cos(),
        c::TAN => x.tan(),
        c::ASIN => x.asin(),
        c::ACOS => x.acos(),
        c::ATAN => x.atan(),
        c::SINH => x.sinh(),
        c::COSH => x.cosh(),
        c::TANH => x.tanh(),
        c::ASINH => x.asinh(),
        c::ACOSH => x.acosh(),
        c::ATANH => x.atanh(),
        c::ATAN2 => x.atan2(y),
        c::HYPOT => x.hypot(y),
        _ => f64::NAN,
    };
    r.to_bits()
}

macro_rules! wide_code {
    ($($variant:ident),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(u8)]
        pub enum WideCode {
            $($variant,)+
        }

        impl WideCode {
            #[inline]
            pub const fn encode(self, is_fv: bool) -> u8 {
                (self as u8) * 2 + is_fv as u8
            }

            #[inline]
            pub const fn decode(op: u8) -> Option<(WideCode, bool)> {
                let code = match op >> 1 {
                    $(x if x == WideCode::$variant as u8 => WideCode::$variant,)+
                    _ => return None,
                };
                Some((code, (op & 1) != 0))
            }
        }
    };
}

wide_code! {
    Add,
    Sub,
    Mul,
    DivX,
    Div0,
    ModX,
    Mod0,
    Pow,
    Lsl,
    Lsr,
    Asr,
    Ule,
    Min,
    Max,
}

/// Wide (and cold narrow) binary ops, delegated to the `vogls-bits` word-slice
/// routines the bytecode interpreter also uses. Operands/dst are pointers to
/// heap-layout word arrays (two-value: `n` words; four-value: `n` special words
/// then `n` value words). For shifts, `rhs` points to a single word holding the
/// shift amount. `dsize`/`ssize` are the dst / operand bit widths.
extern "C" fn wide_binop(
    op: u32,
    dst: *mut u64,
    lhs: *const u64,
    rhs: *const u64,
    dsize: u32,
    ssize: u32,
) {
    use WideCode as W;
    use vogls_bits::arithmetic as a;
    use vogls_bits::comparison as cmp;
    use vogls_bits::shift as sh;

    let Some((operation, is_fv)) = WideCode::decode(op as u8) else {
        return;
    };
    let ds = VectorSize::new(dsize).unwrap();
    let ss = VectorSize::new(ssize).unwrap();
    let snw = (ssize as usize).div_ceil(64);
    let dnw = (dsize as usize).div_ceil(64);
    let sw = if is_fv { 2 * snw } else { snw };
    let dw = if is_fv { 2 * dnw } else { dnw };

    // SAFETY: the JIT passes valid stack-slot pointers sized per the layout above.
    unsafe {
        let d = std::slice::from_raw_parts_mut(dst, dw);
        let l = std::slice::from_raw_parts(lhs, sw);
        match operation {
            W::Add => {
                let r = std::slice::from_raw_parts(rhs, sw);
                if is_fv {
                    a::fv_addition(d, l, r, ds)
                } else {
                    a::tv_addition(d, l, r, ds)
                }
            }
            W::Sub => {
                let r = std::slice::from_raw_parts(rhs, sw);
                if is_fv {
                    a::fv_subtraction(d, l, r, ds)
                } else {
                    a::tv_subtraction(d, l, r, ds)
                }
            }
            W::Mul => {
                let r = std::slice::from_raw_parts(rhs, sw);
                if is_fv {
                    a::fv_multiplication(d, l, r, ds)
                } else {
                    a::tv_multiplication(d, l, r, ds)
                }
            }
            W::DivX => {
                let dw = dnw * 2;
                let d = std::slice::from_raw_parts_mut(dst, dw);
                let r = std::slice::from_raw_parts(rhs, sw);
                let mut m = vec![0u64; dw];
                if is_fv {
                    a::fv_division_x(d, &mut m, l, r, ds)
                } else {
                    a::tv_division_x(d, &mut m, l, r, ds)
                }
            }
            W::Div0 => {
                let r = std::slice::from_raw_parts(rhs, sw);
                let mut m = vec![0u64; dw];
                if is_fv {
                    a::fv_division(d, &mut m, l, r, ds)
                } else {
                    a::tv_division(d, &mut m, l, r, ds)
                }
            }
            W::ModX => {
                let dw = dnw * 2;
                let d = std::slice::from_raw_parts_mut(dst, dw);
                let r = std::slice::from_raw_parts(rhs, sw);
                let mut q = vec![0u64; dw];
                if is_fv {
                    a::fv_division_x(&mut q, d, l, r, ds)
                } else {
                    a::tv_division_x(&mut q, d, l, r, ds)
                }
            }
            W::Mod0 => {
                let r = std::slice::from_raw_parts(rhs, sw);
                let mut q = vec![0u64; dw];
                if is_fv {
                    a::fv_division(&mut q, d, l, r, ds)
                } else {
                    a::tv_division(&mut q, d, l, r, ds)
                }
            }
            W::Pow => {
                let r = std::slice::from_raw_parts(rhs, sw);
                if is_fv {
                    a::fv_power(d, l, r, ds)
                } else {
                    a::tv_power(d, l, r, ds)
                }
            }
            // For shifts, rhs points to `[amt_known, amt_val]`; an unknown
            // (four-value) amount yields an all-x result.
            W::Lsl | W::Lsr | W::Asr => {
                if is_fv && *rhs == 0 {
                    d.fill(0);
                } else {
                    let amt = *rhs.add(1) as u32;
                    match operation {
                        W::Lsl if is_fv => sh::fv_l_logical_shift_left(d, l, amt, ds),
                        W::Lsl => sh::tv_l_logical_shift_left(d, l, amt, ds),
                        W::Lsr if is_fv => sh::fv_l_logical_shift_right(d, l, amt, ds),
                        W::Lsr => sh::tv_l_logical_shift_right(d, l, amt, ds),
                        _ if is_fv => sh::fv_l_arithmetic_shift_right(d, l, amt, ds),
                        _ => sh::tv_l_arithmetic_shift_right(d, l, amt, ds),
                    }
                }
            }
            W::Ule => {
                let r = std::slice::from_raw_parts(rhs, sw);
                if is_fv {
                    let res = cmp::fv_l_unsigned_leq(l, r, ss);
                    d[0] = res.spc() as u64;
                    d[1] = res.val() as u64;
                } else {
                    d[0] = cmp::tv_gtu64_unsigned_leq(l, r, ss) as u64;
                }
            }
            W::Min | W::Max => {
                let r = std::slice::from_raw_parts(rhs, sw);
                let is_max = operation == W::Max;
                if is_fv {
                    if a::fv_contains_special(l, ss) || a::fv_contains_special(r, ss) {
                        d.fill(0);
                    } else {
                        let l_le_r = cmp::tv_gtu64_unsigned_leq(&l[snw..], &r[snw..], ss);
                        let pick_l = if is_max { !l_le_r } else { l_le_r };
                        d.copy_from_slice(if pick_l { l } else { r });
                    }
                } else {
                    let l_le_r = cmp::tv_gtu64_unsigned_leq(l, r, ss);
                    let pick_l = if is_max { !l_le_r } else { l_le_r };
                    d.copy_from_slice(if pick_l { l } else { r });
                }
            }
        }
    }
}

/// Partial write of a (>64) signal: insert `src` (`ssize` bits) at bit `offset`
/// into the signal stored at `heap[base_word..]` (`dsize` bits). Four-value
/// signals set the special and value planes separately. Returns whether the
/// stored value changed (for the poke decision).
extern "C" fn wide_drive(
    heap: *mut u64,
    base_word: u32,
    src: *const u64,
    dsize: u32,
    offset: u32,
    ssize: u32,
    is_fv: u32,
) -> u64 {
    use vogls_bits::set_subslice::tv_l_set;
    let ds = VectorSize::new(dsize).unwrap();
    let ss = VectorSize::new(ssize).unwrap();
    let dnw = (dsize as usize).div_ceil(64);
    let snw = (ssize as usize).div_ceil(64);
    // SAFETY: the JIT passes a valid heap pointer and word-sized src slot.
    // `tv_l_set` returns whether it changed anything (only touches affected
    // words — cheap even for large memory signals).
    unsafe {
        let base = heap.add(base_word as usize);
        if is_fv != 0 {
            let spc_dst = std::slice::from_raw_parts_mut(base, dnw);
            let spc_src = std::slice::from_raw_parts(src, snw);
            let c1 = tv_l_set(spc_dst, spc_src, ds, offset, ss);
            let val_dst = std::slice::from_raw_parts_mut(base.add(dnw), dnw);
            let val_src = std::slice::from_raw_parts(src.add(snw), snw);
            let c2 = tv_l_set(val_dst, val_src, ds, offset, ss);
            u64::from(c1 || c2)
        } else {
            let dst = std::slice::from_raw_parts_mut(base, dnw);
            let s = std::slice::from_raw_parts(src, snw);
            u64::from(tv_l_set(dst, s, ds, offset, ss))
        }
    }
}

extern "C" fn set_time_format(mut cldctx: NonNull<ColdContextT>, idx: i64) {
    let cldctx = unsafe { cldctx.as_mut() };
    let fmt = cldctx.time_fmts[idx as usize].clone();
    cldctx.time_format = fmt;
}

/// `$test$plusargs`: `name` points to the name's words in heap layout (`[spc.., val..]` for a
/// four-value name), as spilled by `value_words_ptr`.
extern "C" fn test_plusargs(
    cldctx: NonNull<ColdContextT>,
    name: NonNull<u64>,
    size: i64,
    four_value: i64,
) -> i64 {
    let cldctx = unsafe { cldctx.as_ref() };
    let size = VectorSize::new(size as u32).unwrap();
    let mode = if four_value != 0 {
        Mode::FourValue
    } else {
        Mode::TwoValue
    };
    let nwords = mode.mul_nwords(size.get().div_ceil(64) as usize);
    let words = unsafe { std::slice::from_raw_parts(name.as_ptr(), nwords) };
    let name = BitsRef::from_borrowed_slice(mode, size, words);
    i64::from(vogls_runtime::plusargs::test_plusargs(
        cldctx.world.plusargs(),
        name,
    ))
}

/// Cold path of the transaction pushes: called when the JIT-ed code cannot prove that `txs` has
/// room for the pushes it is about to do unchecked.
extern "C" fn txs_reserve(mut cldctx: NonNull<ColdContextT>, additional: u64) {
    let cldctx = unsafe { cldctx.as_mut() };
    let mut txs = Transactions::from_inner(
        std::mem::take(&mut cldctx.txs).into(),
        cldctx.txs_checkpoint,
        std::mem::take(&mut cldctx.txs_seen),
    );
    txs.flush();
    txs.reserve(additional as usize);

    let (txs, txs_checkpoint, txs_seen) = txs.into_inner();
    cldctx.txs = txs.into();
    cldctx.txs_checkpoint = txs_checkpoint;
    cldctx.txs_seen = txs_seen;
}

impl FnTable {
    fn new() -> Self {
        Self {
            fmt,
            rtl_dist_uniform: random_shims::rtl_dist_uniform,
            rtl_dist_normal: random_shims::rtl_dist_normal,
            rtl_dist_exponential: random_shims::rtl_dist_exponential,
            rtl_dist_poisson: random_shims::rtl_dist_poisson,
            rtl_dist_chi_square: random_shims::rtl_dist_chi_square,
            rtl_dist_t: random_shims::rtl_dist_t,
            rtl_dist_erlang: random_shims::rtl_dist_erlang,
            real_op,
            wide_binop,
            wide_drive,
            set_time_format,
            test_plusargs,
            txs_reserve,
        }
    }
}

#[repr(C)]
pub struct ColdContextT<'a> {
    pub fn_table: FnTable,

    time_format: TimeFormat,
    time_resolution: TimeResolution,

    fmt_strs: *const DynFormatString,

    txs: FfiVec<RtSignalKey>,
    /// The committed transactions.
    txs_checkpoint: usize,
    /// Number of pushes to reserve room.
    txs_pending: u64,
    /// The signals in the committed transactions. Only touched by Rust.
    txs_seen: Bitset,

    heap_len: usize,
    readmems: *const ClifReadMem,
    /// Returns 0 on success, or stores the error in the cold context and returns 1.
    readmem: ReadMemFn,
    /// The watchers of the design, for the writes that poke a signal at runtime.
    watchers: *const ClifWatchers,
    /// Number of words in `listening`.
    listening_len: usize,
    /// Number of entries in `last_active_time`.
    last_active_time_len: usize,
    time_fmts: &'a [TimeFormat],

    pub heap_wide_ptr: *mut u64,

    stats: RuntimeStatistics,

    // Scratch slots for grow region / schedule. `pending_region` is the
    // `WaitRegion` region number (1-based, as in the IR) whose vector the event
    // goes onto, which is what lets one shared helper serve every region rather
    // than one helper per region.
    pending_event: EventT,
    pending_time: Time,
    pending_region: u64,

    // @TODO: This can be turned into some FFI stable fat pointer type. Until that time, just wrap
    // it in a pointer.
    #[expect(clippy::redundant_allocation)]
    world: Box<&'a mut dyn World>,

    /// The error that ended the simulation.
    error: Option<RuntimeError>,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct EventT(*const c_void);

unsafe impl Sync for EventT {}
unsafe impl Send for EventT {}

impl EventT {
    /// Wrap a finalized JIT function pointer as a schedulable event.
    pub fn from_ptr(ptr: *const u8) -> Self {
        Self(ptr.cast())
    }
}

pub struct ClifDesignState {
    schedule: Schedule,
    listening: Vec<u64>,
    pub txs: Transactions,
    pub runtime: RuntimeState,
    pub plugins: Vec<RuntimePluginState>,
}

impl Clone for ClifDesignState {
    fn clone(&self) -> Self {
        Self {
            schedule: self.schedule.clone(),
            listening: self.listening.clone(),
            txs: self.txs.clone(),
            runtime: self.runtime.clone(),
            plugins: self.plugins.iter().map(|p| p.as_ref().clone()).collect(),
        }
    }
}

struct JITCode(SyncWrapper<ManuallyDrop<JITModule>>);

impl JITCode {
    pub fn new(module: JITModule) -> Self {
        Self(SyncWrapper::new(ManuallyDrop::new(module)))
    }
}

impl Drop for JITCode {
    fn drop(&mut self) {
        let module = self.0.get_mut();

        // SAFETY: Only called once. Namely, in this drop.
        let module = unsafe { ManuallyDrop::take(module) };

        // SAFETY:
        // This is only safe if no-one is still called into or has references into the JIT-ed
        // pages. We enforce this by never giving out references to the and only allowing people to
        // call into the code with a `&ClifDesign` which ensures no `&mut ClifDesign` is live.
        //
        // There are no `Clone`s on JITCode and this is the exclusive owner of / view into the
        // data. After this drop, no references to the JIT-ed code exist anymore.
        unsafe { module.free_memory() };
    }
}

pub struct ClifWatchers {
    offsets: Vec<u32>,
    entries: Vec<(u32, EventT)>,
    /// The condition of each entry.
    conditions: Vec<PokeCondition>,
    /// The last update time index of each runtime signal, if it has one.
    lupdt_indexes: Vec<Option<u64>>,
}

impl ClifWatchers {
    pub fn new(
        offsets: Vec<u32>,
        entries: Vec<(u32, EventT)>,
        conditions: Vec<PokeCondition>,
        lupdt_indexes: Vec<Option<u64>>,
    ) -> Self {
        debug_assert!(!offsets.is_empty());
        debug_assert_eq!(offsets[offsets.len() - 1] as usize, entries.len());
        debug_assert_eq!(entries.len(), conditions.len());
        Self {
            offsets,
            entries,
            conditions,
            lupdt_indexes,
        }
    }

    /// Wakes the watches of `signal` that a write from outside of the generated code triggered.
    ///
    /// `poke` holds the written slice from before the write; `heap` holds it after.
    #[expect(clippy::too_many_arguments)]
    fn poke(
        &self,
        signal: RtSignalKey,
        poke: &SignalPoke,
        heap: &[u64],
        schedule: &mut Schedule,
        listening: &mut [u64],
        last_active_time: &mut [u64],
        time: Time,
        txs: &mut Transactions,
    ) {
        let start = self.offsets[signal.as_usize()] as usize;
        let end = self.offsets[signal.as_usize() + 1] as usize;
        let entries = &self.entries[start..end];
        let changed = poke.after(heap, self.conditions[start..end].iter().copied(), |i| {
            let (offset, target) = entries[i];
            let word = offset as usize / 64;
            let bit = 1u64 << (offset % 64);
            if listening[word] & bit != 0 {
                listening[word] ^= bit;
                schedule.push_active(target);
            }
        });
        if !changed {
            return;
        }
        if let Some(index) = self.lupdt_indexes[signal.as_usize()] {
            last_active_time[index as usize] = time;
        }
        txs.push(signal);
    }
}

/// A `$readmem` of the design.
pub struct ClifReadMem {
    pub heap_ref: HeapRef,
    pub signal: RtSignalKey,
    pub inner: ReadMem,
}

type ReadMemFn = extern "C" fn(
    heap: *mut u64,
    heap_len: usize,
    mode: u8,
    entry: NonNull<ClifReadMem>,
    cldctx: NonNull<ColdContextT>,
    schedule: NonNull<Schedule>,
    listening: Listening,
    last_active_time: LastActiveTime,
    time: Time,
) -> u8;

/// The compiled design: owns the JIT module (keeping code pages mapped) plus the
/// resolved entry / process / drive function pointers.
pub struct ClifDesign {
    // Kept alive to keep the JIT-ed pages alive.
    #[expect(dead_code)]
    module: JITCode,
    entry: EmptyActiveEventQueueFn,
    /// One process entry-point per process, in process order (the `PROCS` array
    /// equivalent).
    procs: Vec<EventT>,
    /// Per-signal listener wake sets, consulted by [`Self::poke_signal`].
    watchers: ClifWatchers,
    dyn_fmt_strs: Vec<DynFormatString>,
    read_mems: Vec<ClifReadMem>,
    time_fmts: Vec<TimeFormat>,
    time_resolution: TimeResolution,
    heap_wide_ptr: u64,
    num_regions: u8,
    /// Standing processes: armed at startup but not seeded into the active
    /// region (their body must not run at t=0).
    standing_procs: vogls_utils::VgHashSet<usize>,
    /// Listener offsets to pre-arm at startup for the standing processes.
    standing_arm_offsets: Vec<u32>,
}

impl ClifDesign {
    /// Assemble a design from a finalized JIT module and its resolved pointers.
    #[expect(clippy::too_many_arguments)]
    pub fn from_parts(
        module: JITModule,
        entry: EmptyActiveEventQueueFn,
        procs: Vec<EventT>,
        watchers: ClifWatchers,
        dyn_fmt_strs: Vec<DynFormatString>,
        read_mems: Vec<ClifReadMem>,
        time_fmts: Vec<TimeFormat>,
        time_resolution: TimeResolution,
        heap_wide_ptr: u64,
        num_regions: u8,
        standing_procs: vogls_utils::VgHashSet<usize>,
        standing_arm_offsets: Vec<u32>,
    ) -> Self {
        Self {
            module: JITCode::new(module),
            entry,
            procs,
            watchers,
            dyn_fmt_strs,
            heap_wide_ptr,
            read_mems,
            time_fmts,
            time_resolution,
            num_regions,
            standing_procs,
            standing_arm_offsets,
        }
    }

    pub fn new_state(
        &self,
        num_signals: usize,
        num_listening: usize,
        runtime: RuntimeState,
        gl: &GlobalContext,
    ) -> ClifDesignState {
        let mut schedule = Schedule::new(gl.processes.len(), self.num_regions as usize);
        schedule.extend_active(
            (0..gl.processes.len())
                .filter(|i| !self.standing_procs.contains(i))
                .map(|i| self.procs[i]),
        );

        // Standing processes are not seeded above; instead pre-arm their
        // listeners so their body runs only when a watched signal is poked.
        let mut listening = vec![0u64; num_listening.div_ceil(64)];
        for &off in &self.standing_arm_offsets {
            listening[off as usize / 64] |= 1u64 << (off % 64);
        }

        ClifDesignState {
            schedule,
            listening,
            txs: Transactions::new(num_signals),
            runtime,
            plugins: Vec::new(),
        }
    }

    pub fn run(
        &self,
        state: &mut ClifDesignState,
        world: &mut dyn World,
        max_time: u64,
    ) -> Result<(), RuntimeError> {
        // The generated code bakes the active ring's mask in and never checks for overflow, so
        // the ring must have exactly the capacity it was compiled for. This leads to UB if
        // violated.
        assert_eq!(
            state.schedule.active.capacity(),
            Schedule::active_capacity(self.procs.len()),
            "active ring must be sized for the {} processes it was compiled for",
            self.procs.len(),
        );

        let empty_active_event_queue_fn = self.entry;
        let heap_wide_ptr = unsafe {
            state
                .runtime
                .heap
                .0
                .as_mut_ptr()
                .add(self.heap_wide_ptr as usize)
        };
        let (txs, txs_checkpoint, txs_seen) = std::mem::take(&mut state.txs).into_inner();
        let txs = txs.into();
        let mut cldctx = ColdContextT {
            fn_table: FnTable::new(),
            fmt_strs: self.dyn_fmt_strs.as_ptr(),
            txs,
            txs_checkpoint,
            txs_pending: 0,
            txs_seen,
            time_format: state.runtime.time_format.clone(),
            time_resolution: self.time_resolution,
            heap_len: state.runtime.heap.0.len(),
            readmems: self.read_mems.as_ptr(),
            time_fmts: &self.time_fmts,
            heap_wide_ptr,
            readmem: read_mem,
            watchers: &self.watchers,
            listening_len: state.listening.len(),
            last_active_time_len: state.runtime.last_active_time.len(),
            stats: state.runtime.stats,
            pending_event: EventT::from_ptr(std::ptr::null()),
            pending_time: 0,
            pending_region: 0,
            world: Box::new(world),
            error: None,
        };
        let return_value = loop {
            let return_value = empty_active_event_queue_fn(
                NonNull::new(state.runtime.heap.0.as_mut_ptr()),
                NonNull::from(&mut state.schedule),
                state.runtime.time,
                NonNull::new(state.listening.as_mut_ptr()),
                NonNull::new(state.runtime.last_active_time.as_mut_ptr()),
                NonNull::from(&mut cldctx),
            );

            if return_value.should_exit() {
                break return_value;
            }
            if cldctx.error.is_some() {
                break ReturnValue::ERROR;
            }

            let plugins = &mut state.plugins;
            let runtime = &mut state.runtime;
            let txs = &mut cldctx.txs;
            let txs_checkpoint = &mut cldctx.txs_checkpoint;
            let txs_seen = &mut cldctx.txs_seen;
            let advance = state.schedule.advance(runtime.time, max_time, || {
                if !plugins.is_empty() {
                    let mut txs_vec = Transactions::from_inner(
                        std::mem::take(txs).into(),
                        *txs_checkpoint,
                        std::mem::take(txs_seen),
                    );
                    let txs_slice = txs_vec.flush_as_slice();
                    for plugin in plugins.iter_mut() {
                        plugin.timestep(runtime, txs_slice);
                    }
                    txs_vec.clear();
                    let (txs_inner, checkpoint, seen) = txs_vec.into_inner();
                    *txs = txs_inner.into();
                    *txs_checkpoint = checkpoint;
                    *txs_seen = seen;
                }
            });

            match advance {
                Advance::Region => {}
                Advance::Timestep(time) => {
                    state.runtime.time = time;
                    if state.schedule.active.is_empty() {
                        break ReturnValue::CONTINUE;
                    }
                }
                Advance::Done => break ReturnValue::CONTINUE,
                Advance::MaxTime => {
                    state.runtime.time = max_time;
                    break ReturnValue::CONTINUE;
                }
                Advance::TimeOverflow => {
                    cldctx.error = Some(RuntimeError::TimeOverflow);
                    break ReturnValue::ERROR;
                }
            }
        };

        state.runtime.time_format = cldctx.time_format;
        state.runtime.stats = cldctx.stats;
        state.txs =
            Transactions::from_inner(cldctx.txs.into(), cldctx.txs_checkpoint, cldctx.txs_seen);
        let error = cldctx.error;
        let txs = state.txs.flush_as_slice();
        for plugin in state.plugins.iter_mut() {
            plugin.finish(&mut state.runtime, txs);
        }
        state.txs.clear();
        if return_value.should_exit() {
            if return_value.is_ok() {
                writeln!(world.stdout(), "[FINISH]")?;
                return Ok(());
            } else {
                // A failed assertion is the only error that is not stored.
                return Err(error.unwrap_or(RuntimeError::AssertionFailed));
            }
        }
        Ok(())
    }

    /// Wakes the watches of `signal` that a write from outside of the design triggered.
    ///
    /// `poke` holds the written slice from before the write; the heap holds it after.
    pub fn poke_signal(&self, state: &mut ClifDesignState, signal: RtSignalKey, poke: &SignalPoke) {
        self.watchers.poke(
            signal,
            poke,
            &state.runtime.heap.0,
            &mut state.schedule,
            &mut state.listening,
            &mut state.runtime.last_active_time,
            state.runtime.time,
            &mut state.txs,
        );
    }
}

extern "C" fn read_mem(
    heap: *mut u64,
    heap_len: usize,
    mode: u8,
    entry: NonNull<ClifReadMem>,
    mut cldctx: NonNull<ColdContextT>,
    mut schedule: NonNull<Schedule>,
    listening: Listening,
    last_active_time: LastActiveTime,
    time: Time,
) -> u8 {
    let ClifReadMem {
        heap_ref,
        signal,
        inner: read_mem,
    } = unsafe { entry.as_ref() };
    let cldctx = unsafe { cldctx.as_mut() };
    let heap = unsafe { std::slice::from_raw_parts_mut(heap, heap_len) };
    let mode = if mode == 0 {
        Mode::TwoValue
    } else {
        Mode::FourValue
    };

    let poke = SignalPoke::before(
        heap,
        *heap_ref,
        mode,
        vogls_runtime::readmem::written_slice(read_mem),
    );
    if let Err(err) =
        vogls_runtime::readmem::read_mem(*cldctx.world, heap, *heap_ref, mode, read_mem)
    {
        cldctx.error = Some(err);
        return 1;
    }

    // SAFETY: The generated code passes the pointers of the running state, whose lengths the
    // cold context recorded when the run started.
    let raw_slice = |ptr: Option<NonNull<u64>>, len: usize| match ptr {
        Some(ptr) => unsafe { std::slice::from_raw_parts_mut(ptr.as_ptr(), len) },
        None => &mut [],
    };
    let listening = raw_slice(listening, cldctx.listening_len);
    let last_active_time = raw_slice(last_active_time, cldctx.last_active_time_len);
    let schedule = unsafe { schedule.as_mut() };
    let watchers = unsafe { &*cldctx.watchers };

    let mut txs = Transactions::from_inner(
        std::mem::take(&mut cldctx.txs).into(),
        cldctx.txs_checkpoint,
        std::mem::take(&mut cldctx.txs_seen),
    );
    // The calling TR reserved room for its own pushes on entry and does them unchecked: keep that
    // room free.
    txs.reserve(txs.spare_capacity() + 1);
    watchers.poke(
        *signal,
        &poke,
        heap,
        schedule,
        listening,
        last_active_time,
        time,
        &mut txs,
    );
    let (txs, txs_checkpoint, txs_seen) = txs.into_inner();
    cldctx.txs = txs.into();
    cldctx.txs_checkpoint = txs_checkpoint;
    cldctx.txs_seen = txs_seen;
    0
}

extern "C" fn fmt(mut cldctx: NonNull<ColdContextT>, fmt_index: i64, bits: *const BitsRefT) {
    let cldctx = unsafe { cldctx.as_mut() };
    let dyn_fmt = unsafe { cldctx.fmt_strs.add(fmt_index as usize).as_ref() }.unwrap();
    let args = (0..dyn_fmt.arguments().len()).map(|i| {
        let ref_t = unsafe { bits.add(i).as_ref() }.unwrap();
        let size = VectorSize::new(ref_t.size).unwrap();
        if ref_t.mode == 0 && size.get() <= 64 {
            Bits::from_u64(size, *unsafe { ref_t.ptr.as_ref() })
        } else if ref_t.mode == 1 && size.get() <= 32 {
            Bits::from_four_value_u64(
                size,
                *unsafe { ref_t.ptr.as_ref() } as u32,
                (*unsafe { ref_t.ptr.as_ref() } >> size.get()) as u32,
            )
        } else if ref_t.mode == 1 {
            Bits::from_boxed_slice(
                Mode::FourValue,
                size,
                (0..2 * size.get().div_ceil(64))
                    .map(|j| *unsafe { ref_t.ptr.add(j as usize).as_ref() })
                    .collect(),
            )
        } else {
            Bits::from_boxed_slice(
                Mode::TwoValue,
                size,
                (0..size.get().div_ceil(64))
                    .map(|j| *unsafe { ref_t.ptr.add(j as usize).as_ref() })
                    .collect(),
            )
        }
    });
    let mut buf = Vec::new();
    let result = dyn_fmt
        .write_to(&mut buf, args, &cldctx.time_format, cldctx.time_resolution)
        .and_then(|()| cldctx.world.stdout().write_all(&buf));
    if let Err(err) = result
        && cldctx.error.is_none()
    {
        cldctx.error = Some(err.into());
    }
}

mod random_shims {
    use std::ptr::NonNull;

    use vogls_world::World;

    fn combine_seed_result(seed: i32, result: i32) -> u64 {
        (u64::from(seed.cast_unsigned()) << 32) | u64::from(result.cast_unsigned())
    }

    pub extern "C" fn rtl_dist_uniform(
        mut seed: i32,
        start: i32,
        end: i32,
        _world: NonNull<&mut dyn World>,
    ) -> u64 {
        let result = vogls_runtime::random::rtl_dist_uniform(&mut seed, start, end);
        combine_seed_result(seed, result)
    }
    pub extern "C" fn rtl_dist_normal(
        mut seed: i32,
        mean: i32,
        df: i32,
        _world: NonNull<&mut dyn World>,
    ) -> u64 {
        let result = vogls_runtime::random::rtl_dist_normal(&mut seed, mean, df);
        combine_seed_result(seed, result)
    }
    pub extern "C" fn rtl_dist_exponential(
        mut seed: i32,
        mean: i32,
        mut world: NonNull<&mut dyn World>,
    ) -> u64 {
        let mut warning = None;
        let result = vogls_runtime::random::rtl_dist_exponential(&mut seed, mean, &mut warning);
        if let Some(warning) = warning {
            use std::io::Write;
            let world = unsafe { world.as_mut() };
            if let Ok(mut f) = world.runtime_warn() {
                _ = writeln!(f, "{}", warning.as_str());
            }
        }
        combine_seed_result(seed, result)
    }
    pub extern "C" fn rtl_dist_poisson(
        mut seed: i32,
        mean: i32,
        mut world: NonNull<&mut dyn World>,
    ) -> u64 {
        let mut warning = None;
        let result = vogls_runtime::random::rtl_dist_poisson(&mut seed, mean, &mut warning);
        if let Some(warning) = warning {
            use std::io::Write;
            let world = unsafe { world.as_mut() };
            if let Ok(mut f) = world.runtime_warn() {
                _ = writeln!(f, "{}", warning.as_str());
            }
        }
        combine_seed_result(seed, result)
    }
    pub extern "C" fn rtl_dist_chi_square(
        mut seed: i32,
        dof: i32,
        mut world: NonNull<&mut dyn World>,
    ) -> u64 {
        let mut warning = None;
        let result = vogls_runtime::random::rtl_dist_chi_square(&mut seed, dof, &mut warning);
        if let Some(warning) = warning {
            use std::io::Write;
            let world = unsafe { world.as_mut() };
            if let Ok(mut f) = world.runtime_warn() {
                _ = writeln!(f, "{}", warning.as_str());
            }
        }
        combine_seed_result(seed, result)
    }
    pub extern "C" fn rtl_dist_t(
        mut seed: i32,
        dof: i32,
        mut world: NonNull<&mut dyn World>,
    ) -> u64 {
        let mut warning = None;
        let result = vogls_runtime::random::rtl_dist_t(&mut seed, dof, &mut warning);
        if let Some(warning) = warning {
            use std::io::Write;
            let world = unsafe { world.as_mut() };
            _ = writeln!(world.stderr(), "WARNING: {}", warning.as_str());
        }
        combine_seed_result(seed, result)
    }
    pub extern "C" fn rtl_dist_erlang(
        mut seed: i32,
        k_stage: i32,
        mean: i32,
        mut world: NonNull<&mut dyn World>,
    ) -> u64 {
        let mut warning = None;
        let result = vogls_runtime::random::rtl_dist_erlang(&mut seed, k_stage, mean, &mut warning);
        if let Some(warning) = warning {
            use std::io::Write;
            let world = unsafe { world.as_mut() };
            if let Ok(mut f) = world.runtime_warn() {
                _ = writeln!(f, "{}", warning.as_str());
            }
        }
        combine_seed_result(seed, result)
    }
}
