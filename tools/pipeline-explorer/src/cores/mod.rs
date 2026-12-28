//! The processors the explorer can trace, each behind the [`Core`] trait.
//!
//! Every core is simulated inside a testbench of its own (`instances/<core>/tb.v`)
//! that declares the memory arrays the program is loaded into and an active-low
//! reset. The plumbing they share lives in [`Testbench`].

use vogls::design::{Arena, RtSignal};
use vogls::frontend::symbol_table::SymbolId;
use vogls::ir::Mode;
use vogls::{
    Bits, Design, DesignState, ElaboratedDesign, HandleOptions, LogicMode, NeverWorld, OptFlags,
    Optimizations, SignalHandle, VectorSize,
};

use crate::TraceError;
use crate::program::{Memory, MemoryMap, ProgramSections};

pub mod hazard3;
pub mod ibex;
pub mod kianv;
pub mod neorv32;
pub mod picorv32;

pub use self::hazard3::{Hazard3, Hazard3Config};
pub use self::ibex::{Ibex, IbexConfig};
pub use self::kianv::KianV;
pub use self::neorv32::Neorv32;
pub use self::picorv32::{PicoRV32Config, PicoRv32};

/// Properties of a core.
pub struct Description {
    /// Name of each pipeline stage.
    pub pipeline_stages: Vec<&'static str>,

    /// Address of the instruction fetched first after reset.
    pub boot: u32,

    pub imem_addr: u32,
    pub imem_size: u32,

    pub dmem_addr: u32,
    pub dmem_size: u32,
}

impl Description {
    /// Where the memories of the core sit in its address space.
    pub fn memory_map(&self) -> MemoryMap {
        MemoryMap {
            boot: self.boot,
            imem: self.imem_addr..self.imem_addr + self.imem_size,
            dmem: self.dmem_addr..self.dmem_addr + self.dmem_size,
        }
    }
}

/// The data the caller asks for, as a bitset. A request is a wish: a core
/// that cannot produce a point simply leaves it out of the result.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct DataPoints(u32);

impl DataPoints {
    pub const PIPELINE: Self = Self(1 << 0);
    pub const REGISTERS: Self = Self(1 << 1);
    pub const SYMBOLS: Self = Self(1 << 2);
    pub const ALL: Self = Self(Self::PIPELINE.0 | Self::REGISTERS.0 | Self::SYMBOLS.0);

    pub const fn empty() -> Self {
        Self(0)
    }
    /// Unknown bits are dropped, so a newer caller cannot confuse us.
    pub const fn from_bits(bits: u32) -> Self {
        Self(bits & Self::ALL.0)
    }
    pub const fn bits(self) -> u32 {
        self.0
    }
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

/// One register's history, as the cycles at which it changed and the value it
/// took at each.
#[derive(Clone, Default)]
pub struct RegisterHistory {
    pub cycles: Vec<u32>,
    pub values: Vec<u32>,
}

/// The integer register file.
pub struct RegisterTrace {
    pub history: Vec<RegisterHistory>,
    /// Cycles recorded so far, which is the cycle a new entry starts at.
    cycle: u32,
}

/// ABI names of the integer registers, in register order.
pub const REGISTER_NAMES: [&str; 32] = [
    "zero", "ra", "sp", "gp", "tp", "t0", "t1", "t2", "s0", "s1", "a0", "a1", "a2", "a3", "a4",
    "a5", "a6", "a7", "s2", "s3", "s4", "s5", "s6", "s7", "s8", "s9", "s10", "s11", "t3", "t4",
    "t5", "t6",
];

impl RegisterTrace {
    pub fn new() -> Self {
        Self {
            history: vec![RegisterHistory::default(); REGISTER_NAMES.len()],
            cycle: 0,
        }
    }

    /// Hands over the history recorded since the last call, cut at cycle
    /// `end`, and starts afresh.
    ///
    /// The next push records every register again, so each piece starts with
    /// the value of every register at its first cycle and reads on its own.
    pub fn take(&mut self, end: u32) -> Vec<RegisterHistory> {
        let mut history = std::mem::replace(
            &mut self.history,
            vec![RegisterHistory::default(); REGISTER_NAMES.len()],
        );
        for hist in &mut history {
            let keep = hist.cycles.partition_point(|&c| c < end);
            hist.cycles.truncate(keep);
            hist.values.truncate(keep);
        }
        history
    }

    /// Records every register at the end of a cycle.
    pub fn push(&mut self, values: impl IntoIterator<Item = u32>) {
        let cycle = self.cycle;
        self.cycle += 1;
        let mut values = values.into_iter();
        for hist in self.history.iter_mut() {
            // Taken even for for registers the core did not report.
            let value = values.next().unwrap_or(0);
            if hist.values.last() != Some(&value) {
                hist.cycles.push(cycle);
                hist.values.push(value);
            }
        }
    }
}

impl Default for RegisterTrace {
    fn default() -> Self {
        Self::new()
    }
}

/// Accumulates one data point across the run.
pub enum DataBuilder {
    Pipeline(PipelineTrace),
    Registers(RegisterTrace),
}

impl DataBuilder {
    /// The builders for everything in `points` that this explorer knows.
    ///
    /// `capacity` is the number of cycles a builder holds before it is
    /// drained.
    pub fn for_points(
        points: DataPoints,
        num_stages: usize,
        text_addr: u32,
        capacity: u32,
    ) -> Vec<Self> {
        let mut out = Vec::new();
        if points.contains(DataPoints::PIPELINE) {
            out.push(Self::Pipeline(PipelineTrace::new(
                text_addr, num_stages, capacity,
            )));
        }
        if points.contains(DataPoints::REGISTERS) {
            out.push(Self::Registers(RegisterTrace::new()));
        }
        out
    }

    pub fn as_pipeline(&mut self) -> Option<&mut PipelineTrace> {
        match self {
            Self::Pipeline(pt) => Some(pt),
            _ => None,
        }
    }

    pub fn as_registers(&mut self) -> Option<&mut RegisterTrace> {
        match self {
            Self::Registers(rt) => Some(rt),
            _ => None,
        }
    }
}

/// What every pipeline stage held, cycle by cycle.
pub struct PipelineTrace {
    /// Address of the first instruction of `.text`.
    text_addr: u32,
    /// One list per stage, one entry per cycle. An entry is the slot of the
    /// instruction in the stage: `0` when the stage is idle, and `n` for the
    /// instruction at `text_addr + 4 * (n - 1)` otherwise.
    pub stage_pcs: Vec<Vec<u32>>,
}

impl PipelineTrace {
    pub fn new(text_addr: u32, num_stages: usize, num_cycles: u32) -> Self {
        Self {
            text_addr,
            stage_pcs: vec![Vec::with_capacity(num_cycles as usize); num_stages],
        }
    }

    /// Records the program counter of the instruction `stage` holds this
    /// cycle, or `None` when the stage is idle.
    pub fn push(&mut self, stage: usize, pc: Option<u32>) {
        // Slots are numbered from the start of `.text`, one per instruction
        // word, as the disassembly of it is.
        let slot = match pc.and_then(|pc| pc.checked_sub(self.text_addr)) {
            Some(offset) => offset / 4 + 1,
            None => 0,
        };
        self.stage_pcs[stage].push(slot);
    }

    /// Hands over the first `len` cycles recorded since the last call, and
    /// starts afresh.
    pub fn take(&mut self, len: usize) -> Vec<Vec<u32>> {
        self.stage_pcs
            .iter_mut()
            .map(|pcs| {
                let capacity = pcs.capacity();
                let mut taken = std::mem::replace(pcs, Vec::with_capacity(capacity));
                taken.truncate(len);
                taken
            })
            .collect()
    }
}

/// The bounds on the associated types let a compiled design be cached and
/// shared between runs, on any thread; see `compile_cached`.
pub trait Core {
    type Design: Send + Sync + 'static;
    /// Copied from the state as compiled at the start of every run.
    type State: Clone + Send + Sync + 'static;
    /// Configuration of the core. A design is compiled once per value.
    type Params: Clone + Eq + Send + Sync + 'static;

    fn description(&self, params: &Self::Params) -> Description;

    /// Compile the design and get handles to signals.
    ///
    /// `points` says what will be collected, so a core only looks up the
    /// signals it is actually going to read.
    fn compile(
        &self,
        params: &Self::Params,
        points: DataPoints,
    ) -> Result<(Self::Design, Self::State), TraceError>;

    /// Run the prologue to start running.
    /// - Reset the RTL design.
    /// - Write the `sections` into memory.
    fn prologue(
        &self,
        design: &Self::Design,
        state: &mut Self::State,
        sections: &ProgramSections,
    ) -> Result<(), TraceError>;

    /// The data points the compiled `design` fills each cycle. Static points,
    /// such as [`DataPoints::SYMBOLS`], are not the core's and are left out.
    ///
    /// Only these get a builder, so a point the design lacks is absent from
    /// the trace rather than reported as zeroes.
    fn points(&self, design: &Self::Design) -> DataPoints;

    /// Iterate a cycle and append this cycle's value to every builder of a
    /// point in [`Core::points`].
    fn iterate_cycle(
        &self,
        design: &Self::Design,
        state: &mut Self::State,
        data: &mut Vec<DataBuilder>,
    ) -> Result<(), TraceError>;

    /// Did the device trap?
    fn is_trapped(&self, design: &Self::Design, state: &Self::State) -> bool;
}

/// Simulation time of one clock cycle of every testbench.
const CYCLE: u64 = 2;
/// How long the core is held in reset.
const RESET_CYCLES: u64 = 10;

/// The instruction memory of every testbench: `reg [31:0] memory [0:255]` at
/// address zero.
const INSTRUCTION_MEMORY_ADDR: u32 = 0;
const INSTRUCTION_MEMORY: u32 = 256 * 4;
/// The data memory of every testbench: 1001 words, from 1 KiB upwards.
const DATA_MEMORY_ADDR: u32 = 1024;
const DATA_MEMORY: u32 = 1001 * 4;

/// `bytes` as a vector of exactly their size.
fn to_bits(bytes: &[u8]) -> Bits {
    let size = VectorSize::new((bytes.len() * 8) as u32).expect("empty memory region");

    // `Bits` is backed by 64-bit words, so the array is padded up to a whole
    // number of words; `from_boxed_slice` masks off the padding.
    let mut words = vec![0u64; bytes.len().div_ceil(8)];
    bytemuck::cast_slice_mut(&mut words)[..bytes.len()].copy_from_slice(bytes);

    Bits::from_boxed_slice(Mode::TwoValue, size, words.into_boxed_slice())
}

/// The simulation state of a [`Testbench`].
pub struct Sim {
    state: DesignState,
    world: NeverWorld,
}

impl Clone for Sim {
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
            // Holds nothing: output goes nowhere and input is empty.
            world: NeverWorld,
        }
    }
}

/// A compiled testbench, with the signals every testbench has.
pub struct Testbench {
    design: Design,
    map: MemoryMap,
    instruction_memory: RtSignal,
    data_memory: RtSignal,
    reset_n: RtSignal,
}

impl Testbench {
    /// Compiles the testbench `tb` from `sources`, with each of `macros`
    /// defined.
    ///
    /// `memories` names the instruction and data memory arrays of the
    /// testbench, which have to be the sizes `description` gives.
    ///
    /// `probe` looks up the signals the core reads, while the design is still
    /// elaborated; resolve them with [`Testbench::resolve`] afterwards.
    fn compile<H>(
        sources: &[&'static str],
        macros: impl IntoIterator<Item = &'static str>,
        reset_n: &str,
        memories: [&str; 2],
        description: &Description,
        probe: impl FnOnce(&mut ElaboratedDesign<'_>, SymbolId) -> H,
    ) -> Result<(Self, Sim, H), TraceError> {
        let mut builder = vogls::DesignBuilder::new();
        let arena = Arena::default();
        let mut world = NeverWorld::new();
        for name in macros {
            builder
                .define_macro(name, "")
                .map_err(|_| TraceError::Build("failed to define macro"))?;
        }
        for source in sources {
            builder
                .add_source_str_in_world(&mut world, *source)
                .map_err(|_| TraceError::Build("failed to tokenize"))?;
        }
        let parsed = builder
            .parse(&arena)
            .map_err(|_| TraceError::Build("failed to parse"))?;
        let mut design = parsed
            .elaborate(LogicMode::TwoValue, Some("tb"))
            .map_err(|_| TraceError::Build("failed to elaborate"))?;

        let root = design.table().roots()[0];
        let [instruction_memory, data_memory] =
            memories.map(|name| signal(&mut design, root, name));
        let reset_n = signal(&mut design, root, reset_n);
        let handles = probe(&mut design, root);

        let mut design = design
            .lower(Vec::new())
            .map_err(|_| TraceError::Build("failed to lower"))?;
        design.optimize(Optimizations {
            rounds: 2,
            flags: OptFlags::ALL,
        });
        #[cfg(feature = "native")]
        let (design, state) = design
            .to_cranelift()
            .map_err(|_| TraceError::Build("failed to compile with cranelift"))?;
        #[cfg(not(feature = "native"))]
        let (design, state) = design
            .to_bytecode()
            .map_err(|_| TraceError::Build("failed to convert to bytecode"))?;

        let instruction_memory = resolve(&design, instruction_memory)?;
        let data_memory = resolve(&design, data_memory)?;
        let reset_n = resolve(&design, reset_n)?;

        // The testbench declares its memories itself, so check them against
        // the sizes the rest of the explorer lays the program out for. The
        // declared type only gives the width of one word; the value the
        // simulator holds covers the whole array.
        let bytes = |memory| design.get_signal(&state, memory).size().get() / 8;
        if bytes(instruction_memory) != description.imem_size {
            return Err(TraceError::Build(
                "the instruction memory of the testbench is not the size the core describes",
            ));
        }
        if bytes(data_memory) != description.dmem_size {
            return Err(TraceError::Build(
                "the data memory of the testbench is not the size the core describes",
            ));
        }

        let testbench = Self {
            map: description.memory_map(),
            instruction_memory,
            data_memory,
            reset_n,
            design,
        };
        Ok((testbench, Sim { state, world }, handles))
    }

    /// The runtime signal of `handle`, which fails if the signal was folded
    /// into a constant.
    pub fn resolve(&self, handle: SignalHandle) -> Result<RtSignal, TraceError> {
        resolve(&self.design, handle)
    }

    /// [`Testbench::resolve`] for each of `handles`.
    pub fn resolve_all<const N: usize>(
        &self,
        handles: [SignalHandle; N],
    ) -> Result<[RtSignal; N], TraceError> {
        let mut signals = [None; N];
        for (signal, handle) in signals.iter_mut().zip(handles) {
            *signal = Some(self.resolve(handle)?);
        }
        Ok(signals.map(Option::unwrap))
    }

    fn run_until(&self, sim: &mut Sim, time: u64) -> Result<(), TraceError> {
        self.design
            .run(&mut sim.state, &mut sim.world, time)
            .map_err(|err| TraceError::Run(err.to_string()))
    }

    fn reset(&self, sim: &mut Sim, sections: &ProgramSections) -> Result<(), TraceError> {
        // `to_sections` keeps every section within its memory, so the copies
        // below stay in bounds.
        let mut instruction = vec![0u8; self.map.imem.len()];
        let mut data = vec![0u8; self.map.dmem.len()];
        for (addr, bytes, memory) in [
            (sections.text_addr, &sections.text, Memory::Instruction),
            (sections.data_addr, &sections.data, Memory::Data),
            (sections.rodata_addr, &sections.rodata, Memory::Data),
        ] {
            if bytes.is_empty() {
                continue;
            }
            let (buffer, base) = match memory {
                Memory::Instruction => (&mut instruction, self.map.imem.start),
                Memory::Data => (&mut data, self.map.dmem.start),
            };
            let offset = (addr - base) as usize;
            buffer[offset..offset + bytes.len()].copy_from_slice(bytes);
        }
        // `.bss` is zero, as is all memory no section writes.

        self.design.set_signal(
            &mut sim.state,
            self.instruction_memory,
            &to_bits(&instruction),
        );
        self.design
            .set_signal(&mut sim.state, self.data_memory, &to_bits(&data));
        self.design
            .set_signal(&mut sim.state, self.reset_n, &false.into());
        let time = sim.state.runtime().time;
        self.run_until(sim, time + CYCLE * RESET_CYCLES)?;
        self.design
            .set_signal(&mut sim.state, self.reset_n, &true.into());
        Ok(())
    }

    /// Advances the simulation by one clock cycle.
    fn step(&self, sim: &mut Sim) -> Result<(), TraceError> {
        let time = sim.state.runtime().time;
        self.run_until(sim, time + CYCLE)
    }

    fn get(&self, sim: &Sim, signal: RtSignal) -> Bits {
        self.design.get_signal(&sim.state, signal)
    }

    fn is_one(&self, sim: &Sim, signal: RtSignal) -> bool {
        self.get(sim, signal).eq_one()
    }

    /// Reads a packed array signal as `count` 32-bit words.
    ///
    /// `reversed` takes element 0 from the top of the vector, which is how
    /// Ibex lays its register file out.
    fn words(&self, sim: &Sim, signal: RtSignal, count: usize, reversed: bool) -> Vec<u32> {
        let bits = self.get(sim, signal);
        let width = VectorSize::new(32).expect("non-zero");
        (0..count)
            .map(|i| {
                let index = if reversed { count - 1 - i } else { i };
                bits.slicez((index as u32) * 32, width)
                    .extract_exact_u32()
                    // An x during reset reads as zero rather than failing the run.
                    .unwrap_or(0)
            })
            .collect()
    }

    /// The program counter `pc` of a stage, when its `active` flag is set.
    fn stage_pc(&self, sim: &Sim, pc: RtSignal, active: RtSignal) -> Option<u32> {
        if self.is_one(sim, active) {
            self.get(sim, pc).extract_exact_u32()
        } else {
            None
        }
    }
}

/// The runtime signal of `handle` in `design`, which fails if the signal was
/// folded into a constant.
fn resolve(design: &Design, handle: SignalHandle) -> Result<RtSignal, TraceError> {
    design
        .resolve_handle(handle)
        .map_err(|_| TraceError::Build("a signal the explorer reads was folded into a constant"))
}

/// The signal `ident` declared in `scope`.
fn signal(design: &mut ElaboratedDesign<'_>, scope: SymbolId, ident: &str) -> SignalHandle {
    let sid = lookup(design, scope, ident);
    design.get_handle(sid, HandleOptions::ReadWrite).unwrap()
}

/// The signal at `path` below `scope`, or `None` when any step is missing.
///
/// Unlike [`signal`] this does not panic, so a core can probe for an optional
/// signal -- one behind a generate block, say -- and drop the data point it
/// feeds when the design does not have it.
fn try_signal(
    design: &mut ElaboratedDesign<'_>,
    scope: SymbolId,
    path: &[&str],
) -> Option<SignalHandle> {
    let (last, scopes) = path.split_last()?;
    let mut sid = scope;
    for step in scopes {
        sid = try_lookup(design, sid, step)?;
    }
    let target = try_lookup(design, sid, last)?;
    design.get_handle(target, HandleOptions::ReadWrite)
}

fn try_lookup(design: &ElaboratedDesign<'_>, scope: SymbolId, ident: &str) -> Option<SymbolId> {
    design
        .table()
        .resolve(scope, design.ident_table().get(ident)?)
}

/// The instance or other symbol `ident` declared in `scope`.
fn lookup(design: &ElaboratedDesign<'_>, scope: SymbolId, ident: &str) -> SymbolId {
    design
        .table()
        .resolve(scope, design.ident_table().get(ident).unwrap())
        .unwrap()
}

/// The names of the `(enabled, name)` macros that are enabled.
fn enabled<const N: usize>(
    macros: [(bool, &'static str); N],
) -> impl Iterator<Item = &'static str> {
    macros
        .into_iter()
        .filter_map(|(enabled, name)| enabled.then_some(name))
}
