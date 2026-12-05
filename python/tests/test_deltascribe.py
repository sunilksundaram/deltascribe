import tempfile
import unittest
from pathlib import Path

import deltascribe


class TestDeltascribePython(unittest.TestCase):
    def test_versioning_diff_and_gc(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            with deltascribe.Repository.init(tmp) as repo:
                svg_v1 = b'<svg width="100" height="100"><rect id="box" width="10" height="10"/></svg>'
                svg_v2 = b'<svg width="200" height="100"><rect id="box" width="20" height="10"/></svg>'

                repo.stage_bytes("drawing.svg", svg_v1)
                c1 = repo.commit("Alice", "Initial SVG")
                repo.create_tag("v1.0")

                repo.stage_bytes("drawing.svg", svg_v2)
                c2 = repo.commit("Bob", "Resize SVG")

                self.assertEqual(repo.read_file_at("v1.0", "drawing.svg"), svg_v1)
                self.assertEqual(repo.read_file_at(c2, "drawing.svg"), svg_v2)

                diff = repo.diff_file(c1, c2, "drawing.svg")
                self.assertFalse(diff["identical"])
                self.assertTrue(any(ch["location"] == "svg:id:box" for ch in diff["changes"]))

                cl = repo.changelog(c2)
                self.assertEqual(len(cl["files"]), 1)
                self.assertEqual(cl["files"][0]["path"], "drawing.svg")

                hist = repo.history_of("drawing.svg")
                self.assertEqual(len(hist), 2)
                self.assertEqual(hist[0]["kind"], "modified")
                self.assertEqual(hist[1]["kind"], "added")

                # Verify default SQLite3 metadata database indexing & querying
                self.assertEqual(repo.metadata_backend(), "sqlite3")
                rows = repo.query_changes(path="drawing.svg", category="element")
                self.assertTrue(any(r["location"] == "svg:id:box" for r in rows))

                # Verify fingerprint lookup & first-occurrence search
                fp_v1 = deltascribe.Repository.fingerprint_bytes(svg_v1)
                found_fp = repo.find_by_fingerprint(fp_v1[:12])
                self.assertEqual(len(found_fp), 1)
                self.assertEqual(found_fp[0]["commit_id"], c1)

                first_box = repo.find_first_occurrence(text_contains="box", path="drawing.svg")
                self.assertIsNotNone(first_box)
                self.assertEqual(first_box["commit_id"], c2)

                gc_report = repo.gc(pack=True)
                self.assertGreater(gc_report["packed_objects"], 0)
                self.assertEqual(repo.read_file_at("v1.0", "drawing.svg"), svg_v1)

                extracted = Path(tmp) / "out_v1.svg"
                repo.extract_file("v1.0", "drawing.svg", str(extracted))
                self.assertEqual(extracted.read_bytes(), svg_v1)

    def test_in_memory_diff(self) -> None:
        diff = deltascribe.diff_documents("txt", b"hello\nworld\n", b"hello\ndeltascribe\n")
        self.assertFalse(diff["identical"])
        self.assertEqual(len(diff["changes"]), 1)


if __name__ == "__main__":
    unittest.main()
