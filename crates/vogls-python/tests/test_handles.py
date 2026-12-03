"""Signal handles on signals that the drive graph aliases, inverts or proxies.

The handles must keep reading and writing the right signal after the drivers are resolved.
"""

from pathlib import Path

import pytest

import vogls as vg

BACKENDS = ["to_bytecode", "to_cranelift"]


def _lower(
    tmp_path: Path,
    source: str,
    handles: list[tuple[str, str]],
    backend: str,
    mode: str = "two_value",
):
    """Lowers `source` with the handles `(name, options)`, resolved in order."""
    path = tmp_path / "design.v"
    path.write_text(source)
    dgn = vg.DesignBuilder(str(path)).elaborate(mode=mode)
    resolved = [dgn.signals.resolve(name, options=options) for name, options in handles]
    state, dgn = getattr(dgn.lower(), backend)()
    return dgn, state, resolved


@pytest.mark.parametrize("backend", BACKENDS)
def test_write_through_drive_proxy(tmp_path: Path, backend: str) -> None:
    # An external write of a `tran` member goes to its drive proxy and reaches the other side.
    dgn, state, [a, b] = _lower(
        tmp_path,
        """\
module top;
    wire a, b;
    tran t (a, b);
endmodule
""",
        [("a", "rw"), ("b", "r")],
        backend,
        mode="four_value",
    )
    dgn.signals.set(state, a, 1)
    dgn.run_for(state, 1)
    assert dgn.signals.get(state, a) == vg.Bits.from_binary(1, "1")
    assert dgn.signals.get(state, b) == vg.Bits.from_binary(1, "1")


@pytest.mark.parametrize("backend", BACKENDS)
def test_probe_aliased_net(tmp_path: Path, backend: str) -> None:
    # `w` is aliased to `r`, so its handle reads `r`.
    dgn, state, [w] = _lower(
        tmp_path,
        """\
module top;
    reg r;
    wire w;
    assign w = r;
    initial begin
        r = 1;
        #2 r = 0;
    end
endmodule
""",
        [("w", "r")],
        backend,
    )
    dgn.run_for(state, 1)
    assert int(dgn.signals.get(state, w)) == 1
    dgn.run_for(state, 2)
    assert int(dgn.signals.get(state, w)) == 0


@pytest.mark.parametrize("backend", BACKENDS)
def test_unconnected_variable(tmp_path: Path, backend: str) -> None:
    # A variable without a node in the drive graph.
    dgn, state, [r] = _lower(
        tmp_path,
        """\
module top;
    reg [3:0] r;
    initial r = 4'd3;
endmodule
""",
        [("r", "rw")],
        backend,
    )
    dgn.run_for(state, 1)
    assert int(dgn.signals.get(state, r)) == 3
    dgn.signals.set(state, r, 9)
    dgn.run_for(state, 1)
    assert int(dgn.signals.get(state, r)) == 9


CONNECTED_VARIABLE_V = """\
module child (output reg [1:0] o);
    initial o = 2'b01;
endmodule

module top;
    wire [1:0] w;
    child c (w);
    always @(w) $display(w);
endmodule
"""


@pytest.mark.parametrize("backend", BACKENDS)
@pytest.mark.parametrize("options", ["r", "rw"])
def test_connected_variable(tmp_path: Path, backend: str, options: str) -> None:
    # The `output reg` of a child has a node in the drive graph, and `w` is aliased to it.
    dgn, state, [o, w] = _lower(
        tmp_path, CONNECTED_VARIABLE_V, [("c.o", options), ("w", "r")], backend
    )
    dgn.run_for(state, 1)
    assert int(dgn.signals.get(state, o)) == 0b01
    assert int(dgn.signals.get(state, w)) == 0b01
    if options == "rw":
        dgn.signals.set(state, o, 0b10)
        dgn.run_for(state, 1)
        assert int(dgn.signals.get(state, o)) == 0b10
        assert int(dgn.signals.get(state, w)) == 0b10


@pytest.mark.parametrize("backend", BACKENDS)
@pytest.mark.parametrize("order", [["w", "r"], ["r", "w"]])
def test_handles_accumulate(tmp_path: Path, backend: str, order: list[str]) -> None:
    # A write and a read handle on the same signal, resolved in either order.
    dgn, state, handles = _lower(
        tmp_path,
        """\
module top;
    wire w;
endmodule
""",
        [("w", options) for options in order],
        backend,
    )
    write, read = handles if order == ["w", "r"] else handles[::-1]
    dgn.signals.set(state, write, 1)
    dgn.run_for(state, 1)
    assert int(dgn.signals.get(state, read)) == 1
