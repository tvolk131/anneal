#!/usr/bin/env python3
"""Summarize architecture-persistent records into JSON plus Markdown tables (stdout).

Usage: summarize.py RECORDS.jsonl SUMMARY.json [--repro repro.jsonl] [--guard-v1 partial.jsonl]
Medians are per series: variants are only compared within the interleaved rounds that measured them.
"""

from __future__ import annotations

import argparse
import json
import math
import statistics
from collections import defaultdict
from pathlib import Path

ORDER = ["oracle", "native", "persistent", "persistent-guarded", "persistent-inplace",
         "persistent-guarded-inplace", "anneal-release", "anneal-debug"]


def med(xs):
    return round(statistics.median(xs), 3) if xs else None


def cell(rs):
    keep = lambda k: [r[k] for r in rs if k in r]  # noqa: E731
    return {
        "n": len(rs), "wall_s": med(keep("wall_s")), "cpu_s": med(keep("cpu_s")),
        "disk_mib": round(med(keep("disk_bytes")) / 2**20, 1), "units_rebuilt": med(keep("units_rebuilt")),
        "matches_oracle": sum(r["matches_oracle"] for r in rs),
        "failed": sorted({n for r in rs for n in r["signature"]["failed"]}),
        "absorbed_writes": sorted({w for r in rs for w in r.get("absorbed_writes", [])}),
        "exec_overhead_s": med([r["clone_s"] + r["discard_s"] for r in rs if "clone_s" in r]),
        "tests_s": med(keep("tests_s")), "cargo_s": med(keep("cargo_s")), "guard_s": med(keep("guard_s")),
        "fingerprints_stripped": med([r["guard"].get("fingerprints_stripped", 0) for r in rs if "guard" in r]),
        "anneal_executed": med([r["summary"]["executed"] for r in rs if r.get("summary")]),
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("records", type=Path)
    ap.add_argument("summary", type=Path)
    ap.add_argument("--repro", type=Path)
    ap.add_argument("--guard-v1", type=Path)
    a = ap.parse_args()
    rows = [json.loads(line) for line in a.records.open()]
    steps = [r for r in rows if r.get("kind") == "step"]
    out = {"meta": rows[0], "series": {}}
    for series in dict.fromkeys(r.get("series", "clone-exes") for r in steps):
        rs = [r for r in steps if r.get("series", "clone-exes") == series]
        variants = [v for v in ORDER if any(r["variant"] == v for r in rs)]
        order = list(dict.fromkeys(r["step"] for r in rs))
        by = defaultdict(list)
        for r in rs:
            by[(r["step"], r["variant"])].append(r)
        table = {s: {v: cell(by[(s, v)]) for v in variants} for s in order}
        warm = [s for s in order if s != "cold"]
        totals = {v: {"warm_wall_s": round(math.fsum(table[s][v]["wall_s"] for s in warm), 2),
                      "warm_cpu_s": round(math.fsum(table[s][v]["cpu_s"] for s in warm), 2),
                      "warm_steps_matching_oracle": sum(table[s][v]["matches_oracle"] == table[s][v]["n"] for s in warm),
                      "warm_steps": len(warm), "final_disk_mib": table[order[-1]][v]["disk_mib"]} for v in variants}
        loads = [r["loadavg_1m"] for r in rs]
        out["series"][series] = {"rounds": sorted({r["round"] for r in rs}),
                                 "loadavg_1m": {"min": min(loads), "median": med(loads), "max": max(loads)},
                                 "steps": table, "totals": totals}
        print(f"\n### {series} (rounds {out['series'][series]['rounds']}, load {out['series'][series]['loadavg_1m']})\n")
        print("| Step | " + " | ".join(variants) + " |\n| --- |" + " ---: |" * len(variants))
        for s in order:
            print(f"| `{s}` | " + " | ".join(
                f"{c['wall_s']:.2f} / {c['cpu_s']:.1f}" + ("" if c["matches_oracle"] == c["n"] else f" ✗{c['n'] - c['matches_oracle']}/{c['n']}")
                for c in (table[s][v] for v in variants)) + " |")
        print("| warm total | " + " | ".join(f"{totals[v]['warm_wall_s']:.1f} / {totals[v]['warm_cpu_s']:.1f}" for v in variants) + " |")
        print("| warm steps = oracle | " + " | ".join(f"{totals[v]['warm_steps_matching_oracle']}/{totals[v]['warm_steps']}" for v in variants) + " |")
        print("| final disk MiB | " + " | ".join(f"{totals[v]['final_disk_mib']}" for v in variants) + " |")
    if a.repro:
        out["anneal_isolation"] = [json.loads(line) for line in a.repro.open()]
    if a.guard_v1:  # first guard design: strip only run-build-script fingerprints (superseded)
        out["guard_v1_undeclared_edit"] = [
            {k: r[k] for k in ("round", "variant", "signature", "guard", "units_rebuilt", "matches_oracle") if k in r}
            for r in map(json.loads, a.guard_v1.open())
            if r.get("step") == "undeclared_edit" and r["variant"] in ("oracle", "persistent-guarded")]
    a.summary.write_text(json.dumps(out, indent=1) + "\n")


if __name__ == "__main__":
    main()
