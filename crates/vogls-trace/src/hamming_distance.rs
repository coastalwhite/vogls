use std::sync::Arc;

use vogls::{
    ElaboratedDesign, FinalizeContext, LogicMode, RtSignalKey, SignalHandle, VSymbol, VectorSize,
};
use vogls_bits::SixBitSize;
use vogls_codegen::{Heap, HeapAlignment};
use vogls_runtime::plugins::PluginHooks;
use vogls_utils::NonMaxU64;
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
        let mut keyed_sites = self
            .handles
            .iter()
            .filter_map(|handle| {
                // A signal that was folded into a constant has no runtime signal and never changes.
                let signal = ctx.handle_map.get(handle)?;
                let heap = ctx.signal_to_heap[signal.key().as_usize()];
                let base = heap.offset.bit_offset as u64;
                let base_bit_length = heap.size;
                let slice = signal.slice();
                let bit_length = slice.map_or(base_bit_length, |s| s.width());
                let bit_offset = slice.map_or(0, |s| s.lsb()) as u64;
                let (spc, val) = match ctx.signal_mode[signal.key().as_usize()] {
                    LogicMode::TwoValue => (None, base + bit_offset),
                    LogicMode::FourValue => (
                        NonMaxU64::new(base + bit_offset),
                        HeapAlignment::spc_offset_to_val_offset(base_bit_length, base + bit_offset),
                    ),
                };
                let site = Site {
                    val,
                    spc,
                    bit_length,
                    count: 1,
                };
                Some((signal.key().as_usize(), site))
            })
            .collect::<Vec<_>>();

        // Group the sites by runtime signal, and merge the sites of aliases that cover the same
        // bits into one site that counts once per alias.
        keyed_sites.sort_unstable_by_key(|(key, site)| {
            (
                *key,
                site.val,
                site.spc.map(NonMaxU64::get),
                site.bit_length,
            )
        });
        let mut sites = Vec::<Site>::with_capacity(keyed_sites.len());
        let mut site_start = vec![0u64; ctx.signal_to_heap.len() + 1];
        let mut last_key = None;
        for (key, site) in keyed_sites {
            if last_key == Some(key)
                && let Some(last) = sites.last_mut()
                && last.covers_same_bits(&site)
            {
                last.count += 1;
                continue;
            }
            last_key = Some(key);
            sites.push(site);
            site_start[key + 1] += 1;
        }
        for i in 1..site_start.len() {
            site_start[i] += site_start[i - 1];
        }

        Box::new(RtHammingDistance {
            running: self.running,
            shadow: None,
            sites: sites.into(),
            site_start: site_start.into(),
            times: Vec::new(),
            distances: Vec::new(),
        })
    }
}

/// The bits of one traced signal on the heap.
#[derive(Clone)]
struct Site {
    /// Bit offset of the value plane.
    val: u64,
    /// Bit offset of the special plane, for a four-valued signal.
    spc: Option<NonMaxU64>,
    bit_length: VectorSize,
    /// The number of traced signals that are aliases of these bits.
    count: u32,
}

impl Site {
    fn covers_same_bits(&self, other: &Site) -> bool {
        self.val == other.val && self.spc == other.spc && self.bit_length == other.bit_length
    }
}

fn calculate_hd(prev: &[u64], next: &[u64], dirty: &mut [u64], sites: &[Site]) -> u64 {
    assert_eq!(prev.len(), next.len());
    assert_eq!(prev.len().div_ceil(64), dirty.len());
    let mut hd = 0u64;
    for site in sites {
        let mut site_hd = 0u64;
        match SixBitSize::from_vector_size(site.bit_length) {
            Some(size) => {
                let val_woff = (site.val / 64) as usize;
                let val_boff = site.val % 64;

                let pw = prev[val_woff] >> val_boff;
                let nw = next[val_woff] >> val_boff;
                let mut word = size.mask(pw ^ nw);
                dirty[val_woff / 64] |= u64::from(word != 0) << (val_woff % 64);

                if let Some(spc) = site.spc {
                    let spc = spc.get();
                    let spc_woff = (spc / 64) as usize;
                    let spc_boff = spc % 64;
                    let pw = prev[spc_woff] >> spc_boff;
                    let nw = next[spc_woff] >> spc_boff;
                    let spc_word = size.mask(pw ^ nw);
                    dirty[spc_woff / 64] |= u64::from(spc_word != 0) << (spc_woff % 64);
                    word |= spc_word;
                }
                site_hd += u64::from(word.count_ones());

                if let Some(snd_word_size) =
                    SixBitSize::new((size as u8).saturating_sub(64 - val_boff as u8))
                {
                    let val_woff = val_woff + 1;
                    let pw = prev[val_woff];
                    let nw = next[val_woff];
                    let mut word = snd_word_size.mask(pw ^ nw);
                    dirty[val_woff / 64] |= u64::from(word != 0) << (val_woff % 64);

                    if let Some(spc) = site.spc {
                        let spc = spc.get();
                        let spc_woff = (spc / 64) as usize + 1;
                        debug_assert_eq!(val_boff, spc % 64);
                        let pw = prev[spc_woff];
                        let nw = next[spc_woff];
                        let spc_word = snd_word_size.mask(pw ^ nw);
                        dirty[spc_woff / 64] |= u64::from(spc_word != 0) << (spc_woff % 64);
                        word |= spc_word;
                    }
                    site_hd += u64::from(word.count_ones());
                }
            }
            None => {
                let mut num_rem_bits = site.bit_length.get();
                let mut val_woff = (site.val / 64) as usize;
                let mut boff = site.val % 64;

                match site.spc {
                    Some(spc) => {
                        let mut spc_woff = (spc.get() / 64) as usize;
                        debug_assert_eq!(boff, spc.get() % 64);
                        while let Some(bit_length) = VectorSize::new(num_rem_bits) {
                            let word_size = SixBitSize::saturate_from_vector_size(bit_length);
                            let mask = word_size.mask(u64::MAX);
                            let pw = prev[val_woff] >> boff;
                            let nw = next[val_woff] >> boff;
                            let val_mask = (pw ^ nw) & mask;
                            let pw = prev[spc_woff] >> boff;
                            let nw = next[spc_woff] >> boff;
                            let spc_mask = (pw ^ nw) & mask;

                            dirty[val_woff / 64] |= u64::from(val_mask != 0) << (val_woff % 64);
                            dirty[spc_woff / 64] |= u64::from(spc_mask != 0) << (spc_woff % 64);
                            site_hd += u64::from((val_mask | spc_mask).count_ones());

                            num_rem_bits -= (64 - boff as u32).min(bit_length.get());
                            val_woff += 1;
                            spc_woff += 1;
                            boff = 0;
                        }
                    }
                    None => {
                        while let Some(bit_length) = VectorSize::new(num_rem_bits) {
                            let word_size = SixBitSize::saturate_from_vector_size(bit_length);
                            let mask = word_size.mask(u64::MAX);
                            let pw = prev[val_woff] >> boff;
                            let nw = next[val_woff] >> boff;
                            let val_mask = (pw ^ nw) & mask;
                            dirty[val_woff / 64] |= u64::from(val_mask != 0) << (val_woff % 64);
                            site_hd += u64::from(val_mask.count_ones());

                            num_rem_bits -= (64 - boff as u32).min(bit_length.get());
                            val_woff += 1;
                            boff = 0;
                        }
                    }
                }
            }
        }
        hd += u64::from(site.count) * site_hd;
    }

    hd
}

/// The runtime half of [`HammingDistancePlugin`].
#[derive(Clone)]
pub struct RtHammingDistance {
    /// Whether timesteps are recorded.
    running: bool,
    /// The heap at the end of the previous timestep, `None` before the first timestep.
    shadow: Option<ShadowHeap>,

    /// The traced sites, grouped by runtime signal.
    sites: Arc<[Site]>,
    /// Per runtime signal, where its sites start in `sites`, with the end as the last entry.
    site_start: Arc<[u64]>,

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
        let heap_sha = shadow.heap.0.as_ref();
        let heap_cur = heap.0.as_ref();

        // Only the sites of a signal that was written can have changed. Every write to a traced
        // signal pushes a transaction, since tracing it marks it as probed.
        let mut distance = 0;
        for tx in txs {
            let key = tx.as_usize();
            let (start, end) = (self.site_start[key], self.site_start[key + 1]);
            let sites = &self.sites[start as usize..end as usize];
            distance += calculate_hd(heap_sha, heap_cur, &mut shadow.dirty, sites);
        }

        #[cfg(debug_assertions)]
        {
            let mut dirty = vec![0; shadow.dirty.len()];
            let all = calculate_hd(heap_sha, heap_cur, &mut dirty, &self.sites);
            assert_eq!(
                distance, all,
                "a traced signal changed without a transaction at time {time}"
            );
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
    fn hooks(&self) -> vogls_runtime::plugins::PluginHooks {
        PluginHooks::END_TIMESTEP
    }

    fn begin_timestep(&mut self, _state: &mut vogls_runtime::RuntimeState) {}
    fn end_delta(&mut self, _state: &mut vogls::runtime::RuntimeState, _txs: &[RtSignalKey]) {}

    fn end_timestep(&mut self, state: &mut vogls::runtime::RuntimeState, txs: &[RtSignalKey]) {
        if !self.running {
            return;
        }
        self.record(state.time, &state.heap, txs);
    }

    fn stop(&mut self, _state: &mut vogls_runtime::RuntimeState) {}
    fn finish(&mut self, state: &mut vogls::runtime::RuntimeState, txs: &[RtSignalKey]) {
        if !self.running || txs.is_empty() {
            return;
        }

        self.record(state.time, &state.heap, txs);
    }
}
