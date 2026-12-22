#!/usr/bin/env python3
"""Offline stdlib unit tests for scripts/next-reliability/study.py (no binary, no network)."""

from __future__ import annotations

import os
import shutil
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import study  # noqa: E402


class ReliabilityStudyUnitTests(unittest.TestCase):
    def test_config_enforces_750mib_and_3_workspace_hard_caps(self):
        cfg = study.resolve_config("standard", {})
        self.assertEqual(cfg["scratch_cap"], 750 * study.MIB)
        self.assertEqual(cfg["concurrency"], 3)

        with self.assertRaises(ValueError):
            study.resolve_config("standard", {"scratch_cap": 751 * study.MIB})
        with self.assertRaises(ValueError):
            study.resolve_config("standard", {"scratch_cap": 0})
        with self.assertRaises(ValueError):
            study.resolve_config("standard", {"concurrency": 4})
        with self.assertRaises(ValueError):
            study.resolve_config("standard", {"concurrency": 0})
        with self.assertRaises(ValueError):
            study.resolve_config("quick", {"rounds": 0})
        with self.assertRaises(ValueError):
            study.resolve_config("quick", {"gc_budget": 0})

    def test_round_plan_is_deterministic_and_alternates_signals(self):
        p0 = study.round_plan(42, 0)
        p0_again = study.round_plan(42, 0)
        p1 = study.round_plan(42, 1)
        self.assertEqual(p0, p0_again)
        self.assertEqual(p0["signal"], "SIGKILL")
        self.assertEqual(p1["signal"], "SIGTERM")
        self.assertNotEqual(p0["edit_target"], p1["edit_target"])

    def test_expected_oracle_output_and_stdout_extraction(self):
        out = study.expected_oracle_output(42, "demo")
        self.assertIn("TAG=demo\n", out)
        self.assertIn("SEED=42\n", out)
        wrapped = "exec mode: 0 incremental / 1 hermetic target(s)\n      ok  build\n" + out
        self.assertEqual(study.extract_appbin_stdout(wrapped), out)

    def test_parse_gc_counts_handles_dry_run_real_and_staging(self):
        dry_txt = (
            "cache gc: would remove 2 abandoned staging file(s) (12 B, included in total)\n"
            "cache gc (dry-run): would remove 3 action(s), 1 snapshot(s), 0 warm tree(s), 5 blob(s) (1.0 KiB reclaimable)\n"
        )
        self.assertEqual(
            study.parse_gc_counts(dry_txt, dry_run=True),
            {"actions": 3, "snapshots": 1, "warm_trees": 0, "blobs": 5, "staging": 2},
        )
        real_txt = "cache gc: removed 3 action(s), 1 snapshot(s), 0 warm tree(s), 5 blob(s) (1.0 KiB freed)\n"
        self.assertEqual(
            study.parse_gc_counts(real_txt, dry_run=False),
            {"actions": 3, "snapshots": 1, "warm_trees": 0, "blobs": 5, "staging": 0},
        )

    def test_sanitize_replaces_root_binary_home_and_user(self):
        home = os.path.expanduser("~")
        user = os.environ.get("USER", "")
        payload = {
            "path": "/tmp/rel-root/store/objects",
            "bin": "/abs/bin/anneal",
            "home": f"{home}/work",
            "nested": [f"owner={user}" if len(user) >= 3 else "owner=x"],
        }
        cleaned = study.sanitize(payload, "/tmp/rel-root", {"/abs/bin/anneal": "<anneal>"})
        self.assertEqual(cleaned["path"], "<root>/store/objects")
        self.assertEqual(cleaned["bin"], "<anneal>")
        self.assertEqual(cleaned["home"], "~/work")
        if len(user) >= 3:
            self.assertEqual(cleaned["nested"][0], "owner=<user>")

    def test_remove_refuses_root_itself_and_outside_paths(self):
        tmp = Path(tempfile.mkdtemp(prefix="test-next-rel-")).resolve()
        outside = Path(tempfile.mkdtemp(prefix="test-next-rel-out-")).resolve()
        try:
            s = study.ReliabilityStudy(Path("/bin/true"), study.resolve_config("quick", {}), 1, tmp)
            with self.assertRaises(study.StudyError):
                s.remove(tmp)
            with self.assertRaises(study.StudyError):
                s.remove(outside)
            inside = tmp / "ws" / "child"
            inside.mkdir(parents=True)
            (inside / "f").write_text("ok")
            s.remove(inside)
            self.assertFalse(inside.exists())
        finally:
            shutil.rmtree(tmp, ignore_errors=True)
            shutil.rmtree(outside, ignore_errors=True)


if __name__ == "__main__":
    unittest.main()
