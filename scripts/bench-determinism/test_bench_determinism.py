#!/usr/bin/env python3
"""Offline unit and regression tests for scripts/bench-determinism.

Runs quickly without network access or building Rust binaries:
- Validates catalog & pinned upstream scenarios for `unified`, `lz4`, `click`.
- Tests explicit preflight refusal when:
  * binary lacks `--execution-policy` flag (refuses silent ANNEAL_EXECUTION_POLICY fallback),
  * binary accepts `--execution-policy normalized` but fails to set normalized env,
  * binary handles direct `--execution-policy normalized` but fails `anneal scenario` forwarding,
  * Hermit is requested on non-Linux-x86_64 host (Darwin arm64).
- Tests paired interleaving (AB / BA), paired delta gating (no fake deltas for unsupported),
  temporary disk cap enforcement, scratch cleanup hygiene, and path sanitization.
- Runs a fast offline `native` vs `native-normalized` smoke check on `api-client` and `c-repro`
  if native tools are present.
- Validates saved `docs/benchmarks/determinism.jsonl`, `determinism-summary.json`,
  and `determinism.md` when present (no host path leaks, valid preflight record,
  matching fixture SHA-256 hashes, honest unsupported-strategy reporting).
"""

from __future__ import annotations

import contextlib
import io
import json
import zipfile
import os
import platform
import stat
import shutil
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

BENCH_DIR = Path(__file__).resolve().parent
REPO_ROOT = BENCH_DIR.parents[1]
if str(BENCH_DIR) not in sys.path:
    sys.path.insert(0, str(BENCH_DIR))

import offline_workflows  # noqa: E402
import preflight  # noqa: E402
import report  # noqa: E402
import run as bench_run  # noqa: E402
import upstream_scenarios  # noqa: E402

DOCS_JSONL = REPO_ROOT / "docs" / "benchmarks" / "determinism.jsonl"
DOCS_SUMMARY = zipfile.Path(REPO_ROOT / "docs/benchmarks/preflight.zip") / "determinism-summary.json"
DOCS_REPORT = REPO_ROOT / "docs" / "benchmarks" / "determinism.md"


def _make_fake_anneal(root: Path, script_body: str) -> Path:
    bin_path = root / "anneal"
    bin_path.write_text(f"#!{shutil.which('sh')}\n" + script_body, encoding="utf-8")
    bin_path.chmod(bin_path.stat().st_mode | stat.S_IXUSR)
    wrapper = root / "anneal-rustc-wrapper"
    wrapper.write_text(f"#!{shutil.which('sh')}\nexit 0\n", encoding="utf-8")
    wrapper.chmod(wrapper.stat().st_mode | stat.S_IXUSR)
    return bin_path


class UpstreamCatalogValidationTests(unittest.TestCase):
    def test_selected_quick_projects_pinned_and_valid(self) -> None:
        entries, pins, hashes = upstream_scenarios.load_selected_entries(
            REPO_ROOT, ["unified", "lz4", "click"]
        )
        self.assertEqual([e["id"] for e in entries], ["unified", "lz4", "click"])
        self.assertIn("unified_11_0_5", pins)
        self.assertIn("lz4_1_10_0", pins)
        self.assertIn("click_8_1_8", pins)
        self.assertIn("scripts/fixtures/corpus/catalog.toml", hashes)
        self.assertIn("scripts/fixtures/corpus/scenarios/unified.toml", hashes)
        self.assertIn("scripts/fixtures/corpus/scenarios/lz4.toml", hashes)
        self.assertIn("scripts/fixtures/corpus/scenarios/click.toml", hashes)

    def test_unknown_project_rejected(self) -> None:
        with self.assertRaisesRegex(ValueError, "Unknown corpus project"):
            upstream_scenarios.load_selected_entries(REPO_ROOT, ["not-a-real-project"])


class PreflightRefusalTests(unittest.TestCase):
    def test_binary_without_execution_policy_flag_refused(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            manifest = root / "manifest.json"
            manifest.write_text("{}", encoding="utf-8")
            fake = _make_fake_anneal(
                root,
                """
for a in "$@"; do
  if [ "$a" = "--version" ]; then echo "anneal 0.0.0-old"; exit 0; fi
  if [ "$a" = "--help" ]; then echo "Usage: anneal [OPTIONS] <COMMAND>"; exit 0; fi
done
# Simulate build --out writing non-normalized env, and scenario returning ok
prev=""
out=""
for a in "$@"; do
  if [ "$prev" = "--out" ]; then out="$a"; fi
  prev="$a"
done
if [ -n "$out" ]; then
  printf 'SOURCE_DATE_EPOCH=\\nTZ=UTC\\nLC_ALL=C.UTF-8\\nLANG=C.UTF-8\\nZERO_AR_DATE=\\n' > "$out"
  exit 0
fi
echo '{"ok":true,"steps":[]}'
exit 0
""",
            )
            with mock.patch.dict(os.environ, {"ANNEAL_TOOLCHAIN_MANIFEST": str(manifest)}):
                pf = preflight.run_preflight(
                    anneal_bin=fake,
                    repo_root=REPO_ROOT,
                    scratch_root=root / "scratch",
                    probe_scenario_forwarding=True,
                )

            self.assertFalse(pf["binary"]["cli_has_execution_policy_flag"])
            self.assertEqual(pf["strategies"]["anneal-baseline"]["status"], "supported")
            for pol in ("anneal-standard", "anneal-normalized", "anneal-hermit"):
                self.assertEqual(pf["strategies"][pol]["status"], "unsupported")
                self.assertIn("does not support `--execution-policy`", pf["strategies"][pol]["reason"])

            # Without --allow-baseline-fallback, auto mode MUST refuse
            _off, _up, errs = bench_run.resolve_strategies(
                requested="auto",
                preflight=pf,
                want_upstream=True,
                want_offline=True,
                allow_baseline_fallback=False,
                require_paired_policies=False,
            )
            self.assertTrue(errs)
            self.assertIn("Refusing to silently fall back", errs[0])

            # With --require-paired-policies, MUST fail even if baseline fallback enabled
            _off2, _up2, errs2 = bench_run.resolve_strategies(
                requested="auto",
                preflight=pf,
                want_upstream=True,
                want_offline=True,
                allow_baseline_fallback=True,
                require_paired_policies=True,
            )
            self.assertGreaterEqual(len(errs2), 2)

            # With explicit --allow-baseline-fallback (no --require-paired-policies),
            # runs clearly labeled anneal-baseline + independent native strategies
            off3, up3, errs3 = bench_run.resolve_strategies(
                requested="auto",
                preflight=pf,
                want_upstream=True,
                want_offline=True,
                allow_baseline_fallback=True,
                require_paired_policies=False,
            )
            self.assertEqual(errs3, [])
            self.assertIn("anneal-baseline", off3)
            self.assertEqual(up3, ["anneal-baseline"])
            self.assertNotIn("anneal-normalized", off3)

    def test_binary_with_flag_but_broken_normalized_env_refused(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            manifest = root / "manifest.json"
            manifest.write_text("{}", encoding="utf-8")
            fake = _make_fake_anneal(
                root,
                """
for a in "$@"; do
  if [ "$a" = "--version" ]; then echo "anneal 0.0.0-broken-norm"; exit 0; fi
  if [ "$a" = "--help" ]; then echo "  --execution-policy <POLICY>"; exit 0; fi
done
prev=""
out=""
for a in "$@"; do
  if [ "$prev" = "--out" ]; then out="$a"; fi
  prev="$a"
done
if [ -n "$out" ]; then
  # Bug: forgets to inject SOURCE_DATE_EPOCH and ZERO_AR_DATE even when normalized!
  printf 'SOURCE_DATE_EPOCH=\\nTZ=UTC\\nLC_ALL=C.UTF-8\\nLANG=C.UTF-8\\nZERO_AR_DATE=\\n' > "$out"
  exit 0
fi
echo '{"ok":true,"steps":[]}'
exit 0
""",
            )
            with mock.patch.dict(os.environ, {"ANNEAL_TOOLCHAIN_MANIFEST": str(manifest)}):
                pf = preflight.run_preflight(
                    anneal_bin=fake,
                    repo_root=REPO_ROOT,
                    scratch_root=root / "scratch",
                    probe_scenario_forwarding=True,
                )

            self.assertEqual(pf["strategies"]["anneal-standard"]["status"], "supported")
            self.assertEqual(pf["strategies"]["anneal-normalized"]["status"], "unsupported")
            self.assertIn(
                "did not observe expected normalized env",
                pf["strategies"]["anneal-normalized"]["reason"],
            )

    def test_binary_with_direct_normalized_but_broken_scenario_forwarding_caught(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            manifest = root / "manifest.json"
            manifest.write_text("{}", encoding="utf-8")
            fake = _make_fake_anneal(
                root,
                """
pol=""
prev=""
out=""
is_scenario=0
for a in "$@"; do
  if [ "$a" = "--version" ]; then echo "anneal 0.0.0-no-fwd"; exit 0; fi
  if [ "$a" = "--help" ]; then echo "  --execution-policy <POLICY>"; exit 0; fi
  if [ "$prev" = "--execution-policy" ]; then pol="$a"; fi
  if [ "$prev" = "--out" ]; then out="$a"; fi
  if [ "$a" = "scenario" ]; then is_scenario=1; fi
  prev="$a"
done
if [ "$pol" = "hermit" ]; then
  echo "error: hermit unavailable on this host" >&2
  exit 2
fi
if [ -n "$out" ]; then
  if [ "$pol" = "normalized" ]; then
    printf 'SOURCE_DATE_EPOCH=946684800\\nTZ=UTC\\nLC_ALL=C.UTF-8\\nLANG=C.UTF-8\\nZERO_AR_DATE=1\\n' > "$out"
  else
    printf 'SOURCE_DATE_EPOCH=\\nTZ=UTC\\nLC_ALL=C.UTF-8\\nLANG=C.UTF-8\\nZERO_AR_DATE=\\n' > "$out"
  fi
  exit 0
fi
if [ "$is_scenario" = "1" ]; then
  if [ "$pol" = "normalized" ]; then
    echo '{"ok":false,"steps":[{"mismatches":["SOURCE_DATE_EPOCH missing inside scenario child verify"]}]}'
    exit 1
  fi
  echo '{"ok":true,"steps":[]}'
  exit 0
fi
exit 0
""",
            )
            with mock.patch.dict(os.environ, {"ANNEAL_TOOLCHAIN_MANIFEST": str(manifest)}):
                pf = preflight.run_preflight(
                    anneal_bin=fake,
                    repo_root=REPO_ROOT,
                    scratch_root=root / "scratch",
                    probe_scenario_forwarding=True,
                )

            norm = pf["strategies"]["anneal-normalized"]
            self.assertTrue(norm["direct_supported"])
            self.assertFalse(norm["scenario_supported"])
            self.assertIn("did not forward normalized env", norm["reason"])

            # Must refuse paired upstream benchmark when scenario forwarding fails!
            _off, _up, errs = bench_run.resolve_strategies(
                requested="auto",
                preflight=pf,
                want_upstream=True,
                want_offline=True,
                allow_baseline_fallback=False,
                require_paired_policies=True,
            )
            self.assertTrue(errs)
            self.assertIn("forwarding", errs[0])


class HarnessMechanicsTests(unittest.TestCase):
    def test_interleaved_order_alternates(self) -> None:
        strats = ["anneal-standard", "anneal-normalized"]
        self.assertEqual(offline_workflows.interleaved_order(strats, 1), ["anneal-standard", "anneal-normalized"])
        self.assertEqual(offline_workflows.interleaved_order(strats, 2), ["anneal-normalized", "anneal-standard"])
        self.assertEqual(offline_workflows.interleaved_order(strats, 3), ["anneal-standard", "anneal-normalized"])

    def test_sanitize_removes_repo_and_home_paths(self) -> None:
        home = str(Path.home())
        sample = {
            "path": f"{REPO_ROOT}/target/bench-determinism/tmp",
            "nested": [f"{home}/.cache/test"],
        }
        cleaned = preflight.sanitize_obj(sample, REPO_ROOT)
        text = json.dumps(cleaned)
        self.assertNotIn(str(REPO_ROOT), text)
        if home != "/":
            self.assertNotIn(home, text)
        self.assertIn("<repo>", text)

    def test_disk_cap_enforcement_and_scratch_cleanup(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            scratch = root / "scratch"
            scratch.mkdir()
            keep_marker = scratch / "sibling-keep.txt"
            keep_marker.write_text("keep", encoding="utf-8")

            # Fake anneal writes a 2 MiB file inside TMPDIR and sleeps briefly
            fake = _make_fake_anneal(
                root,
                """
dd if=/dev/zero of="$TMPDIR/big.bin" bs=1048576 count=2 2>/dev/null
sleep 0.6
echo '{"ok":true,"steps":[]}'
""",
            )
            entries, pins, _ = upstream_scenarios.load_selected_entries(REPO_ROOT, ["lz4"])
            rec = upstream_scenarios.run_single_upstream_trial(
                entry=entries[0],
                pins=pins,
                strategy="anneal-standard",
                round_idx=1,
                order_index=0,
                anneal_bin=fake,
                repo_root=REPO_ROOT,
                scratch_root=scratch,
                timeout_s=15,
                max_temp_mib=1,
            )
            self.assertTrue(rec["disk_cap_exceeded"])
            self.assertFalse(rec["ok"])
            self.assertGreaterEqual(rec["peak_scratch_bytes"], 2 * 1024 * 1024)
            # Caller's sibling file must survive cleanup; trial tempdir must be gone
            self.assertEqual(list(scratch.iterdir()), [keep_marker])
            self.assertEqual(keep_marker.read_text(encoding="utf-8"), "keep")

    def test_report_refuses_paired_delta_when_normalized_unsupported(self) -> None:
        records = [
            {
                "record_type": "benchmark_metadata",
                "version": 1,
                "max_temp_mib": 1024,
            },
            {
                "record_type": "preflight",
                "version": 1,
                "host": {"platform": "macOS-arm64", "machine": "arm64", "cpu_count": 14},
                "binary": {"binary_rel": "target/debug/anneal", "version": "anneal 0.0.0"},
                "strategies": {
                    "anneal-standard": {"status": "supported", "direct_supported": True, "scenario_supported": True, "reason": "ok"},
                    "anneal-normalized": {"status": "unsupported", "direct_supported": False, "scenario_supported": False, "reason": "unsupported"},
                    "anneal-hermit": {"status": "unsupported", "direct_supported": False, "scenario_supported": False, "reason": "unavailable on arm64 Mac"},
                },
            },
            {
                "record_type": "upstream_trial",
                "project": "lz4",
                "upstream": "lz4/lz4",
                "ref": "v1.10.0",
                "languages": ["c"],
                "rules": ["genrule", "command_test"],
                "scenario": "scripts/fixtures/corpus/scenarios/lz4.toml",
                "strategy": "anneal-standard",
                "round": 1,
                "ok": True,
                "exit_code": 0,
                "wall_ms": 5000,
                "outer_wall_ms": 5100,
                "baseline_wall_ms": 1500,
                "fault_wall_ms": 1200,
                "warm_wall_ms": 900,
                "clean_wall_ms": 1400,
                "baseline_cases": 7,
                "warm_local_hits": 2,
                "clean_executed": 4,
                "clean_output_digests": {"genrule //:lz4_cli": {"lz4": "abc"}},
                "warm_output_digests": {"genrule //:lz4_cli": {"lz4": "abc"}},
                "peak_scratch_bytes": 1024 * 1024,
            },
        ]
        summary = report.summarize_records(records)
        self.assertFalse(summary["paired_policies_executed"])
        self.assertIsNone(summary["upstream"]["lz4"]["paired_normalized_vs_standard"])
        md = report.render_markdown_report(summary)
        self.assertIn("UNSUPPORTED", md)
        self.assertIn("No paired `anneal-normalized` vs `anneal-standard` delta table", md)


class OfflineNativeSmokeTests(unittest.TestCase):
    def test_native_and_native_normalized_offline_c_repro(self) -> None:
        nt = preflight.probe_native_tools()
        if not nt["supported"]:
            self.skipTest(nt["reason"])
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            recs = offline_workflows.run_cross_env_repro_probe(
                strategies=["native", "native-normalized"],
                anneal_bin=root / "unused",
                repo_root=REPO_ROOT,
                scratch_root=root / "scratch",
            )
            by_s = {r["strategy"]: r for r in recs}
            self.assertTrue(by_s["native"]["ok"])
            self.assertTrue(by_s["native-normalized"]["ok"])
            # Native without normalization diverges across >1.1s + TZ/LC_ALL change
            self.assertFalse(by_s["native"]["cooperative_all_match"])
            # Native with cooperative normalization matches all 4 cooperative outputs
            self.assertTrue(by_s["native-normalized"]["cooperative_all_match"])
            # Uncooperative wall-clock (`time.time_ns()`) still diverges
            self.assertFalse(by_s["native-normalized"]["uncooperative_clock_match"])


class SavedArtifactsValidationTests(unittest.TestCase):
    def test_saved_determinism_artifacts_if_present(self) -> None:
        self.assertTrue(DOCS_JSONL.is_file())
        raw_text = DOCS_JSONL.read_text(encoding="utf-8")
        self.assertNotIn("/Users/", raw_text)
        records = report.load_jsonl(DOCS_JSONL)
        rec_types = [r.get("record_type") for r in records]
        self.assertIn("benchmark_metadata", rec_types)
        self.assertIn("preflight", rec_types)

        pf = next(r for r in records if r.get("record_type") == "preflight")
        meta = next(r for r in records if r.get("record_type") == "benchmark_metadata")

        # On macOS arm64, Hermit MUST be recorded as unsupported (never fabricated)
        if pf["host"].get("system") == "Darwin" and pf["host"].get("machine") == "arm64":
            self.assertEqual(pf["strategies"]["anneal-hermit"]["status"], "unsupported")

        # Validate fixture hashes match checked-in corpus files if upstream projects ran
        if meta.get("projects"):
            _e, _p, expected_hashes = upstream_scenarios.load_selected_entries(
                REPO_ROOT, meta["projects"]
            )
            self.assertEqual(meta.get("fixtures_sha256"), expected_hashes)

        # Every executed upstream or offline trial strategy must have been preflight-supported
        supported_direct = {
            s
            for s, info in (pf.get("strategies") or {}).items()
            if info.get("status") == "supported" and info.get("direct_supported")
        }
        supported_scenario = {
            s
            for s, info in (pf.get("strategies") or {}).items()
            if info.get("status") == "supported" and info.get("scenario_supported") is True
        }
        for r in records:
            if r.get("record_type") == "offline_trial":
                self.assertIn(r["strategy"], supported_direct)
            elif r.get("record_type") == "upstream_trial":
                self.assertIn(r["strategy"], supported_scenario)

        self.assertTrue(DOCS_SUMMARY.is_file())
        with self.subTest(artifact=DOCS_SUMMARY.name):
            sum_text = DOCS_SUMMARY.read_text(encoding="utf-8")
            self.assertNotIn("/Users/", sum_text)
            recomputed = report.summarize_records(records)
            saved_sum = json.loads(sum_text)
            self.assertEqual(saved_sum["version"], 1)
            self.assertEqual(
                saved_sum["paired_policies_executed"],
                recomputed["paired_policies_executed"],
            )

        if DOCS_REPORT.is_file():
            md_text = DOCS_REPORT.read_text(encoding="utf-8")
            self.assertNotIn("/Users/", md_text)
            self.assertIn("Preflight capability matrix", md_text)
            self.assertIn("Limitations and scope", md_text)


if __name__ == "__main__":
    unittest.main()
