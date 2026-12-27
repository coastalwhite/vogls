use std::cmp;

use vogls_codegen::HeapView;
use vogls_ir::{Bits, Region, SignalSlice};
use vogls_utils::bitflags;

use crate::commit::{WriteTx, commit};
use crate::schedule::Schedule;
use crate::state::TurnState;
use crate::transactions::Transactions;
use crate::watch::{Listeners, WatchLayout, WatchTable};
use crate::{RtSignalKey, RuntimeState};

bitflags! {
    pub struct PluginHooks: u8 {
        pub const BEGIN_TIMESTEP = 1 << 0;
        pub const END_DELTA      = 1 << 1;
        pub const END_TIMESTEP   = 1 << 2;

        :
        fn contains
        op or
    }
}

#[derive(Default)]
pub struct Plugins {
    pub states: Vec<RuntimePluginState>,
    pub any: PluginHooks,
    pub begin_ts: Box<[u32]>,
    pub end_delta: Box<[u32]>,
    pub end_ts: Box<[u32]>,
    pub end_ts_txs: Transactions,
}

pub struct PluginView<'a> {
    pub state: RuntimeStateView<'a>,
    pub txs: &'a [RtSignalKey],

    schedule: &'a mut dyn ScheduleView,
    max_time: &'a mut u64,
    finish: &'a mut bool,
}

impl<'a> PluginView<'a> {
    /// The first region of the current timestep that has events or writes.
    pub fn next_region(&self) -> Option<Region> {
        self.schedule.next_region()
    }

    /// The time of the next timestep that has events.
    pub fn next_time(&self) -> Option<u64> {
        self.schedule.next_time()
    }

    pub fn max_time(&self) -> Option<u64> {
        (*self.max_time != u64::MAX).then_some(*self.max_time)
    }
    pub fn set_max_time(&mut self, time: Option<u64>) {
        *self.max_time = time.map_or(u64::MAX, |t| t.max(self.state.time));
    }

    pub fn wake_time(&self) -> Option<u64> {
        self.schedule.wake_time()
    }

    /// Sets the time of the next wake: a timestep that happens even if the design has no events
    /// then.
    ///
    /// The wake is shared by all plugins and is cleared once it is reached.
    pub fn set_wake_time(&mut self, time: Option<u64>) {
        if let Some(time) = time {
            assert!(time > self.state.time, "can only wake at a later time");
        }
        self.schedule.set_wake_time(time);
    }

    /// Finishes the simulation once the current hook has run for all plugins, like `$finish`.
    ///
    /// No more events or hooks run after that, except for [`RuntimePlugin::finish`]. This has no
    /// effect in [`RuntimePlugin::stop`] and [`RuntimePlugin::finish`].
    pub fn finish(&mut self) {
        *self.finish = true;
    }

    /// Writes `bits` to `slice` of `signal`, or to the whole signal if `slice` is `None`, and
    /// wakes the listeners that the update triggers.
    pub fn commit_bits(&mut self, signal: RtSignalKey, slice: Option<SignalSlice>, bits: &Bits) {
        self.schedule
            .commit_bits(self.state.heap, self.state.time, signal, slice, bits);
    }
}

pub struct RuntimeStateView<'a> {
    pub heap: &'a mut HeapView,
    pub time: u64,
}

trait ScheduleView {
    fn next_region(&self) -> Option<Region>;
    fn next_time(&self) -> Option<u64>;
    fn wake_time(&self) -> Option<u64>;
    fn set_wake_time(&mut self, time: Option<u64>);
    fn commit_bits(
        &mut self,
        heap: &mut HeapView,
        time: u64,
        signal: RtSignalKey,
        slice: Option<SignalSlice>,
        bits: &Bits,
    );
}

struct ScheduleContext<'a, 'l, E: Copy> {
    schedule: &'a mut Schedule<E>,
    listeners: &'a mut Listeners<'l, E>,
    layout: &'a WatchLayout,
    last_active_time: &'a mut [u64],
    /// Tracks the signal updates. `None` if the hook is not allowed to write signals.
    txs: Option<&'a mut Transactions>,
}

impl<E: Copy> ScheduleView for ScheduleContext<'_, '_, E> {
    fn next_region(&self) -> Option<Region> {
        if !self.schedule.active.is_empty() {
            return Some(Region::Active);
        }
        let index = self.schedule.regions.iter().position(|r| !r.is_empty())?;
        Some(match index {
            0 => Region::Inactive,
            1 => Region::NonBlocking,
            2 => Region::Monitor,
            _ => unreachable!(),
        })
    }

    fn next_time(&self) -> Option<u64> {
        let target_time = cmp::min(self.schedule.next_time, self.schedule.wake_time);
        (target_time != u64::MAX).then_some(target_time)
    }

    fn wake_time(&self) -> Option<u64> {
        (self.schedule.wake_time != u64::MAX).then_some(self.schedule.wake_time)
    }
    fn set_wake_time(&mut self, time: Option<u64>) {
        self.schedule.wake_time = time.unwrap_or(u64::MAX);
    }

    fn commit_bits(
        &mut self,
        heap: &mut HeapView,
        time: u64,
        signal: RtSignalKey,
        slice: Option<SignalSlice>,
        bits: &Bits,
    ) {
        let txs = self
            .txs
            .as_deref_mut()
            .expect("signals can only be written in `begin_timestep` and `end_delta`");

        let site = self.layout.sites[signal.as_usize()];
        let slice = slice.unwrap_or_else(|| SignalSlice::with_end(site.bit_length));
        assert!(
            slice.msb() < site.bit_length.get(),
            "slice is out of bounds of the signal"
        );

        let zeroed;
        let bits = if site.mode().is_two_value() && bits.contains_special() {
            zeroed = bits.special_to_zero();
            &zeroed
        } else {
            bits
        };

        let mut scratch = Vec::new();
        let (write, spill) = WriteTx::from_bits(slice, site.mode(), bits, &mut scratch);
        commit(
            self.layout,
            signal,
            write,
            spill,
            heap.as_mut_words(),
            self.listeners,
            self.schedule,
            self.last_active_time,
            time,
            txs,
        );
    }
}

impl Clone for Plugins {
    fn clone(&self) -> Self {
        Self {
            states: self
                .states
                .iter()
                .map(|p| RuntimePlugin::clone(p.as_ref()))
                .collect(),
            any: self.any,
            begin_ts: self.begin_ts.clone(),
            end_delta: self.end_delta.clone(),
            end_ts: self.end_ts.clone(),
            end_ts_txs: self.end_ts_txs.clone(),
        }
    }
}

impl Plugins {
    pub fn new(num_signals: usize, states: Vec<RuntimePluginState>) -> Self {
        let mut begin_ts = Vec::new();
        let mut end_delta = Vec::new();
        let mut end_ts = Vec::new();

        let mut any = PluginHooks::EMPTY;
        assert!(states.len() <= u32::MAX as usize);
        for (i, state) in states.iter().enumerate() {
            let hooks = state.hooks();
            any |= hooks;
            if hooks.contains(PluginHooks::BEGIN_TIMESTEP) {
                begin_ts.push(i as u32);
            }
            if hooks.contains(PluginHooks::END_DELTA) {
                end_delta.push(i as u32);
            }
            if hooks.contains(PluginHooks::END_TIMESTEP) {
                end_ts.push(i as u32);
            }
        }

        let begin_ts = begin_ts.into_boxed_slice();
        let end_delta = end_delta.into_boxed_slice();
        let end_ts = end_ts.into_boxed_slice();

        let mut num_txs_signals = 0;
        if !end_delta.is_empty() && !end_ts.is_empty() {
            num_txs_signals = num_signals;
        }
        let end_ts_txs = Transactions::new(num_txs_signals);

        Self {
            states,
            any,
            begin_ts,
            end_delta,
            end_ts,
            end_ts_txs,
        }
    }

    pub fn start<E: Copy>(
        &mut self,
        state: &mut RuntimeState,
        watchers: &WatchTable<E>,
        listeners: &mut Listeners<E>,
        schedule: &mut Schedule<E>,
        txs: &mut Transactions,
        turn: &mut TurnState,
    ) {
        self.begin_timestep(state, watchers, listeners, schedule, txs, turn);
    }

    pub fn begin_timestep<E: Copy>(
        &mut self,
        state: &mut RuntimeState,
        watchers: &WatchTable<E>,
        listeners: &mut Listeners<E>,
        schedule: &mut Schedule<E>,
        txs: &mut Transactions,
        turn: &mut TurnState,
    ) {
        if self.any.contains(PluginHooks::BEGIN_TIMESTEP) {
            turn.txs_out.clear();
            let mut schedule = ScheduleContext {
                schedule,
                listeners,
                layout: watchers.layout(),
                last_active_time: &mut state.last_active_time,
                txs: Some(txs),
            };
            let mut view = PluginView {
                state: RuntimeStateView {
                    heap: &mut state.heap,
                    time: state.time,
                },
                txs: &turn.txs_out,
                schedule: &mut schedule,
                max_time: &mut turn.max_time,
                finish: &mut turn.finish,
            };
            for &plugin in &self.begin_ts {
                self.states[plugin as usize].begin_timestep(&mut view);
            }
        }
    }

    pub fn end_delta<E: Copy>(
        &mut self,
        state: &mut RuntimeState,
        watchers: &WatchTable<E>,
        listeners: &mut Listeners<E>,
        schedule: &mut Schedule<E>,
        txs: &mut Transactions,
        turn: &mut TurnState,
    ) {
        if self.any.contains(PluginHooks::END_DELTA) {
            if self.any.contains(PluginHooks::END_TIMESTEP) {
                self.end_ts_txs |= txs;
            }

            txs.drain(&mut turn.txs_out);
            let mut schedule = ScheduleContext {
                schedule,
                listeners,
                layout: watchers.layout(),
                last_active_time: &mut state.last_active_time,
                txs: Some(txs),
            };
            let mut view = PluginView {
                state: RuntimeStateView {
                    heap: &mut state.heap,
                    time: state.time,
                },
                txs: &turn.txs_out,
                schedule: &mut schedule,
                max_time: &mut turn.max_time,
                finish: &mut turn.finish,
            };
            for &plugin in &self.end_delta {
                self.states[plugin as usize].end_delta(&mut view);
            }
        }
    }

    pub fn end_timestep<E: Copy>(
        &mut self,
        state: &mut RuntimeState,
        watchers: &WatchTable<E>,
        listeners: &mut Listeners<E>,
        schedule: &mut Schedule<E>,
        txs: &mut Transactions,
        turn: &mut TurnState,
    ) {
        if self.any.contains(PluginHooks::END_TIMESTEP) {
            if self.any.contains(PluginHooks::END_DELTA) {
                // @NOTE: The region writes may have added new transactions. So we muse merge the
                // two.
                txs.drain_or(&mut self.end_ts_txs);
            }

            txs.drain(&mut turn.txs_out);
            let mut schedule = ScheduleContext {
                schedule,
                listeners,
                layout: watchers.layout(),
                last_active_time: &mut state.last_active_time,
                txs: None,
            };
            let mut view = PluginView {
                state: RuntimeStateView {
                    heap: &mut state.heap,
                    time: state.time,
                },
                txs: &turn.txs_out,
                schedule: &mut schedule,
                max_time: &mut turn.max_time,
                finish: &mut turn.finish,
            };
            for &plugin in &self.end_ts {
                self.states[plugin as usize].end_timestep(&mut view);
            }
        }
    }

    pub fn stop<E: Copy>(
        &mut self,
        state: &mut RuntimeState,
        watchers: &WatchTable<E>,
        listeners: &mut Listeners<E>,
        schedule: &mut Schedule<E>,
        turn: &mut TurnState,
    ) {
        if !self.states.is_empty() {
            turn.txs_out.clear();
            let mut schedule = ScheduleContext {
                schedule,
                listeners,
                layout: watchers.layout(),
                last_active_time: &mut state.last_active_time,
                txs: None,
            };
            let mut view = PluginView {
                state: RuntimeStateView {
                    heap: &mut state.heap,
                    time: state.time,
                },
                txs: &turn.txs_out,
                schedule: &mut schedule,
                max_time: &mut turn.max_time,
                finish: &mut turn.finish,
            };
            for plugin in self.states.iter_mut() {
                plugin.stop(&mut view);
            }
        }
    }

    pub fn finish<E: Copy>(
        &mut self,
        state: &mut RuntimeState,
        watchers: &WatchTable<E>,
        listeners: &mut Listeners<E>,
        schedule: &mut Schedule<E>,
        txs: &mut Transactions,
        turn: &mut TurnState,
    ) {
        use PluginHooks as H;
        if !self.states.is_empty() {
            if self.any.contains(H::END_DELTA | H::END_TIMESTEP) {
                txs.drain_or(&mut self.end_ts_txs);
            }

            txs.drain(&mut turn.txs_out);
            let mut schedule = ScheduleContext {
                schedule,
                listeners,
                layout: watchers.layout(),
                last_active_time: &mut state.last_active_time,
                txs: None,
            };
            let mut view = PluginView {
                state: RuntimeStateView {
                    heap: &mut state.heap,
                    time: state.time,
                },
                txs: &turn.txs_out,
                schedule: &mut schedule,
                max_time: &mut turn.max_time,
                finish: &mut turn.finish,
            };
            for plugin in self.states.iter_mut() {
                plugin.finish(&mut view);
            }
        }
    }
}

pub type RuntimePluginState = Box<dyn RuntimePlugin>;
pub trait RuntimePlugin: std::any::Any + Send + Sync + 'static {
    fn clone(&self) -> RuntimePluginState;
    fn hooks(&self) -> PluginHooks;

    fn begin_timestep(&mut self, view: &mut PluginView<'_>);
    fn end_timestep(&mut self, view: &mut PluginView<'_>);
    fn end_delta(&mut self, view: &mut PluginView<'_>);

    fn stop(&mut self, view: &mut PluginView<'_>);
    fn finish(&mut self, state: &mut PluginView<'_>);
}

/// A plugin that does nothing.
pub struct DummyPlugin;

impl RuntimePlugin for DummyPlugin {
    fn clone(&self) -> RuntimePluginState {
        Box::new(Self)
    }
    fn hooks(&self) -> PluginHooks {
        PluginHooks::EMPTY
    }

    // The hooks can still be called: a clone of `Plugins` keeps the hooks of the original plugins.
    fn begin_timestep(&mut self, _view: &mut PluginView<'_>) {}
    fn end_timestep(&mut self, _view: &mut PluginView<'_>) {}
    fn end_delta(&mut self, _view: &mut PluginView<'_>) {}

    fn stop(&mut self, _view: &mut PluginView<'_>) {}
    fn finish(&mut self, _view: &mut PluginView<'_>) {}
}
