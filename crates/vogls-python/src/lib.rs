use ::vogls::HandleOptions;

mod anonymous_map;

pub struct Wrap<T>(T);

impl<'a, 'py> pyo3::FromPyObject<'a, 'py> for Wrap<HandleOptions> {
    type Error = pyo3::PyErr;

    fn extract(obj: pyo3::Borrowed<'a, 'py, pyo3::PyAny>) -> pyo3::PyResult<Self> {
        let s = obj.extract::<pyo3::pybacked::PyBackedStr>()?;
        let options = match &*s {
            "r" => HandleOptions::Read,
            "w" => HandleOptions::Write,
            "rw" => HandleOptions::ReadWrite,
            other => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "unknown handle options {other:?}; expected 'r', 'w' or 'rw'"
                )));
            }
        };
        Ok(Wrap(options))
    }
}

#[pyo3::pymodule]
mod vogls {
    use std::num::NonZeroU32;
    use std::ops::Deref;
    use std::path::PathBuf;
    use std::sync::{Arc, LazyLock, Mutex};

    use pyo3::exceptions::{PyException, PyTypeError, PyValueError};
    use pyo3::types::PyDict;
    use pyo3::{FromPyObject, IntoPyObjectExt, PyAny, PyResult, prelude::*};
    use vogls::utils::{IndexMap, VgHashSet};
    use vogls::{BitsFormatOptions, HandleOptions, StdWorld, VectorSize};

    use super::Wrap;
    use vogls_plan::agg::{build_array_agg, build_run_vector_agg};
    use vogls_plan::array::{Array, ArrayGet, DslLazyArray, LazyArray, UIntArray};
    use vogls_plan::buffer::Buffer;
    use vogls_plan::compute::{ComputeNode, GraphItem, display_dot};
    use vogls_plan::design::TimeUnit;
    use vogls_plan::dsl::DslNode;
    use vogls_plan::entropy::Entropy;
    use vogls_plan::expand::Expand;
    use vogls_plan::map::{build_array_map, build_run_vector_map};
    use vogls_plan::mutual_information::MutualInformation;
    use vogls_plan::noise::Noise;
    use vogls_plan::output::{DslLazyOutput, DslPlanComponent, Output};
    use vogls_plan::pearson_corr::PearsonCorrelation;
    use vogls_plan::plan::{DslLazyPlan, LazyPlan, Plan};
    use vogls_plan::quantize::Quantize;
    use vogls_plan::random::RandomBits;
    use vogls_plan::run::DslLazyStep;
    use vogls_plan::run_vector::{DslRunVector, DslRunVectorRepeatArray, LazyRunVector, RunVector};
    use vogls_plan::ttest::TTest;
    use vogls_plan::typing::{DataType, Type, TypeKind, UIntType};
    use vogls_plan::value::{DslLazyValue, LazyValue, UIntValue, Value};
    use vogls_plan::window_sum::WindowSum;

    /// A bit vector, possibly with `x` and `z` bits. `int(bits)` gives its value.
    #[pyo3::pyclass(frozen)]
    #[repr(transparent)]
    pub struct Bits {
        inner: vogls::Bits,
    }

    fn parse_mode(mode: &str) -> PyResult<::vogls::LogicMode> {
        match mode {
            "two_value" => Ok(::vogls::LogicMode::TwoValue),
            "four_value" => Ok(::vogls::LogicMode::FourValue),
            other => Err(PyValueError::new_err(format!(
                "unknown mode {other:?}; expected 'two_value' or 'four_value'"
            ))),
        }
    }

    /// One path or a list of them.
    struct OneOrMany<T>(Vec<T>);

    impl<'a, 'py> FromPyObject<'a, 'py> for OneOrMany<PathBuf> {
        type Error = PyErr;

        fn extract(obj: Borrowed<'a, 'py, PyAny>) -> PyResult<Self> {
            // A `str` is also a sequence, so it has to be tried first.
            match obj.extract::<PathBuf>() {
                Ok(path) => Ok(Self(vec![path])),
                Err(_) => Ok(Self(obj.extract()?)),
            }
        }
    }

    /// A hierarchical signal path: dotted (`"dut.core.state"`) or a list of names.
    struct SignalPath(Vec<String>);

    impl<'a, 'py> FromPyObject<'a, 'py> for SignalPath {
        type Error = PyErr;

        fn extract(obj: Borrowed<'a, 'py, PyAny>) -> PyResult<Self> {
            match obj.extract::<pyo3::pybacked::PyBackedStr>() {
                Ok(path) => Ok(Self(path.split('.').map(str::to_owned).collect())),
                Err(_) => Ok(Self(obj.extract()?)),
            }
        }
    }

    /// Collects the Verilog sources of a design. `elaborate()` parses and elaborates them into
    /// an `ElaboratedDesign`.
    ///
    /// The stages follow the Rust API:
    ///
    ///     DesignBuilder -> ElaboratedDesign -> LoweredDesign -> (State, Design)
    ///
    /// Signals and traces are set up on the `ElaboratedDesign`, since they are part of what
    /// gets compiled. The compiled `Design` holds no simulation state: each of its methods acts
    /// on a `State`, which can be forked to branch a simulation.
    #[pyo3::pyclass]
    pub struct DesignBuilder {
        inner: ::vogls::DesignBuilder,
    }

    #[pymethods]
    impl DesignBuilder {
        #[new]
        #[pyo3(signature = (sources = OneOrMany(Vec::new()), *, defines = Vec::new(), include_dirs = Vec::new()))]
        fn new(
            py: Python<'_>,
            sources: OneOrMany<PathBuf>,
            defines: Vec<String>,
            include_dirs: Vec<PathBuf>,
        ) -> PyResult<Self> {
            let mut builder = DesignBuilder {
                inner: ::vogls::DesignBuilder::new(),
            };
            // Sources are tokenized when they are added, so the macros and include directories
            // have to be there first.
            for define in defines {
                builder.define_macro(&define);
            }
            for include_dir in include_dirs {
                builder.inner.push_include_dir(include_dir);
            }
            for source in sources.0 {
                builder.add_source_path(py, source)?;
            }
            Ok(builder)
        }

        /// Add the Verilog source file at `path`.
        fn add_source<'py>(
            mut slf: PyRefMut<'py, Self>,
            py: Python<'py>,
            path: PathBuf,
        ) -> PyResult<PyRefMut<'py, Self>> {
            slf.add_source_path(py, path)?;
            Ok(slf)
        }

        /// Add Verilog source code that is given as a string.
        fn add_source_str<'py>(
            mut slf: PyRefMut<'py, Self>,
            py: Python<'_>,
            source: String,
        ) -> PyResult<PyRefMut<'py, Self>> {
            let inner = &mut slf.inner;
            py.detach(|| inner.add_source_str(source).map(|_| ()))
                .map_err(|_| PyValueError::new_err("failed to tokenize"))?;
            Ok(slf)
        }

        /// Define the macro `name`, as with `` `define name``, for the sources added after it.
        fn define<'py>(mut slf: PyRefMut<'py, Self>, name: &str) -> PyRefMut<'py, Self> {
            slf.define_macro(name);
            slf
        }

        /// Add `path` to the directories searched by `` `include``, for the sources added after
        /// it.
        fn add_include_dir<'py>(mut slf: PyRefMut<'py, Self>, path: PathBuf) -> PyRefMut<'py, Self> {
            slf.inner.push_include_dir(path);
            slf
        }

        /// Parse and elaborate the sources, with two-valued or four-valued logic. The builder is
        /// left as it is, so it can be elaborated again.
        #[pyo3(signature = (*, mode = "two_value", top_level_module = None))]
        pub fn elaborate(
            &self,
            py: Python<'_>,
            mode: &str,
            top_level_module: Option<String>,
        ) -> PyResult<ElaboratedDesign> {
            let mode = parse_mode(mode)?;
            let mut builder = self.inner.clone();
            if mode == ::vogls::LogicMode::TwoValue {
                builder.define_macro(
                    "__VOGLS__TWO_VALUE_LOGIC",
                    ::vogls::design::Macro::default(),
                );
            }
            let design = py.detach(|| {
                let parsed = ::vogls::sync::ParsedDesign::parse(builder)
                    .map_err(|err| PyValueError::new_err(format!("failed to parse: {err}")))?;
                parsed
                    .elaborate(mode, top_level_module)
                    .map_err(|_| PyValueError::new_err("failed to elaborate"))
            })?;
            Ok(ElaboratedDesign {
                inner: Some(design),
                plugins: Vec::new(),
                specify_annotated: false,
            })
        }
    }

    impl DesignBuilder {
        fn add_source_path(&mut self, py: Python<'_>, path: PathBuf) -> PyResult<()> {
            let inner = &mut self.inner;
            py.detach(|| inner.add_source(&path).map(|_| ()))
                .map_err(|_| PyValueError::new_err(format!("failed to read {}", path.display())))
        }

        fn define_macro(&mut self, name: &str) {
            self.inner
                .define_macro(name, ::vogls::design::Macro::default());
        }
    }

    /// A handle to a signal, from `ElaboratedDesign.signals`. It is valid in every design
    /// compiled from the elaborated design it was resolved in.
    #[pyo3::pyclass(frozen, name = "SignalHandle")]
    pub struct Signal {
        handle: ::vogls::SignalHandle,
        path: Vec<String>,
        writable: bool,
    }

    #[pymethods]
    impl Signal {
        #[getter]
        pub fn path(&self) -> Vec<String> {
            self.path.clone()
        }

        #[getter]
        pub fn writable(&self) -> bool {
            self.writable
        }

        fn __repr__(&self) -> String {
            format!("SignalHandle({:?})", self.path.join("."))
        }
    }

    /// A handle to a Hamming distance trace, from `ElaboratedDesign.trace_hamming_distance`.
    #[pyo3::pyclass(frozen)]
    pub struct HammingDistanceTrace {
        plugin: usize,
    }

    /// An elaborated design. `lower()` turns it into a `LoweredDesign`.
    #[pyo3::pyclass]
    pub struct ElaboratedDesign {
        inner: Option<::vogls::sync::ElaboratedDesign>,
        plugins: Vec<Box<dyn ::vogls::VoglsPlugin>>,
        /// Whether the specify blocks have been annotated, which can only be done once.
        specify_annotated: bool,
    }

    impl ElaboratedDesign {
        fn design(&mut self) -> PyResult<&mut ::vogls::sync::ElaboratedDesign> {
            self.inner
                .as_mut()
                .ok_or_else(|| PyValueError::new_err("the design has already been lowered"))
        }
    }

    #[pymethods]
    impl ElaboratedDesign {
        /// Resolve signals, to read and write them in the compiled `Design`.
        #[getter]
        fn signals(slf: Py<Self>) -> ElaboratedSignals {
            ElaboratedSignals { design: slf }
        }

        /// Annotate the delays in the SDF file at `path`, for the instance at the hierarchical
        /// `scope` (e.g. `"tb.dut"`), or for the top-level module.
        #[pyo3(signature = (path, *, scope = None))]
        fn annotate_sdf<'py>(
            mut slf: PyRefMut<'py, Self>,
            py: Python<'_>,
            path: PathBuf,
            scope: Option<String>,
        ) -> PyResult<PyRefMut<'py, Self>> {
            let design = slf.design()?;
            py.detach(|| design.annotate_sdf(&path, scope.as_deref()))
                .map_err(|err| PyValueError::new_err(format!("failed to annotate SDF: {err}")))?;
            Ok(slf)
        }

        /// Annotate the delays of the `specify` blocks in the design, for all modules that have
        /// them. Call it after any `annotate_sdf`, as the CLI does, and only once.
        fn annotate_specify<'py>(
            mut slf: PyRefMut<'py, Self>,
            py: Python<'_>,
        ) -> PyResult<PyRefMut<'py, Self>> {
            if slf.specify_annotated {
                return Err(PyValueError::new_err(
                    "the specify blocks have already been annotated",
                ));
            }
            let design = slf.design()?;
            py.detach(|| design.annotate_specify()).map_err(|err| {
                PyValueError::new_err(format!("failed to annotate specify blocks: {err}"))
            })?;
            slf.specify_annotated = true;
            Ok(slf)
        }

        /// Dump a VCD trace of the whole design to `path`.
        fn trace_vcd<'py>(mut slf: PyRefMut<'py, Self>, path: PathBuf) -> PyResult<PyRefMut<'py, Self>> {
            slf.design()?.trace_vcd(path);
            Ok(slf)
        }

        /// Add a trace of the Hamming distance over all signals in the design.
        ///
        /// The trace records nothing until `Design.start_trace` starts it, and recording costs
        /// nothing while it is stopped.
        pub fn trace_hamming_distance(&mut self) -> PyResult<HammingDistanceTrace> {
            self.design()?;
            self.plugins
                .push(Box::new(vogls_trace::HammingDistancePlugin::stopped()));
            Ok(HammingDistanceTrace {
                plugin: self.plugins.len() - 1,
            })
        }

        /// Lower the design and run `opt_rounds` rounds of optimization over it.
        ///
        /// This consumes the elaborated design: resolve all signals and add all traces before
        /// lowering.
        #[pyo3(signature = (*, opt_rounds = 2))]
        pub fn lower(&mut self, py: Python<'_>, opt_rounds: u8) -> PyResult<LoweredDesign> {
            self.design()?;
            let design = self.inner.take().unwrap();
            let plugins = std::mem::take(&mut self.plugins);
            py.detach(|| {
                let mut design = design
                    .lower(plugins)
                    .map_err(|_| PyValueError::new_err("failed to lower"))?;
                design.optimize(::vogls::Optimizations {
                    rounds: opt_rounds,
                    flags: ::vogls::OptFlags::ALL,
                });
                Ok(LoweredDesign {
                    inner: Some(design),
                })
            })
        }
    }

    /// The signals of an `ElaboratedDesign`, see `ElaboratedDesign.signals`.
    #[pyo3::pyclass(frozen)]
    pub struct ElaboratedSignals {
        design: Py<ElaboratedDesign>,
    }

    #[pymethods]
    impl ElaboratedSignals {
        /// A handle to read and/or write the signal `name`, as `options` (`"r"`, `"w"` or
        /// `"rw"`) says.
        ///
        /// `name` is a hierarchical path from the top-level module, either dotted
        /// (`"dut.core.state"`) or as a list of names. A signal that is only read leaves the
        /// optimizer free to assume nothing outside the design drives it.
        #[pyo3(signature = (name, *, options = Wrap(HandleOptions::Read)))]
        fn resolve(
            &self,
            py: Python<'_>,
            name: SignalPath,
            options: Wrap<HandleOptions>,
        ) -> PyResult<Signal> {
            let (SignalPath(path), Wrap(options)) = (name, options);
            let handle = self.design.borrow_mut(py).design()?.handle(&path, options);
            let Some(handle) = handle else {
                return Err(PyValueError::new_err(format!(
                    "no signal {:?} in the design",
                    path.join(".")
                )));
            };
            Ok(Signal {
                handle,
                path,
                writable: matches!(options, HandleOptions::Write | HandleOptions::ReadWrite),
            })
        }
    }

    /// A lowered design, ready to be compiled.
    #[pyo3::pyclass]
    pub struct LoweredDesign {
        inner: Option<::vogls::LoweredDesign>,
    }

    impl LoweredDesign {
        fn compile(
            &mut self,
            py: Python<'_>,
            f: impl FnOnce(
                ::vogls::LoweredDesign,
            ) -> Result<
                (::vogls::Design, ::vogls::DesignState),
                Box<dyn std::error::Error>,
            > + Send,
        ) -> PyResult<(State, Design)> {
            let design = self
                .inner
                .take()
                .ok_or_else(|| PyValueError::new_err("the design has already been compiled"))?;
            let (design, state) = py
                .detach(|| f(design).map_err(|err| err.to_string()))
                .map_err(|err| PyValueError::new_err(format!("failed to compile: {err}")))?;
            Ok((
                State { inner: state },
                Design {
                    inner: Arc::new(design),
                },
            ))
        }
    }

    #[pymethods]
    #[allow(clippy::wrong_self_convention)]
    impl LoweredDesign {
        /// Compile to bytecode, giving the initial state and the design.
        pub fn to_bytecode(&mut self, py: Python<'_>) -> PyResult<(State, Design)> {
            self.compile(py, ::vogls::LoweredDesign::to_bytecode)
        }

        /// Compile to native code with Cranelift, giving the initial state and the design.
        pub fn to_cranelift(&mut self, py: Python<'_>) -> PyResult<(State, Design)> {
            self.compile(py, ::vogls::LoweredDesign::to_cranelift)
        }
    }

    /// A compiled design. It holds no simulation state itself: every method takes the `State`
    /// to act on.
    #[pyo3::pyclass(frozen)]
    pub struct Design {
        inner: Arc<::vogls::Design>,
    }

    /// The state of a simulation of a `Design`: the values of all signals, the pending events
    /// and the traces.
    #[pyo3::pyclass(skip_from_py_object)]
    #[derive(Clone)]
    pub struct State {
        inner: ::vogls::DesignState,
    }

    #[pymethods]
    impl State {
        /// An independent copy of this state, to continue the simulation from.
        pub fn fork(&self, py: Python<'_>) -> Self {
            py.detach(|| self.clone())
        }

        /// The simulation time, in the precision of the design's timescale.
        #[getter]
        pub fn time(&self) -> u64 {
            self.inner.runtime().time
        }
    }

    impl Design {
        fn trace<'a>(
            state: &'a mut State,
            trace: &HammingDistanceTrace,
        ) -> PyResult<&'a mut vogls_trace::RtHammingDistance> {
            let plugin = state
                .inner
                .plugins_mut()
                .get_mut(trace.plugin)
                .ok_or_else(|| PyValueError::new_err("the trace is not part of this design"))?;
            (plugin.as_mut() as &mut dyn std::any::Any)
                .downcast_mut::<vogls_trace::RtHammingDistance>()
                .ok_or_else(|| PyValueError::new_err("the trace is not part of this design"))
        }
    }

    #[pymethods]
    impl Design {
        /// Read and write the signals resolved on the `ElaboratedDesign`.
        #[getter]
        fn signals(slf: Py<Self>) -> DesignSignals {
            DesignSignals { design: slf }
        }

        /// Run `state` until the absolute `time`.
        pub fn run_until(
            &self,
            py: Python<'_>,
            mut state: PyRefMut<State>,
            time: u64,
        ) -> PyResult<()> {
            let state = &mut state.inner;
            py.detach(|| {
                self.inner
                    .run(state, &mut StdWorld::new(), time)
                    .map_err(|e| PyException::new_err(e.to_string()))
            })
        }

        /// Run `state` for `duration`, in the precision of the design's timescale, past its
        /// current time.
        pub fn run_for(
            &self,
            py: Python<'_>,
            state: PyRefMut<State>,
            duration: u64,
        ) -> PyResult<()> {
            let time = state
                .inner
                .runtime()
                .time
                .checked_add(duration)
                .ok_or_else(|| PyValueError::new_err("simulation time overflows"))?;
            self.run_until(py, state, time)
        }

        /// Start recording `trace` in `state` from its current time, with the current signal
        /// values as the baseline. Anything recorded before is discarded.
        ///
        /// A forked state carries the trace along: forking a state with a running trace forks
        /// the recording too.
        pub fn start_trace(
            &self,
            mut state: PyRefMut<State>,
            trace: &HammingDistanceTrace,
        ) -> PyResult<()> {
            let runtime = state.inner.runtime();
            let (time, heap) = (runtime.time, runtime.heap.clone());
            Self::trace(&mut state, trace)?.start(time, &heap);
            Ok(())
        }

        /// Stop recording `trace` in `state` and take what it recorded, as a `HammingDistance`.
        pub fn extract_trace<'py>(
            &self,
            py: Python<'py>,
            mut state: PyRefMut<State>,
            trace: &HammingDistanceTrace,
        ) -> PyResult<Bound<'py, PyAny>> {
            let trace = Self::trace(&mut state, trace)?;
            if !trace.is_running() {
                return Err(PyValueError::new_err(
                    "the trace is not running; call start_trace first",
                ));
            }
            let (times, distances) = trace.stop();
            // `Array` and `HammingDistance` are defined in Python, in the `vogls` package.
            let vogls = py.import("vogls")?;
            let array_class = vogls.getattr("Array")?;
            let array = |v| {
                let array = PyArray(Array::UInts(UIntArray::U64(Buffer::from_vec(v))));
                array_class.call_method1("_from_py", (array,))
            };
            vogls
                .getattr("HammingDistance")?
                .call1((array(times)?, array(distances)?))
        }
    }

    /// The signals of a `Design`, see `Design.signals`.
    #[pyo3::pyclass(frozen)]
    pub struct DesignSignals {
        design: Py<Design>,
    }

    #[pymethods]
    impl DesignSignals {
        /// The width of `signal` in bits.
        fn width(&self, signal: &Signal) -> u32 {
            self.design.get().inner.resolve_handle_width(signal.handle).get()
        }

        /// Write `value` into `signal`, where it stays until a driver of the signal updates it.
        ///
        /// `value` is a `Bits`, an `int` or a Verilog literal such as `"1'b0"` or `"8'hzz"`. A
        /// value narrower than the signal is zero-extended. A wider one is an error, unless the
        /// bits that do not fit are all zero. A negative `int` is taken in two's complement.
        fn set(
            &self,
            mut state: PyRefMut<State>,
            signal: &Signal,
            value: &Bound<'_, PyAny>,
        ) -> PyResult<()> {
            let design = &self.design.get().inner;
            if !signal.writable {
                return Err(PyValueError::new_err(format!(
                    "{} was resolved without write access (options \"w\" or \"rw\") and cannot be written",
                    signal.__repr__()
                )));
            }
            let width = design.resolve_handle_width(signal.handle);
            let mut bits = to_bits(value, width)?.clone_lowering_mode();
            if bits.size() > width {
                let fits = bits.truncate(width).zero_extend(bits.size()) == bits;
                if !fits {
                    return Err(PyValueError::new_err(format!(
                        "a {}-bit value does not fit {}, which is {} bits wide",
                        bits.size(),
                        signal.__repr__(),
                        width
                    )));
                }
            }
            if bits.size() != width {
                bits = bits.truncate_or_zero_extend(width);
            }
            if bits.contains_special()
                && design.handle_mode(signal.handle) == ::vogls::LogicMode::TwoValue
            {
                return Err(PyValueError::new_err(format!(
                    "cannot write x or z bits into the two-valued {}",
                    signal.__repr__()
                )));
            }
            design.write_handle(&mut state.inner, signal.handle, &bits);
            Ok(())
        }

        /// The current value of `signal`.
        fn get(&self, state: PyRef<State>, signal: &Signal) -> Bits {
            Bits {
                inner: self.design.get().inner.read_handle(&state.inner, signal.handle),
            }
        }
    }

    /// `value` as bits, with integers and unsized literals `width` bits wide.
    fn to_bits(value: &Bound<'_, PyAny>, width: VectorSize) -> PyResult<vogls::Bits> {
        if let Ok(bits) = value.cast::<Bits>() {
            return Ok(bits.get().inner.clone());
        }
        // This includes `bool`.
        if value.is_instance_of::<pyo3::types::PyInt>() {
            return int_to_bits(value, width);
        }
        if let Ok(s) = value.cast::<pyo3::types::PyString>() {
            return literal_to_bits(value, s.to_str()?, width);
        }
        let type_name = if value.is_instance_of::<pyo3::types::PyType>() {
            value.str()?.to_string()
        } else {
            format!("of type '{}'", value.get_type().name()?)
        };
        Err(PyTypeError::new_err(format!(
            "cannot write {type_name} into a signal"
        )))
    }

    /// The integer `value` as `width` bits, in two's complement if it is negative.
    fn int_to_bits(value: &Bound<'_, PyAny>, width: VectorSize) -> PyResult<vogls::Bits> {
        let py = value.py();
        let original = value.call_method0("__index__")?;
        let doesnt_fit = || {
            PyValueError::new_err(format!("{original} does not fit in {width} bits"))
        };
        let one = 1u32.into_pyobject(py)?;
        let limit = one.lshift(width.get())?;
        let mut value = original.clone();
        if value.lt(0)? {
            if value.lt(one.lshift(width.get() - 1)?.neg()?)? {
                return Err(doesnt_fit());
            }
            value = value.bitand(limit.sub(1)?)?;
        }
        if value.ge(&limit)? {
            return Err(doesnt_fit());
        }
        let hex: String = value.call_method1("__format__", ("x",))?.extract()?;
        parse_radix(&hex, 16, width)
    }

    /// Parse a Verilog literal such as `"8'hzz"`, or a plain decimal number.
    fn literal_to_bits(
        value: &Bound<'_, PyAny>,
        literal: &str,
        width: VectorSize,
    ) -> PyResult<vogls::Bits> {
        let py = value.py();
        let python_int = |s: &str| py.get_type::<pyo3::types::PyInt>().call1((s,));
        let literal: String = literal.chars().filter(|&c| c != ' ').collect();
        if !literal.is_empty() && literal.bytes().all(|b| b.is_ascii_digit()) {
            return int_to_bits(&python_int(&literal)?, width);
        }

        let value_repr = value.repr()?;
        let invalid = || PyValueError::new_err(format!("invalid Verilog literal {value_repr}"));
        let (size, rest) = literal.split_once('\'').ok_or_else(invalid)?;
        let rest = rest.strip_prefix(['s', 'S']).unwrap_or(rest);
        let mut chars = rest.chars();
        let base = chars.next().ok_or_else(invalid)?.to_ascii_lowercase();
        let digits = chars.as_str();
        let valid_digit = |c: char| c.is_ascii_hexdigit() || "xXzZ?_".contains(c);
        if !size.bytes().all(|b| b.is_ascii_digit())
            || !"bodh".contains(base)
            || digits.is_empty()
            || !digits.chars().all(valid_digit)
        {
            return Err(invalid());
        }
        let size = if size.is_empty() {
            width
        } else {
            size.parse().map_err(|_| invalid())?
        };

        let radix = match base {
            'b' => 2,
            'o' => 8,
            'h' => 16,
            _ => {
                if digits.contains(|c| "xXzZ?".contains(c)) {
                    return Err(PyValueError::new_err(format!(
                        "x or z in a decimal literal is not supported: {}",
                        value.repr()?
                    )));
                }
                let n = python_int(&digits.replace('_', ""))?;
                if n.ge(1u32.into_pyobject(py)?.lshift(size.get())?)? {
                    return Err(PyValueError::new_err(format!(
                        "{} does not fit in {size} bits",
                        value.repr()?
                    )));
                }
                let hex: String = n.call_method1("__format__", ("x",))?.extract()?;
                return parse_radix(&hex, 16, size);
            }
        };
        parse_radix(digits, radix, size)
    }

    fn parse_radix(digits: &str, radix: u32, size: VectorSize) -> PyResult<vogls::Bits> {
        let (parsed, name) = match radix {
            2 => (vogls::Bits::parse_binary(digits, size), "binary"),
            8 => (vogls::bits::parse::parse_bits_octal(digits, size), "octal"),
            _ => (vogls::Bits::parse_hexadecimal(digits, size), "hexadecimal"),
        };
        parsed.map_err(|_| PyValueError::new_err(format!("invalid {name}")))
    }

    static CONFIG: LazyLock<Mutex<Config>> = LazyLock::new(|| Mutex::new(Config::load_initial()));

    #[pyo3::pyclass(from_py_object)]
    #[derive(Clone)]
    pub struct Config {
        pub num_threads: Option<usize>,
    }
    #[pyclass]
    #[derive(Default)]
    pub struct ConfigOverrides {
        pub num_threads: Option<Option<usize>>,
    }

    impl Config {
        pub fn load_initial() -> Self {
            Self {
                num_threads: Some(0),
            }
        }

        pub fn with_overrides(&self, overrides: &ConfigOverrides) -> Config {
            Self {
                num_threads: overrides.num_threads.unwrap_or(self.num_threads),
            }
        }
    }

    #[pymethods]
    impl Config {
        #[staticmethod]
        pub fn current() -> Self {
            CONFIG.lock().unwrap().deref().clone()
        }

        fn __repr__(&self) -> String {
            let Self { num_threads } = self;
            format!("Config {{ num_threads: {num_threads:?} }}")
        }
    }

    #[pymethods]
    impl ConfigOverrides {
        #[staticmethod]
        pub fn empty() -> Self {
            Self::default()
        }

        fn __repr__(&self) -> String {
            use std::fmt::Write;
            let Self { num_threads } = self;
            let mut s = String::from("PartialConfig { ");
            let mut fst = true;
            if let Some(num_threads) = num_threads {
                if !fst {
                    write!(&mut s, ", ").unwrap();
                }
                write!(&mut s, "num_threads: {num_threads:?}").unwrap();
                #[allow(unused_assignments)]
                {
                    fst = false;
                }
            }
            s.push_str(" }");
            s
        }
    }

    #[pymethods]
    impl Bits {
        #[staticmethod]
        pub fn from_binary(size: vogls::VectorSize, value: &str) -> PyResult<Self> {
            Ok(Self {
                inner: vogls::Bits::parse_binary(value, size)
                    .map_err(|_| PyValueError::new_err("invalid binary"))?,
            })
        }

        #[staticmethod]
        pub fn from_hex(size: vogls::VectorSize, value: &str) -> PyResult<Self> {
            Ok(Self {
                inner: vogls::Bits::parse_hexadecimal(value, size)
                    .map_err(|_| PyValueError::new_err("invalid binary"))?,
            })
        }

        #[staticmethod]
        pub fn from_octal(size: vogls::VectorSize, value: &str) -> PyResult<Self> {
            Ok(Self {
                inner: vogls::bits::parse::parse_bits_octal(value, size)
                    .map_err(|_| PyValueError::new_err("invalid octal"))?,
            })
        }

        /// `size` random bits from a generator seeded with `seed`.
        #[staticmethod]
        #[pyo3(signature = (size, seed, two_value_logic=true))]
        pub fn random_from_seed(size: vogls::VectorSize, seed: u64, two_value_logic: bool) -> Self {
            Self {
                inner: vogls::bits::random::rand_bits_from_seed(
                    size,
                    if two_value_logic {
                        vogls::bits::Mode::TwoValue
                    } else {
                        vogls::bits::Mode::FourValue
                    },
                    seed,
                ),
            }
        }

        /// Whether any of the bits is `x` or `z`.
        #[getter]
        pub fn has_unknown(&self) -> bool {
            self.inner.contains_special()
        }

        pub fn to_binary(&self) -> String {
            self.inner
                .display(&BitsFormatOptions {
                    prefix: false,
                    base: vogls::BitsFormatBase::Binary,
                    separator: None,
                    align: None,
                    signed: false,
                    fill: '0',
                    width: vogls::BitsFormatWidth::Expand,
                })
                .to_string()
        }

        fn __int__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
            if self.inner.contains_special() {
                return Err(PyValueError::new_err(format!(
                    "cannot convert {} with x or z bits to int",
                    self.__repr__()
                )));
            }
            py.get_type::<pyo3::types::PyInt>()
                .call1((self.to_hex(), 16))
        }

        fn __repr__(&self) -> String {
            format!("{}'h{}", self.inner.size(), self.to_hex().to_lowercase())
        }

        fn __eq__(&self, other: &Self) -> bool {
            self.inner.clone_lowering_mode() == other.inner.clone_lowering_mode()
        }

        #[staticmethod]
        #[pyo3(signature = (size, two_value_logic=false))]
        pub fn random(
            py: pyo3::Python<'_>,
            size: vogls::VectorSize,
            two_value_logic: bool,
        ) -> Self {
            py.detach(|| Self {
                inner: vogls::bits::random::rand_bits(
                    size,
                    if two_value_logic {
                        vogls::bits::Mode::TwoValue
                    } else {
                        vogls::bits::Mode::FourValue
                    },
                ),
            })
        }

        pub fn to_hex(&self) -> String {
            self.inner
                .display(&BitsFormatOptions {
                    prefix: false,
                    base: vogls::BitsFormatBase::UpperHex,
                    separator: Some('_'),
                    align: None,
                    signed: false,
                    fill: '0',
                    width: vogls::BitsFormatWidth::Expand,
                })
                .to_string()
        }

        pub fn slice(&self, offset: u32, size: VectorSize) -> Self {
            Self {
                inner: self.inner.logical_shift_right(offset).truncate(size),
            }
        }

        #[getter]
        pub fn size(&self) -> VectorSize {
            self.inner.size()
        }
    }

    #[pyo3::pyclass(frozen)]
    pub struct Trace(vogls_trace::Trace);

    #[pyo3::pymethods]
    impl Trace {
        pub fn hamming_distance(&self, py: pyo3::Python<'_>) -> pyo3::Py<pyo3::types::PyTuple> {
            let (times, hds) = py.detach(|| self.0.hamming_distance());
            let times = pyo3::types::PyList::new(py, times).unwrap();
            let hds = pyo3::types::PyList::new(py, hds).unwrap();
            pyo3::types::PyTuple::new(py, vec![times, hds])
                .unwrap()
                .into()
        }
    }

    #[pyo3::pyclass(frozen)]
    pub struct PyLazyDesign(Arc<vogls_plan::design::LazyDesign>);

    #[pymethods]
    impl PyLazyDesign {
        #[new]
        #[pyo3(signature = (
            paths,
            top_level_module = None,
            defines = Vec::new(),
            sdf = Vec::new(),
            mode = "two_value",
            opt_rounds = 2,
        ))]
        fn new(
            paths: Vec<PathBuf>,
            top_level_module: Option<String>,
            defines: Vec<String>,
            sdf: Vec<(Option<String>, PathBuf)>,
            mode: &str,
            opt_rounds: u8,
        ) -> PyResult<Self> {
            let mode = match mode {
                "two_value" => ::vogls::LogicMode::TwoValue,
                "four_value" => ::vogls::LogicMode::FourValue,
                other => {
                    return Err(PyValueError::new_err(format!(
                        "unknown mode {other:?}; expected 'two_value' or 'four_value'"
                    )));
                }
            };
            Ok(Self(Arc::new(vogls_plan::design::LazyDesign {
                sources: paths,
                top_level_module,
                defines,
                sdf,
                mode,
                opt_rounds,
                trace: true,
                handles: VgHashSet::default(),
            })))
        }

        pub fn run(&self) -> PyRun {
            PyRun(Arc::new(Mutex::new(self.0.clone().run())))
        }
    }

    #[pyo3::pyclass(frozen)]
    pub struct PyRun(Arc<Mutex<vogls_plan::run::DslLazyRun>>);

    #[pymethods]
    impl PyRun {
        pub fn run_for(&self, time: u64) -> Self {
            self.0
                .lock()
                .unwrap()
                .steps
                .push(DslLazyStep::RunFor(vogls_plan::design::Time {
                    value: time,
                    unit: TimeUnit::Femptoseconds,
                }));
            Self(self.0.clone())
        }

        pub fn repeat(&self, n: usize) -> Self {
            self.0.lock().unwrap().steps.push(DslLazyStep::Repeat(n));
            Self(self.0.clone())
        }

        pub fn trace_start(&self) -> Self {
            self.0.lock().unwrap().steps.push(DslLazyStep::TraceStart);
            Self(self.0.clone())
        }
        pub fn trace_stop(&self) -> Self {
            self.0.lock().unwrap().steps.push(DslLazyStep::TraceStop);
            Self(self.0.clone())
        }

        pub fn set_signal(&self, name: Vec<String>, value: Py<PyLazyArray>) -> Self {
            self.0.lock().unwrap().steps.push(DslLazyStep::SetSignal(
                vogls_plan::design::SignalRef { inner: name },
                value.get().0.clone(),
            ));
            Self(self.0.clone())
        }

        pub fn hamming_distance(&self, name: String) -> Self {
            let mut inner = self.0.lock().unwrap();
            inner.hamming_distance(name);
            Self(self.0.clone())
        }

        pub fn finish(&self, py: Python<'_>) -> PyResult<Py<PyLazyPlan>> {
            let run = self.0.lock().unwrap().clone();
            Py::new(py, PyLazyPlan(run.finish()))
        }
    }

    /// Compute `dsl` without holding the GIL, so that compiling and running designs does not
    /// block other Python threads. Python callbacks in the plan re-acquire it themselves.
    fn lazy_compute<Dsl: DslNode + Sync, Lazy: ComputeNode + GraphItem>(
        overrides: &Bound<ConfigOverrides>,
        dsl: &Dsl,
    ) -> PyResult<Lazy::Output>
    where
        Lazy::Output: Send,
    {
        let py = overrides.py();
        let overrides = overrides.borrow();
        let overrides = overrides.deref();
        let result = py.detach(|| {
            let (lazy_key, mut graph) = vogls_plan::dsl::convert(dsl)?;
            let gbl_cfg = CONFIG.lock().unwrap();
            let cfg = gbl_cfg.with_overrides(overrides);
            drop(gbl_cfg);
            let ctx = vogls_plan::compute::ComputeContext::new(cfg.num_threads);
            vogls_plan::compute::compute::<Lazy>(lazy_key, &mut graph, &ctx)
        })?;
        Ok(result)
    }
    fn lazy_dot_string<Dsl: DslNode>(dsl: &Dsl) -> PyResult<String> {
        let (lazy_key, graph) = vogls_plan::dsl::convert(dsl)?;
        let result = display_dot(&[lazy_key], &graph).to_string();
        Ok(result)
    }

    fn parse_uint_type(name: &str) -> PyResult<UIntType> {
        Ok(match name {
            "u8" => UIntType::U8,
            "u16" => UIntType::U16,
            "u32" => UIntType::U32,
            "u64" => UIntType::U64,
            other => {
                return Err(PyValueError::new_err(format!(
                    "unknown output_dtype {other:?}; expected one of 'u8', 'u16', 'u32', 'u64'"
                )));
            }
        })
    }

    /// Coerce a Python `int` bound to the *input*'s dtype.
    fn coerce_bound(bound: Option<Bound<'_, PyAny>>, data: DataType) -> PyResult<Option<Value>> {
        let Some(bound) = bound else {
            return Ok(None);
        };
        Ok(Some(match data {
            DataType::UInt(UIntType::U8) => Value::UInt(UIntValue::U8(bound.extract()?)),
            DataType::UInt(UIntType::U16) => Value::UInt(UIntValue::U16(bound.extract()?)),
            DataType::UInt(UIntType::U32) => Value::UInt(UIntValue::U32(bound.extract()?)),
            DataType::UInt(UIntType::U64) => Value::UInt(UIntValue::U64(bound.extract()?)),
            DataType::Int => Value::Int(bound.extract()?),
            DataType::Float => Value::Float(bound.extract()?),
            DataType::Bits(size) => {
                // A Python `int` is placed in a vector of the input's own width.
                let value = bound.extract::<u64>()?;
                if size.get() < 64 && value >= (1u64 << size.get()) {
                    return Err(PyValueError::new_err(format!(
                        "bound {value} does not fit the input's {}-bit vectors",
                        size.get()
                    )));
                }
                Value::Bits(vogls::Bits::from_u64(size, value))
            }
        }))
    }

    /// Validate the Gaussian parameters and resolve `seed = None`.
    fn build_noise(stddev: f64, mean: f64, seed: Option<u64>) -> PyResult<Noise> {
        // Box-Muller is symmetric, so a negative `stddev` would be silently
        // indistinguishable from its absolute value.
        if !stddev.is_finite() || stddev < 0.0 {
            return Err(PyValueError::new_err(format!(
                "noise stddev must be finite and non-negative, got {stddev}"
            )));
        }
        // A NaN parameter poisons the entire output array.
        if !mean.is_finite() {
            return Err(PyValueError::new_err(format!(
                "noise mean must be finite, got {mean}"
            )));
        }
        Ok(Noise {
            stddev,
            mean,
            seed: seed.unwrap_or_else(rand::random::<u64>),
        })
    }

    #[pyo3::pyclass(frozen)]
    pub struct PyLazyPlan(DslLazyPlan);
    #[pyo3::pyclass(frozen)]
    pub struct PyLazyRunVector(DslRunVector);
    #[pyo3::pyclass(frozen)]
    pub struct PyLazyArray(DslLazyArray);
    #[pyo3::pyclass(frozen)]
    pub struct PyLazyValue(DslLazyValue);
    #[pyo3::pyclass(frozen)]
    pub struct PyPlan(Plan);
    #[pyo3::pyclass(frozen)]
    pub struct PyRunVector(RunVector);
    #[pyo3::pyclass(frozen)]
    pub struct PyArray(pub(crate) Array);
    #[pyo3::pyclass(frozen)]
    pub struct PyValue(Value);

    pub struct PyOutput(Output);
    pub struct PyLazyOutput(DslLazyOutput);

    impl<'py> IntoPyObject<'py> for PyOutput {
        type Target = PyAny;
        type Output = Bound<'py, PyAny>;
        type Error = PyErr;

        fn into_pyobject(self, py: Python<'py>) -> Result<Self::Output, Self::Error> {
            Ok(match self.0 {
                Output::Value(v) => PyValue(v).into_pyobject(py)?.into_any(),
                Output::Array(a) => PyArray(a).into_pyobject(py)?.into_any(),
                Output::Plan(p) => PyPlan(p).into_pyobject(py)?.into_any(),
                Output::RunVector(r) => PyRunVector(r).into_pyobject(py)?.into_any(),
            })
        }
    }
    impl<'py> IntoPyObject<'py> for PyLazyOutput {
        type Target = PyAny;
        type Output = Bound<'py, PyAny>;
        type Error = PyErr;

        fn into_pyobject(self, py: Python<'py>) -> Result<Self::Output, Self::Error> {
            Ok(match self.0.ty().kind() {
                TypeKind::Value => PyLazyValue(self.0.clone().extract_value())
                    .into_pyobject(py)?
                    .into_any(),
                TypeKind::Array => PyLazyArray(self.0.clone().extract_array())
                    .into_pyobject(py)?
                    .into_any(),
                TypeKind::Plan => PyLazyPlan(self.0.clone().extract_plan())
                    .into_pyobject(py)?
                    .into_any(),
                TypeKind::RunVector => PyLazyRunVector(self.0.clone().extract_run_vector())
                    .into_pyobject(py)?
                    .into_any(),
            })
        }
    }

    impl FromPyObject<'_, '_> for PyOutput {
        type Error = PyErr;

        fn extract(obj: Borrowed<'_, '_, PyAny>) -> Result<Self, Self::Error> {
            if let Ok(b) = obj.cast::<PyValue>() {
                return Ok(PyOutput(Output::Value(b.borrow().0.clone())));
            }
            if let Ok(b) = obj.cast::<PyArray>() {
                return Ok(PyOutput(Output::Array(b.borrow().0.clone())));
            }
            if let Ok(b) = obj.cast::<PyPlan>() {
                return Ok(PyOutput(Output::Plan(b.borrow().0.clone())));
            }
            if let Ok(b) = obj.cast::<PyRunVector>() {
                return Ok(PyOutput(Output::RunVector(b.borrow().0.clone())));
            }
            Err(PyTypeError::new_err(
                "expected one of Value, Array, Plan, or RunVector",
            ))
        }
    }
    impl FromPyObject<'_, '_> for PyLazyOutput {
        type Error = PyErr;

        fn extract(obj: Borrowed<'_, '_, PyAny>) -> Result<Self, Self::Error> {
            if let Ok(b) = obj.cast::<PyLazyValue>() {
                return Ok(PyLazyOutput(b.borrow().0.clone().into()));
            }
            if let Ok(b) = obj.cast::<PyLazyArray>() {
                return Ok(PyLazyOutput(b.borrow().0.clone().into()));
            }
            if let Ok(b) = obj.cast::<PyLazyPlan>() {
                return Ok(PyLazyOutput(b.borrow().0.clone().into()));
            }
            if let Ok(b) = obj.cast::<PyLazyRunVector>() {
                return Ok(PyLazyOutput(b.borrow().0.clone().into()));
            }
            Err(PyTypeError::new_err(
                "expected one of Value, Array, Plan, or RunVector",
            ))
        }
    }

    #[pymethods]
    impl PyLazyPlan {
        pub fn compute(&self, overrides: Bound<ConfigOverrides>) -> PyResult<PyPlan> {
            lazy_compute::<_, LazyPlan>(&overrides, &self.0).map(PyPlan)
        }
        pub fn to_dot_graph(&self) -> PyResult<String> {
            lazy_dot_string::<_>(&self.0)
        }

        #[staticmethod]
        pub fn from_dict(dict: Bound<pyo3::types::PyDict>) -> PyResult<Self> {
            let mut components = IndexMap::<String, DslLazyOutput>::default();
            for (key, value) in dict.iter() {
                let key = key.str()?;
                let value = value.extract::<PyLazyOutput>()?;
                _ = components.insert(key.to_string(), value.0);
            }
            Ok(Self(DslLazyPlan::from_components(components)))
        }

        pub fn get(&self, key: String) -> PyLazyOutput {
            PyLazyOutput(
                DslPlanComponent {
                    plan: self.0.clone(),
                    key,
                }
                .build(),
            )
        }
    }
    #[pymethods]
    impl PyPlan {
        #[staticmethod]
        pub fn from_dict(dict: Bound<pyo3::types::PyDict>) -> PyResult<Self> {
            let mut components = IndexMap::<String, Output>::default();
            for (key, value) in dict.iter() {
                let key = key.str()?;
                let value = value.extract::<PyOutput>()?;
                _ = components.insert(key.to_string(), value.0);
            }
            Ok(Self(Plan::from_components(components)))
        }

        pub fn lazy(&self) -> PyLazyPlan {
            PyLazyPlan(self.0.to_lazy_dsl())
        }

        pub fn get(&self, key: String) -> PyOutput {
            PyOutput(self.0.components[&key].clone())
        }
    }

    #[pymethods]
    impl PyLazyArray {
        pub fn compute(&self, overrides: Bound<ConfigOverrides>) -> PyResult<PyArray> {
            lazy_compute::<_, LazyArray>(&overrides, &self.0).map(PyArray)
        }
        pub fn to_dot_graph(&self) -> PyResult<String> {
            lazy_dot_string::<_>(&self.0)
        }

        pub fn window_sum(
            &self,
            by: Bound<PyLazyArray>,
            width: u64,
            start: u64,
            end: u64,
        ) -> PyResult<PyLazyArray> {
            Ok(PyLazyArray(build_array_map(
                WindowSum { width, start, end },
                [self.0.clone(), by.get().0.clone()],
            )?))
        }

        pub fn expand(&self) -> PyResult<PyLazyArray> {
            Ok(PyLazyArray(build_array_map(Expand, [self.0.clone()])?))
        }

        #[pyo3(signature = (*, output_dtype = "u16", lowerbound = None, upperbound = None))]
        pub fn quantize(
            &self,
            output_dtype: &str,
            lowerbound: Option<Bound<'_, PyAny>>,
            upperbound: Option<Bound<'_, PyAny>>,
        ) -> PyResult<PyLazyArray> {
            let data = self.0.ty().data;
            let quantize = Quantize {
                lower: coerce_bound(lowerbound, data)?,
                upper: coerce_bound(upperbound, data)?,
                output_dtype: parse_uint_type(output_dtype)?,
            };
            Ok(PyLazyArray(build_array_map(quantize, [self.0.clone()])?))
        }

        #[pyo3(signature = (stddev, *, mean = 0.0, seed = None))]
        pub fn noise(&self, stddev: f64, mean: f64, seed: Option<u64>) -> PyResult<PyLazyArray> {
            let noise = build_noise(stddev, mean, seed)?;
            Ok(PyLazyArray(build_array_map(noise, [self.0.clone()])?))
        }

        #[staticmethod]
        #[pyo3(signature = (lhs, rhs, order = 1))]
        pub fn ttest(
            lhs: Bound<PyLazyRunVector>,
            rhs: Bound<PyLazyRunVector>,
            order: u32,
        ) -> PyResult<Self> {
            Ok(PyLazyArray(build_run_vector_agg(
                TTest::new(order),
                [lhs.get().0.clone(), rhs.get().0.clone()],
            )?))
        }
        #[staticmethod]
        pub fn mutual_information(
            lhs: Bound<PyLazyRunVector>,
            rhs: Bound<PyLazyRunVector>,
        ) -> PyResult<Self> {
            Ok(PyLazyArray(build_run_vector_agg(
                MutualInformation,
                [lhs.get().0.clone(), rhs.get().0.clone()],
            )?))
        }

        #[staticmethod]
        pub fn pearson_corr(
            lhs: Bound<PyLazyRunVector>,
            rhs: Bound<PyLazyRunVector>,
        ) -> PyResult<Self> {
            Ok(PyLazyArray(build_run_vector_agg(
                PearsonCorrelation,
                [lhs.get().0.clone(), rhs.get().0.clone()],
            )?))
        }

        pub fn entropy(&self) -> PyResult<PyLazyValue> {
            Ok(PyLazyValue(build_array_agg(Entropy, [self.0.clone()])?))
        }

        pub fn map<'py>(&self, f: Bound<'py, PyAny>) -> PyResult<PyLazyArray> {
            Ok(PyLazyArray(build_array_map(
                super::anonymous_map::PyAnonymousMap {
                    f: Arc::new(f.unbind()),
                },
                [self.0.clone()],
            )?))
        }

        #[staticmethod]
        #[pyo3(signature = (length, width, seed = None))]
        pub fn random_bits(length: usize, width: NonZeroU32, seed: Option<u64>) -> Self {
            Self(
                RandomBits {
                    length,
                    width,
                    seed: seed.unwrap_or(0),
                }
                .build(),
            )
        }

        pub fn get(&self, at: usize) -> PyResult<PyLazyValue> {
            Ok(PyLazyValue(build_array_agg(
                ArrayGet(at),
                [self.0.clone()],
            )?))
        }

        pub fn repeat(&self, n: usize) -> PyResult<PyLazyRunVector> {
            let ty = self.0.ty();
            Ok(PyLazyRunVector(DslRunVector {
                ty: Arc::new(Type::RunVector(vogls_plan::typing::RunVectorType {
                    data: ty.data,
                    length: ty.length,
                    width: vogls_plan::typing::RunWidth::Constant(n as u64),
                })),
                f: Arc::new(DslRunVectorRepeatArray(self.0.clone(), n)) as _,
            }))
        }
    }
    #[pymethods]
    impl PyArray {
        pub fn lazy(&self) -> PyLazyArray {
            PyLazyArray(self.0.to_lazy_dsl())
        }

        #[staticmethod]
        pub fn from_f64s(arr: Vec<f64>) -> Self {
            Self(Array::Floats(arr.into()))
        }

        #[getter]
        pub fn __array_interface__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
            vogls_plan::numpy::to_array_interface(py, &self.0)
        }

        #[staticmethod]
        pub fn from_array_interface<'py>(
            py: Python<'py>,
            array: Bound<'py, PyAny>,
        ) -> PyResult<Self> {
            vogls_plan::numpy::from_array_interface(py, array).map(Self)
        }

        pub fn as_list(&self, py: pyo3::Python<'_>) -> PyResult<pyo3::Py<pyo3::types::PyList>> {
            use pyo3::types::PyList;
            use vogls_plan::array::{Array, UIntArray};
            Ok(match &self.0 {
                Array::Floats(items) => PyList::new(py, items.iter())?.into(),
                Array::Ints(items) => PyList::new(py, items.iter())?.into(),
                Array::UInts(UIntArray::U8(items)) => PyList::new(py, items.iter())?.into(),
                Array::UInts(UIntArray::U16(items)) => PyList::new(py, items.iter())?.into(),
                Array::UInts(UIntArray::U32(items)) => PyList::new(py, items.iter())?.into(),
                Array::UInts(UIntArray::U64(items)) => PyList::new(py, items.iter())?.into(),
                Array::Bits(..) => todo!(),
            })
        }
    }

    #[pymethods]
    impl PyLazyValue {
        pub fn compute(&self, overrides: Bound<ConfigOverrides>) -> PyResult<PyValue> {
            lazy_compute::<_, LazyValue>(&overrides, &self.0).map(PyValue)
        }
        pub fn to_dot_graph(&self) -> PyResult<String> {
            lazy_dot_string::<_>(&self.0)
        }

        #[staticmethod]
        #[pyo3(signature = (lhs, rhs, order = 1))]
        pub fn ttest(
            lhs: Bound<PyLazyArray>,
            rhs: Bound<PyLazyArray>,
            order: u32,
        ) -> PyResult<Self> {
            Ok(PyLazyValue(build_array_agg(
                TTest::new(order),
                [lhs.get().0.clone(), rhs.get().0.clone()],
            )?))
        }
        #[staticmethod]
        pub fn mutual_information(
            lhs: Bound<PyLazyArray>,
            rhs: Bound<PyLazyArray>,
        ) -> PyResult<Self> {
            Ok(PyLazyValue(build_array_agg(
                MutualInformation,
                [lhs.get().0.clone(), rhs.get().0.clone()],
            )?))
        }

        #[staticmethod]
        pub fn pearson_corr(lhs: Bound<PyLazyArray>, rhs: Bound<PyLazyArray>) -> PyResult<Self> {
            Ok(PyLazyValue(build_array_agg(
                PearsonCorrelation,
                [lhs.get().0.clone(), rhs.get().0.clone()],
            )?))
        }
    }
    #[pymethods]
    impl PyValue {
        pub fn lazy(&self) -> PyLazyValue {
            PyLazyValue(self.0.to_lazy_dsl())
        }

        #[staticmethod]
        pub fn from_float(v: f64) -> Self {
            Self(Value::Float(v))
        }
        #[staticmethod]
        pub fn from_unsigned_int(v: u64) -> Self {
            // A bare Python `int` is widest-width; narrowing is the caller's choice.
            Self(Value::UInt(UIntValue::U64(v)))
        }
        #[staticmethod]
        pub fn from_signed_int(v: i64) -> Self {
            Self(Value::Int(v))
        }

        pub fn repeat(&self, n: usize) -> PyArray {
            PyArray(self.0.repeat(n))
        }

        pub fn as_pyany(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
            match &self.0 {
                Value::Float(v) => v.into_py_any(py),
                Value::Int(v) => v.into_py_any(py),
                Value::UInt(v) => v.to_u64().into_py_any(py),
                Value::Bits(_) => todo!(),
            }
        }

        pub fn extract_float(&self) -> PyResult<f64> {
            match &self.0 {
                Value::Float(v) => Ok(*v),
                _ => todo!(),
            }
        }

        pub fn extract_int(&self) -> PyResult<i64> {
            match &self.0 {
                Value::Int(v) => Ok(*v),
                Value::UInt(v) => Ok(v.to_u64() as i64),
                _ => todo!(),
            }
        }
    }

    #[pyo3::pymethods]
    impl PyLazyRunVector {
        pub fn compute(&self, overrides: Bound<ConfigOverrides>) -> PyResult<PyRunVector> {
            lazy_compute::<_, LazyRunVector>(&overrides, &self.0).map(PyRunVector)
        }
        pub fn to_dot_graph(&self) -> PyResult<String> {
            lazy_dot_string::<_>(&self.0)
        }

        pub fn window_sum(
            &self,
            by: Bound<PyLazyRunVector>,
            width: u64,
            start: u64,
            end: u64,
        ) -> PyResult<PyLazyRunVector> {
            Ok(PyLazyRunVector(build_run_vector_map(
                WindowSum { width, start, end },
                [self.0.clone(), by.get().0.clone()],
            )?))
        }

        pub fn expand(&self) -> PyResult<PyLazyRunVector> {
            Ok(PyLazyRunVector(build_run_vector_map(
                Expand,
                [self.0.clone()],
            )?))
        }

        #[pyo3(signature = (*, output_dtype = "u16", lowerbound = None, upperbound = None))]
        pub fn quantize(
            &self,
            output_dtype: &str,
            lowerbound: Option<Bound<'_, PyAny>>,
            upperbound: Option<Bound<'_, PyAny>>,
        ) -> PyResult<PyLazyRunVector> {
            let data = self.0.ty().data;
            let quantize = Quantize {
                lower: coerce_bound(lowerbound, data)?,
                upper: coerce_bound(upperbound, data)?,
                output_dtype: parse_uint_type(output_dtype)?,
            };
            Ok(PyLazyRunVector(build_run_vector_map(
                quantize,
                [self.0.clone()],
            )?))
        }

        #[pyo3(signature = (stddev, *, mean = 0.0, seed = None))]
        pub fn noise(
            &self,
            stddev: f64,
            mean: f64,
            seed: Option<u64>,
        ) -> PyResult<PyLazyRunVector> {
            let noise = build_noise(stddev, mean, seed)?;
            Ok(PyLazyRunVector(build_run_vector_map(
                noise,
                [self.0.clone()],
            )?))
        }

        pub fn entropy(&self) -> PyResult<PyLazyArray> {
            Ok(PyLazyArray(build_run_vector_agg(
                Entropy,
                [self.0.clone()],
            )?))
        }

        pub fn map<'py>(&self, f: Bound<'py, PyAny>) -> PyResult<PyLazyRunVector> {
            Ok(PyLazyRunVector(build_run_vector_map(
                super::anonymous_map::PyAnonymousMap {
                    f: Arc::new(f.unbind()),
                },
                [self.0.clone()],
            )?))
        }
    }

    #[pyo3::pymethods]
    impl PyRunVector {
        pub fn lazy(&self) -> PyLazyRunVector {
            PyLazyRunVector(
                Output::RunVector(self.0.clone())
                    .to_lazy_dsl()
                    .extract_run_vector(),
            )
        }

        #[getter]
        pub fn __array_interface__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
            vogls_plan::numpy::run_vector_to_array_interface(py, &self.0)
        }

        pub fn as_list(&self, py: pyo3::Python<'_>) -> PyResult<pyo3::Py<pyo3::types::PyList>> {
            let lst = pyo3::types::PyList::new(
                py,
                self.0
                    .array_iter()
                    .map(|arr| PyArray(arr).as_list(py))
                    .collect::<PyResult<Vec<_>>>()?,
            )?;
            Ok(lst.into())
        }
    }
}
