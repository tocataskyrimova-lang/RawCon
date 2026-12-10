"""JPEG encoder engine (Pillow / libjpeg-turbo). Rebuilt from photon/engines/jpeg_engine.py."""

from __future__ import annotations

from pathlib import Path

from .base import EngineCapabilities, ProfileSpec


class JpegEngine:
    def capabilities(self) -> EngineCapabilities:
        try:
            from PIL import Image

            libver = f"Pillow {Image.__version__}"
            ready = True
        except Exception:
            libver = "Pillow unavailable"
            ready = False
        return EngineCapabilities(
            name="JpegEngine",
            input_formats=("RGB8",),
            output_formats=("JPEG",),
            supports_gpu=False,
            algorithm_version="libjpeg-turbo",
            library_version=libver,
            limitations="8-bit lossy",
            ready=ready,
        )

    def encode_to_file(self, image_rgb, target_path: Path, exif_bytes: bytes, icc_bytes: bytes, spec: ProfileSpec) -> None:
        image_rgb.save(
            target_path,
            format="JPEG",
            quality=spec.quality,
            subsampling=spec.subsampling,
            optimize=True,
            exif=exif_bytes or b"",
            icc_profile=icc_bytes or None,
        )
