"""AVIF encoder engine (pillow-avif-plugin). Rebuilt from photon/engines/avif_engine.py."""

from __future__ import annotations

from pathlib import Path

from .base import EngineCapabilities, ProfileSpec


class AvifEngine:
    def capabilities(self) -> EngineCapabilities:
        try:
            import pillow_avif  # noqa: F401

            ready = True
        except Exception:
            ready = False
        return EngineCapabilities(
            name="AvifEngine",
            input_formats=("RGB8",),
            output_formats=("AVIF",),
            supports_gpu=False,
            algorithm_version="AV1",
            library_version="pillow-avif-plugin 1.6.0",
            limitations="Slower CPU encoding",
            ready=ready,
        )

    def encode_to_file(self, image_rgb, target_path: Path, exif_bytes: bytes, icc_bytes: bytes, spec: ProfileSpec) -> None:
        import pillow_avif  # noqa: F401  (registers the AVIF plugin)

        image_rgb.save(
            target_path,
            format="AVIF",
            quality=spec.quality,
            speed=spec.speed,
            exif=exif_bytes or b"",
            icc_profile=icc_bytes or None,
        )
