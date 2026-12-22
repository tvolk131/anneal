"""Check the paired release summaries against the recorded worktree phases."""
import json
import zipfile
from pathlib import Path
import unittest

from run import summarize_polyglot, summarize_wide_dag


class IntegratedReplay(unittest.TestCase):
    def test_release_observations(self):
        source = Path(__file__).resolve().parents[2] / "docs/benchmarks/field-integrated-productivity"
        report = json.loads((zipfile.Path(source.parent / "field.zip") / "field-integrated-productivity.json").read_text())
        rows = list(map(json.loads, source.with_suffix(".jsonl").read_text().splitlines()))
        tasks = [r for r in rows if r["suite"] == "polyglot"]
        wide = [r for r in rows if r["suite"] == "wide_dag"]
        self.assertEqual((len(tasks), len(wide)), (56, 12))
        self.assertEqual(summarize_polyglot(tasks), report["polyglot_summary"])
        self.assertEqual(summarize_wide_dag(wide), report["wide_dag_summary"])
        for row in rows:
            self.assertEqual(row["oracle_failures"], 0)
            self.assertEqual(row["resource_leaks"], 0)
        for row in tasks:
            self.assertEqual(row["contaminations"], 0)
            self.assertEqual(row["oracle_passed"], row["workers"])
        for row in wide:
            self.assertEqual(row["executed"], row["expected_ideal_executed"])
