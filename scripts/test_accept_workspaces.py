"""Unit tests and saved-evidence validation for scripts/accept-workspaces.py."""

from __future__ import annotations

import contextlib
import copy
import io
import json
import runpy
import shutil
import tempfile
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPTS_DIR.parent
ACCEPT_SCRIPT = SCRIPTS_DIR / "accept-workspaces.py"
RESULTS_JSONL = REPO_ROOT / "docs" / "benchmarks" / "accept-workspaces.jsonl"

MOD = runpy.run_path(str(ACCEPT_SCRIPT))


def _load_saved_records() -> list[dict]:
    return [
        json.loads(line)
        for line in RESULTS_JSONL.read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]


class AcceptWorkspacesUnitTests(unittest.TestCase):
    def test_parse_setup_statuses(self):
        sample = """\
//src:native_headers:
exec mode: 0 incremental / 37 hermetic target(s)
  CACHED  nickel_eval //config:metadata
   STALE  src/generated/cmark_options.h
//src:native_tables:
   wrote      src/case_fold.inc
   fresh  src/entities.inc
Skipping tracked copies for //:tracked_generated. Use materialize --check to check them.
"""
        parsed = MOD["parse_setup_statuses"](sample)
        self.assertEqual(
            parsed,
            {
                "src/generated/cmark_options.h": "STALE",
                "src/case_fold.inc": "wrote",
                "src/entities.inc": "fresh",
            },
        )

    def test_summarize_verify_json_pass_and_fail(self):
        ok_payload = {
            "ok": True,
            "complete": False,
            "mode": "affected",
            "summary": {"executed": 2, "local_hits": 5},
            "actions": [
                {"action": "a1", "code": "ok", "exit": 0},
                {"action": "a2", "code": "ok", "exit": 0},
            ],
        }
        s_ok = MOD["summarize_verify_json"](
            {"exit": 0, "duration_ms": 12.3, "stdout": json.dumps(ok_payload), "stderr": ""}
        )
        self.assertTrue(s_ok["ok"])
        self.assertEqual(s_ok["executed"], 2)
        self.assertEqual(s_ok["local_hits"], 5)
        self.assertEqual(s_ok["failed_actions"], [])

        fail_payload = {
            "ok": False,
            "complete": False,
            "mode": "affected",
            "summary": {"executed": 1, "local_hits": 0},
            "actions": [
                {"action": "command_test //man:cmark_3_drift_test", "code": "failed", "exit": 1},
            ],
        }
        s_fail = MOD["summarize_verify_json"](
            {"exit": 1, "duration_ms": 45.6, "stdout": json.dumps(fail_payload), "stderr": ""}
        )
        self.assertFalse(s_fail["ok"])
        self.assertEqual(s_fail["failed_actions"], ["command_test //man:cmark_3_drift_test"])

    def test_sanitize_record_replaces_nested_paths(self):
        obj = {
            "path": "/Users/alice/repo/foo",
            "items": ["/Users/alice/tmp/bar", 42, True, None],
            "nested": {"msg": "in /Users/alice/repo"},
        }
        cleaned = MOD["sanitize_record"](
            obj, [("/Users/alice/repo", "<repo>"), ("/Users/alice", "<home>")]
        )
        self.assertEqual(cleaned["path"], "<repo>/foo")
        self.assertEqual(cleaned["items"], ["<home>/tmp/bar", 42, True, None])
        self.assertEqual(cleaned["nested"]["msg"], "in <repo>")

    def test_fixture_patch_verification_and_tamper_detection(self):
        hashes = MOD["verify_fixture_patches"](MOD["DEFAULT_FIXTURE_DIR"])
        self.assertEqual(hashes, MOD["EXPECTED_PATCH_SHA256"])

        with tempfile.TemporaryDirectory() as td:
            dest = Path(td) / "fixtures"
            shutil.copytree(MOD["DEFAULT_FIXTURE_DIR"], dest)
            patch = dest / "cmark-out-of-git.patch"
            patch.write_text(patch.read_text(encoding="utf-8") + "\n", encoding="utf-8")
            with self.assertRaises(SystemExit):
                MOD["verify_fixture_patches"](dest)

    def test_cli_parser_defaults_and_bounds(self):
        parser = MOD["build_parser"]()
        ns = parser.parse_args([])
        self.assertEqual(ns.suite, "all")
        self.assertEqual(ns.rust_crates, 32)
        self.assertEqual(ns.rust_modules, 4)
        self.assertEqual(ns.rust_agents, 3)
        self.assertEqual(ns.machine_jobs, 6)

        with contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit):
                MOD["main"](["--rust-crates", "8"])
            with self.assertRaises(SystemExit):
                MOD["main"](["--rust-agents", "1"])
            with self.assertRaises(SystemExit):
                MOD["main"](["--timeout-seconds", "5"])

    def test_validate_records_rejects_broken_invariants(self):
        with self.assertRaises(ValueError):
            MOD["validate_records"]([])
        with self.assertRaises(ValueError):
            MOD["validate_records"]([{"type": "not_meta"}])

        if not RESULTS_JSONL.is_file():
            self.skipTest("saved docs/benchmarks/accept-workspaces.jsonl not generated yet")

        base = _load_saved_records()
        MOD["validate_records"](base)

        # Mutate cmark setup check
        bad_cmark = copy.deepcopy(base)
        for rec in bad_cmark:
            if rec.get("suite") == "cmark" and rec.get("check") == "setup_and_native_compile":
                rec["hand_edit_refused_overwrite"] = False
        with self.assertRaises(ValueError):
            MOD["validate_records"](bad_cmark)

        # Mutate rust parity wave
        bad_parity = copy.deepcopy(base)
        for rec in bad_parity:
            if rec.get("suite") == "rust" and rec.get("check") == "concurrent_worktrees_and_cargo_parity":
                rec["waves"][0]["parity_ok"] = False
        with self.assertRaises(ValueError):
            MOD["validate_records"](bad_parity)

        # Mutate SIGTERM interruption flag
        bad_sig = copy.deepcopy(base)
        for rec in bad_sig:
            if rec.get("suite") == "rust" and rec.get("check") == "recovery_sigterm_and_warm_prune":
                rec["sigterm"]["interrupted_in_flight"] = False
        with self.assertRaises(ValueError):
            MOD["validate_records"](bad_sig)


class SavedAcceptanceEvidenceTests(unittest.TestCase):
    def test_saved_acceptance_jsonl(self):
        self.assertTrue(
            RESULTS_JSONL.is_file(),
            f"missing saved acceptance results: {RESULTS_JSONL}",
        )
        raw_text = RESULTS_JSONL.read_text(encoding="utf-8")
        self.assertNotIn("/Users/", raw_text, "unsanitized macOS home path leaked into JSONL")
        self.assertNotIn("/home/", raw_text, "unsanitized Linux home path leaked into JSONL")

        records = _load_saved_records()
        MOD["validate_records"](records)

        meta, *checks = records
        self.assertEqual(meta["suites"], ["cmark", "rust"])
        self.assertEqual(meta["cmark_tarball_sha256"], MOD["EXPECTED_CMARK_TARBALL_SHA256"])
        self.assertEqual(meta["cmark_upstream_tree"], MOD["EXPECTED_CMARK_TREE"])
        self.assertEqual(meta["patches_sha256"], MOD["EXPECTED_PATCH_SHA256"])
        self.assertTrue(meta["gaps"], "expected explicit gap reporting in meta record")
        self.assertEqual(len(checks), 9)
        for rec in checks:
            self.assertTrue(rec["ok"], f"check failed: {rec.get('suite')}/{rec.get('check')}")


if __name__ == "__main__":
    unittest.main()
