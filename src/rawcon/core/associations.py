"""RAW + JPEG Association Engine (scoring preserved from photon).

Pure scoring (``score_pair`` / ``associate``) is extracted so Stages 2-3 can
link frames before any central DB rows exist; the DB-backed
``RawJpegAssociationEngine.associate_candidates`` keeps the original
cross-scan behaviour (candidates merged with already registered photos).
"""

from __future__ import annotations

from collections import defaultdict
from datetime import datetime
from pathlib import Path
from typing import Optional

from .database import ArchiveDatabase, utc_now
from .discovery import RAW_EXTS, extract_frame_number

_JPEG_CLASSES = ("CAMERA_JPEG", "DEVELOPED_PHOTO", "SESSION_MEMBER")
_RAW_EXTS = tuple(RAW_EXTS)
_JPEG_EXTS = (".jpg", ".jpeg", ".tif", ".tiff")


def _parse_dt(s: Optional[str]) -> Optional[datetime]:
    if not s:
        return None
    try:
        return datetime.strptime(str(s)[:19], "%Y-%m-%d %H:%M:%S")
    except ValueError:
        return None


def _dt_diff_sec(t1: Optional[str], t2: Optional[str]) -> Optional[float]:
    d1, d2 = _parse_dt(t1), _parse_dt(t2)
    if d1 is None or d2 is None:
        return None
    return abs((d1 - d2).total_seconds())


def _ext_of(item: dict) -> str:
    ext = str(item.get("ext") or Path(str(item.get("filename", ""))).suffix).lower()
    return ext if ext.startswith(".") else "." + ext


def _is_raw(item: dict) -> bool:
    return item.get("classification") == "CAMERA_RAW" or _ext_of(item) in _RAW_EXTS


def _is_jpeg(item: dict) -> bool:
    return item.get("classification") in _JPEG_CLASSES or _ext_of(item) in _JPEG_EXTS


def score_pair(raw: dict, jpeg: dict) -> tuple[float, list[str]]:
    """Score one RAW/JPEG pair. Threshold for a link is >= 0.8 (see associate)."""
    conf = 0.0
    reasons: list[str] = []

    r_stem = Path(str(raw.get("filename", ""))).stem.lower()
    j_stem = Path(str(jpeg.get("filename", ""))).stem.lower()
    if j_stem and j_stem == r_stem:
        conf += 0.5
        reasons.append("matching_stem")
    else:
        j_num = jpeg.get("frame_number")
        if j_num is None:
            j_num = extract_frame_number(str(jpeg.get("filename", "")))
        r_num = raw.get("frame_number")
        if r_num is None:
            r_num = extract_frame_number(str(raw.get("filename", "")))
        if j_num is not None and r_num is not None and int(j_num) == int(r_num):
            conf += 0.4
            reasons.append("matching_frame_number")

    dt_diff = _dt_diff_sec(raw.get("capture_time"), jpeg.get("capture_time"))
    if dt_diff is not None and dt_diff <= 2.0:
        conf += 0.4
        reasons.append(f"dt_diff={dt_diff:.1f}s")

    r_model = str(raw.get("camera_model") or "")
    j_model = str(jpeg.get("camera_model") or "")
    compatible = (
        not r_model
        or not j_model
        or r_model == j_model
        or r_model.startswith(j_model)
        or j_model.startswith(r_model)
    )
    if compatible:
        conf += 0.1
        reasons.append("compatible_camera")
    return round(conf, 3), reasons


def associate(candidates: list[dict], threshold: float = 0.8) -> list[dict]:
    """Link JPEG candidates to their best RAW. Ties at the top are skipped.

    Candidate dicts need: ``photo_id``, ``filename``, ``capture_time``,
    ``camera_model``, ``frame_number`` (optional), ``classification``/``ext``.
    Sets ``paired_raw_photo_id`` on the JPEG dict when linked.
    """
    raws = [c for c in candidates if _is_raw(c)]
    jpegs = [c for c in candidates if _is_jpeg(c)]
    by_stem: dict[str, list[dict]] = defaultdict(list)
    by_day: dict[str, list[dict]] = defaultdict(list)
    for r in raws:
        by_stem[Path(str(r.get("filename", ""))).stem.lower()].append(r)
        by_day[str(r.get("capture_time") or "")[:10]].append(r)

    associations: list[dict] = []
    for j in jpegs:
        j_stem = Path(str(j.get("filename", ""))).stem.lower()
        j_day = str(j.get("capture_time") or "")[:10]
        pool: dict[str, dict] = {}
        for r in by_stem.get(j_stem, []) + by_day.get(j_day, []):
            pool[str(r.get("photo_id"))] = r
        scored = []
        for r in pool.values():
            conf, reasons = score_pair(r, j)
            if conf >= threshold:
                scored.append((conf, r, reasons))
        if not scored:
            continue
        scored.sort(key=lambda x: x[0], reverse=True)
        top_conf = scored[0][0]
        top_ties = [s for s in scored if abs(s[0] - top_conf) < 1e-6]
        if len(top_ties) > 1:
            continue  # ambiguous: original engine refuses to guess
        _conf, best_raw, best_reason = scored[0]
        assoc_type = "AUTHOR_EDIT" if j.get("classification") == "DEVELOPED_PHOTO" else "RAW_JPEG_PAIR"
        j["paired_raw_photo_id"] = best_raw.get("photo_id")
        associations.append(
            {
                "raw_photo_id": best_raw.get("photo_id"),
                "jpeg_photo_id": j.get("photo_id"),
                "association_type": assoc_type,
                "confidence": top_conf,
                "reason": ", ".join(best_reason),
                "paired_raw_photo_id": best_raw.get("photo_id"),
            }
        )
    return associations


class RawJpegAssociationEngine:
    """Indexed O(N) association engine supporting cross-scan matching with previously registered DB photos."""

    def __init__(self, db: ArchiveDatabase):
        self.db = db

    def associate_candidates(self, candidates: list[dict]) -> list[dict]:
        raws = [c for c in candidates if _is_raw(c)]
        jpegs = [c for c in candidates if _is_jpeg(c)]

        with self.db.transaction() as conn:
            db_rows = conn.execute(
                """
                SELECT p.photo_id, p.sha256, p.capture_time, p.camera_model, p.camera_serial,
                       ol.original_filename AS filename
                FROM photos p
                JOIN original_locations ol ON ol.photo_id = p.photo_id
                GROUP BY p.photo_id
                """
            ).fetchall()

        seen_raw = {str(c.get("photo_id")) for c in raws}
        seen_jpg = {str(c.get("photo_id")) for c in jpegs}
        db_raws: list[dict] = []
        db_jpegs: list[dict] = []
        for r in db_rows:
            d = dict(r)
            ext = Path(str(d.get("filename", ""))).suffix.lower()
            if ext in _RAW_EXTS and str(d["photo_id"]) not in seen_raw:
                db_raws.append(d)
            elif ext in _JPEG_EXTS and str(d["photo_id"]) not in seen_jpg:
                db_jpegs.append(d)

        all_raws = raws + db_raws
        all_jpegs = jpegs + db_jpegs
        associations = associate(all_raws + all_jpegs)
        now = utc_now()
        if associations:
            with self.db.transaction() as conn:
                for a in associations:
                    conn.execute(
                        """
                        INSERT OR IGNORE INTO raw_jpeg_associations
                        (raw_photo_id, jpeg_photo_id, association_type, confidence, reason, created_at)
                        VALUES (?, ?, ?, ?, ?, ?)
                        """,
                        (
                            a["raw_photo_id"], a["jpeg_photo_id"], a["association_type"],
                            a["confidence"], a["reason"], now,
                        ),
                    )
        return associations
