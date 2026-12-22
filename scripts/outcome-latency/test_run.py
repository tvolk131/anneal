#!/usr/bin/env python3
"""Offline unit tests for scripts/outcome-latency/run.py."""

from __future__ import annotations

import json
import os
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run as ol


class OutcomeLatencyTests(unittest.TestCase):
    def test_parse_duration_ms_and_verbose_timings(self) -> None:
        self.assertAlmostEqual(ol.parse_duration_ms("42.00ns"), 0.0, places=4)
        self.assertAlmostEqual(ol.parse_duration_ms("509.92µs"), 0.5099, places=4)
        self.assertAlmostEqual(ol.parse_duration_ms("185.34ms"), 185.34, places=2)
        self.assertAlmostEqual(ol.parse_duration_ms("18.64s"), 18640.0, places=1)

        sample = """
timing  load and analyze 185.34ms
timing  npm_workspace build //frontend:app typecheck  total 10.12s  materialize 245.50ms  restore 0.00ns  run 9.85s  capture 120.00µs  save 0.00ns  teardown 0.00ns
passed  1 executed, 0 skipped, 314 local hits, 0 remote hits
"""
        parsed = ol.parse_verbose_timings(sample)
        self.assertAlmostEqual(parsed["load_analyze_ms"], 185.34, places=2)
        self.assertEqual(len(parsed["actions"]), 1)
        act = parsed["actions"][0]
        self.assertEqual(act["action"], "npm_workspace build //frontend:app typecheck")
        self.assertAlmostEqual(act["materialize_ms"], 245.5, places=2)
        self.assertAlmostEqual(act["teardown_ms"], 0.0, places=2)
        self.assertEqual(parsed["summary"], {"executed": 1, "skipped": 0, "local_hits": 314, "remote_hits": 0})

    def test_budgets_load_and_overrides(self) -> None:
        cfg = ol.load_budgets(ol.DEFAULT_BUDGETS, ["fastapi_ui_warm_wall_max_ms=12345", "max_scratch_mib=800"])
        self.assertEqual(cfg["budgets"]["fastapi_ui_warm_wall_max_ms"], 12345)
        self.assertEqual(cfg["max_scratch_mib"], 800)

        with self.assertRaises(ValueError):
            ol.load_budgets(ol.DEFAULT_BUDGETS, ["nonexistent_key=1"])

        old = os.environ.get("ANNEAL_LATENCY_BUDGET_RUST_REPEAT_WALL_MAX_MS")
        try:
            os.environ["ANNEAL_LATENCY_BUDGET_RUST_REPEAT_WALL_MAX_MS"] = "450"
            cfg2 = ol.load_budgets(ol.DEFAULT_BUDGETS)
            self.assertEqual(cfg2["budgets"]["rust_repeat_wall_max_ms"], 450)
        finally:
            if old is None:
                os.environ.pop("ANNEAL_LATENCY_BUDGET_RUST_REPEAT_WALL_MAX_MS", None)
            else:
                os.environ["ANNEAL_LATENCY_BUDGET_RUST_REPEAT_WALL_MAX_MS"] = old

    def test_sanitizer_rejects_host_and_nix_paths(self) -> None:
        ol.assert_sanitized({"ok": True, "phase": "ui_edit_2", "wall_ms": 10200.5})
        for leaked in [
            {"path": "/Users/alice/repo"},
            {"path": "/home/bob/work"},
            {"path": "/nix/store/abcdef-node/bin/node"},
            {"path": "/private/tmp/foo"},
        ]:
            with self.assertRaises(AssertionError):
                ol.assert_sanitized(leaked)

    def test_budget_enforcement_detects_regressions(self) -> None:
        def fa_rec(series: str, phase: str, wall: float, mat: float, td: float, gen: bool = False) -> dict:
            acts = ["npm_workspace build //frontend:app typecheck"]
            if gen:
                acts.append("npm_workspace build //frontend:client generate-client")
            return {
                "record_type": "phase",
                "workload": "fastapi_openapi_ts",
                "series": series,
                "phase": phase,
                "wall_ms": wall,
                "load_analyze_ms": 150.0,
                "sum_materialize_ms": mat,
                "sum_run_ms": 9000.0,
                "sum_teardown_ms": td,
                "client_tree_sha": "sha-contract" if phase == "contract_edit" else "sha-clean",
                "executed_actions": acts,
            }

        recs = [
            {"record_type": "metadata", "peak_scratch_mib": 580.0},
            {"record_type": "discover", "workload": "fastapi_openapi_ts", "series": "after", "command": "owners", "wall_ms": 25.0},
        ]
        for p in ["clean", "ui_edit_1", "ui_edit_2", "ui_edit_3", "ui_breaking", "repeat", "config_edit", "contract_edit"]:
            recs.append(fa_rec("before", p, 35000.0, 18000.0, 6500.0, gen=(p in ("clean", "config_edit", "contract_edit"))))
            recs.append(fa_rec("after", p, 10500.0, 400.0, 0.0, gen=(p in ("clean", "config_edit", "contract_edit"))))

        cfg = ol.load_budgets(ol.DEFAULT_BUDGETS)
        summary, _ = ol.compute_summary_and_check_budgets(recs, cfg)
        self.assertTrue(summary["all_budgets_passed"], summary)
        self.assertGreaterEqual(summary["workloads"]["fastapi_openapi_ts"]["warm_ui_speedup_x"], 3.0)

        # Tighten budget to verify failure detection
        tight = ol.load_budgets(ol.DEFAULT_BUDGETS, ["fastapi_ui_warm_wall_max_ms=5000"])
        summary_fail, _ = ol.compute_summary_and_check_budgets(recs, tight)
        self.assertFalse(summary_fail["all_budgets_passed"])

    def test_recorded_benchmark_jsonl_replays_cleanly_if_present(self) -> None:
        if not ol.DEFAULT_OUT.is_file():
            return
        records = [
            json.loads(line)
            for line in ol.DEFAULT_OUT.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        for idx, rec in enumerate(records):
            ol.assert_sanitized(rec, f"{ol.DEFAULT_OUT.name}:{idx + 1}")
        cfg = ol.load_budgets(ol.DEFAULT_BUDGETS)
        summary, _ = ol.compute_summary_and_check_budgets(records, cfg)
        self.assertTrue(summary["all_budgets_passed"], summary)


if __name__ == "__main__":
    unittest.main()
