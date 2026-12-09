import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))

from rawcon.core.work_journal import WorkJournal


class TestWorkJournal(unittest.TestCase):
    def test_conversion_done_key(self):
        with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as td:
            j = WorkJournal(Path(td) / ".photon_work.sqlite")
            self.assertIsNone(j.is_conversion_done("a/b.jpg", 100, 5, "BALANCED|q=85"))
            j.mark_conversion_done("a/b.jpg", 100, 5, "BALANCED|q=85", "a/.photon_out/Img/b.jxl", "abc")
            row = j.is_conversion_done("a/b.jpg", 100, 5, "BALANCED|q=85")
            self.assertIsNotNone(row)
            self.assertEqual(row["output_sha256"], "abc")
            # changed input (mtime) is not done
            self.assertIsNone(j.is_conversion_done("a/b.jpg", 100, 6, "BALANCED|q=85"))

    def test_move_plan_persist_and_resume(self):
        with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as td:
            j = WorkJournal(Path(td) / ".photon_work.sqlite")
            plan_id = j.new_plan_id()
            j.create_move_plan(plan_id, [("s1", "d1", "raw"), ("s2", "d2", "img")])
            self.assertEqual(j.unfinished_plan_id(), plan_id)
            self.assertEqual(len(j.pending_rows(plan_id)), 2)
            j.mark_moved(plan_id, 0)
            stats = j.plan_stats(plan_id)
            self.assertEqual(stats, {"plan_id": plan_id, "total": 2, "moved": 1, "pending": 1})
            self.assertEqual([r["src_path"] for r in j.pending_rows()], ["s2"])
            j.mark_moved(plan_id, 1)
            self.assertIsNone(j.unfinished_plan_id())


if __name__ == "__main__":
    unittest.main()
