#!/usr/bin/env python3
"""Offline tests for the architecture benchmark harness (no Anneal binary needed)."""

from __future__ import annotations

import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import fixture  # noqa: E402
import run  # noqa: E402

BUDGETS = json.loads((Path(__file__).resolve().parent / "budgets.json").read_text())


def verify_doc(ok=True, failed=(), error=None):
    actions = [{"action": "genrule //:consts", "cache": "local", "cases": None, "failed_cases": []}]
    for crate in fixture.CRATES:
        fc = [{"name": n.split("::", 1)[1], "message": "/Users/x/boom"} for n in failed if n.startswith(crate + "::")]
        actions.append({"action": f"cargo_workspace test-run //:ws {crate} unit", "cache": "none" if fc else "local",
                        "cases": {"total": fixture.TESTS_PER_CRATE, "failed": len(fc)}, "failed_cases": fc})
    doc = {"ok": ok, "actions": actions, "summary": {"executed": len(failed) and 1, "local_hits": 7},
           "rustc": {"hits": 2, "misses": 5}}
    if error:
        doc = {"ok": False, "error": {"message": error}}
    return json.dumps(doc)


def record(arm, trial, step, wall, klass="warm", ok=True):
    return {"kind": "step", "run_id": "r", "arm": arm, "trial": trial, "order": 0, "step": step, "class": klass,
            "mode": "full", "wall_ms": wall, "cpu_ms": wall * 1.5, "max_rss_mib": 30.0, "executed": 0,
            "local_hits": 12, "rustc_hits": 0, "rustc_misses": 0, "executed_actions": [],
            "checks": [run.check("verdict", ok)], "store_disk": {"logical_bytes": 2**20, "physical_bytes": 2**21}}


META = {"label": "t", "trials": 6, "command": "python3 run.py", "limitations": ["x"],
        "fixture": {"crates": 7, "mods": 2, "tests": 21}, "baseline": {"path": "a", "sha256": "0" * 64},
        "candidate": {"path": "b", "sha256": "1" * 64},
        "host": {"system": "darwin", "machine": "arm64", "cpus": 8, "rustc": "rustc", "load_start": 1, "load_end": 1},
        "scratch_cap_mib": 2048, "scratch_peak_mib": 10}


class ParseTest(unittest.TestCase):
    def test_verify_counts_cases_and_failures(self):
        p = run.parse_verify(verify_doc(ok=False, failed=fixture.fault_cases("storage")))
        self.assertEqual(p["case_total"], fixture.total_tests())
        self.assertEqual(p["failed_cases"], fixture.fault_cases("storage"))
        self.assertEqual(p["executed_actions"], ["test-run storage unit"])
        self.assertEqual((p["rustc_hits"], p["rustc_misses"]), (2, 5))

    def test_verify_error_is_kept_without_digests(self):
        p = run.parse_verify(verify_doc(error="action cache conflict for key " + "ab" * 32))
        self.assertFalse(p["ok"])
        self.assertEqual(p["error"], "action cache conflict for key <sha>")
        self.assertFalse(run.parse_verify("not json")["parsed"])

    def test_native_parser_tracks_crate_per_binary(self):
        out = "\n".join([
            "     Running unittests src/lib.rs (/x/target/debug/deps/model-0a1b2c)",
            "running 2 tests", "test tests::case_0 ... ok", "test tests::case_1 ... FAILED",
            "     Running unittests src/lib.rs (/x/target/debug/deps/util-ffee01)", "test tests::case_0 ... ok",
            "   Doc-tests util", "test src/lib.rs - f (line 3) ... ok",
        ])
        self.assertEqual(run.parse_native(out), {"case_total": 3, "failed_cases": ["model::tests::case_1"]})


class StatsTest(unittest.TestCase):
    def test_sign_test_interval_coverage(self):
        self.assertEqual(run.median_ci([3, 1, 2, 5, 4]), (1, 5, 0.9375))
        lo, hi, cov = run.median_ci(list(range(10)))
        self.assertEqual((lo, hi), (1, 8))
        self.assertAlmostEqual(cov, 1 - 2 * 11 / 1024)
        self.assertGreaterEqual(run.median_ci(list(range(30)))[2], 0.95)

    def test_percentile_is_nearest_rank(self):
        self.assertEqual(run.pct([1, 2, 3, 4], 0.95), 4)
        self.assertEqual(run.pct(list(range(1, 101)), 0.95), 95)

    def test_statuses(self):
        base = [1000.0, 1010, 990, 1005, 995, 1002]
        self.assertEqual(run.compare(base, [b + 2 for b in base], 0.05, 25)["status"], "pass")
        self.assertEqual(run.compare(base, [b + 300 for b in base], 0.05, 25)["status"], "fail")
        self.assertEqual(run.compare(base, [b - 300 for b in base], 0.05, 25)["status"], "improved")
        noisy = [b + d for b, d in zip(base, [-200, 200, -150, 260, 40, 90])]
        self.assertEqual(run.compare(base, noisy, 0.05, 25)["status"], "inconclusive")
        self.assertEqual(run.compare(base[:2], base[:2], 0.05, 25)["status"], "insufficient_n")
        self.assertTrue(run.compare(base, base, 0.05, 25)["small_n"])

    def test_absolute_floor_applies_to_short_steps(self):
        c = run.compare([40.0] * 6, [50.0] * 6, 0.05, 15)
        self.assertEqual((c["budget"], c["status"]), (15, "pass"))


class ReportTest(unittest.TestCase):
    def records(self, cand_ok=True):
        recs = [{"kind": "run", "run_id": "r", "meta": META}]
        for t in range(6):
            recs.append(record("baseline", t, "warm_full", 100 + t))
            recs.append(record("candidate", t, "warm_full", 101 + t, ok=cand_ok))
            recs.append(record("baseline", t, "dep_edit", 2000 + t, "dependency"))
            recs.append(record("candidate", t, "dep_edit", 1500 + t, "dependency"))
            recs.append(record("baseline", t, "dep_edit_full", 2500 + t, "dependency"))
            recs.append(record("candidate", t, "dep_edit_full", 2400 + t, "dependency"))
        recs.append({"kind": "native", "run_id": "r", "arm": "native", "trial": 0, "step": "dep_edit", "wall_ms": 900})
        return recs

    def test_summary_and_markdown(self):
        s = run.summarize(self.records(), BUDGETS, META)
        steps = {x["step"]: x for x in s["steps"]}
        self.assertEqual(steps["dep_edit"]["wall_ms"]["status"], "improved")
        self.assertEqual(steps["warm_full"]["baseline_work"]["store_physical_mib_p50"], 2.0)
        self.assertEqual(s["verdict"], "pass")
        md = run.render_md(s, "custom")
        self.assertIn("(custom.jsonl)", md)
        self.assertIn("(custom.json)", md)
        self.assertIn("| `dep_edit` | dependency |", md)
        self.assertIn("Full vs affected", md)
        run.sanitize(s)

    def test_hard_failure_fails_verdict_independently_of_perf(self):
        s = run.summarize(self.records(cand_ok=False), BUDGETS, META)
        self.assertEqual((s["perf_verdict"], s["verdict"]), ("pass", "fail"))
        self.assertEqual(s["hard_check_failures"], ["warm_full/candidate:verdict"])

    def test_replay_round_trip(self):
        with tempfile.TemporaryDirectory() as d:
            src = Path(d) / "in.jsonl"
            src.write_text("".join(json.dumps(r) + "\n" for r in self.records()))
            self.assertEqual(run.main(["--replay", str(src), "--out", str(Path(d) / "out")]), 0)
            self.assertEqual(json.loads((Path(d) / "out.json").read_text())["verdict"], "pass")
            self.assertTrue((Path(d) / "out.md").read_text().startswith("# Architecture"))

    def test_sanitize_and_scrub(self):
        with self.assertRaises(AssertionError):
            run.sanitize({"x": "/Users/someone/ws"})
        base = Path("/private/tmp/arm")
        self.assertEqual(run.scrub("at /private/tmp/arm/ws/x and /nix/store/abc-rust/bin", base),
                         "at <arm>/ws/x and <path>")


class FixtureTest(unittest.TestCase):
    def test_fault_and_repair_sources(self):
        good = fixture.lib_src("storage", fixture.CRATES["storage"], 2)
        self.assertIn("pub mod m01;", good)
        self.assertIn("model::value(x)", good)
        self.assertIn("x + 1", good)
        self.assertNotEqual(fixture.module_src("core", 0, 1), fixture.module_src("core", 0, 2))

    @unittest.skipUnless(shutil.which("cargo") and shutil.which("git"), "needs cargo and git")
    def test_generate_and_generator_cutoff(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d) / "ws"
            fixture.generate(root, 2)
            self.assertTrue((root / "Cargo.lock").is_file())
            out = Path(d) / "a.rs"
            subprocess.run(["sh", "tools/gen.sh", "schema/consts.txt", str(out)], cwd=root, check=True)
            before = out.read_bytes()
            fixture.edit_comment_schema(root, 9)
            subprocess.run(["sh", "tools/gen.sh", "schema/consts.txt", str(out)], cwd=root, check=True)
            self.assertEqual(out.read_bytes(), before)
            self.assertEqual(before, b"pub const SCALE: u64 = 3;\npub const OFFSET: u64 = 11;\n")


if __name__ == "__main__":
    unittest.main()
