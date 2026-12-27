# Vogls

Vogls is a Verilog simulation library. This Python package provides a wrapper
of that library to perform side-channel analysis on designs.

> [!WARNING]
> 
> Although we use Vogls for our own research, it is still very much *alpha*
> software. We hope to develop in the open and collaborate to resolve bugs and
> implement missing features.

A design goes through the same stages as in the Rust API:

    DesignBuilder -> ElaboratedDesign -> LoweredDesign -> (State, Design)

Signals and traces are set up on the `ElaboratedDesign`, since they are part
of what gets compiled. The compiled `Design` holds no simulation state: each of
its methods acts on a `State`, which can be forked to branch a simulation.

Recorded traces are `Array`s, which share memory with numpy. They can be
quantized, noised, and compared with statistics such as `welch_t_test`.

# Usage

Below is an example to perform _Test-Vector Leakage Assessment_ (TVLA) on
[`xor.v`](./xor.v), which computes `a ^ b` once every 8 cycles.

```python
import numpy as np
import vogls as vg

CYCLE = 2  # The clock period of `xor.v`, in its timescale.
N_CYCLES = 8
NUM_RUNS = 100

# Elaborate the design, resolve the inputs to write, and add a Hamming distance
# trace. Then compile it, which gives the initial simulation state.
elaborated = vg.DesignBuilder("xor.v").elaborate()
a = elaborated.signals.resolve("a", options="w")
b = elaborated.signals.resolve("b", options="w")
trace = elaborated.trace_hamming_distance()
state, design = elaborated.lower().to_bytecode()


def run(a_value: vg.Bits | int, b_value: vg.Bits | int) -> np.ndarray:
    """The number of bits that toggle in each clock cycle of one run."""
    # Every run continues from a fork of the initial state.
    run_state = state.fork()
    design.start_trace(run_state, trace)
    design.signals.set(run_state, a, a_value)
    design.signals.set(run_state, b, b_value)
    design.run_for(run_state, N_CYCLES * CYCLE)
    hd = design.extract_trace(run_state, trace)

    time, dist = np.asarray(hd.time), np.asarray(hd.dist)
    per_cycle = np.bincount(time // CYCLE, weights=dist, minlength=N_CYCLES)
    return per_cycle[:N_CYCLES].astype(np.uint64)


# One row per cycle, one column per run.
fixed = np.stack([run(0x1234_5678, 0x9ABC_DEF0) for _ in range(NUM_RUNS)], axis=1)
random = np.stack(
    [
        run(vg.Bits.random_from_seed(32, seed=2 * i), vg.Bits.random_from_seed(32, seed=2 * i + 1))
        for i in range(NUM_RUNS)
    ],
    axis=1,
)

# The TVLA score for each cycle.
for cycle in range(N_CYCLES):
    t = vg.welch_t_test(vg.Array(fixed[cycle]), vg.Array(random[cycle]))
    print(f"cycle {cycle}: t = {t.extract(float):.2f}")
```

This prints a large score for cycle 7, where `a ^ b` is computed. In the other
cycles, the same bits toggle in every run, so neither group has any variance
and the score is `nan`.

# Command line

The package also installs the `vogls` command, the command-line interface of the
simulator. `uvx vogls --help` runs it without installing anything.

To load a VPI application with `--vpi`, set the environment variable
`VOGLS_LAUNCHER=1`. The simulator then runs outside of the Python interpreter,
which VPI applications need.

# cocotb

With the `cocotb` extra (`pip install vogls[cocotb]`), Vogls runs
[cocotb](https://www.cocotb.org) testbenches. Importing `vogls.cocotb` registers
the runner with cocotb:

```python
import vogls.cocotb  # noqa: F401
from cocotb_tools.runner import get_runner

runner = get_runner("vogls")
runner.build(sources=["dut.v"], hdl_toplevel="dut")
runner.test(hdl_toplevel="dut", test_module="test_dut")
```

See the documentation of `vogls.cocotb` for the options that Vogls supports.

# Output and the `World`

A simulation's standard output and error, such as the text of `$display`, go
through a `World`. By default they go to Python's `sys.stdout` and
`sys.stderr`, as they are at each write, so they show up in notebooks and in
pytest's `capsys`. To ignore them or to capture them:

```python
quiet = vg.World.quiet()      # discard the output
captured = vg.World.capture() # keep it, as bytes

design.run_for(state, 100, world=captured)
print(captured.take_stdout())

with quiet:                   # the world of every call in the block
    design.run_for(state, 100)

vg.set_world(quiet)           # the world of every call given none, in every thread
```

`World(stdout=..., stderr=...)` also takes `"inherit"`, for the process's own
streams, or any object with a `write` method. The `cwd` argument sets the
directory relative paths are resolved against, both for sources and
`` `include``s in `DesignBuilder` and for files the simulation opens.
