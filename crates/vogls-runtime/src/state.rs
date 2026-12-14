use crate::RuntimeState;
use crate::plugins::{RuntimePlugin, RuntimePluginState};
use crate::schedule::Schedule;
use crate::transactions::Transactions;
use crate::watch::Listening;

/// The state of a running design, shared by the bytecode and CLIF backends.
pub struct State<E: Copy> {
    pub runtime: RuntimeState,
    pub plugins: Vec<RuntimePluginState>,
    pub txs: Transactions,
    pub schedule: Schedule<E>,
    pub listening: Listening,
}

impl<E: Copy> Clone for State<E> {
    fn clone(&self) -> Self {
        Self {
            runtime: self.runtime.clone(),
            plugins: self
                .plugins
                .iter()
                .map(|p| RuntimePlugin::clone(p.as_ref()))
                .collect(),
            txs: self.txs.clone(),
            schedule: self.schedule.clone(),
            listening: self.listening.clone(),
        }
    }
}
