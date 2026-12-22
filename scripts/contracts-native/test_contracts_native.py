"""Offline unit tests for examples/contracts-native and scripts/contracts-native.

Requires no network access, no Anneal builds, no external writes, and no global installs.
"""

from __future__ import annotations

import getpass
import hashlib
import importlib.util
import json
import socket
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent.parent
EXAMPLE_DIR = REPO_ROOT / "examples" / "contracts-native"

if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from common import (  # noqa: E402
    INCOMPATIBLE_LIB_RS,
    INTERNAL_EDIT_LIB_RS,
    STALE_POISON_LIB_RS,
    UPSTREAM_PIN,
    build_sanitizer_replacements,
    parse_anneal_test_output,
    render_report_md,
    sanitize_obj,
    sanitize_text,
)


def load_stage_extension_module():
    path = EXAMPLE_DIR / "stage_extension.py"
    spec = importlib.util.spec_from_file_location("contracts_native_stage_extension", path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class TestContractsNativeOffline(unittest.TestCase):
    def test_example_workspace_pins_and_layout(self) -> None:
        required_files = [
            "anneal.toml",
            "BUILD.anneal",
            "cargo_ext.toml",
            "stage_extension.py",
            "README.md",
            "py/BUILD.anneal",
            "py/pyproject.toml",
            "py/uv.lock",
            "py/test_contract.py",
        ]
        for rel in required_files:
            self.assertTrue((EXAMPLE_DIR / rel).is_file(), f"missing {rel}")

        build_text = (EXAMPLE_DIR / "BUILD.anneal").read_text(encoding="utf-8")
        self.assertIn(f'repo = "{UPSTREAM_PIN["repo"]}"', build_text)
        self.assertIn(f'rev = "{UPSTREAM_PIN["rev"]}"', build_text)
        self.assertIn(f'sha256 = "{UPSTREAM_PIN["archive_sha256"]}"', build_text)
        self.assertIn(f'subdir = "{UPSTREAM_PIN["subdir"]}"', build_text)
        self.assertEqual(len(UPSTREAM_PIN["rev"]), 40)
        self.assertEqual(len(UPSTREAM_PIN["archive_sha256"]), 64)

        stage_mod = load_stage_extension_module()
        self.assertEqual(stage_mod.UPSTREAM_METADATA["rev"], UPSTREAM_PIN["rev"])
        self.assertEqual(
            stage_mod.UPSTREAM_METADATA["archive_sha256"], UPSTREAM_PIN["archive_sha256"]
        )

        cargo_cfg = (EXAMPLE_DIR / "cargo_ext.toml").read_text(encoding="utf-8")
        self.assertIn("dynamic_lookup", cargo_cfg)
        self.assertIn("@rpath/pyo3_mixed.so", cargo_cfg)

    def test_stage_extension_macho_and_elf_and_rejects_garbage(self) -> None:
        stage_mod = load_stage_extension_module()
        for magic, expected_fmt in ((b"\xcf\xfa\xed\xfe", "macho-64"), (b"\x7fELF", "elf")):
            with tempfile.TemporaryDirectory() as td:
                root = Path(td)
                upstream = root / "upstream"
                (upstream / "pyo3_mixed" / "python_module").mkdir(parents=True)
                (upstream / "pyo3_mixed" / "__init__.py").write_text("# init\n", encoding="utf-8")
                (upstream / "pyo3_mixed" / "python_module" / "double.py").write_text(
                    "def double(f): return 2 * f()\n", encoding="utf-8"
                )
                (upstream / "tests").mkdir()
                (upstream / "tests" / "test_pyo3_mixed.py").write_text(
                    "def test_get_42(): assert True\n", encoding="utf-8"
                )

                payload = magic + b"\x00\x01\x02\x03native-ext-bytes"
                built_lib = root / "libpyo3_mixed.dylib"
                built_lib.write_bytes(payload)

                out_pkg = root / "out_pkg"
                out_tests = root / "out_tests"
                out_receipt = root / "extension_receipt.json"
                receipt = stage_mod.stage_extension(
                    upstream, built_lib, out_pkg, out_tests, out_receipt
                )
                self.assertEqual(receipt["binary_format"], expected_fmt)
                self.assertEqual(receipt["sha256"], hashlib.sha256(payload).hexdigest())
                self.assertEqual(receipt["size_bytes"], len(payload))
                self.assertTrue((out_pkg / "pyo3_mixed.so").is_file())
                self.assertEqual((out_pkg / "pyo3_mixed.so").read_bytes(), payload)
                self.assertTrue((out_tests / "test_pyo3_mixed.py").is_file())
                disk_receipt = json.loads(out_receipt.read_text(encoding="utf-8"))
                self.assertEqual(disk_receipt, receipt)

        with self.assertRaises(ValueError):
            stage_mod.detect_binary_format(b"not-a-binary")

    def test_sanitizer_scrubs_paths_user_host_and_nix_hashes(self) -> None:
        fake_repo = Path("/Users/alice/work/anneal")
        fake_scratch = fake_repo / "target/contracts/native/run"
        fake_home = Path("/Users/alice")
        reps = build_sanitizer_replacements(
            fake_repo,
            scratch_root=fake_scratch,
            home_dir=fake_home,
            username="alice",
            hostname="alice-macbook.local",
        )
        raw = {
            "path": "/Users/alice/work/anneal/target/contracts/native/run/anneal-ws/.anneal/local/sandboxes/ea412af0f8331a01-57830-17/x",
            "repo": "/Users/alice/work/anneal/examples/contracts-native",
            "nix": "/nix/store/0123456789abcdefghijklmnopqrstuv-python3-3.13.13/bin/python3",
            "host": "alice-macbook.local",
        }
        cleaned = sanitize_obj(raw, reps)
        dumped = json.dumps(cleaned)
        self.assertNotIn("alice", dumped)
        self.assertNotIn("alice-macbook", dumped)
        self.assertNotIn("0123456789abcdefghijklmnopqrstuv", dumped)
        self.assertIn("<SCRATCH>", cleaned["path"])
        self.assertIn("sandboxes/<SANDBOX_ID>", cleaned["path"])
        self.assertIn("<REPO_ROOT>", cleaned["repo"])
        self.assertIn("/nix/store/<NIX_HASH>-python3-3.13.13", cleaned["nix"])

        # Short generic hostnames like `mac.local` must not mangle `macho-64`, `macOS`, or `proc-macro2`.
        mac_reps = build_sanitizer_replacements(
            fake_repo,
            home_dir=fake_home,
            username="alice",
            hostname="mac.local",
        )
        preserved = sanitize_text("macho-64 on macOS with proc-macro2", mac_reps)
        self.assertEqual(preserved, "macho-64 on macOS with proc-macro2")

    def test_rust_edit_fixtures_are_distinct(self) -> None:
        self.assertIn("compute_answer_half", INTERNAL_EDIT_LIB_RS)
        self.assertIn("fn get_21(scale: usize) -> usize", INCOMPATIBLE_LIB_RS)
        self.assertIn("999", STALE_POISON_LIB_RS)
        self.assertEqual(
            len({INTERNAL_EDIT_LIB_RS, INCOMPATIBLE_LIB_RS, STALE_POISON_LIB_RS}),
            3,
        )

    def test_parse_anneal_test_output(self) -> None:
        sample = """
  CACHED  cargo_workspace build //:pyo3_mixed_ext
  CACHED  genrule //:pyo3_mixed_package
  CACHED  python_workspace env //py:contract_test
rustc cache: 18 crate hit(s), 1 miss(es), 1 stored, 29 CoW clone(s)
  python_workspace test //py:contract_test — 5 cases reported, 0 failed, 0 skipped
tests: 1 passed, 0 failed (36/40 action(s) demanded, 34 cached, 4 pruned) in 0.91s
"""
        parsed = parse_anneal_test_output(sample)
        self.assertEqual(parsed["cases_reported"], 5)
        self.assertEqual(parsed["cases_failed"], 0)
        self.assertEqual(parsed["rustc_cache_hits"], 18)
        self.assertEqual(parsed["rustc_cache_misses"], 1)
        self.assertTrue(parsed["cargo_build_cached"])
        self.assertTrue(parsed["stage_cached"])
        self.assertTrue(parsed["py_env_cached"])
        self.assertEqual(parsed["actions_demanded"], 36)
        self.assertEqual(parsed["actions_cached"], 34)

    def test_runner_is_opt_in_without_flag(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            scratch = Path(td) / "should_not_exist"
            proc = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT_DIR / "run_study.py"),
                    "--scratch-dir",
                    str(scratch),
                ],
                capture_output=True,
                text=True,
                check=True,
            )
            payload = json.loads(proc.stdout)
            self.assertIn("dry-run", payload["mode"])
            self.assertFalse(scratch.exists())

    def test_report_renderer_smoke(self) -> None:
        fake = {
            "upstream": UPSTREAM_PIN,
            "environment": {
                "os": "Darwin 24.0",
                "arch": "arm64",
                "rustc_version": "rustc 1.95.0",
                "python_version": "Python 3.13.13",
                "uv_version": "uv 0.11.16",
                "maturin_version": "maturin 1.12.6",
                "anneal_binary": "<REPO_ROOT>/target/field/after/anneal",
            },
            "scratch": {"peak_mib": 140.5, "budget_mib": 1638.4, "cleaned_up": True},
            "anneal": {
                "cold": {
                    "wall_s": 11.5,
                    "exit_code": 0,
                    "summary": {"cases_reported": 5},
                    "receipt": {"sha256": "a" * 64, "size_bytes": 989072},
                    "otool_l": "@rpath/pyo3_mixed.so\n/usr/lib/libSystem.B.dylib\n",
                },
                "verify_full": {"wall_s": 1.2, "exit_code": 0},
                "stale_isolation": {
                    "wall_s": 0.9,
                    "exit_code": 0,
                    "summary": {"cases_reported": 5},
                    "receipt": {"sha256": "a" * 64},
                    "poison_sha256": "f" * 64,
                    "poison_direct_get_42": 1998,
                },
                "internal_edit": {
                    "wall_s": 2.4,
                    "exit_code": 0,
                    "receipt": {"sha256": "b" * 64},
                },
                "incompatible": {
                    "rust_build_exit_code": 0,
                    "test_exit_code": 1,
                    "error_excerpt": "TypeError: get_21() missing 1 required positional argument: 'scale'",
                },
                "recovery": {
                    "wall_s": 0.8,
                    "exit_code": 0,
                    "summary": {"cargo_build_cached": True, "stage_cached": True},
                    "receipt": {"sha256": "a" * 64},
                },
                "incremental_internal_edit": {
                    "wall_s": 1.9,
                    "exit_code": 0,
                    "summary": {"rustc_cache_hits": 18, "rustc_cache_misses": 1},
                    "receipt": {"sha256": "b" * 64},
                },
            },
            "native": {
                "cold": {
                    "wall_s": 10.2,
                    "exit_code": 0,
                    "loaded_sha256": "c" * 64,
                    "otool_l": "pyo3_mixed.cpython-313-darwin.so\n",
                },
                "internal_edit": {
                    "wall_s": 2.1,
                    "exit_code": 0,
                    "loaded_sha256": "d" * 64,
                },
                "stale_hazard": {
                    "exit_code": 0,
                    "loaded_sha256": "d" * 64,
                    "observed_get_42": 42,
                    "loaded_path": "<SCRATCH>/native/venv/lib/python3.13/site-packages/pyo3_mixed/pyo3_mixed.cpython-313-darwin.so",
                },
                "incompatible_after_rebuild": {"exit_code": 1},
                "recovery": {"wall_s": 2.0, "exit_code": 0},
            },
        }
        md = render_report_md(fake)
        self.assertIn("Concrete Limitations", md)
        self.assertIn("Stale Installed Copy Isolation Proof", md)
        self.assertIn("TypeError", md)

    def test_published_evidence_is_sanitized_if_present(self) -> None:
        user = getpass.getuser()
        home = str(Path.home())
        host = socket.gethostname()
        for rel in (
            "docs/benchmarks/contracts-native.json",
            "docs/benchmarks/contracts-native.md",
        ):
            p = REPO_ROOT / rel
            if not p.is_file():
                continue
            text = p.read_text(encoding="utf-8")
            self.assertNotIn(home, text, f"Home path leaked in {rel}")
            if len(user) >= 3:
                self.assertNotIn(user, text, f"Username leaked in {rel}")
            # Bubblewrap sets the public hostname to the product name, also
            # a required JSON key. It cannot identify the originating host.
            if len(host) >= 4 and host.lower() not in {"mac", "mac.local", "localhost", "anneal"}:
                self.assertNotIn(host, text, f"Hostname leaked in {rel}")
            self.assertNotIn("<HOST>ho-64", text, f"Mangled macho-64 in {rel}")
            self.assertNotIn("<HOST>OS", text, f"Mangled macOS in {rel}")


if __name__ == "__main__":
    unittest.main()
