use vogls_utils::bitflags;

use crate::schedule::Schedule;
use crate::transactions::Transactions;
use crate::watch::{Listeners, WatchTable};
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
        txs_out: &mut Vec<RtSignalKey>,
    ) {
        self.begin_timestep(state, watchers, listeners, schedule, txs, txs_out);
    }

    pub fn begin_timestep<E: Copy>(
        &mut self,
        state: &mut RuntimeState,
        _watchers: &WatchTable<E>,
        _listeners: &mut Listeners<E>,
        _schedule: &mut Schedule<E>,
        _txs: &mut Transactions,
        _txs_out: &mut Vec<RtSignalKey>,
    ) {
        if self.any.contains(PluginHooks::BEGIN_TIMESTEP) {
            for &plugin in &self.begin_ts {
                self.states[plugin as usize].begin_timestep(state);
            }
        }
    }

    pub fn stop<E: Copy>(
        &mut self,
        state: &mut RuntimeState,
        _watchers: &WatchTable<E>,
        _listeners: &mut Listeners<E>,
        _schedule: &mut Schedule<E>,
    ) {
        if !self.states.is_empty() {
            for plugin in self.states.iter_mut() {
                plugin.stop(state);
            }
        }
    }

    pub fn finish<E: Copy>(
        &mut self,
        state: &mut RuntimeState,
        _watchers: &WatchTable<E>,
        _listeners: &mut Listeners<E>,
        _schedule: &mut Schedule<E>,
        txs: &mut Transactions,
        txs_out: &mut Vec<RtSignalKey>,
    ) {
        use PluginHooks as H;
        if !self.states.is_empty() {
            if self.any.contains(H::END_DELTA | H::END_TIMESTEP) {
                txs.drain_or(&mut self.end_ts_txs);
            }

            let txs = txs.drain(txs_out);
            for plugin in self.states.iter_mut() {
                plugin.finish(state, txs);
            }
        }
    }
}

pub type RuntimePluginState = Box<dyn RuntimePlugin>;
pub trait RuntimePlugin: std::any::Any + Send + Sync + 'static {
    fn clone(&self) -> RuntimePluginState;
    fn hooks(&self) -> PluginHooks;

    fn begin_timestep(&mut self, state: &mut RuntimeState);
    fn end_timestep(&mut self, state: &mut RuntimeState, txs: &[RtSignalKey]);
    fn end_delta(&mut self, state: &mut RuntimeState, txs: &[RtSignalKey]);

    fn stop(&mut self, state: &mut RuntimeState);
    fn finish(&mut self, state: &mut RuntimeState, txs: &[RtSignalKey]);
}
