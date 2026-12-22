"""Validate the saved smoke runs offline, without invoking the downloader."""
import json
from pathlib import Path
import unittest

REPORTS = Path(__file__).resolve().parents[2] / "docs/benchmarks"


class ProvisionTests(unittest.TestCase):
    def test_clean_provider_transition(self):
        for os_name in ("macos", "linux"):
            doc = json.loads((REPORTS / f"field-toolchain-{os_name}.json").read_text())
            self.assertEqual(doc["platform"], f"{os_name}-aarch64")
            self.assertTrue(doc["url"].startswith(f"https://nodejs.org/dist/v{doc['version']}/"))
            for key in ("sha256", "anneal_sha256"):
                self.assertRegex(doc[key], r"^[0-9a-f]{64}$")
            self.assertEqual(doc["before"], ["toolchain_missing"])
            self.assertEqual(doc["after"], [])
            self.assertEqual(len(doc["verify"]), 2)
            for trial in doc["verify"]:
                self.assertEqual(trial["summary"]["executed"], 1)
                self.assertEqual(trial["non_skipped_cases"], 1)

    def test_unusable_manifests_are_blockers(self):
        records = [json.loads(line) for line in
                   (REPORTS / "field-toolchain.jsonl").read_text().splitlines()]
        broken = [r for r in records if r["side"] == "after" and r["scenario"].startswith("manifest-")]
        self.assertEqual(len(broken), 4)
        for row in broken:
            self.assertEqual(row["doctor_exit"], 1)
            self.assertTrue(row["codes"][0].startswith("manifest_"))
            self.assertTrue(row["plan"])
            self.assertNotIn("--host-toolchains", " ".join(row["plan"]))
