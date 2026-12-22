"""Exercise the compatibility kit with the documented personal cache settings."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]


class ReleaseTests(unittest.TestCase):
    def test_previous_retention_settings_remain_valid(self):
        # Scope the schema to the personal retention example. The Rust CLI tests
        # separately check parsing, units, precedence and filesystem limits.
        fields = ("max_size", "max_age", "warm_max_age", "test_max_size")

        def schema(keys):
            cache = {"type": "object", "additionalProperties": False,
                     "properties": {k: {"type": "string"} for k in keys}}
            return {"type": "object", "properties": {"cache": cache}}

        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            example = (ROOT / "docs/settings.md").read_text().split("## Personal retention")[1]
            settings = example.split("```toml\n")[1].split("```")[0]
            self.assertIn('min_free = "10%"', settings)
            previous = root / "previous.json"
            current = root / "current.json"
            deployed = root / "deployed.toml"
            report = root / "report.json"
            deployed.write_text("\n".join(s for s in settings.splitlines() if not s.startswith("min_free")))
            previous.write_text(json.dumps(schema(fields)))
            command = [sys.executable, "-I", ROOT / "stdlib/compatibility/surfaces.py", "config",
                       "--previous", previous, "--current", current, "--format", "toml",
                       "--configs", deployed, "--report", report]
            for keys, expected in [(fields + ("min_free",), 0), (fields[1:] + ("min_free",), 1)]:
                with self.subTest(keys=keys):
                    current.write_text(json.dumps(schema(keys)))
                    result = subprocess.run(command, capture_output=True, text=True)
                    self.assertEqual(result.returncode, expected, result.stdout + result.stderr)
                    doc = json.loads(report.read_text())
                    self.assertEqual(doc["stats"]["configs"], 1)
                    if expected:
                        self.assertTrue(any(f["code"] == "config.key_removed" and f["where"] == "cache.max_size"
                                            for f in doc["findings"]), doc)
