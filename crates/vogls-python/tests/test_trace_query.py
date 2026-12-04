"""The `query` of `ElaboratedDesign.trace_hamming_distance`, which selects the traced signals."""

from pathlib import Path

import numpy as np
import pytest

import vogls as vg

# Every signal toggles a distinct number of bits when `a` goes from 0 to all ones, so the total
# distance tells which signals a query selected. Each `sub` sees `a` through a port, and drives
# a net and a variable of its own. The nets invert their slice: a plain slice of `a` would share
# its runtime signal, and count all of `a`.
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
