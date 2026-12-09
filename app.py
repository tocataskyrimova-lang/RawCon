"""RawCon entrypoint: GUI wizard by default, `cli` as first argument.

Usage:
    python app.py            # 3-step wizard (PySide6)
    python app.py cli ...    # stage commands, JSON output
"""

from __future__ import annotations

import sys
from pathlib import Path

_SRC = Path(__file__).resolve().parent / "src"
if _SRC.exists() and str(_SRC) not in sys.path:
    sys.path.insert(0, str(_SRC))


def main(argv: list[str] | None = None) -> int:
    argv = list(sys.argv[1:] if argv is None else argv)
    if argv and argv[0] == "cli":
        from rawcon.cli import main as cli_main

        return cli_main(argv[1:])
    from rawcon.ui.wizard import run_wizard

    return run_wizard()


if __name__ == "__main__":
    raise SystemExit(main())
