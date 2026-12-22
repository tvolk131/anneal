#!/usr/bin/env python3
"""CLI entrypoint for Anneal performance & production assurance benchmarks."""

from __future__ import annotations

import argparse
import json
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

_SCRIPTS_DIR = str(Path(__file__).resolve().parent.parent)
if _SCRIPTS_DIR not in sys.path:
    # Appended so harness-local modules (preflight, report, ...) keep precedence.
    sys.path.append(_SCRIPTS_DIR)

from bench_common import cli  # noqa: E402
from bench_common.records import (  # noqa: E402,F401
    parse_int_csv,
    write_jsonl,
)

THIS_DIR = Path(__file__).resolve().parent
REPO_ROOT = THIS_DIR.parents[1]
if str(THIS_DIR) not in sys.path:
    sys.path.insert(0, str(THIS_DIR))

from preflight import (  # noqa: E402
    check_required_capabilities,
    run_preflight,
    sanitize_obj,
)
from report import load_jsonl, render_markdown_report, summarize_records  # noqa: E402,F401
from runner import (  # noqa: E402
    MAX_ALLOWED_WORKERS,
    build_fresh_controls,
    run_cache_sample_percent_suite,
    run_concurrency_suite,
    run_operational_probes,
    run_single_worker_suite,
)

DEFAULT_ANNEAL = REPO_ROOT / "target" / "determinism" / "anneal"
DEFAULT_JSONL = REPO_ROOT / "docs" / "benchmarks" / "assurance.jsonl"
DEFAULT_SUMMARY = REPO_ROOT / "docs" / "benchmarks" / "assurance-summary.json"
DEFAULT_REPORT = REPO_ROOT / "docs" / "benchmarks" / "assurance.md"


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description="Reproducible local performance & production assurance benchmark suite for Anneal."
    )
    p.add_argument(
        "--anneal",
        type=Path,
        default=DEFAULT_ANNEAL,
        help=f"Path to anneal binary (default: {DEFAULT_ANNEAL.relative_to(REPO_ROOT)})",
    )
    cli.add_run_shape_arguments(
        p,
        max_workers=MAX_ALLOWED_WORKERS,
        single_rounds=4,
        single_rounds_help="Measured rounds for single-worker lifecycle suite (default: 4).",
        sample_rounds=5,
        sample_rounds_help="Warm rounds per --cache-sample-percent value when supported (default: 5).",
    )
    p.add_argument(
        "--payload-kib",
        type=int,
        default=512,
        help="Deterministic binary payload size per fixture in KiB (default: 512).",
    )
    cli.add_limit_and_output_arguments(
        p, jsonl=DEFAULT_JSONL, summary_json=DEFAULT_SUMMARY, report_md=DEFAULT_REPORT
    )
    return p


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    if args.report_only:
        return cli.rerender_report(args, summarize_records, render_markdown_report)

    shape = cli.RunShape(parser, args, max_workers=MAX_ALLOWED_WORKERS)
    workers_list = shape.workers
    sample_percents = shape.sample_percents
    max_scratch_bytes = shape.max_scratch_bytes

    t_start = time.perf_counter()
    # Keep all scratch strictly in an OS temporary directory purged via TemporaryDirectory
    # (never pollutes shared `target/` build outputs).
    with tempfile.TemporaryDirectory(prefix="anneal-bench-assurance-") as td:
        scratch_root = Path(td)
        preflight = run_preflight(
            anneal_bin=args.anneal,
            repo_root=REPO_ROOT,
            scratch_root=scratch_root,
        )
        errors = check_required_capabilities(
            preflight,
            require_cache_sample_percent=shape.require_sample,
            require_local_assurance_validated=shape.require_la,
        )

        if args.preflight_only:
            print(json.dumps(preflight, indent=2, sort_keys=True))
            cli.print_errors(errors)
            return 2 if errors else 0

        if errors:
            cli.print_errors(errors)
            return 2

        records: list[dict[str, Any]] = [preflight]
        records.append(
            sanitize_obj(
                {
                    "record_type": "run_config",
                    "workers": workers_list,
                    "single_rounds": args.single_rounds,
                    "concurrency_rounds": args.concurrency_rounds,
                    "sample_percents": sample_percents,
                    "sample_rounds": args.sample_rounds,
                    "payload_kib": args.payload_kib,
                    "max_scratch_mib": args.max_scratch_mib,
                },
                REPO_ROOT,
            )
        )

        print("Building fresh isolated cold controls...", flush=True)
        controls = build_fresh_controls(
            anneal_bin=args.anneal,
            scratch_root=scratch_root,
            max_scratch_bytes=max_scratch_bytes,
            payload_kib=args.payload_kib,
            workers_max=max(workers_list),
        )
        for cname, cdata in sorted(controls.items()):
            records.append(
                sanitize_obj({"record_type": "fresh_control", **cdata}, REPO_ROOT)
            )

        print(f"Running single-worker lifecycle suite ({args.single_rounds} rounds)...", flush=True)
        records.extend(
            run_single_worker_suite(
                anneal_bin=args.anneal,
                repo_root=REPO_ROOT,
                scratch_root=scratch_root,
                controls=controls,
                rounds=args.single_rounds,
                max_scratch_bytes=max_scratch_bytes,
                payload_kib=args.payload_kib,
                mode_label="default",
            )
        )

        print("Checking --cache-sample-percent mode...", flush=True)
        records.extend(
            run_cache_sample_percent_suite(
                anneal_bin=args.anneal,
                repo_root=REPO_ROOT,
                scratch_root=scratch_root,
                controls=controls,
                preflight=preflight,
                sample_percents=sample_percents,
                rounds=args.sample_rounds,
                max_scratch_bytes=max_scratch_bytes,
                payload_kib=args.payload_kib,
            )
        )

        la_cap = (preflight.get("capabilities") or {}).get("local_assurance_validated") or {}
        if la_cap.get("status") == "supported":
            records.append(
                sanitize_obj(
                    {
                        "record_type": "candidate_mode_status",
                        "mode": "local_assurance_validated",
                        "status": "supported",
                        "probe_rc": la_cap.get("probe_rc"),
                        "reason": la_cap.get("reason", "supported"),
                    },
                    REPO_ROOT,
                )
            )
            print("Running --local-assurance validated single-worker suite...", flush=True)
            records.extend(
                run_single_worker_suite(
                    anneal_bin=args.anneal,
                    repo_root=REPO_ROOT,
                    scratch_root=scratch_root,
                    controls=controls,
                    rounds=args.single_rounds,
                    max_scratch_bytes=max_scratch_bytes,
                    payload_kib=args.payload_kib,
                    mode_label="local_assurance_validated",
                    base_flags=["--local-assurance", "validated"],
                )
            )
        else:
            records.append(
                sanitize_obj(
                    {
                        "record_type": "candidate_mode_status",
                        "mode": "local_assurance_validated",
                        "status": "unsupported",
                        "probe_rc": la_cap.get("probe_rc"),
                        "reason": la_cap.get("reason", "unsupported by binary"),
                    },
                    REPO_ROOT,
                )
            )

        print(
            f"Running shared-CAS concurrency suite (workers={workers_list}, rounds={args.concurrency_rounds})...",
            flush=True,
        )
        records.extend(
            run_concurrency_suite(
                anneal_bin=args.anneal,
                repo_root=REPO_ROOT,
                scratch_root=scratch_root,
                controls=controls,
                workers_list=workers_list,
                rounds=args.concurrency_rounds,
                max_scratch_bytes=max_scratch_bytes,
                payload_kib=args.payload_kib,
                mode_label="default",
            )
        )

        if la_cap.get("status") == "supported":
            print("Running --local-assurance validated concurrency suite...", flush=True)
            records.extend(
                run_concurrency_suite(
                    anneal_bin=args.anneal,
                    repo_root=REPO_ROOT,
                    scratch_root=scratch_root,
                    controls=controls,
                    workers_list=workers_list,
                    rounds=args.concurrency_rounds,
                    max_scratch_bytes=max_scratch_bytes,
                    payload_kib=args.payload_kib,
                    mode_label="local_assurance_validated",
                    base_flags=["--local-assurance", "validated"],
                    scenarios=("concurrent_warm_noop", "concurrent_nondet_cutoff"),
                )
            )

        print("Running isolated operational assurance probes...", flush=True)
        records.extend(
            run_operational_probes(
                anneal_bin=args.anneal,
                repo_root=REPO_ROOT,
                scratch_root=scratch_root,
                controls=controls,
                preflight=preflight,
                max_scratch_bytes=max_scratch_bytes,
                payload_kib=args.payload_kib,
            )
        )

        total_elapsed_s = cli.finish_run(
            records,
            t_start=t_start,
            scratch_root=scratch_root,
            sanitize=lambda rec: sanitize_obj(rec, REPO_ROOT),
        )

    return cli.write_run_outputs(
        records, args, summarize_records, render_markdown_report, total_elapsed_s
    )


if __name__ == "__main__":
    raise SystemExit(main())
