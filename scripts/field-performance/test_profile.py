#!/usr/bin/env python3
"""Offline unit tests for scripts/field-performance/profile.py."""

from __future__ import annotations

import json
import zipfile
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import profile  # noqa: E402


SAMPLE_VERBOSE = """\
timing  load and analyze 154.22ms
timing  npm_workspace test //:web test  total 650.50ms  materialize 212.31ms  restore 1.50µs  run 418.82ms  capture 770.00µs  save 0.00ns  teardown 29.88ms
timing  cargo_workspace test //:ws[test:unit:app]  total 1.84s  materialize 128.81ms  restore 1.42µs  run 1.69s  capture 759.17µs  save 0.00ns  teardown 21.66ms
        Cargo test state: dependencies
        Cargo compile 900.00ms  checkpoint 250.00ms  Cargo test 540.00ms
"""


class ProfileHarnessTests(unittest.TestCase):
    def test_parse_verbose_timings_handles_all_units(self) -> None:
        parsed = profile.parse_verbose_timings(SAMPLE_VERBOSE)
        totals = parsed["totals"]
        self.assertAlmostEqual(totals["frontend_ms"], 154.22, places=2)
        self.assertEqual(totals["executed_actions"], 2)
        self.assertAlmostEqual(totals["materialize_ms"], 341.12, places=2)
        self.assertAlmostEqual(totals["run_ms"], 2108.82, places=2)
        self.assertAlmostEqual(totals["cargo_compile_ms"], 900.0, places=2)
        self.assertAlmostEqual(totals["cargo_checkpoint_ms"], 250.0, places=2)
        self.assertAlmostEqual(totals["cargo_test_ms"], 540.0, places=2)
        self.assertEqual(parsed["actions"][1]["cargo_state"], "dependencies")

    def test_summarize_groups_by_ecosystem_scenario_and_variant(self) -> None:
        records = [
            {
                "ecosystem": "js",
                "variant": "before",
                "scenario": "focused_edit",
                "wall_ms": 200.0,
                "cpu_total_ms": 100.0,
                "phases": {"frontend_ms": 50.0, "materialize_ms": 120.0, "run_ms": 30.0},
            },
            {
                "ecosystem": "js",
                "variant": "before",
                "scenario": "focused_edit",
                "wall_ms": 220.0,
                "cpu_total_ms": 120.0,
                "phases": {"frontend_ms": 60.0, "materialize_ms": 140.0, "run_ms": 40.0},
            },
            {
                "ecosystem": "js",
                "variant": "after",
                "scenario": "focused_edit",
                "wall_ms": 120.0,
                "cpu_total_ms": 110.0,
                "phases": {"frontend_ms": 40.0, "materialize_ms": 40.0, "run_ms": 30.0},
            },
        ]
        summary = profile.summarize(records)
        before = summary["js"]["focused_edit"]["before"]
        after = summary["js"]["focused_edit"]["after"]
        self.assertEqual(before["n"], 2)
        self.assertEqual(before["median_wall_ms"], 210.0)
        self.assertEqual(before["median_phases_ms"]["materialize_ms"], 130.0)
        self.assertEqual(after["median_wall_ms"], 120.0)
        self.assertEqual(after["median_phases_ms"]["materialize_ms"], 40.0)

    def test_published_release_samples_reproduce_and_include_recovery(self) -> None:
        reports = Path(__file__).resolve().parents[2] / "docs/benchmarks"
        summaries = zipfile.Path(reports / "field.zip")
        for name in ("field-integrated-performance", "field-repeat-rust"):
            report = json.loads((summaries / f"{name}.json").read_text())
            rows = [json.loads(line) for line in (reports / f"{name}.jsonl").read_text().splitlines()]
            self.assertEqual(profile.summarize(rows), report["summary"])
            meta = report["meta"]
            faults = [r for r in rows if r["scenario"] == "fault_and_recover"]
            self.assertEqual(len(faults), 2 * meta["rounds"] * len(meta["ecosystems"]))
            self.assertTrue(all(r["ok"] and r["fault_detected"] for r in faults))
            self.assertEqual(meta["scratch_residual_bytes"], 0)
        paired = json.loads((summaries / "field-cached-rust.json").read_text())
        self.assertEqual(len(paired["samples"]), 40)
        for row in paired["samples"]:
            self.assertEqual((row["executed"], row["local_hits"], row["remote_hits"]), (0, 16, 0))

    def test_workspace_builders_are_self_contained_and_sanitized(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            for name in ("js", "python", "generic"):
                ws = root / name
                ws.mkdir()
                meta = profile.BUILDERS[name](ws)
                self.assertEqual(meta["ecosystem"], name)
                self.assertTrue((ws / "BUILD.anneal").is_file())
                self.assertTrue((ws / meta["edit_rel"]).is_file())
                self.assertTrue((ws / ".git").is_dir())
                # Ensure no host paths leak into generated BUILD files.
                text = (ws / "BUILD.anneal").read_text(encoding="utf-8")
                self.assertNotIn("/Users/", text)
                self.assertNotIn("/home/", text)


if __name__ == "__main__":
    unittest.main()
