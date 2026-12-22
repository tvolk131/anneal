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

    def test_managed_faults_and_restoration(self):
        runner = runpy.run_path(str(SCRIPTS / "replay-managed-checks.py"))
        meta, *trials = records("managed-checks.jsonl")
        self.assertEqual(meta["fixtures_sha256"], runner["hash_directory_files"](runner["DEFAULT_FIXTURE_DIR"]))
        self.assertFalse(meta["with_native_used"])
        self.assertEqual(len(trials), 7)
        runner["validate_results"](trials)
        for row in trials:
            for report in row.values():
                if isinstance(report, dict) and "actions" in report:
                    self.assertIsNone(report["native_checks"])
        self.assertNotIn("/Users/", json.dumps(trials))

    def test_locked_fastapi_detects_regression_with_one_npm_installation(self):
        clean, broken, repaired = records("locked-fastapi.jsonl")
        self.assertEqual([clean["ok"], broken["ok"], repaired["ok"]], [True, False, True])
        self.assertEqual(broken["types"], "action_failed")
        self.assertEqual((broken["pytest"]["failed"], broken["node"]["failed"]), (11, 1))
        self.assertEqual(clean["summary"]["executed"], 398)
        self.assertEqual(repaired["summary"]["local_hits"], 395)

    def test_fresh_adoption_replays_detect_behavior_regressions(self):
        rows = records("fresh-adoption.jsonl")
        self.assertEqual(len(rows), 6)
        for name in ("aho", "click"):
            clean, broken, fixed = [row for row in rows if row["project"] == name]
            self.assertEqual([clean["phase"], broken["phase"], fixed["phase"]],
                             ["clean", "fault", "recovered"])
            self.assertEqual([clean["ok"], broken["ok"], fixed["ok"]], [True, False, True])
            self.assertEqual([broken["mode"], fixed["mode"]], ["affected", "affected"])
            self.assertEqual(clean["cases"], fixed["cases"])
            self.assertEqual(set(clean["cases"]), set(broken["cases"]))
            self.assertEqual(len(clean["cases"]), 7 if name == "aho" else 1)
            for suite, cases in clean["cases"].items():
                self.assertEqual(cases["failed"], 0)
                self.assertGreater(broken["cases"][suite]["failed"], 0)
                self.assertEqual(broken["cases"][suite]["total"], cases["total"])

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
