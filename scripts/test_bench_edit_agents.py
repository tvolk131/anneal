"""Unit and synthetic integration tests for scripts/bench-edit-agents.py."""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "bench-edit-agents.py"


def _load_module():
    spec = importlib.util.spec_from_file_location("bench_edit_agents", SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


bench = _load_module()


def _anneal_pass_json(*, hits=44, misses=1, vendor_hits=5, cache="none", test_exit=0):
    return json.dumps(
        {
            "version": 1,
            "ok": test_exit == 0,
            "actions": [
                {"action": "cargo_workspace fetch //:ws serde-1.0", "cache": "local", "exit": 0, "test_exit": None},
                {
                    "action": "cargo_workspace test //:ws[test:unit:report]",
                    "cache": cache,
                    "code": "ok" if test_exit == 0 else "test_failed",
                    "exit": 0,
                    "test_exit": test_exit,
                    "failed_cases": [],
                    "cases": {"passed": 1, "failed": 0},
                    "message": None,
                },
            ],
            "summary": {"local_hits": 1, "remote_hits": 0, "executed": 1, "skipped": 0},
            "rustc": {
                "hits": hits,
                "vendor_test_hits": vendor_hits,
                "remote_hits": 0,
                "misses": misses,
                "stores": 1,
                "shared_bytes": 0,
                "copied_bytes": 1024,
                "reused_bytes": 4096,
                "peer_reuses": 2,
                "shared_artifacts": 0,
            },
        }
    )


def _anneal_fail_json(message: str, *, hits=44, misses=1, vendor_hits=5, cache="none"):
    return json.dumps(
        {
            "version": 1,
            "ok": False,
            "actions": [
                {"action": "cargo_workspace fetch //:ws serde-1.0", "cache": "local", "exit": 0, "test_exit": None},
                {
                    "action": "cargo_workspace test //:ws[test:unit:report]",
                    "cache": cache,
                    "code": "test_failed",
                    "exit": 0,
                    "test_exit": 101,
                    "failed_cases": [{"name": "changed", "message": message}],
                    "cases": {"passed": 0, "failed": 1},
                    "message": message,
                },
            ],
            "summary": {"local_hits": 1, "remote_hits": 0, "executed": 1, "skipped": 0},
            "rustc": {
                "hits": hits,
                "vendor_test_hits": vendor_hits,
                "remote_hits": 0,
                "misses": misses,
                "stores": 1,
                "shared_bytes": 0,
                "copied_bytes": 512,
                "reused_bytes": 2048,
                "peer_reuses": 1,
                "shared_artifacts": 0,
            },
        }
    )


class FairnessAndPercentileTests(unittest.TestCase):
    def test_percentile_interpolation(self):
        self.assertEqual(bench.percentile([2.5], 95.0), 2.5)
        self.assertAlmostEqual(bench.percentile([1.0, 2.0, 3.0, 4.0], 50.0), 2.5)
        self.assertAlmostEqual(bench.percentile([1.0, 2.0, 3.0, 4.0], 95.0), 3.85)
        with self.assertRaises(ValueError):
            bench.percentile([], 50.0)

    def test_fairness_uniform_and_skewed(self):
        uniform = [
            {"agent": "alpha", "seconds": 2.0},
            {"agent": "bravo", "seconds": 2.0},
            {"agent": "charlie", "seconds": 2.0},
        ]
        f_u = bench.compute_fairness(uniform)
        self.assertEqual(f_u["min_s"], 2.0)
        self.assertEqual(f_u["max_s"], 2.0)
        self.assertEqual(f_u["spread_s"], 0.0)
        self.assertEqual(f_u["max_min_ratio"], 1.0)
        self.assertEqual(f_u["cv"], 0.0)
        self.assertEqual(f_u["jain_index"], 1.0)

        skewed = [
            {"agent": "alpha", "seconds": 1.0},
            {"agent": "bravo", "seconds": 1.0},
            {"agent": "charlie", "seconds": 5.0},
        ]
        f_s = bench.compute_fairness(skewed)
        self.assertEqual(f_s["fastest_agent"], "alpha")
        self.assertEqual(f_s["straggler_agent"], "charlie")
        self.assertEqual(f_s["spread_s"], 4.0)
        self.assertEqual(f_s["max_min_ratio"], 5.0)
        self.assertEqual(f_s["max_median_ratio"], 5.0)
        self.assertLess(f_s["jain_index"], 0.7)
        self.assertGreater(f_s["cv"], 0.7)


class DescendantRssTests(unittest.TestCase):
    def test_descendant_tree_walk_excludes_unrelated_and_helper_pids(self):
        rows = [
            (1, 0, 100),
            (100, 1, 500),  # root harness
            (101, 100, 1024),  # direct child (e.g. anneal)
            (102, 101, 2048),  # grandchild (e.g. cargo)
            (103, 102, 4096),  # great-grandchild (e.g. rustc)
            (104, 100, 300),  # helper ps pid to exclude
            (200, 1, 99999),  # unrelated system process
            (201, 200, 88888),  # unrelated child
        ]
        total, count = bench.descendant_rss_snapshot(100, rows, exclude_pids={104})
        self.assertEqual(total, 1024 + 2048 + 4096)
        self.assertEqual(count, 3)

    def test_descendant_tree_walk_handles_cycles_safely(self):
        rows = [
            (10, 20, 500),
            (20, 10, 600),
        ]
        total, count = bench.descendant_rss_snapshot(10, rows)
        self.assertEqual(total, 600)
        self.assertEqual(count, 1)

    def test_process_rows_live_smoke(self):
        rows = list(bench.process_rows())
        self.assertGreater(len(rows), 0)
        for pid, ppid, rss in rows[:10]:
            self.assertIsInstance(pid, int)
            self.assertIsInstance(ppid, int)
            self.assertIsInstance(rss, int)
            self.assertGreaterEqual(rss, 0)

    def test_process_rows_linux_proc_parser(self):
        with tempfile.TemporaryDirectory() as td:
            fake_proc = Path(td)
            (fake_proc / "100").mkdir()
            (fake_proc / "100/status").write_text(
                "Name:\tpython3\nPid:\t100\nPPid:\t1\nVmRSS:\t1234 kB\n",
                encoding="utf-8",
            )
            (fake_proc / "101").mkdir()
            (fake_proc / "101/status").write_text(
                "Name:\trustc\nPid:\t101\nPPid:\t100\nVmRSS:\t56789 kB\n",
                encoding="utf-8",
            )
            (fake_proc / "102").mkdir()
            (fake_proc / "102/status").write_text(
                "Name:\tkthread\nPid:\t102\nPPid:\t2\n",
                encoding="utf-8",
            )
            real_path = bench.Path

            def fake_path(arg):
                return fake_proc if arg == "/proc" else real_path(arg)

            with (
                mock.patch.object(bench.sys, "platform", "linux"),
                mock.patch.object(bench, "Path", side_effect=fake_path),
            ):
                rows = sorted(bench.process_rows())
            self.assertEqual(rows, [(100, 1, 1234), (101, 100, 56789), (102, 2, 0)])


class EnvIoAndTelemetryTests(unittest.TestCase):
    def test_clean_env_scrubs_overrides_and_preserves_manifest(self):
        fake_env = {
            "PATH": "/usr/bin",
            "ANNEAL_STORE_DIR": "/bad/store",
            "ANNEAL_TOOLCHAIN_MANIFEST": "/nix/store/manifest.json",
            "CARGO_TARGET_DIR": "/bad/target",
            "RUSTC_WRAPPER": "sccache",
            "RUSTC_WORKSPACE_WRAPPER": "other",
            "RUSTFLAGS": "-C target-cpu=native",
            "GIT_DIR": "/bad/git",
            "XDG_CACHE_HOME": "/bad/cache",
            "CI": "1",
        }
        with mock.patch.dict(os.environ, fake_env, clear=True):
            cleaned = bench.clean_env()
        self.assertEqual(cleaned["PATH"], "/usr/bin")
        self.assertEqual(cleaned["ANNEAL_TOOLCHAIN_MANIFEST"], "/nix/store/manifest.json")
        self.assertNotIn("RUSTC_WRAPPER", cleaned)
        self.assertNotIn("RUSTC_WORKSPACE_WRAPPER", cleaned)
        self.assertEqual(cleaned["GIT_CONFIG_GLOBAL"], os.devnull)
        for scrubbed in ("ANNEAL_STORE_DIR", "CARGO_TARGET_DIR", "RUSTFLAGS", "GIT_DIR", "XDG_CACHE_HOME", "CI"):
            self.assertNotIn(scrubbed, cleaned)

    def test_io_metrics_linux_and_macos(self):
        with mock.patch.object(bench.sys, "platform", "linux"):
            lin = bench.io_metrics(2048, 4096)
        self.assertEqual(lin["read_mib_512b"], 1.0)
        self.assertEqual(lin["write_mib_512b"], 2.0)

        with mock.patch.object(bench.sys, "platform", "darwin"):
            mac = bench.io_metrics(0, 0)
        self.assertNotIn("read_mib_512b", mac)
        self.assertIn("limitations", mac)

    def test_aggregate_cache_telemetry_cargo_and_anneal(self):
        cargo = bench.aggregate_cache_telemetry(
            "cargo", [{"compiled_units": 1}, {"compiled_units": 2}]
        )
        self.assertFalse(cargo["available"])
        self.assertEqual(cargo["compiled_units"], 3)

        anneal = bench.aggregate_cache_telemetry(
            "anneal",
            [
                {"hits": 40, "misses": 1, "vendor_test_hits": 5, "workspace_test_hits": 2, "action_local_hits": 68, "executed": 1, "stores": 1, "copied_bytes": 10, "shared_bytes": 20, "reused_bytes": 30},
                {"hits": 44, "misses": 1, "vendor_test_hits": 5, "action_local_hits": 68, "executed": 1, "stores": 1, "copied_bytes": 15, "shared_bytes": 25, "reused_bytes": 35},
            ],
        )
        self.assertTrue(anneal["available"])
        self.assertEqual(anneal["rustc_hits"], 84)
        self.assertEqual(anneal["rustc_misses"], 2)
        self.assertAlmostEqual(anneal["rustc_hit_rate"], 84 / 86, places=4)
        self.assertEqual(anneal["rustc_vendor_test_hits"], 10)
        self.assertEqual(anneal["rustc_workspace_test_hits"], 2)
        self.assertEqual(anneal["action_local_hits"], 136)
        self.assertEqual(anneal["reused_bytes"], 65)


class DiskFootprintTests(unittest.TestCase):
    def test_dir_footprint_and_hardlinks(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            f1 = root / "a.bin"
            f1.write_bytes(b"x" * 4096)
            f2 = root / "b.bin"
            os.link(f1, f2)
            sub = root / "sub"
            sub.mkdir()
            (sub / "c.bin").write_bytes(b"y" * 1024)
            (sub / "link.bin").symlink_to(f1)

            fp = bench.measure_dir_footprint([root])
            self.assertEqual(fp["file_count"], 3)
            self.assertEqual(fp["hardlink_count"], 1)
            self.assertEqual(fp["logical_bytes"], 4096 + 4096 + 1024)
            self.assertEqual(fp["unique_inode_bytes"], 4096 + 1024)
            self.assertGreaterEqual(fp["allocated_bytes"], 0)

    def test_tool_footprint_and_delta(self):
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            t1 = tmp / "anneal" / "alpha"
            (t1 / ".anneal/local/warm/h1/artifacts").mkdir(parents=True)
            (t1 / ".anneal/local/warm/h1/artifacts/a.rlib").write_bytes(b"a" * 2048)
            (tmp / "anneal-store").mkdir()
            (tmp / "anneal-store/blob").write_bytes(b"b" * 4096)
            (tmp / "anneal-cargo-home").mkdir()
            (tmp / "anneal-cargo-home/c.crate").write_bytes(b"c" * 512)

            before = bench.measure_tool_footprint("anneal", tmp, [t1])
            self.assertEqual(before["worktrees_state_bytes"], 2048)
            self.assertEqual(before["shared_store_bytes"], 4096)
            self.assertEqual(before["cargo_home_bytes"], 512)
            self.assertEqual(before["total_bytes"], 2048 + 4096 + 512)

            (tmp / "anneal-store/blob2").write_bytes(b"d" * 1024)
            after = bench.measure_tool_footprint("anneal", tmp, [t1])
            delta = bench.footprint_delta(before, after)
            self.assertEqual(delta["delta_shared_store_bytes"], 1024)
            self.assertEqual(delta["delta_total_bytes"], 1024)
            self.assertEqual(delta["delta_worktrees_state_bytes"], 0)


class OfflineSeedingTests(unittest.TestCase):
    def test_seed_cargo_home_complete_and_missing(self):
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            lock = tmp / "Cargo.lock"
            lock.write_text(
                'version = 3\n'
                '[[package]]\nname = "report"\nversion = "0.1.0"\n'
                '[[package]]\nname = "a"\nversion = "0.1.0"\nsource = "registry+https://github.com/rust-lang/crates.io-index"\n'
                '[[package]]\nname = "ab"\nversion = "0.2.0"\nsource = "registry+https://github.com/rust-lang/crates.io-index"\n'
                '[[package]]\nname = "abc"\nversion = "0.3.0"\nsource = "registry+https://github.com/rust-lang/crates.io-index"\n'
                '[[package]]\nname = "serde"\nversion = "1.0.228"\nsource = "registry+https://github.com/rust-lang/crates.io-index"\n',
                encoding="utf-8",
            )
            src_home = tmp / "host-cargo"
            idx = "index.crates.io-1949cf8c6b5b557f"
            cache_dir = src_home / "registry/cache" / idx
            idx_dir = src_home / "registry/index" / idx
            cache_dir.mkdir(parents=True)
            idx_dir.mkdir(parents=True)
            (idx_dir / "config.json").write_text('{"dl":"https://static.crates.io/crates"}', encoding="utf-8")
            for name, ver, rel in [
                ("a", "0.1.0", Path("1/a")),
                ("ab", "0.2.0", Path("2/ab")),
                ("abc", "0.3.0", Path("3/a/abc")),
                ("serde", "1.0.228", Path("se/rd/serde")),
            ]:
                (cache_dir / f"{name}-{ver}.crate").write_bytes(b"tarball")
                p = idx_dir / ".cache" / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_bytes(b"index-entry")

            dest_home = tmp / "dest-cargo"
            info = bench.seed_cargo_home(lock, src_home, dest_home)
            self.assertTrue(info["cargo_offline_ready"])
            self.assertTrue(info["anneal_offline_ready"])
            self.assertEqual(info["seeded_crates"], 4)
            self.assertEqual(info["missing_crates"], [])
            self.assertTrue((dest_home / "registry/cache" / idx / "serde-1.0.228.crate").is_file())
            self.assertTrue((dest_home / "registry/index" / idx / "config.json").is_file())
            self.assertTrue((dest_home / "registry/index" / idx / ".cache/se/rd/serde").is_file())

            # Remove one crate and confirm incomplete status is detected.
            (cache_dir / "serde-1.0.228.crate").unlink()
            info_missing = bench.seed_cargo_home(lock, src_home, tmp / "dest-cargo-2")
            self.assertFalse(info_missing["cargo_offline_ready"])
            self.assertFalse(info_missing["anneal_offline_ready"])
            self.assertEqual(info_missing["missing_crates"], ["serde-1.0.228.crate"])


class VerificationAndConflictTests(unittest.TestCase):
    def test_registry_seed_can_skip_all_compiler_lookups(self):
        report = json.loads(_anneal_pass_json(hits=0, misses=0, vendor_hits=0))
        phases = {"state": "dependencies", "direct": True, "checkpoint_ms": 42}
        report["actions"][1]["cargo_test"] = phases
        job = bench.verify_and_parse("anneal", Path("alpha"), json.dumps(report), "")
        self.assertEqual(job["cargo_test"], phases)
        self.assertIsNone(bench.aggregate_cache_telemetry("anneal", [job])["rustc_hit_rate"])

    def test_verify_cargo_pass_and_conflict_fail(self):
        tree = Path("/tmp/alpha")
        pass_row = bench.verify_and_parse(
            "cargo",
            tree,
            "running 1 test\ntest changed ... ok\ntest result: ok. 1 passed; 0 failed;\n",
            "   Compiling report v0.1.0 (/tmp/alpha)\n",
        )
        self.assertTrue(pass_row["result_verified"])
        self.assertEqual(pass_row["compiled_units"], 1)
        self.assertEqual(pass_row["observed_outcome"], "pass")

        toks = bench.conflict_tokens("c1-03-bravo")
        fail_stdout = (
            "running 1 test\ntest changed ... FAILED\n"
            f'assertion `left == right` failed\n  left: "{toks[0]}"\n right: "{toks[1]}"\n'
            "test result: FAILED. 0 passed; 1 failed;\n"
        )
        fail_row = bench.verify_and_parse(
            "cargo",
            tree,
            fail_stdout,
            "   Compiling report v0.1.0 (/tmp/bravo)\n",
            returncode=101,
            expected_outcome="fail",
            expected_tokens=toks,
            forbidden_tokens=bench.conflict_tokens("c1-03-delta"),
        )
        self.assertEqual(fail_row["observed_outcome"], "fail")
        self.assertEqual(fail_row["verified_tokens"], list(toks))

        # Cross-contamination must fail loudly.
        sibling = bench.conflict_tokens("c1-03-delta")
        with self.assertRaisesRegex(RuntimeError, "cross-contamination"):
            bench.verify_and_parse(
                "cargo",
                tree,
                fail_stdout + f" leaked {sibling[0]}",
                "   Compiling report v0.1.0 (/tmp/bravo)\n",
                returncode=101,
                expected_outcome="fail",
                expected_tokens=toks,
                forbidden_tokens=sibling,
            )

        # Missing expected token (stale binary) must fail loudly.
        with self.assertRaisesRegex(RuntimeError, "missing expected token"):
            bench.verify_and_parse(
                "cargo",
                tree,
                "running 1 test\ntest changed ... FAILED\ntest result: FAILED. 0 passed; 1 failed;\n",
                "   Compiling report v0.1.0 (/tmp/bravo)\n",
                returncode=101,
                expected_outcome="fail",
                expected_tokens=toks,
            )

    def test_verify_anneal_pass_fail_and_stale_cache_rejection(self):
        tree = Path("/tmp/alpha")
        pass_row = bench.verify_and_parse("anneal", tree, _anneal_pass_json(), "")
        self.assertEqual(pass_row["hits"], 44)
        self.assertEqual(pass_row["vendor_test_hits"], 5)
        self.assertEqual(pass_row["action_local_hits"], 1)
        self.assertEqual(pass_row["executed"], 1)
        self.assertTrue(pass_row["result_verified"])

        # Cached test verdict on an edit must be rejected.
        with self.assertRaisesRegex(RuntimeError, "did not execute and pass"):
            bench.verify_and_parse("anneal", tree, _anneal_pass_json(cache="local"), "")

        toks = bench.conflict_tokens("c1-06-bravo")
        msg = f'test changed ... FAILED\nleft: "{toks[0]}"\nright: "{toks[1]}"\n'
        fail_row = bench.verify_and_parse(
            "anneal",
            tree,
            _anneal_fail_json(msg),
            "",
            returncode=1,
            expected_outcome="fail",
            expected_tokens=toks,
            forbidden_tokens=bench.conflict_tokens("c1-06-delta"),
        )
        self.assertEqual(fail_row["observed_outcome"], "fail")
        self.assertEqual(fail_row["verified_tokens"], list(toks))

        # Cached failing verdict must be rejected.
        with self.assertRaisesRegex(RuntimeError, "did not execute and fail"):
            bench.verify_and_parse(
                "anneal",
                tree,
                _anneal_fail_json(msg, cache="local"),
                "",
                returncode=1,
                expected_outcome="fail",
                expected_tokens=toks,
            )

        # Sibling token in Anneal failure message must fail loudly.
        sibling = bench.conflict_tokens("c1-06-delta")
        with self.assertRaisesRegex(RuntimeError, "cross-contamination"):
            bench.verify_and_parse(
                "anneal",
                tree,
                _anneal_fail_json(msg + sibling[1]),
                "",
                returncode=1,
                expected_outcome="fail",
                expected_tokens=toks,
                forbidden_tokens=sibling,
            )

    def test_apply_edit_pass_and_conflict(self):
        with tempfile.TemporaryDirectory() as td:
            tree = Path(td)
            (tree / "src").mkdir()
            (tree / "src/lib.rs").write_text("fn current() {}\n", encoding="utf-8")

            bench.apply_edit(tree, "fn current() {}", "r0-03-alpha", fail_conflict=False)
            content = (tree / "src/lib.rs").read_text(encoding="utf-8")
            self.assertIn('fn edited() -> &\'static str { "r0-03-alpha" }', content)
            self.assertIn('assert_eq!(edited(), "r0-03-alpha")', content)

            bench.apply_edit(tree, "fn current() {}", "c1-03-bravo", fail_conflict=True)
            content2 = (tree / "src/lib.rs").read_text(encoding="utf-8")
            actual, expected = bench.conflict_tokens("c1-03-bravo")
            self.assertIn(f'"{actual}"', content2)
            self.assertIn(f'"{expected}"', content2)


class RunBatchSyntheticTests(unittest.TestCase):
    def test_run_batch_concurrent_mixed_pass_fail_fairness_and_rss(self):
        with tempfile.TemporaryDirectory() as td:
            trees = [Path(td) / name for name in ("alpha", "bravo", "charlie")]
            for t in trees:
                t.mkdir()

            delays = {"alpha": 0.03, "bravo": 0.06, "charlie": 0.12}
            toks_bravo = bench.conflict_tokens("c1-03-bravo")
            # Each worker thread has its own clock, so a busy machine cannot
            # reorder the agents. The real sleep lets the sampler run.
            clock = threading.local()
            fake_time = mock.Mock(wraps=time)
            fake_time.monotonic.side_effect = lambda: getattr(clock, "now", 0.0)

            def fake_run_cmd(cwd, args, env, *, allow_failure=False):
                time.sleep(delays[cwd.name])
                clock.now = delays[cwd.name]
                if cwd.name == "bravo":
                    assert allow_failure
                    msg = f'test changed ... FAILED\nleft: "{toks_bravo[0]}"\nright: "{toks_bravo[1]}"\n'
                    return _anneal_fail_json(msg, hits=44, misses=1), "", 1
                return _anneal_pass_json(hits=44, misses=1), "", 0

            fake_rows = [(os.getpid() + 1000, os.getpid(), 20480)]
            with (
                mock.patch.object(bench, "time", fake_time),
                mock.patch.object(bench, "run_cmd", side_effect=fake_run_cmd),
                mock.patch.object(bench, "process_rows", return_value=fake_rows),
            ):
                metrics = bench.run_batch(
                    "anneal",
                    trees,
                    ["anneal", "test"],
                    lambda _t: {},
                    sample=True,
                    rss_interval_ms=20,
                    expected_outcomes={"alpha": "pass", "bravo": "fail", "charlie": "pass"},
                    revisions={"alpha": "c1-03-alpha", "bravo": "c1-03-bravo", "charlie": "c1-03-charlie"},
                    expected_tokens_by_agent={"bravo": toks_bravo},
                    forbidden_tokens_by_agent={"bravo": bench.conflict_tokens("c1-03-alpha")},
                )

            self.assertEqual(metrics["sampled_peak_rss_mib"], 20.0)
            self.assertTrue(metrics["rss_estimate"]["is_estimate"])
            self.assertGreaterEqual(metrics["rss_estimate"]["samples"], 1)
            self.assertEqual(metrics["rss_estimate"]["peak_descendant_procs"], 1)
            self.assertEqual(metrics["rustc_hits"], 132)
            self.assertEqual(metrics["rustc_misses"], 3)
            self.assertAlmostEqual(metrics["cache_telemetry"]["rustc_hit_rate"], 132 / 135, places=4)
            self.assertEqual(metrics["fairness"]["fastest_agent"], "alpha")
            self.assertEqual(metrics["fairness"]["straggler_agent"], "charlie")
            self.assertEqual(metrics["fairness"]["max_min_ratio"], 4.0)
            ranks = {j["agent"]: j["finish_rank"] for j in metrics["jobs"]}
            self.assertEqual(ranks, {"alpha": 1, "bravo": 2, "charlie": 3})
            outcomes = {j["agent"]: j["observed_outcome"] for j in metrics["jobs"]}
            self.assertEqual(outcomes, {"alpha": "pass", "bravo": "fail", "charlie": "pass"})


class CliCompatibilityTests(unittest.TestCase):
    def test_parse_tools(self):
        self.assertEqual(bench.parse_tools("cargo,anneal"), ["cargo", "anneal"])
        self.assertEqual(bench.parse_tools("anneal"), ["anneal"])
        for bad in ("", "cargo,cargo", "unknown"):
            with self.assertRaises(argparse.ArgumentTypeError):
                bench.parse_tools(bad)

    def test_cli_validation_preserves_existing_errors(self):
        def run_cli(*args):
            return subprocess.run(
                [sys.executable, str(SCRIPT), *args],
                text=True,
                capture_output=True,
                check=False,
            )

        r1 = run_cli("/nonexistent/anneal", "--rounds", "0")
        self.assertEqual(r1.returncode, 2)
        self.assertIn("--rounds must be >= 1", r1.stderr)

        r2 = run_cli("/nonexistent/anneal", "--require-vendor-hits")
        self.assertEqual(r2.returncode, 2)
        self.assertIn("--require-vendor-hits requires --declared", r2.stderr)

        r3 = run_cli("/nonexistent/anneal", "--tools", "cargo", "--require-private-reuse")
        self.assertEqual(r3.returncode, 2)
        self.assertIn("--require-private-reuse requires the anneal tool", r3.stderr)

        r4 = run_cli("/nonexistent/anneal", "--rss-interval-ms", "5")
        self.assertEqual(r4.returncode, 2)
        self.assertIn("--rss-interval-ms must be >= 10", r4.stderr)

        r5 = run_cli("/nonexistent/anneal", "--tools", "anneal")
        self.assertEqual(r5.returncode, 2)
        self.assertIn("anneal binary not found", r5.stderr)

        # Backwards-compatible flag set parses cleanly.
        parser = bench.build_parser()
        parsed = parser.parse_args(
            [
                "/tmp/anneal",
                "--agents",
                "10",
                "--rounds",
                "3",
                "--machine-jobs",
                "3",
                "--machine-jobs",
                "6",
                "--tools",
                "cargo,anneal",
                "--declared",
                "--require-vendor-hits",
                "--sample-rss",
            ]
        )
        self.assertEqual(parsed.agents, 10)
        self.assertEqual(parsed.rounds, 3)
        self.assertEqual(parsed.machine_jobs, [3, 6])
        self.assertTrue(parsed.declared)
        self.assertTrue(parsed.sample_rss)
        self.assertFalse(parsed.offline)
        self.assertFalse(parsed.verify_conflicts)
        self.assertIsNone(parsed.output)

        parsed_new = parser.parse_args(
            [
                "/tmp/anneal",
                "--agents",
                "6",
                "--offline",
                "--verify-conflicts",
                "--keep-prime-records",
                "--rss-interval-ms",
                "50",
                "--output",
                "/tmp/out.jsonl",
            ]
        )
        self.assertTrue(parsed_new.offline)
        self.assertTrue(parsed_new.verify_conflicts)
        self.assertTrue(parsed_new.keep_prime_records)
        self.assertEqual(parsed_new.rss_interval_ms, 50)
        self.assertEqual(parsed_new.output, Path("/tmp/out.jsonl"))


class SavedConcurrentEditsJsonlTests(unittest.TestCase):
    def test_saved_warm_edits_executed_and_flipped_each_test(self):
        self.check_edits("warm-edits.jsonl", batches=70, agents=65)

    def test_workspace_compiler_reuse_preserves_uncached_verdicts(self):
        self.check_edits("workspace-cache.jsonl", batches=21, agents=30)

    def check_edits(self, filename, *, batches, agents):
        path = ROOT / "docs" / "benchmarks" / filename
        rows = [json.loads(line) for line in path.read_text().splitlines()]
        self.assertEqual(len(rows), batches)
        flips = {}
        for row in rows:
            self.assertEqual(len(row["jobs"]), row["agents"])
            for job in row["jobs"]:
                self.assertTrue(job["result_verified"])
                if row["phase"] == "conflict_verify":
                    key = row["variant"], row["tool"], row["agents"], job["agent"]
                    flips.setdefault(key, []).append(job["observed_outcome"])
                    if job["observed_outcome"] == "fail":
                        self.assertEqual(len(job["verified_tokens"]), 2)
                if row["tool"] == "anneal":
                    self.assertEqual(job["executed"], 1)
                    if row["variant"] in ("registry", "baseline", "final"):
                        self.assertEqual(job["cargo_test"]["state"], "dependencies")
                        hits = int(row["variant"] == "final")
                        self.assertEqual(job.get("workspace_test_hits", 0), hits)
                        self.assertEqual(row["rustc_hits"], hits * row["agents"])
                        self.assertEqual(row["rustc_misses"], 0)
                    else:
                        self.assertGreater(job["vendor_test_hits"], 0)
        self.assertEqual(len(flips), agents)
        for outcomes in flips.values():
            self.assertEqual(sorted(outcomes), ["fail", "pass"])

    def test_saved_concurrent_edits_jsonl_schema_and_invariants(self):
        jsonl_path = ROOT / "docs" / "benchmarks" / "concurrent-edits.jsonl"
        self.assertTrue(jsonl_path.is_file(), f"missing {jsonl_path}")
        records = [
            json.loads(line)
            for line in jsonl_path.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        self.assertEqual(len(records), 90)
        agents_seen = {r["agents"] for r in records}
        self.assertEqual(agents_seen, {3, 6, 10})
        phases = {r["phase"] for r in records}
        self.assertEqual(phases, {"prime", "edit", "conflict_verify"})

        edit_rows = [r for r in records if r["phase"] == "edit"]
        self.assertEqual(len(edit_rows), 60)
        for r in edit_rows:
            self.assertEqual(r["schema_version"], 2)
            self.assertTrue(r["rss_estimate"]["is_estimate"])
            self.assertIn("jain_index", r["fairness"])
            self.assertGreater(r["fairness"]["jain_index"], 0.0)
            self.assertLessEqual(r["fairness"]["jain_index"], 1.0)
            self.assertIn("disk_footprint", r)
            self.assertIn("cache_telemetry", r)
            self.assertEqual(len(r["jobs"]), r["agents"])
            if r["tool"] == "anneal":
                self.assertGreater(r["rustc_hits"], 0)
                self.assertGreater(r["cache_telemetry"]["rustc_vendor_test_hits"], 0)

        conflict_rows = [r for r in records if r["phase"] == "conflict_verify"]
        self.assertEqual(len(conflict_rows), 24)
        for r in conflict_rows:
            cv = r["conflict_verification"]
            self.assertTrue(cv["all_verified"])
            self.assertFalse(cv["cross_contamination_detected"])
            self.assertEqual(
                len(cv["passed_agents"]) + len(cv["failed_agents"]), r["agents"]
            )


if __name__ == "__main__":
    unittest.main()
