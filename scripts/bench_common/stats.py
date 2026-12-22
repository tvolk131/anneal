"""Summary statistics and formatting shared by benchmark reports."""

from __future__ import annotations

import math
import statistics


def summary_stats(values: list[float]) -> dict[str, float] | None:
    if not values:
        return None
    ordered = sorted(values)
    p95_idx = min(len(ordered) - 1, max(0, math.ceil(0.95 * len(ordered)) - 1))
    return {
        "count": len(ordered),
        "median": round(statistics.median(ordered), 2),
        "mean": round(statistics.mean(ordered), 2),
        "min": round(ordered[0], 2),
        "max": round(ordered[-1], 2),
        "p95": round(ordered[p95_idx], 2),
    }


def mib(byte_val: float | int | None) -> float | None:
    if byte_val is None:
        return None
    return round(float(byte_val) / (1024.0 * 1024.0), 2)


def fmt_ms(s: dict[str, float] | None) -> str:
    if not s:
        return "n/a"
    return f"{s['median']:.1f} ms ({s['min']:.1f}–{s['max']:.1f})"
