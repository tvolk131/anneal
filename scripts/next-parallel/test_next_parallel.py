"""Unit tests for scripts/next-parallel/run.py harness helpers and guardrails."""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import run as np_run  # noqa: E402


class NextParallelHarnessTests(unittest.TestCase):
    def test_worker_bound_rejects_over_six_workers(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            with self.assertRaises(ValueError):
                np_run.run_cargo_and_checks_round(
                    binary=Path("/bin/true"),
                    binary_label="test",
                    exec_mode="hermetic",
                    workers=7,
                    machine_jobs=4,
                    trial=1,
                    scratch_parent=Path(td),
                )

    def test_setup_cargo_and_checks_workspace_layout(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            ws = Path(td) / "ws"
            np_run.setup_cargo_and_checks_workspace(ws, "unit-tag")
            self.assertTrue((ws / "Cargo.toml").is_file())
            self.assertTrue((ws / "Cargo.lock").is_file())
            self.assertTrue((ws / "BUILD").is_file())
            build_text = (ws / "BUILD").read_text(encoding="utf-8")
            self.assertIn("deterministic = True", build_text)
            self.assertIn("deterministic = False", build_text)
            self.assertIn("unit-tag", build_text)

    def test_summarize_polyglot_sessions_aggregates_medians_and_failures(self) -> None:
        records = [
            {
                "suite": "polyglot_hermetic",
                "binary": "after",
                "arm": "shared",
                "workers": 4,
                "per_worker_jobs": None,
                "trial": 1,
                "phase": "cold_onboard",
                "wall_s": 3.0,
                "cpu_total_s": 10.0,
                "cpu_sys_s": 2.0,
                "peak_rss_mib": 500.0,
                "disk_logical_mib": 25.0,
                "executed": 25,
                "local_hits": 39,
                "oracle_failures": 0,
                "contaminations": 0,
                "resource_leaks": 0,
            },
            {
                "suite": "polyglot_hermetic",
                "binary": "after",
                "arm": "shared",
                "workers": 4,
                "per_worker_jobs": None,
                "trial": 1,
                "phase": "noop_reverify",
                "wall_s": 0.2,
                "cpu_total_s": 0.4,
                "cpu_sys_s": 0.1,
                "peak_rss_mib": 100.0,
                "disk_logical_mib": 25.0,
                "executed": 0,
                "local_hits": 64,
                "oracle_failures": 0,
                "contaminations": 0,
                "resource_leaks": 0,
            },
        ]
        summary = np_run.summarize_polyglot_sessions(records)
        self.assertEqual(len(summary), 1)
        row = summary[0]
        self.assertEqual(row["median_total_wall_s"], 3.2)
        self.assertEqual(row["median_cold_executed"], 25)
        self.assertEqual(row["median_total_executed"], 25)
        self.assertEqual(row["oracle_failures"], 0)
        self.assertEqual(row["resource_leaks"], 0)

    def test_summarize_cargo_rounds(self) -> None:
        records = [
            {
                "suite": "cargo_and_checks_incremental",
                "binary": "after",
                "arm": "shared-budget",
                "workers": 4,
                "wall_s": 4.2,
                "cpu_total_s": 9.1,
                "peak_rss_mib": 400.0,
                "disk_logical_mib": 18.0,
                "executed": 16,
                "deterministic_executed": 12,
                "noncacheable_executed": 4,
                "local_hits": 36,
                "oracle_failures": 0,
                "resource_leaks": 0,
            }
        ]
        summary = np_run.summarize_cargo_rounds(records)
        self.assertEqual(len(summary), 1)
        self.assertEqual(summary[0]["median_det_executed"], 12)
        self.assertEqual(summary[0]["median_noncache_executed"], 4)


if __name__ == "__main__":
    unittest.main()
