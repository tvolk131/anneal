"""Python contract tests for the compiled Rust -> PyO3/maturin extension.

Proves:
1. Real compiled native extension import (`pyo3_mixed.pyo3_mixed`), exact loaded
   file path inside the Anneal sandbox, exact SHA-256 byte match against the
   staged Cargo cdylib receipt, and Mach-O/ELF binary header validation.
2. Stale installed copy isolation: `.venv` contains no installed `pyo3_mixed`
   package, `Path.cwd()` precedes all `site-packages` entries on `sys.path`,
   only the single freshly staged `pyo3_mixed.so` exists in `pyo3_mixed/`, and
   any caller-supplied forbidden stale digest is never loaded.
3. Upstream test suite parity (`upstream_tests/test_pyo3_mixed.py::test_get_42`).
4. Rust -> Python contract surface (`get_21`, `get_42`, argument validation,
   Python callback through `double`, packaged assets, and `print_cli_args`).
"""

from __future__ import annotations

import hashlib
import importlib.util
import json
import os
import subprocess
import sys
import unittest
from pathlib import Path

import pyo3_mixed
import pyo3_mixed.pyo3_mixed as native_ext
from pyo3_mixed.python_module.double import double


class TestPyO3MixedContract(unittest.TestCase):
    def test_loaded_extension_path_and_bytes(self) -> None:
        receipt = json.loads(Path("extension_receipt.json").read_text(encoding="utf-8"))
        loaded_path = Path(native_ext.__file__).resolve()
        expected_path = (Path.cwd() / receipt["extension_relpath"]).resolve()
        pkg_init_path = Path(pyo3_mixed.__file__).resolve()
        expected_init_path = (Path.cwd() / "pyo3_mixed" / "__init__.py").resolve()

        self.assertEqual(loaded_path, expected_path)
        self.assertEqual(pkg_init_path, expected_init_path)
        self.assertNotIn("site-packages", loaded_path.parts)
        self.assertNotIn(".venv", loaded_path.parts)

        raw = loaded_path.read_bytes()
        actual_sha256 = hashlib.sha256(raw).hexdigest()
        self.assertEqual(actual_sha256, receipt["sha256"])
        self.assertEqual(len(raw), receipt["size_bytes"])
        self.assertIn(receipt["binary_format"], ("macho-64", "elf"))
        if receipt["binary_format"] == "macho-64":
            self.assertIn(raw[:4], (b"\xcf\xfa\xed\xfe", b"\xfe\xed\xfa\xcf"))
        else:
            self.assertEqual(raw[:4], b"\x7fELF")

        forbidden_sha = os.environ.get("ANNEAL_FORBIDDEN_STALE_SHA256", "").strip()
        if forbidden_sha:
            self.assertNotEqual(actual_sha256, forbidden_sha)

    def test_stale_installed_copy_isolation(self) -> None:
        cwd = Path.cwd().resolve()
        pkg_dir = cwd / "pyo3_mixed"
        native_candidates = sorted(
            p.name
            for p in pkg_dir.iterdir()
            if p.is_file() and (p.suffix in (".so", ".dylib") or ".so" in p.name)
        )
        self.assertEqual(native_candidates, ["pyo3_mixed.so"])

        resolved_sys_path = [Path(p).resolve() for p in sys.path if p]
        self.assertIn(cwd, resolved_sys_path)
        site_indices = [
            idx
            for idx, entry in enumerate(resolved_sys_path)
            if "site-packages" in entry.parts
        ]
        if site_indices:
            self.assertLess(resolved_sys_path.index(cwd), min(site_indices))

        venv_dir = cwd / ".venv"
        if venv_dir.is_dir():
            installed_copies = list(venv_dir.rglob("pyo3_mixed*.so")) + list(
                venv_dir.rglob("pyo3_mixed*.dylib")
            )
            self.assertEqual(installed_copies, [])

    def test_upstream_pyo3_mixed_suite(self) -> None:
        upstream_test_file = Path("upstream_tests/test_pyo3_mixed.py").resolve()
        self.assertTrue(upstream_test_file.is_file(), f"missing {upstream_test_file}")
        spec = importlib.util.spec_from_file_location(
            "upstream_test_pyo3_mixed", upstream_test_file
        )
        self.assertIsNotNone(spec)
        assert spec is not None and spec.loader is not None
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        mod.test_get_42()

    def test_rust_python_contract_surface(self) -> None:
        val_21 = pyo3_mixed.get_21()
        val_42 = pyo3_mixed.get_42()
        self.assertIs(type(val_21), int)
        self.assertIs(type(val_42), int)
        self.assertEqual(val_21, 21)
        self.assertEqual(val_42, 42)
        with self.assertRaises(TypeError):
            pyo3_mixed.get_21(1)  # type: ignore[call-arg]

    def test_rust_ffi_callback_gil_and_assets(self) -> None:
        self.assertEqual(double(pyo3_mixed.get_21), 42)
        asset_text = (Path("pyo3_mixed/assets/asset.txt")).read_text(encoding="utf-8")
        self.assertIn("deduplicated", asset_text)

        # Verify `print_cli_args(py: Python)` crosses into Rust and reads `sys.argv`.
        probe_code = (
            "import pyo3_mixed; pyo3_mixed.print_cli_args()"
        )
        proc = subprocess.run(
            [sys.executable, "-c", probe_code, "alpha", "beta"],
            capture_output=True,
            text=True,
            check=True,
        )
        lines = [line.strip() for line in proc.stdout.splitlines() if line.strip()]
        self.assertEqual(len(lines), 2, proc.stdout)
        rust_args = json.loads(lines[0])
        py_args = json.loads(lines[1])
        self.assertEqual(rust_args[-2:], ["alpha", "beta"])
        self.assertEqual(py_args[-2:], ["alpha", "beta"])


if __name__ == "__main__":
    unittest.main()
