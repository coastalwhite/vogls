"""A [cocotb](https://www.cocotb.org) runner for Vogls.

Importing this module registers the runner with cocotb, so that `get_runner("vogls")` returns
it:

```python
import vogls.cocotb  # noqa: F401
from cocotb_tools.runner import get_runner

runner = get_runner("vogls")
runner.build(sources=["dut.v"], hdl_toplevel="dut")
runner.test(hdl_toplevel="dut", test_module="test_dut")
```

This needs cocotb, which `pip install vogls[cocotb]` installs. The simulation runs in a process of its
own, which loads the simulator of this package and cocotb's VPI library.

Simulator-specific usage:

- `Vogls(four_value=..., cranelift=...)` selects four-valued logic (the default, as other
  simulators) and the Cranelift backend (off by default). `get_runner("vogls")` uses the
  defaults.
- `build` only checks that the design parses and elaborates; the design is compiled again when a
  test runs.
- Internal signals are read-only. Make them writable with the `--vpi-writable GLOB` option of
  `vogls` in `test_args`, e.g. `test_args=["--vpi-writable", "dut.u_core.*"]`. Ports of the
  top-level module are always writable.
- `waves=True` writes a VCD file, `<hdl_toplevel>.vcd`, into the test directory. With cocotb 2.2,
  `wave_file` changes its path, which has to end in `.vcd`.
- Defines without a value (`defines={"NAME": None}`) are supported, `parameters` and `timescale`
  are not.
"""

from __future__ import annotations

import json
import sys
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import ClassVar

import cocotb_tools.config
import cocotb_tools.runner
from cocotb_tools.runner import PathLike, Runner, Verilog

__all__ = ["Vogls"]

# The cocotb library that implements the standard VPI callback semantics, which Vogls follows.
_COCOTB_VPI_LIBRARY = "icarus"


class Vogls(Runner):
    """Implementation of `cocotb_tools.runner.Runner` for Vogls."""

    supported_gpi_interfaces: ClassVar[dict[str, list[str]]] = {"verilog": ["vpi"]}

    def __init__(self, four_value: bool = True, cranelift: bool = False) -> None:
        self.four_value = four_value
        self.cranelift = cranelift
        super().__init__()

    def _simulator_in_path(self) -> None:
        pass  # The simulator is part of this package.

    def _get_include_options(self, includes: Sequence[PathLike]) -> list[str]:
        return [f"-I{include}" for include in includes]

    def _get_define_options(self, defines: Mapping[str, object]) -> list[str]:
        options = []
        for name, value in defines.items():
            if value not in (None, ""):
                raise ValueError(
                    f"Vogls only supports defines without a value: {name}={value!r}"
                )
            options += ["-D", name]
        return options

    def _get_parameter_options(self, parameters: Mapping[str, object]) -> list[str]:
        if parameters:
            raise NotImplementedError("Vogls does not support overriding parameters yet")
        return []

    def _use_external_viewer(self) -> bool:
        return True

    def _waves_file(self) -> Path:
        # cocotb 2.1 has no `wave_file` argument.
        wave_file: Path | None = getattr(self, "_wave_file", None)
        if wave_file is None:
            return Path(f"{self.sim_hdl_toplevel}.vcd")
        if wave_file.suffix.lower() != ".vcd":
            raise ValueError(f"Vogls only writes .vcd wave files, not {str(wave_file)!r}")
        return wave_file

    @property
    def _design_file(self) -> Path:
        """The arguments that describe the design, as `build` saves them for `test`."""
        return self.build_dir / "vogls_design.json"

    def _build_command(self) -> list[list[str]]:
        if self.hdl_toplevel is None:
            raise ValueError("hdl_toplevel argument is required for all Vogls builds")
        if self.timescale is not None:
            raise NotImplementedError("Vogls does not support the timescale argument")

        sources = self._sources + self._verilog_sources
        for source in sources:
            if source.tag is not Verilog:
                raise ValueError(
                    f"{type(self).__qualname__} only supports Verilog. "
                    f"{str(source.value)!r} cannot be compiled."
                )
        for arg in self._build_args:
            if arg.tag not in (Verilog, None):
                raise ValueError(
                    f"{type(self).__qualname__} only supports Verilog. "
                    f"build_args {arg.value!r} cannot be applied."
                )

        design = (
            ["-m", self.hdl_toplevel]
            + (["-F"] if self.four_value else [])
            + (["-C"] if self.cranelift else [])
            + self._get_define_options(self.defines)
            + self._get_include_options(self.includes)
            + self._get_parameter_options(self.parameters)
            + [str(arg.value) for arg in self._build_args]
            + [str(source.value) for source in sources]
        )
        self._design_file.write_text(json.dumps(design))

        # There is nothing to compile ahead of time: check that the design elaborates.
        return [[sys.executable, "-m", "vogls", "--no-run", *design]]

    def _set_env_test(self) -> None:
        super()._set_env_test()
        # Since cocotb 2.2, `--vpi` loads cocotb's bootstrap library, which loads the VPI library that
        # this selects.
        if hasattr(cocotb_tools.config, "gpi_impl"):
            self.env["GPI_IMPL"] = cocotb_tools.config.gpi_impl(_COCOTB_VPI_LIBRARY, "vpi")
        self.env["VOGLS_LAUNCHER"] = "1"

    def _test_command(self) -> list[list[str]]:
        if self.pre_cmd is not None:
            raise RuntimeError("pre_cmd is not implemented for Vogls.")
        if self.timescale is not None:
            raise NotImplementedError("Vogls does not support the timescale argument")
        if self.parameters:
            raise NotImplementedError("Vogls does not support overriding parameters yet")
        try:
            design = json.loads(self._design_file.read_text())
        except FileNotFoundError:
            raise RuntimeError(
                f"{self._design_file} not found: run build() with this build_dir first"
            ) from None

        waves = ["--vcd", str(self._waves_file())] if self.waves else []
        library = cocotb_tools.config.lib_entry("vpi", _COCOTB_VPI_LIBRARY)
        return [
            [
                *self._get_sim_cmd_prefix(),
                sys.executable,
                "-m",
                "vogls",
                "--vpi",
                library,
                "--opt-rounds",
                "2",
                *waves,
                *self.test_args,
                *design,
                *self.plusargs,
                *self._get_sim_cmd_suffix(),
            ]
        ]


cocotb_tools.runner.SUPPORTED_RUNNERS.setdefault("vogls", Vogls)
