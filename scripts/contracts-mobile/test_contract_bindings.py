"""Replay Kotlin/JVM verdicts and cross-check independently generated bindings."""
import hashlib
import json
from pathlib import Path
import unittest

EVIDENCE = Path(__file__).resolve().parents[2] / "docs/benchmarks"


class Bindings(unittest.TestCase):
    def test_jvm_uses_the_same_bindings_as_the_managed_mobile_checks(self):
        report = json.loads((EVIDENCE / "contracts-kotlin.json").read_text())
        mobile = {r["phase"]: r["binding_shas"]["kotlin"] for r in
                  map(json.loads, (EVIDENCE / "contracts-mobile.jsonl").read_text().splitlines())}
        expected = [("clean", 0, "passed"), ("breaking", 1, "blocked_missing_urgent"),
                    ("recovery", 0, "passed")]
        rows = report["phases"]
        self.assertEqual([(r["phase"], r["compile_exit"], r["jvm"]) for r in rows], expected)
        for row in rows:
            self.assertEqual(row["kotlin_sha256"], mobile[row["phase"]])
        self.assertEqual(mobile["clean"], mobile["recovery"])
        self.assertNotEqual(mobile["clean"], mobile["breaking"])
        self.assertEqual(len(bytes.fromhex(report["jna_sha256"])), hashlib.sha256().digest_size)


if __name__ == "__main__":
    unittest.main()
