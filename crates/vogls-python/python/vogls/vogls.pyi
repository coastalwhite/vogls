"""Type stubs for the native `vogls.vogls` extension module."""

from os import PathLike
from pathlib import Path
from typing import Any, Callable, ClassVar, Iterator, Literal, Protocol, Self, Sequence, final, overload

_Path = str | PathLike[str]
_HandleOptions = Literal["r", "w", "rw"]

class _Writable(Protocol):
    def write(self, data: Any, /) -> Any: ...

_Sink = Literal["python", "inherit", "discard", "capture"] | _Writable

@final
class World:
    """
    The interface of the simulation with the outside world including:
    - Standard input (`stdio`), output (`stdout`) and error (`stderr`) streams
    - Resolving files from paths

    An output stream can be:
    - `"python"`: Use the standard python `sys.stdout` or `sys.stderr`. This
      requires locking the Global Interpreter Lock (GIL) for each write.
    - `"inherit"`: Use the process `STDOUT` or `STDERR`, which may not work well
      with python tools like Jupyter and Marimo.
    - `"discard"`: All data is discarded into the void.
    - `"capture"`: Save all output data.
    - a custom Python object with a `write` method.

    For any call that requires access to the `World`, the World is used is
    decided in in this order:
    1. The `world` keyword argument if it is not `None`
    2. The `World` active in the context by calling `with vg.World`
    3. The global world overwritten using `vg.set_world`.
    """

    def __init__(
        self, *, stdout: _Sink = "python", stderr: _Sink = "python", cwd: _Path | None = None
    ) -> None: ...
    @staticmethod
    def quiet(*, cwd: _Path | None = None) -> World:
        """A world that discards the standard output and error."""

    @staticmethod
    def capture(*, cwd: _Path | None = None) -> World:
        """A world that captures the standard output and error."""

    @property
    def stdout(self) -> bytes | None:
        """Everything captured on the standard output so far, or `None` if it is not captured."""

    @property
    def stderr(self) -> bytes | None:
        """Everything captured on the standard error so far, or `None` if it is not captured."""

    def take_stdout(self) -> bytes | None:
        """Take the captured standard output, leaving the capture empty."""

    def take_stderr(self) -> bytes | None:
        """Take the captured standard error, leaving the capture empty."""

    @property
    def cwd(self) -> Path | None:
        """The directory relative paths are resolved against, or `None` for the process's own."""

    def __enter__(self) -> Self: ...
    def __exit__(self, *args: object) -> bool: ...

def set_world(world: World | None) -> None:
    """Make `world` the world of calls given none, outside any `with` block, in every thread."""

def get_world() -> World:
    """The world a call given no `world` argument would use here."""

@final
class DesignBuilder:
    """
    Collects the Verilog sources of a design. `elaborate()` parses and elaborates
    them into an `ElaboratedDesign`.
    """

    def __init__(
        self,
        sources: _Path | Sequence[_Path] = ...,
        *,
        defines: Sequence[str] = ...,
        include_dirs: Sequence[_Path] = ...,
        world: World | None = None,
    ) -> None: ...
    def add_source(self, path: _Path, *, world: World | None = None) -> Self:
        """Add the Verilog source file at `path`."""

    def add_source_str(self, source: str, *, world: World | None = None) -> Self:
        """Add Verilog source code that is given as a string."""

    def define(self, name: str, value: str = "") -> Self:
        """Define the macro `name` as the Verilog text `value`, for the sources added after it.

        Without a `value`, the macro is empty.
        """

    def add_include_dir(self, path: _Path) -> Self:
        """Add `path` to the `` `include`` directories, for the sources added after it."""

    def elaborate(
        self,
        *,
        mode: Literal["two_value", "four_value"] = "two_value",
        top_level_module: str | None = None,
    ) -> ElaboratedDesign:
        """Parse and elaborate the sources. The builder can be elaborated again."""

@final
class SignalHandle:
    """A handle to a signal, from `ElaboratedDesign.signals`."""

    @property
    def path(self) -> list[str]: ...
    @property
    def writable(self) -> bool: ...

@final
class HammingDistanceTrace:
    """A handle to a Hamming distance trace, from `ElaboratedDesign.trace_hamming_distance`."""

@final
class ElaboratedSignals:
    """The signals of an `ElaboratedDesign`, see `ElaboratedDesign.signals`."""

    def resolve(
        self, name: str | Sequence[str], *, options: _HandleOptions = "r"
    ) -> SignalHandle:
        """A handle to read and/or write the signal `name`, dotted or as a list of names."""

@final
class ElaboratedDesign:
    """An elaborated design. `lower()` turns it into a `LoweredDesign`."""

    @property
    def signals(self) -> ElaboratedSignals:
        """Resolve signals, to read and write them in the compiled `Design`."""

    def annotate_sdf(self, path: _Path, *, scope: str | None = None) -> Self:
        """Annotate the delays in the SDF file at `path`, for the instance at `scope`."""

    def annotate_specify(self) -> Self:
        """Annotate the delays of the `specify` blocks in the design, only once."""

    def trace_vcd(self, path: _Path) -> Self:
        """Dump a VCD trace of the whole design to `path`."""

    def trace_hamming_distance(self, *, query: str | None = None) -> HammingDistanceTrace:
        """
        Add a stopped trace of the Hamming distance over the signals selected by `query`, or
        over all signals in the design when `query` is `None`.

        The `query` is a dotted path from a top-level module, such as `tb.dut`
        or `tb.*.state`. Each path component can be a wildcard `*`, an
        identifier or a quoted raw identifier. A query can be prefixed by
        `var:` to only include variables (e.g. `reg` and `integer`) or `net:`
        to only include nets (e.g. `wire` and ports).
        """

    def lower(self, *, opt_rounds: int = 2, drive_opt: bool = True) -> LoweredDesign:
        """
        Lower and optimize the design; `drive_opt=False` skips optimizing the drive
        graph of the nets. This consumes the elaborated design.
        """

@final
class LoweredDesign:
    """A lowered design, ready to be compiled."""

    def to_bytecode(self) -> tuple[State, Design]:
        """Compile to bytecode, giving the initial state and the design."""

    def to_cranelift(self) -> tuple[State, Design]:
        """Compile to native code, giving the initial state and the design."""

@final
class State:
    """The state of a simulation of a `Design`."""

    def fork(self) -> State:
        """An independent copy of this state, to continue the simulation from."""

    @property
    def time(self) -> int:
        """The simulation time, in the precision of the design's timescale."""

    @property
    def finished(self) -> bool:
        """Whether the simulation has ended, by `$finish`, a runtime error or `Design.finish`.

        A finished state cannot run.
        """

@final
class DesignSignals:
    """The signals of a `Design`, see `Design.signals`."""

    def width(self, signal: SignalHandle) -> int:
        """The width of `signal` in bits."""

    def set(self, state: State, signal: SignalHandle, value: Bits | int | str) -> None:
        """Write a `Bits`, an `int` or a Verilog literal such as `"8'hzz"` into `signal`.

        A two-valued signal takes x and z bits as 0.
        """

    def get(self, state: State, signal: SignalHandle) -> Bits:
        """The current value of `signal`."""

@final
class Design:
    """A compiled design. Every method takes the `State` to act on."""

    @property
    def signals(self) -> DesignSignals:
        """Read and write the signals resolved on the `ElaboratedDesign`."""

    def run_for(self, state: State, duration: int, *, world: World | None = None) -> None:
        """Run `state` for `duration` past its current time."""

    def run_until(self, state: State, time: int, *, world: World | None = None) -> None:
        """Run `state` until the absolute `time`."""

    def finish(self, state: State) -> None:
        """End the simulation of `state`.

        Plugins such as VCD output write out the last timestep and close. `state` cannot be run
        afterwards. Finishing a finished state does nothing.
        """

    def start_trace(self, state: State, trace: HammingDistanceTrace) -> None:
        """Start recording `trace` in `state` from its current time."""

    def extract_trace(self, state: State, trace: HammingDistanceTrace) -> HammingDistance:
        """Stop recording `trace` in `state` and take what it recorded."""

@final
class Bits:
    """A bit vector, possibly with `x` and `z` bits."""

    # Defining `__eq__` without `__hash__` makes the class unhashable.
    __hash__: ClassVar[None]  # type: ignore[assignment]

    @staticmethod
    def from_binary(size: int, value: str) -> Bits:
        """Parse `value` as `size` binary digits; raises `ValueError` if invalid."""

    @staticmethod
    def from_hex(size: int, value: str) -> Bits:
        """Parse `value` as a `size`-bit hexadecimal number; raises `ValueError` if invalid."""

    @staticmethod
    def from_octal(size: int, value: str) -> Bits:
        """Parse `value` as a `size`-bit octal number; raises `ValueError` if invalid."""

    @staticmethod
    def random(size: int, two_value_logic: bool = False) -> Bits:
        """`size` random bits; with `two_value_logic=False` they may include `x` and `z`."""

    @staticmethod
    def random_from_seed(size: int, seed: int, two_value_logic: bool = True) -> Bits:
        """`size` random bits from a generator seeded with `seed`."""

    @property
    def has_unknown(self) -> bool:
        """Whether any of the bits is `x` or `z`."""

    @property
    def size(self) -> int:
        """The width in bits."""

    def to_binary(self) -> str:
        """The bits as binary digits, most significant first, without prefix."""

    def to_hex(self) -> str:
        """The bits as uppercase hexadecimal digits, with `_` separators, without prefix."""

    def slice(self, offset: int, size: int) -> Bits:
        """The `size` bits starting at bit `offset`."""

    def __int__(self) -> int:
        """The unsigned value; raises `ValueError` if any bit is `x` or `z`."""

    def __eq__(self, other: object) -> bool: ...
    def __repr__(self) -> str: ...

@final
class Array:
    """
    A contiguous array of numbers or bit vectors, all of one dtype. It shares
    memory with numpy both ways.
    """

    def __init__(self, v: Array | Any | Sequence[float]) -> None:
        """From an `Array`, anything with an `__array_interface__`, or a list of floats."""

    @staticmethod
    def random_bits(length: int, width: int, seed: int | None = None) -> Array:
        """`length` random `width`-bit vectors."""

    @property
    def __array_interface__(self) -> dict[str, Any]: ...
    def __len__(self) -> int: ...
    def get(self, at: int) -> Value:
        """The element at index `at`."""

    def as_list(self) -> list[Any]:
        """The elements as a list of numbers, or of `Bits` for bit vectors."""

    def expand(self) -> Array:
        """`x[i] + x[j]` for every pair `i < j`."""

    def entropy(self) -> Value:
        """The entropy, in bits, of the values of an unsigned array."""

    def quantize(
        self,
        *,
        output_dtype: Literal["u8", "u16", "u32", "u64"] = "u16",
        lowerbound: int | float | None = None,
        upperbound: int | float | None = None,
    ) -> Array:
        """Linearly map the values onto the unsigned `output_dtype`."""

    def noise(
        self, stddev: float, *, mean: float = 0.0, seed: int | None = None
    ) -> Array:
        """Add Gaussian noise to integer or floating point data."""

    def map(self, f: Callable[[Array], Any]) -> Array:
        """`f(self)`, converted to an `Array`."""

@final
class Value:
    """A single number or bit vector, such as an element of an `Array`."""

    def __init__(self, v: int | float) -> None: ...
    @overload
    def extract(self, type: type[float]) -> float: ...
    @overload
    def extract(self, type: type[int]) -> int: ...
    def repeat(self, n: int) -> Array:
        """An array of `n` copies of this value."""

def _main(args: list[str]) -> int:
    """Run the `vogls` command with `args`, and return its exit code."""

def welch_t_test(lhs: Array, rhs: Array, order: int = 1) -> Value:
    """Welch's t-test between two unsigned arrays, for the moment `order`."""

def mutual_information(lhs: Array, rhs: Array) -> Value:
    """The mutual information, in bits, between two unsigned arrays."""

def pearson_corr(lhs: Array, rhs: Array) -> Value:
    """The Pearson correlation coefficient between two unsigned arrays."""

@final
class HammingDistance:
    """
    A recorded Hamming distance trace: at `time[i]`, `dist[i]` bits changed value
    since the previous timestep. It unpacks as `time, dist = hd`.
    """

    def __init__(self, time: Array, dist: Array) -> None: ...
    @property
    def time(self) -> Array: ...
    @property
    def dist(self) -> Array: ...
    def __iter__(self) -> Iterator[Array]: ...
    def window_sum(self, *, width: int, start: int = 0, end: int) -> Array:
        """The distance summed over each window of `width` from `start` to `end`."""
