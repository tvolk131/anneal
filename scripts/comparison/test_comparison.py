#!/usr/bin/env python3
"""Unit tests for the comparative benchmark harness."""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from bench_comparison import summarize_ms  # noqa: E402
from fetch_tools import (  # noqa: E402
    NX_TARBALL_INTEGRITY,
    NX_VERSION,
    PINNED_DARWIN_ARM64,
    sha256_file,
)
from fixtures import (  # noqa: E402
    SVC_COUNT,
    TOOLS,
    create_api_client_workspace,
    create_rust_fanout_workspace,
    detect_host_toolchain,
)


class ComparisonTests(unittest.TestCase):
    def test_pinned_tool_specs_and_nx_lockfile_match(self) -> None:
        self.assertEqual(set(PINNED_DARWIN_ARM64.keys()), {"bazel", "buck2"})
        for spec in PINNED_DARWIN_ARM64.values():
            self.assertEqual(len(spec.archive_sha256), 64)
            self.assertTrue(spec.url.startswith("https://github.com/"))

        lock_path = SCRIPT_DIR / "nx-package-lock.json"
        self.assertTrue(lock_path.exists())
        lock = json.loads(lock_path.read_text(encoding="utf-8"))
        nx_entry = lock["packages"]["node_modules/nx"]
        self.assertEqual(nx_entry["version"], NX_VERSION)
        self.assertEqual(nx_entry["integrity"], NX_TARBALL_INTEGRITY)

    def test_sha256_file(self) -> None:
        import hashlib

        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "hello.txt"
            payload = b"anneal\n"
            p.write_bytes(payload)
            self.assertEqual(sha256_file(p), hashlib.sha256(payload).hexdigest())

    def test_summarize_ms(self) -> None:
        s = summarize_ms([100.0, 10.0, 50.0, 20.0, 30.0])
        self.assertEqual(s["rounds"], 5)
        self.assertEqual(s["median_ms"], 30.0)
        self.assertEqual(s["min_ms"], 10.0)
        self.assertEqual(s["max_ms"], 100.0)

    def test_api_client_fixtures_for_all_tools(self) -> None:
        tc = detect_host_toolchain()
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            metrics_by_tool = {}
            for tool in TOOLS:
                ws = base / tool
                metrics = create_api_client_workspace(ws, tool, tc)
                metrics_by_tool[tool] = metrics
                self.assertTrue((ws / "api/schema.py").exists())
                self.assertTrue((ws / "codegen/generate.mjs").exists())
                self.assertTrue((ws / "web/item.test.mjs").exists())
                self.assertGreater(metrics.config_file_count, 0)
                self.assertGreater(metrics.config_nonblank_lines, 0)
                for rel in metrics.config_files:
                    self.assertTrue((ws / rel).exists(), f"{tool} missing {rel}")
            self.assertTrue(metrics_by_tool["anneal"].native_manifests_authoritative)
            self.assertFalse(metrics_by_tool["bazel"].native_manifests_authoritative)
            self.assertFalse(metrics_by_tool["buck2"].native_manifests_authoritative)

    def test_rust_fanout_fixtures_for_all_tools(self) -> None:
        tc = detect_host_toolchain()
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            metrics_by_tool = {}
            for tool in TOOLS:
                ws = base / tool
                metrics = create_rust_fanout_workspace(ws, tool, tc)
                metrics_by_tool[tool] = metrics
                self.assertTrue((ws / "Cargo.toml").exists())
                self.assertTrue((ws / "Cargo.lock").exists())
                self.assertTrue((ws / "crates/core/src/lib.rs").exists())
                self.assertTrue((ws / f"crates/svc_{SVC_COUNT:02d}/src/lib.rs").exists())
                self.assertTrue((ws / "crates/app/src/lib.rs").exists())
                for rel in metrics.config_files:
                    self.assertTrue((ws / rel).exists(), f"{tool} missing {rel}")
            # Anneal wraps Cargo.toml in 1 BUILD file, whereas Bazel/Buck2 mirror all 12 crates
            self.assertLess(
                metrics_by_tool["anneal"].config_nonblank_lines,
                metrics_by_tool["bazel"].config_nonblank_lines,
            )
            self.assertLess(
                metrics_by_tool["anneal"].config_nonblank_lines,
                metrics_by_tool["buck2"].config_nonblank_lines,
            )


if __name__ == "__main__":
    unittest.main()
