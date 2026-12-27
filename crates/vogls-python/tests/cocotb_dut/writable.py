"""Tests that run with `--vpi-writable 'dut.u_counter.*'`."""

import cocotb
from cocotb.triggers import Timer


@cocotb.test()
async def internal_signal_made_writable(dut):
    """An internal signal that matches `--vpi-writable` can be written."""
    dut.clk.value = 0
    dut.rst.value = 0
    dut.en.value = 0
    await Timer(1, "ns")
    dut.u_counter.count.value = 42
    await Timer(1, "ns")
    assert dut.u_counter.count.value == 42
    assert dut.count.value == 42
    assert dut.g[0].tap.value == 42
