use std::{fmt, io};

use vogls_codegen::Heap;
use vogls_ir::time::TimeFormat;
use vogls_utils::{TableKey, new_table_key};
use vogls_world::WorldError;

pub mod commit;
pub mod plugins;
pub mod plusargs;
pub mod poke;
pub mod random;
pub mod readmem;
pub mod region_writes;
pub mod schedule;
pub mod schedule_flags;
pub mod state;
pub mod transactions;
pub mod watch;

new_table_key! { pub struct RtSignalKey; }

/// An error that ends the simulation.
///
/// The backends store it in their cold context when it occurs, stop the simulation and report it
/// once the run returns.
#[derive(Debug)]
pub enum RuntimeError {
    ReadMem(readmem::ReadMemError),
    World(WorldError),
    /// An assertion failed. Its message was written when it failed.
    AssertionFailed,
    VcdSecondFile,
    VcdDumpVarsOverTime,
    /// An event was scheduled beyond the end of time.
    TimeOverflow,
    RestartFinished,
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadMem(err) => err.fmt(f),
            Self::World(err) => err.fmt(f),
            Self::AssertionFailed => f.write_str("assertion failed"),
            Self::VcdSecondFile => f.write_str("VCD opened a second file"),
            Self::VcdDumpVarsOverTime => f.write_str("dumping vars over several simulation times"),
            Self::TimeOverflow => f.write_str("time overflow"),
            Self::RestartFinished => f.write_str("tried to run a finished simulation"),
        }
    }
}

impl std::error::Error for RuntimeError {}

impl From<readmem::ReadMemError> for RuntimeError {
    fn from(err: readmem::ReadMemError) -> Self {
        Self::ReadMem(err)
    }
}
impl From<WorldError> for RuntimeError {
    fn from(err: WorldError) -> Self {
        Self::World(err)
    }
}
impl From<io::Error> for RuntimeError {
    fn from(err: io::Error) -> Self {
        Self::World(err.into())
    }
}

impl RtSignalKey {
    pub fn as_usize(self) -> usize {
        self.get() as usize
    }

    pub fn as_u64(self) -> u64 {
        self.get()
    }

    /// The representation in memory, for code that writes the key directly.
    pub fn to_bits(self) -> u64 {
        self.0.to_bits()
    }
}

/// Counters collected during simulation.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeStatistics {
    /// The number of executed VIR instructions.
    pub vir_instructions: u64,
    /// The number of events taken from the active region and executed.
    pub events: u64,
}

#[derive(Clone)]
pub struct RuntimeState {
    pub heap: Heap,
    pub time: u64,
    pub last_active_time: Vec<u64>,
    pub stats: RuntimeStatistics,
    pub time_format: TimeFormat,
}

impl RuntimeState {
    pub fn new(heap: Heap, lupdt_updated: &[bool], time_format: TimeFormat) -> Self {
        let last_active_time = lupdt_updated
            .iter()
            .map(|updated| if *updated { 0 } else { u64::MAX })
            .collect();
        Self {
            heap,
            time: 0,
            last_active_time,
            stats: RuntimeStatistics::default(),
            time_format,
        }
    }

    pub fn dump_stats(&self, f: &mut impl io::Write) -> io::Result<()> {
        writeln!(f, "Stats:",).unwrap();
        let RuntimeStatistics {
            vir_instructions,
            events,
        } = self.stats;
        writeln!(f, "  # VIR Instructions: {vir_instructions}")?;
        writeln!(f, "  # Events:           {events}")?;
        if events > 0 {
            let per_event = vir_instructions as f64 / events as f64;
            writeln!(f, "  # VIR / Event:      {per_event:.2}")?;
        }
        Ok(())
    }
}
