#!/usr/bin/env python3
"""Reproducible before/after adoption benchmark on fresh conventional repos.

Exercises three self-contained offline fresh repositories (Rust library with
excluded sub-crates, modern TypeScript/pnpm app with `type-check` + `test:run`,
and polyglot Rust + Python/uv repo with license/tox metadata) plus read-only
discovery checks on cached upstream tarballs (`aho-corasick-1.1.3` and
`click-8.1.8`, when present under `target/fresh-adoption/`).

Usage (from Anneal repo root inside `nix develop`):
  nix develop --command python3 -B scripts/bench-adoption/run.py \
      --before target/wave/before/anneal \
      --after target/debug/anneal \
      --json-out docs/benchmarks/wave-adoption.json
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time

ROOT = Path(__file__).resolve().parents[2]
AHO_TARBALL = ROOT / "target/fresh-adoption/aho/aho-corasick-1.1.3.tar.gz"
AHO_SHA256 = "2399a9c361761c59d00cc6e361ec708546d77cbd7a9a5cc723a22cccecc2704b"
CLICK_TARBALL = ROOT / "target/fresh-adoption/click/click-8.1.8.tar.gz"
CLICK_SHA256 = "33b16b4899d3deda7be154c0be415d898511abf928c988972cd97c4d90444a18"


def write_file(root: Path, rel: str, content: str | bytes) -> None:
    path = root / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    if isinstance(content, bytes):
        path.write_bytes(content)
    else:
        path.write_text(content, encoding="utf-8")


def clean_env() -> dict[str, str]:
    env = {k: v for k, v in os.environ.items() if not k.startswith(("ANNEAL_", "GIT_"))}
    if "ANNEAL_TOOLCHAIN_MANIFEST" in os.environ:
        env["ANNEAL_TOOLCHAIN_MANIFEST"] = os.environ["ANNEAL_TOOLCHAIN_MANIFEST"]
    env["ANNEAL_STORE_DIR"] = "local"
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    return env


def init_git(repo: Path, env: dict[str, str]) -> None:
    def git(*args: str) -> None:
        subprocess.run(["git", *args], cwd=repo, env=env, check=True, capture_output=True)

    git("init", "-q", "-b", "main")
    git("add", "-A")
    git(
        "-c",
        "user.name=Bench",
        "-c",
        "user.email=bench@example.invalid",
        "commit",
        "-qm",
        "Initial fresh repo",
    )


def run_step(
    binary: Path, repo: Path, args: list[str], env: dict[str, str], timeout: int = 180
) -> dict:
    start = time.monotonic()
    proc = subprocess.run(
        [str(binary), "--workspace-root", str(repo), *args],
        cwd=repo,
        env=env,
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    elapsed_ms = round((time.monotonic() - start) * 1000, 1)
    return {
        "cmd": "anneal " + " ".join(args),
        "rc": proc.returncode,
        "wall_ms": elapsed_ms,
        "stdout": proc.stdout,
        "stderr": proc.stderr,
    }


def make_fresh_rust_lib(repo: Path, env: dict[str, str]) -> None:
    """Single-package Rust library modeled on BurntSushi/aho-corasick."""
    write_file(repo, ".gitignore", "target/\nbuild\n/Cargo.lock\n")
    write_file(
        repo,
        "Cargo.toml",
        """[package]
name = "fast-search"
version = "0.1.0"
edition = "2021"
exclude = ["/sub-cli", "/benchmarks", "/tests"]

[dependencies]
local-dep = { path = "local-dep" }
""",
    )
    write_file(
        repo,
        "src/lib.rs",
        """/// Compute answer via local dependency.
///
/// ```
/// assert_eq!(fast_search::compute(20), 42);
/// ```
pub fn compute(n: u32) -> u32 {
    local_dep::double_plus_two(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unit_ok() {
        assert_eq!(compute(10), 22);
    }
}
""",
    )
    write_file(
        repo,
        "tests/integration.rs",
        "#[test]\nfn integration_ok() { assert_eq!(fast_search::compute(5), 12); }\n",
    )
    write_file(
        repo,
        "local-dep/Cargo.toml",
        '[package]\nname = "local-dep"\nversion = "0.1.0"\nedition = "2021"\n',
    )
    write_file(
        repo,
        "local-dep/src/lib.rs",
        "pub fn double_plus_two(n: u32) -> u32 { n * 2 + 2 }\n",
    )
    write_file(
        repo,
        "sub-cli/Cargo.toml",
        '[package]\nname = "sub-cli"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\nfast-search = { path = ".." }\n',
    )
    write_file(repo, "sub-cli/src/main.rs", "fn main() {}\n")
    write_file(
        repo,
        "benchmarks/shared/Cargo.toml",
        '[package]\nname = "bench-shared"\nversion = "0.1.0"\nedition = "2021"\n',
    )
    write_file(repo, "benchmarks/shared/src/lib.rs", "pub fn noop() {}\n")
    # 2 MiB synthetic corpus inside excluded benchmarks/ directory.
    write_file(repo, "benchmarks/corpus.txt", b"haystack-line-0123456789\n" * 80_000)
    init_git(repo, env)


def make_fresh_ts_pnpm(repo: Path, env: dict[str, str]) -> None:
    """Conventional TS/pnpm app with `type-check`, watch `pnpm exec vitest`, and `test:run`."""
    write_file(repo, ".gitignore", "node_modules/\ndist/\n")
    write_file(
        repo,
        "package.json",
        json.dumps(
            {
                "name": "modern-web",
                "version": "0.1.0",
                "private": True,
                "packageManager": "pnpm@9.12.3",
                "scripts": {
                    "type-check": "node src/check.mjs",
                    "test": "pnpm exec vitest",
                    "test:run": "node --test tests/app.test.mjs",
                    "build": "node -e \"console.log('bundle')\"",
                },
            },
            indent=2,
        )
        + "\n",
    )
    write_file(
        repo,
        "pnpm-lock.yaml",
        "lockfileVersion: '9.0'\n\nimporters:\n  .:\n    dependencies: {}\n",
    )
    write_file(
        repo,
        "src/math.mjs",
        "export function add(a, b) { return a + b; }\n",
    )
    write_file(
        repo,
        "src/check.mjs",
        "import { add } from './math.mjs';\nif (add(2, 3) !== 5) process.exit(1);\n",
    )
    write_file(
        repo,
        "tests/app.test.mjs",
        "import test from 'node:test';\nimport assert from 'node:assert/strict';\nimport { add } from '../src/math.mjs';\ntest('add', () => { assert.equal(add(19, 23), 42); });\n",
    )
    init_git(repo, env)


def make_fresh_polyglot_py_rust(repo: Path, env: dict[str, str]) -> None:
    """Polyglot root single-package Rust crate + nested offline-locked Python/uv package."""
    write_file(repo, ".gitignore", "target/\n.venv/\n")
    write_file(
        repo,
        "Cargo.toml",
        '[package]\nname = "core-engine"\nversion = "0.1.0"\nedition = "2021"\n',
    )
    write_file(
        repo,
        "Cargo.lock",
        'version = 3\n\n[[package]]\nname = "core-engine"\nversion = "0.1.0"\n',
    )
    write_file(
        repo,
        "src/lib.rs",
        "pub fn version() -> u32 { 1 }\n#[cfg(test)]\nmod t { #[test] fn ok() { assert_eq!(super::version(), 1); } }\n",
    )
    write_file(repo, "py/LICENSE.txt", "MIT License\n")
    write_file(repo, "py/README.md", "# Python Binding\n")
    write_file(repo, "py/tox.ini", "[pytest]\naddopts = -q\n")
    write_file(
        repo,
        "py/pyproject.toml",
        """[project]
name = "py-binding"
version = "0.1.0"
requires-python = ">=3.10"
readme = "README.md"
license = { file = "LICENSE.txt" }
""",
    )
    write_file(
        repo,
        "py/uv.lock",
        """version = 1
revision = 3
requires-python = ">=3.10"

[[package]]
name = "py-binding"
version = "0.1.0"
source = { virtual = "." }
""",
    )
    write_file(repo, "py/src/py_binding/__init__.py", "ANSWER = 42\n")
    write_file(
        repo,
        "py/tests/test_binding.py",
        """import pathlib, unittest, py_binding

class TestBinding(unittest.TestCase):
    def test_metadata_and_value(self):
        self.assertEqual(py_binding.ANSWER, 42)
        self.assertTrue(pathlib.Path("LICENSE.txt").is_file(), "LICENSE.txt missing in sandbox")
        self.assertTrue(pathlib.Path("tox.ini").is_file(), "tox.ini missing in sandbox")
""",
    )
    init_git(repo, env)


def eval_fresh_rust_lib(binary: Path, env: dict[str, str]) -> dict:
    with tempfile.TemporaryDirectory(prefix="wave-rust-") as tmp:
        repo = Path(tmp) / "fresh-rust-lib"
        make_fresh_rust_lib(repo, env)
        t0 = time.monotonic()

        desc = run_step(binary, repo, ["describe"], env)
        dry = run_step(binary, repo, ["init", "--dry-run"], env)
        init = run_step(binary, repo, ["init"], env)
        doc_pre = run_step(binary, repo, ["doctor", "--json"], env)

        build_path = repo / "BUILD.anneal"
        build_text = build_path.read_text(encoding="utf-8") if build_path.is_file() else ""

        # Simulate the user following the missing-lockfile guidance (pure file write; offline).
        write_file(
            repo,
            "Cargo.lock",
            """version = 3

[[package]]
name = "fast-search"
version = "0.1.0"
dependencies = [
 "local-dep",
]

[[package]]
name = "local-dep"
version = "0.1.0"
""",
        )
        doc_target = run_step(binary, repo, ["doctor", "//:fast-search", "--json"], env)
        verify_cold = run_step(binary, repo, ["verify", "//:fast-search", "--json"], env)
        verify_warm = run_step(binary, repo, ["verify", "//:fast-search", "--json"], env)
        total_ms = round((time.monotonic() - t0) * 1000, 1)

        doc_pre_json = json.loads(doc_pre["stdout"]) if doc_pre["stdout"].strip() else {}
        verify_json = json.loads(verify_cold["stdout"]) if verify_cold["stdout"].strip() else {}
        return {
            "repo": "fresh-rust-lib",
            "verified_without_build_edits": verify_cold["rc"] == 0 and verify_json.get("ok") is True,
            "cold_to_verified_ms": total_ms,
            "steps_ms": {
                "describe": desc["wall_ms"],
                "init_dry_run": dry["wall_ms"],
                "init": init["wall_ms"],
                "doctor_pre_lock": doc_pre["wall_ms"],
                "doctor_target": doc_target["wall_ms"],
                "verify_cold": verify_cold["wall_ms"],
                "verify_warm": verify_warm["wall_ms"],
            },
            "checks": {
                "used_build_anneal": build_path.is_file(),
                "excluded_subcrates_and_benchmarks": '"sub-cli"' in build_text and '"benchmarks"' in build_text,
                "kept_tests_dir": '"tests"' not in build_text,
                "init_warned_ignored_cargo_lock": "ignores `Cargo.lock`" in init["stdout"],
                "init_printed_next_steps": "next steps:" in init["stdout"],
                "doctor_warned_missing_lockfile": any(
                    "missing Cargo.lock" in w for w in doc_pre_json.get("warnings", [])
                ),
                "doctor_warned_ignored_lockfile": any(
                    ".gitignore" in w for w in doc_pre_json.get("warnings", [])
                ),
                "host_provider_not_enabled": 'provider = "host"' not in [
                    l.strip() for l in (repo / "anneal.toml").read_text(encoding="utf-8").splitlines()
                ],
            },
        }


def eval_fresh_ts_pnpm(binary: Path, env: dict[str, str]) -> dict:
    with tempfile.TemporaryDirectory(prefix="wave-ts-") as tmp:
        repo = Path(tmp) / "fresh-ts-pnpm"
        make_fresh_ts_pnpm(repo, env)
        t0 = time.monotonic()

        desc = run_step(binary, repo, ["describe"], env)
        init = run_step(binary, repo, ["init"], env)
        doc_pre = run_step(binary, repo, ["doctor", "--json"], env)

        build_path = repo / "BUILD"
        build_text = build_path.read_text(encoding="utf-8") if build_path.is_file() else ""
        doc_pre_json = json.loads(doc_pre["stdout"]) if doc_pre["stdout"].strip() else {}

        wired_watch_vitest = '"test":' in build_text
        wired_type_check = '"type-check": {"kind": "build"}' in build_text
        wired_test_run = '"test:run": {"kind": "test"}' in build_text

        # Clear mismatched packageManager pin so offline verify can proceed cleanly
        # ONLY if init did not wire the hanging watch-mode vitest script.
        pkg = json.loads((repo / "package.json").read_text(encoding="utf-8"))
        pkg.pop("packageManager", None)
        write_file(repo, "package.json", json.dumps(pkg, indent=2) + "\n")

        verify_cold = None
        verify_warm = None
        doc_target = None
        if build_path.is_file() and not wired_watch_vitest:
            doc_target = run_step(binary, repo, ["doctor", "//:modern-web", "--json"], env)
            verify_cold = run_step(binary, repo, ["verify", "//:modern-web", "--json"], env)
            verify_warm = run_step(binary, repo, ["verify", "//:modern-web", "--json"], env)
        total_ms = round((time.monotonic() - t0) * 1000, 1)

        verify_ok = False
        if verify_cold and verify_cold["rc"] == 0 and verify_cold["stdout"].strip():
            verify_ok = json.loads(verify_cold["stdout"]).get("ok") is True

        return {
            "repo": "fresh-ts-pnpm",
            "verified_without_build_edits": verify_ok,
            "cold_to_verified_ms": total_ms,
            "steps_ms": {
                "describe": desc["wall_ms"],
                "init": init["wall_ms"],
                "doctor_pre_pin_fix": doc_pre["wall_ms"],
                "doctor_target": doc_target["wall_ms"] if doc_target else None,
                "verify_cold": verify_cold["wall_ms"] if verify_cold else None,
                "verify_warm": verify_warm["wall_ms"] if verify_warm else None,
            },
            "checks": {
                "rejected_wrapped_watch_vitest": not wired_watch_vitest,
                "wired_type_check": wired_type_check,
                "wired_test_run": wired_test_run,
                "doctor_caught_pnpm_mismatch": any(
                    "pnpm@9.12.3" in w for w in doc_pre_json.get("warnings", [])
                ),
                "init_printed_next_steps": "next steps:" in init["stdout"],
            },
            "note": (
                "Skipped verify because binary wired hanging watch-mode `pnpm exec vitest`."
                if wired_watch_vitest
                else None
            ),
        }


def eval_fresh_polyglot(binary: Path, env: dict[str, str]) -> dict:
    with tempfile.TemporaryDirectory(prefix="wave-polyglot-") as tmp:
        repo = Path(tmp) / "fresh-polyglot-py-rust"
        make_fresh_polyglot_py_rust(repo, env)
        t0 = time.monotonic()

        desc = run_step(binary, repo, ["describe"], env)
        init = run_step(binary, repo, ["init"], env)
        doc = run_step(binary, repo, ["doctor", "--json"], env)
        verify_cold = run_step(binary, repo, ["verify", "--full", "--json"], env)
        verify_warm = run_step(binary, repo, ["verify", "--full", "--json"], env)
        total_ms = round((time.monotonic() - t0) * 1000, 1)

        root_build = (repo / "BUILD").read_text(encoding="utf-8") if (repo / "BUILD").is_file() else ""
        py_build = (repo / "py/BUILD").read_text(encoding="utf-8") if (repo / "py/BUILD").is_file() else ""
        verify_json = json.loads(verify_cold["stdout"]) if verify_cold["stdout"].strip() else {}
        return {
            "repo": "fresh-polyglot-py-rust",
            "verified_without_build_edits": verify_cold["rc"] == 0 and verify_json.get("ok") is True,
            "cold_to_verified_ms": total_ms,
            "steps_ms": {
                "describe": desc["wall_ms"],
                "init": init["wall_ms"],
                "doctor": doc["wall_ms"],
                "verify_cold": verify_cold["wall_ms"],
                "verify_warm": verify_warm["wall_ms"],
            },
            "checks": {
                "root_cargo_excluded_py": '"py"' in root_build,
                "py_included_license_txt": '"LICENSE.txt"' in py_build,
                "py_included_tox_ini": '"tox.ini"' in py_build,
                "describe_suggested_init_dry_run": "anneal init --dry-run" in desc["stdout"],
                "init_printed_next_steps": "next steps:" in init["stdout"],
            },
        }


def eval_cached_upstream_readonly(binary: Path, env: dict[str, str]) -> dict:
    out: dict[str, dict] = {}
    for key, path, expected_sha in [
        ("aho-corasick-1.1.3", AHO_TARBALL, AHO_SHA256),
        ("click-8.1.8", CLICK_TARBALL, CLICK_SHA256),
    ]:
        if not path.is_file():
            continue
        actual_sha = hashlib.sha256(path.read_bytes()).hexdigest()
        if actual_sha != expected_sha:
            raise ValueError(f"{key} digest mismatch: {actual_sha} != {expected_sha}")
        with tempfile.TemporaryDirectory(prefix=f"wave-{key}-") as tmp:
            with tarfile.open(path) as tf:
                tf.extractall(tmp, filter="data")
            repo = next(p for p in Path(tmp).iterdir() if p.is_dir())
            init_dry = run_step(binary, repo, ["init", "--dry-run"], env)
            doc = run_step(binary, repo, ["doctor", "--json"], env)
            doc_json = json.loads(doc["stdout"]) if doc["stdout"].strip() else {}
            if key.startswith("aho"):
                out[key] = {
                    "init_dry_run_ms": init_dry["wall_ms"],
                    "doctor_ms": doc["wall_ms"],
                    "excludes_benchmarks": '"benchmarks"' in init_dry["stdout"],
                    "excludes_debug_crate": '"aho-corasick-debug"' in init_dry["stdout"],
                    "warns_ignored_cargo_lock": "ignores `Cargo.lock`" in init_dry["stdout"],
                    "init_printed_next_steps": "next steps:" in init_dry["stdout"],
                    "doctor_lists_starter_target": "//:aho-corasick" in json.dumps(doc_json.get("next_steps", [])),
                }
            else:
                out[key] = {
                    "init_dry_run_ms": init_dry["wall_ms"],
                    "doctor_ms": doc["wall_ms"],
                    "clarifies_uv_lock": "`uv lock`" in init_dry["stdout"],
                    "doctor_has_next_steps": bool(doc_json.get("next_steps")),
                    "doctor_surfaces_skip_reason": bool(doc_json.get("warnings")),
                }
    return out


def run_binary_suite(label: str, binary: Path, env: dict[str, str]) -> dict:
    return {
        "label": label,
        "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
        "fresh_repos": [
            eval_fresh_rust_lib(binary, env),
            eval_fresh_ts_pnpm(binary, env),
            eval_fresh_polyglot(binary, env),
        ],
        "upstream_readonly": eval_cached_upstream_readonly(binary, env),
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--before",
        type=Path,
        default=ROOT / "target/wave/before/anneal",
        help="Baseline Anneal binary",
    )
    parser.add_argument(
        "--after",
        type=Path,
        default=ROOT / "target/debug/anneal",
        help="Updated Anneal binary",
    )
    parser.add_argument("--json-out", type=Path, help="Optional path to write JSON report")
    args = parser.parse_args()

    before_bin = args.before.resolve()
    after_bin = args.after.resolve()
    for path in (before_bin, after_bin):
        if not path.is_file():
            print(f"error: missing binary {path}", file=sys.stderr)
            return 2

    env = clean_env()
    report = {
        "host": {
            "platform": platform.platform(),
            "machine": platform.machine(),
            "nix_manifest_active": "ANNEAL_TOOLCHAIN_MANIFEST" in env,
        },
        "before": run_binary_suite("before", before_bin, env),
        "after": run_binary_suite("after", after_bin, env),
    }

    encoded = json.dumps(report, indent=2) + "\n"
    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(encoded, encoding="utf-8")
    print(encoded, end="")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
