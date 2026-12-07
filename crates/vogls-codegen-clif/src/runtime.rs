use std::ffi::c_void;
use std::io::Write as _;
use std::mem::ManuallyDrop;
use std::ptr::NonNull;

use crate::ffi::FfiVec;
use cranelift_jit::JITModule;
use vogls_codegen::HeapRef;
use vogls_ir::dyn_format_string::DynFormatString;
use vogls_ir::time::{TimeFormat, TimeResolution};
use vogls_ir::{Bits, GlobalContext, Mode, ReadMem, VectorSize};
use vogls_runtime::plugins::RuntimePluginState;
use vogls_runtime::transactions::Transactions;
use vogls_runtime::{RtSignalKey, RuntimeError, RuntimeState};
use vogls_utils::SyncWrapper;
use vogls_world::World;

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
    use super::{ColdContextT, EventT, FnTable, ScheduleT, TimedEventT};
    use std::mem::{offset_of, size_of};

    /// Pointer / word size in bytes on the target (JIT == host == 64-bit here).
    pub const WORD: usize = size_of::<usize>();

    pub const EVENT_SIZE: usize = size_of::<EventT>();
    pub const TIMED_EVENT_SIZE: usize = size_of::<TimedEventT>();
    pub const TIMED_EVENT_EVENT: usize = offset_of!(TimedEventT, event);
    pub const TIMED_EVENT_TIME: usize = offset_of!(TimedEventT, time);

    pub const SCHED_ACTIVE: usize = offset_of!(ScheduleT, active_region);
    pub const SCHED_REGIONS: usize = offset_of!(ScheduleT, regions);
    pub const SCHED_FUTURE: usize = offset_of!(ScheduleT, future);
    pub const SCHED_NEXT_TIME: usize = offset_of!(ScheduleT, next_time);

    pub const CTX_FN_TABLE: usize = offset_of!(ColdContextT, fn_table);
    pub const CTX_FMT_STRS: usize = offset_of!(ColdContextT, fmt_strs);
    pub const CTX_TXS: usize = offset_of!(ColdContextT, txs);
    pub const CTX_PENDING_TXS: usize = offset_of!(ColdContextT, txs_pending);
    pub const CTX_HEAP_LEN: usize = offset_of!(ColdContextT, heap_len);
    pub const CTX_READMEMS: usize = offset_of!(ColdContextT, readmems);
    pub const CTX_READMEM: usize = offset_of!(ColdContextT, readmem);
    pub const CTX_ICOUNT: usize = offset_of!(ColdContextT, icount);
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
    pub const FN_WIDE_SLICE: usize = offset_of!(FnTable, wide_slice);
    pub const FN_TXS_RESERVE: usize = offset_of!(FnTable, txs_reserve);

    /// Size of one entry in the transactions vector: the raw `RtSignalKey` representation.
    pub const TX_SIZE: usize = size_of::<vogls_runtime::RtSignalKey>();

    /// Size of a `readmems` entry: `(HeapRef, ReadMem)`.
    pub const READMEM_ENTRY_SIZE: usize = size_of::<(super::HeapRef, vogls_ir::ReadMem)>();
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
    NonNull<ScheduleT>,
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

    /// Extract dsize bits at offset from a wide source: (dst, src, offset, dsize, ssize, src_is_fv, fill_with_x).
    wide_slice: extern "C" fn(*mut u64, *const u64, u32, u32, u32, u32, u32, u32, u32),

    pub set_time_format: extern "C" fn(cldctx: NonNull<ColdContextT>, idx: i64),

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

/// Extract `dsize` bits at bit `offset` from a (wide) source into `dst`.
/// `src_is_fv` selects the four-value vs two-value source layout; `fill_with_x`
/// (used by Slice) makes out-of-range bits x and forces a four-value dst. Source bits
/// outside the inclusive range `lower..=upper` are out-of-range and never read.
#[allow(clippy::too_many_arguments)]
extern "C" fn wide_slice(
    dst: *mut u64,
    src: *const u64,
    offset: u32,
    dsize: u32,
    ssize: u32,
    src_is_fv: u32,
    fill_with_x: u32,
    lower: u32,
    upper: u32,
) {
    use vogls_bits::slice::{fv_ll_slice, ll_slice_bounded, tv_ll_slice};
    let ds = VectorSize::new(dsize).unwrap();
    let ss = VectorSize::new(ssize).unwrap();
    let snw = (ssize as usize).div_ceil(64);
    let dnw = (dsize as usize).div_ceil(64);
    let src_is_fv = src_is_fv != 0;
    let fill_x = fill_with_x != 0;
    let src_words = if src_is_fv { 2 * snw } else { snw };
    let dst_words = if src_is_fv || fill_x { 2 * dnw } else { dnw };
    // SAFETY: the JIT passes word-sized dst/src pointers per the layout above.
    unsafe {
        let d = std::slice::from_raw_parts_mut(dst, dst_words);
        let s = std::slice::from_raw_parts(src, src_words);
        // The offset is a signed 32-bit integer. A slice that starts before the source is
        // bounded by it.
        let signed_offset = offset as i32;
        if lower != 0 || upper != u32::MAX || signed_offset < 0 {
            ll_slice_bounded(d, s, signed_offset, ds, ss, src_is_fv, fill_x, lower, upper);
        } else if src_is_fv {
            fv_ll_slice(d, s, offset, ds, ss, fill_x);
        } else {
            tv_ll_slice(d, s, offset, ds, ss, fill_x);
        }
    }
}

extern "C" fn set_time_format(mut cldctx: NonNull<ColdContextT>, idx: i64) {
    let cldctx = unsafe { cldctx.as_mut() };
    let fmt = cldctx.time_fmts[idx as usize].clone();
    cldctx.time_format = fmt;
}

/// Cold path of the transaction pushes: called when the JIT-ed code cannot prove that `txs` has
/// room for the pushes it is about to do unchecked.
extern "C" fn txs_reserve(mut cldctx: NonNull<ColdContextT>, additional: u64) {
    let cldctx = unsafe { cldctx.as_mut() };
    let mut txs = Transactions::from_inner(
        std::mem::take(&mut cldctx.txs).into(),
        cldctx.txs_checkpoint,
    );
    txs.flush();
    txs.reserve(additional as usize);

    let (txs, txs_checkpoint) = txs.into_inner();
    cldctx.txs = txs.into();
    cldctx.txs_checkpoint = txs_checkpoint;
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
            wide_slice,
            set_time_format,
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

    heap_len: usize,
    readmems: *const (HeapRef, ReadMem),
    /// Returns 0 on success, or stores the error in the cold context and returns 1.
    readmem: extern "C" fn(
        *mut u64,
        usize,
        u8,
        NonNull<(HeapRef, ReadMem)>,
        cldctx: NonNull<ColdContextT>,
    ) -> u8,
    time_fmts: &'a [TimeFormat],

    pub heap_wide_ptr: *mut u64,

    icount: u64,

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
#[derive(Debug, Clone)]
pub struct EventT(*const c_void);

unsafe impl Sync for EventT {}
unsafe impl Send for EventT {}

impl EventT {
    /// Wrap a finalized JIT function pointer as a schedulable event.
    pub fn from_ptr(ptr: *const u8) -> Self {
        Self(ptr.cast())
    }
}

#[repr(C)]
#[derive(Debug, Clone)]
pub struct TimedEventT {
    event: EventT,
    time: Time,
}

#[repr(C)]
pub struct ScheduleT {
    pub active_region: FfiVec<EventT>,
    pub regions: *mut FfiVec<EventT>,
    pub future: FfiVec<TimedEventT>,
    pub next_time: Time,
}

pub struct Schedule {
    active_region: Vec<EventT>,
    regions: Box<[Vec<EventT>]>,
    future: Vec<TimedEventT>,
    next_time: Time,
}

impl Clone for Schedule {
    fn clone(&self) -> Self {
        // We need to keep the same capacity as rely on the invariant that `active_region.len() >=
        // # Procs`.
        let mut active_region = Vec::with_capacity(self.active_region.capacity());
        active_region.extend_from_slice(&self.active_region);
        Self {
            active_region,
            regions: self.regions.clone(),
            future: self.future.clone(),
            next_time: self.next_time,
        }
    }
}

impl Schedule {
    fn with_t<T>(&mut self, mut f: impl FnMut(&mut ScheduleT) -> T) -> T {
        let active_region = std::mem::take(&mut self.active_region);
        let regions = std::mem::take(&mut self.regions);
        let future = std::mem::take(&mut self.future);

        let mut tregions = regions
            .into_iter()
            .map(|r| r.into())
            .collect::<Vec<FfiVec<EventT>>>();

        let mut t = ScheduleT {
            active_region: active_region.into(),
            regions: tregions.as_mut_ptr(),
            future: future.into(),
            next_time: self.next_time,
        };
        let result = f(&mut t);
        self.active_region = t.active_region.into();
        self.regions = tregions.into_iter().map(|r| r.into()).collect();
        self.future = t.future.into();
        self.next_time = t.next_time;
        result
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
}

impl ClifWatchers {
    pub fn new(offsets: Vec<u32>, entries: Vec<(u32, EventT)>) -> Self {
        debug_assert!(!offsets.is_empty());
        debug_assert_eq!(offsets[offsets.len() - 1] as usize, entries.len());
        Self { offsets, entries }
    }

    fn get(&self, signal: usize) -> &[(u32, EventT)] {
        let start = self.offsets[signal] as usize;
        let end = self.offsets[signal + 1] as usize;
        &self.entries[start..end]
    }
}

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
    read_mems: Vec<(HeapRef, ReadMem)>,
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
        read_mems: Vec<(HeapRef, ReadMem)>,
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
        num_listening: usize,
        num_regions: u8,
        runtime: RuntimeState,
        gl: &GlobalContext,
    ) -> ClifDesignState {
        // Reserve one active slot per process up front: a process occupies the
        // active region at most once at a time (its listener bit is cleared on
        // wake before re-arming), so `num_processes` is a hard upper bound and
        // the active region never needs to grow. The drain-based region advance
        // in `run` preserves this reserved buffer.
        let mut active_region = Vec::with_capacity(gl.processes.len() + 1);
        active_region.extend(
            (0..gl.processes.len())
                .filter(|i| !self.standing_procs.contains(i))
                .map(|i| self.procs[i].clone()),
        );
        let schedule = Schedule {
            active_region,
            regions: std::iter::repeat_n(Vec::new(), num_regions.into()).collect(),
            future: Vec::new(),
            next_time: u64::MAX,
        };
        // Standing processes are not seeded above; instead pre-arm their
        // listeners so their body runs only when a watched signal is poked.
        let mut listening = vec![0u64; num_listening.div_ceil(64)];
        for &off in &self.standing_arm_offsets {
            listening[off as usize / 64] |= 1u64 << (off % 64);
        }

        ClifDesignState {
            schedule,
            listening,
            txs: Transactions::new(),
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
        // The active regions is assumed to be preallocated. This leads to UB if violated.
        assert!(
            state.schedule.active_region.capacity() > self.procs.len(),
            "active region must be pre-sized to the process count: capacity {} < {} processes",
            state.schedule.active_region.capacity(),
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
        let (txs, txs_checkpoint) = std::mem::take(&mut state.txs).into_inner();
        let txs = txs.into();
        let mut cldctx = ColdContextT {
            fn_table: FnTable::new(),
            fmt_strs: self.dyn_fmt_strs.as_ptr(),
            txs,
            txs_checkpoint,
            txs_pending: 0,
            time_format: state.runtime.time_format.clone(),
            time_resolution: self.time_resolution,
            heap_len: state.runtime.heap.0.len(),
            readmems: self.read_mems.as_ptr(),
            time_fmts: &self.time_fmts,
            heap_wide_ptr,
            readmem: read_mem,
            icount: state.runtime.instruction_count,
            pending_event: EventT::from_ptr(std::ptr::null()),
            pending_time: 0,
            pending_region: 0,
            world: Box::new(world),
            error: None,
        };
        let return_value = state.schedule.with_t(|schedule| {
            'main_loop: loop {
                let return_value = empty_active_event_queue_fn(
                    NonNull::new(state.runtime.heap.0.as_mut_ptr()),
                    NonNull::new(schedule as *mut ScheduleT).unwrap(),
                    state.runtime.time,
                    NonNull::new(state.listening.as_mut_ptr()),
                    NonNull::new(state.runtime.last_active_time.as_mut_ptr()),
                    NonNull::new(&mut cldctx as *mut ColdContextT).unwrap(),
                );

                if return_value.should_exit() {
                    return return_value;
                }
                if cldctx.error.is_some() {
                    return ReturnValue::ERROR;
                }

                for i in 0..self.num_regions as usize {
                    let region = unsafe { schedule.regions.add(i).as_mut() }.unwrap();
                    if !region.is_empty() {
                        let active = &mut schedule.active_region;
                        debug_assert!(active.capacity() >= region.len());

                        // SAFETY: It is an invariant that each region contains at most #Procs
                        // events, and active preallocates that much capacity. Therefore, this is
                        // safe.
                        unsafe { active.extend_from_slice_unchecked(region.as_ref()) };
                        region.clear();
                        continue 'main_loop;
                    }
                }

                if !state.plugins.is_empty() {
                    let mut txs = Transactions::from_inner(
                        std::mem::take(&mut cldctx.txs).into(),
                        cldctx.txs_checkpoint,
                    );
                    let txss = txs.flush_as_slice();
                    for plugin in state.plugins.iter_mut() {
                        plugin.timestep(&mut state.runtime, txss);
                    }
                    txs.clear();
                    let (txs, txs_checkpoint) = txs.into_inner();
                    cldctx.txs = txs.into();
                    cldctx.txs_checkpoint = txs_checkpoint;
                }

                if schedule.future.is_empty() {
                    return ReturnValue::CONTINUE;
                }

                // Future events are scheduled at `time + delay` with a wrapping add, so an
                // overflowing delay shows up as an event before the current time. An event at
                // exactly `u64::MAX` is valid.
                if schedule.next_time < state.runtime.time {
                    cldctx.error = Some(RuntimeError::TimeOverflow);
                    return ReturnValue::ERROR;
                }

                if schedule.next_time > max_time {
                    state.runtime.time = max_time;
                    break ReturnValue::CONTINUE;
                }

                let mut active: Vec<_> = std::mem::take(&mut schedule.active_region).into();
                let mut future: Vec<_> = std::mem::take(&mut schedule.future).into();

                state.runtime.time = schedule.next_time;
                let mut next_time = Time::MAX;
                active.extend(
                    future
                        .extract_if(.., |te| {
                            let is_next_timestep = te.time == schedule.next_time;
                            if !is_next_timestep {
                                next_time = te.time.min(next_time);
                            }
                            is_next_timestep
                        })
                        .map(|te| te.event),
                );

                schedule.active_region = active.into();
                schedule.future = future.into();
                schedule.next_time = next_time;

                if schedule.active_region.is_empty() {
                    break ReturnValue::CONTINUE;
                }
            }
        });

        state.runtime.time_format = cldctx.time_format;
        state.runtime.instruction_count = cldctx.icount;
        state.txs = Transactions::from_inner(cldctx.txs.into(), cldctx.txs_checkpoint);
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

    pub fn poke_signal(&self, state: &mut ClifDesignState, signal: RtSignalKey) {
        for &(offset, ref target) in self.watchers.get(signal.as_usize()) {
            let word = offset as usize / 64;
            let bit = 1u64 << (offset % 64);
            if state.listening[word] & bit != 0 {
                state.listening[word] ^= bit;
                state.schedule.active_region.push(target.clone());
            }
        }
        state.txs.push(signal);
    }
}

extern "C" fn read_mem(
    heap: *mut u64,
    heap_len: usize,
    mode: u8,
    ptr: NonNull<(HeapRef, ReadMem)>,
    mut cldctx: NonNull<ColdContextT>,
) -> u8 {
    let (heap_ref, read_mem) = unsafe { ptr.as_ref() };
    let cldctx = unsafe { cldctx.as_mut() };
    let heap = unsafe { std::slice::from_raw_parts_mut(heap, heap_len) };
    let mode = if mode == 0 {
        Mode::TwoValue
    } else {
        Mode::FourValue
    };
    match vogls_runtime::readmem::read_mem(*cldctx.world, heap, *heap_ref, mode, read_mem) {
        Ok(()) => 0,
        Err(err) => {
            cldctx.error = Some(err);
            1
        }
    }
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
