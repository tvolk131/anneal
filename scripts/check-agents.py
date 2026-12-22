"""Validate and compare JSONL telemetry from scripts/bench-agents.py.

See docs/benchmarks/gates.md for usage and CI gate conventions.
"""

from __future__ import annotations

import argparse
import json
import math
import statistics
from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path

DEFAULT_PHASES: tuple[str, ...] = ("fresh", "noop", "edit", "test")
KNOWN_BATCH_PHASES: frozenset[str] = frozenset(DEFAULT_PHASES)
READ_PROBE_PHASES: frozenset[str] = frozenset(
    ("read_first", "read_repeat", "read_after_advice", "read_repeat_after_advice")
)
MEMORY_METRICS: tuple[str, ...] = ("peak_anon_mib", "peak_total_mib")
REQUIRED_BATCH_NUMBERS: tuple[str, ...] = (
    "wall_s",
    "first_s",
    "median_s",
    "last_s",
    "peak_anon_mib",
    "peak_total_mib",
    "cpu_s",
)
OPTIONAL_BATCH_NUMBERS: tuple[str, ...] = (
    "io_stall_s",
    "memory_stall_s",
    "read_mib",
    "write_mib",
    "device_busy_s",
    "device_read_mib",
    "device_write_mib",
    "dataset_read_mib",
    "dataset_write_mib",
)
REQUIRED_ANNEAL_JOB_INTS: tuple[str, ...] = ("executed", "hits", "misses", "stores")
OPTIONAL_ANNEAL_JOB_INTS: tuple[str, ...] = ("peer_reuses", "shared_artifacts")
ANNEAL_CACHE_COUNTER_FIELDS: tuple[str, ...] = (
    "hits",
    "misses",
    "stores",
    *OPTIONAL_ANNEAL_JOB_INTS,
)
FLOAT_EPS = 1e-9


@dataclass(frozen=True)
class BatchRecord:
    tool: str
    phase: str
    agents: frozenset[str]
    wall_s: float
    peak_anon_mib: float
    peak_total_mib: float
    hits: int | None
    misses: int | None
    stores: int | None
    executed: int | None
    noop_nonzero_agents: tuple[tuple[str, int], ...]
    source: str

    def memory_value(self, metric: str) -> float:
        return self.peak_anon_mib if metric == "peak_anon_mib" else self.peak_total_mib


def _reject_non_finite(token: str) -> None:
    raise ValueError(f"non-finite JSON number {token!r}")


def _is_int(value: object) -> bool:
    return isinstance(value, int) and not isinstance(value, bool)


def _is_number(value: object) -> bool:
    return (
        isinstance(value, (int, float))
        and not isinstance(value, bool)
        and math.isfinite(value)
    )


def _is_non_empty_str(value: object) -> bool:
    return isinstance(value, str) and bool(value.strip())


def _parse_record(raw: dict, location: str) -> tuple[BatchRecord | None, list[str]]:
    errors: list[str] = []
    tool = raw.get("tool")
    phase = raw.get("phase")
    if not _is_non_empty_str(tool):
        errors.append(f"{location}: missing or invalid 'tool'")
    if not _is_non_empty_str(phase):
        errors.append(f"{location}: missing or invalid 'phase'")
    if errors:
        return None, errors

    assert isinstance(tool, str) and isinstance(phase, str)
    if phase in READ_PROBE_PHASES:
        if tool != "cargo":
            errors.append(
                f"{location}: read probe phase {phase!r} requires tool 'cargo'"
            )
        if not (_is_number(raw.get("wall_s")) and raw["wall_s"] >= 0):
            errors.append(f"{location}: read probe missing non-negative 'wall_s'")
        if not (_is_int(raw.get("requests")) and raw["requests"] > 0):
            errors.append(f"{location}: read probe missing positive integer 'requests'")
        if not (_is_int(raw.get("read_bytes")) and raw["read_bytes"] > 0):
            errors.append(
                f"{location}: read probe missing positive integer 'read_bytes'"
            )
        return None, errors

    if phase not in KNOWN_BATCH_PHASES:
        return None, [f"{location}: unknown phase {phase!r}"]

    for field in REQUIRED_BATCH_NUMBERS:
        value = raw.get(field)
        if not (_is_number(value) and value >= 0):
            errors.append(
                f"{location}: missing or invalid non-negative number {field!r}"
            )
    for field in OPTIONAL_BATCH_NUMBERS:
        if field in raw:
            value = raw[field]
            if not (_is_number(value) and value >= 0):
                errors.append(f"{location}: invalid non-negative number {field!r}")

    jobs = raw.get("jobs")
    if not isinstance(jobs, list) or not jobs:
        errors.append(f"{location}: 'jobs' must be a non-empty list")
        return None, errors

    anneal = tool != "cargo"
    seen_agents: set = set()
    times: list[float] = []
    hits_total = 0
    misses_total = 0
    stores_total = 0
    executed_total = 0
    noop_nonzero: list[tuple[str, int]] = []

    for idx, job in enumerate(jobs):
        if not isinstance(job, dict):
            errors.append(f"{location}: jobs[{idx}] must be an object")
            continue
        agent = job.get("agent")
        if not _is_non_empty_str(agent):
            errors.append(f"{location}: jobs[{idx}] missing or invalid 'agent'")
        else:
            if agent in seen_agents:
                errors.append(f"{location}: duplicate agent {agent!r} in jobs")
            seen_agents.add(agent)
        seconds = job.get("seconds")
        if not (_is_number(seconds) and seconds >= 0):
            errors.append(f"{location}: jobs[{idx}] missing or invalid 'seconds'")
        else:
            times.append(float(seconds))

        if anneal:
            job_ints_valid = True
            for field in REQUIRED_ANNEAL_JOB_INTS:
                value = job.get(field)
                if not (_is_int(value) and value >= 0):
                    errors.append(
                        f"{location}: jobs[{idx}] missing or invalid non-negative integer {field!r}"
                    )
                    job_ints_valid = False
            for field in OPTIONAL_ANNEAL_JOB_INTS:
                if field in job and not (_is_int(job[field]) and job[field] >= 0):
                    errors.append(
                        f"{location}: jobs[{idx}] invalid non-negative integer {field!r}"
                    )
                    job_ints_valid = False
            if job_ints_valid:
                if job["stores"] > job["misses"]:
                    errors.append(
                        f"{location}: jobs[{idx}] stores={job['stores']} exceeds misses={job['misses']}"
                    )
                if job["executed"] == 0:
                    nonzero_cache = [
                        f"{field}={job[field]}"
                        for field in ANNEAL_CACHE_COUNTER_FIELDS
                        if job.get(field, 0) > 0
                    ]
                    if nonzero_cache:
                        errors.append(
                            f"{location}: jobs[{idx}] has executed=0 with non-zero compiler cache "
                            f"counter(s) ({', '.join(nonzero_cache)})"
                        )
            if not errors:
                hits_total += job["hits"]
                misses_total += job["misses"]
                stores_total += job["stores"]
                executed_total += job["executed"]
                if phase == "noop" and job["executed"] != 0:
                    noop_nonzero.append((agent, job["executed"]))

    if errors:
        return None, errors

    first_s = float(raw["first_s"])
    median_s = float(raw["median_s"])
    last_s = float(raw["last_s"])
    if not (first_s <= median_s <= last_s):
        errors.append(
            f"{location}: summary times out of order (first_s={first_s}, median_s={median_s}, last_s={last_s})"
        )
    if abs(first_s - min(times)) > 1e-6:
        errors.append(
            f"{location}: first_s={first_s} does not match min(jobs.seconds)={min(times)}"
        )
    if abs(last_s - max(times)) > 1e-6:
        errors.append(
            f"{location}: last_s={last_s} does not match max(jobs.seconds)={max(times)}"
        )
    expected_median = statistics.median(times)
    if abs(median_s - expected_median) > 1e-6:
        errors.append(
            f"{location}: median_s={median_s} does not match median(jobs.seconds)={expected_median}"
        )
    if errors:
        return None, errors

    record = BatchRecord(
        tool=tool,
        phase=phase,
        agents=frozenset(seen_agents),
        wall_s=float(raw["wall_s"]),
        peak_anon_mib=float(raw["peak_anon_mib"]),
        peak_total_mib=float(raw["peak_total_mib"]),
        hits=hits_total if anneal else None,
        misses=misses_total if anneal else None,
        stores=stores_total if anneal else None,
        executed=executed_total if anneal else None,
        noop_nonzero_agents=tuple(noop_nonzero),
        source=location,
    )
    return record, []


def load_dataset(
    paths: Sequence[Path], label: str
) -> tuple[dict[tuple[str, str], BatchRecord], list[str], list[str]]:
    records: dict[tuple[str, str], BatchRecord] = {}
    tool_order: list[str] = []
    errors: list[str] = []

    for path in paths:
        try:
            text = path.read_text(encoding="utf-8")
        except OSError as exc:
            errors.append(f"{label}: cannot read {path}: {exc}")
            continue
        non_empty = 0
        for lineno, line in enumerate(text.splitlines(), 1):
            stripped = line.strip()
            if not stripped:
                continue
            non_empty += 1
            location = f"{path}:{lineno}"
            try:
                parsed = json.loads(stripped, parse_constant=_reject_non_finite)
            except ValueError as exc:
                errors.append(f"{label}: {location}: invalid JSON ({exc})")
                continue
            if not isinstance(parsed, dict):
                errors.append(f"{label}: {location}: expected JSON object")
                continue
            record, rec_errors = _parse_record(parsed, location)
            if rec_errors:
                errors.extend(f"{label}: {err}" for err in rec_errors)
                continue
            if record is None:
                continue
            key = (record.tool, record.phase)
            if key in records:
                errors.append(
                    f"{label}: duplicate record for tool {record.tool!r} phase {record.phase!r} "
                    f"at {location} (first seen at {records[key].source})"
                )
                continue
            records[key] = record
            if record.tool not in tool_order:
                tool_order.append(record.tool)
        if non_empty == 0:
            errors.append(f"{label}: {path}: empty JSONL file")

    if not records and not errors:
        errors.append(f"{label}: no batch records found")
    return records, tool_order, errors


def relative_pct(candidate: float, baseline: float) -> float:
    if baseline == 0.0:
        return 0.0 if candidate == 0.0 else math.inf
    return (candidate - baseline) / baseline * 100.0


def _fmt_pct(pct: float) -> str:
    if math.isinf(pct):
        return "+inf%" if pct > 0 else "-inf%"
    return f"{pct:+.1f}%"


def _format_table(
    headers: Sequence[str], rows: Sequence[Sequence[str]], right_align: Sequence[bool]
) -> list[str]:
    widths = [len(h) for h in headers]
    for row in rows:
        for i, cell in enumerate(row):
            widths[i] = max(widths[i], len(cell))

    def fmt_row(cells: Sequence[str]) -> str:
        parts = [
            cell.rjust(widths[i]) if right_align[i] else cell.ljust(widths[i])
            for i, cell in enumerate(cells)
        ]
        return "  ".join(parts).rstrip()

    lines = [fmt_row(headers), "  ".join("-" * w for w in widths)]
    lines.extend(fmt_row(row) for row in rows)
    return lines


def check_runs(
    candidate_paths: Sequence[Path],
    *,
    baseline_paths: Sequence[Path] = (),
    required_phases: Sequence[str] = DEFAULT_PHASES,
    required_tools: Sequence[str] | None = None,
    expected_agents: int | None = None,
    max_wall_regression_pct: float | None = None,
    max_memory_regression_pct: float | None = None,
    memory_metric: str = "peak_anon_mib",
) -> tuple[bool, str, list[str]]:
    cand_records, cand_tools, failures = load_dataset(candidate_paths, "candidate")
    base_records: dict[tuple[str, str], BatchRecord] = {}
    base_tools: list[str] = []
    if baseline_paths:
        base_records, base_tools, base_errors = load_dataset(baseline_paths, "baseline")
        failures.extend(base_errors)

    phases = tuple(dict.fromkeys(required_phases))
    if required_tools is not None:
        dedup_tools = tuple(dict.fromkeys(required_tools))
        tools = [t for t in dedup_tools if t in cand_tools]
        for missing in dedup_tools:
            if missing not in cand_tools:
                failures.append(
                    f"coverage: required tool {missing!r} missing from candidate"
                )
    else:
        tools = list(cand_tools)

    checked_records: list[BatchRecord] = []
    for tool in tools:
        for phase in phases:
            rec = cand_records.get((tool, phase))
            if rec is None:
                failures.append(f"coverage: tool {tool!r} missing phase {phase!r}")
            else:
                checked_records.append(rec)

    ref_agents: frozenset[str] | None = None
    ref_label = ""
    for rec in checked_records:
        if ref_agents is None:
            ref_agents = rec.agents
            ref_label = f"{rec.tool}/{rec.phase}"
        elif rec.agents != ref_agents:
            missing = sorted(ref_agents - rec.agents)
            extra = sorted(rec.agents - ref_agents)
            failures.append(
                f"coverage: tool {rec.tool!r} phase {rec.phase!r} agents differ from {ref_label} "
                f"(missing={missing}, extra={extra})"
            )
        if expected_agents is not None and len(rec.agents) != expected_agents:
            failures.append(
                f"coverage: tool {rec.tool!r} phase {rec.phase!r} has {len(rec.agents)} agents, "
                f"expected {expected_agents}"
            )

    for rec in checked_records:
        if rec.tool == "cargo":
            continue
        if rec.phase == "noop" and rec.noop_nonzero_agents:
            detail = ", ".join(
                f"{name}={count}" for name, count in rec.noop_nonzero_agents
            )
            failures.append(
                f"noop: tool {rec.tool!r} executed actions during noop ({detail})"
            )
        if rec.phase == "fresh" and len(rec.agents) > 1 and (rec.hits or 0) <= 0:
            failures.append(
                f"cache: tool {rec.tool!r} phase 'fresh' recorded 0 compiler hits across "
                f"{len(rec.agents)} agents"
            )

    matched_pairs: list[tuple[BatchRecord, BatchRecord, float, float]] = []
    if baseline_paths:
        for rec in checked_records:
            base = base_records.get((rec.tool, rec.phase))
            if base is None:
                failures.append(
                    f"baseline: missing matching record for tool {rec.tool!r} phase {rec.phase!r}"
                )
                continue
            if base.agents != rec.agents:
                failures.append(
                    f"baseline: tool {rec.tool!r} phase {rec.phase!r} agent mismatch "
                    f"(baseline={sorted(base.agents)}, candidate={sorted(rec.agents)})"
                )
                continue
            wall_pct = relative_pct(rec.wall_s, base.wall_s)
            mem_pct = relative_pct(
                rec.memory_value(memory_metric), base.memory_value(memory_metric)
            )
            matched_pairs.append((rec, base, wall_pct, mem_pct))

            if (
                max_wall_regression_pct is not None
                and wall_pct > max_wall_regression_pct + FLOAT_EPS
            ):
                failures.append(
                    f"regression: tool {rec.tool!r} phase {rec.phase!r} wall_s "
                    f"{_fmt_pct(wall_pct)} ({base.wall_s:.3f}s -> {rec.wall_s:.3f}s, "
                    f"limit +{max_wall_regression_pct:.1f}%)"
                )
            if (
                max_memory_regression_pct is not None
                and mem_pct > max_memory_regression_pct + FLOAT_EPS
            ):
                failures.append(
                    f"regression: tool {rec.tool!r} phase {rec.phase!r} {memory_metric} "
                    f"{_fmt_pct(mem_pct)} ({base.memory_value(memory_metric):.0f} -> "
                    f"{rec.memory_value(memory_metric):.0f} MiB, "
                    f"limit +{max_memory_regression_pct:.1f}%)"
                )

        if checked_records and not matched_pairs:
            failures.append("baseline: no matching (tool, phase) pairs compared")

    mem_label = "Anon" if memory_metric == "peak_anon_mib" else "Total"
    agent_summary = str(len(ref_agents)) if ref_agents is not None else "0"
    lines: list[str] = []
    if baseline_paths:
        lines.append(
            f"Checked {len(candidate_paths)} candidate file(s) against {len(baseline_paths)} "
            f"baseline file(s): {len(tools)} tool(s), {len(phases)} phase(s), {agent_summary} agent(s)"
        )
        bounds: list[str] = []
        if max_wall_regression_pct is not None:
            bounds.append(f"wall_s <= +{max_wall_regression_pct:.1f}%")
        if max_memory_regression_pct is not None:
            bounds.append(f"{memory_metric} <= +{max_memory_regression_pct:.1f}%")
        if bounds:
            lines.append("Bounds: " + ", ".join(bounds))
        extra_base_tools = [t for t in base_tools if t not in tools]
        if extra_base_tools:
            lines.append("Unchecked baseline tools: " + ", ".join(extra_base_tools))
        if matched_pairs:
            lines.append("")
            rows = []
            for rec, base, wall_pct, mem_pct in matched_pairs:
                rows.append(
                    [
                        rec.tool,
                        rec.phase,
                        str(len(rec.agents)),
                        f"{base.wall_s:.3f} -> {rec.wall_s:.3f}",
                        _fmt_pct(wall_pct),
                        f"{base.memory_value(memory_metric):.0f} -> {rec.memory_value(memory_metric):.0f}",
                        _fmt_pct(mem_pct),
                        "-" if rec.hits is None else str(rec.hits),
                        "-" if rec.executed is None else str(rec.executed),
                    ]
                )
            lines.extend(
                _format_table(
                    (
                        "Tool",
                        "Phase",
                        "Agents",
                        "Wall (s)",
                        "Wall %",
                        f"{mem_label} (MiB)",
                        f"{mem_label} %",
                        "Hits",
                        "Exec",
                    ),
                    rows,
                    (False, False, True, True, True, True, True, True, True),
                )
            )
    else:
        lines.append(
            f"Checked {len(candidate_paths)} file(s): {len(tools)} tool(s), "
            f"{len(phases)} phase(s), {agent_summary} agent(s)"
        )
        if checked_records:
            lines.append("")
            rows = []
            for rec in checked_records:
                rows.append(
                    [
                        rec.tool,
                        rec.phase,
                        str(len(rec.agents)),
                        f"{rec.wall_s:.3f}",
                        f"{rec.memory_value(memory_metric):.0f}",
                        "-" if rec.hits is None else str(rec.hits),
                        "-" if rec.misses is None else str(rec.misses),
                        "-" if rec.stores is None else str(rec.stores),
                        "-" if rec.executed is None else str(rec.executed),
                    ]
                )
            lines.extend(
                _format_table(
                    (
                        "Tool",
                        "Phase",
                        "Agents",
                        "Wall (s)",
                        f"{mem_label} (MiB)",
                        "Hits",
                        "Misses",
                        "Stores",
                        "Exec",
                    ),
                    rows,
                    (False, False, True, True, True, True, True, True, True),
                )
            )

    lines.append("")
    if failures:
        lines.append(f"Failures ({len(failures)}):")
        lines.extend(f"  - {item}" for item in failures)
        lines.append(f"Result: FAIL ({len(failures)} failure(s))")
    elif baseline_paths:
        lines.append(f"Result: PASS ({len(matched_pairs)} matched pair(s))")
    else:
        lines.append(f"Result: PASS ({len(checked_records)} record(s) checked)")

    return not failures, "\n".join(lines), failures


def _parse_csv(raw: str) -> tuple[str, ...]:
    items = tuple(
        dict.fromkeys(part.strip() for part in raw.split(",") if part.strip())
    )
    if not items:
        raise argparse.ArgumentTypeError("list must not be empty")
    return items


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Validate and compare JSONL telemetry from scripts/bench-agents.py."
    )
    parser.add_argument(
        "files",
        nargs="+",
        type=Path,
        help="Candidate JSONL file(s) from scripts/bench-agents.py",
    )
    parser.add_argument(
        "--baseline",
        action="append",
        type=Path,
        default=[],
        metavar="PATH",
        help="Baseline JSONL file to compare against (repeatable)",
    )
    parser.add_argument(
        "--phases",
        type=_parse_csv,
        default=DEFAULT_PHASES,
        help="Comma-separated required phases (default: fresh,noop,edit,test)",
    )
    parser.add_argument(
        "--tools",
        type=_parse_csv,
        default=None,
        help="Optional comma-separated tools to require and check",
    )
    parser.add_argument(
        "--agents",
        type=int,
        default=None,
        help="Optional expected agent count per batch",
    )
    parser.add_argument(
        "--max-wall-regression-pct",
        type=float,
        default=None,
        metavar="PCT",
        help="Max allowed relative wall_s regression percent vs baseline (>= 0)",
    )
    parser.add_argument(
        "--max-memory-regression-pct",
        type=float,
        default=None,
        metavar="PCT",
        help="Max allowed relative memory regression percent vs baseline (>= 0)",
    )
    parser.add_argument(
        "--memory-metric",
        choices=MEMORY_METRICS,
        default="peak_anon_mib",
        help="Memory field used for summary and regression bounds (default: peak_anon_mib)",
    )
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    unknown_phases = [p for p in args.phases if p not in KNOWN_BATCH_PHASES]
    if unknown_phases:
        parser.error(
            f"unknown phase(s): {', '.join(unknown_phases)} "
            f"(expected subset of {', '.join(DEFAULT_PHASES)})"
        )
    if args.agents is not None and args.agents < 1:
        parser.error("--agents must be >= 1")
    for flag, value in (
        ("--max-wall-regression-pct", args.max_wall_regression_pct),
        ("--max-memory-regression-pct", args.max_memory_regression_pct),
    ):
        if value is not None:
            if not args.baseline:
                parser.error(f"{flag} requires --baseline")
            if not (math.isfinite(value) and value >= 0):
                parser.error(f"{flag} must be a finite number >= 0")

    ok, report, _ = check_runs(
        args.files,
        baseline_paths=args.baseline,
        required_phases=args.phases,
        required_tools=args.tools,
        expected_agents=args.agents,
        max_wall_regression_pct=args.max_wall_regression_pct,
        max_memory_regression_pct=args.max_memory_regression_pct,
        memory_metric=args.memory_metric,
    )
    print(report)
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
