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

/// State that lives for a single `run` call.
pub struct TurnState {
    /// Scratch space for draining transactions.
    pub txs_out: Vec<RtSignalKey>,

    pub max_time: u64,

    /// A plugin requested to finish the simulation.
    pub finish: bool,
}

impl<E: Copy> State<E> {
    pub fn stop(&mut self, watch_table: &WatchTable<E>, turn: &mut TurnState) {
        let mut listeners = watch_table.listeners(self.listening.as_mut_slice());
        self.plugins.stop(
            &mut self.runtime,
            watch_table,
            &mut listeners,
            &mut self.schedule,
            turn,
        )
    }

    pub fn finish(&mut self, watch_table: &WatchTable<E>, turn: &mut TurnState) {
        let mut listeners = watch_table.listeners(self.listening.as_mut_slice());
        self.plugins.finish(
            &mut self.runtime,
            watch_table,
            &mut listeners,
            &mut self.schedule,
            &mut self.txs,
            turn,
        );
        self.schedule.location = ScheduleLocation::Finish;
    }
}

impl Default for TurnState {
    fn default() -> Self {
        Self {
            txs_out: Default::default(),
            max_time: u64::MAX,
            finish: false,
        }
    }
}
