//! The command-line interface of Vogls, for the `vogls` executable and the Python package.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::read_to_string;
use std::io::{BufWriter, Write as _, stdout};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use clap::Parser;
use vogls::design::Arena;
use vogls::ir::LogicMode;
use vogls::ir::optimize::OptFlags;
use vogls::runtime::RuntimeStatistics;
use vogls::utils::TimerStack;
use vogls::{
    DesignBuilder, DesignBuilderError, Optimizations, ParseErrorReason, ParserOptions, StdWorld,
    VirDesignBuilder,
};

#[derive(clap::Parser, Debug)]
#[command(version, about, long_about = None)]
struct Args {
    #[arg(value_name = "FILE|+PLUSARG")]
    inputs: Vec<OsString>,

    #[arg(long)]
    vir: bool,

    #[arg(short = 'm', long = "top-level-module")]
    top_level_module: Option<String>,

    #[arg(long)]
    itrace: bool,
    #[arg(long)]
    stats: bool,
    #[arg(long)]
    debug_symbols: bool,

    #[arg(long = "emit-hierarchy")]
    emit_hierarchy: bool,
    #[arg(long = "emit-unoptimized-ir")]
    emit_unoptimized_ir: bool,
    #[arg(long = "emit-ir")]
    emit_ir: bool,
    #[arg(long = "emit-vm")]
    emit_vm: bool,
    #[arg(long = "emit-clif")]
    emit_clif: bool,
    #[arg(long = "emit-disasm")]
    emit_disasm: bool,
    #[arg(long = "emit-process-stats")]
    emit_process_stats: bool,

    #[arg(long = "no-run")]
    no_run: bool,
    #[arg(short, long, default_value_t = u64::MAX)]
    time: u64,

    #[arg(long)]
    drive_graph_rounds: Option<usize>,

    #[arg(long = "opt-rounds", default_value_t = 0)]
    opt_rounds: u8,
    #[arg(long = "fv-logic", short = 'F')]
    four_value_logic: bool,

    #[arg(long = "vcd")]
    vcd: Option<PathBuf>,
    /// An SDF file to annotate, as `[SCOPE=]FILE`.
    ///
    /// `SCOPE` is the hierarchical name of the module instance that the file applies to (e.g.
    /// `tb.dut`), the top-level module by default. Can be given more than once; later files
    /// override earlier ones.
    #[arg(long = "sdf", value_name = "[SCOPE=]FILE")]
    sdf: Vec<String>,

    /// Define a macro for all the sources, as with `` `define NAME VALUE``. Without `=VALUE`, the
    /// macro is empty. Can be given more than once.
    #[arg(short = 'D', value_name = "NAME[=VALUE]")]
    defines: Vec<String>,

    #[arg(short = 'C')]
    compile: bool,
    #[arg(long)]
    output_source: Option<PathBuf>,
    #[arg(long)]
    timings: bool,
    /// Redirect captured performance metrics, including `--timings` and `--stats`, into a JSON
    /// report.
    #[arg(long, value_name = "FILE")]
    report_json: Option<PathBuf>,

    #[arg(long)]
    no_constant_propagation: bool,
    #[arg(long)]
    no_deadcode_elimination: bool,
    #[arg(long)]
    no_common_subexpr_elim: bool,
    #[arg(long)]
    no_peephole_optimization: bool,
    #[arg(long)]
    no_merge_lone_jump_targets: bool,
    #[arg(long)]
    no_remove_empty_temporal_regions: bool,

    #[arg(short = 'I', long = "include-dir")]
    include_dirs: Vec<PathBuf>,

    #[arg(long)]
    no_cadence_ifnone_edge: bool,
    #[arg(long)]
    no_data_sourceless_edge_path: bool,

    #[arg(long)]
    print_vm_map: bool,

    #[arg(long = "profile")]
    profile: Option<PathBuf>,

    #[arg(long)]
    no_warnings: bool,

    /// Optimize the drive graph of the nets, e.g. by aliasing nets.
    #[arg(
        long,
        value_name = "yes|no",
        default_value = "yes",
        value_parser = parse_yes_no,
        action = clap::ArgAction::Set
    )]
    drive_opt: bool,

    #[arg(long)]
    emit_unoptimized_drive_graph: bool,
    #[arg(long)]
    emit_drive_graph: bool,

    /// Runs the VPI application in LIB alongside the simulation, e.g. cocotb's
    /// `libcocotbvpi_icarus.so`.
    #[cfg(feature = "vpi")]
    #[arg(long = "vpi", value_name = "LIB")]
    vpi: Vec<PathBuf>,

    /// Makes the signals whose full hierarchical name matches GLOB writable through VPI, where
    /// `*` matches any characters of a name and `?` one. A `*` at the start or the end of GLOB also
    /// matches any number of scopes. Write a `.` in an escaped identifier as `\.`. The ports of the top-level module are always writable.
    #[cfg(feature = "vpi")]
    #[arg(long = "vpi-writable", value_name = "GLOB")]
    vpi_writable: Vec<String>,
}

/// Parses a `yes` or `no` flag value.
fn parse_yes_no(value: &str) -> Result<bool, String> {
    match value {
        "yes" => Ok(true),
        "no" => Ok(false),
        _ => Err(format!("expected `yes` or `no`, got `{value}`")),
    }
}

/// The flag that rejects the syntax a parse error is about, if any.
fn parse_error_flag(reason: &ParseErrorReason) -> Option<&'static str> {
    match reason {
        ParseErrorReason::IfnoneEdgeSensitivePath => Some("--no-cadence-ifnone-edge"),
        ParseErrorReason::DataSourcelessEdgePath => Some("--no-data-sourceless-edge-path"),
        ParseErrorReason::MissingToken => None,
        ParseErrorReason::UnexpectedToken(_) => None,
        ParseErrorReason::Incomplete(_) => None,
        ParseErrorReason::NoCorresponding(_) => None,
        ParseErrorReason::NotFound(_) => None,
        ParseErrorReason::LeftoverTokens => None,
    }
}

/// Runs the command line `args`, which starts with the name of the program, and returns the exit
/// code.
pub fn main(args: impl IntoIterator<Item = OsString>) -> i32 {
    let args: Vec<OsString> = args.into_iter().collect();
    let code = match Args::try_parse_from(&args) {
        Ok(parsed) => match run(parsed, &args) {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("Error: {err:?}");
                1
            }
        },
        // This is also the output of `--help` and `--version`.
        Err(err) => {
            _ = err.print();
            err.exit_code()
        }
    };
    // Rust only flushes the standard output at the exit of its own executables, and not for a
    // library in another process.
    _ = stdout().flush();
    code
}

/// Runs the parsed arguments. A VPI application sees them as `raw_args`.
#[cfg_attr(not(feature = "vpi"), expect(unused_variables))]
fn run(args: Args, raw_args: &[OsString]) -> Result<(), Box<dyn std::error::Error>> {
    let Args {
        inputs,
        vir,
        top_level_module,
        itrace,
        stats,
        debug_symbols,
        emit_hierarchy,
        emit_unoptimized_ir,
        emit_ir,
        emit_vm,
        emit_clif,
        emit_disasm,
        emit_process_stats,
        no_run,
        time,
        opt_rounds,
        four_value_logic,
        vcd,
        sdf,
        defines,
        compile,
        output_source,
        timings,
        report_json,
        no_constant_propagation,
        no_deadcode_elimination,
        no_common_subexpr_elim,
        no_peephole_optimization,
        no_merge_lone_jump_targets,
        no_remove_empty_temporal_regions,
        print_vm_map,
        include_dirs,
        no_cadence_ifnone_edge,
        no_data_sourceless_edge_path,
        profile,
        no_warnings,
        emit_unoptimized_drive_graph,
        emit_drive_graph,
        drive_graph_rounds,
        drive_opt,
        #[cfg(feature = "vpi")]
        vpi,
        #[cfg(feature = "vpi")]
        vpi_writable,
    } = args;
    let logic_mode = if four_value_logic {
        LogicMode::FourValue
    } else {
        LogicMode::TwoValue
    };

    let mut plusargs = Vec::new();
    let mut path = Vec::new();
    for input in inputs {
        if input.as_encoded_bytes().first() == Some(&b'+') {
            let mut s = input
                .into_string()
                .map_err(|s| format!("plusarg `{}` is not valid UTF-8", s.to_string_lossy()))?;
            s.remove(0);
            plusargs.push(s);
        } else {
            path.push(PathBuf::from(input));
        }
    }

    let mut timers = TimerStack::new(timings);
    let mut world = StdWorld::new();
    world.plusargs = plusargs;

    timers.start("preparation");
    let mut lowered = if vir {
        let content = read_to_string(&path[0])?;
        let mut builder = VirDesignBuilder::new(&content);
        builder.with_logic_mode(logic_mode);
        builder.parse()?
    } else {
        let mut builder = DesignBuilder::new();
        match logic_mode {
            LogicMode::TwoValue => {
                builder.define_macro("__VOGLS__TWO_VALUE_LOGIC", "")?;
            }
            LogicMode::FourValue => {}
        }
        for define in &defines {
            let (name, value) = define.split_once('=').unwrap_or((define, ""));
            builder
                .define_macro(name, value)
                .map_err(|err| format!("failed to define macro: {err}"))?;
        }
        for include_dir in include_dirs {
            builder.push_include_dir(include_dir);
        }
        builder.parser_options(ParserOptions {
            cadence_ifnone_edge: !no_cadence_ifnone_edge,
            data_sourceless_edge_path: !no_data_sourceless_edge_path,
        });
        timers.timed("tokenization", |_| {
            for path in &path {
                builder.add_source_in_world(&mut world, path)?;
            }
            Result::<_, DesignBuilderError>::Ok(())
        })?;

        let mut arena = Arena::default();
        let design = match timers.timed("parsing", |_| builder.parse(&arena)) {
            Ok(design) => design,
            Err(err) => {
                eprintln!("{err}");
                let mut flags: Vec<_> = err
                    .diagnostics
                    .errors
                    .iter()
                    .filter_map(|(_, reason)| parse_error_flag(reason))
                    .collect();
                flags.sort_unstable();
                flags.dedup();
                for flag in flags {
                    eprintln!("note: remove `{flag}` to accept this");
                }
                return Err("failed to parse".into());
            }
        };

        let mut elaborate = match timers.timed("elaboration", |_| {
            design.elaborate(logic_mode, top_level_module)
        }) {
            Ok(v) => v,
            Err(err) => {
                eprintln!("{err}");
                return Err("failed to elaborate".into());
            }
        };
        if !no_warnings {
            eprint!("{}", elaborate.report_warnings());
        }

        if let Some(vcd) = &vcd {
            elaborate.trace_vcd(vcd.clone());
        }

        if let Some(drive_graph_rounds) = drive_graph_rounds {
            elaborate.drive_graph_rounds = drive_graph_rounds;
        }
        elaborate.drive_graph_opt = drive_opt;

        if emit_unoptimized_drive_graph {
            elaborate.set_unoptimized_fuse_graphs_emit(Arc::new(Mutex::new(stdout())) as _);
        }
        if emit_drive_graph {
            elaborate.set_optimized_fuse_graphs_emit(Arc::new(Mutex::new(stdout())) as _);
        }

        if emit_hierarchy {
            eprintln!("{}", elaborate.display_hierarchy());
        }

        timers.start("annotate SDF");
        for sdf in &sdf {
            let (scope, sdf_path) = match sdf.split_once('=') {
                Some((scope, path)) => (Some(scope), path),
                None => (None, sdf.as_str()),
            };
            if let Err(err) = elaborate.annotate_sdf(sdf_path, scope) {
                eprintln!("{err}");
                return Err("failed to annotate sdf".into());
            }
            if !no_warnings {
                eprint!("{}", elaborate.report_warnings());
            }
        }
        timers.stop();

        timers.start("annotate specify blocks");
        if let Err(err) = elaborate.annotate_specify() {
            eprintln!("{err}");
            return Err("failed to annotate specify".into());
        }
        if !no_warnings {
            eprint!("{}", elaborate.report_warnings());
        }
        timers.stop();

        #[allow(unused_mut)]
        let mut plugins: Vec<Box<dyn vogls::VoglsPlugin>> = Vec::new();
        #[cfg(feature = "vpi")]
        if !vpi.is_empty() {
            let mut libs = Vec::new();
            for path in &vpi {
                // SAFETY: The user asked to run this library as a VPI application. It is unloaded on
                // this thread, after the simulation.
                let lib = unsafe { vogls_vpi::VpiLibrary::load(path) }
                    .map_err(|err| format!("failed to load VPI library: {err}"))?;
                libs.push(lib);
            }
            let args = raw_args
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            // SAFETY: These are the VPI applications that the user asked to run. This process is only
            // the command-line interface, which runs one simulation, from its main thread.
            let plugin = unsafe { vogls_vpi::VpiPlugin::new(libs, vpi_writable, args) };
            plugins.push(Box::new(plugin));
        }

        let lowered = match timers.timed("lower", |_| elaborate.lower(plugins)) {
            Ok(v) => v,
            Err(err) => {
                eprintln!("{err}");
                return Err("failed to lower".into());
            }
        };
        if !no_warnings {
            eprint!("{}", lowered.report_warnings());
        }
        arena.reset();
        lowered
    };

    if emit_unoptimized_ir {
        println!("{}", lowered.emit_ir());
    }

    timers.timed("optimization", |_| {
        let mut flags = OptFlags::ALL;
        flags.set(OptFlags::CONSTANT_PROPAGATION, !no_constant_propagation);
        flags.set(OptFlags::DEADCODE_ELIMINATION, !no_deadcode_elimination);
        flags.set(OptFlags::COMMON_SUBEXPR_ELIM, !no_common_subexpr_elim);
        flags.set(OptFlags::PEEPHOLE, !no_peephole_optimization);
        flags.set(
            OptFlags::MERGE_LONE_JUMP_TARGETS,
            !no_merge_lone_jump_targets,
        );
        flags.set(
            OptFlags::REMOVE_EMPTY_TEMPORAL_REGIONS,
            !no_remove_empty_temporal_regions,
        );
        lowered.optimize(Optimizations {
            rounds: opt_rounds,
            flags,
        });
    });

    if emit_ir {
        println!("{}", lowered.emit_ir());
    }

    if emit_process_stats {
        println!("Process Kind Counts:");
        for (kind, count) in lowered.process_stats().iter() {
            println!("  {kind}: {count}");
        }
    }

    lowered.itrace = itrace;
    lowered.emit_vm = emit_vm;
    lowered.stats = stats;
    lowered.opcode_histogram = stats;
    lowered.debug_symbols = debug_symbols;
    lowered.output_source = output_source.clone();
    lowered.print_vm_map = print_vm_map;
    let emit_writer: Option<Arc<Mutex<dyn std::io::Write + Send + Sync>>> =
        (emit_clif || emit_disasm).then(|| Arc::new(Mutex::new(BufWriter::new(stdout()))) as _);
    lowered.emit_clif = emit_clif.then(|| emit_writer.clone().unwrap());
    lowered.emit_disassembly = emit_disasm.then(|| emit_writer.clone().unwrap());
    lowered.profile = profile;

    let (design, mut state) = if compile {
        #[cfg(feature = "native")]
        {
            timers.timed("cranelift compilation", |_| lowered.to_cranelift())
        }

        #[cfg(not(feature = "native"))]
        {
            return Err("feature `native` is not enabled, cannot compile".into());
        }
    } else {
        timers.timed("bytecode generation", |_| lowered.to_bytecode())
    }?;

    if let Some(writer) = &emit_writer {
        writer.lock().unwrap().flush()?;
    }
    timers.stop(); // "preparation"

    if !no_run {
        timers.start("simulation");
        design
            .run(&mut state, &mut world, time)
            .map_err(|_| "simulation failed")?;
        design.finish(&mut state);
        timers.stop();

        if stats && report_json.is_none() {
            state.runtime().dump_stats(&mut stdout())?;
        }
    }

    if timings && report_json.is_none() {
        timers.print();
    }

    if let Some(path) = &report_json {
        let mut out = String::from("{\"timings\":");
        if timings {
            out.push('[');
            for (i, (depth, name, elapsed)) in timers.finished.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str("{\"name\":\"");
                for c in name.chars() {
                    match c {
                        '"' => out.push_str("\\\""),
                        '\\' => out.push_str("\\\\"),
                        c if u32::from(c) < 0x20 => _ = write!(out, "\\u{:04x}", u32::from(c)),
                        c => out.push(c),
                    }
                }
                // `Display` for `f64` never uses exponent notation, so this is a valid JSON number.
                _ = write!(
                    out,
                    "\",\"depth\":{depth},\"seconds\":{}}}",
                    elapsed.as_secs_f64()
                );
            }
            out.push(']');
        } else {
            out.push_str("null");
        }
        out.push_str(",\"stats\":");
        if stats && !no_run {
            let RuntimeStatistics {
                vir_instructions,
                events,
            } = state.runtime().stats;
            _ = write!(
                out,
                "{{\"vir_instructions\":{vir_instructions},\"events\":{events}}}"
            );
        } else {
            out.push_str("null");
        }
        out.push_str("}\n");
        std::fs::write(path, out)?;
    }

    Ok(())
}
