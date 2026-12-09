"""Photo Identity Engine based on full-file SHA-256 with cancellable hashing.

Rebuilt from photon/core/identity.py (algorithms and ID formats preserved).
"""

from __future__ import annotations

import hashlib
import threading
from pathlib import Path
from typing import Optional

from .database import ArchiveDatabase


class ScanCancelledError(Exception):
    """Raised when hashing is cancelled by user stop signal."""


def compute_sha256(path: Path, chunk_size: int = 4194304) -> str:
    h = hashlib.sha256()
    with Path(path).open("rb") as f:
        for chunk in iter(lambda: f.read(chunk_size), b""):
            h.update(chunk)
    return h.hexdigest()


def compute_sha256_cancellable(
    path: Path,
    stop_event: Optional[threading.Event] = None,
    pause_event: Optional[threading.Event] = None,
    chunk_size: int = 4194304,
) -> str:
    h = hashlib.sha256()
    with Path(path).open("rb") as f:
        while True:
            if stop_event is not None and stop_event.is_set():
                raise ScanCancelledError("Hashing cancelled")
            if pause_event is not None:
                pause_event.wait()
            chunk = f.read(chunk_size)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def make_photo_id(sha256_hex: str) -> str:
    return "PHO_" + sha256_hex[:16].upper()


def make_frame_id(seed: str) -> str:
    return "FRM_" + hashlib.sha256(seed.encode("utf-8")).hexdigest()[:16].upper()


def make_asset_id(sha256_hex: str, role: str) -> str:
    payload = f"{sha256_hex}:{role}".encode("utf-8")
    return "AST_" + hashlib.sha256(payload).hexdigest()[:16].upper()


def stat_digest(relative_path: str, file_size: int, mtime_ns: int) -> str:
    """Fast stat identity digest (no file-body reading).

    RawCon pipeline identity is ``(relative_path, size, mtime_ns)`` hashed
    with blake2b — deliberately NOT a content hash: Stage 1-3 must stay fast
    on HDDs. Returns 64 hex chars (same shape as a SHA-256 hexdigest, so it
    fits the legacy ``photos.sha256`` column).
    """
    payload = f"{relative_path}|{file_size}|{mtime_ns}".encode("utf-8")
    return hashlib.blake2b(payload, digest_size=32).hexdigest()


def make_photo_id_from_stat(relative_path: str, file_size: int, mtime_ns: int) -> str:
    return "PHO_" + stat_digest(relative_path, file_size, mtime_ns)[:16].upper()


class PhotoIdentityEngine:
    """Resolves unique Photo ID by SHA-256 and tracks all original locations."""

    def __init__(self, db: ArchiveDatabase):
        self.db = db

    def fast_lookup_location(
        self, volume_id: str, relative_path: str, file_size: int, mtime_ns: int
    ) -> str | None:
        with self.db.transaction() as conn:
            row = conn.execute(
                """
                SELECT photo_id FROM original_locations
                WHERE volume_id = ? AND relative_path = ? AND file_size = ? AND mtime_ns = ?
                """,
                (volume_id, relative_path, file_size, mtime_ns),
            ).fetchone()
        return row["photo_id"] if row else None

    def find_photo_by_sha256(self, sha256_hex: str) -> str | None:
        with self.db.transaction() as conn:
            row = conn.execute(
                "SELECT photo_id FROM photos WHERE sha256 = ?", (sha256_hex,)
            ).fetchone()
        return row["photo_id"] if row else None
