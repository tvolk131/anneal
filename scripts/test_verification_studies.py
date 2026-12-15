"""Check the saved verification studies without building upstream projects."""

import json
import runpy
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent
RESULTS = SCRIPTS.parent / "docs" / "benchmarks"


def records(name):
    return [json.loads(line) for line in (RESULTS / name).read_text().splitlines()]


class VerificationStudies(unittest.TestCase):
    def test_native_controls_and_faults(self):
        runner = runpy.run_path(str(SCRIPTS / "replay-native-checks.py"))
        meta, *trials = records("native-checks.jsonl")
        self.assertEqual(
            runner["verify_patches"](runner["DEFAULT_PATCH_DIR"]), meta["patches_sha256"]
        )
        self.assertEqual(meta["tarballs_sha256"], runner["EXPECTED_TARBALL_SHA256"])
        self.assertEqual(meta["trees"], runner["EXPECTED_TREES"])
        self.assertEqual(len({r["trial"] for r in trials}), 6)
        runner["validate_results"](trials)
        faults = [r for r in trials if "restored" in r]
        self.assertEqual(len(faults), 4)
        for fault in faults:
            for mode in ("managed_affected", "managed_full"):
                report = fault[mode]
                self.assertTrue(report["ok"])
                self.assertFalse(report["complete"])
                self.assertEqual(report["native_checks"][0]["status"], "pending")
            self.assertFalse(fault["with_native"]["ok"])
            self.assertEqual(
                fault["restored"]["with_native"]["native_checks"][0]["status"], "passed"
            )

    def test_polyglot_workload_matrix(self):
        batches = records("polyglot-agents.jsonl")
        expected = {
            (debug, workers, trial, store, phase)
            for debug, sizes, trials in [("none", (3, 6, 10), (1, 2)), ("full", (3,), (1,))]
            for workers in sizes
            for trial in trials
            for store in ("private", "shared")
            for phase in ("cold", "noop", "diverge", "exchange", "restore")
        }
        for batch in batches:
            n, phase = batch["workers"], batch["phase"]
            expected.remove((batch["debug_info"], n, batch["trial"], batch["store"], phase))
            self.assertEqual(batch["validated"], n)
            jobs = batch["jobs"]
            self.assertEqual(sorted(job["agent"] for job in jobs), list(range(n)))
            for key in ("executed", "hits"):
                self.assertEqual(batch[key], sum(job[key] for job in jobs))
            for job in jobs:
                self.assertEqual(job["executed"] + job["hits"], 6)
                if phase in ("cold", "noop", "restore"):
                    self.assertEqual(job["version"], 1)
                else:
                    offset = 1 if phase == "exchange" else 0
                    self.assertEqual(job["version"], 101 + (job["agent"] + offset) % n)
                if phase in ("noop", "restore"):
                    self.assertEqual(job["executed"], 0)
        self.assertFalse(expected)
