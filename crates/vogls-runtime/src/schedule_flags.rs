use vogls_ir::{GlobalContext, Instruction, Region, SignalFlags, SignalKey, VSIZE_64};
use vogls_utils::VgHashMap;

use crate::RtSignalKey;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub struct ScheduleFlags(u64);

impl ScheduleFlags {
    /// There are no non-scheduled drives.
    pub const MIRRORS: u64 = 1 << 0;
    /// All scheduled writes commit the entire signal.
    pub const WHOLE: u64 = 1 << 1;
    /// The bit of the region `r` is `REGION_SHIFT + r`: writes are scheduled into that region.
    pub const REGION_SHIFT: u32 = 32;

    #[inline(always)]
    pub fn mirrors(self) -> bool {
        self.0 & Self::MIRRORS != 0
    }

    #[inline(always)]
    pub fn whole(self) -> bool {
        self.0 & Self::WHOLE != 0
    }

    #[inline(always)]
    fn regions(self) -> u32 {
        (self.0 >> Self::REGION_SHIFT) as u32
    }

    #[inline(always)]
    pub fn num_shadows(self) -> u32 {
        self.regions().count_ones()
    }

    #[inline(always)]
    pub fn shadow_index(self, region: Region) -> u32 {
        let region = region as u32;
        debug_assert!(self.regions() & (1 << region) != 0);
        (self.regions() & ((1 << region) - 1)).count_ones()
    }

    #[inline(always)]
    pub fn shadow_index_of_schedule_region(self, index: usize) -> u32 {
        let region = index as u32 + 1;
        debug_assert!(self.regions() & (1 << region) != 0);
        (self.regions() & ((1 << region) - 1)).count_ones()
    }

    pub fn of_signals(
        gl: &GlobalContext,
        rt_signal_map: &VgHashMap<SignalKey, RtSignalKey>,
    ) -> Vec<Self> {
        const { assert!(Region::ALL.len() <= 32) };

        let mut flags = vec![Self(0); rt_signal_map.len()];
        // The signals that something other than a scheduled write changes.
        let mut is_driven = vec![false; rt_signal_map.len()];
        for (signal, rt_signal) in rt_signal_map {
            if gl.signals[*signal].flags.contains(SignalFlags::EXT_DRIVE) {
                is_driven[rt_signal.as_usize()] = true;
            }
        }
        for bb in gl.bbs.values() {
            for instr in &bb.instrs {
                match instr {
                    Instruction::Drive(_, signal, ..) => {
                        is_driven[rt_signal_map[signal].as_usize()] = true;
                    }
                    Instruction::ScheduleDrive(_, signal, .., region) => {
                        let region = Self::REGION_SHIFT + *region as u32;
                        flags[rt_signal_map[signal].as_usize()].0 |= 1 << region;
                    }
                    Instruction::Intrinsic(_, op, _) => op.for_each_write_signal(|signal| {
                        is_driven[rt_signal_map[&signal].as_usize()] = true;
                    }),
                    _ => {}
                }
            }
        }

        for (signal, rt_signal) in rt_signal_map {
            let flags = &mut flags[rt_signal.as_usize()];
            if flags.num_shadows() == 1 && !is_driven[rt_signal.as_usize()] {
                flags.0 |= Self::MIRRORS;
                if gl.signals[*signal].size <= VSIZE_64 {
                    flags.0 |= Self::WHOLE;
                }
            }
        }
        flags
    }
}
