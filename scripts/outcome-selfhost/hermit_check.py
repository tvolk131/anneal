#!/usr/bin/env python3
"""Offline validation for `scripts/hermit/` shell scripts, pins, and Python helpers."""

from __future__ import annotations

import py_compile
import re
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path.cwd().resolve()
HERMIT_DIR = REPO_ROOT / "scripts" / "hermit"
EXPECTED_SCRIPTS = (
    "compare.sh",
    "install-nix.sh",
    "print-env.sh",
    "rdrand.sh",
    "replay-generator.sh",
    "smoke.sh",
)
HEX40_RE = re.compile(r"^[0-9a-f]{40}$")
HEX64_RE = re.compile(r"^[0-9a-f]{64}$")


def parse_pin_env(path: Path) -> dict[str, str]:
    values: dict[str, str] = {}
    for lineno, raw in enumerate(path.read_text(encoding="utf-8").splitlines(), start=1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        if "=" not in line:
            raise ValueError(f"{path}:{lineno}: expected KEY=\"VALUE\", got {raw!r}")
        key, val = line.split("=", 1)
        key = key.strip()
        val = val.strip()
        if len(val) >= 2 and val[0] == val[-1] and val[0] in ('"', "'"):
            val = val[1:-1]
        values[key] = val
    return values


class HermitOfflineChecks(unittest.TestCase):
    def test_hermit_shell_scripts_syntax(self) -> None:
        for name in EXPECTED_SCRIPTS:
            script = HERMIT_DIR / name
            self.assertTrue(script.is_file(), f"missing hermit script {script}")
            proc = subprocess.run(
                ["sh", "-n", str(script)],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(
                proc.returncode,
                0,
                f"sh -n failed for {script}:\n{proc.stderr}",
            )

    def test_hermit_pin_env_has_valid_hashes(self) -> None:
        pin_path = HERMIT_DIR / "pin.env"
        self.assertTrue(pin_path.is_file(), f"missing {pin_path}")
        pins = parse_pin_env(pin_path)
        self.assertEqual(pins.get("HERMIT_CRATE"), "hermit-run")
        self.assertTrue(pins.get("HERMIT_VERSION"))
        self.assertTrue(
            HEX64_RE.match(pins.get("HERMIT_CRATE_SHA256", "")),
            f"invalid HERMIT_CRATE_SHA256: {pins.get('HERMIT_CRATE_SHA256')!r}",
        )
        for key in ("HERMIT_UPSTREAM_COMMIT", "HERMIT_REVERIE_COMMIT"):
            self.assertTrue(
                HEX40_RE.match(pins.get(key, "")),
                f"invalid 40-hex {key}: {pins.get(key)!r}",
            )

    def test_hermit_prepare_source_compiles_cleanly(self) -> None:
        src = HERMIT_DIR / "prepare-source.py"
        self.assertTrue(src.is_file(), f"missing {src}")
        with tempfile.TemporaryDirectory(prefix="anneal-hermit-pyc-") as td:
            out_pyc = Path(td) / "prepare-source.pyc"
            py_compile.compile(str(src), cfile=str(out_pyc), doraise=True)
            self.assertTrue(out_pyc.is_file())


if __name__ == "__main__":
    unittest.main(verbosity=2)
