use std::any::Any;
use std::fmt;
use std::ops::ControlFlow;
use std::sync::{Arc, Mutex};

use js_sys::{Array, Object, Reflect};
use trva::isa::{ExtensionSet, Isa};
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen::{JsError, JsValue};

pub mod cores;
pub mod disassembly;
pub mod program;

pub use self::cores::{
    Core, DataBuilder, DataPoints, Description, Hazard3, Hazard3Config, Ibex, IbexConfig, KianV,
    Neorv32, PicoRV32Config, PicoRv32, PipelineTrace, REGISTER_NAMES,
};
use self::program::LoadError;

pub const RV32IM: Isa = Isa {
    exts: ExtensionSet::INTEGER_MULDIV,
    xlen: trva::isa::XLen::Rv32,
};

#[derive(Debug)]
pub enum TraceError {
    /// The program could not be assembled or fitted into the memory of the
    /// chip.
    Load(LoadError),
    Build(&'static str),
    /// The simulation failed.
    Run(String),
}

impl fmt::Display for TraceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TraceError::Load(err) => write!(f, "trace-err: {err}"),
            TraceError::Build(err) => write!(f, "trace-err[build]: {err}"),
            TraceError::Run(err) => write!(f, "trace-err[run]: {err}"),
        }
    }
}
impl std::error::Error for TraceError {}
impl From<LoadError> for TraceError {
    fn from(err: LoadError) -> Self {
        Self::Load(err)
    }
}

/// Cycles in every [`DataPage`] but the last of a run.
pub const PAGE_CYCLES: u32 = 4096;

/// What a run knows before it simulates a cycle. It comes first, once.
pub struct Header {
    pub instructions: Vec<String>,
    /// One entry per point the run collects, in no particular order.
    pub data: Vec<HeaderData>,
}

/// The static part of one data point. Each arm is tagged by `kind` on the JS
/// side.
pub enum HeaderData {
    Pipeline(PipelineInfo),
    Registers(RegistersInfo),
    /// Symbols do not change while the design runs, so all of them are here.
    Symbols(Symbols),
}

pub struct PipelineInfo {
    pub keys: Vec<&'static str>,
    /// Address of slot 1, so a slot can be mapped back to a symbol.
    pub text_addr: u32,
}

pub struct RegistersInfo {
    pub names: Vec<&'static str>,
}

/// Where the assembler put every label. Parallel arrays, sorted by address.
pub struct Symbols {
    pub names: Vec<String>,
    pub addresses: Vec<u32>,
    pub sections: Vec<&'static str>,
    /// `1` for a label a `.global` directive exported.
    pub globals: Vec<u32>,
}

/// The cycles `start..start + cycles` of a run.
///
/// Every page but the last holds [`PAGE_CYCLES`] cycles, so page `n` starts
/// at `n * PAGE_CYCLES`. A page carries one entry for every cycle-by-cycle
/// point of the [`Header`], and reads without the pages before it.
pub struct DataPage {
    pub start: u32,
    pub cycles: u32,
    pub data: Vec<PageData>,
}

/// One data point over the cycles of a [`DataPage`].
pub enum PageData {
    Pipeline(PipelinePage),
    Registers(RegistersPage),
}

pub struct PipelinePage {
    /// One list per stage, one entry per cycle of the page.
    pub traces: Vec<Vec<u32>>,
}

pub struct RegistersPage {
    /// Per register, the cycles at which it changed: absolute, not counted
    /// from the start of the page. Each list starts at the page's first
    /// cycle, with the value the register held then.
    pub change_cycles: Vec<Vec<u32>>,
    pub values: Vec<Vec<u32>>,
}

/// Where a run puts what it produces, as soon as it has it.
///
/// Either call can cancel the run by returning [`ControlFlow::Break`]: the
/// run then stops there, without simulating the cycles left.
pub trait TraceSink {
    /// Called once, before any page.
    fn header(&mut self, header: Header) -> ControlFlow<()>;
    /// Called for each page, in order.
    fn page(&mut self, page: DataPage) -> ControlFlow<()>;
}

/// A [`TraceSink`] that keeps everything, for when the whole run is wanted at
/// once.
#[derive(Default)]
pub struct Collected {
    pub header: Option<Header>,
    pub pages: Vec<DataPage>,
}

impl TraceSink for Collected {
    fn header(&mut self, header: Header) -> ControlFlow<()> {
        self.header = Some(header);
        ControlFlow::Continue(())
    }
    fn page(&mut self, page: DataPage) -> ControlFlow<()> {
        self.pages.push(page);
        ControlFlow::Continue(())
    }
}

impl Collected {
    /// Cycles the run covered.
    pub fn cycles(&self) -> u32 {
        self.pages.iter().map(|c| c.cycles).sum()
    }
}

fn u32_arrays(rows: Vec<Vec<u32>>) -> Array {
    rows.into_iter()
        .map(|row| js_sys::Uint32Array::new_from_slice(&row))
        .collect()
}

impl HeaderData {
    fn into_object(self) -> Object {
        match self {
            HeaderData::Pipeline(p) => obj(&[
                ("kind", JsValue::from_str("pipeline")),
                ("keys", str_array(&p.keys).into()),
                ("textAddr", p.text_addr.into()),
            ]),
            HeaderData::Registers(r) => obj(&[
                ("kind", JsValue::from_str("registers")),
                ("names", str_array(&r.names).into()),
            ]),
            HeaderData::Symbols(s) => obj(&[
                ("kind", JsValue::from_str("symbols")),
                (
                    "names",
                    s.names
                        .iter()
                        .map(|n| JsValue::from_str(n))
                        .collect::<Array>()
                        .into(),
                ),
                (
                    "addresses",
                    js_sys::Uint32Array::new_from_slice(&s.addresses).into(),
                ),
                ("sections", str_array(&s.sections).into()),
                (
                    "globals",
                    js_sys::Uint32Array::new_from_slice(&s.globals).into(),
                ),
            ]),
        }
    }
}

impl Header {
    fn into_object(self) -> Object {
        obj(&[
            (
                "instructions",
                self.instructions
                    .iter()
                    .map(|s| JsValue::from_str(s))
                    .collect::<Array>()
                    .into(),
            ),
            (
                "data",
                self.data
                    .into_iter()
                    .map(|d| JsValue::from(d.into_object()))
                    .collect::<Array>()
                    .into(),
            ),
        ])
    }
}

impl PageData {
    fn into_object(self) -> Object {
        match self {
            PageData::Pipeline(p) => obj(&[
                ("kind", JsValue::from_str("pipeline")),
                ("traces", u32_arrays(p.traces).into()),
            ]),
            PageData::Registers(r) => obj(&[
                ("kind", JsValue::from_str("registers")),
                ("changeCycles", u32_arrays(r.change_cycles).into()),
                ("values", u32_arrays(r.values).into()),
            ]),
        }
    }
}

impl DataPage {
    fn into_object(self) -> Object {
        obj(&[
            ("start", self.start.into()),
            ("cycles", self.cycles.into()),
            (
                "data",
                self.data
                    .into_iter()
                    .map(|d| JsValue::from(d.into_object()))
                    .collect::<Array>()
                    .into(),
            ),
        ])
    }
}

/// Drains every builder into a page of the `cycles` from `start` on.
fn take_page(builders: &mut [DataBuilder], start: u32, cycles: u32) -> DataPage {
    let data = builders
        .iter_mut()
        .map(|builder| match builder {
            DataBuilder::Pipeline(pt) => PageData::Pipeline(PipelinePage {
                traces: pt.take(cycles as usize),
            }),
            DataBuilder::Registers(rt) => {
                let (change_cycles, values) = rt
                    .take(start + cycles)
                    .into_iter()
                    .map(|h| (h.cycles, h.values))
                    .unzip();
                PageData::Registers(RegistersPage {
                    change_cycles,
                    values,
                })
            }
        })
        .collect();
    DataPage {
        start,
        cycles,
        data,
    }
}

/// The design the last run compiled, so a run with the same core,
/// configuration and data points skips compiling.
static DESIGN: Mutex<Option<CachedDesign>> = Mutex::new(None);

struct CachedDesign {
    /// The `(C::Params, DataPoints)` the core `C` compiled it for.
    key: Box<dyn Any + Send + Sync>,
    /// An `(C::Design, C::State)`, the state as compiled: no run touches it,
    /// each starts from a copy.
    compiled: Arc<dyn Any + Send + Sync>,
}

/// [`Core::compile`], or the cached design if it was compiled for the same
/// `params` and `points`. Otherwise the new design replaces it.
fn compile_cached<C: Core>(
    core: &C,
    params: &C::Params,
    points: DataPoints,
) -> Result<Arc<(C::Design, C::State)>, TraceError> {
    let key = (params.clone(), points);
    let lock = || DESIGN.lock().unwrap_or_else(|err| err.into_inner());

    if let Some(cached) = lock().as_ref()
        // Every core has a design type of its own, so the type of `compiled`
        // tells the cores apart where their parameters do not.
        && cached.key.downcast_ref::<(C::Params, DataPoints)>() == Some(&key)
        && let Ok(compiled) = Arc::clone(&cached.compiled).downcast()
    {
        return Ok(compiled);
    }

    // Not under the lock: compiling takes a while, and a run of the cached
    // design need not wait for it.
    let compiled = Arc::new(core.compile(params, points)?);
    *lock() = Some(CachedDesign {
        key: Box::new(key),
        compiled: compiled.clone(),
    });
    Ok(compiled)
}

/// Runs `source` on `core` for up to `num_cycles` cycles, collecting
/// `points`.
///
/// `sink` gets the [`Header`] once the design is built, then a [`DataPage`] every
/// [`PAGE_CYCLES`] cycles and one with whatever is left at the end. A run that
/// traps stops there: the cycle that trapped is not part of the trace. A run
/// that `sink` cancels stops at once, covering only what it was sent.
///
/// Returns the number of cycles the run covered.
pub fn evaluate<C: Core>(
    core: &C,
    params: &C::Params,
    source: &str,
    num_cycles: u32,
    points: DataPoints,
    sink: &mut dyn TraceSink,
) -> Result<u32, TraceError> {
    // Convert the program first: a bad program is reported far quicker than
    // the design compiles.
    let description = core.description(params);
    let sections = program::assemble(source, RV32IM, &description.memory_map())?;
    let instructions = program::disassemble(&sections.text);

    let compiled = compile_cached(core, params, points)?;
    let (design, state) = &*compiled;
    let mut state = state.clone();
    core.prologue(design, &mut state, &sections)?;

    // A point is only collected when the caller asks for it and the design
    // can produce it.
    let dynamic = points.intersection(core.points(design));

    let mut header = Vec::new();
    if dynamic.contains(DataPoints::PIPELINE) {
        header.push(HeaderData::Pipeline(PipelineInfo {
            keys: description.pipeline_stages.clone(),
            text_addr: sections.text_addr,
        }));
    }
    if dynamic.contains(DataPoints::REGISTERS) {
        header.push(HeaderData::Registers(RegistersInfo {
            names: REGISTER_NAMES.to_vec(),
        }));
    }
    // Static: it comes out of the assembler, not out of running the design.
    if points.contains(DataPoints::SYMBOLS) && !sections.symbols.is_empty() {
        header.push(HeaderData::Symbols(Symbols {
            names: sections.symbols.iter().map(|s| s.name.clone()).collect(),
            addresses: sections.symbols.iter().map(|s| s.addr).collect(),
            sections: sections.symbols.iter().map(|s| s.section).collect(),
            globals: sections
                .symbols
                .iter()
                .map(|s| u32::from(s.global))
                .collect(),
        }));
    }
    if sink
        .header(Header {
            instructions,
            data: header,
        })
        .is_break()
    {
        return Ok(0);
    }

    let mut builders = DataBuilder::for_points(
        dynamic,
        description.pipeline_stages.len(),
        sections.text_addr,
        PAGE_CYCLES.min(num_cycles),
    );
    // Start of the page being filled.
    let mut start = 0;
    let mut cycles = num_cycles;
    for i in 0..num_cycles {
        core.iterate_cycle(design, &mut state, &mut builders)?;
        if core.is_trapped(design, &state) {
            cycles = i;
            break;
        }
        if i + 1 - start == PAGE_CYCLES {
            start = i + 1;
            let page = take_page(&mut builders, start - PAGE_CYCLES, PAGE_CYCLES);
            if sink.page(page).is_break() {
                return Ok(start);
            }
        }
    }
    if cycles > start {
        // Cancelling on the last page changes nothing: the run is over.
        let _ = sink.page(take_page(&mut builders, start, cycles - start));
    }
    Ok(cycles)
}

macro_rules! get_bool {
    ($config:expr, $option:literal) => {{
        Reflect::get(&$config, &JsValue::from_str($option))
            .map_err(|_| JsError::new(concat!("failed to access key '", $option, "'")))?
            .as_bool()
            .ok_or_else(|| JsError::new(concat!("key '", $option, "' is not a bool")))?
    }};
}

fn ibex_config(config: &Object) -> Result<IbexConfig, JsError> {
    Ok(IbexConfig {
        wb_stage: get_bool!(config, "wb_stage"),
    })
}

fn hazard3_config(config: &Object) -> Result<Hazard3Config, JsError> {
    Ok(Hazard3Config {
        extension_m: get_bool!(config, "extension_m"),
        mul_fast: get_bool!(config, "mul_fast"),
        mulh_fast: get_bool!(config, "mulh_fast"),
        muldiv_unroll_2: get_bool!(config, "muldiv_unroll_2"),
        reduced_bypass: get_bool!(config, "reduced_bypass"),
        branch_predictor: get_bool!(config, "branch_predictor"),
        fast_branchcmp: get_bool!(config, "fast_branchcmp"),
    })
}

fn picorv32_config(config: &Object) -> Result<PicoRV32Config, JsError> {
    Ok(PicoRV32Config {
        enable_mul: get_bool!(config, "enable_mul"),
        enable_div: get_bool!(config, "enable_div"),
        two_stage_shift: get_bool!(config, "two_stage_shift"),
        barrel_shifter: get_bool!(config, "barrel_shifter"),
        two_cycle_compare: get_bool!(config, "two_cycle_compare"),
        two_cycle_alu: get_bool!(config, "two_cycle_alu"),
        enable_fast_mul: get_bool!(config, "enable_fast_mul"),
    })
}

#[wasm_bindgen]
pub fn elf_to_js_assembly(bytes: &[u8], proc: &str, config: Object) -> Result<String, JsError> {
    let description = match proc {
        "picorv32" => PicoRv32.description(&picorv32_config(&config)?),
        "ibex" => Ibex.description(&ibex_config(&config)?),
        "neorv32" => Neorv32.description(&()),
        "hazard3" => Hazard3.description(&hazard3_config(&config)?),
        "kianv" => KianV.description(&()),
        _ => return Err(JsError::new(&format!("unknown core '{proc}'"))),
    };
    let assembly = disassembly::elf_to_assembly(bytes, RV32IM, &description.memory_map())?;
    Ok(assembly)
}

/// Hands the header and each page of a run to JS callbacks as they come.
struct JsSink<'a> {
    on_header: &'a js_sys::Function,
    on_page: &'a js_sys::Function,
    /// The exception a callback threw. It cancels the run.
    error: Option<JsValue>,
}

impl JsSink<'_> {
    fn call(&mut self, f: &js_sys::Function, value: Object) -> ControlFlow<()> {
        match f.call1(&JsValue::NULL, &value) {
            Ok(_) => ControlFlow::Continue(()),
            Err(err) => {
                self.error = Some(err);
                ControlFlow::Break(())
            }
        }
    }
}

impl TraceSink for JsSink<'_> {
    fn header(&mut self, header: Header) -> ControlFlow<()> {
        let f = self.on_header;
        self.call(f, header.into_object())
    }
    fn page(&mut self, page: DataPage) -> ControlFlow<()> {
        let f = self.on_page;
        self.call(f, page.into_object())
    }
}

/// Runs a trace for JS. `on_header` is called with the header, then
/// `on_page` with each page; the return value is the number of cycles run.
fn js_trace<C: Core>(
    core: &C,
    params: &C::Params,
    program: &str,
    num_cycles: u32,
    data_points: u32,
    on_header: &js_sys::Function,
    on_page: &js_sys::Function,
) -> Result<u32, JsValue> {
    let mut sink = JsSink {
        on_header,
        on_page,
        error: None,
    };
    let cycles = evaluate(
        core,
        params,
        program,
        num_cycles,
        DataPoints::from_bits(data_points),
        &mut sink,
    )
    .map_err(|err| JsValue::from(JsError::from(err)))?;
    match sink.error {
        Some(err) => Err(err),
        None => Ok(cycles),
    }
}

#[wasm_bindgen]
pub fn get_js_ibex_trace(
    program: String,
    config: Object,
    num_cycles: u32,
    data_points: u32,
    on_header: &js_sys::Function,
    on_page: &js_sys::Function,
) -> Result<u32, JsValue> {
    let config = ibex_config(&config)?;
    js_trace(
        &Ibex,
        &config,
        &program,
        num_cycles,
        data_points,
        on_header,
        on_page,
    )
}

#[wasm_bindgen]
pub fn get_js_neorv32_trace(
    program: String,
    _config: Object,
    num_cycles: u32,
    data_points: u32,
    on_header: &js_sys::Function,
    on_page: &js_sys::Function,
) -> Result<u32, JsValue> {
    js_trace(
        &Neorv32,
        &(),
        &program,
        num_cycles,
        data_points,
        on_header,
        on_page,
    )
}

#[wasm_bindgen]
pub fn get_js_hazard3_trace(
    program: String,
    config: Object,
    num_cycles: u32,
    data_points: u32,
    on_header: &js_sys::Function,
    on_page: &js_sys::Function,
) -> Result<u32, JsValue> {
    let config = hazard3_config(&config)?;
    js_trace(
        &Hazard3,
        &config,
        &program,
        num_cycles,
        data_points,
        on_header,
        on_page,
    )
}

#[wasm_bindgen]
pub fn get_js_kianv_trace(
    program: String,
    _config: Object,
    num_cycles: u32,
    data_points: u32,
    on_header: &js_sys::Function,
    on_page: &js_sys::Function,
) -> Result<u32, JsValue> {
    js_trace(
        &KianV,
        &(),
        &program,
        num_cycles,
        data_points,
        on_header,
        on_page,
    )
}

#[wasm_bindgen]
pub fn get_js_trace(
    program: String,
    config: Object,
    num_cycles: u32,
    data_points: u32,
    on_header: &js_sys::Function,
    on_page: &js_sys::Function,
) -> Result<u32, JsValue> {
    let config = picorv32_config(&config)?;
    js_trace(
        &PicoRv32,
        &config,
        &program,
        num_cycles,
        data_points,
        on_header,
        on_page,
    )
}

fn obj(entries: &[(&str, JsValue)]) -> Object {
    let o = Object::new();
    for (k, v) in entries {
        Reflect::set(&o, &JsValue::from_str(k), v).unwrap();
    }
    o
}

fn str_array(items: &[&str]) -> Array {
    items.iter().map(|s| JsValue::from_str(s)).collect()
}
