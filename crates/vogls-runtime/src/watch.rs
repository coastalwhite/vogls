use std::ops::Range;

use vogls_codegen::HeapRef;
use vogls_ir::GlobalContext;
use vogls_ir::LogicMode;
use vogls_ir::SignalKey;
use vogls_ir::VectorSize;
use vogls_ir::watchers::{ProcessStart, WatchMap};
use vogls_ir::{SignalFlags, SignalSlice};
use vogls_utils::VgHashMap;

use crate::RtSignalKey;
use crate::commit::{WriteTx, commit, commit_scheduled};
use crate::poke::{PokeCondition, PokeEdge};
use crate::schedule::Schedule;
use crate::schedule_flags::ScheduleFlags;
use crate::state::State;
use crate::transactions::Transactions;

/// A runtime signal as a commit sees it: where it lives on the heap, how to find its watchers,
/// and what else an update of it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Site {
    /// The bit offset on the heap.
    pub(crate) offset: u64,
    pub(crate) flags: SiteFlags,
    pub(crate) bit_length: VectorSize,
    /// The watchers, encoded as the [`WatcherShape`] in the `flags` says.
    pub(crate) watchers: u64,
    /// The last update time index, if the `flags` have [`SiteFlags::LAST_UPDATE`].
    pub(crate) lupdt_index: u64,
}

/// How a [`Site`] encodes its watchers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatcherShape {
    /// No watchers.
    None = 0,
    /// A single watcher of any change of the whole signal, with its watch index as the watchers.
    Single = 1,
    /// The entries `start..start + len`: `start` in the low 48 bits and `len` in the high 16.
    Range = 2,
    /// The entries `offsets[s]..offsets[s + 1]`, with the index `s` as the watchers.
    Offsets = 3,
}

/// The flags of a [`Site`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub struct SiteFlags(u32);

impl SiteFlags {
    /// The signal is four-valued.
    pub const FOUR_VALUE: u32 = 1 << 0;
    /// The bits of the [`WatcherShape`].
    pub const SHAPE_SHIFT: u32 = 1;
    pub const SHAPE_MASK: u32 = 0b11 << Self::SHAPE_SHIFT;
    /// An update sets the last update time.
    pub const LAST_UPDATE: u32 = 1 << 3;
    /// An update is sent to the plugins as a transaction.
    pub const TRANSACTION: u32 = 1 << 4;
    /// Every watcher watches any change of the whole signal, so any update wakes all of them.
    pub const ALL_FULL_WATCH: u32 = 1 << 5;
    /// Writes to the signal are scheduled into more than one region.
    pub const SHADOW_PER_REGION: u32 = 1 << 6;

    #[inline(always)]
    pub fn contains(self, flag: u32) -> bool {
        self.0 & flag == flag
    }

    #[inline(always)]
    pub fn shape(self) -> WatcherShape {
        match (self.0 & Self::SHAPE_MASK) >> Self::SHAPE_SHIFT {
            0 => WatcherShape::None,
            1 => WatcherShape::Single,
            2 => WatcherShape::Range,
            _ => WatcherShape::Offsets,
        }
    }
}

impl Site {
    #[inline(always)]
    pub fn mode(self) -> LogicMode {
        if self.flags.contains(SiteFlags::FOUR_VALUE) {
            LogicMode::FourValue
        } else {
            LogicMode::TwoValue
        }
    }

    /// Encodes the `entries` of the signal at `index` of `offsets`, which start at `start`.
    fn encode_watchers(
        index: usize,
        start: u64,
        entries: &[u64],
        conditions: &[PokeCondition],
        bit_length: VectorSize,
    ) -> (WatcherShape, u64) {
        match (entries, conditions) {
            ([], []) => (WatcherShape::None, 0),
            (&[watch], &[condition])
                if condition.edge == PokeEdge::Any
                    && condition.slice == SignalSlice::with_end(bit_length) =>
            {
                (WatcherShape::Single, watch)
            }
            _ => {
                if start < 1 << 48 && entries.len() < 1 << 16 {
                    (WatcherShape::Range, start | (entries.len() as u64) << 48)
                } else {
                    (WatcherShape::Offsets, index as u64)
                }
            }
        }
    }
}

/// The watches of every runtime signal.
#[derive(Debug, Clone)]
pub struct WatchLayout {
    /// The entries of runtime signal `s` are `offsets[s]..offsets[s + 1]`.
    offsets: Box<[u64]>,
    /// The watch index of each entry.
    pub(crate) entries: Box<[u64]>,
    /// The condition of each entry.
    pub(crate) conditions: Box<[PokeCondition]>,
    /// Each runtime signal as a commit sees it.
    pub(crate) sites: Box<[Site]>,
    /// How the writes scheduled to each runtime signal are handled.
    pub(crate) schedule_flags: Box<[ScheduleFlags]>,
    num_watches: u64,
}

impl WatchLayout {
    pub fn new(
        gl: &GlobalContext,
        watch_map: &WatchMap,
        rt_signal_map: &VgHashMap<SignalKey, RtSignalKey>,
        signal_to_heap: &[HeapRef],
        signal_mode: &[LogicMode],
        lupdt_indexes: &VgHashMap<RtSignalKey, u64>,
        schedule_flags: Vec<ScheduleFlags>,
        has_plugins: bool,
    ) -> (Self, Listening) {
        assert_eq!(signal_to_heap.len(), signal_mode.len());
        let num_signals = signal_to_heap.len();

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

        let mut sites: Box<[Site]> = signal_to_heap
            .iter()
            .zip(signal_mode)
            .enumerate()
            .map(|(index, (heap_ref, &mode))| {
                let range = offsets[index] as usize..offsets[index + 1] as usize;
                let signal_conditions = &conditions[range.clone()];
                let (shape, watchers) = Site::encode_watchers(
                    index,
                    offsets[index],
                    &entries[range],
                    signal_conditions,
                    heap_ref.size,
                );
                let mut flags = (shape as u32) << SiteFlags::SHAPE_SHIFT;
                if mode.is_four_value() {
                    flags |= SiteFlags::FOUR_VALUE;
                }
                let whole = SignalSlice::with_end(heap_ref.size);
                if signal_conditions
                    .iter()
                    .all(|condition| condition.edge == PokeEdge::Any && condition.slice == whole)
                {
                    flags |= SiteFlags::ALL_FULL_WATCH;
                }
                Site {
                    offset: heap_ref.offset.bit_offset as u64,
                    flags: SiteFlags(flags),
                    bit_length: heap_ref.size,
                    watchers,
                    lupdt_index: 0,
                }
            })
            .collect();
        for (rt_signal, &index) in lupdt_indexes {
            let site = &mut sites[rt_signal.as_usize()];
            site.flags.0 |= SiteFlags::LAST_UPDATE;
            site.lupdt_index = index;
        }
        assert_eq!(schedule_flags.len(), num_signals);
        for (site, flags) in sites.iter_mut().zip(&schedule_flags) {
            if flags.num_shadows() > 1 {
                site.flags.0 |= SiteFlags::SHADOW_PER_REGION;
            }
        }
        // Plugins only see the updates of signals that are probed externally.
        if has_plugins {
            for (signal, rt_signal) in rt_signal_map {
                if gl.signals[*signal].flags.contains(SignalFlags::EXT_PROBE) {
                    sites[rt_signal.as_usize()].flags.0 |= SiteFlags::TRANSACTION;
                }
            }
        }

        let num_watches = watch_map.num_watches();
        let mut listening = vec![0u64; num_watches.div_ceil(64)];
        for process in gl.processes.values() {
            if let ProcessStart::Armed(index) = watch_map.process_start(gl, process) {
                listening[index / 64] |= 1u64 << (index % 64);
            }
        }

        let layout = Self {
            schedule_flags: schedule_flags.into(),
            offsets: offsets.into(),
            entries: entries.into(),
            conditions: conditions.into(),
            sites,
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

    /// The watchers of the signal at `site`, decoded from its [`WatcherShape`].
    #[inline(always)]
    pub(crate) fn watchers_slice(&self, site: Site) -> Option<(&[u64], &[PokeCondition])> {
        let range = match site.flags.shape() {
            WatcherShape::None => return Some((&[], &[])),
            WatcherShape::Single => return None,
            WatcherShape::Range => {
                let start = (site.watchers & ((1 << 48) - 1)) as usize;
                let len = (site.watchers >> 48) as usize;
                start..start + len
            }
            WatcherShape::Offsets => {
                let index = site.watchers as usize;
                self.offsets[index] as usize..self.offsets[index + 1] as usize
            }
        };
        Some((&self.entries[range.clone()], &self.conditions[range]))
    }

    /// The watch index of every entry.
    #[inline(always)]
    pub fn entries(&self) -> &[u64] {
        &self.entries
    }

    /// How the writes scheduled to `signal` are handled.
    #[inline(always)]
    pub fn schedule_flags(&self, signal: RtSignalKey) -> ScheduleFlags {
        self.schedule_flags[signal.as_usize()]
    }

    /// Commits the writes scheduled into the region at `index` of the `schedule`, in the order
    /// they were scheduled, and clears them.
    #[expect(clippy::too_many_arguments)]
    pub fn commit_region_writes<E: Copy>(
        &self,
        index: usize,
        heap: &mut [u64],
        listeners: &mut Listeners<'_, E>,
        schedule: &mut Schedule<E>,
        last_active_time: &mut [u64],
        time: u64,
        txs: &mut Transactions,
    ) {
        // Taken out of the schedule while the writes wake events into it, and put back to keep
        // its capacity.
        let mut writes = std::mem::take(&mut schedule.regions[index].writes);
        for &write in writes.as_slice() {
            commit_scheduled(
                self,
                index,
                write,
                heap,
                listeners,
                schedule,
                last_active_time,
                time,
                txs,
            );
        }
        writes.clear();
        schedule.regions[index].writes = writes;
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

    pub fn poke_signal(
        &self,
        state: &mut State<E>,
        signal: RtSignalKey,
        write: WriteTx,
        spill: &[u64],
    ) {
        let mut listeners = self.listeners(state.listening.as_mut_slice());
        commit(
            &self.layout,
            signal,
            write,
            spill,
            &mut state.runtime.heap.0,
            &mut listeners,
            &mut state.schedule,
            &mut state.runtime.last_active_time,
            state.runtime.time,
            &mut state.txs,
        );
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
