import sqlite3
import sys
import tempfile
import unittest
from datetime import datetime
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
sys.path.insert(0, str(Path(__file__).resolve().parent))

from helpers import make_jpg, make_raw

from unittest import mock

from rawcon.services import assembler_service as asm_mod
from rawcon.services.assembler_service import AssemblerService


class TestAssembler(unittest.TestCase):
    def test_assemble_jpg_tree_and_idempotent_rerun(self):
        with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as td:
            root = Path(td) / "src"
            target = Path(td) / "PHOTON"
            t10 = datetime(2026, 1, 15, 10, 0)
            make_raw(root / "a" / "DSC0001.ARW", dt=t10)
            make_jpg(root / "a" / "DSC0001.jpg", dt_str="2026:01:15 10:00:00")
            make_jpg(root / "a" / "DSC0002.jpg", dt_str="2026:01:15 10:30:00")

            svc = AssemblerService()
            stats = svc.assemble(root, target)
            self.assertEqual(stats["errors"], 0, stats)
            self.assertEqual(stats["photos_new"], 3, stats)
            # 2 camera JPGs copied verbatim; paired RAW intentionally skipped
            self.assertEqual(stats["derivatives_copied"], 2, stats)
            self.assertTrue((target / ".photon" / "photon.db").exists())
            self.assertTrue(list((target / "PHOTO").rglob("*.jpg")))

            conn = sqlite3.connect(str(target / ".photon" / "photon.db"))
            try:
                # Identity is stat-based: stored digest must NOT equal the
                # file-content SHA-256 computed here only for contrast.
                from rawcon.core.identity import compute_sha256

                jpg_file = root / "a" / "DSC0001.jpg"
                digests = [r[0] for r in conn.execute("SELECT sha256 FROM photos")]
                self.assertNotIn(compute_sha256(jpg_file), digests)
                self.assertTrue(all(len(d) == 64 for d in digests))
                self.assertEqual(conn.execute("SELECT COUNT(*) FROM photos").fetchone()[0], 3)
                self.assertEqual(conn.execute("SELECT COUNT(*) FROM derivatives").fetchone()[0], 2)
                self.assertEqual(conn.execute("SELECT COUNT(*) FROM sessions").fetchone()[0], 1)
            finally:
                conn.close()

            stats2 = svc.assemble(root, target)
            self.assertEqual(stats2["errors"], 0, stats2)
            self.assertEqual(stats2["photos_new"], 0, stats2)
            self.assertEqual(stats2["derivatives_copied"], 0, stats2)

    def test_deploy_portable_only_when_frozen(self):
        svc = AssemblerService()
        with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as td:
            target = Path(td) / "node"
            # Not frozen (normal dev/test run): no-op.
            self.assertFalse(svc.deploy_portable(target))
            self.assertFalse((target / "RawCon.exe").exists())

            app_dir = Path(td) / "app"
            exe = app_dir / "RawCon.exe"
            exe.parent.mkdir(parents=True)
            exe.write_bytes(b"MZ-fake")
            runtime = app_dir / "runtime"
            runtime.mkdir()
            (runtime / "python314.dll").write_bytes(b"dll")
            with mock.patch.object(asm_mod, "is_frozen", return_value=True), \
                mock.patch.object(sys, "executable", str(exe)):
                self.assertTrue(svc.deploy_portable(target))
                self.assertTrue((target / "RawCon.exe").exists())
                self.assertTrue((target / "runtime" / "python314.dll").exists())
                # already in place -> nothing copied
                self.assertFalse(svc.deploy_portable(target))


if __name__ == "__main__":
    unittest.main()
