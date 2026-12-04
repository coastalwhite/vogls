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
        name: dgn.signals.resolve(name, options="rw")
        for name in ("nrst", "Din", "Key", "cnt")
    }
    # `test_values` checks that a read-only handle cannot be written.
    signals["Dout"] = dgn.signals.resolve("Dout")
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
    # A two-valued signal takes x and z bits as 0.
    dgn.signals.set(state, s["cnt"], "8'b1x0z_1111")
    assert int(dgn.signals.get(state, s["cnt"])) == 0b1000_1111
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


def _hd(time: list[int], dist: list[int]) -> vg.HammingDistance:
    return vg.HammingDistance(
        time=vg.Array(np.asarray(time, dtype=np.uint64)),
        dist=vg.Array(np.asarray(dist, dtype=np.uint64)),
    )


def test_window_sum() -> None:
    hd = _hd([0, 1, 2, 5, 7, 9, 12], [1, 2, 4, 8, 16, 32, 64])
    assert np.asarray(hd.window_sum(width=5, end=15)).tolist() == [7, 56, 64]
    # Windows start at `start`, and the last one is cut off at `end`.
    assert np.asarray(hd.window_sum(width=5, start=2, end=10)).tolist() == [12, 48]
    assert np.asarray(hd.window_sum(width=5, start=2, end=9)).tolist() == [12, 16]
    assert len(hd.window_sum(width=5, start=3, end=3)) == 0


def test_window_sum_misuse() -> None:
    hd = _hd([0, 1], [1, 2])
    with pytest.raises(ValueError, match="positive"):
        hd.window_sum(width=0, end=4)
    with pytest.raises(ValueError, match="after end"):
        hd.window_sum(width=1, start=5, end=4)
    with pytest.raises(ValueError, match="sorted"):
        _hd([1, 0], [1, 2]).window_sum(width=1, end=4)


def test_window_sum_of_a_trace(sim) -> None:
    dgn, state, s, t = sim
    dgn.start_trace(state, t)
    start = state.time
    dgn.run_for(state, 4 * CYCLE)
    hd = dgn.extract_trace(state, t)

    end = start + 4 * CYCLE
    per_cycle = np.asarray(hd.window_sum(width=CYCLE, start=start, end=end))
    assert len(per_cycle) == 4
    # The windows are half-open, so a timestep at `end` falls outside them.
    time, dist = np.asarray(hd.time), np.asarray(hd.dist)
    assert per_cycle.sum() == dist[time < end].sum()


def test_hamming_distance_construction() -> None:
    hd = _hd([0, 1], [1, 2])
    time, dist = hd
    assert np.asarray(time).tolist() == [0, 1]
    assert np.asarray(dist).tolist() == [1, 2]
    with pytest.raises(ValueError, match="same length"):
        _hd([0, 1], [1])
    with pytest.raises(ValueError, match="uint64"):
        vg.HammingDistance(time=vg.Array([0.0]), dist=vg.Array([1.0]))


@pytest.mark.parametrize("mode", ["two_value", "four_value"])
@pytest.mark.parametrize("width", [8, 33, 64, 80, 96, 100, 128, 140])
def test_hamming_distance_of_top_bit(tmp_path: Path, mode: str, width: int) -> None:
    # A wide four-valued signal keeps each plane in its own words, so the last word of the value
    # plane lies past twice the width in bits for some widths.
    path = tmp_path / "wide.v"
    path.write_text(f"module top; reg [{width - 1}:0] w = 0; endmodule\n")
    dgn = vg.DesignBuilder(str(path)).elaborate(mode=mode)
    w = dgn.signals.resolve("w", options="w")
    t = dgn.trace_hamming_distance()
    state, dgn = dgn.lower().to_bytecode()

    dgn.run_for(state, 1)
    dgn.start_trace(state, t)
    for k in range(10):
        dgn.signals.set(state, w, (k % 2 == 0) << (width - 1))
        dgn.run_for(state, 10)
    dist = np.asarray(dgn.extract_trace(state, t).dist)
    assert dist.tolist() == [0] + [1] * 10


WIDE_NET_SLICES_V = """\
module top;
    reg  [127:0] x = 0;
    wire [255:0] n;
    assign n[255:128] = x;
    assign n[127:0] = 128'h0;

    wire [127:0] hi = n[255:128];
    wire [95:0] mid = n[223:128];
    wire [127:0] off = n[159:32];
endmodule
"""


@pytest.mark.parametrize("backend", ["to_bytecode", "to_cranelift"])
@pytest.mark.parametrize("drive_opt", [True, False])
def test_wide_net_slice_readers_wake(backend: str, drive_opt: bool) -> None:
    # A reader of a slice of a wide net must wake on a change in any word of that slice, also when
    # the slice starts at a word boundary or exactly one full word follows its first word.
    builder = vg.DesignBuilder()
    builder.add_source_str(WIDE_NET_SLICES_V)
    dgn = builder.elaborate()
    x = dgn.signals.resolve("x", options="w")
    hi, mid, off = (dgn.signals.resolve(name) for name in ("hi", "mid", "off"))
    state, dgn = getattr(dgn.lower(drive_opt=drive_opt), backend)()

    dgn.run_for(state, 1)
    # Only the second word of `hi` and the last word of `mid`.
    dgn.signals.set(state, x, 0xDEADBEEF << 64)
    dgn.run_for(state, 1)
    assert int(dgn.signals.get(state, hi)) == 0xDEADBEEF << 64
    assert int(dgn.signals.get(state, mid)) == 0xDEADBEEF << 64
    # Only the first word of `hi` and the last word of `off`.
    dgn.signals.set(state, x, (0xDEADBEEF << 64) | 0xCAFEF00D)
    dgn.run_for(state, 1)
    assert int(dgn.signals.get(state, hi)) == (0xDEADBEEF << 64) | 0xCAFEF00D
    assert int(dgn.signals.get(state, off)) == 0xCAFEF00D << 96
