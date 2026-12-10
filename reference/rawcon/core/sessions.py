"""Session Recognition Engine: 90-minute gap grouping, stable Session IDs,
extension, and merge proposals.

Rebuilt from photon/core/sessions.py. Added for RawCon Stages 2-3:
``plan_sessions`` / ``allocate_session_id`` — the same grouping and
fingerprint allocation as pure functions, usable before any central DB
exists (organizer) and by the assembler respectively. The DB-backed
``SessionEngine`` keeps the original semantics.
"""

from __future__ import annotations

import hashlib
from dataclasses import dataclass
from datetime import datetime
from typing import Optional

from .database import ArchiveDatabase, utc_now


def compute_session_fingerprint(first_sha256: str, last_sha256: str) -> str:
    """Binary concatenation of FirstFrameSHA256 || LastFrameSHA256."""
    try:
        raw = bytes.fromhex(first_sha256) + bytes.fromhex(last_sha256)
    except ValueError:
        raw = f"{first_sha256}:{last_sha256}".encode("utf-8")
    return hashlib.sha256(raw).hexdigest()


def _parse_dt(ts: Optional[str]) -> Optional[datetime]:
    if not ts:
        return None
    try:
        return datetime.strptime(str(ts)[:19], "%Y-%m-%d %H:%M:%S")
    except ValueError:
        return None


@dataclass
class MergeProposal:
    left_session_id: str
    right_session_id: str
    gap_minutes: float
    bridged_photo_ids: list[str]
    reason: str


def allocate_session_id(first_sha: str, last_sha: str, taken: set[str]) -> tuple[str, str, str]:
    """Allocate (session_id, short_id, fingerprint) avoiding ``taken`` ids."""
    fp = compute_session_fingerprint(first_sha, last_sha)
    for length in (8, 10, 12, 16):
        short = fp[:length].upper()
        sid = "SHOOT_" + short
        if sid not in taken and short not in taken:
            return sid, short, fp
    short = fp[:20].upper()
    return "SHOOT_" + short, short, fp


def plan_sessions(
    photos: list[dict],
    gap_minutes: int = 90,
    existing_sessions: Optional[list[dict]] = None,
) -> dict:
    """Pure grouping plan (no DB writes).

    Photos are dicts with at least ``photo_id``, ``sha256``, ``capture_time``.
    Returns dated clusters enriched with matching existing session ids and
    merge proposals (bridging), plus one undated cluster if needed.
    This mirrors SessionEngine.assign_batch cluster/matching logic.
    """
    existing = sorted(
        [dict(s) for s in (existing_sessions or []) if s.get("status", "ACTIVE") == "ACTIVE"],
        key=lambda x: x.get("started_at") or "",
    )
    sorted_photos = sorted(
        photos,
        key=lambda p: (
            p.get("capture_time") or "9999-99-99 99:99:99",
            p.get("sha256") or p.get("identity_key") or p.get("photo_id") or "",
        ),
    )
    dated = [p for p in sorted_photos if _parse_dt(p.get("capture_time"))]
    undated = [p for p in sorted_photos if not _parse_dt(p.get("capture_time"))]

    clusters: list[list[dict]] = []
    for p in dated:
        dt = _parse_dt(p.get("capture_time"))
        if not clusters:
            clusters.append([p])
            continue
        prev_dt = _parse_dt(clusters[-1][-1].get("capture_time"))
        if prev_dt is not None and dt is not None and (dt - prev_dt).total_seconds() / 60.0 <= gap_minutes:
            clusters[-1].append(p)
        else:
            clusters.append([p])

    planned: list[dict] = []
    merge_proposals: list[MergeProposal] = []
    for cl in clusters:
        cl_start = _parse_dt(cl[0].get("capture_time"))
        cl_end = _parse_dt(cl[-1].get("capture_time"))
        matching: list[dict] = []
        for s in existing:
            s_start, s_end = _parse_dt(s.get("started_at")), _parse_dt(s.get("ended_at"))
            if s_start is None or s_end is None or cl_start is None or cl_end is None:
                continue
            if cl_end < s_start:
                dist = (s_start - cl_end).total_seconds() / 60.0
            elif cl_start > s_end:
                dist = (cl_start - s_end).total_seconds() / 60.0
            else:
                dist = 0.0
            if dist <= gap_minutes:
                matching.append(s)
        proposal = None
        if len(matching) >= 2:
            matching_sorted = sorted(matching, key=lambda x: x.get("started_at") or "")
            left_s, right_s = matching_sorted[0], matching_sorted[1]
            gap_b = 0.0
            ls, rs = _parse_dt(left_s.get("ended_at")), _parse_dt(right_s.get("started_at"))
            if ls and rs:
                gap_b = (rs - ls).total_seconds() / 60.0
            proposal = MergeProposal(
                left_session_id=left_s["session_id"],
                right_session_id=right_s["session_id"],
                gap_minutes=round(gap_b, 2),
                bridged_photo_ids=[p["photo_id"] for p in cl],
                reason="New frames bridge two existing sessions within gap threshold",
            )
            merge_proposals.append(proposal)
        planned.append(
            {
                "photos": cl,
                "is_unknown_date": False,
                "matching_session_ids": [s["session_id"] for s in matching],
                "merge_proposal": proposal,
                "started_at": cl[0].get("capture_time"),
                "ended_at": cl[-1].get("capture_time"),
            }
        )
    if undated:
        planned.append(
            {
                "photos": undated,
                "is_unknown_date": True,
                "matching_session_ids": [],
                "merge_proposal": None,
                "started_at": None,
                "ended_at": None,
            }
        )
    return {"clusters": planned, "merge_proposals": merge_proposals}


class SessionEngine:
    """Assigns photos to shoots/sessions without mutating existing Session IDs."""

    def __init__(self, db: ArchiveDatabase, gap_minutes: int = 90):
        self.db = db
        self.gap_minutes = gap_minutes

    def _allocate_session_ids(self, conn, first_sha: str, last_sha: str) -> tuple[str, str, str]:
        fp = compute_session_fingerprint(first_sha, last_sha)
        for length in (8, 10, 12, 16):
            short = fp[:length].upper()
            sid = "SHOOT_" + short
            exists = conn.execute(
                "SELECT 1 FROM sessions WHERE session_id = ? OR short_id = ?", (sid, short)
            ).fetchone()
            if not exists:
                return sid, short, fp
        short = fp[:20].upper()
        return "SHOOT_" + short, short, fp

    def assign_batch(self, photos: list[dict]) -> dict:
        """
        Assign a list of unassigned photo dicts:
        [{'photo_id', 'sha256', 'capture_time'}]
        Returns summary with created_sessions, extended_sessions, and merge_proposals.
        """
        created_sessions: list[str] = []
        extended_sessions: list[str] = []
        merge_proposals: list[MergeProposal] = []

        sorted_photos = sorted(
            photos, key=lambda p: (p.get("capture_time") or "9999-99-99 99:99:99", p.get("sha256") or "")
        )
        with self.db.transaction() as conn:
            existing = [
                dict(r)
                for r in conn.execute(
                    "SELECT * FROM sessions WHERE status = 'ACTIVE' ORDER BY started_at"
                ).fetchall()
            ]

            dated = [p for p in sorted_photos if _parse_dt(p.get("capture_time"))]
            undated = [p for p in sorted_photos if not _parse_dt(p.get("capture_time"))]
            clusters: list[list[dict]] = []
            for p in dated:
                dt = _parse_dt(p.get("capture_time"))
                if not clusters:
                    clusters.append([p])
                    continue
                prev_dt = _parse_dt(clusters[-1][-1].get("capture_time"))
                if prev_dt and dt and (dt - prev_dt).total_seconds() / 60.0 <= self.gap_minutes:
                    clusters[-1].append(p)
                else:
                    clusters.append([p])

            for cl in clusters:
                cl_start = _parse_dt(cl[0].get("capture_time"))
                cl_end = _parse_dt(cl[-1].get("capture_time"))
                matching: list[dict] = []
                for s in existing:
                    s_start, s_end = _parse_dt(s.get("started_at")), _parse_dt(s.get("ended_at"))
                    if s_start is None or s_end is None:
                        continue
                    if cl_end < s_start:  # type: ignore[operator]
                        dist_min = (s_start - cl_end).total_seconds() / 60.0  # type: ignore[operator]
                    elif cl_start > s_end:  # type: ignore[operator]
                        dist_min = (cl_start - s_end).total_seconds() / 60.0  # type: ignore[operator]
                    else:
                        dist_min = 0.0
                    if dist_min <= self.gap_minutes:
                        matching.append(s)
                if matching:
                    matching_sorted = sorted(matching, key=lambda x: x.get("started_at") or "")
                    if len(matching_sorted) >= 2:
                        left_s, right_s = matching_sorted[0], matching_sorted[1]
                        ls, rs = _parse_dt(left_s.get("ended_at")), _parse_dt(right_s.get("started_at"))
                        gap_b = (rs - ls).total_seconds() / 60.0 if ls and rs else 0.0
                        merge_proposals.append(
                            MergeProposal(
                                left_session_id=left_s["session_id"],
                                right_session_id=right_s["session_id"],
                                gap_minutes=round(gap_b, 2),
                                bridged_photo_ids=[p["photo_id"] for p in cl],
                                reason="New frames bridge two existing sessions within gap threshold",
                            )
                        )
                    target = matching_sorted[0]
                    self._attach_to_existing(conn, target, cl)
                    if target["session_id"] not in extended_sessions:
                        extended_sessions.append(target["session_id"])
                else:
                    s_rec = self._create_session(conn, cl, is_unknown_date=False)
                    created_sessions.append(s_rec["session_id"])
                    existing.append(s_rec)

            if undated:
                # Reuse an existing UNKNOWN_DATE session if present.
                unk = next((s for s in existing if s.get("date_folder") == "UNKNOWN_DATE" and s.get("status") == "ACTIVE"), None)
                if unk is not None:
                    self._attach_to_existing(conn, unk, undated)
                    if unk["session_id"] not in extended_sessions:
                        extended_sessions.append(unk["session_id"])
                else:
                    s_rec = self._create_session(conn, undated, is_unknown_date=True)
                    created_sessions.append(s_rec["session_id"])

        return {
            "created_sessions": created_sessions,
            "extended_sessions": extended_sessions,
            "merge_proposals": [m.__dict__ for m in merge_proposals],
        }

    def _create_session(self, conn, cl: list[dict], is_unknown_date: bool) -> dict:
        now = utc_now()
        first_p, last_p = cl[0], cl[-1]
        sid, short, fp = self._allocate_session_ids(conn, first_p["sha256"], last_p["sha256"])
        if is_unknown_date:
            date_folder = "UNKNOWN_DATE"
            rel_dir = f"PHOTO/UNKNOWN_DATE/{sid}"
            started_at = ended_at = None
        else:
            started_at = first_p.get("capture_time")
            ended_at = last_p.get("capture_time")
            day = (started_at or "")[:10]
            year, month = day[:4], day[5:7]
            date_folder = f"{year}/{month}"
            rel_dir = f"PHOTO/{year}/{month}/{day}_{sid}"
        conn.execute(
            """
            INSERT INTO sessions
            (session_id, short_id, session_fingerprint, current_boundary_fingerprint,
             first_frame_sha256, last_frame_sha256, started_at, ended_at,
             photo_count, date_folder, relative_dir, status, created_at, updated_at)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'ACTIVE', ?, ?)
            """,
            (
                sid, short, fp, fp, first_p["sha256"], last_p["sha256"],
                started_at, ended_at, len(cl), date_folder, rel_dir, now, now,
            ),
        )
        for idx, p in enumerate(cl, start=1):
            conn.execute(
                "UPDATE photos SET session_id = ?, frame_seq = ? WHERE photo_id = ?",
                (sid, idx, p["photo_id"]),
            )
        return {
            "session_id": sid,
            "short_id": short,
            "session_fingerprint": fp,
            "current_boundary_fingerprint": fp,
            "first_frame_sha256": first_p["sha256"],
            "last_frame_sha256": last_p["sha256"],
            "started_at": started_at,
            "ended_at": ended_at,
            "date_folder": date_folder,
            "relative_dir": rel_dir,
            "photo_count": len(cl),
            "status": "ACTIVE",
        }

    def _attach_to_existing(self, conn, target: dict, cl: list[dict]) -> None:
        """Attach new frames to existing session WITHOUT changing session_id or existing frame_seq."""
        sid = target["session_id"]
        row = conn.execute(
            "SELECT COALESCE(MAX(frame_seq), 0) FROM photos WHERE session_id = ?", (sid,)
        ).fetchone()
        next_seq = int(row[0]) + 1
        for p in cl:
            conn.execute(
                "UPDATE photos SET session_id = ?, frame_seq = ? WHERE photo_id = ?",
                (sid, next_seq, p["photo_id"]),
            )
            next_seq += 1
        rows = conn.execute(
            "SELECT sha256, capture_time FROM photos WHERE session_id = ? ORDER BY COALESCE(capture_time, '9999'), sha256",
            (sid,),
        ).fetchall()
        if rows:
            first_sha, last_sha = rows[0]["sha256"], rows[-1]["sha256"]
            started_at, ended_at = rows[0]["capture_time"], rows[-1]["capture_time"]
            boundary_fp = compute_session_fingerprint(first_sha, last_sha)
            conn.execute(
                """
                UPDATE sessions
                SET current_boundary_fingerprint = ?, first_frame_sha256 = ?, last_frame_sha256 = ?,
                    started_at = ?, ended_at = ?, photo_count = ?, updated_at = ?
                WHERE session_id = ?
                """,
                (boundary_fp, first_sha, last_sha, started_at, ended_at, len(rows), utc_now(), sid),
            )

    def merge_sessions(self, keep_session_id: str, absorb_session_id: str, reason: str = "Manual merge") -> None:
        """Explicitly merge absorb_session_id into keep_session_id and record alias history."""
        now = utc_now()
        with self.db.transaction() as conn:
            max_seq_row = conn.execute(
                "SELECT COALESCE(MAX(frame_seq), 0) FROM photos WHERE session_id = ?",
                (keep_session_id,),
            ).fetchone()
            seq = int(max_seq_row[0]) + 1
            absorb_photos = conn.execute(
                "SELECT photo_id FROM photos WHERE session_id = ? ORDER BY frame_seq",
                (absorb_session_id,),
            ).fetchall()
            for r in absorb_photos:
                conn.execute(
                    "UPDATE photos SET session_id = ?, frame_seq = ? WHERE photo_id = ?",
                    (keep_session_id, seq, r["photo_id"]),
                )
                seq += 1
            conn.execute(
                "INSERT INTO session_aliases (old_session_id, new_session_id, reason, created_at) VALUES (?, ?, ?, ?)",
                (absorb_session_id, keep_session_id, reason, now),
            )
            conn.execute(
                "UPDATE sessions SET status = 'MERGED', photo_count = 0, updated_at = ? WHERE session_id = ?",
                (now, absorb_session_id),
            )
            rows = conn.execute(
                "SELECT sha256, capture_time FROM photos WHERE session_id = ? ORDER BY COALESCE(capture_time, '9999'), sha256",
                (keep_session_id,),
            ).fetchall()
            if rows:
                first_sha, last_sha = rows[0]["sha256"], rows[-1]["sha256"]
                conn.execute(
                    """
                    UPDATE sessions SET first_frame_sha256 = ?, last_frame_sha256 = ?,
                    current_boundary_fingerprint = ?, started_at = ?, ended_at = ?, photo_count = ?, updated_at = ?
                    WHERE session_id = ?
                    """,
                    (
                        first_sha, last_sha, compute_session_fingerprint(first_sha, last_sha),
                        rows[0]["capture_time"], rows[-1]["capture_time"], len(rows), now,
                        keep_session_id,
                    ),
                )
