"""Photographic Discovery: rules, extensions and file classification.

Rebuilt from photon/core/discovery.py. For RawCon Stage 1 the module also
provides the light acceptance rule used by the light scanner: a raster is a
"camera JPG" iff Make or Model EXIF is present.

Optional rule overrides live in ``<config>/discovery_rules.json``:
``{"excluded_dirs": [...], "excluded_name_patterns": [...],
   "min_file_size_bytes": 15360}``.
"""

from __future__ import annotations

import json
import re
from dataclasses import dataclass, field
from pathlib import Path
from typing import Optional

RAW_EXTS = frozenset({".arw", ".cr2", ".cr3", ".dng", ".nef", ".raf", ".orf", ".rw2"})
PHOTO_RASTER_EXTS = frozenset({".jpg", ".jpeg", ".tif", ".tiff"})
NON_PRIMARY_EXTS = frozenset({".png", ".webp", ".gif", ".bmp", ".svg", ".ico"})

DEFAULT_EXCLUDED_DIRS = frozenset({
    ".git", ".photon", "__pycache__",
    "$recycle.bin", "system volume information",
    "windows", "program files", "program files (x86)", "programdata",
    "appdata", "temp", "tmp", "cache", "gpucache", "code cache",
    "node_modules", "thumbnails", "captureone",
})

DEFAULT_EXCLUDED_NAME_PATTERNS = (
    "screenshot", "скриншот", "screen shot", "wallpaper", "favicon",
    "icon", "sprite", "avatar", "banner", "thumbnail", "thumb_",
)

EDITOR_SOFTWARE_HINTS = (
    "lightroom", "photoshop", "capture one", "darktable", "rawtherapee",
    "dxo", "luminar", "gimp", "affinity", "snapseed", "acdsee",
)

GENERATIVE_AI_HINTS = (
    "midjourney", "stable diffusion", "dall-e", "dalle", "comfyui",
    "automatic1111", "novelai", "adobe firefly", "leonardo.ai", "imagen",
)

CAMERA_NAME_REGEX = re.compile(r"^(?:_?DSC|IMG|PXL|DSCF|P\d{3}|_MG_|SAM_)(\d{3,6})", re.IGNORECASE)


@dataclass
class DiscoveryRules:
    excluded_dirs: set[str] = field(default_factory=lambda: set(DEFAULT_EXCLUDED_DIRS))
    excluded_patterns: tuple[str, ...] = DEFAULT_EXCLUDED_NAME_PATTERNS
    min_file_size_bytes: int = 15360

    @classmethod
    def load(cls, config_dir: Optional[Path] = None) -> "DiscoveryRules":
        rules = cls()
        if config_dir is not None:
            rules_file = Path(config_dir) / "discovery_rules.json"
            if rules_file.exists():
                try:
                    data = json.loads(rules_file.read_text(encoding="utf-8"))
                    if isinstance(data.get("excluded_dirs"), list):
                        rules.excluded_dirs.update(str(d).lower() for d in data["excluded_dirs"])
                    if isinstance(data.get("excluded_name_patterns"), list):
                        rules.excluded_patterns = tuple(rules.excluded_patterns) + tuple(
                            str(p).lower() for p in data["excluded_name_patterns"]
                        )
                    if data.get("min_file_size_bytes") is not None:
                        rules.min_file_size_bytes = int(data["min_file_size_bytes"])
                except Exception:
                    pass  # malformed override must not break scanning
        return rules


@dataclass
class DiscoveryCandidate:
    relative_path: str
    full_path: Path
    filename: str
    file_size: int
    mtime_ns: int
    ext: str
    classification: str
    reason: str
    capture_time: Optional[str] = None
    camera_make: Optional[str] = None
    camera_model: Optional[str] = None
    camera_serial: Optional[str] = None
    frame_number: Optional[int] = None
    iso: Optional[int] = None
    software: Optional[str] = None
    width: Optional[int] = None
    height: Optional[int] = None


def extract_frame_number(filename: str) -> Optional[int]:
    stem = Path(filename).stem
    m = CAMERA_NAME_REGEX.match(stem)
    if m:
        try:
            return int(m.group(1))
        except ValueError:
            pass
    nums = re.findall(r"(\d{4,6})", stem)
    if nums:
        try:
            return int(nums[-1])
        except ValueError:
            return None
    return None


def is_excluded_path(rel_path: str, filename: str, file_size: int, rules: DiscoveryRules) -> Optional[str]:
    parts = [p.lower() for p in Path(rel_path).parts]
    for part in parts[:-1] if len(parts) > 1 else parts:
        if part in rules.excluded_dirs:
            return f"Excluded system/cache directory: {part}"
    fn_lower = filename.lower()
    for pat in rules.excluded_patterns:
        if pat and pat.lower() in fn_lower:
            return f"Excluded non-photographic filename pattern: {pat}"
    if file_size < rules.min_file_size_bytes:
        return f"File too small (<{rules.min_file_size_bytes} B: {file_size} B)"
    return None


def _exif_fields(full_path: Path) -> dict:
    """Light EXIF read via metadata.extract_metadata (exifread or Pillow)."""
    from .metadata import extract_metadata

    try:
        meta = extract_metadata(Path(full_path))
    except Exception:
        return {}
    return {
        "make": meta.camera_make,
        "model": meta.camera_model,
        "serial": meta.camera_serial,
        "capture_time": meta.capture_time,
        "iso": meta.iso,
    }


def has_camera_exif(full_path: Path) -> bool:
    """Stage-1 acceptance for JPG/TIF: Make or Model present (concept §Стадия 1)."""
    f = _exif_fields(full_path)
    return bool(f.get("make") or f.get("model"))


def classify_file(
    full_path: Path,
    rel_path: str,
    file_size: int,
    mtime_ns: int,
    rules: Optional[DiscoveryRules] = None,
) -> DiscoveryCandidate:
    """Full M2-style classification (preserved from photon/core/discovery.py)."""
    rules = rules or DiscoveryRules.load()
    full_path = Path(full_path)
    ext = full_path.suffix.lower()
    fname = full_path.name
    frame_num = extract_frame_number(fname)

    def cand(classification: str, reason: str, **kw) -> DiscoveryCandidate:
        return DiscoveryCandidate(
            relative_path=rel_path,
            full_path=full_path,
            filename=fname,
            file_size=file_size,
            mtime_ns=mtime_ns,
            ext=ext,
            classification=classification,
            reason=reason,
            frame_number=frame_num,
            **kw,
        )

    excl = is_excluded_path(rel_path, fname, file_size, rules)
    if excl:
        return cand("EXCLUDED", excl)

    if ext in NON_PRIMARY_EXTS:
        return cand("NON_PHOTOGRAPHIC", f"Non-primary graphic format ({ext}) without camera proof")

    if ext not in RAW_EXTS and ext not in PHOTO_RASTER_EXTS:
        return cand("NON_PHOTOGRAPHIC", f"Unsupported extension ({ext})")

    # EXIF (exifread details=False in the original; we read via metadata for
    # software/description hints by a direct exifread pass when available).
    make = model = software = None
    cap_time = None
    iso = None
    serial = None
    desc_tag = ""
    try:
        f = _exif_fields(full_path)
        make, model, serial = f.get("make"), f.get("model"), f.get("serial")
        cap_time, iso = f.get("capture_time"), f.get("iso")
        try:
            import exifread  # type: ignore

            with full_path.open("rb") as fh:
                tags = exifread.process_file(fh, details=False)
            software = str(tags.get("Image Software", "")).strip() or None
            desc_tag = str(tags.get("Image ImageDescription", "")).lower()
        except Exception:
            software = None
    except Exception as e:
        return cand("UNCERTAIN", f"EXIF read error: {e}")

    w = h = None
    if ext in PHOTO_RASTER_EXTS:
        try:
            from PIL import Image

            with Image.open(full_path) as im:
                w, h = im.size
        except Exception:
            w = h = None

    if ext in RAW_EXTS:
        suffix = f" [{model}]" if model else ""
        return cand(
            "CAMERA_RAW", f"Camera RAW ({ext}){suffix}",
            capture_time=cap_time, camera_make=make, camera_model=model,
            camera_serial=serial, iso=iso, software=software, width=w, height=h,
        )

    sw_lower = (software or "").lower()
    if any(ai in desc_tag or ai in sw_lower for ai in GENERATIVE_AI_HINTS):
        return cand(
            "NON_PHOTOGRAPHIC",
            f"Generative AI marker detected ({software or 'metadata'})",
            capture_time=cap_time, camera_make=make, camera_model=model,
            camera_serial=serial, iso=iso, software=software, width=w, height=h,
        )

    is_editor = any(ed in sw_lower for ed in EDITOR_SOFTWARE_HINTS)
    has_camera_exif_flag = bool(make or model) and bool(cap_time)

    if has_camera_exif_flag and is_editor:
        return cand(
            "DEVELOPED_PHOTO", f"Camera EXIF ({model}) + editor ({software})",
            capture_time=cap_time, camera_make=make, camera_model=model,
            camera_serial=serial, iso=iso, software=software, width=w, height=h,
        )
    if has_camera_exif_flag:
        return cand(
            "CAMERA_JPEG", f"Direct camera {ext.upper()} ({make or ''} {model or ''})".strip(),
            capture_time=cap_time, camera_make=make, camera_model=model,
            camera_serial=serial, iso=iso, software=software, width=w, height=h,
        )

    if CAMERA_NAME_REGEX.match(Path(fname).stem) and (w is None or max(w or 0, h or 0) >= 800):
        return cand(
            "UNCERTAIN",
            "Camera-like filename without full EXIF; manual review / session context needed",
            capture_time=cap_time, camera_make=make, camera_model=model,
            camera_serial=serial, iso=iso, software=software, width=w, height=h,
        )
    return cand(
        "UNCERTAIN", "Raster image lacks camera EXIF and shooting context",
        capture_time=cap_time, camera_make=make, camera_model=model,
        camera_serial=serial, iso=iso, software=software, width=w, height=h,
    )
