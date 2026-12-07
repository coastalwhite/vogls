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

use crate::Backend;
use crate::integration::{CollectedTest, Selection, Test, compile_test, run_compiled};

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
}

impl BenchArgs {
    pub fn run(&self) -> Result<ExitCode, Box<dyn Error + Send + Sync>> {
        let tests = self.selection.collect()?;

        let mut out: Box<dyn Write> = match &self.output {
            Some(path) => Box::new(BufWriter::new(File::create(path)?)),
            None => Box::new(io::stdout().lock()),
        };

        let workspace = Path::new(env!("CARGO_WORKSPACE_DIR"));
        let num_tests = tests.len();
        let mut any_error = false;
        for (i, test) in tests.iter().enumerate() {
            eprintln!("[{}/{num_tests}] {}", i + 1, test.name);
            let (line, has_error) = bench_test(test, workspace, self.runs);
            any_error |= has_error;
            writeln!(out, "{line}")?;
            out.flush()?;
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
fn bench_test(test: &CollectedTest, workspace: &Path, runs: u64) -> (String, bool) {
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
        let result = bench_config(config, runs);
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
