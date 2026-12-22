import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from trial import HINT, prepare


class TrialTests(unittest.TestCase):
    @patch.dict(os.environ, ANNEAL_TOOLCHAIN_MANIFEST="/fake/manifest")
    def test_only_graph_or_hint_changes(self):
        with tempfile.TemporaryDirectory() as tmp:
            roots = [Path(tmp) / str(i) for i in range(3)]
            for i, root in enumerate(roots):
                prepare(root, Path(shutil.which("true")), hint=i == 1, native_only=i == 2)
                repo = root / "catalog"
                self.assertEqual(subprocess.check_output(
                    ["git", "status", "--porcelain"], cwd=repo), b"")
                self.assertEqual((repo / "anneal.toml").exists(), i != 2)
                self.assertEqual(len(list(repo.glob("*/BUILD.anneal"))), 0 if i == 2 else 3)
            readmes = [(r / "catalog/README.md").read_text() for r in roots]
            self.assertEqual(readmes[0], readmes[2])
            self.assertEqual(readmes[1], readmes[0] + HINT)
            self.assertNotIn("anneal", readmes[0].lower())
            subprocess.run([roots[0] / "tools/anneal", "verify", "sensitive-value"], check=True)
            self.assertEqual((roots[0] / "trace").read_text(), "anneal verify\n")
            with self.assertRaises(FileExistsError):
                prepare(roots[0], Path(shutil.which("true")), False)
