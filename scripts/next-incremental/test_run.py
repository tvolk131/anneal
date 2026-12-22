#!/usr/bin/env python3
"""Offline unit tests for `scripts/next-incremental/run.py` and recorded evidence."""

from __future__ import annotations

import copy
import importlib.util
import json
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
EVIDENCE = ROOT / "docs" / "benchmarks" / "next-incremental.jsonl"

SPEC = importlib.util.spec_from_file_location("next_incremental_run", HERE / "run.py")
assert SPEC and SPEC.loader
MOD = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MOD)


def make_phase(
    series: str,
    phase: str,
    scoped: bool,
    wall_ms: int,
    gen_cache: str,
    tsc_cache: str,
    openapi_sha: str,
    client_sha: str,
    verify_exit: int = 0,
    ts_diag: dict | None = None,
) -> dict:
    tc_entry: dict = {
        "action": "npm_workspace build //frontend:app typecheck",
        "cache": tsc_cache,
        "code": "ok" if verify_exit == 0 else "action_failed",
    }
    if ts_diag is not None:
        tc_entry["ts_diagnostics"] = ts_diag
    return {
        "record_type": "anneal_phase",
        "series": series,
        "scoped_srcs": scoped,
        "phase": phase,
        "verify_exit": verify_exit,
        "verify_wall_ms": wall_ms,
        "setup_check_before_exit": 0 if phase != "clean" else 1,
        "setup_exit": 0 if phase in ("clean", "contract_edit") else None,
        "setup_check_after_exit": 0 if phase in ("clean", "contract_edit") else None,
        "openapi_sha": openapi_sha,
        "client_tree_sha": client_sha,
        "client_file_count": 9,
        "verify": {
            "ok": verify_exit == 0,
            "mode": "full" if phase == "clean" else "affected",
            "complete": True,
            "summary": {},
            "fetch_summary": {},
            "actions": [
                {
                    "action": "npm_workspace build //frontend:client generate-client",
                    "cache": gen_cache,
                    "code": "ok",
                },
                tc_entry,
            ],
        },
    }


def make_valid_records() -> list[dict]:
    clean_oa = "a" * 64
    clean_cli = "b" * 64
    compat_oa = "c" * 64
    compat_cli = "d" * 64
    diag = {
        "count": 1,
        "codes": ["TS2353"],
        "files": ["src/components/Items/AddItem.tsx"],
    }
    before = [
        make_phase("before", "clean", False, 60000, "none", "none", clean_oa, clean_cli),
        make_phase("before", "ui_edit_1", False, 18000, "none", "none", clean_oa, clean_cli),
        make_phase("before", "ui_edit_2", False, 17500, "none", "none", clean_oa, clean_cli),
        make_phase("before", "ui_edit_3", False, 18200, "none", "none", clean_oa, clean_cli),
        make_phase("before", "ui_breaking", False, 17000, "none", "none", clean_oa, clean_cli, 1, diag),
    ]
    after = [
        make_phase("after", "clean", True, 58000, "none", "none", clean_oa, clean_cli),
        make_phase("after", "ui_edit_1", True, 11000, "local", "none", clean_oa, clean_cli),
        make_phase("after", "ui_edit_2", True, 10800, "local", "none", clean_oa, clean_cli),
        make_phase("after", "ui_edit_3", True, 11200, "local", "none", clean_oa, clean_cli),
        make_phase("after", "ui_breaking", True, 10500, "local", "none", clean_oa, clean_cli, 1, diag),
        make_phase("after", "config_edit", True, 13000, "none", "local", clean_oa, clean_cli),
        make_phase("after", "contract_edit", True, 45000, "none", "none", compat_oa, compat_cli),
    ]
    cold = {
        "record_type": "cold_parity",
        "series": "after_cold",
        "scoped_srcs": True,
        "phase": "ui_edit_1",
        "verify_exit": 0,
        "verify_wall_ms": 57000,
        "setup_exit": 0,
        "setup_check_after_exit": 0,
        "openapi_sha": clean_oa,
        "client_tree_sha": clean_cli,
        "client_file_count": 9,
        "verify": after[0]["verify"],
    }
    native = {
        "record_type": "native_parity",
        "setup_ms": {"uv_sync": 8000, "npm_ci": 15000},
        "phases": {
            "clean": {"openapi_sha": clean_oa, "client_tree_sha": clean_cli, "typecheck_exit": 0},
            "ui_edit_1": {"openapi_sha": clean_oa, "client_tree_sha": clean_cli, "typecheck_exit": 0},
            "ui_breaking": {
                "openapi_sha": clean_oa,
                "client_tree_sha": clean_cli,
                "typecheck_exit": 2,
                "ts_diagnostics": diag,
            },
            "contract_edit": {
                "openapi_sha": compat_oa,
                "client_tree_sha": compat_cli,
                "typecheck_exit": 0,
            },
        },
    }
    meta = {
        "record_type": "metadata",
        "platform": "darwin-arm64",
        "peak_scratch_mib": 700.0,
        "scratch_cap_mib": 850.0,
    }
    summary = MOD.compute_summary(before, after, cold, native)
    return [meta, *before, *after, cold, native, summary]


class NextIncrementalTests(unittest.TestCase):
    def test_valid_synthetic_records_pass(self) -> None:
        recs = make_valid_records()
        MOD.validate_records(recs)

    def test_rejects_after_ui_cache_miss(self) -> None:
        recs = make_valid_records()
        bad = copy.deepcopy(recs)
        for r in bad:
            if r.get("series") == "after" and r.get("phase") == "ui_edit_1":
                r["verify"]["actions"][0]["cache"] = "none"
        with self.assertRaises(AssertionError):
            MOD.validate_records(bad)

    def test_rejects_config_edit_false_cache_hit(self) -> None:
        recs = make_valid_records()
        bad = copy.deepcopy(recs)
        for r in bad:
            if r.get("series") == "after" and r.get("phase") == "config_edit":
                r["verify"]["actions"][0]["cache"] = "local"
        with self.assertRaises(AssertionError):
            MOD.validate_records(bad)

    def test_rejects_cold_warm_sha_mismatch(self) -> None:
        recs = make_valid_records()
        bad = copy.deepcopy(recs)
        for r in bad:
            if r.get("record_type") == "cold_parity":
                r["client_tree_sha"] = "f" * 64
        with self.assertRaises(AssertionError):
            MOD.validate_records(bad)

    def test_rejects_scratch_cap_exceeded(self) -> None:
        recs = make_valid_records()
        bad = copy.deepcopy(recs)
        bad[0]["peak_scratch_mib"] = 860.0
        with self.assertRaises(AssertionError):
            MOD.validate_records(bad)

    def test_parse_ts_diagnostics(self) -> None:
        msg = "src/components/Items/AddItem.tsx(44,7): error TS2353: Object literal may only specify known properties"
        parsed = MOD.parse_ts_diagnostics(msg)
        self.assertEqual(parsed, {"count": 1, "codes": ["TS2353"], "files": ["src/components/Items/AddItem.tsx"]})

    def test_apply_edit_enforces_unique_site(self) -> None:
        self.assertEqual(MOD.apply_edit("hello world", ("f", "world", "anneal")), "hello anneal")
        with self.assertRaises(ValueError):
            MOD.apply_edit("foo foo", ("f", "foo", "bar"))

    def test_py313_patch_digest(self) -> None:
        patch = MOD.extract_py313_lock_patch()
        self.assertIn("backend/uv.lock", patch)

    def test_recorded_evidence_replays_and_is_sanitized(self) -> None:
        if not EVIDENCE.is_file():
            self.skipTest("evidence file not yet generated")
        text = EVIDENCE.read_text(encoding="utf-8")
        for forbidden in ("/Users/", "/home/", "/nix/store/", "/private/"):
            self.assertNotIn(forbidden, text, f"unsanitized host path {forbidden!r} in evidence")
        MOD.replay(EVIDENCE)


if __name__ == "__main__":
    unittest.main()
