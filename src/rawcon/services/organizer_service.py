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

import hashlib
import os
import re
import uuid
from dataclasses import dataclass, field
from pathlib import Path
from typing import Callable, Optional

from ..core.archive_tree import organized_session_rel_dir
from ..core.associations import associate
from ..core.discovery import PHOTO_RASTER_EXTS, RAW_EXTS, DiscoveryRules, extract_frame_number
from ..core.identity import make_photo_id_from_stat, stat_digest
from ..core.light_scanner import _is_reparse_point, is_organized_img_dir
from ..core.metadata import extract_metadata
from ..core.sessions import plan_sessions
from ..core.work_journal import WorkJournal, work_journal_path

_CONVERTED_EXTS = (".jxl", ".jpg", ".jpeg", ".avif", ".tif", ".tiff", ".png")
_SHOOT_RE = re.compile(r"(SHOOT_[A-Za-z0-9_]+)")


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
                if d.lower() in {".photon_out", ".photon"} or d.lower() in self.rules.excluded_dirs:
                    continue
                # Stage-1 output Img/ is not an originals source, unless it is
                # already an organized <shoot>/Img (sibling Оригиналы/).
                if d.lower() == "img" and not is_organized_img_dir(dpath / d):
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
                # Fast identity WITHOUT reading the file body:
                # (relative_path, size, mtime_ns) -> blake2b stat digest.
                try:
                    rel_path = fpath.resolve().relative_to(self.source_root).as_posix()
                except ValueError:
                    rel_path = fpath.name
                kind = "RAW" if is_raw else "JPG"
                out.append(
                    {
                        "path": fpath,
                        "rel_path": rel_path,
                        "filename": fname,
                        "ext": ext,
                        "kind": kind,
                        "classification": "CAMERA_RAW" if is_raw else "CAMERA_JPEG",
                        "size": st.st_size,
                        "mtime_ns": st.st_mtime_ns,
                        "identity_key": stat_digest(rel_path, st.st_size, st.st_mtime_ns),
                        "photo_id": make_photo_id_from_stat(rel_path, st.st_size, st.st_mtime_ns),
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

    @staticmethod
    def _allocate_shoot_id(first: dict, taken: set[str]) -> str:
        """SHOOT_<YYYYMMDD>_<HHMM>_<4hex>; seed = camera_model|capture|stem."""
        ct = str(first.get("capture_time") or "")
        yyyymmdd = ct[:10].replace("-", "") or "00000000"
        hhmm = ct[11:16].replace(":", "") or "0000"
        seed = f"{first.get('camera_model') or ''}|{ct}|{Path(str(first.get('filename', ''))).stem}"
        hex4 = hashlib.blake2b(seed.encode("utf-8"), digest_size=2).hexdigest().upper()
        base = f"SHOOT_{yyyymmdd}_{hhmm}_{hex4}"
        sid = base
        n = 2
        while sid in taken:
            sid = f"{base}_{n}"
            n += 1
        taken.add(sid)
        return sid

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
                    "identity_key": c["identity_key"],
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
                        "identity_key": c["identity_key"],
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
            # SHOOT id from the earliest member photo's stat seed — no content
            # hashing: SHOOT_<YYYYMMDD>_<HHMM>_<4hex of blake2b(seed)>.
            member_photos = []
            for u in cl_units:
                if u.get("raw") is not None:
                    member_photos.append(u["raw"])
                member_photos.extend(u.get("jpgs", []))
            member_photos.sort(
                key=lambda c: (
                    c.get("capture_time") or "9999-99-99 99:99:99",
                    c.get("identity_key") or c.get("photo_id") or "",
                )
            )
            sid = self._allocate_shoot_id(member_photos[0], taken)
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
                        # Paired RAW+JPG share one Img/ stem output;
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
