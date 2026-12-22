#!/usr/bin/env python3
"""Summary aggregation and Markdown report generator for scripts/bench-integrity."""

from __future__ import annotations

import statistics
import sys
from pathlib import Path
from typing import Any

_SCRIPTS_DIR = str(Path(__file__).resolve().parent.parent)
if _SCRIPTS_DIR not in sys.path:
    # Appended so harness-local modules (preflight, report, ...) keep precedence.
    sys.path.append(_SCRIPTS_DIR)

from bench_common.records import load_jsonl  # noqa: E402,F401
from bench_common.stats import (  # noqa: E402,F401
    summary_stats as _stats,
    mib as _mib,
    fmt_ms as _fmt_ms,
)

WORKLOAD_ORDER = ("large_file", "many_file_tree")
SINGLE_MODE_ORDER = ("default", "strict_validated")
SINGLE_PHASE_ORDER = ("cold", "warm", "edit", "recheck_cache")

CONCURRENCY_SCENARIO_ORDER = (
    "concurrent_cold_large",
    "concurrent_warm_large",
    "concurrent_cold_tree",
    "concurrent_warm_tree",
    "concurrent_disjoint_mixed",
)

CORRUPTION_PROBE_ORDER = (
    "corrupt_large_output_blob",
    "corrupt_large_input_blob",
    "corrupt_tree_output_member_blob",
    "corrupt_tree_input_member_blob",
    "corrupt_tree_manifest_blob",
    "corrupt_concurrent_large",
)

CORRUPTION_MODE_ORDER = ("default", "strict_validated", "sample_100")


def _paired_delta(base_ms: float | None, cand_ms: float | None) -> dict[str, float | None] | None:
    if base_ms is None or cand_ms is None:
        return None
    delta_ms = round(cand_ms - base_ms, 2)
    delta_pct = round(100.0 * delta_ms / base_ms, 2) if base_ms else None
    ratio = round(cand_ms / base_ms, 3) if base_ms else None
    return {
        "baseline_ms": base_ms,
        "candidate_ms": cand_ms,
        "delta_ms": delta_ms,
        "delta_pct": delta_pct,
        "ratio": ratio,
    }


def _fmt_delta(d: dict[str, float | None] | None) -> str:
    if not d:
        return "n/a"
    dms = d.get("delta_ms")
    dpct = d.get("delta_pct")
    ratio = d.get("ratio")
    if dms is None or dpct is None or ratio is None:
        return "n/a"
    return f"{dms:+.1f} ms ({dpct:+.1f}%, {ratio:.2f}x)"


def summarize_records(records: list[dict[str, Any]]) -> dict[str, Any]:
    preflights: dict[str, dict[str, Any]] = {}
    for r in records:
        if r.get("record_type") == "preflight":
            preflights[str(r.get("role", "baseline"))] = r

    roles = [r for r in ("baseline", "candidate") if r in preflights]
    if not roles:
        roles = sorted(preflights.keys())
    paired = "baseline" in preflights and "candidate" in preflights

    run_config = next((r for r in records if r.get("record_type") == "run_config"), {})
    run_footer = next((r for r in records if r.get("record_type") == "run_footer"), {})
    cross_check = next(
        (r for r in records if r.get("record_type") == "cross_binary_control_check"), None
    )

    # Fresh controls by role
    controls: dict[str, dict[str, Any]] = {}
    for r in records:
        if r.get("record_type") == "fresh_control":
            role = str(r.get("role", "baseline"))
            controls.setdefault(role, {})[str(r["name"])] = {
                "target": r.get("target"),
                "ok": r.get("ok"),
                "elapsed_ms": r.get("elapsed_ms"),
                "executed": r.get("executed"),
                "local_hits": r.get("local_hits"),
                "exec_count_ok": r.get("exec_count_ok"),
                "disk_blobs_ok": r.get("disk_blobs_ok"),
                "checked_output_blobs": r.get("checked_output_blobs"),
                "checked_tree_member_blobs": r.get("checked_tree_member_blobs"),
                "outputs_count": len(r.get("outputs") or {}),
            }

    # Mode statuses by (role, mode)
    mode_statuses: dict[str, dict[str, Any]] = {}
    for r in records:
        if r.get("record_type") == "mode_status":
            mode_statuses.setdefault(str(r.get("role", "baseline")), {})[str(r["mode"])] = r

    # Validation setup timings by (role, target)
    val_groups: dict[tuple[str, str], list[float]] = {}
    for r in records:
        if r.get("record_type") == "validation_setup":
            val_groups.setdefault((str(r.get("role", "baseline")), str(r["target"])), []).append(
                float(r["elapsed_ms"])
            )
    validation_setup: dict[str, dict[str, Any]] = {}
    for (role, target), vals in sorted(val_groups.items()):
        validation_setup.setdefault(role, {})[target] = _stats(vals)

    # Single-worker aggregation: role -> mode -> workload -> phase
    sw_groups: dict[tuple[str, str, str, str], list[dict[str, Any]]] = {}
    for r in records:
        if r.get("record_type") == "single_worker":
            key = (
                str(r.get("role", "baseline")),
                str(r.get("mode", "default")),
                str(r["workload"]),
                str(r["phase"]),
            )
            sw_groups.setdefault(key, []).append(r)

    single_worker: dict[str, dict[str, dict[str, dict[str, Any]]]] = {}
    for (role, mode, workload, phase), rows in sorted(sw_groups.items()):
        single_worker.setdefault(role, {}).setdefault(mode, {}).setdefault(workload, {})[phase] = {
            "rounds": len(rows),
            "passed": sum(1 for r in rows if r.get("ok")),
            "elapsed_ms": _stats([float(r["elapsed_ms"]) for r in rows]),
            "peak_rss_mib": _stats([float(r["peak_rss_mib"]) for r in rows]),
            "total_cpu_ms": _stats(
                [float(r["user_cpu_ms"]) + float(r["sys_cpu_ms"]) for r in rows]
            ),
            "executed_median": round(statistics.median(r["executed"] for r in rows), 2),
            "local_hits_median": round(statistics.median(r["local_hits"] for r in rows), 2),
            "expected_executed": rows[0].get("expected_executed"),
            "expected_local_hits": rows[0].get("expected_local_hits"),
            "exec_count_verified": sum(1 for r in rows if r.get("exec_count_ok")),
            "outputs_verified": sum(
                1 for r in rows if (r.get("output_verification") or {}).get("matched")
            ),
            "disk_blobs_verified": sum(
                1 for r in rows if (r.get("output_verification") or {}).get("disk_blobs_ok")
            ),
            "store_logical_mib": _mib(statistics.median(r["store_logical_bytes"] for r in rows)),
            "store_physical_mib": _mib(statistics.median(r["store_physical_bytes"] for r in rows)),
            "store_claims_files_median": int(
                statistics.median(r["store_claims_files"] for r in rows)
            ),
            "max_quarantined": max(int(r.get("quarantined_count", 0)) for r in rows),
        }

    # Single-worker paired deltas (candidate vs baseline) + intra-binary strict vs default deltas
    single_paired: dict[str, dict[str, dict[str, Any]]] = {}
    if paired:
        for mode in SINGLE_MODE_ORDER:
            for workload in WORKLOAD_ORDER:
                for phase in SINGLE_PHASE_ORDER:
                    b_med = (
                        (((single_worker.get("baseline") or {}).get(mode) or {}).get(workload) or {})
                        .get(phase, {})
                        .get("elapsed_ms", {})
                        .get("median")
                    )
                    c_med = (
                        (((single_worker.get("candidate") or {}).get(mode) or {}).get(workload) or {})
                        .get(phase, {})
                        .get("elapsed_ms", {})
                        .get("median")
                    )
                    delta = _paired_delta(b_med, c_med)
                    if delta is not None:
                        single_paired.setdefault(mode, {}).setdefault(workload, {})[phase] = delta

    strict_vs_default: dict[str, dict[str, dict[str, Any]]] = {}
    for role in roles:
        for workload in WORKLOAD_ORDER:
            for phase in ("cold", "warm", "edit"):
                d_med = (
                    (((single_worker.get(role) or {}).get("default") or {}).get(workload) or {})
                    .get(phase, {})
                    .get("elapsed_ms", {})
                    .get("median")
                )
                s_med = (
                    (((single_worker.get(role) or {}).get("strict_validated") or {}).get(workload) or {})
                    .get(phase, {})
                    .get("elapsed_ms", {})
                    .get("median")
                )
                delta = _paired_delta(d_med, s_med)
                if delta is not None:
                    strict_vs_default.setdefault(role, {}).setdefault(workload, {})[phase] = {
                        "default_ms": d_med,
                        "strict_ms": s_med,
                        "delta_ms": delta["delta_ms"],
                        "delta_pct": delta["delta_pct"],
                        "ratio": delta["ratio"],
                    }

    # Sampling aggregation: role -> pct
    samp_groups: dict[tuple[str, int], list[dict[str, Any]]] = {}
    for r in records:
        if r.get("record_type") == "cache_sample_percent":
            samp_groups.setdefault((str(r.get("role", "baseline")), int(r["sample_percent"])), []).append(r)

    sampling: dict[str, dict[str, Any]] = {}
    for role in roles:
        st = (mode_statuses.get(role) or {}).get("cache_sample_percent") or {}
        percents_out: dict[str, Any] = {}
        ref_0_rows = samp_groups.get((role, 0)) or []
        ref_0_ms = statistics.median(float(r["elapsed_ms"]) for r in ref_0_rows) if ref_0_rows else None
        for (r_role, pct), rows in sorted(samp_groups.items()):
            if r_role != role:
                continue
            tot_exec = sum(int(r["executed"]) for r in rows)
            tot_hits = sum(int(r["local_hits"]) for r in rows)
            tot_ops = tot_exec + tot_hits
            med_ms = statistics.median(float(r["elapsed_ms"]) for r in rows)
            percents_out[str(pct)] = {
                "sample_percent": pct,
                "rounds": len(rows),
                "passed": sum(1 for r in rows if r.get("ok")),
                "elapsed_ms": _stats([float(r["elapsed_ms"]) for r in rows]),
                "delta_vs_0pct_ms": round(med_ms - ref_0_ms, 2) if ref_0_ms is not None else None,
                "delta_vs_0pct_pct": round(100.0 * (med_ms - ref_0_ms) / ref_0_ms, 2)
                if ref_0_ms
                else None,
                "total_executed": tot_exec,
                "total_local_hits": tot_hits,
                "observed_sample_rate_pct": round(100.0 * tot_exec / tot_ops, 2) if tot_ops else 0.0,
                "outputs_verified": sum(
                    1 for r in rows if (r.get("output_verification") or {}).get("matched")
                ),
                "max_quarantined": max(int(r.get("quarantined_count", 0)) for r in rows),
            }
        sampling[role] = {
            "status": st.get("status", "unsupported"),
            "reason": st.get("reason"),
            "percents": percents_out,
        }

    sampling_paired: dict[str, Any] = {}
    if paired:
        b_pcts = (sampling.get("baseline") or {}).get("percents") or {}
        c_pcts = (sampling.get("candidate") or {}).get("percents") or {}
        for pct_k in sorted(set(b_pcts.keys()) & set(c_pcts.keys()), key=int):
            d = _paired_delta(
                (b_pcts[pct_k].get("elapsed_ms") or {}).get("median"),
                (c_pcts[pct_k].get("elapsed_ms") or {}).get("median"),
            )
            if d is not None:
                sampling_paired[pct_k] = d

    # Concurrency aggregation: role -> mode -> scenario -> str(workers)
    conc_groups: dict[tuple[str, str, str, int], list[dict[str, Any]]] = {}
    for r in records:
        if r.get("record_type") == "concurrency":
            key = (
                str(r.get("role", "baseline")),
                str(r.get("mode", "default")),
                str(r["scenario"]),
                int(r["workers"]),
            )
            conc_groups.setdefault(key, []).append(r)

    concurrency: dict[str, dict[str, dict[str, dict[str, Any]]]] = {}
    for (role, mode, scenario, workers), rows in sorted(conc_groups.items()):
        concurrency.setdefault(role, {}).setdefault(mode, {}).setdefault(scenario, {})[
            str(workers)
        ] = {
            "workers": workers,
            "rounds": len(rows),
            "all_ok_rounds": sum(1 for r in rows if r.get("all_ok")),
            "failed_workers_total": sum(int(r.get("failed_workers", 0)) for r in rows),
            "makespan_ms": _stats([float(r["makespan_ms"]) for r in rows]),
            "worker_median_ms": _stats([float(r["worker_elapsed_median_ms"]) for r in rows]),
            "worker_max_ms": _stats([float(r["worker_elapsed_max_ms"]) for r in rows]),
            "throughput_builds_per_sec": round(
                statistics.median(float(r["throughput_builds_per_sec"]) for r in rows), 2
            ),
            "total_executed_median": round(
                statistics.median(int(r["total_executed"]) for r in rows), 2
            ),
            "total_local_hits_median": round(
                statistics.median(int(r["total_local_hits"]) for r in rows), 2
            ),
            "execution_amplification_median": round(
                statistics.median(float(r["execution_amplification"]) for r in rows), 2
            ),
            "exec_count_verified_rounds": sum(1 for r in rows if r.get("exec_count_ok")),
            "all_outputs_verified_rounds": sum(1 for r in rows if r.get("all_outputs_verified")),
            "max_worker_peak_rss_mib": round(
                statistics.median(float(r["max_worker_peak_rss_mib"]) for r in rows), 2
            ),
            "sum_worker_peak_rss_mib": round(
                statistics.median(float(r["sum_worker_peak_rss_mib"]) for r in rows), 2
            ),
            "aggregate_peak_rss_mib": round(
                statistics.median(float(r["aggregate_peak_rss_mib"]) for r in rows), 2
            ),
            "store_physical_mib": _mib(statistics.median(r["store_physical_bytes"] for r in rows)),
            "store_logical_mib": _mib(statistics.median(r["store_logical_bytes"] for r in rows)),
            "store_claims_files_median": int(
                statistics.median(r["store_claims_files"] for r in rows)
            ),
        }

    concurrency_paired: dict[str, dict[str, dict[str, Any]]] = {}
    if paired:
        for mode in SINGLE_MODE_ORDER:
            for scenario in CONCURRENCY_SCENARIO_ORDER:
                b_by_w = (((concurrency.get("baseline") or {}).get(mode) or {}).get(scenario)) or {}
                c_by_w = (((concurrency.get("candidate") or {}).get(mode) or {}).get(scenario)) or {}
                for w_k in sorted(set(b_by_w.keys()) & set(c_by_w.keys()), key=int):
                    d = _paired_delta(
                        (b_by_w[w_k].get("makespan_ms") or {}).get("median"),
                        (c_by_w[w_k].get("makespan_ms") or {}).get("median"),
                    )
                    if d is not None:
                        concurrency_paired.setdefault(mode, {}).setdefault(scenario, {})[w_k] = d

    # Corruption probes: role -> mode -> probe
    corruption: dict[str, dict[str, dict[str, Any]]] = {}
    for r in records:
        if r.get("record_type") == "corruption_probe":
            corruption.setdefault(str(r.get("role", "baseline")), {}).setdefault(
                str(r["mode"]), {}
            )[str(r["probe"])] = r

    # Resource peaks
    scratch_vals = [int(r["scratch_bytes"]) for r in records if "scratch_bytes" in r]
    single_rss_vals = [
        float(r["peak_rss_mib"]) for r in records if r.get("record_type") == "single_worker"
    ]
    conc_agg_rss = [
        float(r["aggregate_peak_rss_mib"])
        for r in records
        if r.get("record_type") == "concurrency"
    ]
    conc_sum_rss = [
        float(r["sum_worker_peak_rss_mib"])
        for r in records
        if r.get("record_type") == "concurrency"
    ]
    store_phys_vals = [
        int(r["store_physical_bytes"]) for r in records if "store_physical_bytes" in r
    ]

    peaks = {
        "max_scratch_cap_mib": run_config.get("max_scratch_mib"),
        "observed_peak_scratch_mib": _mib(max(scratch_vals)) if scratch_vals else None,
        "observed_peak_store_physical_mib": _mib(max(store_phys_vals)) if store_phys_vals else None,
        "observed_peak_single_worker_rss_mib": round(max(single_rss_vals), 2)
        if single_rss_vals
        else None,
        "observed_peak_concurrent_aggregate_rss_mib": round(max(conc_agg_rss), 2)
        if conc_agg_rss
        else None,
        "observed_peak_concurrent_sum_worker_rss_mib": round(max(conc_sum_rss), 2)
        if conc_sum_rss
        else None,
        "total_benchmark_elapsed_s": run_footer.get("total_elapsed_s"),
    }

    findings = _derive_findings(
        roles=roles,
        paired=paired,
        single_worker=single_worker,
        single_paired=single_paired,
        strict_vs_default=strict_vs_default,
        concurrency=concurrency,
        concurrency_paired=concurrency_paired,
        corruption=corruption,
        cross_check=cross_check,
    )

    return {
        "paired": paired,
        "roles": roles,
        "preflights": preflights,
        "run_config": run_config,
        "fresh_controls": controls,
        "cross_binary_control_check": cross_check,
        "mode_statuses": mode_statuses,
        "validation_setup": validation_setup,
        "single_worker": single_worker,
        "single_worker_paired": single_paired,
        "strict_vs_default": strict_vs_default,
        "sampling": sampling,
        "sampling_paired": sampling_paired,
        "concurrency": concurrency,
        "concurrency_paired": concurrency_paired,
        "corruption_probes": corruption,
        "resource_peaks": peaks,
        "findings": findings,
    }


def _derive_findings(
    *,
    roles: list[str],
    paired: bool,
    single_worker: dict[str, Any],
    single_paired: dict[str, Any],
    strict_vs_default: dict[str, Any],
    concurrency: dict[str, Any],
    concurrency_paired: dict[str, Any],
    corruption: dict[str, Any],
    cross_check: dict[str, Any] | None,
) -> list[dict[str, str]]:
    findings: list[dict[str, str]] = []

    if cross_check is not None:
        if cross_check.get("all_matched"):
            findings.append(
                {
                    "severity": "INFO",
                    "title": f"Cross-binary digest equivalence verified across all {cross_check.get('variants_checked')} fresh cold controls",
                    "evidence": "Baseline and candidate emitted bit-identical SHA-256 output digests (and verified CAS blob bytes) for every large-file, directory-tree, and mixed-shard variant.",
                }
            )
        else:
            findings.append(
                {
                    "severity": "HIGH",
                    "title": "Cross-binary digest mismatch detected between baseline and candidate fresh controls",
                    "evidence": f"{len(cross_check.get('mismatches') or [])} variant(s) disagreed between baseline and candidate.",
                }
            )

    # Corruption outcomes per role
    for role in roles:
        def_probes = (corruption.get(role) or {}).get("default") or {}
        silent = [p for p, rec in def_probes.items() if rec.get("outcome") == "silent_corruption"]
        healed = [
            p for p, rec in def_probes.items() if rec.get("outcome") in ("auto_recovered_in_place", "recovered_on_retry")
        ]
        failed_closed = [
            p for p, rec in def_probes.items() if rec.get("outcome") == "failed_closed_clean_store_required"
        ]
        if silent:
            findings.append(
                {
                    "severity": "HIGH",
                    "title": f"[{role}] Default mode silently served corrupted CAS bytes on {len(silent)}/{len(def_probes)} probes",
                    "evidence": f"Silent corruption observed on: {', '.join(f'`{p}`' for p in sorted(silent))}.",
                }
            )
        elif healed:
            findings.append(
                {
                    "severity": "INFO",
                    "title": f"[{role}] Default mode detected and recovered in-place on {len(healed)}/{len(def_probes)} CAS corruption probes",
                    "evidence": f"Zero silent corruptions; in-place recovery verified on: {', '.join(f'`{p}`' for p in sorted(healed))}.",
                }
            )
        elif failed_closed:
            findings.append(
                {
                    "severity": "INFO",
                    "title": f"[{role}] Default mode detected all {len(failed_closed)}/{len(def_probes)} CAS corruption probes (failed closed)",
                    "evidence": f"Zero silent corruptions; failed closed requiring clean store on: {', '.join(f'`{p}`' for p in sorted(failed_closed))}.",
                }
            )

    # Paired warm overhead on default mode
    if paired:
        def_p = single_paired.get("default") or {}
        notes = []
        for wl in WORKLOAD_ORDER:
            w_d = (def_p.get(wl) or {}).get("warm")
            if w_d:
                notes.append(f"`{wl}` warm: {_fmt_delta(w_d)}")
            e_d = (def_p.get(wl) or {}).get("edit")
            if e_d:
                notes.append(f"`{wl}` edit: {_fmt_delta(e_d)}")
        if notes:
            findings.append(
                {
                    "severity": "INFO",
                    "title": "Paired candidate vs baseline latency deltas (default mode)",
                    "evidence": "; ".join(notes) + ".",
                }
            )

        # Paired 6w concurrency warm deltas
        c_def = concurrency_paired.get("default") or {}
        c_notes = []
        for sc in ("concurrent_warm_large", "concurrent_warm_tree", "concurrent_disjoint_mixed"):
            by_w = c_def.get(sc) or {}
            if by_w:
                max_w = max(by_w.keys(), key=int)
                c_notes.append(f"`{sc}` ({max_w}w): {_fmt_delta(by_w[max_w])}")
        if c_notes:
            findings.append(
                {
                    "severity": "INFO",
                    "title": "Paired shared-CAS multi-agent concurrency deltas (default mode)",
                    "evidence": "; ".join(c_notes) + ".",
                }
            )
    else:
        # Single-binary strict vs default hash-on-use cost
        role = roles[0] if roles else "baseline"
        svd = strict_vs_default.get(role) or {}
        notes = []
        for wl in WORKLOAD_ORDER:
            wd = (svd.get(wl) or {}).get("warm")
            if wd:
                notes.append(
                    f"`{wl}` warm strict vs default: {wd['default_ms']:.1f} -> {wd['strict_ms']:.1f} ms "
                    f"({wd['delta_ms']:+.1f} ms, {wd['ratio']:.2f}x)"
                )
        if notes:
            findings.append(
                {
                    "severity": "INFO",
                    "title": f"[{role}] Measured use-time hashing cost (`strict_validated` vs `default`)",
                    "evidence": "; ".join(notes) + ".",
                }
            )

    # Check concurrency worker failures
    for role in roles:
        for mode in SINGLE_MODE_ORDER:
            for sc, by_w in (((concurrency.get(role) or {}).get(mode)) or {}).items():
                for w_k, row in sorted(by_w.items(), key=lambda kv: int(kv[0])):
                    if int(row.get("failed_workers_total", 0)) > 0:
                        findings.append(
                            {
                                "severity": "HIGH",
                                "title": f"[{role}] Worker failures in `{mode}/{sc}` at {w_k}w",
                                "evidence": f"{row['failed_workers_total']} failed worker(s) across {row['rounds']} rounds.",
                            }
                        )

    return findings


def render_markdown_report(
    summary: dict[str, Any],
    raw_name: str = "integrity.jsonl",
    summary_name: str = "integrity-summary.json",
) -> str:
    paired = bool(summary.get("paired"))
    roles: list[str] = list(summary.get("roles") or [])
    preflights = summary.get("preflights") or {}
    cfg = summary.get("run_config") or {}
    peaks = summary.get("resource_peaks") or {}
    primary_pf = preflights.get(roles[0], {}) if roles else {}
    host = primary_pf.get("host") or {}

    lines: list[str] = []
    title = (
        "# Paired CAS Hash-on-Use Integrity Benchmarks"
        if paired
        else "# CAS Hash-on-Use Integrity Benchmarks (Baseline)"
    )
    lines.append(title)
    lines.append("")
    if paired:
        b_bin = (preflights.get("baseline") or {}).get("binary") or {}
        c_bin = (preflights.get("candidate") or {}).get("binary") or {}
        lines.append(
            f"> **Status:** Interleaved AB/BA paired CAS hash-on-use benchmark on `{host.get('platform', 'unknown')}` "
            f"comparing frozen baseline `{b_bin.get('path', 'unknown')}` against candidate `{c_bin.get('path', 'unknown')}`. "
            f"[Sanitized records]({raw_name}) and [summary]({summary_name})."
        )
    else:
        b_bin = primary_pf.get("binary") or {}
        lines.append(
            f"> **Status:** Single-binary baseline CAS hash-on-use measurement on `{host.get('platform', 'unknown')}` "
            f"using `{b_bin.get('path', 'unknown')}` (`{b_bin.get('version', 'unknown')}`). "
            f"[Sanitized records]({raw_name}) and [summary]({summary_name})."
        )
    lines.append("")
    lines.append(
        "Harness: [scripts/bench-integrity/run.py](../../scripts/bench-integrity/run.py) "
        "(offline tests: [scripts/bench-integrity/test_bench_integrity.py](../../scripts/bench-integrity/test_bench_integrity.py))."
    )
    lines.append("")

    # --- Key findings ---
    findings = summary.get("findings") or []
    if findings:
        lines.append("## Key observations")
        lines.append("")
        for f in findings:
            lines.append(f"- **[{f['severity']}] {f['title']}:** {f['evidence']}")
        lines.append("")

    # --- Environment & binary provenance ---
    lines.append("## Environment and measured binaries")
    lines.append("")
    lines.append("| Component | Value |")
    lines.append("| --- | --- |")
    lines.append(
        f"| Host | `{host.get('platform')}` (`{host.get('machine')}`, {host.get('cpu_count')} CPUs) |"
    )
    if host.get("loadavg"):
        lines.append(
            f"| Host load average (preflight) | `{' / '.join(str(x) for x in host['loadavg'])}` |"
        )
    for role in roles:
        b = (preflights.get(role) or {}).get("binary") or {}
        lines.append(
            f"| `{role}` binary | `{b.get('path')}` (`{b.get('version')}`, SHA-256 `{(b.get('sha256') or '')[:16]}…`) |"
        )
        cli_f = (preflights.get(role) or {}).get("cli_flags") or {}
        if cli_f.get("integrity_flags"):
            lines.append(
                f"| `{role}` discovered integrity flags | `{', '.join(cli_f['integrity_flags'])}` |"
            )
        if cli_f.get("cache_subcommands"):
            lines.append(
                f"| `{role}` `cache` subcommands | `{', '.join(cli_f['cache_subcommands'])}` |"
            )
    lines.append(
        f"| Workload shape | large files `3 × {cfg.get('large_file_mib')} MiB` ({3 * int(cfg.get('large_file_mib', 0))} MiB), "
        f"tree `{cfg.get('tree_files')}+{cfg.get('tree_out_files')}` files, workers `{cfg.get('workers')}` |"
    )
    lines.append(
        f"| Resource bounds | scratch cap `{peaks.get('max_scratch_cap_mib')} MiB` (<= 2048 MiB), "
        f"peak scratch `{peaks.get('observed_peak_scratch_mib')} MiB`, "
        f"peak store phys `{peaks.get('observed_peak_store_physical_mib')} MiB`, "
        f"total wall `{peaks.get('total_benchmark_elapsed_s')} s` |"
    )
    lines.append("")

    # --- Preflight capability matrix ---
    lines.append("## Preflight capability matrix (no hidden skipping)")
    lines.append("")
    lines.append("| Role | Capability | Status | Probe rc | Preflight finding |")
    lines.append("| --- | --- | --- | ---: | --- |")
    for role in roles:
        caps = (preflights.get(role) or {}).get("capabilities") or {}
        for cap_name in (
            "baseline",
            "tree_outputs",
            "recheck_cache",
            "cache_sample_percent",
            "local_assurance_validated",
        ):
            c = caps.get(cap_name) or {}
            st = "**SUPPORTED**" if c.get("status") == "supported" else "**UNSUPPORTED**"
            rc = c.get("probe_rc")
            rc_s = str(rc) if rc is not None else "n/a"
            reason = str(c.get("reason", "")).replace("|", "\\|")
            lines.append(f"| `{role}` | `{cap_name}` | {st} | {rc_s} | {reason} |")
    lines.append("")

    # --- Fresh cold controls & digest equivalence ---
    lines.append("## Fresh cold controls & on-disk CAS digest verification")
    lines.append("")
    cross = summary.get("cross_binary_control_check")
    if cross is not None:
        status_str = "PASS (100% identical)" if cross.get("all_matched") else "**FAIL (MISMATCH)**"
        lines.append(
            f"- **Cross-binary digest equivalence (`baseline` vs `candidate`):** {status_str} "
            f"across `{cross.get('variants_checked')}` variants."
        )
        lines.append("")
    lines.append(
        "| Role | Control variant | Target | Cold wall | Exec/Hits | Disk blobs verified | Status |"
    )
    lines.append("| --- | --- | --- | ---: | ---: | ---: | --- |")
    for role in roles:
        for cname, c in sorted((summary.get("fresh_controls") or {}).get(role, {}).items()):
            ok = bool(c.get("ok") and c.get("exec_count_ok") and c.get("disk_blobs_ok"))
            blobs_s = f"{c.get('checked_output_blobs', 0)} out + {c.get('checked_tree_member_blobs', 0)} tree"
            lines.append(
                f"| `{role}` | `{cname}` | `{c.get('target')}` | {c.get('elapsed_ms', 0):.1f} ms | "
                f"{c.get('executed')}/{c.get('local_hits')} | {blobs_s} | {'pass' if ok else '**FAIL**'} |"
            )
    lines.append("")

    # --- Single-worker lifecycle ---
    lines.append("## Single-worker lifecycle: large files & many-file directory trees")
    lines.append("")
    val_setup = summary.get("validation_setup") or {}
    if val_setup:
        lines.append("Separate `anneal reproducibility check` setup timings for `strict_validated` mode:")
        lines.append("")
        for role in roles:
            for target, st in sorted((val_setup.get(role) or {}).items()):
                lines.append(f"- `{role}` `{target}`: {_fmt_ms(st)} (n={st['count']})")
        lines.append("")

    sw = summary.get("single_worker") or {}
    sw_paired = summary.get("single_worker_paired") or {}
    if paired:
        lines.append("### Paired comparison (`candidate` vs `baseline`)")
        lines.append("")
        lines.append(
            "| Mode | Workload | Phase | Baseline median (min–max) | Candidate median (min–max) | Delta (cand vs base) | Verified (B / C) |"
        )
        lines.append("| --- | --- | --- | ---: | ---: | ---: | --- |")
        for mode in SINGLE_MODE_ORDER:
            for wl in WORKLOAD_ORDER:
                for phase in SINGLE_PHASE_ORDER:
                    b_row = (((sw.get("baseline") or {}).get(mode) or {}).get(wl) or {}).get(phase)
                    c_row = (((sw.get("candidate") or {}).get(mode) or {}).get(wl) or {}).get(phase)
                    if not b_row and not c_row:
                        continue
                    d = (((sw_paired.get(mode) or {}).get(wl)) or {}).get(phase)
                    b_v = f"{b_row['outputs_verified']}/{b_row['rounds']}" if b_row else "n/a"
                    c_v = f"{c_row['outputs_verified']}/{c_row['rounds']}" if c_row else "n/a"
                    lines.append(
                        f"| `{mode}` | `{wl}` | `{phase}` | "
                        f"{_fmt_ms((b_row or {}).get('elapsed_ms'))} | "
                        f"{_fmt_ms((c_row or {}).get('elapsed_ms'))} | "
                        f"{_fmt_delta(d)} | {b_v} / {c_v} |"
                    )
        lines.append("")
    else:
        role = roles[0]
        lines.append(
            "| Mode | Workload | Phase | Pass | Median wall (min–max) | Exec/Hits | Deep digest check | Peak RSS | Store phys |"
        )
        lines.append("| --- | --- | --- | ---: | ---: | ---: | --- | ---: | ---: |")
        for mode in SINGLE_MODE_ORDER:
            for wl in WORKLOAD_ORDER:
                for phase in SINGLE_PHASE_ORDER:
                    row = (((sw.get(role) or {}).get(mode) or {}).get(wl) or {}).get(phase)
                    if not row:
                        continue
                    r_cnt = row["rounds"]
                    rss = (row.get("peak_rss_mib") or {}).get("median", 0.0)
                    lines.append(
                        f"| `{mode}` | `{wl}` | `{phase}` | {row['passed']}/{r_cnt} | "
                        f"{_fmt_ms(row.get('elapsed_ms'))} | "
                        f"{row['executed_median']:.0f}/{row['local_hits_median']:.0f} "
                        f"({row['expected_executed']}/{row['expected_local_hits']}) | "
                        f"{row['outputs_verified']}/{r_cnt} deep, {row['exec_count_verified']}/{r_cnt} count | "
                        f"{rss:.1f} MiB | {row['store_physical_mib']:.2f} MiB |"
                    )
        lines.append("")
        svd = (summary.get("strict_vs_default") or {}).get(role) or {}
        if svd:
            lines.append("### Intra-binary `strict_validated` vs `default` overhead")
            lines.append("")
            lines.append("| Workload | Phase | Default median | Strict median | Delta |")
            lines.append("| --- | --- | ---: | ---: | ---: |")
            for wl in WORKLOAD_ORDER:
                for phase in ("cold", "warm", "edit"):
                    d = (svd.get(wl) or {}).get(phase)
                    if d:
                        lines.append(
                            f"| `{wl}` | `{phase}` | {d['default_ms']:.1f} ms | {d['strict_ms']:.1f} ms | "
                            f"{d['delta_ms']:+.1f} ms ({d['delta_pct']:+.1f}%, {d['ratio']:.2f}x) |"
                        )
            lines.append("")

    # --- Sampling sweep ---
    lines.append("## Probabilistic sampling (`--cache-sample-percent` on 10-action `//:mixed_bundle`)")
    lines.append("")
    samp = summary.get("sampling") or {}
    samp_paired = summary.get("sampling_paired") or {}
    if paired and (samp.get("baseline") or {}).get("percents") and (samp.get("candidate") or {}).get("percents"):
        lines.append(
            "| Sample % | Baseline wall (obs rate) | Candidate wall (obs rate) | Delta (cand vs base) | Verified (B / C) |"
        )
        lines.append("| ---: | ---: | ---: | ---: | --- |")
        b_p = samp["baseline"]["percents"]
        c_p = samp["candidate"]["percents"]
        for pct_k in sorted(set(b_p.keys()) | set(c_p.keys()), key=int):
            br = b_p.get(pct_k)
            cr = c_p.get(pct_k)
            b_s = f"{_fmt_ms(br['elapsed_ms'])} ({br['observed_sample_rate_pct']:.1f}%)" if br else "n/a"
            c_s = f"{_fmt_ms(cr['elapsed_ms'])} ({cr['observed_sample_rate_pct']:.1f}%)" if cr else "n/a"
            b_v = f"{br['outputs_verified']}/{br['rounds']}" if br else "n/a"
            c_v = f"{cr['outputs_verified']}/{cr['rounds']}" if cr else "n/a"
            lines.append(
                f"| `{pct_k}%` | {b_s} | {c_s} | {_fmt_delta(samp_paired.get(pct_k))} | {b_v} / {c_v} |"
            )
        lines.append("")
    else:
        for role in roles:
            s_role = samp.get(role) or {}
            if s_role.get("status") != "supported" or not s_role.get("percents"):
                lines.append(f"- `{role}`: **UNSUPPORTED** ({s_role.get('reason')})")
                continue
            lines.append(
                "| Role | Sample % | Pass | Median wall (min–max) | Delta vs 0% | Exec / Hits | Observed rate | Deep verified |"
            )
            lines.append("| --- | ---: | ---: | ---: | ---: | ---: | ---: | --- |")
            for pct_k, row in sorted(s_role["percents"].items(), key=lambda kv: int(kv[0])):
                d_ms = row.get("delta_vs_0pct_ms")
                d_pct = row.get("delta_vs_0pct_pct")
                d_s = f"{d_ms:+.1f} ms ({d_pct:+.1f}%)" if d_ms is not None and d_pct is not None else "n/a"
                lines.append(
                    f"| `{role}` | `{pct_k}%` | {row['passed']}/{row['rounds']} | "
                    f"{_fmt_ms(row.get('elapsed_ms'))} | {d_s} | "
                    f"{row['total_executed']} / {row['total_local_hits']} | "
                    f"{row['observed_sample_rate_pct']:.1f}% | {row['outputs_verified']}/{row['rounds']} |"
                )
        lines.append("")

    # --- Shared multi-agent concurrency ---
    lines.append("## Shared-CAS multi-agent concurrency (<= 6 workers)")
    lines.append("")
    conc = summary.get("concurrency") or {}
    conc_paired = summary.get("concurrency_paired") or {}
    if paired:
        lines.append(
            "| Mode | Scenario | Workers | Baseline makespan (amp) | Candidate makespan (amp) | Delta (cand vs base) | All OK (B/C) | Verified (B/C) |"
        )
        lines.append("| --- | --- | ---: | ---: | ---: | ---: | --- | --- |")
        for mode in SINGLE_MODE_ORDER:
            for sc in CONCURRENCY_SCENARIO_ORDER:
                b_by_w = (((conc.get("baseline") or {}).get(mode) or {}).get(sc)) or {}
                c_by_w = (((conc.get("candidate") or {}).get(mode) or {}).get(sc)) or {}
                for w_k in sorted(set(b_by_w.keys()) | set(c_by_w.keys()), key=int):
                    br = b_by_w.get(w_k)
                    cr = c_by_w.get(w_k)
                    b_s = f"{_fmt_ms(br['makespan_ms'])} ({br['execution_amplification_median']:.2f}x)" if br else "n/a"
                    c_s = f"{_fmt_ms(cr['makespan_ms'])} ({cr['execution_amplification_median']:.2f}x)" if cr else "n/a"
                    d = (((conc_paired.get(mode) or {}).get(sc)) or {}).get(w_k)
                    ok_s = (
                        f"{br['all_ok_rounds']}/{br['rounds']}" if br else "n/a"
                    ) + " / " + (
                        f"{cr['all_ok_rounds']}/{cr['rounds']}" if cr else "n/a"
                    )
                    ver_s = (
                        f"{br['all_outputs_verified_rounds']}/{br['rounds']}" if br else "n/a"
                    ) + " / " + (
                        f"{cr['all_outputs_verified_rounds']}/{cr['rounds']}" if cr else "n/a"
                    )
                    lines.append(
                        f"| `{mode}` | `{sc}` | {w_k} | {b_s} | {c_s} | {_fmt_delta(d)} | {ok_s} | {ver_s} |"
                    )
        lines.append("")
    else:
        role = roles[0]
        lines.append(
            "| Mode | Scenario | Workers | All OK | Makespan median (min–max) | Worker med / max | Throughput | Exec / Hits (amp) | Sum / Live RSS | Store phys | Verified |"
        )
        lines.append("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |")
        for mode in SINGLE_MODE_ORDER:
            for sc in CONCURRENCY_SCENARIO_ORDER:
                by_w = (((conc.get(role) or {}).get(mode) or {}).get(sc)) or {}
                for w_k, row in sorted(by_w.items(), key=lambda kv: int(kv[0])):
                    wm = (row.get("worker_median_ms") or {}).get("median", 0.0)
                    wx = (row.get("worker_max_ms") or {}).get("median", 0.0)
                    lines.append(
                        f"| `{mode}` | `{sc}` | {w_k} | {row['all_ok_rounds']}/{row['rounds']} | "
                        f"{_fmt_ms(row.get('makespan_ms'))} | {wm:.1f} / {wx:.1f} ms | "
                        f"{row['throughput_builds_per_sec']:.2f} b/s | "
                        f"{row['total_executed_median']:.0f}/{row['total_local_hits_median']:.0f} "
                        f"({row['execution_amplification_median']:.2f}x) | "
                        f"{row['sum_worker_peak_rss_mib']:.1f} / {row['aggregate_peak_rss_mib']:.1f} MiB | "
                        f"{row['store_physical_mib']:.2f} MiB | "
                        f"{row['all_outputs_verified_rounds']}/{row['rounds']} deep |"
                    )
        lines.append("")

    # --- Corruption detection & recovery matrix ---
    lines.append("## CAS corruption detection & recovery (size-preserving 1-byte bit-flips)")
    lines.append("")
    corr = summary.get("corruption_probes") or {}
    if paired:
        lines.append(
            "| Mode | Probe | Baseline outcome (wall) | Candidate outcome (wall) | Baseline recovery | Candidate recovery |"
        )
        lines.append("| --- | --- | --- | --- | ---: | ---: |")
        for mode in CORRUPTION_MODE_ORDER:
            for probe in CORRUPTION_PROBE_ORDER:
                br = ((corr.get("baseline") or {}).get(mode) or {}).get(probe)
                cr = ((corr.get("candidate") or {}).get(mode) or {}).get(probe)
                if not br and not cr:
                    continue
                def _fmt_outcome(rec: dict[str, Any] | None) -> str:
                    if not rec:
                        return "n/a"
                    out = rec.get("outcome", "unknown")
                    t = rec.get("attempt1_elapsed_ms")
                    t_s = f" ({t:.1f} ms)" if isinstance(t, (int, float)) else ""
                    if out == "silent_corruption":
                        return f"**`SILENT_CORRUPTION`**{t_s}"
                    if out == "auto_recovered_in_place":
                        return f"**`auto_recovered_in_place`**{t_s}"
                    return f"`{out}`{t_s}"

                def _fmt_rec(rec: dict[str, Any] | None) -> str:
                    if not rec:
                        return "n/a"
                    rm = rec.get("recovery_elapsed_ms")
                    if isinstance(rm, (int, float)):
                        return f"{rm:.1f} ms"
                    return "unrecovered" if rec.get("outcome") == "silent_corruption" else "n/a"

                lines.append(
                    f"| `{mode}` | `{probe}` | {_fmt_outcome(br)} | {_fmt_outcome(cr)} | "
                    f"{_fmt_rec(br)} | {_fmt_rec(cr)} |"
                )
        lines.append("")
    else:
        role = roles[0]
        lines.append(
            "| Mode | Probe | Tampered artifact | Outcome | Detected | Attempt 1 (rc / wall / exec:hits) | Recovery wall | Post-recovery verified |"
        )
        lines.append("| --- | --- | --- | --- | --- | --- | ---: | --- |")
        for mode in CORRUPTION_MODE_ORDER:
            for probe in CORRUPTION_PROBE_ORDER:
                rec = ((corr.get(role) or {}).get(mode) or {}).get(probe)
                if not rec:
                    continue
                if rec.get("status") == "unsupported":
                    lines.append(
                        f"| `{mode}` | `{probe}` | n/a | `unsupported` | n/a | n/a | n/a | n/a |"
                    )
                    continue
                out = rec.get("outcome", "unknown")
                out_s = f"**`{out}`**" if out in ("silent_corruption", "auto_recovered_in_place") else f"`{out}`"
                if probe == "corrupt_concurrent_large":
                    a1 = (
                        f"all_ok={rec.get('all_ok')} / {rec.get('attempt1_elapsed_ms', 0):.1f} ms / "
                        f"{rec.get('total_executed', 0)}:{rec.get('total_local_hits', 0)}"
                    )
                    rec_ms = "n/a"
                    post_v = f"{rec.get('verified_workers', 0)}/{rec.get('workers', 0)} workers"
                else:
                    a1 = (
                        f"rc={rec.get('attempt1_rc')} / {rec.get('attempt1_elapsed_ms', 0):.1f} ms / "
                        f"{rec.get('attempt1_executed', 0)}:{rec.get('attempt1_local_hits', 0)}"
                    )
                    rm = rec.get("recovery_elapsed_ms")
                    rec_ms = f"{rm:.1f} ms" if isinstance(rm, (int, float)) else "unrecovered"
                    post_v = str(bool(rec.get("post_recovery_verified")))
                lines.append(
                    f"| `{mode}` | `{probe}` | `{rec.get('tampered_artifact', 'n/a')}` | {out_s} | "
                    f"`{rec.get('detected')}` | {a1} | {rec_ms} | `{post_v}` |"
                )
        lines.append("")

    # --- Resource bounds summary ---
    lines.append("## Disk & memory pressure summary")
    lines.append("")
    lines.append("| Metric | Observed value |")
    lines.append("| --- | --- |")
    lines.append(f"| Hard scratch cap | `{peaks.get('max_scratch_cap_mib')} MiB` (<= 2048 MiB) |")
    lines.append(f"| Observed peak scratch usage | `{peaks.get('observed_peak_scratch_mib')} MiB` |")
    lines.append(f"| Peak shared-CAS physical usage | `{peaks.get('observed_peak_store_physical_mib')} MiB` |")
    lines.append(f"| Peak single-worker RSS (`wait4`) | `{peaks.get('observed_peak_single_worker_rss_mib')} MiB` |")
    lines.append(
        f"| Peak sampled concurrent aggregate RSS | `{peaks.get('observed_peak_concurrent_aggregate_rss_mib')} MiB` |"
    )
    lines.append(
        f"| Peak sum of per-worker `wait4` max RSS | `{peaks.get('observed_peak_concurrent_sum_worker_rss_mib')} MiB` |"
    )
    lines.append(f"| Total end-to-end runtime | `{peaks.get('total_benchmark_elapsed_s')} s` |")
    lines.append("")

    # --- Reproduce ---
    lines.append("## Reproduce")
    lines.append("")
    lines.append("```sh")
    lines.append("# Offline harness unit & schema tests (no network, no Rust builds)")
    lines.append("nix develop --command python3 -B -m unittest discover -s scripts/bench-integrity -p 'test_*.py'")
    lines.append("")
    lines.append("# Baseline-only measurement on frozen pre-change target/assurance/anneal")
    lines.append(
        "nix develop --command python3 -B scripts/bench-integrity/run.py "
        "--baseline target/assurance/anneal "
        "--jsonl docs/benchmarks/integrity-baseline.jsonl "
        "--summary-json docs/benchmarks/integrity-baseline-summary.json "
        "--report-md docs/benchmarks/integrity-baseline.md"
    )
    lines.append("")
    lines.append("# Paired comparison with a freshly built candidate")
    stem = raw_name.removesuffix(".jsonl") if paired else "integrity"
    options = []
    for key in ("single_rounds", "concurrency_rounds", "sample_rounds", "large_file_mib",
                "tree_files", "tree_out_files", "workers", "sample_percents", "max_scratch_mib"):
        value = cfg.get(key)
        if isinstance(value, list):
            value = ",".join(map(str, value))
        if value is not None:
            options.append(f"--{key.replace('_', '-')} {value}")
    lines.append(
        "nix develop --command python3 -B scripts/bench-integrity/run.py "
        "--baseline target/assurance/anneal "
        "--candidate target/debug/anneal --require-candidate-flags "
        + " ".join(options)
        + f" --jsonl docs/benchmarks/{stem}.jsonl "
        + f"--summary-json docs/benchmarks/{stem}-summary.json "
        + f"--report-md docs/benchmarks/{stem}.md"
    )
    lines.append("```")
    lines.append("")
    return "\n".join(lines)
