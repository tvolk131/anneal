#!/usr/bin/env python3
"""Offline unit tests for scripts/outcome-mutations/."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import unittest
from collections import Counter
from pathlib import Path
from unittest.mock import patch

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import classifier  # noqa: E402
import cli  # noqa: E402
import corpus  # noqa: E402
import mutators  # noqa: E402
import overlays  # noqa: E402
import replay  # noqa: E402


def _make_verify(
    *,
    rc: int = 0,
    ok: bool | None = True,
    complete: bool | None = True,
    infra: bool = False,
    executed: int = 1,
    hits: int = 0,
    failed_actions: list[str] | None = None,
    failure_codes: list[str] | None = None,
) -> classifier.VerifyOutcome:
    return classifier.VerifyOutcome(
        rc=rc,
        ok=ok,
        complete=complete,
        infra_error=infra,
        executed_actions=executed,
        local_hits=hits,
        failed_actions=failed_actions or [],
        failure_codes=failure_codes or [],
        elapsed_s=0.1,
    )


class TestMutators(unittest.TestCase):
    def test_python_ast_mutator_skips_type_checking_and_stays_valid(self) -> None:
        src = (
            "if TYPE_CHECKING:\n"
            "    x = 1 < 2\n"
            "\n"
            "def score(a: int, b: int) -> int:\n"
            "    '''Docstring with a < b and True.'''\n"
            "    if a <= b and a != 0:\n"
            "        return a + b\n"
            "    return 0\n"
        )
        ms = mutators.generate_python_ast_mutants("click", "src/click/demo.py", src)
        self.assertGreaterEqual(len(ms), 5)
        # Ensure nothing mutated line 2 (TYPE_CHECKING) or line 5 (docstring)
        self.assertFalse(any(m.line in (2, 5) for m in ms))
        ops = {m.operator for m in ms}
        self.assertIn("py_cmp_boundary", ops)
        self.assertIn("py_bool_op", ops)
        self.assertIn("py_return_type_mismatch", ops)

    def test_rust_mutator_skips_comments_strings_and_cfg_test(self) -> None:
        src = (
            "// comment: a == b && c <= d\n"
            "pub fn check(a: u64, b: u64) -> bool {\n"
            "    let s = \"a == b\";\n"
            "    if a >= b && a != 0 {\n"
            "        return true;\n"
            "    }\n"
            "    let h = a.rotate_left(13);\n"
            "    h == b\n"
            "}\n"
            "#[cfg(test)]\n"
            "mod tests {\n"
            "    fn t() { assert!(1 == 1); }\n"
            "}\n"
        )
        ms = mutators.generate_rust_mutants("semver", "src/eval.rs", src)
        self.assertGreaterEqual(len(ms), 5)
        # Never mutates comment line 1, string line 3, or #[cfg(test)] line 12
        self.assertFalse(any(m.line in (1, 3, 12) for m in ms))
        ops = {m.operator for m in ms}
        self.assertIn("rs_cmp_ge", ops)
        self.assertIn("rs_bool_and", ops)
        self.assertIn("rs_bit_shift", ops)

    def test_c_mutator_skips_comments_macros_loops_and_null_guards(self) -> None:
        src = (
            "#include <stdio.h>\n"
            "/* block a == b */\n"
            "int parse(const char *p, int n) {\n"
            "    if (p == NULL) return 0;\n"
            "    for (int i = 0; i < n; i++) {}\n"
            "    if (n >= 4 && n != 8) {\n"
            "        unsigned x = (unsigned)n;\n"
            "        x ^= x >> 15;\n"
            "        return 1;\n"
            "    }\n"
            "    return 0;\n"
            "}\n"
            "#ifdef SDS_TEST_MAIN\n"
            "int main() { return 0; }\n"
            "#endif\n"
        )
        ms = mutators.generate_c_mutants("sds", "sds.c", src)
        self.assertGreaterEqual(len(ms), 5)
        # Never mutates #include (1), comment (2), NULL check (4), for-loop (5), or SDS_TEST_MAIN (14)
        self.assertFalse(any(m.line in (1, 2, 4, 5, 14) for m in ms))
        ops = {m.operator for m in ms}
        self.assertIn("c_cmp_ge", ops)
        self.assertIn("c_rshift_off_by_one", ops)
        self.assertIn("c_xor_assign", ops)

    def test_js_and_dts_mutators(self) -> None:
        js = (
            "// comment a === b\n"
            "export function run(x, y) {\n"
            "  if (!x) return false\n"
            "  if (x === y && x >= 1) return true\n"
            "  return x + 1\n"
            "}\n"
        )
        ms = mutators.generate_js_ts_mutants("trough", "lib/index.js", js)
        self.assertGreaterEqual(len(ms), 5)
        self.assertFalse(any(m.line == 1 for m in ms))

        dts = "export interface Proc {\n  freeze(): this\n  stringify(): string\n}\n"
        dms = mutators.generate_js_ts_mutants("unified", "index.d.ts", dts)
        self.assertGreaterEqual(len(dms), 2)
        self.assertTrue(all(m.category == "type_declaration" for m in dms))

    def test_seeded_selection_determinism_and_disjoint_sharding(self) -> None:
        dummy = [
            mutators.Mutant(
                id=f"repo:op:{i:02d}",
                repo="repo",
                language="python",
                path=f"f{i % 3}.py",
                line=i + 1,
                operator="op",
                category=f"cat{i % 4}",
                origin="ast_generated",
                description="d",
                old_text="a",
                new_text="b",
            )
            for i in range(40)
        ]
        s1 = mutators.select_repo_mutants(dummy, per_repo=18, seed=42)
        s2 = mutators.select_repo_mutants(dummy, per_repo=18, seed=42)
        s3 = mutators.select_repo_mutants(dummy, per_repo=18, seed=99)
        self.assertEqual([m.id for m in s1], [m.id for m in s2])
        self.assertNotEqual([m.id for m in s1], [m.id for m in s3])
        self.assertEqual(len(s1), 18)

        # Shards 1/4..4/4 partition s1 exactly with zero overlap and complete union
        shards = [
            mutators.apply_global_sample_and_shard(s1, seed=42, shard=(k, 4))
            for k in range(1, 5)
        ]
        flat = [m.id for sh in shards for m in sh]
        self.assertEqual(len(flat), len(set(flat)))
        self.assertEqual(set(flat), {m.id for m in s1})

    def test_apply_mutant_rejects_invalid_and_traversal(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / "a.py").write_text("x = 1\n", encoding="utf-8")

            m_escape = mutators.Mutant("1", "r", "python", "../outside.py", 1, "op", "c", "curated_invalid_patch", "d", "a", "b")
            ok, _, err = mutators.apply_mutant(root, m_escape)
            self.assertFalse(ok)
            self.assertIn("escapes", err or "")

            m_noop = mutators.Mutant("2", "r", "python", "a.py", 1, "op", "c", "curated_invalid_patch", "d", "x = 1", "x = 1")
            ok, _, err = mutators.apply_mutant(root, m_noop)
            self.assertFalse(ok)
            self.assertEqual(err, "empty_noop_patch")

            m_miss = mutators.Mutant("3", "r", "python", "a.py", 1, "op", "c", "curated_invalid_patch", "d", "NOPE", "YES")
            ok, _, err = mutators.apply_mutant(root, m_miss)
            self.assertFalse(ok)
            self.assertEqual(err, "anchor_not_found")

            m_good = mutators.Mutant("4", "r", "python", "a.py", 1, "op", "c", "ast_generated", "d", "1", "2", 4, 5, True)
            ok, orig, err = mutators.apply_mutant(root, m_good)
            self.assertTrue(ok)
            self.assertIsNone(err)
            self.assertEqual(orig, b"x = 1\n")
            self.assertEqual((root / "a.py").read_text(encoding="utf-8"), "x = 2\n")


class TestClassifier(unittest.TestCase):
    def test_all_primary_verdicts_and_repairs(self) -> None:
        green = _make_verify(rc=0, ok=True, complete=True)
        red = _make_verify(rc=1, ok=False, complete=True, failed_actions=["command_test //:t"], failure_codes=["test_failed"])
        infra = _make_verify(rc=124, ok=False, complete=False, infra=True)

        # 1. invalid_patch
        c = classifier.classify_trial(
            applied=False, apply_error="anchor_not_found", unsupported_reason=None,
            ordinary_verify=None, ordinary_doc=None, full_verify=None, clean_store_verify=None,
            oracle_passed=None, oracle_infra_error=False, oracle_failure_kind=None, oracle_kind=None, repair_warm=None,
        )
        self.assertEqual(c.verdict, "invalid_patch")
        self.assertEqual(c.repair_status, "not_applicable")

        # 2. unsupported
        c = classifier.classify_trial(
            applied=True, apply_error=None, unsupported_reason="nightly cargo-fuzz",
            ordinary_verify=green, ordinary_doc={}, full_verify=None, clean_store_verify=None,
            oracle_passed=None, oracle_infra_error=False, oracle_failure_kind=None, oracle_kind=None, repair_warm=green,
        )
        self.assertEqual(c.verdict, "unsupported")
        self.assertFalse(c.is_genuine_false_green)
        self.assertEqual(c.repair_status, "passed")

        # 3. killed
        c = classifier.classify_trial(
            applied=True, apply_error=None, unsupported_reason=None,
            ordinary_verify=red, ordinary_doc={}, full_verify=None, clean_store_verify=None,
            oracle_passed=False, oracle_infra_error=False, oracle_failure_kind="test_failure", oracle_kind="native_command", repair_warm=green,
        )
        self.assertEqual(c.verdict, "killed")
        self.assertEqual(c.kill_kind, "test_failure")
        self.assertEqual(c.repair_status, "passed")

        # 4. selection_miss (genuine false green!)
        c = classifier.classify_trial(
            applied=True, apply_error=None, unsupported_reason=None,
            ordinary_verify=green, ordinary_doc={}, full_verify=red, clean_store_verify=None,
            oracle_passed=False, oracle_infra_error=False, oracle_failure_kind="test_failure", oracle_kind="native_command", repair_warm=green,
        )
        self.assertEqual(c.verdict, "selection_miss")
        self.assertTrue(c.is_genuine_false_green)

        # 5. cache_problem (stale green!)
        c = classifier.classify_trial(
            applied=True, apply_error=None, unsupported_reason=None,
            ordinary_verify=green, ordinary_doc={}, full_verify=green, clean_store_verify=red,
            oracle_passed=False, oracle_infra_error=False, oracle_failure_kind="test_failure", oracle_kind="native_command", repair_warm=green,
        )
        self.assertEqual(c.verdict, "cache_problem")
        self.assertTrue(c.is_genuine_false_green)

        # 6. coverage_false_green (genuine false green!)
        c = classifier.classify_trial(
            applied=True, apply_error=None, unsupported_reason=None,
            ordinary_verify=green, ordinary_doc={}, full_verify=green, clean_store_verify=green,
            oracle_passed=False, oracle_infra_error=False, oracle_failure_kind="test_failure", oracle_kind="native_command", repair_warm=green,
        )
        self.assertEqual(c.verdict, "coverage_false_green")
        self.assertTrue(c.is_genuine_false_green)

        # 7. equivalent_or_surviving (NOT false green!)
        c = classifier.classify_trial(
            applied=True, apply_error=None, unsupported_reason=None,
            ordinary_verify=green, ordinary_doc={}, full_verify=green, clean_store_verify=green,
            oracle_passed=True, oracle_infra_error=False, oracle_failure_kind=None, oracle_kind="native_command", repair_warm=green,
        )
        self.assertEqual(c.verdict, "equivalent_or_surviving")
        self.assertFalse(c.is_genuine_false_green)

        # 8. anneal_only_failure
        c = classifier.classify_trial(
            applied=True, apply_error=None, unsupported_reason=None,
            ordinary_verify=red, ordinary_doc={}, full_verify=None, clean_store_verify=None,
            oracle_passed=True, oracle_infra_error=False, oracle_failure_kind=None, oracle_kind="native_command", repair_warm=green,
        )
        self.assertEqual(c.verdict, "anneal_only_failure")

        # 9. infra_error
        c = classifier.classify_trial(
            applied=True, apply_error=None, unsupported_reason=None,
            ordinary_verify=infra, ordinary_doc={}, full_verify=None, clean_store_verify=None,
            oracle_passed=None, oracle_infra_error=False, oracle_failure_kind=None, oracle_kind=None, repair_warm=green,
        )
        self.assertEqual(c.verdict, "infra_error")

        # 10. unconfirmed_kill (ordinary verify red, but NO second independent oracle result)
        c = classifier.classify_trial(
            applied=True, apply_error=None, unsupported_reason=None,
            ordinary_verify=red, ordinary_doc={}, full_verify=None, clean_store_verify=None,
            oracle_passed=None, oracle_infra_error=False, oracle_failure_kind=None, oracle_kind=None,
            repair_warm=green,
        )
        self.assertEqual(c.verdict, "unconfirmed_kill")
        self.assertEqual(c.kill_kind, "test_failure")
        self.assertFalse(c.is_genuine_false_green)

        # 11. unconfirmed_green (ordinary + full + clean-store green, but NO second independent oracle result)
        c = classifier.classify_trial(
            applied=True, apply_error=None, unsupported_reason=None,
            ordinary_verify=green, ordinary_doc={}, full_verify=green, clean_store_verify=green,
            oracle_passed=None, oracle_infra_error=False, oracle_failure_kind=None, oracle_kind=None,
            repair_warm=green,
        )
        self.assertEqual(c.verdict, "unconfirmed_green")
        self.assertFalse(c.is_genuine_false_green)

        # 12. repair_cache_problem
        c = classifier.classify_trial(
            applied=True, apply_error=None, unsupported_reason=None,
            ordinary_verify=red, ordinary_doc={}, full_verify=None, clean_store_verify=None,
            oracle_passed=False, oracle_infra_error=False, oracle_failure_kind="test_failure", oracle_kind="native_command",
            repair_warm=red, repair_clean=green,
        )
        self.assertEqual(c.verdict, "cache_problem")
        self.assertEqual(c.repair_status, "repair_cache_problem")


class TestSummaryZeroDenominator(unittest.TestCase):
    def test_zero_denominator_returns_null_rate_and_separates_unconfirmed(self) -> None:
        import argparse

        ns = argparse.Namespace(
            seed=1, per_repo=10, sample=None, shard=None, mode="baseline", retries=1, max_scratch_mib=600
        )
        recs = [
            {
                "id": "u1", "repo": "unified", "language": "typescript", "applied": True,
                "same_length": True, "verdict": "unconfirmed_kill", "kill_kind": "test_failure",
                "origin": "lexer_generated", "repair_status": "passed",
            },
            {
                "id": "u2", "repo": "unified", "language": "typescript", "applied": True,
                "same_length": False, "verdict": "unconfirmed_green", "kill_kind": None,
                "origin": "lexer_generated", "repair_status": "passed",
            },
        ]
        summary = cli.build_summary(
            recs, [], args=ns, anneal_bin=Path("/nonexistent/anneal"),
            elapsed_s=1.0, peak_scratch_mib=10.0, repo_meta={}, shortcut_violations=[], extra_roots=[],
        )
        self.assertIsNone(summary["totals"]["anneal_detection_rate_on_oracle_killed_pct"])
        self.assertEqual(summary["totals"]["verdicts"]["killed"], 0)
        self.assertEqual(summary["totals"]["verdicts"]["unconfirmed_kill"], 1)
        self.assertEqual(summary["totals"]["verdicts"]["equivalent_or_surviving"], 0)
        self.assertEqual(summary["totals"]["verdicts"]["unconfirmed_green"], 1)
        self.assertEqual(summary["by_repo"]["unified"]["unconfirmed_kill"], 1)
        self.assertEqual(summary["by_repo"]["unified"]["unconfirmed_green"], 1)


class TestReviewedRegressions(unittest.TestCase):
    def test_integrated_cli_replay_matches_reviewed_edits_and_native_suites(self):
        reports = cli.REVIEWED_REPROS.parent
        rows = [json.loads(line) for line in
                (reports / "outcomes-mutations-replay.jsonl").read_text().splitlines()]
        summary = json.loads((reports / "outcomes-mutations-replay-summary.json").read_text())
        replay.check(rows, summary, binary=summary["anneal_sha256"])
        with self.assertRaisesRegex(ValueError, "duplicate"):
            replay.check(rows[:-1] + rows[:1], summary)
        with self.assertRaisesRegex(ValueError, "binaries"):
            replay.check(rows, summary, binary="wrong")
        with self.assertRaisesRegex(ValueError, "reviewed path"):
            replay.check([dict(rows[0], path="changed"), *rows[1:]], summary)
        with self.assertRaisesRegex(ValueError, "counts"):
            replay.check(rows, dict(summary, totals=dict(summary["totals"], mutants_total=0)))

    def test_reviewed_repros_cover_all_independently_confirmed_misses(self):
        expected = cli.reviewed_regressions(corpus.load_corpus_specs())
        reports = cli.REVIEWED_REPROS.parent
        rows = [json.loads(line) for line in (reports / "outcome-mutations.jsonl").read_text().splitlines()]
        totals = json.loads((reports / "outcome-mutations-summary.json").read_text())["totals"]
        self.assertEqual(len(rows), len({r["id"] for r in rows}))
        self.assertEqual(len(rows), totals["mutants_total"])
        self.assertEqual(sum(r["applied"] for r in rows), totals["mutants_executed"])
        self.assertEqual(Counter(r["verdict"] for r in rows), Counter(totals["verdicts"]))
        misses = {r["id"]: r for r in rows if r["is_genuine_false_green"]}
        self.assertEqual(misses.keys(), expected.keys())
        for row in rows:
            if row["applied"]:
                self.assertEqual(row["repair_status"], "passed", row["id"])
                self.assertTrue(row["repair_verify"]["complete"] and row["repair_verify"]["ok"])
            if row["verdict"] in ("killed", "coverage_false_green", "equivalent_or_surviving"):
                self.assertEqual(row["oracle"]["oracle_kind"], "native_command")
                self.assertFalse(row["oracle"]["infra_error"])
                self.assertIs(row["oracle"]["passed"], row["verdict"] == "equivalent_or_surviving")
        for mid, row in misses.items():
            self.assertTrue(row["ordinary_verify"]["ok"] and row["full_verify"]["ok"], mid)
            self.assertEqual(row["coverage_status"], expected[mid]["coverage_before"])
            self.assertEqual(expected[mid]["after_verdict"], "killed")
            self.assertEqual(expected[mid]["after_repair_status"], "passed")
            self.assertTrue(expected[mid]["overlay_baseline_ok"])

    def test_gate_requires_expected_failure_native_agreement_and_repair(self):
        expected = next(iter(cli.reviewed_regressions(corpus.load_corpus_specs()).values()))
        row = dict(id=expected["id"], repo=expected["repo"], mode="overlay", verdict="killed",
                   ordinary_verify=dict(rc=1, ok=False, failed_actions=expected["after_failed_actions"]),
                   oracle=dict(oracle_kind="native_command", passed=False, infra_error=False,
                               failing_suite=expected["before_oracle_suite"]),
                   repair_status="passed", repair_verify=dict(rc=0, ok=True, complete=True))
        self.assertTrue(cli.check_regression(row, expected))
        for change in [
            dict(mode="baseline"), dict(verdict="unconfirmed_kill"),
            dict(ordinary_verify=dict(row["ordinary_verify"], failed_actions=["unrelated"])),
            dict(oracle=dict(row["oracle"], passed=True)),
            dict(oracle=dict(row["oracle"], infra_error=True)),
            dict(oracle=dict(row["oracle"], failing_suite="unrelated")),
            dict(repair_verify=dict(row["repair_verify"], complete=False)),
        ]:
            self.assertFalse(cli.check_regression(dict(row, **change), expected))


class TestOverlaysSanitizationAndCLI(unittest.TestCase):
    def test_timeout_allows_anneal_to_clean_up_action_groups(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            tool = root / "anneal"
            tool.write_text(
                "#!/bin/sh\n"
                'trap \'echo stopped > "$2/stopped"; exit 0\' TERM\n'
                "while :; do sleep 0.05; done\n"
            )
            tool.chmod(0o755)
            rc, report, _, _ = corpus.run_anneal_json(
                tool, root, ["verify"], store_dir=root / "store", tmp_dir=root / "tmp", timeout_s=1
            )
            self.assertEqual(rc, 124)
            self.assertTrue(report["infra_timeout"])
            self.assertTrue((root / "stopped").exists())

    def test_oracle_timeout_cannot_confirm_a_regression(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            for repo in ("tomli", "cjson", "trough"):
                with self.subTest(repo=repo), patch(
                    "oracles.subprocess.run", side_effect=subprocess.TimeoutExpired(["test"], 15)
                ):
                    result = cli.run_independent_oracle(
                        repo, root, anneal_bin=root / "anneal", tmp_dir=root / "tmp",
                        store_dirs=[], clean_store_dir=root / "clean",
                    )
                    self.assertTrue(result.infra_error)
                    self.assertEqual(result.failure_kind, "infra_error")
                    self.assertIsNone(result.failing_suite)

    def test_overlay_shortcut_audit_is_clean(self) -> None:
        violations = overlays.audit_overlays_no_shortcuts()
        self.assertEqual(violations, [])

    def test_sanitization_and_truncation(self) -> None:
        home = str(Path.home())
        user = os.environ.get("USER") or Path.home().name
        raw = {
            "a": f"{home}/secret/path and {corpus.REPO_ROOT}/foo",
            "long": "x" * 1000,
        }
        cleaned = corpus.sanitize_obj(raw, max_str=120)
        self.assertNotIn(home, cleaned["a"])
        if len(user) >= 3:
            self.assertNotIn(user, cleaned["a"])
        self.assertIn("<home>", cleaned["a"])
        self.assertIn("<repo>", cleaned["a"])
        self.assertLessEqual(len(cleaned["long"]), 120)
        with patch.dict(os.environ, {"USER": "root", "HOME": "/root"}):
            self.assertEqual(corpus.sanitize_text("home=/root/cache"), "home=<home>/cache")
            self.assertEqual(corpus.sanitize_text("ers/root/private/cache"), "<sanitized-path>")

    def test_cli_dry_run_and_budget_cap_and_resume(self) -> None:
        rc = cli.main(["--dry-run", "--seed", "7", "--per-repo", "5", "--shard", "1/2"])
        self.assertEqual(rc, 0)
        with self.assertRaises(SystemExit):
            cli.main(["--dry-run", "--max-scratch-mib", "700"])

        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "prev.jsonl"
            p.write_text(
                json.dumps({"id": "m1", "verdict": "killed"}) + "\n"
                + json.dumps({"id": "m2", "verdict": "infra_error"}) + "\n",
                encoding="utf-8",
            )
            done = cli.load_completed_jsonl(p)
            self.assertIn("m1", done)
            self.assertNotIn("m2", done)  # infra_error must be retried on resume


if __name__ == "__main__":
    unittest.main()
