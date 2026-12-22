#!/usr/bin/env python3
"""Offline tests for the survey tier and the unified corpus inventory.

No network and no real Anneal binary: discovery runs against a fake CLI that
records every argv, so the tests also prove which commands the harness issues.
"""

from __future__ import annotations

import contextlib
import dataclasses
import io
import json
import shutil
import sys
import tarfile
import tempfile
import textwrap
import unittest
from pathlib import Path

CORPUS_DIR = Path(__file__).resolve().parent
REPO_ROOT = CORPUS_DIR.parents[1]
if str(CORPUS_DIR) not in sys.path:
    sys.path.insert(0, str(CORPUS_DIR))

import corpus  # noqa: E402
import run as corpus_run  # noqa: E402
import survey  # noqa: E402


def _manifest_copy(td: Path, mutate=None) -> Path:
    data = json.loads(survey.MANIFEST.read_text(encoding="utf-8"))
    if mutate:
        mutate(data)
    path = td / "corpus.json"
    path.write_text(json.dumps(data), encoding="utf-8")
    return path


class SurveyFixtureTests(unittest.TestCase):
    def test_discovery_records_cover_every_pin(self) -> None:
        repos, manifest_sha = survey.load_manifest()
        pending = {r.id: r for r in repos}
        for name in ("next-corpus.jsonl", "next-corpus-linux.jsonl"):
            path = REPO_ROOT / "docs" / "benchmarks" / name
            meta, *records = map(json.loads, path.read_text(encoding="utf-8").splitlines())
            self.assertEqual(meta["manifest_sha256"], manifest_sha)
            self.assertEqual(meta["build_sha256"], corpus_run.sha256_file(survey.SURVEY_BUILD))
            self.assertCountEqual(meta["selected"], pending.keys())
            self.assertCountEqual((r["id"] for r in records), pending.keys())
            for row in records:
                repo = pending[row["id"]]
                self.assertEqual(row["rev"], repo.commit)
                self.assertEqual(row["sha256"], repo.archive_sha256)
                if row["ok"]:
                    self.assertTrue(row["checkout_unchanged"])
                    self.assertTrue(row["fidelity"]["bytes_match"])
                    self.assertEqual(row["materialize"]["rc"], 0)
                    for check in ("describe", "init-dry-run", "audit"):
                        self.assertTrue(row["discovery"][check]["ok"])
                    del pending[repo.id]
        self.assertFalse(pending)

    def test_checked_in_fixtures_are_exact_regenerations(self) -> None:
        summary = survey.validate()
        self.assertEqual(summary["repositories"], 79)
        self.assertEqual(sum(summary["categories"].values()), 79)
        for path, text in survey.expected_files().items():
            self.assertEqual(path.read_text(encoding="utf-8"), text, path)

    def test_generation_is_deterministic_and_order_independent(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            td = Path(td)
            shuffled = _manifest_copy(td, lambda d: d["repos"].reverse())
            a = survey.expected_files(manifest=survey.MANIFEST, survey_dir=td / "a")
            b = survey.expected_files(manifest=shuffled, survey_dir=td / "a")
            self.assertEqual(a.keys(), b.keys())

            # Reordering the manifest changes only the lines carrying its digest.
            def body(text: str) -> list[str]:
                return [ln for ln in text.splitlines()
                        if "Source manifest" not in ln and "source_manifest_sha256" not in ln]

            for path in a:
                self.assertEqual(body(a[path]), body(b[path]), path)
            # Both files that record provenance do notice the different manifest bytes.
            self.assertNotEqual(a[td / "a" / "catalog.toml"], b[td / "a" / "catalog.toml"])
            self.assertNotEqual(a[td / "a" / "sources" / "BUILD.anneal"], b[td / "a" / "sources" / "BUILD.anneal"])
            written = survey.generate(survey_dir=td / "c")
            self.assertEqual(len(written), 3)
            self.assertEqual(survey.generate(survey_dir=td / "c"), [])

    def test_pins_match_manifest_and_use_reserved_prefix(self) -> None:
        repos, _ = survey.load_manifest()
        pins = corpus_run.parse_source_pins(survey.SURVEY_BUILD)
        self.assertEqual(len(pins), 79)
        for r in repos:
            pin = pins[r.target_name]
            self.assertTrue(pin.name.startswith("survey_"))
            self.assertEqual((pin.repo, pin.rev, pin.sha256), (r.repo, r.commit, r.archive_sha256))
        reviewed = {p.name for _, p in survey.executable_pins()}
        self.assertFalse(reviewed & set(pins))

    def test_overlaps_are_the_two_distinct_revisions(self) -> None:
        repos, _ = survey.load_manifest()
        overlaps = survey.compute_overlaps(repos, survey.executable_pins())
        self.assertEqual(sorted(overlaps), ["jinja", "ripgrep"])
        for rows in overlaps.values():
            self.assertEqual([r["relation"] for r in rows], ["distinct_revision"])
            self.assertEqual(rows[0]["tier"], "core")
        # Existing reviewed pins are untouched by the survey.
        core = corpus_run.parse_source_pins(corpus_run.DEFAULT_SOURCES_BUILD)
        self.assertEqual(core["ripgrep_14_1_1"].rev, "4649aa9700619f94cf9c66876e9549d83420e16c")
        self.assertEqual(core["jinja_3_1_6"].rev, "15206881c006c79667fe5154fe80c01c65410679")

    def test_same_commit_with_a_different_digest_is_rejected(self) -> None:
        repos, _ = survey.load_manifest()
        rg = next(r for r in repos if r.id == "ripgrep")
        fake = corpus_run.SourcePin("rg", rg.repo, rg.commit, "0" * 64)
        with self.assertRaisesRegex(survey.SurveyError, "different archive digest"):
            survey.compute_overlaps([rg], [("core", fake)])

    def test_manifest_rejections(self) -> None:
        cases = {
            "full 40-hex": lambda d: d["repos"][0].update(commit="abc123"),
            "64-hex": lambda d: d["repos"][0].update(archive_sha256="f" * 63),
            "url is not": lambda d: d["repos"][0].update(url="https://example.com/x.tar.gz"),
            "duplicate id": lambda d: d["repos"][1].update(id=d["repos"][0]["id"]),
            "unknown category": lambda d: d["repos"][0].update(category="go"),
            "count": lambda d: d.update(count=78),
            "pinned bound": lambda d: d["repos"][0].update(member_count=30_000),
        }
        for message, mutate in cases.items():
            with self.subTest(message), tempfile.TemporaryDirectory() as td:
                path = _manifest_copy(Path(td), mutate)
                with self.assertRaisesRegex(survey.SurveyError, message):
                    survey.load_manifest(path)

    def test_validate_detects_tampered_or_stale_fixtures(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            copy = Path(td) / "survey"
            shutil.copytree(survey.SURVEY_DIR, copy, ignore=shutil.ignore_patterns(".anneal"))
            survey.validate(survey_dir=copy)
            build = copy / "sources" / "BUILD.anneal"
            text = build.read_text(encoding="utf-8")
            build.write_text(text.replace("3e85c6c148fdce38a99ceeb9d2780dc7b03b4a4f", "4649aa9700619f94cf9c66876e9549d83420e16c"), encoding="utf-8")
            with self.assertRaisesRegex(survey.SurveyError, "stale survey fixtures"):
                survey.validate(survey_dir=copy)
            build.write_text(text, encoding="utf-8")
            (copy / "catalog.toml").unlink()
            with self.assertRaisesRegex(survey.SurveyError, "stale"):
                survey.validate(survey_dir=copy)


class SelectionTests(unittest.TestCase):
    def setUp(self) -> None:
        self.repos, _ = survey.load_manifest()
        self.overlaps = survey.compute_overlaps(self.repos, survey.executable_pins())

    def test_smoke_is_smallest_per_category_plus_overlaps(self) -> None:
        smoke = survey.select(self.repos, self.overlaps, selection="smoke")
        ids = [r.id for r in smoke]
        self.assertEqual(ids, sorted(ids))
        self.assertTrue({"ripgrep", "jinja"} <= set(ids))
        self.assertEqual({r.category for r in smoke}, set(survey.CATEGORIES))
        self.assertEqual(ids, [r.id for r in survey.select(self.repos, self.overlaps, selection="smoke")])
        self.assertLess(sum(r.archive_bytes for r in smoke), 4 * 1024 * 1024)

    def test_shards_partition_the_selection(self) -> None:
        for n in (1, 3, 4, 7):
            seen = []
            for k in range(1, n + 1):
                seen += [r.id for r in survey.select(self.repos, self.overlaps, shard=(k, n))]
            self.assertEqual(sorted(seen), sorted(r.id for r in self.repos))
            self.assertEqual(len(seen), len(set(seen)))

    def test_sample_is_seeded_and_stable(self) -> None:
        a = survey.select(self.repos, self.overlaps, sample=5, seed=1)
        self.assertEqual(a, survey.select(self.repos, self.overlaps, sample=5, seed=1))
        self.assertEqual(len(a), 5)
        self.assertNotEqual(a, survey.select(self.repos, self.overlaps, sample=5, seed=2))

    def test_filters_and_errors(self) -> None:
        rust = survey.select(self.repos, self.overlaps, categories=["rust"])
        self.assertEqual(len(rust), 18)
        self.assertEqual([r.id for r in survey.select(self.repos, self.overlaps, only=["fd"])], ["fd"])
        with self.assertRaises(survey.SurveyError):
            survey.select(self.repos, self.overlaps, only=["not-a-repo"])
        with self.assertRaises(survey.SurveyError):
            survey.select(self.repos, self.overlaps, categories=["go"])
        for bad in ("0/2", "3/2", "x", "1/0"):
            with self.assertRaises(Exception):
                survey.parse_shard(bad)


FAKE_ANNEAL = textwrap.dedent(
    """\
    #!{python}
    import json, os, pathlib, shutil, sys, time
    log = pathlib.Path({log!r})
    with log.open("a") as fh:
        fh.write(json.dumps(sys.argv[1:]) + "\\n")
    assert sys.argv[1] == "--workspace-root"
    ws, cmd = pathlib.Path(sys.argv[2]), sys.argv[3:]
    mode = {mode!r}
    if cmd[0] == "materialize":
        out = ws / "checkout"
        (out / "src").mkdir(parents=True)
        (out / "src" / "lib.rs").write_text("pub fn f() {{}}\\n")
        (out / "Cargo.toml").write_text("[package]\\nname = 'x'\\n")
        obj = pathlib.Path(os.environ["ANNEAL_STORE_DIR"]) / "objects" / {shard!r} / {key!r}
        obj.parent.mkdir(parents=True)
        shutil.copyfile({archive!r}, obj)
        if mode == "same-size":
            (out / "src" / "lib.rs").write_text("pub fn g() {{}}\\n")
        if mode == "exec":
            (out / "src" / "lib.rs").chmod(0o755)
        if mode != "lost-link":
            (out / "alias").symlink_to("Cargo.toml" if mode == "wrong-link" else "src/lib.rs")
        if mode == "huge":
            (ws.parent / "tmp" / "blob").write_bytes(b"x" * (3 * 1024 * 1024))
            time.sleep(3)
        print("      ok  github_repository fetch //:survey_fd")
        sys.exit(0)
    if mode == "mutate" and cmd[0] == "describe":
        (ws / "src" / "lib.rs").write_text("changed\\n")
    if mode == "state":
        (ws / ".anneal").mkdir(exist_ok=True)
        (ws / ".anneal" / "lock").write_text("1")
    print(json.dumps({{"ok": True, "native": [{{"tests": [1], "notes": []}}], "files": [{{"kind": "build"}}],
                      "summary": {{"configured": False}}, "facts": [{{"code": "unmodeled_cargo_workspace"}}]}}))
    """
)


class DiscoveryHarnessTests(unittest.TestCase):
    def setUp(self) -> None:
        repos, _ = survey.load_manifest()
        self.repo = next(r for r in repos if r.id == "fd")
        self.build_text = survey.SURVEY_BUILD.read_text(encoding="utf-8")
        self._td = tempfile.TemporaryDirectory()
        self.td = Path(self._td.name)
        self.archive = self.td / "source.tar.gz"
        with tarfile.open(self.archive, "w:gz") as tar:
            for name, content in [("src/lib.rs", b"pub fn f() {}\n"), ("Cargo.toml", b"[package]\nname = 'x'\n")]:
                entry = tarfile.TarInfo("source/" + name)
                entry.size = len(content)
                tar.addfile(entry, io.BytesIO(content))
            link = tarfile.TarInfo("source/alias")
            link.type = tarfile.SYMTYPE
            link.linkname = "src/lib.rs"
            tar.addfile(link)
        self.repo = dataclasses.replace(self.repo, archive_sha256=corpus_run.sha256_file(self.archive))

    def tearDown(self) -> None:
        self._td.cleanup()

    def fake(self, mode: str = "ok") -> tuple[Path, Path]:
        log = self.td / f"argv-{mode}.jsonl"
        cli = self.td / f"anneal-{mode}"
        digest = self.repo.archive_sha256
        cli.write_text(FAKE_ANNEAL.format(python=sys.executable, log=str(log), mode=mode,
                                         archive=str(self.archive), shard=digest[:2], key=digest[2:]))
        cli.chmod(0o755)
        return cli, log

    def discover(self, mode: str, budget: int = 50):
        cli, log = self.fake(mode)
        scratch = self.td / "scratch"
        rec = survey.discover_one(
            self.repo, anneal=cli, build_text=self.build_text, scratch_root=scratch,
            budget_mib=budget, timeout_s=30,
        )
        argv = [json.loads(l) for l in log.read_text().splitlines()] if log.exists() else []
        return rec, argv, scratch

    def test_only_materialize_and_static_discovery_run_and_scratch_is_removed(self) -> None:
        rec, argv, scratch = self.discover("ok")
        self.assertTrue(rec["ok"], rec)
        self.assertTrue(rec["checkout_unchanged"])
        self.assertEqual(rec["checkout"]["files"], 2)
        self.assertEqual(sorted(rec["discovery"]), sorted(survey.DISCOVERY_COMMANDS))
        issued = [tuple(a[2:]) for a in argv]
        self.assertEqual(issued[0], survey.MATERIALIZE_ARGV)
        self.assertEqual(sorted(issued[1:]), sorted(survey.DISCOVERY_COMMANDS.values()))
        for a in argv:
            self.assertNotIn(a[2], {"verify", "test", "build", "run", "setup", "check", "scenario", "dev"})
        self.assertTrue(argv[1][1].endswith("/ws/checkout"))
        self.assertEqual(list(scratch.iterdir()), [])

    def test_discovery_state_dir_does_not_count_as_a_change(self) -> None:
        rec, _, _ = self.discover("state")
        self.assertTrue(rec["ok"], rec)

    def test_discovery_requires_exact_archive_fidelity(self) -> None:
        for mode in ("same-size", "exec", "wrong-link", "lost-link"):
            with self.subTest(mode=mode):
                rec, argv, scratch = self.discover(mode)
                self.assertFalse(rec["ok"])
                self.assertEqual(rec["fidelity"]["mismatches"], 1)
                self.assertEqual(len(argv), 1)
                self.assertEqual(list(scratch.iterdir()), [])

    def test_archive_must_match_compressed_pin(self) -> None:
        self.archive.write_bytes(b"changed")
        rec, argv, _ = self.discover("ok")
        self.assertIn("archive digest mismatch", rec["error"])
        self.assertEqual(len(argv), 1)

    def test_discovery_that_edits_the_checkout_fails(self) -> None:
        rec, _, scratch = self.discover("mutate")
        self.assertFalse(rec["ok"])
        self.assertFalse(rec["checkout_unchanged"])
        self.assertIn("modified", rec["error"])
        self.assertEqual(list(scratch.iterdir()), [])

    def test_scratch_budget_stops_materialize_and_cleans_up(self) -> None:
        rec, argv, scratch = self.discover("huge", budget=1)
        self.assertFalse(rec["ok"])
        self.assertIn("exceeded 1 MiB", rec["error"])
        self.assertGreaterEqual(rec["scratch_peak_mib"], 1)
        self.assertEqual(len(argv), 1)
        self.assertEqual(list(scratch.iterdir()), [])

    def test_wrapper_copies_the_exact_pin_and_never_runs_the_consumer(self) -> None:
        block = survey.pin_block(self.build_text, self.repo.target_name)
        self.assertIn(block, self.build_text)
        self.assertIn(self.repo.commit, block)
        wrapper = survey.wrapper_build(block, self.repo.target_name)
        self.assertIn(block, wrapper)
        self.assertIn('deps = {"//:survey_fd": "checkout"}', wrapper)
        self.assertIn("exit 1", wrapper)
        with self.assertRaises(survey.SurveyError):
            survey.pin_block(self.build_text, "survey_missing")

    def test_argv_allowlist_refuses_execution(self) -> None:
        for args in (("verify",), ("test", "//:x"), ("setup", "--install"), ("init", "--json"),
                     ("build", "//:survey_fd"), ("describe",)):
            with self.assertRaises(survey.SurveyError):
                survey.anneal_argv(Path("anneal"), Path("ws"), args)
        self.assertEqual(
            survey.anneal_argv(Path("anneal"), Path("ws"), ("audit", "--json"))[1:],
            ["--workspace-root", "ws", "audit", "--json"],
        )

    def test_report_summarizes_records(self) -> None:
        rec, _, _ = self.discover("ok")
        bad = dict(rec, id="other", ok=False, error="materialize failed (rc=1): boom\nmore",
                   fidelity={"bytes_match": False, "manifest_symlinks": 2, "checkout_symlinks": 0})
        lines = [json.dumps({"record_type": "survey_metadata", "max_scratch_mib": 450}),
                 json.dumps(rec), json.dumps(bad)]
        text = survey.render_report(lines)
        self.assertIn("| **all** | 2 | 1 | 0 | 1/1 |", text)
        self.assertIn("| `unmodeled_cargo_workspace` | 2 |", text)
        self.assertIn("| `other` | materialize failed (rc=1): boom |", text)
        with self.assertRaises(survey.SurveyError):
            survey.render_report([lines[0]])

    def test_child_env_strips_host_toolchains_and_git_config(self) -> None:
        import os
        from unittest import mock
        with mock.patch.dict(os.environ, {"ANNEAL_HOST_TOOLCHAINS": "1", "ANNEAL_REMOTE_CACHE": "x",
                                          "GIT_DIR": "/elsewhere", "ANNEAL_TOOLCHAIN_MANIFEST": "/m.json"}):
            env = survey.child_env(Path("/s/store"), Path("/s"), Path("/s/tmp"))
        self.assertNotIn("ANNEAL_HOST_TOOLCHAINS", env)
        self.assertNotIn("ANNEAL_REMOTE_CACHE", env)
        self.assertNotIn("GIT_DIR", env)
        self.assertEqual(env["ANNEAL_TOOLCHAIN_MANIFEST"], "/m.json")
        self.assertEqual(env["GIT_CEILING_DIRECTORIES"], "/s")
        self.assertEqual(env["GIT_CONFIG_GLOBAL"], "/dev/null")


class UnifiedInventoryTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.profiles = corpus.load_profiles()
        cls.inv = corpus.load_inventory()

    def test_tiers_and_snapshot_are_current(self) -> None:
        counts = corpus.validate_inventory(self.inv, self.profiles)
        self.assertEqual(counts, {"core": 10, "wave": 22, "survey": 79, "examples": 9})
        self.assertEqual(
            corpus.INVENTORY_SNAPSHOT.read_text(encoding="utf-8"), corpus.snapshot(self.inv, counts)
        )
        self.assertNotIn(str(REPO_ROOT), corpus.INVENTORY_SNAPSHOT.read_text(encoding="utf-8"))

    def test_examples_tier_mirrors_contract_checks(self) -> None:
        cases = corpus.contract_cases()
        self.assertEqual(len(cases), 9)
        examples = [e for e in self.inv["entries"] if e["tier"] == "examples"]
        self.assertEqual(sorted(e["id"] for e in examples), sorted(cases))
        for e in examples:
            self.assertTrue((REPO_ROOT / e["path"]).is_dir())
            self.assertEqual(e["expected"], cases[e["id"]][1])

    def test_cross_tier_overlaps(self) -> None:
        groups = {g["repo"]: g for g in self.inv["overlaps"]}
        self.assertEqual(groups["burntsushi/ripgrep"]["relation"], "distinct_revisions")
        self.assertEqual(groups["pallets/jinja"]["relation"], "distinct_revisions")
        self.assertEqual(groups["pyo3/maturin"]["relation"], "distinct_revisions")
        self.assertEqual(groups["fastapi/full-stack-fastapi-template"]["relation"], "shared_revision")
        self.assertEqual(len(groups), 4)

    def test_inconsistent_digest_across_tiers_is_rejected(self) -> None:
        pin = {"target": "//:a", "repo": "o/r", "rev": "a" * 40, "sha256": "1" * 64, "build": "x"}
        entries = [
            {"tier": "core", "id": "a", "pins": [pin]},
            {"tier": "examples", "id": "b", "pins": [dict(pin, sha256="2" * 64)]},
        ]
        with self.assertRaisesRegex(corpus.CorpusError, "different archive digests"):
            corpus.overlaps(entries)

    def test_tier_size_drift_is_rejected(self) -> None:
        profiles = json.loads(json.dumps(self.profiles))
        profiles["tiers"]["expected"]["survey"] = 80
        with self.assertRaisesRegex(corpus.CorpusError, "tier sizes"):
            corpus.validate_inventory(self.inv, profiles)

    def test_selector_is_deterministic_and_shards_partition(self) -> None:
        entries = self.inv["entries"]
        everything = corpus.select_entries(entries)
        self.assertEqual(len(everything), 120)
        keys = lambda items: [(e["tier"], e["id"]) for e in items]  # noqa: E731
        shards = [keys(corpus.select_entries(entries, shard=(k, 5))) for k in range(1, 6)]
        self.assertEqual(sorted(sum(shards, [])), sorted(keys(everything)))
        both = corpus.select_entries(entries, only=["ripgrep"])
        self.assertEqual(keys(both), [("core", "ripgrep"), ("survey", "ripgrep")])
        self.assertEqual(keys(corpus.select_entries(entries, only=["survey:ripgrep"])), [("survey", "ripgrep")])
        self.assertEqual(len(corpus.select_entries(entries, tiers=["survey"], tags=["rust"])), 18)
        self.assertEqual(len(corpus.select_entries(entries, tiers=["survey"], survey_selection="smoke")), 9)
        with self.assertRaises(corpus.CorpusError):
            corpus.select_entries(entries, only=["nope"])
        with self.assertRaises(corpus.CorpusError):
            corpus.select_entries(entries, tiers=["bogus"])

    def test_profiles_resolve_to_expected_plans(self) -> None:
        kw = dict(anneal=Path("/bin/anneal"), shard=None, scratch=Path("/s"), out_dir=Path("/o"))
        ci = {r["step"]: r for r in corpus.plan_profile("ci", self.profiles, self.inv, **kw)}
        self.assertNotIn("scenarios", ci)
        self.assertEqual(len(ci["survey"]["ids"]), 9)
        self.assertEqual(ci["survey"]["max_scratch_mib"], 450)
        self.assertEqual(len(ci["examples"]["ids"]), 9)
        sched = {r["step"]: r for r in corpus.plan_profile("scheduled", self.profiles, self.inv, **kw)}
        self.assertEqual(len(sched["survey"]["ids"]), 79)
        self.assertEqual(len(sched["scenarios"]["ids"]), 32)
        self.assertTrue(sched["scenarios"]["executes_reviewed_code"])
        offline = corpus.plan_profile("offline", self.profiles, self.inv, **dict(kw, anneal=None))
        self.assertEqual([r["step"] for r in offline], ["validate", "unit"])
        with self.assertRaisesRegex(corpus.CorpusError, "needs --anneal"):
            corpus.plan_profile("ci", self.profiles, self.inv, **dict(kw, anneal=None))
        sharded = [
            corpus.plan_profile("scheduled", self.profiles, self.inv, **dict(kw, shard=(k, 3)))
            for k in (1, 2, 3)
        ]
        survey_ids = sum((next(r for r in p if r["step"] == "survey")["ids"] for p in sharded), [])
        self.assertEqual(sorted(survey_ids), sorted(sched["survey"]["ids"]))

    def test_reviewed_execution_needs_explicit_opt_in(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            with self.assertRaisesRegex(corpus.CorpusError, "allow-reviewed-execution"):
                corpus.run_profile(
                    "scheduled", anneal=Path("/bin/sh"), shard=None, scratch=Path(td) / "s",
                    out_dir=Path(td) / "o", dry_run=False, allow_reviewed_execution=False,
                )
            self.assertFalse((Path(td) / "o").exists())
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                self.assertEqual(corpus.main(["run", "--profile", "scheduled", "--anneal", "/bin/sh", "--dry-run"]), 0)
            self.assertIn('"scenarios"', out.getvalue())

    def test_invalid_profiles_are_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            bad = Path(td) / "profiles.toml"
            text = corpus.PROFILES.read_text(encoding="utf-8")
            bad.write_text(text.replace('steps = ["validate", "unit"]', 'steps = ["validate", "deploy"]'))
            with self.assertRaisesRegex(corpus.CorpusError, "invalid steps"):
                corpus.load_profiles(bad)
            bad.write_text(text.replace('survey_selection = "smoke"', 'survey_selection = "most"'))
            with self.assertRaisesRegex(corpus.CorpusError, "survey_selection"):
                corpus.load_profiles(bad)

    def test_cli_smoke(self) -> None:
        for argv in (["validate"], ["inventory", "--check"], ["profiles"], ["list", "--tier", "examples"]):
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                self.assertEqual(corpus.main(argv), 0, argv)
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertEqual(survey.main(["check"]), 0)
            self.assertEqual(survey.main(["list", "--selection", "smoke"]), 0)
        self.assertIn("9 repositories", out.getvalue())


if __name__ == "__main__":
    unittest.main()
