#!/usr/bin/env python3
"""Offline tests for the field-distributed harness: no Docker, network or anneal."""

from __future__ import annotations

import copy
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
sys.path.insert(0, str(HERE))

import agent  # noqa: E402
import field_distributed as fd  # noqa: E402
from gate import evaluate  # noqa: E402

EVIDENCE = REPO / "docs" / "benchmarks" / "field-distributed.json"


def recorded() -> dict:
    return json.loads(EVIDENCE.read_text())


def step(ev: dict, role: str) -> dict:
    return next(s for s in ev["steps"] if s["role"] == role)


class GateTests(unittest.TestCase):
    def setUp(self):
        if not EVIDENCE.exists():
            self.skipTest("no recorded evidence")
        self.ev = recorded()

    def assertFails(self, ev, needle):
        failures = evaluate(ev)
        self.assertTrue(any(needle in f for f in failures), failures)

    def test_recorded_evidence_passes(self):
        self.assertEqual(evaluate(self.ev), [])
        self.assertTrue(self.ev["passed"])

    def test_consumer_that_executes_fails(self):
        ev = copy.deepcopy(self.ev)
        step(ev, "dev1-consumer")["summary"]["executed"] = 1
        self.assertFails(ev, "dev1-consumer executed")

    def test_wrong_bytes_fail_against_oracle_and_expectation(self):
        ev = copy.deepcopy(self.ev)
        step(ev, "dev2-consumer")["outputs"]["file_sha256"]["bundle.txt"] = "0" * 64
        self.assertFails(ev, "dev2-consumer bytes vs independent expectation")
        self.assertFails(ev, "dev2-consumer bytes vs clean oracle")

    def test_auth_bypass_fails(self):
        ev = copy.deepcopy(self.ev)
        step(ev, "intruder-wrong-token")["remote_stats"]["bytes_downloaded"] = 10
        self.assertFails(ev, "intruder-wrong-token bytes_downloaded")
        ev = copy.deepcopy(self.ev)
        ev["probes"][0]["negatives"]["no_token"]["status"] = 200
        self.assertFails(ev, "no_token status")

    def test_namespace_leak_fails(self):
        ev = copy.deepcopy(self.ev)
        step(ev, "dev2-other-namespace")["summary"]["remote_hits"] = 3
        self.assertFails(ev, "dev2-other-namespace remote_hits")

    def test_validation_controls(self):
        ev = copy.deepcopy(self.ev)
        step(ev, "val-negative-wrong-key")["remote_stats"]["validations_imported"] = 1
        self.assertFails(ev, "val-negative-wrong-key validations_imported")
        ev = copy.deepcopy(self.ev)
        step(ev, "val-negative-unsigned")["remote_stats"]["bytes_downloaded"] = 0
        self.assertFails(ev, "not actually retrieved")

    def test_tamper_accepted_fails(self):
        ev = copy.deepcopy(self.ev)
        s = step(ev, "tamper-consumer")["summary"]
        s["executed"], s["remote_hits"] = 0, s["remote_hits"] + s["executed"]
        self.assertFails(ev, "accepted a corrupt blob")

    def test_topology_controls(self):
        ev = copy.deepcopy(self.ev)
        ev["identities"]["dev1"]["default_route"] = True
        self.assertFails(ev, "dev1 has no default route")
        ev = copy.deepcopy(self.ev)
        ev["networks"]["net"]["internal"] = False
        self.assertFails(ev, "network net internal")
        ev = copy.deepcopy(self.ev)
        ev["identities"]["dev2"]["namespaces"]["net"] = ev["identities"]["dev1"]["namespaces"]["net"]
        self.assertFails(ev, "distinct net namespaces")
        ev = copy.deepcopy(self.ev)
        ev["containers"]["cache"]["published_ports"] = ["8080/tcp"]
        self.assertFails(ev, "cache published ports")
        ev = copy.deepcopy(self.ev)
        ev["containers"]["cache"]["privileged"] = True
        self.assertFails(ev, "cache server privileged")

    def test_read_only_consumer_must_not_write(self):
        ev = copy.deepcopy(self.ev)
        ev["server_stats"]["after_ro_consumer"]["objects"]["blobs"] += 1
        self.assertFails(ev, "read-only consumer left server objects unchanged")

    def test_budget(self):
        ev = copy.deepcopy(self.ev)
        ev["budget"]["peak_bytes"] = ev["budget"]["limit_bytes"] + 1
        self.assertFails(ev, "scratch budget exceeded")

    def test_missing_step_fails(self):
        ev = copy.deepcopy(self.ev)
        ev["steps"] = [s for s in ev["steps"] if s["role"] != "offnet-unreachable"]
        self.assertFails(ev, "missing step offnet-unreachable")

    def test_evidence_is_sanitized(self):
        text = EVIDENCE.read_text()
        self.assertNotIn(str(Path.home()), text)
        self.assertNotIn("Bearer ", text)
        self.assertNotIn("field-ci:", text)
        for c in self.ev["containers"].values():
            self.assertEqual(c["published_ports"], [])

    def test_replay_cli_matches_recorded_verdict(self):
        self.assertEqual(fd.main(["replay", str(EVIDENCE)]), 0)
        ev = copy.deepcopy(self.ev)
        step(ev, "fanout-fan1")["summary"]["executed"] = 17
        with tempfile.TemporaryDirectory() as t:
            p = Path(t) / "e.json"
            p.write_text(json.dumps(ev))
            self.assertEqual(fd.main(["replay", str(p)]), 1)

    def test_jsonl_digest_matches_evidence(self):
        lines = [json.loads(l) for l in (REPO / "docs/benchmarks/field-distributed.jsonl").read_text().splitlines()]
        self.assertGreaterEqual(len(lines), 1)
        self.assertTrue(all(l["passed"] for l in lines))
        self.assertEqual(lines[0]["rows"], fd.digest_line(self.ev, "run1")["rows"])


class DockerArgTests(unittest.TestCase):
    def test_client_args_have_no_ports_and_private_tmpfs(self):
        args = fd.run_args("anneal-fd-x-dev1", "x", "dev1", network="anneal-fd-x", privileged=True,
                           manifest="/nix/store/m.json")
        self.assertFalse({"-p", "--publish", "-P", "--publish-all"} & set(args))
        self.assertIn("--privileged", args)
        self.assertIn(f"{fd.TARGET_VOLUME}:/target:ro", args)
        self.assertIn(f"{fd.NIX_VOLUME}:/nix:ro", args)
        self.assertTrue(any(a.startswith("/work:") for a in args))
        self.assertIn("anneal.field-distributed=x", args)

    def test_server_args_are_locked_down(self):
        args = fd.run_args("anneal-fd-x-cache", "x", "cache", network="anneal-fd-x", privileged=False, server=True)
        for flag in ("--read-only", "--cap-drop", "no-new-privileges", "--network-alias"):
            self.assertIn(flag, args)
        self.assertNotIn("--privileged", args)
        self.assertTrue(all(":ro" in a for a in args if a.count(":") >= 1 and a.startswith(("anneal-linux", "/"))
                            and not a.startswith(("/run", "/srv", "/tmp", "/work", "/nix/store"))))

    def test_oracle_has_no_network(self):
        args = fd.run_args("n", "x", "oracle", network=None, privileged=True)
        self.assertEqual(args[args.index("--network") + 1], "none")

    def test_secrets_never_on_argv(self):
        calls = []

        def runner(argv, input=None, capture_output=True, timeout=None):
            calls.append((argv, input))
            return subprocess.CompletedProcess(argv, 0, b'{"stored": "token"}\n', b"")

        f = fd.Field(fd.Docker(runner), "smoke", 2, 5, Path(tempfile.mkdtemp()))
        f.containers["dev1"] = "anneal-fd-x-dev1"
        f.put_secret("dev1", "token", "s3cr3t-value")
        argv, stdin = calls[-1]
        self.assertNotIn("s3cr3t-value", " ".join(argv))
        self.assertEqual(stdin, b"s3cr3t-value\n")
        self.assertIn("-i", argv)

    def test_scrub_removes_secrets_and_paths(self):
        f = fd.Field(fd.Docker(lambda *a, **k: None), "smoke", 2, 5, Path(tempfile.mkdtemp()))
        f.secret_values = ["abc123secret"]
        out = f.scrub(f"token abc123secret at {fd.REPO}/x run {f.run_id}")
        self.assertNotIn("abc123secret", out)
        self.assertNotIn(str(fd.REPO), out)
        self.assertNotIn(f.run_id, out)


class AgentTests(unittest.TestCase):
    def test_put_secret_mode_and_name_validation(self):
        with tempfile.TemporaryDirectory() as t, mock.patch.object(agent, "SECRETS", Path(t) / "fd"), \
                mock.patch.object(sys, "stdin", io.TextIOWrapper(io.BytesIO(b"value\n"))):
            res = agent.cmd_put_secret("token")
            self.assertEqual(res["mode"], "0o600")
            self.assertEqual(agent.read_secret("token"), "value")
            self.assertEqual(agent.read_secret(""), "")
            self.assertIsNone(agent.read_secret(None))
            with self.assertRaises(SystemExit):
                agent.cmd_put_secret("../escape")

    def test_tamper_and_server_stats(self):
        with tempfile.TemporaryDirectory() as t:
            d = "ab" * 32
            for kind in ("blobs", "actions"):
                p = Path(t) / "default" / kind / "ab" / (d if kind == "blobs" else "cd" * 32)
                p.parent.mkdir(parents=True)
                p.write_bytes(b"payload")
            stats = agent.cmd_server_stats(t)
            self.assertEqual(stats["objects"], {"blobs": 1, "actions": 1})
            res = agent.cmd_tamper(t, d)
            self.assertEqual(res["tampered"], [{"kind": "blobs", "bytes": 7}])
            self.assertEqual((Path(t) / "default/blobs/ab" / d).read_bytes(), b"XXXXXXX")
            self.assertEqual(agent.cmd_usage([t])["total"], 14)

    def test_manifest_selection(self):
        with tempfile.TemporaryDirectory() as t:
            tool = Path(t) / "sh"
            tool.write_text("")
            good = Path(t) / "good-anneal-toolchains.json"
            good.write_text(json.dumps({"toolchains": {"posix-runtime": {"tools": {
                k: str(tool) for k in ("sh", "cat", "cp", "mkdir")}}}}))
            bad = Path(t) / "bad-anneal-toolchains.json"
            bad.write_text(json.dumps({"toolchains": {}}))
            self.assertEqual(agent.cmd_manifest(str(good))["manifest"], str(good))
            self.assertIsNone(agent.cmd_manifest(str(bad))["manifest"])


if __name__ == "__main__":
    os.environ.pop("FD_MANIFEST", None)
    unittest.main()
