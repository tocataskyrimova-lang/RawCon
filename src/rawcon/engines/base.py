"""Base engine interface and conversion profile definitions.

Rebuilt from photon/engines/base.py (PROFILES preserved 1-в-1).
"""

from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path
from typing import Protocol


@dataclass(frozen=True)
class EngineCapabilities:
    name: str
    input_formats: tuple[str, ...]
    output_formats: tuple[str, ...]
    supports_gpu: bool
    algorithm_version: str
    library_version: str
    limitations: str
    ready: bool


@dataclass(frozen=True)
class ProfileSpec:
    profile_id: str
    fmt: str
    ext: str
    long_edge_px: int | None
    quality: int | None
    subsampling: int | None
    effort: int = 5
    speed: int = 6
    embedded_only: bool = False


PROFILES: dict[str, ProfileSpec] = {
    "COMPACT": ProfileSpec("COMPACT", "JXL", "jxl", 2560, 75, None, effort=5),
    "BALANCED": ProfileSpec("BALANCED", "JXL", "jxl", 2560, 85, None, effort=5),
    "UNIVERSAL": ProfileSpec("UNIVERSAL", "JPEG", "jpg", 2560, 85, 2),
    "QUALITY": ProfileSpec("QUALITY", "JPEG", "jpg", 2560, 85, 0),
    "ALTERNATIVE": ProfileSpec("ALTERNATIVE", "AVIF", "avif", 2560, 60, None, speed=6),
    "INSTANT": ProfileSpec("INSTANT", "JPEG", "jpg", None, None, None, embedded_only=True),
}


class ConversionEncoder(Protocol):
    def capabilities(self) -> EngineCapabilities:
        ...

    def encode_to_file(
        self, image_rgb, target_path: Path, exif_bytes: bytes, icc_bytes: bytes, spec: ProfileSpec
    ) -> None:
        ...
