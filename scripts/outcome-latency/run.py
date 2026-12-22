#!/usr/bin/env python3
"""Reproducible incremental verification latency benchmark & budget checker.

Profiles real incremental verification across all five pipeline stages:
  1. CLI discovery (`describe`, `deps`, `owners`, `impact`)
  2. Analysis & planning (`load_and_analyze_ms`, `Scope::plan` + `Demand::collect`)
  3. Staging (`materialize_ms`, `restore_ms`)
  4. Execution (`run_ms`, `capture_ms`, `save_ms`, `teardown_ms`)
  5. Cache verification & reporting (`post_and_cache_ms = wall - load_analyze - action_sum`)

Workloads:
  Offline (`--mode offline`, default — zero network):
    - `offline_openapi_npm`: OpenAPI -> JS/TS-shaped `npm_workspace` scoped generator
      + consumer UI edit loop with warm-sandbox reuse, untracked output hygiene,
      breaking edit detection, and cold/hermetic parity.
    - `rust_multicrate`: 11-crate Rust `cargo_workspace` (10 libs × 12 modules + app)
      clean, warm leaf edits, cached repeat, cached repeat + `--receipt`, and fault/recovery.
    - `multipkg_discovery`: 40-package multi-target workspace measuring single-target
      closure discovery (`describe`, `deps`), `owners`, `impact`, full verify, and
      affected 5-package incremental edit verify.

  Opt-in Live (`--mode live` — includes all offline workloads PLUS real upstream):
    - `fastapi_openapi_ts`: Real digest-pinned upstream
      `fastapi/full-stack-fastapi-template` 0.8.0 (311 npm packages, `@hey-api/openapi-ts`
      + `tsc -p tsconfig.build.json`) from `scripts/next-incremental/`, comparing baseline
      (`target/outcomes/before/anneal`) against candidate (`target/debug/anneal`) across
      `clean`, `ui_edit_1`, `ui_edit_2`, `ui_edit_3`, `ui_breaking`, `repeat`,
      `config_edit`, `contract_edit`, `after_cold`, and `native_parity`.

  Offline Replay (`--replay PATH` — no Anneal binary or network):
    - Validates recorded sanitized JSONL evidence against explicit configurable budgets.

The default scratch budget is 890 MiB under `target/outcomes/latency`
with isolated per-stage `ANNEAL_STORE_DIR=local` and purged on exit.
"""

from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import os
import platform
import re
import shutil
import stat
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_BEFORE = ROOT / "target" / "outcomes" / "before" / "anneal"
DEFAULT_AFTER = ROOT / "target" / "debug" / "anneal"
DEFAULT_SCRATCH = ROOT / "target" / "outcomes" / "latency"
DEFAULT_BUDGETS = Path(__file__).resolve().parent / "budgets.json"
DEFAULT_OUT = ROOT / "docs" / "benchmarks" / "outcome-latency.jsonl"
DEFAULT_SUMMARY_OUT = ROOT / "docs" / "benchmarks" / "outcome-latency-summary.json"

FORBIDDEN_PATH_RE = re.compile(
    r"(/Users/[^\s\"']+|/home/[^\s\"']+|/nix/store/[^\s\"']+|/private/tmp/[^\s\"']+|/tmp/[^\s\"']+)"
)

DURATION_TOKEN_RE = re.compile(r"^([0-9]+(?:\.[0-9]+)?)(ns|µs|us|ms|s)$")
FRONTEND_RE = re.compile(r"^timing\s+load and analyze\s+([0-9.]+(?:ns|µs|us|ms|s))\s*$")
ACTION_TIMING_RE = re.compile(
    r"^timing\s+(.+?)\s+total\s+(\S+)\s+materialize\s+(\S+)\s+restore\s+(\S+)\s+"
    r"run\s+(\S+)\s+capture\s+(\S+)\s+save\s+(\S+)\s+teardown\s+(\S+)\s*$"
)
SUMMARY_LINE_RE = re.compile(
    r"(?:passed|FAILED|partial pass|INCOMPLETE).*?(\d+)\s+executed,\s+(\d+)\s+skipped,\s+"
    r"(\d+)\s+local hits,\s+(\d+)\s+remote hits"
)


def parse_duration_ms(token: str) -> float:
    m = DURATION_TOKEN_RE.match(token.strip())
    if not m:
        raise ValueError(f"unrecognized duration token: {token!r}")
    val = float(m.group(1))
    unit = m.group(2)
    if unit == "ns":
        return round(val / 1_000_000.0, 4)
    if unit in ("µs", "us"):
        return round(val / 1_000.0, 4)
    if unit == "ms":
        return round(val, 3)
    if unit == "s":
        return round(val * 1000.0, 3)
    raise ValueError(f"unsupported duration unit: {unit!r}")


def parse_verbose_timings(stdout: str) -> dict[str, Any]:
    """Parse `anneal verify -v` phase timings into structured millisecond records."""
    load_analyze_ms: float | None = None
    actions: list[dict[str, Any]] = []
    summary: dict[str, int] | None = None

    for raw_line in stdout.splitlines():
        line = raw_line.strip()
        fm = FRONTEND_RE.match(line)
        if fm:
            load_analyze_ms = parse_duration_ms(fm.group(1))
            continue
        am = ACTION_TIMING_RE.match(line)
        if am:
            actions.append(
                {
                    "action": am.group(1),
                    "total_ms": parse_duration_ms(am.group(2)),
                    "materialize_ms": parse_duration_ms(am.group(3)),
                    "restore_ms": parse_duration_ms(am.group(4)),
                    "run_ms": parse_duration_ms(am.group(5)),
                    "capture_ms": parse_duration_ms(am.group(6)),
                    "save_ms": parse_duration_ms(am.group(7)),
                    "teardown_ms": parse_duration_ms(am.group(8)),
                }
            )
            continue
        sm = SUMMARY_LINE_RE.search(line)
        if sm:
            summary = {
                "executed": int(sm.group(1)),
                "skipped": int(sm.group(2)),
                "local_hits": int(sm.group(3)),
                "remote_hits": int(sm.group(4)),
            }

    return {
        "load_analyze_ms": load_analyze_ms,
        "actions": actions,
        "summary": summary,
    }


def load_budgets(path: Path, overrides: list[str] | None = None) -> dict[str, Any]:
    data = json.loads(path.read_text(encoding="utf-8"))
    budgets = dict(data.get("budgets", {}))
    # Environment overrides: ANNEAL_LATENCY_BUDGET_<UPPER_KEY>=<number>
    for key in list(budgets.keys()):
        env_key = f"ANNEAL_LATENCY_BUDGET_{key.upper()}"
        if env_key in os.environ:
            budgets[key] = _parse_num(os.environ[env_key], env_key)
    if "ANNEAL_LATENCY_MAX_SCRATCH_MIB" in os.environ:
        data["max_scratch_mib"] = _parse_num(
            os.environ["ANNEAL_LATENCY_MAX_SCRATCH_MIB"], "ANNEAL_LATENCY_MAX_SCRATCH_MIB"
        )
    for item in overrides or []:
        if "=" not in item:
            raise ValueError(f"invalid --budget {item!r}: expected key=value")
        k, v = item.split("=", 1)
        k = k.strip()
        if k == "max_scratch_mib":
            data["max_scratch_mib"] = _parse_num(v, k)
        elif k in budgets:
            budgets[k] = _parse_num(v, k)
        else:
            raise ValueError(f"unknown budget key {k!r}; valid keys: {sorted(budgets.keys())}")
    data["budgets"] = budgets
    return data


def _parse_num(raw: str, name: str) -> int | float:
    raw = raw.strip()
    try:
        return int(raw) if raw.isdigit() else float(raw)
    except ValueError as exc:
        raise ValueError(f"invalid numeric value for budget {name}: {raw!r}") from exc


def assert_sanitized(obj: Any, context: str = "record") -> None:
    text = json.dumps(obj, sort_keys=True)
    m = FORBIDDEN_PATH_RE.search(text)
    if m:
        raise AssertionError(f"unsanitized host/store path {m.group(0)!r} found in {context}")


def dir_size_bytes(path: Path) -> int:
    total = 0
    if not path.exists():
        return 0
    for root, _dirs, files in os.walk(path):
        for name in files:
            fp = Path(root) / name
            try:
                st = fp.lstat()
                if stat.S_ISREG(st.st_mode):
                    total += st.st_size
            except OSError:
                pass
    return total


def track_scratch(scratch: Path, peak_bytes: int, max_mib: float) -> int:
    cur = dir_size_bytes(scratch)
    peak = max(peak_bytes, cur)
    mib = peak / (1024 * 1024)
    if mib >= max_mib:
        raise RuntimeError(f"scratch footprint {mib:.1f} MiB reached cap {max_mib:.1f} MiB")
    return peak


def clean_anneal_env(base_env: dict[str, str], work: Path) -> dict[str, str]:
    env = {
        k: v
        for k, v in base_env.items()
        if not k.startswith(("ANNEAL_STORE_", "ANNEAL_REMOTE_", "ANNEAL_HOST_", "GIT_"))
    }
    git_bin = shutil.which("git", path=env.get("PATH"))
    if git_bin:
        git_dir = str(Path(git_bin).resolve().parent)
        env["PATH"] = git_dir + os.pathsep + env.get("PATH", "")
    env["ANNEAL_STORE_DIR"] = "local"
    env["XDG_CONFIG_HOME"] = str(work / ".anneal" / "user")
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    return env


def run_cmd(
    cmd: list[str], cwd: Path, env: dict[str, str], timeout: int = 900
) -> tuple[subprocess.CompletedProcess[str], float]:
    t0 = time.monotonic()
    proc = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True, timeout=timeout)
    return proc, round((time.monotonic() - t0) * 1000.0, 2)


def git_init_commit(work: Path, env: dict[str, str]) -> None:
    subprocess.run(["git", "init", "-q", "-b", "main"], cwd=work, env=env, check=True)
    subprocess.run(["git", "add", "-A"], cwd=work, env=env, check=True)
    subprocess.run(
        [
            "git",
            "-c",
            "user.name=Anneal Latency Bench",
            "-c",
            "user.email=outcome-latency@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "gc.auto=0",
            "commit",
            "-qm",
            "seed",
        ],
        cwd=work,
        env=env,
        check=True,
    )


def verify_phase(
    anneal_bin: Path,
    work: Path,
    env: dict[str, str],
    extra_args: list[str],
    expected_exit: int = 0,
) -> dict[str, Any]:
    cmd = [str(anneal_bin), "verify", "-v"] + extra_args
    proc, wall_ms = run_cmd(cmd, cwd=work, env=env, timeout=900)
    if proc.returncode != expected_exit:
        raise RuntimeError(
            f"verify {extra_args} expected exit {expected_exit}, got {proc.returncode}:\n"
            f"stdout:\n{proc.stdout[-1200:]}\nstderr:\n{proc.stderr[-1200:]}"
        )
    parsed = parse_verbose_timings(proc.stdout)
    la = parsed["load_analyze_ms"] or 0.0
    max_action_ms = max((a["total_ms"] for a in parsed["actions"]), default=0.0)
    sum_mat_ms = round(sum(a["materialize_ms"] for a in parsed["actions"]), 3)
    sum_run_ms = round(sum(a["run_ms"] for a in parsed["actions"]), 3)
    sum_teardown_ms = round(sum(a["teardown_ms"] for a in parsed["actions"]), 3)
    post_and_cache_ms = round(max(0.0, wall_ms - la - max_action_ms), 2)
    return {
        "exit": proc.returncode,
        "wall_ms": wall_ms,
        "load_analyze_ms": parsed["load_analyze_ms"],
        "max_action_total_ms": round(max_action_ms, 2),
        "sum_materialize_ms": sum_mat_ms,
        "sum_run_ms": sum_run_ms,
        "sum_teardown_ms": sum_teardown_ms,
        "post_and_cache_ms": post_and_cache_ms,
        "summary": parsed["summary"],
        "actions": parsed["actions"],
    }


def check_sibling_wrapper(anneal_bin: Path) -> bool:
    wrapper = anneal_bin.parent / "anneal-rustc-wrapper"
    return wrapper.is_file() and os.access(wrapper, os.X_OK)


# ---------------------------------------------------------------------------
# Workload 1 (Offline): OpenAPI -> JS/TS-shaped npm_workspace edit loop
# ---------------------------------------------------------------------------
def run_offline_openapi_npm(
    series: str,
    anneal_bin: Path,
    scratch: Path,
    base_env: dict[str, str],
    max_scratch_mib: float,
) -> tuple[list[dict[str, Any]], float]:
    work = scratch / f"offline-openapi-{series}"
    shutil.rmtree(work, ignore_errors=True)
    work.mkdir(parents=True)
    env = clean_anneal_env(base_env, work)
    peak = 0
    recs: list[dict[str, Any]] = []
    try:
        (work / ".gitignore").write_text(".anneal/\n/frontend/src/client/\n/frontend/node_modules/\n")
        (work / "anneal.toml").write_text(
            '[[materialize]]\ntarget = "//frontend:app"\n\n'
            '[[verify.required]]\ntarget = "//frontend:app"\nkind = "check"\nwhen = ["//backend:openapi"]\n'
        )
        (work / "backend").mkdir()
        (work / "backend/schema.json").write_text(json.dumps({"fields": ["id", "title", "description"]}))
        (work / "backend/BUILD").write_text(
            'genrule(\n    name = "openapi",\n    srcs = ["schema.json"],\n    outs = ["openapi.json"],\n'
            '    cmd = "cp schema.json openapi.json",\n    deterministic = True,\n)\n'
        )
        fe = work / "frontend"
        (fe / "src/components").mkdir(parents=True)
        (fe / "package.json").write_text(
            json.dumps(
                {
                    "name": "frontend",
                    "private": True,
                    "version": "1.0.0",
                    "type": "module",
                    "scripts": {
                        "generate-client": "node gen.mjs",
                        "typecheck": "node check.mjs",
                    },
                },
                indent=2,
            )
            + "\n"
        )
        (fe / "package-lock.json").write_text(
            json.dumps(
                {
                    "name": "frontend",
                    "version": "1.0.0",
                    "lockfileVersion": 3,
                    "packages": {"": {"name": "frontend", "version": "1.0.0"}},
                },
                indent=2,
            )
            + "\n"
        )
        (fe / "openapi-ts.config.mjs").write_text("export default { outDir: 'src/client' };\n")
        (fe / "gen.mjs").write_text(
            "import fs from 'node:fs';\nimport cfg from './openapi-ts.config.mjs';\n"
            "const spec = JSON.parse(fs.readFileSync('openapi.json', 'utf8'));\n"
            "fs.mkdirSync(cfg.outDir, { recursive: true });\n"
            "fs.writeFileSync(cfg.outDir + '/types.mjs', `export const FIELDS = ${JSON.stringify(spec.fields)};\\n`);\n"
        )
        # Seed 80 realistic UI modules so staging/analysis overhead is nontrivial offline.
        imports = []
        checks = []
        for i in range(80):
            (fe / f"src/components/Comp{i:02d}.mjs").write_text(
                f"export const COMP_{i:02d} = {{ label: 'Comp {i:02d} v1', fields: ['id', 'title'] }};\n"
            )
            imports.append(f"import {{ COMP_{i:02d} }} from './src/components/Comp{i:02d}.mjs';")
            checks.append(f"COMP_{i:02d}")
        (fe / "check.mjs").write_text(
            "import { FIELDS } from './src/client/types.mjs';\n"
            + "\n".join(imports)
            + f"\nfor (const c of [{', '.join(checks)}]) {{\n"
            "  for (const f of c.fields) {\n"
            "    if (!FIELDS.includes(f)) { console.error('missing field ' + f); process.exit(1); }\n"
            "  }\n}\n"
        )
        (fe / "BUILD").write_text(
            'npm_workspace(\n    name = "client",\n    srcs = ["openapi-ts.config.mjs", "gen.mjs"],\n'
            '    data = {"//backend:openapi": "openapi.json"},\n'
            '    scripts = {"generate-client": {"kind": "build", "output_dirs": ["src/client"], "deterministic": True}},\n)\n\n'
            'npm_workspace(\n    name = "app",\n    node_modules = "//frontend:client[env]",\n'
            '    data = {"//frontend:client": "src/client"},\n'
            '    scripts = {"typecheck": {"kind": "build", "deterministic": True}},\n)\n'
        )
        git_init_commit(work, env)

        recs.append(
            {
                "record_type": "phase",
                "workload": "offline_openapi_npm",
                "series": series,
                "phase": "clean",
                **verify_phase(anneal_bin, work, env, ["--full"], 0),
            }
        )
        run_cmd([str(anneal_bin), "setup"], cwd=work, env=env)

        for idx, phase in enumerate(["ui_edit_1", "ui_edit_2", "ui_edit_3"], start=1):
            target = fe / f"src/components/Comp{idx:02d}.mjs"
            target.write_text(
                f"export const COMP_{idx:02d} = {{ label: 'Comp {idx:02d} edit {idx}', fields: ['id', 'title'] }};\n"
            )
            recs.append(
                {
                    "record_type": "phase",
                    "workload": "offline_openapi_npm",
                    "series": series,
                    "phase": phase,
                    **verify_phase(anneal_bin, work, env, [], 0),
                }
            )

        # Breaking UI edit
        (fe / "src/components/Comp01.mjs").write_text(
            "export const COMP_01 = { label: 'broken', fields: ['id', 'nonexistent'] };\n"
        )
        recs.append(
            {
                "record_type": "phase",
                "workload": "offline_openapi_npm",
                "series": series,
                "phase": "ui_breaking",
                **verify_phase(anneal_bin, work, env, [], 1),
            }
        )
        # Restore & repeat
        (fe / "src/components/Comp01.mjs").write_text(
            "export const COMP_01 = { label: 'Comp 01 edit 1', fields: ['id', 'title'] };\n"
        )
        recs.append(
            {
                "record_type": "phase",
                "workload": "offline_openapi_npm",
                "series": series,
                "phase": "repeat",
                **verify_phase(anneal_bin, work, env, [], 0),
            }
        )
        peak = track_scratch(scratch, peak, max_scratch_mib)
    finally:
        shutil.rmtree(work, ignore_errors=True)
    return recs, round(peak / (1024 * 1024), 1)


# ---------------------------------------------------------------------------
# Workload 2 (Offline): Multi-crate Rust cargo_workspace edit loop
# ---------------------------------------------------------------------------
def run_rust_multicrate(
    series: str,
    anneal_bin: Path,
    scratch: Path,
    base_env: dict[str, str],
    max_scratch_mib: float,
) -> tuple[list[dict[str, Any]], float]:
    work = scratch / f"rust-multicrate-{series}"
    shutil.rmtree(work, ignore_errors=True)
    work.mkdir(parents=True)
    env = clean_anneal_env(base_env, work)
    peak = 0
    recs: list[dict[str, Any]] = []
    try:
        (work / ".gitignore").write_text(".anneal/\ntarget/\n")
        crates = [f"lib_{i:02d}" for i in range(10)]
        members = ", ".join(f'"crates/{c}"' for c in crates + ["app"])
        (work / "Cargo.toml").write_text(f'[workspace]\nresolver = "2"\nmembers = [{members}]\n')
        for idx, c in enumerate(crates):
            cdir = work / "crates" / c / "src"
            cdir.mkdir(parents=True)
            (work / "crates" / c / "Cargo.toml").write_text(
                f'[package]\nname = "{c}"\nversion = "0.1.0"\nedition = "2021"\n'
            )
            mods = []
            for m in range(12):
                (cdir / f"m_{m:02d}.rs").write_text(
                    f"pub fn f_{m}(x: u64) -> u64 {{ x.wrapping_add({idx * 100 + m}) }}\n"
                )
                mods.append(f"pub mod m_{m:02d};")
            (cdir / "lib.rs").write_text(
                "\n".join(mods) + "\npub fn sum(x: u64) -> u64 { m_00::f_0(x) + m_11::f_11(x) }\n"
            )
        adir = work / "crates" / "app" / "src"
        adir.mkdir(parents=True)
        deps = "\n".join(f'{c} = {{ path = "../{c}" }}' for c in crates)
        (work / "crates" / "app" / "Cargo.toml").write_text(
            f'[package]\nname = "app"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\n{deps}\n'
        )
        calls = " + ".join(f"{c}::sum(x)" for c in crates)
        base_app_rs = (
            f"pub fn total(x: u64) -> u64 {{ {calls} }}\n"
            "#[cfg(test)]\nmod tests {\n    #[test]\n    fn checks_total() { assert!(super::total(1) > 0); }\n}\n"
        )
        (adir / "lib.rs").write_text(base_app_rs)
        subprocess.run(["cargo", "generate-lockfile", "--offline"], cwd=work, env=env, check=True)
        (work / "BUILD.anneal").write_text('cargo_workspace(name = "ws")\n')
        git_init_commit(work, env)

        recs.append(
            {
                "record_type": "phase",
                "workload": "rust_multicrate",
                "series": series,
                "phase": "clean",
                **verify_phase(anneal_bin, work, env, ["--full"], 0),
            }
        )
        (adir / "lib.rs").write_text(base_app_rs + "// warm edit 1\n")
        recs.append(
            {
                "record_type": "phase",
                "workload": "rust_multicrate",
                "series": series,
                "phase": "edit_1",
                **verify_phase(anneal_bin, work, env, [], 0),
            }
        )
        (adir / "lib.rs").write_text(base_app_rs + "// warm edit 2\n")
        recs.append(
            {
                "record_type": "phase",
                "workload": "rust_multicrate",
                "series": series,
                "phase": "edit_2",
                **verify_phase(anneal_bin, work, env, [], 0),
            }
        )
        recs.append(
            {
                "record_type": "phase",
                "workload": "rust_multicrate",
                "series": series,
                "phase": "repeat",
                **verify_phase(anneal_bin, work, env, [], 0),
            }
        )
        rcpt = work / ".anneal" / "bench-receipt.json"
        recs.append(
            {
                "record_type": "phase",
                "workload": "rust_multicrate",
                "series": series,
                "phase": "repeat_receipt",
                **verify_phase(anneal_bin, work, env, ["--receipt", str(rcpt)], 0),
            }
        )
        # Verify receipt freshness state is "current"
        rcpt_doc = json.loads(rcpt.read_text(encoding="utf-8"))
        if rcpt_doc["freshness"]["state"] != "current":
            raise AssertionError(f"rust receipt freshness not current: {rcpt_doc['freshness']}")
        peak = track_scratch(scratch, peak, max_scratch_mib)
    finally:
        shutil.rmtree(work, ignore_errors=True)
    return recs, round(peak / (1024 * 1024), 1)


# ---------------------------------------------------------------------------
# Workload 3 (Offline): 40-package CLI discovery + incremental edit loop
# ---------------------------------------------------------------------------
def run_multipkg_discovery(
    series: str,
    anneal_bin: Path,
    scratch: Path,
    base_env: dict[str, str],
    max_scratch_mib: float,
) -> tuple[list[dict[str, Any]], float]:
    work = scratch / f"multipkg-{series}"
    shutil.rmtree(work, ignore_errors=True)
    work.mkdir(parents=True)
    env = clean_anneal_env(base_env, work)
    peak = 0
    recs: list[dict[str, Any]] = []
    try:
        (work / ".gitignore").write_text(".anneal/\n")
        for i in range(40):
            pdir = work / f"pkgs/p_{i:02d}"
            pdir.mkdir(parents=True)
            (pdir / "src.txt").write_text(f"pkg {i} v1\n")
            (pdir / "check.sh").write_text(
                f"#!/bin/sh\ngrep -q 'pkg {i}' out.txt\nprintf 'TAP version 13\\n1..1\\nok 1 - p{i}\\n'\n"
            )
            dep_line = (
                f'deps = {{"//pkgs/p_{i-1:02d}:build": "prev.txt"}}, '
                if i > 0 and i % 5 != 0
                else ""
            )
            (pdir / "BUILD.anneal").write_text(
                f'genrule(name = "build", srcs = ["src.txt"], {dep_line}outs = ["out.txt"], '
                'cmd = "cat src.txt > out.txt", deterministic = True)\n'
                f'command_test(name = "test", srcs = ["check.sh"], '
                f'deps = {{"//pkgs/p_{i:02d}:build": "out.txt"}}, cmd = "sh check.sh", deterministic = True)\n'
            )
        git_init_commit(work, env)

        # CLI discovery commands (median of 3 runs)
        for name, args in [
            ("describe_single", ["describe", "//pkgs/p_00:test", "--json"]),
            ("deps_single", ["deps", "//pkgs/p_04:test", "--json"]),
            ("owners", ["owners", "pkgs/p_00/src.txt", "--json"]),
            ("impact", ["impact", "pkgs/p_00/src.txt", "--json"]),
        ]:
            samples = []
            for _ in range(3):
                p, ms = run_cmd([str(anneal_bin)] + args, cwd=work, env=env, timeout=120)
                if p.returncode != 0:
                    raise RuntimeError(f"discover {name} failed: {p.stderr}")
                samples.append(ms)
            recs.append(
                {
                    "record_type": "discover",
                    "workload": "multipkg_discovery",
                    "series": series,
                    "command": name,
                    "wall_ms": round(statistics.median(samples), 2),
                    "samples_ms": samples,
                }
            )

        recs.append(
            {
                "record_type": "phase",
                "workload": "multipkg_discovery",
                "series": series,
                "phase": "clean",
                **verify_phase(anneal_bin, work, env, ["--full"], 0),
            }
        )
        (work / "pkgs/p_00/src.txt").write_text("pkg 0 v2\n")
        recs.append(
            {
                "record_type": "phase",
                "workload": "multipkg_discovery",
                "series": series,
                "phase": "edit_1",
                **verify_phase(anneal_bin, work, env, [], 0),
            }
        )
        (work / "pkgs/p_00/src.txt").write_text("pkg 0 v3\n")
        recs.append(
            {
                "record_type": "phase",
                "workload": "multipkg_discovery",
                "series": series,
                "phase": "edit_2",
                **verify_phase(anneal_bin, work, env, [], 0),
            }
        )
        peak = track_scratch(scratch, peak, max_scratch_mib)
    finally:
        shutil.rmtree(work, ignore_errors=True)
    return recs, round(peak / (1024 * 1024), 1)


# ---------------------------------------------------------------------------
# Workload 4 (Opt-in Live): Real upstream FastAPI OpenAPI -> TypeScript loop
# ---------------------------------------------------------------------------
def _load_next_incremental():
    mod_path = ROOT / "scripts" / "next-incremental" / "run.py"
    spec = importlib.util.spec_from_file_location("next_incremental_run", mod_path)
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def run_live_fastapi_series(
    ni: Any,
    series: str,
    anneal_bin: Path,
    tar_path: Path,
    clean_openapi_bytes: bytes,
    compat_openapi_bytes: bytes,
    scratch: Path,
    base_env: dict[str, str],
    max_scratch_mib: float,
) -> tuple[list[dict[str, Any]], float]:
    work = scratch / f"fastapi-{series}"
    shutil.rmtree(work, ignore_errors=True)
    env = clean_anneal_env(base_env, work)
    peak = 0
    recs: list[dict[str, Any]] = []
    try:
        ni.prepare_checkout(tar_path, work, clean_openapi_bytes, env, scoped_srcs=True)
        add_item_clean = (work / "frontend/src/components/Items/AddItem.tsx").read_text(encoding="utf-8")
        client_dir = work / "frontend/src/client"

        # CLI discovery latency on real FastAPI checkout
        for name, args in [
            ("describe_single", ["describe", "//frontend:app", "--json"]),
            ("owners", ["owners", "frontend/src/components/Items/AddItem.tsx", "--json"]),
            ("impact", ["impact", "frontend/src/components/Items/AddItem.tsx", "--json"]),
        ]:
            p, ms = run_cmd([str(anneal_bin)] + args, cwd=work, env=env, timeout=120)
            if p.returncode != 0:
                raise RuntimeError(f"fastapi discover {name} failed: {p.stderr}")
            recs.append(
                {
                    "record_type": "discover",
                    "workload": "fastapi_openapi_ts",
                    "series": series,
                    "command": name,
                    "wall_ms": ms,
                }
            )

        phases = [
            "clean",
            "ui_edit_1",
            "ui_edit_2",
            "ui_edit_3",
            "ui_breaking",
            "repeat",
            "config_edit",
            "contract_edit",
        ]
        for phase in phases:
            if phase == "repeat":
                # Restore valid UI state from ui_edit_3 for clean warm repeat
                (work / "frontend/src/components/Items/AddItem.tsx").write_text(
                    ni.apply_edit(add_item_clean, ni.EDITS["ui_edit_1"]), encoding="utf-8"
                )
            elif phase == "config_edit":
                (work / "frontend/src/components/Items/AddItem.tsx").write_text(
                    add_item_clean, encoding="utf-8"
                )
                edit = ni.EDITS["config_edit"]
                tf = work / edit[0]
                tf.write_text(ni.apply_edit(tf.read_text(encoding="utf-8"), edit), encoding="utf-8")
            elif phase == "contract_edit":
                (work / "backend/openapi.schema.json").write_bytes(compat_openapi_bytes)
            else:
                edit = ni.EDITS.get(phase)
                if edit:
                    tf = work / edit[0]
                    if phase == "ui_breaking":
                        tf.write_text(ni.apply_edit(add_item_clean, edit), encoding="utf-8")
                    else:
                        tf.write_text(
                            ni.apply_edit(tf.read_text(encoding="utf-8"), edit), encoding="utf-8"
                        )

            expected_exit = 1 if phase == "ui_breaking" else 0
            extra = ["--full"] if phase == "clean" else []
            timing = verify_phase(anneal_bin, work, env, extra, expected_exit)
            print(
                f"[fastapi/{series}/{phase}] wall={timing['wall_ms']:.1f}ms "
                f"load={timing['load_analyze_ms']}ms mat={timing['sum_materialize_ms']:.1f}ms "
                f"run={timing['sum_run_ms']:.1f}ms td={timing['sum_teardown_ms']:.1f}ms",
                file=sys.stderr,
                flush=True,
            )

            # On repeat, run a second verify immediately so we measure the 0-executed cache-hit path
            if phase == "repeat":
                timing = verify_phase(anneal_bin, work, env, [], 0)

            if phase in ("clean", "contract_edit"):
                sp, _ = run_cmd([str(anneal_bin), "setup"], cwd=work, env=env, timeout=300)
                if sp.returncode != 0:
                    raise RuntimeError(f"fastapi {series}/{phase} setup failed: {sp.stderr}")

            client_sha, client_files = ni.tree_sha256(client_dir)
            openapi_sha = ni.export_anneal_openapi_sha(anneal_bin, work, env)
            peak = track_scratch(scratch, peak, max_scratch_mib)

            ran_names = [a["action"] for a in timing["actions"]]
            recs.append(
                {
                    "record_type": "phase",
                    "workload": "fastapi_openapi_ts",
                    "series": series,
                    "phase": phase,
                    "openapi_sha": openapi_sha,
                    "client_tree_sha": client_sha,
                    "client_file_count": client_files,
                    "executed_actions": ran_names,
                    **timing,
                }
            )
    finally:
        shutil.rmtree(work, ignore_errors=True)
    return recs, round(peak / (1024 * 1024), 1)


def compute_summary_and_check_budgets(
    records: list[dict[str, Any]],
    budget_cfg: dict[str, Any],
) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    budgets = budget_cfg["budgets"]
    max_scratch_mib = float(budget_cfg["max_scratch_mib"])

    meta = next(r for r in records if r["record_type"] == "metadata")
    phases = [r for r in records if r["record_type"] == "phase"]
    discovers = [r for r in records if r["record_type"] == "discover"]

    def by_key(workload: str, series: str) -> dict[str, dict[str, Any]]:
        return {
            r["phase"]: r
            for r in phases
            if r["workload"] == workload and r["series"] == series
        }

    def disc_by(workload: str, series: str) -> dict[str, dict[str, Any]]:
        return {
            r["command"]: r
            for r in discovers
            if r["workload"] == workload and r["series"] == series
        }

    checks: list[dict[str, Any]] = []

    def check_max(name: str, actual: float | int, limit: float | int) -> None:
        checks.append(
            {
                "budget": name,
                "op": "<=",
                "actual": round(actual, 3) if isinstance(actual, float) else actual,
                "limit": limit,
                "ok": actual <= limit,
            }
        )

    def check_min(name: str, actual: float | int, limit: float | int) -> None:
        checks.append(
            {
                "budget": name,
                "op": ">=",
                "actual": round(actual, 3) if isinstance(actual, float) else actual,
                "limit": limit,
                "ok": actual >= limit,
            }
        )

    check_max("max_scratch_mib", meta["peak_scratch_mib"], max_scratch_mib)

    workloads_summary: dict[str, Any] = {}

    # 1. FastAPI OpenAPI -> TS (if present in records)
    fa_b = by_key("fastapi_openapi_ts", "before")
    fa_a = by_key("fastapi_openapi_ts", "after")
    if fa_b and fa_a:
        warm_ui_phases = ["ui_edit_2", "ui_edit_3", "ui_breaking"]
        all_ui_phases = ["ui_edit_1", "ui_edit_2", "ui_edit_3", "ui_breaking"]
        b_warm_walls = [fa_b[p]["wall_ms"] for p in warm_ui_phases]
        a_warm_walls = [fa_a[p]["wall_ms"] for p in warm_ui_phases]
        b_all_walls = [fa_b[p]["wall_ms"] for p in all_ui_phases]
        a_all_walls = [fa_a[p]["wall_ms"] for p in all_ui_phases]
        a_warm_mats = [fa_a[p]["sum_materialize_ms"] for p in warm_ui_phases]
        a_warm_tds = [fa_a[p]["sum_teardown_ms"] for p in warm_ui_phases]
        b_warm_mats = [fa_b[p]["sum_materialize_ms"] for p in warm_ui_phases]
        b_warm_tds = [fa_b[p]["sum_teardown_ms"] for p in warm_ui_phases]
        b_warm_overheads = [max(0.0, fa_b[p]["wall_ms"] - fa_b[p]["sum_run_ms"]) for p in warm_ui_phases]
        a_warm_overheads = [max(0.0, fa_a[p]["wall_ms"] - fa_a[p]["sum_run_ms"]) for p in warm_ui_phases]
        b_warm_oh_med = round(statistics.median(b_warm_overheads), 1)
        a_warm_oh_med = round(statistics.median(a_warm_overheads), 1)
        oh_speedup = round(b_warm_oh_med / a_warm_oh_med, 2) if a_warm_oh_med > 0 else 0.0

        gen_runs_after = sum(
            1
            for p in all_ui_phases
            if "npm_workspace build //frontend:client generate-client" in fa_a[p].get("executed_actions", [])
        )
        b_warm_med = round(statistics.median(b_warm_walls), 1)
        a_warm_med = round(statistics.median(a_warm_walls), 1)
        warm_speedup = round(b_warm_med / a_warm_med, 2) if a_warm_med > 0 else 0.0
        b_all_med = round(statistics.median(b_all_walls), 1)
        a_all_med = round(statistics.median(a_all_walls), 1)
        all_speedup = round(b_all_med / a_all_med, 2) if a_all_med > 0 else 0.0

        # Soundness parity checks
        if fa_b["clean"]["client_tree_sha"] != fa_a["clean"]["client_tree_sha"]:
            raise AssertionError("FastAPI clean client_tree_sha mismatch between before and after")
        if fa_b["contract_edit"]["client_tree_sha"] != fa_a["contract_edit"]["client_tree_sha"]:
            raise AssertionError("FastAPI contract_edit client_tree_sha mismatch")
        if "npm_workspace build //frontend:client generate-client" not in fa_a["config_edit"]["executed_actions"]:
            raise AssertionError("FastAPI after config_edit failed to re-execute generate-client")
        if "npm_workspace build //frontend:client generate-client" not in fa_a["contract_edit"]["executed_actions"]:
            raise AssertionError("FastAPI after contract_edit failed to re-execute generate-client")

        fa_disc_a = disc_by("fastapi_openapi_ts", "after")
        max_disc = max((d["wall_ms"] for d in fa_disc_a.values()), default=0.0)

        check_max("fastapi_openapi_ts_ui_executions_max", gen_runs_after, budgets["fastapi_openapi_ts_ui_executions_max"])
        check_max("fastapi_ui_warm_materialize_max_ms", round(statistics.median(a_warm_mats), 1), budgets["fastapi_ui_warm_materialize_max_ms"])
        check_max("fastapi_ui_warm_teardown_max_ms", round(statistics.median(a_warm_tds), 1), budgets["fastapi_ui_warm_teardown_max_ms"])
        check_max("fastapi_ui_warm_overhead_max_ms", a_warm_oh_med, budgets["fastapi_ui_warm_overhead_max_ms"])
        check_min("fastapi_ui_warm_overhead_speedup_min_x", oh_speedup, budgets["fastapi_ui_warm_overhead_speedup_min_x"])
        check_max("fastapi_ui_warm_wall_max_ms", a_warm_med, budgets["fastapi_ui_warm_wall_max_ms"])
        check_min("fastapi_ui_warm_speedup_min_x", warm_speedup, budgets["fastapi_ui_warm_speedup_min_x"])
        check_max("fastapi_discover_max_ms", max_disc, budgets["fastapi_discover_max_ms"])

        workloads_summary["fastapi_openapi_ts"] = {
            "warm_ui_phases": warm_ui_phases,
            "before_warm_ui_median_wall_ms": b_warm_med,
            "after_warm_ui_median_wall_ms": a_warm_med,
            "warm_ui_speedup_x": warm_speedup,
            "before_warm_ui_median_overhead_ms": b_warm_oh_med,
            "after_warm_ui_median_overhead_ms": a_warm_oh_med,
            "warm_ui_overhead_speedup_x": oh_speedup,
            "before_all_ui_median_wall_ms": b_all_med,
            "after_all_ui_median_wall_ms": a_all_med,
            "all_ui_speedup_x": all_speedup,
            "before_warm_ui_median_materialize_ms": round(statistics.median(b_warm_mats), 1),
            "after_warm_ui_median_materialize_ms": round(statistics.median(a_warm_mats), 1),
            "before_warm_ui_median_teardown_ms": round(statistics.median(b_warm_tds), 1),
            "after_warm_ui_median_teardown_ms": round(statistics.median(a_warm_tds), 1),
            "before_repeat_wall_ms": fa_b["repeat"]["wall_ms"],
            "after_repeat_wall_ms": fa_a["repeat"]["wall_ms"],
            "after_openapi_ts_ui_executions": gen_runs_after,
            "client_tree_sha_clean_match": fa_b["clean"]["client_tree_sha"] == fa_a["clean"]["client_tree_sha"],
            "client_tree_sha_contract_match": fa_b["contract_edit"]["client_tree_sha"] == fa_a["contract_edit"]["client_tree_sha"],
            "per_phase": {
                p: {
                    "before_wall_ms": fa_b[p]["wall_ms"],
                    "after_wall_ms": fa_a[p]["wall_ms"],
                    "before_materialize_ms": fa_b[p]["sum_materialize_ms"],
                    "after_materialize_ms": fa_a[p]["sum_materialize_ms"],
                    "before_run_ms": fa_b[p]["sum_run_ms"],
                    "after_run_ms": fa_a[p]["sum_run_ms"],
                    "before_teardown_ms": fa_b[p]["sum_teardown_ms"],
                    "after_teardown_ms": fa_a[p]["sum_teardown_ms"],
                    "before_load_analyze_ms": fa_b[p]["load_analyze_ms"],
                    "after_load_analyze_ms": fa_a[p]["load_analyze_ms"],
                }
                for p in fa_a
                if p in fa_b
            },
        }

    # 2. Offline OpenAPI npm_workspace
    on_b = by_key("offline_openapi_npm", "before")
    on_a = by_key("offline_openapi_npm", "after")
    if on_b and on_a:
        warm_ps = ["ui_edit_2", "ui_edit_3"]
        gen_runs = sum(
            1
            for p in ["ui_edit_1", "ui_edit_2", "ui_edit_3", "ui_breaking"]
            if any(a["action"] == "npm_workspace build //frontend:client generate-client" for a in on_a[p]["actions"])
        )
        a_med_wall = round(statistics.median([on_a[p]["wall_ms"] for p in warm_ps]), 1)
        b_med_wall = round(statistics.median([on_b[p]["wall_ms"] for p in warm_ps]), 1)
        a_med_td = round(statistics.median([on_a[p]["sum_teardown_ms"] for p in warm_ps]), 2)
        check_max("offline_npm_openapi_gen_ui_executions_max", gen_runs, budgets["offline_npm_openapi_gen_ui_executions_max"])
        check_max("offline_npm_warm_teardown_max_ms", a_med_td, budgets["offline_npm_warm_teardown_max_ms"])
        check_max("offline_npm_warm_edit_wall_max_ms", a_med_wall, budgets["offline_npm_warm_edit_wall_max_ms"])
        workloads_summary["offline_openapi_npm"] = {
            "before_warm_ui_median_wall_ms": b_med_wall,
            "after_warm_ui_median_wall_ms": a_med_wall,
            "after_warm_ui_median_teardown_ms": a_med_td,
            "after_openapi_gen_ui_executions": gen_runs,
        }

    # 3. Multi-crate Rust
    ru_b = by_key("rust_multicrate", "before")
    ru_a = by_key("rust_multicrate", "after")
    if ru_b and ru_a:
        check_max("rust_warm_edit_frontend_max_ms", ru_a["edit_2"]["load_analyze_ms"] or 0.0, budgets["rust_warm_edit_frontend_max_ms"])
        check_max("rust_warm_edit_materialize_max_ms", ru_a["edit_2"]["sum_materialize_ms"], budgets["rust_warm_edit_materialize_max_ms"])
        check_max("rust_warm_edit_wall_max_ms", ru_a["edit_2"]["wall_ms"], budgets["rust_warm_edit_wall_max_ms"])
        check_max("rust_repeat_wall_max_ms", ru_a["repeat"]["wall_ms"], budgets["rust_repeat_wall_max_ms"])
        check_max("rust_repeat_receipt_wall_max_ms", ru_a["repeat_receipt"]["wall_ms"], budgets["rust_repeat_receipt_wall_max_ms"])
        workloads_summary["rust_multicrate"] = {
            "before_edit_2_wall_ms": ru_b["edit_2"]["wall_ms"],
            "after_edit_2_wall_ms": ru_a["edit_2"]["wall_ms"],
            "before_edit_2_load_analyze_ms": ru_b["edit_2"]["load_analyze_ms"],
            "after_edit_2_load_analyze_ms": ru_a["edit_2"]["load_analyze_ms"],
            "before_repeat_wall_ms": ru_b["repeat"]["wall_ms"],
            "after_repeat_wall_ms": ru_a["repeat"]["wall_ms"],
            "before_repeat_receipt_wall_ms": ru_b["repeat_receipt"]["wall_ms"],
            "after_repeat_receipt_wall_ms": ru_a["repeat_receipt"]["wall_ms"],
        }

    # 4. Multi-package discovery + edit
    mp_b = by_key("multipkg_discovery", "before")
    mp_a = by_key("multipkg_discovery", "after")
    mp_db = disc_by("multipkg_discovery", "before")
    mp_da = disc_by("multipkg_discovery", "after")
    if mp_b and mp_a and mp_db and mp_da:
        check_max("multipkg_describe_single_max_ms", mp_da["describe_single"]["wall_ms"], budgets["multipkg_describe_single_max_ms"])
        check_max("multipkg_deps_single_max_ms", mp_da["deps_single"]["wall_ms"], budgets["multipkg_deps_single_max_ms"])
        check_max("multipkg_verify_edit_frontend_max_ms", mp_a["edit_2"]["load_analyze_ms"] or 0.0, budgets["multipkg_verify_edit_frontend_max_ms"])
        check_max("multipkg_verify_edit_wall_max_ms", mp_a["edit_2"]["wall_ms"], budgets["multipkg_verify_edit_wall_max_ms"])
        workloads_summary["multipkg_discovery"] = {
            "before_describe_single_ms": mp_db["describe_single"]["wall_ms"],
            "after_describe_single_ms": mp_da["describe_single"]["wall_ms"],
            "before_deps_single_ms": mp_db["deps_single"]["wall_ms"],
            "after_deps_single_ms": mp_da["deps_single"]["wall_ms"],
            "before_edit_2_load_analyze_ms": mp_b["edit_2"]["load_analyze_ms"],
            "after_edit_2_load_analyze_ms": mp_a["edit_2"]["load_analyze_ms"],
            "before_edit_2_wall_ms": mp_b["edit_2"]["wall_ms"],
            "after_edit_2_wall_ms": mp_a["edit_2"]["wall_ms"],
        }

    all_ok = all(c["ok"] for c in checks)
    summary = {
        "record_type": "summary",
        "budget_profile": budget_cfg.get("profile", "custom"),
        "all_budgets_passed": all_ok,
        "budget_checks": checks,
        "workloads": workloads_summary,
    }
    return summary, checks


def main() -> int:
    parser = argparse.ArgumentParser(description="Outcome latency benchmark and budget checker")
    parser.add_argument("--mode", choices=["offline", "live"], default="offline")
    parser.add_argument("--before", type=Path, default=DEFAULT_BEFORE)
    parser.add_argument("--after", type=Path, default=DEFAULT_AFTER)
    parser.add_argument("--scratch", type=Path, default=DEFAULT_SCRATCH)
    parser.add_argument("--budgets", type=Path, default=DEFAULT_BUDGETS)
    parser.add_argument("--budget", action="append", default=[], help="Override budget key=value")
    parser.add_argument("--out", type=Path, default=None, help="Write sanitized JSONL records")
    parser.add_argument("--summary-out", type=Path, default=None, help="Write sanitized summary JSON")
    parser.add_argument("--replay", type=Path, default=None, help="Replay and validate JSONL offline")
    args = parser.parse_args()

    budget_cfg = load_budgets(args.budgets, args.budget)

    if args.replay is not None:
        raw_lines = [l for l in args.replay.read_text(encoding="utf-8").splitlines() if l.strip()]
        records = [json.loads(l) for l in raw_lines]
        for idx, rec in enumerate(records):
            assert_sanitized(rec, f"{args.replay.name}:{idx + 1}")
        summary, checks = compute_summary_and_check_budgets(records, budget_cfg)
        print(json.dumps(summary, indent=2, sort_keys=True))
        return 0 if summary["all_budgets_passed"] else 1

    before_bin = args.before.resolve()
    after_bin = args.after.resolve()
    for label, b in [("before", before_bin), ("after", after_bin)]:
        if not b.is_file():
            raise SystemExit(f"missing {label} binary: {b}")

    scratch = args.scratch.resolve()
    max_mib = float(budget_cfg["max_scratch_mib"])
    base_env = dict(os.environ)

    node_ver = subprocess.run(["node", "--version"], capture_output=True, text=True).stdout.strip()
    py_ver = subprocess.run(["python3", "--version"], capture_output=True, text=True).stdout.strip()
    rustc_ver = subprocess.run(["rustc", "--version"], capture_output=True, text=True).stdout.strip()

    records: list[dict[str, Any]] = []
    peaks: dict[str, float] = {}

    scratch.mkdir(parents=True, exist_ok=True)
    scratch = Path(tempfile.mkdtemp(prefix="latency-", dir=scratch))
    try:
        # Run offline workloads for both before and after
        for series, binary in [("before", before_bin), ("after", after_bin)]:
            r_npm, p_npm = run_offline_openapi_npm(series, binary, scratch, base_env, max_mib)
            records.extend(r_npm)
            peaks[f"offline_openapi_npm_{series}"] = p_npm

            r_rust, p_rust = run_rust_multicrate(series, binary, scratch, base_env, max_mib)
            records.extend(r_rust)
            peaks[f"rust_multicrate_{series}"] = p_rust

            r_mp, p_mp = run_multipkg_discovery(series, binary, scratch, base_env, max_mib)
            records.extend(r_mp)
            peaks[f"multipkg_discovery_{series}"] = p_mp

        if args.mode == "live":
            ni = _load_next_incremental()
            tar_path = ni.fetch_upstream_tarball(after_bin, scratch, base_env)
            py_patch = ni.extract_py313_lock_patch()
            clean_bytes, compat_bytes, exp_mib = ni.export_real_openapi_schemas(
                tar_path, py_patch, scratch, base_env
            )
            peaks["fastapi_export_openapi"] = exp_mib

            for series, binary in [("before", before_bin), ("after", after_bin)]:
                r_fa, p_fa = run_live_fastapi_series(
                    ni,
                    series,
                    binary,
                    tar_path,
                    clean_bytes,
                    compat_bytes,
                    scratch,
                    base_env,
                    max_mib,
                )
                records.extend(r_fa)
                peaks[f"fastapi_openapi_ts_{series}"] = p_fa
    finally:
        shutil.rmtree(scratch, ignore_errors=True)

    meta = {
        "record_type": "metadata",
        "mode": args.mode,
        "platform": f"{platform.system().lower()}-{platform.machine().lower()}",
        "cpu_count": os.cpu_count(),
        "node_version": node_ver,
        "python_version": py_ver,
        "rustc_version": rustc_ver,
        "before_has_sibling_rustc_wrapper": check_sibling_wrapper(before_bin),
        "after_has_sibling_rustc_wrapper": check_sibling_wrapper(after_bin),
        "scratch_cap_mib": max_mib,
        "peak_scratch_mib": max(peaks.values(), default=0.0),
        "peak_scratch_by_stage_mib": peaks,
    }
    all_records = [meta] + records
    summary, _ = compute_summary_and_check_budgets(all_records, budget_cfg)
    all_records.append(summary)

    for idx, rec in enumerate(all_records):
        assert_sanitized(rec, f"emitted:{idx}")

    if args.out:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        with args.out.open("w", encoding="utf-8") as fh:
            for rec in all_records:
                fh.write(json.dumps(rec, sort_keys=True) + "\n")
    if args.summary_out:
        args.summary_out.parent.mkdir(parents=True, exist_ok=True)
        args.summary_out.write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n", encoding="utf-8")

    print(json.dumps(summary, indent=2, sort_keys=True))
    return 0 if summary["all_budgets_passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
