"""
.. include:: ../README.md
   :start-line: 1
"""

import re
from typing import (
    Literal,
    NamedTuple,
    TypeVar,
    Generic,
    Any,
    Union,
    Self,
    overload,
    List,
    Tuple,
    Protocol,
    Callable,
)
import vogls.vogls as vgr

__all__ = [
    # simulation
    "DesignBuilder",
    "ElaboratedDesign",
    "LoweredDesign",
    "Design",
    "State",
    "Signal",
    "Bits",
    "HammingDistanceTrace",
    "HammingDistance",
    # plans
    "Lazy",
    "LazyPlan",
    "Plan",
    "LazyArray",
    "Array",
    "LazyValue",
    "Value",
    "LazyRunVector",
    "RunVector",
    "LazyDesign",
    "Run",
    # functions
    "welch_t_test",
    "mutual_information",
    "pearson_corr",
]


Bits = vgr.Bits
"""A bit vector, possibly with `x` and `z` bits. `int(bits)` gives its value."""

Signal = vgr.Signal
"""A handle to a signal, from `ElaboratedDesign.signals`."""

HammingDistanceTrace = vgr.HammingDistanceTrace
"""A handle to a Hamming distance trace, from `ElaboratedDesign.trace_hamming_distance`."""


class DesignBuilder:
    """
    Collects the Verilog sources of a design. `elaborate()` parses and elaborates
    them into an `ElaboratedDesign`.

    The stages follow the Rust API:

        DesignBuilder -> ElaboratedDesign -> LoweredDesign -> (State, Design)

    Signals and traces are set up on the `ElaboratedDesign`, since they are part
    of what gets compiled. The compiled `Design` holds no simulation state: each
    of its methods acts on a `State`, which can be forked to branch a simulation.
    """

    _inner: vgr.DesignBuilder

    def __init__(
        self,
        sources: str | List[str] = [],
        *,
        defines: List[str] = [],
        include_dirs: List[str] = [],
    ) -> None:
        self._inner = vgr.DesignBuilder()
        # Sources are tokenized when they are added, so the macros and include
        # directories have to be there first.
        for define in defines:
            self.define(define)
        for include_dir in include_dirs:
            self.add_include_dir(include_dir)
        for source in _sources_list(sources):
            self.add_source(source)

    def add_source(self, path: str) -> Self:
        self._inner.add_source(path)
        return self

    def add_source_str(self, source: str) -> Self:
        """Add Verilog source code that is given as a string."""
        self._inner.add_source_str(source)
        return self

    def define(self, name: str) -> Self:
        """
        Define the macro `name`, as with `` `define name``, for the sources added
        after it.
        """
        self._inner.define(name)
        return self

    def add_include_dir(self, path: str) -> Self:
        self._inner.add_include_dir(path)
        return self

    def elaborate(
        self,
        *,
        top_level_module: str | None = None,
        mode: Literal["two_value", "four_value"] = "two_value",
    ) -> "ElaboratedDesign":
        """
        Parse and elaborate the sources, with two-valued or four-valued logic. The
        builder is left as it is, so it can be elaborated again.
        """
        return ElaboratedDesign._from_py(
            self._inner.elaborate(mode=mode, top_level_module=top_level_module)
        )


class ElaboratedSignals:
    """The signals of an `ElaboratedDesign`, see `ElaboratedDesign.signals`."""

    def __init__(self, design: vgr.ElaboratedDesign) -> None:
        self._design = design

    def resolve(self, name: str | List[str]) -> Signal:
        """
        A handle to read and write the signal `name`.

        `name` is a hierarchical path from the top-level module, either dotted
        (`"dut.core.state"`) or as a list of names.
        """
        return self._design.signal_handle(_signal_path(name))

    def resolve_probe(self, name: str | List[str]) -> Signal:
        """
        Like `resolve`, but the signal can only be read. As nothing outside the
        design drives it, the optimizer has more freedom than with `resolve`.
        """
        return self._design.probe_handle(_signal_path(name))


class ElaboratedDesign:
    """An elaborated design. `lower()` turns it into a `LoweredDesign`."""

    _inner: vgr.ElaboratedDesign

    @classmethod
    def _from_py(cls, py: vgr.ElaboratedDesign) -> Self:
        slf = cls.__new__(cls)
        slf._inner = py
        return slf

    @property
    def signals(self) -> ElaboratedSignals:
        """Resolve signals, to read and write them in the compiled `Design`."""
        return ElaboratedSignals(self._inner)

    def annotate_sdf(self, path: str, *, scope: str | None = None) -> Self:
        """
        Annotate the delays in the SDF file at `path`, for the instance at the
        hierarchical `scope` (e.g. `"tb.dut"`), or for the top-level module.
        """
        self._inner.annotate_sdf(path, scope)
        return self

    def annotate_specify(self) -> Self:
        """
        Annotate the delays of the `specify` blocks in the design, for all modules
        that have them. Call it after any `annotate_sdf`, as the CLI does, and only
        once.
        """
        self._inner.annotate_specify()
        return self

    def trace_vcd(self, path: str) -> Self:
        """Dump a VCD trace of the whole design to `path`."""
        self._inner.trace_vcd(path)
        return self

    def trace_hamming_distance(self) -> HammingDistanceTrace:
        """
        Add a trace of the Hamming distance over all signals in the design.

        The trace records nothing until `Design.start_trace` starts it, and
        recording costs nothing while it is stopped.
        """
        return self._inner.trace_hamming_distance()

    def lower(self, *, opt_rounds: int = 2) -> "LoweredDesign":
        """
        Lower the design and run `opt_rounds` rounds of optimization over it.

        This consumes the elaborated design: resolve all signals and add all
        traces before lowering.
        """
        return LoweredDesign._from_py(self._inner.lower(opt_rounds))


class LoweredDesign:
    """A lowered design, ready to be compiled."""

    _inner: vgr.LoweredDesign

    @classmethod
    def _from_py(cls, py: vgr.LoweredDesign) -> Self:
        slf = cls.__new__(cls)
        slf._inner = py
        return slf

    def to_bytecode(self) -> Tuple["State", "Design"]:
        """Compile to bytecode, giving the initial state and the design."""
        state, design = self._inner.to_bytecode()
        return State._from_py(state), Design._from_py(design)

    def to_cranelift(self) -> Tuple["State", "Design"]:
        """Compile to native code, giving the initial state and the design."""
        state, design = self._inner.to_cranelift()
        return State._from_py(state), Design._from_py(design)


class State:
    """
    The state of a simulation of a `Design`: the values of all signals, the
    pending events and the traces.
    """

    _inner: vgr.State

    @classmethod
    def _from_py(cls, py: vgr.State) -> Self:
        slf = cls.__new__(cls)
        slf._inner = py
        return slf

    def fork(self) -> "State":
        """An independent copy of this state, to continue the simulation from."""
        return State._from_py(self._inner.fork())

    @property
    def time(self) -> int:
        """The simulation time, in the precision of the design's timescale."""
        return self._inner.time


class HammingDistance(NamedTuple):
    """
    A recorded Hamming distance trace: at `time[i]`, `dist[i]` bits changed value
    since the previous timestep. The first entry is the baseline, with a distance
    of 0, at the time the trace was started.
    """

    time: "Array"
    dist: "Array"


class DesignSignals:
    """The signals of a `Design`, see `Design.signals`."""

    def __init__(self, design: vgr.Design) -> None:
        self._design = design

    def width(self, signal: Signal) -> int:
        """The width of `signal` in bits."""
        return self._design.signal_width(signal)

    def set(self, state: State, signal: Signal, value: "Bits | int | str") -> None:
        """
        Write `value` into `signal`, where it stays until a driver of the signal
        updates it.

        `value` is a `Bits`, an `int` or a Verilog literal such as `"1'b0"` or
        `"8'hzz"`. A value narrower than the signal is zero-extended. A negative
        `int` is taken in two's complement.
        """
        bits = _to_bits(value, self._design.signal_width(signal))
        self._design.set_signal(state._inner, signal, bits)

    def get(self, state: State, signal: Signal) -> Bits:
        """The current value of `signal`."""
        return self._design.get_signal(state._inner, signal)


class Design:
    """
    A compiled design. It holds no simulation state itself: every method takes the
    `State` to act on.
    """

    _inner: vgr.Design

    @classmethod
    def _from_py(cls, py: vgr.Design) -> Self:
        slf = cls.__new__(cls)
        slf._inner = py
        return slf

    @property
    def signals(self) -> DesignSignals:
        """Read and write the signals resolved on the `ElaboratedDesign`."""
        return DesignSignals(self._inner)

    def run_for(self, state: State, duration: int) -> None:
        """
        Run `state` for `duration`, in the precision of the design's timescale,
        past its current time.
        """
        self._inner.run_for(state._inner, duration)

    def run_until(self, state: State, time: int) -> None:
        """Run `state` until the absolute `time`."""
        self._inner.run_until(state._inner, time)

    def start_trace(self, state: State, trace: HammingDistanceTrace) -> None:
        """
        Start recording `trace` in `state` from its current time, with the current
        signal values as the baseline. Anything recorded before is discarded.

        A forked state carries the trace along: forking a state with a running
        trace forks the recording too.
        """
        self._inner.start_trace(state._inner, trace)

    def extract_trace(self, state: State, trace: HammingDistanceTrace) -> HammingDistance:
        """Stop recording `trace` in `state` and take what it recorded."""
        time, dist = self._inner.extract_trace(state._inner, trace)
        return HammingDistance(time=Array._from_py(time), dist=Array._from_py(dist))


_LITERAL = re.compile(
    r"(?P<size>\d+)?'(?P<signed>[sS])?(?P<base>[bBoOdDhH])(?P<digits>[0-9a-fA-FxXzZ?_]+)"
)


def _to_bits(value: "Bits | int | str", width: int) -> Bits:
    """`value` as a `Bits`, with integers and unsized literals `width` bits wide."""
    if isinstance(value, Bits):
        return value
    if isinstance(value, bool):
        value = int(value)
    if isinstance(value, int):
        if value < 0:
            if value < -(1 << (width - 1)):
                raise ValueError(f"{value} does not fit in {width} bits")
            value &= (1 << width) - 1
        if value >= 1 << width:
            raise ValueError(f"{value} does not fit in {width} bits")
        return Bits.from_hex(width, format(value, "x"))
    if isinstance(value, str):
        literal = value.replace(" ", "")
        if literal.isdigit():
            return _to_bits(int(literal), width)
        m = _LITERAL.fullmatch(literal)
        if m is None:
            raise ValueError(f"invalid Verilog literal {value!r}")
        size = int(m["size"]) if m["size"] else width
        digits = m["digits"]
        base = m["base"].lower()
        if base == "d":
            if any(c in "xXzZ?" for c in digits):
                raise ValueError(f"x or z in a decimal literal is not supported: {value!r}")
            n = int(digits.replace("_", ""))
            if n >= 1 << size:
                raise ValueError(f"{value!r} does not fit in {size} bits")
            return Bits.from_hex(size, format(n, "x"))
        parse = {"b": Bits.from_binary, "o": Bits.from_octal, "h": Bits.from_hex}[base]
        return parse(size, digits)
    raise TypeError(f"cannot write {_type_name(value)} into a signal")


def _sources_list(sources: str | List[str]) -> List[str]:
    return [sources] if isinstance(sources, str) else list(sources)


def _signal_path(name: str | List[str]) -> List[str]:
    return name.split(".") if isinstance(name, str) else list(name)


class FromPy(Protocol):
    @classmethod
    def _from_py(cls, value: Any) -> Self: ...


T = TypeVar("T", bound=FromPy)


class Lazy(Generic[T]):
    """A lazy class that will materialize into a T when computed."""

    def __init__(self, producer: Any, value_type: type[T]) -> None:
        self._producer = producer
        self._value_type = value_type

    def compute(self) -> T:
        """Collect the result of the computation."""
        return self._value_type._from_py(
            self._producer.compute(vgr.ConfigOverrides.empty())
        )

    def to_dot_graph(self) -> str:
        """Get a DOT graph string of the computation."""
        return self._producer.to_dot_graph()


class Run:
    _inner: vgr.PyRun

    @classmethod
    def _from_py(cls, py: vgr.PyRun) -> Self:
        slf = cls()
        slf._inner = py
        return slf

    def run_for(self, time: int) -> Self:
        return Run._from_py(self._inner.run_for(time))

    def repeat(self, n: int) -> Self:
        return Run._from_py(self._inner.repeat(n))

    def trace_start(self) -> Self:
        return Run._from_py(self._inner.trace_start())

    def trace_stop(self) -> Self:
        return Run._from_py(self._inner.trace_stop())

    def set_signal(self, name: str | List[str], array: "LazyArray") -> Self:
        names_list: List[str]
        if isinstance(name, str):
            names_list = [name]
        else:
            names_list = name
        return Run._from_py(self._inner.set_signal(names_list, array._producer))

    def hamming_distance(self, name: str = "hd") -> Self:
        return Run._from_py(self._inner.hamming_distance(name=name))

    def finish(self) -> "LazyPlan":
        return LazyPlan._from_py(self._inner.finish())


class Array:
    """A continuous array of `Value`."""

    _inner: vgr.PyArray

    def __init__(self, v: Any | list[float]) -> None:
        if isinstance(v, Array):
            self._inner = v._inner
        elif hasattr(v, "__array_interface__"):
            self._inner = vgr.PyArray.from_array_interface(v)
        else:
            self._inner = vgr.PyArray.from_f64s(v)

    @classmethod
    def _from_py(cls, py: vgr.PyArray) -> Self:
        instance = cls.__new__(cls)
        instance._inner = py
        return instance

    @property
    def __array_interface__(self) -> dict:
        return self._inner.__array_interface__

    def lazy(self) -> "LazyArray":
        return LazyArray._from_py(self._inner.lazy())

    def get(self, at: int) -> "Value":
        return self.lazy().get(at).compute()

    def expand(self) -> Self:
        return self.lazy().expand().compute()

    def entropy(self) -> "Value":
        return self.lazy().entropy().compute()

    def quantize(
        self,
        *,
        output_dtype: Literal["u8", "u16", "u32", "u64"] = "u16",
        lowerbound: int | float | None = None,
        upperbound: int | float | None = None,
    ) -> Self:
        """
        Quantize to a certain output type.

        The output values are given as:
            $$ quantize(x) = round((clamp(x, lb, ub) - lb) / (ub - lb) * uXX::MAX) $$

        where `lb` (resp. `ub`) is the `lowerbound` (resp. `upperbound`) or `min(x)`
        (resp. `max(x)`) if `lowerbound` (resp. `upperbound`) is None.
        """
        return (
            self.lazy()
            .quantize(
                output_dtype=output_dtype,
                lowerbound=lowerbound,
                upperbound=upperbound,
            )
            .compute()
        )

    def noise(
        self,
        stddev: int | float,
        *,
        mean: int | float = 0,
        seed: int | None = None,
    ) -> Self:
        """
        Add Gaussian noise to integer or floating point data.

        Calculated as:
            $$ noise(x) = x + sample_gaussian(mean, stddev) $$

        Integer output saturates at the bounds of its storage type.

        If `seed` is None, a seed is drawn at planning time which is *not*
        reproducible. Two calls with the same `seed` on the same input are the
        *same* node and produce identical noise, so any correlation between them
        reads 1.0; two calls with `seed=None` are independent realizations.

        On integer `stddev` below 0.5 does nothing.
        """
        return self.lazy().noise(stddev, mean=mean, seed=seed).compute()

    def as_list(self) -> list:
        return self._inner.as_list()

    def map(self, f: Callable[[Self], Self]) -> Self:
        return self.lazy().map(f).compute()


class LazyArray(Lazy[Array]):
    @classmethod
    def _from_py(cls, py: vgr.PyLazyArray) -> Self:
        instance = cls.__new__(cls)
        super(LazyArray, instance).__init__(py, Array)
        return instance

    @staticmethod
    def random_bits(length: int, width: int, seed: int | None = None) -> Self:
        return LazyArray._from_py(vgr.PyLazyArray.random_bits(length, width, seed))

    def repeat(self, n: int) -> "LazyRunVector":
        return LazyRunVector._from_py(self._producer.repeat(n))

    def get(self, at: int) -> "LazyValue":
        return LazyValue._from_py(self._producer.get(at))

    def expand(self) -> Self:
        return LazyArray._from_py(self._producer.expand())

    def quantize(
        self,
        *,
        output_dtype: Literal["u8", "u16", "u32", "u64"] = "u16",
        lowerbound: int | float | None = None,
        upperbound: int | float | None = None,
    ) -> Self:
        """
        Quantize to a certain output type.

        The output values are given as:
            $$ quantize(x) = round((clamp(x, lb, ub) - lb) / (ub - lb) * uXX::MAX) $$

        where `lb` (resp. `ub`) is the `lowerbound` (resp. `upperbound`) or `min(x)`
        (resp. `max(x)`) if `lowerbound` (resp. `upperbound`) is None.
        """
        return LazyArray._from_py(
            self._producer.quantize(
                output_dtype=output_dtype,
                lowerbound=lowerbound,
                upperbound=upperbound,
            )
        )

    def noise(
        self,
        stddev: int | float,
        *,
        mean: int | float = 0,
        seed: int | None = None,
    ) -> Self:
        """
        Add Gaussian noise to integer or floating point data.

        Calculated as:
            $$ noise(x) = x + sample_gaussian(mean, stddev) $$

        Integer output saturates at the bounds of its storage type.

        If `seed` is None, a seed is drawn at planning time which is *not*
        reproducible. Two calls with the same `seed` on the same input are the
        *same* node and produce identical noise, so any correlation between them
        reads 1.0; two calls with `seed=None` are independent realizations.

        On integer a `stddev` below 0.5 does nothing.
        """
        return LazyArray._from_py(self._producer.noise(stddev, mean=mean, seed=seed))

    def entropy(self) -> "LazyValue":
        return LazyValue._from_py(self._producer.entropy())

    def map(self, f: Callable[[Array], Array]) -> Self:
        return LazyArray._from_py(self._producer.map(_create_arr_map_wrap(f)))


class LazyDesign:
    _inner: vgr.PyLazyDesign

    def __init__(
        self,
        sources: str | List[str],
        *,
        top_level_module: str | None = None,
        defines: list[str] = [],
        sdf: str | List[str | Tuple[str, str]] = [],
        mode: Literal["two_value", "four_value"] = "two_value",
        opt_rounds: int = 2,
    ) -> None:
        """
        A design built from Verilog `sources`.

        `sdf` lists SDF files to annotate, in order. Each entry is either a path, which applies to
        the top-level module, or a `(scope, path)` pair, which applies to the instance at the
        hierarchical `scope` (e.g. `("tb.dut", "chip.sdf")`).

        `mode` picks two-valued or four-valued logic, and `opt_rounds` the number of optimization
        rounds over the lowered design.
        """
        sources_paths: List[str]
        if isinstance(sources, str):
            sources_paths = [sources]
        else:
            sources_paths = sources
        if isinstance(sdf, str):
            sdf = [sdf]
        sdf_pairs = [(None, s) if isinstance(s, str) else (s[0], s[1]) for s in sdf]
        self._inner = vgr.PyLazyDesign(
            sources_paths, top_level_module, defines, sdf_pairs, mode, opt_rounds
        )

    def run(self) -> Run:
        return Run._from_py(self._inner.run())

    @classmethod
    def _from_py(cls, py: vgr.PyLazyDesign) -> Self:
        slf = cls()
        slf._inner = py
        return slf


class Plan:
    _inner: vgr.PyPlan

    @classmethod
    def _from_py(cls, py: vgr.PyPlan) -> Self:
        instance = cls.__new__(cls)
        instance._inner = py
        return instance

    @staticmethod
    def from_dict(components: dict[str, "Output"]) -> "Plan":
        """Build a plan out of a dictionary of named components."""
        return Plan._from_py(
            vgr.PyPlan.from_dict(
                {key: _output_to_py(value) for key, value in components.items()}
            )
        )

    def lazy(self) -> "LazyPlan":
        return LazyPlan._from_py(self._inner.lazy())

    @overload
    def get(self, key: str, kind: type["RunVector"]) -> "RunVector": ...
    @overload
    def get(self, key: str, kind: type["Array"]) -> "Array": ...
    @overload
    def get(self, key: str, kind: type["Value"]) -> "Value": ...
    @overload
    def get(self, key: str, kind: type["Plan"]) -> "Plan": ...

    def get(self, key: str, kind: type | None = None) -> "Output":
        output = _output_from_py(self._inner.get(key))
        if kind is not None:
            assert isinstance(output, kind)
        return output


class LazyPlan(Lazy[Plan]):
    @classmethod
    def _from_py(cls, py: vgr.PyLazyPlan) -> Self:
        instance = cls.__new__(cls)
        super(LazyPlan, instance).__init__(py, Plan)
        return instance

    @staticmethod
    def from_dict(components: dict[str, "LazyOutput"]) -> "LazyPlan":
        """Build a plan out of a dictionary of named lazy components."""
        return LazyPlan._from_py(
            vgr.PyLazyPlan.from_dict(
                {key: _lazyoutput_to_py(value) for key, value in components.items()}
            )
        )

    @overload
    def get(self, key: str, kind: type["LazyRunVector"]) -> "LazyRunVector": ...
    @overload
    def get(self, key: str, kind: type["LazyArray"]) -> "LazyArray": ...
    @overload
    def get(self, key: str, kind: type["LazyValue"]) -> "LazyValue": ...
    @overload
    def get(self, key: str, kind: type["LazyPlan"]) -> "LazyPlan": ...

    def get(self, key: str, kind: type | None = None) -> "LazyOutput":
        output = _lazyoutput_from_py(self._producer.get(key))
        if kind is not None:
            assert isinstance(output, kind)
        return output


class Value:
    _inner: vgr.PyValue

    def __init__(self, v: int | float) -> None:
        # `>= 0`, not `> 0`: zero is the single most likely bound anyone passes,
        # and it belongs on the unsigned side.
        if isinstance(v, int) and v >= 0:
            self._inner = vgr.PyValue.from_unsigned_int(v)
        elif isinstance(v, int):
            self._inner = vgr.PyValue.from_signed_int(v)
        elif isinstance(v, float):
            self._inner = vgr.PyValue.from_float(v)
        else:
            v_type = v if type(v) is type else f"of type {type(v).__name__!r}"
            raise ValueError(f"cannot turn {v_type} into Value")

    @classmethod
    def _from_py(cls, py: vgr.PyValue) -> Self:
        slf = cls.__new__(cls)
        slf._inner = py
        return slf

    @overload
    def extract(self, type: type[float]) -> float: ...
    @overload
    def extract(self, type: type[int]) -> int: ...

    def extract(self, type: type[int] | type[float]) -> int | float:
        if type is float:
            return self._inner.extract_float()
        elif type is int:
            return self._inner.extract_int()
        else:
            raise ValueError(f"cannot extract {type} from Value")

    def lazy(self) -> "LazyValue":
        return LazyValue._from_py(self._inner.lazy())

    def repeat(self, n: int) -> Array:
        return Array._from_py(self._inner.repeat(n))


class LazyValue(Lazy[Value]):
    @classmethod
    def _from_py(cls, py: vgr.PyLazyValue) -> Self:
        instance = cls.__new__(cls)
        super(LazyValue, instance).__init__(py, Value)
        return instance

    @staticmethod
    def random_bits(size: int, seed: int | None = None) -> Self:
        return LazyArray.random_bits(1, size, seed).get(0)

    def repeat(self, n: int) -> LazyArray:
        return LazyArray._from_py(self._producer.repeat(n))


class RunVector:
    __slots__ = ("_inner",)
    _inner: vgr.PyRunVector

    @classmethod
    def _from_py(cls, py: vgr.PyRunVector) -> Self:
        instance = cls.__new__(cls)
        instance._inner = py
        return instance

    @property
    def __array_interface__(self) -> dict:
        """
        A zero-copy 2-D view of the runs, as `(runs, width)`.
        """
        return self._inner.__array_interface__

    def lazy(self) -> "LazyRunVector":
        return LazyRunVector._from_py(self._inner.lazy())

    def window_sum(self, *, by: Self, width: int, start: int, end: int) -> Self:
        return (
            self.lazy()
            .window_sum(by=by.lazy(), width=width, start=start, end=end)
            .compute()
        )

    def expand(self) -> Self:
        return self.lazy().expand().compute()

    def entropy(self) -> Array:
        return self.lazy().entropy().compute()

    def quantize(
        self,
        *,
        output_dtype: Literal["u8", "u16", "u32", "u64"] = "u16",
        lowerbound: int | float | None = None,
        upperbound: int | float | None = None,
    ) -> Self:
        """
        Quantize to a certain output type.

        The output values are given as:
            $$ quantize(x) = round((clamp(x, lb, ub) - lb) / (ub - lb) * uXX::MAX) $$

        where `lb` (resp. `ub`) is the `lowerbound` (resp. `upperbound`) or `min(x)`
        (resp. `max(x)`) if `lowerbound` (resp. `upperbound`) is None.
        """
        return (
            self.lazy()
            .quantize(
                output_dtype=output_dtype,
                lowerbound=lowerbound,
                upperbound=upperbound,
            )
            .compute()
        )

    def noise(
        self,
        stddev: int | float,
        *,
        mean: int | float = 0,
        seed: int | None = None,
    ) -> Self:
        """
        Add Gaussian noise to integer or floating point data.

        Calculated as:
            $$ noise(x) = x + sample_gaussian(mean, stddev) $$

        Integer output saturates at the bounds of its storage type.

        If `seed` is None, a seed is drawn at planning time which is *not*
        reproducible. Two calls with the same `seed` on the same input are the
        *same* node and produce identical noise, so any correlation between them
        reads 1.0; two calls with `seed=None` are independent realizations.

        On integer a `stddev` below 0.5 does nothing.
        """
        return self.lazy().noise(stddev, mean=mean, seed=seed).compute()

    def as_list(self) -> list[list]:
        return self._inner.as_list()

    def map(self, f: Callable[[Array], Array]) -> Self:
        return self.lazy().map(f).compute()


class LazyRunVector(Lazy[RunVector]):
    @classmethod
    def _from_py(cls, py: vgr.PyLazyRunVector) -> Self:
        instance = cls.__new__(cls)
        super(LazyRunVector, instance).__init__(py, RunVector)
        return instance

    def window_sum(self, *, by: Self, width: int, start: int, end: int) -> Self:
        return LazyRunVector._from_py(
            self._producer.window_sum(
                by=by._producer, width=width, start=start, end=end
            )
        )

    def expand(self) -> Self:
        return LazyRunVector._from_py(self._producer.expand())

    def entropy(self) -> LazyArray:
        return LazyArray._from_py(self._producer.entropy())

    def quantize(
        self,
        *,
        output_dtype: Literal["u8", "u16", "u32", "u64"] = "u16",
        lowerbound: int | float | None = None,
        upperbound: int | float | None = None,
    ) -> Self:
        """
        Quantize to a certain output type.

        The output values are given as:
            $$ quantize(x) = round((clamp(x, lb, ub) - lb) / (ub - lb) * uXX::MAX) $$

        where `lb` (resp. `ub`) is the `lowerbound` (resp. `upperbound`) or `min(x)`
        (resp. `max(x)`) if `lowerbound` (resp. `upperbound`) is None.
        """
        return LazyRunVector._from_py(
            self._producer.quantize(
                output_dtype=output_dtype,
                lowerbound=lowerbound,
                upperbound=upperbound,
            )
        )

    def noise(
        self,
        stddev: int | float,
        *,
        mean: int | float = 0,
        seed: int | None = None,
    ) -> Self:
        """
        Add Gaussian noise to integer or floating point data.

        Calculated as:
            $$ noise(x) = x + sample_gaussian(mean, stddev) $$

        Integer output saturates at the bounds of its storage type.

        If `seed` is None, a seed is drawn at planning time which is *not*
        reproducible. Two calls with the same `seed` on the same input are the
        *same* node and produce identical noise, so any correlation between them
        reads 1.0; two calls with `seed=None` are independent realizations.

        On integer a `stddev` below 0.5 does nothing.
        """
        return LazyRunVector._from_py(
            self._producer.noise(stddev, mean=mean, seed=seed)
        )

    def map(self, f: Callable[[Array], Array]) -> Self:
        return LazyRunVector._from_py(self._producer.map(_create_arr_map_wrap(f)))


Output = Union[RunVector, Array, Value, Plan]
LazyOutput = Union[LazyRunVector, LazyArray, LazyValue, LazyPlan]


def _output_from_py(v: Any) -> Output:
    if isinstance(v, vgr.PyRunVector):
        return RunVector._from_py(v)
    elif isinstance(v, vgr.PyArray):
        return Array._from_py(v)
    elif isinstance(v, vgr.PyValue):
        return Value._from_py(v)
    elif isinstance(v, vgr.PyPlan):
        return Plan._from_py(v)

    v_type = v if type(v) is type else f"of type {type(v).__name__!r}"
    raise ValueError(f"cannot turn {v_type} into Output")


def _lazyoutput_from_py(v: Any) -> LazyOutput:
    if isinstance(v, vgr.PyLazyRunVector):
        return LazyRunVector._from_py(v)
    elif isinstance(v, vgr.PyLazyArray):
        return LazyArray._from_py(v)
    elif isinstance(v, vgr.PyLazyValue):
        return LazyValue._from_py(v)
    elif isinstance(v, vgr.PyLazyPlan):
        return LazyPlan._from_py(v)

    raise ValueError(f"cannot turn {_type_name(v)} into Output")


def _output_to_py(v: Output) -> Any:
    if isinstance(v, (RunVector, Array, Value, Plan)):
        return v._inner

    raise ValueError(f"cannot turn {_type_name(v)} into an Output")


def _lazyoutput_to_py(v: LazyOutput) -> Any:
    if isinstance(v, (LazyRunVector, LazyArray, LazyValue, LazyPlan)):
        return v._producer

    raise ValueError(f"cannot turn {_type_name(v)} into a lazy Output")


def _type_name(v: Any) -> str:
    return str(v) if type(v) is type else f"of type {type(v).__name__!r}"


@overload
def welch_t_test(lhs: LazyArray, rhs: LazyArray, order: int = 1) -> LazyValue: ...
@overload
def welch_t_test(
    lhs: LazyRunVector, rhs: LazyRunVector, order: int = 1
) -> LazyArray: ...


def welch_t_test(
    lhs: LazyRunVector | LazyArray,
    rhs: LazyRunVector | LazyArray,
    order: int = 1,
) -> LazyArray | LazyValue:
    """
    Calculate the Welch T-Test between RunVectors or Arrays for a given
    statistical `order` (moment), i.e. a higher-order TVLA.

    - `order == 1` compares the means (classic first-order TVLA).
    - `order == 2` compares the variances (samples pre-processed as `(x - mu)^2`).
    - `order >= 3` compares the standardised central moments (samples
      pre-processed as `((x - mu) / sigma)^order`).
    """

    if order < 1:
        raise ValueError(f"`order` must be >= 1, got {order}")

    if isinstance(lhs, LazyRunVector) and isinstance(rhs, LazyRunVector):
        return LazyArray._from_py(
            vgr.PyLazyArray.ttest(lhs._producer, rhs._producer, order)
        )
    elif isinstance(lhs, LazyArray) and isinstance(rhs, LazyArray):
        return LazyValue._from_py(
            vgr.PyLazyValue.ttest(lhs._producer, rhs._producer, order)
        )
    else:
        raise ValueError(
            f"cannot call `welch_t_test` on {_type_name(lhs)} and {_type_name(rhs)}"
        )


@overload
def mutual_information(lhs: LazyArray, rhs: LazyArray) -> LazyValue: ...
@overload
def mutual_information(lhs: LazyRunVector, rhs: LazyRunVector) -> LazyArray: ...


def mutual_information(
    lhs: LazyRunVector | LazyArray, rhs: LazyRunVector | LazyArray
) -> LazyArray | LazyValue:
    """
    Calculate the Mutual Information between RunVectors or Arrays.

    Mutual information is a measure from information theory that gives an
    indication of how much information is shared between two distributions. For
    $H(X)$ the entropy, it is given as:

    $$ I(X; Y) = H(X) - H(X | Y) $$
    """
    if isinstance(lhs, LazyRunVector) and isinstance(rhs, LazyRunVector):
        return LazyArray._from_py(
            vgr.PyLazyArray.mutual_information(lhs._producer, rhs._producer)
        )
    elif isinstance(lhs, LazyArray) and isinstance(rhs, LazyArray):
        return LazyValue._from_py(
            vgr.PyLazyValue.mutual_information(lhs._producer, rhs._producer)
        )
    else:
        raise ValueError(
            f"cannot call `mutual_information` on {_type_name(lhs)} and {_type_name(rhs)}"
        )


@overload
def pearson_corr(lhs: LazyArray, rhs: LazyArray) -> LazyValue: ...
@overload
def pearson_corr(lhs: LazyRunVector, rhs: LazyRunVector) -> LazyArray: ...


def pearson_corr(
    lhs: LazyRunVector | LazyArray, rhs: LazyRunVector | LazyArray
) -> LazyArray | LazyValue:
    """
    Calculate the Pearson Correlation Coefficient between RunVectors or Arrays.

    Pearson Correlation Coefficient is a coefficient that indicates show much
    linear correlation exists between two sets.

    It is given as:

    $$ \\rho_{X, Y} = \\frac{\\text{cov}(X, Y)}{\\sigma_X \\sigma_Y} $$
    """
    if isinstance(lhs, LazyRunVector) and isinstance(rhs, LazyRunVector):
        return LazyArray._from_py(
            vgr.PyLazyArray.pearson_corr(lhs._producer, rhs._producer)
        )
    elif isinstance(lhs, LazyArray) and isinstance(rhs, LazyArray):
        return LazyValue._from_py(
            vgr.PyLazyValue.pearson_corr(lhs._producer, rhs._producer)
        )
    else:
        raise ValueError(
            f"cannot call `pearson_corr` on {_type_name(lhs)} and {_type_name(rhs)}"
        )


def _create_arr_map_wrap(
    f: Callable[[Array], Array],
) -> Callable[[vgr.PyArray], vgr.PyArray]:
    def _arr_map_wrap(v: vgr.PyArray) -> vgr.PyArray:
        return Array(f(Array._from_py(v)))._inner

    return _arr_map_wrap
