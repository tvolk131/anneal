"""Unit tests for scripts/outcome-scale/run.py guardrails and fixtures."""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import run as os_run  # noqa: E402


class OutcomeScaleHarnessTests(unittest.TestCase):
    def test_bounds_reject_over_30_workers_or_over_4_machine_jobs(self) -> None:
        os_run.validate_bounds(10, 4)
        os_run.validate_bounds(20, 4)
        os_run.validate_bounds(30, 4)
        with self.assertRaises(ValueError):
            os_run.validate_bounds(31, 4)
        with self.assertRaises(ValueError):
            os_run.validate_bounds(10, 5)
        with self.assertRaises(ValueError):
            os_run.validate_bounds(0, 2)

    def test_tarball_and_pnpm_workspace_layout(self) -> None:
        raw, sri = os_run.make_npm_tgz_bytes(42)
        self.assertTrue(sri.startswith("sha512-"))
        self.assertGreater(len(raw), 100)
        with tempfile.TemporaryDirectory() as td:
            ws = Path(td) / "ws"
            os_run.setup_pnpm_scale_workspace(
                ws, "http://127.0.0.1:9999/tiny-1.0.0.tgz", sri, "unit"
            )
            self.assertTrue((ws / "web" / "pnpm-workspace.yaml").is_file())
            self.assertTrue((ws / "web" / "pnpm-lock.yaml").is_file())
            build = (ws / "web" / "BUILD").read_text(encoding="utf-8")
            self.assertIn('"deterministic": True', build)

    def test_scalable_dag_layout(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            ws = Path(td) / "ws"
            os_run.setup_scalable_dag_workspace(ws, 7, "tag")
            self.assertIn("ws-07-tag", (ws / "private.txt").read_text(encoding="utf-8"))
            build = (ws / "BUILD").read_text(encoding="utf-8")
            self.assertIn("deterministic = True", build)
            self.assertIn("deterministic = False", build)

    def test_cargo_scale_vendored_layout(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            ws = Path(td) / "ws"
            os_run.setup_cargo_scale_workspace(ws, "t1", bin_prefix="ws-03")
            self.assertTrue((ws / ".cargo" / "config.toml").is_file())
            self.assertTrue((ws / "vendor" / "scale-math" / "Cargo.toml").is_file())
            self.assertTrue((ws / "vendor" / "scale-fmt" / "Cargo.toml").is_file())
            self.assertIn(
                "ws-03",
                (ws / "crates" / "app" / "src" / "main.rs").read_text(encoding="utf-8"),
            )

    def test_summarize_records_aggregates_leases_and_medians(self) -> None:
        rec = {
            "suite": "scalable_dag",
            "phase": "mixed_shared_and_unique",
            "binary": "before",
            "workers": 10,
            "wall_s": 2.5,
            "cpu_total_s": 4.0,
            "cpu_sys_s": 1.2,
            "peak_rss_mib": 250.0,
            "disk_logical_mib": 12.0,
            "worker_p50_s": 2.1,
            "worker_p95_s": 2.4,
            "jains_fairness": 0.96,
            "executed": 38,
            "local_hits": 72,
            "oracle_failures": 0,
            "resource_leaks": 0,
            "leases": {
                "samples": 5,
                "max_action_active": 4,
                "max_action_waiters": 12,
                "max_rustc_active": 0,
                "max_rustc_waiters": 0,
                "max_total_waiters": 12,
                "max_distinct_workspaces": 10,
                "budget_limit_violations": 0,
            },
        }
        rows = os_run.summarize_records([rec])
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0]["max_action_active"], 4)
        self.assertEqual(rows[0]["max_waiters"], 12)
        self.assertEqual(rows[0]["budget_limit_violations"], 0)


if __name__ == "__main__":
    unittest.main()
