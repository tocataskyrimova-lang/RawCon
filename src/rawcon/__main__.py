"""`python -m rawcon` — same as app.py."""

from __future__ import annotations

import sys
from pathlib import Path

_SRC = Path(__file__).resolve().parent.parent
if str(_SRC) not in sys.path:
    sys.path.insert(0, str(_SRC))

def main(argv=None) -> int:
    argv = list(sys.argv[1:] if argv is None else argv)
    if argv and argv[0] == "cli":
        from .cli import main as cli_main

        return cli_main(argv[1:])
    from .ui.wizard import run_wizard

    return run_wizard()


if __name__ == "__main__":
    raise SystemExit(main())
