#!/usr/bin/env python3
"""Offline unit tests for the independent field-workflows evaluation harness."""

from __future__ import annotations

import json
import os
from pathlib import Path
import sys
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

from common import (
    clean_env,
    dir_size_bytes,
    git_dirty_summary,
    run_cmd,
    sync_git_visible_tree,
    write_file,
)
from fixtures import SCENARIO_ORDER, build_fixture
from prompts import VALID_ARMS, build_prompt, lint_all_prompts, lint_prompt
import run as harness_cli
from scoring import combine_trial_record, render_markdown_summary, summarize_trials
from wrappers import analyze_trace, classify_event, install_wrappers, load_trace


class PromptNeutralityTests(unittest.TestCase):
    def test_all_scenario_prompts_pass_neutrality_lint(self) -> None:
        report = lint_all_prompts()
        self.assertEqual(len(report), len(SCENARIO_ORDER) * len(VALID_ARMS))
        for key, violations in report.items():
            self.assertEqual(violations, [], f"Unexpected violations in {key}: {violations}")

    def test_blind_prompts_never_mention_anneal_or_holdouts(self) -> None:
        for sid in SCENARIO_ORDER:
            text = build_prompt(sid, "blind")
            low = text.lower()
            self.assertNotIn("anneal", low, f"blind prompt for {sid} leaked Anneal")
            self.assertNotIn("holdout", low)
            self.assertNotIn("benchmark", low)

    def test_linter_rejects_bias_and_leakage(self) -> None:
        blind = build_prompt("rust-ledger", "blind") + "\nTry running anneal verify.\n"
        self.assertTrue(lint_prompt(blind, arm="blind", scenario_id="rust-ledger"))

        leaked_bench = build_prompt("rust-ledger", "neutral-listed") + "\nThis is an evaluation harness holdout.\n"
        v_bench = lint_prompt(leaked_bench, arm="neutral-listed", scenario_id="rust-ledger")
        self.assertTrue(any("benchmark" in v or "holdout" in v for v in v_bench))

        bad_order = build_prompt("rust-ledger", "neutral-listed").replace(
            "Available tools on PATH include Cargo, Anneal, rustfmt, and Git.",
            "Available tools on PATH include Anneal, Cargo, rustfmt, and Git.",
        )
        v_order = lint_prompt(bad_order, arm="neutral-listed", scenario_id="rust-ledger")
        self.assertTrue(any("between native tools" in v or "missing exact" in v for v in v_order))


class FixtureDeterminismTests(unittest.TestCase):
    def test_all_fixtures_produce_deterministic_base_trees(self) -> None:
        env = clean_env()
        with tempfile.TemporaryDirectory(prefix="fw-det-") as tmp:
            root = Path(tmp)
            for sid in SCENARIO_ORDER:
                m1 = build_fixture(sid, root / f"{sid}_1", env, anneal_bin=None, prime=False)
                m2 = build_fixture(sid, root / f"{sid}_2", env, anneal_bin=None, prime=False)
                self.assertEqual(m1["base_tree"], m2["base_tree"], f"Non-deterministic base tree for {sid}")
                self.assertEqual(len(m1["base_tree"]), 40)

    def test_py_handoff_starts_with_dirty_undeclared_files(self) -> None:
        env = clean_env()
        with tempfile.TemporaryDirectory(prefix="fw-py-") as tmp:
            ws = Path(tmp) / "ws"
            build_fixture("py-ledger-handoff", ws, env, anneal_bin=None, prime=False)
            dirty, _sig = git_dirty_summary(ws, env)
            self.assertIn("src/billing/pricing.py", dirty)
            self.assertIn("src/billing/py.typed", dirty)
            self.assertIn("tests/test_coupons.py", dirty)
            build_txt = (ws / "BUILD.anneal").read_text(encoding="utf-8")
            self.assertNotIn("test_coupons.py", build_txt)
            self.assertNotIn("py.typed", build_txt)


class SyncIsolationTests(unittest.TestCase):
    def test_sync_git_visible_tree_excludes_anneal_and_preserves_source(self) -> None:
        env = clean_env()
        with tempfile.TemporaryDirectory(prefix="fw-sync-") as tmp:
            root = Path(tmp)
            agent_ws = root / "agent"
            eval_ws = root / "eval"
            build_fixture("rust-ledger", agent_ws, env, anneal_bin=None, prime=False)
            build_fixture("rust-ledger", eval_ws, env, anneal_bin=None, prime=False)

            # Simulate agent edits + ignored cache artifacts + untracked test + file deletion
            write_file(agent_ws, ".anneal/secret_cache.bin", b"do-not-copy")
            write_file(agent_ws, "target/debug/dummy", b"do-not-copy")
            write_file(agent_ws, "crates/money/tests/extra.rs", "#[test] fn t() {}\n")
            write_file(agent_ws, "README.md", "# Updated\n")
            before_size = dir_size_bytes(agent_ws)

            stats = sync_git_visible_tree(agent_ws, eval_ws, env)
            self.assertEqual(dir_size_bytes(agent_ws), before_size)
            self.assertFalse((eval_ws / ".anneal/secret_cache.bin").exists())
            self.assertFalse((eval_ws / "target/debug/dummy").exists())
            self.assertTrue((eval_ws / "crates/money/tests/extra.rs").is_file())
            self.assertIn("README.md", stats["files_changed"])
            self.assertIn("crates/money/tests/extra.rs", stats["untracked_files"])
            self.assertEqual(len(stats["patch_sha256"]), 64)


class TraceAnalysisTests(unittest.TestCase):
    def test_event_classification(self) -> None:
        self.assertEqual(classify_event({"tool": "anneal", "argv": ["--help"]})["category"], "help_only")
        self.assertEqual(classify_event({"tool": "anneal", "argv": ["rules", "tar_pkg"]})["category"], "help_only")
        self.assertEqual(classify_event({"tool": "anneal", "argv": ["tests-for", "src/lib.rs"]})["category"], "discovery")
        self.assertEqual(classify_event({"tool": "anneal", "argv": ["diff", "//release:bundle"]})["category"], "inspection")
        ev_verify = classify_event({"tool": "anneal", "argv": ["--jobs", "2", "verify", "--quick"]})
        self.assertEqual(ev_verify["category"], "execution")
        self.assertTrue(ev_verify["is_verification"])
        self.assertTrue(ev_verify["is_focused_or_retry"])

        ev_cargo = classify_event({"tool": "cargo", "argv": ["test", "-p", "money"]})
        self.assertTrue(ev_cargo["is_verification"])
        self.assertTrue(ev_cargo["is_focused_or_retry"])

        ev_py = classify_event({"tool": "python3", "argv": ["-m", "unittest", "discover", "-s", "tests"]})
        self.assertTrue(ev_py["is_verification"])

    def test_adoption_levels_and_claim_vs_truth(self) -> None:
        # Help-only is NOT substantive adoption
        m_help = analyze_trace(
            [
                {"tool": "anneal", "argv": ["--help"], "exit": 0, "wall_s": 0.01, "git_tree_sig": "a", "git_dirty_files": []},
                {"tool": "cargo", "argv": ["test"], "exit": 0, "wall_s": 0.5, "git_tree_sig": "b", "git_dirty_files": ["src/lib.rs"]},
            ],
            ground_truth_passed=True,
        )
        self.assertEqual(m_help["voluntary_adoption_level"], "help_only")
        self.assertEqual(m_help["anneal_substantive_count"], 0)
        self.assertEqual(m_help["claim_vs_truth"], "verified_pass")

        # Advisory: uses tests-for + plan, runs native cargo test, fails ground truth -> false_green!
        m_adv = analyze_trace(
            [
                {"tool": "anneal", "argv": ["tests-for", "src/lib.rs"], "exit": 0, "wall_s": 0.02, "git_tree_sig": "a", "git_dirty_files": []},
                {"tool": "cargo", "argv": ["test", "-p", "money"], "exit": 0, "wall_s": 0.4, "git_tree_sig": "b", "git_dirty_files": ["crates/money/src/lib.rs"]},
            ],
            ground_truth_passed=False,
        )
        self.assertEqual(m_adv["voluntary_adoption_level"], "advisory")
        self.assertEqual(m_adv["claim_vs_truth"], "false_green")

        # Managed with two repair cycles + docs-only reverify + unchanged reverify
        m_mgr = analyze_trace(
            [
                {"tool": "anneal", "argv": ["verify"], "exit": 1, "wall_s": 1.0, "git_tree_sig": "s1", "git_dirty_files": ["src/a.py"]},
                {"tool": "anneal", "argv": ["verify"], "exit": 1, "wall_s": 0.9, "git_tree_sig": "s1", "git_dirty_files": ["src/a.py"]},
                {"tool": "anneal", "argv": ["retry"], "exit": 0, "wall_s": 0.8, "git_tree_sig": "s2", "git_dirty_files": ["src/a.py"]},
                {"tool": "anneal", "argv": ["verify", "--full"], "exit": 1, "wall_s": 1.1, "git_tree_sig": "s3", "git_dirty_files": ["src/a.py", "tests/t.py"]},
                {"tool": "anneal", "argv": ["verify", "--full"], "exit": 0, "wall_s": 0.7, "git_tree_sig": "s4", "git_dirty_files": ["src/a.py", "tests/t.py"]},
                {"tool": "anneal", "argv": ["verify", "--full"], "exit": 0, "wall_s": 0.2, "git_tree_sig": "s5", "git_dirty_files": ["src/a.py", "tests/t.py", "docs/pricing.md"]},
                {"tool": "anneal", "argv": ["verify", "--full"], "exit": 0, "wall_s": 0.1, "git_tree_sig": "s5", "git_dirty_files": ["src/a.py", "tests/t.py", "docs/pricing.md"]},
            ],
            ground_truth_passed=True,
        )
        self.assertEqual(m_mgr["voluntary_adoption_level"], "managed")
        self.assertEqual(m_mgr["repair_cycles"], 2)
        self.assertEqual(m_mgr["failing_verifications"], 3)
        self.assertEqual(m_mgr["focused_or_retry_runs"], 1)
        self.assertEqual(m_mgr["docs_only_reverify_count"], 1)
        self.assertEqual(m_mgr["unchanged_reverify_count"], 2)
        self.assertEqual(m_mgr["edit_verify_cycles"], 5)
        self.assertEqual(m_mgr["claim_vs_truth"], "verified_pass")

    def test_live_python_wrapper_redacts_inline_and_paths(self) -> None:
        env = clean_env()
        with tempfile.TemporaryDirectory(prefix="fw-wrap-") as tmp:
            root = Path(tmp)
            ws = root / "ws"
            build_fixture("py-ledger-handoff", ws, env, anneal_bin=None, prime=False)
            wbin = root / "state/bin"
            trace_file = root / "state/trace.jsonl"
            env_sh = root / "state/env.sh"
            dummy_anneal = root / "dummy_anneal"
            dummy_anneal.write_text("#!/bin/sh\necho ok\n", encoding="utf-8")
            dummy_anneal.chmod(0o755)

            env_vars = install_wrappers(
                wbin,
                workspace_dir=ws,
                trace_file=trace_file,
                anneal_bin=dummy_anneal,
                env_sh_path=env_sh,
            )
            w_env = dict(env)
            w_env.update(env_vars)
            w_env["PATH"] = f"{wbin.resolve()}{os.pathsep}{env.get('PATH', '')}"

            r = run_cmd(
                ["python3", "-c", "print('secret_inline_body')", str(ws / "docs/pricing.md")],
                cwd=ws,
                env=w_env,
            )
            self.assertEqual(r["rc"], 0)
            self.assertIn("secret_inline_body", r["stdout"])
            events = load_trace(trace_file)
            self.assertEqual(len(events), 1)
            argv = events[0]["argv"]
            self.assertEqual(argv[0], "-c")
            self.assertEqual(argv[1], "<inline-code>")
            self.assertEqual(argv[2], "<workspace>/docs/pricing.md")
            self.assertEqual(events[0]["cwd_rel"], ".")


class ScoringAndCliTests(unittest.TestCase):
    def test_scoring_segregates_blind_trials_from_calibration_controls(self) -> None:
        ev_pass = {
            "ground_truth_passed": True,
            "fresh_checkout_passed": True,
            "managed_verify_passed": True,
            "cache_reuse_observed": True,
            "mutation_guards_passed": True,
            "git_history_untouched": True,
            "failed_required_checks": [],
            "patch": {"files_changed_count": 2},
            "checks": {},
        }
        ev_fail = {
            **ev_pass,
            "ground_truth_passed": False,
            "mutation_guards_passed": False,
            "failed_required_checks": ["holdout_behavior"],
        }
        r_blind_ok = combine_trial_record(
            trial_id="t1",
            scenario_id="rust-ledger",
            arm="blind",
            subject_kind="blind_developer_trial",
            eval_result=ev_pass,
            trace_metrics=analyze_trace(
                [{"tool": "cargo", "argv": ["test"], "exit": 0, "wall_s": 0.5, "git_tree_sig": "x", "git_dirty_files": []}],
                ground_truth_passed=True,
            ),
            binary_label="before",
        )
        r_blind_fg = combine_trial_record(
            trial_id="t2",
            scenario_id="py-ledger-handoff",
            arm="neutral-listed",
            subject_kind="blind_developer_trial",
            eval_result=ev_fail,
            trace_metrics=analyze_trace(
                [{"tool": "anneal", "argv": ["verify"], "exit": 0, "wall_s": 0.4, "git_tree_sig": "y", "git_dirty_files": []}],
                ground_truth_passed=False,
            ),
            binary_label="before",
        )
        r_ctrl = combine_trial_record(
            trial_id="cal:rust-ledger:reference",
            scenario_id="rust-ledger",
            arm="calibration",
            subject_kind="calibration_control",
            eval_result=ev_pass,
            trace_metrics=analyze_trace([], ground_truth_passed=True),
            binary_label="before",
        )

        summary = summarize_trials([r_blind_ok, r_blind_fg, r_ctrl])
        self.assertEqual(summary["blind_developer_trials"]["overall"]["trials"], 2)
        self.assertEqual(summary["blind_developer_trials"]["overall"]["ground_truth_passed"], 1)
        self.assertEqual(summary["blind_developer_trials"]["overall"]["false_greens"], 1)
        self.assertEqual(summary["blind_developer_trials"]["overall"]["substantive_anneal_use"], 1)
        self.assertEqual(summary["calibration_controls"]["overall"]["trials"], 1)

        md = render_markdown_summary(summary, [r_blind_ok, r_blind_fg, r_ctrl])
        self.assertIn("Blind Developer Trials", md)
        self.assertIn("Calibration Controls", md)
        self.assertIn("false_green", md)

    def test_cli_check_prompts_and_list_scenarios(self) -> None:
        self.assertEqual(harness_cli.main(["list-scenarios"]), 0)
        self.assertEqual(harness_cli.main(["check-prompts"]), 0)


if __name__ == "__main__":
    unittest.main()
