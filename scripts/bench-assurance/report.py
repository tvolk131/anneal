#!/usr/bin/env python3
"""Aggregation and operational Markdown report generator for scripts/bench-assurance."""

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

SINGLE_PHASE_ORDER = (
    "cold",
    "warm_noop",
    "recheck_cache",
    "edit_leaf",
    "edit_shared",
    "nondet_cutoff_cold",
    "nondet_cutoff_stable",
    "nondet_cutoff_changed",
)

CONCURRENCY_SCENARIO_ORDER = (
    "concurrent_cold_identical",
    "concurrent_warm_noop",
    "concurrent_disjoint_edits",
    "concurrent_nondet_cutoff",
    "concurrent_recheck_cache",
)


def _fmt_ratio(num: float | None, den: float | None) -> str:
    if num is None or den is None or den == 0:
        return "n/a"
    return f"{num / den:.2f}x"


def _fmt_pct(delta: float | None, base: float | None) -> str:
    if delta is None or base is None or base == 0:
        return "n/a"
    pct = 100.0 * delta / base
    sign = "+" if pct >= 0 else ""
    return f"{sign}{pct:.1f}%"


def summarize_records(records: list[dict[str, Any]]) -> dict[str, Any]:
    preflight = next((r for r in records if r.get("record_type") == "preflight"), {})
    run_config = next((r for r in records if r.get("record_type") == "run_config"), {})
    run_footer = next((r for r in records if r.get("record_type") == "run_footer"), {})
    controls = {
        r["name"]: r for r in records if r.get("record_type") == "fresh_control"
    }
    candidate_statuses = {
        r["mode"]: r for r in records if r.get("record_type") == "candidate_mode_status"
    }
    probes = {
        r["probe"]: r for r in records if r.get("record_type") == "operational_probe"
    }

    # --- Single-worker aggregation ---
    sw_groups: dict[tuple[str, str], list[dict[str, Any]]] = {}
    for rec in records:
        if rec.get("record_type") == "single_worker":
            key = (str(rec.get("mode", "default")), str(rec["phase"]))
            sw_groups.setdefault(key, []).append(rec)

    single_worker: dict[str, dict[str, Any]] = {}
    for (mode, phase), rows in sorted(sw_groups.items()):
        single_worker.setdefault(mode, {})[phase] = {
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
            "store_logical_mib": _mib(
                statistics.median(r["store_logical_bytes"] for r in rows)
            ),
            "store_physical_mib": _mib(
                statistics.median(r["store_physical_bytes"] for r in rows)
            ),
            "store_claims_files_median": int(
                statistics.median(r["store_claims_files"] for r in rows)
            ),
            "workspace_local_mib": _mib(
                statistics.median(r["workspace_local_bytes"] for r in rows)
            ),
            "max_quarantined": max(int(r.get("quarantined_count", 0)) for r in rows),
        }

    # Derived single-worker comparisons for default mode
    def_sw = single_worker.get("default") or {}
    cold_ms = ((def_sw.get("cold") or {}).get("elapsed_ms") or {}).get("median")
    warm_ms = ((def_sw.get("warm_noop") or {}).get("elapsed_ms") or {}).get("median")
    recheck_ms = ((def_sw.get("recheck_cache") or {}).get("elapsed_ms") or {}).get("median")
    leaf_ms = ((def_sw.get("edit_leaf") or {}).get("elapsed_ms") or {}).get("median")
    shared_ms = ((def_sw.get("edit_shared") or {}).get("elapsed_ms") or {}).get("median")
    cutoff_cold_ms = ((def_sw.get("nondet_cutoff_cold") or {}).get("elapsed_ms") or {}).get("median")
    cutoff_stable_ms = ((def_sw.get("nondet_cutoff_stable") or {}).get("elapsed_ms") or {}).get("median")
    cutoff_changed_ms = ((def_sw.get("nondet_cutoff_changed") or {}).get("elapsed_ms") or {}).get("median")

    single_derived: dict[str, Any] = {
        "warm_vs_cold_speedup": round(cold_ms / warm_ms, 2) if (cold_ms and warm_ms) else None,
        "recheck_vs_warm_delta_ms": round(recheck_ms - warm_ms, 2) if (recheck_ms is not None and warm_ms is not None) else None,
        "recheck_vs_warm_multiplier": round(recheck_ms / warm_ms, 2) if (recheck_ms and warm_ms) else None,
        "recheck_vs_cold_delta_ms": round(recheck_ms - cold_ms, 2) if (recheck_ms is not None and cold_ms is not None) else None,
        "recheck_vs_cold_pct": round(100.0 * (recheck_ms - cold_ms) / cold_ms, 2) if (recheck_ms is not None and cold_ms) else None,
        "leaf_edit_vs_cold_pct": round(100.0 * leaf_ms / cold_ms, 2) if (leaf_ms is not None and cold_ms) else None,
        "shared_edit_vs_cold_pct": round(100.0 * shared_ms / cold_ms, 2) if (shared_ms is not None and cold_ms) else None,
        "nondet_cutoff_savings_ms": round(cutoff_cold_ms - cutoff_stable_ms, 2)
        if (cutoff_cold_ms is not None and cutoff_stable_ms is not None)
        else None,
        "nondet_cutoff_savings_pct": round(
            100.0 * (cutoff_cold_ms - cutoff_stable_ms) / cutoff_cold_ms, 2
        )
        if (cutoff_cold_ms and cutoff_stable_ms is not None)
        else None,
        "nondet_cutoff_changed_vs_stable_ratio": round(cutoff_changed_ms / cutoff_stable_ms, 2)
        if (cutoff_changed_ms and cutoff_stable_ms)
        else None,
    }

    # Paired deltas for --local-assurance validated when supported
    la_status = candidate_statuses.get("local_assurance_validated") or {
        "status": ((preflight.get("capabilities") or {}).get("local_assurance_validated") or {}).get(
            "status", "unsupported"
        ),
        "reason": ((preflight.get("capabilities") or {}).get("local_assurance_validated") or {}).get(
            "reason", "unsupported"
        ),
    }
    la_deltas: dict[str, Any] = {"status": la_status.get("status", "unsupported")}
    if la_status.get("status") == "supported" and "local_assurance_validated" in single_worker:
        val_sw = single_worker["local_assurance_validated"]
        phase_deltas: dict[str, Any] = {}
        for phase in SINGLE_PHASE_ORDER:
            d_med = ((def_sw.get(phase) or {}).get("elapsed_ms") or {}).get("median")
            v_med = ((val_sw.get(phase) or {}).get("elapsed_ms") or {}).get("median")
            if d_med is not None and v_med is not None:
                phase_deltas[phase] = {
                    "default_ms": d_med,
                    "validated_ms": v_med,
                    "delta_ms": round(v_med - d_med, 2),
                    "delta_pct": round(100.0 * (v_med - d_med) / d_med, 2) if d_med else None,
                }
        la_deltas["phases"] = phase_deltas
    else:
        la_deltas["reason"] = la_status.get("reason")

    # --- --cache-sample-percent aggregation ---
    csp_status = candidate_statuses.get("cache_sample_percent") or {
        "status": ((preflight.get("capabilities") or {}).get("cache_sample_percent") or {}).get(
            "status", "unsupported"
        ),
        "reason": ((preflight.get("capabilities") or {}).get("cache_sample_percent") or {}).get(
            "reason", "unsupported"
        ),
    }
    csp_rows = [r for r in records if r.get("record_type") == "cache_sample_percent"]
    csp_by_pct: dict[str, Any] = {}
    if csp_status.get("status") == "supported":
        grouped_pct: dict[int, list[dict[str, Any]]] = {}
        for r in csp_rows:
            grouped_pct.setdefault(int(r["sample_percent"]), []).append(r)
        for pct, rows in sorted(grouped_pct.items()):
            tot_exec = sum(int(r["executed"]) for r in rows)
            tot_hits = sum(int(r["local_hits"]) for r in rows)
            tot_ops = tot_exec + tot_hits
            med_ms = statistics.median(float(r["elapsed_ms"]) for r in rows)
            csp_by_pct[str(pct)] = {
                "sample_percent": pct,
                "rounds": len(rows),
                "passed": sum(1 for r in rows if r.get("ok")),
                "elapsed_ms": _stats([float(r["elapsed_ms"]) for r in rows]),
                "overhead_vs_warm_ms": round(med_ms - warm_ms, 2) if warm_ms is not None else None,
                "overhead_vs_warm_pct": round(100.0 * (med_ms - warm_ms) / warm_ms, 2)
                if warm_ms
                else None,
                "total_executed": tot_exec,
                "total_local_hits": tot_hits,
                "observed_sample_rate_pct": round(100.0 * tot_exec / tot_ops, 2) if tot_ops else 0.0,
                "outputs_verified": sum(
                    1 for r in rows if (r.get("output_verification") or {}).get("matched")
                ),
                "max_quarantined": max(int(r.get("quarantined_count", 0)) for r in rows),
            }
    cache_sample_summary = {
        "status": csp_status.get("status", "unsupported"),
        "probe_rc": csp_status.get("probe_rc"),
        "reason": csp_status.get("reason"),
        "percents": csp_by_pct,
    }

    # --- Concurrency aggregation ---
    conc_groups: dict[tuple[str, str, int], list[dict[str, Any]]] = {}
    for rec in records:
        if rec.get("record_type") == "concurrency":
            key = (str(rec.get("mode", "default")), str(rec["scenario"]), int(rec["workers"]))
            conc_groups.setdefault(key, []).append(rec)

    concurrency: dict[str, dict[str, dict[str, Any]]] = {}
    for (mode, scenario, workers), rows in sorted(conc_groups.items()):
        concurrency.setdefault(mode, {}).setdefault(scenario, {})[str(workers)] = {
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
            "all_outputs_verified_rounds": sum(
                1 for r in rows if r.get("all_outputs_verified")
            ),
            "max_worker_peak_rss_mib": round(
                statistics.median(float(r["max_worker_peak_rss_mib"]) for r in rows), 2
            ),
            "sum_worker_peak_rss_mib": round(
                statistics.median(float(r["sum_worker_peak_rss_mib"]) for r in rows), 2
            ),
            "aggregate_peak_rss_mib": round(
                statistics.median(float(r["aggregate_peak_rss_mib"]) for r in rows), 2
            ),
            "aggregate_peak_procs_max": max(
                int(r.get("aggregate_peak_procs", 0)) for r in rows
            ),
            "store_logical_mib": _mib(
                statistics.median(r["store_logical_bytes"] for r in rows)
            ),
            "store_physical_mib": _mib(
                statistics.median(r["store_physical_bytes"] for r in rows)
            ),
            "all_workspaces_local_mib": _mib(
                statistics.median(r["all_workspaces_local_bytes"] for r in rows)
            ),
            "store_claims_files_median": int(
                statistics.median(r["store_claims_files"] for r in rows)
            ),
            "max_quarantined": max(int(r.get("quarantined_count", 0)) for r in rows),
        }

    # Concurrency scaling ratios (default mode)
    def_conc = concurrency.get("default") or {}
    conc_scaling: dict[str, Any] = {}
    for scenario in CONCURRENCY_SCENARIO_ORDER:
        by_w = def_conc.get(scenario) or {}
        w1 = by_w.get("1")
        if not w1:
            continue
        w1_make = (w1.get("makespan_ms") or {}).get("median")
        w1_wmed = (w1.get("worker_median_ms") or {}).get("median")
        entry: dict[str, Any] = {}
        for w_str, row in sorted(by_w.items(), key=lambda kv: int(kv[0])):
            mk = (row.get("makespan_ms") or {}).get("median")
            wm = (row.get("worker_median_ms") or {}).get("median")
            entry[w_str] = {
                "makespan_vs_w1": round(mk / w1_make, 2) if (mk and w1_make) else None,
                "worker_latency_vs_w1": round(wm / w1_wmed, 2) if (wm and w1_wmed) else None,
                "execution_amplification": row.get("execution_amplification_median"),
                "throughput_builds_per_sec": row.get("throughput_builds_per_sec"),
            }
        conc_scaling[scenario] = entry

    # --- Global peak resource bounds ---
    scratch_vals = [int(r["scratch_bytes"]) for r in records if "scratch_bytes" in r]
    single_rss_vals = [float(r["peak_rss_mib"]) for r in records if r.get("record_type") == "single_worker"]
    conc_agg_rss = [float(r["aggregate_peak_rss_mib"]) for r in records if r.get("record_type") == "concurrency"]
    conc_sum_rss = [float(r["sum_worker_peak_rss_mib"]) for r in records if r.get("record_type") == "concurrency"]
    store_phys_vals = [int(r["store_physical_bytes"]) for r in records if "store_physical_bytes" in r]

    peaks = {
        "max_scratch_cap_mib": run_config.get("max_scratch_mib"),
        "observed_peak_scratch_mib": _mib(max(scratch_vals)) if scratch_vals else None,
        "observed_peak_store_physical_mib": _mib(max(store_phys_vals)) if store_phys_vals else None,
        "observed_peak_single_worker_rss_mib": round(max(single_rss_vals), 2) if single_rss_vals else None,
        "observed_peak_concurrent_aggregate_rss_mib": round(max(conc_agg_rss), 2) if conc_agg_rss else None,
        "observed_peak_concurrent_sum_worker_rss_mib": round(max(conc_sum_rss), 2) if conc_sum_rss else None,
        "total_benchmark_elapsed_s": run_footer.get("total_elapsed_s"),
    }

    # --- Data-driven operational findings ---
    findings = _derive_operational_findings(
        preflight=preflight,
        single_derived=single_derived,
        def_conc=def_conc,
        probes=probes,
        cache_sample_summary=cache_sample_summary,
        la_deltas=la_deltas,
    )

    return {
        "preflight": preflight,
        "run_config": run_config,
        "fresh_controls": {
            name: {
                "target": c.get("target"),
                "ok": c.get("ok"),
                "elapsed_ms": c.get("elapsed_ms"),
                "executed": c.get("executed"),
                "local_hits": c.get("local_hits"),
                "exec_count_ok": c.get("exec_count_ok"),
                "outputs_count": len(c.get("outputs") or {}),
            }
            for name, c in sorted(controls.items())
        },
        "single_worker": single_worker,
        "single_worker_derived": single_derived,
        "validation_setup": {
            target: _stats([r["elapsed_ms"] for r in records
                            if r.get("record_type") == "validation_setup" and r["target"] == target])
            for target in sorted({r["target"] for r in records if r.get("record_type") == "validation_setup"})
        },
        "local_assurance_validated": la_deltas,
        "cache_sample_percent": cache_sample_summary,
        "concurrency": concurrency,
        "concurrency_scaling": conc_scaling,
        "operational_probes": probes,
        "resource_peaks": peaks,
        "hard_operational_findings": findings,
    }


def _derive_operational_findings(
    *,
    preflight: dict[str, Any],
    single_derived: dict[str, Any],
    def_conc: dict[str, Any],
    probes: dict[str, Any],
    cache_sample_summary: dict[str, Any],
    la_deltas: dict[str, Any],
) -> list[dict[str, str]]:
    findings: list[dict[str, str]] = []

    # 0. Any concurrency worker failures observed (hard operational defect!)
    failed_conc_notes: list[str] = []
    for scenario in CONCURRENCY_SCENARIO_ORDER:
        for w_str, row in sorted((def_conc.get(scenario) or {}).items(), key=lambda kv: int(kv[0])):
            if int(row.get("failed_workers_total", 0)) > 0:
                failed_conc_notes.append(
                    f"`{scenario}` at {w_str}w had {row['failed_workers_total']} failed worker(s) "
                    f"across {row['rounds']} rounds"
                )
    if failed_conc_notes:
        findings.append(
            {
                "severity": "HIGH",
                "title": "Transient worker failure(s) observed under shared-CAS concurrency",
                "evidence": "; ".join(failed_conc_notes) + ". Inspect `per_worker` diagnostics in `assurance.jsonl`.",
                "recommendation": (
                    "Investigate concurrent publication/staging races and bound per-host concurrency "
                    "with `--machine-jobs` before enabling concurrent `--recheck-cache`."
                ),
            }
        )

    # 1. --recheck-cache overhead & concurrency stampede
    recheck_mult = single_derived.get("recheck_vs_warm_multiplier")
    conc_recheck_6 = (def_conc.get("concurrent_recheck_cache") or {}).get("6")
    conc_cold_6 = (def_conc.get("concurrent_cold_identical") or {}).get("6")
    if recheck_mult is not None:
        detail = (
            f"Single-worker `--recheck-cache` costs {recheck_mult:.2f}x warm no-op latency "
            f"(+{single_derived.get('recheck_vs_warm_delta_ms', 0):.1f} ms) because it cold-rebuilds every "
            "cacheable product."
        )
        if conc_recheck_6 and conc_cold_6:
            c6_amp = conc_cold_6.get("execution_amplification_median")
            r6_amp = conc_recheck_6.get("execution_amplification_median")
            r6_mk = (conc_recheck_6.get("makespan_ms") or {}).get("median")
            c6_mk = (conc_cold_6.get("makespan_ms") or {}).get("median")
            detail += (
                f" Worse, at 6 concurrent workspaces on a shared CAS, normal cold builds coalesce via "
                f"`ProducerClaim` to {c6_amp:.2f}x work ({c6_mk:.1f} ms makespan), whereas `--recheck-cache` "
                f"bypasses `lookup_or_claim` and amplifies execution to {r6_amp:.2f}x ({r6_mk:.1f} ms makespan)."
            )
        findings.append(
            {
                "severity": "HIGH",
                "title": "`--recheck-cache` bypasses cross-workspace coalescing and causes W× stampede under concurrency",
                "evidence": detail,
                "recommendation": (
                    "Never enable blanket `--recheck-cache` across concurrent developer or agent worktrees. "
                    "Use probabilistic `--cache-sample-percent` (e.g., 5–10% on warm loops) or run full "
                    "`--recheck-cache` on a single serialized canary worker per store."
                ),
            }
        )

    # 2. Silent CAS bit-rot under Verify::Stats
    tamper = probes.get("cas_tamper_detection") or {}
    t_def = tamper.get("default") or {}
    t_val = tamper.get("local_assurance_validated") or {}
    if t_def.get("served_corrupted_hit"):
        val_note = (
            "The validated run rejected the altered blob or restored its original digest."
            if t_val.get("detected_or_repaired")
            else (
                "Candidate `--local-assurance validated` is NOT supported on this binary, leaving no "
                "built-in use-time SHA-256 read verification path."
                if t_val.get("status") == "unsupported"
                else "Candidate `--local-assurance validated` did not reject/repair the 1-byte bit-flip!"
            )
        )
        findings.append(
            {
                "severity": "HIGH",
                "title": "Default `Verify::Stats` silently serves 1-byte size-preserving CAS corruption as a cache hit",
                "evidence": (
                    f"Flipping 1 byte inside cached `bundle.bin` (`{t_def.get('old_sha_prefix')}` -> "
                    f"`{t_def.get('corrupted_sha_prefix')}`) while preserving `st_size` produced a "
                    f"green cache hit (`executed={t_def.get('executed')}, local_hits={t_def.get('local_hits')}`) "
                    f"with corrupted bytes intact on disk. {val_note}"
                ),
                "recommendation": (
                    "Use `--local-assurance validated` with prior replay evidence and use-time hashing for release, promotion, "
                    "and shared-CI runners where local disk or NFS corruption must fail closed; keep fast "
                    "`Verify::Stats` for interactive dev loops paired with periodic sampled rechecks."
                ),
            }
        )

    # 3. Single-flight coalescing effectiveness on cold shared-CAS stampedes
    if conc_cold_6:
        amp6 = conc_cold_6.get("execution_amplification_median")
        findings.append(
            {
                "severity": "INFO" if (amp6 is not None and amp6 <= 1.5) else "MEDIUM",
                "title": f"Shared-CAS cold stampede coalescing at 6 workers achieves {amp6:.2f}x execution amplification",
                "evidence": (
                    f"6 simultaneous independent workspaces on an empty shared CAS executed a median of "
                    f"{conc_cold_6.get('total_executed_median')} actions total (vs 84 naive uncoalesced), "
                    f"completing in {(conc_cold_6.get('makespan_ms') or {}).get('median'):.1f} ms with "
                    f"{conc_cold_6.get('all_outputs_verified_rounds')}/{conc_cold_6.get('rounds')} rounds "
                    "matching fresh cold controls across all 6 workers."
                ),
                "recommendation": (
                    "Share one `--store-dir` across concurrent agent/developer worktrees and set "
                    "`--machine-jobs` to bound peak compiler concurrency and RSS during disjoint edits."
                ),
            }
        )

    # 4. Early cutoff on nondeterministic uncached upstream
    cutoff_sav = single_derived.get("nondet_cutoff_savings_pct")
    if cutoff_sav is not None:
        findings.append(
            {
                "severity": "INFO",
                "title": f"Content-based early cutoff eliminates {cutoff_sav:.1f}% latency behind uncached nondeterministic upstreams",
                "evidence": (
                    "Marking volatile upstream generators `deterministic = False` while emitting canonical "
                    "outputs re-executed only the 1 uncached upstream and served all 6 downstream C/link "
                    f"targets from cache (saving {single_derived.get('nondet_cutoff_savings_ms', 0):.1f} ms), "
                    "while still rebuilding all 7 actions when the logical spec changed."
                ),
                "recommendation": (
                    "Quarantine unavoidable host/clock/API inputs into tiny `deterministic = False` upstream "
                    "normalizer actions that emit canonical sorted outputs, keeping heavy downstream compile "
                    "graphs `deterministic = True` and cacheable."
                ),
            }
        )

    # 5. Claim-file accumulation & exclusive GC hygiene
    gc_probe = probes.get("claims_gc_hygiene") or {}
    before_gc = gc_probe.get("before_gc") or {}
    after_gc = gc_probe.get("after_gc_default") or {}
    after_2m = gc_probe.get("after_gc_max_2m") or {}
    if before_gc:
        findings.append(
            {
                "severity": "MEDIUM",
                "title": "Unbounded `store/claims/` inode accumulation unless exclusive `anneal cache gc` runs periodically",
                "evidence": (
                    f"After 6 builds (base + 5 leaf edits), `store/claims/` retained "
                    f"{before_gc.get('claims_files')} zero-byte lock files (`store` logical "
                    f"{_mib(before_gc.get('store_logical_bytes')):.2f} MiB / physical "
                    f"{_mib(before_gc.get('store_physical_bytes')):.2f} MiB). "
                    f"Running `anneal cache gc` swept claims to {after_gc.get('claims_files')} files "
                    f"in {after_gc.get('elapsed_ms', 0):.1f} ms; `--max-bytes 2M` trimmed store to "
                    f"{_mib(after_2m.get('store_logical_bytes')):.2f} MiB logical "
                    f"({after_2m.get('actions_count')} actions, {after_2m.get('blobs_count')} blobs)."
                ),
                "recommendation": (
                    "Schedule periodic `anneal cache gc --max-bytes <budget>` during quiet windows "
                    "(or configure `--auto-gc-max-bytes`) on long-lived shared stores so `claims/` inodes "
                    "and superseded edit blobs do not accumulate indefinitely."
                ),
            }
        )

    # 6. Candidate feature availability visibility
    unsupported_modes = []
    if cache_sample_summary.get("status") != "supported":
        unsupported_modes.append("`--cache-sample-percent`")
    if la_deltas.get("status") != "supported":
        unsupported_modes.append("`--local-assurance validated`")
    if unsupported_modes:
        findings.append(
            {
                "severity": "INFO",
                "title": "Candidate assurance flags explicitly reported as unsupported on frozen baseline binary",
                "evidence": (
                    f"Preflight probed {', '.join(unsupported_modes)} against the measured binary and "
                    "confirmed non-zero rejection; no candidate mode was silently skipped or faked."
                ),
                "recommendation": (
                    "Re-run this exact harness against candidate builds with `--require-candidate-flags` "
                    "to enforce capability presence and capture paired baseline-vs-candidate deltas."
                ),
            }
        )

    return findings


def render_markdown_report(
    summary: dict[str, Any],
    raw_name: str = "assurance.jsonl",
    summary_name: str = "assurance-summary.json",
) -> str:
    pf = summary.get("preflight") or {}
    host = pf.get("host") or {}
    binary = pf.get("binary") or {}
    tools = pf.get("native_tools") or {}
    caps = pf.get("capabilities") or {}
    cfg = summary.get("run_config") or {}
    peaks = summary.get("resource_peaks") or {}
    def_sw = (summary.get("single_worker") or {}).get("default") or {}
    sw_derived = summary.get("single_worker_derived") or {}
    def_conc = (summary.get("concurrency") or {}).get("default") or {}
    conc_scaling = summary.get("concurrency_scaling") or {}
    probes = summary.get("operational_probes") or {}
    csp = summary.get("cache_sample_percent") or {}
    la = summary.get("local_assurance_validated") or {}

    lines: list[str] = []
    lines.append("# Performance & Production Assurance Benchmarks")
    lines.append("")
    lines.append(
        f"> **Status:** Reproducible local end-to-end assurance and shared-CAS concurrency measurements on "
        f"`{host.get('platform', 'unknown')}` using `{binary.get('path', 'unknown')}` "
        f"(`{binary.get('version', 'unknown')}`). "
        f"[Sanitized records]({raw_name}) and "
        f"[summary]({summary_name})."
    )
    lines.append("")
    lines.append(
        "Harness: [scripts/bench-assurance/run.py](../../scripts/bench-assurance/run.py) "
        "(offline unit tests: [scripts/bench-assurance/test_bench_assurance.py](../../scripts/bench-assurance/test_bench_assurance.py))."
    )
    lines.append("")

    if summary.get("validation_setup"):
        lines.append("This run exercised the integrated CLI. The [earlier baseline](assurance.md) "
                     "predates admission controls. Each table compares modes in this run. "
                     "Host load and the small sample count limit latency comparisons.")
        lines.append("")
    elif raw_name == "assurance.jsonl":
        lines.append("This frozen build predates admission controls. See the "
                     "[integrated measurements](assurance-candidate.md) for validation and sampling.")
        lines.append("")

    # --- Environment & binary provenance ---
    lines.append("## Environment and measured binary")
    lines.append("")
    lines.append("| Component | Observed value |")
    lines.append("| --- | --- |")
    lines.append(
        f"| Host | `{host.get('platform')}` (`{host.get('machine')}`, {host.get('cpu_count')} CPUs) |"
    )
    loadavg = host.get("loadavg")
    if loadavg:
        lines.append(f"| Host load average (preflight) | `{' / '.join(str(x) for x in loadavg)}` |")
    lines.append(f"| Anneal binary | `{binary.get('path')}` (`{binary.get('version')}`) |")
    lines.append(f"| Anneal binary SHA-256 | `{binary.get('sha256')}` |")
    if binary.get("rustc_wrapper_sha256"):
        lines.append(f"| `anneal-rustc-wrapper` SHA-256 | `{binary.get('rustc_wrapper_sha256')}` |")
    if binary.get("toolchain_manifest_env"):
        msha = (binary.get("toolchain_manifest_sha256") or "")[:16]
        lines.append(f"| Nix toolchain manifest | `{binary.get('toolchain_manifest_env')}` (SHA-256 `{msha}…`) |")
    tool_str = "; ".join(
        f"{k}: `{v.get('version')}`" for k, v in sorted(tools.items()) if v.get("available")
    )
    lines.append(f"| Toolchain binaries | {tool_str or 'n/a'} |")
    lines.append(
        f"| Workload bounds | workers `{cfg.get('workers')}`, payload `{cfg.get('payload_kib')} KiB`, "
        f"scratch cap `{peaks.get('max_scratch_cap_mib')} MiB`, "
        f"largest scratch sample between builds `{peaks.get('observed_peak_scratch_mib')} MiB`, "
        f"total wall `{peaks.get('total_benchmark_elapsed_s')} s` |"
    )
    lines.append("")

    # --- Preflight capability matrix ---
    lines.append("## Preflight capability matrix (no silent skipping)")
    lines.append("")
    lines.append(
        "Every assurance flag is empirically probed against `--help` and a real workspace build before "
        "benchmarking. Unsupported flags are explicitly recorded with exit code and diagnostic output "
        "(and fail non-zero when `--require-candidate-flags` is set)."
    )
    lines.append("")
    lines.append("| Capability | Status | `--help` | Probe rc | Preflight finding |")
    lines.append("| --- | --- | --- | ---: | --- |")
    for cap_name in ("baseline", "recheck_cache", "cache_sample_percent", "local_assurance_validated"):
        c = caps.get(cap_name) or {}
        st = "**SUPPORTED**" if c.get("status") == "supported" else "**UNSUPPORTED**"
        hlp = "yes" if c.get("help_advertised") else "no"
        rc = c.get("probe_rc")
        rc_s = str(rc) if rc is not None else "n/a"
        reason = str(c.get("reason", "")).replace("|", "\\|")
        lines.append(f"| `{cap_name}` | {st} | {hlp} | {rc_s} | {reason} |")
    lines.append("")

    # --- Fresh controls verification ---
    lines.append("## Fresh cold control verification baseline")
    lines.append("")
    lines.append(
        "Every build variant is independently built cold in an isolated workspace and isolated store to "
        "establish ground-truth output SHA-256 digests and execution counts."
    )
    lines.append("")
    lines.append("| Control variant | Target | Cold wall | Executed / Hits | Count check | Outputs captured |")
    lines.append("| --- | --- | ---: | ---: | --- | ---: |")
    for cname, c in sorted((summary.get("fresh_controls") or {}).items()):
        chk = "pass" if (c.get("ok") and c.get("exec_count_ok")) else "**FAIL**"
        lines.append(
            f"| `{cname}` | `{c.get('target')}` | {c.get('elapsed_ms', 0):.1f} ms | "
            f"{c.get('executed')} / {c.get('local_hits')} | {chk} | {c.get('outputs_count')} |"
        )
    lines.append("")

    # --- Single-worker lifecycle & --recheck-cache & early cutoff ---
    lines.append("## Single-worker lifecycle, early cutoff, and `--recheck-cache` overhead")
    lines.append("")
    lines.append(
        "Offline 14-action C+Python build DAG (`//:bundle`) and 7-action early-cutoff DAG "
        "(`//:cutoff_bundle`: 1 `deterministic = False` upstream emitting volatile runtime stderr telemetry "
        "+ canonical outputs feeding 6 `deterministic = True` downstream C/link actions)."
    )
    lines.append("")
    lines.append(
        "| Phase | Rounds (Pass) | Median wall (min–max) | Executed / Hits (Expected) | "
        "Control match | Peak RSS | Store phys | Claims | Quarantined |"
    )
    lines.append("| --- | ---: | ---: | ---: | --- | ---: | ---: | ---: | ---: |")
    for phase in SINGLE_PHASE_ORDER:
        row = def_sw.get(phase)
        if not row:
            continue
        r_cnt = row["rounds"]
        p_cnt = row["passed"]
        exec_str = (
            f"{row['executed_median']:.0f} / {row['local_hits_median']:.0f} "
            f"({row['expected_executed']}/{row['expected_local_hits']})"
        )
        ctrl_ok = (
            f"{row['outputs_verified']}/{r_cnt} digest, {row['exec_count_verified']}/{r_cnt} count"
        )
        rss_med = (row.get("peak_rss_mib") or {}).get("median", 0.0)
        lines.append(
            f"| `{phase}` | {p_cnt}/{r_cnt} | {_fmt_ms(row.get('elapsed_ms'))} | {exec_str} | "
            f"{ctrl_ok} | {rss_med:.1f} MiB | {row['store_physical_mib']:.2f} MiB | "
            f"{row['store_claims_files_median']} | {row['max_quarantined']} |"
        )
    lines.append("")
    lines.append("### Single-worker derived ratios")
    lines.append("")
    if sw_derived.get("warm_vs_cold_speedup") is not None:
        lines.append(
            f"- **Warm no-op vs cold speedup:** `{sw_derived['warm_vs_cold_speedup']:.2f}x`"
        )
    if sw_derived.get("recheck_vs_warm_multiplier") is not None:
        lines.append(
            f"- **`--recheck-cache` overhead vs `warm_noop`:** "
            f"`+{sw_derived['recheck_vs_warm_delta_ms']:.1f} ms` (`{sw_derived['recheck_vs_warm_multiplier']:.2f}x` warm latency)"
        )
    if sw_derived.get("recheck_vs_cold_delta_ms") is not None:
        lines.append(
            f"- **`--recheck-cache` vs `cold`:** "
            f"`{sw_derived['recheck_vs_cold_delta_ms']:+.1f} ms` (`{sw_derived['recheck_vs_cold_pct']:+.1f}%`)"
        )
    if sw_derived.get("leaf_edit_vs_cold_pct") is not None:
        lines.append(
            f"- **Localized leaf edit (`4/14` actions rebuilt) vs `cold`:** "
            f"`{sw_derived['leaf_edit_vs_cold_pct']:.1f}%` of cold wall time"
        )
    if sw_derived.get("nondet_cutoff_savings_pct") is not None:
        lines.append(
            f"- **Nondeterministic upstream early-cutoff savings (`nondet_cutoff_stable` vs `nondet_cutoff_cold`):** "
            f"`-{sw_derived['nondet_cutoff_savings_ms']:.1f} ms` (`-{sw_derived['nondet_cutoff_savings_pct']:.1f}%`; "
            f"changed-spec negative control is `{sw_derived['nondet_cutoff_changed_vs_stable_ratio']:.2f}x` stable)"
        )
    lines.append("")

    # --- Candidate modes: --cache-sample-percent and --local-assurance validated ---
    lines.append("## Candidate assurance modes (`--cache-sample-percent` & `--local-assurance validated`)")
    lines.append("")
    lines.append("### `--cache-sample-percent`")
    lines.append("")
    if csp.get("status") == "supported" and csp.get("percents"):
        lines.append(
            "| Sample % | Rounds (Pass) | Median wall (min–max) | Delta vs `warm_noop` | "
            "Executed / Hits | Observed rate | Control match | Quarantined |"
        )
        lines.append("| ---: | ---: | ---: | ---: | ---: | ---: | --- | ---: |")
        for pct_k, row in sorted(csp["percents"].items(), key=lambda kv: int(kv[0])):
            d_ms = row.get("overhead_vs_warm_ms")
            d_pct = row.get("overhead_vs_warm_pct")
            delta_s = f"{d_ms:+.1f} ms ({d_pct:+.1f}%)" if d_ms is not None and d_pct is not None else "n/a"
            lines.append(
                f"| `{pct_k}%` | {row['passed']}/{row['rounds']} | {_fmt_ms(row.get('elapsed_ms'))} | "
                f"{delta_s} | {row['total_executed']} / {row['total_local_hits']} | "
                f"{row['observed_sample_rate_pct']:.1f}% | {row['outputs_verified']}/{row['rounds']} | "
                f"{row['max_quarantined']} |"
            )
    else:
        lines.append(
            f"- **Status:** `UNSUPPORTED` on measured binary (probe rc=`{csp.get('probe_rc')}`). "
            f"Reason: {csp.get('reason')}"
        )
        lines.append(
            "- **Candidate gate:** Re-run with `--require-cache-sample-percent` against a candidate binary "
            "to benchmark `10,25,100`% sweeps without silent skipping."
        )
    lines.append("")

    lines.append("### `--local-assurance validated`")
    lines.append("")
    if summary.get("validation_setup"):
        lines.append("Before timing strict builds, the harness runs two independent cold builds via "
                     "`anneal reproducibility check` in each new store. Validation records evidence "
                     "without seeding the cache. Edits receive no new evidence. Setup costs are separate.")
        lines.append("")
        for target, timing in summary["validation_setup"].items():
            lines.append(f"- `{target}` validation took {_fmt_ms(timing)} across {timing['count']} checks.")
        lines.append("")
    if la.get("status") == "supported" and la.get("phases"):
        lines.append("| Phase | Default median | Validated median | Delta | Delta % |")
        lines.append("| --- | ---: | ---: | ---: | ---: |")
        for phase in SINGLE_PHASE_ORDER:
            d = (la.get("phases") or {}).get(phase)
            if not d:
                continue
            lines.append(
                f"| `{phase}` | {d['default_ms']:.1f} ms | {d['validated_ms']:.1f} ms | "
                f"{d['delta_ms']:+.1f} ms | {d['delta_pct']:+.1f}% |"
            )
    else:
        lines.append(
            f"- **Status:** `UNSUPPORTED` on measured binary. Reason: {la.get('reason')}"
        )
        lines.append(
            "- **Candidate gate:** Re-run with `--require-local-assurance-validated` against a candidate "
            "binary to measure admission and hashing overhead and tamper detection."
        )
    lines.append("")

    # --- Shared-CAS concurrency over independent workspaces (1/3/6 workers) ---
    lines.append("## Shared-CAS concurrency over independent workspaces (1 / 3 / 6 workers)")
    lines.append("")
    lines.append(
        "Independent git workspaces (`ws_0..ws_{W-1}`), each with its own `.anneal/local/`, sharing one "
        "`--store-dir` CAS and launched simultaneously behind a synchronized barrier."
    )
    lines.append("")
    lines.append(
        "| Scenario | Workers | Rounds (All OK) | Makespan median (min–max) | Worker median / max | "
        "Throughput | Total exec / hits | Exec amp | Sum `wait4` / Live RSS | Store phys | Claims | Control match |"
    )
    lines.append("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |")
    for scenario in CONCURRENCY_SCENARIO_ORDER:
        by_w = def_conc.get(scenario) or {}
        for w_str, row in sorted(by_w.items(), key=lambda kv: int(kv[0])):
            w_med = (row.get("worker_median_ms") or {}).get("median", 0.0)
            w_max = (row.get("worker_max_ms") or {}).get("median", 0.0)
            ctrl_s = (
                f"{row['all_outputs_verified_rounds']}/{row['rounds']} digest, "
                f"{row['exec_count_verified_rounds']}/{row['rounds']} count"
            )
            live_rss = row["aggregate_peak_rss_mib"]
            live_s = f"{live_rss:.1f}" if live_rss > 0 else "n/a (<15ms)"
            lines.append(
                f"| `{scenario}` | {w_str} | {row['all_ok_rounds']}/{row['rounds']} | "
                f"{_fmt_ms(row.get('makespan_ms'))} | {w_med:.1f} / {w_max:.1f} ms | "
                f"{row['throughput_builds_per_sec']:.2f} b/s | "
                f"{row['total_executed_median']:.0f} / {row['total_local_hits_median']:.0f} | "
                f"**{row['execution_amplification_median']:.2f}x** | "
                f"{row['sum_worker_peak_rss_mib']:.1f} / {live_s} MiB | {row['store_physical_mib']:.2f} MiB | "
                f"{row['store_claims_files_median']} | {ctrl_s} |"
            )
    lines.append("")

    if conc_scaling:
        lines.append("### Concurrency scaling ratios relative to 1 worker")
        lines.append("")
        lines.append("| Scenario | 3w makespan vs 1w | 6w makespan vs 1w | 6w worker-lat vs 1w | 6w exec amp |")
        lines.append("| --- | ---: | ---: | ---: | ---: |")
        for scenario in CONCURRENCY_SCENARIO_ORDER:
            sc = conc_scaling.get(scenario) or {}
            s3 = sc.get("3") or {}
            s6 = sc.get("6") or {}
            m3 = f"{s3['makespan_vs_w1']:.2f}x" if s3.get("makespan_vs_w1") is not None else "n/a"
            m6 = f"{s6['makespan_vs_w1']:.2f}x" if s6.get("makespan_vs_w1") is not None else "n/a"
            l6 = f"{s6['worker_latency_vs_w1']:.2f}x" if s6.get("worker_latency_vs_w1") is not None else "n/a"
            a6 = f"{s6['execution_amplification']:.2f}x" if s6.get("execution_amplification") is not None else "n/a"
            lines.append(f"| `{scenario}` | {m3} | {m6} | {l6} | {a6} |")
        lines.append("")

    strict = (summary.get("concurrency") or {}).get("local_assurance_validated", {})
    if strict:
        lines.extend([
            "### Concurrent builds after validation", "",
            "| Scenario | Workers | Successful rounds | Makespan median (range) | Executed / hits | Matched controls |",
            "| --- | ---: | ---: | ---: | ---: | ---: |",
        ])
        for scenario, by_workers in strict.items():
            for workers, row in sorted(by_workers.items(), key=lambda kv: int(kv[0])):
                lines.append(
                    f"| `{scenario}` | {workers} | {row['all_ok_rounds']}/{row['rounds']} | "
                    f"{_fmt_ms(row['makespan_ms'])} | {row['total_executed_median']:.0f} / "
                    f"{row['total_local_hits_median']:.0f} | {row['all_outputs_verified_rounds']}/{row['rounds']} |"
                )
        lines.append("")

    # --- Operational assurance probes ---
    lines.append("## Operational assurance & storage hygiene probes")
    lines.append("")

    q_probe = probes.get("flaky_recheck_quarantine") or {}
    if q_probe:
        lines.append("### 1. Misdeclared nondeterministic target & durable quarantine")
        lines.append("")
        lines.append(
            f"- Cold cache seed succeeded: `{q_probe.get('cold_ok')}`; warm pre-recheck hit served: "
            f"`{q_probe.get('warm_hit_before_recheck')}`"
        )
        lines.append(
            f"- `--recheck-cache` detected conflict and failed closed: "
            f"`{q_probe.get('recheck_detected_conflict')}` (rc=`{q_probe.get('recheck_rc')}`)"
        )
        lines.append(
            f"- Durable quarantine entries recorded (`anneal cache quarantine --json`): "
            f"`{q_probe.get('quarantined_count_after_recheck')}`"
        )
        lines.append(
            f"- Subsequent normal build refused cached hit and ran cold: "
            f"`{q_probe.get('post_quarantine_refused_cache_hit')}`"
        )
        lines.append("")

    t_probe = probes.get("cas_tamper_detection") or {}
    if t_probe:
        t_def = t_probe.get("default") or {}
        t_val = t_probe.get("local_assurance_validated") or {}
        lines.append("### 2. Silent 1-byte size-preserving CAS bit-flip integrity")
        lines.append("")
        lines.append("| Mode | Blob tampered | Build rc | Executed / Hits | Detected or repaired | Served corrupted hit |")
        lines.append("| --- | --- | ---: | ---: | --- | --- |")
        lines.append(
            f"| `default` (`Verify::Stats`) | `{t_def.get('old_sha_prefix')}…` → `{t_def.get('corrupted_sha_prefix')}…` | "
            f"{t_def.get('build_rc')} | {t_def.get('executed')} / {t_def.get('local_hits')} | "
            f"`{t_def.get('detected_or_repaired')}` | **`{t_def.get('served_corrupted_hit')}`** |"
        )
        if t_val.get("status") == "unsupported":
            lines.append(
                f"| `--local-assurance validated` | UNSUPPORTED | n/a | n/a | n/a | n/a ({t_val.get('reason')}) |"
            )
        else:
            lines.append(
                f"| `--local-assurance validated` | `{t_val.get('old_sha_prefix')}…` → `{t_val.get('corrupted_sha_prefix')}…` | "
                f"{t_val.get('build_rc')} | {t_val.get('executed')} / {t_val.get('local_hits')} | "
                f"**`{t_val.get('detected_or_repaired')}`** | `{t_val.get('served_corrupted_hit')}` |"
            )
        lines.append("")

    gc_probe = probes.get("claims_gc_hygiene") or {}
    if gc_probe:
        b = gc_probe.get("before_gc") or {}
        d = gc_probe.get("after_gc_default") or {}
        m = gc_probe.get("after_gc_max_2m") or {}
        lines.append("### 3. `store/claims/` accumulation & `anneal cache gc` reclamation")
        lines.append("")
        lines.append("| Snapshot | `claims/` files | Actions | Blobs | Store logical | Store physical | GC wall |")
        lines.append("| --- | ---: | ---: | ---: | ---: | ---: | ---: |")
        lines.append(
            f"| Before GC (base + 5 leaf edits) | {b.get('claims_files')} | {b.get('actions_count')} | "
            f"{b.get('blobs_count')} | {_mib(b.get('store_logical_bytes')):.2f} MiB | "
            f"{_mib(b.get('store_physical_bytes')):.2f} MiB | n/a |"
        )
        lines.append(
            f"| After `anneal cache gc` | {d.get('claims_files')} | {d.get('actions_count')} | "
            f"{d.get('blobs_count')} | {_mib(d.get('store_logical_bytes')):.2f} MiB | "
            f"{_mib(d.get('store_physical_bytes')):.2f} MiB | {d.get('elapsed_ms', 0):.1f} ms |"
        )
        lines.append(
            f"| After `anneal cache gc --max-bytes 2M` | {m.get('claims_files')} | {m.get('actions_count')} | "
            f"{m.get('blobs_count')} | {_mib(m.get('store_logical_bytes')):.2f} MiB | "
            f"{_mib(m.get('store_physical_bytes')):.2f} MiB | {m.get('elapsed_ms', 0):.1f} ms |"
        )
        lines.append("")

    # --- Hard operational issues and measured recommendations ---
    lines.append("## Hard operational issues & measured recommendations")
    lines.append("")
    for idx, f in enumerate(summary.get("hard_operational_findings") or [], start=1):
        lines.append(f"### {idx}. [{f['severity']}] {f['title']}")
        lines.append("")
        lines.append(f"- **Measured evidence:** {f['evidence']}")
        lines.append(f"- **Operational recommendation:** {f['recommendation']}")
        lines.append("")

    # --- Resource bounds & hygiene ---
    lines.append("## Disk & memory pressure summary")
    lines.append("")
    lines.append("| Metric | Observed value |")
    lines.append("| --- | --- |")
    lines.append(f"| Hard scratch cap | `{peaks.get('max_scratch_cap_mib')} MiB` (<= 2048 MiB) |")
    lines.append(f"| Observed peak scratch usage | `{peaks.get('observed_peak_scratch_mib')} MiB` |")
    lines.append(f"| Peak shared-CAS physical usage | `{peaks.get('observed_peak_store_physical_mib')} MiB` |")
    lines.append(f"| Peak single-worker RSS (`wait4`) | `{peaks.get('observed_peak_single_worker_rss_mib')} MiB` |")
    lines.append(f"| Peak sampled concurrent aggregate RSS (up to 6w) | `{peaks.get('observed_peak_concurrent_aggregate_rss_mib')} MiB` |")
    lines.append(f"| Peak sum of per-worker `wait4` max RSS (6w) | `{peaks.get('observed_peak_concurrent_sum_worker_rss_mib')} MiB` |")
    lines.append(f"| Total end-to-end runtime | `{peaks.get('total_benchmark_elapsed_s')} s` |")
    lines.append("")

    # --- Reproduce commands ---
    lines.append("## Reproduce")
    lines.append("")
    lines.append("Run from the Anneal repository root inside `nix develop`:")
    lines.append("")
    lines.append("```sh")
    lines.append("# Offline unit & schema tests (no network, no Rust builds)")
    lines.append("nix develop --command python3 -B -m unittest discover -s scripts/bench-assurance -p 'test_*.py'")
    lines.append("")
    lines.append("# Preflight capability probe on frozen baseline binary")
    lines.append("nix develop --command python3 -B scripts/bench-assurance/run.py --anneal target/determinism/anneal --preflight-only")
    lines.append("")
    lines.append("# Full end-to-end measurement suite on frozen baseline binary")
    lines.append(
        "nix develop --command python3 -B scripts/bench-assurance/run.py "
        "--anneal target/determinism/anneal --workers 1,3,6 --single-rounds 4 --concurrency-rounds 3 "
        "--jsonl docs/benchmarks/assurance.jsonl --summary-json docs/benchmarks/assurance-summary.json "
        "--report-md docs/benchmarks/assurance.md"
    )
    lines.append("")
    lines.append("nix develop --command cargo build --locked -p anneal-cli -p anneal-rustc-wrapper")
    lines.append("# Strict candidate verification (fails non-zero if --cache-sample-percent or --local-assurance validated is absent)")
    lines.append(
        "nix develop --command python3 -B scripts/bench-assurance/run.py "
        "--anneal target/debug/anneal --require-candidate-flags --workers 1,3,6 --single-rounds 4 "
        "--concurrency-rounds 3 --sample-percents 10,25,100 --sample-rounds 5 "
        "--jsonl docs/benchmarks/assurance-candidate.jsonl "
        "--summary-json docs/benchmarks/assurance-candidate-summary.json "
        "--report-md docs/benchmarks/assurance-candidate.md"
    )
    lines.append("```")
    lines.append("")
    return "\n".join(lines)
