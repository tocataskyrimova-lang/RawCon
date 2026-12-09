import sys
import tempfile
import threading
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))

from rawcon.core.identity import (
    ScanCancelledError,
    compute_sha256,
    compute_sha256_cancellable,
    make_asset_id,
    make_frame_id,
    make_photo_id,
)
from rawcon.core.portable import resolve_archive_root
from rawcon.core.resolver import OriginalResolver


class TestIdentity(unittest.TestCase):
    def test_sha_and_ids(self):
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "x.bin"
            p.write_bytes(b"hello photon")
            sha = compute_sha256(p)
            self.assertEqual(len(sha), 64)
            self.assertTrue(make_photo_id(sha).startswith("PHO_"))
            self.assertEqual(len(make_photo_id(sha)), 20)
            self.assertTrue(make_frame_id("seed").startswith("FRM_"))
            self.assertTrue(make_asset_id(sha, "CAMERA_RAW").startswith("AST_"))
            # deterministic
            self.assertEqual(make_photo_id(sha), make_photo_id(sha))
            self.assertNotEqual(make_asset_id(sha, "A"), make_asset_id(sha, "B"))

    def test_cancellable_stop(self):
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "x.bin"
            p.write_bytes(b"x" * 100000)
            stop = threading.Event()
            stop.set()
            with self.assertRaises(ScanCancelledError):
                compute_sha256_cancellable(p, stop_event=stop, chunk_size=1024)


class TestResolverAndPortable(unittest.TestCase):
    def test_volume_relative(self):
        rel = OriginalResolver.to_volume_relative(r"D:\\", Path(r"D:\2026\a\b.ARW"))
        self.assertEqual(rel, "2026/a/b.ARW")

    def test_scope_prefix_root_and_subdir(self):
        self.assertEqual(OriginalResolver.to_scope_prefix(r"D:\\", Path(r"D:\\")), "")
        self.assertEqual(
            OriginalResolver.to_scope_prefix(r"D:\\", Path(r"D:\2026\Trip")), "2026/Trip"
        )

    def test_explicit_root_wins(self):
        with tempfile.TemporaryDirectory() as td:
            self.assertEqual(resolve_archive_root(Path(td)), Path(td).resolve())


if __name__ == "__main__":
    unittest.main()
