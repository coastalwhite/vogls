use vogls_ir::{SignalSlice, WatchCondition, WatchEdge};

/// The transition a [`PokeCondition`] waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PokeEdge {
    /// Any change of any bit of the slice.
    Any,
    /// A positive edge of the bit.
    Posedge,
    /// A negative edge of the bit.
    Negedge,
}

/// A watch on a slice of a signal, as the runtime checks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PokeCondition {
    pub slice: SignalSlice,
    pub edge: PokeEdge,
}

impl From<WatchCondition> for PokeCondition {
    fn from(condition: WatchCondition) -> Self {
        let edge = match condition.edge {
            WatchEdge::Any { .. } => PokeEdge::Any,
            WatchEdge::Posedge => PokeEdge::Posedge,
            WatchEdge::Negedge => PokeEdge::Negedge,
        };
        Self {
            slice: condition.slice(),
            edge,
        }
    }
}
