#!/usr/bin/env python3
"""Interleaved warm-hit timings for two hash-verifying Anneal binaries.

Each binary gets a fresh store, shared across its own independent workspaces.
Check all output bytes before and after timing. The existing run.py covers
fault injection, edits, sampled challenges, and cold builds.
"""
from __future__ import annotations

import argparse
import json
import statistics
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from preflight import inspect_host, sha256_file
from runner import MAX_ALLOWED_WORKERS, _run_anneal_build, interleaved_binaries
from workloads import (
    LARGE_EXPECTED_ACTIONS,
    LARGE_TARGET,
    TREE_EXPECTED_ACTIONS,
    TREE_TARGET,
    outputs_to_digest_map,
    query_target_outputs_detailed,
    stage_integrity_workspace,
    verify_cas_outputs_on_disk,
)

# Include the upstream products in the independent before/after disk audit.
CASES = [
    (LARGE_TARGET, LARGE_EXPECTED_ACTIONS, ["//:large_a", "//:large_b"]),
    (TREE_TARGET, TREE_EXPECTED_ACTIONS, ["//:asset_tree"]),
    ("//:copies", 1, []),
]


def prepare(ws: Path) -> None:
    stage_integrity_workspace(ws)
    with (ws / "BUILD.anneal").open("a") as build:
        build.write("""
genrule(
    name = "copies",
    srcs = ["gen_large.py"],
    outs = ["a.bin", "b.bin", "c.bin"],
    toolchains = ["python", "posix-runtime"],
    cmd = "python3 gen_large.py identical 24 a.bin && cp a.bin b.bin && cp a.bin c.bin",
    deterministic = True,
)
""")


def audit(binary, ws, store, tmp):
    digests = {}
    for target, _, upstream in CASES:
        for name in [*upstream, target]:
            outputs = query_target_outputs_detailed(
                anneal_bin=binary, ws=ws, store_dir=store, tmpdir=tmp, target=name
            )
            if not outputs or not verify_cas_outputs_on_disk(store, outputs)["disk_blobs_ok"]:
                raise RuntimeError(f"Output verification failed for {name}")
            digests[name] = outputs_to_digest_map(outputs)
    if len(digests["//:copies"]) != 3 or len(set(digests["//:copies"].values())) != 1:
        raise RuntimeError("Expected three names for one content address")
    return digests


def measure(root, binaries, rounds, workers):
    def workspace(role, index):
        return root / role / f"work-{index}"

    def run(role, binary, target, count, index, cold=False):
        result = _run_anneal_build(
            anneal_bin=binary, ws=workspace(role, index),
            store_dir=root / role / "store", tmpdir=root, target=target
        )
        expected = (count, 0) if cold else (0, count)
        if not result["ok"] or (result["executed"], result["local_hits"]) != expected:
            raise RuntimeError(f"{role} {target} expected executed/hits {expected}: {result}")
        return result["user_cpu_ms"] + result["sys_cpu_ms"]

    controls = None
    for role, binary in binaries:
        for index in range(max(workers)):
            prepare(workspace(role, index))
        for target, count, _ in CASES:
            run(role, binary, target, count, 0, cold=True)
            for index in range(max(workers)):
                run(role, binary, target, count, index)
        observed = audit(binary, workspace(role, 0), root / role / "store", root)
        if controls is not None and controls != observed:
            raise RuntimeError("Cold builds disagree between binaries")
        controls = observed

    rows = []
    with ThreadPoolExecutor(max_workers=max(workers)) as pool:
        for n in workers:
            for target, count, _ in CASES:
                for r in range(1, rounds + 1):
                    for role, binary in interleaved_binaries(binaries, r):
                        start = time.perf_counter()
                        futures = [pool.submit(run, role, binary, target, count, i) for i in range(n)]
                        cpu = sum(f.result() for f in futures)
                        elapsed = (time.perf_counter() - start) * 1000
                        rows.append(dict(workers=n, target=target, round=r, role=role,
                                         wall_ms=round(elapsed, 3), cpu_ms=round(cpu, 3)))
    for role, binary in binaries:
        if controls != audit(binary, workspace(role, 0), root / role / "store", root):
            raise RuntimeError(f"{role} changed outputs during warm hits")
    return dict(controls=controls, samples=rows)


def summarize(rows):
    medians = []
    for n, target in sorted({(row["workers"], row["target"]) for row in rows}):
        case = [row for row in rows if row["workers"] == n and row["target"] == target]
        result = dict(workers=n, target=target)
        for metric in ("wall_ms", "cpu_ms"):
            for role in ("baseline", "candidate"):
                result[f"{role}_{metric}"] = round(statistics.median(
                    row[metric] for row in case if row["role"] == role
                ), 3)
        medians.append(result)
    return medians


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=Path, required=True)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--json-out", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=12)
    parser.add_argument("--workers", type=int, nargs="+", default=[1, 6])
    args = parser.parse_args()
    if args.rounds < 2 or args.rounds % 2:
        parser.error("Use an even number of rounds of at least two for balanced AB/BA order")
    if not all(1 <= n <= MAX_ALLOWED_WORKERS for n in args.workers):
        parser.error(f"Use 1..{MAX_ALLOWED_WORKERS} workers")
    binaries = [("baseline", args.baseline), ("candidate", args.candidate)]
    report = dict(version=1, host=inspect_host(), rounds=args.rounds,
                  binaries={role: sha256_file(path) for role, path in binaries})
    with tempfile.TemporaryDirectory(prefix="anneal-warm-hits-") as tmp:
        report.update(measure(Path(tmp).resolve(), binaries, args.rounds, sorted(set(args.workers))))
    report["medians"] = summarize(report["samples"])
    args.json_out.parent.mkdir(parents=True, exist_ok=True)
    args.json_out.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n")
    print(json.dumps(report["medians"], indent=2))


if __name__ == "__main__":
    main()
