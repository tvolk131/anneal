#!/usr/bin/env python3
"""Fast checks for run.py that need no Anneal binary.

The producer and both consumer commands run natively against a small tree
and must match the independently computed expectations.
"""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run  # noqa: E402


class HarnessTest(unittest.TestCase):
    def test_producer_and_consumers_match_expectations(self):
        n = 250
        with tempfile.TemporaryDirectory() as tmp:
            gen_root, py_root = Path(tmp, "gen"), Path(tmp, "py")
            gen_root.mkdir()
            subprocess.run(["/bin/sh", "-c", run.producer_cmd(n)], cwd=gen_root, check=True,
                           env=run.native_env())
            run.write_plain_tree(py_root / "tree", n)
            for i in range(n):
                self.assertEqual((gen_root / "tree" / run.rel_path(i)).read_bytes(), run.file_bytes(i))
            self.assertEqual((gen_root / "tree/link").readlink(), Path(run.LINK_TARGET))
            for mode in ("few", "full"):
                for root in (gen_root, py_root):
                    subprocess.run(["/bin/sh", "-c", run.consumer_cmd(mode, n)], cwd=root, check=True,
                                   env=run.native_env())
                    self.assertEqual((root / "result.txt").read_bytes(), run.expected_output(mode, n),
                                     (mode, root))

    def test_probe_reports_every_mutation(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            run.write_plain_tree(root / "tree", 20)
            subprocess.run(["/bin/sh", "-c", run.probe_cmd()], cwd=root, check=True, env=run.native_env())
            lines = dict(l.split("=", 1) for l in (root / "result.txt").read_text().splitlines())
            for name, _ in run.PROBES:
                self.assertEqual(lines[name], "allowed", name)
            self.assertEqual(lines["seen_a"], "MUTATED")
            self.assertEqual(lines["tool"], "tool-ok")
            self.assertEqual(lines["link_content"], "file_0")

    def test_build_file_quotes_commands(self):
        text = run.build_file(2000)
        self.assertNotIn("$(SRCS)", text)
        self.assertEqual(text.count("genrule("), 4)

    def test_sign_ci(self):
        lo, hi, cov = run.sign_ci([float(x) for x in range(10)])
        self.assertLessEqual(lo, 4.5)
        self.assertGreaterEqual(hi, 4.5)
        self.assertGreaterEqual(cov, 0.9)
        self.assertEqual(run.sign_ci([1.0])[:2], (1.0, 1.0))


if __name__ == "__main__":
    unittest.main()
