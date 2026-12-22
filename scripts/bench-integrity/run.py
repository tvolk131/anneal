#!/usr/bin/env python3
"""CLI entrypoint for paired Anneal CAS hash-on-use integrity benchmarks."""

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
    check_cross_binary_controls,
    run_concurrency_suite,
    run_corruption_recovery_suite,
    run_sampling_suite,
    run_single_worker_suite,
)

DEFAULT_BASELINE = REPO_ROOT / "target" / "assurance" / "anneal"
DEFAULT_JSONL = REPO_ROOT / "docs" / "benchmarks" / "integrity.jsonl"
DEFAULT_SUMMARY = REPO_ROOT / "docs" / "benchmarks" / "integrity-summary.json"
DEFAULT_REPORT = REPO_ROOT / "docs" / "benchmarks" / "integrity.md"


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description=(
            "Reproducible paired CAS hash-on-use benchmark suite for Anneal "
            "(large files, many-file directory trees, shared multi-agent concurrency, "
            "corruption detection & recovery, strict verification, and sampling)."
        )
    )
    p.add_argument(
        "--baseline",
        type=Path,
        default=DEFAULT_BASELINE,
        help=f"Path to frozen baseline anneal binary (default: {DEFAULT_BASELINE.relative_to(REPO_ROOT)}).",
    )
    p.add_argument(
        "--candidate",
        type=Path,
        default=None,
        help="Optional path to candidate anneal binary (e.g. target/integrity/anneal) for interleaved AB/BA paired comparison.",
    )
    cli.add_run_shape_arguments(
        p,
        max_workers=MAX_ALLOWED_WORKERS,
        single_rounds=3,
        single_rounds_help="Measured rounds per mode for single-worker lifecycle suite (default: 3).",
        sample_rounds=4,
        sample_rounds_help="Measured rounds per sample percentage on 10-action //:mixed_bundle (default: 4).",
    )
    p.add_argument(
        "--large-file-mib",
        type=int,
        default=24,
        help="Size in MiB of each large binary blob in //:large_bundle (3 blobs total; 1..64, default: 24).",
    )
    p.add_argument(
        "--tree-files",
        type=int,
        default=1024,
        help="Number of distinct 4 KiB files in //:asset_tree directory tree (16..8192, default: 1024).",
    )
    p.add_argument(
        "--tree-out-files",
        type=int,
        default=256,
        help="Number of distinct 2 KiB files in //:tree_bundle processed/ output tree (8..2048, default: 256).",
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
    if args.large_file_mib < 1 or args.large_file_mib > 64:
        parser.error("--large-file-mib must be between 1 and 64")
    if args.tree_files < 16 or args.tree_files > 8192:
        parser.error("--tree-files must be between 16 and 8192")
    if args.tree_out_files < 8 or args.tree_out_files > 2048:
        parser.error("--tree-out-files must be between 8 and 2048")
    if args.single_rounds < 1 or args.concurrency_rounds < 1 or args.sample_rounds < 1:
        parser.error("--single-rounds, --concurrency-rounds, and --sample-rounds must be >= 1")

    workers_list = shape.workers
    sample_percents = shape.sample_percents
    max_scratch_bytes = shape.max_scratch_bytes

    binaries: list[tuple[str, Path]] = [("baseline", args.baseline)]
    if args.candidate is not None:
        binaries.append(("candidate", args.candidate))

    t_start = time.perf_counter()
    with tempfile.TemporaryDirectory(prefix="anneal-bench-integrity-") as td:
        scratch_root = Path(td)
        preflights: dict[str, dict[str, Any]] = {}
        all_errors: list[str] = []
        for role, abin in binaries:
            pf = run_preflight(
                anneal_bin=abin,
                repo_root=REPO_ROOT,
                role=role,
                scratch_root=scratch_root,
            )
            preflights[role] = pf
            all_errors.extend(
                check_required_capabilities(
                    pf,
                    require_cache_sample_percent=shape.require_sample,
                    require_local_assurance_validated=shape.require_la,
                )
            )

        if args.preflight_only:
            print(json.dumps(preflights, indent=2, sort_keys=True))
            cli.print_errors(all_errors)
            return 2 if all_errors else 0

        if all_errors:
            cli.print_errors(all_errors)
            return 2

        records: list[dict[str, Any]] = [preflights[role] for role, _ in binaries]
        records.append(
            sanitize_obj(
                {
                    "record_type": "run_config",
                    "paired": len(binaries) == 2,
                    "roles": [role for role, _ in binaries],
                    "workers": workers_list,
                    "single_rounds": args.single_rounds,
                    "concurrency_rounds": args.concurrency_rounds,
                    "sample_percents": sample_percents,
                    "sample_rounds": args.sample_rounds,
                    "large_file_mib": args.large_file_mib,
                    "tree_files": args.tree_files,
                    "tree_out_files": args.tree_out_files,
                    "max_scratch_mib": args.max_scratch_mib,
                },
                REPO_ROOT,
            )
        )

        # 1. Fresh isolated cold controls + cross-binary equivalence check
        controls_by_role: dict[str, dict[str, dict[str, Any]]] = {}
        for role, abin in binaries:
            print(f"[{role}] Building fresh isolated cold controls...", flush=True)
            controls = build_fresh_controls(
                role=role,
                anneal_bin=abin,
                repo_root=REPO_ROOT,
                scratch_root=scratch_root,
                max_scratch_bytes=max_scratch_bytes,
                large_file_mib=args.large_file_mib,
                tree_files=args.tree_files,
                tree_out_files=args.tree_out_files,
                workers_max=max(workers_list),
            )
            controls_by_role[role] = controls
            for _cname, cdata in sorted(controls.items()):
                records.append(sanitize_obj({"record_type": "fresh_control", **cdata}, REPO_ROOT))

        cross = check_cross_binary_controls(controls_by_role, REPO_ROOT)
        if cross is not None:
            records.append(cross)
            if not cross["all_matched"]:
                print(
                    f"WARNING: Cross-binary fresh control mismatch detected: {len(cross['mismatches'])} variant(s)!",
                    file=sys.stderr,
                    flush=True,
                )

        # 2. Single-worker lifecycle (large files + many-file trees, default + strict_validated)
        print(
            f"Running single-worker lifecycle suite ({args.single_rounds} rounds, "
            f"large={args.large_file_mib}MiB×3, tree={args.tree_files}+{args.tree_out_files} files)...",
            flush=True,
        )
        records.extend(
            run_single_worker_suite(
                binaries=binaries,
                preflights=preflights,
                controls_by_role=controls_by_role,
                repo_root=REPO_ROOT,
                scratch_root=scratch_root,
                rounds=args.single_rounds,
                max_scratch_bytes=max_scratch_bytes,
                large_file_mib=args.large_file_mib,
                tree_files=args.tree_files,
                tree_out_files=args.tree_out_files,
            )
        )

        # 3. Sampling sweep (--cache-sample-percent on 10-action //:mixed_bundle)
        print(
            f"Running --cache-sample-percent suite (percents={sample_percents}, rounds={args.sample_rounds})...",
            flush=True,
        )
        records.extend(
            run_sampling_suite(
                binaries=binaries,
                preflights=preflights,
                controls_by_role=controls_by_role,
                repo_root=REPO_ROOT,
                scratch_root=scratch_root,
                sample_percents=sample_percents,
                rounds=args.sample_rounds,
                max_scratch_bytes=max_scratch_bytes,
                large_file_mib=args.large_file_mib,
                tree_files=args.tree_files,
                tree_out_files=args.tree_out_files,
            )
        )

        # 4. Shared-CAS multi-agent concurrency suite
        print(
            f"Running shared-CAS multi-agent concurrency suite (workers={workers_list}, rounds={args.concurrency_rounds})...",
            flush=True,
        )
        records.extend(
            run_concurrency_suite(
                binaries=binaries,
                preflights=preflights,
                controls_by_role=controls_by_role,
                repo_root=REPO_ROOT,
                scratch_root=scratch_root,
                workers_list=workers_list,
                rounds=args.concurrency_rounds,
                max_scratch_bytes=max_scratch_bytes,
                large_file_mib=args.large_file_mib,
                tree_files=args.tree_files,
                tree_out_files=args.tree_out_files,
            )
        )

        # 5. CAS corruption detection & recovery suite
        print("Running CAS corruption detection & recovery suite...", flush=True)
        records.extend(
            run_corruption_recovery_suite(
                binaries=binaries,
                preflights=preflights,
                controls_by_role=controls_by_role,
                repo_root=REPO_ROOT,
                scratch_root=scratch_root,
                max_scratch_bytes=max_scratch_bytes,
                large_file_mib=args.large_file_mib,
                tree_files=args.tree_files,
                tree_out_files=args.tree_out_files,
                concurrent_workers=min(3, max(workers_list)),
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
