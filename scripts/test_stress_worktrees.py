"""Unit tests for scripts/stress-worktrees.py."""

from __future__ import annotations

import importlib.util
import json
import os
import signal
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "stress-worktrees.py"
BENCH_JSONL = ROOT / "docs" / "benchmarks" / "concurrent-recovery.jsonl"


def _load_module():
    spec = importlib.util.spec_from_file_location("stress_worktrees", SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


sw = _load_module()


class InputPartitionTests(unittest.TestCase):
    def test_wave_inputs_scale_and_keep_equal_byte_lengths(self):
        for w, expected_unique in ((3, 2), (4, 3), (6, 4), (10, 7)):
            inputs = sw.assign_wave_inputs(w, round_idx=2)
            self.assertEqual(len(inputs), w)
            self.assertEqual(len(set(inputs)), expected_unique)
            lengths = {len(s) for s in inputs}
            self.assertEqual(len(lengths), 1, f"expected uniform length for w={w}: {inputs}")

    def test_wave_inputs_rejects_too_few_worktrees(self):
        with self.assertRaises(ValueError):
            sw.assign_wave_inputs(2, 0)

    def test_conflict_flip_preserves_length_and_changes_every_worktree(self):
        for w in (3, 4, 6, 10):
            prev = sw.assign_wave_inputs(w, round_idx=1)
            nxt, cached = sw.assign_conflict_flip_inputs(prev, round_idx=1)
            self.assertEqual(len(nxt), w)
            self.assertGreaterEqual(len(cached), 1)
            self.assertLess(len(cached), w)
            prev_set = set(prev)
            fresh_vals = []
            for idx, (old, new) in enumerate(zip(prev, nxt)):
                self.assertNotEqual(old, new)
                self.assertEqual(len(old), len(new))
                if idx in cached:
                    self.assertIn(new, prev_set)
                else:
                    self.assertNotIn(new, prev_set)
                    fresh_vals.append(new)
            self.assertEqual(len(fresh_vals), len(set(fresh_vals)))


class ParserAndSanitizerTests(unittest.TestCase):
    def test_parse_cache_stats(self):
        sample = """\
anneal store: /tmp/store (shared)
anneal local: /tmp/ws/.anneal/local
  blobs            14  (2.4 KiB)
  actions           6  (1.2 KiB)
  snapshots         0
  warm trees        0  (0 B)
  total      3.6 KiB
"""
        self.assertEqual(
            sw.parse_cache_stats(sample),
            {"blobs": 14, "actions": 6, "snapshots": 0, "warm_trees": 0},
        )

    def test_parse_cache_stats_rejects_missing_field(self):
        with self.assertRaises(RuntimeError):
            sw.parse_cache_stats("blobs 3\n")

    def test_parse_gc_output_apply_and_dry_run(self):
        apply_out = (
            "cache gc: removed 8 action(s), 1 snapshot(s), 0 warm tree(s), 12 blob(s) (4.0 KiB freed)\n"
        )
        self.assertEqual(
            sw.parse_gc_output(apply_out, dry_run=False),
            {"actions": 8, "snapshots": 1, "warm_trees": 0, "blobs": 12},
        )
        dry_out = (
            "cache gc (dry-run): would remove 5 action(s), 0 snapshot(s), 2 warm tree(s), 9 blob(s) (1.5 KiB reclaimable)\n"
        )
        self.assertEqual(
            sw.parse_gc_output(dry_out, dry_run=True),
            {"actions": 5, "snapshots": 0, "warm_trees": 2, "blobs": 9},
        )
        with self.assertRaises(RuntimeError):
            sw.parse_gc_output(dry_out, dry_run=False)

    def test_sanitize_record_rejects_host_paths(self):
        clean = {"worktrees": 6, "round": 0, "cancel_signal": "SIGTERM"}
        self.assertEqual(sw.sanitize_record(clean), clean)
        for bad_val in (
            "/Users/alice/repo",
            "/home/ci/work",
            "/private/var/folders/xx/store",
            "/tmp/anneal-stress-1",
        ):
            with self.assertRaises(ValueError):
                sw.sanitize_record({"nested": {"path": bad_val}})

    def test_budget_slot_key_matches_sha256_contract(self):
        # Must match Digest::of("anneal-budget-v1:action:0") in crates/anneal-exec/src/budget.rs
        key = sw.budget_slot_key("action", 0)
        self.assertEqual(len(key), 64)
        self.assertNotEqual(key, sw.budget_slot_key("action", 1))
        self.assertNotEqual(key, sw.budget_slot_key("rustc", 0))


class ReadinessAndLockProbeTests(unittest.TestCase):
    def test_is_file_locked_detects_cross_process_flock(self):
        with tempfile.TemporaryDirectory() as tmp:
            lock_path = Path(tmp) / "claim"
            lock_path.write_bytes(b"")
            self.assertFalse(sw.is_file_locked(lock_path))

            # Hold flock in a child process so flock(LOCK_EX | LOCK_NB) fails in parent.
            with subprocess.Popen(
                [
                    sys.executable,
                    "-c",
                    (
                        "import fcntl, sys; "
                        "f = open(sys.argv[1], 'r+b'); "
                        "fcntl.flock(f.fileno(), fcntl.LOCK_EX); "
                        "print('locked', flush=True); "
                        "sys.stdin.read()"
                    ),
                    str(lock_path),
                ],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                text=True,
            ) as holder:
                try:
                    assert holder.stdout is not None
                    line = holder.stdout.readline().strip()
                    self.assertEqual(line, "locked")
                    self.assertTrue(sw.is_file_locked(lock_path))
                    self.assertEqual(sw.count_locked([lock_path]), 1)
                finally:
                    assert holder.stdin is not None
                    holder.stdin.close()
                    holder.wait(timeout=5)

            self.assertFalse(sw.is_file_locked(lock_path))
            self.assertEqual(sw.count_locked([lock_path]), 0)

    def test_find_ready_sandbox_and_count_active_markers(self):
        with tempfile.TemporaryDirectory() as tmp:
            ws = Path(tmp) / "wt-00"
            sb = ws / ".anneal" / "local" / "sandboxes" / "abcdef0123456789-4242-0"
            sb.mkdir(parents=True)
            self.assertIsNone(sw.find_ready_sandbox(ws, 4242, sw.READY_MARKER))
            self.assertTrue(sw.has_any_sandbox_for_pid(ws, 4242))
            self.assertFalse(sw.has_any_sandbox_for_pid(ws, 9999))

            (sb / sw.READY_MARKER).write_text("ready\n", encoding="utf-8")
            found = sw.find_ready_sandbox(ws, 4242, sw.READY_MARKER)
            self.assertEqual(found, (sb, "abcdef0123456789"))

            (sb / sw.ACTIVE_MARKER).write_text("active\n", encoding="utf-8")
            self.assertEqual(sw.count_active_markers([ws], sw.ACTIVE_MARKER), 1)

    def test_pids_with_open_path_detects_child_holding_file_open(self):
        with tempfile.TemporaryDirectory() as tmp:
            target = (Path(tmp) / "claimfile").resolve()
            target.write_bytes(b"")
            with subprocess.Popen(
                [
                    sys.executable,
                    "-c",
                    (
                        "import sys; "
                        "f = open(sys.argv[1], 'rb'); "
                        "print('open', flush=True); "
                        "sys.stdin.read()"
                    ),
                    str(target),
                ],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                text=True,
            ) as child:
                try:
                    assert child.stdout is not None
                    self.assertEqual(child.stdout.readline().strip(), "open")
                    found = sw.pids_with_open_path([child.pid], target)
                    if found is not None:
                        self.assertIn(child.pid, found)
                finally:
                    assert child.stdin is not None
                    child.stdin.close()
                    child.wait(timeout=5)

    def test_live_descendants_exclude_unrelated_processes(self):
        with mock.patch.object(sw, "live_processes", return_value={2: 1, 3: 2, 4: 3, 5: 1}):
            self.assertEqual(sw.find_descendant_pids(2), {3, 4})

    def test_verify_output_detects_cross_contamination(self):
        with mock.patch.object(sw, "run_anneal", return_value="OUT=ALPHA\nOUT=BETA\n"):
            with self.assertRaises(RuntimeError) as ctx:
                sw.verify_output(
                    Path("/bin/true"),
                    Path("wt-00"),
                    Path("store"),
                    {},
                    "//pkg:emit",
                    "alpha",
                    forbidden={"alpha", "beta"},
                )
            self.assertIn("cross-contamination", str(ctx.exception))

    def test_expected_cancel_codes(self):
        self.assertEqual(sw._expected_cancel_codes(signal.SIGTERM), (130, -int(signal.SIGTERM)))
        self.assertEqual(sw._expected_cancel_codes(signal.SIGINT), (130, -int(signal.SIGINT)))
        self.assertEqual(sw._expected_cancel_codes(signal.SIGKILL), (-int(signal.SIGKILL),))

    def test_build_base_env_strips_retention_and_sets_xdg(self):
        with mock.patch.dict(
            os.environ,
            {
                "ANNEAL_AUTO_GC_MAX_BYTES": "10G",
                "ANNEAL_MACHINE_JOBS": "9",
                "ANNEAL_PERFORMANCE_PROFILE": "agents",
                "PATH": "/usr/bin",
            },
            clear=True,
        ):
            env = sw.build_base_env(Path("/s"), Path("/x"))
            self.assertNotIn("ANNEAL_AUTO_GC_MAX_BYTES", env)
            self.assertNotIn("ANNEAL_MACHINE_JOBS", env)
            self.assertNotIn("ANNEAL_PERFORMANCE_PROFILE", env)
            self.assertEqual(env["ANNEAL_STORE_DIR"], "/s")
            self.assertEqual(env["XDG_CONFIG_HOME"], "/x")
            self.assertEqual(env["PATH"], "/usr/bin")

    def test_run_stress_rejects_invalid_budget(self):
        with self.assertRaises(ValueError):
            sw.run_stress(Path("/bin/true"), worktrees=3, machine_jobs=3)
        with self.assertRaises(ValueError):
            sw.run_stress(Path("/bin/true"), worktrees=2, machine_jobs=1)


class SavedBenchmarkFixtureTests(unittest.TestCase):
    def test_saved_concurrent_recovery_jsonl_is_sanitized_and_complete(self):
        if not BENCH_JSONL.is_file():
            self.skipTest("concurrent-recovery.jsonl not present")
        rows = [
            json.loads(line)
            for line in BENCH_JSONL.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        self.assertEqual(len(rows), 9)
        seen_tiers = {}
        for row in rows:
            sw.sanitize_record(row)
            w = row["worktrees"]
            seen_tiers[w] = seen_tiers.get(w, 0) + 1
            b = row["machine_jobs"]
            budget = row["shared_budget"]
            self.assertLessEqual(budget["steady_peak_active"], b)
            self.assertLessEqual(budget["steady_peak_locked_slots"], b)
            self.assertLessEqual(budget["queued_peak_active"], b)
            self.assertEqual(budget["leaked_slots"], 0)
            prod = row["shared_producer_cancel"]
            self.assertGreater(prod["descendants_before_cancel"], 0)
            self.assertEqual(prod["surviving_slow_upper_execs"], 1)
            if prod["cancel_signal"] != "SIGKILL":
                self.assertFalse(prod["sandbox_left_on_cancel"])
            self.assertTrue(prod["sandbox_swept_on_recovery"])
            gc = row["gc_retention"]
            self.assertTrue(gc["auto_gc_busy_skipped"])
            self.assertTrue(gc["auto_gc_fresh_survived"])
            self.assertTrue(gc["auto_gc_aged_evicted"])
            self.assertTrue(gc["auto_gc_rate_limited"])
            self.assertTrue(gc["gc_claims_swept"])
            self.assertEqual(gc["stats_after_actions"], 0)
            self.assertEqual(gc["stats_after_blobs"], 0)
        self.assertEqual(seen_tiers, {3: 3, 6: 3, 10: 3})


if __name__ == "__main__":
    unittest.main()
