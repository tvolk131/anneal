#!/usr/bin/env python3
"""Paired before/after benchmark for incremental BUILD evaluation and
memoized multi-target analysis.

Compares a frozen baseline binary (default: target/current-integration/anneal)
against a candidate of the same build profile (default: target/debug/anneal) across:
  - isolated copies of examples/polyglot (never editing examples/)
  - synthetic multi-package workspaces (flat200: 200 packages / 400 targets;
    chain50: 50-deep cross-package dependency chain / 100 targets)

Interleaves before/after executions with alternating order per round to mitigate
host contention, checks JSON output parity, captures `-v` frontend `load and analyze`
timings, and verifies strictly zero filesystem writes for read-only CLI commands.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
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

TIMING_RE = re.compile(r"^timing\s+load and analyze\s+([0-9.]+)(ns|µs|us|ms|s)$")


def parse_duration_ms(text: str) -> float | None:
    for line in text.splitlines():
        m = TIMING_RE.match(line.strip())
        if not m:
            continue
        val = float(m.group(1))
        unit = m.group(2)
        if unit == "s":
            return val * 1000.0
        if unit == "ms":
            return val
        if unit in ("µs", "us"):
            return val / 1000.0
        if unit == "ns":
            return val / 1_000_000.0
    return None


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


def write_file(root: Path, rel: str, contents: str) -> None:
    path = root / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(contents, encoding="utf-8")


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


def snapshot_dir(root: Path) -> dict[str, tuple[bool, int, int]]:
    snap: dict[str, tuple[bool, int, int]] = {}
    if not root.exists():
        return snap
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames.sort()
        filenames.sort()
        p = Path(dirpath)
        for name in filenames:
            fp = p / name
            st = os.lstat(fp)
            rel = str(fp.relative_to(root))
            snap[rel] = (False, st.st_size, st.st_mtime_ns)
        for name in dirnames:
            dp = p / name
            st = os.lstat(dp)
            rel = str(dp.relative_to(root))
            snap[rel] = (True, 0, st.st_mtime_ns)
    return snap


def setup_multi_pkg(dst: Path, n: int, shape: str) -> None:
    write_file(dst, ".gitignore", ".anneal/\n")
    write_file(dst, "constants.bzl", 'TAG = "bench_v1"\n')
    write_file(
        dst,
        "macros.bzl",
        '''load("//:constants.bzl", "TAG")

def make_pkg(pkg, name, deps = [], srcs = []):
    out = name + ".out"
    genrule(
        name = name + "_gen",
        srcs = srcs,
        deps = deps,
        cmd = "printf '%s:' '" + TAG + "' > " + out + " && cat in.txt >> " + out,
        outs = [out],
        deterministic = True,
    )
    command_test(
        name = name + "_test",
        deps = ["//" + pkg + ":" + name + "_gen"],
        cmd = "grep -F '" + TAG + ":' " + out + " > /dev/null",
        deterministic = True,
    )
''',
    )
    for i in range(n):
        pkg = f"pkg_{i:03d}"
        write_file(dst, f"{pkg}/in.txt", f"payload {i}\n")
        deps: list[str] = []
        if shape == "chain" and i > 0:
            deps.append(f"//pkg_{i-1:03d}:p{i-1:03d}_gen")
        elif shape == "flat" and i > 0:
            deps.append("//pkg_000:p000_gen")
        write_file(
            dst,
            f"{pkg}/BUILD",
            f'load("//:macros.bzl", "make_pkg")\n'
            f'make_pkg(pkg = "{pkg}", name = "p{i:03d}", srcs = ["in.txt"], deps = {deps!r})\n',
        )
    init_git(dst)


def run_anneal(binary: Path, cwd: Path, args: list[str]) -> tuple[float, subprocess.CompletedProcess[str]]:
    env = os.environ.copy()
    env["ANNEAL_STORE_DIR"] = "local"
    t0 = time.perf_counter()
    proc = subprocess.run(
        [str(binary), *args],
        cwd=cwd,
        env=env,
        capture_output=True,
        text=True,
    )
    dt_ms = (time.perf_counter() - t0) * 1000.0
    if proc.returncode != 0:
        raise RuntimeError(
            f"{binary} {' '.join(args)} in {cwd} failed (rc={proc.returncode})\n"
            f"stdout:\n{proc.stdout[:600]}\nstderr:\n{proc.stderr[:600]}"
        )
    return dt_ms, proc


def paired_measure(
    before_bin: Path,
    after_bin: Path,
    before_ws: Path,
    after_ws: Path,
    args: list[str],
    rounds: int,
    *,
    expect_json: bool = True,
    read_only: bool = False,
    mutate_fn=None,
    verbose_args: list[str] | None = None,
) -> dict[str, Any]:
    # Warmup (1x each) + parity check + zero-write check
    parity = "n/a"
    zero_writes_ok: bool | None = None

    if mutate_fn is not None:
        mutate_fn(before_ws, 0)
        mutate_fn(after_ws, 0)

    if read_only:
        snap_before = snapshot_dir(after_ws / ".anneal")
        existed_before = (after_ws / ".anneal").exists()

    _, pb0 = run_anneal(before_bin, before_ws, args)
    _, pa0 = run_anneal(after_bin, after_ws, args)

    if read_only:
        existed_after = (after_ws / ".anneal").exists()
        snap_after = snapshot_dir(after_ws / ".anneal")
        zero_writes_ok = (existed_before == existed_after) and (snap_before == snap_after)
        if not zero_writes_ok:
            raise RuntimeError(f"Read-only command {args} mutated .anneal/ in {after_ws}!")

    if expect_json:
        jb = scrub_volatile(json.loads(pb0.stdout))
        ja = scrub_volatile(json.loads(pa0.stdout))
        parity = "ok" if jb == ja else "MISMATCH"
        if parity != "ok":
            raise RuntimeError(f"JSON parity mismatch for {args}!\nbefore={jb}\nafter={ja}")
    else:
        parity = "ok" if pb0.stdout == pa0.stdout else "MISMATCH"
        if parity != "ok":
            raise RuntimeError(f"Output parity mismatch for {args}!\nbefore={pb0.stdout}\nafter={pa0.stdout}")

    before_ms: list[float] = []
    after_ms: list[float] = []
    for r in range(1, rounds + 1):
        if mutate_fn is not None:
            mutate_fn(before_ws, r)
            mutate_fn(after_ws, r)
        if r % 2 == 1:
            tb, pb = run_anneal(before_bin, before_ws, args)
            ta, pa = run_anneal(after_bin, after_ws, args)
        else:
            ta, pa = run_anneal(after_bin, after_ws, args)
            tb, pb = run_anneal(before_bin, before_ws, args)
        lhs = scrub_volatile(json.loads(pb.stdout)) if expect_json else pb.stdout
        rhs = scrub_volatile(json.loads(pa.stdout)) if expect_json else pa.stdout
        if lhs != rhs:
            raise RuntimeError(f"Output parity mismatch in round {r} for {args}: {lhs} vs {rhs}")
        if read_only and (snap_before != snapshot_dir(after_ws / ".anneal") or
                          existed_before != (after_ws / ".anneal").exists()):
            raise RuntimeError(f"Read-only command {args} modified state in round {r}")
        before_ms.append(tb)
        after_ms.append(ta)

    # Capture isolated `timing  load and analyze` frontend timings (3 interleaved rounds)
    frontend_before: list[float] = []
    frontend_after: list[float] = []
    if verbose_args is not None:
        for r in range(3):
            if mutate_fn is not None:
                mutate_fn(before_ws, 100 + r)
                mutate_fn(after_ws, 100 + r)
            _, vb = run_anneal(before_bin, before_ws, verbose_args)
            _, va = run_anneal(after_bin, after_ws, verbose_args)
            fb = parse_duration_ms(vb.stdout)
            fa = parse_duration_ms(va.stdout)
            if fb is not None:
                frontend_before.append(fb)
            if fa is not None:
                frontend_after.append(fa)

    med_b = statistics.median(before_ms)
    med_a = statistics.median(after_ms)
    delta_pct = ((med_a - med_b) / med_b) * 100.0 if med_b > 0 else 0.0
    return {
        "before_ms": [round(x, 2) for x in before_ms],
        "after_ms": [round(x, 2) for x in after_ms],
        "median_before_ms": round(med_b, 2),
        "median_after_ms": round(med_a, 2),
        "min_before_ms": round(min(before_ms), 2),
        "min_after_ms": round(min(after_ms), 2),
        "delta_pct": round(delta_pct, 1),
        "speedup": round(med_b / med_a, 2) if med_a > 0 else 0.0,
        "frontend_before_ms": round(statistics.median(frontend_before), 2) if frontend_before else None,
        "frontend_after_ms": round(statistics.median(frontend_after), 2) if frontend_after else None,
        "parity": parity,
        "zero_writes_ok": zero_writes_ok,
    }


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument(
        "--before",
        type=Path,
        default=Path("target/current-integration/anneal"),
        help="Frozen baseline anneal binary",
    )
    ap.add_argument(
        "--after",
        type=Path,
        default=Path("target/debug/anneal"),
        help="Candidate anneal binary",
    )
    ap.add_argument("--rounds", type=int, default=7, help="Interleaved paired rounds per scenario")
    ap.add_argument("--output", type=Path, help="Optional JSONL output path")
    args = ap.parse_args()

    if args.rounds < 1:
        ap.error("--rounds must be positive")
    before_bin = args.before.resolve()
    after_bin = args.after.resolve()
    if not before_bin.is_file():
        print(f"error: baseline binary not found: {before_bin}", file=sys.stderr)
        return 2
    if not after_bin.is_file():
        print(f"error: candidate binary not found: {after_bin}", file=sys.stderr)
        return 2

    def digest(path):
        with path.open("rb") as binary:
            return hashlib.file_digest(binary, "sha256").hexdigest()

    fingerprints = [digest(before_bin), digest(after_bin)]
    repo_root = Path.cwd()
    load_start = os.getloadavg()
    rows: list[dict[str, Any]] = []

    def record(workspace: str, scenario: str, result: dict[str, Any]) -> None:
        row = {"workspace": workspace, "scenario": scenario, **result}
        rows.append(row)
        fe = ""
        if result["frontend_before_ms"] is not None and result["frontend_after_ms"] is not None:
            fe = f" | frontend {result['frontend_before_ms']:.1f} -> {result['frontend_after_ms']:.1f} ms"
        zw = " | 0-writes=ok" if result["zero_writes_ok"] else ""
        print(
            f"{workspace:10s} | {scenario:40s} | "
            f"{result['median_before_ms']:7.1f} -> {result['median_after_ms']:7.1f} ms "
            f"({result['delta_pct']:+6.1f}%, {result['speedup']:4.2f}x){fe} | parity={result['parity']}{zw}",
            flush=True,
        )

    with tempfile.TemporaryDirectory(prefix="anneal-bench-inc-") as td:
        tmp = Path(td)

        # --- 1. Isolated examples/polyglot ---
        poly_b = tmp / "polyglot-before"
        poly_a = tmp / "polyglot-after"
        shutil.copytree(repo_root / "examples/polyglot", poly_b)
        shutil.copytree(repo_root / "examples/polyglot", poly_a)
        init_git(poly_b)
        init_git(poly_a)

        # Cold read-only describe before any build (tests zero writes + shared Globals/.bzl)
        record(
            "polyglot",
            "describe --json (cold, no .anneal)",
            paired_measure(before_bin, after_bin, poly_b, poly_a, ["describe", "--json"], args.rounds, read_only=True),
        )

        # Prime caches & builds on both copies
        run_anneal(before_bin, poly_b, ["build", "//...", "--json"])
        run_anneal(after_bin, poly_a, ["build", "//...", "--json"])
        run_anneal(before_bin, poly_b, ["test", "//...", "--json"])
        run_anneal(after_bin, poly_a, ["test", "//...", "--json"])

        record(
            "polyglot",
            "build //release:bundle --json (warm)",
            paired_measure(
                before_bin,
                after_bin,
                poly_b,
                poly_a,
                ["build", "//release:bundle", "--json"],
                args.rounds,
                verbose_args=["build", "//release:bundle", "-v"],
            ),
        )
        record(
            "polyglot",
            "build //... --json (warm)",
            paired_measure(
                before_bin,
                after_bin,
                poly_b,
                poly_a,
                ["build", "//...", "--json"],
                args.rounds,
                verbose_args=["build", "//...", "-v"],
            ),
        )
        record(
            "polyglot",
            "test //... --json (warm)",
            paired_measure(
                before_bin,
                after_bin,
                poly_b,
                poly_a,
                ["test", "//...", "--json"],
                args.rounds,
                verbose_args=["test", "//...", "-v"],
            ),
        )
        record(
            "polyglot",
            "describe --json (warm, read-only)",
            paired_measure(before_bin, after_bin, poly_b, poly_a, ["describe", "--json"], args.rounds, read_only=True),
        )

        # --- 2. Synthetic flat200 (200 packages, 400 targets, shared transitive .bzl) ---
        flat_b = tmp / "flat200-before"
        flat_a = tmp / "flat200-after"
        setup_multi_pkg(flat_b, 200, "flat")
        setup_multi_pkg(flat_a, 200, "flat")

        record(
            "flat200",
            "describe --json (cold, no .anneal)",
            paired_measure(before_bin, after_bin, flat_b, flat_a, ["describe", "--json"], args.rounds, read_only=True),
        )

        run_anneal(before_bin, flat_b, ["build", "//...", "--json"])
        run_anneal(after_bin, flat_a, ["build", "//...", "--json"])
        run_anneal(before_bin, flat_b, ["test", "//...", "--json"])
        run_anneal(after_bin, flat_a, ["test", "//...", "--json"])

        record(
            "flat200",
            "build //... --json (warm no-op)",
            paired_measure(
                before_bin,
                after_bin,
                flat_b,
                flat_a,
                ["build", "//...", "--json"],
                args.rounds,
                verbose_args=["build", "//...", "-v"],
            ),
        )
        record(
            "flat200",
            "test //... --json (warm no-op)",
            paired_measure(
                before_bin,
                after_bin,
                flat_b,
                flat_a,
                ["test", "//...", "--json"],
                args.rounds,
                verbose_args=["test", "//...", "-v"],
            ),
        )
        record(
            "flat200",
            "describe --json (warm, read-only)",
            paired_measure(before_bin, after_bin, flat_b, flat_a, ["describe", "--json"], args.rounds, read_only=True),
        )

        def edit_leaf_src(ws: Path, step: int) -> None:
            write_file(ws, "pkg_199/in.txt", f"leaf-edit-{step}\n")

        record(
            "flat200",
            "build //... --json (1 leaf src edit)",
            paired_measure(
                before_bin,
                after_bin,
                flat_b,
                flat_a,
                ["build", "//...", "--json"],
                args.rounds,
                mutate_fn=edit_leaf_src,
                verbose_args=["build", "//...", "-v"],
            ),
        )

        def edit_one_build(ws: Path, step: int) -> None:
            write_file(
                ws,
                "pkg_199/BUILD",
                f'# edit {step}\nload("//:macros.bzl", "make_pkg")\n'
                f'make_pkg(pkg = "pkg_199", name = "p199", srcs = ["in.txt"], deps = ["//pkg_000:p000_gen"])\n',
            )

        record(
            "flat200",
            "build //... --json (1 BUILD edit)",
            paired_measure(
                before_bin,
                after_bin,
                flat_b,
                flat_a,
                ["build", "//...", "--json"],
                args.rounds,
                mutate_fn=edit_one_build,
                verbose_args=["build", "//...", "-v"],
            ),
        )

        # --- 3. Synthetic chain50 (50-deep cross-package chain, 100 targets, shared .bzl) ---
        ch_b = tmp / "chain50-before"
        ch_a = tmp / "chain50-after"
        setup_multi_pkg(ch_b, 50, "chain")
        setup_multi_pkg(ch_a, 50, "chain")

        run_anneal(before_bin, ch_b, ["build", "//...", "--json"])
        run_anneal(after_bin, ch_a, ["build", "//...", "--json"])
        run_anneal(before_bin, ch_b, ["test", "//...", "--json"])
        run_anneal(after_bin, ch_a, ["test", "//...", "--json"])

        record(
            "chain50",
            "build //... --json (warm no-op)",
            paired_measure(
                before_bin,
                after_bin,
                ch_b,
                ch_a,
                ["build", "//...", "--json"],
                args.rounds,
                verbose_args=["build", "//...", "-v"],
            ),
        )
        record(
            "chain50",
            "test //... --json (warm no-op)",
            paired_measure(
                before_bin,
                after_bin,
                ch_b,
                ch_a,
                ["test", "//...", "--json"],
                args.rounds,
                verbose_args=["test", "//...", "-v"],
            ),
        )
        record(
            "chain50",
            "build leaf 50-pkg closure --json (warm)",
            paired_measure(
                before_bin,
                after_bin,
                ch_b,
                ch_a,
                ["build", "//pkg_049:p049_gen", "--json"],
                args.rounds,
                verbose_args=["build", "//pkg_049:p049_gen", "-v"],
            ),
        )
        record(
            "chain50",
            "why leaf -> root (warm, read-only)",
            paired_measure(
                before_bin,
                after_bin,
                ch_b,
                ch_a,
                ["why", "//pkg_049:p049_gen", "//pkg_000:p000_gen"],
                args.rounds,
                expect_json=False,
                read_only=True,
            ),
        )

    load_end = os.getloadavg()
    if fingerprints != [digest(before_bin), digest(after_bin)]:
        raise RuntimeError("An executable changed during the benchmark")
    meta = {
        "meta": True,
        "host": platform.platform(),
        "machine": platform.machine(),
        "cpu_count": os.cpu_count(),
        "rounds": args.rounds,
        "before_sha256": fingerprints[0],
        "after_sha256": fingerprints[1],
        "before": str(args.before),
        "after": str(args.after),
        "loadavg_start": [round(x, 2) for x in load_start],
        "loadavg_end": [round(x, 2) for x in load_end],
    }
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        with args.output.open("w", encoding="utf-8") as fh:
            fh.write(json.dumps(meta) + "\n")
            for row in rows:
                fh.write(json.dumps(row) + "\n")
        print(f"Wrote {args.output}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
