"""Derivative and archive integrity verification helpers.

Rebuilt from photon/core/integrity.py. Pillow is imported lazily so the
module stays importable in environments without it (verification itself
then reports the import error as a verification failure).
"""

from __future__ import annotations

import hashlib
from pathlib import Path


def verify_derivative_file(
    path: Path,
    expected_sha256: str | None = None,
    compute_hash: bool = False,
) -> tuple[bool, dict]:
    """Fully decode derivative image and inspect dimensions, EXIF and ICC.

    Fast identity (RawCon brief Task 1): by default the file body is NOT
    read for hashing — only existence, non-zero size (stat) and a full
    Pillow decode are checked. Pass ``compute_hash=True`` (optionally with
    ``expected_sha256``) to additionally compute and compare the digest.
    """
    p = Path(path)
    if not p.exists():
        return False, {"error": "file_missing"}
    try:
        size = p.stat().st_size
    except OSError:
        return False, {"error": "file_missing"}
    if size == 0:
        return False, {"error": "empty_file", "file_size": 0}
    info: dict = {"file_size": size, "sha256": None}
    if compute_hash:
        h = hashlib.sha256()
        with p.open("rb") as f:
            for chunk in iter(lambda: f.read(1024 * 1024), b""):
                h.update(chunk)
        sha = h.hexdigest()
        info["sha256"] = sha
        if expected_sha256 is not None and sha.lower() != str(expected_sha256).lower():
            return False, {
                **info,
                "error": "sha256_mismatch",
                "expected": expected_sha256,
                "actual": sha,
            }
    try:
        from PIL import Image

        with Image.open(p) as im:
            im.load()
            w, hgt = im.size
            has_exif = bool(im.info.get("exif"))
            icc = im.info.get("icc_profile") or b""
            has_icc = len(icc) > 0
        info.update(
            {"width": w, "height": hgt, "has_exif": has_exif, "has_icc": has_icc}
        )
        return True, info
    except Exception as e:  # noqa: BLE001 - reported as verification result
        return False, {**info, "error": str(e)}
