"""Portable runtime path resolution, instance locking, and clean WAL shutdown.

Rebuilt from photon/core/portable.py. Behaviour preserved: in a frozen
(PyInstaller) build the archive root is the executable directory (or its
parent when the exe lives in a ``runtime/`` contents directory); the
environment override only applies to unfrozen runs.
"""

from __future__ import annotations

import os
import sys
from pathlib import Path
from typing import Optional

try:  # Windows primary target (original used msvcrt directly)
    import msvcrt
except ImportError:  # pragma: no cover - non-Windows fallback
    msvcrt = None  # type: ignore[assignment]


def is_frozen() -> bool:
    return bool(getattr(sys, "frozen", False))


def resolve_archive_root(explicit_root: Optional[Path] = None) -> Path:
    """Resolve portable archive root relative to EXE (frozen) or explicit path."""
    if explicit_root is not None:
        return Path(explicit_root).resolve()
    if is_frozen():
        exe_dir = Path(sys.executable).resolve().parent
        if exe_dir.name.lower() == "runtime":
            return exe_dir.parent
        return exe_dir
    env_root = os.environ.get("RAWCON_ARCHIVE_ROOT") or os.environ.get("PHOTON_ARCHIVE_ROOT")
    if env_root:
        return Path(env_root).resolve()
    return Path(r"C:\RawCon\archive_test").resolve()


def resolve_config_dir(archive_root: Path) -> Path:
    cfg = Path(archive_root) / "config"
    cfg.mkdir(parents=True, exist_ok=True)
    return cfg


class ArchiveLock:
    """Exclusive OS-level file lock preventing concurrent archive mutations."""

    def __init__(self, archive_root: Path):
        self.lock_path = Path(archive_root) / ".photon" / "archive.lock"
        self._fh = None

    def acquire(self) -> None:
        self.lock_path.parent.mkdir(parents=True, exist_ok=True)
        self._fh = open(self.lock_path, "a+b")
        try:
            if msvcrt is not None:
                self._fh.seek(0)
                msvcrt.locking(self._fh.fileno(), msvcrt.LK_NBLCK, 1)
            else:  # pragma: no cover - POSIX fallback
                import fcntl

                fcntl.flock(self._fh.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            try:
                pid_hint = self.lock_path.read_bytes()[:64]
            except OSError:
                pid_hint = b""
            self._fh.close()
            self._fh = None
            raise RuntimeError(
                "Archive is already locked by another RawCon instance ("
                + pid_hint.decode("ascii", "ignore").strip()
                + ")"
            )
        self._fh.seek(0)
        self._fh.truncate()
        self._fh.write(f"PID={os.getpid()}".encode("ascii"))
        self._fh.flush()

    def release(self) -> None:
        if self._fh is None:
            return
        try:
            if msvcrt is not None:
                self._fh.seek(0)
                msvcrt.locking(self._fh.fileno(), msvcrt.LK_UNLCK, 1)
            else:  # pragma: no cover
                import fcntl

                fcntl.flock(self._fh.fileno(), fcntl.LOCK_UN)
        except OSError:
            pass
        finally:
            self._fh.close()
            self._fh = None

    def __enter__(self) -> "ArchiveLock":
        self.acquire()
        return self

    def __exit__(self, exc_type, exc_val, exc_tb) -> None:
        self.release()
