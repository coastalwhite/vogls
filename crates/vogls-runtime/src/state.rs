use crate::plugins::Plugins;
use crate::schedule::{Schedule, ScheduleLocation};
use crate::transactions::Transactions;
use crate::watch::{Listening, WatchTable};
use crate::{RtSignalKey, RuntimeState};

/// The state of a running design, shared by the bytecode and CLIF backends.
#[derive(Clone)]
pub struct State<E: Copy> {
    pub runtime: RuntimeState,
    pub plugins: Plugins,
    pub txs: Transactions,
    pub schedule: Schedule<E>,
    pub listening: Listening,
}

impl<E: Copy> State<E> {
    pub fn stop(&mut self, watch_table: &WatchTable<E>) {
        let mut listeners = watch_table.listeners(self.listening.as_mut_slice());
        self.plugins.stop(
            &mut self.runtime,
            watch_table,
            &mut listeners,
            &mut self.schedule,
        )
    }

    pub fn finish(&mut self, watch_table: &WatchTable<E>, txs_out: &mut Vec<RtSignalKey>) {
        let mut listeners = watch_table.listeners(self.listening.as_mut_slice());
        self.plugins.finish(
            &mut self.runtime,
            watch_table,
            &mut listeners,
            &mut self.schedule,
            &mut self.txs,
            txs_out,
        );
        self.schedule.location = ScheduleLocation::Finish;
    }
}
