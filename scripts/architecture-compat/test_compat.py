"""Offline tests for the Cargo compatibility qualification harness.

Run: python3 -B -m unittest discover -s scripts/architecture-compat -p "test_*.py"
No network, no Cargo, no Anneal binary.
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

import compat  # noqa: E402
import fixture  # noqa: E402

REPO = HERE.parents[1]
WORKFLOW = REPO / ".github" / "workflows" / "cargo-compatibility.yml"
DOC = REPO / "docs" / "cargo-compatibility.md"

MANIFEST = """
manifest-version = "2"
date = "2026-12-13"

[pkg.rustc]
version = "1.101.0-beta.6 (6e31388c6 2026-12-12)"

[pkg.rustc.target.aarch64-apple-darwin]
available = true
url = "https://static.rust-lang.org/dist/2026-12-13/rustc-beta-aarch64-apple-darwin.tar.gz"
hash = "aa"
xz_url = "https://static.rust-lang.org/dist/2026-12-13/rustc-beta-aarch64-apple-darwin.tar.xz"
xz_hash = "bb"

[pkg.cargo.target.aarch64-apple-darwin]
available = true
url = "u"
hash = "cc"

[pkg.rust-std.target.aarch64-apple-darwin]
available = true
xz_url = "x"
xz_hash = "dd"

[pkg.rustc.target.x86_64-unknown-linux-gnu]
available = false
"""


class FixtureTests(unittest.TestCase):
    def test_selected_checkpoint_edits_keep_timestamps_and_change_verdicts(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            snapshots = []
            for step in fixture.selected_steps(root):
                files = [root / p for p in ("app/src/lib.rs", "core/src/util.rs", "core/data/table.rs")]
                snapshots.append((step, [f.read_bytes() for f in files], [f.stat().st_mtime_ns for f in files]))
            self.assertEqual([s.expect_ok for s, _, _ in snapshots], [True, False, True, False, True])
            self.assertEqual(len({s.id for s, _, _ in snapshots}), 5)
            for (_, a, times), (_, b, other) in zip(snapshots, snapshots[1:]):
                self.assertEqual(times, other)
                self.assertEqual(sum(x != y for x, y in zip(a, b)), 1)
                self.assertEqual(list(map(len, a[1:])), list(map(len, b[1:])))
            self.assertNotIn("rerun-if-changed={data}", (root / "core/build.rs").read_text())

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="compat-test-"))

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_render_is_deterministic_and_locked(self):
        self.assertEqual(fixture.render(fixture.State()), fixture.render(fixture.State()))
        files = fixture.render(fixture.State())
        for member in ("app", "core", "derive"):
            self.assertIn(f"{member}/Cargo.toml", files)
            self.assertIn(f'name = "compat-{member}"', files["Cargo.lock"])
        self.assertIn("version = 3", files["Cargo.lock"])
        self.assertIn("proc-macro = true", files["derive/Cargo.toml"])
        self.assertIn('let data = "data/table.txt";', files["core/build.rs"])
        self.assertIn("cargo:rerun-if-changed={data}", files["core/build.rs"])

    def test_plan_covers_required_categories_and_validates(self):
        self.assertEqual(compat.validate(), [])
        cats = {step.category for step in fixture.PLAN}
        for category in fixture.REQUIRED_CATEGORIES:
            self.assertIn(category, cats)
        self.assertTrue(any(not s.expect_ok for s in fixture.PLAN))

    def test_failure_states_render_failures(self):
        broken = {
            "compile-error": lambda f: "not a number" in f["core/src/lib.rs"],
            "build-script-panic": lambda f: "panic" in f["core/data/values.txt"],
            "macro-error": lambda f: "compile_error!" in f["derive/src/lib.rs"],
        }
        for step, state in fixture.states():
            if step.id in broken:
                self.assertTrue(broken[step.id](fixture.render(state)), step.id)
                self.assertEqual(fixture.expected_cases(state), 0)

    def test_sync_renames_deletes_and_preserves_tool_state(self):
        fixture.sync(self.tmp, fixture.State())
        (self.tmp / "anneal.toml").write_text("[toolchains.rust]\n")
        (self.tmp / ".anneal").mkdir()
        (self.tmp / ".anneal" / "keep").write_text("x")
        state = fixture.State(util_mod="helpers", data_path="data/values.txt", keep_extra_test=False)
        fixture.sync(self.tmp, state)
        self.assertFalse((self.tmp / "core/src/util.rs").exists())
        self.assertTrue((self.tmp / "core/src/helpers.rs").exists())
        self.assertFalse((self.tmp / "core/data/table.txt").exists())
        self.assertFalse((self.tmp / "app/tests/extra.rs").exists())
        self.assertTrue((self.tmp / "anneal.toml").exists())
        self.assertTrue((self.tmp / ".anneal/keep").exists())
        on_disk = {p.relative_to(self.tmp).as_posix() for p in self.tmp.rglob("*") if p.is_file()}
        self.assertEqual(on_disk - {"anneal.toml", ".anneal/keep"}, set(fixture.render(state)))

    def test_noop_sync_keeps_mtimes_and_touch_changes_only_mtimes(self):
        fixture.sync(self.tmp, fixture.State())
        lib = self.tmp / "core/src/lib.rs"
        before = lib.stat().st_mtime_ns
        text = lib.read_text()
        fixture.sync(self.tmp, fixture.State())
        self.assertEqual(lib.stat().st_mtime_ns, before)
        fixture.touch_all(self.tmp)
        self.assertGreater(lib.stat().st_mtime_ns, before)
        self.assertEqual(lib.read_text(), text)

    def test_expected_cases_tracks_features_and_deletions(self):
        self.assertEqual(fixture.expected_cases(fixture.State()), 6)
        self.assertEqual(fixture.expected_cases(fixture.State(default_features=("extra",))), 7)
        self.assertEqual(fixture.expected_cases(fixture.State(keep_extra_test=False)), 5)


class IdentityTests(unittest.TestCase):
    def test_parse_channel_manifest_prefers_xz_and_marks_missing(self):
        record = compat.parse_channel_manifest(MANIFEST, ["macos-aarch64", "linux-x86_64"])
        self.assertEqual(record["date"], "2026-12-13")
        self.assertEqual(record["release"], "1.101.0-beta.6")
        mac = record["platforms"]["macos-aarch64"]
        self.assertEqual(mac["rustc"]["sha256"], "bb")
        self.assertTrue(mac["rustc"]["url"].endswith(".tar.xz"))
        self.assertEqual(mac["cargo"]["sha256"], "cc")
        self.assertIsNone(record["platforms"]["linux-x86_64"])
        self.assertEqual(len(record["manifest_sha256"]), 64)

    def test_pinned_specs_are_reproducible(self):
        self.assertEqual(compat.pinned_spec("stable", {"release": "1.100.1", "date": "x"}), "pinned:1.100.1")
        self.assertEqual(compat.pinned_spec("beta", {"release": "b", "date": "2026-12-13"}),
                         "pinned:beta@2026-12-13")
        self.assertEqual(compat.pinned_spec("nightly", {"release": "n", "date": "2026-12-17"}),
                         "pinned:nightly@2026-12-17")

    def test_detect_new_stable_and_moving_channels(self):
        recorded = {"identities": {
            "stable": {"release": "1.100.1", "manifest_sha256": "s"},
            "beta": {"release": "b", "manifest_sha256": "b1"},
        }}
        current = {"channels": {
            "stable": {"release": "1.101.0", "manifest_sha256": "s2", "spec": "pinned:1.101.0"},
            "beta": {"release": "b", "manifest_sha256": "b2", "spec": "pinned:beta@2026-12-20"},
            "nightly": {"release": "n", "manifest_sha256": "n1", "spec": "pinned:nightly@2026-12-20"},
        }}
        result = compat.detect(recorded, current)
        self.assertTrue(result["new_stable"])
        self.assertEqual(result["changes"], {"stable": "new-release", "beta": "new-build", "nightly": "unrecorded"})
        current["channels"]["stable"]["release"] = "1.100.1"
        current["channels"]["stable"]["manifest_sha256"] = "s"
        self.assertFalse(compat.detect(recorded, current)["new_stable"])

    def test_stable_point_rebuild_is_not_a_release(self):
        recorded = {"identities": {"stable": {"release": "1.100.1", "manifest_sha256": "a"}}}
        current = {"channels": {"stable": {"release": "1.100.1", "manifest_sha256": "b", "spec": "pinned:1.100.1"}}}
        result = compat.detect(recorded, current)
        self.assertFalse(result["new_stable"])
        self.assertEqual(result["changes"], {"stable": "new-build"})


class MatrixTests(unittest.TestCase):
    def test_expand_pins_channels(self):
        matrix = json.loads(compat.MATRIX.read_text())
        identities = {c: {"spec": f"pinned:{c}@2026-12-17"} for c in ("stable", "beta", "nightly")}
        weekly = compat.expand_matrix(matrix, identities, "weekly")
        ids = [i for i, _, _ in weekly]
        self.assertIn("usual", ids)
        self.assertIn("stable", ids)
        self.assertNotIn("nightly", ids)
        for _, spec, _ in weekly:
            self.assertFalse(spec.startswith("channel:"))
        daily = compat.expand_matrix(matrix, identities, "daily")
        self.assertEqual({t for _, _, t in daily}, {"advisory"})
        with self.assertRaises(SystemExit):
            compat.expand_matrix(matrix, {}, "weekly")

    def test_every_set_has_a_qualified_or_advisory_reason(self):
        matrix = json.loads(compat.MATRIX.read_text())
        for entry in matrix["toolchains"]:
            self.assertTrue(entry["why"])
            self.assertTrue(set(entry["sets"]) <= {"pr", "daily", "weekly", "release"})

    def test_parse_toolchain_specs(self):
        tc = compat.parse_toolchain_arg("b=pinned:beta@2026-12-13", {"b"})
        self.assertEqual((tc.provider, tc.tier), ("pinned", "advisory"))
        self.assertEqual(compat.parse_toolchain_arg("h=host:/x", set()).tier, "advisory")
        self.assertEqual(compat.parse_toolchain_arg("s=pinned:1.100.1", set()).tier, "qualified")
        for bad in ("nopair", "x=rustup:stable", "x=pinned:stable", "x=pinned:beta@yesterday", "x=pinned:1.2"):
            with self.assertRaises(SystemExit, msg=bad):
                compat.parse_toolchain_arg(bad, set())


LIBTEST = """
     Running tests/flow.rs (target/debug/deps/flow-1)
running 2 tests
test describe_uses_the_macro ... ok
test table_sum_matches_expectation ... FAILED
test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
     Running unittests src/lib.rs (target/debug/deps/compat_core-2)
test result: ok. 1 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s
   Doc-tests compat_core
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.20s
"""


def anneal_doc(failed=(), totals=((3, 1, 0), (2, 0, 1), (1, 0, 0)), executed=4, ok=False):
    actions = [{"cases": {"total": t, "failed": f, "skipped": s}, "failed_cases": []} for t, f, s in totals]
    actions[0]["failed_cases"] = [{"name": n, "message": "panicked"} for n in failed]
    return {"ok": ok, "summary": {"executed": executed}, "actions": actions}


class ObservationTests(unittest.TestCase):
    def test_parse_libtest(self):
        parsed = compat.parse_libtest(LIBTEST)
        self.assertEqual(parsed, {"total": 5, "failed": 1, "skipped": 1,
                                  "failed_cases": ["table_sum_matches_expectation"]})

    def test_summarize_anneal_accepts_objects_and_strings(self):
        doc = anneal_doc(failed=["table_sum_matches_expectation"])
        doc["actions"][1]["failed_cases"] = ["mod::other"]
        summary = compat.summarize_anneal(doc)
        self.assertEqual(summary["total"], 6)
        self.assertEqual(summary["failed_cases"], ["mod::other", "table_sum_matches_expectation"])

    def test_classify_setup_failure(self):
        nix = "dyld[1]: Library not loaded: /nix/store/abc-libiconv-113/lib/libiconv.2.dylib"
        self.assertEqual(compat.classify_setup_failure(nix), "wrapper-closure-outside-sandbox")
        linux = "error while loading shared libraries: libfoo.so"
        self.assertEqual(compat.classify_setup_failure(linux), "dynamic-library-unreachable")
        self.assertIsNone(compat.classify_setup_failure("error[E0308]: mismatched types"))
        xcrun = "`[toolchains.rust]` in anneal.toml does not declare required tool `xcrun`"
        self.assertEqual(compat.classify_setup_failure(xcrun), "pinned-config-missing-xcrun")
        # Linux: a Nix-linked wrapper whose ELF interpreter is outside the sandbox.
        enoent = ("error: could not execute process `/tmp/.anneal-rustc-wrapper rustc -vV` (never executed)\n"
                  "Caused by:\n  No such file or directory (os error 2)")
        self.assertEqual(compat.classify_setup_failure(enoent), "wrapper-closure-outside-sandbox")


def tc(release="1.88.0", commit="c"):
    return compat.Toolchain(id="t", spec="nix", identity={"release": release, "commit": commit})


def obs(ok=True, total=6, failed_cases=(), probe=None, executed=1, **extra):
    probe = probe if probe is not None else {"rustc_release": "1.88.0", "rustc_commit": "c", "table_sum": 6}
    return {"ok": ok, "total": total, "failed": len(failed_cases), "skipped": 1,
            "failed_cases": list(failed_cases), "probe": probe, "summary": {"executed": executed}, **extra}


class CompareTests(unittest.TestCase):
    step = fixture.Step("s", "stale", "d", None)

    def test_agreement_passes(self):
        self.assertEqual(compat.compare(self.step, obs(), obs(), tc(), "must_execute"), [])

    def test_stale_probe_is_divergence(self):
        stale = obs(probe={"rustc_release": "1.88.0", "rustc_commit": "c", "table_sum": 5})
        problems = compat.compare(self.step, stale, obs(), tc(), "any")
        self.assertTrue(any(p.startswith("divergence:probe") for p in problems))

    def test_wrong_compiler_is_identity_problem(self):
        other = {"rustc_release": "1.99.1", "rustc_commit": "z", "table_sum": 6}
        problems = compat.compare(self.step, obs(probe=other), obs(probe=other), tc(), "any")
        self.assertEqual([p.split(":")[0] for p in problems], ["identity"])

    def test_reuse_expectations(self):
        self.assertIn("reuse:stale hit, expected execution",
                      compat.compare(self.step, obs(executed=0), obs(), tc(), "must_execute"))
        self.assertTrue(compat.compare(self.step, obs(executed=2), obs(), tc(), "all_hits"))
        self.assertEqual(compat.compare(self.step, obs(executed=0), obs(), tc(), "all_hits"), [])

    def test_failed_case_names_compare_by_leaf(self):
        failing = fixture.Step("f", "stale", "d", None, expect_ok=False)
        a = obs(ok=False, failed_cases=["tests::table_sum"])
        n = obs(ok=False, failed_cases=["table_sum"])
        self.assertEqual(compat.compare(failing, a, n, tc(), "any"), [])

    def test_setup_failure_short_circuits(self):
        problems = compat.compare(self.step, {"setup_failure": "wrapper-closure-outside-sandbox"}, obs(), tc(), "any")
        self.assertEqual(problems, ["anneal-setup:wrapper-closure-outside-sandbox"])

    def test_native_disagreeing_with_plan_marks_fixture_unsupported(self):
        problems = compat.compare(self.step, obs(ok=False), obs(ok=False), tc(), "any")
        self.assertIn("native-unexpected:failed", problems)

    def test_cross_hits_compare_with_own_cold_baseline(self):
        # Linux shares outputs between actions of one invocation: a fresh
        # store's cold run already reports hits for the same compiler.
        self.assertEqual(compat.cross_hit_problems(3, 3), [])
        self.assertEqual(compat.cross_hit_problems(0, None), [])
        self.assertTrue(compat.cross_hit_problems(4, 3))
        self.assertTrue(compat.cross_hit_problems(1, None))


def rows_for(ident, tier, verdicts, problems=()):
    base = {"platform": "p", "toolchain": ident, "tier": tier, "spec": "nix", "rustc_release": "1"}
    rows = [dict(base, kind="toolchain")]
    rows += [dict(base, kind="step", step=f"s{i}", verdict=v, problems=list(problems) if v == "fail" else [])
             for i, v in enumerate(verdicts)]
    return rows


class VerdictTests(unittest.TestCase):
    def test_mixed_store_requires_success_same_probe_and_zero_return_work(self):
        ok = {"ok": True, "probe": {"rustc_release": "1.99.1"}, "summary": {"executed": 0}}
        self.assertTrue(compat.mixed_mode_ok(ok, ok, ok))
        for change in ({"ok": False}, {"probe": None}, {"probe": {"rustc_release": "1.88.0"}},
                       {"summary": {"executed": 1}}, {"summary": {}}):
            self.assertFalse(compat.mixed_mode_ok(ok, ok, {**ok, **change}))
        self.assertFalse(compat.mixed_mode_ok(ok, {**ok, "ok": False}, ok))

    def test_failed_required_finding_overrides_a_passing_plan(self):
        rows = rows_for("a", "qualified", ["pass"])
        rows.append({"platform": "p", "toolchain": "a", "kind": "finding", "ok": False})
        self.assertEqual(compat.summarize(rows), {"p/a": "qualified"})  # historical probe
        rows[-1]["required"] = True
        self.assertEqual(compat.summarize(rows), {"p/a": "failed"})

    def test_summarize_verdicts(self):
        rows = rows_for("a", "qualified", ["pass", "pass"])
        rows += rows_for("b", "advisory", ["pass"])
        rows += rows_for("c", "qualified", ["pass", "fail"], ["divergence:ok"])
        rows += rows_for("d", "advisory", ["fail"], ["native-unexpected:failed"])
        rows += rows_for("e", "qualified", ["fail"], ["anneal-setup:wrapper-closure-outside-sandbox"])
        rows += [{"platform": "p", "toolchain": "f", "tier": "qualified", "kind": "toolchain",
                  "verdict": "unavailable"}]
        rows += rows_for("g", "advisory", ["fail"], ["anneal-setup:wrapper-closure-outside-sandbox"])
        # Anneal and this Cargo disagree (nightly 2026-12-16): a failure, not blocked.
        rows += rows_for("h", "advisory", ["fail"], ["anneal-setup:declared-output-missing"])
        rows += rows_for("i", "qualified", ["fail"], ["anneal-setup:declared-output-missing"])
        self.assertEqual(compat.summarize(rows), {
            "p/a": "qualified", "p/b": "advisory-pass", "p/c": "failed",
            "p/d": "advisory-unsupported-by-fixture", "p/e": "blocked", "p/f": "unavailable",
            "p/g": "advisory-blocked", "p/h": "advisory-fail", "p/i": "failed"})

    def test_classify_incompatibility(self):
        self.assertEqual(compat.classify_setup_failure(
            'action did not produce declared output "target/debug/libcompat_core.rlib"'), "declared-output-missing")

    def test_workarounds_are_part_of_the_verdict(self):
        rows = rows_for("a", "qualified", ["pass"])
        rows[0]["workarounds"] = ["portable-rustc-wrapper"]
        rows += rows_for("b", "advisory", ["pass"])
        rows[-2]["workarounds"] = ["macos-xcrun-tool-entry"]
        self.assertEqual(compat.summarize(rows), {"p/a": "qualified-with-workarounds",
                                                  "p/b": "advisory-pass-with-workarounds"})

    def test_annotations(self):
        tmp = Path(tempfile.mkdtemp())
        try:
            data = tmp / "rows.jsonl"
            rows = rows_for("ok", "qualified", ["pass"]) + rows_for("bad", "qualified", ["fail"], ["divergence:x"])
            rows += rows_for("adv", "advisory", ["fail"], ["divergence:y"])
            rows += rows_for("advb", "advisory", ["fail"], ["anneal-setup:toolchain-resolution"])
            data.write_text("".join(json.dumps(r) + "\n" for r in rows))
            from contextlib import redirect_stdout
            import io
            buf = io.StringIO()
            with redirect_stdout(buf):
                compat.main(["report", str(data), "--annotate", "--out", str(tmp / "r.md")])
            out = buf.getvalue()
            self.assertIn("::error title=Cargo compatibility::p/bad failed", out)
            self.assertIn("::warning title=Cargo compatibility (advisory)::p/adv advisory-fail", out)
            self.assertIn("::warning title=Cargo compatibility (advisory)::p/advb advisory-blocked", out)
            self.assertNotIn("::error title=Cargo compatibility::p/adv", out)
            self.assertNotIn("p/ok", out)
        finally:
            shutil.rmtree(tmp)

    def test_build_record_keeps_other_platforms(self):
        rows = rows_for("a", "qualified", ["pass", "pass"])
        rows[0].update(provider="nix", anneal_sha256="x", wrapper="explicit", workarounds=[])
        previous = {"results": {"q/old": {"verdict": "qualified"}, "p/a": {"verdict": "failed"}}}
        identities = {"stable": {"release": "1.100.1", "date": "d", "spec": "pinned:1.100.1"}}
        record = compat.build_record(identities, rows, previous)
        self.assertEqual(record["results"]["q/old"], {"verdict": "qualified"})
        self.assertEqual(record["results"]["p/a"]["verdict"], "qualified")
        self.assertEqual(record["results"]["p/a"]["steps_passed"], 2)
        self.assertEqual(record["identities"], identities)

    def test_report_renders(self):
        tmp = Path(tempfile.mkdtemp())
        try:
            data = tmp / "rows.jsonl"
            rows = rows_for("a", "qualified", ["pass"]) + rows_for("c", "qualified", ["fail"], ["divergence:x|y"])
            data.write_text("".join(json.dumps(r) + "\n" for r in rows))
            out = tmp / "r.md"
            compat.main(["report", str(data), "--out", str(out)])
            text = out.read_text()
            self.assertIn("| p | a |", text)
            self.assertIn("divergence:x\\|y", text)
        finally:
            shutil.rmtree(tmp)


class RecordTests(unittest.TestCase):
    def test_recorded_identities_and_docs_agree(self):
        record = json.loads(compat.RECORD.read_text())
        self.assertEqual(record["schema"], compat.SCHEMA)
        for channel, ident in record["identities"].items():
            self.assertEqual(compat.pinned_spec(channel, ident), ident["spec"])
        doc = DOC.read_text()
        for entry in json.loads(compat.MATRIX.read_text())["toolchains"]:
            self.assertIn(f"`{entry['id']}`", doc)


class WorkflowTests(unittest.TestCase):
    def setUp(self):
        self.text = WORKFLOW.read_text()

    def test_restrained_triggers_and_permissions(self):
        self.assertIn("schedule:", self.text)
        self.assertIn("workflow_dispatch:", self.text)
        self.assertIn("contents: read", self.text)
        self.assertNotIn("secrets.", self.text)
        self.assertNotIn("contents: write", self.text)
        self.assertIn("scripts/architecture-compat/**", self.text)

    def test_referenced_repo_paths_exist(self):
        import re
        for path in set(re.findall(r"(scripts/[\w./-]+\.(?:py|sh|json))", self.text)):
            self.assertTrue((REPO / path).exists(), path)

    @unittest.skipUnless(shutil.which("ruby"), "ruby provides an offline YAML parser")
    def test_yaml_structure(self):
        out = subprocess.run(["ruby", "-ryaml", "-rjson", "-e",
                              "puts JSON.generate(YAML.safe_load(File.read(ARGV[0]), aliases: true))",
                              str(WORKFLOW)], capture_output=True, text=True, check=True)
        doc = json.loads(out.stdout)
        triggers = doc.get("on") or doc.get("true")  # YAML 1.1 reads `on` as true
        self.assertIn("schedule", triggers)
        self.assertIn("pull_request", triggers)
        self.assertEqual(doc["permissions"], {"contents": "read"})
        for name, job in doc["jobs"].items():
            self.assertIn("runs-on", job, name)
            self.assertIn("timeout-minutes", job, name)
            self.assertTrue(job["steps"], name)
            needs = job.get("needs") or []
            for need in [needs] if isinstance(needs, str) else needs:
                self.assertIn(need, doc["jobs"], f"{name} needs unknown {need}")
        crons = [c["cron"] for c in triggers["schedule"]]
        for cron in crons:
            self.assertEqual(len(cron.split()), 5)
        # The set selection compares github.event.schedule with the weekly cron.
        weekly = [c for c in crons if c.split()[4] != "*"]
        self.assertEqual(len(weekly), 1)
        self.assertIn(f"'{weekly[0]}'", WORKFLOW.read_text().split("Choose the toolchain set", 1)[1])
        # Every matrix set offered for manual runs exists in matrix.json.
        sets = {s for e in json.loads(compat.MATRIX.read_text())["toolchains"] for s in e["sets"]}
        self.assertTrue(set(triggers["workflow_dispatch"]["inputs"]["set"]["options"]) <= sets)


if __name__ == "__main__":
    unittest.main()
