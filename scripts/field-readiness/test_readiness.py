import json
import os
from pathlib import Path
import tempfile
import unittest
import zipfile

from run import prepare_commander_links, verdict


class ReadinessTests(unittest.TestCase):
    def test_positive_case_evidence_and_complete_verification_required(self):
        for complete, skipped, status in [(True, 0, "verified"), (False, 0, "unconfirmed"),
                                          (True, 1, "unconfirmed")]:
            action = {"code": "ok", "cases": {"total": 1, "failed": 0, "skipped": skipped}}
            result = {"rc": 0, "timed_out": False,
                      "stdout": json.dumps({"ok": True, "complete": complete, "actions": [action]})}
            self.assertEqual(verdict(result)["status"], status)
        self.assertEqual(verdict({"timed_out": True})["status"], "timeout")

    def test_explicit_repair_rejects_unreviewed_links_and_keeps_original_tests(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            root = repo / "tests/fixtures"
            for directory in ("other-dir", "another-dir"):
                (root / directory).mkdir(parents=True)
            manifest = repo / "package.json"
            manifest.write_text(json.dumps({"scripts": {"test": "node --test && npm run check"}}))
            os.symlink("../pm", root / "other-dir/pm")
            os.symlink("../other-dir/pm", root / "another-dir/pm")
            os.symlink("/other/path", root / "pmlink")
            with self.assertRaises(ValueError):
                prepare_commander_links(repo)
            self.assertFalse((repo / "prepare-links.cjs").exists())
            (root / "pmlink").unlink()
            os.symlink("pm", root / "pmlink")
            prepare_commander_links(repo)
            cmd = json.loads(manifest.read_text())["scripts"]["test"]
            self.assertTrue(cmd.startswith("node -e "))
            self.assertTrue(cmd.endswith(" && node --test && npm run check"))
            self.assertEqual(cmd.count("symlinkSync"), 3)

    def test_published_analysis_cohorts_and_execution_evidence(self):
        reports = zipfile.Path(Path(__file__).resolve().parents[2] / "docs/benchmarks/field.zip")

        def read(name):
            text = (reports / f"field-{name}.json").read_text()
            for private in ("/Users/", "/home/", "/private/var/", "/tmp/"):
                self.assertNotIn(private, text)
            return json.loads(text)

        survey = read("adoption")
        for run, cohort, passes in (("before", "before", 22), ("after", "before", 28),
                                    ("expanded", "after", 29)):
            selected = {r["id"]: r["archive_sha256"] for r in survey[cohort]["repos"]
                        if r["adoption_tier"] == "ready_for_verify_with_test"}
            rows = read("readiness-" + run)["repos"]
            self.assertEqual(selected, {r["id"]: r["sha256"] for r in rows})
            self.assertEqual(len(rows), len(selected))
            self.assertEqual(sum(bool(r["tests"]) and all(t["ok"] for t in r["tests"])
                                 for r in rows), passes)
        after = {r["id"]: r for r in read("sample-after")["repos"]}
        self.assertEqual(after["commander"]["cold"]["failed_cases"], 2)
        self.assertEqual(after["commander"]["cold"]["status"], "unconfirmed")
        for step in ("cold", "repeat"):
            trial = after["jinja"][step]
            self.assertEqual((trial["status"], trial["non_skipped_cases"]), ("verified", 911))
        for step in ("first", "repeat"):
            trial = after["commander"]["explicit_link_repair"][step]
            self.assertEqual((trial["status"], trial["non_skipped_cases"]), ("verified", 1430))
