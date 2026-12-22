#!/usr/bin/env python3
"""Offline unit tests for the FastAPI -> OpenAPI -> TypeScript contract runner.

Runs completely offline with no Anneal binary and no network access:
  python3 -m unittest discover -s scripts/contracts-openapi -p 'test_*.py'
"""

from __future__ import annotations

import ast
import copy
import importlib.util
import json
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location("contracts_openapi_run", HERE / "run.py")
assert SPEC and SPEC.loader
run = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = run
SPEC.loader.exec_module(run)

EVIDENCE = run.ROOT / "docs" / "benchmarks" / "contracts-openapi.jsonl"
CORPUS_SOURCES = run.ROOT / "scripts" / "fixtures" / "corpus" / "sources" / "BUILD.anneal"


def load_records() -> list[dict]:
    return [
        json.loads(line)
        for line in EVIDENCE.read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]


def anneal_record_map() -> dict[str, dict]:
    return {
        r["phase"]: copy.deepcopy(r)
        for r in load_records()
        if r.get("record_type") == "anneal_phase"
    }


def native_record() -> dict:
    return copy.deepcopy(
        next(r for r in load_records() if r.get("record_type") == "native_parity")
    )


class PinAndOverlayTests(unittest.TestCase):
    def test_source_pin_matches_corpus_and_format(self) -> None:
        pin = run.parse_source_pin(run.SOURCES_DIR / "BUILD.anneal")
        self.assertEqual(pin.name, "fastapi_0_8_0")
        self.assertEqual(pin.repo, "fastapi/full-stack-fastapi-template")
        self.assertEqual(len(pin.rev), 40)
        self.assertEqual(len(pin.sha256), 64)

        corpus_text = CORPUS_SOURCES.read_text(encoding="utf-8")
        self.assertIn(pin.rev, corpus_text)
        self.assertIn(pin.sha256, corpus_text)

    def test_py313_lock_patch_extracts_with_pinned_digest(self) -> None:
        patch_text = run.extract_py313_lock_patch(run.CORPUS_PATCH)
        self.assertIn("diff --git a/backend/pyproject.toml b/backend/pyproject.toml", patch_text)
        self.assertIn("diff --git a/backend/uv.lock b/backend/uv.lock", patch_text)
        self.assertEqual(
            run.sha256_bytes(patch_text.encode("utf-8")),
            run.EXPECTED_PY313_LOCK_PATCH_SHA256,
        )

    def test_overlay_files_declare_expected_targets_and_rules(self) -> None:
        toml = (run.OVERLAY_DIR / "anneal.toml").read_text(encoding="utf-8")
        self.assertIn('target = "//frontend:app"', toml)
        self.assertIn('kind = "check"', toml)
        self.assertIn('when = ["//backend:openapi"]', toml)

        backend_build = (run.OVERLAY_DIR / "backend" / "BUILD").read_text(encoding="utf-8")
        self.assertIn('name = "openapi"', backend_build)
        self.assertIn('outs = ["openapi.json"]', backend_build)
        self.assertIn("deterministic = True", backend_build)
        self.assertIn("app/tests/test_openapi_contract.py", backend_build)

        frontend_build = (run.OVERLAY_DIR / "frontend" / "BUILD").read_text(encoding="utf-8")
        self.assertIn('name = "client"', frontend_build)
        self.assertIn('name = "app"', frontend_build)
        self.assertIn('node_modules = "//frontend:client[env]"', frontend_build)
        self.assertIn('"output_dirs": ["src/client"]', frontend_build)
        self.assertGreaterEqual(frontend_build.count('"deterministic": True'), 2)

        test_py = (
            run.OVERLAY_DIR / "backend" / "app" / "tests" / "test_openapi_contract.py"
        ).read_text(encoding="utf-8")
        tree = ast.parse(test_py)
        test_fns = [
            node.name
            for node in tree.body
            if isinstance(node, ast.FunctionDef) and node.name.startswith("test_")
        ]
        self.assertEqual(len(test_fns), run.BACKEND_CASES)


class EditAndParserTests(unittest.TestCase):
    def test_ambiguous_or_missing_edit_rejected(self) -> None:
        with self.assertRaises(ValueError):
            run.apply_edit("x x", ("f", "x", "y"))
        with self.assertRaises(ValueError):
            run.apply_edit("z", ("f", "x", "y"))

    def test_ts_diagnostics_parser(self) -> None:
        sample = (
            "src/components/Items/AddItem.tsx(44,7): error TS2353: Object literal...\n"
            "src/components/Items/EditItem.tsx(52,25): error TS2339: Property 'description'...\n"
            "src/routes/_layout/items.tsx(104,28): error TS2339: Property 'description'...\n"
        )
        parsed = run.parse_ts_diagnostics(sample)
        self.assertEqual(parsed["count"], 3)
        self.assertEqual(parsed["codes"], ["TS2339", "TS2353"])
        self.assertEqual(
            parsed["files"],
            [
                "src/components/Items/AddItem.tsx",
                "src/components/Items/EditItem.tsx",
                "src/routes/_layout/items.tsx",
            ],
        )

    def test_pytest_count_parser(self) -> None:
        self.assertEqual(run.parse_pytest_counts("4 passed in 0.42s"), (4, 0))
        self.assertEqual(run.parse_pytest_counts("1 failed, 3 passed in 0.51s"), (3, 1))

    def test_tree_sha256_deterministic(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            a = Path(tmp) / "a"
            b = Path(tmp) / "b"
            (a / "core").mkdir(parents=True)
            (b / "core").mkdir(parents=True)
            (a / "index.ts").write_text("export * from './types'\n", encoding="utf-8")
            (a / "core" / "req.ts").write_text("export const x = 1\n", encoding="utf-8")
            (b / "core" / "req.ts").write_text("export const x = 1\n", encoding="utf-8")
            (b / "index.ts").write_text("export * from './types'\n", encoding="utf-8")
            sha_a, cnt_a = run.tree_sha256(a)
            sha_b, cnt_b = run.tree_sha256(b)
            self.assertEqual(cnt_a, 2)
            self.assertEqual((sha_a, cnt_a), (sha_b, cnt_b))
            (b / "index.ts").write_text("export * from './other'\n", encoding="utf-8")
            self.assertNotEqual(run.tree_sha256(b)[0], sha_a)


class EvidenceAndTamperTests(unittest.TestCase):
    def test_recorded_evidence_replays(self) -> None:
        run.replay(EVIDENCE)

    def test_evidence_is_sanitized(self) -> None:
        text = EVIDENCE.read_text(encoding="utf-8")
        run.assert_sanitized(text)
        self.assertNotIn("/private/var/", text)
        self.assertNotIn("/tmp/", text)

    def test_rejects_codegen_rerun_on_cutoff(self) -> None:
        rec = anneal_record_map()["cutoff"]
        run.action_by_name(rec["verify"], "npm_workspace build //frontend:client generate-client")[
            "cache"
        ] = "none"
        with self.assertRaisesRegex(AssertionError, "openapi-ts re-ran"):
            run.check_phase(rec)

    def test_rejects_typecheck_rerun_on_cutoff(self) -> None:
        rec = anneal_record_map()["cutoff"]
        run.action_by_name(rec["verify"], "npm_workspace build //frontend:app typecheck")[
            "cache"
        ] = "none"
        with self.assertRaisesRegex(AssertionError, "typecheck re-ran"):
            run.check_phase(rec)

    def test_rejects_openapi_drift_on_cutoff(self) -> None:
        rec = anneal_record_map()["cutoff"]
        rec["openapi_sha"] = "0" * 64
        with self.assertRaisesRegex(AssertionError, "cutoff changed openapi.json"):
            run.check_phase(rec)

    def test_rejects_cached_codegen_on_compatible(self) -> None:
        rec = anneal_record_map()["compatible"]
        run.action_by_name(rec["verify"], "npm_workspace build //frontend:client generate-client")[
            "cache"
        ] = "local"
        with self.assertRaisesRegex(AssertionError, "compatible edit hit cache"):
            run.check_phase(rec)

    def test_rejects_missing_drift_report_on_compatible(self) -> None:
        rec = anneal_record_map()["compatible"]
        rec["check_before"] = 0
        with self.assertRaisesRegex(AssertionError, "did not report drift"):
            run.check_phase(rec)

    def test_rejects_accepted_breaking_edit(self) -> None:
        rec = anneal_record_map()["breaking"]
        rec["verify"]["ok"] = True
        rec["verify_exit"] = 0
        with self.assertRaisesRegex(AssertionError, "not rejected"):
            run.check_phase(rec)

    def test_rejects_generator_failure_on_breaking(self) -> None:
        rec = anneal_record_map()["breaking"]
        run.action_by_name(rec["verify"], "npm_workspace build //frontend:client generate-client")[
            "code"
        ] = "action_failed"
        with self.assertRaisesRegex(AssertionError, "ts_gen failed"):
            run.check_phase(rec)

    def test_rejects_backend_pytest_failure_on_breaking(self) -> None:
        rec = anneal_record_map()["breaking"]
        run.action_by_name(rec["verify"], "python_workspace test //backend:openapi")[
            "code"
        ] = "test_failed"
        with self.assertRaisesRegex(AssertionError, "py_test failed"):
            run.check_phase(rec)

    def test_rejects_missing_ts_error_codes_on_breaking(self) -> None:
        rec = anneal_record_map()["breaking"]
        run.action_by_name(rec["verify"], "npm_workspace build //frontend:app typecheck")[
            "ts_diagnostics"
        ]["codes"] = ["TS2339"]
        with self.assertRaisesRegex(AssertionError, "missing expected TS error codes"):
            run.check_phase(rec)

    def test_rejects_unrecovered_client_on_recovery(self) -> None:
        rec = anneal_record_map()["recovery"]
        rec["client_tree_sha"] = "f" * 64
        with self.assertRaisesRegex(AssertionError, "differs from clean bytes"):
            run.check_phase(rec)

    def test_rejects_native_openapi_sha_mismatch(self) -> None:
        ann = anneal_record_map()
        nat = native_record()
        nat["phases"]["clean"]["openapi_sha"] = "0" * 64
        with self.assertRaisesRegex(AssertionError, "native openapi_sha != anneal"):
            run.check_native_parity(nat, ann)

    def test_rejects_native_client_sha_mismatch(self) -> None:
        ann = anneal_record_map()
        nat = native_record()
        nat["phases"]["compatible"]["client_tree_sha"] = "0" * 64
        with self.assertRaisesRegex(AssertionError, "native client_tree_sha != anneal"):
            run.check_native_parity(nat, ann)

    def test_rejects_native_breaking_passing(self) -> None:
        ann = anneal_record_map()
        nat = native_record()
        nat["phases"]["breaking"]["typecheck_exit"] = 0
        with self.assertRaisesRegex(AssertionError, "native typecheck unexpectedly passed"):
            run.check_native_parity(nat, ann)

    def test_rejects_native_breaking_ts_code_mismatch(self) -> None:
        ann = anneal_record_map()
        nat = native_record()
        nat["phases"]["breaking"]["ts_diagnostics"]["codes"] = ["TS2339"]
        with self.assertRaisesRegex(AssertionError, "TS codes mismatch"):
            run.check_native_parity(nat, ann)


if __name__ == "__main__":
    unittest.main()
