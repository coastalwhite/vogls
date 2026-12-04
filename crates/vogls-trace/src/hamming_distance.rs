use std::sync::Arc;

use vogls::{ElaboratedDesign, FinalizeContext, LogicMode, RtSignalKey, SignalHandle, VSymbol};
use vogls_bits::SixBitSize;
use vogls_codegen::{Heap, HeapRef};
use vogls_verilog::elaborate::SignalKind;

use crate::query::Query;
use crate::shadow_heap::ShadowHeap;

/// Computes the Hamming distance over the signals in the design, per timestep.
#[derive(Clone)]
pub struct HammingDistancePlugin {
    handles: Vec<SignalHandle>,

    /// Include variable signals during tracing.
    include_vars: bool,
    /// Include net signals during tracing.
    include_nets: bool,

    /// A query for which part of design should be included.
    query: Option<Query>,

    /// Whether the trace records from the start of the simulation, or waits for
    /// [`RtHammingDistance::start`].
    running: bool,
}

impl HammingDistancePlugin {
    fn new_inner(query: Option<impl AsRef<str>>, running: bool) -> Result<Self, ()> {
        let (query, include_vars, include_nets) = match query {
            None => (None, true, true),
            Some(query) => {
                let query = query.as_ref();
                let (query, include_vars, include_nets) =
                    if let Some(query) = query.strip_prefix("var:") {
                        (query, true, false)
                    } else if let Some(query) = query.strip_prefix("net:") {
                        (query, false, true)
                    } else {
                        (query, true, true)
                    };
                let query = Query::new(query)?;
                (Some(query), include_vars, include_nets)
            }
        };
        Ok(Self {
            handles: Vec::new(),
            include_vars,
            include_nets,
            query,
            running,
        })
    }

    /// A trace that records from the start of the simulation.
    pub fn new(query: Option<impl AsRef<str>>) -> Result<Self, ()> {
        Self::new_inner(query, true)
    }

    /// A trace that records nothing until [`RtHammingDistance::start`].
    pub fn stopped(query: Option<impl AsRef<str>>) -> Result<Self, ()> {
        Self::new_inner(query, false)
    }
}

impl vogls::VoglsPlugin for HammingDistancePlugin {
    fn clone(&self) -> Box<dyn vogls::VoglsPlugin> {
        Box::new(Clone::clone(self))
    }

    fn register_handles(&mut self, design: &mut ElaboratedDesign<'_>) {
        let symbols = match &self.query {
            None => design.table().symbol_id_iter().collect::<Vec<_>>(),
            Some(query) => {
                let mut symbols = Vec::new();
                let mut stack = Vec::new();
                let table = design.table();
                let ident_table = design.ident_table();
                query.foreach_symbol(table, ident_table, |sid| {
                    stack.push(sid);
                    while let Some(sid) = stack.pop() {
                        if let VSymbol::Signal(s) = &table[sid].content {
                            match s.kind {
                                SignalKind::Net(_) => {
                                    if self.include_nets {
                                        symbols.push(sid);
                                    }
                                }
                                SignalKind::Variable => {
                                    if self.include_vars {
                                        symbols.push(sid);
                                    }
                                }
                            }

                            continue;
                        }

                        stack.extend(table[sid].children().iter().copied());
                    }
                });
                symbols
            }
        };
        self.handles.extend(
            symbols
                .into_iter()
                .filter_map(|sid| design.get_probe_handle(sid)),
        );
    }

    fn finalize(
        self: Box<Self>,
        ctx: &FinalizeContext<'_>,
    ) -> Box<dyn vogls::runtime::plugins::RuntimePlugin> {
        let mut tracked = vec![false; ctx.signal_to_heap.len()];
        for handle in &self.handles {
            // A signal that was folded into a constant has no runtime signal and never changes.
            if let Some(signal) = ctx.handle_map.get(handle) {
                tracked[signal.key().as_usize()] = true;
            }
        }

        Box::new(RtHammingDistance {
            tracked: tracked.into(),
            signal_to_heap: ctx.signal_to_heap.clone(),
            signal_mode: ctx.signal_mode.clone(),
            running: self.running,
            shadow: None,
            times: Vec::new(),
            distances: Vec::new(),
        })
    }
}

/// The runtime half of [`HammingDistancePlugin`].
#[derive(Clone)]
pub struct RtHammingDistance {
    /// Per runtime signal, whether it counts towards the distance.
    tracked: Arc<[bool]>,
    signal_to_heap: Arc<[HeapRef]>,
    signal_mode: Arc<[LogicMode]>,
    /// Whether timesteps are recorded.
    running: bool,
    /// The heap at the end of the previous timestep, `None` before the first timestep.
    shadow: Option<ShadowHeap>,

    pub times: Vec<u64>,
    pub distances: Vec<u64>,
}

impl RtHammingDistance {
    pub fn is_running(&self) -> bool {
        self.running
    }

    /// Start recording at `time`, with `heap` as the baseline the first distance is taken
    /// against. Whatever was recorded before is discarded.
    pub fn start(&mut self, time: u64, heap: &Heap) {
        self.running = true;
        self.shadow = Some(ShadowHeap::new(heap.clone()));
        self.times.clear();
        self.distances.clear();
        self.times.push(time);
        self.distances.push(0);
    }

    /// Stop recording and take the `(times, distances)` recorded so far.
    pub fn stop(&mut self) -> (Vec<u64>, Vec<u64>) {
        self.running = false;
        self.shadow = None;
        (
            std::mem::take(&mut self.times),
            std::mem::take(&mut self.distances),
        )
    }

    fn record(&mut self, time: u64, heap: &Heap, txs: &[RtSignalKey]) {
        if self.shadow.is_none() {
            self.shadow = Some(ShadowHeap::new(heap.clone()));
            self.times.push(time);
            self.distances.push(0);
            return;
        }
        let shadow = self.shadow.as_mut().unwrap();

        let mut distance = 0u64;

        assert_eq!(shadow.heap.0.len(), heap.0.len());
        let heap_sha = shadow.heap.0.as_ref();
        let heap_cur = heap.0.as_ref();
        for tx in txs {
            let signal = tx.as_usize();
            if !self.tracked[signal] {
                continue;
            }
            let (at, mode) = (self.signal_to_heap[signal], self.signal_mode[signal]);

            let bit_offset = at.offset.bit_offset as u64;

            let woff = (bit_offset / 64) as usize;

            let mut bit_size = at.size.get();
            if mode.is_four_value() {
                bit_size *= 2;
            }

            let min_u64_size = match mode {
                LogicMode::TwoValue => Heap::TV_U64_MIN_SIZE,
                LogicMode::FourValue => Heap::FV_U64_MIN_SIZE,
            };

            if at.size < min_u64_size {
                let boff = bit_offset % 64;
                let whole_size = SixBitSize::new(bit_size as u8).unwrap();
                let whole_mask = whole_size.mask(u64::MAX);
                let wsha = whole_mask & (heap_sha[woff] >> boff);
                let wcur = whole_mask & (heap_cur[woff] >> boff);

                let delta_mask = match mode {
                    LogicMode::TwoValue => wcur ^ wsha,
                    LogicMode::FourValue => {
                        let plane_size = SixBitSize::from_vector_size(at.size).unwrap();
                        let plane_mask = plane_size.mask(u64::MAX);

                        let spc = (wcur & plane_mask) ^ (wsha & plane_mask);
                        let val = (wcur >> plane_size as u32) ^ (wsha >> plane_size as u32);
                        spc | val
                    }
                };
                distance += delta_mask.count_ones() as u64;
            } else if mode.is_two_value() {
                let nwords = at.size.get().div_ceil(64) as usize;
                distance += (woff..woff + nwords)
                    .map(|i| (heap_sha[i] ^ heap_cur[i]).count_ones() as u64)
                    .sum::<u64>();
            } else {
                let nwords = at.size.get().div_ceil(64) as usize;
                distance += (woff..woff + nwords)
                    .map(|i| {
                        let spc = heap_sha[i] ^ heap_cur[i];
                        let val = heap_sha[nwords + i] ^ heap_cur[nwords + i];
                        (spc | val).count_ones() as u64
                    })
                    .sum::<u64>();
            }

            let start = at.offset.bit_offset / 64;
            let mut nwords = at.size.get().div_ceil(64) as usize;
            if at.size >= min_u64_size && mode.is_four_value() {
                nwords *= 2;
            }
            let end = start + nwords;
            for word in start..end {
                shadow.dirty[word / 64] |= 1 << (word % 64);
            }
        }

        shadow.update(heap);

        self.times.push(time);
        self.distances.push(distance);
    }
}

impl vogls::runtime::plugins::RuntimePlugin for RtHammingDistance {
    fn clone(&self) -> vogls::runtime::plugins::RuntimePluginState {
        Box::new(Clone::clone(self))
    }

    fn timestep(&mut self, state: &mut vogls::runtime::RuntimeState, txs: &[RtSignalKey]) {
        if !self.running {
            return;
        }
        self.record(state.time, &state.heap, txs);
    }

    fn finish(&mut self, state: &mut vogls::runtime::RuntimeState, txs: &[RtSignalKey]) {
        if !self.running || txs.is_empty() {
            return;
        }

        self.record(state.time, &state.heap, txs);
    }
}
