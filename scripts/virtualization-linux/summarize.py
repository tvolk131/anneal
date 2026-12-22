#!/usr/bin/env python3
"""Summarize bind-bench JSON lines: median ms and success count per cell."""
import collections
import json
import statistics
import sys

cells = collections.defaultdict(list)
for path in sys.argv[1:]:
    with open(path) as f:
        for line in f:
            r = json.loads(line)
            cells[(r["label"], r["layout"], r["files"])].append(r)

layouts = sorted({k[1] for k in cells})
labels = sorted({k[0] for k in cells}, key=lambda l: (l != "before", l))
sizes = sorted({k[2] for k in cells})
print("| Inputs | Layout | " + " | ".join(labels) + " |")
print("| ---: | --- | " + " | ".join("---:" for _ in labels) + " |")
for size in sizes:
    for layout in layouts:
        row = []
        for label in labels:
            runs = cells.get((label, layout, size))
            if not runs:
                row.append("—")
                continue
            ok = sum(r["ok"] for r in runs)
            med = statistics.median(r["ms"] for r in runs)
            row.append(f"{med:,.0f} ms" if ok == len(runs) else f"fails ({ok}/{len(runs)} ok)")
        print(f"| {size:,} | {layout} | " + " | ".join(row) + " |")
