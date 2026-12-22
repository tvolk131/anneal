#!/usr/bin/env python3
"""Compare two local CLIs in alternating order with fresh stores per observation."""

import argparse
import json
from pathlib import Path
import platform
import subprocess
import sys
import tempfile

import measure


def trial(binary):
    # Run in a new process so max child RSS excludes earlier observations.
    with tempfile.TemporaryDirectory(prefix="anneal-pair-") as scratch:
        path = Path(scratch) / "report.json"
        subprocess.run([sys.executable, "-B", str(Path(measure.__file__)), "--anneal", str(binary),
                        "--out", str(path)], check=True, stdout=subprocess.DEVNULL)
        return json.loads(path.read_text())


def summarize(pairs):
    measure.require(pairs and len(pairs) % 2 == 0, "expected balanced pairs")
    groups = {"before": [], "candidate": []}
    pins = {}
    for i, pair in enumerate(pairs):
        order = list(groups) if i % 2 == 0 else list(reversed(groups))
        measure.require([entry["arm"] for entry in pair] == order, "wrong order")
        for entry in pair:
            arm, doc = entry["arm"], entry["result"]
            measure.require(doc["fixture_sha256"] == measure.fixture_hash(), "fixture changed")
            measure.require(doc["cli_sha256"] == pins.setdefault(arm, doc["cli_sha256"]), "CLI changed")
            measure.require(len(doc["runs"]) == 1 and doc["summary"] == measure.summarize(doc["runs"]),
                            "invalid observation")
            groups[arm].extend(doc["runs"])
    return {key: measure.summarize(runs) for key, runs in groups.items()}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", type=Path, required=True)
    parser.add_argument("--anneal", type=Path, required=True)
    parser.add_argument("--pairs", type=int, default=4)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    measure.require(args.pairs > 0 and args.pairs % 2 == 0, "--pairs must be positive and even")
    arms = [("before", args.before), ("candidate", args.anneal)]
    pairs = []
    for i in range(args.pairs):
        print(f"Pair {i+1}/{args.pairs}, {arms[0][0]} first", flush=True)
        pairs.append([{"arm": label, "result": trial(path)} for label, path in arms])
        arms.reverse()
    doc = {"version": 1, "machine": platform.machine(), "pairs": pairs, "summary": summarize(pairs)}
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(doc, indent=2) + "\n")
    print(json.dumps(doc["summary"], indent=2))
