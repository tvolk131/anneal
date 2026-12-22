#!/usr/bin/env python3
"""Offline unit and schema tests for scripts/bench-assurance.

Runs fast with zero network access and zero Rust builds:
- Tests preflight capability detection and strict no-silent-skipping enforcement
  (including rejection of broken/no-op `--cache-sample-percent` flags and
  non-zero exit under `--require-candidate-flags`).
- Tests workload staging, mutators, 1-byte size-preserving CAS tamper helper,
  strict fresh-control output verification, and scratch disk cap enforcement.
- Tests process-tree RSS parsing, inode-deduped disk measurement, cache stats
  parsing, and path sanitization.
- Tests report aggregation & Markdown rendering for both baseline (unsupported
  candidate flags) and candidate (supported flags) datasets.
- When `docs/benchmarks/assurance*` artifacts exist, audits them for zero host
  path leaks, bounded scratch/workers, 100% fresh-control verification, and
  explicit capability reporting.
"""

from __future__ import annotations

import contextlib
import io
import json
import zipfile
import os
import stat
import shutil
import sys
import tempfile
import unittest
from pathlib import Path

BENCH_DIR = Path(__file__).resolve().parent
REPO_ROOT = BENCH_DIR.parents[1]
if str(BENCH_DIR) not in sys.path:
    sys.path.insert(0, str(BENCH_DIR))

import preflight  # noqa: E402
import report  # noqa: E402
import run as bench_run  # noqa: E402
import workloads  # noqa: E402

DOCS_JSONL = REPO_ROOT / "docs" / "benchmarks" / "assurance.jsonl"
SUMMARIES = zipfile.Path(REPO_ROOT / "docs/benchmarks/preflight.zip")
DOCS_SUMMARY = SUMMARIES / "assurance-summary.json"
DOCS_REPORT = REPO_ROOT / "docs" / "benchmarks" / "assurance.md"


def _make_fake_anneal(root: Path, script_body: str) -> Path:
    bin_path = root / "anneal"
    bin_path.write_text(f"#!{shutil.which('sh')}\n" + script_body, encoding="utf-8")
    bin_path.chmod(bin_path.stat().st_mode | stat.S_IXUSR)
    wrapper = root / "anneal-rustc-wrapper"
    wrapper.write_text(f"#!{shutil.which('sh')}\nexit 0\n", encoding="utf-8")
    wrapper.chmod(wrapper.stat().st_mode | stat.S_IXUSR)
    return bin_path


class PreflightContractTests(unittest.TestCase):
    def test_baseline_binary_explicitly_reports_unsupported_candidate_flags(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            fake = _make_fake_anneal(
                root,
                """
mode="normal"
store=""
prev=""
for a in "$@"; do
  if [ "$a" = "--version" ]; then echo "anneal 0.0.0-baseline"; exit 0; fi
  if [ "$a" = "--help" ]; then echo "Usage: anneal [OPTIONS] --recheck-cache"; exit 0; fi
  if [ "$a" = "--cache-sample-percent" ]; then echo "error: unexpected argument '--cache-sample-percent'" >&2; exit 2; fi
  if [ "$a" = "--local-assurance" ]; then echo "error: unexpected argument '--local-assurance'" >&2; exit 2; fi
  if [ "$a" = "--recheck-cache" ]; then mode="recheck"; fi
  if [ "$prev" = "--store-dir" ]; then store="$a"; fi
  prev="$a"
done
marker="$store/.warm"
mkdir -p "$store"
if [ "$mode" = "recheck" ]; then
  echo '{"version":1,"ok":true,"summary":{"executed":1,"local_hits":0,"remote_hits":0,"skipped":0}}'
  exit 0
fi
if [ -f "$marker" ]; then
  echo '{"version":1,"ok":true,"summary":{"executed":0,"local_hits":1,"remote_hits":0,"skipped":0}}'
else
  touch "$marker"
  echo '{"version":1,"ok":true,"summary":{"executed":1,"local_hits":0,"remote_hits":0,"skipped":0}}'
fi
""",
            )
            pf = preflight.run_preflight(anneal_bin=fake, repo_root=REPO_ROOT)
            caps = pf["capabilities"]
            self.assertEqual(caps["baseline"]["status"], "supported")
            self.assertEqual(caps["recheck_cache"]["status"], "supported")
            self.assertEqual(caps["cache_sample_percent"]["status"], "unsupported")
            self.assertEqual(caps["cache_sample_percent"]["probe_rc"], 2)
            self.assertIn("unexpected argument", caps["cache_sample_percent"]["diagnostic"])
            self.assertEqual(caps["local_assurance_validated"]["status"], "unsupported")
            self.assertEqual(caps["local_assurance_validated"]["probe_rc"], 2)

            # Baseline requirements pass; candidate requirements fail explicitly
            self.assertEqual(preflight.check_required_capabilities(pf), [])
            errs = preflight.check_required_capabilities(
                pf,
                require_cache_sample_percent=True,
                require_local_assurance_validated=True,
            )
            self.assertEqual(len(errs), 2)
            self.assertIn("--cache-sample-percent", errs[0])
            self.assertIn("--local-assurance validated", errs[1])

            # CLI preflight-only with --require-candidate-flags exits non-zero (rc=2)
            out_buf = io.StringIO()
            err_buf = io.StringIO()
            with contextlib.redirect_stdout(out_buf), contextlib.redirect_stderr(err_buf):
                rc = bench_run.main(
                    ["--anneal", str(fake), "--preflight-only", "--require-candidate-flags"]
                )
            self.assertEqual(rc, 2)
            self.assertIn("--cache-sample-percent", err_buf.getvalue())
            self.assertIn("--local-assurance validated", err_buf.getvalue())

    def test_noop_cache_sample_percent_flag_rejected_by_behavioral_probe(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            fake = _make_fake_anneal(
                root,
                """
store=""
prev=""
recheck=0
for a in "$@"; do
  if [ "$a" = "--version" ]; then echo "anneal 0.0.0-broken-sample"; exit 0; fi
  if [ "$a" = "--help" ]; then echo "Usage: --recheck-cache --cache-sample-percent --local-assurance"; exit 0; fi
  if [ "$a" = "--recheck-cache" ]; then recheck=1; fi
  if [ "$prev" = "--store-dir" ]; then store="$a"; fi
  prev="$a"
done
mkdir -p "$store"
if [ "$recheck" = "1" ]; then
  echo '{"version":1,"ok":true,"summary":{"executed":1,"local_hits":0,"remote_hits":0,"skipped":0}}'
  exit 0
fi
if [ -f "$store/.warm" ]; then
  # Buggy binary: accepts --cache-sample-percent 100 but still returns cache hit!
  echo '{"version":1,"ok":true,"summary":{"executed":0,"local_hits":1,"remote_hits":0,"skipped":0}}'
else
  touch "$store/.warm"
  echo '{"version":1,"ok":true,"summary":{"executed":1,"local_hits":0,"remote_hits":0,"skipped":0}}'
fi
""",
            )
            pf = preflight.run_preflight(anneal_bin=fake, repo_root=REPO_ROOT)
            self.assertEqual(pf["capabilities"]["cache_sample_percent"]["status"], "unsupported")
            self.assertIn("did not distinguish", pf["capabilities"]["cache_sample_percent"]["reason"])
            self.assertEqual(pf["capabilities"]["local_assurance_validated"]["status"], "supported")

    def test_full_candidate_binary_passes_all_preflight_probes(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            fake = _make_fake_anneal(
                root,
                """
store=""
prev=""
recheck=0
sample=""
for a in "$@"; do
  if [ "$a" = "--version" ]; then echo "anneal 0.1.0-candidate"; exit 0; fi
  if [ "$a" = "--help" ]; then echo "Usage: --recheck-cache --cache-sample-percent --local-assurance"; exit 0; fi
  if [ "$a" = "--recheck-cache" ]; then recheck=1; fi
  if [ "$prev" = "--store-dir" ]; then store="$a"; fi
  if [ "$prev" = "--cache-sample-percent" ]; then sample="$a"; fi
  prev="$a"
done
mkdir -p "$store"
if [ "$recheck" = "1" ] || [ "$sample" = "100" ]; then
  echo '{"version":1,"ok":true,"summary":{"executed":1,"local_hits":0,"remote_hits":0,"skipped":0}}'
  exit 0
fi
if [ -f "$store/.warm" ]; then
  echo '{"version":1,"ok":true,"summary":{"executed":0,"local_hits":1,"remote_hits":0,"skipped":0}}'
else
  touch "$store/.warm"
  echo '{"version":1,"ok":true,"summary":{"executed":1,"local_hits":0,"remote_hits":0,"skipped":0}}'
fi
""",
            )
            pf = preflight.run_preflight(anneal_bin=fake, repo_root=REPO_ROOT)
            for key in preflight.CAPABILITY_KEYS:
                self.assertEqual(pf["capabilities"][key]["status"], "supported", f"cap {key}")
            self.assertEqual(
                preflight.check_required_capabilities(
                    pf,
                    require_cache_sample_percent=True,
                    require_local_assurance_validated=True,
                ),
                [],
            )


class WorkloadAndTelemetryTests(unittest.TestCase):
    def test_stage_workspace_and_mutators(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            ws = Path(td) / "ws"
            workloads.stage_assurance_workspace(ws, payload_kib=64)
            build_text = (ws / "BUILD.anneal").read_text(encoding="utf-8")
            self.assertIn('name = "nondet_upstream"', build_text)
            self.assertIn("deterministic = False", build_text)
            self.assertIn('name = "bundle"', build_text)
            self.assertIn('name = "cutoff_bundle"', build_text)
            self.assertTrue((ws / ".git").is_dir())

            before_mod = (ws / "mod_0.c").read_text(encoding="utf-8")
            workloads.apply_leaf_edit(ws, mod_idx=0, revision=1)
            self.assertNotEqual(before_mod, (ws / "mod_0.c").read_text(encoding="utf-8"))

            before_core = (ws / "core_spec.json").read_text(encoding="utf-8")
            workloads.apply_shared_edit(ws, revision=1, payload_kib=64)
            self.assertNotEqual(before_core, (ws / "core_spec.json").read_text(encoding="utf-8"))

            before_cut = (ws / "cutoff_spec.json").read_text(encoding="utf-8")
            workloads.apply_cutoff_spec_edit(ws, revision=1, payload_kib=64)
            self.assertNotEqual(before_cut, (ws / "cutoff_spec.json").read_text(encoding="utf-8"))

    def test_flip_one_byte_preserves_size_and_changes_sha(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "blob"
            p.write_bytes(b"hello-world-cas-blob")
            p.chmod(0o444)
            orig_size = p.stat().st_size
            old_sha, new_sha = workloads.flip_one_byte_preserving_size(p)
            self.assertNotEqual(old_sha, new_sha)
            self.assertEqual(p.stat().st_size, orig_size)
            self.assertEqual(p.stat().st_mode & 0o777, 0o444)

    def test_verify_outputs_match_strictness(self) -> None:
        ctrl = {"a": "111", "b": "222"}
        self.assertTrue(workloads.verify_outputs_match({"a": "111", "b": "222"}, ctrl)["matched"])
        self.assertFalse(workloads.verify_outputs_match({"a": "111"}, ctrl)["matched"])
        self.assertFalse(workloads.verify_outputs_match({"a": "111", "b": "999"}, ctrl)["matched"])
        self.assertFalse(workloads.verify_outputs_match({"a": "111"}, {})["matched"])

    def test_scratch_budget_enforced(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / "big.bin").write_bytes(b"x" * 4096)
            self.assertGreaterEqual(workloads.check_scratch_budget(root, 10_000), 4096)
            with self.assertRaisesRegex(RuntimeError, "Scratch disk cap exceeded"):
                workloads.check_scratch_budget(root, 1024)

    def test_ps_rss_tree_aggregation(self) -> None:
        sample = "\n".join(
            [
                "  100    1  5000",  # root worker 1
                "  101  100 12000",  # cc child of 100
                "  102  101  3000",  # ld grandchild of 100
                "  200    1  6000",  # root worker 2
                "  999    1 99999",  # unrelated process
            ]
        )
        rss_bytes, count = workloads.parse_ps_rss_snapshot(sample, {100, 200})
        self.assertEqual(count, 4)
        self.assertEqual(rss_bytes, (5000 + 12000 + 3000 + 6000) * 1024)

    def test_dir_disk_deduplicates_hardlinks(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            a = root / "a.bin"
            b = root / "b.bin"
            a.write_bytes(b"z" * 16384)
            os.link(a, b)
            info = workloads.measure_dir_disk(root)
            self.assertEqual(info["files"], 2)
            self.assertEqual(info["logical_bytes"], 32768)
            self.assertLess(info["physical_bytes"], 32768)

    def test_parse_cache_stats_and_sanitize(self) -> None:
        txt = (
            "anneal store: /tmp/x (shared)\n"
            "  blobs            42  (670.4 KiB)\n"
            "  actions          19  (2.6 KiB)\n"
            "  snapshots         0\n"
            "  warm trees        2  (12.0 KiB)\n"
        )
        parsed = workloads.parse_cache_stats_text(txt)
        self.assertEqual(parsed["blobs_count"], 42)
        self.assertEqual(parsed["actions_count"], 19)
        self.assertEqual(parsed["snapshots_count"], 0)
        self.assertEqual(parsed["warm_trees_count"], 2)

        dirty = {
            "p": f"{REPO_ROOT}/target/determinism/anneal",
            "h": f"{Path.home()}/secret",
            "t": "/private/var/folders/ab/cd/T/foo",
        }
        clean = preflight.sanitize_obj(dirty, REPO_ROOT)
        self.assertEqual(clean["p"], "<repo>/target/determinism/anneal")
        self.assertEqual(clean["h"], "<home>/secret")
        self.assertEqual(clean["t"], "<tmp>")

    def test_cli_bounds_validation(self) -> None:
        self.assertEqual(bench_run.parse_int_csv("1,3,6", min_val=1, max_val=6, label="w"), [1, 3, 6])
        with self.assertRaises(ValueError):
            bench_run.parse_int_csv("1,8", min_val=1, max_val=6, label="w")
        with self.assertRaises(ValueError):
            bench_run.parse_int_csv("0,101", min_val=0, max_val=100, label="pct")


class ReportRenderingTests(unittest.TestCase):
    def _synthetic_records(self, *, candidate_supported: bool) -> list[dict]:
        cap_st = "supported" if candidate_supported else "unsupported"
        recs: list[dict] = [
            {
                "record_type": "preflight",
                "host": {"platform": "test-arm64", "machine": "arm64", "cpu_count": 8, "loadavg": [1.0, 1.0, 1.0]},
                "native_tools": {"cc": {"available": True, "version": "clang 21"}},
                "binary": {"path": "<repo>/target/determinism/anneal", "version": "anneal 0.0.0", "sha256": "abc123"},
                "capabilities": {
                    "baseline": {"status": "supported", "help_advertised": True, "probe_rc": 0, "reason": "ok"},
                    "recheck_cache": {"status": "supported", "help_advertised": True, "probe_rc": 0, "reason": "ok"},
                    "cache_sample_percent": {
                        "status": cap_st,
                        "help_advertised": candidate_supported,
                        "probe_rc": 0 if candidate_supported else 2,
                        "reason": "ok" if candidate_supported else "unsupported",
                    },
                    "local_assurance_validated": {
                        "status": cap_st,
                        "help_advertised": candidate_supported,
                        "probe_rc": 0 if candidate_supported else 2,
                        "reason": "ok" if candidate_supported else "unsupported",
                    },
                },
            },
            {"record_type": "run_config", "workers": [1, 3, 6], "payload_kib": 512, "max_scratch_mib": 1536},
            {"record_type": "fresh_control", "name": "base", "target": "//:bundle", "ok": True, "elapsed_ms": 600.0, "executed": 14, "local_hits": 0, "exec_count_ok": True, "outputs": {"bundle.bin": "aa"}},
            {"record_type": "candidate_mode_status", "mode": "cache_sample_percent", "status": cap_st, "probe_rc": 0 if candidate_supported else 2, "reason": "ok" if candidate_supported else "unsupported"},
            {"record_type": "candidate_mode_status", "mode": "local_assurance_validated", "status": cap_st, "probe_rc": 0 if candidate_supported else 2, "reason": "ok" if candidate_supported else "unsupported"},
        ]
        for phase, ms, ex, hi in (
            ("cold", 700.0, 14, 0),
            ("warm_noop", 45.0, 0, 14),
            ("recheck_cache", 680.0, 14, 0),
            ("edit_leaf", 250.0, 4, 10),
            ("edit_shared", 710.0, 14, 0),
            ("nondet_cutoff_cold", 480.0, 7, 0),
            ("nondet_cutoff_stable", 80.0, 1, 6),
            ("nondet_cutoff_changed", 490.0, 7, 0),
        ):
            recs.append(
                {
                    "record_type": "single_worker",
                    "mode": "default",
                    "phase": phase,
                    "round": 1,
                    "ok": True,
                    "elapsed_ms": ms,
                    "peak_rss_mib": 60.0,
                    "user_cpu_ms": 100.0,
                    "sys_cpu_ms": 20.0,
                    "executed": ex,
                    "local_hits": hi,
                    "expected_executed": ex,
                    "expected_local_hits": hi,
                    "exec_count_ok": True,
                    "output_verification": {"matched": True},
                    "store_logical_bytes": 2_000_000,
                    "store_physical_bytes": 2_200_000,
                    "store_claims_files": 14,
                    "workspace_local_bytes": 50_000,
                    "quarantined_count": 0,
                    "scratch_bytes": 10_000_000,
                }
            )
            if candidate_supported:
                recs.append(
                    {
                        "record_type": "single_worker",
                        "mode": "local_assurance_validated",
                        "phase": phase,
                        "round": 1,
                        "ok": True,
                        "elapsed_ms": ms + 12.0,
                        "peak_rss_mib": 62.0,
                        "user_cpu_ms": 105.0,
                        "sys_cpu_ms": 20.0,
                        "executed": ex,
                        "local_hits": hi,
                        "expected_executed": ex,
                        "expected_local_hits": hi,
                        "exec_count_ok": True,
                        "output_verification": {"matched": True},
                        "store_logical_bytes": 2_000_000,
                        "store_physical_bytes": 2_200_000,
                        "store_claims_files": 14,
                        "workspace_local_bytes": 50_000,
                        "quarantined_count": 0,
                        "scratch_bytes": 10_000_000,
                    }
                )
        if candidate_supported:
            recs.append(
                {
                    "record_type": "cache_sample_percent",
                    "sample_percent": 25,
                    "round": 1,
                    "ok": True,
                    "elapsed_ms": 180.0,
                    "executed": 3,
                    "local_hits": 11,
                    "output_verification": {"matched": True},
                    "quarantined_count": 0,
                    "scratch_bytes": 10_000_000,
                }
            )
        recs.append(
            {
                "record_type": "operational_probe",
                "probe": "cas_tamper_detection",
                "default": {"old_sha_prefix": "aaaa", "corrupted_sha_prefix": "bbbb", "build_rc": 0, "executed": 0, "local_hits": 14, "detected_or_repaired": False, "served_corrupted_hit": True},
                "local_assurance_validated": (
                    {"old_sha_prefix": "aaaa", "corrupted_sha_prefix": "bbbb", "build_rc": 0, "executed": 1, "local_hits": 13, "detected_or_repaired": True, "served_corrupted_hit": False}
                    if candidate_supported
                    else {"mode": "local_assurance_validated", "status": "unsupported", "reason": "unsupported"}
                ),
            }
        )
        recs.append({"record_type": "run_footer", "total_elapsed_s": 42.0, "scratch_cleaned": True})
        return recs

    def test_baseline_and_candidate_reports_render_honestly(self) -> None:
        s_base = report.summarize_records(self._synthetic_records(candidate_supported=False))
        md_base = report.render_markdown_report(s_base)
        self.assertIn("UNSUPPORTED", md_base)
        self.assertIn("--require-candidate-flags", md_base)
        self.assertEqual(s_base["cache_sample_percent"]["status"], "unsupported")
        self.assertEqual(s_base["local_assurance_validated"]["status"], "unsupported")

        s_cand = report.summarize_records(self._synthetic_records(candidate_supported=True))
        md_cand = report.render_markdown_report(s_cand)
        self.assertEqual(s_cand["cache_sample_percent"]["status"], "supported")
        self.assertEqual(s_cand["local_assurance_validated"]["status"], "supported")
        self.assertIn("`25%`", md_cand)
        self.assertIn("+12.0 ms", md_cand)


class SavedBenchmarkArtifactsAuditTests(unittest.TestCase):
    def test_integrated_measurements_exercise_replay_admission_and_challenges(self) -> None:
        path = DOCS_JSONL.with_name("assurance-candidate.jsonl")
        records = report.load_jsonl(path)
        summary = report.summarize_records(records)
        summary_path = SUMMARIES / "assurance-candidate-summary.json"
        self.assertEqual(summary, json.loads(summary_path.read_text()))
        for artifact in (path, summary_path, path.with_suffix(".md")):
            text = artifact.read_text()
            for prefix in (str(REPO_ROOT.resolve()), "/Users/", "/var/folders/"):
                self.assertNotIn(prefix, text, artifact.name)
        for target, actions in (("//:bundle", 14), ("//:cutoff_bundle", 6)):
            setup = [r for r in records if r["record_type"] == "validation_setup" and r["target"] == target]
            self.assertTrue(setup)
            for check in setup:
                self.assertEqual(check["replicates"], 2)
                self.assertEqual(check["attested"], actions)
        strict = "local_assurance_validated"
        for phase in report.SINGLE_PHASE_ORDER:
            row = summary["single_worker"][strict][phase]
            for key in ("passed", "outputs_verified", "exec_count_verified"):
                self.assertEqual(row[key], row["rounds"], phase)
        for group in summary["concurrency"][strict].values():
            self.assertEqual(set(group), {"1", "3", "6"})
            for row in group.values():
                for key in ("all_ok_rounds", "all_outputs_verified_rounds", "exec_count_verified_rounds"):
                    self.assertEqual(row[key], row["rounds"])
        sampling = summary["cache_sample_percent"]["percents"]
        self.assertEqual(set(sampling), {"10", "25", "100"})
        self.assertEqual(sampling["100"]["total_local_hits"], 0)
        for row in sampling.values():
            self.assertEqual(row["outputs_verified"], row["rounds"])
        tamper = summary["operational_probes"]["cas_tamper_detection"][strict]
        self.assertTrue(tamper["tampered"])
        self.assertTrue(tamper["detected_or_repaired"])
        self.assertFalse(tamper["served_corrupted_hit"])

    def test_saved_assurance_artifacts_are_sanitized_and_complete(self) -> None:
        self.assertTrue(DOCS_SUMMARY.is_file(), "missing assurance-summary.json in preflight.zip")
        self.assertTrue(DOCS_REPORT.is_file(), "missing docs/benchmarks/assurance.md")

        home = str(Path.home())
        repo = str(REPO_ROOT.resolve())
        for artifact in (DOCS_JSONL, DOCS_SUMMARY, DOCS_REPORT):
            text = artifact.read_text(encoding="utf-8")
            self.assertNotIn(home, text, f"host home path leaked in {artifact.name}")
            self.assertNotIn(repo, text, f"absolute repo path leaked in {artifact.name}")
            self.assertNotIn("/var/folders/", text, f"raw macOS tmp path leaked in {artifact.name}")

        records = report.load_jsonl(DOCS_JSONL)
        summary = json.loads(DOCS_SUMMARY.read_text(encoding="utf-8"))

        # Preflight present and all 4 capabilities explicitly reported
        caps = (summary.get("preflight") or {}).get("capabilities") or {}
        for k in preflight.CAPABILITY_KEYS:
            self.assertIn(k, caps)
            self.assertIn(caps[k]["status"], ("supported", "unsupported"))

        # Fresh controls all passed
        ctrls = summary.get("fresh_controls") or {}
        self.assertGreaterEqual(len(ctrls), 5)
        for cname, c in ctrls.items():
            self.assertTrue(c["ok"], f"control {cname} failed")
            self.assertTrue(c["exec_count_ok"], f"control {cname} exec count mismatch")

        # Single-worker all verified against fresh controls
        def_sw = (summary.get("single_worker") or {}).get("default") or {}
        for phase in report.SINGLE_PHASE_ORDER:
            self.assertIn(phase, def_sw, f"missing single_worker phase {phase}")
            row = def_sw[phase]
            self.assertEqual(row["passed"], row["rounds"])
            self.assertEqual(row["outputs_verified"], row["rounds"])
            self.assertEqual(row["exec_count_verified"], row["rounds"])
            self.assertEqual(row["max_quarantined"], 0)

        # Concurrency at 1, 3, 6 workers all verified
        def_conc = (summary.get("concurrency") or {}).get("default") or {}
        for scenario in report.CONCURRENCY_SCENARIO_ORDER:
            self.assertIn(scenario, def_conc, f"missing concurrency scenario {scenario}")
            for w in ("1", "3", "6"):
                self.assertIn(w, def_conc[scenario], f"missing w={w} for {scenario}")
                row = def_conc[scenario][w]
                self.assertEqual(row["all_ok_rounds"], row["rounds"])
                self.assertEqual(row["all_outputs_verified_rounds"], row["rounds"])
                self.assertEqual(row["exec_count_verified_rounds"], row["rounds"])
                self.assertEqual(row["max_quarantined"], 0)

        # Operational probes present
        probes = summary.get("operational_probes") or {}
        self.assertIn("flaky_recheck_quarantine", probes)
        self.assertIn("cas_tamper_detection", probes)
        self.assertIn("claims_gc_hygiene", probes)
        self.assertTrue(probes["flaky_recheck_quarantine"]["recheck_detected_conflict"])
        self.assertGreaterEqual(probes["flaky_recheck_quarantine"]["quarantined_count_after_recheck"], 1)

        # Bounds respected
        peaks = summary.get("resource_peaks") or {}
        self.assertLessEqual(peaks["observed_peak_scratch_mib"], 2048.0)

        # Explicit candidate mode records present (never silently skipped)
        cm_modes = {
            r["mode"] for r in records if r.get("record_type") == "candidate_mode_status"
        }
        self.assertEqual(cm_modes, {"cache_sample_percent", "local_assurance_validated"})


if __name__ == "__main__":
    unittest.main()
