#!/usr/bin/env python3
"""End-to-end benchmark runner for Anneal performance & production assurance.

Executes four bounded, reproducible, 100%-offline benchmark suites:
1. Single-worker lifecycle & early-cutoff suite (`cold`, `warm_noop`,
   `recheck_cache`, `edit_leaf`, `edit_shared`, `nondet_cutoff_cold`,
   `nondet_cutoff_stable`, `nondet_cutoff_changed`), each verified against fresh
   isolated cold controls for both output digests and execution counts.
2. Candidate assurance modes (`--cache-sample-percent`, `--local-assurance validated`):
   measured when supported by the binary, explicitly recorded as `unsupported`
   when absent (never silently skipped).
3. Shared-CAS concurrency over independent workspaces at `W = 1, 3, 6` workers
   (`concurrent_cold_identical`, `concurrent_warm_noop`,
   `concurrent_disjoint_edits`, `concurrent_nondet_cutoff`,
   `concurrent_recheck_cache`, plus candidate modes when supported), capturing
   execution amplification / single-flight coalescing, makespan, per-worker
   latency, aggregate concurrent RSS, CAS logical/physical disk growth, and
   fresh-control output verification for every worker.
4. Isolated operational assurance probes: durable quarantine detection on a
   misdeclared nondeterministic target, silent 1-byte CAS bit-flip integrity
   probe, and `claims/` accumulation + `anneal cache gc` reclamation.
"""

from __future__ import annotations

import shutil
import sys
from pathlib import Path
from typing import Any

from preflight import clean_anneal_env, host_loadavg, sanitize_obj, sha256_file
from workloads import (
    CUTOFF_EXPECTED_STABLE_EXECUTED,
    CUTOFF_EXPECTED_STABLE_HITS,
    CUTOFF_EXPECTED_TOTAL_ACTIONS,
    CUTOFF_TARGET,
    MAIN_EXPECTED_ACTIONS,
    MAIN_LEAF_CACHE_HITS,
    MAIN_LEAF_REBUILD_ACTIONS,
    MAIN_TARGET,
    apply_cutoff_spec_edit,
    apply_leaf_edit,
    apply_shared_edit,
    check_scratch_budget,
    extract_cas_digests_from_store,
    flip_one_byte_preserving_size,
    measure_dir_disk,
    measure_store_breakdown,
    query_target_outputs,
    reset_leaf_edit,
    run_process_measured,
    stage_assurance_workspace,
    stage_flaky_quarantine_workspace,
    verify_outputs_match,
)

_SCRIPTS_DIR = str(Path(__file__).resolve().parent.parent)
if _SCRIPTS_DIR not in sys.path:
    # Appended so harness-local modules (preflight, report, ...) keep precedence.
    sys.path.append(_SCRIPTS_DIR)

from bench_common import process as _process  # noqa: E402

MAX_ALLOWED_WORKERS = 6


def _run_anneal_build(
    *,
    anneal_bin: Path,
    ws: Path,
    store_dir: Path,
    tmpdir: Path,
    target: str,
    extra_global_flags: list[str] | None = None,
    pid_sink: list[int] | None = None,
    timeout_s: int = 180,
) -> dict[str, Any]:
    return _process.run_anneal_build(
        anneal_bin=anneal_bin,
        ws=ws,
        store_dir=store_dir,
        env=clean_anneal_env(tmpdir=tmpdir),
        target=target,
        extra_global_flags=extra_global_flags,
        pid_sink=pid_sink,
        timeout_s=timeout_s,
        action_cache_map=True,
    )


def _validate(anneal_bin: Path, ws: Path, store_dir: Path, tmpdir: Path, target: str) -> dict[str, Any]:
    """Obtain evidence separately. A cold build alone cannot authorize strict hits."""
    proc, report = _process.run_reproducibility_check(
        anneal_bin=anneal_bin, ws=ws, store_dir=store_dir,
        env=clean_anneal_env(tmpdir=tmpdir), target=target, timeout_s=180,
    )
    expected = MAIN_EXPECTED_ACTIONS if target == MAIN_TARGET else CUTOFF_EXPECTED_STABLE_HITS
    if (proc["returncode"] or report.get("status") != "matched"
            or report.get("summary", {}).get("attested") != expected):
        raise RuntimeError(f"Failed to validate {target}: {report.get('error') or report.get('summary') or proc['stderr'][:300]}")
    return {
        "record_type": "validation_setup", "target": target, "elapsed_ms": proc["elapsed_ms"],
        "replicates": report["replicates_completed"], "attested": expected,
    }


def build_fresh_controls(
    *,
    anneal_bin: Path,
    scratch_root: Path,
    max_scratch_bytes: int,
    payload_kib: int,
    workers_max: int,
) -> dict[str, dict[str, Any]]:
    """Build completely isolated fresh cold controls for every workload variant."""
    controls: dict[str, dict[str, Any]] = {}
    ctrl_root = scratch_root / "controls"
    ctrl_root.mkdir(parents=True, exist_ok=True)
    tmpdir = ctrl_root / "tmp"
    tmpdir.mkdir(parents=True, exist_ok=True)

    def _run_one(
        name: str,
        target: str,
        expected_executed: int,
        mutator: Any = None,
    ) -> dict[str, Any]:
        sub = ctrl_root / name
        ws = sub / "ws"
        store_dir = sub / "store"
        stage_assurance_workspace(ws, payload_kib=payload_kib)
        if mutator is not None:
            mutator(ws)
        res = _run_anneal_build(
            anneal_bin=anneal_bin,
            ws=ws,
            store_dir=store_dir,
            tmpdir=tmpdir,
            target=target,
        )
        outputs = query_target_outputs(
            anneal_bin=anneal_bin,
            ws=ws,
            store_dir=store_dir,
            tmpdir=tmpdir,
            target=target,
        )
        check_scratch_budget(scratch_root, max_scratch_bytes)
        shutil.rmtree(sub, ignore_errors=True)
        return {
            "name": name,
            "target": target,
            "ok": res["ok"],
            "elapsed_ms": res["elapsed_ms"],
            "executed": res["executed"],
            "local_hits": res["local_hits"],
            "expected_executed": expected_executed,
            "exec_count_ok": res["executed"] == expected_executed and res["local_hits"] == 0,
            "outputs": outputs,
        }

    controls["base"] = _run_one("base", MAIN_TARGET, MAIN_EXPECTED_ACTIONS)
    controls["leaf_mod0_r1"] = _run_one(
        "leaf_mod0_r1",
        MAIN_TARGET,
        MAIN_EXPECTED_ACTIONS,
        lambda ws: apply_leaf_edit(ws, mod_idx=0, revision=1),
    )
    controls["shared_r1"] = _run_one(
        "shared_r1",
        MAIN_TARGET,
        MAIN_EXPECTED_ACTIONS,
        lambda ws: apply_shared_edit(ws, revision=1, payload_kib=payload_kib),
    )
    controls["cutoff_base"] = _run_one(
        "cutoff_base", CUTOFF_TARGET, CUTOFF_EXPECTED_TOTAL_ACTIONS
    )
    controls["cutoff_changed_r1"] = _run_one(
        "cutoff_changed_r1",
        CUTOFF_TARGET,
        CUTOFF_EXPECTED_TOTAL_ACTIONS,
        lambda ws: apply_cutoff_spec_edit(ws, revision=1, payload_kib=payload_kib),
    )
    # Disjoint per-worker leaf controls for concurrent_disjoint_edits (revision 1..3)
    for mod_idx in range(min(workers_max, MAX_ALLOWED_WORKERS)):
        controls[f"disjoint_mod{mod_idx}"] = _run_one(
            f"disjoint_mod{mod_idx}",
            MAIN_TARGET,
            MAIN_EXPECTED_ACTIONS,
            lambda ws, m=mod_idx: apply_leaf_edit(ws, mod_idx=m, revision=10 + m),
        )

    shutil.rmtree(ctrl_root, ignore_errors=True)
    return controls


def run_single_worker_suite(
    *,
    anneal_bin: Path,
    repo_root: Path,
    scratch_root: Path,
    controls: dict[str, dict[str, Any]],
    rounds: int,
    max_scratch_bytes: int,
    payload_kib: int,
    mode_label: str = "default",
    base_flags: list[str] | None = None,
) -> list[dict[str, Any]]:
    """Run repeated single-worker build lifecycle, edits, cutoff, and --recheck-cache."""
    records: list[dict[str, Any]] = []
    extra_base = list(base_flags or [])
    suite_dir = scratch_root / f"single-{mode_label}"
    suite_dir.mkdir(parents=True, exist_ok=True)

    # 1 discarded warmup build to stabilize OS page/dylib caches
    warmup_dir = suite_dir / "warmup"
    warmup_ws = warmup_dir / "ws"
    warmup_store = warmup_dir / "store"
    warmup_tmp = warmup_dir / "tmp"
    warmup_tmp.mkdir(parents=True, exist_ok=True)
    stage_assurance_workspace(warmup_ws, payload_kib=payload_kib)
    _run_anneal_build(
        anneal_bin=anneal_bin,
        ws=warmup_ws,
        store_dir=warmup_store,
        tmpdir=warmup_tmp,
        target=MAIN_TARGET,
        extra_global_flags=extra_base,
    )
    shutil.rmtree(warmup_dir, ignore_errors=True)

    for round_idx in range(1, rounds + 1):
        rdir = suite_dir / f"round-{round_idx}"
        ws = rdir / "ws"
        store_dir = rdir / "store"
        tmpdir = rdir / "tmp"
        tmpdir.mkdir(parents=True, exist_ok=True)
        stage_assurance_workspace(ws, payload_kib=payload_kib)

        def _record_phase(
            phase: str,
            target: str,
            flags: list[str],
            control_key: str,
            expected_executed: int,
            expected_hits: int,
            check_cutoff_actions: bool = False,
        ) -> None:
            res = _run_anneal_build(
                anneal_bin=anneal_bin,
                ws=ws,
                store_dir=store_dir,
                tmpdir=tmpdir,
                target=target,
                extra_global_flags=flags,
            )
            outputs = query_target_outputs(
                anneal_bin=anneal_bin,
                ws=ws,
                store_dir=store_dir,
                tmpdir=tmpdir,
                target=target,
            )
            verdict = verify_outputs_match(outputs, controls[control_key]["outputs"])
            exec_ok = res["executed"] == expected_executed and res["local_hits"] == expected_hits
            cutoff_action_ok: bool | None = None
            if check_cutoff_actions:
                cmap = res["action_cache_map"]
                upstream_key = next((k for k in cmap if "nondet_upstream" in k), None)
                downstream_keys = [k for k in cmap if "nondet_upstream" not in k]
                cutoff_action_ok = (
                    upstream_key is not None
                    and cmap[upstream_key] == "none"
                    and len(downstream_keys) == CUTOFF_EXPECTED_STABLE_HITS
                    and all(cmap[k] == "local" for k in downstream_keys)
                )
                exec_ok = exec_ok and bool(cutoff_action_ok)

            disk = measure_store_breakdown(
                anneal_bin=anneal_bin,
                ws=ws,
                store_dir=store_dir,
                tmpdir=tmpdir,
            )
            scratch_bytes = check_scratch_budget(scratch_root, max_scratch_bytes)
            rec = {
                "record_type": "single_worker",
                "mode": mode_label,
                "phase": phase,
                "round": round_idx,
                "target": target,
                "flags": flags,
                "ok": res["ok"],
                "elapsed_ms": res["elapsed_ms"],
                "peak_rss_bytes": res["peak_rss_bytes"],
                "peak_rss_mib": res["peak_rss_mib"],
                "user_cpu_ms": res["user_cpu_ms"],
                "sys_cpu_ms": res["sys_cpu_ms"],
                "executed": res["executed"],
                "local_hits": res["local_hits"],
                "expected_executed": expected_executed,
                "expected_local_hits": expected_hits,
                "exec_count_ok": exec_ok,
                "cutoff_action_ok": cutoff_action_ok,
                "output_verification": verdict,
                "store_logical_bytes": disk["store_total"]["logical_bytes"],
                "store_physical_bytes": disk["store_total"]["physical_bytes"],
                "store_objects_bytes": disk["store_objects"]["logical_bytes"],
                "store_actions_count": disk["cache_stats_cli"].get("actions_count"),
                "store_blobs_count": disk["cache_stats_cli"].get("blobs_count"),
                "store_claims_files": disk["store_claims"]["files"],
                "workspace_local_bytes": disk["workspace_local"]["logical_bytes"],
                "quarantined_count": disk["quarantined_count"],
                "scratch_bytes": scratch_bytes,
                "loadavg": host_loadavg(),
            }
            records.append(sanitize_obj(rec, repo_root))

        if mode_label == "local_assurance_validated":
            records.append(_validate(anneal_bin, ws, store_dir, tmpdir, MAIN_TARGET))
        # 1. Cold build
        _record_phase(
            "cold",
            MAIN_TARGET,
            extra_base,
            "base",
            MAIN_EXPECTED_ACTIONS,
            0,
        )
        # 2. Warm no-op build
        _record_phase(
            "warm_noop",
            MAIN_TARGET,
            extra_base,
            "base",
            0,
            MAIN_EXPECTED_ACTIONS,
        )
        # 3. --recheck-cache on warm store
        _record_phase(
            "recheck_cache",
            MAIN_TARGET,
            [*extra_base, "--recheck-cache"],
            "base",
            MAIN_EXPECTED_ACTIONS,
            0,
        )
        # 4. Localized leaf edit
        apply_leaf_edit(ws, mod_idx=0, revision=1)
        _record_phase(
            "edit_leaf",
            MAIN_TARGET,
            extra_base,
            "leaf_mod0_r1",
            MAIN_LEAF_REBUILD_ACTIONS,
            MAIN_LEAF_CACHE_HITS,
        )
        # 5. Shared upstream edit (restore mod_0.c first so workspace matches fresh shared_r1 control)
        reset_leaf_edit(ws, mod_idx=0)
        apply_shared_edit(ws, revision=1, payload_kib=payload_kib)
        _record_phase(
            "edit_shared",
            MAIN_TARGET,
            extra_base,
            "shared_r1",
            MAIN_EXPECTED_ACTIONS,
            0,
        )
        if mode_label == "local_assurance_validated":
            records.append(_validate(anneal_bin, ws, store_dir, tmpdir, CUTOFF_TARGET))
        # 6. Nondeterministic uncached upstream + stable output early cutoff
        _record_phase(
            "nondet_cutoff_cold",
            CUTOFF_TARGET,
            extra_base,
            "cutoff_base",
            CUTOFF_EXPECTED_TOTAL_ACTIONS,
            0,
        )
        _record_phase(
            "nondet_cutoff_stable",
            CUTOFF_TARGET,
            extra_base,
            "cutoff_base",
            CUTOFF_EXPECTED_STABLE_EXECUTED,
            CUTOFF_EXPECTED_STABLE_HITS,
            check_cutoff_actions=True,
        )
        # 7. Negative control: upstream output actually changes -> downstream must rebuild
        apply_cutoff_spec_edit(ws, revision=1, payload_kib=payload_kib)
        _record_phase(
            "nondet_cutoff_changed",
            CUTOFF_TARGET,
            extra_base,
            "cutoff_changed_r1",
            CUTOFF_EXPECTED_TOTAL_ACTIONS,
            0,
        )

        shutil.rmtree(rdir, ignore_errors=True)

    shutil.rmtree(suite_dir, ignore_errors=True)
    return records


def run_cache_sample_percent_suite(
    *,
    anneal_bin: Path,
    repo_root: Path,
    scratch_root: Path,
    controls: dict[str, dict[str, Any]],
    preflight: dict[str, Any],
    sample_percents: list[int],
    rounds: int,
    max_scratch_bytes: int,
    payload_kib: int,
) -> list[dict[str, Any]]:
    """Measure `--cache-sample-percent` when supported, else record explicit unsupported status."""
    cap = (preflight.get("capabilities") or {}).get("cache_sample_percent") or {}
    if cap.get("status") != "supported":
        return [
            sanitize_obj(
                {
                    "record_type": "candidate_mode_status",
                    "mode": "cache_sample_percent",
                    "status": "unsupported",
                    "requested_percents": sample_percents,
                    "probe_rc": cap.get("probe_rc"),
                    "reason": cap.get("reason", "unsupported by binary"),
                },
                repo_root,
            )
        ]

    records: list[dict[str, Any]] = [
        sanitize_obj(
            {
                "record_type": "candidate_mode_status",
                "mode": "cache_sample_percent",
                "status": "supported",
                "requested_percents": sample_percents,
                "probe_rc": cap.get("probe_rc"),
                "reason": cap.get("reason", "supported"),
            },
            repo_root,
        )
    ]

    sdir = scratch_root / "sample-percent"
    ws = sdir / "ws"
    store_dir = sdir / "store"
    tmpdir = sdir / "tmp"
    tmpdir.mkdir(parents=True, exist_ok=True)
    stage_assurance_workspace(ws, payload_kib=payload_kib)
    # Seed warm store
    _run_anneal_build(
        anneal_bin=anneal_bin,
        ws=ws,
        store_dir=store_dir,
        tmpdir=tmpdir,
        target=MAIN_TARGET,
    )

    for pct in sample_percents:
        for round_idx in range(1, rounds + 1):
            flags = ["--cache-sample-percent", str(pct)]
            res = _run_anneal_build(
                anneal_bin=anneal_bin,
                ws=ws,
                store_dir=store_dir,
                tmpdir=tmpdir,
                target=MAIN_TARGET,
                extra_global_flags=flags,
            )
            outputs = query_target_outputs(
                anneal_bin=anneal_bin,
                ws=ws,
                store_dir=store_dir,
                tmpdir=tmpdir,
                target=MAIN_TARGET,
            )
            verdict = verify_outputs_match(outputs, controls["base"]["outputs"])
            disk = measure_store_breakdown(
                anneal_bin=anneal_bin,
                ws=ws,
                store_dir=store_dir,
                tmpdir=tmpdir,
            )
            scratch_bytes = check_scratch_budget(scratch_root, max_scratch_bytes)
            total_actions = res["executed"] + res["local_hits"]
            observed_rate = (
                round(100.0 * res["executed"] / total_actions, 2) if total_actions else 0.0
            )
            records.append(
                sanitize_obj(
                    {
                        "record_type": "cache_sample_percent",
                        "sample_percent": pct,
                        "round": round_idx,
                        "ok": res["ok"],
                        "elapsed_ms": res["elapsed_ms"],
                        "peak_rss_bytes": res["peak_rss_bytes"],
                        "peak_rss_mib": res["peak_rss_mib"],
                        "user_cpu_ms": res["user_cpu_ms"],
                        "sys_cpu_ms": res["sys_cpu_ms"],
                        "executed": res["executed"],
                        "local_hits": res["local_hits"],
                        "observed_sample_rate_pct": observed_rate,
                        "output_verification": verdict,
                        "quarantined_count": disk["quarantined_count"],
                        "store_logical_bytes": disk["store_total"]["logical_bytes"],
                        "scratch_bytes": scratch_bytes,
                    },
                    repo_root,
                )
            )

    shutil.rmtree(sdir, ignore_errors=True)
    return records


def _run_concurrent_batch(
    *,
    anneal_bin: Path,
    workspaces: list[Path],
    store_dir: Path,
    tmpdir: Path,
    target: str,
    extra_global_flags: list[str] | None = None,
) -> dict[str, Any]:
    """Launch `len(workspaces)` independent `anneal build` processes simultaneously.

    Each worker's output digest query runs inside the timed window.
    """

    def _worker(idx: int, pid_sink: list[int]) -> dict[str, Any]:
        ws = workspaces[idx]
        w_tmp = tmpdir / f"w{idx}"
        w_tmp.mkdir(parents=True, exist_ok=True)
        res = _run_anneal_build(
            anneal_bin=anneal_bin,
            ws=ws,
            store_dir=store_dir,
            tmpdir=w_tmp,
            target=target,
            extra_global_flags=extra_global_flags,
            pid_sink=pid_sink,
        )
        res["outputs"] = query_target_outputs(
            anneal_bin=anneal_bin,
            ws=ws,
            store_dir=store_dir,
            tmpdir=w_tmp,
            target=target,
        )
        return res

    batch = _process.run_concurrent_batch(len(workspaces), _worker)
    batch["max_worker_peak_rss_bytes"] = max(w["peak_rss_bytes"] for w in batch["worker_results"])
    return batch


def run_concurrency_suite(
    *,
    anneal_bin: Path,
    repo_root: Path,
    scratch_root: Path,
    controls: dict[str, dict[str, Any]],
    workers_list: list[int],
    rounds: int,
    max_scratch_bytes: int,
    payload_kib: int,
    mode_label: str = "default",
    base_flags: list[str] | None = None,
    scenarios: tuple[str, ...] = (
        "concurrent_cold_identical",
        "concurrent_warm_noop",
        "concurrent_disjoint_edits",
        "concurrent_nondet_cutoff",
        "concurrent_recheck_cache",
    ),
) -> list[dict[str, Any]]:
    """Run shared-CAS concurrent multi-workspace measurements at 1/3/6 workers."""
    for w in workers_list:
        if w < 1 or w > MAX_ALLOWED_WORKERS:
            raise ValueError(f"Worker count {w} out of bounded range 1..{MAX_ALLOWED_WORKERS}")

    extra_base = list(base_flags or [])
    records: list[dict[str, Any]] = []
    croot = scratch_root / f"concurrency-{mode_label}"
    croot.mkdir(parents=True, exist_ok=True)

    for workers in workers_list:
        for round_idx in range(1, rounds + 1):
            rdir = croot / f"w{workers}-r{round_idx}"
            store_dir = rdir / "shared-store"
            tmpdir = rdir / "tmp"
            tmpdir.mkdir(parents=True, exist_ok=True)
            workspaces: list[Path] = []
            for wi in range(workers):
                ws = rdir / f"ws_{wi}"
                stage_assurance_workspace(ws, payload_kib=payload_kib)
                workspaces.append(ws)

            def _emit(
                scenario: str,
                batch: dict[str, Any],
                control_fn: Any,
                expected_unit_actions: int,
                exec_check_fn: Any,
            ) -> None:
                all_verified = True
                mismatches = 0
                for wr in batch["worker_results"]:
                    expected_ctrl = control_fn(wr["worker_id"])
                    v = verify_outputs_match(wr["outputs"], expected_ctrl["outputs"])
                    if not v["matched"]:
                        all_verified = False
                        mismatches += 1
                exec_ok = bool(exec_check_fn(batch))
                disk = measure_store_breakdown(
                    anneal_bin=anneal_bin,
                    ws=workspaces[0],
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                )
                local_bytes_sum = sum(
                    measure_dir_disk(ws / ".anneal" / "local")["logical_bytes"]
                    for ws in workspaces
                )
                scratch_bytes = check_scratch_budget(scratch_root, max_scratch_bytes)
                amp = (
                    round(batch["total_executed"] / expected_unit_actions, 3)
                    if expected_unit_actions > 0
                    else 0.0
                )
                per_worker_brief = [
                    {
                        "worker_id": wr["worker_id"],
                        "ok": wr["ok"],
                        "returncode": wr["returncode"],
                        "elapsed_ms": wr["elapsed_ms"],
                        "executed": wr["executed"],
                        "local_hits": wr["local_hits"],
                        "peak_rss_mib": wr["peak_rss_mib"],
                        "failed_actions": wr.get("failed_actions") or [],
                        "stderr_head": wr.get("stderr_head", "") if not wr["ok"] else "",
                    }
                    for wr in batch["worker_results"]
                ]
                rec = {
                    "record_type": "concurrency",
                    "mode": mode_label,
                    "scenario": scenario,
                    "workers": workers,
                    "round": round_idx,
                    "all_ok": batch["all_ok"],
                    "failed_workers": batch["failed_workers"],
                    "makespan_ms": batch["makespan_ms"],
                    "throughput_builds_per_sec": batch["throughput_builds_per_sec"],
                    "worker_elapsed_min_ms": batch["worker_elapsed_min_ms"],
                    "worker_elapsed_median_ms": batch["worker_elapsed_median_ms"],
                    "worker_elapsed_max_ms": batch["worker_elapsed_max_ms"],
                    "total_executed": batch["total_executed"],
                    "total_local_hits": batch["total_local_hits"],
                    "execution_amplification": amp,
                    "exec_count_ok": exec_ok,
                    "all_outputs_verified": all_verified,
                    "output_mismatch_workers": mismatches,
                    "max_worker_peak_rss_mib": batch["max_worker_peak_rss_mib"],
                    "sum_worker_peak_rss_mib": batch["sum_worker_peak_rss_mib"],
                    "aggregate_peak_rss_mib": batch["aggregate_rss_monitor"]["peak_aggregate_rss_mib"],
                    "aggregate_peak_procs": batch["aggregate_rss_monitor"]["peak_process_count"],
                    "total_user_cpu_ms": batch["total_user_cpu_ms"],
                    "total_sys_cpu_ms": batch["total_sys_cpu_ms"],
                    "store_logical_bytes": disk["store_total"]["logical_bytes"],
                    "store_physical_bytes": disk["store_total"]["physical_bytes"],
                    "store_objects_bytes": disk["store_objects"]["logical_bytes"],
                    "store_actions_count": disk["cache_stats_cli"].get("actions_count"),
                    "store_blobs_count": disk["cache_stats_cli"].get("blobs_count"),
                    "store_claims_files": disk["store_claims"]["files"],
                    "all_workspaces_local_bytes": local_bytes_sum,
                    "quarantined_count": disk["quarantined_count"],
                    "scratch_bytes": scratch_bytes,
                    "loadavg": host_loadavg(),
                    "per_worker": per_worker_brief,
                }
                records.append(sanitize_obj(rec, repo_root))

            if mode_label == "local_assurance_validated":
                for target in (MAIN_TARGET, CUTOFF_TARGET):
                    records.append(_validate(anneal_bin, workspaces[0], store_dir, tmpdir, target))
            # 1. Cold identical stampede across W workspaces sharing empty CAS
            if "concurrent_cold_identical" in scenarios:
                batch_cold = _run_concurrent_batch(
                    anneal_bin=anneal_bin,
                    workspaces=workspaces,
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    target=MAIN_TARGET,
                    extra_global_flags=extra_base,
                )
                _emit(
                    "concurrent_cold_identical",
                    batch_cold,
                    lambda _wid: controls["base"],
                    MAIN_EXPECTED_ACTIONS,
                    lambda b: (
                        b["total_executed"] >= MAIN_EXPECTED_ACTIONS
                        and (b["total_executed"] + b["total_local_hits"])
                        == workers * MAIN_EXPECTED_ACTIONS
                    ),
                )
            else:
                # Ensure shared CAS is warmed for warm-only modes
                _run_anneal_build(
                    anneal_bin=anneal_bin,
                    ws=workspaces[0],
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    target=MAIN_TARGET,
                    extra_global_flags=extra_base,
                )

            # 2. Warm no-op across W workspaces sharing populated CAS
            if "concurrent_warm_noop" in scenarios:
                batch_warm = _run_concurrent_batch(
                    anneal_bin=anneal_bin,
                    workspaces=workspaces,
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    target=MAIN_TARGET,
                    extra_global_flags=extra_base,
                )
                _emit(
                    "concurrent_warm_noop",
                    batch_warm,
                    lambda _wid: controls["base"],
                    MAIN_EXPECTED_ACTIONS,
                    lambda b: (
                        b["total_executed"] == 0
                        and b["total_local_hits"] == workers * MAIN_EXPECTED_ACTIONS
                    ),
                )

            # 3. Concurrent --recheck-cache across W identical workspaces
            if "concurrent_recheck_cache" in scenarios:
                batch_recheck = _run_concurrent_batch(
                    anneal_bin=anneal_bin,
                    workspaces=workspaces,
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    target=MAIN_TARGET,
                    extra_global_flags=[*extra_base, "--recheck-cache"],
                )
                _emit(
                    "concurrent_recheck_cache",
                    batch_recheck,
                    lambda _wid: controls["base"],
                    MAIN_EXPECTED_ACTIONS,
                    lambda b: (
                        b["total_executed"] == workers * MAIN_EXPECTED_ACTIONS
                        and b["total_local_hits"] == 0
                    ),
                )

            # 4. Concurrent nondeterministic upstream + stable output early cutoff
            if "concurrent_nondet_cutoff" in scenarios:
                # Seed cutoff downstream actions once into shared CAS
                _run_anneal_build(
                    anneal_bin=anneal_bin,
                    ws=workspaces[0],
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    target=CUTOFF_TARGET,
                    extra_global_flags=extra_base,
                )
                batch_cutoff = _run_concurrent_batch(
                    anneal_bin=anneal_bin,
                    workspaces=workspaces,
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    target=CUTOFF_TARGET,
                    extra_global_flags=extra_base,
                )
                _emit(
                    "concurrent_nondet_cutoff",
                    batch_cutoff,
                    lambda _wid: controls["cutoff_base"],
                    CUTOFF_EXPECTED_STABLE_EXECUTED,
                    lambda b: (
                        b["total_executed"] == workers * CUTOFF_EXPECTED_STABLE_EXECUTED
                        and b["total_local_hits"] == workers * CUTOFF_EXPECTED_STABLE_HITS
                    ),
                )

            # 5. Concurrent disjoint leaf edits across W workspaces
            if "concurrent_disjoint_edits" in scenarios:
                for wi, ws in enumerate(workspaces):
                    apply_leaf_edit(ws, mod_idx=wi, revision=10 + wi)
                batch_edits = _run_concurrent_batch(
                    anneal_bin=anneal_bin,
                    workspaces=workspaces,
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    target=MAIN_TARGET,
                    extra_global_flags=extra_base,
                )
                _emit(
                    "concurrent_disjoint_edits",
                    batch_edits,
                    lambda wid: controls[f"disjoint_mod{wid}"],
                    MAIN_LEAF_REBUILD_ACTIONS,
                    lambda b: (
                        b["total_executed"] == workers * MAIN_LEAF_REBUILD_ACTIONS
                        and b["total_local_hits"] == workers * MAIN_LEAF_CACHE_HITS
                    ),
                )

            shutil.rmtree(rdir, ignore_errors=True)

    shutil.rmtree(croot, ignore_errors=True)
    return records


def run_operational_probes(
    *,
    anneal_bin: Path,
    repo_root: Path,
    scratch_root: Path,
    controls: dict[str, dict[str, Any]],
    preflight: dict[str, Any],
    max_scratch_bytes: int,
    payload_kib: int,
) -> list[dict[str, Any]]:
    """Run isolated operational probes for quarantine, CAS bit-rot, and claims/GC hygiene."""
    records: list[dict[str, Any]] = []
    pdir = scratch_root / "probes"
    pdir.mkdir(parents=True, exist_ok=True)
    tmpdir = pdir / "tmp"
    tmpdir.mkdir(parents=True, exist_ok=True)

    # --- Probe 1: Durable quarantine detection on misdeclared nondeterministic target ---
    q_dir = pdir / "quarantine"
    q_ws = q_dir / "ws"
    q_store = q_dir / "store"
    stage_flaky_quarantine_workspace(q_ws)
    b1 = _run_anneal_build(
        anneal_bin=anneal_bin,
        ws=q_ws,
        store_dir=q_store,
        tmpdir=tmpdir,
        target="//:flaky_product",
    )
    b2_warm = _run_anneal_build(
        anneal_bin=anneal_bin,
        ws=q_ws,
        store_dir=q_store,
        tmpdir=tmpdir,
        target="//:flaky_product",
    )
    b3_recheck = _run_anneal_build(
        anneal_bin=anneal_bin,
        ws=q_ws,
        store_dir=q_store,
        tmpdir=tmpdir,
        target="//:flaky_product",
        extra_global_flags=["--recheck-cache"],
    )
    q_after_recheck = measure_store_breakdown(
        anneal_bin=anneal_bin,
        ws=q_ws,
        store_dir=q_store,
        tmpdir=tmpdir,
    )
    b4_post_q = _run_anneal_build(
        anneal_bin=anneal_bin,
        ws=q_ws,
        store_dir=q_store,
        tmpdir=tmpdir,
        target="//:flaky_product",
    )
    records.append(
        sanitize_obj(
            {
                "record_type": "operational_probe",
                "probe": "flaky_recheck_quarantine",
                "cold_ok": b1["ok"],
                "warm_hit_before_recheck": b2_warm["ok"] and b2_warm["local_hits"] == 1,
                "recheck_detected_conflict": not b3_recheck["ok"],
                "recheck_rc": b3_recheck["returncode"],
                "quarantined_count_after_recheck": q_after_recheck["quarantined_count"],
                "post_quarantine_refused_cache_hit": (
                    b4_post_q["ok"] and b4_post_q["local_hits"] == 0 and b4_post_q["executed"] == 1
                ),
                "recheck_diagnostic": b3_recheck["stderr_head"],
            },
            repo_root,
        )
    )
    shutil.rmtree(q_dir, ignore_errors=True)

    # --- Probe 2: Silent 1-byte CAS bit-flip integrity (default vs --local-assurance validated) ---
    def _run_tamper_test(mode_name: str, extra_flags: list[str]) -> dict[str, Any]:
        tdir = pdir / f"tamper-{mode_name}"
        tws = tdir / "ws"
        tstore = tdir / "store"
        stage_assurance_workspace(tws, payload_kib=payload_kib)
        seed = _run_anneal_build(
            anneal_bin=anneal_bin,
            ws=tws,
            store_dir=tstore,
            tmpdir=tmpdir,
            target=MAIN_TARGET,
        )
        outputs_before = query_target_outputs(
            anneal_bin=anneal_bin,
            ws=tws,
            store_dir=tstore,
            tmpdir=tmpdir,
            target=MAIN_TARGET,
        )
        target_digest = outputs_before.get("bundle.bin")
        blobs = extract_cas_digests_from_store(tstore)
        target_blob = next((b for b in blobs if target_digest and target_digest.endswith(b.name)), None)
        if target_blob is None:
            shutil.rmtree(tdir, ignore_errors=True)
            return {
                "mode": mode_name,
                "tampered": False,
                "reason": "could not locate bundle.bin CAS blob",
            }
        if mode_name == "local_assurance_validated":
            records.append(_validate(anneal_bin, tws, tstore, tmpdir, MAIN_TARGET))
        old_sha, new_sha = flip_one_byte_preserving_size(target_blob)

        # Build in a fresh consumer workspace pointing to the tampered store, exporting bundle.bin
        consumer_ws = tdir / "consumer_ws"
        stage_assurance_workspace(consumer_ws, payload_kib=payload_kib)
        build_res = _run_anneal_build(
            anneal_bin=anneal_bin,
            ws=consumer_ws,
            store_dir=tstore,
            tmpdir=tmpdir,
            target=MAIN_TARGET,
            extra_global_flags=extra_flags,
        )
        # Inspect actual blob bytes on disk after the build (did Anneal repair/reject or keep corrupted?)
        blob_sha_after = sha256_file(target_blob) if target_blob.exists() else None
        detected_or_repaired = (
            (not build_res["ok"])
            or (build_res["executed"] > 0 and blob_sha_after == old_sha)
        )
        served_corrupted_hit = (
            build_res["ok"]
            and build_res["executed"] == 0
            and build_res["local_hits"] == MAIN_EXPECTED_ACTIONS
            and blob_sha_after == new_sha
        )
        shutil.rmtree(tdir, ignore_errors=True)
        return {
            "mode": mode_name,
            "flags": extra_flags,
            "seed_ok": seed["ok"],
            "tampered": True,
            "old_sha_prefix": old_sha[:16],
            "corrupted_sha_prefix": new_sha[:16],
            "post_build_blob_sha_prefix": blob_sha_after[:16] if blob_sha_after else None,
            "build_ok": build_res["ok"],
            "build_rc": build_res["returncode"],
            "executed": build_res["executed"],
            "local_hits": build_res["local_hits"],
            "detected_or_repaired": detected_or_repaired,
            "served_corrupted_hit": served_corrupted_hit,
            "diagnostic": build_res["stderr_head"],
        }

    tamper_default = _run_tamper_test("default", [])
    la_cap = (preflight.get("capabilities") or {}).get("local_assurance_validated") or {}
    if la_cap.get("status") == "supported":
        tamper_validated = _run_tamper_test("local_assurance_validated", ["--local-assurance", "validated"])
    else:
        tamper_validated = {
            "mode": "local_assurance_validated",
            "status": "unsupported",
            "reason": la_cap.get("reason", "unsupported by binary"),
        }
    records.append(
        sanitize_obj(
            {
                "record_type": "operational_probe",
                "probe": "cas_tamper_detection",
                "default": tamper_default,
                "local_assurance_validated": tamper_validated,
            },
            repo_root,
        )
    )

    # --- Probe 3: Claims accumulation & `anneal cache gc` reclamation ---
    gdir = pdir / "claims-gc"
    gws = gdir / "ws"
    gstore = gdir / "store"
    stage_assurance_workspace(gws, payload_kib=payload_kib)
    _run_anneal_build(
        anneal_bin=anneal_bin,
        ws=gws,
        store_dir=gstore,
        tmpdir=tmpdir,
        target=MAIN_TARGET,
    )
    for rev in range(1, 6):
        apply_leaf_edit(gws, mod_idx=rev % 6, revision=rev + 20)
        _run_anneal_build(
            anneal_bin=anneal_bin,
            ws=gws,
            store_dir=gstore,
            tmpdir=tmpdir,
            target=MAIN_TARGET,
        )
    before_gc = measure_store_breakdown(
        anneal_bin=anneal_bin,
        ws=gws,
        store_dir=gstore,
        tmpdir=tmpdir,
    )
    env = clean_anneal_env(tmpdir=tmpdir)
    gc_default = run_process_measured(
        [str(anneal_bin.resolve()), "--store-dir", str(gstore), "cache", "gc"],
        cwd=gws,
        env=env,
        timeout_s=60,
    )
    after_gc_default = measure_store_breakdown(
        anneal_bin=anneal_bin,
        ws=gws,
        store_dir=gstore,
        tmpdir=tmpdir,
    )
    gc_bounded = run_process_measured(
        [
            str(anneal_bin.resolve()),
            "--store-dir",
            str(gstore),
            "cache",
            "gc",
            "--max-bytes",
            "2M",
        ],
        cwd=gws,
        env=env,
        timeout_s=60,
    )
    after_gc_bounded = measure_store_breakdown(
        anneal_bin=anneal_bin,
        ws=gws,
        store_dir=gstore,
        tmpdir=tmpdir,
    )
    check_scratch_budget(scratch_root, max_scratch_bytes)
    records.append(
        sanitize_obj(
            {
                "record_type": "operational_probe",
                "probe": "claims_gc_hygiene",
                "before_gc": {
                    "claims_files": before_gc["store_claims"]["files"],
                    "actions_count": before_gc["cache_stats_cli"].get("actions_count"),
                    "blobs_count": before_gc["cache_stats_cli"].get("blobs_count"),
                    "store_logical_bytes": before_gc["store_total"]["logical_bytes"],
                    "store_physical_bytes": before_gc["store_total"]["physical_bytes"],
                },
                "after_gc_default": {
                    "ok": gc_default["returncode"] == 0,
                    "elapsed_ms": gc_default["elapsed_ms"],
                    "claims_files": after_gc_default["store_claims"]["files"],
                    "actions_count": after_gc_default["cache_stats_cli"].get("actions_count"),
                    "blobs_count": after_gc_default["cache_stats_cli"].get("blobs_count"),
                    "store_logical_bytes": after_gc_default["store_total"]["logical_bytes"],
                    "store_physical_bytes": after_gc_default["store_total"]["physical_bytes"],
                },
                "after_gc_max_2m": {
                    "ok": gc_bounded["returncode"] == 0,
                    "elapsed_ms": gc_bounded["elapsed_ms"],
                    "claims_files": after_gc_bounded["store_claims"]["files"],
                    "actions_count": after_gc_bounded["cache_stats_cli"].get("actions_count"),
                    "blobs_count": after_gc_bounded["cache_stats_cli"].get("blobs_count"),
                    "store_logical_bytes": after_gc_bounded["store_total"]["logical_bytes"],
                    "store_physical_bytes": after_gc_bounded["store_total"]["physical_bytes"],
                },
            },
            repo_root,
        )
    )
    shutil.rmtree(pdir, ignore_errors=True)
    return records
