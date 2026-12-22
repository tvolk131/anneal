#!/usr/bin/env python3
"""Benchmark competing execution strategies on actual upstream and offline workflows.

Supports:
- Independent native baselines: `native`, `native-normalized` (offline workflows)
- Anneal execution policies via global `--execution-policy standard|normalized|hermit`
  AND `ANNEAL_EXECUTION_POLICY=standard|normalized|hermit`
- Explicit pre-policy `anneal-baseline` (when testing `target/debug/anneal`
  before `--execution-policy` is available)
- Explicit preflight probes that refuse to silently compare unsupported policies
  or binaries with broken `anneal scenario` policy forwarding
- Serial, low-disk (~1 GB cap) upstream `anneal scenario` runs with interleaved
  paired rounds and sanitized JSONL + summary JSON + Markdown reporting
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import Any

THIS_DIR = Path(__file__).resolve().parent
REPO_ROOT = THIS_DIR.parents[1]
if str(THIS_DIR) not in sys.path:
    sys.path.insert(0, str(THIS_DIR))

from offline_workflows import (  # noqa: E402
    OFFLINE_WORKFLOWS,
    run_cross_env_repro_probe,
    run_offline_benchmark,
)
from preflight import (  # noqa: E402
    ALL_STRATEGIES,
    POLICY_STRATEGIES,
    run_preflight,
    sanitize_obj,
)
from report import load_jsonl, render_markdown_report, summarize_records  # noqa: E402
from upstream_scenarios import (  # noqa: E402
    DEFAULT_UPSTREAM_PROJECTS,
    load_selected_entries,
    run_upstream_benchmarks,
)

DEFAULT_CANDIDATE = REPO_ROOT / "target" / "determinism" / "anneal"
DEFAULT_SCRATCH = REPO_ROOT / "target" / "bench-determinism" / "run-tmp"


def resolve_strategies(
    *,
    requested: str,
    preflight: dict[str, Any],
    want_upstream: bool,
    want_offline: bool,
    allow_baseline_fallback: bool,
    require_paired_policies: bool,
) -> tuple[list[str], list[str], list[str]]:
    """Determine runnable `(offline_strategies, upstream_strategies, errors)`.

    Enforces strict no-silent-comparison rules:
    - Never includes an unsupported strategy.
    - If `require_paired_policies` is True, requires BOTH `anneal-standard` and
      `anneal-normalized` to pass direct preflight AND (when upstream scenarios
      are requested) scenario-forwarding preflight.
    - If explicit strategies are listed, any unsupported Anneal strategy is an error
      unless `--skip-unsupported` is handled by the caller (see `auto` mode).
    """
    strats_info = preflight.get("strategies") or {}
    errors: list[str] = []

    def is_direct_ok(name: str) -> bool:
        info = strats_info.get(name) or {}
        return info.get("status") == "supported" and bool(info.get("direct_supported"))

    def is_scenario_ok(name: str) -> bool:
        info = strats_info.get(name) or {}
        return (
            info.get("status") == "supported"
            and bool(info.get("direct_supported"))
            and (info.get("scenario_supported") is True)
        )

    if require_paired_policies:
        for req in ("anneal-standard", "anneal-normalized"):
            if not is_direct_ok(req):
                reason = (strats_info.get(req) or {}).get("reason", "unsupported")
                errors.append(f"Required paired policy `{req}` failed preflight: {reason}")
            elif want_upstream and not is_scenario_ok(req):
                reason = (strats_info.get(req) or {}).get("reason", "scenario forwarding unsupported")
                errors.append(
                    f"Required paired policy `{req}` failed `anneal scenario` forwarding preflight: {reason}"
                )
        if errors:
            return [], [], errors

    if requested == "auto":
        offline_run: list[str] = []
        upstream_run: list[str] = []

        if want_offline:
            for s in ("native", "native-normalized"):
                if is_direct_ok(s):
                    offline_run.append(s)

        policy_direct = [s for s in POLICY_STRATEGIES if is_direct_ok(s)]
        policy_scenario = [s for s in POLICY_STRATEGIES if is_scenario_ok(s)]

        if policy_direct:
            if want_offline:
                offline_run.extend(policy_direct)
            if want_upstream:
                upstream_run.extend(policy_scenario)
                missing_fwd = [s for s in policy_direct if s not in policy_scenario]
                if missing_fwd and not upstream_run:
                    errors.append(
                        "Direct execution policy succeeded, but `anneal scenario` forwarding failed for: "
                        + ", ".join(missing_fwd)
                    )
        elif allow_baseline_fallback:
            if is_direct_ok("anneal-baseline"):
                if want_offline:
                    offline_run.append("anneal-baseline")
                if want_upstream and is_scenario_ok("anneal-baseline"):
                    upstream_run.append("anneal-baseline")
            else:
                errors.append(
                    "Fallback `anneal-baseline` failed preflight: "
                    + str((strats_info.get("anneal-baseline") or {}).get("reason", "unknown"))
                )
        else:
            errors.append(
                "No `--execution-policy` strategies passed preflight on this binary. "
                "Refusing to silently fall back; pass `--allow-baseline-fallback` to benchmark "
                "`anneal-baseline` + independent native strategies honestly, or point `--anneal` "
                "to a binary implementing `--execution-policy`."
            )

        return offline_run, upstream_run, errors

    # Explicit comma-separated strategy list
    chosen = [x.strip() for x in requested.split(",") if x.strip()]
    unknown = [x for x in chosen if x not in ALL_STRATEGIES]
    if unknown:
        return [], [], [f"Unknown strategy name(s): {unknown}; valid: {list(ALL_STRATEGIES)}"]

    offline_run = []
    upstream_run = []
    for s in chosen:
        if not is_direct_ok(s):
            reason = (strats_info.get(s) or {}).get("reason", "unsupported")
            errors.append(f"Requested strategy `{s}` failed preflight: {reason}")
            continue
        if want_offline:
            offline_run.append(s)
        if want_upstream and s not in ("native", "native-normalized"):
            if not is_scenario_ok(s):
                reason = (strats_info.get(s) or {}).get("reason", "scenario unsupported")
                errors.append(
                    f"Requested strategy `{s}` failed `anneal scenario` preflight: {reason}"
                )
                continue
            upstream_run.append(s)

    return offline_run, upstream_run, errors


def _write_record(jsonl_path: Path | None, rec: dict[str, Any]) -> None:
    if jsonl_path is None:
        return
    jsonl_path.parent.mkdir(parents=True, exist_ok=True)
    with jsonl_path.open("a", encoding="utf-8") as fh:
        fh.write(json.dumps(rec, sort_keys=True) + "\n")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--anneal",
        type=Path,
        default=DEFAULT_CANDIDATE,
        help="Path to anneal binary with sibling anneal-rustc-wrapper (default: target/determinism/anneal).",
    )
    parser.add_argument(
        "--strategies",
        default="auto",
        help=(
            "Comma-separated strategies or `auto` (default). Valid: "
            + ",".join(ALL_STRATEGIES)
        ),
    )
    parser.add_argument(
        "--allow-baseline-fallback",
        action="store_true",
        help=(
            "In `auto` mode, if `--execution-policy` is unsupported (e.g. target/debug/anneal), "
            "benchmark explicitly labeled `anneal-baseline` alongside independent native strategies."
        ),
    )
    parser.add_argument(
        "--require-paired-policies",
        action="store_true",
        help=(
            "Fail fast (exit 2) unless BOTH `anneal-standard` and `anneal-normalized` pass "
            "direct + scenario-forwarding preflight."
        ),
    )
    parser.add_argument(
        "--projects",
        default=",".join(DEFAULT_UPSTREAM_PROJECTS),
        help=(
            "Comma-separated upstream corpus project IDs to run via `anneal scenario`, "
            "or `none` to skip upstream scenarios (default: unified,lz4,click)."
        ),
    )
    parser.add_argument(
        "--offline-workflows",
        default=",".join(OFFLINE_WORKFLOWS),
        help=(
            "Comma-separated offline workflows (`api-client,c-repro`) or `none`."
        ),
    )
    parser.add_argument(
        "--skip-repro-probe",
        action="store_true",
        help="Skip the cross-environment `c-repro` reproducibility digest probe.",
    )
    parser.add_argument(
        "--upstream-rounds",
        type=int,
        default=2,
        help="Number of interleaved paired rounds per upstream project (default: 2).",
    )
    parser.add_argument(
        "--offline-rounds",
        type=int,
        default=5,
        help="Number of measured paired rounds per offline workflow (default: 5).",
    )
    parser.add_argument(
        "--offline-warmup",
        type=int,
        default=1,
        help="Number of discarded warmup rounds per offline workflow (default: 1).",
    )
    parser.add_argument(
        "--max-temp-mib",
        type=int,
        default=1024,
        help="Maximum temporary scratch disk budget per trial in MiB (default: 1024).",
    )
    parser.add_argument(
        "--timeout",
        type=int,
        default=600,
        help="Per-upstream-scenario timeout in seconds (default: 600).",
    )
    parser.add_argument(
        "--scratch-dir",
        type=Path,
        default=DEFAULT_SCRATCH,
        help="Scratch root for temporary per-trial workspaces (each trial purged immediately).",
    )
    parser.add_argument(
        "--preflight-only",
        action="store_true",
        help="Run preflight probes, print JSON report, and exit.",
    )
    parser.add_argument("--jsonl", type=Path, help="Output path for raw sanitized JSONL records.")
    parser.add_argument("--summary-json", type=Path, help="Output path for aggregated summary JSON.")
    parser.add_argument("--report-md", type=Path, help="Output path for Markdown benchmark report.")
    parser.add_argument(
        "--render-only-from",
        type=Path,
        help="Re-render --summary-json and --report-md from an existing JSONL file without running benchmarks.",
    )
    args = parser.parse_args(argv)

    if args.render_only_from is not None:
        records = load_jsonl(args.render_only_from)
        summary = summarize_records(records)
        if args.summary_json:
            args.summary_json.parent.mkdir(parents=True, exist_ok=True)
            args.summary_json.write_text(
                json.dumps(summary, indent=2, sort_keys=True) + "\n", encoding="utf-8"
            )
        if args.report_md:
            args.report_md.parent.mkdir(parents=True, exist_ok=True)
            jsonl_rel = args.render_only_from.name
            summary_rel = args.summary_json.name if args.summary_json else "determinism-summary.json"
            args.report_md.write_text(
                render_markdown_report(summary, jsonl_rel=jsonl_rel, summary_rel=summary_rel),
                encoding="utf-8",
            )
        return 0

    project_ids = (
        []
        if args.projects.strip().lower() == "none"
        else [x.strip() for x in args.projects.split(",") if x.strip()]
    )
    offline_wfs = (
        []
        if args.offline_workflows.strip().lower() == "none"
        else [x.strip() for x in args.offline_workflows.split(",") if x.strip()]
    )

    entries: list[dict[str, Any]] = []
    pins: dict[str, Any] = {}
    fixture_hashes: dict[str, str] = {}
    if project_ids:
        entries, pins, fixture_hashes = load_selected_entries(REPO_ROOT, project_ids)

    preflight = run_preflight(
        anneal_bin=args.anneal,
        repo_root=REPO_ROOT,
        scratch_root=args.scratch_dir,
        probe_scenario_forwarding=True,
    )

    if args.preflight_only:
        print(json.dumps(preflight, indent=2, sort_keys=True))
        if args.require_paired_policies:
            _o, _u, errs = resolve_strategies(
                requested=args.strategies,
                preflight=preflight,
                want_upstream=bool(project_ids),
                want_offline=bool(offline_wfs),
                allow_baseline_fallback=args.allow_baseline_fallback,
                require_paired_policies=True,
            )
            if errs:
                for e in errs:
                    print(f"error: {e}", file=sys.stderr)
                return 2
        return 0

    offline_strats, upstream_strats, errors = resolve_strategies(
        requested=args.strategies,
        preflight=preflight,
        want_upstream=bool(project_ids),
        want_offline=bool(offline_wfs),
        allow_baseline_fallback=args.allow_baseline_fallback,
        require_paired_policies=args.require_paired_policies,
    )
    if errors:
        for e in errors:
            print(f"error: {e}", file=sys.stderr)
        return 2

    meta = sanitize_obj(
        {
            "record_type": "benchmark_metadata",
            "version": 1,
            "requested_strategies": args.strategies,
            "resolved_offline_strategies": offline_strats,
            "resolved_upstream_strategies": upstream_strats,
            "projects": project_ids,
            "offline_workflows": offline_wfs,
            "upstream_rounds": args.upstream_rounds,
            "offline_rounds": args.offline_rounds,
            "offline_warmup": args.offline_warmup,
            "max_temp_mib": args.max_temp_mib,
            "fixtures_sha256": fixture_hashes,
        },
        REPO_ROOT,
    )

    records: list[dict[str, Any]] = [meta, preflight]
    if args.jsonl:
        args.jsonl.parent.mkdir(parents=True, exist_ok=True)
        with args.jsonl.open("w", encoding="utf-8") as fh:
            for r in records:
                fh.write(json.dumps(r, sort_keys=True) + "\n")

    any_failed = False

    # 1. Offline repeated workflows
    if offline_wfs and offline_strats:
        for wf in offline_wfs:
            print(
                f"[offline] running {wf} ({args.offline_warmup} warmup + {args.offline_rounds} paired rounds) "
                f"across {offline_strats}...",
                flush=True,
            )
            wf_recs = run_offline_benchmark(
                workflow=wf,
                strategies=offline_strats,
                anneal_bin=args.anneal,
                repo_root=REPO_ROOT,
                scratch_root=args.scratch_dir,
                rounds=args.offline_rounds,
                warmup=args.offline_warmup,
                max_temp_mib=args.max_temp_mib,
            )
            for rec in wf_recs:
                records.append(rec)
                _write_record(args.jsonl, rec)
                if not rec["ok"]:
                    any_failed = True

    # 2. Cross-environment reproducibility probe
    if not args.skip_repro_probe and offline_strats:
        print(
            f"[repro] running c-repro cross-env probe across {offline_strats}...",
            flush=True,
        )
        repro_recs = run_cross_env_repro_probe(
            strategies=offline_strats,
            anneal_bin=args.anneal,
            repo_root=REPO_ROOT,
            scratch_root=args.scratch_dir,
        )
        for rec in repro_recs:
            records.append(rec)
            _write_record(args.jsonl, rec)
            if not rec["ok"]:
                any_failed = True
            print(
                f"  -> {rec['strategy']}: cooperative_4of4={rec['cooperative_all_match']} "
                f"uncoop_clock={rec['uncooperative_clock_match']}",
                flush=True,
            )

    # 3. Upstream scenarios via `anneal scenario` (serial, one project at a time)
    if entries and upstream_strats:
        up_recs = run_upstream_benchmarks(
            entries=entries,
            pins=pins,
            strategies=upstream_strats,
            anneal_bin=args.anneal,
            repo_root=REPO_ROOT,
            scratch_root=args.scratch_dir,
            rounds=args.upstream_rounds,
            timeout_s=args.timeout,
            max_temp_mib=args.max_temp_mib,
            on_record=lambda rec: _write_record(args.jsonl, rec),
        )
        for rec in up_recs:
            records.append(rec)
            if not rec["ok"]:
                any_failed = True

    summary = summarize_records(records)
    if args.summary_json:
        args.summary_json.parent.mkdir(parents=True, exist_ok=True)
        args.summary_json.write_text(
            json.dumps(summary, indent=2, sort_keys=True) + "\n", encoding="utf-8"
        )
    if args.report_md:
        args.report_md.parent.mkdir(parents=True, exist_ok=True)
        jsonl_rel = args.jsonl.name if args.jsonl else "determinism.jsonl"
        summary_rel = args.summary_json.name if args.summary_json else "determinism-summary.json"
        args.report_md.write_text(
            render_markdown_report(summary, jsonl_rel=jsonl_rel, summary_rel=summary_rel),
            encoding="utf-8",
        )

    print(
        f"\nDone. paired_policies_executed={summary['paired_policies_executed']} "
        f"records={len(records)} any_failed={any_failed}",
        flush=True,
    )
    return 1 if any_failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
