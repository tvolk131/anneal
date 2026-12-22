#!/usr/bin/env python3
"""Offline unit and end-to-end fake-CLI tests for Anneal Rule Assurance.

Runs fast with zero network access:
1. Validates both checked-in manifests (`scripts/rule-assurance/manifest.toml`
   and `examples/rule-assurance/assurance.toml`) and negative manifest errors.
2. Drives `scripts/rule-assurance/validate.py` end-to-end against a fake
   `anneal` CLI script verifying identical invocation across stock and
   third-party rules, return codes (0 match, 1 divergent, 2 infrastructure),
   JSON + human summaries, policy-dependent expectations, and network gating.
3. Directly executes the onboarding generators (deterministic, flawed,
   cooperative) and applies `fixes/gen_manifest_flawed.patch` in a temp copy to
   prove the documented fix repairs nondeterminism end-to-end.
"""

from __future__ import annotations

import contextlib
import io
import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest
from pathlib import Path

ASSURANCE_DIR = Path(__file__).resolve().parent
REPO_ROOT = ASSURANCE_DIR.parents[1]
if str(ASSURANCE_DIR) not in sys.path:
    sys.path.insert(0, str(ASSURANCE_DIR))

import manifest as manifest_mod  # noqa: E402
import validate as validate_mod  # noqa: E402

REPO_MANIFEST = ASSURANCE_DIR / "manifest.toml"
EXAMPLE_DIR = REPO_ROOT / "examples" / "rule-assurance"
EXAMPLE_MANIFEST = EXAMPLE_DIR / "assurance.toml"
UPSTREAM_DIR = EXAMPLE_DIR / "upstream-lz4"


def _write_fake_anneal(
    directory: Path,
    *,
    outcomes_by_target: dict[str, tuple[int, dict[str, object] | str]],
    record_file: Path | None = None,
) -> Path:
    """Create an executable fake `anneal` CLI script returning scripted responses."""
    directory.mkdir(parents=True, exist_ok=True)
    script_path = directory / "fake-anneal"
    outcomes_json = json.dumps(outcomes_by_target)
    record_str = str(record_file) if record_file is not None else ""
    script = textwrap.dedent(
        f"""\
        #!{sys.executable}
        import json, os, sys
        from pathlib import Path

        OUTCOMES = json.loads({outcomes_json!r})
        RECORD = {record_str!r}

        args = sys.argv[1:]
        policy = "standard"
        replicates = None
        target = None
        i = 0
        while i < len(args):
            tok = args[i]
            if tok == "--execution-policy":
                policy = args[i + 1]
                i += 2
            elif tok == "--store-dir":
                i += 2
            elif tok == "--require-enforced":
                i += 1
            elif tok == "reproducibility":
                assert args[i + 1] == "check", f"unexpected subcommand: {{args}}"
                target = args[i + 2]
                i += 3
            elif tok == "--replicates":
                replicates = int(args[i + 1])
                i += 2
            elif tok == "--json":
                i += 1
            else:
                sys.stderr.write(f"unknown argument: {{tok}}\\n")
                sys.exit(2)

        if RECORD:
            with Path(RECORD).open("a", encoding="utf-8") as fh:
                fh.write(json.dumps({{
                    "argv": args,
                    "cwd": os.getcwd(),
                    "policy": policy,
                    "target": target,
                    "replicates": replicates,
                }}) + "\\n")

        key = f"{{policy}}|{{target}}"
        entry = OUTCOMES.get(key) or OUTCOMES.get(target)
        if entry is None:
            sys.stderr.write(f"unconfigured fake target: {{key}}\\n")
            sys.exit(2)

        rc, payload = entry
        if isinstance(payload, str):
            sys.stdout.write(payload)
        else:
            body = dict(payload)
            body.setdefault("target", target)
            body.setdefault("execution_policy", policy)
            body.setdefault("replicates", replicates)
            sys.stdout.write(json.dumps(body) + "\\n")
        sys.exit(rc)
        """
    )
    script_path.write_text(script, encoding="utf-8")
    script_path.chmod(script_path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return script_path


def _default_fake_outcomes() -> dict[str, tuple[int, dict[str, object]]]:
    """Scripted outcomes matching real workspace behavior across standard/normalized."""
    return {
        "//:stock_tar": (0, {"verdict": "match", "reproducible": True}),
        "//:stock_oci": (0, {"verdict": "match", "reproducible": True}),
        "//:custom_manifest": (0, {"verdict": "match", "reproducible": True}),
        "//:custom_release_tar": (0, {"verdict": "match", "reproducible": True}),
        "//:custom_release_oci": (0, {"verdict": "match", "reproducible": True}),
        "//:flawed_manifest": (
            1,
            {
                "verdict": "divergent",
                "reproducible": False,
                "diffs": [{"output": "flawed_manifest.json", "kind": "content_mismatch"}],
            },
        ),
        "//:flawed_release_tar": (
            1,
            {
                "verdict": "divergent",
                "reproducible": False,
                "diffs": [{"output": "flawed_release_tar.tar.gz", "kind": "content_mismatch"}],
            },
        ),
        "standard|//:cooperative_manifest": (
            1,
            {
                "verdict": "divergent",
                "reproducible": False,
                "diffs": [{"output": "cooperative_manifest.json", "kind": "content_mismatch"}],
            },
        ),
        "normalized|//:cooperative_manifest": (
            0,
            {"verdict": "match", "reproducible": True},
        ),
        "//:lz4_cli": (0, {"verdict": "match", "reproducible": True}),
        "//:lz4_readme_compressed": (0, {"verdict": "match", "reproducible": True}),
        "//:lz4_release_tar": (0, {"verdict": "match", "reproducible": True}),
        "//:lz4_release_oci": (0, {"verdict": "match", "reproducible": True}),
        "//:lz4_release_manifest_flawed": (
            1,
            {
                "verdict": "divergent",
                "reproducible": False,
                "diffs": [{"output": "lz4_release_manifest_flawed.json"}],
            },
        ),
    }


def _run_validate_cli(argv: list[str]) -> tuple[int, str, str]:
    stdout_buf = io.StringIO()
    stderr_buf = io.StringIO()
    with contextlib.redirect_stdout(stdout_buf), contextlib.redirect_stderr(stderr_buf):
        rc = validate_mod.main(argv)
    return rc, stdout_buf.getvalue(), stderr_buf.getvalue()


class ManifestValidationTests(unittest.TestCase):
    def test_checked_in_manifests_valid(self) -> None:
        repo_m = manifest_mod.load_and_validate_manifest(
            REPO_MANIFEST, display_root=REPO_ROOT
        )
        self.assertEqual(repo_m.manifest_version, 1)
        self.assertEqual(len(repo_m.checks), 13)
        origins = {c.rule_origin for c in repo_m.checks}
        self.assertEqual(origins, {"stock", "third_party", "mixed"})
        suites = {c.suite for c in repo_m.checks}
        self.assertEqual(suites, {"offline", "upstream"})
        upstream_checks = [c for c in repo_m.checks if c.suite == "upstream"]
        self.assertEqual(len(upstream_checks), 5)
        for check in upstream_checks:
            self.assertTrue(check.requires_network)
            self.assertIsNotNone(check.upstream_pin)
            assert check.upstream_pin is not None
            self.assertEqual(check.upstream_pin.repo, "lz4/lz4")

        ex_m = manifest_mod.load_and_validate_manifest(
            EXAMPLE_MANIFEST, display_root=REPO_ROOT
        )
        self.assertEqual(ex_m.manifest_version, 1)
        self.assertEqual(len(ex_m.checks), 8)
        self.assertTrue(all(not c.requires_network for c in ex_m.checks))

    def test_rejects_bad_manifest_version_and_schema(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / "BUILD.anneal").write_text(
                'tar_pkg(name = "pkg", srcs = ["a.txt"])\n', encoding="utf-8"
            )
            bad_ver = root / "bad_ver.toml"
            bad_ver.write_text(
                textwrap.dedent(
                    """\
                    manifest_version = 99
                    name = "bad"
                    [[checks]]
                    id = "c1"
                    title = "t"
                    suite = "offline"
                    rule_origin = "stock"
                    rule_kind = "tar_pkg"
                    workspace = "."
                    target = "//:pkg"
                    expected = "match"
                    """
                ),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(
                manifest_mod.ManifestValidationError, "manifest_version"
            ):
                manifest_mod.load_and_validate_manifest(bad_ver)

            bad_target = root / "bad_target.toml"
            bad_target.write_text(
                textwrap.dedent(
                    """\
                    manifest_version = 1
                    name = "bad-target"
                    [[checks]]
                    id = "c1"
                    title = "t"
                    suite = "offline"
                    rule_origin = "stock"
                    rule_kind = "tar_pkg"
                    workspace = "."
                    target = "//:does_not_exist"
                    expected = "match"
                    """
                ),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(
                manifest_mod.ManifestValidationError, "not found in"
            ):
                manifest_mod.load_and_validate_manifest(bad_target)

            bad_reps = root / "bad_reps.toml"
            bad_reps.write_text(
                textwrap.dedent(
                    """\
                    manifest_version = 1
                    name = "bad-reps"
                    [[checks]]
                    id = "c1"
                    title = "t"
                    suite = "offline"
                    rule_origin = "stock"
                    rule_kind = "tar_pkg"
                    workspace = "."
                    target = "//:pkg"
                    expected = "match"
                    replicates = 1
                    """
                ),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(
                manifest_mod.ManifestValidationError, "replicates"
            ):
                manifest_mod.load_and_validate_manifest(bad_reps)

    def test_rejects_unpinned_or_mismatched_upstream_pin(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / "BUILD.anneal").write_text(
                textwrap.dedent(
                    f"""\
                    github_repository(
                        name = "up",
                        repo = "org/repo",
                        rev = "{"a" * 40}",
                        sha256 = "{"b" * 64}",
                    )
                    genrule(name = "out", cmd = "true", outs = ["o"], deterministic = True)
                    """
                ),
                encoding="utf-8",
            )
            mismatch = root / "mismatch.toml"
            mismatch.write_text(
                textwrap.dedent(
                    f"""\
                    manifest_version = 1
                    name = "mismatch"
                    [[checks]]
                    id = "up-1"
                    title = "t"
                    suite = "upstream"
                    rule_origin = "third_party"
                    rule_kind = "genrule"
                    workspace = "."
                    target = "//:out"
                    expected = "match"
                    requires_network = true
                    [checks.upstream_pin]
                    repo = "org/repo"
                    rev = "{"a" * 40}"
                    sha256 = "{"c" * 64}"
                    target_name = "up"
                    """
                ),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(
                manifest_mod.ManifestValidationError, "mismatch"
            ):
                manifest_mod.load_and_validate_manifest(mismatch)


class HarnessFakeCliTests(unittest.TestCase):
    def test_offline_run_uses_identical_public_command_for_stock_and_third_party(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            record = tmp / "invocations.jsonl"
            fake = _write_fake_anneal(
                tmp, outcomes_by_target=_default_fake_outcomes(), record_file=record
            )
            json_out = tmp / "summary.json"
            rc, out, err = _run_validate_cli(
                [
                    "--manifest",
                    str(REPO_MANIFEST),
                    "--anneal",
                    str(fake),
                    "--json-out",
                    str(json_out),
                ]
            )
            self.assertEqual(rc, 0, f"stderr={err}\nstdout={out}")
            self.assertIn("Status: PASS", out)
            self.assertIn("By rule origin (same public check):", out)
            self.assertIn("Skipped (5 network-optional check(s)", out)

            report = json.loads(json_out.read_text(encoding="utf-8"))
            self.assertEqual(report["report_version"], 1)
            self.assertEqual(report["overall_status"], "pass")
            self.assertEqual(report["counts"]["executed"], 8)
            self.assertEqual(report["counts"]["passed"], 8)
            self.assertEqual(report["counts"]["failed"], 0)
            self.assertEqual(report["counts"]["infrastructure_errors"], 0)
            self.assertEqual(report["counts"]["skipped"], 5)
            self.assertEqual(set(report["by_origin"].keys()), {"stock", "third_party", "mixed"})

            calls = [
                json.loads(line)
                for line in record.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertEqual(len(calls), 8)
            for call in calls:
                self.assertEqual(
                    call["argv"],
                    [
                        "reproducibility",
                        "check",
                        call["target"],
                        "--replicates",
                        "2",
                        "--json",
                    ],
                )
                self.assertEqual(Path(call["cwd"]).resolve(), EXAMPLE_DIR.resolve())

    def test_normalized_policy_flips_cooperative_expectation_to_match(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            record = tmp / "invocations.jsonl"
            fake = _write_fake_anneal(
                tmp, outcomes_by_target=_default_fake_outcomes(), record_file=record
            )
            rc, out, err = _run_validate_cli(
                [
                    "--manifest",
                    str(EXAMPLE_MANIFEST),
                    "--anneal",
                    str(fake),
                    "--policy",
                    "normalized",
                    "--json",
                ]
            )
            self.assertEqual(rc, 0, f"stderr={err}\nstdout={out}")
            report = json.loads(out)
            self.assertEqual(report["execution_policy"], "normalized")
            coop = next(
                r for r in report["results"] if r["id"] == "third-party-cooperative-manifest"
            )
            self.assertEqual(coop["expected"], "match")
            self.assertEqual(coop["observed"], "match")
            self.assertEqual(coop["outcome"], "pass")

            calls = [
                json.loads(line)
                for line in record.read_text(encoding="utf-8").splitlines()
            ]
            for call in calls:
                self.assertEqual(call["argv"][:2], ["--execution-policy", "normalized"])

    def test_include_network_runs_pinned_upstream_suite(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            fake = _write_fake_anneal(tmp, outcomes_by_target=_default_fake_outcomes())

            # Without --include-network, --suite upstream fails cleanly with exit 2.
            rc_skip, _, err_skip = _run_validate_cli(
                [
                    "--manifest",
                    str(REPO_MANIFEST),
                    "--anneal",
                    str(fake),
                    "--suite",
                    "upstream",
                ]
            )
            self.assertEqual(rc_skip, 2)
            self.assertIn("--include-network", err_skip)

            # With --include-network, all 13 checks run and pass.
            rc_all, out_all, err_all = _run_validate_cli(
                [
                    "--manifest",
                    str(REPO_MANIFEST),
                    "--anneal",
                    str(fake),
                    "--include-network",
                    "--json",
                ]
            )
            self.assertEqual(rc_all, 0, f"stderr={err_all}\nstdout={out_all}")
            report = json.loads(out_all)
            self.assertEqual(report["counts"]["executed"], 13)
            self.assertEqual(report["counts"]["passed"], 13)
            self.assertEqual(report["counts"]["skipped"], 0)
            upstream_rows = [r for r in report["results"] if r["suite"] == "upstream"]
            self.assertEqual(len(upstream_rows), 5)
            self.assertTrue(all("upstream_pin" in r for r in upstream_rows))

    def test_return_codes_fail_on_regression_and_undetected_flaw(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            # Case A: expected-match stock rule unexpectedly returns exit 1 -> harness exit 1.
            regressed = dict(_default_fake_outcomes())
            regressed["//:stock_tar"] = (
                1,
                {"verdict": "divergent", "message": "unexpected tar drift"},
            )
            fake_a = _write_fake_anneal(tmp / "a", outcomes_by_target=regressed)
            rc_a, out_a, _ = _run_validate_cli(
                [
                    "--manifest",
                    str(EXAMPLE_MANIFEST),
                    "--anneal",
                    str(fake_a),
                    "--only",
                    "stock-tar-pkg",
                ]
            )
            self.assertEqual(rc_a, 1)
            self.assertIn("Status: FAIL", out_a)
            self.assertIn("unexpected tar drift", out_a)

            # Case B: expected-divergent flawed rule unexpectedly returns exit 0 -> harness exit 1.
            missed_flaw = dict(_default_fake_outcomes())
            missed_flaw["//:flawed_manifest"] = (0, {"verdict": "match"})
            fake_b = _write_fake_anneal(tmp / "b", outcomes_by_target=missed_flaw)
            rc_b, out_b, _ = _run_validate_cli(
                [
                    "--manifest",
                    str(EXAMPLE_MANIFEST),
                    "--anneal",
                    str(fake_b),
                    "--only",
                    "third-party-flawed-manifest",
                    "--json",
                ]
            )
            self.assertEqual(rc_b, 1)
            rep_b = json.loads(out_b)
            self.assertEqual(rep_b["results"][0]["outcome"], "fail")
            self.assertEqual(rep_b["results"][0]["expected"], "divergent")
            self.assertEqual(rep_b["results"][0]["observed"], "match")

    def test_infrastructure_error_and_invalid_json_return_exit_2(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            (tmp / "infra").mkdir()
            (tmp / "badjson").mkdir()

            # Case A: CLI returns exit 2 -> harness returns exit 2 even if another check fails (1).
            outcomes_infra = dict(_default_fake_outcomes())
            outcomes_infra["//:stock_tar"] = (
                2,
                {"error": {"message": "sandbox backend unavailable"}},
            )
            outcomes_infra["//:stock_oci"] = (1, {"verdict": "divergent"})
            fake_infra = _write_fake_anneal(
                tmp / "infra", outcomes_by_target=outcomes_infra
            )
            rc_i, out_i, _ = _run_validate_cli(
                [
                    "--manifest",
                    str(EXAMPLE_MANIFEST),
                    "--anneal",
                    str(fake_infra),
                    "--origin",
                    "stock",
                    "--json",
                ]
            )
            self.assertEqual(rc_i, 2)
            rep_i = json.loads(out_i)
            self.assertEqual(rep_i["overall_status"], "infrastructure_error")
            self.assertEqual(rep_i["counts"]["infrastructure_errors"], 1)
            self.assertEqual(rep_i["counts"]["failed"], 1)

            # Case B: CLI returns exit 0 with non-JSON stdout -> treated as infrastructure error (2).
            outcomes_badjson = dict(_default_fake_outcomes())
            outcomes_badjson["//:stock_tar"] = (0, "NOT-JSON-OUTPUT\n")
            fake_bj = _write_fake_anneal(
                tmp / "badjson", outcomes_by_target=outcomes_badjson
            )
            rc_bj, out_bj, _ = _run_validate_cli(
                [
                    "--manifest",
                    str(EXAMPLE_MANIFEST),
                    "--anneal",
                    str(fake_bj),
                    "--only",
                    "stock-tar-pkg",
                    "--json",
                ]
            )
            self.assertEqual(rc_bj, 2)
            rep_bj = json.loads(out_bj)
            self.assertFalse(rep_bj["results"][0]["cli_json_valid"])
            self.assertEqual(rep_bj["results"][0]["outcome"], "infrastructure_error")

    def test_validate_only_list_and_print_commands(self) -> None:
        rc_v, out_v, _ = _run_validate_cli(["--validate-only", "--json"])
        self.assertEqual(rc_v, 0)
        self.assertTrue(json.loads(out_v)["valid"])

        rc_l, out_l, _ = _run_validate_cli(["--list", "--json"])
        self.assertEqual(rc_l, 0)
        self.assertEqual(len(json.loads(out_l)["checks"]), 13)

        rc_p, out_p, _ = _run_validate_cli(["--print-commands", "--origin", "stock"])
        self.assertEqual(rc_p, 0)
        self.assertIn("anneal reproducibility check //:stock_tar --replicates 2 --json", out_p)
        self.assertIn("anneal reproducibility check //:stock_oci --replicates 2 --json", out_p)

        rc_bad, _, err_bad = _run_validate_cli(["--only", "nonexistent-id"])
        self.assertEqual(rc_bad, 2)
        self.assertIn("Unknown check id", err_bad)

    def test_forwards_store_dir_require_enforced_and_replicates_override(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            record = tmp / "calls.jsonl"
            store = tmp / "custom-store"
            fake = _write_fake_anneal(
                tmp, outcomes_by_target=_default_fake_outcomes(), record_file=record
            )
            rc, out, err = _run_validate_cli(
                [
                    "--manifest",
                    str(EXAMPLE_MANIFEST),
                    "--anneal",
                    str(fake),
                    "--only",
                    "stock-tar-pkg,third-party-custom-manifest",
                    "--replicates",
                    "3",
                    "--store-dir",
                    str(store),
                    "--require-enforced",
                    "--json",
                ]
            )
            self.assertEqual(rc, 0, f"stderr={err}\nstdout={out}")
            calls = [
                json.loads(line)
                for line in record.read_text(encoding="utf-8").splitlines()
            ]
            self.assertEqual(len(calls), 2)
            for call in calls:
                self.assertEqual(
                    call["argv"],
                    [
                        "--store-dir",
                        str(store),
                        "--require-enforced",
                        "reproducibility",
                        "check",
                        call["target"],
                        "--replicates",
                        "3",
                        "--json",
                    ],
                )


class GeneratorAndFixPatchTests(unittest.TestCase):
    def _stage_inputs(self, dst: Path) -> list[str]:
        inputs_dir = dst / "inputs"
        inputs_dir.mkdir(parents=True, exist_ok=True)
        for src in sorted((EXAMPLE_DIR / "inputs").iterdir()):
            shutil.copy2(src, inputs_dir / src.name)
        return [
            "inputs/CHANGELOG.txt",
            "inputs/app.conf",
            "inputs/routes.json",
        ]

    def test_deterministic_generator_matches_across_perturbed_runs(self) -> None:
        script = EXAMPLE_DIR / "tools" / "gen_manifest.py"
        with tempfile.TemporaryDirectory() as td1, tempfile.TemporaryDirectory() as td2:
            d1, d2 = Path(td1) / "ws-alpha", Path(td2) / "ws-bravo"
            inputs1 = self._stage_inputs(d1)
            inputs2 = list(reversed(self._stage_inputs(d2)))
            out1, out2 = d1 / "m.json", d2 / "m.json"

            env1 = {**os.environ, "TZ": "America/New_York"}
            env1.pop("SOURCE_DATE_EPOCH", None)
            env2 = {**os.environ, "TZ": "Asia/Tokyo"}
            env2.pop("SOURCE_DATE_EPOCH", None)

            subprocess.run(
                [sys.executable, "-I", str(script), "--release-name", "widget-v1", "--out", str(out1), *inputs1],
                cwd=d1,
                env=env1,
                check=True,
            )
            time.sleep(0.02)
            subprocess.run(
                [sys.executable, "-I", str(script), "--release-name", "widget-v1", "--out", str(out2), *inputs2],
                cwd=d2,
                env=env2,
                check=True,
            )
            self.assertEqual(out1.read_bytes(), out2.read_bytes())

    def test_flawed_generator_diverges_and_fix_patch_repairs_it(self) -> None:
        flawed_src = EXAMPLE_DIR / "tools" / "gen_manifest_flawed.py"
        fixed_ref = EXAMPLE_DIR / "tools" / "gen_manifest.py"
        patch_file = EXAMPLE_DIR / "fixes" / "gen_manifest_flawed.patch"

        with tempfile.TemporaryDirectory() as td1, tempfile.TemporaryDirectory() as td2:
            d1, d2 = Path(td1) / "ws-one", Path(td2) / "ws-two"
            inputs1 = self._stage_inputs(d1)
            inputs2 = self._stage_inputs(d2)
            out1, out2 = d1 / "flawed.json", d2 / "flawed.json"

            subprocess.run(
                [sys.executable, "-I", str(flawed_src), "--release-name", "widget-v1", "--out", str(out1), *inputs1],
                cwd=d1,
                check=True,
            )
            time.sleep(0.02)
            subprocess.run(
                [sys.executable, "-I", str(flawed_src), "--release-name", "widget-v1", "--out", str(out2), *inputs2],
                cwd=d2,
                check=True,
            )
            self.assertNotEqual(out1.read_bytes(), out2.read_bytes())
            p1, p2 = json.loads(out1.read_text()), json.loads(out2.read_text())
            self.assertNotEqual(p1["build_id"], p2["build_id"])
            self.assertNotEqual(p1["workspace"], p2["workspace"])

            # Apply the shipped unified diff to a temp copy and verify byte-identical output!
            patched_ws = Path(td1) / "patched-ws"
            shutil.copytree(EXAMPLE_DIR, patched_ws)
            patch_proc = subprocess.run(
                ["patch", "-p1", "-i", str(patch_file)],
                cwd=patched_ws,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                check=False,
            )
            self.assertEqual(
                patch_proc.returncode,
                0,
                f"patch failed:\nstdout={patch_proc.stdout}\nstderr={patch_proc.stderr}",
            )
            patched_script = patched_ws / "tools" / "gen_manifest_flawed.py"
            self.assertEqual(
                patched_script.read_text(encoding="utf-8"),
                fixed_ref.read_text(encoding="utf-8"),
            )

            fixed_out1, fixed_out2 = d1 / "repaired.json", d2 / "repaired.json"
            env_clean = dict(os.environ)
            env_clean.pop("SOURCE_DATE_EPOCH", None)
            subprocess.run(
                [sys.executable, "-I", str(patched_script), "--release-name", "widget-v1", "--out", str(fixed_out1), *inputs1],
                cwd=d1,
                env=env_clean,
                check=True,
            )
            time.sleep(0.02)
            subprocess.run(
                [sys.executable, "-I", str(patched_script), "--release-name", "widget-v1", "--out", str(fixed_out2), *reversed(inputs2)],
                cwd=d2,
                env=env_clean,
                check=True,
            )
            self.assertEqual(fixed_out1.read_bytes(), fixed_out2.read_bytes())

    def test_cooperative_generator_standard_vs_normalized(self) -> None:
        script = EXAMPLE_DIR / "tools" / "gen_manifest_cooperative.py"
        with tempfile.TemporaryDirectory() as td:
            ws = Path(td)
            inputs = self._stage_inputs(ws)

            env_std = dict(os.environ)
            env_std.pop("SOURCE_DATE_EPOCH", None)
            std1, std2 = ws / "std1.json", ws / "std2.json"
            subprocess.run(
                [sys.executable, "-I", str(script), "--release-name", "widget-v1", "--out", str(std1), *inputs],
                cwd=ws,
                env=env_std,
                check=True,
            )
            time.sleep(0.02)
            subprocess.run(
                [sys.executable, "-I", str(script), "--release-name", "widget-v1", "--out", str(std2), *inputs],
                cwd=ws,
                env=env_std,
                check=True,
            )
            self.assertNotEqual(std1.read_bytes(), std2.read_bytes())

            env_norm = {**env_std, "SOURCE_DATE_EPOCH": "946684800"}
            norm1, norm2 = ws / "norm1.json", ws / "norm2.json"
            subprocess.run(
                [sys.executable, "-I", str(script), "--release-name", "widget-v1", "--out", str(norm1), *inputs],
                cwd=ws,
                env=env_norm,
                check=True,
            )
            time.sleep(0.02)
            subprocess.run(
                [sys.executable, "-I", str(script), "--release-name", "widget-v1", "--out", str(norm2), *inputs],
                cwd=ws,
                env=env_norm,
                check=True,
            )
            self.assertEqual(norm1.read_bytes(), norm2.read_bytes())

    def test_upstream_manifest_generator_clean_and_flawed(self) -> None:
        script = UPSTREAM_DIR / "tools" / "gen_upstream_manifest.py"
        with tempfile.TemporaryDirectory() as td:
            ws = Path(td)
            (ws / "bin").mkdir()
            (ws / "bin" / "lz4").write_bytes(b"fake-binary-bytes")
            (ws / "README.md.lz4").write_bytes(b"fake-compressed")
            out1, out2, flaw1, flaw2 = (
                ws / "c1.json",
                ws / "c2.json",
                ws / "f1.json",
                ws / "f2.json",
            )
            base_args = [
                sys.executable,
                "-I",
                str(script),
                "--release-name",
                "lz4-1.10.0",
                "--upstream-repo",
                "lz4/lz4",
                "--upstream-rev",
                "ebb370ca83af193212df4dcbadcc5d87bc0de2f0",
            ]
            subprocess.run([*base_args, "--out", str(out1), "bin/lz4", "README.md.lz4"], cwd=ws, check=True)
            time.sleep(0.02)
            subprocess.run([*base_args, "--out", str(out2), "README.md.lz4", "bin/lz4"], cwd=ws, check=True)
            self.assertEqual(out1.read_bytes(), out2.read_bytes())

            subprocess.run([*base_args, "--flawed", "--out", str(flaw1), "bin/lz4", "README.md.lz4"], cwd=ws, check=True)
            time.sleep(0.02)
            subprocess.run([*base_args, "--flawed", "--out", str(flaw2), "bin/lz4", "README.md.lz4"], cwd=ws, check=True)
            self.assertNotEqual(flaw1.read_bytes(), flaw2.read_bytes())


if __name__ == "__main__":
    unittest.main()
