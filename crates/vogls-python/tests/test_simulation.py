from pathlib import Path

import numpy as np
import pytest

import vogls as vg

DESIGN_V = """\
`timescale 1ns/1ps
module top;
    reg clk = 0;
    always #5 clk = ~clk;

    reg nrst;
    reg [127:0] Din, Key;
    reg [127:0] Dout;
    reg [7:0] cnt;
    wire [3:0] Low = Dout[3:0];

    always @(posedge clk or negedge nrst)
        if (!nrst) begin
            Dout <= 0;
            cnt <= 0;
        end else begin
            Dout <= Din ^ Key;
            cnt <= cnt + 1;
        end
endmodule
"""

# The timescale precision is 1 ps.
CYCLE = 10_000


@pytest.fixture
def design_v(tmp_path: Path) -> str:
    path = tmp_path / "design.v"
    path.write_text(DESIGN_V)
    return str(path)


@pytest.fixture
def sim(design_v: str):
    dgn = vg.DesignBuilder(design_v).elaborate()
    signals = {
        name: dgn.signals.resolve(name)
        for name in ("nrst", "Din", "Key", "Dout", "cnt")
    }
    signals["Low"] = dgn.signals.resolve("Low")
    t = dgn.trace_hamming_distance()
    state, dgn = dgn.lower().to_bytecode()

    dgn.signals.set(state, signals["nrst"], "1'b0")
    dgn.run_for(state, 2 * CYCLE)
    dgn.signals.set(state, signals["nrst"], "1'b1")
    dgn.run_for(state, 4 * CYCLE)
    return dgn, state, signals, t


def test_set_and_get(sim) -> None:
    dgn, state, s, _ = sim
    dgn.signals.set(state, s["Din"], 0x0123_4567_89AB_CDEF_0011_2233_4455_6677)
    dgn.signals.set(state, s["Key"], "128'hffff0000ffff0000ffff0000ffff0000")
    dgn.run_for(state, 2 * CYCLE)

    dout = dgn.signals.get(state, s["Dout"])
    assert dout.size == 128
    assert int(dout) == 0x0123_4567_89AB_CDEF_0011_2233_4455_6677 ^ (
        0xFFFF0000 * 0x1_0000_0001_0000_0001_0000_0001
    )
    assert int(dgn.signals.get(state, s["Low"])) == int(dout) & 0xF
    assert dgn.signals.width(s["Din"]) == 128


def test_run_for_is_relative(sim) -> None:
    dgn, state, _, _ = sim
    start = state.time
    assert start == 6 * CYCLE
    dgn.run_for(state, 3 * CYCLE)
    assert state.time == start + 3 * CYCLE
    dgn.run_until(state, 20 * CYCLE)
    assert state.time == 20 * CYCLE


def test_fork_is_independent(sim) -> None:
    dgn, state, s, _ = sim
    a = state.fork()
    b = state.fork()
    dgn.signals.set(a, s["Din"], 1)
    dgn.signals.set(a, s["Key"], 0)
    dgn.signals.set(b, s["Din"], 2)
    dgn.signals.set(b, s["Key"], 0)
    dgn.run_for(a, 2 * CYCLE)
    dgn.run_for(b, 2 * CYCLE)

    assert int(dgn.signals.get(a, s["Dout"])) == 1
    assert int(dgn.signals.get(b, s["Dout"])) == 2
    assert a.time == b.time == 8 * CYCLE
    assert state.time == 6 * CYCLE


def test_trace_loop(sim) -> None:
    dgn, state, s, t = sim
    start_state = state.fork()

    hds = []
    for i in range(4):
        loop_state = start_state.fork()
        dgn.start_trace(loop_state, t)
        dgn.signals.set(loop_state, s["Din"], vg.Bits.random_from_seed(128, seed=i))
        dgn.signals.set(loop_state, s["Key"], 0)
        dgn.run_for(loop_state, 4 * CYCLE)
        hds.append(dgn.extract_trace(loop_state, t))

    for hd in hds:
        time, dist = np.asarray(hd.time), np.asarray(hd.dist)
        assert time.shape == dist.shape
        assert time[0] == 6 * CYCLE and dist[0] == 0
        # Writing an input right after start_trace adds a timestep at the start time.
        assert np.all(np.diff(time.astype(np.int64)) >= 0)
        assert time[-1] <= 10 * CYCLE
        assert dist.sum() > 0
    # Different inputs, different traces.
    assert np.asarray(hds[0].dist).tolist() != np.asarray(hds[1].dist).tolist()


def test_trace_is_deterministic_across_forks(sim) -> None:
    dgn, state, s, t = sim

    def trace() -> list:
        st = state.fork()
        dgn.start_trace(st, t)
        dgn.signals.set(st, s["Din"], 5)
        dgn.run_for(st, 3 * CYCLE)
        hd = dgn.extract_trace(st, t)
        return [np.asarray(hd.time).tolist(), np.asarray(hd.dist).tolist()]

    assert trace() == trace()


def test_forking_a_running_trace(sim) -> None:
    dgn, state, s, t = sim
    dgn.start_trace(state, t)
    dgn.run_for(state, CYCLE)
    fork = state.fork()
    dgn.run_for(state, CYCLE)
    dgn.run_for(fork, CYCLE)
    a, b = dgn.extract_trace(state, t), dgn.extract_trace(fork, t)
    assert np.asarray(a.dist).tolist() == np.asarray(b.dist).tolist()


def test_trace_matches_plan(design_v: str) -> None:
    # The plan API traces from t = 0 with the first timestep as its baseline; a trace
    # started at t = 0 has the initial values as its baseline, so it has one more
    # entry and the same distances after the first timestep.
    dgn = vg.DesignBuilder(design_v).elaborate()
    t = dgn.trace_hamming_distance()
    state, dgn = dgn.lower().to_bytecode()
    dgn.start_trace(state, t)
    dgn.run_for(state, 8 * CYCLE)
    hd = dgn.extract_trace(state, t)

    r = vg.LazyDesign(design_v).run().trace_start().run_for(8 * CYCLE)
    plan = r.hamming_distance("hd").finish().compute().get("hd", vg.Plan)
    times = plan.get("time", vg.RunVector).as_list()[0]
    dists = plan.get("dist", vg.RunVector).as_list()[0]

    assert np.asarray(hd.time).tolist()[1:] == times
    assert np.asarray(hd.dist).tolist()[2:] == dists[1:]


def test_trace_misuse(sim) -> None:
    dgn, state, _, t = sim
    with pytest.raises(ValueError, match="start_trace"):
        dgn.extract_trace(state, t)


def test_values(sim) -> None:
    dgn, state, s, _ = sim
    cases = {
        "8'hff": 0xFF,
        "8'b1010_0101": 0xA5,
        "8'o17": 0o17,
        "8'd200": 200,
        "'h7f": 0x7F,
        "42": 42,
        -1: 0xFF,
        True: 1,
    }
    for value, expected in cases.items():
        dgn.signals.set(state, s["cnt"], value)
        assert int(dgn.signals.get(state, s["cnt"])) == expected, value

    for value in (256, -129, "9'h1ff", "8'd256"):
        with pytest.raises(ValueError):
            dgn.signals.set(state, s["cnt"], value)
    with pytest.raises(ValueError, match="x or z"):
        dgn.signals.set(state, s["cnt"], "8'hxx")
    with pytest.raises(ValueError, match="without write access"):
        dgn.signals.set(state, s["Low"], 1)

    # Narrower values are zero-extended; wider ones are fine while the extra bits are 0.
    dgn.signals.set(state, s["cnt"], "4'hf")
    assert int(dgn.signals.get(state, s["cnt"])) == 0xF
    dgn.signals.set(state, s["cnt"], "12'h0ab")
    assert int(dgn.signals.get(state, s["cnt"])) == 0xAB


def test_four_value(design_v: str) -> None:
    dgn = vg.DesignBuilder(design_v).elaborate(mode="four_value")
    cnt = dgn.signals.resolve("cnt", options="w")
    state, dgn = dgn.lower().to_bytecode()
    assert dgn.signals.get(state, cnt).has_unknown
    with pytest.raises(ValueError, match="x or z"):
        int(dgn.signals.get(state, cnt))
    dgn.signals.set(state, cnt, "8'b1x0z_0000")
    assert dgn.signals.get(state, cnt) == vg.Bits.from_binary(8, "1x0z0000")


def test_resolve_errors(design_v: str) -> None:
    dgn = vg.DesignBuilder(design_v).elaborate()
    with pytest.raises(ValueError, match="no signal"):
        dgn.signals.resolve("does_not_exist")
    dgn.lower()
    with pytest.raises(ValueError, match="already been lowered"):
        dgn.signals.resolve("cnt")


def test_cranelift(design_v: str) -> None:
    dgn = vg.DesignBuilder(design_v).elaborate()
    din = dgn.signals.resolve("Din", options="rw")
    dout = dgn.signals.resolve("Dout")
    key = dgn.signals.resolve("Key", options="rw")
    nrst = dgn.signals.resolve("nrst", options="rw")
    state, dgn = dgn.lower().to_cranelift()
    dgn.signals.set(state, nrst, 1)
    dgn.signals.set(state, din, 77)
    dgn.signals.set(state, key, 5)
    dgn.run_for(state, 2 * CYCLE)
    assert int(dgn.signals.get(state, dout)) == 77 ^ 5


def test_defines_apply_to_sources(tmp_path: Path) -> None:
    path = tmp_path / "d.v"
    path.write_text(
        "module top; `ifdef WIDE reg [7:0] r; `else reg r; `endif endmodule\n"
    )
    for defines, width in (([], 1), (["WIDE"], 8)):
        dgn = vg.DesignBuilder(str(path), defines=defines).elaborate()
        r = dgn.signals.resolve("r")
        _, dgn = dgn.lower().to_bytecode()
        assert dgn.signals.width(r) == width


SPECIFY_V = """\
`timescale 1ns/1ps
module buf_d(input a, output y);
    assign y = a;
    specify
        (a => y) = 3;
    endspecify
endmodule
module top;
    reg a = 0;
    wire y;
    buf_d u(.a(a), .y(y));
endmodule
"""


@pytest.mark.parametrize("specify", [False, True])
def test_annotate_specify(tmp_path: Path, specify: bool) -> None:
    path = tmp_path / "specify.v"
    path.write_text(SPECIFY_V)
    dgn = vg.DesignBuilder(str(path)).elaborate(top_level_module="top")
    if specify:
        dgn.annotate_specify()
        with pytest.raises(ValueError, match="already been annotated"):
            dgn.annotate_specify()
    a, y = dgn.signals.resolve("a", options="rw"), dgn.signals.resolve("y")
    state, dgn = dgn.lower().to_bytecode()

    dgn.run_for(state, 1_000)
    dgn.signals.set(state, a, 1)
    dgn.run_for(state, 1_000)
    # The path delay of 3 ns holds y back only when the specify block is annotated.
    assert int(dgn.signals.get(state, y)) == (0 if specify else 1)
    dgn.run_for(state, 3_000)
    assert int(dgn.signals.get(state, y)) == 1
