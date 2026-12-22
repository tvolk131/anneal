#!/usr/bin/env python3
"""Offline unit and schema tests for scripts/bench-integrity.

Runs fast with zero network access and zero Rust builds:
- Preflight capability probes and strict no-hidden-skipping enforcement.
- Pure-Python `anneal-tree-v1` manifest decoding and deep CAS on-disk byte
  verification (catching 1-byte size-preserving corruption in single blobs and
  tree members).
- Workload staging, mutators, bounded resource caps (<= 6 workers, <= 2048 MiB
  scratch), and AB/BA paired interleaving.
- Summary aggregation & Markdown report rendering for both single-binary and
  paired baseline-vs-candidate datasets (including `--report-only`).
- Path sanitization and artifact audit when `docs/benchmarks/integrity*` exist.
"""

from __future__ import annotations

import contextlib
import hashlib
import io
import json
import zipfile
import stat
import struct
import shutil
import sys
import tempfile
import unittest
from pathlib import Path

BENCH_DIR = Path(__file__).resolve().parent
REPO_ROOT = BENCH_DIR.parents[1]
if str(BENCH_DIR) not in sys.path:
    sys.path.insert(0, str(BENCH_DIR))

import compare_hits  # noqa: E402
import preflight  # noqa: E402
import report  # noqa: E402
import run as bench_run  # noqa: E402
import runner  # noqa: E402
import workloads  # noqa: E402


def _make_fake_anneal(root: Path, script_body: str) -> Path:
    bin_path = root / "anneal"
    bin_path.write_text(f"#!{shutil.which('sh')}\n" + script_body, encoding="utf-8")
    bin_path.chmod(bin_path.stat().st_mode | stat.S_IXUSR)
    wrapper = root / "anneal-rustc-wrapper"
    wrapper.write_text(f"#!{shutil.which('sh')}\nexit 0\n", encoding="utf-8")
    wrapper.chmod(wrapper.stat().st_mode | stat.S_IXUSR)
    return bin_path


def _encode_tree_manifest(entries: list[dict[str, object]]) -> bytes:
    buf = bytearray(workloads.TREE_MAGIC)
    buf.extend(struct.pack("<Q", len(entries)))
    for e in entries:
        path_b = str(e["path"]).encode("utf-8")
        buf.extend(struct.pack("<Q", len(path_b)))
        buf.extend(path_b)
        kind = e["kind"]
        if kind == "dir":
            buf.append(0)
        elif kind == "file":
            buf.append(1)
            buf.append(1 if e.get("executable") else 0)
            buf.extend(bytes.fromhex(str(e["digest"])))
        elif kind == "symlink":
            buf.append(2)
            tb = str(e["target"]).encode("utf-8")
            buf.extend(struct.pack("<Q", len(tb)))
            buf.extend(tb)
    return bytes(buf)


def _write_cas_blob(store_dir: Path, data: bytes) -> str:
    digest = hashlib.sha256(data).hexdigest()
    p = workloads.cas_blob_path(store_dir, digest)
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_bytes(data)
    return digest


class PreflightContractTests(unittest.TestCase):
    def test_unsupported_candidate_flags_explicitly_reported_and_gated(self) -> None:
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
  if [ "$prev" = "cache" ] && [ "$a" = "--help" ]; then printf "Commands:\\n  stats  Show stats\\n  gc     Run gc\\n"; exit 0; fi
  if [ "$a" = "--help" ]; then echo "Usage: anneal [OPTIONS] --recheck-cache"; exit 0; fi
  if [ "$a" = "--cache-sample-percent" ]; then echo "error: unexpected argument '--cache-sample-percent'" >&2; exit 2; fi
  if [ "$a" = "--local-assurance" ]; then echo "error: unexpected argument '--local-assurance'" >&2; exit 2; fi
  if [ "$a" = "--recheck-cache" ]; then mode="recheck"; fi
  if [ "$prev" = "--store-dir" ]; then store="$a"; fi
  prev="$a"
done
mkdir -p "$store"
if [ "$mode" = "recheck" ]; then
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
            pf = preflight.run_preflight(anneal_bin=fake, repo_root=REPO_ROOT, role="baseline")
            caps = pf["capabilities"]
            self.assertEqual(caps["baseline"]["status"], "supported")
            self.assertEqual(caps["tree_outputs"]["status"], "supported")
            self.assertEqual(caps["recheck_cache"]["status"], "supported")
            self.assertEqual(caps["cache_sample_percent"]["status"], "unsupported")
            self.assertEqual(caps["local_assurance_validated"]["status"], "unsupported")
            self.assertEqual(pf["cli_flags"]["cache_subcommands"], ["gc", "stats"])

            # Gate fails non-zero when candidate flags required
            out_buf = io.StringIO()
            err_buf = io.StringIO()
            with contextlib.redirect_stdout(out_buf), contextlib.redirect_stderr(err_buf):
                rc = bench_run.main(
                    ["--baseline", str(fake), "--preflight-only", "--require-candidate-flags"]
                )
            self.assertEqual(rc, 2)
            self.assertIn("--cache-sample-percent", err_buf.getvalue())
            self.assertIn("--local-assurance validated", err_buf.getvalue())

    def test_noop_sample_flag_rejected_and_integrity_flags_discovered(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            fake = _make_fake_anneal(
                root,
                """
store=""
prev=""
recheck=0
for a in "$@"; do
  if [ "$a" = "--version" ]; then echo "anneal 0.1.0-broken"; exit 0; fi
  if [ "$prev" = "cache" ] && [ "$a" = "--help" ]; then printf "Commands:\\n  gc      Run gc\\n  verify  Verify CAS\\n"; exit 0; fi
  if [ "$a" = "--help" ]; then echo "Usage: --recheck-cache --cache-sample-percent --local-assurance --cas-verify"; exit 0; fi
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
  echo '{"version":1,"ok":true,"summary":{"executed":0,"local_hits":1,"remote_hits":0,"skipped":0}}'
else
  touch "$store/.warm"
  echo '{"version":1,"ok":true,"summary":{"executed":1,"local_hits":0,"remote_hits":0,"skipped":0}}'
fi
""",
            )
            pf = preflight.run_preflight(anneal_bin=fake, repo_root=REPO_ROOT, role="candidate")
            self.assertEqual(pf["capabilities"]["cache_sample_percent"]["status"], "unsupported")
            self.assertIn("--cas-verify", pf["cli_flags"]["integrity_flags"])
            self.assertIn("verify", pf["cli_flags"]["cache_subcommands"])


class TreeManifestAndCasVerificationTests(unittest.TestCase):
    def test_tree_manifest_roundtrip_and_deep_cas_corruption_detection(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            store = Path(td) / "store"
            f1_digest = _write_cas_blob(store, b"member-one-payload")
            f2_digest = _write_cas_blob(store, b"member-two-payload")
            entries = [
                {"path": "sub", "kind": "dir"},
                {"path": "sub/a.bin", "kind": "file", "executable": False, "digest": f1_digest},
                {"path": "sub/b.sh", "kind": "file", "executable": True, "digest": f2_digest},
                {"path": "sub/link", "kind": "symlink", "target": "a.bin"},
            ]
            manifest_bytes = _encode_tree_manifest(entries)
            decoded = workloads.decode_tree_manifest(manifest_bytes)
            self.assertEqual(decoded, entries)

            tree_digest = _write_cas_blob(store, manifest_bytes)
            single_digest = _write_cas_blob(store, b"large-file-payload-123456")

            outputs = [
                {"path": "processed", "kind": "tree", "digest": tree_digest, "bytes": None},
                {"path": "large_out.bin", "kind": "file", "digest": single_digest, "bytes": 25},
            ]
            # Clean store passes deep CAS byte verification
            v_ok = workloads.verify_cas_outputs_on_disk(store, outputs)
            self.assertTrue(v_ok["disk_blobs_ok"])
            self.assertEqual(v_ok["checked_output_blobs"], 2)
            self.assertEqual(v_ok["checked_tree_member_blobs"], 2)

            # Corrupt 1 byte inside tree member `sub/a.bin` preserving size -> MUST FAIL!
            member_blob = workloads.cas_blob_path(store, f1_digest)
            old_sha, new_sha = workloads.flip_one_byte_preserving_size(member_blob)
            self.assertNotEqual(old_sha, new_sha)
            v_bad = workloads.verify_cas_outputs_on_disk(store, outputs)
            self.assertFalse(v_bad["disk_blobs_ok"])
            self.assertEqual(len(v_bad["corrupt_blobs"]), 1)
            self.assertIn("processed/sub/a.bin", v_bad["corrupt_blobs"][0])

    def test_corrupt_tree_manifest_header_raises(self) -> None:
        with self.assertRaisesRegex(ValueError, "header"):
            workloads.decode_tree_manifest(b"not-a-tree-manifest")


class WorkloadBoundsAndInterleavingTests(unittest.TestCase):
    def test_warm_comparison_keeps_workloads_and_worker_counts_separate(self):
        rows = [
            dict(workers=n, target=target, role=role, wall_ms=offset + n + t, cpu_ms=offset + 2 * n + t)
            for n in (1, 6)
            for target, t in (("tree", 0), ("large", 20))
            for role, offsets in (("baseline", [1, 3]), ("candidate", [2, 6]))
            for offset in offsets
        ]
        cases = compare_hits.summarize(rows)
        self.assertEqual(len(cases), 4)
        tree = next(row for row in cases if row["workers"] == 6 and row["target"] == "tree")
        self.assertEqual(tree["baseline_wall_ms"], 8)
        self.assertEqual(tree["candidate_cpu_ms"], 16)

    def test_stage_workspace_and_mutators(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            ws = Path(td) / "ws"
            workloads.stage_integrity_workspace(
                ws, large_file_mib=2, tree_files=32, tree_out_files=16
            )
            build_text = (ws / "BUILD.anneal").read_text(encoding="utf-8")
            self.assertIn('name = "large_bundle"', build_text)
            self.assertIn('name = "asset_tree"', build_text)
            self.assertIn('out_dirs = ["assets"]', build_text)
            self.assertIn('name = "tree_bundle"', build_text)
            self.assertIn('name = "mixed_bundle"', build_text)
            self.assertTrue((ws / ".git").is_dir())

            workloads.apply_large_leaf_edit(ws, revision=5)
            self.assertIn("rev=5", (ws / "large_leaf.txt").read_text(encoding="utf-8"))
            workloads.apply_tree_leaf_edit(ws, revision=7)
            self.assertIn("rev=7", (ws / "tree_leaf.txt").read_text(encoding="utf-8"))
            workloads.apply_shard_edit(ws, shard_idx=2, revision=12)
            self.assertIn("rev=12", (ws / "shard_2.txt").read_text(encoding="utf-8"))

    def test_bounds_enforced_in_cli_and_scratch_check(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / "data.bin").write_bytes(b"a" * 4096)
            self.assertGreaterEqual(workloads.check_scratch_budget(root, 8192), 4096)
            with self.assertRaisesRegex(RuntimeError, "Scratch disk cap exceeded"):
                workloads.check_scratch_budget(root, 1024)

        with contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit) as cm1:
                bench_run.main(["--workers", "1,7"])
            self.assertNotEqual(cm1.exception.code, 0)

            with self.assertRaises(SystemExit) as cm2:
                bench_run.main(["--max-scratch-mib", "3000"])
            self.assertNotEqual(cm2.exception.code, 0)

    def test_paired_ab_ba_interleaving_and_cross_binary_check(self) -> None:
        bins = [("baseline", Path("/a")), ("candidate", Path("/b"))]
        self.assertEqual([r for r, _ in runner.interleaved_binaries(bins, 1)], ["baseline", "candidate"])
        self.assertEqual([r for r, _ in runner.interleaved_binaries(bins, 2)], ["candidate", "baseline"])
        self.assertEqual([r for r, _ in runner.interleaved_binaries(bins, 3)], ["baseline", "candidate"])

        ok_chk = runner.check_cross_binary_controls(
            {
                "baseline": {"v1": {"outputs": {"a": "111"}}},
                "candidate": {"v1": {"outputs": {"a": "111"}}},
            },
            REPO_ROOT,
        )
        self.assertIsNotNone(ok_chk)
        self.assertTrue(ok_chk["all_matched"])

        bad_chk = runner.check_cross_binary_controls(
            {
                "baseline": {"v1": {"outputs": {"a": "111"}}},
                "candidate": {"v1": {"outputs": {"a": "222"}}},
            },
            REPO_ROOT,
        )
        self.assertIsNotNone(bad_chk)
        self.assertFalse(bad_chk["all_matched"])
        self.assertEqual(len(bad_chk["mismatches"]), 1)

    def test_path_sanitization(self) -> None:
        home = str(Path.home())
        raw = f"repo={REPO_ROOT}/target/assurance/anneal home={home}/foo tmp=/private/var/folders/ab/cd/T/x"
        clean = preflight.sanitize_text(raw, REPO_ROOT)
        self.assertNotIn(str(REPO_ROOT), clean)
        self.assertNotIn(home, clean)
        self.assertNotIn("/var/folders/", clean)
        self.assertIn("<repo>/target/assurance/anneal", clean)
        self.assertIn("<home>/foo", clean)
        self.assertIn("<tmp>", clean)


class PairedReportAndCliTests(unittest.TestCase):
    def test_paired_summary_and_markdown_report_only_roundtrip(self) -> None:
        records = [
            {
                "record_type": "preflight",
                "role": "baseline",
                "host": {"platform": "test-os", "machine": "arm64", "cpu_count": 8, "loadavg": [1.0, 1.0, 1.0]},
                "binary": {"path": "<repo>/target/assurance/anneal", "version": "anneal 0.0.0", "sha256": "a" * 64},
                "cli_flags": {"integrity_flags": [], "cache_subcommands": ["gc", "stats"]},
                "capabilities": {k: {"status": "supported", "probe_rc": 0, "reason": "ok"} for k in preflight.CAPABILITY_KEYS},
            },
            {
                "record_type": "preflight",
                "role": "candidate",
                "host": {"platform": "test-os", "machine": "arm64", "cpu_count": 8, "loadavg": [1.0, 1.0, 1.0]},
                "binary": {"path": "<repo>/target/integrity/anneal", "version": "anneal 0.1.0", "sha256": "b" * 64},
                "cli_flags": {"integrity_flags": ["--verify-cas"], "cache_subcommands": ["gc", "stats", "verify"]},
                "capabilities": {k: {"status": "supported", "probe_rc": 0, "reason": "ok"} for k in preflight.CAPABILITY_KEYS},
            },
            {
                "record_type": "run_config",
                "paired": True,
                "roles": ["baseline", "candidate"],
                "workers": [1, 3, 6],
                "large_file_mib": 24,
                "tree_files": 1024,
                "tree_out_files": 256,
                "max_scratch_mib": 1536,
            },
            {
                "record_type": "cross_binary_control_check",
                "variants_checked": 4,
                "all_matched": True,
                "mismatches": [],
            },
            {
                "record_type": "single_worker",
                "role": "baseline",
                "mode": "default",
                "workload": "large_file",
                "phase": "warm",
                "round": 1,
                "ok": True,
                "elapsed_ms": 30.0,
                "peak_rss_mib": 25.0,
                "user_cpu_ms": 10.0,
                "sys_cpu_ms": 5.0,
                "executed": 0,
                "local_hits": 3,
                "expected_executed": 0,
                "expected_local_hits": 3,
                "exec_count_ok": True,
                "output_verification": {"matched": True, "disk_blobs_ok": True},
                "store_logical_bytes": 75 * 1024 * 1024,
                "store_physical_bytes": 75 * 1024 * 1024,
                "store_claims_files": 3,
                "quarantined_count": 0,
                "scratch_bytes": 100 * 1024 * 1024,
            },
            {
                "record_type": "single_worker",
                "role": "candidate",
                "mode": "default",
                "workload": "large_file",
                "phase": "warm",
                "round": 1,
                "ok": True,
                "elapsed_ms": 54.0,
                "peak_rss_mib": 26.0,
                "user_cpu_ms": 30.0,
                "sys_cpu_ms": 8.0,
                "executed": 0,
                "local_hits": 3,
                "expected_executed": 0,
                "expected_local_hits": 3,
                "exec_count_ok": True,
                "output_verification": {"matched": True, "disk_blobs_ok": True},
                "store_logical_bytes": 75 * 1024 * 1024,
                "store_physical_bytes": 75 * 1024 * 1024,
                "store_claims_files": 3,
                "quarantined_count": 0,
                "scratch_bytes": 100 * 1024 * 1024,
            },
            {
                "record_type": "corruption_probe",
                "role": "baseline",
                "mode": "default",
                "probe": "corrupt_large_output_blob",
                "status": "measured",
                "outcome": "silent_corruption",
                "detected": False,
                "attempt1_elapsed_ms": 28.0,
                "recovery_elapsed_ms": None,
            },
            {
                "record_type": "corruption_probe",
                "role": "candidate",
                "mode": "default",
                "probe": "corrupt_large_output_blob",
                "status": "measured",
                "outcome": "auto_recovered_in_place",
                "detected": True,
                "attempt1_elapsed_ms": 290.0,
                "recovery_elapsed_ms": 290.0,
            },
            {"record_type": "run_footer", "total_elapsed_s": 42.5, "scratch_cleaned": True},
        ]

        summary = report.summarize_records(records)
        self.assertTrue(summary["paired"])
        delta = summary["single_worker_paired"]["default"]["large_file"]["warm"]
        self.assertEqual(delta["delta_ms"], 24.0)
        self.assertEqual(delta["delta_pct"], 80.0)
        self.assertEqual(delta["ratio"], 1.8)

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            jl = root / "in.jsonl"
            sj = root / "sum.json"
            md = root / "rep.md"
            bench_run.write_jsonl(jl, records)
            with contextlib.redirect_stdout(io.StringIO()):
                rc = bench_run.main(
                    ["--report-only", "--jsonl", str(jl), "--summary-json", str(sj), "--report-md", str(md)]
                )
            self.assertEqual(rc, 0)
            md_text = md.read_text(encoding="utf-8")
            self.assertIn("Paired CAS Hash-on-Use Integrity Benchmarks", md_text)
            self.assertIn("+24.0 ms (+80.0%, 1.80x)", md_text)
            self.assertIn("SILENT_CORRUPTION", md_text)
            self.assertIn("auto_recovered_in_place", md_text)


class GeneratedArtifactsAuditTests(unittest.TestCase):
    def test_verified_warm_comparisons(self) -> None:
        directory = zipfile.Path(REPO_ROOT / "docs/benchmarks/preflight.zip")
        controls = None
        for stem in ("macos-release", "macos-debug", "linux-debug", "linux-repeat"):
            text = (directory / f"verification-{stem}.json").read_text(encoding="utf-8")
            self.assertNotIn("/Users/", text)
            self.assertNotIn("/var/folders/", text)
            run = json.loads(text)
            if controls is None:
                controls = run["controls"]
            self.assertEqual(run["controls"], controls)
            self.assertNotEqual(run["binaries"]["baseline"], run["binaries"]["candidate"])
            self.assertEqual(run["medians"], compare_hits.summarize(run["samples"]))
            expected = [
                (n, target, r, role)
                for n in (1, 6)
                for target, _, _ in compare_hits.CASES
                for r in range(1, run["rounds"] + 1)
                for role in (("baseline", "candidate") if r % 2 else ("candidate", "baseline"))
            ]
            self.assertEqual(
                [(s["workers"], s["target"], s["round"], s["role"]) for s in run["samples"]],
                expected,
            )
            if stem == "macos-release":
                faults = json.loads((directory / "verification-recovery.json").read_text())
                self.assertEqual(faults["sha256"], run["binaries"]["candidate"])
                probes = faults["probes"]
                self.assertEqual(len({(r["mode"], r["probe"]) for r in probes}), 17)
                for probe in probes:
                    self.assertEqual(probe["outcome"], "auto_recovered_in_place")
                    self.assertFalse(probe["served_corrupted_hit"])
                    self.assertEqual(probe["post_attempt1_blob_sha_prefix"], probe["old_sha_prefix"])
                    if "workers" in probe:
                        self.assertEqual(probe["verified_workers"], probe["workers"])
                    else:
                        self.assertTrue(probe["post_recovery_verified"])
                        self.assertTrue(probe["post_recovery_warm_ok"])

    def test_paired_reports_recover_all_injected_faults(self) -> None:
        for stem in ("integrity-paired", "integrity"):
            path = REPO_ROOT / "docs" / "benchmarks" / f"{stem}.jsonl"
            rows = [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]
            probes = [r for r in rows if r.get("role") == "candidate" and r["record_type"] == "corruption_probe"]
            self.assertEqual(len({(r["mode"], r["probe"]) for r in probes}), 17)
            for r in probes:
                with self.subTest(report=stem, mode=r["mode"], probe=r["probe"]):
                    self.assertTrue(r["auto_recovered"])
                    self.assertFalse(r["served_corrupted_hit"])
                    self.assertEqual(r["post_attempt1_blob_sha_prefix"], r["old_sha_prefix"])
                    if "workers" in r:
                        self.assertEqual(r["verified_workers"], r["workers"])
                    else:
                        self.assertTrue(r["post_recovery_verified"])
                        self.assertTrue(r["post_recovery_warm_ok"])

    def test_generated_integrity_docs_sanitized_and_bounded(self) -> None:
        home = str(Path.home())
        repo = str(REPO_ROOT.resolve())
        docs_dir = REPO_ROOT / "docs" / "benchmarks"
        for stem in ("integrity-baseline", "integrity-paired", "integrity"):
            jl = docs_dir / f"{stem}.jsonl"
            sj = zipfile.Path(docs_dir / "preflight.zip") / f"{stem}-summary.json"
            md = docs_dir / f"{stem}.md"
            for p in (jl, sj, md):
                self.assertTrue(p.is_file(), f"Missing companion artifact {p}")
                text = p.read_text(encoding="utf-8")
                self.assertNotIn(repo, text, f"Absolute repo path leaked in {p.name}")
                if home and home != "/":
                    self.assertNotIn(home, text, f"Home path leaked in {p.name}")
                self.assertNotIn("/var/folders/", text, f"Temp path leaked in {p.name}")
            summary = json.loads(sj.read_text(encoding="utf-8"))
            peaks = summary["resource_peaks"]
            self.assertLessEqual(peaks["max_scratch_cap_mib"], 2048)
            self.assertLessEqual(peaks["observed_peak_scratch_mib"], peaks["max_scratch_cap_mib"])
            for w in summary["run_config"]["workers"]:
                self.assertLessEqual(w, runner.MAX_ALLOWED_WORKERS)


if __name__ == "__main__":
    unittest.main()
