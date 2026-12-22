#!/usr/bin/env python3
"""Paired CAS hash-on-use benchmark runner for Anneal.

Supports single-binary measurement (e.g. frozen baseline `target/assurance/anneal`)
and interleaved AB/BA paired comparison (`--baseline` vs `--candidate`).

Suites:
1. Fresh isolated cold controls with deep on-disk CAS SHA-256 verification
   (plus cross-binary digest equivalence check in paired mode).
2. Single-worker lifecycle on realistic large files (`//:large_bundle`, 72 MiB)
   and many-file directory trees (`//:tree_bundle`, 1280 files across 24 dirs):
   `cold`, `warm`, `edit`, `recheck_cache`, and `--local-assurance validated`
   (`strict_validated`).
3. Sampling sweep (`--cache-sample-percent`) on the 10-action `//:mixed_bundle`
   graph combining large files, 1024-file directory tree, and 6 parallel shards.
4. Shared-CAS multi-agent concurrency at bounded worker counts (`W <= 6`):
   `concurrent_cold_large`, `concurrent_warm_large`, `concurrent_cold_tree`,
   `concurrent_warm_tree`, `concurrent_disjoint_mixed`, plus `strict_validated`
   concurrent warm checks when supported.
5. Corruption detection & recovery suite across `default`, `strict_validated`,
   and `sample_100`:
   - `corrupt_large_output_blob` (1-byte size-preserving flip in 24 MiB output)
   - `corrupt_large_input_blob` (1-byte flip in cached 24 MiB upstream input + edit)
   - `corrupt_tree_output_member_blob` (1-byte flip in 1 member of output tree)
   - `corrupt_tree_input_member_blob` (1-byte flip in 1 member of 1024-file input tree + edit)
   - `corrupt_tree_manifest_blob` (1-byte flip in canonical tree manifest blob)
   - `corrupt_concurrent_large` (multi-agent simultaneous hit/recovery on corrupted CAS)
"""

from __future__ import annotations

import shutil
import sys
from pathlib import Path
from typing import Any

from preflight import clean_anneal_env, host_loadavg, sanitize_obj, sha256_file
from workloads import (
    LARGE_EDIT_EXECUTED,
    LARGE_EDIT_HITS,
    LARGE_EXPECTED_ACTIONS,
    LARGE_TARGET,
    MIXED_DISJOINT_EXECUTED,
    MIXED_DISJOINT_HITS,
    MIXED_EXPECTED_ACTIONS,
    MIXED_TARGET,
    TREE_EDIT_EXECUTED,
    TREE_EDIT_HITS,
    TREE_EXPECTED_ACTIONS,
    TREE_TARGET,
    apply_large_leaf_edit,
    apply_shard_edit,
    apply_tree_leaf_edit,
    cas_blob_path,
    check_scratch_budget,
    decode_tree_manifest,
    flip_one_byte_preserving_size,
    measure_dir_disk,
    measure_store_breakdown,
    outputs_to_digest_map,
    query_target_outputs_detailed,
    stage_integrity_workspace,
    verify_cas_outputs_on_disk,
    verify_target_outputs_deep,
)

_SCRIPTS_DIR = str(Path(__file__).resolve().parent.parent)
if _SCRIPTS_DIR not in sys.path:
    # Appended so harness-local modules (preflight, report, ...) keep precedence.
    sys.path.append(_SCRIPTS_DIR)

from bench_common import process as _process  # noqa: E402

MAX_ALLOWED_WORKERS = 6


def interleaved_binaries(
    binaries: list[tuple[str, Path]],
    round_idx: int,
) -> list[tuple[str, Path]]:
    """Alternate AB / BA order across rounds to cancel thermal and host load drift."""
    if len(binaries) <= 1 or (round_idx % 2 == 1):
        return list(binaries)
    return list(reversed(binaries))


def _run_anneal_build(
    *,
    anneal_bin: Path,
    ws: Path,
    store_dir: Path,
    tmpdir: Path,
    target: str,
    extra_global_flags: list[str] | None = None,
    pid_sink: list[int] | None = None,
    timeout_s: int = 240,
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
        action_cache_map=False,
    )


def _validate_target(
    *,
    role: str,
    anneal_bin: Path,
    ws: Path,
    store_dir: Path,
    tmpdir: Path,
    target: str,
    expected_attested: int,
    repo_root: Path,
) -> dict[str, Any]:
    """Run `anneal reproducibility check` to record validation evidence separately."""
    proc, report = _process.run_reproducibility_check(
        anneal_bin=anneal_bin,
        ws=ws,
        store_dir=store_dir,
        env=clean_anneal_env(tmpdir=tmpdir),
        target=target,
        timeout_s=240,
    )
    attested = int((report.get("summary") or {}).get("attested", 0))
    ok = (
        proc["returncode"] == 0
        and report.get("status") == "matched"
        and attested == expected_attested
    )
    if not ok:
        raise RuntimeError(
            f"[{role}] Failed to validate {target}: "
            f"{report.get('error') or report.get('summary') or proc['stderr'][:300]}"
        )
    return sanitize_obj(
        {
            "record_type": "validation_setup",
            "role": role,
            "target": target,
            "elapsed_ms": proc["elapsed_ms"],
            "replicates": report.get("replicates_completed"),
            "attested": attested,
        },
        repo_root,
    )


def build_fresh_controls(
    *,
    role: str,
    anneal_bin: Path,
    repo_root: Path,
    scratch_root: Path,
    max_scratch_bytes: int,
    large_file_mib: int,
    tree_files: int,
    tree_out_files: int,
    workers_max: int,
) -> dict[str, dict[str, Any]]:
    """Build completely isolated cold controls and SHA-256 verify every CAS blob on disk."""
    controls: dict[str, dict[str, Any]] = {}
    ctrl_root = scratch_root / f"controls-{role}"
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
        stage_integrity_workspace(
            ws,
            large_file_mib=large_file_mib,
            tree_files=tree_files,
            tree_out_files=tree_out_files,
        )
        if mutator is not None:
            mutator(ws)
        res = _run_anneal_build(
            anneal_bin=anneal_bin,
            ws=ws,
            store_dir=store_dir,
            tmpdir=tmpdir,
            target=target,
        )
        detailed = query_target_outputs_detailed(
            anneal_bin=anneal_bin,
            ws=ws,
            store_dir=store_dir,
            tmpdir=tmpdir,
            target=target,
        )
        disk_check = verify_cas_outputs_on_disk(store_dir, detailed)
        check_scratch_budget(scratch_root, max_scratch_bytes)
        shutil.rmtree(sub, ignore_errors=True)
        return {
            "role": role,
            "name": name,
            "target": target,
            "ok": res["ok"],
            "elapsed_ms": res["elapsed_ms"],
            "executed": res["executed"],
            "local_hits": res["local_hits"],
            "expected_executed": expected_executed,
            "exec_count_ok": res["executed"] == expected_executed and res["local_hits"] == 0,
            "disk_blobs_ok": disk_check["disk_blobs_ok"],
            "checked_output_blobs": disk_check["checked_output_blobs"],
            "checked_tree_member_blobs": disk_check["checked_tree_member_blobs"],
            "outputs": outputs_to_digest_map(detailed),
        }

    controls["large_base"] = _run_one("large_base", LARGE_TARGET, LARGE_EXPECTED_ACTIONS)
    controls["large_edit"] = _run_one(
        "large_edit",
        LARGE_TARGET,
        LARGE_EXPECTED_ACTIONS,
        lambda ws: apply_large_leaf_edit(ws, revision=1),
    )
    controls["tree_base"] = _run_one("tree_base", TREE_TARGET, TREE_EXPECTED_ACTIONS)
    controls["tree_edit"] = _run_one(
        "tree_edit",
        TREE_TARGET,
        TREE_EXPECTED_ACTIONS,
        lambda ws: apply_tree_leaf_edit(ws, revision=1),
    )
    controls["mixed_base"] = _run_one("mixed_base", MIXED_TARGET, MIXED_EXPECTED_ACTIONS)
    for idx in range(min(workers_max, MAX_ALLOWED_WORKERS)):
        controls[f"mixed_disjoint_{idx}"] = _run_one(
            f"mixed_disjoint_{idx}",
            MIXED_TARGET,
            MIXED_EXPECTED_ACTIONS,
            lambda ws, s=idx: apply_shard_edit(ws, shard_idx=s, revision=10 + s),
        )

    shutil.rmtree(ctrl_root, ignore_errors=True)
    return controls


def check_cross_binary_controls(
    controls_by_role: dict[str, dict[str, dict[str, Any]]],
    repo_root: Path,
) -> dict[str, Any] | None:
    """Verify baseline and candidate fresh cold controls agree byte-for-byte."""
    if "baseline" not in controls_by_role or "candidate" not in controls_by_role:
        return None
    base_c = controls_by_role["baseline"]
    cand_c = controls_by_role["candidate"]
    variant_names = sorted(set(base_c.keys()) | set(cand_c.keys()))
    mismatches: list[dict[str, Any]] = []
    for name in variant_names:
        b_out = (base_c.get(name) or {}).get("outputs") or {}
        c_out = (cand_c.get(name) or {}).get("outputs") or {}
        if b_out != c_out:
            mismatches.append(
                {
                    "variant": name,
                    "baseline_outputs": b_out,
                    "candidate_outputs": c_out,
                }
            )
    return sanitize_obj(
        {
            "record_type": "cross_binary_control_check",
            "variants_checked": len(variant_names),
            "all_matched": len(mismatches) == 0,
            "mismatches": mismatches,
        },
        repo_root,
    )


def run_single_worker_suite(
    *,
    binaries: list[tuple[str, Path]],
    preflights: dict[str, dict[str, Any]],
    controls_by_role: dict[str, dict[str, dict[str, Any]]],
    repo_root: Path,
    scratch_root: Path,
    rounds: int,
    max_scratch_bytes: int,
    large_file_mib: int,
    tree_files: int,
    tree_out_files: int,
) -> list[dict[str, Any]]:
    """Run interleaved single-worker lifecycle across large files and many-file trees."""
    records: list[dict[str, Any]] = []
    suite_dir = scratch_root / "single-worker"
    suite_dir.mkdir(parents=True, exist_ok=True)

    # 1 discarded warmup per binary to stabilize OS page/dylib caches
    for role, anneal_bin in binaries:
        wdir = suite_dir / f"warmup-{role}"
        ws = wdir / "ws"
        store_dir = wdir / "store"
        tmpdir = wdir / "tmp"
        tmpdir.mkdir(parents=True, exist_ok=True)
        stage_integrity_workspace(
            ws,
            large_file_mib=large_file_mib,
            tree_files=tree_files,
            tree_out_files=tree_out_files,
        )
        _run_anneal_build(
            anneal_bin=anneal_bin,
            ws=ws,
            store_dir=store_dir,
            tmpdir=tmpdir,
            target=LARGE_TARGET,
        )
        shutil.rmtree(wdir, ignore_errors=True)

    # Record strict mode availability explicitly (never silently skip)
    strict_supported: dict[str, bool] = {}
    for role, _bin in binaries:
        cap = ((preflights[role].get("capabilities") or {}).get("local_assurance_validated")) or {}
        is_sup = cap.get("status") == "supported"
        strict_supported[role] = is_sup
        records.append(
            sanitize_obj(
                {
                    "record_type": "mode_status",
                    "role": role,
                    "mode": "strict_validated",
                    "status": "supported" if is_sup else "unsupported",
                    "probe_rc": cap.get("probe_rc"),
                    "reason": cap.get("reason", "unsupported"),
                },
                repo_root,
            )
        )

    def _run_round_for_mode(
        *,
        role: str,
        anneal_bin: Path,
        mode_label: str,
        base_flags: list[str],
        round_idx: int,
    ) -> None:
        rdir = suite_dir / f"{mode_label}-{role}-r{round_idx}"
        ws = rdir / "ws"
        store_dir = rdir / "store"
        tmpdir = rdir / "tmp"
        tmpdir.mkdir(parents=True, exist_ok=True)
        stage_integrity_workspace(
            ws,
            large_file_mib=large_file_mib,
            tree_files=tree_files,
            tree_out_files=tree_out_files,
        )
        controls = controls_by_role[role]

        def _measure(
            workload: str,
            phase: str,
            target: str,
            flags: list[str],
            control_key: str,
            expected_executed: int,
            expected_hits: int,
        ) -> None:
            res = _run_anneal_build(
                anneal_bin=anneal_bin,
                ws=ws,
                store_dir=store_dir,
                tmpdir=tmpdir,
                target=target,
                extra_global_flags=flags,
            )
            verdict = verify_target_outputs_deep(
                anneal_bin=anneal_bin,
                ws=ws,
                store_dir=store_dir,
                tmpdir=tmpdir,
                target=target,
                control_digests=controls[control_key]["outputs"],
            )
            exec_ok = res["executed"] == expected_executed and res["local_hits"] == expected_hits
            disk = measure_store_breakdown(
                anneal_bin=anneal_bin,
                ws=ws,
                store_dir=store_dir,
                tmpdir=tmpdir,
            )
            scratch_bytes = check_scratch_budget(scratch_root, max_scratch_bytes)
            records.append(
                sanitize_obj(
                    {
                        "record_type": "single_worker",
                        "role": role,
                        "mode": mode_label,
                        "workload": workload,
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
                        "output_verification": {
                            "matched": verdict["matched"],
                            "map_matched": verdict["map_matched"],
                            "disk_blobs_ok": verdict["disk_blobs_ok"],
                            "checked_outputs": verdict["checked_outputs"],
                            "checked_output_blobs": verdict["checked_output_blobs"],
                            "checked_tree_member_blobs": verdict["checked_tree_member_blobs"],
                        },
                        "store_logical_bytes": disk["store_total"]["logical_bytes"],
                        "store_physical_bytes": disk["store_total"]["physical_bytes"],
                        "store_trees_bytes": disk["store_trees"]["logical_bytes"],
                        "store_claims_files": disk["store_claims"]["files"],
                        "store_blobs_count": disk["cache_stats_cli"].get("blobs_count"),
                        "quarantined_count": disk["quarantined_count"],
                        "scratch_bytes": scratch_bytes,
                        "loadavg": host_loadavg(),
                    },
                    repo_root,
                )
            )

        # --- Workload A: realistic large files (//:large_bundle) ---
        if mode_label == "strict_validated":
            records.append(
                _validate_target(
                    role=role,
                    anneal_bin=anneal_bin,
                    ws=ws,
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    target=LARGE_TARGET,
                    expected_attested=LARGE_EXPECTED_ACTIONS,
                    repo_root=repo_root,
                )
            )
        _measure("large_file", "cold", LARGE_TARGET, base_flags, "large_base", LARGE_EXPECTED_ACTIONS, 0)
        _measure("large_file", "warm", LARGE_TARGET, base_flags, "large_base", 0, LARGE_EXPECTED_ACTIONS)
        if mode_label == "default":
            _measure(
                "large_file",
                "recheck_cache",
                LARGE_TARGET,
                [*base_flags, "--recheck-cache"],
                "large_base",
                LARGE_EXPECTED_ACTIONS,
                0,
            )
        apply_large_leaf_edit(ws, revision=1)
        _measure(
            "large_file",
            "edit",
            LARGE_TARGET,
            base_flags,
            "large_edit",
            LARGE_EDIT_EXECUTED,
            LARGE_EDIT_HITS,
        )

        # --- Workload B: many-file directory trees (//:tree_bundle) ---
        if mode_label == "strict_validated":
            records.append(
                _validate_target(
                    role=role,
                    anneal_bin=anneal_bin,
                    ws=ws,
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    target=TREE_TARGET,
                    expected_attested=TREE_EXPECTED_ACTIONS,
                    repo_root=repo_root,
                )
            )
        _measure("many_file_tree", "cold", TREE_TARGET, base_flags, "tree_base", TREE_EXPECTED_ACTIONS, 0)
        _measure("many_file_tree", "warm", TREE_TARGET, base_flags, "tree_base", 0, TREE_EXPECTED_ACTIONS)
        if mode_label == "default":
            _measure(
                "many_file_tree",
                "recheck_cache",
                TREE_TARGET,
                [*base_flags, "--recheck-cache"],
                "tree_base",
                TREE_EXPECTED_ACTIONS,
                0,
            )
        apply_tree_leaf_edit(ws, revision=1)
        _measure(
            "many_file_tree",
            "edit",
            TREE_TARGET,
            base_flags,
            "tree_edit",
            TREE_EDIT_EXECUTED,
            TREE_EDIT_HITS,
        )

        shutil.rmtree(rdir, ignore_errors=True)

    for round_idx in range(1, rounds + 1):
        for role, anneal_bin in interleaved_binaries(binaries, round_idx):
            _run_round_for_mode(
                role=role,
                anneal_bin=anneal_bin,
                mode_label="default",
                base_flags=[],
                round_idx=round_idx,
            )
        for role, anneal_bin in interleaved_binaries(binaries, round_idx):
            if strict_supported[role]:
                _run_round_for_mode(
                    role=role,
                    anneal_bin=anneal_bin,
                    mode_label="strict_validated",
                    base_flags=["--local-assurance", "validated"],
                    round_idx=round_idx,
                )

    shutil.rmtree(suite_dir, ignore_errors=True)
    return records


def run_sampling_suite(
    *,
    binaries: list[tuple[str, Path]],
    preflights: dict[str, dict[str, Any]],
    controls_by_role: dict[str, dict[str, dict[str, Any]]],
    repo_root: Path,
    scratch_root: Path,
    sample_percents: list[int],
    rounds: int,
    max_scratch_bytes: int,
    large_file_mib: int,
    tree_files: int,
    tree_out_files: int,
) -> list[dict[str, Any]]:
    """Measure `--cache-sample-percent` on the 10-action mixed large+tree graph."""
    records: list[dict[str, Any]] = []
    sroot = scratch_root / "sampling"
    sroot.mkdir(parents=True, exist_ok=True)

    supported_bins: list[tuple[str, Path]] = []
    seeded: dict[str, tuple[Path, Path, Path]] = {}

    for role, anneal_bin in binaries:
        cap = ((preflights[role].get("capabilities") or {}).get("cache_sample_percent")) or {}
        is_sup = cap.get("status") == "supported"
        records.append(
            sanitize_obj(
                {
                    "record_type": "mode_status",
                    "role": role,
                    "mode": "cache_sample_percent",
                    "status": "supported" if is_sup else "unsupported",
                    "requested_percents": sample_percents,
                    "probe_rc": cap.get("probe_rc"),
                    "reason": cap.get("reason", "unsupported"),
                },
                repo_root,
            )
        )
        if is_sup:
            supported_bins.append((role, anneal_bin))
            rdir = sroot / role
            ws = rdir / "ws"
            store_dir = rdir / "store"
            tmpdir = rdir / "tmp"
            tmpdir.mkdir(parents=True, exist_ok=True)
            stage_integrity_workspace(
                ws,
                large_file_mib=large_file_mib,
                tree_files=tree_files,
                tree_out_files=tree_out_files,
            )
            # Seed warm mixed_bundle store
            _run_anneal_build(
                anneal_bin=anneal_bin,
                ws=ws,
                store_dir=store_dir,
                tmpdir=tmpdir,
                target=MIXED_TARGET,
            )
            seeded[role] = (ws, store_dir, tmpdir)

    if not supported_bins:
        shutil.rmtree(sroot, ignore_errors=True)
        return records

    # Always include 0% reference at front if not already requested
    all_percents = [0] + [p for p in sample_percents if p != 0]

    for pct in all_percents:
        for round_idx in range(1, rounds + 1):
            for role, anneal_bin in interleaved_binaries(supported_bins, round_idx):
                ws, store_dir, tmpdir = seeded[role]
                flags = ["--cache-sample-percent", str(pct)]
                res = _run_anneal_build(
                    anneal_bin=anneal_bin,
                    ws=ws,
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    target=MIXED_TARGET,
                    extra_global_flags=flags,
                )
                verdict = verify_target_outputs_deep(
                    anneal_bin=anneal_bin,
                    ws=ws,
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    target=MIXED_TARGET,
                    control_digests=controls_by_role[role]["mixed_base"]["outputs"],
                )
                disk = measure_store_breakdown(
                    anneal_bin=anneal_bin,
                    ws=ws,
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                )
                scratch_bytes = check_scratch_budget(scratch_root, max_scratch_bytes)
                total_ops = res["executed"] + res["local_hits"]
                obs_rate = round(100.0 * res["executed"] / total_ops, 2) if total_ops else 0.0
                records.append(
                    sanitize_obj(
                        {
                            "record_type": "cache_sample_percent",
                            "role": role,
                            "target": MIXED_TARGET,
                            "sample_percent": pct,
                            "round": round_idx,
                            "ok": res["ok"],
                            "elapsed_ms": res["elapsed_ms"],
                            "peak_rss_mib": res["peak_rss_mib"],
                            "user_cpu_ms": res["user_cpu_ms"],
                            "sys_cpu_ms": res["sys_cpu_ms"],
                            "executed": res["executed"],
                            "local_hits": res["local_hits"],
                            "observed_sample_rate_pct": obs_rate,
                            "output_verification": {
                                "matched": verdict["matched"],
                                "map_matched": verdict["map_matched"],
                                "disk_blobs_ok": verdict["disk_blobs_ok"],
                            },
                            "quarantined_count": disk["quarantined_count"],
                            "store_logical_bytes": disk["store_total"]["logical_bytes"],
                            "scratch_bytes": scratch_bytes,
                        },
                        repo_root,
                    )
                )

    shutil.rmtree(sroot, ignore_errors=True)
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
    """Launch `len(workspaces)` independent `anneal build` processes behind a barrier.

    Timing (`makespan_ms`) covers strictly the concurrent `anneal build` executions;
    output queries and deep CAS verification happen afterward.
    """

    def _worker(idx: int, pid_sink: list[int]) -> dict[str, Any]:
        w_tmp = tmpdir / f"w{idx}"
        w_tmp.mkdir(parents=True, exist_ok=True)
        return _run_anneal_build(
            anneal_bin=anneal_bin,
            ws=workspaces[idx],
            store_dir=store_dir,
            tmpdir=w_tmp,
            target=target,
            extra_global_flags=extra_global_flags,
            pid_sink=pid_sink,
        )

    return _process.run_concurrent_batch(len(workspaces), _worker)


def run_concurrency_suite(
    *,
    binaries: list[tuple[str, Path]],
    preflights: dict[str, dict[str, Any]],
    controls_by_role: dict[str, dict[str, dict[str, Any]]],
    repo_root: Path,
    scratch_root: Path,
    workers_list: list[int],
    rounds: int,
    max_scratch_bytes: int,
    large_file_mib: int,
    tree_files: int,
    tree_out_files: int,
) -> list[dict[str, Any]]:
    """Run interleaved shared-CAS multi-agent concurrency across large files, trees, and mixed edits."""
    for w in workers_list:
        if w < 1 or w > MAX_ALLOWED_WORKERS:
            raise ValueError(f"Worker count {w} out of bounded range 1..{MAX_ALLOWED_WORKERS}")

    records: list[dict[str, Any]] = []
    croot = scratch_root / "concurrency"
    croot.mkdir(parents=True, exist_ok=True)

    def _emit_batch(
        *,
        role: str,
        anneal_bin: Path,
        mode_label: str,
        scenario: str,
        target: str,
        workers: int,
        round_idx: int,
        workspaces: list[Path],
        store_dir: Path,
        tmpdir: Path,
        batch: dict[str, Any],
        control_fn: Any,
        expected_unit_actions: int,
        exec_check_fn: Any,
    ) -> None:
        all_verified = True
        mismatches = 0
        for wr in batch["worker_results"]:
            wid = wr["worker_id"]
            ctrl = control_fn(wid)
            v = verify_target_outputs_deep(
                anneal_bin=anneal_bin,
                ws=workspaces[wid],
                store_dir=store_dir,
                tmpdir=tmpdir,
                target=target,
                control_digests=ctrl["outputs"],
            )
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
        records.append(
            sanitize_obj(
                {
                    "record_type": "concurrency",
                    "role": role,
                    "mode": mode_label,
                    "scenario": scenario,
                    "target": target,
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
                    "store_trees_bytes": disk["store_trees"]["logical_bytes"],
                    "store_claims_files": disk["store_claims"]["files"],
                    "all_workspaces_local_bytes": local_bytes_sum,
                    "quarantined_count": disk["quarantined_count"],
                    "scratch_bytes": scratch_bytes,
                    "loadavg": host_loadavg(),
                    "per_worker": per_worker_brief,
                },
                repo_root,
            )
        )

    # 1. Default mode concurrency (interleaved per round)
    for workers in workers_list:
        for round_idx in range(1, rounds + 1):
            for role, anneal_bin in interleaved_binaries(binaries, round_idx):
                controls = controls_by_role[role]
                rdir = croot / f"default-{role}-w{workers}-r{round_idx}"
                store_dir = rdir / "shared-store"
                tmpdir = rdir / "tmp"
                tmpdir.mkdir(parents=True, exist_ok=True)
                workspaces: list[Path] = []
                for wi in range(workers):
                    ws = rdir / f"ws_{wi}"
                    stage_integrity_workspace(
                        ws,
                        large_file_mib=large_file_mib,
                        tree_files=tree_files,
                        tree_out_files=tree_out_files,
                    )
                    workspaces.append(ws)

                # 1a. Cold large-file stampede on empty shared CAS
                b_cold_large = _run_concurrent_batch(
                    anneal_bin=anneal_bin,
                    workspaces=workspaces,
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    target=LARGE_TARGET,
                )
                _emit_batch(
                    role=role,
                    anneal_bin=anneal_bin,
                    mode_label="default",
                    scenario="concurrent_cold_large",
                    target=LARGE_TARGET,
                    workers=workers,
                    round_idx=round_idx,
                    workspaces=workspaces,
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    batch=b_cold_large,
                    control_fn=lambda _wid, c=controls: c["large_base"],
                    expected_unit_actions=LARGE_EXPECTED_ACTIONS,
                    exec_check_fn=lambda b: (
                        b["total_executed"] >= LARGE_EXPECTED_ACTIONS
                        and (b["total_executed"] + b["total_local_hits"])
                        == workers * LARGE_EXPECTED_ACTIONS
                    ),
                )

                # 1b. Warm large-file hits on shared CAS
                b_warm_large = _run_concurrent_batch(
                    anneal_bin=anneal_bin,
                    workspaces=workspaces,
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    target=LARGE_TARGET,
                )
                _emit_batch(
                    role=role,
                    anneal_bin=anneal_bin,
                    mode_label="default",
                    scenario="concurrent_warm_large",
                    target=LARGE_TARGET,
                    workers=workers,
                    round_idx=round_idx,
                    workspaces=workspaces,
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    batch=b_warm_large,
                    control_fn=lambda _wid, c=controls: c["large_base"],
                    expected_unit_actions=LARGE_EXPECTED_ACTIONS,
                    exec_check_fn=lambda b: (
                        b["total_executed"] == 0
                        and b["total_local_hits"] == workers * LARGE_EXPECTED_ACTIONS
                    ),
                )

                # 1c. Cold many-file directory tree stampede
                b_cold_tree = _run_concurrent_batch(
                    anneal_bin=anneal_bin,
                    workspaces=workspaces,
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    target=TREE_TARGET,
                )
                _emit_batch(
                    role=role,
                    anneal_bin=anneal_bin,
                    mode_label="default",
                    scenario="concurrent_cold_tree",
                    target=TREE_TARGET,
                    workers=workers,
                    round_idx=round_idx,
                    workspaces=workspaces,
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    batch=b_cold_tree,
                    control_fn=lambda _wid, c=controls: c["tree_base"],
                    expected_unit_actions=TREE_EXPECTED_ACTIONS,
                    exec_check_fn=lambda b: (
                        b["total_executed"] >= TREE_EXPECTED_ACTIONS
                        and (b["total_executed"] + b["total_local_hits"])
                        == workers * TREE_EXPECTED_ACTIONS
                    ),
                )

                # 1d. Warm many-file directory tree hits on shared CAS
                b_warm_tree = _run_concurrent_batch(
                    anneal_bin=anneal_bin,
                    workspaces=workspaces,
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    target=TREE_TARGET,
                )
                _emit_batch(
                    role=role,
                    anneal_bin=anneal_bin,
                    mode_label="default",
                    scenario="concurrent_warm_tree",
                    target=TREE_TARGET,
                    workers=workers,
                    round_idx=round_idx,
                    workspaces=workspaces,
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    batch=b_warm_tree,
                    control_fn=lambda _wid, c=controls: c["tree_base"],
                    expected_unit_actions=TREE_EXPECTED_ACTIONS,
                    exec_check_fn=lambda b: (
                        b["total_executed"] == 0
                        and b["total_local_hits"] == workers * TREE_EXPECTED_ACTIONS
                    ),
                )

                # 1e. Concurrent disjoint shard edits sharing large blobs + 1024-file tree
                _run_anneal_build(
                    anneal_bin=anneal_bin,
                    ws=workspaces[0],
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    target=MIXED_TARGET,
                )
                for wi, ws in enumerate(workspaces):
                    apply_shard_edit(ws, shard_idx=wi, revision=10 + wi)
                b_disjoint = _run_concurrent_batch(
                    anneal_bin=anneal_bin,
                    workspaces=workspaces,
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    target=MIXED_TARGET,
                )
                _emit_batch(
                    role=role,
                    anneal_bin=anneal_bin,
                    mode_label="default",
                    scenario="concurrent_disjoint_mixed",
                    target=MIXED_TARGET,
                    workers=workers,
                    round_idx=round_idx,
                    workspaces=workspaces,
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    batch=b_disjoint,
                    control_fn=lambda wid, c=controls: c[f"mixed_disjoint_{wid}"],
                    expected_unit_actions=MIXED_DISJOINT_EXECUTED,
                    exec_check_fn=lambda b: (
                        b["total_executed"] == workers * MIXED_DISJOINT_EXECUTED
                        and b["total_local_hits"] == workers * MIXED_DISJOINT_HITS
                    ),
                )

                shutil.rmtree(rdir, ignore_errors=True)

    # 2. Strict validated concurrent warm checks (when supported)
    strict_bins = [
        (role, abin)
        for role, abin in binaries
        if ((preflights[role].get("capabilities") or {}).get("local_assurance_validated") or {}).get(
            "status"
        )
        == "supported"
    ]
    if strict_bins:
        for workers in workers_list:
            # Stage & validate once per (role, workers), then interleave warm rounds
            staged_strict: dict[str, tuple[Path, list[Path], Path, Path]] = {}
            for role, anneal_bin in strict_bins:
                sdir = croot / f"strict-{role}-w{workers}"
                store_dir = sdir / "shared-store"
                tmpdir = sdir / "tmp"
                tmpdir.mkdir(parents=True, exist_ok=True)
                workspaces = []
                for wi in range(workers):
                    ws = sdir / f"ws_{wi}"
                    stage_integrity_workspace(
                        ws,
                        large_file_mib=large_file_mib,
                        tree_files=tree_files,
                        tree_out_files=tree_out_files,
                    )
                    workspaces.append(ws)
                for target, expected in (
                    (LARGE_TARGET, LARGE_EXPECTED_ACTIONS),
                    (TREE_TARGET, TREE_EXPECTED_ACTIONS),
                ):
                    records.append(
                        _validate_target(
                            role=role,
                            anneal_bin=anneal_bin,
                            ws=workspaces[0],
                            store_dir=store_dir,
                            tmpdir=tmpdir,
                            target=target,
                            expected_attested=expected,
                            repo_root=repo_root,
                        )
                    )
                    _run_anneal_build(
                        anneal_bin=anneal_bin,
                        ws=workspaces[0],
                        store_dir=store_dir,
                        tmpdir=tmpdir,
                        target=target,
                        extra_global_flags=["--local-assurance", "validated"],
                    )
                staged_strict[role] = (sdir, workspaces, store_dir, tmpdir)

            for round_idx in range(1, rounds + 1):
                for role, anneal_bin in interleaved_binaries(strict_bins, round_idx):
                    _sdir, workspaces, store_dir, tmpdir = staged_strict[role]
                    controls = controls_by_role[role]
                    flags = ["--local-assurance", "validated"]
                    b_wl = _run_concurrent_batch(
                        anneal_bin=anneal_bin,
                        workspaces=workspaces,
                        store_dir=store_dir,
                        tmpdir=tmpdir,
                        target=LARGE_TARGET,
                        extra_global_flags=flags,
                    )
                    _emit_batch(
                        role=role,
                        anneal_bin=anneal_bin,
                        mode_label="strict_validated",
                        scenario="concurrent_warm_large",
                        target=LARGE_TARGET,
                        workers=workers,
                        round_idx=round_idx,
                        workspaces=workspaces,
                        store_dir=store_dir,
                        tmpdir=tmpdir,
                        batch=b_wl,
                        control_fn=lambda _wid, c=controls: c["large_base"],
                        expected_unit_actions=LARGE_EXPECTED_ACTIONS,
                        exec_check_fn=lambda b: (
                            b["total_executed"] == 0
                            and b["total_local_hits"] == workers * LARGE_EXPECTED_ACTIONS
                        ),
                    )
                    b_wt = _run_concurrent_batch(
                        anneal_bin=anneal_bin,
                        workspaces=workspaces,
                        store_dir=store_dir,
                        tmpdir=tmpdir,
                        target=TREE_TARGET,
                        extra_global_flags=flags,
                    )
                    _emit_batch(
                        role=role,
                        anneal_bin=anneal_bin,
                        mode_label="strict_validated",
                        scenario="concurrent_warm_tree",
                        target=TREE_TARGET,
                        workers=workers,
                        round_idx=round_idx,
                        workspaces=workspaces,
                        store_dir=store_dir,
                        tmpdir=tmpdir,
                        batch=b_wt,
                        control_fn=lambda _wid, c=controls: c["tree_base"],
                        expected_unit_actions=TREE_EXPECTED_ACTIONS,
                        exec_check_fn=lambda b: (
                            b["total_executed"] == 0
                            and b["total_local_hits"] == workers * TREE_EXPECTED_ACTIONS
                        ),
                    )

            for sdir, _ws, _st, _tmp in staged_strict.values():
                shutil.rmtree(sdir, ignore_errors=True)

    shutil.rmtree(croot, ignore_errors=True)
    return records


def _classify_corruption_recovery(
    *,
    anneal_bin: Path,
    consumer_ws: Path,
    store_dir: Path,
    tmpdir: Path,
    target: str,
    extra_flags: list[str],
    tampered_blob: Path,
    old_sha: str,
    corrupted_sha: str,
    expected_control_digests: dict[str, str],
    expected_warm_hits: int,
    large_file_mib: int,
    tree_files: int,
    tree_out_files: int,
    workspace_mutator: Any = None,
) -> dict[str, Any]:
    """Run build against tampered CAS, measure detection, and verify recovery path."""
    b1 = _run_anneal_build(
        anneal_bin=anneal_bin,
        ws=consumer_ws,
        store_dir=store_dir,
        tmpdir=tmpdir,
        target=target,
        extra_global_flags=extra_flags,
    )
    blob_sha_after_1 = sha256_file(tampered_blob) if tampered_blob.is_file() else None
    v1 = (
        verify_target_outputs_deep(
            anneal_bin=anneal_bin,
            ws=consumer_ws,
            store_dir=store_dir,
            tmpdir=tmpdir,
            target=target,
            control_digests=expected_control_digests,
        )
        if b1["ok"]
        else {"matched": False, "map_matched": False, "disk_blobs_ok": False}
    )

    # Case 1: Build succeeded, but either served unverified corrupted blob or produced poisoned output!
    if b1["ok"] and (not v1["matched"] or blob_sha_after_1 == corrupted_sha):
        return {
            "outcome": "silent_corruption",
            "detected": False,
            "served_corrupted_hit": True,
            "auto_recovered": False,
            "in_place_recovery_succeeded": False,
            "required_clean_store": True,
            "attempt1_ok": True,
            "attempt1_rc": b1["returncode"],
            "attempt1_elapsed_ms": b1["elapsed_ms"],
            "attempt1_executed": b1["executed"],
            "attempt1_local_hits": b1["local_hits"],
            "attempt1_outputs_matched": v1["matched"],
            "attempt1_map_matched": v1["map_matched"],
            "attempt1_disk_blobs_ok": v1["disk_blobs_ok"],
            "post_attempt1_blob_sha_prefix": blob_sha_after_1[:16] if blob_sha_after_1 else None,
            "recovery_elapsed_ms": None,
            "post_recovery_warm_ok": False,
            "post_recovery_verified": False,
            "diagnostic": b1["stderr_head"],
        }

    # Case 2: Build succeeded AND deep CAS verification matched fresh control AND blob repaired!
    if b1["ok"] and v1["matched"] and blob_sha_after_1 == old_sha:
        # Confirm post-recovery warm build hits cleanly with zero execution (unless sample 100%)
        warm = _run_anneal_build(
            anneal_bin=anneal_bin,
            ws=consumer_ws,
            store_dir=store_dir,
            tmpdir=tmpdir,
            target=target,
            extra_global_flags=extra_flags,
        )
        v_warm = verify_target_outputs_deep(
            anneal_bin=anneal_bin,
            ws=consumer_ws,
            store_dir=store_dir,
            tmpdir=tmpdir,
            target=target,
            control_digests=expected_control_digests,
        )
        return {
            "outcome": "auto_recovered_in_place",
            "detected": True,
            "served_corrupted_hit": False,
            "auto_recovered": True,
            "in_place_recovery_succeeded": True,
            "required_clean_store": False,
            "attempt1_ok": True,
            "attempt1_rc": b1["returncode"],
            "attempt1_elapsed_ms": b1["elapsed_ms"],
            "attempt1_executed": b1["executed"],
            "attempt1_local_hits": b1["local_hits"],
            "attempt1_outputs_matched": True,
            "attempt1_map_matched": True,
            "attempt1_disk_blobs_ok": True,
            "post_attempt1_blob_sha_prefix": blob_sha_after_1[:16],
            "recovery_elapsed_ms": b1["elapsed_ms"],
            "post_recovery_warm_ok": warm["ok"] and v_warm["matched"],
            "post_recovery_warm_elapsed_ms": warm["elapsed_ms"],
            "post_recovery_warm_executed": warm["executed"],
            "post_recovery_warm_hits": warm["local_hits"],
            "post_recovery_verified": v_warm["matched"],
            "diagnostic": b1["stderr_head"],
        }

    # Case 3: Failed closed cleanly -> test retry on same store, else clean-store recovery
    b2 = _run_anneal_build(
        anneal_bin=anneal_bin,
        ws=consumer_ws,
        store_dir=store_dir,
        tmpdir=tmpdir,
        target=target,
        extra_global_flags=extra_flags,
    )
    blob_sha_after_2 = sha256_file(tampered_blob) if tampered_blob.is_file() else None
    v2 = (
        verify_target_outputs_deep(
            anneal_bin=anneal_bin,
            ws=consumer_ws,
            store_dir=store_dir,
            tmpdir=tmpdir,
            target=target,
            control_digests=expected_control_digests,
        )
        if b2["ok"]
        else {"matched": False, "map_matched": False, "disk_blobs_ok": False}
    )
    if b2["ok"] and v2["matched"] and blob_sha_after_2 == old_sha:
        return {
            "outcome": "recovered_on_retry",
            "detected": True,
            "served_corrupted_hit": False,
            "auto_recovered": False,
            "in_place_recovery_succeeded": True,
            "required_clean_store": False,
            "attempt1_ok": False,
            "attempt1_rc": b1["returncode"],
            "attempt1_elapsed_ms": b1["elapsed_ms"],
            "attempt1_executed": b1["executed"],
            "attempt1_local_hits": b1["local_hits"],
            "attempt1_outputs_matched": False,
            "attempt1_map_matched": False,
            "attempt1_disk_blobs_ok": False,
            "post_attempt1_blob_sha_prefix": blob_sha_after_1[:16] if blob_sha_after_1 else None,
            "attempt2_ok": True,
            "attempt2_elapsed_ms": b2["elapsed_ms"],
            "recovery_elapsed_ms": round(b1["elapsed_ms"] + b2["elapsed_ms"], 2),
            "post_recovery_warm_ok": True,
            "post_recovery_verified": True,
            "diagnostic": b1["stderr_head"],
        }

    # Measure clean-store rebuild recovery time
    clean_dir = tmpdir.parent / "clean_recovery"
    clean_ws = clean_dir / "ws"
    clean_store = clean_dir / "store"
    stage_integrity_workspace(
        clean_ws,
        large_file_mib=large_file_mib,
        tree_files=tree_files,
        tree_out_files=tree_out_files,
    )
    if workspace_mutator is not None:
        workspace_mutator(clean_ws)
    b_clean = _run_anneal_build(
        anneal_bin=anneal_bin,
        ws=clean_ws,
        store_dir=clean_store,
        tmpdir=tmpdir,
        target=target,
        extra_global_flags=extra_flags,
    )
    v_clean = verify_target_outputs_deep(
        anneal_bin=anneal_bin,
        ws=clean_ws,
        store_dir=clean_store,
        tmpdir=tmpdir,
        target=target,
        control_digests=expected_control_digests,
    )
    shutil.rmtree(clean_dir, ignore_errors=True)
    return {
        "outcome": "failed_closed_clean_store_required",
        "detected": True,
        "served_corrupted_hit": False,
        "auto_recovered": False,
        "in_place_recovery_succeeded": False,
        "required_clean_store": True,
        "attempt1_ok": False,
        "attempt1_rc": b1["returncode"],
        "attempt1_elapsed_ms": b1["elapsed_ms"],
        "attempt1_executed": b1["executed"],
        "attempt1_local_hits": b1["local_hits"],
        "attempt1_outputs_matched": False,
        "attempt1_map_matched": False,
        "attempt1_disk_blobs_ok": False,
        "post_attempt1_blob_sha_prefix": blob_sha_after_1[:16] if blob_sha_after_1 else None,
        "attempt2_ok": b2["ok"],
        "attempt2_rc": b2["returncode"],
        "clean_store_recovery_ok": b_clean["ok"] and v_clean["matched"],
        "recovery_elapsed_ms": round(b1["elapsed_ms"] + b_clean["elapsed_ms"], 2),
        "post_recovery_warm_ok": False,
        "post_recovery_verified": b_clean["ok"] and v_clean["matched"],
        "diagnostic": b1["stderr_head"],
    }


def run_corruption_recovery_suite(
    *,
    binaries: list[tuple[str, Path]],
    preflights: dict[str, dict[str, Any]],
    controls_by_role: dict[str, dict[str, dict[str, Any]]],
    repo_root: Path,
    scratch_root: Path,
    max_scratch_bytes: int,
    large_file_mib: int,
    tree_files: int,
    tree_out_files: int,
    concurrent_workers: int = 3,
) -> list[dict[str, Any]]:
    """Run targeted size-preserving 1-byte CAS corruption & recovery probes."""
    records: list[dict[str, Any]] = []
    croot = scratch_root / "corruption"
    croot.mkdir(parents=True, exist_ok=True)
    conc_w = max(1, min(concurrent_workers, MAX_ALLOWED_WORKERS))

    for role, anneal_bin in binaries:
        controls = controls_by_role[role]
        caps = preflights[role].get("capabilities") or {}
        modes: list[tuple[str, list[str], bool]] = [("default", [], True)]
        strict_ok = (caps.get("local_assurance_validated") or {}).get("status") == "supported"
        sample_ok = (caps.get("cache_sample_percent") or {}).get("status") == "supported"
        modes.append(("strict_validated", ["--local-assurance", "validated"], strict_ok))
        modes.append(("sample_100", ["--cache-sample-percent", "100"], sample_ok))

        for mode_name, extra_flags, is_supported in modes:
            if not is_supported:
                for probe_name in (
                    "corrupt_large_output_blob",
                    "corrupt_large_input_blob",
                    "corrupt_tree_output_member_blob",
                    "corrupt_tree_input_member_blob",
                    "corrupt_tree_manifest_blob",
                ):
                    records.append(
                        sanitize_obj(
                            {
                                "record_type": "corruption_probe",
                                "role": role,
                                "mode": mode_name,
                                "probe": probe_name,
                                "status": "unsupported",
                                "outcome": "unsupported",
                                "reason": f"mode {mode_name} unsupported by binary",
                            },
                            repo_root,
                        )
                    )
                continue

            # Helper to run one single-worker corruption probe
            def _run_probe(
                probe_name: str,
                seed_target: str,
                seed_expected_actions: int,
                query_target: str,
                locate_blob_fn: Any,
                build_target: str,
                control_key: str,
                expected_warm_hits: int,
                consumer_mutator: Any = None,
                flip_offset: int | None = None,
            ) -> None:
                pdir = croot / f"{role}-{mode_name}-{probe_name}"
                seed_ws = pdir / "seed_ws"
                consumer_ws = pdir / "consumer_ws"
                store_dir = pdir / "store"
                tmpdir = pdir / "tmp"
                tmpdir.mkdir(parents=True, exist_ok=True)

                stage_integrity_workspace(
                    seed_ws,
                    large_file_mib=large_file_mib,
                    tree_files=tree_files,
                    tree_out_files=tree_out_files,
                )
                stage_integrity_workspace(
                    consumer_ws,
                    large_file_mib=large_file_mib,
                    tree_files=tree_files,
                    tree_out_files=tree_out_files,
                )
                if consumer_mutator is not None:
                    consumer_mutator(consumer_ws)

                if mode_name == "strict_validated":
                    _validate_target(
                        role=role,
                        anneal_bin=anneal_bin,
                        ws=seed_ws,
                        store_dir=store_dir,
                        tmpdir=tmpdir,
                        target=seed_target,
                        expected_attested=seed_expected_actions,
                        repo_root=repo_root,
                    )

                seed = _run_anneal_build(
                    anneal_bin=anneal_bin,
                    ws=seed_ws,
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    target=seed_target,
                    extra_global_flags=extra_flags if mode_name == "strict_validated" else [],
                )
                if not seed["ok"]:
                    raise RuntimeError(f"[{role}] Seed build failed for {probe_name}: {seed['stderr_head']}")

                # Ensure query_target is built if distinct from seed_target (already built as dep, query outputs)
                if query_target != seed_target:
                    _run_anneal_build(
                        anneal_bin=anneal_bin,
                        ws=seed_ws,
                        store_dir=store_dir,
                        tmpdir=tmpdir,
                        target=query_target,
                        extra_global_flags=extra_flags if mode_name == "strict_validated" else [],
                    )

                detailed = query_target_outputs_detailed(
                    anneal_bin=anneal_bin,
                    ws=seed_ws,
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    target=query_target,
                )
                tampered_blob, target_desc = locate_blob_fn(store_dir, detailed)
                old_sha, new_sha = flip_one_byte_preserving_size(tampered_blob, offset=flip_offset)

                result = _classify_corruption_recovery(
                    anneal_bin=anneal_bin,
                    consumer_ws=consumer_ws,
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    target=build_target,
                    extra_flags=extra_flags,
                    tampered_blob=tampered_blob,
                    old_sha=old_sha,
                    corrupted_sha=new_sha,
                    expected_control_digests=controls[control_key]["outputs"],
                    expected_warm_hits=expected_warm_hits,
                    large_file_mib=large_file_mib,
                    tree_files=tree_files,
                    tree_out_files=tree_out_files,
                    workspace_mutator=consumer_mutator,
                )
                scratch_bytes = check_scratch_budget(scratch_root, max_scratch_bytes)
                records.append(
                    sanitize_obj(
                        {
                            "record_type": "corruption_probe",
                            "role": role,
                            "mode": mode_name,
                            "probe": probe_name,
                            "status": "measured",
                            "target": build_target,
                            "tampered_artifact": target_desc,
                            "old_sha_prefix": old_sha[:16],
                            "corrupted_sha_prefix": new_sha[:16],
                            "scratch_bytes": scratch_bytes,
                            **result,
                        },
                        repo_root,
                    )
                )
                shutil.rmtree(pdir, ignore_errors=True)

            # 1. Corrupt 24 MiB large_out.bin output blob (warm hit path)
            _run_probe(
                probe_name="corrupt_large_output_blob",
                seed_target=LARGE_TARGET,
                seed_expected_actions=LARGE_EXPECTED_ACTIONS,
                query_target=LARGE_TARGET,
                locate_blob_fn=lambda st, outs: (
                    cas_blob_path(st, next(o["digest"] for o in outs if o["path"] == "large_out.bin")),
                    "large_out.bin",
                ),
                build_target=LARGE_TARGET,
                control_key="large_base",
                expected_warm_hits=LARGE_EXPECTED_ACTIONS,
            )

            # 2. Corrupt 24 MiB upstream large_a.bin input blob + leaf edit forcing rebuild
            _run_probe(
                probe_name="corrupt_large_input_blob",
                seed_target=LARGE_TARGET,
                seed_expected_actions=LARGE_EXPECTED_ACTIONS,
                query_target="//:large_a",
                locate_blob_fn=lambda st, outs: (
                    cas_blob_path(st, next(o["digest"] for o in outs if o["path"] == "large_a.bin")),
                    "large_a.bin (upstream input)",
                ),
                build_target=LARGE_TARGET,
                control_key="large_edit",
                expected_warm_hits=LARGE_EXPECTED_ACTIONS,
                consumer_mutator=lambda ws: apply_large_leaf_edit(ws, revision=1),
            )

            # 3. Corrupt 1 member file blob inside output tree `processed/` (warm hit path)
            def _pick_tree_member(tree_path: str) -> Any:
                def _finder(st: Path, outs: list[dict[str, Any]]) -> tuple[Path, str]:
                    tree_digest = next(o["digest"] for o in outs if o["path"] == tree_path)
                    entries = decode_tree_manifest(cas_blob_path(st, tree_digest).read_bytes())
                    file_entries = [e for e in entries if e["kind"] == "file"]
                    chosen = file_entries[len(file_entries) // 2]
                    return cas_blob_path(st, chosen["digest"]), f"{tree_path}/{chosen['path']}"

                return _finder

            _run_probe(
                probe_name="corrupt_tree_output_member_blob",
                seed_target=TREE_TARGET,
                seed_expected_actions=TREE_EXPECTED_ACTIONS,
                query_target=TREE_TARGET,
                locate_blob_fn=_pick_tree_member("processed"),
                build_target=TREE_TARGET,
                control_key="tree_base",
                expected_warm_hits=TREE_EXPECTED_ACTIONS,
            )

            # 4. Corrupt 1 member file blob inside 1024-file upstream `assets/` tree + leaf edit
            _run_probe(
                probe_name="corrupt_tree_input_member_blob",
                seed_target=TREE_TARGET,
                seed_expected_actions=TREE_EXPECTED_ACTIONS,
                query_target="//:asset_tree",
                locate_blob_fn=_pick_tree_member("assets"),
                build_target=TREE_TARGET,
                control_key="tree_edit",
                expected_warm_hits=TREE_EXPECTED_ACTIONS,
                consumer_mutator=lambda ws: apply_tree_leaf_edit(ws, revision=1),
            )

            # 5. Corrupt canonical tree manifest blob itself (`processed` manifest)
            _run_probe(
                probe_name="corrupt_tree_manifest_blob",
                seed_target=TREE_TARGET,
                seed_expected_actions=TREE_EXPECTED_ACTIONS,
                query_target=TREE_TARGET,
                locate_blob_fn=lambda st, outs: (
                    cas_blob_path(st, next(o["digest"] for o in outs if o["path"] == "processed")),
                    "processed (tree manifest)",
                ),
                build_target=TREE_TARGET,
                control_key="tree_base",
                expected_warm_hits=TREE_EXPECTED_ACTIONS,
            )

        # 6. Concurrent corruption recovery probe (3 agents simultaneously hitting corrupted shared CAS)
        for mode_name, extra_flags, is_supported in (
            ("default", [], True),
            ("strict_validated", ["--local-assurance", "validated"], strict_ok),
        ):
            if not is_supported:
                records.append(
                    sanitize_obj(
                        {
                            "record_type": "corruption_probe",
                            "role": role,
                            "mode": mode_name,
                            "probe": "corrupt_concurrent_large",
                            "status": "unsupported",
                            "outcome": "unsupported",
                            "workers": conc_w,
                            "reason": f"mode {mode_name} unsupported by binary",
                        },
                        repo_root,
                    )
                )
                continue

            pdir = croot / f"{role}-{mode_name}-concurrent-large"
            seed_ws = pdir / "seed_ws"
            store_dir = pdir / "store"
            tmpdir = pdir / "tmp"
            tmpdir.mkdir(parents=True, exist_ok=True)
            stage_integrity_workspace(
                seed_ws,
                large_file_mib=large_file_mib,
                tree_files=tree_files,
                tree_out_files=tree_out_files,
            )
            if mode_name == "strict_validated":
                _validate_target(
                    role=role,
                    anneal_bin=anneal_bin,
                    ws=seed_ws,
                    store_dir=store_dir,
                    tmpdir=tmpdir,
                    target=LARGE_TARGET,
                    expected_attested=LARGE_EXPECTED_ACTIONS,
                    repo_root=repo_root,
                )
            _run_anneal_build(
                anneal_bin=anneal_bin,
                ws=seed_ws,
                store_dir=store_dir,
                tmpdir=tmpdir,
                target=LARGE_TARGET,
                extra_global_flags=extra_flags,
            )
            detailed = query_target_outputs_detailed(
                anneal_bin=anneal_bin,
                ws=seed_ws,
                store_dir=store_dir,
                tmpdir=tmpdir,
                target=LARGE_TARGET,
            )
            tampered_blob = cas_blob_path(
                store_dir, next(o["digest"] for o in detailed if o["path"] == "large_out.bin")
            )
            old_sha, new_sha = flip_one_byte_preserving_size(tampered_blob)

            workspaces = []
            for wi in range(conc_w):
                ws = pdir / f"consumer_{wi}"
                stage_integrity_workspace(
                    ws,
                    large_file_mib=large_file_mib,
                    tree_files=tree_files,
                    tree_out_files=tree_out_files,
                )
                workspaces.append(ws)

            batch = _run_concurrent_batch(
                anneal_bin=anneal_bin,
                workspaces=workspaces,
                store_dir=store_dir,
                tmpdir=tmpdir,
                target=LARGE_TARGET,
                extra_global_flags=extra_flags,
            )
            blob_sha_after = sha256_file(tampered_blob) if tampered_blob.is_file() else None
            verified_workers = 0
            silent_corrupt_workers = 0
            for wr in batch["worker_results"]:
                wid = wr["worker_id"]
                if wr["ok"]:
                    v = verify_target_outputs_deep(
                        anneal_bin=anneal_bin,
                        ws=workspaces[wid],
                        store_dir=store_dir,
                        tmpdir=tmpdir,
                        target=LARGE_TARGET,
                        control_digests=controls["large_base"]["outputs"],
                    )
                    if v["matched"] and blob_sha_after == old_sha:
                        verified_workers += 1
                    else:
                        silent_corrupt_workers += 1

            if silent_corrupt_workers > 0:
                outcome = "silent_corruption"
                detected = False
            elif batch["all_ok"] and verified_workers == conc_w and blob_sha_after == old_sha:
                outcome = "auto_recovered_in_place"
                detected = True
            elif batch["failed_workers"] == conc_w:
                outcome = "failed_closed_clean_store_required"
                detected = True
            else:
                outcome = "partial_recovery"
                detected = True

            scratch_bytes = check_scratch_budget(scratch_root, max_scratch_bytes)
            records.append(
                sanitize_obj(
                    {
                        "record_type": "corruption_probe",
                        "role": role,
                        "mode": mode_name,
                        "probe": "corrupt_concurrent_large",
                        "status": "measured",
                        "target": LARGE_TARGET,
                        "tampered_artifact": "large_out.bin",
                        "workers": conc_w,
                        "old_sha_prefix": old_sha[:16],
                        "corrupted_sha_prefix": new_sha[:16],
                        "post_attempt1_blob_sha_prefix": blob_sha_after[:16] if blob_sha_after else None,
                        "outcome": outcome,
                        "detected": detected,
                        "served_corrupted_hit": silent_corrupt_workers > 0,
                        "auto_recovered": outcome == "auto_recovered_in_place",
                        "all_ok": batch["all_ok"],
                        "failed_workers": batch["failed_workers"],
                        "verified_workers": verified_workers,
                        "silent_corrupt_workers": silent_corrupt_workers,
                        "attempt1_elapsed_ms": batch["makespan_ms"],
                        "total_executed": batch["total_executed"],
                        "total_local_hits": batch["total_local_hits"],
                        "scratch_bytes": scratch_bytes,
                    },
                    repo_root,
                )
            )
            shutil.rmtree(pdir, ignore_errors=True)

    shutil.rmtree(croot, ignore_errors=True)
    return records
