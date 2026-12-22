#!/usr/bin/env python3
"""Offline synthetic contention benchmark for Anneal shared scheduling (10 & 20 worktrees).

Measures throughput, p50/p95/p99/max latency, FIFO fairness, duplicate-work
coalescing, post-publication cascade spread, aggregate work, and SHA-256 output
correctness across concurrent CLI workers sharing one store.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import platform
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

BUILD_SUMMARY_RE = re.compile(
    r"build ok\s+—\s+(\d+)/(\d+)\s+action\(s\)\s+demanded\s+\((\d+)\s+executed,\s+(\d+)\s+cached,\s+(\d+)\s+pruned\)"
)
OUTPUT_LINE_RE = re.compile(r"^\s*file\s+(\S+)\s+\d+\s+B\s+([0-9a-f]{64})\s*$", re.MULTILINE)

STRIP_ENV = {
    "ANNEAL_AUTO_GC_MAX_AGE_DAYS",
    "ANNEAL_AUTO_GC_MAX_BYTES",
    "ANNEAL_AUTO_GC_TEST_MAX_BYTES",
    "ANNEAL_AUTO_GC_WARM_MAX_AGE_DAYS",
    "ANNEAL_CRASH_AFTER",
    "ANNEAL_INCREMENTAL_TESTS",
    "ANNEAL_JOBS",
    "ANNEAL_MACHINE_JOBS",
    "ANNEAL_MIN_FREE_BYTES",
    "ANNEAL_PERFORMANCE_PROFILE",
    "ANNEAL_REMOTE_CACHE",
    "ANNEAL_REMOTE_CACHE_NAMESPACE",
    "ANNEAL_REMOTE_CACHE_READ_ONLY",
    "ANNEAL_REUSE_VENDOR",
    "ANNEAL_RUSTC_CACHE",
    "ANNEAL_RUSTC_WRAPPER",
    "ANNEAL_SEED_TEST_TARGET",
    "ANNEAL_SHARED_TEST_ARTIFACTS",
    "ANNEAL_STORE_DIR",
    "ANNEAL_WARM_TESTS",
}


def clean_env() -> dict[str, str]:
    env = {k: v for k, v in os.environ.items() if k not in STRIP_ENV}
    env["ANNEAL_HOST_TOOLCHAINS"] = "1"
    return env


def percentile(values: list[float], p: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    if len(ordered) == 1:
        return ordered[0]
    rank = (p / 100.0) * (len(ordered) - 1)
    lo = int(math.floor(rank))
    hi = int(math.ceil(rank))
    if lo == hi:
        return ordered[lo]
    frac = rank - lo
    return ordered[lo] + (ordered[hi] - ordered[lo]) * frac


def jains_fairness(values: list[float]) -> float:
    if not values:
        return 1.0
    s = sum(values)
    sq = sum(v * v for v in values)
    if sq == 0.0:
        return 1.0
    return (s * s) / (len(values) * sq)


@dataclass
class WorkerResult:
    worker_id: int
    launch_offset_ms: float
    start_ms: float
    end_ms: float
    duration_ms: float
    exit_code: int
    executed: int
    cached: int
    pruned: int
    output_digest: str | None
    output_ok: bool
    stderr: str


def run_worker(
    binary: Path,
    store_dir: Path,
    ws_dir: Path,
    target: str,
    expected_digest: str,
    machine_jobs: int,
    jobs: int,
    worker_id: int,
    t0: float,
    launch_delay_s: float,
    env: dict[str, str],
) -> WorkerResult:
    if launch_delay_s > 0:
        time.sleep(launch_delay_s)
    start = time.perf_counter()
    launch_offset_ms = (start - t0) * 1000.0
    cmd = [
        str(binary),
        "--host-toolchains",
        "--store-dir",
        str(store_dir),
        "--machine-jobs",
        str(machine_jobs),
        "--jobs",
        str(jobs),
        "build",
        target,
    ]
    proc = subprocess.run(
        cmd,
        cwd=ws_dir,
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
    )
    end = time.perf_counter()

    executed = cached = pruned = 0
    m = BUILD_SUMMARY_RE.search(proc.stdout)
    if m:
        executed = int(m.group(3))
        cached = int(m.group(4))
        pruned = int(m.group(5))

    digest = None
    output_ok = False
    if proc.returncode == 0:
        out_proc = subprocess.run(
            [
                str(binary),
                "--host-toolchains",
                "--store-dir",
                str(store_dir),
                "outputs",
                target,
            ],
            cwd=ws_dir,
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
        )
        if out_proc.returncode == 0:
            om = OUTPUT_LINE_RE.search(out_proc.stdout)
            if om:
                digest = om.group(2)
                output_ok = digest == expected_digest

    return WorkerResult(
        worker_id=worker_id,
        launch_offset_ms=round(launch_offset_ms, 2),
        start_ms=round((start - t0) * 1000.0, 2),
        end_ms=round((end - t0) * 1000.0, 2),
        duration_ms=round((end - start) * 1000.0, 2),
        exit_code=proc.returncode,
        executed=executed,
        cached=cached,
        pruned=pruned,
        output_digest=digest,
        output_ok=output_ok,
        stderr=proc.stderr.strip()[:300],
    )


def inspect_resources(binary: Path, store_dir: Path, ws_dir: Path, env: dict[str, str]) -> dict[str, Any]:
    proc = subprocess.run(
        [str(binary), "--host-toolchains", "--store-dir", str(store_dir), "resources", "--json"],
        cwd=ws_dir,
        env=env,
        capture_output=True,
        text=True,
        timeout=30,
    )
    if proc.returncode != 0:
        return {"ok": False, "error": proc.stderr.strip()}
    return json.loads(proc.stdout)


def setup_unique_burst(root: Path, workers: int, round_idx: int) -> list[tuple[Path, str, str]]:
    """N unique 2-step chains, 40ms per step (tests multi-slot handoff throughput)."""
    specs: list[tuple[Path, str, str]] = []
    build_file = """\
genrule(
    name = "step1",
    srcs = ["in.txt"],
    outs = ["step1.txt"],
    cmd = "sleep 0.04 && tr a-z A-Z < $(SRCS) > $(OUTS)",
    deterministic = True,
)
genrule(
    name = "step2",
    deps = ["//:step1"],
    outs = ["step2.txt"],
    cmd = "sleep 0.04 && printf 'DONE:%s\\n' \\"$(cat $(SRCS))\\" > $(OUTS)",
    deterministic = True,
)
"""
    for i in range(workers):
        ws = root / f"ws-{i:02d}"
        ws.mkdir(parents=True, exist_ok=True)
        payload = f"burst-r{round_idx}-w{i:02d}\n"
        (ws / "in.txt").write_text(payload)
        (ws / "BUILD").write_text(build_file)
        expected = f"DONE:{payload.strip().upper()}\n".encode("utf-8")
        specs.append((ws, "//:step2", hashlib.sha256(expected).hexdigest()))
    return specs


def setup_unique_fairness(root: Path, workers: int, round_idx: int) -> list[tuple[Path, str, str]]:
    """N unique 180ms actions (>120ms stall window) staggered by 10ms to measure FIFO fairness."""
    specs: list[tuple[Path, str, str]] = []
    build_file = """\
genrule(
    name = "work",
    srcs = ["in.txt"],
    outs = ["out.txt"],
    cmd = "sleep 0.18 && tr a-z A-Z < $(SRCS) > $(OUTS)",
    deterministic = True,
)
"""
    for i in range(workers):
        ws = root / f"ws-{i:02d}"
        ws.mkdir(parents=True, exist_ok=True)
        payload = f"fair-r{round_idx}-w{i:02d}\n"
        (ws / "in.txt").write_text(payload)
        (ws / "BUILD").write_text(build_file)
        expected = payload.upper().encode("utf-8")
        specs.append((ws, "//:work", hashlib.sha256(expected).hexdigest()))
    return specs


def setup_duplicate_shared(root: Path, workers: int, round_idx: int) -> list[tuple[Path, str, str]]:
    """N workers racing on the exact same cold deterministic target (256 KiB output)."""
    specs: list[tuple[Path, str, str]] = []
    # Generate a 256 KiB deterministic input so output capture & verification hash real bytes.
    unit = f"shared-cold-r{round_idx:02d}-0123456789abcdef\n"
    blob = (unit * (262144 // len(unit) + 1))[:262144]
    expected_digest = hashlib.sha256(blob.upper().encode("utf-8")).hexdigest()
    build_file = """\
genrule(
    name = "shared",
    srcs = ["shared.txt"],
    outs = ["shared.out"],
    cmd = "sleep 0.15 && tr a-z A-Z < $(SRCS) > $(OUTS)",
    deterministic = True,
)
"""
    for i in range(workers):
        ws = root / f"ws-{i:02d}"
        ws.mkdir(parents=True, exist_ok=True)
        (ws / "shared.txt").write_text(blob)
        (ws / "BUILD").write_text(build_file)
        specs.append((ws, "//:shared", expected_digest))
    return specs


def setup_mixed_dag(root: Path, workers: int, round_idx: int) -> list[tuple[Path, str, str]]:
    """Shared cold base (100ms, 64 KiB) followed by unique per-worktree leaf (150ms)."""
    specs: list[tuple[Path, str, str]] = []
    unit = f"base-r{round_idx:02d}-abcdefghijklmnopqrstuvwxyz\n"
    base_blob = (unit * (65536 // len(unit) + 1))[:65536]
    base_upper = base_blob.upper()
    build_file = """\
genrule(
    name = "shared_base",
    srcs = ["base.txt"],
    outs = ["base.out"],
    cmd = "sleep 0.10 && tr a-z A-Z < $(SRCS) > $(OUTS)",
    deterministic = True,
)
genrule(
    name = "leaf",
    srcs = ["edit.txt"],
    deps = ["//:shared_base"],
    outs = ["leaf.out"],
    cmd = "sleep 0.15 && cat $(SRCS) > $(OUTS)",
    deterministic = True,
)
"""
    for i in range(workers):
        ws = root / f"ws-{i:02d}"
        ws.mkdir(parents=True, exist_ok=True)
        edit = f"leaf-edit-r{round_idx}-w{i:02d}\n"
        (ws / "base.txt").write_text(base_blob)
        (ws / "edit.txt").write_text(edit)
        (ws / "BUILD").write_text(build_file)
        # In anneal genrule, $(SRCS) lists srcs then dep outputs in deterministic order;
        # compute expected digest from the actual order `edit.txt` then `base.out`.
        expected = (edit + base_upper).encode("utf-8")
        specs.append((ws, "//:leaf", hashlib.sha256(expected).hexdigest()))
    return specs


def count_fifo_inversions(results: list[WorkerResult], margin_ms: float = 30.0) -> tuple[int, int]:
    """Count pairs (i < j) where later-launched worker j finished >margin_ms earlier than i,
    plus max completion-rank slip (completion_rank - launch_rank)."""
    by_id = sorted(results, key=lambda r: r.worker_id)
    inversions = 0
    for i in range(len(by_id)):
        for j in range(i + 1, len(by_id)):
            if by_id[j].end_ms + margin_ms < by_id[i].end_ms:
                inversions += 1
    by_end = sorted(results, key=lambda r: (r.end_ms, r.worker_id))
    rank_of = {r.worker_id: idx for idx, r in enumerate(by_end)}
    max_slip = max((rank_of[r.worker_id] - r.worker_id for r in by_id), default=0)
    return inversions, max_slip


def run_scenario_round(
    binary: Path,
    scenario: str,
    workers: int,
    machine_jobs: int,
    round_idx: int,
    scratch_parent: Path | None,
) -> dict[str, Any]:
    env = clean_env()
    with tempfile.TemporaryDirectory(prefix=f"anneal-sched-{scenario}-", dir=scratch_parent) as td:
        root = Path(td)
        store_dir = root / "store"
        if scenario == "unique_burst":
            specs = setup_unique_burst(root, workers, round_idx)
            eff_jobs = machine_jobs
            stagger_s = 0.0
            expected_executed = 2 * workers
            expected_cached = 0
            total_actions = 2 * workers
        elif scenario == "unique_fairness":
            specs = setup_unique_fairness(root, workers, round_idx)
            eff_jobs = 2
            stagger_s = 0.010
            expected_executed = workers
            expected_cached = 0
            total_actions = workers
        elif scenario == "duplicate_shared":
            specs = setup_duplicate_shared(root, workers, round_idx)
            eff_jobs = machine_jobs
            stagger_s = 0.0
            expected_executed = 1
            expected_cached = workers - 1
            total_actions = workers
        elif scenario == "mixed_dag":
            specs = setup_mixed_dag(root, workers, round_idx)
            eff_jobs = machine_jobs
            stagger_s = 0.0
            expected_executed = 1 + workers
            expected_cached = workers - 1
            total_actions = 2 * workers
        else:
            raise ValueError(f"unknown scenario: {scenario}")

        # Pre-check mixed_dag srcs order on round 0? Actually verify expected digest directly.
        t0 = time.perf_counter()
        with ThreadPoolExecutor(max_workers=workers) as pool:
            futs = [
                pool.submit(
                    run_worker,
                    binary,
                    store_dir,
                    ws,
                    target,
                    digest,
                    eff_jobs,
                    2,
                    idx,
                    t0,
                    idx * stagger_s,
                    env,
                )
                for idx, (ws, target, digest) in enumerate(specs)
            ]
            worker_results = [f.result() for f in futs]
        wall_ms = (time.perf_counter() - t0) * 1000.0

        res_snap = inspect_resources(binary, store_dir, specs[0][0], env)
        failures = [r for r in worker_results if r.exit_code != 0]
        bad_outputs = [r for r in worker_results if not r.output_ok]
        # For mixed_dag, check whether all outputs are identical vs unique as expected
        durations = [r.duration_ms for r in worker_results]
        ends = [r.end_ms for r in worker_results]
        agg_exec = sum(r.executed for r in worker_results)
        agg_cached = sum(r.cached for r in worker_results)
        inversions, max_slip = count_fifo_inversions(worker_results)
        stale_records = res_snap.get("recovery", {}).get("stale_records", -1)
        stale_tmp = res_snap.get("recovery", {}).get("stale_tmp_files", -1)
        leaked_active = res_snap.get("summary", {}).get("active_jobs", -1)
        leaked_waiters = res_snap.get("summary", {}).get("waiters", -1)

        return {
            "scenario": scenario,
            "workers": workers,
            "machine_jobs": eff_jobs,
            "round": round_idx,
            "wall_ms": round(wall_ms, 2),
            "throughput_actions_per_sec": round(total_actions / (wall_ms / 1000.0), 2),
            "worker_p50_ms": round(percentile(durations, 50), 2),
            "worker_p95_ms": round(percentile(durations, 95), 2),
            "worker_p99_ms": round(percentile(durations, 99), 2),
            "worker_max_ms": round(max(durations), 2),
            "cascade_spread_ms": round(max(ends) - min(ends), 2),
            "jains_fairness": round(jains_fairness(durations), 4),
            "fifo_inversions": inversions,
            "fifo_max_rank_slip": max_slip,
            "aggregate_executed": agg_exec,
            "expected_executed": expected_executed,
            "aggregate_cached": agg_cached,
            "expected_cached": expected_cached,
            "failures": len(failures),
            "bad_outputs": len(bad_outputs),
            "stale_records": stale_records,
            "stale_tmp_files": stale_tmp,
            "leaked_active": leaked_active,
            "leaked_waiters": leaked_waiters,
            "sample_error": failures[0].stderr if failures else "",
            "sample_bad_output": (
                {"got": bad_outputs[0].output_digest, "expected": specs[bad_outputs[0].worker_id][2]}
                if bad_outputs
                else None
            ),
        }


def summarize_group(rounds: list[dict[str, Any]]) -> dict[str, Any]:
    med = lambda k: round(statistics.median(r[k] for r in rounds), 2)
    return {
        "scenario": rounds[0]["scenario"],
        "workers": rounds[0]["workers"],
        "machine_jobs": rounds[0]["machine_jobs"],
        "rounds": len(rounds),
        "wall_ms_median": med("wall_ms"),
        "throughput_actions_per_sec_median": med("throughput_actions_per_sec"),
        "worker_p50_ms_median": med("worker_p50_ms"),
        "worker_p95_ms_median": med("worker_p95_ms"),
        "worker_p99_ms_median": med("worker_p99_ms"),
        "worker_max_ms_median": med("worker_max_ms"),
        "cascade_spread_ms_median": med("cascade_spread_ms"),
        "jains_fairness_median": round(statistics.median(r["jains_fairness"] for r in rounds), 4),
        "fifo_inversions_median": med("fifo_inversions"),
        "fifo_max_rank_slip_median": med("fifo_max_rank_slip"),
        "aggregate_executed_min": min(r["aggregate_executed"] for r in rounds),
        "aggregate_executed_max": max(r["aggregate_executed"] for r in rounds),
        "expected_executed": rounds[0]["expected_executed"],
        "aggregate_cached_min": min(r["aggregate_cached"] for r in rounds),
        "expected_cached": rounds[0]["expected_cached"],
        "total_failures": sum(r["failures"] for r in rounds),
        "total_bad_outputs": sum(r["bad_outputs"] for r in rounds),
        "total_stale_or_leaked": sum(
            max(0, r["stale_records"])
            + max(0, r["stale_tmp_files"])
            + max(0, r["leaked_active"])
            + max(0, r["leaked_waiters"])
            for r in rounds
        ),
    }


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--binary", required=True, help="Path to anneal binary")
    ap.add_argument("--label", default="candidate", help="Label for this run")
    ap.add_argument("--workers", default="10,20", help="Comma-separated worker counts")
    ap.add_argument("--machine-jobs", type=int, default=4, help="Shared budget slots")
    ap.add_argument("--rounds", type=int, default=3, help="Rounds per (scenario, workers)")
    ap.add_argument(
        "--scenarios",
        default="unique_burst,unique_fairness,duplicate_shared,mixed_dag",
        help="Comma-separated scenario names",
    )
    ap.add_argument("--scratch-dir", default=None, help="Optional parent dir for temp scratch")
    ap.add_argument("--json-out", default=None, help="Optional path to write JSON report")
    args = ap.parse_args()

    binary = Path(args.binary).resolve()
    if not binary.is_file():
        print(f"error: binary not found: {binary}", file=sys.stderr)
        return 2

    worker_counts = [int(x.strip()) for x in args.workers.split(",") if x.strip()]
    scenarios = [x.strip() for x in args.scenarios.split(",") if x.strip()]
    scratch_parent = Path(args.scratch_dir).resolve() if args.scratch_dir else None
    if scratch_parent:
        scratch_parent.mkdir(parents=True, exist_ok=True)

    # Probe host snapshot once
    with tempfile.TemporaryDirectory(prefix="anneal-sched-probe-", dir=scratch_parent) as td:
        probe_ws = Path(td) / "ws"
        probe_ws.mkdir()
        host_snap = inspect_resources(binary, Path(td) / "store", probe_ws, clean_env())

    all_rounds: list[dict[str, Any]] = []
    summaries: list[dict[str, Any]] = []

    print(
        f"=== Scheduling Benchmark [{args.label}] binary={binary} "
        f"workers={worker_counts} machine_jobs={args.machine_jobs} rounds={args.rounds} ===",
        flush=True,
    )
    for scenario in scenarios:
        for w in worker_counts:
            group: list[dict[str, Any]] = []
            for r in range(args.rounds):
                rec = run_scenario_round(binary, scenario, w, args.machine_jobs, r, scratch_parent)
                group.append(rec)
                all_rounds.append(rec)
            s = summarize_group(group)
            summaries.append(s)
            print(
                f"  {scenario:<17} w={w:<2} j={s['machine_jobs']} | "
                f"wall={s['wall_ms_median']:7.1f}ms "
                f"tput={s['throughput_actions_per_sec_median']:5.1f}act/s "
                f"p50={s['worker_p50_ms_median']:6.1f}ms "
                f"p95={s['worker_p95_ms_median']:6.1f}ms "
                f"p99={s['worker_p99_ms_median']:6.1f}ms "
                f"max={s['worker_max_ms_median']:6.1f}ms "
                f"spread={s['cascade_spread_ms_median']:6.1f}ms "
                f"inv={s['fifo_inversions_median']:4.1f} slip={s['fifo_max_rank_slip_median']:3.1f} "
                f"exec={s['aggregate_executed_min']}..{s['aggregate_executed_max']}/{s['expected_executed']} "
                f"fail={s['total_failures']} bad={s['total_bad_outputs']} stale={s['total_stale_or_leaked']}",
                flush=True,
            )

    report = {
        "label": args.label,
        "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
        "platform": platform.platform(),
        "machine": platform.machine(),
        "cpus": os.cpu_count(),
        "host": host_snap.get("host", {}),
        "config": {
            "workers": worker_counts,
            "machine_jobs": args.machine_jobs,
            "rounds": args.rounds,
            "scenarios": scenarios,
        },
        "summaries": summaries,
        "rounds": all_rounds,
    }
    if args.json_out:
        out_path = Path(args.json_out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(report, indent=2) + "\n")
        print(f"wrote {out_path}", flush=True)

    any_fail = any(s["total_failures"] > 0 or s["total_bad_outputs"] > 0 or s["total_stale_or_leaked"] > 0 for s in summaries)
    return 1 if any_fail else 0


if __name__ == "__main__":
    raise SystemExit(main())
