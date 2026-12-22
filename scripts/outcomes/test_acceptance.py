"""Exercise scheduled aggregation from reviewed evidence and synthetic shards."""

import json
import zipfile
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import acceptance as a
import graph


class AcceptanceTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.shards = [Path(tmp.name) / str(i) for i in (1, 2)]
        fixtures = a.INVENTORY.parent
        _, scenarios = a.read_rows(fixtures / "next-linux.jsonl")
        replay = json.loads((zipfile.Path(fixtures / "verification.zip") / "next-linux-overlays.json").read_text())
        inventory = json.loads(a.INVENTORY.read_text())["entries"]
        examples = [{"id": entry["id"], "ok": True} for entry in inventory if entry["tier"] == "examples"]
        survey = []
        for entry in inventory:
            if entry["tier"] == "survey":
                pin = entry["pins"][0]
                survey.append(dict(id=entry["id"], ok=True, rev=pin["rev"], sha256=pin["sha256"],
                                   checkout_unchanged=True, checkout={"sha256": "tree", "symlinks": 0},
                                   discovery={k: {"ok": True} for k in ("describe", "init-dry-run", "audit")},
                                   fidelity={"matches_archive": True, "archive_tree_sha256": "tree"}))
        for i, folder in enumerate(self.shards):
            folder.mkdir()
            steps = [{"step": k, "ok": True} for k in ("validate", "unit", "analyze", "survey", "scenarios")]
            steps.append({"step": "examples", "ok": True, "cases": examples[i::2]})
            (folder / "summary.json").write_text(json.dumps(
                dict(profile="scheduled", shard=[i + 1, 2], ok=True, steps=steps)))
            for name, items in [("scenarios", scenarios), ("survey", survey)]:
                rows = [{"anneal_sha256": replay["anneal_sha256"]}, *items[i::2]]
                (folder / (name + ".jsonl")).write_text("".join(json.dumps(r) + "\n" for r in rows))
        (self.shards[-1] / "regressions.json").write_text(json.dumps(replay))

    def test_graph_rejects_unused_or_incomplete_results(self):
        policy = dict(complete=True, entrypoints="closed", unused_intermediates="deny",
                      definite_unused=0, reachable=30)
        report = dict(ok=True, hygiene=policy, graph={"targets": 30}, facts=[])
        graph.check(report)
        for change in (dict(complete=False), dict(definite_unused=1), dict(reachable=29),
                       dict(entrypoints="open"), dict(unused_intermediates="warn")):
            with self.subTest(change=change), self.assertRaises(ValueError):
                graph.check(dict(report, hygiene=dict(policy, **change)))

    def test_complete(self):
        result = a.summarize(self.shards)
        self.assertEqual(result["non_skipped_cases"], 5217)
        self.assertEqual(result["exact_archive_copies"], 79)

    def test_duplicate(self):
        p = self.shards[1] / "survey.jsonl"
        p.write_text(p.read_text() + p.read_text().splitlines()[1] + "\n")
        with self.assertRaisesRegex(ValueError, "duplicate"):
            a.summarize(self.shards)

    def test_omission(self):
        p = self.shards[0] / "scenarios.jsonl"
        p.write_text("\n".join(p.read_text().splitlines()[:-1]))
        with self.assertRaisesRegex(ValueError, "missing"):
            a.summarize(self.shards)

    def test_missing_regressions(self):
        (self.shards[1] / "regressions.json").unlink()
        with self.assertRaisesRegex(ValueError, "regression"):
            a.summarize(self.shards)

    def test_managed_replay_cannot_claim_native_parity(self):
        _, rows = a.read_rows(self.shards[0] / "scenarios.jsonl")
        scenario = rows[0]
        source = scenario["source_pins"][0]
        entry = {"id": "sample", "pins": [source]}
        row = dict(id="sample", source_pin=source, anneal=scenario, scratch_ok=True, ok=True,
                   parity_comparison={"ok": True, "native_skipped": True})
        a.check_graduates([row], [entry], "managed")
        with self.assertRaisesRegex(ValueError, "mode"):
            a.check_graduates([row], [entry], "parity")
        with self.assertRaisesRegex(ValueError, "duplicate"):
            a.check_graduates([row, row], [entry], "managed")
        total = scenario["baseline"]["cases_total"]
        skipped = scenario["baseline"]["cases_skipped"]
        row["native"] = dict(ok=True, isolation="seatbelt")
        for stage in ("clean", "fault", "recovery"):
            broken = stage == "fault"
            row["native"][stage] = dict(ok=not broken, timed_out=False, over_budget=False,
                                        exit_code=int(broken), cases=dict(parsed=True, failed=int(broken),
                                                                          total=total, skipped=skipped))
        row["parity_comparison"].update(native_skipped=False, clean_cases_match=True,
                                        clean_verdict_match=True, fault_verdict_match=True,
                                        native_clean_cases=total, expected_case_delta=0,
                                        recovery_match=True, native_fault_failed_cases=1)
        a.check_graduates([row], [entry], "parity")
        row["native"]["recovery"]["cases"]["total"] -= 1
        with self.assertRaisesRegex(ValueError, "recovery count"):
            a.check_graduates([row], [entry], "parity")
        row["native"]["recovery"]["cases"]["total"] = total
        row["native"]["clean"]["cases"]["skipped"] += 1
        with self.assertRaisesRegex(ValueError, "clean count"):
            a.check_graduates([row], [entry], "parity")
        row["native"]["clean"]["cases"]["skipped"] = skipped
        row["parity_comparison"]["native_fault_failed_cases"] = 0
        with self.assertRaisesRegex(ValueError, "native agreement"):
            a.check_graduates([row], [entry], "parity")

