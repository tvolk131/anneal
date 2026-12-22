"""Offline unit tests for scripts/next-onboarding/ measurement helpers."""

import hashlib
import io
import tarfile
import tempfile
import unittest
from pathlib import Path

from measure_corpus import safe_extract, summarize


class HarnessTests(unittest.TestCase):
    def test_safe_extract_verifies_sha256_and_rejects_traversal(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            good_tar = root / "good.tar.gz"
            with tarfile.open(good_tar, "w:gz") as tf:
                info = tarfile.TarInfo("repo-123/README.md")
                data = b"hello\n"
                info.size = len(data)
                tf.addfile(info, io.BytesIO(data))
            sha = hashlib.sha256(good_tar.read_bytes()).hexdigest()

            out = safe_extract(good_tar, sha, root / "out")
            self.assertEqual((out / "README.md").read_text(), "hello\n")

            with self.assertRaises(ValueError):
                safe_extract(good_tar, "0" * 64, root / "out2")

            bad_tar = root / "bad.tar.gz"
            with tarfile.open(bad_tar, "w:gz") as tf:
                info = tarfile.TarInfo("../escape.txt")
                info.size = 1
                tf.addfile(info, io.BytesIO(b"x"))
            bad_sha = hashlib.sha256(bad_tar.read_bytes()).hexdigest()
            with self.assertRaises(ValueError):
                safe_extract(bad_tar, bad_sha, root / "out3")

    def test_summarize_counts_honest_readiness_and_safety(self):
        rows = [
            {
                "id": "trpc",
                "init_rc": 0,
                "creates_build": False,
                "adopted_rules": [],
                "init_has_toolchain_conflict": False,
                "init_notes_count": 2,
                "init_gitignore_lock_mentions": 0,
                "init_next_steps": ['Add a one-shot test script (e.g. `"test:run": "vitest run"`)'],
                "init_pnpm_hint_misleading": False,
                "standalone_pnpm_hint_in_toml": False,
                "host_opt_in_written": False,
                "pre_doctor_blockers": ["unconfigured_watch_mode_script"],
                "pre_tc_codes": [],
                "pre_tc_plan_has_host_trust": False,
                "live_scratch_mib": 12.5,
                "post": None,
            },
            {
                "id": "ofetch",
                "init_rc": 0,
                "creates_build": True,
                "adopted_rules": ["pnpm_workspace"],
                "init_has_toolchain_conflict": False,
                "init_notes_count": 1,
                "init_gitignore_lock_mentions": 0,
                "init_next_steps": ["Align the provisioned `node` toolchain"],
                "init_pnpm_hint_misleading": False,
                "standalone_pnpm_hint_in_toml": False,
                "host_opt_in_written": False,
                "pre_doctor_blockers": ["pnpm_version_mismatch"],
                "pre_tc_codes": ["pnpm_version_mismatch"],
                "pre_tc_plan_has_host_trust": False,
                "live_scratch_mib": 8.0,
                "post": {
                    "describe_ok": True,
                    "doctor_ok": True,
                    "doctor_verify_ready": False,
                    "doctor_warnings": ["//:ofetch package.json requests pnpm@10.20.0"],
                    "doctor_next_steps": [
                        "Align the `node` toolchain with pnpm@10.20.0",
                        "Run first managed verification: `anneal verify //:ofetch`",
                    ],
                    "tc_doctor_codes": ["pnpm_version_mismatch"],
                    "tc_plan_has_host_trust": False,
                },
            },
        ]
        s = summarize(rows)
        self.assertEqual(s["tc_doctor_pnpm_mismatch_detected"], 1)
        self.assertEqual(s["post_prereq_doctor_ordered_step"], 1)
        self.assertEqual(s["pre_doctor_catches_starter_prereq"], 1)
        self.assertEqual(s["unscaffolded_with_concrete_init_step"], 1)
        self.assertEqual(s["host_opt_in_written_count"], 0)
        self.assertEqual(s["host_trust_in_tc_plan_count"], 0)


if __name__ == "__main__":
    unittest.main()
