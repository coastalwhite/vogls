import cocotb
from cocotb.clock import Clock
from cocotb.triggers import FallingEdge, ReadOnly, ReadWrite, RisingEdge, Timer
from cocotb.types import LogicArray


@cocotb.test()
async def adder(dut):
    """Combinational logic reacts to written ports."""
    for a, b in [(1, 2), (255, 255), (17, 0)]:
        dut.a.value = a
        dut.b.value = b
        await Timer(1, "ns")
        assert dut.sum.value == a + b


@cocotb.test()
async def counter_counts(dut):
    """A clock started from Python drives a clocked counter."""
    cocotb.start_soon(Clock(dut.clk, 10, "ns").start())
    dut.rst.value = 1
    dut.en.value = 0
    await RisingEdge(dut.clk)
    await RisingEdge(dut.clk)
    dut.rst.value = 0
    dut.en.value = 1
    for _ in range(5):
        await RisingEdge(dut.clk)
    await ReadOnly()
    assert dut.count.value == 5
    # Internal signals and generate blocks are readable.
    assert dut.u_counter.count.value == 5
    assert dut.g[0].tap.value == 5
    assert dut.g[1].tap.value == 6

    await FallingEdge(dut.clk)
    dut.en.value = 0
    for _ in range(3):
        await RisingEdge(dut.clk)
    await ReadOnly()
    # Disabled: the count holds.
    assert dut.count.value == 5


@cocotb.test()
async def time_advances(dut):
    """Timers advance the simulation time, even without design events."""
    start = cocotb.utils.get_sim_time("ns")
    await Timer(123, "ns")
    assert cocotb.utils.get_sim_time("ns") == start + 123


@cocotb.test()
async def zero_delay_runs_after_events(dut):
    """A delay of zero runs after the events of the timestep that it is registered in."""
    dut.a.value = 1
    await Timer(5, "ns")
    assert dut.a_delayed.value == 1

    dut.a.value = 2
    await Timer(1, "ns")
    # A timer runs at the start of the timestep, before the events of the design.
    assert dut.a_delayed.value == 1

    seen = []
    # `Timer` does not accept a delay of zero.
    cocotb.simulator.register_timed_callback(
        0, lambda: seen.append((cocotb.utils.get_sim_time("ns"), int(dut.a_delayed.value)))
    )
    now = cocotb.utils.get_sim_time("ns")
    await Timer(1, "ns")
    assert seen == [(now, 2)]


@cocotb.test()
async def hierarchy(dut):
    """The hierarchy, its names and parameters are visible."""
    assert dut._name == "dut"
    assert dut.u_counter._path == "dut.u_counter"
    assert dut.WIDTH.value == 8
    assert len(dut.sum) == 9


async def reset(dut):
    cocotb.start_soon(Clock(dut.clk, 10, "ns").start())
    dut.rst.value = 1
    dut.en.value = 0
    await RisingEdge(dut.clk)
    await FallingEdge(dut.clk)
    dut.rst.value = 0


@cocotb.test()
async def edge_before_nba_and_read_write_after_nba(dut):
    """The clock edge precedes the counter update. ReadWrite can trigger more HDL."""
    await reset(dut)
    dut.en.value = 1
    await RisingEdge(dut.clk)
    assert dut.count.value == 0
    await ReadWrite()
    assert dut.count.value == 1
    dut.a.value = 10
    dut.b.value = 2
    await ReadOnly()
    assert dut.sum.value == 12


@cocotb.test()
async def design_driven_value_change(dut):
    """Value changes of signals that the design drives wake the test."""
    await reset(dut)
    dut.en.value = 1
    for expected in range(1, 4):
        await dut.count.value_change
        await ReadOnly()
        assert dut.count.value == expected
        assert dut.g[1].tap.value == expected + 1


# Other simulators allow writing internal signals.
@cocotb.test(skip=cocotb.SIM_NAME != "Vogls")
async def internal_signals_are_read_only(dut):
    """Writes to internal signals are rejected unless they are made writable."""
    await reset(dut)
    await RisingEdge(dut.clk)
    await ReadOnly()
    before = dut.u_counter.count.value
    await FallingEdge(dut.clk)
    dut.u_counter.count.value = 42
    await Timer(1, "ns")
    assert dut.u_counter.count.value == before


@cocotb.test()
async def unknown_values(dut):
    """`x` and `z` are visible in four-valued logic and read as 0 in two-valued logic."""
    four_value = "four_value" in cocotb.plusargs
    dut.a.value = LogicArray("0000000x")
    dut.b.value = 1
    await Timer(1, "ns")
    if four_value:
        assert not dut.sum.value.is_resolvable
    else:
        assert dut.sum.value == 1
