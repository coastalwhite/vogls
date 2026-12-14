use std::ops::Range;

use vogls_ir::GlobalContext;
use vogls_ir::SignalKey;
use vogls_ir::watchers::{ProcessStart, WatchMap};
use vogls_utils::VgHashMap;

use crate::RtSignalKey;
use crate::poke::{PokeCondition, SignalPoke};
use crate::schedule::Schedule;
use crate::state::State;
use crate::transactions::Transactions;

/// The watches of every runtime signal.
#[derive(Debug, Clone)]
pub struct WatchLayout {
    /// The entries of runtime signal `s` are `offsets[s]..offsets[s + 1]`.
    offsets: Box<[u64]>,
    /// The watch index of each entry.
    entries: Box<[u64]>,
    /// The condition of each entry.
    conditions: Box<[PokeCondition]>,
    /// The last update time index of each runtime signal, if it has one.
    lupdt_indexes: Box<[Option<u64>]>,
    num_watches: u64,
}

impl WatchLayout {
    pub fn new(
        gl: &GlobalContext,
        watch_map: &WatchMap,
        rt_signal_map: &VgHashMap<SignalKey, RtSignalKey>,
        num_signals: usize,
        lupdt_indexes: &VgHashMap<RtSignalKey, u64>,
    ) -> (Self, Listening) {
        let mut runs = vec![0..0; num_signals];
        for (signal, range) in watch_map.map() {
            runs[rt_signal_map[signal].as_usize()] = range.clone();
        }

        let num_entries = watch_map.watchers().len();
        let mut offsets = Vec::with_capacity(num_signals + 1);
        let mut entries = Vec::with_capacity(num_entries);
        let mut conditions = Vec::with_capacity(num_entries);
        offsets.push(0);
        for run in runs {
            for &(condition, index) in &watch_map.watchers()[run] {
                entries.push(index as u64);
                conditions.push(PokeCondition::from(condition));
            }
            offsets.push(entries.len() as u64);
        }
        debug_assert_eq!(entries.len(), num_entries);

        let mut signal_lupdt_indexes = vec![None; num_signals];
        for (rt_signal, index) in lupdt_indexes {
            signal_lupdt_indexes[rt_signal.as_usize()] = Some(*index);
        }

        let num_watches = watch_map.num_watches();
        let mut listening = vec![0u64; num_watches.div_ceil(64)];
        for process in gl.processes.values() {
            if let ProcessStart::Armed(index) = watch_map.process_start(gl, process) {
                listening[index / 64] |= 1u64 << (index % 64);
            }
        }

        let layout = Self {
            offsets: offsets.into(),
            entries: entries.into(),
            conditions: conditions.into(),
            lupdt_indexes: signal_lupdt_indexes.into(),
            num_watches: num_watches as u64,
        };
        (layout, Listening(listening.into()))
    }

    pub fn num_watches(&self) -> u64 {
        self.num_watches
    }

    /// The first entry of `signal`.
    pub fn signal_start(&self, signal: RtSignalKey) -> u64 {
        self.offsets[signal.as_usize()]
    }

    #[inline(always)]
    pub fn signal_range(&self, signal: RtSignalKey) -> Range<usize> {
        let signal = signal.as_usize();
        self.offsets[signal] as usize..self.offsets[signal + 1] as usize
    }

    /// The watch index of every entry.
    #[inline(always)]
    pub fn entries(&self) -> &[u64] {
        &self.entries
    }

    /// Completes the layout with the target of every watch, by watch index.
    pub fn with_targets<E: Copy>(self, targets: Box<[E]>) -> WatchTable<E> {
        assert_eq!(targets.len() as u64, self.num_watches);
        WatchTable {
            layout: self,
            targets,
        }
    }
}

/// The watches of a design, with the target that each one schedules when it triggers.
#[derive(Debug, Clone)]
pub struct WatchTable<E: Copy> {
    layout: WatchLayout,
    targets: Box<[E]>,
}

impl<E: Copy> WatchTable<E> {
    pub fn layout(&self) -> &WatchLayout {
        &self.layout
    }

    /// The watch index of every entry.
    #[inline(always)]
    pub fn entries(&self) -> &[u64] {
        &self.layout.entries
    }

    /// Views `active` as the listeners of these watches.
    #[inline(always)]
    pub fn listeners<'a>(&'a self, active: &'a mut [u64]) -> Listeners<'a, E> {
        debug_assert_eq!(active.len() as u64, self.layout.num_watches.div_ceil(64));
        Listeners {
            active,
            targets: &self.targets,
        }
    }

    pub fn poke_signal(&self, state: &mut State<E>, signal: RtSignalKey, poke: &SignalPoke) {
        let mut listeners = self.listeners(state.listening.as_mut_slice());
        self.poke(
            signal,
            poke,
            &state.runtime.heap.0,
            &mut listeners,
            &mut state.schedule,
            &mut state.runtime.last_active_time,
            state.runtime.time,
            &mut state.txs,
        );
    }

    /// Wakes the watches of `signal` that a write from outside of the generated code triggered.
    #[expect(clippy::too_many_arguments)]
    pub fn poke(
        &self,
        signal: RtSignalKey,
        poke: &SignalPoke,
        heap: &[u64],
        listeners: &mut Listeners<'_, E>,
        schedule: &mut Schedule<E>,
        last_active_time: &mut [u64],
        time: u64,
        txs: &mut Transactions,
    ) {
        let range = self.layout.signal_range(signal);
        let entries = &self.layout.entries[range.clone()];
        let conditions = self.layout.conditions[range].iter().copied();
        let changed = poke.after(heap, conditions, |i| listeners.wake(entries[i], schedule));
        if !changed {
            return;
        }
        if let Some(index) = self.layout.lupdt_indexes[signal.as_usize()] {
            last_active_time[index as usize] = time;
        }
        txs.push(signal);
    }
}

/// Which listeners are armed: the bit of each watch, in 64-bit words.
#[derive(Debug, Clone)]
#[repr(transparent)]
pub struct Listening(Box<[u64]>);

impl Listening {
    #[inline(always)]
    pub fn as_mut_slice(&mut self) -> &mut [u64] {
        &mut self.0
    }

    pub fn as_slice(&self) -> &[u64] {
        &self.0
    }
}

/// The listeners of a design, as they are borrowed during a run.
pub struct Listeners<'a, E> {
    active: &'a mut [u64],
    targets: &'a [E],
}

impl<'a, E: Copy> Listeners<'a, E> {
    #[inline(always)]
    pub fn arm(&mut self, index: usize) {
        self.active[index / 64] |= 1u64 << (index % 64);
    }

    #[inline(always)]
    pub fn wake(&mut self, index: u64, schedule: &mut Schedule<E>) {
        let index = index as usize;
        let bit = 1u64 << (index % 64);
        let is_listening = (self.active[index / 64] & bit) != 0;
        if is_listening {
            schedule.push_active(self.targets[index]);
            self.active[index / 64] ^= bit;
        }
    }

    pub fn active(&self) -> &[u64] {
        self.active
    }
}
