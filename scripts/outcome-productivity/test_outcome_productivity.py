"""Offline tests for the outcome-productivity harness.

    python3 -m unittest scripts/outcome-productivity/test_outcome_productivity.py

No network, Nix, Cargo or Anneal is needed: these tests exercise injection,
snapshotting, the stage controller, the tool wrapper, grader evaluation on
synthetic observations and the report's time-to-correct logic, all inside a
temporary directory. Set OUTCOME_PRODUCTIVITY_INTEGRATION=1 inside
`nix develop` to also validate the grader against the reference solutions.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import common  # noqa: E402
import grader  # noqa: E402
import op  # noqa: E402
import reference  # noqa: E402

BASE_APP = (common.REPO / common.SOURCE_SUBDIR / "config" / "app.ncl")


def make_ws(root: Path, stage: int = 2, arm: str = "native") -> Path:
    """A minimal workspace containing the reference files for `stage`."""
    ws = root / "ws"
    (ws / "web").mkdir(parents=True)
    (ws / "web" / "package.json").write_text(json.dumps({
        "name": "polyglot-web", "scripts": {"test": "node --test packages/app/src/app.test.ts"}}, indent=2))
    current = {"tools/release.sh": (common.FIXTURE / "native/tools/release.sh").read_text(),
               "tools/smoke.sh": (common.FIXTURE / "native/tools/smoke.sh").read_text()}
    for rel, text in reference.files(stage, arm, current).items():
        (ws / rel).parent.mkdir(parents=True, exist_ok=True)
        (ws / rel).write_text(text)
    return ws


class InjectionTests(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())

    def tearDown(self):
        shutil.rmtree(self.tmp)

    def test_applies_to_reference_stage2(self):
        ws = make_ws(self.tmp)
        r = common.apply_stage3(ws)
        app = (ws / "config/app.ncl").read_text()
        self.assertTrue(r["config_metrics_flag"])
        self.assertIn("metrics = true,", app)
        self.assertEqual(sorted(app.splitlines()), sorted(reference._app(3).splitlines()))
        self.assertEqual(r["title_regression"], "web/packages/client/index.ts")
        self.assertIn('"Data export"', (ws / "web/packages/client/index.ts").read_text())
        self.assertEqual(json.loads((ws / "web/package.json").read_text())["scripts"]["test"],
                         "node --test packages/app/src/*.test.ts")
        for rel in ("api/crates/server/tests/metrics.rs", "web/packages/app/src/metrics.test.ts", "MERGE_NOTES.md"):
            self.assertTrue((ws / rel).exists(), rel)

    def test_metrics_inserted_after_audit_log_without_trailing_comma(self):
        ws = make_ws(self.tmp)
        (ws / "config/app.ncl").write_text("{ features = { search = true, audit_log = false } }\n")
        common.apply_stage3(ws)
        text = (ws / "config/app.ncl").read_text()
        self.assertIn("audit_log = false,\n    metrics = true }", text)

    def test_custom_test_script_gets_metrics_file(self):
        ws = make_ws(self.tmp)
        (ws / "web/package.json").write_text(json.dumps({"scripts": {"test": "node --test packages/app/src/x.test.ts"}}))
        r = common.apply_stage3(ws)
        self.assertTrue(r["web_test_script"].endswith("packages/app/src/metrics.test.ts"))

    def test_title_found_in_other_client_module(self):
        ws = make_ws(self.tmp)
        idx = ws / "web/packages/client/index.ts"
        idx.write_text(idx.read_text().replace("Data Export", "EXPORT_TITLE"))
        (ws / "web/packages/client/catalog.ts").write_text('export const t = "Data Export";\n')
        r = common.apply_stage3(ws)
        self.assertEqual(r["title_regression"], "web/packages/client/catalog.ts")


class SnapshotTests(unittest.TestCase):
    def test_excludes_build_state_and_generated_copies(self):
        tmp = Path(tempfile.mkdtemp())
        try:
            ws = make_ws(tmp, 1)
            for rel in ("api/target/debug/x", "web/node_modules/a/b", ".anneal/store/o", "web/dist/manifest.json",
                        ".harness/bin/stage", common.GENERATED_FILES[0], ".git/HEAD"):
                (ws / rel).parent.mkdir(parents=True, exist_ok=True)
                (ws / rel).write_text("x")
            m = common.snapshot(ws, tmp / "snap" / "stage1")
            self.assertIn("config/app.ncl", m)
            self.assertFalse(any(k.startswith(("api/target", "web/node_modules", ".anneal", "web/dist", ".harness", ".git"))
                                 for k in m))
            self.assertNotIn(common.GENERATED_FILES[0], m)
            self.assertTrue((tmp / "snap" / "stage1.manifest.json").exists())
        finally:
            shutil.rmtree(tmp)


class StageControllerTests(unittest.TestCase):
    def test_reveal_submit_inject_complete(self):
        import stagectl
        tmp = Path(tempfile.mkdtemp())
        try:
            ws = make_ws(tmp, 2)
            state = tmp / "state"
            (state / "briefs").mkdir(parents=True)
            for s in range(1, 5):
                shutil.copy2(common.FIXTURE / "stages" / f"stage{s}.md", state / "briefs")
            (state / "current_stage").write_text("0\n")
            self.assertEqual(stagectl.main(["x", str(state), str(ws), "show"]), 0)
            self.assertEqual((state / "current_stage").read_text().strip(), "1")
            stagectl.main(["x", str(state), str(ws), "show"])  # idempotent
            for expected in (2, 3, 4, 5):
                stagectl.main(["x", str(state), str(ws), "submit"])
                self.assertEqual(int((state / "current_stage").read_text()), expected)
            events = common.read_jsonl(state / "stages.jsonl")
            self.assertEqual([e["event"] for e in events],
                             ["reveal", "submit", "reveal", "submit", "reveal", "submit", "reveal", "submit", "complete"])
            self.assertIn("injection", events[4])
            self.assertTrue((ws / "MERGE_NOTES.md").exists())
            for s in range(1, 5):
                self.assertTrue((state / "snapshots" / f"stage{s}" / "config" / "app.ncl").exists())
            self.assertIn("metrics", (state / "snapshots/stage3/config/app.ncl").read_text())
            self.assertNotIn("metrics", (state / "snapshots/stage2/config/app.ncl").read_text())
            self.assertEqual(stagectl.main(["x", str(state), str(ws), "submit"]), 0)  # no-op after completion
        finally:
            shutil.rmtree(tmp)


class ToolWrapperTests(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.ws = self.tmp / "ws"
        self.ws.mkdir()
        self.state = self.tmp / "state"
        self.state.mkdir()
        (self.state / "current_stage").write_text("2\n")

    def tearDown(self):
        shutil.rmtree(self.tmp)

    def wrap(self, tool, real, *args, cwd=None):
        return subprocess.run([sys.executable, "-I", str(HERE / "toolwrap.py"), tool, str(self.state), str(self.ws),
                               real, *args], cwd=cwd or self.ws, capture_output=True, text=True)

    def test_records_exit_cpu_and_stage(self):
        p = self.wrap("sh", "/bin/sh", "-c", "exit 3")
        self.assertEqual(p.returncode, 3)
        rec = common.read_jsonl(self.state / "tools.jsonl")[0]
        self.assertEqual((rec["tool"], rec["exit"], rec["stage"], rec["depth"], rec["cwd"]), ("sh", 3, 2, 0, "."))
        self.assertIn("user_s", rec)
        self.assertGreaterEqual(rec["wall_s"], 0)

    def test_args_are_sanitised(self):
        self.wrap("echo", "/bin/echo", str(self.ws / "x"), "y" * 200, *[str(i) for i in range(20)])
        rec = common.read_jsonl(self.state / "tools.jsonl")[0]
        self.assertEqual(rec["args"][0], "$WS/x")
        self.assertTrue(rec["args"][1].endswith("…"))
        self.assertTrue(rec["args"][-1].startswith("(+"))

    def test_git_mutation_and_outside_use_blocked(self):
        p = self.wrap("git", "/usr/bin/true", "commit", "-m", "x")
        self.assertEqual(p.returncode, 126)
        p = self.wrap("git", "/usr/bin/true", "status", cwd=self.tmp)
        self.assertEqual(p.returncode, 126)
        p = self.wrap("git", "/usr/bin/true", "-C", ".", "status")
        self.assertEqual(p.returncode, 0)
        p = self.wrap("git", "/usr/bin/true", "-c", "core.hooksPath=/dev/null", "check-ignore", "-q", "--", "x")
        self.assertEqual(p.returncode, 0)
        p = self.wrap("git", "/usr/bin/true", "-c", "diff.external=", "cat-file", "--batch")
        self.assertEqual(p.returncode, 0)
        recs = common.read_jsonl(self.state / "tools.jsonl")
        self.assertEqual([r["blocked"] for r in recs], [True, True, False, False, False])

    def test_calls_from_workspace_scripts_are_marked(self):
        script = self.ws / "tools" / "x.sh"
        script.parent.mkdir()
        script.write_text(f"#!/bin/sh\n{sys.executable} -I {HERE / 'toolwrap.py'} echo {self.state} {self.ws} /bin/echo hi\n")
        subprocess.run(["bash", "tools/x.sh"], cwd=self.ws, capture_output=True)
        # Run through an agent-style shell line, where the ancestry search stops. CI runs
        # this suite from its own .sh file, which would otherwise count as the script.
        subprocess.run(["bash", "-c", f"{sys.executable} -I {HERE / 'toolwrap.py'} echo {self.state} {self.ws} "
                                      "/bin/echo direct; exit $?"], cwd=self.ws, capture_output=True)
        recs = common.read_jsonl(self.state / "tools.jsonl")
        self.assertEqual([r["script_parent"] for r in recs], [True, False])
        self.assertTrue(op._agent_level(recs[1]))
        self.assertFalse(op._agent_level(recs[0]))

    def test_missing_tool_blocked(self):
        p = self.wrap("anneal", "")
        self.assertEqual(p.returncode, 126)


class GraderEvaluationTests(unittest.TestCase):
    def obs(self, level, flags, page_max):
        schema = 2 if level >= 2 else 1
        api = 2 if level >= 4 else 1
        cat = grader.expected_catalog(flags, level)
        health = {"status": "ok", "service_name": "anneal-polyglot-demo", "api_version": api, "schema_version": schema}
        ts = reference._lib(level)  # contains no interfaces; build TS from the reference renderer instead
        ff = '  search: boolean;\n  audit_log: boolean;\n  export: boolean;\n' + ('  metrics: boolean;\n' if level >= 3 else '')
        ts = (f"export interface FeatureFlags {{\n{ff}}}\n"
              "export interface PaginationConfig {\n  max_page_size: number;\n}\n"
              "export interface AppConfig {\n  pagination: PaginationConfig;\n}\n"
              "export interface HealthResponse {\n}\nexport interface CatalogItem {\n}\n"
              f"export const API_SCHEMA_VERSION = {schema};\n")
        good = {str(v): {"ok": True, "value": min(v, page_max)} for v in (1, 10, 50, 80, 1000)}
        bad = {str(v): {"ok": False, "error": f"invalid page size {v}"} for v in (0, -1, 1.5)}
        page = {str(v): {"exit": 0, "out": {"requested": v, "effective": min(v, page_max)}, "stderr": ""}
                for v in (1, 10, 50, 80, 1000)}
        page.update({v: {"exit": 2, "out": None, "stderr": "invalid page size"} for v in ("0", "-3", "abc", "1.5")})
        return {
            "health": health, "catalog": cat, "catalog_raw": json.dumps(cat), "page": page,
            "version": {"exit": 0, "out": f"anneal-polyglot-demo api {api} schema {schema}"}, "ts": ts,
            "node": {"validate": {"ok": True, "value": {}}, "catalog": {"ok": True, "value": cat},
                     "health": {"ok": True, "value": health}, "schema": schema,
                     "requiredKeys": ["service_name", "api_version", "port", "features", "pagination"],
                     "noPagination": {"ok": False, "error": "missing"},
                     "badSizes": {k: {"ok": False, "error": "max_page_size bad"} for k in ("0", "501", "2.5", "-4", "missing")},
                     "goodSizes": {"1": {"ok": True}, "500": {"ok": True}},
                     "pageSize": {**good, **bad}},
            "web": {"manifest": {"pageSize": page_max, "catalog": cat},
                    "index": f"<h1>anneal-polyglot-demo (v{api})</h1>"},
        }

    def test_correct_observation_passes_every_level(self):
        for level in range(1, 5):
            checks = grader.evaluate(self.obs(level, grader.BASE_FLAGS, 50), level, grader.BASE_FLAGS, 50)
            self.assertEqual([c.id for c in checks if not c.ok], [], level)

    def test_hard_coded_catalog_fails_under_perturbation(self):
        obs = self.obs(1, grader.BASE_FLAGS, 50)  # values from the unperturbed config
        checks = grader.evaluate(obs, 1, grader.PERTURBED_FLAGS, 25, tag="@perturbed")
        failed = {c.id for c in checks if not c.ok}
        self.assertEqual(failed, {"s1.rust_catalog@perturbed", "s1.web_catalog@perturbed", "s1.manifest@perturbed"})

    def test_stage3_expects_metrics_item(self):
        obs = self.obs(2, grader.BASE_FLAGS, 50)  # three-item catalog
        failed = {c.id for c in grader.evaluate(obs, 3, grader.BASE_FLAGS, 50) if not c.ok}
        self.assertTrue({"s1.rust_catalog", "s1.web_catalog", "s3.ts_metrics_type"} <= failed)

    def test_set_config_reports_missing_fields(self):
        ncl, missing = grader.set_config(reference._app(2), {"max_page_size": "25", "metrics": "false"})
        self.assertIn("max_page_size = 25", ncl)
        self.assertEqual(missing, ["metrics"])
        ncl, missing = grader.set_config(BASE_APP.read_text(), {"audit_log": "false"})
        self.assertIn("audit_log = false", ncl)

    def test_summary_separates_stage_and_regressions(self):
        C = grader.Check
        s = grader.summarise([C("b.health", 0, True), C("s1.x", 1, False), C("s2.y", 2, True),
                              C("own.cargo_test", 0, True), C("project.check", 0, True),
                              C("s4.info", 4, False, informational=True)], 2, {})
        self.assertTrue(s["stage_checks_ok"])
        self.assertFalse(s["regression_free"])
        self.assertFalse(s["correct"])
        self.assertEqual(s["failed"], ["s1.x"])


class ReportTests(unittest.TestCase):
    def test_time_to_correct_uses_first_passing_later_snapshot(self):
        tmp = Path(tempfile.mkdtemp())
        try:
            state = tmp / "p1" / "state"
            state.mkdir(parents=True)
            common.write_json(state / "meta.json", {"participant": "p1", "arm": "anneal"})
            t = 1000.0
            ev = []
            for s in range(1, 5):
                ev.append({"event": "reveal", "stage": s, "ts": t})
                t += 100 * s
                ev.append({"event": "submit", "stage": s, "ts": t, "disk": {}})
            ev.append({"event": "complete", "ts": t})
            for e in ev:
                common.append_jsonl(state / "stages.jsonl", e)
            ok = lambda stages: {"by_stage": {str(k): True for k in stages}, "own_tests_ok": True,  # noqa: E731
                                 "project_check_ok": True, "correct": True}
            grades = {"1": {**ok([0]), "by_stage": {"0": True, "1": False}, "correct": False},
                      "2": ok([0, 1, 2]), "3": ok([0, 1, 2, 3]), "4": ok([0, 1, 2, 3, 4])}
            common.write_json(state / "grades.json", grades)
            common.append_jsonl(state / "tools.jsonl", {"tool": "cargo", "args": ["test"], "stage": 1, "depth": 0,
                                                        "exit": 1, "wall_s": 2.0, "user_s": 1.0, "sys_s": 0.5})
            common.append_jsonl(state / "tools.jsonl", {"tool": "rustc", "args": [], "stage": 1, "depth": 1,
                                                        "exit": 0, "wall_s": 1.0, "user_s": 1.0, "sys_s": 0.0})
            common.append_jsonl(state / "tools.jsonl", {"tool": "nickel", "args": [], "stage": 1, "depth": 0,
                                                        "script_parent": True, "exit": 0, "wall_s": 0.5,
                                                        "user_s": 0.25, "sys_s": 0.25})
            r = op.participant_summary(tmp / "p1")
            s1 = r["stages"][0]
            # script-internal CPU counts towards the workload, nested CPU does not (wait4 charges the parent)
            self.assertEqual(s1["workload_cpu_s"], 2.0)
            self.assertEqual(s1["elapsed_to_submit_s"], 100.0)
            self.assertFalse(s1["correct_at_submit"])
            # stage 1 first passes at the stage-2 snapshot: reveal(1)=1000, submit(2)=1000+100+200
            self.assertEqual(s1["elapsed_to_correct_s"], 300.0)
            self.assertEqual((s1["tool_calls"], s1["tool_calls_failed"], s1["tool_cpu_s"]), (1, 1, 1.5))
            self.assertEqual(r["total_staged_s"], 1000.0)
        finally:
            shutil.rmtree(tmp)


class SanitiseTests(unittest.TestCase):
    def test_paths_and_account_are_removed(self):
        home = os.path.expanduser("~")
        out = common.sanitise({"a": [f"{common.REPO}/x", f"{home}/y"], "n": 3})
        self.assertEqual(out, {"a": ["$REPO/x", "~/y"], "n": 3})
        self.assertNotIn(os.path.basename(home), json.dumps(out))


class ProtocolTests(unittest.TestCase):
    def test_prompt_is_arm_neutral(self):
        text = op.PROMPT.lower()
        for word in ("anneal", "native", "arm", "grader", "hidden"):
            self.assertNotIn(word, text)

    def test_stage_briefs_identical_across_arms_and_tool_neutral(self):
        for s in range(1, 5):
            text = (common.FIXTURE / "stages" / f"stage{s}.md").read_text().lower()
            text = text.replace("anneal-polyglot-demo", "<service>")  # the upstream service name
            for word in ("anneal", "cargo test", "tools/check.sh", "build file"):
                self.assertNotIn(word, text)

    def test_reference_files_differ_only_in_release_tooling(self):
        current = {"tools/release.sh": (common.FIXTURE / "native/tools/release.sh").read_text(),
                   "tools/smoke.sh": (common.FIXTURE / "native/tools/smoke.sh").read_text()}
        n = reference.files(4, "native", current)
        a = reference.files(4, "anneal")
        self.assertEqual(set(n) - set(a), {"tools/release.sh", "tools/smoke.sh"})
        self.assertEqual(set(a) - set(n), {"release/BUILD"})
        self.assertIn("etc/catalog.json", n["tools/release.sh"])
        self.assertNotIn("$(unpacked", a["release/BUILD"])  # Anneal expands $(...) in cmd strings

    def test_teammate_rust_test_matches_reference_catalog_format(self):
        lib = reference._lib(3)
        self.assertIn('"metrics".into()', lib)
        self.assertIn('Metrics', (common.FIXTURE / "inject/stage3/metrics.rs").read_text())


@unittest.skipUnless(os.environ.get("OUTCOME_PRODUCTIVITY_INTEGRATION") == "1", "integration: needs nix develop")
class GraderIntegrationTests(unittest.TestCase):
    def test_reference_and_baseline(self):
        run = "test-integration"
        try:
            self.assertEqual(op.main(["validate-grader", "--run", run]), 0)
            rows = common.read_jsonl(op.run_dir(run) / "grader-validation.jsonl")
            for r in rows:
                if r["variant"] == "reference":
                    self.assertTrue(r["correct"], r)
                else:
                    self.assertFalse(r["correct"], r)
        finally:
            shutil.rmtree(op.run_dir(run), ignore_errors=True)


if __name__ == "__main__":
    unittest.main()
