//! The VPI objects and callbacks of a running simulation, and the hook slot through which the
//! exported `vpi_*` functions reach them.
//!
//! # The hook slot
//!
//! The `vpi_*` functions have no context parameter, so they can only reach the simulation through
//! a global. That global is a single thread-local slot, [`HOOK`]. A [`HookGuard`] fills it on
//! entry to a [`RuntimePlugin`] hook of [`VpiRuntime`] and empties it when the hook returns (or
//! unwinds). A `vpi_*` call outside of a hook finds the slot empty and fails with a VPI error.
//!
//! Inside a hook, the [`VpiRuntime`] and the simulation are only accessed through [`with_ctx`],
//! which borrows them for the duration of a closure. No borrow is held while a callback of the
//! VPI application runs, so that the callback can call back into the `vpi_*` functions.

use std::cell::Cell;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::ptr::NonNull;
use std::sync::Arc;

use vogls::bits::arithmetic::FvLogicValue;
use vogls::codegen::HeapRef;
use vogls::design::RtSignal;
use vogls::ir::{LogicMode, Region, SignalSlice};
use vogls::runtime::plugins::{
    DummyPlugin, PluginHooks, PluginView, RuntimePlugin, RuntimePluginState,
};
use vogls::utils::VgHashMap;
use vogls::{Bits, BitsFormatBase, RtSignalKey};

use crate::ffi::*;
use crate::load::VpiLibrary;
use crate::objects::{Obj, Objects};
use crate::tree::{NodeId, NodeKind, VpiTree};
use crate::value;

/// An entry of `vlog_startup_routines`. See [`crate::VpiPlugin::new`] for the requirements to call it.
pub type StartupRoutine = unsafe extern "C" fn();

#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VpiResult {
    Err = 0,
    Ok = 1,
}

/// How a signal is read and written at runtime.
pub(crate) struct SignalRt {
    /// The heap location and slice that the signal is read from, or its constant value.
    pub probe: Result<(HeapRef, LogicMode, Option<SignalSlice>), Bits>,
    pub probe_key: Option<RtSignalKey>,
    /// The signal that a write goes to, for a writable signal.
    pub drive: Option<RtSignal>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    /// The simulation has not started.
    Start,
    /// The start of a timestep, before its events run.
    Begin,
    /// The active queue has drained.
    Delta,
    /// The timestep settled: no writes are allowed.
    ReadOnly,
    /// The simulation ended.
    End,
}

/// The [`RuntimePlugin`] that runs a VPI application.
pub struct VpiRuntime {
    pub(crate) tree: Arc<VpiTree>,
    /// Indexed by node; `None` for nodes that are not signals.
    pub(crate) signals: Vec<Option<SignalRt>>,
    pub(crate) precision: i32,

    pub(crate) objects: Objects,
    node_handles: VgHashMap<NodeId, Handle>,
    pub(crate) range_handles: VgHashMap<(NodeId, bool), Handle>,

    pub(crate) start: Vec<Handle>,
    pub(crate) end: Vec<Handle>,
    pub(crate) next_time: Vec<Handle>,
    pub(crate) read_write: Vec<Handle>,
    pub(crate) read_only: Vec<Handle>,
    pub(crate) value_change: Vec<Handle>,
    /// The `cbAfterDelay` callbacks by the time that they fire at, without cancelled ones.
    pub(crate) timers: BTreeMap<u64, Vec<Handle>>,
    /// The wakes of all plugins that are still to come, see [`VpiRuntime::update_wake`].
    wakes: BTreeSet<u64>,

    /// The applications. The callbacks in `objects` point into these, so they stay loaded.
    libs: Arc<[VpiLibrary]>,
    pub(crate) phase: Phase,
    /// The Monitor region is the next one to run, unless there are more writes.
    before_monitor: bool,
    /// The application asked to end the simulation.
    pub(crate) finishing: bool,

    /// The command-line arguments that `vpi_get_vlog_info` reports.
    pub(crate) args: Args,
    /// The error of the last `vpi_*` call, for `vpi_chk_error`.
    pub(crate) last_error: Option<CString>,

    /// Holds the last string of `vpi_get_str`.
    pub(crate) str_buf: CString,
    /// Holds the last value of `vpi_get_value`.
    pub(crate) value_buf: ValueBuf,
    /// Hold the time and the value of the last `vpi_get_cb_info`.
    pub(crate) info_time: Option<s_vpi_time>,
    pub(crate) info_value: Option<s_vpi_value>,
}

// SAFETY: The raw pointers in a `VpiRuntime` are the handles and callback data of the VPI
// application, and the ones in `Args`, which point to memory that it owns and never changes. The
// runtime only passes them to the application from within its hooks, which take `&mut self`.
// Whether the application can be called from another thread than before is part of the contract of
// `VpiPlugin::new`.
unsafe impl Send for VpiRuntime {}
// SAFETY: A `&VpiRuntime` gives no access to the pointers.
unsafe impl Sync for VpiRuntime {}

/// The command-line arguments, as `vpi_get_vlog_info` reports them.
pub(crate) struct Args {
    _args: Vec<CString>,
    /// Points into `_args`, and ends with null.
    pub argv: Vec<CStrPtr>,
}

impl Args {
    fn new(args: Vec<String>) -> Self {
        let args: Vec<CString> = args
            .into_iter()
            .filter_map(|arg| CString::new(arg).ok())
            .collect();
        let mut argv: Vec<CStrPtr> = args.iter().map(|a| cstr_ptr(a)).collect();
        argv.push(None);
        Self { _args: args, argv }
    }
}

impl VpiRuntime {
    pub(crate) fn new(
        tree: Arc<VpiTree>,
        signals: Vec<Option<SignalRt>>,
        precision: i32,
        libs: Arc<[VpiLibrary]>,
        args: Vec<String>,
    ) -> Self {
        Self {
            tree,
            signals,
            precision,
            objects: Objects::default(),
            node_handles: VgHashMap::default(),
            range_handles: VgHashMap::default(),
            start: Vec::new(),
            end: Vec::new(),
            next_time: Vec::new(),
            read_write: Vec::new(),
            read_only: Vec::new(),
            value_change: Vec::new(),
            timers: BTreeMap::new(),
            wakes: BTreeSet::new(),
            libs,
            phase: Phase::Start,
            before_monitor: false,
            finishing: false,
            args: Args::new(args),
            last_error: None,
            str_buf: CString::default(),
            value_buf: ValueBuf::default(),
            info_time: None,
            info_value: None,
        }
    }

    pub(crate) fn node_handle(&mut self, node: NodeId) -> Handle {
        if let Some(&handle) = self.node_handles.get(&node) {
            return handle;
        }
        let handle = self.objects.insert(Obj::Node(node));
        self.node_handles.insert(node, handle);
        handle
    }

    /// Takes the timers that are due at `now`.
    ///
    /// Every timer has a timestep at its time, see [`VpiRuntime::update_wake`], so none are earlier.
    fn take_due_timers(&mut self, now: u64) -> Vec<Handle> {
        debug_assert!(
            self.timers.keys().next().is_none_or(|&time| time >= now),
            "missed a timer: another plugin replaced the wake"
        );
        self.timers.remove(&now).unwrap_or_default()
    }

    /// Wakes the simulation for the first timer.
    ///
    /// There is only one wake, which is shared with the other plugins and is cleared when it is
    /// reached. The later wakes that this one replaces are set again after it.
    ///
    /// A wake is never taken back, also not when its timer is cancelled: another plugin may have seen
    /// it and rely on it.
    fn update_wake(&mut self, view: &mut PluginView<'_>) {
        let now = view.state.time;
        self.wakes.retain(|&time| time > now);
        self.wakes.extend(view.wake_time());
        self.wakes.extend(self.timers.keys().next());
        if let Some(&wake) = self.wakes.first() {
            view.set_wake_time(Some(wake));
        }
    }

    pub(crate) fn is_signed(&self, node: NodeId) -> bool {
        match &self.tree.nodes[node].kind {
            NodeKind::Signal(signal) => signal.signed,
            NodeKind::Parameter { signed, .. } => *signed,
            _ => false,
        }
    }
}

/// Holds the string or the vector that an [`s_vpi_value`] points to.
#[derive(Default)]
pub(crate) struct ValueBuf {
    string: CString,
    vector: Vec<s_vpi_vecval>,
}

impl ValueBuf {
    /// Fills `value` with `bits` in the format it asks for.
    pub fn fill(&mut self, bits: &Bits, signed: bool, value: &mut s_vpi_value) -> bool {
        let width = bits.size().get();
        if value.format == VpiVal::OBJ_TYPE {
            value.format = if width == 1 {
                VpiVal::SCALAR
            } else if width <= 32 {
                VpiVal::INT
            } else {
                VpiVal::VECTOR
            };
        }
        let string = match value.format {
            VpiVal::BIN_STR => value::to_digits(bits, BitsFormatBase::Binary, signed),
            VpiVal::OCT_STR => value::to_digits(bits, BitsFormatBase::Octal, signed),
            VpiVal::HEX_STR => value::to_digits(bits, BitsFormatBase::LowerHex, signed),
            VpiVal::DEC_STR => value::to_digits(bits, BitsFormatBase::Decimal, signed),
            VpiVal::STRING => value::to_string(bits),
            VpiVal::SCALAR => {
                value.value.scalar = match bits.select_value(0) {
                    FvLogicValue::L0 => VpiScalar::ZERO,
                    FvLogicValue::L1 => VpiScalar::ONE,
                    FvLogicValue::X => VpiScalar::X,
                    FvLogicValue::Z => VpiScalar::Z,
                };
                return true;
            }
            VpiVal::INT => {
                value.value.integer = value::to_int(bits, signed);
                return true;
            }
            VpiVal::VECTOR => {
                self.vector = value::to_vecvals(bits);
                value.value.vector = Some(NonNull::from(self.vector.as_mut_slice()).cast());
                return true;
            }
            VpiVal::SUPPRESS => return true,
            // @Incomplete: No real, time or strength values.
            _ => return false,
        };
        self.string = CString::new(string).unwrap_or_default();
        value.value.str_ = cstr_ptr(&self.string);
        true
    }
}

// --- The hook slot ---

#[derive(Clone, Copy)]
struct Hook {
    rt: NonNull<VpiRuntime>,
    /// The lifetime is erased: the view only lives as long as the hook.
    view: NonNull<PluginView<'static>>,
}

thread_local! {
    /// A reference to the currently active runtime.
    ///
    /// This is populated by the startup routines so that calls into VPI can have access to the
    /// runtime (since they are not passed the simulation context). The hook can be turned into a
    /// mutable reference to the [`VpiRuntime`] by calling [`HookGuard::enter`].
    static HOOK: Cell<Option<Hook>> = const { Cell::new(None) };

    /// Whether a [`with_ctx`] closure runs on this thread, so that they cannot nest.
    static IN_CTX: Cell<bool> = const { Cell::new(false) };
}

/// Fills the hook slot while a hook of a [`VpiRuntime`] runs.
struct HookGuard {
    prev: Option<Hook>,
}

impl HookGuard {
    fn enter(rt: &mut VpiRuntime, view: &mut PluginView<'_>) -> Self {
        let hook = Hook {
            rt: NonNull::from(rt),
            view: NonNull::from(view).cast(),
        };
        Self {
            prev: HOOK.replace(Some(hook)),
        }
    }
}

impl Drop for HookGuard {
    fn drop(&mut self) {
        HOOK.set(self.prev);
    }
}

/// The runtime and the simulation, as the `vpi_*` functions see them.
pub(crate) struct Ctx<'a, 'v> {
    pub rt: &'a mut VpiRuntime,
    pub view: &'a mut PluginView<'v>,
}

impl Ctx<'_, '_> {
    /// Sets the error that `vpi_chk_error` reports.
    pub fn error(&mut self, message: &str) {
        self.rt.last_error = CString::new(message).ok();
    }

    /// The value of `node`, for a signal or a parameter.
    pub fn read(&self, node: NodeId) -> Option<Bits> {
        match &self.rt.tree.nodes[node].kind {
            NodeKind::Parameter { bits, .. } => Some(bits.clone()),
            NodeKind::Signal(_) => {
                let signal = self.rt.signals[node].as_ref()?;
                Some(match &signal.probe {
                    Ok((heap_ref, mode, slice)) => {
                        let heap = &self.view.state.heap;
                        let bits = heap.read_bits(*heap_ref, *mode).into_owned();
                        match slice {
                            Some(slice) => bits.slicez(slice.lsb(), slice.width()),
                            None => bits,
                        }
                    }
                    Err(bits) => bits.clone(),
                })
            }
            _ => None,
        }
    }

    /// The call of the callback `handle` at this time, if it was not removed.
    fn prepare_callback(&mut self, handle: Handle) -> Option<Invocation> {
        let cb = self.rt.objects.callback(handle)?;
        let mut invocation = Invocation {
            routine: cb.data.cb_rtn?,
            data: cb.data.clone(),
            time: cb.time.clone(),
            value: cb.value.clone(),
            bits: None,
        };

        let time = &mut invocation.time;
        if time.type_ != VpiTimeType::SUPPRESS {
            // @Incomplete: SCALED_REAL and Precision
            let now = self.view.state.time;
            time.type_ = VpiTimeType::SIM;
            time.high = (now >> 32) as u32;
            time.low = (now & 0xFFFF_FFFF) as u32;
        }
        if invocation.value.is_some()
            && let Some(node) = self.rt.objects.node(invocation.data.obj)
            && let Some(bits) = self.read(node)
        {
            invocation.bits = Some((bits, self.rt.is_signed(node)));
        }
        Some(invocation)
    }

    /// Takes a timer out of the timers, unless it is already due.
    pub fn remove_timer(&mut self, handle: Handle, time: u64) {
        let Entry::Occupied(mut entry) = self.rt.timers.entry(time) else {
            return;
        };
        let handles = entry.get_mut();
        let Some(index) = handles.iter().position(|&h| h == handle) else {
            return;
        };
        handles.remove(index);
        if handles.is_empty() {
            entry.remove();
        }
    }
}

/// A call of the routine of a callback, with its own copy of the data. The routine can use the data
/// until it returns, also when it removes the callback.
struct Invocation {
    routine: CbRoutine,
    data: s_cb_data,
    time: s_vpi_time,
    value: Option<s_vpi_value>,
    /// What `value` is filled with, and whether it is signed.
    bits: Option<(Bits, bool)>,
}

impl Invocation {
    fn call(mut self) {
        // Not the buffer of the runtime, which the routine replaces when it calls `vpi_get_value`.
        let mut buf = ValueBuf::default();
        if let Some(value) = &mut self.value
            && let Some((bits, signed)) = &self.bits
        {
            buf.fill(bits, *signed, value);
        }
        self.data.time = Some(NonNull::from(&mut self.time));
        self.data.value = self.value.as_mut().map(NonNull::from);
        // SAFETY: The data and what it points to live until the end of this function. The caller of
        // `VpiPlugin::new` guarantees that the callbacks of the application can be called.
        unsafe { (self.routine)(NonNull::from(&mut self.data)) };
    }
}

/// Runs `f` with the runtime of the hook that is running, or returns `None` outside of a hook.
///
/// The closures do not nest: a nested call returns `None` with an error, so the borrows that a
/// closure gets are the only ones. The closures never run code of the VPI application, so this
/// does not happen, but soundness does not depend on it.
///
/// Simulations can nest, e.g. when a callback of the application runs another simulation: the
/// callback runs between `with_ctx` closures, and the [`HookGuard`] of the inner simulation
/// restores the hook of the outer one.
pub(crate) fn with_ctx<R>(f: impl FnOnce(&mut Ctx<'_, '_>) -> R) -> Option<R> {
    let mut hook = HOOK.get()?;

    if IN_CTX.replace(true) {
        // Not a panic: this runs inside `extern "C"` functions, where a panic aborts.
        eprintln!("VPI: internal error: the VPI context was entered re-entrantly");
        return None;
    }
    struct Leave;
    impl Drop for Leave {
        fn drop(&mut self) {
            IN_CTX.set(false);
        }
    }
    let _leave = Leave;

    // SAFETY: The pointers in the hook slot are valid while the hook runs, and closures of
    // `with_ctx` do not nest, so the borrows below are the only ones.
    // The lifetime of the view is a fresh one that `f` cannot name, so nothing borrowed from the
    // view escapes.
    let mut ctx = unsafe {
        Ctx {
            rt: hook.rt.as_mut(),
            view: hook.view.cast::<PluginView<'_>>().as_mut(),
        }
    };
    Some(f(&mut ctx))
}

/// Runs the body of a `vpi_*` function: like [`with_ctx`], after clearing the error of the last
/// call. Outside of a hook there is no simulation to report an error to, so it returns `None`.
pub(crate) fn vpi_call<R>(f: impl FnOnce(&mut Ctx<'_, '_>) -> R) -> Option<R> {
    with_ctx(|c| {
        c.rt.last_error = None;
        f(c)
    })
}

/// Calls the callback `handle`, if it was not removed.
fn call_handle(handle: Handle) {
    // No borrow is held during the call, so the routine can call the `vpi_*` functions.
    if let Some(invocation) = with_ctx(|c| c.prepare_callback(handle)).flatten() {
        invocation.call();
    }
    with_ctx(|c| {
        // Only a `cbValueChange` can fire again. The others are removed after the call, so that the
        // routine can still use its handle.
        let objects = &mut c.rt.objects;
        let cb = objects.callback(handle);
        if cb.is_some_and(|cb| cb.data.reason != CbReason::VALUE_CHANGE) {
            objects.remove(handle);
        }
    });
}

fn call_all_handles(handles: Vec<Handle>) {
    for handle in handles {
        call_handle(handle);
    }
}

// --- The hooks ---

/// Calls the `cbValueChange` callbacks of the signals whose value differs from when it was last
/// seen: only the signals in the transactions, or all signals if `all`.
fn call_value_changes(all: bool) {
    let changed = with_ctx(|c| {
        let mut changed = Vec::new();
        for handle in c.rt.value_change.clone() {
            let Some(Obj::Callback(cb)) = c.rt.objects.get(handle) else {
                continue;
            };
            let Some(node) = c.rt.objects.node(cb.data.obj) else {
                continue;
            };
            let Some(key) = c.rt.signals[node].as_ref().and_then(|s| s.probe_key) else {
                continue;
            };
            // @Incomplete: Changes are seen once per delta: a glitch within one does not fire.
            if !all && c.view.txs.binary_search(&key).is_err() {
                continue;
            }
            let new = c.read(node);
            let cb = c.rt.objects.callback(handle).unwrap();
            if cb.last != new {
                cb.last = new;
                changed.push(handle);
            }
        }
        changed
    })
    .unwrap_or_default();
    call_all_handles(changed);

    with_ctx(|c| {
        let rt = &mut *c.rt;
        rt.value_change
            .retain(|&handle| rt.objects.callback(handle).is_some());
    });
}

impl RuntimePlugin for VpiRuntime {
    /// A VPI application runs in one simulation, so a forked state does not run it.
    fn clone(&self) -> RuntimePluginState {
        Box::new(DummyPlugin)
    }

    fn hooks(&self) -> PluginHooks {
        PluginHooks::BEGIN_TIMESTEP | PluginHooks::END_DELTA | PluginHooks::END_TIMESTEP
    }

    fn begin_timestep(&mut self, view: &mut PluginView<'_>) {
        if self.phase == Phase::End {
            return;
        }
        let is_start = self.phase == Phase::Start;
        self.phase = Phase::Begin;
        self.before_monitor = false;
        // These are taken before any callback runs. A callback that registers for the next time gets
        // the next timestep, and one that registers a delay of zero gets the end of the delta, after
        // the events of the design.
        let next_time = std::mem::take(&mut self.next_time);
        let due = self.take_due_timers(view.state.time);
        let guard = HookGuard::enter(self, view);

        if is_start {
            for routine in self.libs.iter().flat_map(VpiLibrary::startup) {
                // SAFETY: The caller of `VpiPlugin::new` guarantees that a simulation can call them.
                unsafe { routine() };
            }
            call_all_handles(with_ctx(|c| std::mem::take(&mut c.rt.start)).unwrap_or_default());
        }

        call_all_handles(next_time);
        if with_ctx(|c| c.rt.finishing) == Some(false) {
            call_all_handles(due);
        }

        drop(guard);
    }

    fn end_delta(&mut self, view: &mut PluginView<'_>) {
        if self.phase == Phase::End {
            return;
        }
        // Only the Monitor region itself takes its events away. The timestep is read-only from then
        // on.
        let after_monitor = self.before_monitor && view.next_region() != Some(Region::Monitor);
        self.phase = if after_monitor {
            Phase::ReadOnly
        } else {
            Phase::Delta
        };
        let guard = HookGuard::enter(self, view);

        call_value_changes(false);

        // Callbacks can register more callbacks for this timestep. The runtime only starts another
        // delta for writes, so these are called here.
        loop {
            let pending = with_ctx(|c| {
                let region = c.view.next_region();
                c.rt.before_monitor = region == Some(Region::Monitor);
                // The callbacks may have woken events, which run first.
                if c.rt.phase != Phase::Delta || c.rt.finishing || region == Some(Region::Active) {
                    return Vec::new();
                }
                let mut pending = c.rt.take_due_timers(c.view.state.time);
                if matches!(region, None | Some(Region::Monitor)) {
                    pending.append(&mut c.rt.read_write);
                }
                pending
            })
            .unwrap_or_default();
            if pending.is_empty() {
                break;
            }
            call_all_handles(pending);
            // The callbacks may have written signals that do not wake any events.
            call_value_changes(true);
        }

        drop(guard);
    }

    fn end_timestep(&mut self, view: &mut PluginView<'_>) {
        if self.phase == Phase::End {
            return;
        }
        self.phase = Phase::ReadOnly;
        let read_only = std::mem::take(&mut self.read_only);
        let guard = HookGuard::enter(self, view);
        call_all_handles(read_only);
        drop(guard);

        self.update_wake(view);
    }

    /// The simulation can continue after a stop, so this is not the end of the simulation.
    fn stop(&mut self, _view: &mut PluginView<'_>) {}

    fn finish(&mut self, view: &mut PluginView<'_>) {
        if self.phase == Phase::End {
            return;
        }
        self.phase = Phase::End;
        let end = std::mem::take(&mut self.end);
        let guard = HookGuard::enter(self, view);
        call_all_handles(end);
        drop(guard);
    }
}
