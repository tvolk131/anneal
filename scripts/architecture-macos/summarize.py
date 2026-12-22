#!/usr/bin/env python3
"""Print Markdown tables from bench.py JSONL (default docs/benchmarks/architecture-macos.jsonl)."""

import json
import statistics
import sys
from collections import defaultdict
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
MiB = 1024 * 1024


def med(xs):
    return statistics.median(xs) if xs else float("nan")


def rng(xs, fmt):
    return f"{fmt(med(xs))} ({fmt(min(xs))}–{fmt(max(xs))})"


def main():
    path = Path(sys.argv[1]) if len(sys.argv) > 1 else REPO / "docs/benchmarks/architecture-macos.jsonl"
    rows = [json.loads(line) for line in path.open()]
    by = defaultdict(list)
    for r in rows:
        by[r["kind"]].append(r)
    host = by["host"][0]
    print(f"Host: {host['cpu']}, {host['ncpu']} CPUs, macOS {host['macos']}, Python {host['python']}, "
          f"start load {host['loadavg']}, end load {by['done'][0]['loadavg'] if by['done'] else '?'}\n")
    for f in by["fixture"]:
        print(f"- fixture {f['tree']}: {f['files']} files, {f['symlinks']} symlinks, {f['dirs']} dirs, "
              f"{f['logical_bytes'] / MiB:.1f} MiB logical, {f['allocated_bytes'] / MiB:.1f} MiB allocated; "
              f"template materialize {f['template_materialize_s']:.3f} s")
    print()
    s = lambda x: f"{x:.3f}"
    m = lambda x: f"{x / MiB:+.0f}"
    order = ["cas_files_verify", "cas_files", "dir_clone", "dir_clone_checked", "cp_clone",
             "private_copy", "hardlink_farm", "warm_resync"]
    for tree in ("small", "large"):
        cyc = [r for r in by["cycle"] if r["tree"] == tree]
        if not cyc:
            continue
        loads = [r["loadavg"][0] for r in cyc]
        print(f"### {tree} tree — median (min–max) seconds over {len({r['round'] for r in cyc})} rounds, "
              f"1-min load {min(loads):.0f}–{max(loads):.0f}\n")
        print("| Strategy | Stage | Work | Teardown/reset | Cycle | Phys after stage MiB | Phys after work MiB | Protected diffs |")
        print("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")
        for st in order:
            rs = [r for r in cyc if r["strategy"] == st]
            if not rs:
                continue
            pd = sum(sum(r["protected_diffs"].values()) for r in rs)
            extra = ""
            if st == "hardlink_farm":
                extra = f" (victim content diffs {med([r['victim_content_diffs'] for r in rs]):.0f}/cycle)"
            if st == "warm_resync":
                extra = (f" (reset exact {sum(r['reset_exact'] for r in rs)}/{len(rs)}, "
                         f"repaired {med([r['reset_repaired'] for r in rs]):.0f}, "
                         f"removed {med([r['reset_removed'] for r in rs]):.0f})")
            print(f"| {st} | {rng([r['stage_s'] for r in rs], s)} | {rng([r['work_s'] for r in rs], s)} | "
                  f"{rng([r['teardown_s'] for r in rs], s)} | {rng([r['cycle_s'] for r in rs], s)} | "
                  f"{rng([r['phys_stage_bytes'] for r in rs], m)} | {rng([r['phys_work_bytes'] for r in rs], m)} | "
                  f"{pd}{extra} |")
        drift = sorted({r["null_drift_bytes"] for r in cyc})
        print(f"\nNull control (1 s idle free-space drift per round, MiB): "
              f"{', '.join(f'{d / MiB:+.0f}' for d in drift)}")
        print(f"Failed command exit codes: {sorted({r['failed_cmd_rc'] for r in cyc})}; "
              f"chmods needed per work: {sorted({r['chmods_needed'] for r in cyc})}; "
              f"teardown leftovers: {sum(bool(r.get('stage_left')) for r in cyc)}\n")
        td = [r for r in by["teardown"] if r["tree"] == tree]
        if td:
            print("| Teardown of | Method | Foreground s | Background s |")
            print("| --- | --- | ---: | ---: |")
            for stg in ("dir_clone", "private_copy"):
                for meth in ("rm -rf", "shutil.rmtree", "rename-away"):
                    rs = [r for r in td if r["stage"] == stg and r["method"] == meth]
                    bg = [r["background_s"] for r in rs if r["background_s"] is not None]
                    print(f"| {stg} | {meth} | {rng([r['foreground_s'] for r in rs], s)} | "
                          f"{rng(bg, s) if bg else '—'} |")
            print()
    for r in by["final_integrity"]:
        print(f"Final integrity {r['tree']}: {r['protected_diffs']}")
    print("\n### Clone semantics (edge tree)\n")
    for r in by["probe_semantics"]:
        print(f"- {r['method']}: ok={r['ok']} {r.get('error', '')} hardlink pair preserved="
              f"{r.get('hardlink_pair_preserved')} rm -rf rc={r.get('rm_rf_rc')} left={r.get('rm_rf_left')}"
              f" rejected={r.get('rejected')}")
        for k, v in (r.get("entries") or {}).items():
            if v not in ("same",) and not v.startswith("nlink:1") or "mtime" in v or "SAME" in v:
                print(f"    - {k}: {v}")
    for r in by["probe_semantics_source"]:
        print(f"- source unchanged by cloning: {r['unchanged']}")
    print("\n### Isolation matrix (input/host changed? rc)\n")
    print("| Op | native clone | native reuse | seatbelt clone | seatbelt reuse |")
    print("| --- | --- | --- | --- | --- |")
    cell = {}
    ops = []
    for r in by["probe_isolation"]:
        if r["op"] not in ops:
            ops.append(r["op"])
        tag = []
        if r["input_source_content_diffs"]:
            tag.append("**input mutated**")
        elif r["input_source_diffs"]:
            tag.append("input metadata")
        if r["host_file_diffs"]:
            tag.append("**host mutated**")
        if (r["input_source_diffs"] or r["host_file_diffs"]) and r["stat_inventory_detects"]:
            tag.append("inventory sees it")
        tag.append(f"rc {r['rc']}")
        cell[(r["op"], r["isolation"], r["layout"])] = ", ".join(tag)
    for op in ops:
        print(f"| {op} | " + " | ".join(cell.get((op, i, l), "") for i in ("native", "seatbelt")
                                        for l in ("clone", "reuse")) + " |")
    print("\n### Teardown hazards\n")
    for r in by["probe_teardown"]:
        print(f"- {r['case']} / {r['method']}: ok={r['ok']} left={r['left_behind']}")
    for r in by["probe_cow"]:
        print(f"\nCOW granularity ({r['file_mib']} MiB file): " + "; ".join(
            f"clone {x['clone_bytes'] / MiB:+.1f} MiB, 1 MiB write {x['write_1MiB_bytes'] / MiB:+.1f} MiB"
            for x in r["samples"]) + f"; source stable {r['source_sha_stable']}")


if __name__ == "__main__":
    main()
