use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::{fmt, io};

use vogls_bytecode::lower::{LowerBytecodeOptions, lower_process_to_bytecode};
use vogls_bytecode::{BytecodeEncoder, InstructionPtr, Schedule};
use vogls_codegen::lsra::StackTracker;
use vogls_codegen::{HeapAlignment, HeapBuilder, HeapOffset, HeapRef};
use vogls_frontend::ident_table::IdentTable;
use vogls_frontend::symbol_table::FrozenSymbolTable;
#[cfg(feature = "unstable")]
use vogls_ir::ProcessKind;
use vogls_ir::optimize::Optimizations;
use vogls_ir::time::{TimeFormat, TimeResolution};
use vogls_ir::token_range::TokenRange;
use vogls_ir::watchers::WatchMap;
use vogls_ir::{GlobalContext, LogicMode, SCALAR_VSIZE, SignalFlags, SignalKey};
use vogls_runtime::plugins::{Plugins, RuntimePlugin};
use vogls_runtime::schedule_flags::ScheduleFlags;
use vogls_runtime::transactions::Transactions;
use vogls_runtime::watch::WatchLayout;
use vogls_runtime::{RtSignalKey, RuntimeState};
use vogls_utils::{TableKey as _, VgHashMap};
use vogls_verilog::lower::{Diagnostics, WarningsReport};
use vogls_verilog::tokenizer::Tokenized;

use crate::design::{Design, DesignBackend, DesignState, RtSignal};
use crate::plugin::{FinalizeContext, VoglsPlugin};
use crate::symbol::{SignalValue, Symbol};
use crate::{ElaboratedDesign, SignalHandle};

#[derive(Clone)]
pub struct LoweredDesign {
    pub(crate) table: FrozenSymbolTable<Symbol>,
    pub(crate) gl: GlobalContext,
    pub(crate) plugins: Vec<Box<dyn VoglsPlugin>>,
    // @TODO: This is duplicated in the ParsedDesign. Maybe we can somehow, remove this?
    pub(crate) ident_table: IdentTable,
    pub(crate) token_buffer: Tokenized,
    pub(crate) warnings: Vec<(TokenRange, String)>,

    pub itrace: bool,
    pub emit_vm: bool,
    /// Instrument the generated code to collect runtime statistics.
    pub stats: bool,
    /// Run the bytecode VM under the per-opcode counting tracer, which prints a histogram.
    pub opcode_histogram: bool,
    pub debug_symbols: bool,
    pub output_source: Option<PathBuf>,
    pub print_vm_map: bool,
    pub emit_clif: Option<Arc<Mutex<dyn io::Write + Send + Sync>>>,
    pub emit_disassembly: Option<Arc<Mutex<dyn io::Write + Send + Sync>>>,
    pub profile: Option<PathBuf>,
    pub time_resolution: TimeResolution,
}

impl Clone for Box<dyn VoglsPlugin> {
    fn clone(&self) -> Self {
        VoglsPlugin::clone(self.as_ref())
    }
}

pub struct LowerError<'a> {
    pub(crate) design: ElaboratedDesign<'a>,
    pub(crate) diagnostics: Diagnostics,
    #[expect(unused)]
    pub(crate) stage: LowerErrorStage,
}

#[derive(Debug)]
pub(crate) enum LowerErrorStage {
    GlobalItems,
    Modules,
}

impl<'a> fmt::Display for LowerError<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.diagnostics
            .report(&self.design.token_buffer, &self.design.arenas)
            .fmt(f)
    }
}

pub struct EmitDesignIr<'a>(&'a LoweredDesign);
struct CodegenPreparation {
    heap_builder: HeapBuilder,
    signal_to_heap: Arc<[HeapRef]>,
    signal_mode: Arc<[LogicMode]>,
    rt_signal_map: VgHashMap<SignalKey, RtSignalKey>,
    lupdt_indexes: VgHashMap<RtSignalKey, u64>,
    schedule_flags: Vec<ScheduleFlags>,
    plugins: Vec<Box<dyn RuntimePlugin>>,
}

const NUM_REGIONS: u8 = 3;
impl LoweredDesign {
    pub fn report_warnings(&self) -> WarningsReport<'_> {
        WarningsReport::new(&self.warnings, &self.token_buffer)
    }

    pub fn optimize(&mut self, opts: Optimizations) -> &mut Self {
        let processes = self.gl.processes.keys().collect::<Vec<_>>();
        vogls_ir::optimize::optimize_processes(&mut self.gl, &processes, opts);
        self
    }

    pub fn emit_ir<'a>(&'a self) -> EmitDesignIr<'a> {
        EmitDesignIr(self)
    }

    fn prepare_codegen(&mut self) -> CodegenPreparation {
        let mut heap_builder = HeapBuilder::new();
        let mut signal_to_heap = Vec::new();
        let mut signal_mode = Vec::new();
        let mut rt_signal_map = VgHashMap::default();
        let mut lupdt_indexes = VgHashMap::<RtSignalKey, u64>::default();

        let schedule_flags = generate_signals_heap(
            &mut heap_builder,
            &mut rt_signal_map,
            &self.gl,
            &mut signal_to_heap,
            &mut signal_mode,
            self.print_vm_map,
        );
        find_lupdt_signals(&self.gl, &rt_signal_map, &mut lupdt_indexes);
        let signal_to_heap: Arc<[HeapRef]> = signal_to_heap.into();
        let signal_mode: Arc<[LogicMode]> = signal_mode.into();

        let handle_map = VgHashMap::from_iter(self.table.symbol_id_iter().filter_map(|sid| {
            let Symbol::Signal(sym) = &self.table[sid].content else {
                return None;
            };
            let SignalValue::Signal(signal) = &sym.value else {
                return None;
            };
            let (k, slice) = signal.probe_signal();
            let key = rt_signal_map[&k];

            Some((SignalHandle { symbol: sid }, RtSignal { key, slice }))
        }));

        let ctx = FinalizeContext {
            handle_map: &handle_map,
            signal_to_heap: &signal_to_heap,
            signal_mode: &signal_mode,
            time_resolution: self.time_resolution,
            table: &self.table,
            ident_table: &self.ident_table,
            rt_signal_map: &rt_signal_map,
        };
        let plugins: Vec<Box<dyn RuntimePlugin>> = std::mem::take(&mut self.plugins)
            .into_iter()
            .map(|plugin| plugin.finalize(&ctx))
            .collect();

        CodegenPreparation {
            heap_builder,
            signal_to_heap,
            signal_mode,
            rt_signal_map,
            lupdt_indexes,
            schedule_flags,
            plugins,
        }
    }

    pub fn to_bytecode(mut self) -> Result<(Design, DesignState), Box<dyn std::error::Error>> {
        let CodegenPreparation {
            mut heap_builder,
            signal_to_heap,
            signal_mode,
            rt_signal_map,
            lupdt_indexes,
            schedule_flags,
            plugins,
        } = self.prepare_codegen();

        let mut stack_tracker = StackTracker::default();
        let mut bytecode = BytecodeEncoder::default();
        let mut schedule = Schedule::new(self.gl.processes.len(), NUM_REGIONS as usize);
        let watch_map = WatchMap::new(&self.gl.bbs);
        let mut num_stack_words = 0;
        let options = LowerBytecodeOptions {
            emit: self.emit_vm,
            has_plugins: !plugins.is_empty(),
            collect_debug: self.profile.is_some(),
            stats: self.stats,
        };
        let mut debug_info = self
            .profile
            .is_some()
            .then(vogls_bytecode::profile::BytecodeDebugInfo::default);

        let (watch_layout, listening) = WatchLayout::new(
            &self.gl,
            &watch_map,
            &rt_signal_map,
            &signal_to_heap,
            &signal_mode,
            &lupdt_indexes,
            schedule_flags,
            options.has_plugins,
        );
        let mut watch_targets =
            vec![InstructionPtr(u64::MAX); watch_layout.num_watches() as usize].into_boxed_slice();

        for (process_index, process) in self.gl.processes.keys().enumerate() {
            lower_process_to_bytecode(
                process,
                &self.gl,
                &mut stack_tracker,
                &mut heap_builder,
                &mut num_stack_words,
                &watch_map,
                &watch_layout,
                &mut schedule,
                &mut watch_targets,
                &signal_to_heap,
                &rt_signal_map,
                &lupdt_indexes,
                &mut bytecode,
                &options,
                process_index,
                debug_info.as_mut(),
            );
        }
        // Pad so that we can take larger slices without bounds checks failing.
        for _ in 0..16 {
            bytecode.panic();
        }

        let stack_offset = heap_builder.claim_words(num_stack_words) as u64;
        let mut heap = heap_builder.finish();
        let mut lupdt_updated = vec![false; lupdt_indexes.len()];

        for (key, signal) in &self.gl.signals {
            if let Some(initialize) = &signal.initialize {
                let rt_key = rt_signal_map[&key];
                assert_eq!(initialize.size(), signal.size);
                let flags = watch_layout.schedule_flags(rt_key);
                let heap_ref = signal_to_heap[rt_key.as_usize()];
                store_initial_value(&mut heap, heap_ref, signal.mode, flags, initialize);
            }

            if signal.flags.contains(SignalFlags::POKE_T0)
                && let Some(rt_key) = rt_signal_map.get(&key)
                && let Some(lupdt_idx) = lupdt_indexes.get(rt_key)
            {
                lupdt_updated[*lupdt_idx as usize] = true;
            }
        }

        let time_format = TimeFormat::new(self.time_resolution);
        let runtime = RuntimeState::new(heap, &lupdt_updated, time_format);
        let txs = Transactions::new(signal_to_heap.len());
        let plugins = Plugins::new(signal_to_heap.len(), plugins);
        let state = vogls_bytecode::State {
            runtime,
            plugins,
            txs,
            schedule,
            listening,
        };
        let watch_table = watch_layout.with_targets(watch_targets);
        let design = vogls_bytecode::Design {
            bytecode: bytecode.data,
            intrinsics: bytecode
                .intrinsics
                .take_keys()
                .into_iter()
                .map(|v| v.0)
                .collect(),
            watchers: watch_table,
            stack_offset,
            itrace: self.itrace,
            opcode_histogram: self.opcode_histogram,
            profile: self.profile.clone(),
            debug_info: debug_info.map(std::sync::Arc::new),
            time_resolution: self.time_resolution,
        };
        let state = DesignState::Bytecode(state);

        Ok((
            Design {
                gl: self.gl,
                ident_table: self.ident_table,
                elab_table: self.table,
                backend: DesignBackend::Bytecode { design },
                rt_signal_map,
                signal_to_heap,
                signal_mode,
                time_resolution: self.time_resolution,
            },
            state,
        ))
    }

    #[cfg(feature = "native")]
    pub fn to_cranelift(mut self) -> Result<(Design, DesignState), Box<dyn std::error::Error>> {
        use crate::design::{DesignBackend, DesignState};

        let CodegenPreparation {
            mut heap_builder,
            signal_to_heap,
            signal_mode,
            rt_signal_map,
            lupdt_indexes,
            schedule_flags,
            plugins,
        } = self.prepare_codegen();

        let num_plugins = plugins.len();
        let info = vogls_codegen_clif::lower::SignalInfo {
            signal_to_heap: &signal_to_heap,
            rt_signal_map: &rt_signal_map,
            signal_mode: &signal_mode,
            lupdt_indexes: &lupdt_indexes,
            schedule_flags: &schedule_flags,
        };

        let compiled = vogls_codegen_clif::lower::compile(
            &self.gl,
            info,
            &mut heap_builder,
            num_plugins,
            self.stats,
            self.emit_clif,
            self.emit_disassembly,
        )?;

        // Reserve a heap scratch region for wide values too large for a stack
        // slot (sized to the largest TR's spilled footprint); pass its base word
        // offset to codegen so those values are addressed off the heap pointer.
        let scratch_words = vogls_codegen_clif::lower::max_scratch_words(&self.gl);
        let scratch_base_word = if scratch_words > 0 {
            (heap_builder.claim_words(scratch_words) / 64) as u64
        } else {
            0
        };
        let mut heap = heap_builder.finish();

        let (design, listening) =
            compiled.into_design(self.time_resolution, scratch_base_word, NUM_REGIONS);

        let mut lupdt_updated = vec![false; lupdt_indexes.len()];
        for (key, signal) in &self.gl.signals {
            if let Some(initialize) = &signal.initialize {
                let rt_key = rt_signal_map[&key];
                assert_eq!(initialize.size(), signal.size);
                let flags = schedule_flags[rt_key.as_usize()];
                let heap_ref = signal_to_heap[rt_key.as_usize()];
                store_initial_value(&mut heap, heap_ref, signal.mode, flags, initialize);
            }

            if signal.flags.contains(SignalFlags::POKE_T0)
                && let Some(rt_key) = rt_signal_map.get(&key)
                && let Some(lupdt_idx) = lupdt_indexes.get(rt_key)
            {
                lupdt_updated[*lupdt_idx as usize] = true;
            }
        }

        let time_format = vogls_ir::time::TimeFormat::new(self.time_resolution);
        let runtime = vogls_runtime::RuntimeState::new(heap, &lupdt_updated, time_format);
        let plugins = Plugins::new(signal_to_heap.len(), plugins);
        let state = design.new_state(signal_to_heap.len(), listening, runtime, &self.gl, plugins);
        let state = DesignState::Cranelift(state);

        Ok((
            Design {
                gl: self.gl,
                ident_table: self.ident_table,
                elab_table: self.table,
                backend: DesignBackend::Cranelift { design },
                rt_signal_map,
                signal_to_heap,
                signal_mode,
                time_resolution: self.time_resolution,
            },
            state,
        ))
    }

    #[cfg(feature = "unstable")]
    pub fn process_stats(&self) -> LowerStats {
        let mut counts = [0u64; ProcessKind::NUM_KINDS];
        for process in self.gl.processes.values() {
            counts[process.kind as usize] += 1;
        }
        LowerStats(counts)
    }
}

impl<'a> fmt::Display for EmitDesignIr<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for signal in self.0.gl.signals.values() {
            signal.display().fmt(f)?;
            writeln!(f)?;
        }
        writeln!(f)?;
        for process in self.0.gl.processes.values() {
            process.display(&self.0.gl).fmt(f)?;
            writeln!(f)?;
        }
        Ok(())
    }
}

pub fn generate_signals_heap(
    heap_builder: &mut HeapBuilder,
    signal_map: &mut VgHashMap<SignalKey, RtSignalKey>,
    gl: &GlobalContext,
    heap_refs: &mut Vec<HeapRef>,
    signal_mode: &mut Vec<LogicMode>,
    print_mapping: bool,
) -> Vec<ScheduleFlags> {
    let signals = &gl.signals;
    signal_mode.extend(signals.values().map(|s| s.mode));
    signal_map.extend(signals.keys().enumerate().map(|(i, key)| {
        if print_mapping {
            let signal = &signals[key];
            eprintln!("{}: {}", signal.name, i);
        }
        (key, RtSignalKey::from_u64(i as u64).unwrap())
    }));
    heap_refs.resize(
        signals.len(),
        HeapRef {
            offset: HeapOffset { bit_offset: 0 },
            size: SCALAR_VSIZE,
        },
    );

    // The shadows of a signal that writes are scheduled to are claimed with it.
    let schedule_flags = ScheduleFlags::of_signals(gl, signal_map);
    let padding = heap_builder.padding();

    // The claims go from the largest alignment to the smallest, which leaves no padding between
    // items.
    //
    // @Performance: we can do this without looping 7 times.
    for (min_bits, max_bits) in [
        // (1, u32::MAX)
        (33, u32::MAX),
        (17, 32),
        (9, 16),
        (5, 8),
        (3, 4),
        (2, 2),
        (1, 1),
    ] {
        for (i, signal) in signals.values().enumerate() {
            let size = signal.size;
            let mut num_bits = size.get();
            if signal.mode == LogicMode::FourValue {
                num_bits *= 2;
            }

            // If a word signal has a shadow heap locations (e.g. it has an NBA), we may allocate it
            // at double its alignment. This enables more performance comparisons.
            let num_shadows = schedule_flags[i].num_shadows();
            let num_phys_bits = HeapAlignment::num_phys_bits(size, signal.mode).get();
            let is_unit = num_shadows == 1 && num_phys_bits <= 32;
            if is_unit {
                num_bits = 2 * num_phys_bits;
            }

            if (min_bits..=max_bits).contains(&num_bits) {
                heap_refs[i] = heap_builder.claim_with_shadows(signal.mode, size, num_shadows);
            }
        }
    }
    debug_assert_eq!(heap_builder.padding(), padding);
    schedule_flags
}

/// Stores the initial value of a signal on the heap, and in each of its shadows: a shadow starts
/// out equal to its signal.
fn store_initial_value(
    heap: &mut vogls_codegen::Heap,
    signal: HeapRef,
    mode: LogicMode,
    flags: ScheduleFlags,
    value: &vogls_ir::Bits,
) {
    heap.write_bits(value.borrow(), signal.offset, mode);
    for index in 0..flags.num_shadows() {
        let offset = signal.offset.bit_offset as u64;
        let shadow = HeapBuilder::shadow_offset(mode, signal.size, offset, index);
        let shadow = HeapOffset {
            bit_offset: shadow as usize,
        };
        heap.write_bits(value.borrow(), shadow, mode);
    }
}

pub fn find_lupdt_signals(
    gl: &GlobalContext,
    signal_map: &VgHashMap<SignalKey, RtSignalKey>,
    lupdt_indexes: &mut VgHashMap<RtSignalKey, u64>,
) {
    for bb in gl.bbs.values() {
        for i in bb.instrs.iter() {
            if let vogls_ir::Instruction::LastUpdateTime(_, signal) = i {
                let idx = lupdt_indexes.len();
                lupdt_indexes
                    .entry(signal_map[signal])
                    .or_insert(idx as u64);
            }
        }
    }
}

#[cfg(feature = "unstable")]
pub struct LowerStats([u64; ProcessKind::NUM_KINDS]);

#[cfg(feature = "unstable")]
impl LowerStats {
    pub fn iter(&self) -> impl Iterator<Item = (&'static str, u64)> {
        ProcessKind::KINDS
            .iter()
            .map(|k| k.into_static_str())
            .zip(self.0.iter().copied())
    }
}
