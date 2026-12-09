"""Stage-2 organizer: build a persisted move plan and execute it by os.replace.

New RawCon service (replaces the old RenameService dry-run):
- collects RAW originals, camera JPGs and their already-converted outputs;
- links RAW+JPEG pairs and groups frames into shoots (90-minute rule);
- writes the whole plan into the work journal BEFORE moving anything;
- execution is same-volume ``os.replace`` only, resumable by replaying
  PENDING rows of the persisted plan (SHOOT ids are never rebuilt).

User decision for RawCon: ``Оригиналы/`` receives strictly RAW files —
no .xmp sidecars and no CaptureOne artefacts are moved.
"""

from __future__ import annotations

import os
import re
import uuid
from dataclasses import dataclass, field
from pathlib import Path
from typing import Callable, Optional

from ..core.archive_tree import organized_session_rel_dir
from ..core.associations import associate
from ..core.discovery import PHOTO_RASTER_EXTS, RAW_EXTS, DiscoveryRules, extract_frame_number
from ..core.identity import compute_sha256, make_photo_id
from ..core.light_scanner import SKIP_DIR_NAMES, _is_reparse_point
from ..core.metadata import extract_metadata
from ..core.sessions import allocate_session_id, plan_sessions
from ..core.work_journal import WorkJournal, work_journal_path

_CONVERTED_EXTS = (".jxl", ".jpg", ".jpeg", ".avif", ".tif", ".tiff", ".png")
_SHOOT_RE = re.compile(r"(SHOOT_[0-9A-F]+)")


@dataclass
class OrganizeItem:
    src: Path
    dst: Path
    kind: str  # raw | jpg | img


@dataclass
class ShootPlan:
    session_id: str
    rel_dir: str
    started_at: Optional[str]
    ended_at: Optional[str]
    photo_ids: list[str] = field(default_factory=list)


@dataclass
class OrganizePlan:
    plan_id: str
    source_root: Path
    target_root: Path
    items: list[OrganizeItem] = field(default_factory=list)
    shoots: list[ShootPlan] = field(default_factory=list)

    def to_dict(self) -> dict:
        return {
            "plan_id": self.plan_id,
            "source_root": str(self.source_root),
            "target_root": str(self.target_root),
            "items": [{"src": str(i.src), "dst": str(i.dst), "kind": i.kind} for i in self.items],
            "shoots": [
                {
                    "session_id": s.session_id,
                    "rel_dir": s.rel_dir,
                    "started_at": s.started_at,
                    "ended_at": s.ended_at,
                    "photo_ids": s.photo_ids,
                }
                for s in self.shoots
            ],
        }


class OrganizerService:
    def __init__(
        self,
        source_root: Path,
        target_root: Optional[Path] = None,
        gap_minutes: int = 90,
        rules: Optional[DiscoveryRules] = None,
        journal: Optional[WorkJournal] = None,
    ):
        self.source_root = Path(source_root).resolve()
        self.target_root = Path(target_root).resolve() if target_root is not None else self.source_root
        self.gap_minutes = gap_minutes
        self.rules = rules or DiscoveryRules.load(self.source_root / "config")
        self.journal = journal or WorkJournal(work_journal_path(self.source_root))

    # -- collection -----------------------------------------------------------

    def _converted_for(self, src: Path) -> Optional[Path]:
        dirs = [
            src.parent / ".photon_out" / "Img",
            src.parent / "Img",
        ]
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

    def collect(self) -> list[dict]:
        """Collect originals (RAW + camera JPG) with sha/metadata/converted paths."""
        out: list[dict] = []

        def on_error(_err: OSError) -> None:
            pass

        for dirpath, dirs, files in os.walk(
            self.source_root, topdown=True, followlinks=False, onerror=on_error
        ):
            dpath = Path(dirpath)
            kept = []
            for d in sorted(dirs):
                if d.lower() in SKIP_DIR_NAMES or d.lower() in self.rules.excluded_dirs:
                    continue
                if _is_reparse_point(dpath / d):
                    continue
                kept.append(d)
            dirs[:] = kept
            for fname in sorted(files):
                fpath = dpath / fname
                ext = fpath.suffix.lower()
                is_raw = ext in RAW_EXTS
                is_raster = ext in PHOTO_RASTER_EXTS
                if not is_raw and not is_raster:
                    continue
                # Files already inside an organized Img/ are derivatives or
                # camera JPGs of an organized tree: accept JPGs there (they
                # are originals of that tree), never treat Img/*.jxl etc. here
                # because their extensions are not collected above.
                try:
                    st = fpath.stat()
                    meta = extract_metadata(fpath)
                except OSError:
                    continue
                if is_raster and not (meta.camera_make or meta.camera_model):
                    continue
                sha = compute_sha256(fpath)
                kind = "RAW" if is_raw else "JPG"
                out.append(
                    {
                        "path": fpath,
                        "filename": fname,
                        "ext": ext,
                        "kind": kind,
                        "classification": "CAMERA_RAW" if is_raw else "CAMERA_JPEG",
                        "size": st.st_size,
                        "mtime_ns": st.st_mtime_ns,
                        "sha256": sha,
                        "photo_id": make_photo_id(sha),
                        "capture_time": meta.capture_time,
                        "camera_make": meta.camera_make,
                        "camera_model": meta.camera_model,
                        "camera_serial": meta.camera_serial,
                        "frame_number": extract_frame_number(fname),
                        "converted_path": self._converted_for(fpath),
                    }
                )
        return out

    # -- planning -------------------------------------------------------------

    def _existing_shoot_ids(self) -> set[str]:
        taken: set[str] = set()
        root = self.target_root
        if root.exists():
            for p in root.glob("*/*/*SHOOT_*"):
                if p.is_dir():
                    m = _SHOOT_RE.search(p.name)
                    if m:
                        taken.add(m.group(1))
                        taken.add(m.group(1).removeprefix("SHOOT_"))
        # ids already frozen into a persisted (possibly unfinished) plan
        unfinished = self.journal.unfinished_plan_id()
        if unfinished:
            for row in self.journal.list_plan(unfinished):
                m = _SHOOT_RE.search(row["dst_path"])
                if m:
                    taken.add(m.group(1))
                    taken.add(m.group(1).removeprefix("SHOOT_"))
        return taken

    def build_plan(self, plan_id: Optional[str] = None, persist: bool = True) -> OrganizePlan:
        candidates = self.collect()
        associations = associate(candidates)
        paired_jpeg_to_raw: dict[str, str] = {
            a["jpeg_photo_id"]: a["raw_photo_id"] for a in associations if a.get("raw_photo_id")
        }
        by_photo_id: dict[str, dict] = {}
        for c in candidates:
            by_photo_id.setdefault(c["photo_id"], c)

        # Frame units: a RAW plus its paired JPG (same frame), or a lone JPG.
        units: list[dict] = []
        used_jpg_ids: set[str] = set()
        for c in candidates:
            if c["kind"] != "RAW":
                continue
            paired = [
                by_photo_id[jpg_pid]
                for jpg_pid, raw_pid in paired_jpeg_to_raw.items()
                if raw_pid == c["photo_id"] and jpg_pid in by_photo_id
            ]
            for p in paired:
                used_jpg_ids.add(p["photo_id"])
            units.append(
                {
                    "photo_id": c["photo_id"],
                    "sha256": c["sha256"],
                    "capture_time": c.get("capture_time"),
                    "raw": c,
                    "jpgs": paired,
                }
            )
        for c in candidates:
            if c["kind"] == "JPG" and c["photo_id"] not in used_jpg_ids:
                units.append(
                    {
                        "photo_id": c["photo_id"],
                        "sha256": c["sha256"],
                        "capture_time": c.get("capture_time"),
                        "raw": None,
                        "jpgs": [c],
                    }
                )

        plan = plan_sessions(units, gap_minutes=self.gap_minutes)
        taken = self._existing_shoot_ids()
        items: list[OrganizeItem] = []
        shoots: list[ShootPlan] = []
        used_dst: set[str] = set()

        def unique_dst(dst: Path) -> Path:
            cand = dst
            n = 1
            while str(cand) in used_dst:
                cand = dst.with_name(f"{dst.stem}_{n}{dst.suffix}")
                n += 1
            used_dst.add(str(cand))
            return cand

        used_converted_srcs: set[str] = set()
        for cluster in plan["clusters"]:
            cl_units = cluster["photos"]
            # Fingerprint over photo-level list (every original in the cluster,
            # paired JPGs included) so the DB session id derived by the
            # assembler (SessionEngine.assign_batch is photo-level) matches
            # the folder SHOOT id chosen here.
            member_photos = []
            for u in cl_units:
                if u.get("raw") is not None:
                    member_photos.append(u["raw"])
                member_photos.extend(u.get("jpgs", []))
            member_photos.sort(key=lambda c: (c.get("capture_time") or "9999-99-99 99:99:99", c.get("sha256") or ""))
            first_sha = member_photos[0]["sha256"]
            last_sha = member_photos[-1]["sha256"]
            sid, _short, _fp = allocate_session_id(first_sha, last_sha, taken)
            taken.add(sid)
            rel_dir = organized_session_rel_dir(cluster.get("started_at"), sid)
            shoot = ShootPlan(
                session_id=sid,
                rel_dir=rel_dir,
                started_at=cluster.get("started_at"),
                ended_at=cluster.get("ended_at"),
                photo_ids=[u["photo_id"] for u in cl_units],
            )
            shoots.append(shoot)
            base = self.target_root / rel_dir
            for unit in cl_units:
                raw = unit.get("raw")
                if raw is not None:
                    src: Path = raw["path"]
                    dst = unique_dst(base / "Оригиналы" / src.name)
                    if src.resolve() != dst.resolve():
                        items.append(OrganizeItem(src=src, dst=dst, kind="raw"))
                    conv = raw.get("converted_path")
                    if conv is not None and str(Path(conv).resolve()) not in used_converted_srcs:
                        # Paired RAW+JPG share one .photon_out stem output;
                        # move it exactly once (for the frame, via the RAW).
                        used_converted_srcs.add(str(Path(conv).resolve()))
                        dst_img = unique_dst(base / "Img" / Path(conv).name)
                        if Path(conv).resolve() != dst_img.resolve():
                            items.append(OrganizeItem(src=Path(conv), dst=dst_img, kind="img"))
                for jpg in unit.get("jpgs", []):
                    src = jpg["path"]
                    dst = unique_dst(base / "Img" / src.name)
                    if src.resolve() != dst.resolve():
                        items.append(OrganizeItem(src=src, dst=dst, kind="jpg"))
                    conv = jpg.get("converted_path")
                    if (
                        conv is not None
                        and Path(conv).resolve() != src.resolve()
                        and str(Path(conv).resolve()) not in used_converted_srcs
                    ):
                        used_converted_srcs.add(str(Path(conv).resolve()))
                        dst_img = unique_dst(base / "Img" / Path(conv).name)
                        if Path(conv).resolve() != dst_img.resolve():
                            items.append(OrganizeItem(src=Path(conv), dst=dst_img, kind="img"))

        plan_id = plan_id or self.journal.new_plan_id()
        result = OrganizePlan(
            plan_id=plan_id, source_root=self.source_root, target_root=self.target_root,
            items=items, shoots=shoots,
        )
        if persist:
            self.journal.create_move_plan(
                plan_id, [(str(i.src), str(i.dst), i.kind) for i in items]
            )
        return result

    # -- execution / resume -----------------------------------------------------

    def unfinished_plan(self) -> Optional[dict]:
        plan_id = self.journal.unfinished_plan_id()
        if not plan_id:
            return None
        stats = self.journal.plan_stats(plan_id)
        return {"plan_id": plan_id, **stats}

    def execute_plan(
        self,
        plan_id: Optional[str] = None,
        progress_cb: Optional[Callable[[dict], None]] = None,
        limit: Optional[int] = None,
    ) -> dict:
        """Replay PENDING rows of the plan (latest unfinished when plan_id is None)."""
        plan_id = plan_id or self.journal.unfinished_plan_id()
        if not plan_id:
            return {"plan_id": None, "moved": 0, "already_moved": 0, "errors": 0, "pending_remaining": 0}
        rows = self.journal.pending_rows(plan_id)
        total_all = self.journal.plan_stats(plan_id)["total"]

        # Same-volume validation for the whole pending remainder BEFORE moving.
        for row in rows:
            src_anchor = Path(row["src_path"]).anchor.lower()
            dst_anchor = Path(row["dst_path"]).anchor.lower()
            if src_anchor != dst_anchor:
                raise RuntimeError(
                    "Cross-volume organize is not atomic and is refused: "
                    f"{row['src_path']} -> {row['dst_path']}"
                )

        moved = already = errors = 0
        done_now = 0
        for row in rows:
            if limit is not None and moved >= limit:
                break
            src, dst = Path(row["src_path"]), Path(row["dst_path"])
            try:
                if not src.exists():
                    if dst.exists():
                        self.journal.mark_moved(plan_id, int(row["seq"]))
                        already += 1
                    else:
                        errors += 1
                    continue
                if src.resolve() == dst.resolve():
                    self.journal.mark_moved(plan_id, int(row["seq"]))
                    already += 1
                    continue
                dst.parent.mkdir(parents=True, exist_ok=True)
                os.replace(src, dst)
                self.journal.mark_moved(plan_id, int(row["seq"]))
                moved += 1
                done_now += 1
            except OSError:
                errors += 1
                continue
            if progress_cb is not None:
                progress_cb(
                    {
                        "stage": "ORGANIZE",
                        "plan_id": plan_id,
                        "done": done_now + already,
                        "total": total_all,
                        "moved": moved,
                        "errors": errors,
                    }
                )
        remaining = self.journal.plan_stats(plan_id)["pending"]
        return {
            "plan_id": plan_id,
            "moved": moved,
            "already_moved": already,
            "errors": errors,
            "pending_remaining": remaining,
        }

    def resume(self, progress_cb: Optional[Callable[[dict], None]] = None) -> dict:
        """Replay the latest unfinished plan exactly as persisted."""
        return self.execute_plan(None, progress_cb=progress_cb)
