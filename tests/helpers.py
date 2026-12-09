"""Shared test helpers (not a test module)."""

from __future__ import annotations

import os
import sys
from datetime import datetime, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))


def set_mtime(path: Path, dt: datetime) -> None:
    ts = dt.replace(tzinfo=timezone.utc).timestamp()
    os.utime(path, (ts, ts))


def make_jpg(path: Path, make="Canon", model="EOS R5", dt_str="2026:01:15 10:00:00", size=(480, 320)):
    """Create a JPG with IFD0 EXIF (Make/Model/DateTime) via Pillow.

    Noise content keeps the file above the 15 KiB discovery minimum.
    """
    from PIL import Image, ImageDraw

    path.parent.mkdir(parents=True, exist_ok=True)
    im = Image.effect_noise(size, 80).convert("RGB")
    draw = ImageDraw.Draw(im)
    draw.rectangle([0, 0, size[0] // 2, size[1] // 2], fill=(120, 80, 40))
    exif = im.getexif()
    if make:
        exif[271] = make
    if model:
        exif[272] = model
    exif[306] = dt_str  # DateTime (IFD0) -> metadata "Image DateTime"/"DateTime"
    im.save(path, "JPEG", exif=exif.tobytes())
    return path


def make_raw(path: Path, dt: datetime | None = None, payload: bytes = b"FAKE-RAW-DATA"):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(payload * 64)
    if dt is not None:
        set_mtime(path, dt)
    return path
