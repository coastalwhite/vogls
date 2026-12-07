use vogls_utils::{FfiBoxSlice, FfiRing, FfiVec};

/// The event schedule shared by the bytecode and CLIF backends.
///
/// This is a stratisfied event queue with several regions for the current timestep. The next event
/// is always taken from the `active` queue. If it is empty, the following steps are taken to refill
/// it:
/// 1. If there is a non-empty region in `regions, all the events in the first non-empty region are
///    moved into the `active` queue.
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
pub struct Schedule<E: Copy> {
    /// Currently active queue in FIFO order.
    pub active: FfiRing<E>,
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
        Self {
            active: self.active.clone(),
            regions: self.regions.clone(),
            future: self.future.clone(),
            next_time: self.next_time,
        }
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
            regions: (0..num_regions).map(|_| FfiVec::new()).collect(),
            future: FfiVec::default(),
            next_time: u64::MAX,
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
    pub fn advance(&mut self, time: u64, max_time: u64, on_timestep: impl FnOnce()) -> Advance {
        debug_assert!(self.active.is_empty());

        for region in self.regions.iter_mut() {
            if !region.is_empty() {
                let events = region.as_slice();
                self.active.replace_with_slice(events);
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
        // The ring is empty, so it restarts at slot 0 and is filled linearly.
        let act_base = self.active.as_mut_ptr();
        let mut act = act_base;

        for _ in 0..self.future.len() {
            debug_assert!(unsafe { act.offset_from(act_base) as usize } < self.active.capacity());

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

        Advance::Timestep(target)
    }
}
