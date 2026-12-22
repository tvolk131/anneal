"""Unit and synthetic integration tests for scripts/bench-large-edits.py."""

from __future__ import annotations

import importlib.util
import io
import json
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "bench-large-edits.py"


def _load_module():
    spec = importlib.util.spec_from_file_location("bench_large_edits", SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


bench = _load_module()


def _make_crate_tarball(dest: Path, name: str, version: str, files: dict[str, str]) -> None:
    dest.parent.mkdir(parents=True, exist_ok=True)
    with tarfile.open(dest, "w:gz") as tf:
        for rel, content in files.items():
            data = content.encode("utf-8")
            info = tarfile.TarInfo(name=f"{name}-{version}/{rel}")
            info.size = len(data)
            tf.addfile(info, io.BytesIO(data))


def _anneal_json(
    *,
    ok: bool = True,
    state: str = "incremental",
    cache: str = "none",
    hits: int = 120,
    misses: int = 2,
    vendor_hits: int = 5,
    message: str | None = None,
) -> str:
    test_action: dict = {
        "action": "cargo_workspace test //:ws[test:unit:ws-app]",
        "cache": cache,
        "code": "ok" if ok else "test_failed",
        "exit": 0,
        "test_exit": 0 if ok else 101,
        "failed_cases": [] if ok else [{"name": "tests::changed", "message": message or ""}],
        "cases": {"passed": 1, "failed": 0} if ok else {"passed": 0, "failed": 1},
        "message": message,
        "cargo_test": {
            "state": state,
            "direct": True,
            "materialize_ms": 45,
            "compile_ms": 1100,
            "checkpoint_ms": 220,
            "test_ms": 60,
            "teardown_ms": 35,
            "total_ms": 1460,
        },
    }
    return json.dumps(
        {
            "version": 1,
            "ok": ok,
            "actions": [
                {"action": "cargo_workspace fetch //:ws", "cache": "local", "exit": 0, "test_exit": None},
                test_action,
            ],
            "summary": {"local_hits": 1, "remote_hits": 0, "executed": 1, "skipped": 0},
            "rustc": {
                "hits": hits,
                "vendor_test_hits": vendor_hits,
                "remote_hits": 0,
                "misses": misses,
                "stores": misses,
                "shared_bytes": 0,
                "copied_bytes": 4096,
                "reused_bytes": 0,
                "peer_reuses": 0,
                "shared_artifacts": 0,
            },
        }
    )


class TopologyAndWorkspaceTests(unittest.TestCase):
    def test_topology_is_acyclic_and_partitions_fanout(self):
        for n in (16, 64, 96, 150):
            topo = bench.plan_workspace_topology(n)
            ordered = topo["ordered"]
            deps = topo["deps"]
            self.assertEqual(len(ordered), n)
            self.assertEqual(len(set(ordered)), n)
            pos = {name: idx for idx, name in enumerate(ordered)}
            for crate, crate_deps in deps.items():
                for dep in crate_deps:
                    self.assertLess(
                        pos[dep],
                        pos[crate],
                        f"dependency cycle or out-of-order edge {crate} -> {dep}",
                    )
            # ws-app must transitively reach every crate in the workspace.
            reachable = set()
            stack = ["ws-app"]
            while stack:
                cur = stack.pop()
                if cur in reachable:
                    continue
                reachable.add(cur)
                stack.extend(deps[cur])
            self.assertEqual(reachable, set(ordered))
            # Fanout and independent sets partition the workspace cleanly.
            fan = set(topo["fanout_crates"])
            ind = set(topo["independent_crates"])
            self.assertEqual(fan | ind, set(ordered))
            self.assertEqual(fan & ind, set())
            self.assertIn("ws-fanout", fan)
            self.assertIn("ws-app", fan)
            self.assertIn("ws-core", ind)
            self.assertIn("ws-codec", ind)
            self.assertGreater(len(fan), 4)
            self.assertGreater(len(ind), 4)

    def test_topology_rejects_too_few_crates(self):
        with self.assertRaises(ValueError):
            bench.plan_workspace_topology(12)

    def test_generate_workspace_template_and_edits(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td) / "ws"
            info = bench.generate_workspace_template(
                root, crate_count=16, modules_per_crate=3
            )
            self.assertEqual(info["local_crates"], 16)
            self.assertEqual(info["proc_macro_crates"], 1)
            self.assertEqual(info["build_script_crates"], 1)
            # 15 non-macro crates * (1 lib + 3 mods) + 3 ws-macros + 1 build.rs + 2 edit_target.rs
            self.assertEqual(info["rust_files"], 15 * 4 + 3 + 1 + 2)
            self.assertTrue((root / "Cargo.toml").is_file())
            self.assertTrue((root / "crates/ws-build-info/build.rs").is_file())
            self.assertTrue((root / "crates/ws-build-info/revision.txt").is_file())
            self.assertTrue((root / "crates/ws-codec/entry.toml").is_file())
            self.assertIn("proc-macro = true", (root / "crates/ws-macros/Cargo.toml").read_text())

            # Leaf edit updates only ws-app/src/edit_target.rs
            fan_before = (root / "crates/ws-fanout/src/edit_target.rs").read_text()
            bench.apply_leaf_edit(
                root,
                leaf_actual="leaf-a",
                leaf_expected="leaf-b",
                fanout_expected_tag="init-fanout",
            )
            leaf_src = (root / "crates/ws-app/src/edit_target.rs").read_text()
            self.assertIn('LEAF_TAG: &str = "leaf-a"', leaf_src)
            self.assertIn('EXPECTED_LEAF_TAG: &str = "leaf-b"', leaf_src)
            self.assertEqual(
                (root / "crates/ws-fanout/src/edit_target.rs").read_text(), fan_before
            )

            # Fanout edit updates both ws-fanout and ws-app edit targets
            bench.apply_fanout_edit(
                root,
                fanout_actual_tag="fan-actual",
                fanout_expected_tag="fan-expected",
                leaf_tag="leaf-sync",
            )
            fan_src = (root / "crates/ws-fanout/src/edit_target.rs").read_text()
            leaf_src = (root / "crates/ws-app/src/edit_target.rs").read_text()
            self.assertIn('FANOUT_TAG: &str = "fan-actual"', fan_src)
            self.assertIn('EXPECTED_FANOUT_TAG: &str = "fan-expected"', leaf_src)
            self.assertIn('LEAF_TAG: &str = "leaf-sync"', leaf_src)


class AuditAndSanitizationTests(unittest.TestCase):
    def test_audit_passes_clean_crates_and_flags_workspace_reads(self):
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            index_dir = "index.crates.io-test"
            cache_dir = tmp / "cargo-home/registry/cache" / index_dir
            lock = tmp / "Cargo.lock"
            lock.write_text(
                'version = 4\n\n'
                '[[package]]\nname = "clean_macro"\nversion = "1.0.0"\n'
                'source = "registry+https://github.com/rust-lang/crates.io-index"\n'
                'checksum = "aaa"\n\n'
                '[[package]]\nname = "clean_build"\nversion = "1.0.0"\n'
                'source = "registry+https://github.com/rust-lang/crates.io-index"\n'
                'checksum = "bbb"\n',
                encoding="utf-8",
            )
            _make_crate_tarball(
                cache_dir / "clean_macro-1.0.0.crate",
                "clean_macro",
                "1.0.0",
                {
                    "Cargo.toml": '[package]\nname="clean_macro"\nversion="1.0.0"\n[lib]\nproc-macro=true\n',
                    "src/lib.rs": "pub fn expand() {}\n",
                },
            )
            _make_crate_tarball(
                cache_dir / "clean_build-1.0.0.crate",
                "clean_build",
                "1.0.0",
                {
                    "Cargo.toml": '[package]\nname="clean_build"\nversion="1.0.0"\n',
                    "build.rs": 'fn main() { println!("cargo:rerun-if-changed=build.rs"); }\n',
                    "src/lib.rs": "",
                },
            )
            res = bench.audit_registry_crates(lock, tmp / "cargo-home", index_dir)
            self.assertTrue(res["safe_for_empty_vendor_macro_inputs"])
            self.assertEqual(res["registry_proc_macros"], ["clean_macro 1.0.0"])
            self.assertEqual(res["registry_build_scripts"], ["clean_build 1.0.0"])

            # Now inject a hidden workspace read in clean_macro
            _make_crate_tarball(
                cache_dir / "clean_macro-1.0.0.crate",
                "clean_macro",
                "1.0.0",
                {
                    "Cargo.toml": '[package]\nname="clean_macro"\nversion="1.0.0"\n[lib]\nproc-macro=true\n',
                    "src/lib.rs": 'pub fn expand() { let _ = std::fs::read("secret.txt"); }\n',
                },
            )
            bad = bench.audit_registry_crates(lock, tmp / "cargo-home", index_dir)
            self.assertFalse(bad["safe_for_empty_vendor_macro_inputs"])
            self.assertTrue(bad["workspace_reads_found"])

    def test_sanitize_record_rejects_host_paths(self):
        clean = {"mode": "standard", "wall_s": 1.23, "jobs": [{"agent": "alpha"}]}
        self.assertEqual(bench.sanitize_record(clean), clean)
        with self.assertRaises(RuntimeError):
            bench.sanitize_record({"path": "/Users/someone/repo"})
        with self.assertRaises(RuntimeError):
            bench.sanitize_record({"path": str(Path.home() / "foo")})


class VerifyAndParseTests(unittest.TestCase):
    def test_cargo_pass_fanout_and_fail_verification(self):
        pass_out = "running 1 test\ntest tests::changed ... ok\ntest result: ok. 1 passed; 0 failed;\n"
        pass_err = "   Compiling ws-fanout v0.1.0\n   Compiling ws-dom-00 v0.1.0\n   Compiling ws-app v0.1.0\n"
        row = bench.verify_and_parse(
            "cargo",
            pass_out,
            pass_err,
            expected_compiled_crates=("ws-fanout", "ws-app"),
            min_compiled_units=3,
        )
        self.assertEqual(row["compiled_units"], 3)
        self.assertTrue(row["result_verified"])

        # Fails when fewer than min_compiled_units were compiled
        with self.assertRaises(RuntimeError):
            bench.verify_and_parse("cargo", pass_out, pass_err, min_compiled_units=10)

        # Fail verification with token check and sibling cross-contamination guard
        fail_out = (
            "running 1 test\ntest tests::changed ... FAILED\n"
            "assertion `left == right` failed\n  left: \"tok-actual\"\n right: \"tok-expected\"\n"
            "test result: FAILED. 0 passed; 1 failed;\n"
        )
        fail_row = bench.verify_and_parse(
            "cargo",
            fail_out,
            "   Compiling ws-app v0.1.0\n",
            returncode=101,
            expected_outcome="fail",
            expected_tokens=("tok-actual", "tok-expected"),
            forbidden_tokens=("sibling-tok",),
            expected_compiled_crates=("ws-app",),
        )
        self.assertEqual(fail_row["observed_outcome"], "fail")
        self.assertEqual(fail_row["verified_tokens"], ["tok-actual", "tok-expected"])

        with self.assertRaises(RuntimeError):
            bench.verify_and_parse(
                "cargo",
                fail_out + "sibling-tok",
                "   Compiling ws-app v0.1.0\n",
                returncode=101,
                expected_outcome="fail",
                expected_tokens=("tok-actual",),
                forbidden_tokens=("sibling-tok",),
            )

    def test_anneal_pass_fail_state_and_stale_cache_rejection(self):
        out = _anneal_json(ok=True, state="dependencies", hits=93, misses=2, vendor_hits=0)
        row = bench.verify_and_parse(
            "dependencies",
            out,
            "",
            expected_anneal_state="dependencies",
        )
        self.assertEqual(row["cargo_test"]["state"], "dependencies")
        self.assertEqual(row["hits"], 93)
        self.assertEqual(row["executed"], 1)

        # Rejects wrong checkpoint state
        with self.assertRaises(RuntimeError):
            bench.verify_and_parse(
                "dependencies", out, "", expected_anneal_state="incremental"
            )

        # Rejects stale action cache hit
        cached = _anneal_json(ok=True, state="dependencies", cache="local")
        with self.assertRaises(RuntimeError):
            bench.verify_and_parse("dependencies", cached, "")

        # Standard mode requires vendor_test_hits > 0 when requested
        no_vendor = _anneal_json(ok=True, state="incremental", vendor_hits=0)
        with self.assertRaises(RuntimeError):
            bench.verify_and_parse(
                "standard",
                no_vendor,
                "",
                expected_anneal_state="incremental",
                require_vendor_test_hits=True,
            )

        # Anneal failure verification
        fail_out = _anneal_json(
            ok=False,
            state="incremental",
            message='test tests::changed ... FAILED\nleft: "act-1"\nright: "exp-1"',
        )
        fail_row = bench.verify_and_parse(
            "standard",
            fail_out,
            "",
            returncode=1,
            expected_outcome="fail",
            expected_tokens=("act-1", "exp-1"),
            forbidden_tokens=("other-1",),
            expected_anneal_state="incremental",
        )
        self.assertEqual(fail_row["observed_outcome"], "fail")


class SavedLargeEditTests(unittest.TestCase):
    def test_workspace_cache_rebuilds_the_affected_crates(self):
        path = ROOT / "docs/benchmarks/workspace-cache-large.jsonl"
        rows = [json.loads(line) for line in path.read_text().splitlines()]
        baseline = [r for r in rows if r["variant"] == "baseline-repeat"]
        self.assertEqual(len(baseline), 12)
        for row in baseline:
            self.assertTrue(row["jobs"][0]["result_verified"])
            if row["mode"] == "dependencies":
                self.assertEqual(row["rustc_hits"], 0)
        rows = [r for r in rows if r["variant"] == "workspace-cache"]
        self.assertEqual(len(rows), 18)
        for mode in ("cargo", "dependencies"):
            group = [r for r in rows if r["mode"] == mode]
            self.assertEqual(len(group), 9)
            outcomes = {}
            for row in group:
                job = row["jobs"][0]
                self.assertTrue(job["result_verified"])
                if mode == "dependencies":
                    self.assertEqual(job["executed"], 1)
                    self.assertEqual(job["cargo_test"]["state"], "dependencies")
                if row["phase"] == "fail_recovery":
                    outcomes[row["scenario"]] = job["observed_outcome"]
                    continue
                affected = 1 if row["scenario"] == "leaf" else row["workspace"]["fanout_crates"]
                if mode == "cargo":
                    self.assertEqual(job["compiled_units"], affected)
                else:
                    # The test binary always bypasses compiler caching.
                    self.assertEqual(job["misses"], affected - 1)
                    self.assertEqual(job["workspace_test_hits"] + job["misses"], 94)
            self.assertEqual(outcomes, {
                "fail_leaf": "fail", "fail_fanout": "fail", "recover": "pass"
            })


class SyntheticMainFlowTests(unittest.TestCase):
    def test_parser_and_summary_table(self):
        self.assertEqual(bench.parse_modes("cargo,standard"), ["cargo", "standard"])
        with self.assertRaises(Exception):
            bench.parse_modes("cargo,bogus")
        with self.assertRaises(Exception):
            bench.parse_modes("cargo,cargo")

        records = [
            {
                "phase": "edit",
                "scenario": "leaf",
                "mode": "cargo",
                "wall_s": 1.2,
                "cpu_children_s": 1.5,
                "compiled_units_total": 1,
                "jobs": [{"agent": "alpha", "seconds": 1.2}],
            },
            {
                "phase": "edit",
                "scenario": "leaf",
                "mode": "dependencies",
                "wall_s": 2.4,
                "cpu_children_s": 4.2,
                "rustc_hits": 93,
                "rustc_misses": 2,
                "jobs": [
                    {
                        "agent": "alpha",
                        "seconds": 2.4,
                        "cargo_test": {
                            "materialize_ms": 50,
                            "compile_ms": 1800,
                            "checkpoint_ms": 300,
                            "test_ms": 80,
                            "teardown_ms": 40,
                        },
                    }
                ],
            },
        ]
        table = bench.format_summary_table(records)
        self.assertIn("leaf", table)
        self.assertIn("dependencies", table)
        self.assertIn("50/1800/300/80/40", table)

    def test_synthetic_end_to_end_run(self):
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            fake_bin = tmp / "bin/anneal"
            fake_bin.parent.mkdir(parents=True)
            fake_bin.write_text("#!/bin/sh\n", encoding="utf-8")
            (fake_bin.parent / "anneal-rustc-wrapper").write_text("#!/bin/sh\n", encoding="utf-8")
            out_jsonl = tmp / "out.jsonl"

            def fake_seed(_lock, _src, dst):
                dst.mkdir(parents=True, exist_ok=True)
                return {
                    "seeded_crates": 34,
                    "required_crates": 34,
                    "missing_crates": [],
                    "missing_index_entries": [],
                    "index_dir": "idx",
                    "cargo_offline_ready": True,
                    "anneal_offline_ready": True,
                }

            def fake_audit(_lock, _ch, _idx):
                return {
                    "registry_crates_checked": 34,
                    "registry_proc_macros": ["serde_derive 1.0.230"],
                    "registry_build_scripts": ["libc 0.2.191"],
                    "workspace_reads_found": [],
                    "safe_for_empty_vendor_macro_inputs": True,
                }

            def fake_lock(ws_dir, _ch, _env, _ref):
                (ws_dir / "Cargo.lock").write_text("version = 4\n", encoding="utf-8")
                return {"registry_crates": 34, "lock_matches_cargo_external": True}

            anneal_calls_by_tree: dict[str, int] = {}

            def fake_run_cmd(cwd, args, env, *, allow_failure=False, timeout=900):
                if args[0] == "git":
                    if "worktree" in args:
                        Path(args[-1]).mkdir(parents=True, exist_ok=True)
                    return "", "", 0
                if args[0] == "cargo" and args[1] == "fetch":
                    return "", "", 0
                leaf_src = (cwd / "crates/ws-app/src/edit_target.rs").read_text()
                fan_src = (cwd / "crates/ws-fanout/src/edit_target.rs").read_text()
                leaf_actual = leaf_src.split('LEAF_TAG: &str = "')[1].split('"')[0]
                leaf_expected = leaf_src.split('EXPECTED_LEAF_TAG: &str = "')[1].split('"')[0]
                fan_actual = fan_src.split('FANOUT_TAG: &str = "')[1].split('"')[0]
                fan_expected = leaf_src.split('EXPECTED_FANOUT_TAG: &str = "')[1].split('"')[0]
                should_fail = (leaf_actual != leaf_expected) or (fan_actual != fan_expected)
                if args[0] == "cargo":
                    compiled = "\n".join(
                        f"   Compiling crate-{i} v0.1.0" for i in range(10)
                    ) + "\n   Compiling ws-fanout v0.1.0\n   Compiling ws-app v0.1.0\n"
                    if should_fail:
                        msg = (
                            "running 1 test\ntest tests::changed ... FAILED\n"
                            f"{leaf_actual} {leaf_expected} {fan_actual} {fan_expected}\n"
                            "test result: FAILED. 0 passed; 1 failed;\n"
                        )
                        return msg, compiled, 101
                    return (
                        "running 1 test\ntest tests::changed ... ok\ntest result: ok. 1 passed; 0 failed;\n",
                        compiled,
                        0,
                    )
                key = str(cwd)
                count = anneal_calls_by_tree.get(key, 0)
                anneal_calls_by_tree[key] = count + 1
                is_deps = "reuse_test_dependencies=True" in (cwd / "BUILD").read_text()
                state = "cold" if count == 0 else ("dependencies" if is_deps else "incremental")
                if should_fail:
                    msg = f"test tests::changed ... FAILED\n{leaf_actual} {leaf_expected} {fan_actual} {fan_expected}"
                    return _anneal_json(ok=False, state=state, message=msg, vendor_hits=0 if is_deps else 5), "", 1
                return _anneal_json(ok=True, state=state, vendor_hits=0 if is_deps else 5), "", 0

            with (
                mock.patch.object(bench, "seed_cargo_home", side_effect=fake_seed),
                mock.patch.object(bench, "audit_registry_crates", side_effect=fake_audit),
                mock.patch.object(bench, "generate_offline_lockfile", side_effect=fake_lock),
                mock.patch.object(bench, "run_cmd", side_effect=fake_run_cmd),
            ):
                bench.main(
                    [
                        str(fake_bin),
                        "--crates",
                        "16",
                        "--modules-per-crate",
                        "2",
                        "--rounds",
                        "2",
                        "--agents",
                        "2",
                        "--scratch-dir",
                        str(tmp / "scratch"),
                        "--output",
                        str(out_jsonl),
                        "--label",
                        "synthetic-test",
                    ]
                )

            rows = [json.loads(line) for line in out_jsonl.read_text().splitlines()]
            # 2 scenarios * 2 rounds * 3 modes = 12 edit rows + 3 modes * 3 fail_recovery steps = 9
            self.assertEqual(len(rows), 21)
            edit_rows = [r for r in rows if r["phase"] == "edit"]
            self.assertEqual(len(edit_rows), 12)
            fr_rows = [r for r in rows if r["phase"] == "fail_recovery"]
            self.assertEqual(len(fr_rows), 9)
            self.assertTrue(all(r["verification"]["all_verified"] for r in fr_rows))
            # Verify cyclic mode order rotation on round 0 vs round 1
            r0_leaf = [r["mode"] for r in edit_rows if r["scenario"] == "leaf" and r["round"] == 0]
            r1_leaf = [r["mode"] for r in edit_rows if r["scenario"] == "leaf" and r["round"] == 1]
            self.assertEqual(r0_leaf, ["cargo", "standard", "dependencies"])
            self.assertEqual(r1_leaf, ["standard", "dependencies", "cargo"])


if __name__ == "__main__":
    unittest.main()
