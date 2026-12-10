"""Stage-3 assembler: build the portable RawCon node on a target disk.

Collects ready files (organized Год/Месяц/Съёмка trees and as-is trees
with ``Img/`` conversions), registers originals in the central
``.photon/photon.db`` by fast stat identity (volume+relative path+size+mtime), copies
only the compact Img derivatives into the central ``PHOTO/`` tree, and links
RAW+JPEG pairs into single frames/sessions.

User decision: RAW originals stay on their source volumes — only Img
derivatives are consolidated onto the target disk.
"""

from __future__ import annotations

import os
import shutil
import sqlite3
import sys
import time
import uuid
from pathlib import Path
from typing import Callable, Optional

from ..core.archive_tree import ArchiveTree
from ..core.associations import associate
from ..core.database import ArchiveDatabase, utc_now
from ..core.discovery import PHOTO_RASTER_EXTS, RAW_EXTS, DiscoveryRules, extract_frame_number
from ..core.identity import (
    PhotoIdentityEngine,
    make_asset_id,
    make_frame_id,
    make_photo_id_from_stat,
    stat_digest,
)
from ..core.integrity import verify_derivative_file
from ..core.light_scanner import _is_reparse_point, is_organized_img_dir
from ..core.metadata import extract_metadata
from ..core.portable import is_frozen
from ..core.resolver import BLOCKED_VOLUME_STATUSES, OriginalResolver
from ..core.sessions import SessionEngine
from ..core.volume_registry import VolumeRegistry, inspect_path_volume

_CONVERTED_EXTS = (".jxl", ".jpg", ".jpeg", ".avif", ".tif", ".tiff", ".png")
_FMT_BY_EXT = {".jxl": "JXL", ".jpg": "JPEG", ".jpeg": "JPEG", ".avif": "AVIF", ".tif": "TIFF", ".tiff": "TIFF", ".png": "PNG"}
_SEEDED_PROFILE_BY_FMT = {"JXL": "BALANCED", "JPEG": "UNIVERSAL", "AVIF": "ALTERNATIVE", "TIFF": "INSTANT", "PNG": "INSTANT"}


def _is_within(child: Path, parent: Path) -> bool:
    try:
        child.resolve().relative_to(parent.resolve())
        return True
    except ValueError:
        return False


class AssemblerService:
    def __init__(self, gap_minutes: int = 90, rules: Optional[DiscoveryRules] = None):
        self.gap_minutes = gap_minutes
        self.rules = rules or DiscoveryRules.load()

    # -- collection -----------------------------------------------------------

    def _converted_for(self, src: Path) -> Optional[Path]:
        dirs = [src.parent / "Img"]
        if src.parent.name == "Оригиналы":
            dirs.append(src.parent.parent / "Img")
        for d in dirs:
            if not d.exists():
                continue
            for ext in _CONVERTED_EXTS:
                cand = d / f"{src.stem}{ext}"
                if cand.exists() and cand.resolve() != src.resolve():
                    return cand
        return None

    def _journal_profile_for(self, source_root: Path, converted: Path) -> Optional[str]:
        """Read Stage-1 journal (read-only) to recover the producing profile id."""
        journal_file = source_root / ".photon_work.sqlite"
        if not journal_file.exists():
            return None
        try:
            conn = sqlite3.connect(f"file:{journal_file}?mode=ro", uri=True)
            conn.row_factory = sqlite3.Row
            try:
                try:
                    rel = converted.resolve().relative_to(source_root.resolve()).as_posix()
                except ValueError:
                    rel = converted.as_posix()
                row = conn.execute(
                    "SELECT profile_id FROM conversions WHERE output_rel_path = ? ORDER BY updated_at DESC LIMIT 1",
                    (rel,),
                ).fetchone()
                if row:
                    sig = str(row["profile_id"])
                    return sig.split("|")[0] or None
            finally:
                conn.close()
        except sqlite3.Error:
            return None
        return None

    def _collect(self, source_root: Path, target_root: Path) -> list[dict]:
        out: list[dict] = []

        def on_error(_err: OSError) -> None:
            pass

        for dirpath, dirs, files in os.walk(
            source_root, topdown=True, followlinks=False, onerror=on_error
        ):
            dpath = Path(dirpath)
            kept = []
            for d in sorted(dirs):
                cand = dpath / d
                if d.lower() in {".photon_out", ".photon"} or d.lower() in self.rules.excluded_dirs:
                    continue
                # Stage-1 output Img/ holds derivatives, not originals — unless
                # it is an organized <shoot>/Img (sibling Оригиналы/ exists),
                # where camera JPG originals legitimately live.
                if d.lower() == "img" and not is_organized_img_dir(cand):
                    continue
                if _is_reparse_point(cand):
                    continue
                if _is_within(cand, target_root) and target_root != source_root:
                    continue  # never ingest our own central PHOTO/ output
                kept.append(d)
            dirs[:] = kept
            for fname in sorted(files):
                fpath = dpath / fname
                ext = fpath.suffix.lower()
                is_raw = ext in RAW_EXTS
                is_raster = ext in PHOTO_RASTER_EXTS
                if not is_raw and not is_raster:
                    continue
                try:
                    st = fpath.stat()
                    meta = extract_metadata(fpath)
                except OSError:
                    continue
                if is_raster and not (meta.camera_make or meta.camera_model):
                    continue
                out.append(
                    {
                        "path": fpath,
                        "filename": fname,
                        "ext": ext,
                        "kind": "RAW" if is_raw else "JPG",
                        "classification": "CAMERA_RAW" if is_raw else "CAMERA_JPEG",
                        "size": st.st_size,
                        "mtime_ns": st.st_mtime_ns,
                        "capture_time": meta.capture_time,
                        "capture_time_source": meta.capture_time_source,
                        "capture_time_confidence": meta.capture_time_confidence,
                        "camera_make": meta.camera_make,
                        "camera_model": meta.camera_model,
                        "camera_serial": meta.camera_serial,
                        "lens_model": meta.lens_model,
                        "iso": meta.iso,
                        "exposure_time": meta.exposure_time,
                        "f_number": meta.f_number,
                        "orientation": meta.orientation,
                        "frame_number": extract_frame_number(fname),
                        "converted_path": self._converted_for(fpath),
                        "meta": meta,
                    }
                )
        return out

    # -- portable deployment ----------------------------------------------------

    def deploy_portable(self, target_root: Path) -> bool:
        """Copy the frozen RawCon.exe + runtime/ next to the assembled node.

        No-op (returns False) when not frozen or when the exe already lives
        in ``target_root``. Individual artefacts already present at the
        destination are skipped. Returns True when anything was copied.
        """
        if not is_frozen():
            return False
        target = Path(target_root).resolve()
        exe_src = Path(sys.executable).resolve()
        src_dir = exe_src.parent
        if src_dir.name.lower() == "runtime":
            runtime_src = src_dir
        else:
            runtime_src = src_dir / "runtime"
        target.mkdir(parents=True, exist_ok=True)
        copied = False
        exe_dst = target / exe_src.name
        if exe_dst.resolve() != exe_src.resolve() and not exe_dst.exists():
            shutil.copy2(exe_src, exe_dst)
            copied = True
        runtime_dst = target / "runtime"
        if (
            runtime_src.is_dir()
            and runtime_dst.resolve() != runtime_src.resolve()
            and not runtime_dst.exists()
        ):
            shutil.copytree(runtime_src, runtime_dst)
            copied = True
        return copied

    # -- main entry -------------------------------------------------------------

    def assemble(
        self,
        source_root: Path,
        target_root: Path,
        profile_id: str = "BALANCED",
        convert_missing: bool = False,
        progress_cb: Optional[Callable[[dict], None]] = None,
        deploy: bool = False,
    ) -> dict:
        t0 = time.perf_counter()
        source_root = Path(source_root).resolve()
        target_root = Path(target_root).resolve()
        target_root.mkdir(parents=True, exist_ok=True)
        (target_root / "PHOTO").mkdir(parents=True, exist_ok=True)

        db = ArchiveDatabase(target_root / ".photon" / "photon.db")
        reg = VolumeRegistry(db)
        vol_info = inspect_path_volume(source_root, include_device_serial=True)
        volume_id, vol_status = reg.register_or_match(vol_info)
        if vol_status in BLOCKED_VOLUME_STATUSES:
            db.close()
            raise RuntimeError(f"Source volume {volume_id} is blocked: {vol_status}")
        with db.transaction() as conn:
            vrow = conn.execute(
                "SELECT mount_point FROM volumes WHERE volume_id = ?", (volume_id,)
            ).fetchone()
        mount_point = vrow["mount_point"] if vrow and vrow["mount_point"] else vol_info.mount_point
        resolver = OriginalResolver(db)
        identity = PhotoIdentityEngine(db)
        tree = ArchiveTree(target_root, db)
        sessions_engine = SessionEngine(db, gap_minutes=self.gap_minutes)

        candidates = self._collect(source_root, target_root)

        if convert_missing:
            raw_paths = [c["path"] for c in candidates if c["kind"] == "RAW" and c.get("converted_path") is None]
            if raw_paths:
                from .conversion_service import ConversionService

                ConversionService(source_root).convert_files(raw_paths, profile_id=profile_id)
                for c in candidates:
                    if c.get("converted_path") is None:
                        c["converted_path"] = self._converted_for(c["path"])

        # Fast identity ONLY by (volume_id, relative_path, size, mtime_ns):
        # no file-body hashing anywhere in the pipeline (RawCon brief Task 1).
        # The legacy NOT NULL photos.sha256 column stores the blake2b stat
        # digest (64 hex chars) as the identity digest.
        for c in candidates:
            try:
                c["volume_rel"] = resolver.to_volume_relative(mount_point, c["path"])
            except ValueError:
                c["volume_rel"] = c["path"].relative_to(source_root).as_posix()
            c["identity_digest"] = stat_digest(c["volume_rel"], c["size"], c["mtime_ns"])
            fast_pid = identity.fast_lookup_location(volume_id, c["volume_rel"], c["size"], c["mtime_ns"])
            if fast_pid:
                c["photo_id"] = fast_pid
            else:
                c["photo_id"] = make_photo_id_from_stat(c["volume_rel"], c["size"], c["mtime_ns"])

        associations = associate(candidates)
        paired_raw_by_jpeg: dict[str, str] = {
            a["jpeg_photo_id"]: a["raw_photo_id"] for a in associations if a.get("raw_photo_id") and a.get("jpeg_photo_id")
        }
        paired_raws: set[str] = set(paired_raw_by_jpeg.values())

        now = utc_now()
        stats = {
            "volume_id": volume_id,
            "volume_status": vol_status,
            "candidates": len(candidates),
            "photos_new": 0,
            "photos_existing": 0,
            "locations_added": 0,
            "derivatives_copied": 0,
            "derivatives_registered_existing": 0,
            "derivatives_skipped": 0,
            "errors": 0,
            "error_messages": [],
        }
        photos_for_sessions: list[dict] = []
        seen_new_pids: set[str] = set()
        touched_sessions: set[str] = set()

        # Registration (photos/locations/frames/assets) — locations are
        # upserted for EVERY candidate (RawCon fix vs the old M2 skip).
        with db.transaction() as conn:
            for c in candidates:
                pid = c["photo_id"]
                frame_seed_pid = paired_raw_by_jpeg.get(pid, pid)
                fid = make_frame_id(frame_seed_pid)
                role = c["classification"]
                aid = make_asset_id(c["identity_digest"], role)
                conn.execute(
                    "INSERT OR IGNORE INTO frames (frame_id, capture_time, camera_model, camera_serial, frame_number, created_at) VALUES (?, ?, ?, ?, ?, ?)",
                    (fid, c.get("capture_time"), c.get("camera_model"), c.get("camera_serial"), c.get("frame_number"), now),
                )
                conn.execute(
                    "INSERT OR IGNORE INTO assets (asset_id, frame_id, photo_id, asset_role, format, sha256, file_size, is_derivative, relative_path, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, 0, ?, ?)",
                    (
                        aid, fid, pid, role, c["ext"].lstrip(".").upper(),
                        c["identity_digest"], c["size"], c["volume_rel"], now,
                    ),
                )
                exists_photo = conn.execute(
                    "SELECT 1 FROM photos WHERE photo_id = ?", (pid,)
                ).fetchone()
                if exists_photo is None and pid not in seen_new_pids:
                    conn.execute(
                        """
                        INSERT INTO photos
                        (photo_id, sha256, file_size, capture_time, capture_time_source, capture_time_confidence,
                         camera_make, camera_model, camera_serial, lens_model, iso, exposure_time, f_number, orientation, frame_id, asset_id, created_at)
                        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                        """,
                        (
                            pid, c["identity_digest"], c["size"], c.get("capture_time"),
                            c.get("capture_time_source") or "UNKNOWN_DATE",
                            c.get("capture_time_confidence") or "NONE",
                            c.get("camera_make"), c.get("camera_model"), c.get("camera_serial"),
                            c.get("lens_model"), c.get("iso"), c.get("exposure_time"),
                            c.get("f_number"), c.get("orientation") or 1, fid, aid, now,
                        ),
                    )
                    seen_new_pids.add(pid)
                    photos_for_sessions.append(
                        {"photo_id": pid, "sha256": c["identity_digest"], "capture_time": c.get("capture_time")}
                    )
                    stats["photos_new"] += 1
                elif exists_photo is not None:
                    stats["photos_existing"] += 1

                loc_exists = conn.execute(
                    "SELECT 1 FROM original_locations WHERE volume_id = ? AND relative_path = ?",
                    (volume_id, c["volume_rel"]),
                ).fetchone()
                conn.execute(
                    """
                    INSERT INTO original_locations
                    (photo_id, volume_id, relative_path, original_filename, current_filename,
                     file_size, mtime_ns, status, first_seen_at, last_seen_at)
                    VALUES (?, ?, ?, ?, ?, ?, ?, 'ONLINE', ?, ?)
                    ON CONFLICT(volume_id, relative_path) DO UPDATE SET
                        photo_id = excluded.photo_id, file_size = excluded.file_size,
                        mtime_ns = excluded.mtime_ns, status = 'ONLINE',
                        last_seen_at = excluded.last_seen_at
                    """,
                    (
                        pid, volume_id, c["volume_rel"], c["filename"], c["filename"],
                        c["size"], c["mtime_ns"], now, now,
                    ),
                )
                if loc_exists is None:
                    stats["locations_added"] += 1

        # Sessions for genuinely new photos (extend/create/bridge as upstream).
        sess_res = {"created_sessions": [], "extended_sessions": [], "merge_proposals": []}
        if photos_for_sessions:
            sess_res = sessions_engine.assign_batch(photos_for_sessions)
            touched_sessions.update(sess_res.get("created_sessions", []))
            touched_sessions.update(sess_res.get("extended_sessions", []))

        # Derivative tasks: one representative candidate per unique photo.
        rep_by_pid: dict[str, dict] = {}
        for c in candidates:
            cur = rep_by_pid.get(c["photo_id"])
            if cur is None:
                rep_by_pid[c["photo_id"]] = c
                continue
            # Prefer a candidate that carries a converted derivative.
            if cur.get("converted_path") is None and c.get("converted_path") is not None:
                rep_by_pid[c["photo_id"]] = c
            elif cur["kind"] == "RAW" and c["kind"] == "JPG":
                rep_by_pid[c["photo_id"]] = c

        tmp_root = target_root / ".photon" / "tmp"
        tmp_root.mkdir(parents=True, exist_ok=True)
        total_tasks = len(rep_by_pid)
        done = 0

        for pid, c in rep_by_pid.items():
            done += 1
            # Paired RAW never gets its own derivative: the author's JPG
            # (verbatim or converted) already represents this frame. Checked
            # before the converted-file branch so a stem-shared Img/
            # output cannot resurrect a duplicate RAW derivative.
            if c["kind"] == "RAW" and pid in paired_raws:
                stats["derivatives_skipped"] += 1
                continue

            verbatim = False
            deriv_src: Optional[Path] = c.get("converted_path")
            deriv_profile: Optional[str] = None
            deriv_fmt = ""
            out_ext = ""

            if deriv_src is not None:
                deriv_fmt = _FMT_BY_EXT.get(Path(deriv_src).suffix.lower(), "JPEG")
                deriv_profile = self._journal_profile_for(source_root, Path(deriv_src)) or _SEEDED_PROFILE_BY_FMT.get(deriv_fmt, "BALANCED")
                out_ext = Path(deriv_src).suffix.lstrip(".").lower()
                if out_ext == "jpeg":
                    out_ext = "jpg"
            elif c["kind"] == "JPG":
                # Author's camera JPG: copied verbatim, no recompression.
                verbatim = True
                deriv_src = c["path"]
                deriv_fmt = "JPEG" if c["ext"] in (".jpg", ".jpeg") else "TIFF"
                deriv_profile = "INSTANT"
                out_ext = "jpg" if deriv_fmt == "JPEG" else "tif"
            elif pid in paired_raws:
                # Paired RAW: the author's JPG already represents this frame.
                stats["derivatives_skipped"] += 1
                continue
            else:
                stats["derivatives_skipped"] += 1
                continue

            try:
                with db.transaction() as conn:
                    prow = conn.execute(
                        """
                        SELECT p.*, s.session_id, s.short_id, s.relative_dir
                        FROM photos p JOIN sessions s ON s.session_id = p.session_id
                        WHERE p.photo_id = ?
                        """,
                        (pid,),
                    ).fetchone()
                if prow is None:
                    stats["derivatives_skipped"] += 1
                    continue
                prow = dict(prow)
                touched_sessions.add(prow["session_id"])
                # Derivative identity by stat only — never by reading the body.
                deriv_path = Path(deriv_src)
                try:
                    deriv_rel = deriv_path.resolve().relative_to(source_root).as_posix()
                except ValueError:
                    deriv_rel = deriv_path.name
                _dst = deriv_path.stat()
                deriv_digest = stat_digest(deriv_rel, _dst.st_size, _dst.st_mtime_ns)

                with db.transaction() as conn:
                    existing_deriv = conn.execute(
                        "SELECT relative_path FROM derivatives WHERE photo_id = ? AND profile_id = ?",
                        (pid, deriv_profile),
                    ).fetchone()
                restore_rel: Optional[str] = None
                if existing_deriv is not None:
                    if (target_root / existing_deriv["relative_path"]).exists():
                        # Row AND file already present: idempotent skip.
                        stats["derivatives_registered_existing"] += 1
                        continue
                    # Row present but file missing: restore to the same path.
                    restore_rel = existing_deriv["relative_path"]

                # Guarantee the FK target profile row exists.
                with db.transaction() as conn:
                    conn.execute(
                        """
                        INSERT OR IGNORE INTO conversion_profiles
                        (profile_id, name, format, long_edge_px, quality, subsampling, backend_pref, version, params_json)
                        VALUES (?, ?, ?, NULL, NULL, NULL, 'CPU', 'assembled-1', '{}')
                        """,
                        (deriv_profile, deriv_profile, deriv_fmt),
                    )

                target_rel = restore_rel or tree.build_derivative_rel_path(
                    prow["relative_dir"], prow["short_id"], prow.get("capture_time"),
                    int(prow.get("frame_seq") or 0), out_ext,
                )
                target_file = target_root / target_rel
                target_file.parent.mkdir(parents=True, exist_ok=True)
                tmp_file = tmp_root / f"{uuid.uuid4().hex}.tmp"
                try:
                    shutil.copy2(deriv_src, tmp_file)
                    ok, info = verify_derivative_file(tmp_file)
                    if not ok:
                        raise RuntimeError(f"Derivative verification failed: {info}")
                    os.replace(tmp_file, target_file)
                finally:
                    try:
                        tmp_file.unlink(missing_ok=True)
                    except OSError:
                        pass

                asset_role = (
                    ("AUTHOR_JPEG" if deriv_fmt == "JPEG" else "DEVELOPED_TIFF")
                    if verbatim
                    else f"COMPACT_{deriv_fmt}"
                )
                with db.transaction() as conn:
                    if restore_rel is not None:
                        conn.execute(
                            """
                            UPDATE derivatives
                            SET width = ?, height = ?, file_size = ?, sha256 = ?,
                                has_exif = ?, has_icc = ?, verified_at = ?
                            WHERE photo_id = ? AND profile_id = ?
                            """,
                            (
                                int(info.get("width", 0)), int(info.get("height", 0)),
                                int(info.get("file_size", deriv_src.stat().st_size)),
                                deriv_digest,
                                int(bool(info.get("has_exif", True))),
                                int(bool(info.get("has_icc", True))), utc_now(),
                                pid, deriv_profile,
                            ),
                        )
                    else:
                        conn.execute(
                            """
                            INSERT INTO derivatives
                            (photo_id, profile_id, relative_path, format, width, height, file_size, sha256, has_exif, has_icc, verified_at)
                            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                            """,
                            (
                                pid, deriv_profile, target_rel, deriv_fmt,
                                int(info.get("width", 0)), int(info.get("height", 0)),
                                int(info.get("file_size", deriv_src.stat().st_size)),
                                deriv_digest,
                                int(bool(info.get("has_exif", True))),
                                int(bool(info.get("has_icc", True))), utc_now(),
                            ),
                        )
                    if prow.get("frame_id"):
                        conn.execute(
                            """
                            INSERT OR IGNORE INTO assets
                            (asset_id, frame_id, photo_id, asset_role, format, sha256, file_size, is_derivative, relative_path, created_at)
                            VALUES (?, ?, ?, ?, ?, ?, ?, 1, ?, ?)
                            """,
                            (
                                make_asset_id(deriv_digest, asset_role),
                                prow["frame_id"], pid, asset_role, deriv_fmt,
                                deriv_digest,
                                int(info.get("file_size", 0)), target_rel, utc_now(),
                            ),
                        )
                stats["derivatives_copied"] += 1
            except Exception as e:  # noqa: BLE001 - counted, assembly continues
                stats["errors"] += 1
                if len(stats["error_messages"]) < 20:
                    stats["error_messages"].append(f"{pid}: {e}")
            if progress_cb is not None:
                progress_cb(
                    {
                        "stage": "ASSEMBLE",
                        "done": done,
                        "total": total_tasks,
                        "copied": stats["derivatives_copied"],
                        "errors": stats["errors"],
                    }
                )

        # Session completeness + manifests for touched sessions.
        for sid in touched_sessions:
            with db.transaction() as conn:
                total_p = conn.execute(
                    "SELECT COUNT(*) FROM photos WHERE session_id = ?", (sid,)
                ).fetchone()[0]
                with_deriv = conn.execute(
                    """
                    SELECT COUNT(DISTINCT p.photo_id) FROM photos p
                    JOIN derivatives d ON d.photo_id = p.photo_id WHERE p.session_id = ?
                    """,
                    (sid,),
                ).fetchone()[0]
                paired_ok = 0
                if paired_raws:
                    rows = conn.execute(
                        """
                        SELECT DISTINCT a.raw_photo_id FROM raw_jpeg_associations a
                        JOIN photos p ON p.photo_id = a.raw_photo_id
                        JOIN derivatives d ON d.photo_id = a.jpeg_photo_id
                        WHERE p.session_id = ?
                        """,
                        (sid,),
                    ).fetchall()
                    paired_ok = len(rows)
                covered = min(total_p, with_deriv + paired_ok) if total_p else 0
                status = "COMPLETE_FOR_SCANNED_SOURCES" if covered >= total_p and total_p else "PARTIAL"
                conn.execute(
                    "UPDATE sessions SET completeness_status = ?, photo_count = ? WHERE session_id = ?",
                    (status, total_p, sid),
                )
            tree.write_session_manifest(sid)

        with db.transaction() as conn:
            conn.execute(
                """
                INSERT INTO scan_runs (scan_id, volume_id, source_path, started_at, finished_at, files_found, new_photos, duplicates, errors, status)
                VALUES (?, ?, ?, ?, ?, ?, ?, 0, ?, 'COMPLETED')
                """,
                (
                    "SCAN_" + uuid.uuid4().hex[:12].upper(), volume_id, str(source_root),
                    now, utc_now(), len(candidates), stats["photos_new"], stats["errors"],
                ),
            )
        db.close()

        stats["deployed_portable"] = self.deploy_portable(target_root) if deploy else False
        stats["target_root"] = str(target_root)
        stats["profile_id"] = profile_id
        stats["sessions_created"] = sess_res.get("created_sessions", [])
        stats["sessions_extended"] = sess_res.get("extended_sessions", [])
        stats["merge_proposals"] = sess_res.get("merge_proposals", [])
        stats["elapsed_sec"] = round(time.perf_counter() - t0, 3)
        return stats
