use vogls_bits::BitsDataRef;
use vogls_bits::SixBitSize;
use vogls_bits::edge::{fv_negedge_u64, fv_posedge_u64};
use vogls_bits::util::mask_size_1to64;
use vogls_codegen::HeapAlignment;
use vogls_ir::{Bits, LogicMode, SCALAR_VSIZE, SignalSlice, VSIZE_64, VectorSize};

use crate::RtSignalKey;
use crate::poke::{PokeCondition, PokeEdge};
use crate::schedule::Schedule;
use crate::transactions::Transactions;
use crate::watch::WatcherShape;
use crate::watch::{Listeners, Site, SiteFlags, WatchLayout};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteTx {
    pub data: u64,
    pub slice: SignalSlice,
}

impl WriteTx {
    /// The write of `bits` to `slice` of a signal in `mode`, and the spill words it reads.
    pub fn from_bits<'a>(
        slice: SignalSlice,
        mode: LogicMode,
        bits: &'a Bits,
        scratch: &'a mut Vec<u64>,
    ) -> (Self, &'a [u64]) {
        assert_eq!(bits.size(), slice.width(), "bits do not fit the slice");
        let width = slice.width();
        let inline = |data| (Self { data, slice }, &[][..]);
        let spilled = |spill| (Self { data: 0, slice }, spill);
        match (mode, bits.as_data_ref()) {
            (LogicMode::TwoValue, BitsDataRef::InlineTv(val)) => inline(val),
            (LogicMode::TwoValue, BitsDataRef::SeparateTv(words)) => spilled(words),
            (LogicMode::TwoValue, BitsDataRef::InlineFv(_, val)) => {
                debug_assert!(!bits.contains_special());
                inline(val)
            }
            (LogicMode::TwoValue, BitsDataRef::SeparateFv(words)) => {
                debug_assert!(!bits.contains_special());
                let val = &words[words.len() / 2..];
                if width > VSIZE_64 {
                    spilled(val)
                } else {
                    inline(val[0])
                }
            }

            (LogicMode::FourValue, BitsDataRef::InlineFv(spc, val)) => inline(spc | (val << 32)),
            (LogicMode::FourValue, BitsDataRef::SeparateFv(words)) => spilled(words),
            // Two-valued bits have no special bits: their spc plane is all ones.
            (LogicMode::FourValue, BitsDataRef::InlineTv(val)) if width.get() <= 32 => {
                inline(mask_size_1to64(width.get()) | (val << 32))
            }
            (LogicMode::FourValue, BitsDataRef::InlineTv(val)) => {
                scratch.clear();
                scratch.extend([mask_size_1to64(width.get()), val]);
                spilled(scratch)
            }
            (LogicMode::FourValue, BitsDataRef::SeparateTv(words)) => {
                scratch.clear();
                scratch.resize(words.len(), u64::MAX);
                if let Some(last_word) = SixBitSize::last_word_size(width) {
                    *scratch.last_mut().unwrap() = last_word.mask(u64::MAX);
                }
                scratch.extend_from_slice(words);
                spilled(scratch)
            }
        }
    }
}

/// Writes `write` to `signal` on the heap and wakes the watches that it triggers.
#[expect(clippy::too_many_arguments)]
pub fn commit<E: Copy>(
    layout: &WatchLayout,
    signal: RtSignalKey,
    write: WriteTx,
    spill: &[u64],
    heap: &mut [u64],
    listeners: &mut Listeners<'_, E>,
    schedule: &mut Schedule<E>,
    last_active_time: &mut [u64],
    time: u64,
    txs: &mut Transactions,
) {
    let site = layout.sites[signal.as_usize()];
    let is_update = match site.mode() {
        LogicMode::TwoValue if write.slice.width() == SCALAR_VSIZE => {
            tv_commit_1(layout, site, write, heap, listeners, schedule)
        }
        LogicMode::TwoValue if write.slice.width() > VSIZE_64 => {
            tv_commit_spill(layout, site, write, spill, heap, listeners, schedule)
        }
        LogicMode::TwoValue => tv_commit_word(layout, site, write, heap, listeners, schedule),
        LogicMode::FourValue if write.slice.width() > VSIZE_64 => {
            fv_commit_spill(layout, site, write, spill, heap, listeners, schedule)
        }
        LogicMode::FourValue => {
            fv_commit_word(layout, site, write, spill, heap, listeners, schedule)
        }
    };
    if !is_update {
        return;
    }
    if site.flags.contains(SiteFlags::LAST_UPDATE) {
        last_active_time[site.lupdt_index as usize] = time;
    }
    if site.flags.contains(SiteFlags::TRANSACTION) {
        txs.push(signal);
    }
}

/// Wakes the watchers of the signal at `site` whose condition the update meets, after the update
/// has changed at least one bit of the signal. `is_condition_met` is asked once for each distinct
/// condition that is not a change of the whole signal.
#[inline(always)]
fn wake_watchers<E: Copy>(
    layout: &WatchLayout,
    site: Site,
    listeners: &mut Listeners<'_, E>,
    schedule: &mut Schedule<E>,
    mut is_condition_met: impl FnMut(&PokeCondition) -> bool,
) {
    if site.flags.shape() == WatcherShape::None {
        return;
    }

    let Some((entries, conditions)) = layout.watchers_slice(site) else {
        listeners.wake(site.watchers, schedule);
        return;
    };

    if site.flags.contains(SiteFlags::ALL_FULL_WATCH) {
        for &watch in entries {
            listeners.wake(watch, schedule);
        }
        return;
    }

    // The conditions are sorted, so equal conditions are adjacent: each is checked once.
    let mut start = 0;
    for group in conditions.chunk_by(|a, b| a == b) {
        let watches = &entries[start..start + group.len()];
        start += group.len();
        if is_condition_met(&group[0]) {
            for &watch in watches {
                listeners.wake(watch, schedule);
            }
        }
    }
}

pub fn tv_commit_1<E: Copy>(
    layout: &WatchLayout,
    site: Site,
    write: WriteTx,
    heap: &mut [u64],
    listeners: &mut Listeners<'_, E>,
    schedule: &mut Schedule<E>,
) -> bool {
    let offset = site.offset + write.slice.lsb() as u64;
    let woff = offset / 64;
    let boff = offset % 64;
    let before = (heap[woff as usize] >> boff) & 1;

    if write.data == before {
        return false;
    }

    wake_watchers(layout, site, listeners, schedule, |condition| {
        if !condition.slice.contains(write.slice.lsb()) {
            return false;
        }

        let is_any = condition.edge == PokeEdge::Any;
        is_any | (((before != 0) & (write.data == 0)) ^ (condition.edge == PokeEdge::Posedge))
    });

    heap[woff as usize] = (heap[woff as usize] & !(1 << boff)) | ((write.data & 1) << boff);

    true
}

pub fn tv_commit_word<E: Copy>(
    layout: &WatchLayout,
    site: Site,
    write: WriteTx,
    heap: &mut [u64],
    listeners: &mut Listeners<'_, E>,
    schedule: &mut Schedule<E>,
) -> bool {
    let offset = site.offset + write.slice.lsb() as u64;
    let before = load_heap_u64(heap, offset, write.slice.width());
    if write.data == before {
        return false;
    }

    wake_watchers(layout, site, listeners, schedule, |condition| {
        if condition.edge == PokeEdge::Any {
            let Some(overlapping) = write.slice.overlapping_slice(condition.slice) else {
                return false;
            };

            let mask = mask_size_1to64(overlapping.width().get());
            let shamt = overlapping.lsb() - write.slice.lsb();
            let prev = mask & (before >> shamt);
            let next = mask & (write.data >> shamt);
            prev != next
        } else {
            if !write.slice.contains(condition.slice.lsb()) {
                return false;
            }

            let shamt = condition.slice.lsb() - write.slice.lsb();
            let prev = before >> shamt;
            let next = write.data >> shamt;
            let prev = prev & 1 != 0;
            let next = next & 1 != 0;
            let is_negedge = matches!(condition.edge, PokeEdge::Negedge);
            (!prev ^ is_negedge) & (next ^ is_negedge)
        }
    });

    store_heap_u64(heap, offset, write.slice.width(), write.data);

    true
}

pub fn tv_commit_spill<E: Copy>(
    layout: &WatchLayout,
    site: Site,
    write: WriteTx,
    spill: &[u64],
    heap: &mut [u64],
    listeners: &mut Listeners<'_, E>,
    schedule: &mut Schedule<E>,
) -> bool {
    debug_assert!(site.offset.is_multiple_of(64));
    let woff = (site.offset / 64) as usize;
    let nwords = site.bit_length.get().div_ceil(64) as usize;
    let nwrtwords = write.slice.width().get().div_ceil(64) as usize;
    let site_words = &heap[woff..woff + nwords];
    let wrt_words = &spill[write.data as usize..write.data as usize + nwrtwords];

    if !is_tv_update(
        site_words,
        write.slice.lsb() as u64,
        wrt_words,
        0,
        write.slice.width(),
    ) {
        return false;
    }

    wake_watchers(
        layout,
        site,
        listeners,
        schedule,
        |condition| match condition.edge {
            PokeEdge::Any => {
                write
                    .slice
                    .overlapping_slice(condition.slice)
                    .is_some_and(|overlapping| {
                        is_tv_update(
                            site_words,
                            overlapping.lsb() as u64,
                            wrt_words,
                            (overlapping.lsb() - write.slice.lsb()) as u64,
                            overlapping.width(),
                        )
                    })
            }
            PokeEdge::Posedge | PokeEdge::Negedge => {
                if !write.slice.contains(condition.slice.lsb()) {
                    return false;
                }

                let prev = site_words[(condition.slice.lsb() / 64) as usize]
                    >> (condition.slice.lsb() % 64);
                let off = condition.slice.lsb() - write.slice.lsb();
                let next = wrt_words[(off / 64) as usize] >> (off % 64);
                let prev = prev & 1 != 0;
                let next = next & 1 != 0;
                let is_negedge = matches!(condition.edge, PokeEdge::Negedge);
                (!prev ^ is_negedge) & (next ^ is_negedge)
            }
        },
    );

    let offset = site.offset + write.slice.lsb() as u64;
    store_heap_words(heap, offset, wrt_words, write.slice.width());

    true
}

pub fn fv_commit_word<E: Copy>(
    layout: &WatchLayout,
    site: Site,
    write: WriteTx,
    spill: &[u64],
    heap: &mut [u64],
    listeners: &mut Listeners<'_, E>,
    schedule: &mut Schedule<E>,
) -> bool {
    let spc_offset = site.offset + write.slice.lsb() as u64;
    let val_offset = HeapAlignment::spc_offset_to_val_offset(site.bit_length, spc_offset);

    let spc_before = load_heap_u64(heap, spc_offset, write.slice.width());
    let val_before = load_heap_u64(heap, val_offset, write.slice.width());

    let (spc_after, val_after) = if write.slice.width().get() > 32 {
        let &[spc, val] = spill[write.data as usize..write.data as usize + 2]
            .try_into()
            .unwrap();
        (spc, val)
    } else {
        (write.data & 0xFFFF_FFFF, write.data >> 32)
    };

    if spc_before == spc_after && val_before == val_after {
        return false;
    }

    wake_watchers(layout, site, listeners, schedule, |condition| {
        if condition.edge == PokeEdge::Any {
            let Some(overlapping) = write.slice.overlapping_slice(condition.slice) else {
                return false;
            };

            let mask = mask_size_1to64(overlapping.width().get());
            let shamt = overlapping.lsb() - write.slice.lsb();
            let spc_prev = mask & (spc_before >> shamt);
            let val_prev = mask & (val_before >> shamt);
            let spc_next = mask & (spc_after >> shamt);
            let val_next = mask & (val_after >> shamt);
            (spc_prev != spc_next) | (val_prev != val_next)
        } else {
            if !write.slice.contains(condition.slice.lsb()) {
                return false;
            }

            let shamt = condition.slice.lsb() - write.slice.lsb();
            let spc_prev = 1 & (spc_before >> shamt);
            let val_prev = 1 & (val_before >> shamt);
            let spc_next = 1 & (spc_after >> shamt);
            let val_next = 1 & (val_after >> shamt);
            if condition.edge == PokeEdge::Posedge {
                fv_posedge_u64(spc_prev, val_prev, spc_next, val_next) != 0
            } else {
                fv_negedge_u64(spc_prev, val_prev, spc_next, val_next) != 0
            }
        }
    });

    store_heap_u64(heap, spc_offset, write.slice.width(), spc_after);
    store_heap_u64(heap, val_offset, write.slice.width(), val_after);

    true
}

pub fn fv_commit_spill<E: Copy>(
    layout: &WatchLayout,
    site: Site,
    write: WriteTx,
    spill: &[u64],
    heap: &mut [u64],
    listeners: &mut Listeners<'_, E>,
    schedule: &mut Schedule<E>,
) -> bool {
    debug_assert!(site.offset.is_multiple_of(64));
    let woff = (site.offset / 64) as usize;
    let nwords = site.bit_length.get().div_ceil(64) as usize * 2;
    let nwrtwords = write.slice.width().get().div_ceil(64) as usize * 2;
    let site_words = &heap[woff..woff + nwords];
    let wrt_words = &spill[write.data as usize..write.data as usize + nwrtwords];

    if !is_fv_update(
        site_words,
        write.slice.lsb() as u64,
        wrt_words,
        0,
        write.slice.width(),
    ) {
        return false;
    }

    wake_watchers(layout, site, listeners, schedule, |condition| {
        match condition.edge {
            PokeEdge::Any => {
                write
                    .slice
                    .overlapping_slice(condition.slice)
                    .is_some_and(|overlapping| {
                        is_fv_update(
                            site_words,
                            overlapping.lsb() as u64,
                            wrt_words,
                            (overlapping.lsb() - write.slice.lsb()) as u64,
                            overlapping.width(),
                        )
                    })
            }
            PokeEdge::Posedge | PokeEdge::Negedge => {
                if !write.slice.contains(condition.slice.lsb()) {
                    return false;
                }

                // Both are the spc plane followed by the val plane, as for `is_fv_update`.
                let (site_spc, site_val) = site_words.split_at(site_words.len() / 2);
                let (wrt_spc, wrt_val) = wrt_words.split_at(wrt_words.len() / 2);
                let bit = |words: &[u64], i: u32| (words[(i / 64) as usize] >> (i % 64)) & 1;

                let lsb = condition.slice.lsb();
                let off = lsb - write.slice.lsb();
                let (spc_prev, val_prev) = (bit(site_spc, lsb), bit(site_val, lsb));
                let (spc_next, val_next) = (bit(wrt_spc, off), bit(wrt_val, off));
                if condition.edge == PokeEdge::Posedge {
                    fv_posedge_u64(spc_prev, val_prev, spc_next, val_next) != 0
                } else {
                    fv_negedge_u64(spc_prev, val_prev, spc_next, val_next) != 0
                }
            }
        }
    });

    let spc_offset = site.offset + write.slice.lsb() as u64;
    let val_offset = HeapAlignment::spc_offset_to_val_offset(site.bit_length, spc_offset);
    let (wrt_spc, wrt_val) = wrt_words.split_at(wrt_words.len() / 2);
    store_heap_words(heap, spc_offset, wrt_spc, write.slice.width());
    store_heap_words(heap, val_offset, wrt_val, write.slice.width());

    true
}

#[inline(always)]
fn load_heap_u64(heap: &[u64], offset: u64, bit_length: VectorSize) -> u64 {
    let woff = offset / 64;
    let boff = offset % 64;
    let mask = mask_size_1to64(bit_length.get());
    if woff >= (offset + bit_length.get() as u64 - 1) / 64 {
        return mask & (heap[woff as usize] >> boff);
    }

    let &[w1, w2] = heap[woff as usize..woff as usize + 2].try_into().unwrap();
    mask & ((w1 >> boff) | (w2 << (64 - boff)))
}

#[inline(always)]
fn store_heap_u64(heap: &mut [u64], offset: u64, bit_length: VectorSize, value: u64) {
    let woff = (offset / 64) as usize;
    let boff = offset % 64;
    let mask = mask_size_1to64(bit_length.get());
    let value = mask & value;
    heap[woff] = (heap[woff] & !(mask << boff)) | (value << boff);
    if boff + bit_length.get() as u64 > 64 {
        // The write crosses into the next word, so `boff` is in `1..64`.
        let shamt = 64 - boff;
        heap[woff + 1] = (heap[woff + 1] & !(mask >> shamt)) | (value >> shamt);
    }
}

fn store_heap_words(heap: &mut [u64], offset: u64, src: &[u64], bit_length: VectorSize) {
    let nfullwords = (bit_length.get() / 64) as usize;
    for (w, &word) in src[..nfullwords].iter().enumerate() {
        store_heap_u64(heap, offset + 64 * w as u64, VSIZE_64, word);
    }
    if let Some(last_word) = SixBitSize::last_word_size(bit_length) {
        let offset = offset + 64 * nfullwords as u64;
        store_heap_u64(heap, offset, last_word.to_vector_size(), src[nfullwords]);
    }
}

pub(crate) fn push_heap_words(
    heap: &[u64],
    offset: u64,
    bit_length: VectorSize,
    out: &mut Vec<u64>,
) {
    let nfullwords = (bit_length.get() / 64) as u64;
    out.extend((0..nfullwords).map(|w| load_heap_u64(heap, offset + 64 * w, VSIZE_64)));
    if let Some(last_word) = SixBitSize::last_word_size(bit_length) {
        let offset = offset + 64 * nfullwords;
        out.push(load_heap_u64(heap, offset, last_word.to_vector_size()));
    }
}

fn is_tv_update(
    target: &[u64],
    target_offset: u64,
    src: &[u64],
    src_offset: u64,
    bit_length: VectorSize,
) -> bool {
    let nfullwords = (bit_length.get() / 64) as usize;
    let last_word = SixBitSize::last_word_size(bit_length);

    if target_offset.is_multiple_of(64) && src_offset.is_multiple_of(64) {
        let twoff = (target_offset / 64) as usize;
        let swoff = (src_offset / 64) as usize;
        if target[twoff..twoff + nfullwords] != src[swoff..swoff + nfullwords] {
            return true;
        }
        return last_word.is_some_and(|last_word| {
            last_word.mask(target[twoff + nfullwords]) != last_word.mask(src[swoff + nfullwords])
        });
    }

    for w in 0..nfullwords as u64 {
        let i = 64 * w;
        if load_heap_u64(target, target_offset + i, VSIZE_64)
            != load_heap_u64(src, src_offset + i, VSIZE_64)
        {
            return true;
        }
    }
    last_word.is_some_and(|last_word| {
        let i = 64 * nfullwords as u64;
        let size = last_word.to_vector_size();
        load_heap_u64(target, target_offset + i, size) != load_heap_u64(src, src_offset + i, size)
    })
}

fn is_fv_update(
    target: &[u64],
    target_offset: u64,
    src: &[u64],
    src_offset: u64,
    bit_length: VectorSize,
) -> bool {
    let (target_spc, target_val) = target.split_at(target.len() / 2);
    let (src_spc, src_val) = src.split_at(src.len() / 2);
    is_tv_update(target_spc, target_offset, src_spc, src_offset, bit_length)
        || is_tv_update(target_val, target_offset, src_val, src_offset, bit_length)
}
