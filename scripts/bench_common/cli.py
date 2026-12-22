"""CLI plumbing shared by the assurance and integrity benchmark entrypoints.

Both harnesses expose the same run-shape flags, output paths, capability
requirements, `--report-only` re-rendering, and sanitized run footer; only
binaries, workload knobs, and suites differ.
"""

from __future__ import annotations

import argparse
import json
import shutil
import sys
import time
from pathlib import Path
from typing import Any, Callable

from .records import load_jsonl, parse_int_csv, write_jsonl

Summarize = Callable[[list[dict[str, Any]]], dict[str, Any]]
Render = Callable[[dict[str, Any], str, str], str]


def add_run_shape_arguments(
    p: argparse.ArgumentParser,
    *,
    max_workers: int,
    single_rounds: int,
    single_rounds_help: str,
    sample_rounds: int,
    sample_rounds_help: str,
) -> None:
    """Add `--preflight-only` through `--sample-rounds` (in `--help` order)."""
    p.add_argument(
        "--preflight-only",
        action="store_true",
        help="Run preflight capability probes and print JSON without running benchmarks.",
    )
    p.add_argument(
        "--report-only",
        action="store_true",
        help="Re-render summary JSON and Markdown report from an existing --jsonl file.",
    )
    p.add_argument(
        "--workers",
        default="1,3,6",
        help=f"Comma-separated concurrent worker counts (1..{max_workers}, default: 1,3,6).",
    )
    p.add_argument("--single-rounds", type=int, default=single_rounds, help=single_rounds_help)
    p.add_argument(
        "--concurrency-rounds",
        type=int,
        default=3,
        help="Measured rounds per worker level for shared-CAS concurrency suite (default: 3).",
    )
    p.add_argument(
        "--sample-percents",
        default="10,25,100",
        help="Comma-separated --cache-sample-percent values to measure (default: 10,25,100).",
    )
    p.add_argument("--sample-rounds", type=int, default=sample_rounds, help=sample_rounds_help)


def add_limit_and_output_arguments(
    p: argparse.ArgumentParser,
    *,
    jsonl: Path,
    summary_json: Path,
    report_md: Path,
) -> None:
    """Add `--max-scratch-mib`, capability requirements, and output paths."""
    p.add_argument(
        "--max-scratch-mib",
        type=int,
        default=1536,
        help="Hard scratch directory cap in MiB (64..2048, default: 1536).",
    )
    p.add_argument(
        "--require-cache-sample-percent",
        action="store_true",
        help="Fail non-zero if --cache-sample-percent is unsupported by a measured binary.",
    )
    p.add_argument(
        "--require-local-assurance-validated",
        action="store_true",
        help="Fail non-zero if --local-assurance validated is unsupported by a measured binary.",
    )
    p.add_argument(
        "--require-candidate-flags",
        action="store_true",
        help="Shorthand requiring both --cache-sample-percent and --local-assurance validated.",
    )
    p.add_argument("--jsonl", type=Path, default=jsonl, help="Output path for sanitized JSONL records.")
    p.add_argument(
        "--summary-json",
        type=Path,
        default=summary_json,
        help="Output path for aggregated summary JSON.",
    )
    p.add_argument("--report-md", type=Path, default=report_md, help="Output path for Markdown report.")


class RunShape:
    """Validated run-shape values parsed from the shared flags."""

    def __init__(self, parser: argparse.ArgumentParser, args: argparse.Namespace, *, max_workers: int) -> None:
        if args.max_scratch_mib < 64 or args.max_scratch_mib > 2048:
            parser.error("--max-scratch-mib must be between 64 and 2048 (<= 2 GiB bound)")
        try:
            self.workers = parse_int_csv(args.workers, min_val=1, max_val=max_workers, label="--workers")
            self.sample_percents = parse_int_csv(
                args.sample_percents, min_val=0, max_val=100, label="--sample-percents"
            )
        except ValueError as exc:
            parser.error(str(exc))
        self.require_sample = bool(args.require_cache_sample_percent or args.require_candidate_flags)
        self.require_la = bool(args.require_local_assurance_validated or args.require_candidate_flags)
        self.max_scratch_bytes = args.max_scratch_mib * 1024 * 1024


def print_errors(errors: list[str]) -> None:
    for err in errors:
        print(f"ERROR: {err}", file=sys.stderr)


def write_summary_and_report(
    records: list[dict[str, Any]],
    args: argparse.Namespace,
    summarize: Summarize,
    render: Render,
) -> None:
    summary = summarize(records)
    args.summary_json.parent.mkdir(parents=True, exist_ok=True)
    args.summary_json.write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    args.report_md.parent.mkdir(parents=True, exist_ok=True)
    args.report_md.write_text(render(summary, args.jsonl.name, args.summary_json.name), encoding="utf-8")


def rerender_report(args: argparse.Namespace, summarize: Summarize, render: Render) -> int:
    """`--report-only`: rebuild summary JSON and Markdown from an existing JSONL."""
    write_summary_and_report(load_jsonl(args.jsonl), args, summarize, render)
    print(f"Rendered {args.summary_json} and {args.report_md} from {args.jsonl}")
    return 0


def finish_run(
    records: list[dict[str, Any]],
    *,
    t_start: float,
    scratch_root: Path,
    sanitize: Callable[[Any], Any],
) -> float:
    """Append the run footer and purge scratch contents before the temp dir closes."""
    total_elapsed_s = round(time.perf_counter() - t_start, 2)
    records.append(
        sanitize({"record_type": "run_footer", "total_elapsed_s": total_elapsed_s, "scratch_cleaned": True})
    )
    for child in list(scratch_root.iterdir()):
        shutil.rmtree(child, ignore_errors=True)
    return total_elapsed_s


def write_run_outputs(
    records: list[dict[str, Any]],
    args: argparse.Namespace,
    summarize: Summarize,
    render: Render,
    total_elapsed_s: float,
) -> int:
    write_jsonl(args.jsonl, records)
    write_summary_and_report(records, args, summarize, render)
    print(
        f"Done in {total_elapsed_s:.1f}s. Wrote {args.jsonl}, {args.summary_json}, and {args.report_md}.",
        flush=True,
    )
    return 0
