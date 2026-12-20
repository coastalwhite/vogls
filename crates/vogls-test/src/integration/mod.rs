use serde::Deserialize;
use std::error::Error;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output};
use vogls::design::{Arena, Macro};
use vogls::{
    Design, DesignBuilder, DesignState, LogicMode, OptFlags, Optimizations, StdWorldCaptured,
};

use crate::{ANSI_END, ANSI_GREEN, ANSI_RED, Backend};

#[derive(clap::Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct IntegrationArgs {
    #[command(flatten)]
    selection: Selection,

    #[arg(short = 'n', long, default_value_t = 0)]
    num_threads: usize,

    /// Dump a VCD trace of each run to this path.
    #[arg(long)]
    vcd: Option<String>,

    /// Run each test by invoking this `vogls` CLI binary instead of compiling it in-process.
    #[arg(long, value_name = "PATH")]
    cli: Option<PathBuf>,
}

/// Which integration tests and configurations to run.
#[derive(clap::Args, Debug)]
pub struct Selection {
    name: Option<String>,

    #[arg(short, long)]
    filter: Option<String>,

    #[arg(short = 'B', long)]
    bytecode: bool,
    #[arg(short = 'C', long)]
    cranelift: bool,

    #[arg(short = 'T', long)]
    two_value: bool,
    #[arg(short = 'F', long)]
    four_value: bool,

    #[arg(short = 'O', long)]
    optimized: bool,
}

/// One integration test (one `test.toml`) with its selected configurations.
pub struct CollectedTest {
    pub name: String,
    pub test_toml: PathBuf,
    /// The reason the test is skipped. A skipped test has no configurations.
    pub skip: Option<String>,
    /// The `bench` flag of the `test.toml`.
    pub bench: bool,
    pub configs: Vec<Test>,
}

#[derive(Deserialize)]
#[serde(remote = "LogicMode")]
enum LogicModeDef {
    #[serde(rename = "two-valued")]
    TwoValue,
    #[serde(rename = "four-valued")]
    FourValue,
}

fn opt_logic_mode<'de, D>(d: D) -> Result<Option<LogicMode>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    LogicModeDef::deserialize(d).map(Some)
}

#[derive(Deserialize)]
pub struct TestConfig {
    name: String,
    top_module: String,
    sources: Vec<String>,
    defines: Vec<String>,
    #[serde(default)]
    include_dirs: Vec<String>,
    #[serde(default, deserialize_with = "opt_logic_mode")]
    mode: Option<LogicMode>,
    output: Option<String>,
    #[serde(default)]
    opt_rounds: Vec<u8>,
    /// Skip this test, with the reason why (e.g. it does not terminate yet).
    skip: Option<String>,
    /// Whether `vogls-test bench` runs this test by default. Required so every new test makes an
    /// explicit choice; tests that finish in microseconds only add noise to a benchmark run.
    bench: bool,
}

pub struct Test {
    name: String,
    test_toml: PathBuf,
    top_module: String,
    sources: Vec<String>,
    defines: Vec<String>,
    include_dirs: Vec<String>,
    output: Option<String>,
    pub optimizations: Optimizations,
    pub mode: LogicMode,
    pub backend: Backend,
}

impl Test {
    pub fn display_name(&self) -> String {
        let name = &self.name;
        let mode_str = match self.mode {
            LogicMode::TwoValue => "tv",
            LogicMode::FourValue => "fv",
        };
        let opt_rounds = self.optimizations.rounds;
        let backend_str = match self.backend {
            Backend::Bytecode => "bytecode",
            Backend::Cranelift => "clif",
        };
        format!("{name}[{backend_str},{mode_str},O{opt_rounds}]")
    }
}

fn collect_tests() -> Result<Vec<PathBuf>, Box<dyn Error + Send + Sync>> {
    let manifest_path = env!("CARGO_WORKSPACE_DIR");
    let tests_dir = Path::new(manifest_path).join("tests");

    let walker = std::fs::read_dir(&tests_dir)?;
    let mut tests = Vec::new();
    let mut walkers = vec![walker];
    while let Some(mut w) = walkers.pop() {
        let Some(entry) = w.next() else {
            continue;
        };

        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            let walker = std::fs::read_dir(entry.path())?;
            walkers.push(w);
            walkers.push(walker);
            continue;
        } else if file_type.is_file() && entry.file_name().as_encoded_bytes() == b"test.toml" {
            let path = entry.path();
            tests.push(path.to_path_buf());
        }
        walkers.push(w);
    }
    Ok(tests)
}

impl Selection {
    /// The test explicitly named on the command line, if any.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Collect every integration test that matches the selection, with its configurations, in
    /// a stable order.
    pub fn collect(&self) -> Result<Vec<CollectedTest>, Box<dyn Error + Send + Sync>> {
        let mut tests = collect_tests()?;
        tests.sort();
        let mut collected = Vec::new();

        for test in tests.iter() {
            let config = std::fs::read_to_string(test)?;
            let config = toml::from_str::<TestConfig>(&config)?;

            if self.name.as_deref().is_some_and(|name| config.name != name) {
                continue;
            }

            if let Some(filter) = self.filter.as_ref()
                && !config.name.contains(filter)
            {
                continue;
            }

            if let Some(reason) = config.skip {
                collected.push(CollectedTest {
                    name: config.name,
                    test_toml: test.clone(),
                    skip: Some(reason),
                    bench: config.bench,
                    configs: Vec::new(),
                });
                continue;
            }

            let opt_rounds = config.opt_rounds.as_slice();
            let mut opt_rounds: Vec<_> = if opt_rounds.is_empty() {
                vec![10]
            } else {
                opt_rounds.to_vec()
            };

            let mut modes: Vec<LogicMode> = match config.mode {
                None => vec![LogicMode::TwoValue, LogicMode::FourValue],
                Some(mode) => vec![mode],
            };
            let mut backends = vec![Backend::Bytecode, Backend::Cranelift];

            if self.bytecode || self.cranelift {
                backends.retain(|b| match b {
                    Backend::Bytecode => self.bytecode,
                    Backend::Cranelift => self.cranelift,
                });
            }
            if self.optimized {
                opt_rounds.retain(|o| *o > 0);
            }
            if self.two_value || self.four_value {
                modes.retain(|m| match m {
                    LogicMode::TwoValue => self.two_value,
                    LogicMode::FourValue => self.four_value,
                });
            }

            let mut configs = Vec::new();
            for &rounds in &opt_rounds {
                for &mode in &modes {
                    for &backend in &backends {
                        configs.push(Test {
                            name: config.name.clone(),
                            test_toml: test.clone(),
                            sources: config.sources.clone(),
                            defines: config.defines.clone(),
                            include_dirs: config.include_dirs.clone(),
                            output: config.output.clone(),
                            top_module: config.top_module.clone(),
                            optimizations: Optimizations {
                                rounds,
                                flags: OptFlags::ALL,
                            },
                            mode,
                            backend,
                        });
                    }
                }
            }
            collected.push(CollectedTest {
                name: config.name,
                test_toml: test.clone(),
                skip: None,
                bench: config.bench,
                configs,
            });
        }

        Ok(collected)
    }
}

impl IntegrationArgs {
    pub fn run(&self) -> Result<std::process::ExitCode, Box<dyn Error + Send + Sync>> {
        let tests = self.selection.collect()?;
        // The CLI runs in the test's directory, so relative paths have to be made absolute.
        let cli = self.cli.as_deref().map(std::path::absolute).transpose()?;
        let vcd = match (&cli, &self.vcd) {
            (Some(_), Some(vcd)) => Some(std::path::absolute(vcd)?.to_string_lossy().into_owned()),
            _ => self.vcd.clone(),
        };
        let run_test = |test: &Test| match &cli {
            Some(cli) => run_test_cli(test, cli, vcd.as_deref()),
            None => run_test_direct(test, vcd.as_deref()),
        };
        let num_tests = tests.len();
        let mut collected = Vec::new();
        let mut skipped = Vec::new();
        for test in tests {
            match test.skip {
                Some(reason) => skipped.push((test.name, reason)),
                None => collected.extend(test.configs),
            }
        }

        let max_name_length = collected
            .iter()
            .map(|t| t.display_name().len())
            .max()
            .unwrap_or_default();

        let num_configurations = collected.len();
        println!(
            "Running {num_configurations} configurations across {num_tests} integration tests..."
        );
        for (name, reason) in &skipped {
            println!("  skipping {name}: {reason}");
        }

        let fails = if self.num_threads == 1 || self.selection.name.is_some() {
            let mut fails = Vec::new();
            for test in &collected {
                let display_name = test.display_name();
                let padding_len = max_name_length - display_name.len();
                print!("  {display_name}...{:padding_len$}  ", "");
                io::stdout().flush()?;
                let start = std::time::SystemTime::now();
                match run_test(test) {
                    Ok(_) => print!(" {ANSI_GREEN}P{ANSI_END}"),
                    Err(err) => {
                        print!(" {ANSI_RED}F{ANSI_END}");
                        fails.push((display_name, err));
                    }
                }
                let end = start.elapsed().unwrap();
                println!(" {:.02}s", end.as_secs_f64());
            }
            fails
        } else {
            use rayon::prelude::*;
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(self.num_threads)
                .build()?;

            pool.install(|| {
                collected
                    .into_par_iter()
                    .filter_map(|t| match run_test(&t) {
                        Ok(()) => {
                            io::stdout().write_all(b".").unwrap();
                            io::stdout().flush().unwrap();
                            None
                        }
                        Err(info) => {
                            let s = format!("{ANSI_RED}F{ANSI_END}");
                            io::stdout().write_all(s.as_bytes()).unwrap();
                            io::stdout().flush().unwrap();
                            Some((t.display_name(), info))
                        }
                    })
                    .collect()
            })
        };
        println!();

        if fails.is_empty() {
            println!("{ANSI_GREEN}All {num_configurations} configurations succeeded!{ANSI_END}");
            Ok(ExitCode::SUCCESS)
        } else {
            let num_fails = fails.len();
            eprintln!(
                "{ANSI_RED}Failed {num_fails} / {num_configurations} configurations!{ANSI_END}"
            );
            for (name, fail) in fails {
                eprintln!();
                eprintln!("--- START {name} ---");
                eprintln!("{fail}");
                eprintln!("---  END {name}  ---");
            }
            Ok(ExitCode::FAILURE)
        }
    }
}

fn run_test_direct(test: &Test, vcd: Option<&str>) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut compiled = compile_test(test, vcd, false)?;
    run_compiled(test, &mut compiled)
}

fn run_test_cli(
    test: &Test,
    cli: &Path,
    vcd: Option<&str>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut command = cli_command(test, cli);
    if let Some(vcd) = vcd {
        command.arg("--vcd").arg(vcd);
    }
    run_cli(test, command)?;
    Ok(())
}

pub fn cli_command(test: &Test, cli: &Path) -> Command {
    let mut command = Command::new(cli);
    command
        .current_dir(test.test_toml.parent().unwrap())
        .arg("--no-warnings")
        .arg("-m")
        .arg(&test.top_module)
        .arg("--opt-rounds")
        .arg(test.optimizations.rounds.to_string());
    for define in &test.defines {
        command.arg("-D").arg(define);
    }
    for include_dir in &test.include_dirs {
        command.arg("-I").arg(include_dir);
    }
    match test.mode {
        LogicMode::TwoValue => {}
        LogicMode::FourValue => _ = command.arg("-F"),
    }
    match test.backend {
        Backend::Bytecode => {}
        Backend::Cranelift => _ = command.arg("-C"),
    }
    command.args(&test.sources);
    command
}

pub fn run_cli(test: &Test, mut command: Command) -> Result<Output, Box<dyn Error + Send + Sync>> {
    let output = command.output().map_err(|err| {
        format!(
            "failed to run `{}`: {err}",
            Path::new(command.get_program()).display()
        )
    })?;
    if !output.status.success() {
        return Err(format!(
            "{}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim_end()
        )
        .into());
    }

    if let Some(expected) = test.output.as_ref() {
        if output.stdout != expected.as_bytes() {
            return Err(format!(
                "output mismatch. expected = {:?}, gotten = {:?}",
                expected.as_bytes(),
                output.stdout
            )
            .into());
        }
    }

    Ok(output)
}

/// A test compiled for one configuration, ready to run once.
pub struct CompiledTest {
    pub design: Design,
    pub state: DesignState,
    world: StdWorldCaptured,
}

/// Compile `test` from its sources down to its backend. With `stats`, the code is instrumented
/// to collect [`vogls::runtime::RuntimeStatistics`].
pub fn compile_test(
    test: &Test,
    vcd: Option<&str>,
    stats: bool,
) -> Result<CompiledTest, Box<dyn Error + Send + Sync>> {
    let root = test.test_toml.parent().unwrap();

    let mut builder = DesignBuilder::new();
    let mut world = StdWorldCaptured::default();
    world.set_current_dir(root);

    for key in &test.defines {
        builder.define_macro(key, Macro::default());
    }

    for include_dir in &test.include_dirs {
        builder.push_include_dir(root.join(include_dir));
    }

    for source in &test.sources {
        let source = root.join(Path::new(source));
        builder.add_source_in_world(&mut world, &source)?;
    }

    let arena = Arena::new();
    let design = builder.parse(&arena)?;
    let mut design = design
        .elaborate(test.mode, Some(&test.top_module))
        .map_err(|_| <Box<dyn Error + Send + Sync>>::from("elaboration failure"))?;
    if let Some(vcd) = vcd {
        design.trace_vcd(vcd);
    }
    if let Err(err) = design.annotate_specify() {
        eprintln!("{err}");
        return Err("failed to annotate specify".into());
    }
    let mut design = match design.lower(vec![]) {
        Ok(design) => design,
        Err(_) => return Err("lower failure".into()),
    };
    design.optimize(test.optimizations);
    design.stats = stats;
    let (design, state) = match test.backend {
        Backend::Bytecode => design.to_bytecode(),
        Backend::Cranelift => design.to_cranelift(),
    }
    .map_err(|_| <Box<dyn Error + Send + Sync>>::from("backend failure"))?;

    Ok(CompiledTest {
        design,
        state,
        world,
    })
}

/// Run a compiled test to completion and check its output.
pub fn run_compiled(
    test: &Test,
    compiled: &mut CompiledTest,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let CompiledTest {
        design,
        state,
        world,
    } = compiled;
    design
        .run(state, world, u64::MAX)
        .map_err(|_| <Box<dyn Error + Send + Sync>>::from("execution failure"))?;
    design.finish(state);

    if let Some(output) = test.output.as_ref() {
        let stdout = world.stdout.read_to_string()?;
        if stdout.as_str() != output {
            return Err(format!(
                "output mismatch. expected = {:?}, gotten = {:?}",
                output.as_bytes(),
                stdout.as_bytes()
            )
            .into());
        }
    }

    Ok(())
}
