use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use pyo3::exceptions::{PyRuntimeError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{IntoPyDict, PyBytes, PyString};
use vogls_world::file::FileOpenOptions;
use vogls_world::std::{IoWriteCapture, StdWorld};
use vogls_world::{WorldFile, WorldResult};

#[derive(Clone)]
enum Sink {
    Inherit,
    Discard,
    Python,
    Capture(IoWriteCapture),
    Object(Arc<Py<PyAny>>),
}

impl Sink {
    fn extract(value: Option<&Bound<'_, PyAny>>, name: &str) -> PyResult<Self> {
        let Some(value) = value else {
            return Ok(Self::Python);
        };
        if let Ok(mode) = value.cast::<PyString>() {
            return match mode.to_str()? {
                "inherit" => Ok(Self::Inherit),
                "discard" => Ok(Self::Discard),
                "python" => Ok(Self::Python),
                "capture" => Ok(Self::Capture(IoWriteCapture::new())),
                other => Err(PyValueError::new_err(format!(
                    "unknown {name} mode {other:?}; expected 'python', 'inherit', 'discard', \
                     'capture' or an object with a `write` method"
                ))),
            };
        }
        if !value.hasattr("write")? {
            return Err(PyTypeError::new_err(format!(
                "{name} must be 'python', 'inherit', 'discard', 'capture' or an object with a \
                 `write` method, not {}",
                value.get_type().name()?
            )));
        }
        Ok(Self::Object(Arc::new(value.clone().unbind())))
    }

    fn repr(&self, py: Python<'_>) -> String {
        match self {
            Self::Inherit => "'inherit'".into(),
            Self::Discard => "'discard'".into(),
            Self::Python => "'python'".into(),
            Self::Capture(_) => "'capture'".into(),
            Self::Object(obj) => obj
                .bind(py)
                .repr()
                .map_or_else(|_| "<object>".into(), |r| r.to_string()),
        }
    }

    fn capture(&self) -> Option<&IoWriteCapture> {
        match self {
            Self::Capture(capture) => Some(capture),
            _ => None,
        }
    }
}

#[pyclass(frozen, module = "vogls")]
pub struct World {
    stdout: Sink,
    stderr: Sink,
    cwd: Option<PathBuf>,
    /// `ContextVar` tokens of the `with` blocks this world is entered in, innermost last.
    tokens: Mutex<Vec<Py<PyAny>>>,
}

impl World {
    fn from_sinks(stdout: Sink, stderr: Sink, cwd: Option<PathBuf>) -> Self {
        Self {
            stdout,
            stderr,
            cwd,
            tokens: Mutex::new(Vec::new()),
        }
    }

    /// The [`vogls_world::World`] to run a single call in.
    pub fn instantiate(&self) -> PythonWorld {
        let mut std = StdWorld::new();
        if let Some(cwd) = &self.cwd {
            std.set_current_dir(cwd);
        }
        PythonWorld {
            stdout: self.stdout.clone(),
            stderr: self.stderr.clone(),
            std,
        }
    }
}

#[pymethods]
impl World {
    #[new]
    #[pyo3(signature = (*, stdout = None, stderr = None, cwd = None))]
    fn new(
        stdout: Option<&Bound<'_, PyAny>>,
        stderr: Option<&Bound<'_, PyAny>>,
        cwd: Option<PathBuf>,
    ) -> PyResult<Self> {
        Ok(Self::from_sinks(
            Sink::extract(stdout, "stdout")?,
            Sink::extract(stderr, "stderr")?,
            cwd,
        ))
    }

    #[staticmethod]
    #[pyo3(signature = (*, cwd = None))]
    fn quiet(cwd: Option<PathBuf>) -> Self {
        Self::from_sinks(Sink::Discard, Sink::Discard, cwd)
    }

    #[staticmethod]
    #[pyo3(signature = (*, cwd = None))]
    fn capture(cwd: Option<PathBuf>) -> Self {
        Self::from_sinks(
            Sink::Capture(IoWriteCapture::new()),
            Sink::Capture(IoWriteCapture::new()),
            cwd,
        )
    }

    #[getter]
    fn stdout<'py>(&self, py: Python<'py>) -> Option<Bound<'py, PyBytes>> {
        let capture = self.stdout.capture()?;
        Some(PyBytes::new(py, &capture.to_bytes()))
    }

    #[getter]
    fn stderr<'py>(&self, py: Python<'py>) -> Option<Bound<'py, PyBytes>> {
        let capture = self.stderr.capture()?;
        Some(PyBytes::new(py, &capture.to_bytes()))
    }

    fn take_stdout<'py>(&self, py: Python<'py>) -> Option<Bound<'py, PyBytes>> {
        let capture = self.stdout.capture()?;
        Some(PyBytes::new(py, &capture.take_bytes()))
    }

    fn take_stderr<'py>(&self, py: Python<'py>) -> Option<Bound<'py, PyBytes>> {
        let capture = self.stderr.capture()?;
        Some(PyBytes::new(py, &capture.take_bytes()))
    }

    #[getter]
    fn cwd(&self) -> Option<PathBuf> {
        self.cwd.clone()
    }

    fn __enter__(slf: Bound<'_, Self>) -> PyResult<Bound<'_, Self>> {
        let py = slf.py();
        let token = current(py)?.call_method1("set", (&slf,))?;
        lock(&slf.get().tokens).push(token.unbind());
        Ok(slf)
    }

    fn __exit__(
        &self,
        py: Python<'_>,
        _exc_type: &Bound<'_, PyAny>,
        _exc_value: &Bound<'_, PyAny>,
        _traceback: &Bound<'_, PyAny>,
    ) -> PyResult<bool> {
        let token = lock(&self.tokens)
            .pop()
            .ok_or_else(|| PyRuntimeError::new_err("the world was exited more than entered"))?;
        current(py)?.call_method1("reset", (token,))?;
        Ok(false)
    }

    fn __repr__(&self, py: Python<'_>) -> String {
        let mut repr = format!(
            "World(stdout={}, stderr={}",
            self.stdout.repr(py),
            self.stderr.repr(py)
        );
        if let Some(cwd) = &self.cwd {
            repr += &format!(", cwd='{}'", cwd.display());
        }
        repr + ")"
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn current(py: Python<'_>) -> PyResult<&Bound<'_, PyAny>> {
    static CURRENT: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
    CURRENT
        .get_or_try_init(py, || {
            let var = py.import("contextvars")?.getattr("ContextVar")?.call(
                ("vogls.world",),
                Some(&[("default", py.None())].into_py_dict(py)?),
            )?;
            Ok::<_, PyErr>(var.unbind())
        })
        .map(|var| var.bind(py))
}

static GLOBAL: Mutex<Option<Py<World>>> = Mutex::new(None);

#[pyfunction]
#[pyo3(signature = (world))]
pub fn set_world(world: Option<Py<World>>) {
    let old = std::mem::replace(&mut *lock(&GLOBAL), world);
    drop(old);
}

#[pyfunction]
pub fn get_world(py: Python<'_>) -> PyResult<Py<World>> {
    resolve(py, None)
}

pub fn resolve(py: Python<'_>, world: Option<Py<World>>) -> PyResult<Py<World>> {
    if let Some(world) = world {
        return Ok(world);
    }
    let current = current(py)?.call_method0("get")?;
    if !current.is_none() {
        return Ok(current.cast_into::<World>()?.unbind());
    }
    if let Some(world) = &*lock(&GLOBAL) {
        return Ok(world.clone_ref(py));
    }
    static DEFAULT: PyOnceLock<Py<World>> = PyOnceLock::new();
    DEFAULT
        .get_or_try_init(py, || {
            Py::new(py, World::from_sinks(Sink::Python, Sink::Python, None))
        })
        .map(|world| world.clone_ref(py))
}

pub fn instantiate(py: Python<'_>, world: Option<Py<World>>) -> PyResult<PythonWorld> {
    Ok(resolve(py, world)?.get().instantiate())
}

pub struct PythonWorld {
    stdout: Sink,
    stderr: Sink,
    std: StdWorld,
}

impl PythonWorld {
    fn writer(
        sink: &Sink,
        std: impl FnOnce() -> Box<dyn io::Write>,
        name: &'static str,
    ) -> Box<dyn io::Write> {
        match sink {
            Sink::Inherit => std(),
            Sink::Discard => Box::new(io::sink()),
            Sink::Python => Box::new(PyWriter::Sys(name)),
            Sink::Capture(capture) => Box::new(capture.clone()),
            Sink::Object(obj) => Box::new(PyWriter::Object(obj.clone())),
        }
    }
}

impl vogls_world::World for PythonWorld {
    fn stdout(&mut self) -> Box<dyn io::Write> {
        let std = &mut self.std;
        Self::writer(&self.stdout, || std.stdout(), "stdout")
    }

    fn stderr(&mut self) -> Box<dyn io::Write> {
        let std = &mut self.std;
        Self::writer(&self.stderr, || std.stderr(), "stderr")
    }

    fn stdin(&mut self) -> Box<dyn io::Read> {
        self.std.stdin()
    }

    fn file_open(
        &mut self,
        path: &'_ Path,
        options: FileOpenOptions,
    ) -> WorldResult<Box<dyn WorldFile>> {
        self.std.file_open(path, options)
    }

    fn read_to_string(&mut self, path: &'_ Path) -> WorldResult<String> {
        self.std.read_to_string(path)
    }

    fn read(&mut self, path: &'_ Path) -> WorldResult<Vec<u8>> {
        self.std.read(path)
    }

    fn plusargs(&self) -> &[String] {
        self.std.plusargs()
    }
}

enum PyWriter {
    Sys(&'static str),
    Object(Arc<Py<PyAny>>),
}

impl io::Write for PyWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        Python::attach(|py| {
            let stream = match self {
                Self::Sys(name) => py.import("sys")?.getattr(*name)?,
                Self::Object(obj) => obj.bind(py).clone(),
            };
            // `sys.stdout` is `None` when Python runs without a console.
            if stream.is_none() {
                return Ok(());
            }
            if is_binary(py, &stream)? {
                stream.call_method1("write", (PyBytes::new(py, buf),))?;
            } else {
                stream.call_method1("write", (String::from_utf8_lossy(buf),))?;
            }
            Ok(())
        })
        .map_err(|err: PyErr| io::Error::other(err))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn is_binary(py: Python<'_>, stream: &Bound<'_, PyAny>) -> PyResult<bool> {
    static BINARY: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
    let binary = BINARY.get_or_try_init(py, || {
        let io = py.import("io")?;
        let types = (io.getattr("RawIOBase")?, io.getattr("BufferedIOBase")?);
        Ok::<_, PyErr>(types.into_pyobject(py)?.into_any().unbind())
    })?;
    stream.is_instance(binary.bind(py))
}
