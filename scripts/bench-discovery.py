#!/usr/bin/env python3
"""Paired before/after discovery, audit, coverage, plan, and cached-verify benchmark.

Runs isolated copies of examples/polyglot and examples/api-client (never
modifying examples/) plus synthetic scale workspaces to measure wall-clock
time, git subprocess counts, and JSON output parity between two Anneal
binaries. Interleaves before/after executions with alternating round order to
reduce bias from host contention.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any


VOLATILE_KEYS = {
    "duration_ms",
    "elapsed_ms",
    "wall_ms",
    "frontend_ms",
    "timestamp",
    "recorded_at",
    "started_at",
    "finished_at",
    "run_id",
}


def scrub_volatile(obj: Any, parent_key: str | None = None) -> Any:
    if isinstance(obj, dict):
        return {
            k: scrub_volatile(v, k)
            for k, v in obj.items()
            if k not in VOLATILE_KEYS and not (parent_key == "run" and k == "id")
        }
    if isinstance(obj, list):
        return [scrub_volatile(x, parent_key) for x in obj]
    return obj


def git_ok(cwd: Path, args: list[str]) -> None:
    subprocess.run(
        [
            "git",
            "-c",
            "user.email=bench@anneal.local",
            "-c",
            "user.name=bench",
            "-c",
            "commit.gpgsign=false",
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


def write_file(root: Path, rel: str, contents: str) -> None:
    path = root / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(contents, encoding="utf-8")


def setup_scale_audit(dst: Path) -> None:
    gitignore = [".anneal/"]
    gen_rules = []
    dep_entries = []
    for i in range(32):
        gen_rules.append(
            f'genrule(name = "g{i}", cmd = "echo ok > $OUT", outs = ["f{i}.txt"])'
        )
        dep_entries.append(f'"//gen:g{i}": "gen/f{i}.txt"')
        if i < 24:
            gitignore.append(f"/app/gen/f{i}.txt")
    write_file(dst, ".gitignore", "\n".join(gitignore) + "\n")
    write_file(dst, "anneal.toml", '[[materialize]]\ntarget = "//app:app"\n')
    write_file(dst, "gen/BUILD.anneal", "\n".join(gen_rules) + "\n")
    write_file(
        dst,
        "app/BUILD.anneal",
        'genrule(\n  name = "app",\n  deps = {\n    '
        + ",\n    ".join(dep_entries)
        + '\n  },\n  cmd = "echo ok > $OUT",\n  outs = ["out.txt"],\n)\n',
    )
    for i in range(400):
        pkg_dir = f"app/src/mod_{i // 20:02d}"
        write_file(dst, f"{pkg_dir}/file_{i:03d}.rs", f"pub fn f_{i}() -> usize {{ {i} }}\n")
    init_git(dst)


def setup_scale_coverage(dst: Path) -> None:
    # Python workspace with large (~5 MiB) coverage.json
    py = dst / "py"
    write_file(py, "pyproject.toml", '[tool.pytest.ini_options]\ntestpaths = ["tests"]\n')
    # Keep this fixture focused on historical coverage, independent of missing-lock guidance.
    write_file(py, "uv.lock", "version = 1\n")
    write_file(py, "src/pkg/calc.py", "def add(a, b):\n    return a + b\n")
    write_file(py, "tests/test_calc.py", "def test_add(): pass\n")
    write_file(py, "tests/test_hit.py", "def test_hit(): pass\n")
    for i in range(120):
        write_file(py, f"tests/sub_{i // 20:02d}/test_m{i:03d}.py", "def test_m(): pass\n")
    files_map = {}
    sample_ctx = {str(ln): ["tests/test_calc.py::test_add"] for ln in range(1, 21)}
    for i in range(6000):
        files_map[f"src/pkg/unused_{i:04d}.py"] = {"contexts": sample_ctx}
    files_map["src/pkg/calc.py"] = {
        "contexts": {"2": ["tests/test_hit.py::test_hit"]}
    }
    write_file(py, "coverage.json", json.dumps({"files": files_map}))

    # JS monorepo with 20 members and large (~4 MiB) lcov.info
    js = dst / "js"
    write_file(js, "package.json", json.dumps({"workspaces": ["packages/*"]}))
    write_file(js, "yarn.lock", "")
    for m in range(20):
        write_file(
            js,
            f"packages/pkg_{m:02d}/package.json",
            json.dumps({"name": f"pkg-{m:02d}", "scripts": {"test": "vitest"}}),
        )
        write_file(js, f"packages/pkg_{m:02d}/src/index.ts", f"export const v = {m};\n")
    write_file(js, "packages/pkg_00/src/math.ts", "export const x = 1;\n")
    write_file(js, "packages/pkg_00/src/hit.spec.ts", "")
    lcov_lines = []
    da_block = [f"DA:{ln},1" for ln in range(1, 41)]
    for i in range(8000):
        lcov_lines.append("TN:src/hit.spec.ts")
        lcov_lines.append(f"SF:src/unused_{i:04d}.ts")
        lcov_lines.extend(da_block)
        lcov_lines.append("end_of_record")
    lcov_lines.extend(["TN:src/hit.spec.ts", "SF:src/math.ts", "DA:1,1", "end_of_record"])
    write_file(js, "packages/pkg_00/coverage/lcov.info", "\n".join(lcov_lines) + "\n")


def setup_scale_freshness(dst: Path) -> None:
    write_file(dst, ".gitignore", ".anneal/\n")
    write_file(
        dst,
        "BUILD.anneal",
        'command_test(name = "ok", cmd = "true", srcs = ["data/dir_00/f_0000.txt"])\n',
    )
    payload = ("0123456789abcdef" * 512) + "\n"  # ~8 KiB per file -> ~8 MiB across 1,000 files
    for i in range(1000):
        write_file(dst, f"data/dir_{i // 50:02d}/f_{i:04d}.txt", f"#{i}\n" + payload)
    init_git(dst)


def run_cmd(binary: Path, args: list[str], cwd: Path, env: dict[str, str]) -> tuple[float, int, str, str]:
    t0 = time.perf_counter()
    proc = subprocess.run(
        [str(binary), *args],
        cwd=cwd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    dt_ms = (time.perf_counter() - t0) * 1000.0
    return dt_ms, proc.returncode, proc.stdout, proc.stderr


def trace_git_calls(
    binary: Path, args: list[str], cwd: Path, base_env: dict[str, str], shim_dir: Path, log_file: Path
) -> tuple[int, list[str], str]:
    if log_file.exists():
        log_file.unlink()
    env = base_env.copy()
    env["PATH"] = f"{shim_dir}:{env.get('PATH', '')}"
    proc = subprocess.run(
        [str(binary), *args],
        cwd=cwd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    calls = (
        [l.strip() for l in log_file.read_text(encoding="utf-8").splitlines() if l.strip()]
        if log_file.exists()
        else []
    )
    return proc.returncode, calls, proc.stdout


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", default="target/next-final/anneal")
    parser.add_argument("--after", default="target/release/anneal")
    parser.add_argument("--rounds", type=int, default=7)
    parser.add_argument("--json-out", default=None)
    args = parser.parse_args()

    repo = Path.cwd()
    before_bin = (repo / args.before).resolve()
    after_bin = (repo / args.after).resolve()
    for label, p in [("before", before_bin), ("after", after_bin)]:
        if not p.is_file():
            print(f"error: missing {label} binary: {p}", file=sys.stderr)
            return 2

    real_git = shutil.which("git")
    if not real_git:
        print("error: git not found on PATH", file=sys.stderr)
        return 2

    load_start = os.getloadavg()
    results = []

    with tempfile.TemporaryDirectory(prefix="anneal-bench-discovery-") as tmp_str:
        tmp = Path(tmp_str)
        shim_dir = tmp / "shim"
        shim_dir.mkdir()
        log_file = tmp / "git.log"
        shim_git = shim_dir / "git"
        shim_git.write_text(
            f'#!/bin/sh\nprintf \'%s\\n\' "$*" >> "{log_file}"\nexec "{real_git}" "$@"\n',
            encoding="utf-8",
        )
        shim_git.chmod(0o755)

        base_env = os.environ.copy()
        base_env.pop("ANNEAL_REMOTE_CACHE", None)

        # Prepare isolated example copies (never touch examples/).
        workspaces: dict[str, Path] = {}
        for ex in ["polyglot", "api-client"]:
            dst = tmp / ex
            shutil.copytree(repo / "examples" / ex, dst)
            init_git(dst)
            workspaces[ex] = dst

            # Also create a dirty copy for dirty-plan timing.
            dirty_dst = tmp / f"{ex}-dirty"
            shutil.copytree(repo / "examples" / ex, dirty_dst)
            init_git(dirty_dst)
            if ex == "polyglot":
                target_file = dirty_dst / "api/crates/core/src/lib.rs"
            else:
                target_file = dirty_dst / "api/schema.py"
            target_file.write_text(target_file.read_text(encoding="utf-8") + "\n", encoding="utf-8")
            workspaces[f"{ex}-dirty"] = dirty_dst

        # Warm verify on isolated polyglot & api-client copies (using isolated local store? No: default cache avoids network; use local store only on synthetic scale-freshness).
        for ex in ["polyglot", "api-client"]:
            dst = workspaces[ex]
            warm_env = base_env.copy()
            proc = subprocess.run(
                [str(before_bin), "verify", "--json"],
                cwd=dst,
                env=warm_env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            if proc.returncode != 0:
                print(f"warning: warm verify failed on {ex}: {proc.stderr[:200]}", file=sys.stderr)

        # Synthetic scale workspaces.
        scale_audit = tmp / "scale-audit"
        setup_scale_audit(scale_audit)
        workspaces["scale-audit"] = scale_audit

        scale_cov = tmp / "scale-coverage"
        setup_scale_coverage(scale_cov)
        workspaces["scale-coverage-py"] = scale_cov / "py"
        workspaces["scale-coverage-js"] = scale_cov / "js"

        scale_fresh = tmp / "scale-freshness"
        setup_scale_freshness(scale_fresh)
        workspaces["scale-freshness"] = scale_fresh
        local_env = base_env.copy()
        local_env["ANNEAL_STORE_DIR"] = "local"
        subprocess.run(
            [str(before_bin), "verify", "//:ok", "--json"],
            cwd=scale_fresh,
            env=local_env,
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )

        scenarios = [
            ("polyglot", "audit --json", ["audit", "--json"], base_env),
            ("polyglot", "coverage --json", ["coverage", "--json"], base_env),
            ("polyglot", "plan --json (clean)", ["plan", "--json"], base_env),
            ("polyglot-dirty", "plan --json (dirty)", ["plan", "--json"], base_env),
            ("polyglot", "plan --base HEAD --json", ["plan", "--base", "HEAD", "--json"], base_env),
            ("polyglot", "verify --json (cached)", ["verify", "--json"], base_env),
            ("polyglot", "status --json", ["status", "--json"], base_env),
            ("api-client", "audit --json", ["audit", "--json"], base_env),
            ("api-client", "coverage --json", ["coverage", "--json"], base_env),
            ("api-client", "plan --json (clean)", ["plan", "--json"], base_env),
            ("api-client-dirty", "plan --json (dirty)", ["plan", "--json"], base_env),
            ("api-client", "plan --base HEAD --json", ["plan", "--base", "HEAD", "--json"], base_env),
            ("api-client", "verify --json (cached)", ["verify", "--json"], base_env),
            ("api-client", "status --json", ["status", "--json"], base_env),
            ("scale-audit", "audit --json (32 routes, 400 files)", ["audit", "--json"], base_env),
            ("scale-audit", "coverage --json (400 files)", ["coverage", "--json"], base_env),
            ("scale-coverage-py", "tests-for py (6000-file coverage.json)", ["tests-for", "src/pkg/calc.py", "--line", "2", "--json"], base_env),
            ("scale-coverage-js", "tests-for js (8000-file lcov, 20 pkgs)", ["tests-for", "packages/pkg_00/src/math.ts", "--line", "1", "--json"], base_env),
            ("scale-freshness", "status --json (1000 files, ~8 MiB)", ["status", "--json"], local_env),
            ("scale-freshness", "verify //:ok --json (cached, 1000 files)", ["verify", "//:ok", "--json"], local_env),
        ]

        print(
            f"Benchmarking before={before_bin} vs after={after_bin} "
            f"(rounds={args.rounds}, load_start={load_start[0]:.2f}/{load_start[1]:.2f}/{load_start[2]:.2f})"
        )
        print(
            f"{'Workspace':18s} {'Scenario':40s} {'Med B':>8s} {'Med A':>8s} {'Med Δ':>7s} {'Min B':>8s} {'Min A':>8s} {'Git':>7s} {'Parity':>6s}"
        )
        print("-" * 119)

        for ws_key, label, cmd_args, env in scenarios:
            cwd = workspaces[ws_key]

            # Untimed trace + parity check.
            rc_b, git_b, out_b = trace_git_calls(before_bin, cmd_args, cwd, env, shim_dir, log_file)
            rc_a, git_a, out_a = trace_git_calls(after_bin, cmd_args, cwd, env, shim_dir, log_file)
            parity = False
            if rc_b == rc_a == 0:
                try:
                    parity = scrub_volatile(json.loads(out_b)) == scrub_volatile(json.loads(out_a))
                except json.JSONDecodeError:
                    parity = out_b == out_a

            # Warmup once each.
            run_cmd(before_bin, cmd_args, cwd, env)
            run_cmd(after_bin, cmd_args, cwd, env)

            # Interleaved paired rounds (alternate order each round).
            before_ms: list[float] = []
            after_ms: list[float] = []
            for r in range(args.rounds):
                if r % 2 == 0:
                    dt_b, _, _, _ = run_cmd(before_bin, cmd_args, cwd, env)
                    dt_a, _, _, _ = run_cmd(after_bin, cmd_args, cwd, env)
                else:
                    dt_a, _, _, _ = run_cmd(after_bin, cmd_args, cwd, env)
                    dt_b, _, _, _ = run_cmd(before_bin, cmd_args, cwd, env)
                before_ms.append(dt_b)
                after_ms.append(dt_a)

            med_b = statistics.median(before_ms)
            med_a = statistics.median(after_ms)
            min_b = min(before_ms)
            min_a = min(after_ms)
            pct = ((med_a - med_b) / med_b * 100.0) if med_b > 0 else 0.0
            min_pct = ((min_a - min_b) / min_b * 100.0) if min_b > 0 else 0.0
            git_str = f"{len(git_b)}->{len(git_a)}"
            parity_str = "ok" if parity else "DIFF"
            print(
                f"{ws_key:18s} {label:40s} {med_b:7.1f}ms {med_a:7.1f}ms {pct:+6.1f}% {min_b:7.1f}ms {min_a:7.1f}ms {git_str:>7s} {parity_str:>6s}"
            )
            results.append(
                {
                    "workspace": ws_key,
                    "scenario": label,
                    "args": cmd_args,
                    "rc_before": rc_b,
                    "rc_after": rc_a,
                    "parity": parity,
                    "git_calls_before": len(git_b),
                    "git_calls_after": len(git_a),
                    "git_argv_before": git_b,
                    "git_argv_after": git_a,
                    "before_ms": [round(x, 2) for x in before_ms],
                    "after_ms": [round(x, 2) for x in after_ms],
                    "median_before_ms": round(med_b, 2),
                    "median_after_ms": round(med_a, 2),
                    "min_before_ms": round(min_b, 2),
                    "min_after_ms": round(min_a, 2),
                    "delta_pct": round(pct, 1),
                    "min_delta_pct": round(min_pct, 1),
                }
            )

    load_end = os.getloadavg()
    summary = {
        "host": {
            "platform": platform.platform(),
            "machine": platform.machine(),
            "cpu_count": os.cpu_count(),
            "load_start": [round(x, 2) for x in load_start],
            "load_end": [round(x, 2) for x in load_end],
        },
        "before_sha256": hashlib.sha256(before_bin.read_bytes()).hexdigest(),
        "after_sha256": hashlib.sha256(after_bin.read_bytes()).hexdigest(),
        "rounds": args.rounds,
        "results": results,
    }
    print(f"\nload_end={load_end[0]:.2f}/{load_end[1]:.2f}/{load_end[2]:.2f}")
    if args.json_out:
        out_path = Path(args.json_out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
        print(f"Wrote {out_path}")

    diffs = [r for r in results if not r["parity"]]
    if diffs:
        print(f"WARNING: {len(diffs)} scenario(s) differed in JSON output parity!", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
