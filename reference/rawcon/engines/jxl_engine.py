"""JPEG XL encoder engine (pillow-jxl-plugin with verified `quality` parameter).

Rebuilt from photon/engines/jxl_engine.py.
"""

from __future__ import annotations

from pathlib import Path

from .base import EngineCapabilities, ProfileSpec


class JxlEngine:
    def capabilities(self) -> EngineCapabilities:
        try:
            import pillow_jxl  # noqa: F401

            ready = True
        except Exception:
            ready = False
        return EngineCapabilities(
            name="JxlEngine",
            input_formats=("RGB8",),
            output_formats=("JXL",),
            supports_gpu=False,
            algorithm_version="libjxl (quality-controlled)",
            library_version="pillow-jxl-plugin 1.3.8",
            limitations="Uses `quality` parameter (not `distance`); num_threads=1 to avoid oversubscription",
            ready=ready,
        )

    def encode_to_file(self, image_rgb, target_path: Path, exif_bytes: bytes, icc_bytes: bytes, spec: ProfileSpec) -> None:
        import pillow_jxl  # noqa: F401  (registers the JXL plugin)

        image_rgb.save(
            target_path,
            format="JXL",
            quality=spec.quality,
            effort=spec.effort,
            use_container=True,
            exif=exif_bytes or b"",
            icc_profile=icc_bytes or None,
            num_threads=1,
        )
