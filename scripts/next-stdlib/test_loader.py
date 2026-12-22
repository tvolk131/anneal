"""Real-loader tests: the prebuilt Anneal binary evaluates the library.

  python3 -B -m unittest -v scripts/next-stdlib/test_loader.py

Uses `anneal deps --json`, which loads and analyzes BUILD files without
building or fetching anything. Every target the offline shim sees must exist
for Anneal with the same dependency labels and consumer-chosen destinations,
so the shim-based tests in test_stdlib.py describe what Anneal really does.
Skipped when target/debug/anneal (or $ANNEAL_BIN) is missing.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
EXAMPLES = ROOT / "examples" / "standard-contracts"
SCRATCH = ROOT / "target" / "next" / "stdlib" / "tests"
ANNEAL = Path(os.environ.get("ANNEAL_BIN", ROOT / "target" / "debug" / "anneal"))

sys.path.insert(0, str(HERE))
from starlark_shim import Workspace, edges  # noqa: E402
from test_stdlib import vendor  # noqa: E402

IGNORE = shutil.ignore_patterns(".anneal", "target", "node_modules", "__pycache__")


@unittest.skipUnless(ANNEAL.exists(), f"{ANNEAL} not built")
class RealLoader(unittest.TestCase):
    def setUp(self):
        SCRATCH.mkdir(parents=True, exist_ok=True)
        self.tmp = Path(tempfile.mkdtemp(prefix="loader-", dir=SCRATCH))
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.env = dict(os.environ, ANNEAL_STORE_DIR=str(self.tmp / "store"))

    def deps(self, ws, label):
        proc = subprocess.run([str(ANNEAL), "deps", "--json", label], cwd=ws, env=self.env,
                              capture_output=True, text=True)
        try:
            return proc.returncode, json.loads(proc.stdout)
        except json.JSONDecodeError:
            return proc.returncode, {"ok": False, "stderr": proc.stderr, "stdout": proc.stdout}

    def assert_parity(self, ws):
        targets = Workspace(ws).evaluate_all()
        self.assertTrue(targets)
        for label, target in sorted(targets.items()):
            with self.subTest(target=label):
                code, report = self.deps(ws, label)
                self.assertEqual(code, 0, report)
                self.assertEqual(report["kind"], target["kind"])
                declared = {d["declared"] for d in report["deps"]}
                expected = edges(target)
                self.assertLessEqual(set(expected), declared, report)
                routed = {g["source"]: g["destination"] for g in report.get("generated_inputs", [])
                          if g.get("attr") == "deps"}
                for dep, dest in expected.items():
                    if isinstance(target["attrs"].get("deps"), dict) and dep in routed:
                        self.assertEqual(routed[dep], dest, dep)
        return targets

    def test_examples(self):
        for example in sorted(p for p in EXAMPLES.iterdir() if (p / "anneal.toml").exists()):
            ws = self.tmp / example.name
            shutil.copytree(example, ws, ignore=IGNORE)
            with self.subTest(example=example.name):
                self.assert_parity(ws)

    def test_smoke_fixture_covers_every_macro(self):
        ws = self.tmp / "smoke"
        shutil.copytree(HERE / "fixtures" / "smoke", ws)
        self.assertEqual(vendor(ws)[0], 0)
        targets = self.assert_parity(ws)
        self.assertGreaterEqual(len(targets), 25)

    def test_analysis_errors_surface_through_anneal(self):
        ws = self.tmp / "errors"
        ws.mkdir()
        (ws / "anneal.toml").write_text("[toolchains]\n")
        self.assertEqual(vendor(ws)[0], 0)
        (ws / "pkg").mkdir()
        cases = {
            'pg_bindings(name = "b", schema = "//pkg:s", lang = "go")': "lang must be one of",
            'routes_test = contract_test(name = "c", cmd = "true", inputs = routes({"//a:x": "x"}, {"//b:y": "x"}))':
                "claimed by both",
        }
        for body, message in cases.items():
            (ws / "pkg" / "BUILD.anneal").write_text(
                'load("//third_party/anneal_contracts:postgres.bzl", "pg_bindings")\n'
                'load("//third_party/anneal_contracts:core.bzl", "contract_test", "routes")\n' + body + "\n")
            with self.subTest(body=body):
                code, report = self.deps(ws, "//pkg:b" if "pg_bindings" in body else "//pkg:c")
                self.assertNotEqual(code, 0)
                self.assertIn(message, json.dumps(report))

    def test_rdeps_shows_consumers_owning_destinations(self):
        ws = self.tmp / "openapi"
        shutil.copytree(EXAMPLES / "openapi-npm", ws, ignore=IGNORE)
        proc = subprocess.run([str(ANNEAL), "rdeps", "--json", "//api:ts"], cwd=ws, env=self.env,
                              capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        text = proc.stdout
        self.assertIn("//web:typecheck", text)
        self.assertIn("//admin:typecheck", text)
        _, producer = self.deps(ws, "//api:ts")
        self.assertNotIn("//web", json.dumps(producer))
        _, web = self.deps(ws, "//web:typecheck")
        dests = {g["source"]: g["destination"] for g in web["generated_inputs"]}
        self.assertEqual(dests["//api:ts"], "src/generated/orders-api.ts")


if __name__ == "__main__":
    unittest.main()
