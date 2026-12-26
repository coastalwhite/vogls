use std::borrow::Cow;
use std::io::Write as _;
use std::sync::Arc;

use vogls_codegen::HeapRef;
use vogls_frontend::ident_table::IdentTable;
use vogls_frontend::symbol_table::FrozenSymbolTable;
use vogls_ir::time::TimeResolution;
use vogls_ir::{Bits, GlobalContext, LogicMode, SignalKey, SignalSlice, VectorSize};
use vogls_runtime::commit::WriteTx;
use vogls_runtime::plugins::Plugins;
use vogls_runtime::schedule::ScheduleLocation;
use vogls_runtime::state::TurnState;
use vogls_runtime::{RtSignalKey, RuntimeError, RuntimeState};
use vogls_utils::VgHashMap;
pub use vogls_verilog::arena::Arena;
pub use vogls_verilog::elaborate::{VSymbol, VSymbolTable};
pub use vogls_verilog::tokenizer::Macro;
use vogls_world::World;

use crate::elaborated_design::SignalHandle;
use crate::symbol::{SignalSymbol, SignalValue, Symbol};

#[expect(clippy::large_enum_variant)]
pub enum DesignBackend {
    Bytecode {
        design: vogls_bytecode::Design,
    },
    #[cfg(feature = "native")]
    Cranelift {
        design: vogls_codegen_clif::runtime::ClifDesign,
    },
}

pub struct Design {
    pub(crate) gl: GlobalContext,
    #[expect(unused)]
    pub(crate) ident_table: IdentTable,
    pub(crate) elab_table: FrozenSymbolTable<Symbol>,
    pub(crate) backend: DesignBackend,
    pub(crate) rt_signal_map: VgHashMap<SignalKey, RtSignalKey>,
    pub(crate) signal_mode: Arc<[LogicMode]>,
    pub(crate) signal_to_heap: Arc<[HeapRef]>,
    pub(crate) time_resolution: TimeResolution,
}

#[derive(Clone)]
pub enum DesignState {
    Bytecode(vogls_bytecode::State),
    #[cfg(feature = "native")]
    Cranelift(vogls_codegen_clif::runtime::ClifDesignState),
}

impl DesignState {
    pub fn runtime_mut(&mut self) -> &mut RuntimeState {
        match self {
            DesignState::Bytecode(s) => &mut s.runtime,
            #[cfg(feature = "native")]
            DesignState::Cranelift(s) => &mut s.runtime,
        }
    }
    pub fn runtime(&self) -> &RuntimeState {
        match self {
            DesignState::Bytecode(s) => &s.runtime,
            #[cfg(feature = "native")]
            DesignState::Cranelift(s) => &s.runtime,
        }
    }
    pub fn plugins_mut(&mut self) -> &mut Plugins {
        match self {
            DesignState::Bytecode(s) => &mut s.plugins,
            #[cfg(feature = "native")]
            DesignState::Cranelift(s) => &mut s.plugins,
        }
    }
    pub fn plugins(&self) -> &Plugins {
        match self {
            DesignState::Bytecode(s) => &s.plugins,
            #[cfg(feature = "native")]
            DesignState::Cranelift(s) => &s.plugins,
        }
    }

    pub fn schedule_location(&self) -> ScheduleLocation {
        match self {
            DesignState::Bytecode(s) => s.schedule.location,
            #[cfg(feature = "native")]
            DesignState::Cranelift(s) => s.schedule.location,
        }
    }
}

impl Design {
    pub fn run(
        &self,
        state: &mut DesignState,
        world: &mut dyn World,
        time: u64,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let result = match (&self.backend, state) {
            #[cfg(feature = "tailcall")]
            (DesignBackend::Bytecode { design }, DesignState::Bytecode(state)) => {
                design.execute_inner_tailcall(state, time, world)
            }
            #[cfg(not(feature = "tailcall"))]
            (DesignBackend::Bytecode { design }, DesignState::Bytecode(state)) => {
                #[cfg(feature = "profile")]
                if let Some(profile) = &design.profile {
                    return design
                        .execute_with_tracer(
                            &mut vogls_bytecode::profile::SamplingProfiler::new(
                                design.debug_info.clone(),
                                profile.as_path(),
                            ),
                            state,
                            time,
                            world,
                        )
                        .map_err(|err| report(world, err));
                }

                if design.itrace {
                    design.execute_with_tracer(
                        &mut vogls_bytecode::InstructionTracer::new_stderr(),
                        state,
                        time,
                        world,
                    )
                } else if design.opcode_histogram {
                    design.execute_with_tracer(
                        &mut vogls_bytecode::ICountTracer::default(),
                        state,
                        time,
                        world,
                    )
                } else {
                    design.execute(state, time, world)
                }
            }
            #[cfg(feature = "native")]
            (DesignBackend::Cranelift { design }, DesignState::Cranelift(state)) => {
                design.run(state, world, time)
            }

            #[allow(unreachable_patterns)]
            _ => panic!(),
        };
        result.map_err(|err| report(world, err))
    }

    /// End the simulation of `state`: the plugins close the current timestep and write out what
    /// they hold. The state cannot run afterwards. Finishing a finished state does nothing.
    pub fn finish(&self, state: &mut DesignState) {
        if state.schedule_location() == ScheduleLocation::Finish {
            return;
        }

        match (&self.backend, state) {
            (DesignBackend::Bytecode { design }, DesignState::Bytecode(state)) => {
                state.finish(&design.watchers, &mut TurnState::default());
            }
            #[cfg(feature = "native")]
            (DesignBackend::Cranelift { design }, DesignState::Cranelift(state)) => {
                state.finish(design.watchers(), &mut TurnState::default());
            }

            #[allow(unreachable_patterns)]
            _ => panic!(),
        }
    }

    pub fn time_resolution(&self) -> TimeResolution {
        self.time_resolution
    }

    pub fn resolve_handle_sym(&self, signal: SignalHandle) -> &SignalSymbol {
        let Symbol::Signal(symbol) = &self.elab_table[signal.symbol].content else {
            unreachable!();
        };
        symbol
    }

    pub fn resolve_handle(&self, signal: SignalHandle) -> Result<RtSignal, Bits> {
        let signal = self.resolve_handle_sym(signal);
        match &signal.value {
            SignalValue::Signal(signal) => {
                let (key, slice) = signal.probe_signal();
                let key = self.rt_signal_map[&key];
                Ok(RtSignal { key, slice })
            }
            SignalValue::Constant(bits) => Err(bits.clone()),
        }
    }

    /// Writes `bits` to the signal of `handle` from outside of the design.
    ///
    /// The write lasts until a driver of the signal updates it. A net connected by a `tran` is
    /// written through the value it drives into the `tran`, as in Icarus Verilog: the other side
    /// observes the write, and a bit that the net does not drive itself keeps it as one more driver
    /// of the `tran`.
    pub fn write_handle(
        &self,
        state: &mut DesignState,
        handle: SignalHandle,
        bits: &Bits,
    ) -> Result<(), ()> {
        let signal = self.resolve_handle_sym(handle);
        let SignalValue::Signal(refs) = &signal.value else {
            return Err(());
        };
        let (key, slice) = refs.blocking_drive_signal();
        let key = self.rt_signal_map[&key];
        let mut bits = Cow::Borrowed(bits);
        if bits.contains_special() && self.signal_mode[key.as_usize()].is_two_value() {
            bits = Cow::Owned(bits.special_to_zero());
        }
        self.set_signal(state, RtSignal { key, slice }, bits.as_ref());
        Ok(())
    }

    pub fn read_handle(&self, state: &DesignState, handle: SignalHandle) -> Bits {
        match self.resolve_handle(handle) {
            Ok(RtSignal { key, slice }) => {
                let bits = self.get_signal(state, RtSignal { key, slice: None });
                match slice {
                    None => bits,
                    Some(slice) => bits.slicez(slice.lsb(), slice.width()),
                }
            }
            Err(data) => data.clone(),
        }
    }

    pub fn resolve_handle_width(&self, signal: SignalHandle) -> VectorSize {
        self.resolve_handle_sym(signal).ty.bit_length()
    }

    fn get_heap_ref(&self, signal: RtSignalKey) -> HeapRef {
        self.signal_to_heap[signal.as_usize()]
    }

    pub fn set_signal(&self, state: &mut DesignState, signal: RtSignal, bits: &Bits) {
        let heap_ref = self.get_heap_ref(signal.key);
        let mode = self.signal_mode[signal.key.as_usize()];
        let slice = signal
            .slice
            .unwrap_or_else(|| SignalSlice::with_end(heap_ref.size));
        let mut scratch = Vec::new();
        let (write, spill) = WriteTx::from_bits(slice, mode, bits, &mut scratch);

        match (&self.backend, state) {
            (DesignBackend::Bytecode { design }, DesignState::Bytecode(state)) => {
                design.watchers.poke_signal(state, signal.key, write, spill)
            }
            #[cfg(feature = "native")]
            (DesignBackend::Cranelift { design }, DesignState::Cranelift(state)) => design
                .watchers()
                .poke_signal(state, signal.key, write, spill),

            #[allow(unreachable_patterns)]
            _ => unreachable!(),
        }
    }

    pub fn get_signal(&self, state: &DesignState, signal: RtSignal) -> Bits {
        let heap_ref = self.get_heap_ref(signal.key);
        let mode = self.signal_mode[signal.key.as_usize()];
        state
            .runtime()
            .heap
            .load_unaligned_bits(heap_ref, mode)
            .into_owned()
    }

    pub fn emit_ir(&self) -> String {
        let mut s = String::new();
        for process in self.gl.processes.values() {
            use std::fmt::Write;
            writeln!(&mut s, "{}", process.display(&self.gl)).unwrap();
        }
        s
    }
}

#[derive(Clone, Copy)]
pub struct RtSignal {
    pub(crate) key: RtSignalKey,
    pub(crate) slice: Option<SignalSlice>,
}
impl RtSignal {
    pub fn key(&self) -> RtSignalKey {
        self.key
    }
    pub fn slice(&self) -> Option<SignalSlice> {
        self.slice
    }
}

/// Reports the error that ended the simulation on the standard error of `world`.
fn report(world: &mut dyn World, err: RuntimeError) -> Box<dyn std::error::Error> {
    _ = writeln!(world.stderr(), "ERR! {err}");
    err.into()
}
