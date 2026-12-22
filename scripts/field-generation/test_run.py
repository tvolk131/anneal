"""Offline tests for the field-generation runner. No Anneal binary required.

python3 -m unittest discover -s scripts/field-generation -p 'test_*.py'
"""
import copy
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("field_run", HERE / "run.py")
run = importlib.util.module_from_spec(spec)
spec.loader.exec_module(run)
EVIDENCE = run.ROOT / "docs/benchmarks/field-generation.jsonl"
EXAMPLES = run.ROOT / "examples"


def records():
    return [json.loads(line) for line in EVIDENCE.read_text().splitlines() if line.strip()]


def find(example, phase):
    return copy.deepcopy(next(r for r in records() if r["example"] == example and r["phase"] == phase))


class EditTests(unittest.TestCase):
    def test_every_edit_applies_once_to_the_committed_example(self):
        for name, case in run.CASES.items():
            for phase in ("cutoff", "positive", "breaking"):
                path, before, after = case[phase]
                text = (EXAMPLES / name / path).read_text()
                with self.subTest(name=name, phase=phase):
                    self.assertNotEqual(run.apply_edit(text, case[phase]), text)

    def test_positive_edits_only_add_lines(self):
        for name, case in run.CASES.items():
            _, before, after = case["positive"]
            self.assertTrue(after.startswith(before), name)

    def test_ambiguous_edit_is_rejected(self):
        with self.assertRaises(ValueError):
            run.apply_edit("a a", ("f", "a", "b"))

    def test_labels_name_declared_packages(self):
        for name, case in run.CASES.items():
            for key in ("schema", "codegen", "consumer"):
                package, target = case[key][2:].split(":")
                build = [EXAMPLES / name / package / f for f in ("BUILD", "BUILD.anneal")]
                text = "".join(p.read_text() for p in build if p.exists())
                self.assertIn(f'name = "{target}"', text, f"{name} {key}")

    def test_materialize_and_required_test_cover_the_consumer(self):
        for name, case in run.CASES.items():
            toml = (EXAMPLES / name / "anneal.toml").read_text()
            self.assertIn(f'target = "{case["consumer"]}"', toml)
            self.assertIn(f'when = ["{case["schema"]}"]', toml)
            ignore = (EXAMPLES / name / ".gitignore").read_text()
            self.assertIn("/" + str(Path(case["client"]).parent) + "/", ignore)


class PythonSchemaTests(unittest.TestCase):
    """Generate Python-owned contracts directly to confirm the byte claims."""

    def generate(self, name, edit=None):
        case = run.CASES[name]
        source = EXAMPLES / name / case["cutoff"][0]
        with tempfile.TemporaryDirectory() as tmp:
            text = source.read_text()
            if edit:
                text = run.apply_edit(text, case[edit])
            script = Path(tmp) / source.name
            script.write_text(text)
            subprocess.run([sys.executable, "-I", script.name], cwd=tmp, check=True)
            out = [p for p in Path(tmp).iterdir() if p.suffix == ".json"]
            return out[0].read_bytes()

    def test_cutoff_is_byte_identical_and_edits_change_the_contract(self):
        for name in ("field-orders", "field-telemetry"):
            clean = self.generate(name)
            with self.subTest(name=name):
                self.assertEqual(self.generate(name, "cutoff"), clean)
                self.assertNotEqual(self.generate(name, "positive"), clean)
                self.assertNotEqual(self.generate(name, "breaking"), clean)

    def test_ledger_python_generator_emits_importable_strict_client(self):
        contract = {"Entry": {"amount_cents": {"type": "integer", "required": True},
                              "memo": {"type": "string", "required": False}}}
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "contract.json").write_text(json.dumps(contract))
            gen = EXAMPLES / "field-ledger/pygen/generate.py"
            subprocess.run([sys.executable, "-I", str(gen)], cwd=tmp, check=True)
            probe = ("from ledger_client import decode_entry, ContractError\n"
                     "assert decode_entry({'amount_cents': 1}).memo is None\n"
                     "try:\n decode_entry({'amount_cents': '1'})\nexcept ContractError as e:\n"
                     " assert 'expected integer' in str(e)\nelse:\n raise SystemExit(1)\n")
            subprocess.run([sys.executable, "-c", probe], cwd=tmp, check=True)


class EvidenceTests(unittest.TestCase):
    def test_recorded_evidence_replays(self):
        run.replay(EVIDENCE)

    def test_evidence_is_sanitized(self):
        text = EVIDENCE.read_text()
        for needle in ("/Users/", "/home/", "/nix/store/", "@resolvr"):
            self.assertNotIn(needle, text)

    def assert_rejected(self, record, message):
        with self.assertRaisesRegex(AssertionError, message):
            run.check_phase(run.CASES[record["example"]]["cases"], record)

    def test_rejects_codegen_rerun_on_cutoff(self):
        record = find("field-orders", "cutoff")
        for action in record["verify"]["actions"]:
            if run.is_codegen(action["action"], "//codegen:client"):
                action["cache"] = "none"
        self.assert_rejected(record, "codegen re-ran")

    def test_rejects_generator_failure_on_breaking_edit(self):
        record = find("field-ledger", "breaking")
        for action in record["verify"]["actions"]:
            if run.is_codegen(action["action"], "//pygen:client"):
                action["code"] = "action_failed"
        self.assert_rejected(record, "failure outside the consumer")

    def test_rejects_accepted_breaking_edit(self):
        record = find("field-telemetry", "breaking")
        record["verify"]["ok"], record["verify_exit"] = True, 0
        self.assert_rejected(record, "not rejected")

    def test_rejects_missing_drift_report(self):
        record = find("field-orders", "positive")
        record["check_before"] = 0
        self.assert_rejected(record, "drift not reported")

    def test_rejects_unrecovered_client(self):
        record = find("field-ledger", "recovery")
        record["client_sha"] = "0" * 64
        self.assert_rejected(record, "differs from clean")

    def test_rejects_lost_consumer_cases(self):
        record = find("field-telemetry", "positive")
        for action in record["verify"]["actions"]:
            if action["cases"]:
                action["cases"]["total"] = 3
        self.assert_rejected(record, "consumer cases")


class CandidateParity(unittest.TestCase):
    def test_published_clients_match_across_platforms(self):
        reports = Path(__file__).resolve().parents[2] / "docs/benchmarks"

        def records(name):
            lines = (reports / f"field-generation{name}.jsonl").read_text().splitlines()
            return {(r["example"], r["phase"]): (r["verify_exit"], r["client_sha"])
                    for r in map(json.loads, lines)}

        reference = records("")
        self.assertEqual(len(reference), 15)
        self.assertEqual(reference, records("-macos"))
        self.assertEqual(reference, records("-linux"))


if __name__ == "__main__":
    unittest.main()
