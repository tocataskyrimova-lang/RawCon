"""Metadata extraction (EXIF/RAW) with capture-time priority and confidence.

Adapted from photon/core/metadata.py for RawCon §3:
- one generic extractor for ARW/CR2/other RAW and camera JPG/TIF
  (``extract_metadata``) instead of ARW-only ``extract_arw_metadata``;
- no Sony-centric defaults: missing make/model stay ``None``;
- exposure / f-number / lens / serial are preserved.
Pillow EXIF is the fallback when exifread is unavailable.
"""

from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Optional


@dataclass
class PhotoMetadata:
    capture_time: Optional[str] = None
    capture_time_source: str = "UNKNOWN_DATE"
    capture_time_confidence: str = "NONE"
    camera_make: Optional[str] = None
    camera_model: Optional[str] = None
    camera_serial: Optional[str] = None
    lens_model: Optional[str] = None
    iso: Optional[int] = None
    exposure_time: Optional[str] = None
    f_number: Optional[float] = None
    orientation: int = 1


def _parse_exif_dt(raw_str: str) -> Optional[str]:
    s = str(raw_str).strip().strip("\x00")
    for fmt in ("%Y:%m:%d %H:%M:%S", "%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S"):
        try:
            return datetime.strptime(s[:19], fmt).strftime("%Y-%m-%d %H:%M:%S")
        except ValueError:
            continue
    return None


def _tag_value(tag) -> object:
    v = getattr(tag, "values", tag)
    if isinstance(v, (list, tuple)):
        return v[0] if v else None
    return v


def _parse_ratio(tag) -> Optional[float]:
    vals = getattr(tag, "values", tag)
    if isinstance(vals, (list, tuple)):
        vals = vals[0] if vals else None
    if vals is None:
        return None
    num = getattr(vals, "num", None)
    den = getattr(vals, "den", None)
    if num is not None and den:
        try:
            return round(float(num) / float(den), 2)
        except Exception:
            return None
    try:
        return round(float(vals), 2)
    except (TypeError, ValueError):
        return None


def _format_exposure(tag) -> Optional[str]:
    vals = getattr(tag, "values", tag)
    if isinstance(vals, (list, tuple)):
        vals = vals[0] if vals else None
    if vals is None:
        return None
    num = getattr(vals, "num", None)
    den = getattr(vals, "den", None)
    if num is not None and den:
        return str(num) if den == 1 else f"{num}/{den}"
    return str(vals)


def _clean(v) -> Optional[str]:
    if v is None:
        return None
    s = str(v).strip().strip("\x00")
    return s or None


def _tags_via_exifread(path: Path) -> dict:
    import exifread  # lazy: optional dependency

    with Path(path).open("rb") as f:
        return dict(exifread.process_file(f, stop_tag="UNDEF", details=False))


def _tags_via_pillow(path: Path) -> dict:
    """Fallback: map IFD0 + ExifIFD tags to exifread-style names."""
    from PIL import Image
    from PIL.ExifTags import GPSTAGS, TAGS

    out: dict = {}
    with Image.open(path) as im:
        exif = im.getexif()
        merged = dict(exif)
        try:
            merged.update(exif.get_ifd(0x8769))  # ExifIFD
        except Exception:
            pass
        for tag_id, value in merged.items():
            name = TAGS.get(tag_id, str(tag_id))
            out[name] = value
            if tag_id == 0x8822:  # shouldn't happen; kept for clarity
                out.setdefault("EXIF ISOSpeedRatings", value)
    # Normalise JPEG/Pillow tag names to exifread names used below.
    aliases = {
        "DateTimeOriginal": "EXIF DateTimeOriginal",
        "DateTimeDigitized": "EXIF DateTimeDigitized",
        "ISOSpeedRatings": "EXIF ISOSpeedRatings",
        "ExposureTime": "EXIF ExposureTime",
        "FNumber": "EXIF FNumber",
        "BodySerialNumber": "EXIF BodySerialNumber",
        "LensModel": "EXIF LensModel",
    }
    for src, dst in aliases.items():
        if src in out and dst not in out:
            out[dst] = out[src]
    if 36867 in out:
        out.setdefault("EXIF DateTimeOriginal", out[36867])
    return out


def extract_metadata(path: Path, sidecars: Optional[list[Path]] = None) -> PhotoMetadata:
    """Read-only EXIF extraction for RAW (ARW/CR2/…) and camera JPG/TIF.

    ``sidecars`` is accepted for API compatibility with the original
    ``extract_arw_metadata``; XMP sidecars are not parsed (preserved from
    the original behaviour).
    """
    del sidecars  # XMP fallback was not implemented upstream either
    path = Path(path)
    try:
        try:
            tags = _tags_via_exifread(path)
        except ImportError:
            tags = _tags_via_pillow(path)
    except Exception:
        tags = {}

    def get(*keys: str):
        for k in keys:
            if k in tags and tags[k] not in (None, "", []):
                return tags[k]
        return None

    def get_str(*keys: str) -> Optional[str]:
        return _clean(get(*keys))

    cap_time: Optional[str] = None
    cap_source, cap_conf = "UNKNOWN_DATE", "NONE"

    raw_dt = get_str("EXIF DateTimeOriginal", "DateTimeOriginal")
    if raw_dt:
        cap_time = _parse_exif_dt(raw_dt)
        if cap_time:
            cap_source, cap_conf = "EXIF_DATETIME_ORIGINAL", "HIGH"
    if not cap_time:
        raw_dt = get_str("EXIF DateTimeDigitized", "DateTimeDigitized")
        if raw_dt:
            cap_time = _parse_exif_dt(raw_dt)
            if cap_time:
                cap_source, cap_conf = "RAW_EXIF_DIGITIZED", "MEDIUM"
    if not cap_time:
        raw_dt = get_str("Image DateTime", "DateTime")
        if raw_dt:
            cap_time = _parse_exif_dt(raw_dt)
            if cap_time:
                cap_source, cap_conf = "EXIF_DATETIME", "MEDIUM"
    if not cap_time:
        try:
            st = path.stat()
            cap_time = datetime.fromtimestamp(st.st_mtime, timezone.utc).strftime(
                "%Y-%m-%d %H:%M:%S"
            )
            cap_source, cap_conf = "FILE_MTIME", "LOW"
        except OSError:
            cap_time = None

    iso = None
    v = get("EXIF ISOSpeedRatings", "ISOSpeedRatings")
    if v is not None:
        try:
            iso = int(_tag_value(v))  # type: ignore[arg-type]
        except (TypeError, ValueError):
            try:
                iso = int(str(v).strip())
            except (TypeError, ValueError):
                iso = None

    orient = 1
    v = get("Image Orientation", "Orientation")
    if v is not None:
        try:
            orient = int(_tag_value(v))  # type: ignore[arg-type]
        except (TypeError, ValueError):
            pass

    exposure = _format_exposure(get("EXIF ExposureTime", "ExposureTime")) if get("EXIF ExposureTime", "ExposureTime") is not None else None
    fnumber = _parse_ratio(get("EXIF FNumber", "FNumber")) if get("EXIF FNumber", "FNumber") is not None else None

    return PhotoMetadata(
        capture_time=cap_time,
        capture_time_source=cap_source,
        capture_time_confidence=cap_conf,
        camera_make=get_str("Image Make", "Make"),
        camera_model=get_str("Image Model", "Model"),
        camera_serial=get_str(
            "EXIF BodySerialNumber", "MakerNote InternalSerialNumber", "SerialNumber", "BodySerialNumber"
        ),
        lens_model=get_str("EXIF LensModel", "LensModel"),
        iso=iso,
        exposure_time=exposure,
        f_number=fnumber,
        orientation=orient or 1,
    )


# Backwards-compatible alias (original name).
extract_arw_metadata = extract_metadata


def build_derivative_exif(meta: PhotoMetadata) -> Optional[bytes]:
    """Build clean EXIF payload for derivative image (Orientation=1 after rotation).

    Adapted: no SONY/UNKNOWN synthesised values — absent fields are omitted.
    Returns None when piexif is unavailable or there is nothing to write
    beyond Orientation (callers may still save without EXIF).
    """
    try:
        import piexif
    except ImportError:
        return None
    zeroth: dict = {piexif.ImageIFD.Orientation: 1}
    if meta.camera_make:
        zeroth[piexif.ImageIFD.Make] = meta.camera_make.encode("ascii", "ignore")
    if meta.camera_model:
        zeroth[piexif.ImageIFD.Model] = meta.camera_model.encode("ascii", "ignore")
    exif_ifd: dict = {}
    if meta.capture_time:
        exif_dt = meta.capture_time.replace("-", ":")
        exif_ifd[piexif.ExifIFD.DateTimeOriginal] = exif_dt.encode("ascii", "ignore")
    if meta.iso:
        exif_ifd[piexif.ExifIFD.ISOSpeedRatings] = int(meta.iso)
    if meta.lens_model:
        exif_ifd[piexif.ExifIFD.LensModel] = meta.lens_model.encode("ascii", "ignore")
    return piexif.dump({"0th": zeroth, "Exif": exif_ifd})
