#!/usr/bin/env python3
"""Offline unit and integrity tests for scripts/next-verification.

Runs completely offline without invoking `anneal`, network fetches, or upstream
code execution. Validates overlay fixtures, hash-pinned lockfiles, anti-shortcut
invariants, independent assertion logic, path sanitization, and persisted
sanitized evidence.
"""

from __future__ import annotations

import importlib.util
import json
import zipfile
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parents[1]
sys.path.insert(0, str(SCRIPT_DIR))

from overlays import (  # noqa: E402
    MANIFEST_PATH,
    OVERLAYS_DIR,
    VALID_CLASSIFICATIONS,
    apply_overlay,
    assert_clean_run,
    assert_injected_failure,
    audit_overlays_no_shortcuts,
    load_manifest,
    sanitize_obj,
    sanitize_text,
    validate_lockfile_hashes,
)
from replay import run_anneal_json  # noqa: E402


def _load_field_coverage_trials() -> list[dict]:
    run_py = REPO_ROOT / "scripts" / "field-coverage" / "run.py"
    spec = importlib.util.spec_from_file_location("field_coverage_run", run_py)
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return list(mod.REGRESSION_TRIALS)


class TestManifestAndFixtures(unittest.TestCase):
    def setUp(self) -> None:
        self.manifest = load_manifest(MANIFEST_PATH)

    def test_matches_all_eight_field_coverage_trials(self) -> None:
        upstream_trials = _load_field_coverage_trials()
        manifest_trials = self.manifest["trials"]
        self.assertEqual(len(upstream_trials), 8)
        self.assertEqual(len(manifest_trials), 8)

        by_id = {t["id"]: t for t in manifest_trials}
        for orig in upstream_trials:
            self.assertIn(orig["id"], by_id, f"Missing trial {orig['id']}")
            m = by_id[orig["id"]]
            self.assertEqual(m["repo"], orig["repo"])
            self.assertEqual(m["mutation_path"], orig["path"])
            self.assertEqual(m["mutation_old"], orig["old"])
            self.assertEqual(m["mutation_new"], orig["new"])

    def test_taxonomy_classification_and_separation(self) -> None:
        for t in self.manifest["trials"]:
            self.assertIn(t["classification"], VALID_CLASSIFICATIONS)
            self.assertIn(
                t["classification"],
                {"real_upstream_check", "focused_new_behavioral_test"},
            )
            self.assertTrue(t["upstream_ci_reference"].strip())
            self.assertGreaterEqual(len(t["unsupported_cases"]), 1, t["id"])
            self.assertGreaterEqual(len(t["unexecuted_cases"]), 1, t["id"])
            self.assertIn(t["repo"], self.manifest["overlays"])

    def test_all_overlay_fixture_files_exist(self) -> None:
        for repo_id, overlay in self.manifest["overlays"].items():
            for op in overlay["ops"]:
                src = OVERLAYS_DIR / op["src"]
                self.assertTrue(src.is_file(), f"Missing fixture for {repo_id}: {src}")
                self.assertNotIn(
                    src.name,
                    {"BUILD", "BUILD.anneal"},
                    f"Fixture file {src} must not use a live Anneal BUILD filename (use *.in)",
                )

    def test_all_lockfiles_are_cryptographically_hash_pinned(self) -> None:
        audited = 0
        for repo_id, overlay in self.manifest["overlays"].items():
            for lf_rel in overlay.get("lockfiles") or []:
                info = validate_lockfile_hashes(OVERLAYS_DIR / lf_rel)
                self.assertEqual(
                    info["missing_hashes"],
                    [],
                    f"Unpinned entries in {repo_id}/{lf_rel}: {info['missing_hashes']}",
                )
                self.assertGreater(info["external_packages"], 0)
                self.assertEqual(len(info["sha256"]), 64)
                audited += 1
        self.assertEqual(audited, 3)

    def test_no_forbidden_shortcuts_in_real_overlays(self) -> None:
        self.assertEqual(audit_overlays_no_shortcuts(self.manifest, OVERLAYS_DIR), [])

    def test_shortcut_auditor_catches_strict_and_mutation_grep(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            (tmp_dir / "bad_strict.bzl").write_text("cmd = 'anneal verify --strict'\n", encoding="utf-8")
            (tmp_dir / "bad_grep.bzl").write_text("cmd = 'grep -q BROKEN_C_SYNTAX tests/frametest.c'\n", encoding="utf-8")
            fake_manifest = {
                "overlays": {
                    "fake": {
                        "lockfiles": [],
                        "ops": [
                            {"kind": "write", "dest": "a", "src": "bad_strict.bzl"},
                            {"kind": "write", "dest": "b", "src": "bad_grep.bzl"},
                        ],
                    }
                }
            }
            violations = audit_overlays_no_shortcuts(fake_manifest, tmp_dir)
            self.assertEqual(len(violations), 2)
            self.assertTrue(any("blanket_strict_flag" in v for v in violations))
            self.assertTrue(any("mutation_marker_grep" in v for v in violations))

    def test_runner_refuses_strict_flag(self) -> None:
        with self.assertRaises(ValueError):
            run_anneal_json(Path("/nonexistent/anneal"), Path("."), ["verify", "--strict", "--json"])


class TestOverlayApplication(unittest.TestCase):
    def setUp(self) -> None:
        self.manifest = load_manifest(MANIFEST_PATH)

    def test_apply_all_seven_overlays_idempotently_on_synthetic_trees(self) -> None:
        seed_files: dict[str, dict[str, str]] = {
            "aho-corasick": {"Cargo.toml": '[package]\nname = "aho-corasick"\n', "Cargo.lock": "version = 3\n"},
            "serde-json": {
                "Cargo.toml": '[package]\nname = "serde_json"\n',
                "Cargo.lock": 'version = 3\n\n[[package]]\nname = "serde_stacker"\n',
            },
            "semver": {"BUILD.anneal": 'cargo_workspace(name = "semver")\n'},
            "fastapi": {"backend/BUILD": "BACKEND_SOURCES = []\nSYNTHETIC_APP_ENV = {}\n"},
            "lz4": {"BUILD.anneal": "LZ4_LIB_SRCS = []\n"},
            "xxhash": {"BUILD.anneal": 'command_test(name = "xxhash_cli_tests", cmd = "true")\n'},
            "ipywidgets": {"packages/base/BUILD.anneal": 'ts_package_targets(name = "base")\n'},
        }
        for repo_id, files in seed_files.items():
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                for rel, content in files.items():
                    p = root / rel
                    p.parent.mkdir(parents=True, exist_ok=True)
                    p.write_text(content, encoding="utf-8")

                touched1 = apply_overlay(repo_id, root, manifest=self.manifest)
                self.assertGreaterEqual(len(touched1), 1)
                snap1 = {rel: (root / rel).read_text(encoding="utf-8") for rel in touched1}

                # Applying a second time must be idempotent
                apply_overlay(repo_id, root, manifest=self.manifest)
                snap2 = {rel: (root / rel).read_text(encoding="utf-8") for rel in touched1}
                self.assertEqual(snap1, snap2, f"Overlay {repo_id} is not idempotent")

    def test_path_traversal_is_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            ov_dir = tmp_dir / "ov"
            ov_dir.mkdir()
            (ov_dir / "payload.txt").write_text("hi\n", encoding="utf-8")
            checkout = tmp_dir / "checkout"
            checkout.mkdir()
            bad_manifest = {
                "overlays": {
                    "evil": {
                        "ops": [{"kind": "write", "dest": "../escaped.txt", "src": "payload.txt"}]
                    }
                }
            }
            with self.assertRaises(ValueError):
                apply_overlay("evil", checkout, manifest=bad_manifest, overlays_dir=ov_dir)


class TestIndependentAssertionsAndSanitization(unittest.TestCase):
    def setUp(self) -> None:
        self.manifest = load_manifest(MANIFEST_PATH)
        self.trials = {t["id"]: t for t in self.manifest["trials"]}

    def test_assert_clean_run_pass_and_fail_modes(self) -> None:
        t = self.trials["fastapi-auth-bypass"]
        good_doc = {
            "ok": True,
            "complete": True,
            "blockers": [],
            "actions": [
                {"action": "python_workspace test //backend:openapi", "code": "ok", "cases": {"total": 11, "failed": 0}},
                {"action": "python_workspace test //backend:security_auth_tests", "code": "ok", "cases": {"total": 4, "failed": 0}},
                {"action": "python_workspace test //backend:lint_mypy", "code": "ok"},
                {"action": "python_workspace test //backend:lint_ruff", "code": "ok"},
            ],
        }
        self.assertEqual(assert_clean_run(0, good_doc, t, "baseline"), [])

        # Missing test cases must fail
        low_cases = json.loads(json.dumps(good_doc))
        low_cases["actions"][1]["cases"]["total"] = 1
        self.assertTrue(assert_clean_run(0, low_cases, t, "baseline"))

        # Incomplete verify must fail
        incomplete = dict(good_doc, complete=False)
        self.assertTrue(assert_clean_run(0, incomplete, t, "repair"))

    def test_assert_injected_failure_rejects_false_green_and_strict_blockers(self) -> None:
        t = self.trials["semver-serde-feature-and-fuzz"]
        false_green = {"ok": True, "complete": True, "actions": []}
        self.assertTrue(assert_injected_failure(0, false_green, t))

        strict_only = {
            "ok": False,
            "complete": True,
            "blockers": [{"code": "ci_workflow_gap"}],
            "actions": [],
        }
        errs = assert_injected_failure(1, strict_only, t)
        self.assertTrue(any("policy blockers" in e for e in errs))

        real_failure = {
            "ok": False,
            "complete": False,
            "blockers": [],
            "actions": [
                {"action": "cargo_workspace build //:semver", "code": "ok"},
                {
                    "action": "cargo_workspace build //:semver-serde",
                    "code": "action_failed",
                    "diagnostics": [
                        {"code": "E0407", "location": {"workspace_file": "src/serde.rs"}, "message": "not a member"},
                        {"code": "E0308", "location": {"workspace_file": "src/serde.rs"}, "message": "mismatched types"},
                    ],
                },
                {
                    "action": "cargo_workspace build //:semver-no-default-serde",
                    "code": "action_failed",
                    "diagnostics": [
                        {"code": "E0308", "location": {"workspace_file": "src/serde.rs"}, "message": "mismatched types"},
                    ],
                },
            ],
        }
        self.assertEqual(assert_injected_failure(1, real_failure, t), [])

    def test_sanitization_scrubs_full_and_truncated_host_paths(self) -> None:
        user = os.environ.get("USER") or Path.home().name
        scratch = REPO_ROOT / "target" / "next" / "verification"
        raw = {
            "repo": f"path={REPO_ROOT}/docs/foo",
            "home": f"home={Path.home()}/Library/Caches",
            "scratch": f"work={scratch}/replay-123/repo",
            "truncated": f"ers/{user}/Documents/GitHub/anneal/target/next/verification/x/.venv/bin/python",
        }
        cleaned = sanitize_obj(raw, extra_roots=[scratch])
        dumped = json.dumps(cleaned)
        self.assertNotIn(str(REPO_ROOT.resolve()), dumped)
        self.assertNotIn(str(Path.home()), dumped)
        if user and len(user) >= 3:
            self.assertNotIn(user, dumped)
        self.assertIn("<repo>", cleaned["repo"])
        self.assertIn("<home>", cleaned["home"])
        self.assertIn("<scratch>", cleaned["scratch"])
        self.assertEqual(cleaned["truncated"], "<sanitized-path>")
        with patch.dict(os.environ, {"USER": "root", "HOME": "/root"}):
            self.assertEqual(sanitize_text("home=/root/cache"), "home=<home>/cache")
            self.assertEqual(sanitize_text("ers/root/private/cache"), "<sanitized-path>")

    def test_persisted_evidence_is_valid_and_sanitized(self) -> None:
        results = []
        reports = zipfile.Path(REPO_ROOT / "docs/benchmarks/verification.zip")
        for filename in ("next-verification.json", "next-linux-overlays.json"):
            raw_text = (reports / filename).read_text(encoding="utf-8")
            # A CI account name such as "root" is common in compiler messages.
            # Check host paths independently of which account runs the tests.
            self.assertNotIn(str(REPO_ROOT.resolve()), raw_text)
            self.assertNotRegex(raw_text, r"/(?:Users|home|root|private/var/folders)/")
            doc = json.loads(raw_text)
            self.check_evidence(doc)
            self.assertEqual(len(doc["trials"]), 8)
            outcomes = {}
            for trial in doc["trials"]:
                failed = {
                    (a["action"], a["code"])
                    for a in trial["overlay_injected_failure"]["actions"]
                    if a["code"] in ("test_failed", "action_failed")
                }
                self.assertTrue(failed, trial["id"])
                outcomes[trial["id"]] = (
                    trial["rev"], trial["archive_sha256"], trial["mutation_path"], failed
                )
            self.assertEqual(len(outcomes), 8)
            results.append(outcomes)
        self.assertEqual(*results)

    def check_evidence(self, doc: dict) -> None:
        self.assertEqual(doc["version"], 1)
        self.assertFalse(doc["shortcut_audit"]["blanket_strict_used"])
        self.assertFalse(doc["shortcut_audit"]["grep_mutation_shortcuts_used"])
        self.assertEqual(doc["shortcut_audit"]["violations"], [])
        self.assertLessEqual(doc["peak_scratch_mib"], doc["max_scratch_mib"])
        self.assertLessEqual(doc["peak_scratch_mib"], 1638.4)

        totals = doc["totals"]
        self.assertEqual(totals["trials"], 8)
        self.assertEqual(totals["pre_overlay_false_greens_confirmed"], 8)
        self.assertEqual(totals["overlay_baselines_passed"], 8)
        self.assertEqual(totals["overlay_injected_failures_caught"], 8)
        self.assertEqual(totals["overlay_repairs_passed"], 8)
        self.assertEqual(totals["trials_passing_all_independent_assertions"], 8)

        for t in doc["trials"]:
            self.assertTrue(t["all_independent_assertions_passed"], t["id"])
            self.assertEqual(t["overlay_baseline"]["blockers_count"], 0)
            self.assertEqual(t["overlay_injected_failure"]["blockers_count"], 0)
            self.assertEqual(t["overlay_repair"]["blockers_count"], 0)
            self.assertGreaterEqual(len(t["unsupported_cases"]), 1)
            self.assertGreaterEqual(len(t["unexecuted_cases"]), 1)


if __name__ == "__main__":
    unittest.main()
