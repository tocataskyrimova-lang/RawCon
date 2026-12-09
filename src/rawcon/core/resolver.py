"""OriginalResolver: canonical resolution of volume-relative original paths.

Rebuilt from photon/core/resolver.py. The database only ever stores paths
relative to the physical volume root; this is the single place that turns
them back into absolute paths via the volume's current mount point.
"""

from __future__ import annotations

from pathlib import Path
from typing import Optional

from .database import ArchiveDatabase

BLOCKED_VOLUME_STATUSES = ("OFFLINE", "UNKNOWN", "IDENTITY_CONFLICT")


class OriginalResolver:
    """Resolves original file paths strictly relative to their physical volume root."""

    def __init__(self, db: ArchiveDatabase):
        self.db = db

    @staticmethod
    def to_volume_relative(mount_point: str | Path, full_path: Path) -> str:
        """Convert an absolute path to a POSIX path relative to the volume mount point."""
        mp = Path(mount_point).resolve()
        fp = Path(full_path).resolve()
        try:
            return fp.relative_to(mp).as_posix()
        except ValueError:
            if fp.anchor and mp.anchor and fp.anchor.lower() == mp.anchor.lower():
                return fp.relative_to(Path(fp.anchor)).as_posix()
            raise

    @staticmethod
    def to_scope_prefix(mount_point: str | Path, target_path: Path) -> str:
        """Return volume-relative prefix for scoped VERIFY_RESCAN (empty = whole volume)."""
        mp = Path(mount_point).resolve()
        tp = Path(target_path).resolve()
        try:
            rel = tp.relative_to(mp).as_posix()
        except ValueError:
            return tp.as_posix().rstrip("/")
        return "" if rel == "." else rel.rstrip("/")

    def resolve_location(self, volume_id: str, relative_path: str) -> Optional[Path]:
        with self.db.transaction() as conn:
            v = conn.execute(
                "SELECT mount_point, status FROM volumes WHERE volume_id = ?",
                (volume_id,),
            ).fetchone()
        if v is None or v["status"] in BLOCKED_VOLUME_STATUSES or not v["mount_point"]:
            return None
        return Path(v["mount_point"]) / relative_path

    def resolve_online_for_photo(self, photo_id: str) -> Optional[Path]:
        with self.db.transaction() as conn:
            rows = conn.execute(
                """
                SELECT ol.volume_id, ol.relative_path, v.mount_point, v.status AS vol_status
                FROM original_locations ol
                JOIN volumes v ON v.volume_id = ol.volume_id
                WHERE ol.photo_id = ? AND ol.status = 'ONLINE' AND v.status = 'ONLINE'
                """,
                (photo_id,),
            ).fetchall()
        for r in rows:
            cand = Path(r["mount_point"]) / r["relative_path"]
            if cand.exists():
                return cand
        return None
