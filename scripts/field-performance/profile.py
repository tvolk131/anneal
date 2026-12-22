#!/usr/bin/env python3
"""Repeatable offline cross-ecosystem verification profiler for Anneal.

Profiles real verification overhead (fresh, repeat, focused edit, plus
repeat-with-receipt and injected fault detection) across four ecosystems:
  - js:      npm_workspace (Node --test, 360 modules)
  - python:  python_workspace (Python unittest, 360 modules)
  - rust:    cargo_workspace (12 crates, ~300 .rs files, incremental quick & affected)
  - generic: genrule + command_test (480 input files across 16 dirs)

All workspaces are generated offline under a disposable scratch root
(default: target/field/performance) with zero network access and strict
disk usage accounting (<= 1 GiB). Emitted JSON/JSONL records are sanitized
(no absolute host paths, usernames, or hostnames).
"""

from __future__ import annotations

import argparse
import hashlib
import tempfile
import json
import os
import platform
import re
import resource
import shutil
import statistics
import subprocess
import sys
import time
from pathlib import Path
from typing import Any


TIMING_FRONTEND_RE = re.compile(r"timing\s+load and analyze\s+([0-9.]+)(ns|µs|us|ms|s)")
TIMING_ACTION_RE = re.compile(
    r"timing\s+(.+?)\s+total\s+([0-9.]+)(ns|µs|us|ms|s)\s+"
    r"materialize\s+([0-9.]+)(ns|µs|us|ms|s)\s+"
    r"restore\s+([0-9.]+)(ns|µs|us|ms|s)\s+"
    r"run\s+([0-9.]+)(ns|µs|us|ms|s)\s+"
    r"capture\s+([0-9.]+)(ns|µs|us|ms|s)\s+"
    r"save\s+([0-9.]+)(ns|µs|us|ms|s)\s+"
    r"teardown\s+([0-9.]+)(ns|µs|us|ms|s)"
)
TIMING_CARGO_RE = re.compile(
    r"Cargo compile\s+([0-9.]+)(ns|µs|us|ms|s)\s+"
    r"checkpoint\s+([0-9.]+)(ns|µs|us|ms|s)\s+"
    r"Cargo test\s+([0-9.]+)(ns|µs|us|ms|s)"
)
TIMING_STATE_RE = re.compile(r"Cargo test state:\s+(.+)")


def dur_to_ms(val: str, unit: str) -> float:
    x = float(val)
    if unit == "ns":
        return x / 1_000_000.0
    if unit in ("µs", "us"):
        return x / 1_000.0
    if unit == "ms":
        return x
    if unit == "s":
        return x * 1_000.0
    raise ValueError(f"unknown duration unit: {unit}")


def parse_verbose_timings(text: str) -> dict[str, Any]:
    frontend_ms: float | None = None
    actions: list[dict[str, Any]] = []
    for line in text.splitlines():
        m = TIMING_FRONTEND_RE.search(line)
        if m:
            frontend_ms = dur_to_ms(m.group(1), m.group(2))
            continue
        m = TIMING_ACTION_RE.search(line)
        if m:
            actions.append(
                {
                    "action": m.group(1).strip(),
                    "total_ms": round(dur_to_ms(m.group(2), m.group(3)), 3),
                    "materialize_ms": round(dur_to_ms(m.group(4), m.group(5)), 3),
                    "restore_ms": round(dur_to_ms(m.group(6), m.group(7)), 3),
                    "run_ms": round(dur_to_ms(m.group(8), m.group(9)), 3),
                    "capture_ms": round(dur_to_ms(m.group(10), m.group(11)), 3),
                    "save_ms": round(dur_to_ms(m.group(12), m.group(13)), 3),
                    "teardown_ms": round(dur_to_ms(m.group(14), m.group(15)), 3),
                }
            )
            continue
        m = TIMING_STATE_RE.search(line)
        if m and actions:
            actions[-1]["cargo_state"] = m.group(1).strip()
            continue
        m = TIMING_CARGO_RE.search(line)
        if m and actions:
            actions[-1]["cargo_compile_ms"] = round(dur_to_ms(m.group(1), m.group(2)), 3)
            actions[-1]["cargo_checkpoint_ms"] = round(dur_to_ms(m.group(3), m.group(4)), 3)
            actions[-1]["cargo_test_ms"] = round(dur_to_ms(m.group(5), m.group(6)), 3)
    totals = {
        "frontend_ms": round(frontend_ms, 3) if frontend_ms is not None else None,
        "executed_actions": len(actions),
        "materialize_ms": round(sum(a["materialize_ms"] for a in actions), 3),
        "restore_ms": round(sum(a["restore_ms"] for a in actions), 3),
        "run_ms": round(sum(a["run_ms"] for a in actions), 3),
        "capture_ms": round(sum(a["capture_ms"] for a in actions), 3),
        "save_ms": round(sum(a["save_ms"] for a in actions), 3),
        "teardown_ms": round(sum(a["teardown_ms"] for a in actions), 3),
        "cargo_compile_ms": round(sum(a.get("cargo_compile_ms", 0.0) for a in actions), 3),
        "cargo_checkpoint_ms": round(sum(a.get("cargo_checkpoint_ms", 0.0) for a in actions), 3),
        "cargo_test_ms": round(sum(a.get("cargo_test_ms", 0.0) for a in actions), 3),
    }
    return {"totals": totals, "actions": actions}


def write_file(root: Path, rel: str, contents: str) -> None:
    p = root / rel
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(contents, encoding="utf-8")


def git_ok(cwd: Path, args: list[str]) -> None:
    subprocess.run(
        [
            "git",
            "-c",
            "user.email=bench@anneal.invalid",
            "-c",
            "user.name=bench",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "gc.auto=0",
            # A detached maintenance process can race teardown of the fixture.
            "-c",
            "maintenance.auto=false",
            *args,
        ],
        cwd=cwd,
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )


def init_git(cwd: Path) -> None:
    git_ok(cwd, ["init", "-q", "-b", "main"])
    git_ok(cwd, ["add", "."])
    git_ok(cwd, ["commit", "-q", "-m", "initial"])


def dir_size_bytes(path: Path) -> int:
    total = 0
    if not path.exists():
        return 0
    for root, _dirs, files in os.walk(path):
        for name in files:
            p = Path(root) / name
            try:
                st = p.lstat()
                total += st.st_size
            except OSError:
                pass
    return total


def run_timed(
    cmd: list[str],
    cwd: Path,
    env: dict[str, str] | None = None,
    expect_ok: bool = True,
) -> dict[str, Any]:
    r0 = resource.getrusage(resource.RUSAGE_CHILDREN)
    t0 = time.perf_counter()
    proc = subprocess.run(
        cmd,
        cwd=cwd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    wall_ms = (time.perf_counter() - t0) * 1000.0
    r1 = resource.getrusage(resource.RUSAGE_CHILDREN)
    cpu_user_ms = (r1.ru_utime - r0.ru_utime) * 1000.0
    cpu_sys_ms = (r1.ru_stime - r0.ru_stime) * 1000.0
    if expect_ok and proc.returncode != 0:
        raise RuntimeError(
            f"command failed (exit {proc.returncode}): {' '.join(cmd)}\n"
            f"--- stdout ---\n{proc.stdout[-2000:]}\n"
            f"--- stderr ---\n{proc.stderr[-2000:]}"
        )
    return {
        "exit_code": proc.returncode,
        "wall_ms": round(wall_ms, 3),
        "cpu_user_ms": round(cpu_user_ms, 3),
        "cpu_sys_ms": round(cpu_sys_ms, 3),
        "cpu_total_ms": round(cpu_user_ms + cpu_sys_ms, 3),
        "stdout": proc.stdout,
        "stderr": proc.stderr,
    }


def anneal_env(base_env: dict[str, str], binary: Path) -> dict[str, str]:
    env = dict(base_env)
    env["ANNEAL_STORE_DIR"] = "local"
    if not env.get("ANNEAL_TOOLCHAIN_MANIFEST"):
        env["ANNEAL_HOST_TOOLCHAINS"] = "1"
    # Ensure matching sibling anneal-rustc-wrapper is found when present.
    wrapper = binary.parent / "anneal-rustc-wrapper"
    if wrapper.is_file():
        env["ANNEAL_RUSTC_WRAPPER"] = str(wrapper)
    else:
        env.pop("ANNEAL_RUSTC_WRAPPER", None)
    return env


def setup_js_workspace(root: Path, modules: int = 360) -> dict[str, Any]:
    write_file(root, ".gitignore", ".anneal/\nnode_modules/\n")
    write_file(
        root,
        "BUILD.anneal",
        'npm_workspace(\n    name = "web",\n    scripts = {"test": {"kind": "test"}},\n)\n',
    )
    write_file(
        root,
        "package.json",
        json.dumps(
            {
                "name": "field-js",
                "version": "1.0.0",
                "private": True,
                "type": "module",
                "scripts": {"test": "node --test --test-reporter=tap tests/app.test.mjs"},
            },
            indent=2,
        )
        + "\n",
    )
    write_file(
        root,
        "package-lock.json",
        json.dumps(
            {
                "name": "field-js",
                "version": "1.0.0",
                "lockfileVersion": 3,
                "requires": True,
                "packages": {"": {"name": "field-js", "version": "1.0.0"}},
            },
            indent=2,
        )
        + "\n",
    )
    imports = []
    sums = []
    for i in range(modules):
        sub = f"src/mod_{i // 30:02d}"
        write_file(
            root,
            f"{sub}/m_{i:03d}.mjs",
            f"// module {i}\nexport function val_{i}(x) {{ return x + {i}; }}\n"
            + "".join(f"export const c_{i}_{k} = {i * 10 + k};\n" for k in range(8)),
        )
        if i % 30 == 0:
            imports.append(f"import {{ val_{i} }} from './mod_{i // 30:02d}/m_{i:03d}.mjs';")
            sums.append(f"val_{i}(x)")
    write_file(
        root,
        "src/leaf.mjs",
        "export const LEAF_OFFSET = 7;\nexport function leafCompute(x) { return x + LEAF_OFFSET; }\n",
    )
    write_file(
        root,
        "src/index.mjs",
        "\n".join(imports)
        + "\nimport { leafCompute } from './leaf.mjs';\n"
        + f"export function total(x) {{ return leafCompute(x) + {' + '.join(sums)}; }}\n",
    )
    write_file(
        root,
        "tests/app.test.mjs",
        "import test from 'node:test';\n"
        "import assert from 'node:assert/strict';\n"
        "import { total } from '../src/index.mjs';\n"
        "import { LEAF_OFFSET } from '../src/leaf.mjs';\n\n"
        "test('leaf compute matches expected offset', () => {\n"
        "  assert.equal(LEAF_OFFSET, 7);\n"
        "  assert.ok(total(1) > 7);\n"
        "});\n",
    )
    init_git(root)
    return {
        "ecosystem": "js",
        "native_cmd": ["node", "--test", "--test-reporter=tap", "tests/app.test.mjs"],
        "verify_fresh": ["verify", "--full", "--verbose"],
        "verify_repeat": ["verify", "--full", "--verbose"],
        "verify_receipt": ["verify", "--full", "--receipt"],
        "verify_edit": ["verify", "--verbose"],
        "edit_rel": "src/leaf.mjs",
        "edit_ok": lambda step: (
            f"// rev {step}\nexport const LEAF_OFFSET = 7;\n"
            f"export function leafCompute(x) {{ return x + LEAF_OFFSET + {step} - {step}; }}\n"
        ),
        "edit_fail": "export const LEAF_OFFSET = 999;\nexport function leafCompute(x) { return x; }\n",
        "file_count": modules + 7,
    }


def setup_python_workspace(root: Path, modules: int = 360) -> dict[str, Any]:
    write_file(root, ".gitignore", ".anneal/\n__pycache__/\n.venv/\n")
    write_file(
        root,
        "pyproject.toml",
        '[project]\nname = "field-py"\nversion = "0.1.0"\nrequires-python = ">=3.10"\n',
    )
    write_file(
        root,
        "uv.lock",
        'version = 1\nrevision = 3\nrequires-python = ">=3.10"\n\n'
        '[[package]]\nname = "field-py"\nversion = "0.1.0"\nsource = { virtual = "." }\n',
    )
    srcs = ["pkg/__init__.py", "pkg/leaf.py", "pkg/core.py", "tests/__init__.py", "tests/test_app.py"]
    write_file(root, "pkg/__init__.py", "")
    write_file(root, "tests/__init__.py", "")
    imports = []
    sums = []
    for g in range((modules + 29) // 30):
        sub_init = f"pkg/mod_{g:02d}/__init__.py"
        write_file(root, sub_init, "")
        srcs.append(sub_init)
    for i in range(modules):
        rel = f"pkg/mod_{i // 30:02d}/m_{i:03d}.py"
        srcs.append(rel)
        write_file(
            root,
            rel,
            f"# module {i}\ndef val_{i}(x: int) -> int:\n    return x + {i}\n"
            + "".join(f"C_{i}_{k} = {i * 10 + k}\n" for k in range(8)),
        )
        if i % 30 == 0:
            imports.append(f"from pkg.mod_{i // 30:02d}.m_{i:03d} import val_{i}")
            sums.append(f"val_{i}(x)")
    write_file(
        root,
        "pkg/leaf.py",
        "LEAF_OFFSET = 7\ndef leaf_compute(x: int) -> int:\n    return x + LEAF_OFFSET\n",
    )
    write_file(
        root,
        "pkg/core.py",
        "\n".join(imports)
        + "\nfrom pkg.leaf import leaf_compute\n"
        + f"def total(x: int) -> int:\n    return leaf_compute(x) + {' + '.join(sums)}\n",
    )
    write_file(
        root,
        "tests/test_app.py",
        "import unittest\n"
        "from pkg.core import total\n"
        "from pkg.leaf import LEAF_OFFSET\n\n"
        "class AppTest(unittest.TestCase):\n"
        "    def test_leaf(self):\n"
        "        self.assertEqual(LEAF_OFFSET, 7)\n"
        "        self.assertGreater(total(1), 7)\n",
    )
    srcs_repr = ",\n        ".join(f'"{s}"' for s in sorted(srcs))
    write_file(
        root,
        "BUILD.anneal",
        f'python_workspace(\n    name = "py",\n    srcs = [\n        {srcs_repr},\n    ],\n'
        '    test = ["-m", "unittest", "discover", "-s", "tests", "-v"],\n)\n',
    )
    init_git(root)
    return {
        "ecosystem": "python",
        "native_cmd": ["python3", "-m", "unittest", "discover", "-s", "tests", "-v"],
        "verify_fresh": ["verify", "--full", "--verbose"],
        "verify_repeat": ["verify", "--full", "--verbose"],
        "verify_receipt": ["verify", "--full", "--receipt"],
        "verify_edit": ["verify", "--verbose"],
        "edit_rel": "pkg/leaf.py",
        "edit_ok": lambda step: (
            f"# rev {step}\nLEAF_OFFSET = 7\n"
            f"def leaf_compute(x: int) -> int:\n    return x + LEAF_OFFSET + {step} - {step}\n"
        ),
        "edit_fail": "LEAF_OFFSET = 999\ndef leaf_compute(x: int) -> int:\n    return x\n",
        "file_count": len(srcs) + 4,
    }


def setup_rust_workspace(root: Path, crates: int = 12, mods_per_crate: int = 24) -> dict[str, Any]:
    write_file(root, ".gitignore", ".anneal/\ntarget/\n")
    write_file(root, "BUILD.anneal", 'cargo_workspace(name = "ws")\n')
    members = [f"crates/c{i:02d}" for i in range(crates - 1)] + ["crates/app"]
    members_toml = ",\n    ".join(f'"{m}"' for m in members)
    write_file(
        root,
        "Cargo.toml",
        f'[workspace]\nresolver = "2"\nmembers = [\n    {members_toml},\n]\n',
    )
    for ci in range(crates - 1):
        name = f"c{ci:02d}"
        cdir = f"crates/{name}"
        dep_line = f'c{ci - 1:02d} = {{ path = "../c{ci - 1:02d}" }}\n' if ci > 0 else ""
        write_file(
            root,
            f"{cdir}/Cargo.toml",
            f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\n{dep_line}',
        )
        mod_decls = []
        calls = []
        for mi in range(mods_per_crate):
            mname = f"m{mi:02d}"
            mod_decls.append(f"pub mod {mname};")
            calls.append(f"{mname}::f(x)")
            write_file(
                root,
                f"{cdir}/src/{mname}.rs",
                f"pub fn f(x: usize) -> usize {{ x.wrapping_add({ci * 100 + mi}) }}\n",
            )
        prev = f"c{ci - 1:02d}::sum(x).wrapping_add(" if ci > 0 else "("
        write_file(
            root,
            f"{cdir}/src/lib.rs",
            "\n".join(mod_decls)
            + f"\npub fn sum(x: usize) -> usize {{ {prev}{' + '.join(calls)}) }}\n",
        )
    # Leaf app crate
    app_deps = "\n".join(
        f'c{ci:02d} = {{ path = "../c{ci:02d}" }}' for ci in range(crates - 1)
    )
    write_file(
        root,
        "crates/app/Cargo.toml",
        f'[package]\nname = "app"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\n{app_deps}\n',
    )
    write_file(
        root,
        "crates/app/src/leaf.rs",
        "pub const LEAF_OFFSET: usize = 7;\npub fn leaf_compute(x: usize) -> usize { x + LEAF_OFFSET }\n",
    )
    app_calls = " + ".join(f"c{ci:02d}::sum(x)" for ci in range(crates - 1))
    write_file(
        root,
        "crates/app/src/lib.rs",
        "pub mod leaf;\n"
        f"pub fn total(x: usize) -> usize {{ leaf::leaf_compute(x).wrapping_add({app_calls}) }}\n\n"
        "#[cfg(test)]\nmod tests {\n    use super::*;\n"
        "    #[test]\n    fn leaf_works() {\n"
        "        assert_eq!(leaf::LEAF_OFFSET, 7);\n"
        "        assert!(total(1) > 7);\n"
        "    }\n}\n",
    )
    subprocess.run(
        ["cargo", "generate-lockfile", "--offline"],
        cwd=root,
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )
    init_git(root)
    return {
        "ecosystem": "rust",
        "native_cmd": ["cargo", "test", "--offline", "-p", "app", "--lib"],
        "verify_fresh": ["verify", "--full", "--verbose"],
        "verify_repeat": ["verify", "--full", "--verbose"],
        "verify_receipt": ["verify", "--full", "--receipt"],
        "verify_edit": ["verify", "--quick", "--verbose"],
        "edit_rel": "crates/app/src/leaf.rs",
        "edit_ok": lambda step: (
            f"// rev {step}\npub const LEAF_OFFSET: usize = 7;\n"
            f"pub fn leaf_compute(x: usize) -> usize {{ x + LEAF_OFFSET + {step} - {step} }}\n"
        ),
        "edit_fail": "pub const LEAF_OFFSET: usize = 999;\npub fn leaf_compute(x: usize) -> usize { x }\n",
        "file_count": (crates - 1) * (mods_per_crate + 2) + 6,
    }


def setup_generic_workspace(root: Path, files: int = 480) -> dict[str, Any]:
    write_file(root, ".gitignore", ".anneal/\n")
    srcs = ["data/leaf.txt"]
    write_file(root, "data/leaf.txt", "offset=7\n")
    for i in range(files):
        rel = f"data/g_{i // 30:02d}/f_{i:03d}.txt"
        srcs.append(rel)
        write_file(
            root,
            rel,
            f"record={i}\npayload=" + ("x" * 256) + "\n",
        )
    write_file(
        root,
        "scripts/check.sh",
        "#!/bin/sh\nset -eu\ngrep -qx 'offset=7' summary.txt\n"
        "printf 'TAP version 13\\n1..1\\nok 1 - leaf offset is 7\\n'\n",
    )
    srcs_repr = ",\n        ".join(f'"{s}"' for s in sorted(srcs))
    write_file(
        root,
        "BUILD.anneal",
        f'genrule(\n    name = "bundle",\n    srcs = [\n        {srcs_repr},\n    ],\n'
        '    cmd = "cat data/leaf.txt > summary.txt",\n    outs = ["summary.txt"],\n)\n\n'
        'command_test(\n    name = "check",\n'
        '    cmd = "sh scripts/check.sh",\n'
        '    srcs = ["scripts/check.sh"],\n'
        '    deps = {"//:bundle": "summary.txt"},\n)\n',
    )
    init_git(root)
    return {
        "ecosystem": "generic",
        "native_cmd": [
            "sh",
            "-c",
            "cp data/leaf.txt /tmp/anneal_field_generic_summary_$$ && "
            "grep -qx 'offset=7' /tmp/anneal_field_generic_summary_$$ && "
            "rm -f /tmp/anneal_field_generic_summary_$$",
        ],
        "verify_fresh": ["verify", "--full", "--verbose"],
        "verify_repeat": ["verify", "--full", "--verbose"],
        "verify_receipt": ["verify", "--full", "--receipt"],
        "verify_edit": ["verify", "--verbose"],
        "edit_rel": "data/leaf.txt",
        "edit_ok": lambda step: f"offset=7\n# rev {step}\n",
        "edit_fail": "offset=999\n",
        "file_count": len(srcs) + 3,
    }


BUILDERS = {
    "js": setup_js_workspace,
    "python": setup_python_workspace,
    "rust": setup_rust_workspace,
    "generic": setup_generic_workspace,
}


def run_ecosystem_trial(
    ecosystem: str,
    variant: str,
    binary: Path,
    round_idx: int,
    scratch: Path,
    edit_iters: int,
    base_env: dict[str, str],
    measure_native: bool,
    scratch_samples: list[int],
) -> list[dict[str, Any]]:
    ws = scratch / f"{ecosystem}-{variant}-r{round_idx}"
    ws.mkdir(parents=True)
    meta = BUILDERS[ecosystem](ws)
    env = anneal_env(base_env, binary)
    records: list[dict[str, Any]] = []

    def anneal_cmd(args: list[str]) -> list[str]:
        return [str(binary), "--workspace-root", str(ws), *args]

    # Optional native control on a separate clone so it never pollutes the anneal repo.
    native_fresh_ms: float | None = None
    native_edit_ms: float | None = None
    if measure_native:
        nws = scratch / f"{ecosystem}-native-r{round_idx}"
        shutil.copytree(ws, nws, ignore=shutil.ignore_patterns(".git"))
        nf = run_timed(meta["native_cmd"], nws, env=base_env)
        native_fresh_ms = nf["wall_ms"]
        edit_p = nws / meta["edit_rel"]
        edit_p.write_text(meta["edit_ok"](1), encoding="utf-8")
        ne = run_timed(meta["native_cmd"], nws, env=base_env)
        native_edit_ms = ne["wall_ms"]
        scratch_samples.append(dir_size_bytes(scratch))
        shutil.rmtree(nws)
        records.append(
            {
                "ecosystem": ecosystem,
                "variant": "native",
                "round": round_idx,
                "scenario": "fresh",
                "wall_ms": native_fresh_ms,
                "cpu_total_ms": nf["cpu_total_ms"],
                "file_count": meta["file_count"],
                "ok": True,
            }
        )
        records.append(
            {
                "ecosystem": ecosystem,
                "variant": "native",
                "round": round_idx,
                "scenario": "focused_edit",
                "wall_ms": native_edit_ms,
                "cpu_total_ms": ne["cpu_total_ms"],
                "file_count": meta["file_count"],
                "ok": True,
            }
        )

    # 1. Fresh verify
    r_fresh = run_timed(anneal_cmd(meta["verify_fresh"]), ws, env=env)
    records.append(
        {
            "ecosystem": ecosystem,
            "variant": variant,
            "round": round_idx,
            "scenario": "fresh",
            "wall_ms": r_fresh["wall_ms"],
            "cpu_total_ms": r_fresh["cpu_total_ms"],
            "phases": parse_verbose_timings(r_fresh["stdout"])["totals"],
            "file_count": meta["file_count"],
            "ok": True,
        }
    )

    # 2. Repeat verify (fully cached)
    r_rep = run_timed(anneal_cmd(meta["verify_repeat"]), ws, env=env)
    records.append(
        {
            "ecosystem": ecosystem,
            "variant": variant,
            "round": round_idx,
            "scenario": "repeat",
            "wall_ms": r_rep["wall_ms"],
            "cpu_total_ms": r_rep["cpu_total_ms"],
            "phases": parse_verbose_timings(r_rep["stdout"])["totals"],
            "file_count": meta["file_count"],
            "ok": True,
        }
    )

    # 3. Repeat verify with portable receipt (exercises pre + post freshness capture)
    receipt_file = scratch / f"receipt-{ecosystem}-{variant}-r{round_idx}.json"
    if receipt_file.exists():
        receipt_file.unlink()
    r_rcpt = run_timed(
        anneal_cmd([*meta["verify_receipt"], str(receipt_file)]), ws, env=env
    )
    rcpt_doc = json.loads(receipt_file.read_text(encoding="utf-8"))
    if rcpt_doc.get("freshness", {}).get("state") != "current":
        raise RuntimeError(f"unexpected receipt freshness: {rcpt_doc.get('freshness')}")
    receipt_file.unlink()
    records.append(
        {
            "ecosystem": ecosystem,
            "variant": variant,
            "round": round_idx,
            "scenario": "repeat_receipt",
            "wall_ms": r_rcpt["wall_ms"],
            "cpu_total_ms": r_rcpt["cpu_total_ms"],
            "phases": parse_verbose_timings(r_rcpt["stdout"])["totals"],
            "file_count": meta["file_count"],
            "ok": True,
        }
    )

    # 4. Focused edits (warm up edit path once for Rust quick checkpoint if needed, then record iterations)
    edit_path = ws / meta["edit_rel"]
    orig_body = edit_path.read_text(encoding="utf-8")
    for it in range(1, edit_iters + 1):
        edit_path.write_text(meta["edit_ok"](it), encoding="utf-8")
        r_ed = run_timed(anneal_cmd(meta["verify_edit"]), ws, env=env)
        records.append(
            {
                "ecosystem": ecosystem,
                "variant": variant,
                "round": round_idx,
                "iteration": it,
                "scenario": "focused_edit" if it > 1 or ecosystem != "rust" else "focused_edit_cold_checkpoint",
                "wall_ms": r_ed["wall_ms"],
                "cpu_total_ms": r_ed["cpu_total_ms"],
                "phases": parse_verbose_timings(r_ed["stdout"])["totals"],
                "file_count": meta["file_count"],
                "ok": True,
            }
        )

    # 5. Soundness check: inject failing edit, verify non-zero exit, then restore & recover.
    edit_path.write_text(meta["edit_fail"], encoding="utf-8")
    r_fail = run_timed(anneal_cmd(meta["verify_edit"]), ws, env=env, expect_ok=False)
    if r_fail["exit_code"] != 1:
        raise RuntimeError(f"{ecosystem}/{variant} missed injected fault!")
    edit_path.write_text(orig_body, encoding="utf-8")
    r_rec = run_timed(anneal_cmd(meta["verify_edit"]), ws, env=env)
    records.append(
        {
            "ecosystem": ecosystem,
            "variant": variant,
            "round": round_idx,
            "scenario": "fault_and_recover",
            "fault_detected": True,
            "recover_wall_ms": r_rec["wall_ms"],
            "ok": True,
        }
    )

    # Sample before removing the generated workspace.
    scratch_samples.append(dir_size_bytes(scratch))
    shutil.rmtree(ws)
    return records


def summarize(records: list[dict[str, Any]]) -> dict[str, Any]:
    grouped: dict[tuple[str, str, str], list[dict[str, Any]]] = {}
    for rec in records:
        if "wall_ms" not in rec:
            continue
        key = (rec["ecosystem"], rec["scenario"], rec["variant"])
        grouped.setdefault(key, []).append(rec)

    summary: dict[str, Any] = {}
    for (eco, scen, var), rows in sorted(grouped.items()):
        walls = [r["wall_ms"] for r in rows]
        cpus = [r["cpu_total_ms"] for r in rows]
        entry: dict[str, Any] = {
            "n": len(rows),
            "median_wall_ms": round(statistics.median(walls), 2),
            "min_wall_ms": round(min(walls), 2),
            "max_wall_ms": round(max(walls), 2),
            "median_cpu_ms": round(statistics.median(cpus), 2),
        }
        phases = [r["phases"] for r in rows if "phases" in r]
        if phases:
            p_med: dict[str, Any] = {}
            for k in (
                "frontend_ms",
                "materialize_ms",
                "restore_ms",
                "run_ms",
                "capture_ms",
                "save_ms",
                "teardown_ms",
                "cargo_compile_ms",
                "cargo_checkpoint_ms",
                "cargo_test_ms",
            ):
                vals = [p[k] for p in phases if p.get(k) is not None]
                if vals and (any(v > 0 for v in vals) or k in ("frontend_ms", "materialize_ms", "run_ms")):
                    p_med[k] = round(statistics.median(vals), 2)
            entry["median_phases_ms"] = p_med
        summary.setdefault(eco, {}).setdefault(scen, {})[var] = entry
    return summary


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--before", type=Path, required=True, help="Baseline anneal binary")
    ap.add_argument("--after", type=Path, default=None, help="Optional candidate anneal binary")
    ap.add_argument("--before-label", default="before")
    ap.add_argument("--after-label", default="after")
    ap.add_argument(
        "--ecosystems",
        default="js,python,rust,generic",
        help="Comma-separated list of ecosystems (js,python,rust,generic)",
    )
    ap.add_argument("--rounds", type=int, default=2)
    ap.add_argument("--edit-iters", type=int, default=2)
    ap.add_argument(
        "--scratch",
        type=Path,
        default=Path("target/field/performance"),
        help="Disposable scratch directory (kept <= 1 GiB)",
    )
    ap.add_argument("--jsonl-out", type=Path, default=None)
    ap.add_argument("--summary-out", type=Path, default=None)
    ap.add_argument("--skip-native", action="store_true")
    args = ap.parse_args(argv)

    ecosystems = [e.strip() for e in args.ecosystems.split(",") if e.strip()]
    for e in ecosystems:
        if e not in BUILDERS:
            ap.error(f"unknown ecosystem: {e}")

    if not ecosystems or args.rounds < 1 or args.edit_iters < 1:
        ap.error("select an ecosystem and positive round and edit counts")
    for label in (args.before_label, args.after_label):
        if not re.fullmatch(r"[A-Za-z0-9_.-]+", label) or label == "native":
            ap.error("invalid benchmark label")
    if args.after and args.before_label == args.after_label:
        ap.error("choose distinct before and after labels")
    before_bin = args.before.resolve()
    after_bin = args.after.resolve() if args.after else None
    scratch = args.scratch.resolve()
    scratch.mkdir(parents=True, exist_ok=True)
    base_env = dict(os.environ)

    all_records: list[dict[str, Any]] = []
    scratch_samples = [0]

    with tempfile.TemporaryDirectory(prefix="profile-", dir=scratch) as work:
        scratch = Path(work)
        for eco in ecosystems:
            for r in range(1, args.rounds + 1):
                variants: list[tuple[str, Path]] = [(args.before_label, before_bin)]
                if after_bin is not None:
                    if r % 2 == 1:
                        variants.append((args.after_label, after_bin))
                    else:
                        variants.insert(0, (args.after_label, after_bin))
                for idx, (label, binary) in enumerate(variants):
                    recs = run_ecosystem_trial(
                        eco,
                        label,
                        binary,
                        r,
                        scratch,
                        args.edit_iters,
                        base_env,
                        measure_native=(not args.skip_native and idx == 0),
                        scratch_samples=scratch_samples,
                    )
                    all_records.extend(recs)
                    if max(scratch_samples) > 1 << 30:
                        raise RuntimeError("trial scratch exceeds 1 GiB")

        summary = summarize(all_records)
        env_meta = {
            "os": platform.system().lower(),
            "arch": platform.machine(),
            "cpu_count": os.cpu_count(),
            "rounds": args.rounds,
            "edit_iters": args.edit_iters,
            "ecosystems": ecosystems,
            "before_label": args.before_label,
            "after_label": args.after_label if after_bin else None,
            "scratch_residual_bytes": dir_size_bytes(scratch),
            "peak_sampled_scratch_bytes": max(scratch_samples),
            "before_sha256": hashlib.sha256(before_bin.read_bytes()).hexdigest(),
            "after_sha256": hashlib.sha256(after_bin.read_bytes()).hexdigest() if after_bin else None,
        }
        report = {"meta": env_meta, "summary": summary}

    if args.jsonl_out:
        args.jsonl_out.parent.mkdir(parents=True, exist_ok=True)
        with args.jsonl_out.open("w", encoding="utf-8") as fh:
            for rec in all_records:
                fh.write(json.dumps(rec, sort_keys=True) + "\n")
    if args.summary_out:
        args.summary_out.parent.mkdir(parents=True, exist_ok=True)
        args.summary_out.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")

    # Compact console table
    print(f"Environment: {env_meta['os']}/{env_meta['arch']} ({env_meta['cpu_count']} CPUs), rounds={args.rounds}")
    for eco in ecosystems:
        print(f"\n=== {eco.upper()} ===")
        for scen, vars_map in summary.get(eco, {}).items():
            parts = []
            for var, st in vars_map.items():
                p = st.get("median_phases_ms", {})
                p_str = ""
                if p:
                    p_bits = [f"{k.replace('_ms','')}={v}" for k, v in p.items()]
                    p_str = " [" + ", ".join(p_bits) + "]"
                parts.append(f"{var}: {st['median_wall_ms']}ms (cpu {st['median_cpu_ms']}ms){p_str}")
            print(f"  {scen:28s} | " + " ; ".join(parts))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
