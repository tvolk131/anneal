#!/usr/bin/env python3
"""Unit tests for scripts/bench-scheduling/run.py metrics and parsers."""

from __future__ import annotations

import importlib.util
import sys
import unittest
from pathlib import Path

RUN_PY = Path(__file__).resolve().parent / "run.py"
SPEC = importlib.util.spec_from_file_location("bench_scheduling_run", RUN_PY)
assert SPEC and SPEC.loader
MOD = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = MOD
SPEC.loader.exec_module(MOD)


class BenchSchedulingTests(unittest.TestCase):
    def test_percentile_and_jains_fairness(self) -> None:
        self.assertEqual(MOD.percentile([10.0, 20.0, 30.0, 40.0], 50), 25.0)
        self.assertEqual(MOD.percentile([10.0], 99), 10.0)
        self.assertAlmostEqual(MOD.jains_fairness([100.0, 100.0, 100.0]), 1.0)
        self.assertLess(MOD.jains_fairness([10.0, 100.0, 1000.0]), 0.6)

    def test_fifo_inversions_and_slip(self) -> None:
        ordered = [
            MOD.WorkerResult(i, i * 10.0, i * 10.0, 200.0 + i * 50.0, 200.0, 0, 1, 0, 0, "a" * 64, True, "")
            for i in range(5)
        ]
        self.assertEqual(MOD.count_fifo_inversions(ordered), (0, 0))

        inverted = list(ordered)
        # Worker 4 finishes 150ms before worker 1 -> clear FIFO jump.
        inverted[4] = MOD.WorkerResult(4, 40.0, 40.0, 180.0, 140.0, 0, 1, 0, 0, "a" * 64, True, "")
        inv, slip = MOD.count_fifo_inversions(inverted)
        self.assertGreaterEqual(inv, 3)
        self.assertGreaterEqual(slip, 1)

    def test_build_summary_and_output_regex(self) -> None:
        line = "build ok — 2/2 action(s) demanded (1 executed, 1 cached, 0 pruned) in 0.12s"
        m = MOD.BUILD_SUMMARY_RE.search(line)
        self.assertIsNotNone(m)
        assert m is not None
        self.assertEqual((int(m.group(3)), int(m.group(4)), int(m.group(5))), (1, 1, 0))

        out = "Last successful build of //:upper\nfile  upper.txt  6 B  " + "a" * 64 + "\n"
        om = MOD.OUTPUT_LINE_RE.search(out)
        self.assertIsNotNone(om)
        assert om is not None
        self.assertEqual(om.group(2), "a" * 64)


if __name__ == "__main__":
    unittest.main()
