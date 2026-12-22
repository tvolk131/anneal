"""Offline checks of the PR workflow, including failure attribution."""

import copy
import json
import zipfile
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import measure


class WorkflowTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.before = json.loads((zipfile.Path(measure.ROOT / "docs/benchmarks/workflows.zip") / "outcomes-before.json").read_text())

    def test_rejects_incomplete_and_misleading_results(self):
        for phase, change in [
            ("breaking", {"native_exit": 0, "exit": 0, "ok": True}),
            ("breaking", {"failures": {"//other:test": "test_failed"}}),
            ("breaking", {"generator": "local"}),
            ("repair", {"mode": "full"}),
            ("internal", {"generator": "none"}),
            ("consumer", {"web": {"total": 2, "failed": 0, "skipped": 1}}),
            ("warm", {"complete": False}),
            ("final", {"client_matches": False}),
        ]:
            with self.subTest(phase=phase, change=change):
                run = copy.deepcopy(self.before["runs"][0])
                next(row for row in run["rows"] if row["phase"] == phase).update(change)
                with self.assertRaises(ValueError):
                    measure.summarize([run])

    def test_init_alone_is_not_adoption(self):
        run = copy.deepcopy(self.before["runs"][0])
        run["adoption"]["non_skipped"] = 0
        with self.assertRaisesRegex(ValueError, "verified suite"):
            measure.summarize([run])

    def test_partial_run_rejected(self):
        run = copy.deepcopy(self.before["runs"][0])
        run["rows"].pop()
        with self.assertRaisesRegex(ValueError, "missing"):
            measure.summarize([run])


if __name__ == "__main__":
    unittest.main()
