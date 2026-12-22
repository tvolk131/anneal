"""Offline unit tests for the selection oracle and generators (no anneal binary)."""
import random
import sys
from pathlib import Path
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run  # noqa: E402
from cases import CASES  # noqa: E402


def obs(**overrides):
    base = {"selected": [], "workspace_wide": False, "scoped_exit": 0, "full_exit": 0,
            "full_failed": [], "key_changed": [], "uncacheable_targets": [],
            "changed_files": ["p/a.txt"], "views": {}, "scoped_error": None}
    base.update(overrides)
    return base


def kinds(violations):
    return [v["kind"] for v in violations]


class Oracle(unittest.TestCase):
    def test_action_target(self):
        self.assertEqual(run.action_target("cargo_workspace test-run //:ws foo unit"), "//:ws")
        self.assertEqual(run.action_target("command_test //a/b:t"), "//a/b:t")
        self.assertIsNone(run.action_target("setup"))

    def test_report_parsing(self):
        report = {"actions": [
            {"action": "genrule //a:g", "cache": "none", "code": "ok"},
            {"action": "command_test //b:t", "cache": "local", "code": "test_failed"},
        ], "scope": {"targets": ["//a:g", "//b:t"], "workspace_wide": True}}
        self.assertEqual(run.executed_actions(report), {"genrule //a:g"})
        self.assertEqual(run.failed_targets(report), {"//b:t"})
        self.assertEqual(run.scope_targets(report), ({"//a:g", "//b:t"}, True))
        self.assertEqual(run.executed_actions(None), set())

    def test_clean_selection_passes(self):
        self.assertEqual(run.judge(obs(selected=["//p:t"], key_changed=["//p:t"])), [])

    def test_unsafe_pass_and_missed_failure(self):
        found = run.judge(obs(selected=["//sub:s"], full_exit=1, full_failed=["//:root"],
                              key_changed=["//:root"], changed_files=["sub/a.txt"]))
        self.assertEqual(kinds(found), ["unsafe_pass", "missed_failure", "missed_key_change"])
        self.assertEqual(found[1]["hints"], ["cross_package_source"])

    def test_uncacheable_and_workspace_wide_are_excused(self):
        self.assertEqual(run.judge(obs(key_changed=["//p:t"], uncacheable_targets=["//p:t"])), [])
        self.assertEqual(run.judge(obs(workspace_wide=True, full_exit=1, scoped_exit=1,
                                       full_failed=["//q:t"], key_changed=["//q:t"])), [])

    def test_fail_closed_is_benign(self):
        refused = run.judge(obs(scoped_exit=2, scoped_error="changed files have no verification targets"))
        self.assertEqual(kinds(refused), ["refused_no_targets"])
        self.assertEqual(kinds(run.judge(obs(scoped_exit=1))), ["false_alarm"])
        self.assertTrue(all(k in run.BENIGN for k in kinds(refused)))

    def test_fixture_expectation_and_scope_mismatch(self):
        found = run.judge(obs(views={"affected": {"//p:t"}, "verify": {"//p:t", "//q:t"},
                                     "plan": None}), expect_full="fail")
        self.assertEqual(kinds(found), ["fixture", "scope_mismatch"])

    def test_empty_change_set_hint(self):
        found = run.judge(obs(changed_files=[], full_exit=1, full_failed=["//:t"]))
        self.assertEqual(found[-1]["hints"], ["empty_change_set"])


class Summary(unittest.TestCase):
    def test_summarize_counts_rows_and_kinds(self):
        import json
        import tempfile
        rows = [{"label": "b", "suite": "catalog", "anneal": "x", "status": "ok",
                 "violations": [{"kind": "refused_no_targets"}]},
                {"label": "b", "suite": "catalog", "anneal": "x", "status": "violation",
                 "violations": [{"kind": "unsafe_pass"}]}]
        with tempfile.NamedTemporaryFile("w", suffix=".jsonl", delete=False) as handle:
            handle.write("".join(json.dumps(r) + "\n" for r in rows))
        table = run.summarize([handle.name])
        Path(handle.name).unlink()
        self.assertIn("| b `x` | catalog | 2 | 1 | 1 | 0 | 0 | refused_no_targets 1, unsafe_pass 1 |",
                      table)


class Generators(unittest.TestCase):
    def test_catalog_is_well_formed(self):
        names = [c["name"] for c in CASES]
        self.assertEqual(len(names), len(set(names)))
        for c in CASES:
            self.assertIn(c["expect_full"], ("pass", "fail"), c["name"])
            self.assertTrue(c["steps"], c["name"])
            self.assertIn(".gitignore", c["files"], c["name"])
            for step in c["steps"]:
                self.assertIn(step[0], ("write", "append", "delete", "rename", "git", "commit", "chmod",
                                         "anneal", "wipe_state"))

    def test_random_cases_are_seeded(self):
        self.assertEqual(run.random_case(11), run.random_case(11))
        self.assertNotEqual(run.random_case(11)["files"], run.random_case(12)["files"])

    def test_random_model_invariants_hold_after_mutation(self):
        for seed in range(300):
            model = run.Model(random.Random(seed))
            for _ in range(3):
                model.mutate()
                labels = [model.label(t) for t in model.targets]
                self.assertEqual(len(labels), len(set(labels)), seed)
                gens = []
                for t in model.targets:
                    self.assertIn(t["pkg"], model.packages, seed)
                    for src in t["srcs"]:
                        self.assertIn(src, model.sources, seed)
                        self.assertTrue(model.under(src, t["pkg"]), (seed, src, t))
                    for dep in t["deps"]:
                        self.assertIn(dep, gens, (seed, dep))  # acyclic, producers only
                    if t["kind"] == "gen":
                        gens.append(model.label(t))


if __name__ == "__main__":
    unittest.main()
