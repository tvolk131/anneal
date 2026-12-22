"""Offline checks for scripts/next-compatibility/run.py.

    python3 -I scripts/next-compatibility/test_run.py
"""
import os
import shutil
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import run  # noqa: E402


class ScenarioTests(unittest.TestCase):
    def test_every_scenario_applies_to_the_committed_example(self):
        rels = sorted({rel for _, edits, _ in run.SCENARIOS for rel, _, _ in edits})
        baseline = {}
        for rel in rels:
            with open(os.path.join(run.EXAMPLE, rel)) as fh:
                baseline[rel] = fh.read()
        tmp = tempfile.mkdtemp()
        try:
            for rel in rels:
                os.makedirs(os.path.join(tmp, os.path.dirname(rel)), exist_ok=True)
            for name, edits, expected in run.SCENARIOS:
                run.apply_edits(tmp, baseline, edits)
                self.assertEqual(set(expected), set(run.TARGETS), name)
        finally:
            shutil.rmtree(tmp)

    def test_repair_restores_compatible_inputs(self):
        scenarios = {name: edits for name, edits, _ in run.SCENARIOS}
        self.assertEqual(scenarios["repair"], scenarios["compatible"])

    def test_distinguish_unsupported_from_incompatible_even_when_cli_exits_one(self):
        unsupported = {"exit": 1, "test_exit": 2}
        self.assertTrue(run.matches_native(unsupported, 2))
        self.assertFalse(run.matches_native(unsupported, 1))
        self.assertFalse(run.matches_native({"exit": 1}, 1))
        self.assertFalse(run.matches_native({"exit": 1, "test_exit": -9}, -9))

    def test_check_requires_intended_codes_and_status(self):
        want = run.fails("a.x", status="wrong_cause")
        got = {"exit": 1, "test_code": "test_failed", "status": "wrong_cause", "codes": ["a.x", "a.y"]}
        self.assertTrue(run.check(want, got))
        self.assertFalse(run.check(want, dict(got, status="incompatible")))
        self.assertFalse(run.check(want, dict(got, codes=["a.y"])))
        self.assertFalse(run.check(want, dict(got, exit=0)))
        self.assertTrue(run.check(run.OK, {"exit": 0, "test_code": "ok", "test_exit": 0}))
        self.assertFalse(run.check(run.OK, {"exit": 1, "test_code": "test_failed", "test_exit": 1}))

    def test_sanitize_strips_host_paths(self):
        text = run.sanitize(run.ROOT + "/x /nix/store/" + "a" * 32 + "-python3/bin")
        self.assertEqual(text, "<repo>/x /nix/store/<hash>-python3/bin")


if __name__ == "__main__":
    unittest.main(verbosity=1)
