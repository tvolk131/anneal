"""Check study evidence without fetching sources or executing upstream tests."""
import json
import zipfile
import unittest

from run import REPO_ROOT, REGRESSION_TRIALS, load_study_specs


class CoverageEvidence(unittest.TestCase):
    def test_observations_match_pins_and_trial_definitions(self):
        source = (zipfile.Path(REPO_ROOT / "docs/benchmarks/field.zip") / "field-coverage.json").read_text()
        for path in ("/Users/", "/private/var/", "/home/"):
            self.assertNotIn(path, source)
        study = json.loads(source)
        expected = {s["id"]: s["pin"]["sha256"] for s in load_study_specs()}
        actual = {r["id"]: r["archive_sha256"] for r in study["repos"]}
        self.assertEqual(expected, actual)
        self.assertEqual(len(study["repos"]), len(actual))
        definitions = {t["id"]: t for t in REGRESSION_TRIALS}
        self.assertEqual(set(definitions), {r["id"] for r in study["regressions"]})
        for row in study["regressions"]:
            trial = definitions[row["id"]]
            self.assertEqual((row["repo"], row["path"]), (trial["repo"], trial["path"]))
            for stage in ("baseline_verify", "edit_verify"):
                outcome = row[stage]
                self.assertEqual((outcome["exit"], outcome["ok"], outcome["complete"]),
                                 (0, True, True))
            for variant in ("before", "after"):
                if trial["expected_signal"] == "coverage_uncovered":
                    found = row[f"{variant}_file_coverage"] == "uncovered"
                else:
                    found = any(trial["check_needle"] in line
                                for line in row[f"{variant}_workflow_gaps"])
                self.assertEqual(found, row[f"{variant}_gap_detected"])
                self.assertEqual(found, variant == "after")

    def test_policy_replay_keeps_success_and_graph_gaps_distinct(self):
        doc = json.loads((REPO_ROOT / "docs/benchmarks/field-policy.json").read_text())
        definitions = {t["id"]: t["repo"] for t in REGRESSION_TRIALS}
        pins = {s["id"]: s["pin"]["sha256"] for s in load_study_specs()}
        self.assertEqual(set(definitions), {r["id"] for r in doc["trials"]})
        for row in doc["trials"]:
            self.assertEqual(pins[definitions[row["id"]]], row["archive_sha256"])
            for key in ("clean", "default"):
                result = row[key]
                self.assertEqual((result["exit"], result["ok"], result["complete"]), (0, True, True))
            strict = row["strict"]
            self.assertEqual((strict["exit"], strict["ok"], strict["complete"]), (1, False, False))
            self.assertIn("ci_workflow_gap", strict["blockers"])
            self.assertIn("uncovered_sources", strict["blockers"])
