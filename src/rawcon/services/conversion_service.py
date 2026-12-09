"""Stage-1 selective conversion service.

Rebuilt from the QuickCompress/Publisher logic of PHOTON ARCHIVE with the
RawCon changes: outputs land in ``<source_dir>/.photon_out/Img/`` next to the
originals, resume is driven by the local work journal (not by file
existence alone), writes are atomic (tmp → verify → os.replace), and the
raster path now applies EXIF orientation + ICC→sRGB conversion.
"""

from __future__ import annotations

import io
import os
import threading
import time
import uuid
from dataclasses import dataclass, replace
from pathlib import Path
from typing import Callable, Optional

from ..core.discovery import RAW_EXTS
from ..core.integrity import verify_derivative_file
from ..core.metadata import build_derivative_exif, extract_metadata
from ..core.work_journal import WorkJournal, work_journal_path
from ..engines.avif_engine import AvifEngine
from ..engines.base import PROFILES, ProfileSpec
from ..engines.jpeg_engine import JpegEngine
from ..engines.jxl_engine import JxlEngine
from ..engines.libraw_engine import LibRawEngine
from ..engines.scheduler import AdaptiveScheduler, SchedulerConfig

_SRGB_ICC: Optional[bytes] = None


def srgb_icc() -> bytes:
    global _SRGB_ICC
    if _SRGB_ICC is None:
        from PIL import ImageCms

        # createProfile returns the core CmsProfile in current Pillow;
        # wrap it to get the public ImageCmsProfile with tobytes().
        core = ImageCms.createProfile("sRGB")
        _SRGB_ICC = ImageCms.ImageCmsProfile(core).tobytes()
    return _SRGB_ICC


def convert_raster_to_srgb(im):
    """Apply EXIF orientation and convert embedded ICC profile to sRGB.

    Ported from QuickCompressService.convert_raster_to_srgb (the main
    PHOTON publisher lacked both steps).
    """
    from PIL import Image, ImageCms, ImageOps

    im = ImageOps.exif_transpose(im)
    if im.mode not in ("RGB", "RGBA", "L"):
        im = im.convert("RGB")
    icc = im.info.get("icc_profile") if hasattr(im, "info") else None
    if icc:
        try:
            src_prof = ImageCms.ImageCmsProfile(io.BytesIO(icc))
            return ImageCms.profileToProfile(
                im,
                src_prof,
                ImageCms.ImageCmsProfile(io.BytesIO(srgb_icc())),
                renderingIntent=ImageCms.Intent.PERCEPTUAL,
                outputMode=im.mode,
            )
        except Exception:
            pass
    if im.mode == "L":
        return im
    return im.convert("RGB")


def _resize_long_edge(im, long_edge_px: Optional[int]):
    from PIL import Image

    if not long_edge_px:
        return im
    w, h = im.size
    cur = max(w, h)
    if cur <= long_edge_px:
        return im
    scale = long_edge_px / cur
    return im.resize(
        (max(1, int(round(w * scale))), max(1, int(round(h * scale)))),
        Image.Resampling.LANCZOS,
    )


@dataclass
class ConversionStats:
    converted: int = 0
    skipped_done: int = 0
    errors: int = 0
    bytes_in: int = 0
    bytes_out: int = 0
    elapsed_sec: float = 0.0
    fps: float = 0.0
    error_messages: list = None  # type: ignore[assignment]

    def __post_init__(self):
        if self.error_messages is None:
            self.error_messages = []

    def to_dict(self) -> dict:
        return {
            "converted": self.converted,
            "skipped_done": self.skipped_done,
            "errors": self.errors,
            "bytes_in": self.bytes_in,
            "bytes_out": self.bytes_out,
            "elapsed_sec": round(self.elapsed_sec, 3),
            "fps": round(self.fps, 2),
            "error_messages": self.error_messages[:20],
        }


class ConversionService:
    """Batch-converts selected files into ``.photon_out/Img/`` next to originals."""

    def __init__(self, source_root: Path, journal: Optional[WorkJournal] = None):
        self.source_root = Path(source_root).resolve()
        self.journal = journal or WorkJournal(work_journal_path(self.source_root))
        self.libraw = LibRawEngine()
        self.encoders = {"JPEG": JpegEngine(), "JXL": JxlEngine(), "AVIF": AvifEngine()}

    # -- helpers ---------------------------------------------------------------

    @staticmethod
    def out_dir_for(src_file: Path) -> Path:
        return Path(src_file).parent / ".photon_out" / "Img"

    @staticmethod
    def make_spec(profile_id: str, quality: Optional[int] = None, long_edge_px: Optional[int] = None) -> ProfileSpec:
        if profile_id not in PROFILES:
            raise ValueError(f"Unknown profile: {profile_id}")
        spec = PROFILES[profile_id]
        if quality is not None or long_edge_px is not None:
            spec = replace(
                spec,
                quality=spec.quality if quality is None else quality,
                long_edge_px=spec.long_edge_px if long_edge_px is None else long_edge_px,
            )
        return spec

    @staticmethod
    def profile_sig(spec: ProfileSpec) -> str:
        return f"{spec.profile_id}|q={spec.quality}|le={spec.long_edge_px}|sub={spec.subsampling}"

    def _cleanup_tmp(self, out_dirs: set[Path]) -> int:
        cleaned = 0
        for d in out_dirs:
            if not d.exists():
                continue
            for p in d.glob(".*.tmp"):
                try:
                    p.unlink()
                    cleaned += 1
                except OSError:
                    pass
        return cleaned

    # -- main entry ------------------------------------------------------------

    def convert_files(
        self,
        files,
        profile_id: str = "BALANCED",
        quality: Optional[int] = None,
        long_edge_px: Optional[int] = None,
        progress_cb: Optional[Callable[[dict], None]] = None,
        scheduler: Optional[AdaptiveScheduler] = None,
    ) -> dict:
        from PIL import Image

        spec = self.make_spec(profile_id, quality=quality, long_edge_px=long_edge_px)
        sig = self.profile_sig(spec)
        sched = scheduler or AdaptiveScheduler(SchedulerConfig(mode="AUTO", max_workers=0))
        sched.check_free_space(self.source_root)

        stats = ConversionStats(error_messages=[])
        lock = threading.Lock()
        t0 = time.perf_counter()
        total = 0
        processed = 0

        tasks = []
        out_dirs: set[Path] = set()
        for item in files:
            src = Path(getattr(item, "path", None) or (item.get("path") if isinstance(item, dict) else item))
            if not src.exists():
                with lock:
                    stats.errors += 1
                    stats.error_messages.append(f"missing: {src}")
                continue
            try:
                rel = src.resolve().relative_to(self.source_root).as_posix()
            except ValueError:
                rel = src.name
            st = src.stat()
            out_path = self.out_dir_for(src) / f"{src.stem}.{spec.ext.lstrip('.')}"
            out_dirs.add(out_path.parent)
            total += 1
            done_row = self.journal.is_conversion_done(rel, st.st_size, st.st_mtime_ns, sig)
            if done_row is not None and out_path.exists():
                with lock:
                    stats.skipped_done += 1
                    stats.bytes_in += st.st_size
                    try:
                        stats.bytes_out += out_path.stat().st_size
                    except OSError:
                        pass
                    processed += 1
                continue
            tasks.append(
                {"src": src, "rel": rel, "size": st.st_size, "mtime_ns": st.st_mtime_ns, "out_path": out_path}
            )

        self._cleanup_tmp(out_dirs)
        if progress_cb is not None:
            progress_cb({"stage": "CONVERT", "done": processed, "total": total, "converted": stats.converted, "skipped": stats.skipped_done, "errors": stats.errors})

        encoder = self.encoders[spec.fmt]

        def _process_one(task: dict) -> None:
            nonlocal processed
            if sched.is_stopped:
                return
            sched.wait_if_paused()
            if sched.is_stopped:
                return
            src: Path = task["src"]
            out_path: Path = task["out_path"]
            tmp_file = None
            try:
                out_path.parent.mkdir(parents=True, exist_ok=True)
                tmp_file = out_path.parent / f".{src.stem}.{uuid.uuid4().hex[:8]}.tmp"
                meta = extract_metadata(src)
                exif_b = build_derivative_exif(meta) or b""
                if src.suffix.lower() in RAW_EXTS:
                    if spec.embedded_only:
                        tmp_file.write_bytes(self.libraw.extract_embedded_jpeg(src))
                    else:
                        im = self.libraw.develop_rgb(src, long_edge_px=spec.long_edge_px)
                        encoder.encode_to_file(im, tmp_file, exif_b, srgb_icc(), spec)
                else:
                    with Image.open(src) as rim:
                        im = _resize_long_edge(convert_raster_to_srgb(rim), spec.long_edge_px)
                        encoder.encode_to_file(im, tmp_file, exif_b, srgb_icc(), spec)
                ok, info = verify_derivative_file(tmp_file)
                if not ok:
                    raise RuntimeError(f"Output verification failed: {info}")
                os.replace(tmp_file, out_path)
                tmp_file = None
                try:
                    out_rel = out_path.resolve().relative_to(self.source_root).as_posix()
                except ValueError:
                    out_rel = out_path.as_posix()
                self.journal.mark_conversion_done(
                    task["rel"], task["size"], task["mtime_ns"], sig, out_rel, info.get("sha256")
                )
                with lock:
                    stats.converted += 1
                    stats.bytes_in += task["size"]
                    stats.bytes_out += int(info.get("file_size", 0))
                    processed += 1
            except Exception as e:  # noqa: BLE001 - counted, batch continues
                with lock:
                    stats.errors += 1
                    if len(stats.error_messages) < 20:
                        stats.error_messages.append(f"{src.name}: {e}")
                    processed += 1
            finally:
                if tmp_file is not None:
                    try:
                        tmp_file.unlink(missing_ok=True)
                    except OSError:
                        pass
            if progress_cb is not None:
                with lock:
                    snapshot = {"stage": "CONVERT", "done": processed, "total": total, "converted": stats.converted, "skipped": stats.skipped_done, "errors": stats.errors}
                progress_cb(snapshot)

        if tasks:
            sched.run_bounded(tasks, _process_one)

        stats.elapsed_sec = time.perf_counter() - t0
        if stats.elapsed_sec > 0:
            stats.fps = stats.converted / stats.elapsed_sec
        return stats.to_dict()
