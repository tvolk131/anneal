"""Offline unit tests for `scripts/contracts-wasm/run.py` and `examples/contracts-wasm/`.

Runs completely offline with no Anneal binary, Nix evaluation, or network access.
"""

from __future__ import annotations

import copy
import json
from pathlib import Path
import re
import subprocess
import sys
import unittest

SCRIPT_DIR = Path(__file__).resolve().parent
ROOT = SCRIPT_DIR.parents[1]
EXAMPLE_DIR = ROOT / "examples" / "contracts-wasm"
EVIDENCE_PATH = ROOT / "docs" / "benchmarks" / "contracts-wasm.jsonl"

sys.path.insert(0, str(SCRIPT_DIR))
import run as runner  # noqa: E402


def _make_action(action: str, cache: str = "none", code: str = "ok", cases=None) -> dict:
    return {"action": action, "cache": cache, "code": code, "cases": cases}


def _clean_actions() -> list[dict]:
    return [
        _make_action("cargo_workspace test-run //rust:core invoice_wasm unit", cases={"total": 4, "failed": 0, "skipped": 0}),
        _make_action("cargo_workspace test //rust:core doc", cases={"total": 2, "failed": 0, "skipped": 0}),
        _make_action("genrule //rust:vendor", cache="none"),
        _make_action("genrule //rust:wasm", cache="none"),
        _make_action("genrule //bindings:pkg", cache="none"),
        _make_action("genrule //bindings:dts", cache="none"),
        _make_action("npm_workspace build //web:typecheck typecheck", cache="none"),
        _make_action("npm_workspace build //web:bundle build", cache="none"),
        _make_action("command_test //web:runtime_test", cases={"total": 5, "failed": 0, "skipped": 0}),
    ]


def _base_record(phase: str, actions: list[dict], *, ok: bool = True, complete: bool = True) -> dict:
    clean_art = {"dts_sha": "aaa", "js_sha": "bbb", "wasm_sha": "ccc"}
    return {
        "kind": "anneal",
        "phase": phase,
        "verify_exit": 0 if ok else 1,
        "wall_ms": 1000,
        "verify": {
            "ok": ok,
            "mode": "full" if phase == "clean" else "affected",
            "complete": complete,
            "summary": {"executed": len(actions), "local_hits": 0, "remote_hits": 0, "skipped": 0},
            "actions": actions,
        },
        "check_before": 1,
        "stale_reported": True,
        "setup_exit": 0,
        "setup_ms": 100,
        "check_after": 0,
        "artifacts": dict(clean_art),
        "clean_artifacts": dict(clean_art),
        "public_api_marker_present": False,
    }


class WorkspaceIntegrityTests(unittest.TestCase):
    def test_all_edits_match_exactly_once(self):
        lib_rs = (EXAMPLE_DIR / "rust" / "src" / "lib.rs").read_text()
        app_ts = (EXAMPLE_DIR / "web" / "src" / "app.ts").read_text()

        # Internal change applies once
        internal = runner.apply_edit(lib_rs, runner.EDITS["internal_change"])
        self.assertIn("u128", internal)

        # Public API change applies once
        public = runner.apply_edit(lib_rs, runner.EDITS["public_api_change"])
        self.assertIn("pub fn format_usd_cents(", public)

        # Breaking edit + unit test update applies once and removes old symbol
        breaking = runner.apply_edit(lib_rs, runner.EDITS["breaking_and_stale"])
        breaking = runner.apply_edit(breaking, runner.EDITS["breaking_unit_test_update"])
        self.assertNotIn("quote_line_total_cents", breaking)
        self.assertIn("quote_line_total_v2", breaking)

        # Consumer-only edit applies once
        consumer = runner.apply_edit(app_ts, runner.EDITS["consumer_only_edit"])
        self.assertIn("const priced = priceInvoice(input);", consumer)

    def test_cargo_lock_matches_build_anneal_http_file_pins(self):
        lock_text = (EXAMPLE_DIR / "rust" / "Cargo.lock").read_text()
        build_text = (EXAMPLE_DIR / "rust" / "BUILD.anneal").read_text()

        lock_pkgs = set(
            re.findall(
                r'\[\[package\]\]\nname = "([^"]+)"\nversion = "([^"]+)"\nsource = "registry\+[^"]+"\nchecksum = "([0-9a-f]{64})"',
                lock_text,
            )
        )
        build_pkgs = set(
            re.findall(
                r'\("([^"]+)", "([^"]+)", "([0-9a-f]{64})"\)',
                build_text,
            )
        )
        self.assertEqual(len(lock_pkgs), 12)
        self.assertEqual(lock_pkgs, build_pkgs)

    def test_npm_lockfile_uses_sha512_integrity_and_pins_vite_ts(self):
        lock = json.loads((EXAMPLE_DIR / "web" / "package-lock.json").read_text())
        self.assertIn(lock["lockfileVersion"], (2, 3))
        packages = lock["packages"]
        self.assertEqual(packages["node_modules/vite"]["version"], "6.3.5")
        self.assertEqual(packages["node_modules/typescript"]["version"], "5.8.3")
        for path, meta in packages.items():
            if not path:
                continue
            self.assertTrue(meta["resolved"].startswith("https://registry.npmjs.org/"), path)
            self.assertTrue(meta["integrity"].startswith("sha512-"), path)

    def test_no_generated_artifacts_committed_in_example(self):
        self.assertFalse((EXAMPLE_DIR / "web" / "src" / "generated").exists())
        self.assertFalse((EXAMPLE_DIR / "web" / "dist").exists())
        self.assertFalse((EXAMPLE_DIR / "web" / "node_modules").exists())
        self.assertFalse((EXAMPLE_DIR / "rust" / "target").exists())

    def test_opt_in_default_is_safe_noop(self):
        proc = subprocess.run(
            [sys.executable, str(SCRIPT_DIR / "run.py")],
            capture_output=True,
            text=True,
            check=True,
        )
        self.assertIn("--live", proc.stdout)
        self.assertIn("Pass --live", proc.stderr)


class SanitizationAndAssertionTests(unittest.TestCase):
    def test_assert_sanitized_rejects_host_paths(self):
        for bad in [
            "/Users/alice/repo",
            "/home/ci/repo",
            "/nix/store/abc-rustc",
            "/tmp/sandbox",
            "file:///Users/alice/app.js",
        ]:
            with self.assertRaises(AssertionError):
                runner.assert_sanitized({"nested": [bad]})
        runner.assert_sanitized({"ok": True, "path": "web/src/generated/invoice_wasm.d.ts"})

    def test_internal_change_rejects_typecheck_cache_miss(self):
        acts = _clean_actions()
        for a in acts:
            if "vendor" in a["action"] or "typecheck" in a["action"]:
                a["cache"] = "local"
        rec = _base_record("internal_change", acts)
        rec["artifacts"]["wasm_sha"] = "ddd"
        runner.check_anneal_phase(rec)  # valid baseline

        # Tamper: typecheck missed cache
        tampered = copy.deepcopy(rec)
        for a in tampered["verify"]["actions"]:
            if "typecheck" in a["action"]:
                a["cache"] = "none"
        with self.assertRaisesRegex(AssertionError, "did NOT hit cache"):
            runner.check_anneal_phase(tampered)

        # Tamper: .d.ts changed unexpectedly
        tampered_dts = copy.deepcopy(rec)
        tampered_dts["artifacts"]["dts_sha"] = "zzz"
        with self.assertRaisesRegex(AssertionError, "mutated invoice_wasm.d.ts"):
            runner.check_anneal_phase(tampered_dts)

    def test_public_api_change_rejects_cached_typecheck_or_missing_marker(self):
        rec = _base_record("public_api_change", _clean_actions())
        rec["artifacts"]["dts_sha"] = "new_dts"
        rec["public_api_marker_present"] = True
        runner.check_anneal_phase(rec)

        bad_cache = copy.deepcopy(rec)
        for a in bad_cache["verify"]["actions"]:
            if "typecheck" in a["action"]:
                a["cache"] = "local"
        with self.assertRaisesRegex(AssertionError, "hit cache"):
            runner.check_anneal_phase(bad_cache)

        bad_marker = copy.deepcopy(rec)
        bad_marker["public_api_marker_present"] = False
        with self.assertRaisesRegex(AssertionError, "missing format_usd_cents"):
            runner.check_anneal_phase(bad_marker)

    def test_breaking_and_stale_rejects_accepted_break_or_producer_failure(self):
        acts = _clean_actions()
        for a in acts:
            if "typecheck" in a["action"] or "bundle" in a["action"]:
                a["code"] = "action_failed"
            elif "runtime_test" in a["action"]:
                a["code"] = "dependency_failed"
                a["cases"] = None
        rec = _base_record("breaking_and_stale", acts, ok=False, complete=False)
        rec["stale_on_disk_preserved"] = True
        runner.check_anneal_phase(rec)

        # Tamper: producer failed instead of consumer
        bad_prod = copy.deepcopy(rec)
        for a in bad_prod["verify"]["actions"]:
            if "//rust:wasm" in a["action"]:
                a["code"] = "action_failed"
        with self.assertRaisesRegex(AssertionError, "escaped consumer|producer failed"):
            runner.check_anneal_phase(bad_prod)

        # Tamper: breaking change accepted
        accepted = copy.deepcopy(rec)
        accepted["verify"]["ok"] = True
        accepted["verify_exit"] = 0
        with self.assertRaisesRegex(AssertionError, "was not rejected"):
            runner.check_anneal_phase(accepted)

    def test_recovery_rejects_mismatched_clean_bytes(self):
        rec = _base_record("recovery", _clean_actions())
        runner.check_anneal_phase(rec)

        bad = copy.deepcopy(rec)
        bad["artifacts"]["wasm_sha"] = "different"
        with self.assertRaisesRegex(AssertionError, "recovery wasm_sha differs"):
            runner.check_anneal_phase(bad)

    def test_consumer_only_edit_rejects_upstream_rerun(self):
        acts = [
            _make_action("npm_workspace build //web:typecheck typecheck", cache="none"),
            _make_action("npm_workspace build //web:bundle build", cache="none"),
            _make_action("command_test //web:runtime_test", cases={"total": 5, "failed": 0, "skipped": 0}),
        ]
        rec = _base_record("consumer_only_edit", acts)
        runner.check_anneal_phase(rec)

        bad = copy.deepcopy(rec)
        bad["verify"]["actions"].append(_make_action("genrule //rust:wasm", cache="none"))
        with self.assertRaisesRegex(AssertionError, "re-executed upstream"):
            runner.check_anneal_phase(bad)

    def test_recorded_evidence_replays_cleanly(self):
        self.assertTrue(EVIDENCE_PATH.is_file(), f"missing recorded evidence at {EVIDENCE_PATH}")
        runner.replay(EVIDENCE_PATH)


if __name__ == "__main__":
    unittest.main()
