"""Check the compatibility oracle without building the CLI or accessing Git."""
import json
import unittest

import run


def report(broken):
    actions = [
        {"action": run.GENERATOR, "code": "ok"},
        {"action": run.SMOKE, "code": "dependency_failed" if broken else "ok"},
        {"action": run.WEB_BUILD, "code": "action_failed" if broken else "ok"},
        {"action": run.WEB_TEST, "code": "test_failed" if broken else "ok",
         "cases": {"total": 3, "failed": 3 if broken else 0, "skipped": 0}},
    ]
    return dict(version=1, mode="full", ok=not broken, complete=not broken, actions=actions)


class HistoricalWorkspace(unittest.TestCase):
    def test_evidence_matches_both_pins_and_expected_outcomes(self):
        data = json.loads(run.EVIDENCE.read_text())
        self.assertEqual(len(data["workspaces"]), len(run.PINS))
        self.assertEqual({w["commit"]: w["tree"] for w in data["workspaces"]}, run.PINS)
        for row in data["workspaces"]:
            clean = row["phases"]["clean"]
            self.assertEqual(row["phases"]["repaired"], clean)
            self.assertNotEqual(row["phases"]["breaking"]["client_sha256"], clean["client_sha256"])
            for name, phase in row["phases"].items():
                broken = name == "breaking"
                expected = run.verdict(report(broken), int(broken), broken)
                self.assertEqual(phase, dict(expected, client_sha256=phase["client_sha256"]))
                self.assertEqual(len(bytes.fromhex(phase["client_sha256"])), 32)

    def test_unrelated_failure_cannot_stand_in_for_incompatibility(self):
        result = report(True)
        result["actions"][0]["code"] = "action_failed"
        with self.assertRaises(ValueError):
            run.verdict(result, 1, True)

    def test_no_silent_loss_of_tests(self):
        for broken in (True, False):
            result = report(broken)
            result["actions"][-1]["cases"]["total"] = 0
            with self.assertRaises(ValueError):
                run.verdict(result, int(broken), broken)

    def test_route_is_required_even_when_label_is_unchanged(self):
        targets = json.loads(run.EVIDENCE.read_text())["workspaces"][0]["targets"]
        web = dict(target="//web:web", generated_inputs=[
            dict(path=run.CLIENT, source="//api:ts_types"),
            dict(path=run.CONFIG, source="//config:app_config")])
        data = dict(ok=True, version=1, targets=targets, descriptions=[web])
        self.assertEqual(run.graph(data, False), targets)
        web["generated_inputs"][0]["path"] = "web/renamed.ts"
        with self.assertRaises(ValueError):
            run.graph(data, False)


if __name__ == "__main__":
    unittest.main()
