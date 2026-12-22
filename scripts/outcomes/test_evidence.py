"""Recompute the historical controls and replay the archived candidate evidence."""

import json
import zipfile
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import acceptance
import measure
import paired

REPORTS = acceptance.INVENTORY.parent
WORKFLOWS = zipfile.Path(REPORTS / "workflows.zip")


class EvidenceTests(unittest.TestCase):
    def test_release_comparisons_agree_across_platforms(self):
        def outcomes(filename, host):
            pins, rows = acceptance.read_rows(REPORTS / filename)
            offline, *checks, summary = rows
            self.assertEqual(summary["host"], host)
            self.assertEqual((offline["tests"], offline["skipped"], offline["exit"]), (26, 0, 0))
            self.assertEqual(len(checks), 104)
            result = {}
            for row in checks:
                key = row["scenario"], row["target"]
                self.assertNotIn(key, result)
                self.assertTrue(row["ok"] and row["native_agrees"], key)
                if row["test_exit"] is None:
                    self.assertEqual(row["expected"]["result"], "fetch_error")
                    self.assertIn("hash mismatch", row["error"])
                else:
                    self.assertEqual(row["test_exit"], row["native"]["exit"], key)
                result[key] = (row["release"], row["expected"], row["exit"], row["test_exit"],
                               row.get("status"), row.get("codes"), row.get("test_cache"))
            self.assertEqual(sum(r["test_exit"] is None for r in checks), 2)
            return pins["pins"], pins["sources"], result

        self.assertEqual(outcomes("outcome-compatibility.jsonl", "Darwin-arm64"),
                         outcomes("outcomes-compatibility-linux.jsonl", "Linux-aarch64"))

    def test_all_survey_archives(self):
        before, old = acceptance.read_rows(REPORTS / "outcomes-fidelity-before.jsonl")
        after, new = acceptance.read_rows(REPORTS / "outcomes-fidelity-after.jsonl")
        for key in ("manifest_sha256", "build_sha256", "selected", "machine", "platform"):
            self.assertEqual(before[key], after[key])
        self.assertEqual([r["id"] for r in old], after["selected"])
        self.assertEqual([r["id"] for r in new], after["selected"])
        inventory = json.loads(acceptance.INVENTORY.read_text())["entries"]
        acceptance.check_group(new, [e for e in inventory if e["tier"] == "survey"], "survey")
        for prev, now in zip(old, new):
            with self.subTest(repo=now["id"]):
                for key in ("rev", "sha256"):
                    self.assertEqual(prev[key], now[key])
                src = now["fidelity"]
                self.assertEqual(prev["fidelity"]["archive_tree_sha256"], src["archive_tree_sha256"])
                self.assertEqual(prev["checkout"]["sha256"], src["plain_files_sha256"])
                self.assertTrue(prev["fidelity"]["bytes_match"])
                self.assertEqual(prev["fidelity"]["mismatches"],
                                 src["archive_executables"] + now["checkout"]["symlinks"])
        self.assertEqual(sum(r["fidelity"]["matches_archive"] for r in old), 20)
        self.assertEqual(sum(r["fidelity"]["archive_executables"] for r in new), 550)
        self.assertEqual(sum(r["checkout"]["symlinks"] for r in new), 86)

    def test_git_process_counts(self):
        report = json.loads((WORKFLOWS / "outcomes-materialize.json").read_text())
        for phase, factor in [("setup", 2), ("check", 1), ("unignored", 1)]:
            before, after = [report[k]["phases"][phase] for k in ("before", "candidate")]
            self.assertEqual(before["exit"], 2 if phase == "unignored" else 0)
            self.assertEqual(after["exit"], before["exit"])
            self.assertEqual(before["check_ignore_processes"], factor * report["files"])
            self.assertEqual(after["check_ignore_processes"], factor)

    def test_each_cli_workflow_matches_native(self):
        for filename in ("outcomes-before.json", "outcomes-after.json", "outcomes-linux.json"):
            with self.subTest(filename=filename):
                doc = json.loads((WORKFLOWS / filename).read_text())
                self.assertEqual(doc["fixture_sha256"], measure.fixture_hash())
                self.assertEqual(doc["summary"], measure.summarize(doc["runs"]))

    def test_comparison_is_balanced_and_pinned(self):
        doc = json.loads((WORKFLOWS / "outcomes-paired.json").read_text())
        pairs = doc["pairs"]
        self.assertEqual(paired.summarize(pairs), doc["summary"])
        with self.assertRaisesRegex(ValueError, "balanced"):
            paired.summarize(pairs[:-1])
        with self.assertRaisesRegex(ValueError, "order"):
            paired.summarize([pairs[0], pairs[0]])
        pairs[-1][0]["result"]["cli_sha256"] = "different"
        with self.assertRaisesRegex(ValueError, "CLI changed"):
            paired.summarize(pairs)
