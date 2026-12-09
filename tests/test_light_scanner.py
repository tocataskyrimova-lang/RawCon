import sys
import tempfile
import unittest
from datetime import datetime
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
sys.path.insert(0, str(Path(__file__).resolve().parent))

from helpers import make_jpg, make_raw

from rawcon.core.light_scanner import scan_light


class TestLightScanner(unittest.TestCase):
    def test_scan_tree_and_camera_summary(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td) / "src"
            t = datetime(2026, 1, 15, 10, 0)
            make_raw(root / "2026" / "a" / "DSC0001.ARW", dt=t)
            make_raw(root / "2026" / "a" / "b" / "DSC0002.ARW", dt=t)
            make_raw(root / "Temp" / "DSC9999.ARW", dt=t)  # excluded dir
            make_jpg(root / "2026" / "a" / "IMG001.jpg", make="Canon", model="EOS R5", dt_str="2026:01:15 10:30:00")
            make_jpg(root / "2026" / "a" / "noexif.jpg", make="", model="", dt_str="2026:01:15 10:30:00")

            result = scan_light(root)
            kinds = sorted(f.kind for f in result.files)
            self.assertEqual(kinds, ["JPG", "RAW", "RAW"])
            self.assertEqual(result.rejected_jpgs, 1)
            self.assertFalse(any("Temp" in f.rel_path for f in result.files))

            # camera summary: Canon JPG counted
            canon = [c for c in result.camera_summaries() if c.make == "Canon"]
            self.assertEqual(len(canon), 1)
            self.assertEqual(canon[0].counts.get("JPG"), 1)

            # RAW tree rollups
            self.assertIsNotNone(result.raw_tree)
            self.assertEqual(result.raw_tree.recursive_raw_count, 2)
            by_rel = {}

            def collect(n):
                by_rel[n.rel_path] = n
                for ch in n.children:
                    collect(ch)

            collect(result.raw_tree)
            self.assertEqual(by_rel["2026/a"].own_raw_count, 1)
            self.assertEqual(by_rel["2026/a"].recursive_raw_count, 2)
            self.assertEqual(by_rel["2026"].recursive_raw_count, 2)


if __name__ == "__main__":
    unittest.main()
