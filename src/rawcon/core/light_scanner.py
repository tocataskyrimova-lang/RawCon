"""Stage-1 light scanner: inventory without hashing.

New RawCon component. Walks a source tree pruning excluded directories,
collects RAW files as-is and JPG/TIF only when they carry camera EXIF
(Make/Model), then summarises by camera and builds a RAW directory tree
with own + recursive counters. No SHA-256, no writes to the archive DB —
that is Stage 3's job.
"""

from __future__ import annotations

import os
import stat
from dataclasses import dataclass, field
from pathlib import Path
from typing import Callable, Optional

from .discovery import (
    PHOTO_RASTER_EXTS,
    RAW_EXTS,
    DiscoveryRules,
    extract_frame_number,
)
from .metadata import extract_metadata
from .sessions import _parse_dt

FILE_ATTRIBUTE_REPARSE_POINT = 1024
# "img" is pruned on Stage 1 so already-converted outputs in <dir>/Img/
# are never rescanned as inputs (RawCon brief Task 2.4).
SKIP_DIR_NAMES = {".photon_out", ".photon", "img"}


def is_organized_img_dir(img_dir: Path) -> bool:
    """True for an organized ``<shoot>/Img`` dir (sibling ``Оригиналы/`` exists)."""
    p = Path(img_dir)
    return p.name.lower() == "img" and (p.parent / "Оригиналы").exists()


def _is_reparse_point(path: Path) -> bool:
    try:
        st = os.lstat(path)
    except OSError:
        return False
    attrs = getattr(st, "st_file_attributes", 0)
    if attrs and attrs & FILE_ATTRIBUTE_REPARSE_POINT:
        return True
    return stat.S_ISLNK(st.st_mode)


@dataclass
class LightFile:
    path: Path
    rel_path: str  # POSIX, relative to the scanned root
    size: int
    mtime_ns: int
    ext: str
    kind: str  # "RAW" | "JPG"
    camera_make: Optional[str] = None
    camera_model: Optional[str] = None
    capture_time: Optional[str] = None
    frame_number: Optional[int] = None


@dataclass
class CameraSummary:
    make: str
    model: str
    counts: dict = field(default_factory=lambda: {"ARW": 0, "CR2": 0, "OTHER_RAW": 0, "JPG": 0})
    shoots_estimate: int = 0


@dataclass
class DirNode:
    rel_path: str  # "." for root
    path: Path
    own_raw_count: int = 0
    own_raw_bytes: int = 0
    recursive_raw_count: int = 0
    recursive_raw_bytes: int = 0
    children: list["DirNode"] = field(default_factory=list)

    def to_dict(self) -> dict:
        return {
            "rel_path": self.rel_path,
            "path": str(self.path),
            "own_raw_count": self.own_raw_count,
            "own_raw_bytes": self.own_raw_bytes,
            "recursive_raw_count": self.recursive_raw_count,
            "recursive_raw_bytes": self.recursive_raw_bytes,
            "children": [c.to_dict() for c in self.children],
        }


@dataclass
class LightScanResult:
    source_root: Path
    files: list[LightFile] = field(default_factory=list)
    rejected_jpgs: int = 0
    excluded_files: int = 0
    access_errors: int = 0
    dirs_seen: int = 0
    cameras: dict[tuple[str, str], CameraSummary] = field(default_factory=dict)
    raw_tree: Optional[DirNode] = None

    def camera_summaries(self) -> list[CameraSummary]:
        return sorted(self.cameras.values(), key=lambda c: (-sum(c.counts.values()), c.make, c.model))


def _estimate_shoots(times: list, gap_minutes: int = 90) -> int:
    dts = sorted(t for t in (_parse_dt(t) for t in times) if t is not None)
    if not dts:
        return 0
    shoots = 1
    for prev, cur in zip(dts, dts[1:]):
        if (cur - prev).total_seconds() / 60.0 > gap_minutes:
            shoots += 1
    return shoots


def scan_light(
    source_root: Path,
    rules: Optional[DiscoveryRules] = None,
    config_dir: Optional[Path] = None,
    gap_minutes: int = 90,
    progress_cb: Optional[Callable[[dict], None]] = None,
    stop_event=None,
    pause_event=None,
) -> LightScanResult:
    """Light Stage-1 inventory of ``source_root`` (read-only, no hashing)."""
    rules = rules or DiscoveryRules.load(config_dir)
    root = Path(source_root).resolve()
    if not root.exists():
        raise FileNotFoundError(f"Source directory does not exist: {root}")

    result = LightScanResult(source_root=root)
    # rel_path (posix) -> DirNode for every directory that contains RAW (directly or below)
    nodes: dict[str, DirNode] = {}

    def node_for(rel: str) -> DirNode:
        if rel not in nodes:
            nodes[rel] = DirNode(rel_path=rel, path=root if rel == "." else root / rel)
        return nodes[rel]

    cam_times: dict[tuple[str, str], list] = {}

    def on_error(err: OSError) -> None:
        result.access_errors += 1

    for dirpath, dirs, files in os.walk(root, topdown=True, followlinks=False, onerror=on_error):
        if stop_event is not None and stop_event.is_set():
            break
        if pause_event is not None:
            pause_event.wait()
        result.dirs_seen += 1
        dpath = Path(dirpath)

        kept: list[str] = []
        for d in sorted(dirs):
            if d.lower() in SKIP_DIR_NAMES or d.lower() in rules.excluded_dirs:
                result.excluded_files += 1
                continue
            if _is_reparse_point(dpath / d):
                result.excluded_files += 1
                continue
            kept.append(d)
        dirs[:] = kept

        try:
            rel_dir = dpath.relative_to(root).as_posix()
        except ValueError:
            rel_dir = "."
        if rel_dir == ".":
            rel_dir = "."

        for fname in sorted(files):
            if stop_event is not None and stop_event.is_set():
                break
            fpath = dpath / fname
            ext = fpath.suffix.lower()
            is_raw = ext in RAW_EXTS
            is_raster = ext in PHOTO_RASTER_EXTS
            if not is_raw and not is_raster:
                continue
            try:
                st = fpath.stat()
            except OSError:
                result.access_errors += 1
                continue
            if st.st_size < rules.min_file_size_bytes and not is_raw:
                result.excluded_files += 1
                continue

            rel_path = fpath.relative_to(root).as_posix()
            frame_num = extract_frame_number(fname)

            if is_raw:
                lf = LightFile(
                    path=fpath, rel_path=rel_path, size=st.st_size,
                    mtime_ns=st.st_mtime_ns, ext=ext, kind="RAW",
                    frame_number=frame_num,
                )
                # Light metadata only for camera summary / shoot estimate.
                try:
                    meta = extract_metadata(fpath)
                    lf.camera_make = meta.camera_make
                    lf.camera_model = meta.camera_model
                    lf.capture_time = meta.capture_time
                except Exception:
                    pass
                result.files.append(lf)
                node = node_for(rel_dir)
                node.own_raw_count += 1
                node.own_raw_bytes += st.st_size
            else:
                # JPG/TIF: accept only with camera EXIF (Make/Model).
                try:
                    meta = extract_metadata(fpath)
                except Exception:
                    result.rejected_jpgs += 1
                    continue
                if not (meta.camera_make or meta.camera_model):
                    result.rejected_jpgs += 1
                    continue
                lf = LightFile(
                    path=fpath, rel_path=rel_path, size=st.st_size,
                    mtime_ns=st.st_mtime_ns, ext=ext, kind="JPG",
                    camera_make=meta.camera_make, camera_model=meta.camera_model,
                    capture_time=meta.capture_time, frame_number=frame_num,
                )
                result.files.append(lf)

            key = ((lf.camera_make or "").strip(), (lf.camera_model or "").strip())
            if key != ("", ""):
                cs = result.cameras.setdefault(key, CameraSummary(make=key[0], model=key[1]))
                if lf.kind == "RAW":
                    bucket = "ARW" if lf.ext == ".arw" else "CR2" if lf.ext == ".cr2" else "OTHER_RAW"
                else:
                    bucket = "JPG"
                cs.counts[bucket] = cs.counts.get(bucket, 0) + 1
                if lf.capture_time:
                    cam_times.setdefault(key, []).append(lf.capture_time)

            if progress_cb is not None and len(result.files) % 200 == 0:
                progress_cb({"stage": "SCAN", "dir": str(dpath), "files": len(result.files)})

    for (make, model), times in cam_times.items():
        if (make, model) in result.cameras:
            result.cameras[(make, model)].shoots_estimate = _estimate_shoots(times, gap_minutes)

    # Build RAW tree: only ancestors of RAW-containing dirs, with rollups.
    if nodes:
        # ensure ancestors of every own-node exist so the tree is connected
        for rel in list(nodes.keys()):
            if rel == ".":
                continue
            parts = Path(rel).parts
            for i in range(1, len(parts)):
                node_for(Path(*parts[:i]).as_posix())
        root_node = node_for(".")
        for rel, node in nodes.items():
            if rel == ".":
                continue
            parent_rel = Path(rel).parent.as_posix()
            if parent_rel == "." and rel.count("/") == 0:
                parent_rel = "."
            elif str(Path(rel).parent) == ".":
                parent_rel = "."
            parent = nodes.get(parent_rel) or root_node
            if node not in parent.children:
                parent.children.append(node)
        for c in root_node.children:
            pass

        def rollup(n: DirNode) -> tuple[int, int]:
            rc, rb = n.own_raw_count, n.own_raw_bytes
            for ch in n.children:
                cc, cb = rollup(ch)
                rc += cc
                rb += cb
            n.recursive_raw_count, n.recursive_raw_bytes = rc, rb
            return rc, rb

        def sort_children(n: DirNode) -> None:
            n.children.sort(key=lambda c: c.rel_path)
            for ch in n.children:
                sort_children(ch)

        rollup(root_node)
        sort_children(root_node)
        result.raw_tree = root_node

    if progress_cb is not None:
        progress_cb({"stage": "SCAN_DONE", "files": len(result.files), "rejected_jpgs": result.rejected_jpgs})
    return result
