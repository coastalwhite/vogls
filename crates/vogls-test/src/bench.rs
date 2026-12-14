//! Measure the integration tests and report the results as NDJSON, one line per test.
//!
//! Here is the Polars schema.
//!
//! ```python
//! pl.Schema({
//!     'name': pl.String(),
//!     'path': pl.String(),
//!     'skipped': pl.String(),
//!     'configs': pl.List(pl.Struct({
//!         'backend': pl.Enum(['bytecode', 'clif']),
//!         'mode': pl.Enum(['tv', 'fv']),
//!         'opt_rounds': pl.UInt32(),
//!         'compile_time': pl.List(pl.Float64()),
//!         'run_time': pl.List(pl.Float64()),
//!         'vir_instructions': pl.UInt64(),
//!         'events': pl.UInt64(),
//!         'error': pl.String(),
//!     })),
//! })
//! ```

use std::error::Error;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use vogls::LogicMode;
use vogls::runtime::RuntimeStatistics;

use serde::Deserialize;

use crate::Backend;
use crate::integration::{
    CollectedTest, Selection, Test, cli_command, compile_test, run_cli, run_compiled,
};

#[derive(clap::Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct BenchArgs {
    #[command(flatten)]
    selection: Selection,

    /// The number of timed compile and run repetitions per configuration.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u64).range(1..))]
    runs: u64,

    /// Write the NDJSON to this file instead of stdout.
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Measure by invoking this `vogls` CLI binary instead of compiling in-process.
    #[arg(long, value_name = "PATH")]
    cli: Option<PathBuf>,

    /// Also measure the tests that have `bench = false` in their `test.toml`. A test named
    /// explicitly on the command line is always measured.
    #[arg(short, long)]
    all: bool,
}

impl BenchArgs {
    pub fn run(&self) -> Result<ExitCode, Box<dyn Error + Send + Sync>> {
        let mut tests = self.selection.collect()?;
        if !self.all && self.selection.name().is_none() {
            tests.retain(|test| test.bench);
        }

        let mut out: Box<dyn Write> = match &self.output {
            Some(path) => Box::new(BufWriter::new(File::create(path)?)),
            None => Box::new(io::stdout().lock()),
        };

        // The CLI runs in the test's directory, so relative paths have to be made absolute.
        let cli = match &self.cli {
            Some(cli) => Some(Cli {
                path: std::path::absolute(cli)?,
                report: std::env::temp_dir()
                    .join(format!("vogls-test-report-{}.json", std::process::id())),
            }),
            None => None,
        };

        let workspace = Path::new(env!("CARGO_WORKSPACE_DIR"));
        let num_tests = tests.len();
        let mut any_error = false;
        for (i, test) in tests.iter().enumerate() {
            eprintln!("[{}/{num_tests}] {}", i + 1, test.name);
            let (line, has_error) = bench_test(test, workspace, self.runs, cli.as_ref());
            any_error |= has_error;
            writeln!(out, "{line}")?;
            out.flush()?;
        }

        if let Some(cli) = &cli {
            _ = std::fs::remove_file(&cli.report);
        }

        Ok(if any_error {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        })
    }
}

/// Measure all configurations of one test. Returns the NDJSON line and whether any
/// configuration failed.
fn bench_test(
    test: &CollectedTest,
    workspace: &Path,
    runs: u64,
    cli: Option<&Cli>,
) -> (String, bool) {
    let path = test
        .test_toml
        .strip_prefix(workspace)
        .unwrap_or(&test.test_toml);

    let mut line = String::new();
    line.push_str("{\"name\":");
    json_str(&mut line, &test.name);
    line.push_str(",\"path\":");
    json_str(&mut line, &path.to_string_lossy());
    line.push_str(",\"skipped\":");
    json_opt_str(&mut line, test.skip.as_deref());
    line.push_str(",\"configs\":[");

    let mut has_error = false;
    for (i, config) in test.configs.iter().enumerate() {
        if i > 0 {
            line.push(',');
        }
        let result = match cli {
            Some(cli) => bench_config_cli(config, runs, cli),
            None => bench_config(config, runs),
        };
        has_error |= result.error.is_some();
        result.write_json(&mut line, config);
    }
    line.push_str("]}");

    (line, has_error)
}

struct ConfigResult {
    compile_time: Vec<f64>,
    run_time: Vec<f64>,
    stats: Option<RuntimeStatistics>,
    error: Option<String>,
}

fn bench_config(test: &Test, runs: u64) -> ConfigResult {
    let mut result = ConfigResult {
        compile_time: Vec::new(),
        run_time: Vec::new(),
        stats: None,
        error: None,
    };

    for _ in 0..runs {
        let start = Instant::now();
        let mut compiled = match compile_test(test, None, false) {
            Ok(compiled) => compiled,
            Err(err) => {
                result.error = Some(format!("compile: {err}"));
                return result;
            }
        };
        result.compile_time.push(start.elapsed().as_secs_f64());

        let start = Instant::now();
        if let Err(err) = run_compiled(test, &mut compiled) {
            result.error = Some(format!("run: {err}"));
            return result;
        }
        result.run_time.push(start.elapsed().as_secs_f64());

        // Dropping the design (e.g. freeing JIT memory) is not part of either measurement.
        drop(compiled);
    }

    let stats = compile_test(test, None, true).and_then(|mut compiled| {
        run_compiled(test, &mut compiled)?;
        Ok(compiled.state.runtime().stats)
    });
    match stats {
        Ok(stats) => result.stats = Some(stats),
        Err(err) => result.error = Some(format!("stats run: {err}")),
    }

    result
}

struct Cli {
    path: PathBuf,
    report: PathBuf,
}

// @NOTE: Maybe this should be in the `vogls` main crate?
/// The `--report-json` output of the CLI.
#[derive(Deserialize)]
struct CliReport {
    timings: Option<Vec<CliTiming>>,
    stats: Option<CliStats>,
}

#[derive(Deserialize)]
struct CliTiming {
    name: String,
    depth: usize,
    seconds: f64,
}

#[derive(Deserialize)]
struct CliStats {
    vir_instructions: u64,
    events: u64,
}

impl Cli {
    fn run(&self, test: &Test, stats: bool) -> Result<CliReport, Box<dyn Error + Send + Sync>> {
        let mut command = cli_command(test, &self.path);
        command.arg("--report-json").arg(&self.report);
        command.arg(if stats { "--stats" } else { "--timings" });
        run_cli(test, command)?;
        let report = std::fs::read_to_string(&self.report)?;
        Ok(serde_json::from_str(&report)?)
    }
}

fn bench_config_cli(test: &Test, runs: u64, cli: &Cli) -> ConfigResult {
    let mut result = ConfigResult {
        compile_time: Vec::new(),
        run_time: Vec::new(),
        stats: None,
        error: None,
    };

    for _ in 0..runs {
        let report = match cli.run(test, false) {
            Ok(report) => report,
            Err(err) => {
                result.error = Some(format!("cli: {err}"));
                return result;
            }
        };
        let timing = |name: &str| {
            report
                .timings
                .iter()
                .flatten()
                .find(|t| t.depth == 0 && t.name == name)
                .map(|t| t.seconds)
                .ok_or_else(|| format!("cli: the report has no {name} timing"))
        };
        let (compile_time, run_time) = match (timing("preparation"), timing("simulation")) {
            (Ok(compile_time), Ok(run_time)) => (compile_time, run_time),
            (Err(err), _) | (_, Err(err)) => {
                result.error = Some(err);
                return result;
            }
        };
        result.compile_time.push(compile_time);
        result.run_time.push(run_time);
    }

    match cli.run(test, true) {
        Ok(CliReport {
            stats: Some(stats), ..
        }) => {
            result.stats = Some(RuntimeStatistics {
                vir_instructions: stats.vir_instructions,
                events: stats.events,
            })
        }
        Ok(CliReport { stats: None, .. }) => {
            result.error = Some("stats run: the report has no statistics".into())
        }
        Err(err) => result.error = Some(format!("stats run: {err}")),
    }

    result
}

impl ConfigResult {
    fn write_json(&self, out: &mut String, test: &Test) {
        let backend = match test.backend {
            Backend::Bytecode => "bytecode",
            Backend::Cranelift => "clif",
        };
        let mode = match test.mode {
            LogicMode::TwoValue => "tv",
            LogicMode::FourValue => "fv",
        };

        out.push_str("{\"backend\":");
        json_str(out, backend);
        out.push_str(",\"mode\":");
        json_str(out, mode);
        _ = write!(out, ",\"opt_rounds\":{}", test.optimizations.rounds);
        out.push_str(",\"compile_time\":");
        json_f64_list(out, &self.compile_time);
        out.push_str(",\"run_time\":");
        json_f64_list(out, &self.run_time);
        match self.stats {
            Some(RuntimeStatistics {
                vir_instructions,
                events,
            }) => {
                _ = write!(
                    out,
                    ",\"vir_instructions\":{vir_instructions},\"events\":{events}"
                )
            }
            None => out.push_str(",\"vir_instructions\":null,\"events\":null"),
        }
        out.push_str(",\"error\":");
        json_opt_str(out, self.error.as_deref());
        out.push('}');
    }
}

fn json_f64_list(out: &mut String, values: &[f64]) {
    out.push('[');
    for (i, v) in values.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        // `Display` for `f64` never uses exponent notation and durations are finite, so this is
        // always a valid JSON number.
        _ = write!(out, "{v}");
    }
    out.push(']');
}

fn json_opt_str(out: &mut String, s: Option<&str>) {
    match s {
        Some(s) => json_str(out, s),
        None => out.push_str("null"),
    }
}

fn json_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if u32::from(c) < 0x20 => _ = write!(out, "\\u{:04x}", u32::from(c)),
            c => out.push(c),
        }
    }
    out.push('"');
}
