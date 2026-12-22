"""Offline checks for scripts/outcome-compatibility/run.py and replay.py.

    python3 -I scripts/outcome-compatibility/test_run.py
"""
import json
import os
import shutil
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import replay  # noqa: E402
import run  # noqa: E402


class ScenarioTests(unittest.TestCase):
    def test_every_scenario_applies_to_the_committed_example(self):
        rels = sorted({rel for _, edits, _, _ in run.SCENARIOS for rel, _, _ in edits})
        baseline = {}
        for rel in rels:
            with open(os.path.join(run.EXAMPLE, rel)) as fh:
                baseline[rel] = fh.read()
        tmp = tempfile.mkdtemp()
        try:
            for rel in rels + sorted(set().union(*[set(f) for _, _, f, _ in run.SCENARIOS])):
                os.makedirs(os.path.join(tmp, os.path.dirname(rel)), exist_ok=True)
            for name, edits, files, expected in run.SCENARIOS:
                run.apply_edits(tmp, baseline, edits, files)
                self.assertEqual(set(expected), set(run.TARGETS), name)
                for rel in files:
                    self.assertTrue(os.path.exists(os.path.join(tmp, rel)), name)
        finally:
            shutil.rmtree(tmp)

    def test_targets_are_labelled_real_or_fixture_and_exist(self):
        self.assertFalse(set(run.REAL) & set(run.FIXTURE))
        for target in run.TARGETS:
            pkg, name = target[2:].split(":")
            with open(os.path.join(run.EXAMPLE, pkg, "BUILD")) as fh:
                text = fh.read()
            self.assertIn('name = "{}"'.format(name), text, target)
            marker = "REAL RELEASES" if target in run.REAL else "FIXTURE SIMULATION"
            self.assertIn(marker, text, target)
            self.assertIn(run.BASE_STATUS[target], ("compatible", "expected_break"))

    def test_expect_rules_parse_from_build_files(self):
        rules = run.build_rules(run.EXAMPLE, "//database/umami:v2_9_to_v2_13")
        self.assertIn("migration.table_removed@public.team_website", rules["expect_break"])
        self.assertEqual(run.build_rules(run.EXAMPLE, "//database/umami:v2_13_to_v2_15"),
                         {"expect_break": [], "accept": []})
        cfg = run.build_rules(run.EXAMPLE, "//config/postgres:pg12_to_current")["expect_break"]
        self.assertEqual(len(cfg), 11)

    def test_pins_cover_every_release_and_umami_file(self):
        pins = run.build_pins(run.EXAMPLE)
        for key in ("protoc", "protobuf_3_20_3", "protobuf_7_34_1", "googleapis_1_56_4", "googleapis_1_76_0",
                    "zlib_1_2_11", "zlib_1_3_1", "pg12_conf_sample"):
            self.assertIn(key, pins)
            self.assertRegex(pins[key]["sha256"], r"^[0-9a-f]{64}$")
        releases = run.umami_pins(run.EXAMPLE)
        self.assertEqual({t: len(f) for t, f in releases.items()}, {"v2.9.0": 3, "v2.13.0": 6, "v2.15.0": 7})
        commits = {tag: commit for tag, (commit, _) in run_releases().items()}
        for tag, files in releases.items():
            for rel, call in files:
                self.assertTrue(rel.endswith("/migration.sql"))
                self.assertIn(commits[tag], call["url"])
                self.assertRegex(call["sha256"], r"^[0-9a-f]{64}$")

    def test_check_requires_codes_status_cache_and_oracle(self):
        want = run.fails("a.x", status="wrong_cause")
        got = {"exit": 1, "test_code": "test_failed", "test_exit": 1, "status": "wrong_cause", "codes": ["a.x", "a.y"]}
        self.assertTrue(run.check(want, got, {}))
        self.assertFalse(run.check(want, dict(got, status="incompatible"), {}))
        self.assertFalse(run.check(want, dict(got, codes=["a.y"]), {}))
        self.assertFalse(run.check(run.unsupported("a.x"), got, {}))
        self.assertTrue(run.check(run.unsupported("a.x"), dict(got, test_exit=2, status="unsupported"), {}))
        passed = {"exit": 0, "test_code": "ok", "test_exit": 0, "test_cache": "local"}
        self.assertTrue(run.check(run.ok("compatible"), passed, {"status": "compatible"}))
        self.assertFalse(run.check(run.ok("expected_break"), passed, {"status": "compatible"}))
        self.assertTrue(run.check(dict(run.ok(), cached=True), passed, {}))
        self.assertFalse(run.check(dict(run.ok(), cached=True), dict(passed, test_cache="none"), {}))
        tamper = run.SCENARIOS[-1][3]["//native/zlib:upgrade_1_2_11_to_1_3_1"]
        mismatch = "fixed-output hash mismatch: expected {}, fetched {}".format(run.TAMPERED_SHA, run.ZLIB_1_3_1_SHA)
        top = {"exit": 2, "error_code": "command_failed", "error": mismatch, "test_exit": None}
        self.assertTrue(run.check(tamper, top, {}))
        action = {"exit": 1, "failed_actions": ["http_archive //tools:zlib_1_3_1 action_failed"],
                  "failed_messages": ["fetch failed: " + mismatch], "test_exit": None}
        self.assertTrue(run.check(tamper, action, {}))
        # Unrelated failures never count as the tampered pin being refused.
        self.assertFalse(run.check(tamper, dict(top, error="connection reset by peer"), {}))
        self.assertFalse(run.check(tamper, dict(top, error=mismatch.replace(run.ZLIB_1_3_1_SHA, "0" * 64)), {}))
        self.assertFalse(run.check(tamper, dict(action, failed_messages=["cc: error"]), {}))
        self.assertFalse(run.check(tamper, dict(top, test_exit=1), {}))
        self.assertFalse(run.check(tamper, dict(top, exit=0), {}))
        with open(os.path.join(run.EXAMPLE, "tools", "BUILD")) as fh:
            self.assertEqual(fh.read().count(run.ZLIB_1_3_1_SHA), 1)
        self.assertTrue(run.agrees(run.ok(), {"test_exit": 2, "status": None}, {"exit": 2, "status": "unsupported"}))
        self.assertFalse(run.agrees(run.ok(), {"test_exit": 1}, {"exit": 2}))

    def test_sanitize_strips_host_paths(self):
        text = run.sanitize(run.ROOT + "/x /nix/store/" + "a" * 32 + "-python3/bin /private/var/folders/ab/T/x")
        self.assertEqual(text, "<repo>/x /nix/store/<hash>-python3/bin <tmp>")


def run_releases():
    ns = {"http_file": lambda **kw: None}
    with open(os.path.join(run.EXAMPLE, "database", "umami", "umami.bzl")) as fh:
        exec(compile(fh.read(), "umami.bzl", "exec"), ns)
    return ns["RELEASES"]


class ReplayTests(unittest.TestCase):
    def records(self):
        pins = {k: {"url": v["url"], "sha256": v["sha256"]} for k, v in run.build_pins(run.EXAMPLE).items()}
        rec = [{"kind": "pins", "pins": pins, "umami_files": 16},
               {"kind": "offline_tests", "exit": 0, "tests": 26, "skipped": 0}]
        for target in run.TARGETS:
            got = {"exit": 0, "test_code": "ok", "test_exit": 0, "test_cache": "none", "status": None}
            native = {"exit": 0, "status": run.BASE_STATUS[target]}
            rec.append(dict(got, kind="scenario", scenario="baseline", target=target,
                            release="real" if target in run.REAL else "fixture",
                            expected={"result": "pass", "status": run.BASE_STATUS[target]},
                            ok=True, native=native, native_agrees=True))
        rec.append({"kind": "summary", "scenarios": ["baseline"], "checks": len(run.TARGETS), "mismatches": 0,
                    "peak_scratch_mib": 50.0, "scratch_cap_mib": 600, "real_targets": len(run.REAL),
                    "fixture_targets": len(run.FIXTURE)})
        return rec

    def test_consistent_evidence_replays(self):
        self.assertEqual(replay.verify(self.records()), [])

    def test_tampered_evidence_is_rejected(self):
        rec = self.records()
        rec[2]["expected"]["status"] = None
        self.assertTrue(any("expectation" in p for p in replay.verify(rec)))
        rec = self.records()
        rec[2].update(ok=False, exit=1)
        rec[-1]["mismatches"] = 1
        self.assertTrue(any("failed comparisons" in p for p in replay.verify(rec)))
        rec = self.records()
        rec[2]["test_exit"] = 1
        self.assertTrue(any("recomputed" in p for p in replay.verify(rec)))
        rec = self.records()
        rec[0]["pins"]["zlib_1_3_1"]["sha256"] = "0" * 64
        self.assertTrue(any("pin" in p for p in replay.verify(rec)))
        rec = self.records()
        rec[3]["release"] = "fixture"
        self.assertTrue(any("label" in p for p in replay.verify(rec)))
        rec = self.records()
        rec[-1]["mismatches"] = 3
        self.assertTrue(any("summary" in p for p in replay.verify(rec)))
        rec = self.records()
        rec[4]["error"] = "failed in /Users/someone/x"
        self.assertTrue(any("unsanitized" in p for p in replay.verify(rec)))

    def test_committed_evidence_replays_if_present(self):
        path = os.path.join(run.ROOT, "docs", "benchmarks", "outcome-compatibility.jsonl")
        if not os.path.exists(path):
            self.skipTest("no committed evidence")
        with open(path) as fh:
            records = [json.loads(l) for l in fh if l.strip()]
        self.assertEqual(replay.verify(records), [])
        summary = os.path.join(run.ROOT, "docs", "benchmarks", "outcome-compatibility-summary.json")
        with open(summary) as fh:
            self.assertEqual(json.load(fh), json.loads(json.dumps(replay.summarize(records))))


if __name__ == "__main__":
    unittest.main(verbosity=1)
