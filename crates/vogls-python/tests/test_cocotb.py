"""Runs the cocotb tests in `cocotb_dut` through the runner of `vogls.cocotb`."""

import subprocess
import sys
from pathlib import Path

import pytest

pytest.importorskip("cocotb_tools")
import cocotb_tools.config  # noqa: E402
import find_libpython  # noqa: E402
from cocotb_tools.runner import get_runner  # noqa: E402

from vogls.cocotb import Vogls  # noqa: E402

# cocotb 2.2 replaced `GPI_USERS` with `COCOTB_BOOTSTRAP` and `GPI_IMPL`.
COCOTB_2_2 = hasattr(cocotb_tools.config, "gpi_impl")

HERE = Path(__file__).parent / "cocotb_dut"


@pytest.mark.parametrize("cranelift", [False, True], ids=["bytecode", "cranelift"])
@pytest.mark.parametrize("four_value", [False, True], ids=["two_value", "four_value"])
def test_dut(tmp_path: Path, four_value: bool, cranelift: bool) -> None:
    runner = Vogls(four_value=four_value, cranelift=cranelift)
    runner.build(sources=[HERE / "dut.v"], hdl_toplevel="dut", build_dir=tmp_path)
    runner.test(
        hdl_toplevel="dut",
        test_module="cocotb_dut.dut",
        build_dir=tmp_path,
        plusargs=["+four_value"] if four_value else [],
    )


def test_get_runner_and_writable(tmp_path: Path) -> None:
    runner = get_runner("vogls")
    assert isinstance(runner, Vogls)
    runner.build(sources=[HERE / "dut.v"], hdl_toplevel="dut", build_dir=tmp_path)
    runner.test(
        hdl_toplevel="dut",
        test_module="cocotb_dut.writable",
        build_dir=tmp_path,
        test_args=["--vpi-writable", "dut.u_counter.*"],
        waves=True,
    )
    assert (tmp_path / "dut.vcd").exists()


def test_failing_tests_fail(tmp_path: Path) -> None:
    runner = get_runner("vogls")
    runner.build(sources=[HERE / "dut.v"], hdl_toplevel="dut", build_dir=tmp_path)
    # Without `--vpi-writable`, the internal signal cannot be written.
    with pytest.raises(SystemExit):
        runner.test(hdl_toplevel="dut", test_module="cocotb_dut.writable", build_dir=tmp_path)


@pytest.mark.skipif(not COCOTB_2_2, reason="cocotb 2.1 has no `wave_file`")
def test_wave_file(tmp_path: Path) -> None:
    runner = Vogls()
    runner.build(sources=[HERE / "dut.v"], hdl_toplevel="dut", build_dir=tmp_path)

    def test(wave_file: str) -> None:
        runner.test(
            hdl_toplevel="dut",
            test_module="cocotb_dut.dut",
            build_dir=tmp_path,
            plusargs=["+four_value"],
            waves=True,
            wave_file=wave_file,
        )

    test("other.vcd")
    assert (tmp_path / "other.vcd").exists()
    assert not (tmp_path / "dut.vcd").exists()
    with pytest.raises(ValueError, match="only writes .vcd"):
        test("other.fst")


@pytest.mark.skipif(COCOTB_2_2, reason="cocotb 2.2 has no `GPI_USERS`")
def test_gpi_users_can_start_with_another_library(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    users = [
        cocotb_tools.config.lib_entry("vpi", "icarus"),
        find_libpython.find_libpython(),
        cocotb_tools.config.pygpi_entry_point(),
    ]
    monkeypatch.setenv("GPI_USERS", ";".join(map(str, users)))
    runner = Vogls()
    runner.build(sources=[HERE / "dut.v"], hdl_toplevel="dut", build_dir=tmp_path)
    runner.test(
        hdl_toplevel="dut",
        test_module="cocotb_dut.dut",
        build_dir=tmp_path,
        plusargs=["+four_value"],
    )


def test_command_line_starts_the_launcher(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("VOGLS_LAUNCHER", "1")
    args = ["--vpi", "/missing.so", "-m", "dut", str(HERE / "dut.v")]
    result = subprocess.run([sys.executable, "-m", "vogls", *args], capture_output=True, text=True)
    assert result.returncode == 1
    # The error of the simulator itself, so the launcher found libpython and the extension.
    assert "failed to load VPI library" in result.stderr


def test_build_reports_elaboration_errors(tmp_path: Path) -> None:
    broken = tmp_path / "broken.v"
    broken.write_text("module dut; wire a = b +; endmodule\n")
    runner = Vogls()
    with pytest.raises(Exception):
        runner.build(sources=[broken], hdl_toplevel="dut", build_dir=tmp_path)


def test_defines(tmp_path: Path) -> None:
    # This only elaborates if both macros have the right value.
    source = tmp_path / "defines.v"
    source.write_text(
        "module dut;\n"
        "`ifdef FLAG\n"
        "  generate if (`WIDTH != 4) missing u_missing(); endgenerate\n"
        "`else\n"
        "  missing u_missing();\n"
        "`endif\n"
        "endmodule\n"
    )

    def build(defines: dict[str, object]) -> None:
        Vogls().build(
            sources=[source],
            hdl_toplevel="dut",
            build_dir=tmp_path,
            always=True,
            defines=defines,
        )

    build({"FLAG": None, "WIDTH": 4})
    build({"FLAG": "", "WIDTH": "2 + 2"})
    for defines in [{"WIDTH": 4}, {"FLAG": None, "WIDTH": 5}]:
        with pytest.raises(Exception):
            build(defines)


def test_unsupported_options_are_rejected(tmp_path: Path) -> None:
    runner = Vogls()
    with pytest.raises(NotImplementedError, match="parameters"):
        runner.build(
            sources=[HERE / "dut.v"],
            hdl_toplevel="dut",
            build_dir=tmp_path,
            parameters={"WIDTH": 4},
        )
