"""Offline tests for the Protobuf contract runner and its recorded evidence.

    python3 -m unittest discover -s scripts/contracts-protobuf -p 'test_*.py'
"""
import importlib.util
import json
import os
from pathlib import Path
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", ".."))
spec = importlib.util.spec_from_file_location("cp_run", os.path.join(HERE, "run.py"))
run = importlib.util.module_from_spec(spec)
spec.loader.exec_module(run)
EVIDENCE = os.path.join(ROOT, "docs", "benchmarks", "contracts-protobuf.jsonl")
BASELINE = Path(ROOT, "examples", "contracts-protobuf", "schema", "released", "v1", "orders.proto").read_text()
CURRENT = Path(ROOT, "examples", "contracts-protobuf", "schema", "orders.proto").read_text()


class Scenarios(unittest.TestCase):
    def test_native_compiler_pin_matches_workspace_for_every_supported_host(self):
        with open(os.path.join(run.EXAMPLE, "tools", "BUILD")) as fh:
            original = fh.read()
        for host, compiler in run.COMPILERS.items():
            with self.subTest(host):
                build = run.configure_compiler(original, compiler)
                self.assertIn(compiler[0], build)
                self.assertIn(compiler[1], build)
                self.assertIn(run.PINS["pylib"][1], build)
                self.assertEqual(build.count("http_archive("), 2)

    def test_clean_scenario_reproduces_the_checked_in_current_schema(self):
        self.assertEqual(run.current_schema(BASELINE, []), CURRENT)

    def test_every_scenario_edit_applies_exactly_once(self):
        for name, edits, _ in run.SCENARIOS:
            with self.subTest(name):
                text = run.current_schema(BASELINE, edits)
                self.assertEqual(text != CURRENT, bool(edits))

    def test_breaking_edits_change_a_released_field(self):
        typed = run.current_schema(BASELINE, dict((n, e) for n, e, _ in run.SCENARIOS)["breaking_type_change"])
        renumbered = run.current_schema(BASELINE, dict((n, e) for n, e, _ in run.SCENARIOS)["breaking_field_renumber"])
        self.assertIn("string amount_cents = 2;", typed)
        self.assertIn("repeated string skus = 6;", renumbered)

    def test_non_unique_anchor_is_rejected(self):
        with self.assertRaises(ValueError):
            run.apply_edits("a\na\n", [("a\n", "b\n")])


class Parsing(unittest.TestCase):
    def test_parse_anneal_maps_test_actions_to_targets(self):
        out = "\n".join([
            "      ok  genrule //schema:current",
            "    FAIL  command_test //python:wire_compat",
            "  CACHED  cargo_workspace test-run //rust/consumer:consumer orders-v1-consumer unit",
        ])
        actions, status = run.parse_anneal(out)
        self.assertEqual(status, {"wire": False, "rust_v1": True})
        self.assertEqual(actions["genrule //schema:current"], "ok")

    def test_skipped_or_missing_tests_are_not_passes(self):
        _, status = run.parse_anneal("    skip  command_test //python:wire_compat (dependency failed)")
        self.assertEqual(status, {"wire": False, "rust_v1": None})

    def test_sanitize_hides_local_paths(self):
        text = run.sanitize(f"{run.ROOT}/x {os.path.expanduser('~')}/y /nix/store/{'a' * 32}-python3")
        self.assertEqual(text, "<repo>/x <home>/y /nix/store/<hash>-python3")


@unittest.skipUnless(os.path.exists(EVIDENCE), "no recorded evidence")
class Evidence(unittest.TestCase):
    def setUp(self):
        with open(EVIDENCE) as fh:
            self.records = {r["scenario"]: r for r in map(json.loads, fh)}

    def test_all_scenarios_recorded_and_match_expectations_and_native(self):
        self.assertEqual(list(self.records), [n for n, _, _ in run.SCENARIOS])
        for r in self.records.values():
            self.assertTrue(r["matches_expected"], r["scenario"])
            self.assertTrue(r["native_parity"], r["scenario"])

    def test_arm64_linux_and_macos_match_including_descriptors(self):
        with open(EVIDENCE.replace(".jsonl", "-linux.jsonl")) as fh:
            linux = list(map(json.loads, fh))
        self.assertEqual([r["scenario"] for r in linux], list(self.records))
        for record in linux:
            mac = self.records[record["scenario"]]
            self.assertEqual(record["protoc_sha256"], run.COMPILERS["Linux", "aarch64"][1])
            self.assertEqual(mac["protoc_sha256"], run.COMPILERS["Darwin", "arm64"][1])
            for key in ("current_descriptor_sha256", "anneal", "anneal_exits",
                        "native_parity", "new_clients_agree", "old_consumer_runtime"):
                self.assertEqual(record[key], mac[key])

    def test_breaking_changes_rejected_although_new_clients_agree(self):
        for name in ("breaking_type_change", "breaking_field_renumber"):
            r = self.records[name]
            self.assertTrue(r["new_clients_agree"])
            self.assertTrue(r["descriptor_breaks"])
            self.assertFalse(r["old_consumer_runtime"]["ok"])

    def test_comment_only_edit_cuts_off_downstream(self):
        r = self.records["comment_only_cutoff"]
        self.assertEqual(r["current_descriptor_sha256"], self.records["additive_compatible"]["current_descriptor_sha256"])
        self.assertEqual(r["action_states"]["genrule //schema:current"], "ok")
        for k, v in r["action_states"].items():
            if k != "genrule //schema:current":
                self.assertEqual(v, "CACHED", k)

    def test_evidence_is_sanitized(self):
        text = Path(EVIDENCE).read_text()
        self.assertNotIn(os.path.expanduser("~"), text)
        self.assertNotIn(run.ROOT, text)


if __name__ == "__main__":
    unittest.main()
