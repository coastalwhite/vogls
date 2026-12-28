use ::vogls::HandleOptions;

/// Monomorphize `$body` once per `UInt` width, with `$T` naming the element type.
macro_rules! with_match_uint_type {(
    $uint_type:expr, | $_:tt $T:ident | $($body:tt)*
) => ({
    macro_rules! __with_uint_ty__ {( $_ $T:ident ) => ( $($body)* )}
    use $crate::array::UIntType::*;
    match $uint_type {
        U8 => __with_uint_ty__! { u8 },
        U16 => __with_uint_ty__! { u16 },
        U32 => __with_uint_ty__! { u32 },
        U64 => __with_uint_ty__! { u64 },
    }
})}

/// [`with_match_uint_type`] for two independently-typed widths.
macro_rules! with_match_uint_type_pair {(
    $lhs_type:expr, $rhs_type:expr, | $_:tt $T:ident, $__:tt $U:ident | $($body:tt)*
) => ({
    macro_rules! __with_uint_ty2__ {( $_ $T:ident, $__ $U:ident ) => ( $($body)* )}
    use $crate::array::UIntType::*;
    match ($lhs_type, $rhs_type) {
        (U8, U8) => __with_uint_ty2__! { u8, u8 },
        (U8, U16) => __with_uint_ty2__! { u8, u16 },
        (U8, U32) => __with_uint_ty2__! { u8, u32 },
        (U8, U64) => __with_uint_ty2__! { u8, u64 },
        (U16, U8) => __with_uint_ty2__! { u16, u8 },
        (U16, U16) => __with_uint_ty2__! { u16, u16 },
        (U16, U32) => __with_uint_ty2__! { u16, u32 },
        (U16, U64) => __with_uint_ty2__! { u16, u64 },
        (U32, U8) => __with_uint_ty2__! { u32, u8 },
        (U32, U16) => __with_uint_ty2__! { u32, u16 },
        (U32, U32) => __with_uint_ty2__! { u32, u32 },
        (U32, U64) => __with_uint_ty2__! { u32, u64 },
        (U64, U8) => __with_uint_ty2__! { u64, u8 },
        (U64, U16) => __with_uint_ty2__! { u64, u16 },
        (U64, U32) => __with_uint_ty2__! { u64, u32 },
        (U64, U64) => __with_uint_ty2__! { u64, u64 },
    }
})}

mod array;
mod buffer;
mod numpy;
mod ops;
#[cfg(unix)]
mod vpi;
mod world;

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
    use std::path::PathBuf;
    use std::sync::Arc;

    use pyo3::exceptions::{PyException, PyIndexError, PyTypeError, PyValueError};
    use pyo3::types::{PyDict, PyList};
    use pyo3::{IntoPyObjectExt, PyAny, PyResult, prelude::*};
    use vogls::runtime::schedule::ScheduleLocation;
    use vogls::{BitsFormatOptions, HandleOptions, VectorSize};

    use super::Wrap;
    use crate::array::{Array, DataType, UIntArray, UIntType, UIntValue, Value};
    use crate::buffer::Buffer;
    #[pymodule_export]
    use crate::world::{World, get_world, set_world};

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
        #[pyo3(signature = (sources = OneOrMany(Vec::new()), *, defines = Vec::new(), include_dirs = Vec::new(), world = None))]
        fn new(
            py: Python<'_>,
            sources: OneOrMany<PathBuf>,
            defines: Vec<String>,
            include_dirs: Vec<PathBuf>,
            world: Option<Py<World>>,
        ) -> PyResult<Self> {
            let mut builder = DesignBuilder {
                inner: ::vogls::DesignBuilder::new(),
            };
            // Sources are tokenized when they are added, so the macros and include directories
            // have to be there first.
            for define in defines {
                builder.define_macro(&define, "")?;
            }
            for include_dir in include_dirs {
                builder.inner.push_include_dir(include_dir);
            }
            if !sources.0.is_empty() {
                let mut world = crate::world::instantiate(py, world)?;
                for source in sources.0 {
                    builder.add_source_path(py, &mut world, source)?;
                }
            }
            Ok(builder)
        }

        /// Add the Verilog source file at `path`.
        #[pyo3(signature = (path, *, world = None))]
        fn add_source<'py>(
            mut slf: PyRefMut<'py, Self>,
            py: Python<'py>,
            path: PathBuf,
            world: Option<Py<World>>,
        ) -> PyResult<PyRefMut<'py, Self>> {
            let mut world = crate::world::instantiate(py, world)?;
            slf.add_source_path(py, &mut world, path)?;
            Ok(slf)
        }

        /// Add Verilog source code that is given as a string.
        #[pyo3(signature = (source, *, world = None))]
        fn add_source_str<'py>(
            mut slf: PyRefMut<'py, Self>,
            py: Python<'_>,
            source: String,
            world: Option<Py<World>>,
        ) -> PyResult<PyRefMut<'py, Self>> {
            let mut world = crate::world::instantiate(py, world)?;
            let inner = &mut slf.inner;
            py.detach(|| {
                inner
                    .add_source_str_in_world(&mut world, source)
                    .map(|_| ())
            })
            .map_err(|_| PyValueError::new_err("failed to tokenize"))?;
            Ok(slf)
        }

        /// Define the macro `name`, as with `` `define name value``, for the sources added after
        /// it. Without a `value`, the macro is empty.
        #[pyo3(signature = (name, value = ""))]
        fn define<'py>(
            mut slf: PyRefMut<'py, Self>,
            name: &str,
            value: &str,
        ) -> PyResult<PyRefMut<'py, Self>> {
            slf.define_macro(name, value)?;
            Ok(slf)
        }

        /// Add `path` to the directories searched by `` `include``, for the sources added after
        /// it.
        fn add_include_dir<'py>(
            mut slf: PyRefMut<'py, Self>,
            path: PathBuf,
        ) -> PyRefMut<'py, Self> {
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
                builder
                    .define_macro("__VOGLS__TWO_VALUE_LOGIC", "")
                    .expect("valid macro name");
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
        fn add_source_path(
            &mut self,
            py: Python<'_>,
            world: &mut crate::world::PythonWorld,
            path: PathBuf,
        ) -> PyResult<()> {
            let inner = &mut self.inner;
            py.detach(|| inner.add_source_in_world(world, &path).map(|_| ()))
                .map_err(|_| PyValueError::new_err(format!("failed to read {}", path.display())))
        }

        fn define_macro(&mut self, name: &str, value: &str) -> PyResult<()> {
            self.inner
                .define_macro(name, value)
                .map_err(|err| PyValueError::new_err(format!("failed to define macro: {err}")))?;
            Ok(())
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
        fn trace_vcd<'py>(
            mut slf: PyRefMut<'py, Self>,
            path: PathBuf,
        ) -> PyResult<PyRefMut<'py, Self>> {
            slf.design()?.trace_vcd(path);
            Ok(slf)
        }

        #[pyo3(signature = (*, query = None))]
        pub fn trace_hamming_distance(
            &mut self,
            query: Option<String>,
        ) -> PyResult<HammingDistanceTrace> {
            self.design()?;
            self.plugins.push(Box::new(
                vogls_trace::HammingDistancePlugin::stopped(query)
                    .map_err(|_| PyValueError::new_err("invalid query".to_string()))?,
            ));
            Ok(HammingDistanceTrace {
                plugin: self.plugins.len() - 1,
            })
        }

        /// Lower the design and run `opt_rounds` rounds of optimization over it. With
        /// `drive_opt=False`, the drive graph of the nets is not optimized, e.g. by aliasing
        /// nets, as with the CLI's `--drive-opt no`.
        ///
        /// This consumes the elaborated design: resolve all signals and add all traces before
        /// lowering.
        #[pyo3(signature = (*, opt_rounds = 2, drive_opt = true))]
        pub fn lower(
            &mut self,
            py: Python<'_>,
            opt_rounds: u8,
            drive_opt: bool,
        ) -> PyResult<LoweredDesign> {
            self.design()?;
            let mut design = self.inner.take().unwrap();
            design.set_drive_graph_opt(drive_opt);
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

        /// Whether the simulation has ended, by `$finish`, a runtime error or
        /// `Design.finish`. A finished state cannot run.
        #[getter]
        pub fn finished(&self) -> bool {
            self.inner.schedule_location() == ScheduleLocation::Finish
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
                .states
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
        #[pyo3(signature = (state, time, *, world = None))]
        pub fn run_until(
            &self,
            py: Python<'_>,
            mut state: PyRefMut<State>,
            time: u64,
            world: Option<Py<World>>,
        ) -> PyResult<()> {
            let mut world = crate::world::instantiate(py, world)?;
            let state = &mut state.inner;
            py.detach(|| {
                self.inner
                    .run(state, &mut world, time)
                    .map_err(|e| PyException::new_err(e.to_string()))
            })
        }

        /// Run `state` for `duration`, in the precision of the design's timescale, past its
        /// current time.
        #[pyo3(signature = (state, duration, *, world = None))]
        pub fn run_for(
            &self,
            py: Python<'_>,
            state: PyRefMut<State>,
            duration: u64,
            world: Option<Py<World>>,
        ) -> PyResult<()> {
            let time = state
                .inner
                .runtime()
                .time
                .checked_add(duration)
                .ok_or_else(|| PyValueError::new_err("simulation time overflows"))?;
            self.run_until(py, state, time, world)
        }

        /// End the simulation of `state`: plugins such as VCD output write out the last
        /// timestep and close. `state` cannot be run afterwards. Finishing a finished state
        /// does nothing.
        pub fn finish(&self, py: Python<'_>, mut state: PyRefMut<State>) {
            let state = &mut state.inner;
            py.detach(|| self.inner.finish(state));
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
        pub fn extract_trace(
            &self,
            py: Python<'_>,
            mut state: PyRefMut<State>,
            trace: &HammingDistanceTrace,
        ) -> PyResult<HammingDistance> {
            let trace = Self::trace(&mut state, trace)?;
            if !trace.is_running() {
                return Err(PyValueError::new_err(
                    "the trace is not running; call start_trace first",
                ));
            }
            let (times, distances) = trace.stop();
            let array = |v| {
                Py::new(
                    py,
                    PyArray(Array::UInts(UIntArray::U64(Buffer::from_vec(v)))),
                )
            };
            Ok(HammingDistance {
                time: array(times)?,
                dist: array(distances)?,
            })
        }
    }

    /// The signals of a `Design`, see `Design.signals`.
    #[pyo3::pyclass(frozen)]
    pub struct DesignSignals {
        design: Py<Design>,
    }

    #[pymethods]
    impl DesignSignals {
        fn width(&self, signal: &Signal) -> u32 {
            self.design
                .get()
                .inner
                .resolve_handle_width(signal.handle)
                .get()
        }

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
            design
                .write_handle(&mut state.inner, signal.handle, &bits)
                .expect("signal was registered with write access");
            Ok(())
        }

        /// The current value of `signal`.
        fn get(&self, state: PyRef<State>, signal: &Signal) -> Bits {
            Bits {
                inner: self
                    .design
                    .get()
                    .inner
                    .read_handle(&state.inner, signal.handle),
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
        let doesnt_fit =
            || PyValueError::new_err(format!("{original} does not fit in {width} bits"));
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

    /// A contiguous array of numbers or bit vectors, all of one dtype.
    ///
    /// It shares memory with numpy both ways: `Array(np_array)` and `np.asarray(array)` do not
    /// copy. Construct it from an `Array`, anything with an `__array_interface__` (float64,
    /// int64 or uint8 to uint64), or a list of floats.
    #[pyo3::pyclass(frozen, name = "Array")]
    pub struct PyArray(pub(crate) Array);

    /// A single number or bit vector, such as an element of an `Array`.
    #[pyo3::pyclass(frozen, name = "Value")]
    pub struct PyValue(Value);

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

    /// Coerce a Python number bound to the *input*'s dtype.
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
                // `from_u64` is capped at 64 bits.
                let bits = vogls::Bits::from_u64(size.min(VectorSize::new(64).unwrap()), value);
                Value::Bits(bits.zero_extend(size))
            }
        }))
    }

    /// `str(v)` for a type, else `of type 'name'`, for error messages.
    fn type_name(v: &Bound<'_, PyAny>) -> PyResult<String> {
        Ok(if v.is_instance_of::<pyo3::types::PyType>() {
            v.str()?.to_string()
        } else {
            format!("of type '{}'", v.get_type().name()?)
        })
    }

    #[pymethods]
    impl PyArray {
        #[new]
        fn new(py: Python<'_>, v: &Bound<'_, PyAny>) -> PyResult<Self> {
            if let Ok(array) = v.cast::<PyArray>() {
                return Ok(Self(array.get().0.clone()));
            }
            if v.hasattr("__array_interface__")? {
                return crate::numpy::from_array_interface(py, v.clone()).map(Self);
            }
            let floats: Vec<f64> = v.extract().map_err(|_| {
                PyTypeError::new_err(format!(
                    "cannot turn {} into an Array; expected an array or a list of floats",
                    type_name(v).unwrap_or_default()
                ))
            })?;
            Ok(Self(Array::Floats(floats.into())))
        }

        /// `length` random `width`-bit vectors, from a generator seeded with `seed`, or a random
        /// seed if it is `None`.
        #[staticmethod]
        #[pyo3(signature = (length, width, seed = None))]
        fn random_bits(length: usize, width: VectorSize, seed: Option<u64>) -> PyResult<Self> {
            let size = u32::try_from(length)
                .ok()
                .and_then(|length| length.checked_mul(width.get()))
                .and_then(VectorSize::new)
                .ok_or_else(|| {
                    PyValueError::new_err(format!(
                        "cannot make {length} random {width}-bit vectors"
                    ))
                })?;
            let seed = seed.unwrap_or_else(rand::random::<u64>);
            Ok(Self(Array::Bits(
                vogls::bits::random::rand_bits_from_seed(size, vogls::bits::Mode::TwoValue, seed),
                width,
            )))
        }

        #[getter]
        fn __array_interface__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
            crate::numpy::to_array_interface(py, &self.0)
        }

        fn __len__(&self) -> usize {
            self.0.len()
        }

        fn __repr__(&self) -> String {
            format!("Array(dtype={}, len={})", self.0.data_type(), self.0.len())
        }

        /// The element at index `at`.
        fn get(&self, at: usize) -> PyResult<PyValue> {
            if at >= self.0.len() {
                return Err(PyIndexError::new_err(format!(
                    "index {at} is out of bounds for an array of length {}",
                    self.0.len()
                )));
            }
            Ok(PyValue(self.0.get(at)))
        }

        /// The elements as a list of numbers, or of `Bits` for bit vectors.
        fn as_list<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
            match &self.0 {
                Array::Floats(items) => PyList::new(py, items.iter()),
                Array::Ints(items) => PyList::new(py, items.iter()),
                Array::UInts(UIntArray::U8(items)) => PyList::new(py, items.iter()),
                Array::UInts(UIntArray::U16(items)) => PyList::new(py, items.iter()),
                Array::UInts(UIntArray::U32(items)) => PyList::new(py, items.iter()),
                Array::UInts(UIntArray::U64(items)) => PyList::new(py, items.iter()),
                Array::Bits(bits, stride) => PyList::new(
                    py,
                    (0..self.0.len()).map(|i| Bits {
                        inner: bits.slicex(i as u32 * stride.get(), *stride),
                    }),
                ),
            }
        }

        /// `x[i] + x[j]` for every pair `i < j`, in order. The unsigned dtypes narrower than
        /// uint64 are not supported, as their sums would overflow.
        fn expand(&self, py: Python<'_>) -> PyResult<PyArray> {
            py.detach(|| crate::ops::expand::expand(&self.0))
                .map(PyArray)
        }

        /// The entropy, in bits, of the distribution of the values of an unsigned array.
        fn entropy(&self, py: Python<'_>) -> PyResult<PyValue> {
            py.detach(|| crate::ops::entropy::entropy(&self.0))
                .map(|v| PyValue(Value::Float(v)))
        }

        /// Quantize to the unsigned `output_dtype`:
        ///
        ///     quantize(x) = round((clamp(x, lb, ub) - lb) / (ub - lb) * uXX::MAX)
        ///
        /// where `lb` (resp. `ub`) is `lowerbound` (resp. `upperbound`), or `min(x)` (resp.
        /// `max(x)`) if it is `None`. Bit vectors with `x` or `z` bits quantize to 0.
        #[pyo3(signature = (*, output_dtype = "u16", lowerbound = None, upperbound = None))]
        fn quantize(
            &self,
            py: Python<'_>,
            output_dtype: &str,
            lowerbound: Option<Bound<'_, PyAny>>,
            upperbound: Option<Bound<'_, PyAny>>,
        ) -> PyResult<PyArray> {
            let output_dtype = parse_uint_type(output_dtype)?;
            let data = self.0.data_type();
            let lower = coerce_bound(lowerbound, data)?;
            let upper = coerce_bound(upperbound, data)?;
            py.detach(|| crate::ops::quantize::quantize(&self.0, lower, upper, output_dtype))
                .map(PyArray)
        }

        /// Add Gaussian noise to integer or floating point data:
        ///
        ///     noise(x) = x + sample_gaussian(mean, stddev)
        ///
        /// Integers are rounded and saturate at the bounds of their dtype, so on integers a
        /// `stddev` below 0.5 rarely does anything. The same `seed` gives the same noise; with
        /// `seed=None`, a random seed is drawn.
        #[pyo3(signature = (stddev, *, mean = 0.0, seed = None))]
        fn noise(
            &self,
            py: Python<'_>,
            stddev: f64,
            mean: f64,
            seed: Option<u64>,
        ) -> PyResult<PyArray> {
            let seed = seed.unwrap_or_else(rand::random::<u64>);
            py.detach(|| crate::ops::noise::noise(&self.0, stddev, mean, seed))
                .map(PyArray)
        }

        /// `f(self)`, converted to an `Array`.
        fn map(slf: &Bound<'_, Self>, f: &Bound<'_, PyAny>) -> PyResult<PyArray> {
            Self::new(slf.py(), &f.call1((slf,))?)
        }
    }

    #[pymethods]
    impl PyValue {
        /// A non-negative `int` becomes a uint64, a negative one an int64, and a `float` a
        /// float64.
        #[new]
        fn new(v: &Bound<'_, PyAny>) -> PyResult<Self> {
            if v.is_instance_of::<pyo3::types::PyInt>() {
                // `>= 0`, not `> 0`: zero is the single most likely bound anyone passes,
                // and it belongs on the unsigned side.
                return Ok(Self(if v.ge(0)? {
                    Value::UInt(UIntValue::U64(v.extract()?))
                } else {
                    Value::Int(v.extract()?)
                }));
            }
            if v.is_instance_of::<pyo3::types::PyFloat>() {
                return Ok(Self(Value::Float(v.extract()?)));
            }
            Err(PyValueError::new_err(format!(
                "cannot turn {} into Value",
                type_name(v)?
            )))
        }

        /// The value as a Python `float` or `int`, as given by `type`.
        fn extract<'py>(
            &self,
            py: Python<'py>,
            r#type: &Bound<'py, pyo3::types::PyType>,
        ) -> PyResult<Bound<'py, PyAny>> {
            let wrong = || {
                PyTypeError::new_err(format!(
                    "cannot extract {} from a Value of {}",
                    type_name(r#type).unwrap_or_default(),
                    self.0.data_type()
                ))
            };
            if r#type.is(py.get_type::<pyo3::types::PyFloat>()) {
                return match &self.0 {
                    Value::Float(v) => v.into_bound_py_any(py),
                    _ => Err(wrong()),
                };
            }
            if r#type.is(py.get_type::<pyo3::types::PyInt>()) {
                return match &self.0 {
                    Value::Int(v) => v.into_bound_py_any(py),
                    Value::UInt(v) => v.to_u64().into_bound_py_any(py),
                    Value::Float(_) | Value::Bits(_) => Err(wrong()),
                };
            }
            Err(PyValueError::new_err(format!(
                "cannot extract {} from Value",
                type_name(r#type)?
            )))
        }

        /// An array of `n` copies of this value.
        fn repeat(&self, n: usize) -> PyArray {
            PyArray(self.0.repeat(n))
        }

        fn __repr__(&self) -> String {
            match &self.0 {
                Value::Float(v) => format!("Value({v:?})"),
                Value::Int(v) => format!("Value({v})"),
                Value::UInt(v) => format!("Value({})", v.to_u64()),
                Value::Bits(v) => format!("Value({})", Bits { inner: v.clone() }.__repr__()),
            }
        }
    }

    /// Runs the `vogls` command with `args`, which starts with the name of the program, and returns
    /// its exit code. VPI applications have to run in the launcher instead.
    #[pyfunction]
    #[pyo3(name = "_main")]
    fn cli_main(py: Python<'_>, args: Vec<std::ffi::OsString>) -> i32 {
        py.detach(|| vogls_cli::main(args))
    }

    /// Welch's t-test between two unsigned arrays, for the statistical moment `order`: a
    /// higher-order TVLA.
    ///
    /// - `order == 1` compares the means (classic first-order TVLA).
    /// - `order == 2` compares the variances (samples pre-processed as `(x - mu)^2`).
    /// - `order >= 3` compares the standardised central moments (samples pre-processed as
    ///   `((x - mu) / sigma)^order`).
    #[pyfunction]
    #[pyo3(signature = (lhs, rhs, order = 1))]
    fn welch_t_test(
        py: Python<'_>,
        lhs: PyRef<'_, PyArray>,
        rhs: PyRef<'_, PyArray>,
        order: i64,
    ) -> PyResult<PyValue> {
        let order = u32::try_from(order)
            .ok()
            .filter(|&order| order >= 1)
            .ok_or_else(|| PyValueError::new_err(format!("`order` must be >= 1, got {order}")))?;
        let (lhs, rhs) = (&lhs.0, &rhs.0);
        py.detach(|| crate::ops::stats::welch_t_test(lhs, rhs, order))
            .map(|v| PyValue(Value::Float(v)))
    }

    /// The mutual information, in bits, between the paired elements of two unsigned arrays of
    /// the same length. For the entropy `H`:
    ///
    ///     I(X; Y) = H(X) - H(X | Y)
    ///
    /// Each array is first binned into 64 equal-width bins.
    #[pyfunction]
    fn mutual_information(
        py: Python<'_>,
        lhs: PyRef<'_, PyArray>,
        rhs: PyRef<'_, PyArray>,
    ) -> PyResult<PyValue> {
        let (lhs, rhs) = (&lhs.0, &rhs.0);
        py.detach(|| crate::ops::stats::mutual_information(lhs, rhs))
            .map(|v| PyValue(Value::Float(v)))
    }

    /// The Pearson correlation coefficient between the paired elements of two unsigned arrays
    /// of the same length:
    ///
    ///     rho(X, Y) = cov(X, Y) / (sigma_X * sigma_Y)
    #[pyfunction]
    fn pearson_corr(
        py: Python<'_>,
        lhs: PyRef<'_, PyArray>,
        rhs: PyRef<'_, PyArray>,
    ) -> PyResult<PyValue> {
        let (lhs, rhs) = (&lhs.0, &rhs.0);
        py.detach(|| crate::ops::stats::pearson_corr(lhs, rhs))
            .map(|v| PyValue(Value::Float(v)))
    }

    /// A recorded Hamming distance trace: at `time[i]`, `dist[i]` bits changed value since the
    /// previous timestep. The first entry is the baseline, with a distance of 0, at the time the
    /// trace was started.
    ///
    /// It unpacks as `time, dist = hd`.
    #[pyo3::pyclass(frozen)]
    pub struct HammingDistance {
        time: Py<PyArray>,
        dist: Py<PyArray>,
    }

    #[pymethods]
    impl HammingDistance {
        /// `time` and `dist` must be uint64 arrays of the same length.
        #[new]
        fn new(time: Py<PyArray>, dist: Py<PyArray>) -> PyResult<Self> {
            for (name, array) in [("time", &time.get().0), ("dist", &dist.get().0)] {
                if !matches!(array, Array::UInts(UIntArray::U64(_))) {
                    return Err(PyValueError::new_err(format!(
                        "{name} must be an array of uint64, not of {}",
                        array.data_type()
                    )));
                }
            }
            let (time_len, dist_len) = (time.get().0.len(), dist.get().0.len());
            if time_len != dist_len {
                return Err(PyValueError::new_err(format!(
                    "time and dist must have the same length, got {time_len} and {dist_len}"
                )));
            }
            Ok(Self { time, dist })
        }

        /// The time of each timestep, in the precision of the design's timescale.
        #[getter]
        fn time(&self, py: Python<'_>) -> Py<PyArray> {
            self.time.clone_ref(py)
        }

        /// The number of bits that changed value at each timestep.
        #[getter]
        fn dist(&self, py: Python<'_>) -> Py<PyArray> {
            self.dist.clone_ref(py)
        }

        fn __iter__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, pyo3::types::PyIterator>> {
            pyo3::types::PyTuple::new(py, [&self.time, &self.dist])?.try_iter()
        }

        fn __repr__(&self) -> String {
            format!("HammingDistance(len={})", self.time.get().0.len())
        }

        /// The distance summed over each window of time from `start` to `end`:
        /// `[start + k * width, start + (k + 1) * width)`, with the last window cut off at
        /// `end`. For a design whose clock period is `width`, starting at a clock edge, this
        /// gives the distance per cycle.
        #[pyo3(signature = (*, width, start = 0, end))]
        fn window_sum(
            &self,
            py: Python<'_>,
            width: u64,
            start: u64,
            end: u64,
        ) -> PyResult<PyArray> {
            let (dist, time) = (&self.dist.get().0, &self.time.get().0);
            py.detach(|| crate::ops::window_sum::window_sum(dist, time, width, start, end))
                .map(PyArray)
        }
    }
}
