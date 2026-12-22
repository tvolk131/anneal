#!/usr/bin/env python3
"""Run the adversarial Cargo checkpoint scenarios against several builds.

Usage (inside `nix develop`):

    scripts/architecture-checkpoints/measure.py \
        --test target/debug/deps/architecture_checkpoints-<hash> \
        --build before=target/architecture/before \
        --build after=target/debug \
        --reps 3 --out docs/benchmarks/architecture-checkpoints.jsonl

Each `--build LABEL=DIR` needs `DIR/anneal` and `DIR/anneal-rustc-wrapper`.
The script runs every test once per repetition and build, serially, and writes
one JSON line per step with the build label, repetition and test verdict. It
then prints the medians per step. Scratch goes under `$TMPDIR`.
"""

import argparse
import json
import os
import statistics
import subprocess
import sys
import tempfile
from collections import defaultdict


def run(test, label, build_dir, rep, out):
    with tempfile.NamedTemporaryFile("r", suffix=".jsonl") as log:
        env = dict(
            os.environ,
            ANNEAL_ARCHITECTURE_BIN=os.path.abspath(os.path.join(build_dir, "anneal")),
            ANNEAL_ARCHITECTURE_WRAPPER=os.path.abspath(
                os.path.join(build_dir, "anneal-rustc-wrapper")
            ),
            ANNEAL_ARCHITECTURE_LOG=log.name,
        )
        proc = subprocess.run(
            [test, "--test-threads", "1"], env=env, capture_output=True, text=True
        )
        verdicts = {}
        for line in proc.stdout.splitlines():
            if line.startswith("test ") and " ... " in line:
                name, verdict = line[5:].split(" ... ", 1)
                verdicts[name] = verdict.strip()
        rows = [json.loads(line) for line in log.read().splitlines() if line]
    for row in rows:
        row.update(build=label, rep=rep, verdict=verdicts.get(row["test"], "?"))
        out.write(json.dumps(row, sort_keys=True) + "\n")
    return rows


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--test", required=True)
    parser.add_argument("--build", action="append", required=True)
    parser.add_argument("--reps", type=int, default=3)
    parser.add_argument("--out", required=True)
    args = parser.parse_args()
    builds = [b.split("=", 1) for b in args.build]
    rows = []
    with open(args.out, "w") as out:
        for rep in range(args.reps):
            for label, build_dir in builds:
                rows += run(args.test, label, build_dir, rep, out)
    groups = defaultdict(list)
    for row in rows:
        groups[(row["test"], row["step"], row["build"])].append(row)
    print("| Test | Step | Build | State | Exit | Hits | Compile ms | Checkpoint ms | Total ms |")
    print("| --- | --- | --- | --- | ---: | ---: | ---: | ---: | ---: |")
    for (test, step, build), group in groups.items():
        ct = [g["cargo_test"] or {} for g in group]
        med = lambda key: int(statistics.median(c.get(key, 0) for c in ct))
        states = "/".join(sorted({c.get("state", "?") for c in ct}))
        exits = "/".join(sorted({str(g["exit"]) for g in group}))
        hits = "/".join(sorted({str(g["workspace_test_hits"]) for g in group}))
        print(
            f"| {test} | {step} | {build} | {states} | {exits} | {hits} | "
            f"{med('compile_ms')} | {med('checkpoint_ms')} | {med('total_ms')} |"
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
