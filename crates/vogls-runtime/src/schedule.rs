use std::cmp;
use std::mem::offset_of;

use vogls_utils::{FfiBoxSlice, FfiRing, FfiVec};

use crate::RuntimeState;
use crate::plugins::{PluginHooks, Plugins};
use crate::region_writes::RegionWrite;
use crate::state::TurnState;
use crate::transactions::Transactions;
use crate::watch::{Listeners, WatchTable};

/// The event schedule shared by the bytecode and CLIF backends.
///
/// This is a stratisfied event queue with several regions for the current timestep. The next event
/// is always taken from the `active` queue. If it is empty, the following steps are taken to refill
/// it:
/// 1. If there is a non-empty region in `regions` (it has events or writes), all the events in the
///    first non-empty region are moved into the `active` queue, and then the writes of the region
///    are applied (see [`Schedule::advance`]).
/// 2. If the `future` is non-empty, all the events with the `time` equal to `next_time` are moved
///    into the `active` queue.
/// 3. Otherwise, there are no new events.
///
/// The [`Schedule`] and the data structures it uses are highly important for the runtime
/// performance. It is a balance between the event insertion, the event extraction and finding an
/// efficient event scheduling order. The general philosophy here is to:
/// - Keep datastructures flat
/// - Maximize cache efficiency
/// - Sacrifice a small amount of event efficiency for faster insertion and extraction speed
///
/// # Active
///
/// For the active queue, we utilize a _First-In-First-Out_ (FIFO) queue which performs quite well
/// for most logic including large combinational cones. This is implemented efficiently using a
/// Ring-Buffer of the size `next_power_of_two(#Processes + 1)`.
///
/// Originally, this was a _Last-In-First-Out_ (LIFO) stack as that is more efficient to insert and
/// extract, but it is exponential for large combinational cones. This lead to order of magnitude
/// slower simulation time on such RTL designs.
///
/// More efficiently, you can do an explicit rank-ordering, but I am not aware of a way to implement
/// this with efficient insertion and extraction.
///
/// # Future
///
/// The literature has quite a bit on datastructure for the future queue. Having looked at these
/// designs, they seems to not perform that well on modern computers which value cache efficiency.
/// Therefore, the "simple" solution of keeping a list of all future events with their time performs
/// very well. I haven't seen it be a significant factor in profiles yet.
///
/// We do one small optimization over a plain list. Namely, we keep track of the minimum time
/// currently in the future queue. This allows us do a single scan over all the future events to
/// find the set of next events. During this scan, we can then also find the 2nd minimum timestamp.
#[repr(C)]
#[derive(Clone)]
pub struct Schedule<E: Copy> {
    /// Currently active queue in FIFO order.
    pub active: FfiRing<E>,
    /// The regions after the active region, in order: the region `i + 1` is at index `i`.
    pub regions: FfiBoxSlice<RegionEvents<E>>,
    pub future: FfiVec<Timed<E>>,
    /// The minimum time in `future`. `u64::MAX` if `future` is empty.
    pub next_time: u64,
    pub wake_time: u64,

    pub location: ScheduleLocation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleLocation {
    /// The simulation has not yet started.
    BeforeStart,

    /// The simulation ended a timestep and has not started a new timestep.
    BetweenTimestep,

    /// The simulation started a timestep and has not ended that timestep.
    InTimestep,

    /// The simulation has finished and can no longer run.
    Finish,
}

/// The events and the writes scheduled into a region.
#[repr(C)]
pub struct RegionEvents<E> {
    pub events: FfiVec<E>,
    /// The writes scheduled into the region, in the order they were scheduled.
    pub writes: FfiVec<RegionWrite>,
}

impl<E> RegionEvents<E> {
    pub const EVENTS_OFFSET: usize = offset_of!(Self, events);
    pub const WRITES_OFFSET: usize = offset_of!(Self, writes);

    pub fn is_empty(&self) -> bool {
        self.events.is_empty() && self.writes.is_empty()
    }
}

impl<E: Clone> Clone for RegionEvents<E> {
    fn clone(&self) -> Self {
        Self {
            events: self.events.clone(),
            writes: self.writes.clone(),
        }
    }
}

impl<E> Default for RegionEvents<E> {
    fn default() -> Self {
        Self {
            events: FfiVec::new(),
            writes: FfiVec::new(),
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Timed<E> {
    pub event: E,
    pub time: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Advance {
    /// The active region was filled from the next non-empty regions, and their writes were
    /// applied. The time is unchanged.
    Region,
    /// The active region was filled with the future events at the given time, which becomes the
    /// new current time.
    Timestep,
    /// There are no more events.
    Done,
    /// The next events are past the maximum time. The current time becomes the maximum time.
    MaxTime,
    /// The next events lie before the current time: a delay overflowed.
    TimeOverflow,
    /// An explicit request to finish the simulation.
    Finish,
}
impl Advance {
    pub fn has_no_new_events(self) -> bool {
        matches!(
            self,
            Self::Done | Self::MaxTime | Self::TimeOverflow | Self::Finish
        )
    }
}

impl<E: Copy> Schedule<E> {
    /// The capacity of the active ring for a design with `num_processes` processes.
    pub const fn active_capacity(num_processes: usize) -> usize {
        FfiRing::<E>::capacity_for(num_processes + 1)
    }

    pub fn new(num_processes: usize, num_regions: usize) -> Self {
        Self {
            // See the capacity invariant in the module documentation.
            active: FfiRing::with_capacity(Self::active_capacity(num_processes)),
            regions: (0..num_regions).map(|_| RegionEvents::default()).collect(),
            future: FfiVec::default(),
            next_time: u64::MAX,
            wake_time: u64::MAX,
            location: ScheduleLocation::BeforeStart,
        }
    }

    pub fn extend_active(&mut self, iter: impl Iterator<Item = E>) {
        for e in iter {
            assert!(
                self.active.len() < self.active.capacity(),
                "active region overflow"
            );
            self.active.push(e);
        }
    }

    #[inline(always)]
    pub fn push_active(&mut self, e: E) {
        self.active.push(e);
    }

    #[inline(always)]
    pub fn pop_active(&mut self) -> Option<E> {
        self.active.pop()
    }

    #[inline(always)]
    pub fn push_future(&mut self, event: E, time: u64) {
        self.next_time = self.next_time.min(time);
        self.future.push(Timed { event, time });
    }

    /// Refill the empty active region from the schedule.
    pub fn advance(
        &mut self,
        state: &mut RuntimeState,
        watchers: &WatchTable<E>,
        listeners: &mut Listeners<E>,
        plugins: &mut Plugins,
        txs: &mut Transactions,
        turn: &mut TurnState,
    ) -> Advance {
        debug_assert_eq!(self.location, ScheduleLocation::InTimestep);
        debug_assert!(self.active.is_empty());

        loop {
            // Delta Cycle loop.
            loop {
                if plugins.any.contains(PluginHooks::END_DELTA) {
                    plugins.end_delta(state, watchers, listeners, self, txs, turn);
                    if turn.finish {
                        return Advance::Finish;
                    }

                    // A plugin may have woken a listener.
                    if !self.active.is_empty() {
                        return Advance::Region;
                    }

                    // A plugin may have written a signal without waking anything. This creates a new
                    // delta cycle for plugins to look at.
                    //
                    // @Performance. This is quite expensive as it needs to scan the dirty words.
                    if !txs.has_no_transactions() {
                        continue;
                    }
                }

                let Some(index) = self.regions.iter().position(|region| !region.is_empty()) else {
                    break;
                };

                let events = &mut self.regions[index].events;
                self.active.replace_with_slice(events.as_slice());
                events.clear();
                watchers.layout().commit_region_writes(
                    index,
                    &mut state.heap.0,
                    listeners,
                    self,
                    &mut state.last_active_time,
                    state.time,
                    txs,
                );

                if !self.active.is_empty() {
                    return Advance::Region;
                }
            }

            if plugins.any.contains(PluginHooks::END_TIMESTEP) {
                plugins.end_timestep(state, watchers, listeners, self, txs, turn);
                if turn.finish {
                    return Advance::Finish;
                }
                if !self.active.is_empty() {
                    return Advance::Region;
                }
            }
            self.location = ScheduleLocation::BetweenTimestep;

            let target_time = cmp::min(self.wake_time, self.next_time);

            // Stop if there are no more events.
            if target_time == u64::MAX && self.future.is_empty() {
                return Advance::Done;
            }

            // Stop if we reach the maximum time. Time never moves backwards, even if the limit has
            // already passed.
            let max_time = cmp::max(turn.max_time, state.time);
            if target_time > max_time {
                state.time = max_time;
                return Advance::MaxTime;
            }

            // Events are scheduled at `time + delay`. Delays saturate to `u64::MAX`, at which no
            // event can be scheduled, and the add wraps, so an overflow shows up as an event before
            // the current time.
            if target_time == u64::MAX || target_time < state.time {
                return Advance::TimeOverflow;
            }

            if self.wake_time == target_time {
                self.wake_time = u64::MAX;
            }

            if self.next_time == target_time {
                debug_assert!(!self.future.is_empty());

                // Take all the events with the next minimum time and find the new minimum.
                let target = self.next_time;
                let mut next_time = u64::MAX;

                let base = self.future.as_mut_ptr();
                let mut src = base;
                let mut dst = base;
                // The ring is empty, so it restarts at slot 0 and is filled linearly.
                let act_base = self.active.as_mut_ptr();
                let mut act = act_base;

                for _ in 0..self.future.len() {
                    debug_assert!(
                        unsafe { act.offset_from(act_base) as usize } < self.active.capacity()
                    );

                    // SAFETY: `src` stays within the `future.len()` initialized elements, and `dst` never
                    // passes `src`. `act` stays within the capacity of `active` (see the capacity
                    // invariant): at most one future event per process is taken, and the capacity has
                    // room for one more.
                    let te = unsafe { src.read() };
                    let take = te.time == target;

                    // Branchless: always write, advance conditionally.
                    unsafe { act.write(te.event) };
                    unsafe { dst.write(te) };
                    act = unsafe { act.add(usize::from(take)) };
                    dst = unsafe { dst.add(usize::from(!take)) };
                    src = unsafe { src.add(1) };

                    next_time = next_time.min(if take { u64::MAX } else { te.time });
                }

                // SAFETY: Exactly these prefixes were written above.
                unsafe {
                    self.active.set_linear(act.offset_from(act_base) as usize);
                    self.future.set_len(dst.offset_from(base) as usize);
                }
                self.next_time = next_time;
            }

            state.time = target_time;
            plugins.begin_timestep(state, watchers, listeners, self, txs, turn);
            self.location = ScheduleLocation::InTimestep;
            if turn.finish {
                return Advance::Finish;
            }
            if !self.active.is_empty() {
                return Advance::Timestep;
            }
        }
    }
}
