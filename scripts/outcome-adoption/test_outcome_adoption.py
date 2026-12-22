#!/usr/bin/env python3
"""Offline unit tests for scripts/outcome-adoption/ and graduated survey fixtures.

Runs completely offline with no network access, no Anneal builds, and no upstream
code execution.
"""

from __future__ import annotations

import contextlib
import io
import json
import os
import re
import sys
import tempfile
import time
import unittest
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parents[1]
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import inventory as grad_inv  # noqa: E402
import parsers as grad_parsers  # noqa: E402
import run as grad_run  # noqa: E402
sys.path.insert(0, str(SCRIPT_DIR.parent / "outcomes"))
import acceptance  # noqa: E402

RESULTS_JSONL = REPO_ROOT / "docs" / "benchmarks" / "outcome-adoption.jsonl"
LEAK_RE = re.compile(r"/(?:Users|home|nix/store|tmp|var/folders)/")


class ParserAndIsolationTests(unittest.TestCase):
    def test_cargo_test_parser_sums_unit_integration_and_doc(self) -> None:
        sample = (
            "running 19 tests\n"
            "test a::b ... ok\n"
            "test c::d ... FAILED\n"
            "test result: FAILED. 18 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n"
            "   Doc-tests demo\n"
            "test result: ok. 22 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out\n"
        )
        res = grad_parsers.parse_cargo_test_output(sample)
        self.assertTrue(res.parsed)
        self.assertEqual(res.total, 43)
        self.assertEqual(res.passed, 40)
        self.assertEqual(res.failed, 1)
        self.assertEqual(res.skipped, 2)
        self.assertEqual(res.failed_cases, ["c::d"])

    def test_pytest_parser_handles_pass_fail_skip_xfail(self) -> None:
        sample = (
            "FAILED tests/test_core.py::test_alpha - AssertionError\n"
            "====== 1 failed, 223 passed, 2 skipped, 1 xfailed in 1.42s ======\n"
        )
        res = grad_parsers.parse_pytest_output(sample)
        self.assertTrue(res.parsed)
        self.assertEqual(res.total, 227)
        self.assertEqual(res.passed, 223)
        self.assertEqual(res.failed, 1)
        self.assertEqual(res.skipped, 3)
        self.assertEqual(res.failed_cases, ["tests/test_core.py::test_alpha"])

    def test_pytest_parser_handles_quiet_summary_without_equals(self) -> None:
        clean_sample = "......\n212 passed in 0.83s\n"
        r1 = grad_parsers.parse_pytest_output(clean_sample)
        self.assertTrue(r1.parsed)
        self.assertEqual(r1.total, 212)
        self.assertEqual(r1.passed, 212)
        self.assertEqual(r1.failed, 0)

        fail_sample = (
            "FAILED testing/test_tracer.py::test_simple - AssertionError\n"
            "1 failed, 211 passed in 0.39s\n"
        )
        r2 = grad_parsers.parse_pytest_output(fail_sample)
        self.assertTrue(r2.parsed)
        self.assertEqual(r2.total, 212)
        self.assertEqual(r2.passed, 211)
        self.assertEqual(r2.failed, 1)
        self.assertEqual(r2.failed_cases, ["testing/test_tracer.py::test_simple"])

    def test_node_test_parser_handles_tap_summary(self) -> None:
        sample = (
            "TAP version 13\n"
            "ok 1 - parses flags\n"
            "not ok 2 - rejects bad option\n"
            "1..2\n"
            "# tests 1430\n"
            "# pass 1428\n"
            "# fail 2\n"
            "# cancelled 0\n"
            "# skipped 0\n"
            "# todo 0\n"
        )
        res = grad_parsers.parse_node_test_output(sample)
        self.assertTrue(res.parsed)
        self.assertEqual(res.total, 1430)
        self.assertEqual(res.passed, 1428)
        self.assertEqual(res.failed, 2)
        self.assertEqual(res.failed_cases, ["rejects bad option"])

    def test_vitest_parser_handles_summary(self) -> None:
        sample = " Test Files  12 passed (12)\n      Tests  84 passed | 2 failed | 1 skipped (87)\n"
        res = grad_parsers.parse_vitest_output(sample)
        self.assertTrue(res.parsed)
        self.assertEqual(res.total, 87)
        self.assertEqual(res.passed, 84)
        self.assertEqual(res.failed, 2)
        self.assertEqual(res.skipped, 1)

    def test_sanitizer_removes_host_nix_tmp_and_repo_paths(self) -> None:
        home = str(Path.home())
        scratch = REPO_ROOT / "target" / "outcomes" / "adoption" / "work"
        payload = {
            "a": f"{REPO_ROOT}/scripts/outcome-adoption/run.py",
            "b": f"{scratch}/foo/bar",
            "c": f"{home}/.ssh/id_ed25519",
            "d": "/nix/store/ygxqin6ydzjfawywqpp5pal8wv6sf5bh-python3-3.13.13/bin/python3",
            "e": "/var/folders/xx/yy/T/tmp123",
            "f": "/Users/someone/secret",
        }
        cleaned = grad_parsers.sanitize_obj(payload, REPO_ROOT, scratch)
        serialized = json.dumps(cleaned)
        self.assertIsNone(LEAK_RE.search(serialized), serialized)
        self.assertNotIn(str(REPO_ROOT), serialized)
        self.assertIn("<repo>/scripts/outcome-adoption/run.py", serialized)
        self.assertIn("<scratch>/foo/bar", serialized)
        self.assertIn("<nix-store>/python3-3.13.13/bin/python3", serialized)

    def test_seatbelt_profile_restricts_network_writes_and_home(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            prof_no_loop = grad_parsers.build_seatbelt_profile([root], allow_loopback=False)
            self.assertIn("(deny network-outbound)", prof_no_loop)
            self.assertIn("(deny network-inbound)", prof_no_loop)
            self.assertIn("(deny file-write*)", prof_no_loop)
            self.assertIn(".ssh", prof_no_loop)

            prof_loop = grad_parsers.build_seatbelt_profile([root], allow_loopback=True)
            self.assertIn('(allow network-outbound (remote ip "localhost:*"))', prof_loop)

    def test_isolated_env_redirects_all_stores_and_strips_host_vars(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            env = grad_parsers.isolated_env(
                work,
                base_env={
                    "PATH": "/usr/bin",
                    "ANNEAL_TOOLCHAIN_MANIFEST": "/fake/manifest.json",
                    "AWS_SECRET_ACCESS_KEY": "should-not-leak",
                    "GITHUB_TOKEN": "should-not-leak",
                },
            )
            self.assertNotIn("AWS_SECRET_ACCESS_KEY", env)
            self.assertNotIn("GITHUB_TOKEN", env)
            self.assertEqual(env["HOME"], str(work.resolve() / "home"))
            self.assertEqual(env["ANNEAL_STORE_DIR"], str(work.resolve() / "anneal-store"))
            self.assertEqual(env["CARGO_HOME"], str(work.resolve() / "cargo-home"))
            self.assertEqual(env["UV_CACHE_DIR"], str(work.resolve() / "uv-cache"))
            self.assertEqual(env["PYTHONDONTWRITEBYTECODE"], "1")
            self.assertEqual(env["npm_config_cache"], str(work.resolve() / "npm-cache"))
            self.assertEqual(env["GIT_CONFIG_GLOBAL"], os.devnull)

    def test_run_bounded_kills_entire_process_group_and_cleans_scratch(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            watch = Path(td) / "scratch"
            watch.mkdir()
            pid_file = watch / "grandchild.pid"
            # Spawn a child that forks a grandchild writing continuously into `watch`.
            script = (
                "import os, pathlib, subprocess, sys, time\n"
                "watch = pathlib.Path(sys.argv[1])\n"
                "gc = subprocess.Popen([sys.executable, '-c', "
                "'import pathlib, sys, time; p = pathlib.Path(sys.argv[1]); "
                "i = 0\\nwhile True:\\n  (p / f\"f{i}.bin\").write_bytes(b\"x\" * 4096)\\n  i += 1\\n  time.sleep(0.02)', "
                "str(watch)])\n"
                "(watch / 'grandchild.pid').write_text(str(gc.pid))\n"
                "time.sleep(30)\n"
            )
            res = grad_run.run_bounded(
                [sys.executable, "-c", script, str(watch)],
                cwd=watch,
                env=dict(os.environ),
                timeout_s=5.0,
                watch=watch,
                budget_bytes=8192,
                interval_s=0.1,
            )
            self.assertTrue(res.over_budget)
            self.assertEqual(res.rc, 137)
            if pid_file.is_file():
                gc_pid = int(pid_file.read_text().strip())
                # Wait briefly for init/reaper on Linux or macOS zombie teardown.
                alive = True
                deadline = time.monotonic() + 2.0
                while time.monotonic() < deadline:
                    try:
                        os.kill(gc_pid, 0)
                    except (ProcessLookupError, PermissionError):
                        alive = False
                        break
                    # On Linux, an unreaped zombie still answers kill(0); treat state Z as exited.
                    stat_path = Path(f"/proc/{gc_pid}/stat")
                    if stat_path.is_file():
                        try:
                            stat_txt = stat_path.read_text(encoding="utf-8", errors="ignore")
                            after = stat_txt.rsplit(")", 1)[-1].split()
                            if after and after[0] in ("Z", "X"):
                                alive = False
                                break
                        except OSError:
                            alive = False
                            break
                    time.sleep(0.05)
                self.assertFalse(alive, f"grandchild pid {gc_pid} still alive after pgid kill")
            grad_run.force_rmtree(watch)
            self.assertFalse(watch.exists())

    def test_resolve_native_test_argv_preserves_venv_symlink(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            checkout = Path(td) / "checkout"
            venv_bin = checkout / ".venv" / "bin"
            venv_bin.mkdir(parents=True)
            real_py = Path(td) / "real-python"
            real_py.write_text("#!/bin/sh\n", encoding="utf-8")
            venv_py = venv_bin / "python"
            os.symlink(real_py, venv_py)

            argv = grad_run._resolve_native_test_argv(checkout, [".venv/bin/python", "-m", "pytest"])
            self.assertEqual(argv[0], str(checkout.resolve() / ".venv" / "bin" / "python"))
            self.assertNotEqual(argv[0], str(real_py.resolve()))
            self.assertEqual(argv[1:], ["-m", "pytest"])

    def test_compute_parity_and_skip_native_summary(self) -> None:
        anneal_ok = {
            "ok": True,
            "baseline": {"ok": True, "cases_total": 100, "cases_skipped": 1, "cases_failed": 0},
            "fault": {"ok": False, "cases_failed": 2},
            "parity": {"parity_ok": True, "warm": {"local_hits": 80}},
        }
        native_ok = {
            "ok": True,
            "clean": {"ok": True, "cases": {"total": 101, "skipped": 2, "failed": 0}},
            "fault": {"ok": False, "cases": {"total": 101, "skipped": 2, "failed": 1}},
            "recovery": {"ok": True, "cases": {"total": 101, "skipped": 2, "failed": 0}},
        }
        p_delta = grad_run.compute_parity(anneal_ok, native_ok, expected_case_delta=-1)
        self.assertTrue(p_delta["ok"])
        self.assertTrue(p_delta["clean_active_cases_match"])
        self.assertEqual(p_delta["anneal_active_cases"], 99)
        self.assertEqual(p_delta["native_active_cases"], 99)
        self.assertEqual(p_delta["skipped_case_delta"], -1)
        self.assertEqual(p_delta["case_delta"], -1)
        self.assertTrue(p_delta["clean_cases_match"])

        skipped_recovery = dict(
            native_ok, recovery={"ok": True, "cases": {"total": 101, "skipped": 3, "failed": 0}}
        )
        self.assertFalse(grad_run.compute_parity(anneal_ok, skipped_recovery, expected_case_delta=-1)["ok"])

        # Active-case difference MUST fail even if expected_case_delta matches total delta.
        anneal_missing_active = {
            "ok": True,
            "baseline": {"ok": True, "cases_total": 100, "cases_skipped": 2, "cases_failed": 0},
            "fault": {"ok": False, "cases_failed": 2},
            "parity": {"parity_ok": True, "warm": {"local_hits": 80}},
        }
        p_active_mismatch = grad_run.compute_parity(
            anneal_missing_active, native_ok, expected_case_delta=-1
        )
        self.assertFalse(p_active_mismatch["clean_active_cases_match"])
        self.assertFalse(p_active_mismatch["clean_cases_match"])
        self.assertFalse(p_active_mismatch["ok"])

        p_mismatch = grad_run.compute_parity(anneal_ok, native_ok, expected_case_delta=0)
        self.assertFalse(p_mismatch["ok"])
        self.assertFalse(p_mismatch["clean_cases_match"])

        p_skip = grad_run.compute_parity(anneal_ok, None)
        self.assertTrue(p_skip["native_skipped"])
        self.assertTrue(p_skip["ok"])
        self.assertEqual(p_skip["anneal_clean_cases"], 100)
        self.assertEqual(p_skip["anneal_active_cases"], 99)
        self.assertEqual(p_skip["anneal_fault_failed_cases"], 2)

    def test_select_entries_filters_and_shards(self) -> None:
        sample = [
            {"id": "a", "rules": ["cargo_workspace"], "native_parity": {"ecosystem": "rust"}},
            {"id": "b", "rules": ["python_workspace"], "native_parity": {"ecosystem": "python-uv"}},
            {"id": "c", "rules": ["npm_workspace"], "native_parity": {"ecosystem": "node-npm"}},
        ]
        self.assertEqual([e["id"] for e in grad_run.select_entries(sample, only="c,a")], ["a", "c"])
        self.assertEqual([e["id"] for e in grad_run.select_entries(sample, ecosystem="python-uv")], ["b"])
        self.assertEqual([e["id"] for e in grad_run.select_entries(sample, rule="npm_workspace")], ["c"])
        self.assertEqual([e["id"] for e in grad_run.select_entries(sample, shard=(1, 2))], ["a", "c"])
        self.assertEqual([e["id"] for e in grad_run.select_entries(sample, shard=(2, 2))], ["b"])
        with self.assertRaises(grad_inv.GraduateCatalogError):
            grad_run.select_entries(sample, only="does-not-exist")


class NegativeCatalogValidationTests(unittest.TestCase):
    def _make_minimal_fixture(
        self,
        root: Path,
        *,
        upstream: str = "org/demo",
        target_name: str = "survey_demo",
        test_cmd: str = '["cargo", "test", "--locked", "--offline"]',
        include_parity_step: bool = True,
        fault_replace: str = "return 1;",
    ) -> tuple[Path, Path]:
        survey_dir = root / "scripts" / "fixtures" / "corpus" / "survey" / "sources"
        survey_dir.mkdir(parents=True)
        sources = survey_dir / "BUILD.anneal"
        sources.write_text(
            f'github_repository(\n    name = "{target_name}",\n    repo = "{upstream}",\n'
            f'    rev = "{"a" * 40}",\n    sha256 = "{"b" * 64}",\n)\n',
            encoding="utf-8",
        )
        # Existing core + wave catalogs (with ripgrep to verify overlap guard).
        core_cat = root / "scripts" / "fixtures" / "corpus" / "catalog.toml"
        core_cat.write_text(
            'version = 1\n[[integrations]]\nid = "ripgrep"\nupstream = "BurntSushi/ripgrep"\n',
            encoding="utf-8",
        )
        wave_dir = root / "scripts" / "fixtures" / "corpus" / "wave"
        wave_dir.mkdir(parents=True)
        (wave_dir / "catalog.toml").write_text(
            'version = 1\n[[integrations]]\nid = "semver"\nupstream = "dtolnay/semver"\n',
            encoding="utf-8",
        )
        grad_dir = root / "scripts" / "fixtures" / "corpus" / "graduates"
        (grad_dir / "scenarios").mkdir(parents=True)
        scen = grad_dir / "scenarios" / "demo.toml"
        parity_block = (
            '\n[[steps]]\nname = "parity"\nkind = "compare_clean_vs_warm"\nmode = "full"\n'
            if include_parity_step
            else ""
        )
        scen.write_text(
            'version = 1\nname = "grad-demo"\ninitial_source = "pinned"\n'
            '[sources.pinned]\nworkspace = "scripts/fixtures/corpus/survey/sources"\n'
            f'target = "//:{target_name}"\n'
            '[[steps]]\nname = "base"\nkind = "verify"\nmode = "full"\n[steps.expect]\nok = true\n'
            '[[steps]]\nname = "fault"\nkind = "edit"\npath = "src/lib.rs"\n'
            f'replace = "{fault_replace}"\nwith = "return 2;"\nexpected_matches = 1\n'
            '[[steps]]\nname = "fault-v"\nkind = "verify"\nmode = "affected"\n[steps.expect]\nok = false\n'
            '[[steps]]\nname = "rev"\nkind = "revert"\n'
            + parity_block,
            encoding="utf-8",
        )
        cat = grad_dir / "catalog.toml"
        cat.write_text(
            'version = 1\ncohort = "graduates"\n[[integrations]]\nid = "demo"\norigin = "new"\n'
            f'graduated_from = "survey"\nupstream = "{upstream}"\nref = "main"\n'
            f'source_targets = ["//:{target_name}"]\n'
            'scenario = "scripts/fixtures/corpus/graduates/scenarios/demo.toml"\n'
            'languages = ["rust"]\nrules = ["cargo_workspace"]\ncapabilities = ["real_tests"]\n'
            'patches = []\n'
            '[integrations.native_parity]\necosystem = "rust"\nparser = "cargo"\n'
            f'setup_commands = []\ntest_command = {test_cmd}\n'
            '[integrations.native_parity.fault_edit]\npath = "src/lib.rs"\n'
            'replace = "return 1;"\nwith = "return 2;"\n'
            '[[integrations.ci_gaps]]\ncategory = "ci_parity"\nci_command = "cargo clippy"\n'
            'reason = "Lint job not enabled in baseline target"\n',
            encoding="utf-8",
        )
        return cat, sources

    def test_rejects_shell_wrapper_in_native_command(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            cat, src = self._make_minimal_fixture(root, test_cmd='["sh", "-c", "cargo test"]')
            with self.assertRaisesRegex(grad_inv.GraduateCatalogError, "shell wrapper"):
                grad_inv.validate_graduates(root, cat, src)

    def test_rejects_overlap_with_existing_32(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            cat, src = self._make_minimal_fixture(root, upstream="BurntSushi/ripgrep")
            with self.assertRaisesRegex(grad_inv.GraduateCatalogError, "overlaps existing 32"):
                grad_inv.validate_graduates(root, cat, src)

    def test_rejects_missing_clean_vs_warm_step(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            cat, src = self._make_minimal_fixture(root, include_parity_step=False)
            with self.assertRaisesRegex(grad_inv.GraduateCatalogError, "compare_clean_vs_warm"):
                grad_inv.validate_graduates(root, cat, src)

    def test_rejects_mismatched_fault_edit(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            cat, src = self._make_minimal_fixture(root, fault_replace="return 999;")
            with self.assertRaisesRegex(grad_inv.GraduateCatalogError, "fault_edit must match"):
                grad_inv.validate_graduates(root, cat, src)


class CheckedInGraduatesTests(unittest.TestCase):
    def test_scheduled_acceptance_matches_both_platforms(self) -> None:
        inventory = json.loads(grad_inv.INVENTORY_PATH.read_text())
        fixtures = acceptance.graduate_fixtures(inventory)
        counts = {}
        for mode, path in (
            ("parity", RESULTS_JSONL),
            ("managed", RESULTS_JSONL.with_name("outcomes-graduates-linux.jsonl")),
        ):
            header, rows = acceptance.read_rows(path)
            self.assertEqual(header["fixtures_sha256"], fixtures)
            self.assertIs(header["skip_native"], mode == "managed")
            acceptance.check_graduates(rows, inventory["entries"], mode)
            counts[mode] = {
                row["id"]: row["anneal"]["baseline"]["cases_total"]
                - row["anneal"]["baseline"]["cases_skipped"] for row in rows
            }
        self.assertEqual(counts["managed"], counts["parity"])
        self.assertEqual(sum(counts["managed"].values()), 4994)

    def test_checked_in_catalog_diversity_and_pins(self) -> None:
        catalog, pins = grad_inv.validate_graduates()
        entries = catalog["integrations"]
        self.assertGreaterEqual(len(entries), 6)
        ecosystems = {e["native_parity"]["ecosystem"] for e in entries}
        self.assertGreaterEqual(len(ecosystems), 3, f"expected >=3 ecosystems, got {ecosystems}")
        rules = {r for e in entries for r in e["rules"]}
        self.assertTrue({"cargo_workspace", "python_workspace", "npm_workspace"} <= rules)
        for e in entries:
            tname = e["source_targets"][0][3:]
            self.assertIn(tname, pins)

    def test_cli_offline_commands_and_inventory_freshness(self) -> None:
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            self.assertEqual(grad_run.main(["validate", "--check-inventory"]), 0)
            self.assertEqual(grad_run.main(["inventory", "--check"]), 0)
            self.assertEqual(grad_run.main(["list"]), 0)
            self.assertEqual(grad_run.main(["run", "--dry-run", "--shard", "1/2"]), 0)

    def test_saved_jsonl_matches_fixtures_and_parity_invariants(self) -> None:
        self.assertTrue(RESULTS_JSONL.is_file(), f"missing {RESULTS_JSONL}")
        raw = RESULTS_JSONL.read_text(encoding="utf-8")
        self.assertIsNone(LEAK_RE.search(raw), "host/nix/tmp path leaked into outcome-adoption.jsonl")
        self.assertNotIn(str(REPO_ROOT), raw)

        rows = [json.loads(line) for line in raw.splitlines() if line.strip()]
        self.assertGreaterEqual(len(rows), 7)
        meta, *trials = rows
        self.assertEqual(meta["record_type"], "outcome_adoption_metadata")
        self.assertEqual(meta["version"], 1)
        self.assertLessEqual(meta["max_scratch_mib"], 750)

        catalog, _ = grad_inv.validate_graduates()
        expected_hashes = grad_inv.collect_fixture_hashes(catalog=catalog)
        self.assertEqual(meta["fixtures_sha256"], expected_hashes)

        expected_ids = [e["id"] for e in catalog["integrations"]]
        self.assertEqual([t["id"] for t in trials], expected_ids)

        for t in trials:
            tid = t["id"]
            self.assertEqual(t["record_type"], "graduate_trial", tid)
            self.assertTrue(t["ok"], tid)
            self.assertTrue(t["scratch_ok"], tid)
            self.assertLessEqual(t["peak_scratch_mib"], 750.0, tid)
            self.assertTrue(t["ci_gaps"], tid)

            a = t["anneal"]
            self.assertTrue(a["ok"], tid)
            self.assertTrue(a["baseline"]["ok"], tid)
            self.assertEqual(a["baseline"]["native_checks_count"], 0, tid)
            self.assertGreater(a["baseline"]["cases_total"], 0, tid)
            self.assertFalse(a["fault"]["ok"], tid)
            self.assertGreater(a["fault"]["cases_failed"], 0, tid)
            self.assertTrue(a["parity"]["parity_ok"], tid)
            self.assertGreater(a["parity"]["warm"]["local_hits"], 0, tid)

            n = t["native"]
            self.assertIsNotNone(n, tid)
            self.assertTrue(n["ok"], tid)
            self.assertTrue(n["clean"]["ok"], tid)
            self.assertFalse(n["fault"]["ok"], tid)
            self.assertTrue(n["recovery"]["ok"], tid)

            p = t["parity_comparison"]
            self.assertTrue(p["ok"], tid)
            self.assertTrue(p["clean_verdict_match"], tid)
            self.assertTrue(p["clean_active_cases_match"], tid)
            self.assertEqual(p["anneal_active_cases"], p["native_active_cases"], tid)
            self.assertTrue(p["clean_cases_match"], tid)
            self.assertTrue(p["fault_verdict_match"], tid)
            self.assertTrue(p["recovery_match"], tid)

        md = grad_run.render_report_md(raw.splitlines())
        for tid in expected_ids:
            self.assertIn(f"`{tid}`", md)


if __name__ == "__main__":
    unittest.main()
