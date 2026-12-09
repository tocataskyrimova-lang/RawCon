"""LibRaw (rawpy) RAW development engine and embedded JPEG extractor.

Rebuilt from photon/engines/libraw_engine.py. rawpy is imported lazily.
"""

from __future__ import annotations

from pathlib import Path

from .base import EngineCapabilities


class LibRawEngine:
    def capabilities(self) -> EngineCapabilities:
        try:
            import rawpy

            ver = ".".join(str(x) for x in rawpy.libraw_version) if rawpy.libraw_version else "?"
            libver = f"rawpy {rawpy.__version__} / LibRaw {ver}"
            ready = True
        except Exception:
            libver = "rawpy unavailable"
            ready = False
        return EngineCapabilities(
            name="LibRawEngine",
            input_formats=("ARW",),
            output_formats=("RGB8", "EMBEDDED_JPEG"),
            supports_gpu=False,
            algorithm_version="AHD",
            library_version=libver,
            limitations="CPU-bound demosaic",
            ready=ready,
        )

    def develop_rgb(self, arw_path: Path, long_edge_px: int | None = 2560):
        import rawpy
        from PIL import Image

        with rawpy.imread(str(arw_path)) as raw:
            rgb = raw.postprocess(
                demosaic_algorithm=rawpy.DemosaicAlgorithm.AHD,
                use_camera_wb=True,
                output_color=rawpy.ColorSpace.sRGB,
                output_bps=8,
                fbdd_noise_reduction=rawpy.FBDDNoiseReductionMode.Off,
                # Half-size demosaic (~4x faster) when the target is a
                # compact preview anyway (long edge <= 2600 px).
                half_size=bool(long_edge_px and long_edge_px <= 2600),
            )
        im = Image.fromarray(rgb).convert("RGB")
        if long_edge_px:
            w, h = im.size
            cur_long = max(w, h)
            if cur_long > long_edge_px:
                scale = long_edge_px / cur_long
                im = im.resize(
                    (max(1, int(round(w * scale))), max(1, int(round(h * scale)))),
                    Image.Resampling.LANCZOS,
                )
        return im

    def extract_embedded_jpeg(self, arw_path: Path) -> bytes:
        import rawpy

        with rawpy.imread(str(arw_path)) as raw:
            thumb = raw.extract_thumb()
        return bytes(thumb.data)
