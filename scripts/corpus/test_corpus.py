#!/usr/bin/env python3
"""Unit and regression tests for the deep acceptance corpus.

Runs quickly without network access or building upstream repositories:
- Validates the checked-in catalog, pinned github_repository digests, patches,
  and declarative `anneal scenario` manifests.
- Verifies negative validation gates (unpinned rev/sha256, missing fault/parity steps).
- Verifies the saved `docs/benchmarks/corpus.jsonl` trial evidence matches the
  exact fixture SHA-256 hashes and required acceptance invariants.
"""

from __future__ import annotations

import contextlib
import hashlib
import io
import json
import zipfile
import os
import shutil
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path
from unittest import mock

CORPUS_DIR = Path(__file__).resolve().parent
REPO_ROOT = CORPUS_DIR.parents[1]
if str(CORPUS_DIR) not in sys.path:
    sys.path.insert(0, str(CORPUS_DIR))

import run as corpus_run  # noqa: E402

CATALOG_PATH = REPO_ROOT / "scripts" / "fixtures" / "corpus" / "catalog.toml"
SOURCES_BUILD = (
    REPO_ROOT / "scripts" / "fixtures" / "corpus" / "sources" / "BUILD.anneal"
)
RESULTS_JSONL = REPO_ROOT / "docs" / "benchmarks" / "corpus.jsonl"
WAVE_CATALOG_PATH = (
    REPO_ROOT / "scripts" / "fixtures" / "corpus" / "wave" / "catalog.toml"
)
WAVE_SOURCES_BUILD = (
    REPO_ROOT
    / "scripts"
    / "fixtures"
    / "corpus"
    / "wave"
    / "sources"
    / "BUILD.anneal"
)
WAVE_RESULTS_JSONL = REPO_ROOT / "docs" / "benchmarks" / "wave-corpus.jsonl"


class CorpusCatalogTests(unittest.TestCase):
    def test_linux_scenario_specializations_preserve_fault_and_parity(self):
        for name in ("jinja", "ripgrep", "click"):
            rel = f"scripts/fixtures/corpus/scenarios/{name}.toml"
            adapted = corpus_run.linux_scenario(REPO_ROOT, {"scenario": rel})
            if name == "click":
                self.assertIsNone(adapted)
                continue
            expected = tomllib.loads((REPO_ROOT / rel).read_text())
            actual = tomllib.loads(adapted)
            if name == "jinja":
                edit, = actual["setup"].pop("edits")
                self.assertEqual(edit["path"], "BUILD.anneal")
                self.assertEqual(edit["expected_matches"], 1)
                self.assertIn('writable_test_srcs = ["tests/res/templates/test.html"]', edit["with"])
            else:
                for step in expected["steps"]:
                    if "expect" in step:
                        step["expect"]["total_cases"] = 1109
                        if not step["expect"]["ok"]:
                            step["expect"]["failed_cases_count"] = 127
            self.assertEqual(actual, expected)

    def test_checked_in_catalog_and_pins_valid(self) -> None:
        catalog, pins = corpus_run.validate_catalog(
            REPO_ROOT, CATALOG_PATH, SOURCES_BUILD
        )
        entries = catalog["integrations"]
        self.assertEqual(len(entries), 10)
        new_entries = [e for e in entries if e["origin"] == "new"]
        prior_entries = [e for e in entries if e["origin"] == "prior_promoted"]
        self.assertGreaterEqual(len(new_entries), 6)
        self.assertEqual(len(prior_entries), 4)

        languages = {lang for e in entries for lang in e["languages"]}
        self.assertTrue({"rust", "python", "typescript", "c", "nickel"} <= languages)

        rules = {r for e in entries for r in e["rules"]}
        self.assertTrue(
            {
                "cargo_workspace",
                "python_workspace",
                "npm_workspace",
                "pnpm_workspace",
                "nickel_eval",
                "genrule",
                "command_test",
            }
            <= rules
        )

        # Every pinned source must be referenced by at least one integration
        referenced = {t[3:] for e in entries for t in e["source_targets"]}
        self.assertEqual(set(pins.keys()), referenced)

        # Security and depth invariants across all checked-in scenarios and patches:
        # - No host toolchains or [[verify.native]] declarations
        # - No disabling disallow_unrelated_failures
        # - At least 5 integrations exercise dependency changes or upstream revision swaps
        dep_or_swap_count = 0
        for entry in entries:
            scenario_text = (REPO_ROOT / entry["scenario"]).read_text(encoding="utf-8")
            self.assertNotIn("disallow_unrelated_failures = false", scenario_text)
            self.assertNotIn('provider = "host"', scenario_text)
            self.assertNotIn("[[verify.native]]", scenario_text)
            caps = set(entry["capabilities"])
            if "dependency_change" in caps or "revision_swap" in caps:
                dep_or_swap_count += 1
            for patch_rel in entry["patches"]:
                patch_text = (REPO_ROOT / patch_rel).read_text(encoding="utf-8")
                self.assertNotIn("[[verify.native]]", patch_text)
                for line in patch_text.splitlines():
                    if line.startswith("+") and not line.startswith("+++"):
                        stripped = line[1:].strip()
                        if not stripped.startswith("#"):
                            self.assertNotEqual(
                                stripped,
                                'provider = "host"',
                                f"host toolchain opt-in found in {patch_rel}",
                            )
        self.assertGreaterEqual(dep_or_swap_count, 5)

    def test_cli_list_validate_and_filters(self) -> None:
        self.assertEqual(corpus_run.main(["--list"]), 0)
        self.assertEqual(corpus_run.main(["--validate-only"]), 0)
        self.assertEqual(corpus_run.main(["--validate-only", "--origin", "new"]), 0)
        self.assertEqual(
            corpus_run.main(["--validate-only", "--language", "rust"]), 0
        )
        self.assertEqual(
            corpus_run.main(["--validate-only", "--only", "does-not-exist"]), 2
        )

    def test_parse_source_pins_rejects_short_rev_and_bad_sha(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            bad_rev = Path(td) / "BUILD.anneal"
            bad_rev.write_text(
                'github_repository(name="x", repo="a/b", rev="v1.0.0", sha256="'
                + "a" * 64
                + '")\n',
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, "40-hex"):
                corpus_run.parse_source_pins(bad_rev)

            bad_sha = Path(td) / "BUILD2.anneal"
            bad_sha.write_text(
                'github_repository(name="x", repo="a/b", rev="'
                + "b" * 40
                + '", sha256="not-a-sha")\n',
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, "64-hex"):
                corpus_run.parse_source_pins(bad_sha)

    def test_validate_catalog_rejects_missing_parity_or_fault(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            sources = root / "sources.BUILD"
            sources.write_text(
                'github_repository(name="demo", repo="org/demo", rev="'
                + "a" * 40
                + '", sha256="'
                + "b" * 64
                + '")\n',
                encoding="utf-8",
            )
            scenario = root / "demo.toml"
            scenario.write_text(
                'version = 1\nname = "demo"\ninitial_source = "v1"\n'
                '[sources.v1]\ntarget = "//:demo"\n'
                '[[steps]]\nkind = "verify"\nmode = "full"\n[steps.expect]\nok = true\n'
                '[[steps]]\nkind = "revert"\n',
                encoding="utf-8",
            )
            cat = root / "catalog.toml"
            cat.write_text(
                'version = 1\n[[integrations]]\nid = "demo"\norigin = "new"\n'
                'upstream = "org/demo"\nref = "1.0"\nsource_targets = ["//:demo"]\n'
                'scenario = "demo.toml"\nlanguages = ["rust"]\nrules = ["cargo_workspace"]\n'
                'capabilities = ["fresh_adoption"]\npatches = []\n',
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, "compare_clean_vs_warm"):
                corpus_run.validate_catalog(root, cat, sources)

    def test_scratch_cleanup_preserves_the_callers_directory(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            scratch = root / "shared"
            scratch.mkdir()
            marker = scratch / "keep"
            marker.write_text("untouched")
            binary = root / "anneal"
            binary.write_text(f"#!{shutil.which('sh')}\n" + 'echo \'{"ok":true,"steps":[]}\'\n')
            binary.chmod(0o755)
            (root / "anneal-rustc-wrapper").touch()
            with (
                mock.patch.dict(os.environ, ANNEAL_TOOLCHAIN_MANIFEST=str(binary)),
                contextlib.redirect_stdout(io.StringIO()),
                contextlib.redirect_stderr(io.StringIO()) as errors,
            ):
                result = corpus_run.main([
                    "--only", "click", "--anneal", str(binary),
                    "--scratch-dir", str(scratch),
                ])
            # A zero exit and an empty report cannot establish parity.
            self.assertEqual(result, 1)
            self.assertIn("Missing required baseline", errors.getvalue())
            self.assertEqual(list(scratch.iterdir()), [marker])
            self.assertEqual(marker.read_text(), "untouched")

    def test_sanitize_removes_host_paths(self) -> None:
        home = str(Path.home())
        sample = {
            "msg": f"error in {REPO_ROOT}/target/corpus and {home}/.cache/foo",
            "nested": [f"{home}/bar"],
        }
        cleaned = corpus_run.sanitize_obj(sample, REPO_ROOT)
        serialized = json.dumps(cleaned)
        self.assertNotIn(str(REPO_ROOT), serialized)
        if home != "/":
            self.assertNotIn(home, serialized)
        self.assertIn("<repo>", serialized)

    def test_saved_corpus_jsonl_matches_fixtures_and_invariants(self) -> None:
        if not RESULTS_JSONL.is_file():
            self.fail(f"Missing saved corpus benchmark results at {RESULTS_JSONL}")
        lines = [
            json.loads(line)
            for line in RESULTS_JSONL.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        self.assertGreaterEqual(len(lines), 11)
        meta, *trials = lines
        self.assertEqual(meta["record_type"], "corpus_metadata")
        self.assertEqual(meta["version"], 1)
        self.assertEqual(len(trials), 10)

        # Fixture SHA-256 hashes must match the exact checked-in files
        catalog, _ = corpus_run.validate_catalog(
            REPO_ROOT, CATALOG_PATH, SOURCES_BUILD
        )
        expected_hashes = corpus_run.collect_fixture_hashes(
            REPO_ROOT, CATALOG_PATH, SOURCES_BUILD, catalog
        )
        self.assertEqual(meta["fixtures_sha256"], expected_hashes)

        # No host home directory leaks
        raw_text = RESULTS_JSONL.read_text(encoding="utf-8")
        self.assertNotIn("/Users/", raw_text)

        expected_ids = [e["id"] for e in catalog["integrations"]]
        observed_ids = [t["id"] for t in trials]
        self.assertEqual(observed_ids, expected_ids)

        for trial in trials:
            tid = trial["id"]
            self.assertEqual(trial["record_type"], "integration_trial", tid)
            self.assertTrue(trial["ok"], f"{tid} did not pass")
            self.assertEqual(trial["exit_code"], 0, tid)

            base = trial["baseline"]
            self.assertIsNotNone(base, tid)
            self.assertTrue(base["ok"], tid)
            self.assertTrue(base["complete"], tid)
            self.assertEqual(base["native_checks_count"], 0, tid)
            self.assertGreater(base["cases_total"], 0, tid)
            self.assertEqual(base["cases_failed"], 0, tid)

            fault = trial["fault"]
            self.assertIsNotNone(fault, tid)
            self.assertFalse(fault["ok"], tid)
            self.assertTrue(fault["complete"], tid)
            self.assertEqual(fault["native_checks_count"], 0, tid)
            self.assertGreater(fault["cases_failed"], 0, tid)
            self.assertTrue(fault["failed_actions"], tid)

            parity = trial["parity"]
            self.assertIsNotNone(parity, tid)
            self.assertTrue(parity["parity_ok"], tid)
            self.assertTrue(parity["warm"]["ok"], tid)
            self.assertTrue(parity["clean"]["ok"], tid)
            self.assertGreater(parity["warm"]["local_hits"], 0, tid)
            self.assertLessEqual(
                parity["warm"]["executed"], parity["clean"]["executed"], tid
            )
            self.assertEqual(
                parity["warm"]["cases_total"], parity["clean"]["cases_total"], tid
            )

        table = corpus_run.render_summary_table(trials)
        for tid in expected_ids:
            self.assertIn(f"`{tid}`", table)


class WaveAndExpandedCorpusTests(unittest.TestCase):
    def test_linux_overlays_catch_regressions_on_the_reviewed_pins(self):
        evidence = REPO_ROOT / "docs/benchmarks"
        _, *runs = map(json.loads, (evidence / "next-linux.jsonl").read_text().splitlines())
        pins = {(r["id"], p["rev"], p["sha256"]) for r in runs for p in r["source_pins"]}
        report = json.loads((zipfile.Path(evidence / "verification.zip") / "next-linux-overlays.json").read_text())
        trials = report["trials"]
        self.assertTrue(report["platform"].startswith("Linux"))
        self.assertLessEqual(report["peak_scratch_mib"], report["max_scratch_mib"])
        self.assertEqual(len(trials), 8)
        self.assertEqual(len({t["id"] for t in trials}), 8)
        self.assertEqual(len({t["repo"] for t in trials}), 7)
        for trial in trials:
            with self.subTest(trial=trial["id"]):
                self.assertIn((trial["repo"], trial["rev"], trial["archive_sha256"]), pins)
                self.assertTrue(trial["pre_overlay"]["false_green_confirmed"])
                for phase, code in (("overlay_baseline", 0), ("overlay_injected_failure", 1),
                                    ("overlay_repair", 0)):
                    result = trial[phase]
                    self.assertEqual(result["exit"], code)
                    self.assertEqual(result["blockers_count"], 0)
                    self.assertTrue(result["assertions_passed"], result["assertion_errors"])

    def test_linux_replay_covers_both_catalogs_with_matching_pins(self):
        raw = (REPO_ROOT / "docs/benchmarks/next-linux.jsonl").read_text()
        self.assertNotRegex(raw, r"/(?:Users|home|nix/store|tmp)/")
        meta, *rows = [json.loads(line) for line in raw.splitlines()]
        self.assertEqual(meta["cohort"], "all")
        self.assertTrue(meta["platform"].startswith("Linux"))
        self.assertEqual(meta["integration_count"], 32)
        self.assertEqual(meta["edit_seed"], 20261216)
        entries = []
        hashes = {}
        for catalog_file, sources in [(CATALOG_PATH, SOURCES_BUILD),
                                      (WAVE_CATALOG_PATH, WAVE_SOURCES_BUILD)]:
            catalog, _ = corpus_run.validate_catalog(REPO_ROOT, catalog_file, sources)
            entries.extend(catalog["integrations"])
            hashes.update(corpus_run.collect_fixture_hashes(REPO_ROOT, catalog_file, sources, catalog))
        self.assertEqual(meta["fixtures_sha256"], hashes)
        self.assertEqual(meta["linux_scenarios_sha256"], {
            entry["id"]: hashlib.sha256(text.encode()).hexdigest()
            for entry in entries if (text := corpus_run.linux_scenario(REPO_ROOT, entry))
        })
        self.assertEqual([r["id"] for r in rows], [e["id"] for e in entries])
        for row in rows:
            with self.subTest(project=row["id"]):
                self.assertTrue(row["ok"])
                self.assertLessEqual(row["scratch_mib"], meta["max_scratch_mib"])
                self.assertTrue(row["baseline"]["ok"] and row["baseline"]["complete"])
                self.assertGreater(row["baseline"]["cases_total"], 0)
                if row["cohort"] == "wave":
                    self.assertTrue(row["seeded_benign"]["ok"])
                self.assertFalse(row["fault"]["ok"])
                self.assertTrue(row["fault"]["failed_actions"])
                self.assertTrue(row["parity"]["parity_ok"])
                self.assertTrue(row["parity"]["warm"]["ok"] and row["parity"]["clean"]["ok"])

    def test_expanded_corpus_reaches_at_least_30_distinct_real_repos(self) -> None:
        all_cat, all_pins, sources_used = corpus_run.load_cohort(REPO_ROOT, "all")
        entries = all_cat["integrations"]
        self.assertGreaterEqual(len(entries), 30)
        self.assertEqual(len(entries), 32)
        self.assertEqual(len(sources_used), 2)

        # Distinct IDs and distinct upstream GitHub repositories across core + wave
        ids = [e["id"] for e in entries]
        upstreams = [e["upstream"] for e in entries]
        self.assertEqual(len(ids), len(set(ids)))
        self.assertEqual(len(upstreams), len(set(upstreams)))

        # Every pinned source target across both cohorts must be referenced
        referenced = {t[3:] for e in entries for t in e["source_targets"]}
        self.assertEqual(set(all_pins.keys()), referenced)

        # Multi-language & multi-rule diversity across the expanded corpus
        languages = {lang for e in entries for lang in e["languages"]}
        self.assertTrue(
            {"rust", "c", "python", "javascript", "typescript", "nickel"} <= languages
        )
        rules = {r for e in entries for r in e["rules"]}
        self.assertTrue(
            {
                "cargo_workspace",
                "python_workspace",
                "npm_workspace",
                "pnpm_workspace",
                "nickel_eval",
                "genrule",
                "command_test",
                "tar_pkg",
            }
            <= rules
        )

        # Security and depth invariants across all wave scenarios and patches
        wave_entries = [e for e in entries if e.get("cohort") == "wave"]
        self.assertEqual(len(wave_entries), 22)
        for entry in wave_entries:
            self.assertIn("seeded_edit", entry, entry["id"])
            scenario_text = (REPO_ROOT / entry["scenario"]).read_text(encoding="utf-8")
            self.assertNotIn("disallow_unrelated_failures = false", scenario_text)
            self.assertNotIn('provider = "host"', scenario_text)
            self.assertNotIn("[[verify.native]]", scenario_text)
            for patch_rel in entry["patches"]:
                patch_text = (REPO_ROOT / patch_rel).read_text(encoding="utf-8")
                self.assertNotIn("[[verify.native]]", patch_text)
                for line in patch_text.splitlines():
                    if line.startswith("+") and not line.startswith("+++"):
                        stripped = line[1:].strip()
                        if not stripped.startswith("#"):
                            self.assertNotEqual(stripped, 'provider = "host"')

    def test_cli_cohort_and_rule_filters(self) -> None:
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(corpus_run.main(["--cohort", "wave", "--validate-only"]), 0)
            self.assertEqual(corpus_run.main(["--cohort", "all", "--validate-only"]), 0)
            self.assertEqual(corpus_run.main(["--cohort", "wave", "--list"]), 0)
            self.assertEqual(
                corpus_run.main(["--cohort", "wave", "--rule", "tar_pkg", "--validate-only"]),
                0,
            )
            self.assertEqual(
                corpus_run.main(
                    ["--cohort", "wave", "--language", "javascript", "--validate-only"]
                ),
                0,
            )

    def test_seeded_scenario_derivation_is_deterministic_and_non_mutating(self) -> None:
        wave_cat, _pins, _ = corpus_run.load_cohort(REPO_ROOT, "wave")
        entry = wave_cat["integrations"][0]
        orig_path = REPO_ROOT / entry["scenario"]
        orig_before = orig_path.read_bytes()

        with tempfile.TemporaryDirectory() as td:
            p1, t1 = corpus_run.build_seeded_scenario_toml(
                REPO_ROOT, entry, 20261216, Path(td) / "s1.toml"
            )
            p2, t2 = corpus_run.build_seeded_scenario_toml(
                REPO_ROOT, entry, 20261216, Path(td) / "s2.toml"
            )
            p3, t3 = corpus_run.build_seeded_scenario_toml(
                REPO_ROOT, entry, 99999, Path(td) / "s3.toml"
            )
            self.assertEqual(t1, t2)
            self.assertNotEqual(t1, t3)
            self.assertEqual(p1.read_text(encoding="utf-8"), p2.read_text(encoding="utf-8"))
            self.assertIn("seeded-benign-edit", p1.read_text(encoding="utf-8"))
            self.assertIn("seeded-benign-verify", p1.read_text(encoding="utf-8"))
            self.assertIn("revert-seeded-benign-edit", p1.read_text(encoding="utf-8"))

        self.assertEqual(orig_path.read_bytes(), orig_before)

    def test_resume_rejects_different_wrapper_and_preserves_evidence(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            cli = root / "anneal"
            cli.write_text("stub")
            wrapper = root / "anneal-rustc-wrapper"
            wrapper.write_text("one")
            evidence = root / "results.jsonl"
            opts = ["--cohort", "wave", "--only", "rust-shlex", "--anneal", str(cli),
                    "--jsonl", str(evidence)]
            with (
                mock.patch.dict(os.environ, ANNEAL_TOOLCHAIN_MANIFEST=str(cli)),
                mock.patch.object(corpus_run, "run_single_scenario") as scenario,
                mock.patch.object(corpus_run, "render_summary_table", return_value=""),
                contextlib.redirect_stdout(io.StringIO()),
                contextlib.redirect_stderr(io.StringIO()) as errors,
            ):
                scenario.return_value = dict(
                    record_type="integration_trial", id="rust-shlex", ok=True, wall_ms=1
                )
                self.assertEqual(corpus_run.main(opts), 0)
                self.assertEqual(corpus_run.main([*opts, "--resume-jsonl"]), 0)
                scenario.assert_called_once()
                original = evidence.read_bytes()
                wrapper.write_text("two")
                self.assertEqual(corpus_run.main([*opts, "--resume-jsonl"]), 2)
                self.assertIn("wrapper_sha256", errors.getvalue())
                self.assertEqual(evidence.read_bytes(), original)

    def test_transient_scratch_growth_is_measured_before_cli_cleanup(self) -> None:
        catalog, pins, _ = corpus_run.load_cohort(REPO_ROOT, "wave")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            cli = root / "anneal"
            cli.write_text(
                f"#!{sys.executable}\n"
                "import os, pathlib, time\n"
                "large = pathlib.Path(os.environ['TMPDIR']) / 'large'\n"
                "large.write_bytes(b'x' * (2 * 1024**2))\n"
                "time.sleep(5)\n"
                "large.unlink()\n"
            )
            cli.chmod(0o755)
            result = corpus_run.run_single_scenario(
                catalog["integrations"][0], pins, cli, REPO_ROOT, root / "scratch",
                timeout_s=10, max_scratch_mib=1,
            )
            self.assertFalse(result["ok"])
            self.assertIn("exceeded budget", result["error"])
            self.assertGreaterEqual(result["scratch_mib"], 2)
            self.assertEqual(list((root / "scratch").iterdir()), [])

    def test_scratch_budget_gate_flags_oversized_run(self) -> None:
        wave_cat, pins, _ = corpus_run.load_cohort(REPO_ROOT, "wave")
        entry = wave_cat["integrations"][0]
        rec = corpus_run.summarize_scenario_report(
            entry=entry,
            pins=pins,
            report={"ok": True, "steps": []},
            exit_code=0,
            outer_wall_ms=10,
            repo_root=REPO_ROOT,
            scratch_mib=2048.0,
            max_scratch_mib=1536,
        )
        self.assertFalse(rec["ok"])
        self.assertIn("exceeded budget", rec.get("error", ""))

    def test_saved_wave_corpus_jsonl_matches_fixtures_and_invariants(self) -> None:
        if not WAVE_RESULTS_JSONL.is_file():
            self.fail(f"Missing saved wave corpus evidence at {WAVE_RESULTS_JSONL}")
        raw_text = WAVE_RESULTS_JSONL.read_text(encoding="utf-8")
        self.assertNotIn("/Users/", raw_text)

        lines = [json.loads(line) for line in raw_text.splitlines() if line.strip()]
        self.assertEqual(len(lines), 23)  # 1 metadata + 22 wave trials
        meta, *trials = lines
        self.assertEqual(meta["record_type"], "corpus_metadata")
        self.assertEqual(meta["version"], 1)
        self.assertEqual(meta["cohort"], "wave")
        self.assertEqual(meta["integration_count"], 22)
        self.assertIn("edit_seed", meta)

        catalog, _ = corpus_run.validate_catalog(
            REPO_ROOT, WAVE_CATALOG_PATH, WAVE_SOURCES_BUILD
        )
        expected_hashes = corpus_run.collect_fixture_hashes(
            REPO_ROOT, WAVE_CATALOG_PATH, WAVE_SOURCES_BUILD, catalog
        )
        self.assertEqual(meta["fixtures_sha256"], expected_hashes)

        expected_ids = [e["id"] for e in catalog["integrations"]]
        observed_ids = [t["id"] for t in trials]
        self.assertEqual(observed_ids, expected_ids)

        for trial in trials:
            tid = trial["id"]
            self.assertEqual(trial["record_type"], "integration_trial", tid)
            self.assertEqual(trial["cohort"], "wave", tid)
            self.assertTrue(trial["ok"], f"{tid} did not pass")
            self.assertEqual(trial["exit_code"], 0, tid)
            self.assertLessEqual(trial.get("scratch_mib", 0.0), 1536.0, tid)

            base = trial["baseline"]
            self.assertIsNotNone(base, tid)
            self.assertTrue(base["ok"], tid)
            self.assertTrue(base["complete"], tid)
            self.assertEqual(base["native_checks_count"], 0, tid)
            self.assertGreater(base["cases_total"], 0, tid)
            self.assertEqual(base["cases_failed"], 0, tid)

            seeded = trial.get("seeded_benign")
            self.assertIsNotNone(seeded, tid)
            self.assertTrue(seeded["ok"], tid)
            self.assertTrue(seeded["complete"], tid)
            self.assertEqual(seeded["mode"], "affected", tid)
            self.assertGreater(seeded["cases_total"], 0, tid)
            self.assertEqual(seeded["cases_failed"], 0, tid)

            fault = trial["fault"]
            self.assertIsNotNone(fault, tid)
            self.assertFalse(fault["ok"], tid)
            self.assertTrue(fault["complete"], tid)
            self.assertEqual(fault["mode"], "affected", tid)
            self.assertEqual(fault["native_checks_count"], 0, tid)
            self.assertGreater(fault["cases_failed"], 0, tid)
            self.assertTrue(fault["failed_actions"], tid)

            parity = trial["parity"]
            self.assertIsNotNone(parity, tid)
            self.assertTrue(parity["parity_ok"], tid)
            self.assertTrue(parity["warm"]["ok"], tid)
            self.assertTrue(parity["clean"]["ok"], tid)
            self.assertGreater(parity["warm"]["local_hits"], 0, tid)
            self.assertLessEqual(
                parity["warm"]["executed"], parity["clean"]["executed"], tid
            )
            self.assertEqual(
                parity["warm"]["cases_total"], parity["clean"]["cases_total"], tid
            )


if __name__ == "__main__":
    unittest.main()
