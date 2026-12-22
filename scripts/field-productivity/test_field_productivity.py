"""Offline unit tests for the field-productivity replay harness and oracles."""

from __future__ import annotations

import json
import shutil
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parents[1]
EXAMPLE_POLYGLOT = REPO_ROOT / "examples" / "polyglot"

if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from oracles import (  # noqa: E402
    verify_anneal_action_invariants,
    verify_expected_failure,
    verify_release_bundle,
)
from run import jains_fairness, percentile, summarize_polyglot, summarize_wide_dag  # noqa: E402
from workloads import (  # noqa: E402
    AgentTaskSpec,
    build_polyglot_dev_plan,
    render_sources_for_task,
    snapshot_baseline_sources,
)


def _make_fake_bundle(
    archive: Path,
    api_version: int = 1,
    schema_version: int = 1,
    audit_log: bool = True,
    web_tag: str | None = None,
    server_banner_tag: str | None = None,
    leak_rlib: bool = False,
) -> None:
    """Create a minimal synthetic release archive using a shell script as bin/api-server."""
    health = {
        "status": "ok",
        "service_name": "anneal-polyglot-demo",
        "api_version": api_version,
        "schema_version": schema_version,
    }
    app_json = {
        "service_name": "anneal-polyglot-demo",
        "api_version": api_version,
        "port": 8080,
        "features": {"search": True, "audit_log": audit_log},
    }
    manifest: dict[str, object] = {
        "service": "anneal-polyglot-demo",
        "schemaVersion": schema_version,
        "health": health,
        "catalog": [
            {"id": "search", "title": "Full-Text Search", "enabled": True},
            {"id": "audit", "title": "Audit Log", "enabled": audit_log},
        ],
    }
    if web_tag:
        manifest["webTag"] = web_tag

    tag_html = f"<!-- {web_tag} -->" if web_tag else ""
    html = (
        f"<!doctype html>\n<html><head><title>anneal-polyglot-demo</title></head>"
        f"<body><h1>anneal-polyglot-demo (v{api_version})</h1>{tag_html}</body></html>\n"
    )
    ts_text = (
        "export interface AppConfig { api_version: number; }\n"
        "export interface HealthResponse { status: string; }\n"
        "export interface CatalogItem { id: string; }\n"
        f"export const API_SCHEMA_VERSION = {schema_version};\n"
    )
    banner_suffix = f" [{server_banner_tag}]" if server_banner_tag else ""
    health_str = json.dumps(health, separators=(",", ":"))
    script = (
        f"#!{shutil.which('sh')}\n"
        'if [ "$1" = "--health" ]; then\n'
        f"  printf '%s\\n' '{health_str}'\n"
        "else\n"
        f"  printf 'anneal-polyglot-demo v{api_version} ready{banner_suffix}\\n'\n"
        "fi\n"
    )

    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        files = {
            "polyglot-release/etc/app.json": (json.dumps(app_json).encode("utf-8"), 0o644),
            "polyglot-release/share/web/manifest.json": (json.dumps(manifest).encode("utf-8"), 0o644),
            "polyglot-release/share/web/index.html": (html.encode("utf-8"), 0o644),
            "polyglot-release/types/api-types.ts": (ts_text.encode("utf-8"), 0o644),
            "polyglot-release/bin/api-server": (script.encode("utf-8"), 0o755),
        }
        if leak_rlib:
            files["polyglot-release/lib/leaked.rlib"] = (b"oops", 0o644)
        with tarfile.open(archive, "w:gz") as tar:
            for arcname, (data, mode) in files.items():
                fp = tmp / arcname.replace("/", "_")
                fp.write_bytes(data)
                ti = tar.gettarinfo(str(fp), arcname=arcname)
                ti.mode = mode
                with fp.open("rb") as fh:
                    tar.addfile(ti, fh)


class FieldProductivityTests(unittest.TestCase):
    def test_plan_has_seven_phases_and_covers_all_edit_archetypes(self) -> None:
        plan = build_polyglot_dev_plan(4)
        self.assertEqual(
            [name for name, _ in plan],
            [
                "cold_onboard",
                "noop_reverify",
                "mixed_edits",
                "peer_reuse_handoff",
                "failure_injection",
                "fix_and_recover",
                "restore_baseline",
            ],
        )
        mixed_kinds = {s.edit_kind for s in plan[2][1]}
        self.assertEqual(
            mixed_kinds,
            {"rust_server_early_cutoff", "web_only", "config_and_tests", "contract_schema"},
        )
        # Failure injection has passing even agents and failing odd agents
        fail_phase = plan[4][1]
        self.assertTrue(fail_phase[0].should_pass)
        self.assertFalse(fail_phase[1].should_pass)
        self.assertTrue(fail_phase[2].should_pass)
        self.assertFalse(fail_phase[3].should_pass)

    def test_render_sources_updates_expected_files_for_each_archetype(self) -> None:
        baseline = snapshot_baseline_sources(EXAMPLE_POLYGLOT)
        plan = build_polyglot_dev_plan(4)
        for _phase, specs in plan:
            for spec in specs:
                rendered = render_sources_for_task(baseline, spec)
                self.assertEqual(set(rendered.keys()), set(baseline.keys()))
                if spec.edit_kind == "web_only":
                    if spec.api_version == 1 and spec.audit_log:
                        self.assertEqual(rendered["config/app.ncl"], baseline["config/app.ncl"])
                    self.assertIn(spec.web_tag, rendered["web/packages/app/src/build.ts"])
                elif spec.edit_kind == "rust_server_early_cutoff":
                    self.assertEqual(
                        rendered["api/crates/core/src/lib.rs"],
                        baseline["api/crates/core/src/lib.rs"],
                    )
                    self.assertIn(spec.server_banner_tag, rendered["api/crates/server/src/main.rs"])
                elif spec.edit_kind == "fail_rust_compile":
                    self.assertIn(
                        f"undefined_agent_symbol_{spec.agent_id}",
                        rendered["api/crates/core/src/lib.rs"],
                    )

    def test_release_oracle_accepts_valid_and_rejects_drift_and_leaks(self) -> None:
        spec = AgentTaskSpec(
            phase="mixed_edits",
            agent_id=0,
            edit_kind="web_only",
            should_pass=True,
            api_version=102,
            schema_version=203,
            audit_log=False,
            web_tag="web-tag-a1",
            server_banner_tag="server-tag-a0",
        )
        with tempfile.TemporaryDirectory() as td:
            good = Path(td) / "good.tar.gz"
            _make_fake_bundle(
                good,
                api_version=102,
                schema_version=203,
                audit_log=False,
                web_tag="web-tag-a1",
                server_banner_tag="server-tag-a0",
            )
            v_good = verify_release_bundle(good, spec)
            self.assertTrue(v_good.ok, v_good.errors)
            self.assertIsNotNone(v_good.archive_sha256)

            wrong_ver = Path(td) / "wrong_ver.tar.gz"
            _make_fake_bundle(wrong_ver, api_version=999, schema_version=203, audit_log=False)
            v_bad = verify_release_bundle(wrong_ver, spec)
            self.assertFalse(v_bad.ok)
            self.assertTrue(any("api_version" in e for e in v_bad.errors))

            leaked = Path(td) / "leaked.tar.gz"
            _make_fake_bundle(
                leaked,
                api_version=102,
                schema_version=203,
                audit_log=False,
                web_tag="web-tag-a1",
                server_banner_tag="server-tag-a0",
                leak_rlib=True,
            )
            v_leak = verify_release_bundle(leaked, spec)
            self.assertFalse(v_leak.ok)
            self.assertTrue(any(".rlib" in e for e in v_leak.errors))

    def test_failure_oracle_detects_cross_workspace_contamination(self) -> None:
        spec = AgentTaskSpec(
            phase="failure_injection",
            agent_id=3,
            edit_kind="fail_rust_compile",
            should_pass=False,
            expected_failure_markers=("undefined_agent_symbol_3",),
            forbidden_sibling_markers=("undefined_agent_symbol_1", "501"),
        )
        clean = verify_expected_failure(1, "error[E0425]: cannot find value `undefined_agent_symbol_3`", spec)
        self.assertTrue(clean.ok)
        self.assertFalse(clean.contamination_detected)

        contaminated = verify_expected_failure(
            1,
            "undefined_agent_symbol_3 and leaked sibling undefined_agent_symbol_1",
            spec,
        )
        self.assertFalse(contaminated.ok)
        self.assertTrue(contaminated.contamination_detected)

        false_pass = verify_expected_failure(0, "undefined_agent_symbol_3", spec)
        self.assertFalse(false_pass.ok)

    def test_anneal_invariants_check_early_cutoff_and_zero_exec(self) -> None:
        spec = AgentTaskSpec(
            phase="mixed_edits",
            agent_id=0,
            edit_kind="rust_server_early_cutoff",
            should_pass=True,
            expect_web_early_cutoff=True,
        )
        good_rep = {
            "ok": True,
            "summary": {"executed": 4, "local_hits": 12, "skipped": 0, "remote_hits": 0},
            "actions": [
                {"action": "pnpm_workspace build //web:web build", "cache": "local"},
                {"action": "pnpm_workspace test //web:web test", "cache": "local"},
            ],
        }
        self.assertEqual(verify_anneal_action_invariants("shared", spec, good_rep), [])

        bad_rep = {
            "ok": True,
            "summary": {"executed": 6, "local_hits": 10, "skipped": 0, "remote_hits": 0},
            "actions": [
                {"action": "pnpm_workspace build //web:web build", "cache": "none"},
                {"action": "pnpm_workspace test //web:web test", "cache": "local"},
            ],
        }
        errs = verify_anneal_action_invariants("shared", spec, bad_rep)
        self.assertTrue(any("early-cutoff" in e for e in errs))

        reuse_spec = AgentTaskSpec(
            phase="peer_reuse_handoff",
            agent_id=0,
            edit_kind="web_only",
            should_pass=True,
            expect_cross_workspace_reuse_shared=True,
        )
        reuse_ok = {
            "ok": True,
            "summary": {"executed": 2, "local_hits": 14, "skipped": 0, "remote_hits": 0},
            "actions": [
                {"action": "cargo_workspace build //api:api", "cache": "local"},
                {"action": "pnpm_workspace build //web:web build", "cache": "none"},
                {"action": "pnpm_workspace test //web:web test", "cache": "none"},
            ],
        }
        self.assertEqual(verify_anneal_action_invariants("shared", reuse_spec, reuse_ok), [])
        reuse_miss = {
            "ok": True,
            "summary": {"executed": 3, "local_hits": 13, "skipped": 0, "remote_hits": 0},
            "actions": [
                {"action": "cargo_workspace build //api:api", "cache": "none"},
                {"action": "pnpm_workspace build //web:web build", "cache": "none"},
            ],
        }
        self.assertTrue(
            any("cross-workspace" in e for e in verify_anneal_action_invariants("shared", reuse_spec, reuse_miss))
        )

    def test_statistics_and_summary_helpers(self) -> None:
        self.assertAlmostEqual(percentile([10.0, 20.0, 30.0, 40.0], 50), 25.0)
        self.assertAlmostEqual(jains_fairness([2.0, 2.0, 2.0]), 1.0)
        self.assertLess(jains_fairness([1.0, 10.0]), 0.8)

        poly = summarize_polyglot(
            [
                {
                    "workers": 4,
                    "arm": "shared",
                    "trial": 1,
                    "phase": "cold_onboard",
                    "wall_s": 2.5,
                    "cpu_total_s": 4.0,
                    "peak_rss_mib": 120.0,
                    "disk_logical_mib": 40.0,
                    "worker_p50_s": 2.4,
                    "worker_p95_s": 2.5,
                    "executed": 16,
                    "local_hits": 48,
                    "oracle_failures": 0,
                    "contaminations": 0,
                    "resource_leaks": 0,
                }
            ]
        )
        self.assertEqual(len(poly["arms"]), 1)
        self.assertEqual(poly["arms"][0]["total_wall_s_median"], 2.5)

        wide = summarize_wide_dag(
            [
                {
                    "workers": 4,
                    "modules": 8,
                    "per_worker_jobs": 1,
                    "arm": "shared",
                    "machine_jobs": None,
                    "wall_s": 1.4,
                    "worker_p50_s": 1.3,
                    "worker_max_s": 1.4,
                    "executed": 9,
                    "expected_ideal_executed": 9,
                    "ideal_parallel_wall_s": 0.36,
                    "serial_convoy_wall_s": 1.44,
                    "oracle_failures": 0,
                    "resource_leaks": 0,
                }
            ]
        )
        self.assertEqual(wide[0]["wall_s_median"], 1.4)


if __name__ == "__main__":
    unittest.main()
