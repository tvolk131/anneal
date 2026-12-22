"""Offline checks for the GraphQL contract runner and its recorded evidence."""
import copy
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
spec = importlib.util.spec_from_file_location("graphql_run", HERE / "run.py")
run = importlib.util.module_from_spec(spec)
spec.loader.exec_module(run)
EVIDENCE = ROOT / "docs/benchmarks/contracts-graphql.jsonl"


def records():
    return [json.loads(line) for line in EVIDENCE.read_text().splitlines() if line.strip()]


def phase(name):
    return copy.deepcopy(next(r for r in records() if r["phase"] == name))


class EvidenceTest(unittest.TestCase):
    def test_replay_accepts_recorded_evidence(self):
        run.replay(EVIDENCE)
        linux = EVIDENCE.with_name("contracts-graphql-linux.jsonl")
        run.replay(linux)
        self.assertEqual([r["client_sha"] for r in records()],
                         [json.loads(line)["client_sha"] for line in linux.read_text().splitlines()])

    def test_evidence_is_sanitized(self):
        text = EVIDENCE.read_text()
        for needle in ("/Users/", "/home/", "/nix/store/", "/private/", "@resolvr"):
            self.assertNotIn(needle, text)

    def test_edits_apply_to_the_committed_example(self):
        for spec in run.PHASES:
            for edit in spec["edits"]:
                run.apply_edit((run.EXAMPLE / edit[0]).read_text(), edit)

    def test_cutoff_rejects_regenerated_consumer(self):
        record = phase("cutoff")
        record["verify"]["targets"]["//web:app"]["cache"] = "none"
        with self.assertRaisesRegex(AssertionError, "re-ran on identical contract"):
            run.check_phase(record)

    def test_compatible_requires_web_early_cutoff(self):
        record = phase("compatible")
        record["verify"]["targets"]["//web:app"]["cache"] = "none"
        with self.assertRaisesRegex(AssertionError, "web tests were not cut off"):
            run.check_phase(record)

    def test_breaking_must_stay_in_web(self):
        record = phase("breaking")
        record["verify"]["targets"]["//admin:app"]["code"] = "test_failed"
        with self.assertRaisesRegex(AssertionError, "expected web generation"):
            run.check_phase(record)

    def test_consumer_failure_names_the_case(self):
        record = phase("consumer")
        record["verify"]["targets"]["//admin:app"]["failed_cases"] = ["other"]
        with self.assertRaisesRegex(AssertionError, "unexpected failed case"):
            run.check_phase(record)

    def test_native_requires_passed_parity(self):
        record = phase("native")
        record["verify"]["native"][0]["status"] = "failed"
        with self.assertRaisesRegex(AssertionError, "native parity"):
            run.check_phase(record)

    def test_replay_requires_every_phase(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "graphql-short.jsonl"
            path.write_text("\n".join(json.dumps(r) for r in records()[:-1]))
            with self.assertRaisesRegex(AssertionError, "incomplete evidence"):
                run.replay(path)

    def test_sanitize_strips_host_paths(self):
        out = run.sanitize("at /nix/store/abc-node/bin/node and /work/x", [Path("/work")])
        self.assertEqual(out, "at <path> and <work>/x")


if __name__ == "__main__":
    unittest.main()
