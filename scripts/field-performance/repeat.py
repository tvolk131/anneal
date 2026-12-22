"""Compare repeated fully cached Cargo runs, alternating releases after warmup."""
import argparse
import hashlib
import json
import os
from pathlib import Path
from statistics import median
import tempfile

from profile import BUILDERS, anneal_env, run_timed


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--before", required=True, type=Path)
    ap.add_argument("--after", required=True, type=Path)
    ap.add_argument("--out", required=True, type=Path)
    ap.add_argument("--rounds", type=int, default=20)
    args = ap.parse_args()
    if args.rounds < 2 or args.rounds % 2:
        ap.error("use a positive, even number of rounds")
    binaries = {"before": args.before.resolve(), "after": args.after.resolve()}
    report = {"sha256": {k: hashlib.sha256(v.read_bytes()).hexdigest() for k, v in binaries.items()},
              "load_before": os.getloadavg(), "samples": []}
    with tempfile.TemporaryDirectory() as tmp:
        for label in binaries:
            root = Path(tmp) / label
            root.mkdir()
            BUILDERS["rust"](root)
        # Two excluded pairs cover cold execution and the first cache read.
        for i in range(-2, args.rounds):
            for label in reversed(binaries) if i % 2 else binaries:
                binary = binaries[label]
                root = Path(tmp) / label
                timed = run_timed([str(binary), "verify", "--full", "--json"], root,
                                  env=anneal_env(dict(os.environ), binary))
                doc = json.loads(timed["stdout"])
                if not (doc["ok"] and doc["complete"]):
                    raise RuntimeError("incomplete verification")
                summary = doc["summary"]
                if i >= 0:
                    if summary["executed"] or summary["remote_hits"] or not summary["local_hits"]:
                        raise RuntimeError(f"unexpected cache state {summary}")
                    report["samples"].append({"pair": i + 1, "release": label,
                                               "wall_ms": timed["wall_ms"],
                                               "cpu_ms": timed["cpu_total_ms"], **summary})
    report["load_after"] = os.getloadavg()
    for label in binaries:
        report[label] = {key: median(row[key] for row in report["samples"] if row["release"] == label)
                         for key in ("wall_ms", "cpu_ms")}
        print(label, report[label])
    args.out.write_text(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    main()
