//! The pipeline explorer as a desktop app.
//!
//! The webapp is the same as on the web, but the simulation runs natively in
//! this process, with designs compiled by Cranelift, instead of as bytecode in
//! a wasm worker. The two commands mirror the requests of `trace-worker.ts`.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::ops::ControlFlow;

use pipeline_explorer::{
    Core, DataPage, DataPoints, Hazard3, Hazard3Config, Header, HeaderData, Ibex, IbexConfig,
    KianV, Neorv32, PageData, PicoRV32Config, PicoRv32, RV32IM, TraceError, TraceSink, disassembly,
    evaluate,
};
use serde_json::{Value, json};
use tauri::ipc::Channel;

fn get_bool(config: &Value, key: &str) -> Result<bool, String> {
    config
        .get(key)
        .and_then(Value::as_bool)
        .ok_or_else(|| format!("key '{key}' is missing or not a bool"))
}

fn ibex_config(c: &Value) -> Result<IbexConfig, String> {
    Ok(IbexConfig {
        wb_stage: get_bool(c, "wb_stage")?,
    })
}

fn hazard3_config(c: &Value) -> Result<Hazard3Config, String> {
    Ok(Hazard3Config {
        extension_m: get_bool(c, "extension_m")?,
        mul_fast: get_bool(c, "mul_fast")?,
        mulh_fast: get_bool(c, "mulh_fast")?,
        muldiv_unroll_2: get_bool(c, "muldiv_unroll_2")?,
        reduced_bypass: get_bool(c, "reduced_bypass")?,
        branch_predictor: get_bool(c, "branch_predictor")?,
        fast_branchcmp: get_bool(c, "fast_branchcmp")?,
    })
}

fn picorv32_config(c: &Value) -> Result<PicoRV32Config, String> {
    Ok(PicoRV32Config {
        enable_mul: get_bool(c, "enable_mul")?,
        enable_div: get_bool(c, "enable_div")?,
        two_stage_shift: get_bool(c, "two_stage_shift")?,
        barrel_shifter: get_bool(c, "barrel_shifter")?,
        two_cycle_compare: get_bool(c, "two_cycle_compare")?,
        two_cycle_alu: get_bool(c, "two_cycle_alu")?,
        enable_fast_mul: get_bool(c, "enable_fast_mul")?,
    })
}

/// The same shape `Header::into_object` builds for JS. Typed arrays come out
/// as plain arrays; the webapp turns them back.
fn header_json(header: Header) -> Value {
    let data: Vec<Value> = header
        .data
        .into_iter()
        .map(|d| match d {
            HeaderData::Pipeline(p) => json!({
                "kind": "pipeline",
                "keys": p.keys,
                "textAddr": p.text_addr,
            }),
            HeaderData::Registers(r) => json!({
                "kind": "registers",
                "names": r.names,
            }),
            HeaderData::Symbols(s) => json!({
                "kind": "symbols",
                "names": s.names,
                "addresses": s.addresses,
                "sections": s.sections,
                "globals": s.globals,
            }),
        })
        .collect();
    json!({ "instructions": header.instructions, "data": data })
}

/// The same shape `DataPage::into_object` builds for JS.
fn page_json(page: DataPage) -> Value {
    let data: Vec<Value> = page
        .data
        .into_iter()
        .map(|d| match d {
            PageData::Pipeline(p) => json!({ "kind": "pipeline", "traces": p.traces }),
            PageData::Registers(r) => json!({
                "kind": "registers",
                "changeCycles": r.change_cycles,
                "values": r.values,
            }),
        })
        .collect();
    json!({ "start": page.start, "cycles": page.cycles, "data": data })
}

/// Sends the header and the pages to the webapp as the run produces them.
struct ChannelSink<'a>(&'a Channel<Value>);

/// A failed send means the window is gone: nothing is left to run for, so
/// it cancels the run.
impl TraceSink for ChannelSink<'_> {
    fn header(&mut self, header: Header) -> ControlFlow<()> {
        send(
            self.0,
            json!({ "kind": "header", "header": header_json(header) }),
        )
    }
    fn page(&mut self, page: DataPage) -> ControlFlow<()> {
        send(self.0, json!({ "kind": "page", "page": page_json(page) }))
    }
}

fn send(channel: &Channel<Value>, event: Value) -> ControlFlow<()> {
    match channel.send(event) {
        Ok(()) => ControlFlow::Continue(()),
        Err(_) => ControlFlow::Break(()),
    }
}

fn run<C: Core>(
    core: &C,
    params: &C::Params,
    program: &str,
    num_cycles: u32,
    points: DataPoints,
    on_event: &Channel<Value>,
) -> Result<u32, TraceError> {
    evaluate(
        core,
        params,
        program,
        num_cycles,
        points,
        &mut ChannelSink(on_event),
    )
}

/// Runs a trace, streaming it through `on_event`: the header, the pages, and
/// last a `done` with the cycles covered or an `error`.
///
/// The outcome goes through the channel, not as the command's result: a
/// large message on a channel can arrive after the command has returned, and
/// the webapp must see every page before the end of the run.
#[tauri::command]
async fn trace(
    proc: String,
    program: String,
    config: Value,
    num_cycles: u32,
    data_points: u32,
    on_event: Channel<Value>,
) {
    // Off the async runtime: a run can take a long while.
    let result = tauri::async_runtime::spawn_blocking({
        let on_event = on_event.clone();
        move || {
            let points = DataPoints::from_bits(data_points);
            let p = (&program, num_cycles, points, &on_event);
            let result = match proc.as_str() {
                "picorv32" => run(&PicoRv32, &picorv32_config(&config)?, p.0, p.1, p.2, p.3),
                "ibex" => run(&Ibex, &ibex_config(&config)?, p.0, p.1, p.2, p.3),
                "neorv32" => run(&Neorv32, &(), p.0, p.1, p.2, p.3),
                "hazard3" => run(&Hazard3, &hazard3_config(&config)?, p.0, p.1, p.2, p.3),
                "kianv" => run(&KianV, &(), p.0, p.1, p.2, p.3),
                _ => return Err(format!("unknown core '{proc}'")),
            };
            result.map_err(|err| err.to_string())
        }
    })
    .await
    .unwrap_or_else(|err| Err(err.to_string()));
    let _ = on_event.send(match result {
        Ok(cycles) => json!({ "kind": "done", "cycles": cycles }),
        Err(error) => json!({ "kind": "error", "error": error }),
    });
}

#[tauri::command]
fn disassemble(elf: Vec<u8>, proc: String, config: Value) -> Result<String, String> {
    let description = match proc.as_str() {
        "picorv32" => PicoRv32.description(&picorv32_config(&config)?),
        "ibex" => Ibex.description(&ibex_config(&config)?),
        "neorv32" => Neorv32.description(&()),
        "hazard3" => Hazard3.description(&hazard3_config(&config)?),
        "kianv" => KianV.description(&()),
        _ => return Err(format!("unknown core '{proc}'")),
    };
    disassembly::elf_to_assembly(&elf, RV32IM, &description.memory_map())
        .map_err(|err| err.to_string())
}

/// Puts the gsettings schemas the binary was built against on `XDG_DATA_DIRS`.
///
/// GTK reads the desktop's font and scaling settings through them. Nix does
/// not install them system-wide, and only wrapped apps get them on the path,
/// so a bare binary started from a terminal would otherwise render with
/// GTK's defaults: tiny text, nothing like the webapp in a browser.
fn add_gsettings_schemas() {
    let Some(dirs) = option_env!("PIPELINE_EXPLORER_GSETTINGS_DIRS") else {
        return;
    };
    // A garbage-collected store path is skipped rather than listed.
    let mut paths: Vec<std::path::PathBuf> = std::env::split_paths(dirs)
        .filter(|dir| dir.is_dir())
        .collect();
    if paths.is_empty() {
        return;
    }
    match std::env::var_os("XDG_DATA_DIRS") {
        Some(existing) => paths.extend(std::env::split_paths(&existing)),
        // The XDG default, which setting the variable would otherwise drop.
        None => paths.extend(["/usr/local/share", "/usr/share"].map(Into::into)),
    }
    let joined = std::env::join_paths(paths).expect("schema paths contain no separator");
    // SAFETY: first thing in `main`, before any other thread exists.
    unsafe { std::env::set_var("XDG_DATA_DIRS", joined) };
}

fn main() {
    add_gsettings_schemas();
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![trace, disassemble])
        .run(tauri::generate_context!())
        .expect("failed to run the pipeline explorer");
}
