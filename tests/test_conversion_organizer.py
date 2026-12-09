import sys
import tempfile
import unittest
from datetime import datetime
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
sys.path.insert(0, str(Path(__file__).resolve().parent))

from helpers import make_jpg, make_raw

from rawcon.services.conversion_service import ConversionService
from rawcon.services.organizer_service import OrganizerService


class TestConversionResume(unittest.TestCase):
    def test_convert_jpg_to_img_and_skip_second_run(self):
        with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as td:
            root = Path(td) / "src"
            jpg = make_jpg(root / "a" / "IMG001.jpg")
            svc = ConversionService(root)
            stats1 = svc.convert_files([jpg], profile_id="UNIVERSAL")
            self.assertEqual(stats1["converted"], 1, stats1)
            self.assertEqual(stats1["errors"], 0, stats1)
            out = root / "a" / "Img" / "IMG001.jpg"
            self.assertTrue(out.exists())
            self.assertGreater(out.stat().st_size, 0)

            svc2 = ConversionService(root)
            stats2 = svc2.convert_files([jpg], profile_id="UNIVERSAL")
            self.assertEqual(stats2["converted"], 0, stats2)
            self.assertEqual(stats2["skipped_done"], 1, stats2)


class TestOrganizerResume(unittest.TestCase):
    def test_plan_persisted_and_resumed_with_same_shoot_ids(self):
        with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as td:
            root = Path(td) / "src"
            t10 = datetime(2026, 1, 15, 10, 0)
            t1030 = datetime(2026, 1, 15, 10, 30)
            t13 = datetime(2026, 1, 15, 13, 0)
            make_raw(root / "x" / "DSC0001.ARW", dt=t10)
            make_jpg(root / "x" / "DSC0001.jpg", dt_str="2026:01:15 10:00:00")
            make_jpg(root / "x" / "DSC0002.jpg", dt_str="2026:01:15 10:30:00")
            make_jpg(root / "y" / "DSC0009.jpg", dt_str="2026:01:15 13:00:00")

            svc = OrganizerService(root, gap_minutes=90)
            plan = svc.build_plan()
            self.assertEqual(len(plan.shoots), 2, plan.to_dict())
            for shoot in plan.shoots:
                # SHOOT_<YYYYMMDD>_<HHMM>_<4hex> — no content hashing involved
                self.assertRegex(shoot.session_id, r"^SHOOT_\d{8}_\d{4}_[0-9A-F]{4}$")
            planned_dsts = {str(i.dst) for i in plan.items}
            self.assertGreater(len(plan.items), 0)

            # partial execution, then resume from the persisted plan
            part = svc.execute_plan(plan.plan_id, limit=1)
            self.assertEqual(part["moved"], 1, part)
            self.assertGreater(part["pending_remaining"], 0)

            svc2 = OrganizerService(root, gap_minutes=90)
            unfinished = svc2.unfinished_plan()
            self.assertIsNotNone(unfinished)
            self.assertEqual(unfinished["plan_id"], plan.plan_id)
            rest = svc2.resume()
            self.assertEqual(rest["pending_remaining"], 0, rest)

            # all planned destinations now exist, SHOOT ids unchanged
            for dst in planned_dsts:
                self.assertTrue(Path(dst).exists(), dst)
            shoot_dirs = sorted(p.name for p in root.glob("2026/01/*SHOOT_*") if p.is_dir())
            self.assertEqual(len(shoot_dirs), 2, shoot_dirs)
            raw_files = list(root.rglob("Оригиналы/*.ARW"))
            self.assertEqual(len(raw_files), 1)
            self.assertTrue(str(raw_files[0]).endswith("DSC0001.ARW"))


if __name__ == "__main__":
    unittest.main()
