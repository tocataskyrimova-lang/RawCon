import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))

from rawcon.core.associations import associate, score_pair
from rawcon.core.sessions import allocate_session_id, compute_session_fingerprint, plan_sessions


def photo(pid, sha, time):
    return {"photo_id": pid, "sha256": sha, "capture_time": time}


class TestSessionsPure(unittest.TestCase):
    def test_fingerprint_stable_and_allocate(self):
        a = "a" * 64
        b = "b" * 64
        fp1 = compute_session_fingerprint(a, b)
        self.assertEqual(fp1, compute_session_fingerprint(a, b))
        self.assertNotEqual(fp1, compute_session_fingerprint(b, a))
        sid, short, fp = allocate_session_id(a, b, set())
        self.assertTrue(sid.startswith("SHOOT_"))
        self.assertEqual(len(short), 8)
        self.assertEqual("SHOOT_" + short, sid)
        # collision lengthens
        sid2, short2, _ = allocate_session_id(a, b, {sid, short})
        self.assertEqual(len(short2), 10)

    def test_gap_clustering_90min(self):
        photos = [
            photo("P1", "1" * 64, "2026-01-15 10:00:00"),
            photo("P2", "2" * 64, "2026-01-15 11:29:00"),  # +89 min: same
            photo("P3", "3" * 64, "2026-01-15 13:00:00"),  # +91 min: new
            photo("P4", "4" * 64, None),  # undated
        ]
        plan = plan_sessions(photos, gap_minutes=90)
        clusters = plan["clusters"]
        self.assertEqual(len(clusters), 3)
        self.assertEqual([p["photo_id"] for p in clusters[0]["photos"]], ["P1", "P2"])
        self.assertFalse(clusters[0]["is_unknown_date"])
        self.assertTrue(clusters[2]["is_unknown_date"])

    def test_bridge_merge_proposal(self):
        existing = [
            {"session_id": "SHOOT_AAAAAAAA", "status": "ACTIVE", "started_at": "2026-01-15 09:00:00", "ended_at": "2026-01-15 10:00:00"},
            {"session_id": "SHOOT_BBBBBBBB", "status": "ACTIVE", "started_at": "2026-01-15 12:00:00", "ended_at": "2026-01-15 13:00:00"},
        ]
        photos = [photo("PX", "9" * 64, "2026-01-15 11:00:00")]  # within 90 of both
        plan = plan_sessions(photos, gap_minutes=90, existing_sessions=existing)
        self.assertEqual(len(plan["merge_proposals"]), 1)
        mp = plan["merge_proposals"][0]
        self.assertEqual(mp.left_session_id, "SHOOT_AAAAAAAA")
        self.assertEqual(mp.right_session_id, "SHOOT_BBBBBBBB")
        self.assertEqual(mp.bridged_photo_ids, ["PX"])


class TestAssociationsPure(unittest.TestCase):
    def test_score_stem_dt_model(self):
        raw = {"filename": "DSC0001.ARW", "capture_time": "2026-01-15 10:00:00", "camera_model": "ILCE-7M3", "frame_number": 1}
        jpg = {"filename": "DSC0001.jpg", "capture_time": "2026-01-15 10:00:01", "camera_model": "ILCE-7M3", "frame_number": 1}
        conf, reasons = score_pair(raw, jpg)
        self.assertAlmostEqual(conf, 1.0)
        self.assertIn("matching_stem", reasons)

    def test_score_frame_number_path(self):
        raw = {"filename": "DSC0001.ARW", "capture_time": "2026-01-15 10:00:00", "camera_model": "ILCE-7M3", "frame_number": 42}
        jpg = {"filename": "IMG0042.jpg", "capture_time": "2026-01-15 10:00:00", "camera_model": None, "frame_number": 42}
        conf, reasons = score_pair(raw, jpg)
        self.assertAlmostEqual(conf, 0.9)  # 0.4 frame + 0.4 dt + 0.1 compatible(unknown model)
        self.assertIn("matching_frame_number", reasons)

    def test_associate_and_tie_skip(self):
        def cand(pid, fname, cls, model="M1"):
            return {
                "photo_id": pid, "filename": fname, "classification": cls,
                "capture_time": "2026-01-15 10:00:00", "camera_model": model, "frame_number": 1,
            }

        raw1 = cand("PHO_RAW1", "DSC0001.ARW", "CAMERA_RAW")
        jpg1 = cand("PHO_JPG1", "DSC0001.jpg", "CAMERA_JPEG")
        assoc = associate([raw1, jpg1])
        self.assertEqual(len(assoc), 1)
        self.assertEqual(assoc[0]["raw_photo_id"], "PHO_RAW1")
        self.assertEqual(jpg1.get("paired_raw_photo_id"), "PHO_RAW1")

        # Two equally good RAWs for one JPG -> ambiguous, no link.
        raw2 = cand("PHO_RAW2", "DSC0001.ARW", "CAMERA_RAW")
        jpgx = cand("PHO_JPGX", "DSC0001.jpg", "CAMERA_JPEG")
        assoc2 = associate([raw1, raw2, jpgx])
        self.assertEqual(assoc2, [])


if __name__ == "__main__":
    unittest.main()
