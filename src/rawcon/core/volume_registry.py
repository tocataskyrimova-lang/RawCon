"""Windows physical volume detection and persistent identity registry.

Rebuilt from photon/core/volume_registry.py, with one RawCon fix (§3 of the
concept): ``refresh_all_volumes`` / ``set_volume_status`` no longer overwrite
``original_locations.status='MISSING'`` — a verified-missing original must
stay MISSING until a rescan actually sees it again.
"""

from __future__ import annotations

import ctypes
import hashlib
import shutil
import subprocess
from dataclasses import dataclass
from pathlib import Path
from typing import Optional

from .database import ArchiveDatabase, utc_now

BLOCKED_STATUSES = ("UNKNOWN", "OFFLINE", "IDENTITY_CONFLICT")


@dataclass
class VolumeInfo:
    volume_id: str
    volume_guid: Optional[str]
    volume_serial: Optional[str]
    device_serial: Optional[str]
    label: Optional[str]
    filesystem: Optional[str]
    mount_point: str
    capacity_bytes: int
    free_bytes: int
    status: str = "ONLINE"


def _win32_volume_info(drive_root: str) -> tuple[Optional[str], Optional[str], str, str]:
    """Query Volume GUID, Volume Serial Number, Label, and Filesystem via Win32 API."""
    kernel32 = ctypes.windll.kernel32  # type: ignore[attr-defined]
    guid_buf = ctypes.create_unicode_buffer(50)
    if not kernel32.GetVolumeNameForVolumeMountPointW(drive_root, guid_buf, len(guid_buf)):
        guid = None
    else:
        guid = guid_buf.value.strip() or None
    label_buf = ctypes.create_unicode_buffer(261)
    fs_buf = ctypes.create_unicode_buffer(261)
    serial = ctypes.c_ulong(0)
    max_comp = ctypes.c_ulong(0)
    flags = ctypes.c_ulong(0)
    ok = kernel32.GetVolumeInformationW(
        drive_root, label_buf, len(label_buf), ctypes.byref(serial),
        ctypes.byref(max_comp), ctypes.byref(flags), fs_buf, len(fs_buf),
    )
    if not ok:
        return guid, None, "", ""
    return guid, f"{serial.value:08X}", label_buf.value, fs_buf.value


def _query_device_serial(drive_letter: str) -> Optional[str]:
    """Best-effort physical disk serial lookup via PowerShell CIM."""
    dl = str(drive_letter).rstrip(":\\/").upper()
    if len(dl) != 1 or not dl.isalpha():
        return None
    ps = (
        f"$p = Get-Partition -DriveLetter '{dl}' -ErrorAction SilentlyContinue; "
        "if ($p) { (Get-Disk -Number $p.DiskNumber -ErrorAction SilentlyContinue).SerialNumber }"
    )
    try:
        res = subprocess.run(
            ["powershell", "-NoProfile", "-Command", ps],
            capture_output=True, text=True, timeout=10,
        )
        val = (res.stdout or "").strip()
        return val or None
    except Exception:
        return None


def inspect_path_volume(path: Path, include_device_serial: bool = False) -> VolumeInfo:
    """Inspect real Windows volume hosting ``path``.

    Fast by default: device serial lookup spawns powershell.exe and is only
    done on request (Stage 3 assembly passes include_device_serial=True).
    """
    resolved = Path(path).resolve()
    anchor = resolved.anchor or str(resolved)
    guid, vol_serial, label, fs = _win32_volume_info(anchor)
    dev_serial = _query_device_serial(anchor) if include_device_serial else None
    try:
        usage = shutil.disk_usage(anchor)
        cap, free = int(usage.total), int(usage.free)
    except Exception:
        cap, free = 0, 0
    id_seed = guid or vol_serial or f"UNKNOWN_{anchor}"
    vol_id = "VOL_" + hashlib.sha256(id_seed.encode("utf-8")).hexdigest()[:12].upper()
    return VolumeInfo(
        volume_id=vol_id,
        volume_guid=guid,
        volume_serial=vol_serial,
        device_serial=dev_serial,
        label=label or None,
        filesystem=fs or None,
        mount_point=anchor,
        capacity_bytes=cap,
        free_bytes=free,
        status="ONLINE" if resolved.exists() else "OFFLINE",
    )


def list_connected_volumes() -> list[VolumeInfo]:
    """Enumerate existing drive anchors (Stage-1 disk picker helper)."""
    out: list[VolumeInfo] = []
    for ch in "ABCDEFGHIJKLMNOPQRSTUVWXYZ":
        root = f"{ch}:\\"
        if Path(root).exists():
            try:
                out.append(inspect_path_volume(Path(root)))
            except Exception:
                continue
    return out


class VolumeRegistry:
    """Manages persistent volume identities, letter changes, offline status, and conflicts."""

    def __init__(self, db: ArchiveDatabase):
        self.db = db

    def register_or_match(self, info: VolumeInfo, allow_conflict_new: bool = False) -> tuple[str, str]:
        """Register volume or match existing by GUID/Serial. Returns (volume_id, status)."""
        now = utc_now()
        with self.db.transaction() as conn:
            if info.volume_guid:
                row = conn.execute(
                    "SELECT * FROM volumes WHERE volume_guid = ?", (info.volume_guid,)
                ).fetchone()
                if row is not None:
                    if (
                        row["device_serial"] and info.device_serial
                        and row["device_serial"] != info.device_serial
                    ):
                        conflict_seed = f"{info.volume_guid}:{info.device_serial or info.volume_serial or ''}"
                        conflict_id = "VOL_" + hashlib.sha256(conflict_seed.encode()).hexdigest()[:12].upper()
                        conn.execute(
                            """
                            INSERT OR REPLACE INTO volumes
                            (volume_id, volume_guid, volume_serial, device_serial, label, filesystem, mount_point, capacity_bytes, free_bytes, status, last_seen_at, notes)
                            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'IDENTITY_CONFLICT', ?, ?)
                            """,
                            (
                                conflict_id, info.volume_guid, info.volume_serial,
                                info.device_serial, info.label, info.filesystem,
                                info.mount_point, info.capacity_bytes, info.free_bytes,
                                now, f"Cloned GUID conflict with {row['volume_id']}",
                            ),
                        )
                        return conflict_id, "IDENTITY_CONFLICT"
                    conn.execute(
                        """
                        UPDATE volumes
                        SET mount_point = ?, label = ?, capacity_bytes = ?, free_bytes = ?, status = 'ONLINE', last_seen_at = ?
                        WHERE volume_id = ?
                        """,
                        (info.mount_point, info.label, info.capacity_bytes, info.free_bytes, now, row["volume_id"]),
                    )
                    return row["volume_id"], "ONLINE"

            if info.volume_serial:
                rows = conn.execute(
                    "SELECT * FROM volumes WHERE volume_serial = ?", (info.volume_serial,)
                ).fetchall()
                if len(rows) == 1:
                    row = rows[0]
                    if row["label"] == info.label or not row["label"]:
                        conn.execute(
                            """
                            UPDATE volumes
                            SET mount_point = ?, capacity_bytes = ?, free_bytes = ?, status = 'ONLINE', last_seen_at = ?
                            WHERE volume_id = ?
                            """,
                            (info.mount_point, info.capacity_bytes, info.free_bytes, now, row["volume_id"]),
                        )
                        return row["volume_id"], "ONLINE"
                    if not allow_conflict_new:
                        seed = f"{info.volume_serial}:{info.label}:{now}"
                        conflict_id = "VOL_" + hashlib.sha256(seed.encode()).hexdigest()[:12].upper()
                        conn.execute(
                            """
                            INSERT INTO volumes
                            (volume_id, volume_guid, volume_serial, device_serial, label, filesystem, mount_point, capacity_bytes, free_bytes, status, last_seen_at, notes)
                            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'IDENTITY_CONFLICT', ?, ?)
                            """,
                            (
                                conflict_id, info.volume_guid, info.volume_serial,
                                info.device_serial, info.label, info.filesystem,
                                info.mount_point, info.capacity_bytes, info.free_bytes,
                                now, f"Ambiguous volume serial with {row['volume_id']}",
                            ),
                        )
                        return conflict_id, "IDENTITY_CONFLICT"

            conn.execute(
                """
                INSERT OR REPLACE INTO volumes
                (volume_id, volume_guid, volume_serial, device_serial, label, filesystem, mount_point, capacity_bytes, free_bytes, status, last_seen_at, notes)
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                """,
                (
                    info.volume_id, info.volume_guid, info.volume_serial,
                    info.device_serial, info.label, info.filesystem,
                    info.mount_point, info.capacity_bytes, info.free_bytes,
                    info.status, now, None,
                ),
            )
            return info.volume_id, info.status

    def set_volume_status(self, volume_id: str, status: str) -> None:
        # RawCon fix: never overwrite verified-MISSING locations.
        with self.db.transaction() as conn:
            conn.execute(
                "UPDATE volumes SET status = ?, last_seen_at = ? WHERE volume_id = ?",
                (status, utc_now(), volume_id),
            )
            loc_status = "OFFLINE" if status == "OFFLINE" else "ONLINE"
            conn.execute(
                "UPDATE original_locations SET status = ? WHERE volume_id = ? AND status != 'MISSING'",
                (loc_status, volume_id),
            )

    def refresh_all_volumes(self) -> list[dict]:
        """Re-check every registered volume against its mount point.

        RawCon fix: original_locations in MISSING state are left untouched.
        """
        out: list[dict] = []
        with self.db.transaction() as conn:
            rows = conn.execute("SELECT * FROM volumes").fetchall()
            for r in rows:
                mp = r["mount_point"]
                cur_status = r["status"]
                if cur_status == "IDENTITY_CONFLICT":
                    out.append(dict(r))
                    continue
                new_status = "OFFLINE"
                if mp and Path(mp).exists():
                    guid, ser, _label, _fs = _win32_volume_info(mp)
                    if r["volume_guid"]:
                        match = bool(guid and guid == r["volume_guid"])
                    else:
                        match = bool(ser and ser == r["volume_serial"])
                    new_status = "ONLINE" if match else "OFFLINE"
                conn.execute(
                    "UPDATE volumes SET status = ? WHERE volume_id = ?",
                    (new_status, r["volume_id"]),
                )
                loc_status = "OFFLINE" if new_status == "OFFLINE" else "ONLINE"
                conn.execute(
                    "UPDATE original_locations SET status = ? WHERE volume_id = ? AND status != 'MISSING'",
                    (loc_status, r["volume_id"]),
                )
                d = dict(r)
                d["status"] = new_status
                out.append(d)
        return out

    def list_volumes(self) -> list[dict]:
        with self.db.transaction() as conn:
            rows = conn.execute(
                "SELECT * FROM volumes ORDER BY last_seen_at DESC"
            ).fetchall()
        return [dict(r) for r in rows]
