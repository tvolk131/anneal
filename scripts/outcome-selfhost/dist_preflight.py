#!/usr/bin/env python3
"""Offline release, distribution, and benchmark preflight checks for Anneal.

Runs inside a sealed Anneal `command_test` without network access or prebuilt
release binaries. Exercises:
  1. POSIX `sh -n` syntax validation for distribution and setup shell scripts.
  2. Workspace release version inference from root `Cargo.toml`.
  3. Portable agent skill payload completeness (`skills/anneal/`).
  4. Deterministic double packaging and byte-equality verification using
     `scripts/dist/package.py` against synthetic stub binaries + real repo
     skill payload + real workspace version.
  5. Dynamic-library portability classification (macOS `otool` and Linux
     `readelf`/`ldd`) via `scripts/dist/portability.py`.
  6. Benchmark preflight module contracts and path sanitization across
     `bench-assurance`, `bench-determinism`, and `bench-integrity`.
"""

from __future__ import annotations

import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path
from types import ModuleType

REPO_ROOT = Path.cwd().resolve()
DIST_DIR = REPO_ROOT / "scripts" / "dist"
SHELL = "/bin/sh" if Path("/bin/sh").exists() else (shutil.which("sh") or "/bin/sh")


def _load_module(name: str, path: Path) -> ModuleType:
    if not path.is_file():
        raise FileNotFoundError(f"missing expected module: {path}")
    parent = str(path.parent)
    added = False
    if parent not in sys.path:
        sys.path.insert(0, parent)
        added = True
    try:
        spec = importlib.util.spec_from_file_location(name, path)
        if spec is None or spec.loader is None:
            raise RuntimeError(f"unable to load spec for {path}")
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        return mod
    finally:
        if added and parent in sys.path:
            sys.path.remove(parent)


def check_shell_syntax(script_path: Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["sh", "-n", str(script_path)],
        capture_output=True,
        text=True,
        check=False,
    )


def make_stub_binaries(bin_dir: Path, version: str) -> tuple[Path, Path]:
    bin_dir.mkdir(parents=True, exist_ok=True)
    anneal = bin_dir / "anneal"
    wrapper = bin_dir / "anneal-rustc-wrapper"
    anneal.write_text(f"#!{SHELL}\necho 'anneal {version}'\n", encoding="utf-8")
    wrapper.write_text(f"#!{SHELL}\necho 'wrapper {version}'\n", encoding="utf-8")
    anneal.chmod(0o755)
    wrapper.chmod(0o755)
    return anneal, wrapper


class DistAndPreflightTests(unittest.TestCase):
    def test_dist_shell_scripts_posix_syntax(self) -> None:
        scripts = [
            REPO_ROOT / "scripts" / "dist" / "install.sh",
            REPO_ROOT / "scripts" / "dist" / "verify-local.sh",
            REPO_ROOT / ".github" / "actions" / "setup-anneal" / "setup.sh",
        ]
        for script in scripts:
            self.assertTrue(script.is_file(), f"missing script {script}")
            proc = check_shell_syntax(script)
            self.assertEqual(
                proc.returncode,
                0,
                f"sh -n failed for {script}:\n{proc.stderr}",
            )

    def test_cargo_workspace_version_is_valid_release_version(self) -> None:
        pkg = _load_module("selfhost_dist_package", DIST_DIR / "package.py")
        version = pkg.infer_version_from_cargo(REPO_ROOT)
        self.assertTrue(version, "inferred Cargo version must be non-empty")
        self.assertEqual(pkg.validate_version(version), version)

    def test_portable_skill_payload_complete_and_clean(self) -> None:
        pkg = _load_module("selfhost_dist_package_skill", DIST_DIR / "package.py")
        skill_dir = REPO_ROOT / "skills" / "anneal"
        collected = pkg.collect_skill_files(skill_dir)
        rel_names = {rel for rel, _ in collected}
        for required in pkg.REQUIRED_SKILL_FILES:
            self.assertIn(required, rel_names, f"missing required skill file {required}")
        for rel, path in collected:
            self.assertGreater(path.stat().st_size, 0, f"empty skill file {rel}")

    def test_deterministic_double_packaging_byte_equality(self) -> None:
        pkg = _load_module("selfhost_dist_package_det", DIST_DIR / "package.py")
        version = pkg.infer_version_from_cargo(REPO_ROOT)
        skill_dir = REPO_ROOT / "skills" / "anneal"
        with tempfile.TemporaryDirectory(prefix="anneal-dist-preflight-") as td:
            root = Path(td)
            bin_dir = root / "bins"
            make_stub_binaries(bin_dir, version)
            out_a = root / "dist-a"
            out_b = root / "dist-b"
            for out_dir in (out_a, out_b):
                rc = pkg.main(
                    [
                        "--bin-dir",
                        str(bin_dir),
                        "--skill-dir",
                        str(skill_dir),
                        "--version",
                        version,
                        "--platform",
                        "linux-x86_64",
                        "--source-date-epoch",
                        "0",
                        "--portability-check",
                        "off",
                        "--out-dir",
                        str(out_dir),
                    ]
                )
                self.assertEqual(rc, 0)
            arc_name = f"anneal-{version}-linux-x86_64.tar.gz"
            for fname in (arc_name, f"{arc_name}.sha256", "SHA256SUMS"):
                bytes_a = (out_a / fname).read_bytes()
                bytes_b = (out_b / fname).read_bytes()
                self.assertEqual(bytes_a, bytes_b, f"non-deterministic dist output: {fname}")

            with tarfile.open(out_a / arc_name, "r:gz") as tf:
                names = set(tf.getnames())
                prefix = f"anneal-{version}-linux-x86_64"
                self.assertIn(f"{prefix}/bin/anneal", names)
                self.assertIn(f"{prefix}/bin/anneal-rustc-wrapper", names)
                self.assertIn(f"{prefix}/share/anneal/skills/anneal/SKILL.md", names)
                self.assertIn(f"{prefix}/share/anneal/skills/anneal/agents/openai.yaml", names)
                self.assertIn(f"{prefix}/manifest.json", names)
                self.assertIn(f"{prefix}/MANIFEST.sha256", names)
                manifest = json.loads(
                    tf.extractfile(f"{prefix}/manifest.json").read().decode("utf-8")
                )
                self.assertEqual(manifest["version"], version)
                self.assertEqual(manifest["platform"], "linux-x86_64")

    def test_portability_auditor_rejects_nix_and_homebrew_links(self) -> None:
        port = _load_module("selfhost_dist_portability", DIST_DIR / "portability.py")
        self.assertIn(port.detect_host_platform(), port.CANONICAL_PLATFORMS)
        mac_bad = port.classify_macos_deps(
            [
                "/usr/lib/libSystem.B.dylib",
                "/nix/store/aaaa-libiconv/lib/libiconv.2.dylib",
                "/opt/homebrew/opt/zstd/lib/libzstd.1.dylib",
            ]
        )
        self.assertEqual(len(mac_bad), 2)
        linux_bad = port.classify_linux_deps(
            ["libc.so.6", "libssl.so.3"],
            rpaths=["/nix/store/bbbb-glibc/lib"],
            interpreter="/nix/store/bbbb-glibc/lib/ld-linux-x86-64.so.2",
        )
        self.assertEqual(len(linux_bad), 3)

    def test_benchmark_preflight_modules_sanitization_and_contracts(self) -> None:
        preflights = [
            ("selfhost_pf_assurance", REPO_ROOT / "scripts" / "bench-assurance" / "preflight.py"),
            ("selfhost_pf_determinism", REPO_ROOT / "scripts" / "bench-determinism" / "preflight.py"),
            ("selfhost_pf_integrity", REPO_ROOT / "scripts" / "bench-integrity" / "preflight.py"),
        ]
        orig_home = os.environ.get("HOME")
        os.environ["HOME"] = "/synthetic-selfhost-home"
        try:
            home = str(Path.home())
            for mod_name, mod_path in preflights:
                mod = _load_module(mod_name, mod_path)
                raw_repo = f"failed at {REPO_ROOT}/some/file.py"
                sanitized_repo = mod.sanitize_text(raw_repo, REPO_ROOT)
                self.assertNotIn(str(REPO_ROOT), sanitized_repo, mod_name)
                self.assertIn("<repo>/some/file.py", sanitized_repo, mod_name)
                raw_home = f"cache in {home}/.cache/test"
                sanitized_home = mod.sanitize_text(raw_home, REPO_ROOT)
                self.assertNotIn(home, sanitized_home, mod_name)
                self.assertIn("<home>/.cache/test", sanitized_home, mod_name)
                env = mod.clean_anneal_env(tmpdir=Path("/tmp/fake"))
                self.assertEqual(env.get("GIT_CONFIG_GLOBAL"), os.devnull, mod_name)
                self.assertEqual(env.get("GIT_CONFIG_NOSYSTEM"), "1", mod_name)
        finally:
            if orig_home is None:
                os.environ.pop("HOME", None)
            else:
                os.environ["HOME"] = orig_home


if __name__ == "__main__":
    unittest.main(verbosity=2)
