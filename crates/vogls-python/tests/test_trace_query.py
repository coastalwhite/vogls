"""The `query` of `ElaboratedDesign.trace_hamming_distance`, which selects the traced signals."""

from pathlib import Path

import numpy as np
import pytest

import vogls as vg

# Every signal toggles a distinct number of bits when `a` goes from 0 to all ones, so the total
# distance tells which signals a query selected. Each `sub` sees `a` through a port, and drives
# a net and a variable of its own.
DESIGN_V = """\
`timescale 1ns/1ps
module sub #(parameter W = 1) (input [7:0] i);
    wire [W-1:0] n = ~i[W-1:0];
    reg [W-1:0] r = 0;
    always @(i) r = i[W-1:0];
endmodule

module top;
    reg [7:0] a = 0;
    wire [2:0] na = ~a[2:0];
    sub #(.W(1)) u0(.i(a));
    sub #(.W(2)) u1(.i(a));
    reg [4:0] lo_a$ = 0;
    always @(a) lo_a$ = a[4:0];
endmodule
"""

# Bits flipped per signal when `a` goes from 0 to 8'hff.
A, NA, LO_A = 8, 3, 5
U0_N, U0_R = 1, 1
U1_N, U1_R = 2, 2


@pytest.fixture
def design_v(tmp_path: Path) -> str:
    path = tmp_path / "design.v"
    path.write_text(DESIGN_V)
    return str(path)


def _distance(design_v: str, query: str | None) -> int:
    """The total Hamming distance of the signals selected by `query` as `a` goes to all ones."""
    dgn = vg.DesignBuilder(design_v).elaborate()
    a = dgn.signals.resolve("a", options="w")
    t = dgn.trace_hamming_distance(query=query)
    state, dgn = dgn.lower().to_bytecode()

    dgn.run_for(state, 1)
    dgn.start_trace(state, t)
    dgn.signals.set(state, a, 0xFF)
    dgn.run_for(state, 1)
    hd = dgn.extract_trace(state, t)
    return int(np.asarray(hd.dist).sum())


def test_single_signal(design_v: str) -> None:
    assert _distance(design_v, "top.a") == A
    assert _distance(design_v, "top.na") == NA
    assert _distance(design_v, "top.u1.r") == U1_R
    # Unquoted names may contain `_` and `$`, like Verilog identifiers.
    assert _distance(design_v, "top.lo_a$") == LO_A


def test_scope_selects_everything_below(design_v: str) -> None:
    # `i` is the port of `sub`, the same bits as `a`.
    assert _distance(design_v, "top.u0") >= U0_N + U0_R
    assert _distance(design_v, "top") == _distance(design_v, None)


def test_wildcard(design_v: str) -> None:
    assert _distance(design_v, "top.*.r") == U0_R + U1_R
    assert _distance(design_v, "top.*.n") == U0_N + U1_N
    assert _distance(design_v, "*.a") == A
    # A trailing wildcard selects everything below, like ending the path.
    assert _distance(design_v, "top.*") == _distance(design_v, "top")


def test_kind_prefix(design_v: str) -> None:
    assert _distance(design_v, "var:top.a") == A
    assert _distance(design_v, "net:top.a") == 0
    assert _distance(design_v, "net:top.na") == NA
    assert _distance(design_v, "var:top.na") == 0
    assert _distance(design_v, "var:top.*.r") == U0_R + U1_R
    assert _distance(design_v, "net:top.*.r") == 0


def test_quoted_segment(design_v: str) -> None:
    assert _distance(design_v, '"top".a') == A
    assert _distance(design_v, 'top."u1"."r"') == U1_R


def test_missing_path_selects_nothing(design_v: str) -> None:
    assert _distance(design_v, "top.nope") == 0
    assert _distance(design_v, "nope") == 0
    assert _distance(design_v, "top.a.deeper") == 0


@pytest.mark.parametrize("query", ["", "top.", "top..a", ".top", "top.a b", '"top'])
def test_malformed_query_is_an_error(design_v: str, query: str) -> None:
    dgn = vg.DesignBuilder(design_v).elaborate()
    with pytest.raises(ValueError):
        dgn.trace_hamming_distance(query=query)


def _flip_distances(source: str, query: str | None, values: list[int], mode: str) -> list[int]:
    """The distance per timestep of `query` as `w` is set to each of `values` in turn."""
    builder = vg.DesignBuilder()
    builder.add_source_str(source)
    dgn = builder.elaborate(mode=mode)
    w = dgn.signals.resolve("w", options="w")
    t = dgn.trace_hamming_distance(query=query)
    state, dgn = dgn.lower().to_bytecode()

    dgn.run_for(state, 1)
    dgn.start_trace(state, t)
    for value in values:
        dgn.signals.set(state, w, value)
        dgn.run_for(state, 10)
    return np.asarray(dgn.extract_trace(state, t).dist).tolist()


@pytest.mark.parametrize("mode", ["two_value", "four_value"])
@pytest.mark.parametrize(
    ("width", "msb", "lsb"),
    [
        (8, 5, 3),
        (128, 63, 60),
        (128, 64, 64),
        # These cross a word boundary, at bit 64 or 128.
        (128, 70, 60),
        (128, 99, 20),
        (140, 139, 100),
    ],
)
def test_slice_counts_only_its_bits(mode: str, width: int, msb: int, lsb: int) -> None:
    # `s` aliases a slice of `w`, so it shares the storage of `w` but counts only its own bits.
    source = f"""\
module top;
    reg [{width - 1}:0] w = 0;
    wire [{msb - lsb}:0] s = w[{msb}:{lsb}];
endmodule
"""
    ones = (1 << width) - 1
    size = msb - lsb + 1
    assert _flip_distances(source, "top.s", [ones, 0, ones], mode) == [0, size, size, size]


@pytest.mark.parametrize("mode", ["two_value", "four_value"])
def test_constant_net(mode: str) -> None:
    # A net folded into a constant has no storage at runtime and never changes.
    source = """\
module top;
    reg [3:0] w = 0;
    wire [3:0] c = 4'd3;
endmodule
"""
    assert _flip_distances(source, "top.c", [0xF, 0], mode) == [0, 0, 0]
    assert _flip_distances(source, None, [0xF, 0], mode) == [0, 4, 4]


# One net with five names across three scopes: `stim`, `u_buf.in_i`, `u_buf.out_o`, `w` and
# `u_sub.d`. `drive_opt` merges them into one runtime signal, which must not change the count.
ALIASED_V = """\
module pass (input [7:0] in_i, output [7:0] out_o);
    assign out_o = in_i;
endmodule

module sub (input clk, input [7:0] d, output reg [7:0] q);
    always @(posedge clk) q <= d;
endmodule

module tb;
    reg        clk  = 1'b0;
    reg  [7:0] stim = 8'h00;
    wire [7:0] w, qq;

    pass u_buf (.in_i(stim), .out_o(w));
    sub  u_sub (.clk(clk), .d(w), .q(qq));

    always #5 clk = ~clk;

    integer n;
    initial begin
        for (n = 0; n < 10; n = n + 1) begin
            @(negedge clk);
            stim = stim + 8'h2b;
        end
        @(negedge clk);
        #0 $finish;
    end
endmodule
"""


def _aliased_distance(query: str, drive_opt: bool) -> int:
    builder = vg.DesignBuilder()
    builder.add_source_str(ALIASED_V)
    dgn = builder.elaborate(top_level_module="tb")
    t = dgn.trace_hamming_distance(query=query)
    state, dgn = dgn.lower(drive_opt=drive_opt).to_bytecode()
    dgn.start_trace(state, t)
    dgn.run_until(state, 1_000)
    return int(np.asarray(dgn.extract_trace(state, t).dist).sum())


@pytest.mark.parametrize("drive_opt", [True, False])
def test_aliased_net_counts_once_per_name(drive_opt: bool) -> None:
    # 10 increments of `stim` by 8'h2b flip 51 bits, 11 cycles of `clk` flip 22, and `n` counting
    # to 10 flips 18.
    stim, clk, n = 51, 22, 18
    d = {
        q: _aliased_distance(q, drive_opt)
        for q in ("tb", "tb.u_buf", "tb.u_sub", "tb.stim", "tb.w", "tb.qq", "tb.clk", "tb.n")
    }
    assert d["tb.stim"] == d["tb.w"] == d["tb.qq"] == stim
    assert (d["tb.clk"], d["tb.n"]) == (clk, n)
    # `in_i` and `out_o`; `clk`, `d` and `q`.
    assert d["tb.u_buf"] == 2 * stim
    assert d["tb.u_sub"] == clk + 2 * stim
    # A scope is its own signals plus its child scopes.
    own = d["tb.stim"] + d["tb.w"] + d["tb.qq"] + d["tb.clk"] + d["tb.n"]
    assert d["tb"] == own + d["tb.u_buf"] + d["tb.u_sub"]


@pytest.mark.parametrize(("width", "msb", "lsb"), [(8, 5, 3), (128, 70, 60), (140, 139, 100)])
def test_slice_counts_only_its_bits_with_x(width: int, msb: int, lsb: int) -> None:
    # Going to and from x changes the special plane, which a 0/1 value never touches.
    source = f"""\
module top;
    reg [{width - 1}:0] w = 0;
    wire [{msb - lsb}:0] s = w[{msb}:{lsb}];
endmodule
"""
    x = f"{width}'bx"
    size = msb - lsb + 1
    assert _flip_distances(source, "top.s", [x, 0, x], "four_value") == [0, size, size, size]
