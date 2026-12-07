//! The event schedule shared by the bytecode VM and the Cranelift JIT.
//!
//! The JIT reads and writes the schedule directly by field offset, so every type here is
//! `repr(C)` and built from FFI safe containers.
//!
//! # Capacity invariant
//!
//! A suspended process sits in exactly one place: the active region, one of the other regions,
//! the future events, or a listener. So no queue ever holds more than one event per process.
//! The active region is preallocated with room for all processes plus one and is never replaced,
//! so:
//!
//! - pushing to the active region never needs to grow (the JIT relies on this and skips the
//!   capacity check),
//! - [`Schedule::advance`] can copy a region into the active region without a capacity check,
//! - [`Schedule::advance`] can blindly write one element past the last taken future event.

use vogls_utils::{FfiBoxSlice, FfiVec};

#[repr(C)]
pub struct Schedule<E> {
    pub active: FfiVec<E>,
    pub regions: FfiBoxSlice<FfiVec<E>>,
    pub future: FfiVec<Timed<E>>,
    /// The minimum time in `future`. `u64::MAX` if `future` is empty.
    pub next_time: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Timed<E> {
    pub event: E,
    pub time: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Advance {
    /// The active region was filled from the next non-empty region. The time is unchanged.
    Region,
    /// The active region was filled with the future events at the given time, which becomes the
    /// new current time.
    Timestep(u64),
    /// There are no more events.
    Done,
    /// The next events are past the maximum time. The current time becomes the maximum time.
    MaxTime,
    /// The next events lie before the current time: a delay overflowed.
    TimeOverflow,
}

impl<E: Copy> Clone for Schedule<E> {
    fn clone(&self) -> Self {
        // `FfiVec::clone` keeps the capacity, which preserves the capacity invariant.
        Self {
            active: self.active.clone(),
            regions: self.regions.clone(),
            future: self.future.clone(),
            next_time: self.next_time,
        }
    }
}

impl<E> Schedule<E> {
    pub fn new(num_processes: usize, num_regions: usize) -> Self {
        Self {
            // See the capacity invariant in the module documentation.
            active: FfiVec::with_capacity(num_processes + 1),
            regions: (0..num_regions).map(|_| FfiVec::new()).collect(),
            future: FfiVec::default(),
            next_time: u64::MAX,
        }
    }

    pub fn extend_active(&mut self, iter: impl Iterator<Item = E>) {
        let prev_capacity = self.active.capacity();
        let mut active = std::mem::take(&mut self.active).into_vec();
        active.extend(iter);
        self.active = FfiVec::from_vec(active);

        // Should not grow.
        assert_eq!(self.active.capacity(), prev_capacity);
    }
}

impl<E: Copy> Schedule<E> {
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
    pub fn advance(&mut self, time: u64, max_time: u64, on_timestep: impl FnOnce()) -> Advance {
        debug_assert!(self.active.is_empty());

        for region in self.regions.iter_mut() {
            if !region.is_empty() {
                // SAFETY: A region holds at most one event per process, and the active region
                // has room for all of them (see the capacity invariant).
                unsafe { self.active.extend_from_slice_unchecked(region.as_slice()) };
                region.clear();
                return Advance::Region;
            }
        }

        on_timestep();

        // Stop if there are no more events.
        if self.future.is_empty() {
            return Advance::Done;
        }

        // Future events are scheduled at `time + delay` with a wrapping add, so an overflowing
        // delay shows up as an event before the current time. An event at exactly `u64::MAX` is
        // valid.
        if self.next_time < time {
            return Advance::TimeOverflow;
        }

        // Stop if we reach the maximum time.
        if self.next_time > max_time {
            return Advance::MaxTime;
        }

        // Take all the events with the next minimum time and find the new minimum.
        let target = self.next_time;
        let mut next_time = u64::MAX;

        let base = self.future.as_mut_ptr();
        let mut src = base;
        let mut dst = base;
        let mut act = self.active.as_mut_ptr();

        for _ in 0..self.future.len() {
            debug_assert!(
                unsafe { act.offset_from(self.active.as_ptr()) as usize } < self.active.capacity()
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
            self.active
                .set_len(act.offset_from(self.active.as_ptr()) as usize);
            self.future.set_len(dst.offset_from(base) as usize);
        }
        self.next_time = next_time;

        Advance::Timestep(target)
    }
}
