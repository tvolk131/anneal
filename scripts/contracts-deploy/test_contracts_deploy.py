"""Offline tests for the deployment contract example and its runner.

No network, no Anneal binary, no Helm. Run with:
  python3 -m unittest discover -s scripts/contracts-deploy -p 'test_*.py'
"""

from __future__ import annotations

import importlib.util
import io
import json
import sys
import tarfile
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
EXAMPLE = REPO / "examples" / "contracts-deploy"


def load(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


contract = load("deploy_contract_check", EXAMPLE / "checks" / "contract.py")
summarize = load("deploy_contract_summarize", EXAMPLE / "checks" / "summarize.py")
runner = load("deploy_contract_runner", HERE / "run.py")

REQUIREMENTS = json.loads((EXAMPLE / "app" / "requirements.json").read_text())


def good_contract(**overrides):
    container = {
        "name": "podinfo",
        "env": ["ORDERS_DATABASE_URL", "ORDERS_REGION", "PODINFO_UI_MESSAGE"],
        "ports": [{"name": "http", "containerPort": 9898}, {"name": "grpc", "containerPort": 9999}],
        "listen_flag": 9898,
        "release_refs": ["config/features.yaml", "ui/"],
    }
    container.update(overrides)
    return {
        "deployments": [{"name": "orders-podinfo", "containers": [container]}],
        "services": [{"name": "orders-podinfo", "ports": [
            {"name": "http", "port": 9898, "targetPort": "http"},
            {"name": "grpc", "port": 9999, "targetPort": "grpc"},
        ]}],
    }


class ContractChecks(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = Path(self.tmp.name)

    def tar(self, members):
        path = self.dir / "release.tar"
        with tarfile.open(path, "w") as tar:
            for name in members:
                data = b"x"
                info = tarfile.TarInfo(name)
                info.size = len(data)
                tar.addfile(info, io.BytesIO(data))
        return str(path)

    def run_check(self, kind, contract_doc, members=("release/ui/index.html", "release/config/features.yaml")):
        req = self.dir / "req.json"
        req.write_text(json.dumps(REQUIREMENTS))
        doc = self.dir / "contract.json"
        doc.write_text(json.dumps(contract_doc))
        out = io.StringIO()
        with redirect_stdout(out):
            rc = contract.main(kind, str(req), str(doc), self.tar(members))
        return rc, out.getvalue()

    def test_baseline_passes_all(self):
        for kind in ("env", "port", "asset"):
            rc, out = self.run_check(kind, good_contract())
            self.assertEqual(rc, 0, out)
            self.assertIn("ok 1", out)

    def test_missing_env_fails_only_env(self):
        doc = good_contract(env=["ORDERS_DATABASE_URL", "PODINFO_UI_MESSAGE"])
        rc, out = self.run_check("env", doc)
        self.assertEqual(rc, 1)
        self.assertIn("ORDERS_REGION", out)
        self.assertEqual(self.run_check("port", doc)[0], 0)

    def test_port_mismatch_fails(self):
        doc = good_contract(ports=[{"name": "http", "containerPort": 8080}], listen_flag=8080)
        rc, out = self.run_check("port", doc)
        self.assertEqual(rc, 1)
        self.assertIn("8080", out)

    def test_non_http_service_ports_ignored(self):
        rc, out = self.run_check("port", good_contract())
        self.assertEqual(rc, 0, out)

    def test_omitted_asset_fails(self):
        rc, out = self.run_check("asset", good_contract(), members=("release/ui/index.html",))
        self.assertEqual(rc, 1)
        self.assertIn("config/features.yaml", out)

    def test_directory_reference_needs_a_file_under_it(self):
        rc, out = self.run_check("asset", good_contract(release_refs=["static/"]))
        self.assertEqual(rc, 1)
        self.assertIn("/release/static/", out)


class ReleaseRefs(unittest.TestCase):
    def test_config_path_and_name_combine(self):
        refs, flags = summarize.release_refs([
            "./podinfo", "--port=9898", "--config-path=/release/config", "--config=features.yaml",
            "--ui-path=/release/ui", "--level=info",
        ])
        self.assertEqual(refs, ["config/features.yaml", "ui/"])
        self.assertEqual(flags["port"], "9898")

    def test_non_release_paths_ignored(self):
        refs, _ = summarize.release_refs(["--data-path=/data", "--config-path=/etc/podinfo", "--config=x.yaml"])
        self.assertEqual(refs, [])


class Runner(unittest.TestCase):
    def test_recorded_targets_match_on_macos_and_linux(self):
        for suffix in ("", "-linux"):
            path = REPO / "docs/benchmarks" / f"contracts-deploy{suffix}.jsonl"
            rows = list(map(json.loads, path.read_text().splitlines()))
            self.assertEqual(len(rows), len(runner.SCENARIOS))
            for spec, row in zip(runner.SCENARIOS, rows):
                self.assertEqual(row["scenario"], spec.name)
                self.assertEqual(row["exit"], 0 if spec.expect_ok else 1)
                self.assertEqual(set(row["actions"]), set(runner.WATCHED))
                self.assertEqual(runner.evaluate(spec, row["ok"], row["actions"]), [])

    def test_every_edit_anchor_is_unique_in_the_example(self):
        for scenario in runner.SCENARIOS:
            for edit in scenario.edits:
                text = (EXAMPLE / edit.path).read_text()
                self.assertEqual(text.count(edit.old), 1, (scenario.name, edit))
            for rel in scenario.delete:
                self.assertTrue((EXAMPLE / rel).is_file(), rel)

    def test_every_failure_scenario_is_followed_by_recovery(self):
        names = [s.name for s in runner.SCENARIOS]
        for i, s in enumerate(runner.SCENARIOS):
            if not s.expect_ok:
                self.assertTrue(runner.SCENARIOS[i + 1].restore, names[i + 1])
                self.assertEqual(len(s.expect_failed), 1)

    def test_evaluate_flags_unexpected_cache_miss(self):
        scenario = runner.Scenario("x", expect_cached=("//:env_contract",))
        actions = {"//:env_contract": {"cache": "none", "code": "ok"}}
        self.assertTrue(runner.evaluate(scenario, True, actions))
        actions["//:env_contract"]["cache"] = "local"
        self.assertEqual(runner.evaluate(scenario, True, actions), [])

    def test_sanitize_hides_local_paths(self):
        text = runner.sanitize(f"{runner.SCRATCH}/ws and {runner.REPO}/x and {Path.home()}/y")
        self.assertNotIn(str(Path.home()), text)
        self.assertIn("<scratch>/ws", text)

    def test_apply_edit_rejects_missing_anchor(self):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "f").write_text("a\n")
            with self.assertRaises(SystemExit):
                runner.apply_edit(Path(tmp), runner.Edit("f", "b\n", ""))


class ExamplePins(unittest.TestCase):
    def test_upstream_inputs_are_digest_pinned(self):
        build = (EXAMPLE / "BUILD.anneal").read_text()
        self.assertIn('rev = "6b7aab8a10d6ee8b895b0a5048f4ab0966ed29ff"', build)
        self.assertEqual(build.count("sha256 = "), 2)
        toml = (EXAMPLE / "anneal.toml").read_text()
        self.assertEqual(toml.count("sha256 = "), 3)
        self.assertIn("d3f8f15b3d9ec8c8678fbf3280c3e5902efabe5912e2f9fcf29107efbc8ead69", toml)
        self.assertNotIn("http://", build + toml)


if __name__ == "__main__":
    unittest.main()
