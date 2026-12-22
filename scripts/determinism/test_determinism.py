#!/usr/bin/env python3
"""Offline unit and invariant tests for the nondeterminism regression corpus.

Runs quickly without network access and without spawning nested Anneal
sandboxes, validating:
- 1:1 consistency between the catalog and `examples/determinism/BUILD.anneal`.
- Strict `--execution-policy` gating (`standard`, `normalized`, `hermit`) with
  no unsupported-as-success fallbacks.
- Measure-rather-than-assert-chance classification for probes vs strict
  convergence enforcement for stable controls.
- Independent fresh-workspace staging and perturbation diversity.
- Direct offline execution of Python probes/controls and C hardware probes
  (including architecture gating and SHA-256 self-test).
- Sanitized report guarantees (no raw random data, no host user paths).
"""

from __future__ import annotations

import contextlib
import hashlib
import io
import json
import os
import platform
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

DETERMINISM_DIR = Path(__file__).resolve().parent
REPO_ROOT = DETERMINISM_DIR.parents[1]
if str(DETERMINISM_DIR) not in sys.path:
    sys.path.insert(0, str(DETERMINISM_DIR))

import catalog  # noqa: E402
import runner  # noqa: E402


WORKSPACE_SRC = REPO_ROOT / "examples" / "determinism"
PY_PROBES = WORKSPACE_SRC / "probes" / "py_probes.py"
HW_PROBE_C = WORKSPACE_SRC / "probes" / "hw_probe.c"


def _make_obs(
    idx: int,
    *,
    output_hash: str | None = None,
    envelope_status: str | None = "ok",
    envelope_reason: str | None = None,
    build_ok: bool = True,
    executed: int = 1,
    local_hits: int = 0,
    remote_hits: int = 0,
    error_message: str | None = None,
    policy_unsupported: bool = False,
) -> runner.ReplicateObservation:
    return runner.ReplicateObservation(
        replicate_index=idx,
        workspace_tag=f"rep{idx}-test",
        build_ok=build_ok,
        executed=executed,
        local_hits=local_hits,
        remote_hits=remote_hits,
        output_hash=output_hash,
        output_bytes=256 if output_hash else None,
        envelope_status=envelope_status,
        envelope_reason=envelope_reason,
        error_message=error_message,
        duration_ms=12.5,
        policy_unsupported=policy_unsupported,
    )


class CorpusValidationTests(unittest.TestCase):
    def test_checked_in_corpus_matches_catalog(self) -> None:
        errors = catalog.validate_corpus(WORKSPACE_SRC)
        self.assertEqual(errors, [])

        cats = {s.category for s in catalog.PROBE_SPECS}
        self.assertEqual(
            cats,
            {
                "time",
                "rng",
                "fs",
                "process_env",
                "subprocess",
                "threads",
                "hardware",
                "control",
            },
        )
        controls = [s for s in catalog.PROBE_SPECS if s.kind == "control"]
        probes = [s for s in catalog.PROBE_SPECS if s.kind == "probe"]
        self.assertGreaterEqual(len(controls), 3)
        self.assertGreaterEqual(len(probes), 16)

    def test_cli_list_validate_and_filter_errors(self) -> None:
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            self.assertEqual(runner.main(["--list"]), runner.EXIT_OK)
        self.assertIn("time_wall_clock", buf.getvalue())
        self.assertIn("control_pure_hash", buf.getvalue())

        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            self.assertEqual(runner.main(["--validate-only"]), runner.EXIT_OK)
        self.assertIn("determinism corpus valid", buf.getvalue())

        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            self.assertEqual(
                runner.main(["--validate-only", "--category", "hardware,control"]),
                runner.EXIT_OK,
            )

        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            self.assertEqual(
                runner.main(["--validate-only", "--only", "does_not_exist"]),
                runner.EXIT_USAGE,
            )

    def test_validator_catches_drift_and_nondeterministic_flag(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            copy_dir = Path(td) / "det"
            shutil.copytree(WORKSPACE_SRC, copy_dir)
            build_path = copy_dir / "BUILD.anneal"
            text = build_path.read_text(encoding="utf-8")
            # Break deterministic=True on one target
            broken = text.replace("deterministic = True,", "deterministic = False,", 1)
            build_path.write_text(broken, encoding="utf-8")
            errors = catalog.validate_corpus(copy_dir)
            self.assertTrue(any("deterministic=True" in e for e in errors), errors)


class PolicyGatingTests(unittest.TestCase):
    def test_standard_policy_resolution_with_and_without_cli_flag(self) -> None:
        omitted = runner.resolve_policy_plan(
            "standard", cli_supports_flag=False, host_os="darwin", host_arch="arm64"
        )
        self.assertTrue(omitted.supported)
        self.assertEqual(omitted.cli_args, ())
        self.assertEqual(omitted.cli_mode, "omitted_default_standard")

        explicit = runner.resolve_policy_plan(
            "standard", cli_supports_flag=True, host_os="darwin", host_arch="arm64"
        )
        self.assertTrue(explicit.supported)
        self.assertEqual(explicit.cli_args, ("--execution-policy", "standard"))
        self.assertEqual(explicit.cli_mode, "explicit_flag")

    def test_normalized_strictly_unsupported_without_cli_flag(self) -> None:
        plan = runner.resolve_policy_plan(
            "normalized", cli_supports_flag=False, host_os="darwin", host_arch="arm64"
        )
        self.assertFalse(plan.supported)
        self.assertIn("refusing to fall back", plan.reason or "")

        # Verify evaluate_policy_run never executes probes or exits 0
        called = False

        def fail_if_called(**_kwargs):
            nonlocal called
            called = True
            raise AssertionError("executor must not run for unsupported policy")

        report = runner.evaluate_policy_run(
            policy="normalized",
            specs=[catalog.SPECS_BY_ID["control_pure_hash"]],
            anneal_bin=Path("/nonexistent/anneal"),
            workspace_src=WORKSPACE_SRC,
            host_os="darwin",
            host_arch="arm64",
            cli_supports_flag=False,
            executor=fail_if_called,
        )
        self.assertFalse(called)
        self.assertEqual(report["policy_status"], "unsupported")
        self.assertEqual(
            runner.determine_exit_code([report]), runner.EXIT_UNSUPPORTED_POLICY
        )

    def test_normalized_supported_when_cli_flag_present(self) -> None:
        plan = runner.resolve_policy_plan(
            "normalized", cli_supports_flag=True, host_os="darwin", host_arch="arm64"
        )
        self.assertTrue(plan.supported)
        self.assertEqual(plan.cli_args, ("--execution-policy", "normalized"))

    def test_hermit_strictly_x86_64_linux_only(self) -> None:
        for os_name, arch in [
            ("darwin", "arm64"),
            ("darwin", "x86_64"),
            ("linux", "arm64"),
        ]:
            for has_flag in (False, True):
                plan = runner.resolve_policy_plan(
                    "hermit",
                    cli_supports_flag=has_flag,
                    host_os=os_name,
                    host_arch=arch,
                )
                self.assertFalse(plan.supported, f"expected unsupported on {os_name}/{arch}")
                self.assertIn("x86_64 Linux", plan.reason or "")

        no_flag_linux = runner.resolve_policy_plan(
            "hermit", cli_supports_flag=False, host_os="linux", host_arch="x86_64"
        )
        self.assertFalse(no_flag_linux.supported)

        ok_linux = runner.resolve_policy_plan(
            "hermit", cli_supports_flag=True, host_os="linux", host_arch="x86_64"
        )
        self.assertTrue(ok_linux.supported)
        self.assertEqual(ok_linux.cli_args, ("--execution-policy", "hermit"))

    def test_runtime_policy_rejection_is_unsupported_not_ok(self) -> None:
        def reject_exec(**kwargs):
            return _make_obs(
                kwargs["profile"].replicate_index,
                build_ok=False,
                executed=0,
                envelope_status=None,
                error_message="hermit execution policy unavailable on this kernel",
                policy_unsupported=True,
            )

        report = runner.evaluate_policy_run(
            policy="hermit",
            specs=[catalog.SPECS_BY_ID["control_pure_hash"]],
            anneal_bin=Path("/nonexistent/anneal"),
            workspace_src=WORKSPACE_SRC,
            host_os="linux",
            host_arch="x86_64",
            cli_supports_flag=True,
            enable_sleep=False,
            executor=reject_exec,
        )
        self.assertEqual(report["policy_status"], "unsupported")
        self.assertEqual(
            runner.determine_exit_code([report]), runner.EXIT_UNSUPPORTED_POLICY
        )


class ClassificationInvariantTests(unittest.TestCase):
    def test_strict_no_unsupported_as_success_even_with_matching_hashes(self) -> None:
        spec = catalog.SPECS_BY_ID["hw_x86_rdtsc"]
        same_hash = "a" * 64
        obs = [
            _make_obs(
                0,
                output_hash=same_hash,
                envelope_status="unsupported",
                envelope_reason="requires x86_64 architecture for RDTSC",
            ),
            _make_obs(
                1,
                output_hash=same_hash,
                envelope_status="unsupported",
                envelope_reason="requires x86_64 architecture for RDTSC",
            ),
        ]
        res = runner.classify_probe_replicates(spec, obs)
        self.assertEqual(res.verdict, "unsupported")
        self.assertEqual(res.unique_hash_count, 1)
        self.assertIn("x86_64", res.unsupported_reason or "")

    def test_mixed_ok_and_unsupported_is_unsupported(self) -> None:
        spec = catalog.SPECS_BY_ID["hw_arm64_rndr"]
        obs = [
            _make_obs(0, output_hash="a" * 64, envelope_status="ok"),
            _make_obs(
                1,
                output_hash="b" * 64,
                envelope_status="unsupported",
                envelope_reason="FEAT_RNG absent",
            ),
        ]
        res = runner.classify_probe_replicates(spec, obs)
        self.assertEqual(res.verdict, "unsupported")

    def test_cache_hit_violates_fresh_store_cold_execution(self) -> None:
        spec = catalog.SPECS_BY_ID["control_pure_hash"]
        obs = [
            _make_obs(0, output_hash="a" * 64, executed=1, local_hits=0),
            _make_obs(1, output_hash="a" * 64, executed=0, local_hits=1),
        ]
        res = runner.classify_probe_replicates(spec, obs)
        self.assertEqual(res.verdict, "error")
        self.assertIn("cold execution", res.error_message or "")

    def test_measure_probes_vs_enforce_controls(self) -> None:
        # Probes may converge, diverge, or be arch-unsupported without failing exit code
        def mock_exec(**kwargs):
            spec = kwargs["spec"]
            idx = kwargs["profile"].replicate_index
            if spec.id == "hw_x86_rdtsc":
                return _make_obs(
                    idx,
                    output_hash="c" * 64,
                    envelope_status="unsupported",
                    envelope_reason="requires x86_64",
                )
            if spec.id == "threads_race_order":
                # Chance-based probe happens to converge: measured, NOT failed!
                return _make_obs(idx, output_hash="d" * 64, envelope_status="ok")
            if spec.id == "time_wall_clock":
                return _make_obs(
                    idx, output_hash=("1" if idx == 0 else "2") * 64, envelope_status="ok"
                )
            return _make_obs(idx, output_hash="e" * 64, envelope_status="ok")

        specs = [
            catalog.SPECS_BY_ID["time_wall_clock"],
            catalog.SPECS_BY_ID["threads_race_order"],
            catalog.SPECS_BY_ID["hw_x86_rdtsc"],
            catalog.SPECS_BY_ID["control_pure_hash"],
        ]
        rep = runner.evaluate_policy_run(
            policy="standard",
            specs=specs,
            anneal_bin=Path("/nonexistent/anneal"),
            workspace_src=WORKSPACE_SRC,
            cli_supports_flag=False,
            enable_sleep=False,
            executor=mock_exec,
        )
        self.assertEqual(rep["policy_status"], "ok")
        self.assertEqual(rep["summary"]["probes_diverged"], 1)
        self.assertEqual(rep["summary"]["probes_converged"], 1)
        self.assertEqual(rep["summary"]["probes_unsupported"], 1)
        self.assertEqual(rep["summary"]["controls_converged"], 1)
        self.assertEqual(runner.determine_exit_code([rep]), runner.EXIT_OK)
        self.assertEqual(
            runner.determine_exit_code([rep], fail_on_unsupported_probes=True),
            runner.EXIT_FAILURE,
        )

    def test_divergent_control_fails_run(self) -> None:
        def bad_control_exec(**kwargs):
            idx = kwargs["profile"].replicate_index
            return _make_obs(
                idx,
                output_hash=("a" if idx == 0 else "b") * 64,
                envelope_status="ok",
            )

        rep = runner.evaluate_policy_run(
            policy="standard",
            specs=[catalog.SPECS_BY_ID["control_pure_hash"]],
            anneal_bin=Path("/nonexistent/anneal"),
            workspace_src=WORKSPACE_SRC,
            cli_supports_flag=False,
            enable_sleep=False,
            executor=bad_control_exec,
        )
        self.assertEqual(rep["policy_status"], "failed")
        self.assertEqual(rep["summary"]["controls_failed"], 1)
        self.assertEqual(runner.determine_exit_code([rep]), runner.EXIT_FAILURE)

    def test_envelope_validation_checks(self) -> None:
        spec = catalog.SPECS_BY_ID["rng_os_api"]
        _, _, err = runner.validate_probe_envelope(spec, "not-a-dict")
        self.assertIsNotNone(err)
        _, _, err = runner.validate_probe_envelope(
            spec,
            {
                "schema_version": 1,
                "probe_id": spec.id,
                "status": "ok",
                "reason": None,
                "signal_digest": "not-hex",
            },
        )
        self.assertIn("64-hex", err or "")
        _, _, err = runner.validate_probe_envelope(
            spec,
            {
                "schema_version": 1,
                "probe_id": spec.id,
                "status": "unsupported",
                "reason": "",
                "signal_digest": None,
            },
        )
        self.assertIn("reason", err or "")


class PerturbationAndSanitizationTests(unittest.TestCase):
    def test_perturbations_differ_across_replicates(self) -> None:
        profiles = runner.build_perturbation_profiles(3, enable_sleep=True)
        self.assertEqual(len({p.workspace_tag for p in profiles}), 3)
        self.assertEqual(len({p.copy_order for p in profiles}), 3)
        self.assertEqual(len({p.mtime_offset_sec for p in profiles}), 3)
        for key in ("ANNEAL_DET_PERTURB", "TZ", "LC_ALL", "SOURCE_DATE_EPOCH", "PYTHONHASHSEED"):
            vals = {p.host_env_overrides[key] for p in profiles}
            self.assertEqual(len(vals), 3, f"expected distinct {key} perturbations")

    def test_stage_fresh_workspace_applies_order_and_mtimes(self) -> None:
        profiles = runner.build_perturbation_profiles(2, enable_sleep=False)
        with tempfile.TemporaryDirectory() as td:
            ws0 = Path(td) / "ws0"
            ws1 = Path(td) / "ws1"
            order0 = runner.stage_fresh_workspace(WORKSPACE_SRC, ws0, profiles[0])
            order1 = runner.stage_fresh_workspace(WORKSPACE_SRC, ws1, profiles[1])
            self.assertEqual(set(order0), set(order1))
            self.assertNotEqual(order0, order1)
            self.assertNotEqual(
                int((ws0 / "inputs/alpha.txt").stat().st_mtime),
                int((ws1 / "inputs/alpha.txt").stat().st_mtime),
            )
            self.assertFalse((ws0 / ".anneal").exists())

    def test_report_contains_no_host_user_paths(self) -> None:
        seen_paths: list[tuple[Path, Path]] = []

        def mock_exec(**kwargs):
            seen_paths.append((kwargs["workspace_dir"], kwargs["store_dir"]))
            return _make_obs(
                kwargs["profile"].replicate_index,
                output_hash="f" * 64,
                envelope_status="ok",
            )

        rep = runner.evaluate_policy_run(
            policy="standard",
            specs=[catalog.SPECS_BY_ID["control_pure_hash"]],
            anneal_bin=Path("/nonexistent/anneal"),
            workspace_src=WORKSPACE_SRC,
            cli_supports_flag=False,
            enable_sleep=False,
            executor=mock_exec,
        )
        # Replicates used strictly independent workspaces and stores
        self.assertEqual(len(seen_paths), 2)
        self.assertNotEqual(seen_paths[0][0], seen_paths[1][0])
        self.assertNotEqual(seen_paths[0][1], seen_paths[1][1])

        serialized = json.dumps(rep)
        self.assertNotIn("/Users/", serialized)
        self.assertNotIn(str(seen_paths[0][0]), serialized)
        self.assertNotIn(str(seen_paths[0][1]), serialized)


class DirectProbeOfflineTests(unittest.TestCase):
    def _run_py_probe(
        self,
        probe_id: str,
        *,
        env: dict[str, str] | None = None,
    ) -> dict:
        with tempfile.TemporaryDirectory() as td:
            out_path = Path(td) / f"{probe_id}.json"
            proc = subprocess.run(
                [sys.executable, "-I", str(PY_PROBES), probe_id, str(out_path)],
                cwd=WORKSPACE_SRC,
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                check=False,
            )
            self.assertEqual(
                proc.returncode,
                0,
                f"probe {probe_id} failed: {proc.stderr}",
            )
            return json.loads(out_path.read_text(encoding="utf-8"))

    def test_all_python_probes_and_controls_emit_valid_schema(self) -> None:
        for spec in catalog.PROBE_SPECS:
            if spec.category == "hardware":
                continue
            payload = self._run_py_probe(spec.id)
            status, _reason, err = runner.validate_probe_envelope(spec, payload)
            self.assertIsNone(err, f"{spec.id}: {err}")
            self.assertEqual(status, "ok", f"{spec.id}: unexpected status {status}")

    def test_controls_are_identical_across_runs(self) -> None:
        for cid in ("control_pure_hash", "control_seeded_prng", "control_canonical_tar"):
            a = self._run_py_probe(cid)
            b = self._run_py_probe(cid)
            self.assertEqual(a, b, f"control {cid} diverged offline")

    def test_source_date_epoch_converges_when_set_and_diverges_when_unset(self) -> None:
        fixed_env = {
            "PATH": os.environ.get("PATH", ""),
            "SOURCE_DATE_EPOCH": "1700000000",
            "TZ": "UTC",
            "LC_ALL": "C.UTF-8",
            "LANG": "C.UTF-8",
        }
        p1 = self._run_py_probe("time_source_date_epoch", env=fixed_env)
        time.sleep(0.01)
        p2 = self._run_py_probe("time_source_date_epoch", env=fixed_env)
        self.assertEqual(p1["signal_digest"], p2["signal_digest"])
        self.assertEqual(p1["summary"]["timestamp_source"], "source_date_epoch")

        unset_env = {
            "PATH": os.environ.get("PATH", ""),
            "TZ": "UTC",
            "LC_ALL": "C.UTF-8",
            "LANG": "C.UTF-8",
        }
        u1 = self._run_py_probe("time_source_date_epoch", env=unset_env)
        time.sleep(0.01)
        u2 = self._run_py_probe("time_source_date_epoch", env=unset_env)
        self.assertNotEqual(u1["signal_digest"], u2["signal_digest"])
        self.assertEqual(u1["summary"]["timestamp_source"], "wall_clock_fallback")

    def test_rng_probes_never_emit_raw_random_data(self) -> None:
        allowed_top_keys = {
            "schema_version",
            "probe_id",
            "category",
            "kind",
            "status",
            "reason",
            "os",
            "arch",
            "signal_digest",
            "summary",
        }
        for rid in ("rng_os_api", "rng_dev_urandom", "rng_unseeded_prng"):
            payload = self._run_py_probe(rid)
            self.assertEqual(set(payload.keys()), allowed_top_keys)
            self.assertRegex(payload["signal_digest"], runner.SHA256_RE)
            # Summary must only hold structural metadata (API names / counts)
            summary_json = json.dumps(payload["summary"])
            self.assertLess(len(summary_json), 256)
            for k in payload["summary"]:
                self.assertNotIn("raw", k.lower())
                self.assertNotIn("bytes_hex", k.lower())
                self.assertNotIn("token", k.lower())

    def test_hw_probe_c_sha256_and_architecture_gating(self) -> None:
        cc = shutil.which("cc")
        self.assertIsNotNone(cc, "C compiler `cc` required to test hw_probe.c")
        with tempfile.TemporaryDirectory() as td:
            exe = Path(td) / "hw_probe"
            comp = subprocess.run(
                [cc, "-Wall", "-Wextra", "-Werror", "-O2", str(HW_PROBE_C), "-o", str(exe)],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                check=False,
            )
            self.assertEqual(comp.returncode, 0, f"cc failed: {comp.stderr}")

            # 1. Verify built-in SHA-256 matches Python hashlib
            selftest = subprocess.run(
                [str(exe), "selftest-sha256"],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                check=True,
            )
            expected_sha = hashlib.sha256(b"anneal-hw-sha256-selftest").hexdigest()
            self.assertEqual(selftest.stdout.strip(), expected_sha)

            # 2. Verify all 4 hardware probes conform to schema and arch gating
            arch = runner.normalize_arch(platform.machine())
            for hw_id in (
                "hw_x86_rdtsc",
                "hw_x86_rdrand",
                "hw_arm64_cntvct",
                "hw_arm64_rndr",
            ):
                spec = catalog.SPECS_BY_ID[hw_id]
                proc = subprocess.run(
                    [str(exe), hw_id],
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                    check=False,
                )
                self.assertEqual(proc.returncode, 0, f"{hw_id} failed: {proc.stderr}")
                payload = json.loads(proc.stdout)
                status, reason, err = runner.validate_probe_envelope(spec, payload)
                self.assertIsNone(err, f"{hw_id}: {err}")
                if spec.arch_gate != arch:
                    self.assertEqual(status, "unsupported", f"{hw_id} must be unsupported on {arch}")
                    self.assertIsNone(payload["signal_digest"])
                    self.assertTrue(reason)
                elif hw_id in ("hw_x86_rdtsc", "hw_arm64_cntvct"):
                    self.assertEqual(status, "ok", f"{hw_id} should execute on {arch}")
                    self.assertRegex(payload["signal_digest"], runner.SHA256_RE)
                else:
                    # Feature-gated RNG (RDRAND / RNDR) must be either ok or cleanly unsupported
                    self.assertIn(status, ("ok", "unsupported"))


if __name__ == "__main__":
    unittest.main()
