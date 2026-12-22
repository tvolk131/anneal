"""Unit tests for scripts/check-agents.py."""

from __future__ import annotations

import importlib.util
import json
import statistics
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "check-agents.py"
HDD_JSONL = ROOT / "docs" / "benchmarks" / "agents-hdd.jsonl"
NVME_JSONL = ROOT / "docs" / "benchmarks" / "agents-nvme.jsonl"


def _load_module():
    spec = importlib.util.spec_from_file_location("check_agents", SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


check_agents = _load_module()


def _make_record(
    tool: str,
    phase: str,
    agents=("alpha", "bravo"),
    *,
    wall_s: float = 10.0,
    peak_anon_mib: float = 200.0,
    peak_total_mib: float = 400.0,
    hits: int = 5,
    executed: int = 1,
):
    jobs = []
    times = []
    for idx, name in enumerate(agents, 1):
        sec = round(max(0.0, wall_s - 0.1 * idx), 3) if wall_s >= 1.0 else wall_s
        times.append(sec)
        job = {"agent": name, "seconds": sec}
        if tool != "cargo":
            job.update(
                {
                    "hits": hits if phase != "noop" else 0,
                    "misses": 1 if phase != "noop" else 0,
                    "peer_reuses": 0,
                    "shared_artifacts": 0,
                    "stores": 1 if phase == "fresh" else 0,
                    "executed": executed if phase != "noop" else 0,
                }
            )
        jobs.append(job)
    return {
        "tool": tool,
        "phase": phase,
        "jobs": jobs,
        "wall_s": wall_s,
        "first_s": min(times),
        "median_s": statistics.median(times),
        "last_s": max(times),
        "peak_anon_mib": peak_anon_mib,
        "peak_total_mib": peak_total_mib,
        "cpu_s": round(wall_s * 1.5, 3),
    }


def _make_tool_run(tool: str, agents=("alpha", "bravo"), **overrides):
    rows = []
    for phase in ("fresh", "noop", "edit", "test"):
        kwargs = dict(overrides.get(phase, {}))
        if phase == "noop":
            kwargs.setdefault("wall_s", 0.1)
            kwargs.setdefault("peak_anon_mib", 50.0)
            kwargs.setdefault("peak_total_mib", 70.0)
        rows.append(_make_record(tool, phase, agents=agents, **kwargs))
    return rows


def _write_jsonl(path: Path, rows) -> Path:
    lines = [row if isinstance(row, str) else json.dumps(row) for row in rows]
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return path


class SavedBenchmarksTests(unittest.TestCase):
    def test_saved_hdd_and_nvme_pass_standalone(self):
        for fixture in (HDD_JSONL, NVME_JSONL):
            ok, report, failures = check_agents.check_runs([fixture])
            self.assertTrue(ok, report)
            self.assertEqual(failures, [])
            self.assertIn("5 tool(s), 4 phase(s), 10 agent(s)", report)
            self.assertIn("Result: PASS (20 record(s) checked)", report)

    def test_split_multi_file_matches_combined(self):
        lines_by_tool = {}
        for line in NVME_JSONL.read_text(encoding="utf-8").splitlines():
            rec = json.loads(line)
            lines_by_tool.setdefault(rec["tool"], []).append(line)

        with tempfile.TemporaryDirectory() as tmp:
            paths = []
            for tool, lines in lines_by_tool.items():
                paths.append(_write_jsonl(Path(tmp) / f"agents-{tool}.jsonl", lines))
            ok, report, failures = check_agents.check_runs(paths, expected_agents=10)
            self.assertTrue(ok, report)
            self.assertEqual(failures, [])
            self.assertIn(
                "Checked 5 file(s): 5 tool(s), 4 phase(s), 10 agent(s)", report
            )

    def test_saved_nvme_against_hdd_baseline_bounds(self):
        ok, report, failures = check_agents.check_runs(
            [NVME_JSONL],
            baseline_paths=[HDD_JSONL],
            max_wall_regression_pct=10.0,
            max_memory_regression_pct=30.0,
        )
        self.assertTrue(ok, report)
        self.assertEqual(failures, [])
        self.assertIn("Result: PASS (20 matched pair(s))", report)

        ok, report, failures = check_agents.check_runs(
            [NVME_JSONL],
            baseline_paths=[HDD_JSONL],
            max_memory_regression_pct=10.0,
        )
        self.assertFalse(ok)
        self.assertTrue(
            any(
                "unlimited" in f and "edit" in f and "peak_anon_mib" in f
                for f in failures
            ),
            failures,
        )

        ok, _, failures = check_agents.check_runs(
            [HDD_JSONL],
            baseline_paths=[NVME_JSONL],
            max_wall_regression_pct=10.0,
        )
        self.assertFalse(ok)
        self.assertTrue(any("wall_s" in f for f in failures), failures)

    def test_subset_tool_compared_against_full_baseline(self):
        with tempfile.TemporaryDirectory() as tmp:
            only_four = [
                line
                for line in NVME_JSONL.read_text(encoding="utf-8").splitlines()
                if json.loads(line)["tool"] == "4"
            ]
            cand = _write_jsonl(Path(tmp) / "agents-4.jsonl", only_four)
            ok, report, failures = check_agents.check_runs(
                [cand],
                baseline_paths=[HDD_JSONL],
                max_wall_regression_pct=5.0,
                max_memory_regression_pct=10.0,
            )
            self.assertTrue(ok, report)
            self.assertEqual(failures, [])
            self.assertIn("Unchecked baseline tools:", report)
            self.assertIn("Result: PASS (4 matched pair(s))", report)


class InvariantAndCoverageTests(unittest.TestCase):
    def test_missing_phase_fails_coverage(self):
        with tempfile.TemporaryDirectory() as tmp:
            rows = [r for r in _make_tool_run("4") if r["phase"] != "test"]
            path = _write_jsonl(Path(tmp) / "run.jsonl", rows)
            ok, _, failures = check_agents.check_runs([path])
            self.assertFalse(ok)
            self.assertTrue(
                any("missing phase 'test'" in f for f in failures), failures
            )

    def test_mismatched_agents_across_phases_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            rows = _make_tool_run("4", agents=("alpha", "bravo"))
            rows[2] = _make_record("4", "edit", agents=("alpha", "charlie"))
            path = _write_jsonl(Path(tmp) / "run.jsonl", rows)
            ok, _, failures = check_agents.check_runs([path])
            self.assertFalse(ok)
            self.assertTrue(any("agents differ" in f for f in failures), failures)

    def test_expected_agents_and_required_tools(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = _write_jsonl(Path(tmp) / "run.jsonl", _make_tool_run("4"))
            ok, _, failures = check_agents.check_runs(
                [path], expected_agents=3, required_tools=("4", "cargo")
            )
            self.assertFalse(ok)
            self.assertTrue(any("expected 3" in f for f in failures), failures)
            self.assertTrue(
                any("required tool 'cargo' missing" in f for f in failures), failures
            )

    def test_unexpected_noop_execution_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            rows = _make_tool_run("4")
            rows[1]["jobs"][1]["executed"] = 1
            path = _write_jsonl(Path(tmp) / "run.jsonl", rows)
            ok, _, failures = check_agents.check_runs([path])
            self.assertFalse(ok)
            self.assertTrue(
                any("noop" in f and "bravo=1" in f for f in failures), failures
            )

    def test_shared_fresh_zero_hits_fails_for_multi_agent_only(self):
        with tempfile.TemporaryDirectory() as tmp:
            multi = _write_jsonl(
                Path(tmp) / "multi.jsonl",
                _make_tool_run("4", agents=("alpha", "bravo"), fresh={"hits": 0}),
            )
            ok, _, failures = check_agents.check_runs([multi])
            self.assertFalse(ok)
            self.assertTrue(
                any("0 compiler hits across 2 agents" in f for f in failures), failures
            )

            single = _write_jsonl(
                Path(tmp) / "single.jsonl",
                _make_tool_run("4", agents=("alpha",), fresh={"hits": 0}),
            )
            ok, report, failures = check_agents.check_runs([single])
            self.assertTrue(ok, report)
            self.assertEqual(failures, [])

    def test_read_probe_records_are_accepted(self):
        with tempfile.TemporaryDirectory() as tmp:
            rows = _make_tool_run("cargo")
            rows.append(
                {
                    "tool": "cargo",
                    "phase": "read_first",
                    "corpus_mib": 100.0,
                    "requests": 128,
                    "read_bytes": 16384,
                    "wall_s": 0.05,
                }
            )
            path = _write_jsonl(Path(tmp) / "cargo.jsonl", rows)
            ok, report, failures = check_agents.check_runs([path])
            self.assertTrue(ok, report)
            self.assertEqual(failures, [])

    def test_baseline_mismatches_and_bounds_edge_cases(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = _write_jsonl(
                Path(tmp) / "base.jsonl",
                _make_tool_run(
                    "4",
                    fresh={
                        "wall_s": 1.0,
                        "peak_anon_mib": 100.0,
                        "peak_total_mib": 100.0,
                    },
                    noop={"wall_s": 0.0, "peak_anon_mib": 0.0, "peak_total_mib": 0.0},
                ),
            )
            # Exact +10% float boundary (1.1 vs 1.0) and 0 -> 0 should pass.
            cand_ok = _write_jsonl(
                Path(tmp) / "cand_ok.jsonl",
                _make_tool_run(
                    "4",
                    fresh={
                        "wall_s": 1.1,
                        "peak_anon_mib": 110.0,
                        "peak_total_mib": 150.0,
                    },
                    noop={"wall_s": 0.0, "peak_anon_mib": 0.0, "peak_total_mib": 0.0},
                ),
            )
            ok, report, failures = check_agents.check_runs(
                [cand_ok],
                baseline_paths=[base],
                max_wall_regression_pct=10.0,
                max_memory_regression_pct=10.0,
            )
            self.assertTrue(ok, report)
            self.assertEqual(failures, [])

            # Switching memory metric to peak_total_mib catches 100 -> 150 (+50%).
            ok, _, failures = check_agents.check_runs(
                [cand_ok],
                baseline_paths=[base],
                max_memory_regression_pct=20.0,
                memory_metric="peak_total_mib",
            )
            self.assertFalse(ok)
            self.assertTrue(any("peak_total_mib" in f for f in failures), failures)

            # 0 -> positive baseline regresses by +inf%.
            cand_zero = _write_jsonl(
                Path(tmp) / "cand_zero.jsonl",
                _make_tool_run("4", noop={"wall_s": 0.05, "peak_anon_mib": 0.0}),
            )
            ok, _, failures = check_agents.check_runs(
                [cand_zero], baseline_paths=[base], max_wall_regression_pct=100.0
            )
            self.assertFalse(ok)
            self.assertTrue(any("+inf%" in f for f in failures), failures)

            # Different agent sets between candidate and baseline must fail.
            cand_agents = _write_jsonl(
                Path(tmp) / "cand_agents.jsonl",
                _make_tool_run("4", agents=("alpha", "bravo", "charlie")),
            )
            ok, _, failures = check_agents.check_runs(
                [cand_agents], baseline_paths=[base]
            )
            self.assertFalse(ok)
            self.assertTrue(any("agent mismatch" in f for f in failures), failures)

            # Candidate tool missing from baseline must fail.
            cand_missing = _write_jsonl(
                Path(tmp) / "cand_missing.jsonl", _make_tool_run("unlimited")
            )
            ok, _, failures = check_agents.check_runs(
                [cand_missing], baseline_paths=[base]
            )
            self.assertFalse(ok)
            self.assertTrue(
                any("missing matching record" in f for f in failures), failures
            )


class MalformedRecordTests(unittest.TestCase):
    def _assert_malformed(self, rows, expected_substring: str):
        with tempfile.TemporaryDirectory() as tmp:
            path = _write_jsonl(Path(tmp) / "bad.jsonl", rows)
            ok, report, failures = check_agents.check_runs([path])
            self.assertFalse(ok, report)
            self.assertTrue(
                any(expected_substring in f for f in failures),
                f"Expected {expected_substring!r} in {failures}",
            )

    def test_malformed_json_and_types(self):
        self._assert_malformed(["{not json"], "invalid JSON")
        self._assert_malformed(["[1, 2, 3]"], "expected JSON object")
        self._assert_malformed(
            ['{"tool":"cargo","phase":"fresh","wall_s":NaN}'], "non-finite"
        )
        self._assert_malformed([""], "empty JSONL file")

    def test_missing_fields_and_invalid_values(self):
        bad_phase = _make_record("4", "fresh")
        bad_phase["phase"] = "bogus"
        self._assert_malformed([bad_phase], "unknown phase")

        bool_wall = _make_record("4", "fresh")
        bool_wall["wall_s"] = True
        self._assert_malformed([bool_wall], "'wall_s'")

        neg_mem = _make_record("4", "fresh")
        neg_mem["peak_anon_mib"] = -1
        self._assert_malformed([neg_mem], "'peak_anon_mib'")

        empty_jobs = _make_record("4", "fresh")
        empty_jobs["jobs"] = []
        self._assert_malformed([empty_jobs], "'jobs' must be a non-empty list")

        missing_hits = _make_record("4", "fresh")
        del missing_hits["jobs"][0]["hits"]
        self._assert_malformed([missing_hits], "'hits'")

        bool_exec = _make_record("4", "noop")
        bool_exec["jobs"][0]["executed"] = False
        self._assert_malformed([bool_exec], "'executed'")

        bad_probe = {
            "tool": "4",
            "phase": "read_first",
            "wall_s": 0.1,
            "requests": 1,
            "read_bytes": 1,
        }
        self._assert_malformed([bad_probe], "requires tool 'cargo'")

    def test_duplicates_and_summary_inconsistency(self):
        dup_agent = _make_record("4", "fresh")
        dup_agent["jobs"][1]["agent"] = dup_agent["jobs"][0]["agent"]
        self._assert_malformed([dup_agent], "duplicate agent")

        bad_summary = _make_record("4", "fresh")
        bad_summary["first_s"] = 999.0
        self._assert_malformed([bad_summary], "out of order")

        rows = _make_tool_run("4")
        rows.append(rows[0])
        self._assert_malformed(rows, "duplicate record")

    def test_impossible_per_job_cache_counters(self):
        stores_gt_misses = _make_record("4", "fresh")
        stores_gt_misses["jobs"][0]["misses"] = 1
        stores_gt_misses["jobs"][0]["stores"] = 2
        self._assert_malformed([stores_gt_misses], "stores=2 exceeds misses=1")

        edit_store_no_miss = _make_record("4", "edit")
        edit_store_no_miss["jobs"][1]["misses"] = 0
        edit_store_no_miss["jobs"][1]["stores"] = 1
        self._assert_malformed([edit_store_no_miss], "stores=1 exceeds misses=0")

        noop_hits = _make_record("4", "noop")
        noop_hits["jobs"][0]["hits"] = 1
        self._assert_malformed([noop_hits], "executed=0")

        noop_optional = _make_record("4", "noop")
        noop_optional["jobs"][1]["peer_reuses"] = 2
        noop_optional["jobs"][1]["shared_artifacts"] = 1
        self._assert_malformed([noop_optional], "peer_reuses=2, shared_artifacts=1")

        edit_zero_exec_miss = _make_record("4", "edit")
        edit_zero_exec_miss["jobs"][0]["executed"] = 0
        edit_zero_exec_miss["jobs"][0]["hits"] = 0
        edit_zero_exec_miss["jobs"][0]["misses"] = 1
        edit_zero_exec_miss["jobs"][0]["stores"] = 0
        self._assert_malformed([edit_zero_exec_miss], "executed=0")

        # Invalid int on jobs[0] must not crash or suppress invariant checks on jobs[1].
        mixed = _make_record("4", "fresh")
        mixed["jobs"][0]["stores"] = "bad"
        mixed["jobs"][1]["misses"] = 1
        mixed["jobs"][1]["stores"] = 3
        with tempfile.TemporaryDirectory() as tmp:
            path = _write_jsonl(Path(tmp) / "mixed.jsonl", [mixed])
            ok, report, failures = check_agents.check_runs([path])
            self.assertFalse(ok, report)
            self.assertTrue(any("jobs[0]" in f and "'stores'" in f for f in failures), failures)
            self.assertTrue(
                any("jobs[1]" in f and "stores=3 exceeds misses=1" in f for f in failures),
                failures,
            )

        # Boundary: stores == misses is valid, and omitted optional counters with executed=0 are valid.
        with tempfile.TemporaryDirectory() as tmp:
            rows = _make_tool_run("4")
            rows[0]["jobs"][0]["misses"] = 2
            rows[0]["jobs"][0]["stores"] = 2
            del rows[1]["jobs"][0]["peer_reuses"]
            del rows[1]["jobs"][0]["shared_artifacts"]
            path = _write_jsonl(Path(tmp) / "valid_boundary.jsonl", rows)
            ok, report, failures = check_agents.check_runs([path])
            self.assertTrue(ok, report)
            self.assertEqual(failures, [])

    def test_missing_file_fails_cleanly(self):
        ok, _, failures = check_agents.check_runs([Path("/nonexistent/agents.jsonl")])
        self.assertFalse(ok)
        self.assertTrue(any("cannot read" in f for f in failures), failures)


class CliTests(unittest.TestCase):
    def test_cli_exit_codes(self):
        ok_proc = subprocess.run(
            [sys.executable, str(SCRIPT), str(NVME_JSONL)],
            text=True,
            capture_output=True,
            check=False,
        )
        self.assertEqual(ok_proc.returncode, 0, ok_proc.stderr + ok_proc.stdout)
        self.assertIn("Result: PASS", ok_proc.stdout)

        bad_args = subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                "--max-wall-regression-pct",
                "10",
                str(NVME_JSONL),
            ],
            text=True,
            capture_output=True,
            check=False,
        )
        self.assertEqual(bad_args.returncode, 2)
        self.assertIn("requires --baseline", bad_args.stderr)

        fail_proc = subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                "--baseline",
                str(NVME_JSONL),
                "--max-wall-regression-pct",
                "1",
                str(HDD_JSONL),
            ],
            text=True,
            capture_output=True,
            check=False,
        )
        self.assertEqual(fail_proc.returncode, 1)
        self.assertIn("Result: FAIL", fail_proc.stdout)


if __name__ == "__main__":
    unittest.main()
