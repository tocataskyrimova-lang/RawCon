"""Human-readable Archive Directory Tree & session.json writer.

Rebuilt from photon/core/archive_tree.py, plus the Stage-2 organized-tree
helper (``organized_session_rel_dir``) which mirrors the DB relative_dir
layout without the ``PHOTO/`` prefix.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Optional

from .database import ArchiveDatabase


def organized_session_rel_dir(capture_time: Optional[str], session_id: str) -> str:
    """Stage-2 layout: ``YYYY/MM/YYYY-MM-DD_<SHOOT>`` or ``UNKNOWN_DATE/<SHOOT>``."""
    if not capture_time:
        return f"UNKNOWN_DATE/{session_id}"
    day = str(capture_time)[:10]
    return f"{day[:4]}/{day[5:7]}/{day}_{session_id}"


class ArchiveTree:
    """Manages deterministic derivative paths: YYYY/MM/YYYY-MM-DD_<SHOOT>/YYYYMMDD_<short>_NNNNNN.ext"""

    def __init__(self, archive_root: Path, db: ArchiveDatabase):
        self.archive_root = Path(archive_root)
        self.db = db

    def build_derivative_rel_path(
        self,
        session_rel_dir: str,
        short_id: str,
        capture_time: str | None,
        frame_seq: int,
        ext: str,
    ) -> str:
        date_compact = capture_time[:10].replace("-", "") if capture_time else "00000000"
        base_name = f"{date_compact}_{short_id}_{frame_seq:06d}.{ext.lstrip('.')}"
        rel = Path(session_rel_dir) / base_name
        candidate = self.archive_root / rel
        if candidate.exists():
            suffix = 1
            while True:
                alt_name = f"{date_compact}_{short_id}_{frame_seq:06d}_{suffix}.{ext.lstrip('.')}"
                alt_rel = Path(session_rel_dir) / alt_name
                if not (self.archive_root / alt_rel).exists():
                    return alt_rel.as_posix()
                suffix += 1
        return rel.as_posix()

    def write_session_manifest(self, session_id: str) -> Optional[Path]:
        with self.db.transaction() as conn:
            s = conn.execute(
                "SELECT * FROM sessions WHERE session_id = ?", (session_id,)
            ).fetchone()
            if s is None:
                return None
            photos = conn.execute(
                """
                SELECT p.photo_id, p.sha256, p.capture_time, p.camera_model, p.iso, p.frame_seq,
                       d.relative_path AS derivative_path, d.format, d.file_size AS derivative_size
                FROM photos p
                LEFT JOIN derivatives d ON d.photo_id = p.photo_id
                WHERE p.session_id = ?
                ORDER BY p.frame_seq
                """,
                (session_id,),
            ).fetchall()
        payload = {
            "session_id": s["session_id"],
            "short_id": s["short_id"],
            "session_fingerprint": s["session_fingerprint"],
            "current_boundary_fingerprint": s["current_boundary_fingerprint"],
            "started_at": s["started_at"],
            "ended_at": s["ended_at"],
            "photo_count": s["photo_count"],
            "frames": [dict(r) for r in photos],
        }
        s_dir = self.archive_root / s["relative_dir"]
        s_dir.mkdir(parents=True, exist_ok=True)
        out_path = s_dir / "session.json"
        out_path.write_text(
            json.dumps(payload, indent=2, ensure_ascii=False), encoding="utf-8"
        )
        return out_path
