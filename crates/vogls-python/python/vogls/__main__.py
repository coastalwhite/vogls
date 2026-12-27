import os
import signal
import sys
from pathlib import Path

import vogls.vogls

def main() -> None:
    if os.environ.get("VOGLS_LAUNCHER"):
        # Runs the command-line interface outside of a Python interpreter, for VPI applications.
        LAUNCHER = Path(__file__).parent / "vogls-launcher"

        libpython = os.environ.get("LIBPYTHON_LOC")
        if libpython is None:
            try:
                import find_libpython
            except ImportError:
                raise SystemExit(
                    "ERROR: VOGLS_LAUNCHER needs the find_libpython package, which "
                    "`pip install vogls[cocotb]` installs, or the path of libpython in LIBPYTHON_LOC"
                ) from None
            libpython = find_libpython.find_libpython()
        if libpython is None:
            raise SystemExit(
                "ERROR: libpython not found! Set LIBPYTHON_LOC to its path."
            )

        # The libraries that the launcher loads.
        os.environ["VOGLS_LIBPYTHON"] = libpython
        os.environ["VOGLS_EXTENSION"] = vogls.vogls.__file__
        os.execv(LAUNCHER, [str(LAUNCHER), *sys.argv[1:]])

    # The simulation does not return to the interpreter, which would handle Ctrl-C.
    signal.signal(signal.SIGINT, signal.SIG_DFL)
    sys.exit(vogls.vogls._main(sys.argv))


if __name__ == "__main__":
    main()
