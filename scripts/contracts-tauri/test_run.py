"""Offline unit tests for scripts/contracts-tauri/run.py and sanitized evidence.

Runs without the Anneal binary, without network access, and without modifying
examples/contracts-tauri.
"""

from __future__ import annotations

import copy
import importlib.util
import json
import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
RUNNER_PATH = ROOT / "scripts/contracts-tauri/run.py"
EVIDENCE_PATH = ROOT / "docs/benchmarks/contracts-tauri.jsonl"
EXAMPLE_DIR = ROOT / "examples/contracts-tauri"

SPEC = importlib.util.spec_from_file_location("contracts_tauri_run", RUNNER_PATH)
assert SPEC is not None and SPEC.loader is not None
RUN = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(RUN)


FORBIDDEN_HOST_PATTERNS = [
    re.compile(r"/Users/"),
    re.compile(r"/home/"),
    re.compile(r"/nix/store/"),
    re.compile(r"/var/folders/"),
    re.compile(r"/tmp/"),
    re.compile(r"target/contracts/tauri"),
]


class ContractsTauriOfflineTests(unittest.TestCase):
    def test_phase_edits_apply_exactly_once(self) -> None:
        for phase, edits in RUN.PHASE_EDITS.items():
            state: dict[str, str] = {}
            for rel_path, before, after in edits:
                if rel_path not in state:
                    state[rel_path] = (EXAMPLE_DIR / rel_path).read_text(encoding="utf-8")
                updated = RUN.apply_edit(state[rel_path], before, after)
                self.assertNotEqual(updated, state[rel_path], f"{phase} {rel_path} no-op")
                state[rel_path] = updated

    def test_upstream_build_pins_digest_and_commit(self) -> None:
        text = (EXAMPLE_DIR / "upstream/BUILD.anneal").read_text(encoding="utf-8")
        self.assertIn(RUN.UPSTREAM_COMMIT, text)
        self.assertIn(RUN.UPSTREAM_SHA256, text)

    def test_no_generated_files_committed_in_example(self) -> None:
        self.assertFalse((EXAMPLE_DIR / RUN.MATERIALIZED_TS).exists())
        self.assertFalse((EXAMPLE_DIR / RUN.MATERIALIZED_UPSTREAM).exists())

    def test_recorded_evidence_replays_and_is_sanitized(self) -> None:
        self.assertTrue(EVIDENCE_PATH.exists(), f"missing evidence file {EVIDENCE_PATH}")
        raw = EVIDENCE_PATH.read_text(encoding="utf-8")
        for pat in FORBIDDEN_HOST_PATTERNS:
            self.assertIsNone(
                pat.search(raw),
                f"unsanitized host pattern {pat.pattern!r} found in {EVIDENCE_PATH}",
            )
        count = RUN.replay(EVIDENCE_PATH)
        self.assertEqual(count, len(RUN.PHASES))

    def test_integrated_cli_retains_compiler_diagnostics_across_streams(self):
        path = EVIDENCE_PATH.with_name("contracts-tauri-linux.jsonl")
        self.assertEqual(RUN.replay(path), len(RUN.PHASES))
        rows = list(map(json.loads, path.read_text().splitlines()))
        broken = next(row for row in rows if row["phase"] == "breaking")
        self.assertEqual(set(broken["anneal_tsc_diagnostics"]), {"TS2339", "TS2353"})
        self.assertEqual(broken["anneal_tsc_files"], ["web/src/client.ts"])

    def test_check_phase_rejects_tampered_records(self) -> None:
        records = {
            rec["phase"]: rec
            for rec in (
                json.loads(line)
                for line in EVIDENCE_PATH.read_text(encoding="utf-8").splitlines()
                if line.strip()
            )
        }

        # 1. Cutoff must fail if web typecheck re-runs instead of hitting cache.
        bad_cutoff = copy.deepcopy(records["cutoff"])
        for act in bad_cutoff["verify"]["actions"]:
            if act["action"] == "pnpm_workspace build //web:web typecheck":
                act["cache"] = "none"
        with self.assertRaises(AssertionError):
            RUN.check_phase(bad_cutoff)

        # 2. Cutoff must fail if materialized TS SHA changes.
        bad_cutoff_sha = copy.deepcopy(records["cutoff"])
        bad_cutoff_sha["ts_sha"] = "0" * 64
        with self.assertRaises(AssertionError):
            RUN.check_phase(bad_cutoff_sha)

        # 3. Compatible must fail if drift was not reported before setup.
        bad_compat = copy.deepcopy(records["compatible"])
        bad_compat["stale_reported"] = False
        with self.assertRaises(AssertionError):
            RUN.check_phase(bad_compat)

        # 4. Breaking must fail if Rust backend failed instead of //web:web.
        bad_breaking = copy.deepcopy(records["breaking"])
        for act in bad_breaking["verify"]["actions"]:
            if act["action"] == "cargo_workspace build //src-tauri:backend":
                act["code"] = "action_failed"
        with self.assertRaises(AssertionError):
            RUN.check_phase(bad_breaking)

        # 5. Breaking must fail if native tsc passed or missed TS2339/TS2353.
        bad_breaking_native = copy.deepcopy(records["breaking"])
        bad_breaking_native["native_parity"]["tsc_exit"] = 0
        with self.assertRaises(AssertionError):
            RUN.check_phase(bad_breaking_native)

        bad_breaking_codes = copy.deepcopy(records["breaking"])
        bad_breaking_codes["native_parity"]["tsc_error_codes"] = ["TS1005"]
        with self.assertRaises(AssertionError):
            RUN.check_phase(bad_breaking_codes)

        # 6. Repair must fail if ts_bindings re-ran instead of hitting cache.
        bad_repair = copy.deepcopy(records["repair"])
        for act in bad_repair["verify"]["actions"]:
            if act["action"] == "genrule //src-tauri:ts_bindings":
                act["cache"] = "none"
        with self.assertRaises(AssertionError):
            RUN.check_phase(bad_repair)

        # 7. Clean must fail if a web test case disappears.
        bad_clean = copy.deepcopy(records["clean"])
        for act in bad_clean["verify"]["actions"]:
            if act["action"] == "pnpm_workspace test //web:web test":
                act["cases"]["total"] = RUN.WEB_TEST_CASES - 1
        with self.assertRaises(AssertionError):
            RUN.check_phase(bad_clean)


if __name__ == "__main__":
    unittest.main()
