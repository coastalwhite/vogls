import contextlib
import io
from pathlib import Path

import pytest

import vogls as vg

DESIGN_V = """\
`timescale 1ns/1ns
module top;
    initial $display("hello");
    initial #10 $display("later");
endmodule
"""


def compile(backend: str, source: str = DESIGN_V, **kwargs):
    lowered = vg.DesignBuilder(**kwargs).add_source_str(source).elaborate().lower()
    return getattr(lowered, f"to_{backend}")()


@pytest.fixture(params=["bytecode", "cranelift"])
def backend(request) -> str:
    return request.param


@pytest.fixture(autouse=True)
def reset_global_world():
    yield
    vg.set_world(None)


def test_default_writes_to_sys_stdout(backend, capsys):
    state, dgn = compile(backend)
    dgn.run_until(state, 5)
    # The output arrives while running, not only when the run ends.
    assert capsys.readouterr().out == "hello\n"
    dgn.run_until(state, 20)
    assert capsys.readouterr().out == "later\n"


def test_default_follows_redirected_stdout(backend):
    state, dgn = compile(backend)
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        dgn.run_until(state, 20)
    assert out.getvalue() == "hello\nlater\n"


def test_quiet_writes_nothing(backend, capfd):
    state, dgn = compile(backend)
    dgn.run_until(state, 20, world=vg.World.quiet())
    assert capfd.readouterr() == ("", "")


def test_inherit_bypasses_python(backend, capfd):
    state, dgn = compile(backend)
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        dgn.run_until(state, 20, world=vg.World(stdout="inherit"))
    assert out.getvalue() == ""
    assert capfd.readouterr().out == "hello\nlater\n"


def test_capture(backend, capfd):
    state, dgn = compile(backend)
    world = vg.World.capture()
    dgn.run_until(state, 5, world=world)
    assert world.stdout == b"hello\n"
    assert world.take_stdout() == b"hello\n"
    assert world.stdout == b""
    dgn.run_until(state, 20, world=world)
    assert world.take_stdout() == b"later\n"
    assert world.stderr == b""
    assert capfd.readouterr() == ("", "")


def test_uncaptured_streams_read_as_none():
    world = vg.World(stdout="capture")
    assert world.stdout == b""
    assert world.stderr is None
    assert world.take_stderr() is None
    assert vg.World().stdout is None


@pytest.mark.parametrize(
    ("sink", "expected"),
    [(io.StringIO, "hello\nlater\n"), (io.BytesIO, b"hello\nlater\n")],
)
def test_write_to_an_object(backend, sink, expected):
    state, dgn = compile(backend)
    out = sink()
    dgn.run_until(state, 20, world=vg.World(stdout=out))
    assert out.getvalue() == expected


def test_errors_in_the_sink_end_the_run(backend):
    class Broken:
        def write(self, data):
            raise OSError("broken sink")

    state, dgn = compile(backend)
    with pytest.raises(Exception, match="broken sink"):
        dgn.run_until(state, 20, world=vg.World(stdout=Broken(), stderr="discard"))


def test_with_block(backend):
    state, dgn = compile(backend)
    outer, inner = vg.World.capture(), vg.World.capture()
    with outer:
        assert vg.get_world() is outer
        dgn.run_until(state, 5)
        with inner:
            assert vg.get_world() is inner
            dgn.run_until(state, 20)
        assert vg.get_world() is outer
    assert outer.stdout == b"hello\n"
    assert inner.stdout == b"later\n"


def test_resolution_order(backend):
    state, dgn = compile(backend)
    explicit, scoped, process = vg.World.capture(), vg.World.capture(), vg.World.capture()

    vg.set_world(process)
    assert vg.get_world() is process
    with scoped:
        dgn.run_until(state, 5, world=explicit)
        dgn.run_until(state, 20)
    assert (explicit.stdout, scoped.stdout, process.stdout) == (b"hello\n", b"later\n", b"")

    vg.set_world(None)
    assert vg.get_world() is not process


def test_set_world_reaches_other_threads():
    import threading

    world = vg.World.quiet()
    vg.set_world(world)
    seen = []
    thread = threading.Thread(target=lambda: seen.append(vg.get_world()))
    thread.start()
    thread.join()
    assert seen == [world]


def test_builder_resolves_relative_paths_against_cwd(tmp_path: Path):
    (tmp_path / "design.v").write_text('`include "defs.vh"\n' + DESIGN_V)
    (tmp_path / "defs.vh").write_text("`define UNUSED 1\n")
    world = vg.World.capture(cwd=tmp_path)
    assert world.cwd == tmp_path

    builder = vg.DesignBuilder("design.v", world=world)
    state, dgn = builder.elaborate().lower().to_bytecode()
    dgn.run_until(state, 20, world=world)
    assert world.stdout == b"hello\nlater\n"

    with pytest.raises(ValueError):
        vg.DesignBuilder().add_source("design.v", world=vg.World.quiet())
    with world:
        vg.DesignBuilder().add_source("design.v")


def test_invalid_sinks():
    with pytest.raises(ValueError, match="unknown stdout mode"):
        vg.World(stdout="loud")
    with pytest.raises(TypeError, match="`write` method"):
        vg.World(stderr=42)


def test_repr():
    assert repr(vg.World.quiet()) == "World(stdout='discard', stderr='discard')"
    assert repr(vg.World(stdout="capture")) == "World(stdout='capture', stderr='python')"
    assert repr(vg.World.quiet(cwd="/x")) == "World(stdout='discard', stderr='discard', cwd='/x')"
