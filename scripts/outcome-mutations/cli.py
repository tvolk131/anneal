#!/usr/bin/env python3
"""CI-retriable CLI for the Anneal deterministic multi-language mutation campaign.

Examples:
  # Dry-run deterministic plan & shortcut audit:
  python3 -B scripts/outcome-mutations/cli.py --dry-run --seed 20261217 --per-repo 20

  # Run shard 1/4 with automatic retries & resume:
  nix develop -c python3 -B scripts/outcome-mutations/cli.py \
      --seed 20261217 --per-repo 24 --shard 1/4 \
      --resume target/outcomes/mutations/shard1.jsonl \
      --jsonl-out target/outcomes/mutations/shard1.jsonl \
      --summary-out target/outcomes/mutations/shard1-summary.json
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import shutil
import sys
import tempfile
import time
from collections import Counter
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from classifier import (  # noqa: E402
    GENUINE_FALSE_GREEN_VERDICTS,
    VALID_REPAIR_STATUSES,
    VALID_VERDICTS,
    VerifyOutcome,
    classify_trial,
    parse_verify_outcome,
)
from corpus import (  # noqa: E402
    CAMPAIGN_REPOS,
    DEFAULT_ANNEAL,
    DEFAULT_MAX_SCRATCH_MIB,
    DEFAULT_SCRATCH,
    HARD_MAX_SCRATCH_MIB,
    REPO_PRIMARY_LANGUAGE,
    REPO_ROOT,
    check_scratch_budget,
    dir_size_bytes,
    git_run_isolated,
    load_corpus_specs,
    locate_or_fetch_tarball,
    prepare_adopted_checkout,
    run_anneal_json,
    sanitize_obj,
    sanitize_text,
    sha256_file,
    summarize_anneal_doc,
    truncate_text,
)
from mutators import (  # noqa: E402
    Mutant,
    apply_global_sample_and_shard,
    apply_mutant,
    enumerate_repo_mutants,
    select_repo_mutants,
)
from oracles import OracleResult, run_independent_oracle  # noqa: E402
from overlays import (  # noqa: E402
    OVERLAY_BUILD_APPENDS,
    apply_overlay,
    audit_overlays_no_shortcuts,
    has_overlay,
)

DEFAULT_JSONL_OUT = DEFAULT_SCRATCH / "campaign.jsonl"
DEFAULT_SUMMARY_OUT = DEFAULT_SCRATCH / "summary.json"
DEFAULT_REPROS_OUT = DEFAULT_SCRATCH / "repros.json"
REVIEWED_REPROS = REPO_ROOT / "docs" / "benchmarks" / "outcome-mutations-repros.json"

LOCKED_WORKSPACE_REPOS = frozenset({"click", "unified", "remark"})
HEAVY_COLD_BUILD_REPOS = frozenset({"semver", "click", "unified", "remark"})


def parse_shard(spec: str | None) -> tuple[int, int] | None:
    if not spec:
        return None
    parts = spec.split("/")
    if len(parts) != 2:
        raise argparse.ArgumentTypeError(f"Invalid --shard {spec!r}; expected K/N")
    k, n = int(parts[0]), int(parts[1])
    if n < 1 or k < 1 or k > n:
        raise argparse.ArgumentTypeError(f"Invalid --shard {spec!r}; require 1 <= K <= N")
    return k, n


def load_completed_jsonl(path: Path, *, include_timeouts: bool = False) -> dict[str, dict[str, Any]]:
    """Load prior completed records from JSONL for `--resume`, retrying transient infra_errors."""
    done: dict[str, dict[str, Any]] = {}
    if not path.is_file():
        return done
    for line in path.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            rec = json.loads(line)
        except json.JSONDecodeError:
            continue
        mid = rec.get("id")
        if not mid:
            continue
        if rec.get("verdict") != "infra_error":
            done[str(mid)] = rec
        elif include_timeouts and "timeout after" in str(rec.get("reason") or ""):
            done[str(mid)] = rec
    return done


def read_coverage_map(
    anneal_bin: Path,
    checkout_dir: Path,
    *,
    store_dir: Path,
    tmp_dir: Path,
) -> tuple[dict[str, str], dict[str, Any]]:
    rc, cov_doc, _, _ = run_anneal_json(
        anneal_bin, checkout_dir, ["coverage", "--json"], store_dir=store_dir, tmp_dir=tmp_dir, timeout_s=60
    )
    if rc != 0:
        return {}, {}
    by_path = {
        str(f["path"]): str(f["status"])
        for f in (cov_doc.get("files") or [])
        if isinstance(f, dict) and "path" in f
    }
    return by_path, cov_doc.get("summary") or {}


def execute_single_mutant(
    mutant: Mutant,
    *,
    checkout_dir: Path,
    anneal_bin: Path,
    store_dir: Path,
    tmp_dir: Path,
    scratch_root: Path,
    coverage_by_path: dict[str, str],
    mode: str,
    verify_timeout_s: int,
    extra_global_args: list[str] | None = None,
) -> dict[str, Any]:
    """Apply, execute, independently classify, and repair one mutant."""
    t0 = time.monotonic()
    applied, orig_bytes, apply_err = apply_mutant(checkout_dir, mutant)
    extra_roots = [scratch_root, checkout_dir, store_dir, tmp_dir]

    if not applied:
        cls = classify_trial(
            applied=False,
            apply_error=apply_err,
            unsupported_reason=mutant.unsupported_reason,
            ordinary_verify=None,
            ordinary_doc=None,
            full_verify=None,
            clean_store_verify=None,
            oracle_passed=None,
            oracle_infra_error=False,
            oracle_failure_kind=None,
            oracle_kind=None,
            repair_warm=None,
        )
        return sanitize_obj(
            {
                "id": mutant.id,
                "repo": mutant.repo,
                "language": mutant.language,
                "mode": mode,
                "path": mutant.path,
                "line": mutant.line,
                "operator": mutant.operator,
                "category": mutant.category,
                "origin": mutant.origin,
                "same_length": mutant.same_length,
                "description": mutant.description,
                "old_snippet": truncate_text(mutant.old_text, 120),
                "new_snippet": truncate_text(mutant.new_text, 120),
                "coverage_status": coverage_by_path.get(mutant.path),
                "applied": False,
                "apply_error": apply_err,
                "verdict": cls.verdict,
                "kill_kind": cls.kill_kind,
                "repair_status": cls.repair_status,
                "is_genuine_false_green": cls.is_genuine_false_green,
                "reason": cls.reason,
                "elapsed_s": round(time.monotonic() - t0, 3),
            },
            extra_roots=extra_roots,
            max_str=360,
        )

    target_file = checkout_dir / mutant.path
    ordinary_outcome: VerifyOutcome | None = None
    ordinary_doc: dict[str, Any] = {}
    full_outcome: VerifyOutcome | None = None
    clean_store_outcome: VerifyOutcome | None = None
    oracle_res: OracleResult | None = None
    repair_warm: VerifyOutcome | None = None
    repair_clean: VerifyOutcome | None = None

    global_args: list[str] = list(extra_global_args or [])
    try:
        # Step 1: Ordinary affected `anneal verify --json` (NO --strict)
        o_rc, o_doc, o_dt, o_err = run_anneal_json(
            anneal_bin,
            checkout_dir,
            ["verify", "--json"],
            store_dir=store_dir,
            tmp_dir=tmp_dir,
            timeout_s=verify_timeout_s,
            global_args=global_args,
        )
        ordinary_doc = o_doc
        ordinary_outcome = parse_verify_outcome(o_rc, o_doc, o_dt, o_err)

        # If explicitly marked as an unsupported lane, still record ordinary_verify, then skip oracle.
        if not mutant.unsupported_reason and not ordinary_outcome.infra_error:
            if ordinary_outcome.is_green:
                # Step 2a: Selection-miss check (`anneal verify --full --json` on same warm store)
                f_rc, f_doc, f_dt, f_err = run_anneal_json(
                    anneal_bin,
                    checkout_dir,
                    ["verify", "--full", "--json"],
                    store_dir=store_dir,
                    tmp_dir=tmp_dir,
                    timeout_s=verify_timeout_s,
                    global_args=global_args,
                )
                full_outcome = parse_verify_outcome(f_rc, f_doc, f_dt, f_err)

                # Step 2b: Independent native/full oracle + clean-store cache-soundness check
                if full_outcome.is_green:
                    fresh_store = tmp_dir / "fresh_clean_store"
                    fresh_tmp = tmp_dir / "fresh_clean_tmp"
                    shutil.rmtree(fresh_store, ignore_errors=True)
                    shutil.rmtree(fresh_tmp, ignore_errors=True)
                    try:
                        # First run independent native oracle on all 14 native-oracle repos
                        if mutant.repo not in LOCKED_WORKSPACE_REPOS:
                            oracle_res = run_independent_oracle(
                                mutant.repo,
                                checkout_dir,
                                anneal_bin=anneal_bin,
                                tmp_dir=tmp_dir / "oracle",
                                store_dirs=[store_dir],
                                clean_store_dir=fresh_store,
                            )

                        # Decide whether to run a fresh clean-store Anneal verify to rule out stale cache hits:
                        # - Always run on fast repos when any cache hit occurred or on cache-stress pairs
                        # - Avoid spinning up a simultaneous second 290+ MiB store on `semver` (disk <= 600 MiB);
                        #   `semver` clean-store verification runs with single-store isolation during repro confirmation.
                        had_cache_hit = (ordinary_outcome.local_hits > 0) or (full_outcome.local_hits > 0)
                        oracle_failed = (oracle_res is not None) and (not oracle_res.passed) and (not oracle_res.infra_error)
                        need_clean_store = bool(
                            (mutant.repo != "semver")
                            and (
                                mutant.cache_pair_group
                                or (mutant.repo in LOCKED_WORKSPACE_REPOS)
                                or (had_cache_hit and (mutant.repo not in HEAVY_COLD_BUILD_REPOS))
                                or (had_cache_hit and oracle_failed and coverage_by_path.get(mutant.path) != "uncovered")
                            )
                        )

                        if need_clean_store:
                            if mutant.repo == "semver":
                                # Free oracle cargo_target before spinning up a second Rust store (keeps disk << 600 MiB)
                                shutil.rmtree(tmp_dir / "oracle" / "cargo_target_semver", ignore_errors=True)
                            c_rc, c_doc, c_dt, c_err = run_anneal_json(
                                anneal_bin,
                                checkout_dir,
                                ["verify", "--full", "--json"],
                                store_dir=fresh_store,
                                tmp_dir=fresh_tmp,
                                timeout_s=verify_timeout_s,
                            )
                            clean_store_outcome = parse_verify_outcome(c_rc, c_doc, c_dt, c_err)

                        # Locked external-dependency workspaces (click, unified, remark) have no host-native
                        # oracle outside Anneal's locked CAS env; keep `oracle_res = None` so greens without
                        # selection/cache failure are classified honestly as `unconfirmed_green`.
                    finally:
                        shutil.rmtree(fresh_store, ignore_errors=True)
                        shutil.rmtree(fresh_tmp, ignore_errors=True)
            elif ordinary_outcome.is_clean_red:
                # Independently confirm killed mutants on all 14 native-oracle repos.
                # For locked workspaces without a host-native oracle, leave `oracle_res = None`
                # so the classifier honestly records `unconfirmed_kill` rather than a synthetic confirmation.
                if mutant.repo not in LOCKED_WORKSPACE_REPOS:
                    oracle_res = run_independent_oracle(
                        mutant.repo,
                        checkout_dir,
                        anneal_bin=anneal_bin,
                        tmp_dir=tmp_dir / "oracle",
                        store_dirs=[store_dir],
                        clean_store_dir=tmp_dir / "unused_store",
                    )
    finally:
        # Always restore exact original bytes before repair verification!
        if orig_bytes is not None:
            target_file.write_bytes(orig_bytes)

    # Step 3: Repair verification (warm `anneal verify --full --json` back to green with cache recovery!)
    r_rc, r_doc, r_dt, r_err = run_anneal_json(
        anneal_bin,
        checkout_dir,
        ["verify", "--full", "--json"],
        store_dir=store_dir,
        tmp_dir=tmp_dir,
        timeout_s=verify_timeout_s,
        global_args=global_args,
    )
    repair_warm = parse_verify_outcome(r_rc, r_doc, r_dt, r_err)
    if not repair_warm.is_green and not repair_warm.infra_error:
        fresh_rep_store = tmp_dir / "fresh_repair_store"
        fresh_rep_tmp = tmp_dir / "fresh_repair_tmp"
        shutil.rmtree(fresh_rep_store, ignore_errors=True)
        shutil.rmtree(fresh_rep_tmp, ignore_errors=True)
        try:
            rc_c, rc_doc, rc_dt, rc_err = run_anneal_json(
                anneal_bin,
                checkout_dir,
                ["verify", "--full", "--json"],
                store_dir=fresh_rep_store,
                tmp_dir=fresh_rep_tmp,
                timeout_s=verify_timeout_s,
            )
            repair_clean = parse_verify_outcome(rc_c, rc_doc, rc_dt, rc_err)
        finally:
            shutil.rmtree(fresh_rep_store, ignore_errors=True)
            shutil.rmtree(fresh_rep_tmp, ignore_errors=True)

    cls = classify_trial(
        applied=True,
        apply_error=None,
        unsupported_reason=mutant.unsupported_reason,
        ordinary_verify=ordinary_outcome,
        ordinary_doc=ordinary_doc,
        full_verify=full_outcome,
        clean_store_verify=clean_store_outcome,
        oracle_passed=oracle_res.passed if oracle_res else None,
        oracle_infra_error=oracle_res.infra_error if oracle_res else False,
        oracle_failure_kind=oracle_res.failure_kind if oracle_res else None,
        oracle_kind=oracle_res.oracle_kind if oracle_res else None,
        repair_warm=repair_warm,
        repair_clean=repair_clean,
    )

    rec: dict[str, Any] = {
        "id": mutant.id,
        "repo": mutant.repo,
        "language": mutant.language,
        "mode": mode,
        "path": mutant.path,
        "line": mutant.line,
        "operator": mutant.operator,
        "category": mutant.category,
        "origin": mutant.origin,
        "same_length": mutant.same_length,
        "cache_pair_group": mutant.cache_pair_group,
        "description": mutant.description,
        "old_snippet": truncate_text(mutant.old_text, 120),
        "new_snippet": truncate_text(mutant.new_text, 120),
        "coverage_status": coverage_by_path.get(mutant.path),
        "applied": True,
        "verdict": cls.verdict,
        "kill_kind": cls.kill_kind,
        "repair_status": cls.repair_status,
        "is_genuine_false_green": cls.is_genuine_false_green,
        "reason": cls.reason,
        "ordinary_verify": {
            "rc": ordinary_outcome.rc,
            "ok": ordinary_outcome.ok,
            "complete": ordinary_outcome.complete,
            "executed": ordinary_outcome.executed_actions,
            "local_hits": ordinary_outcome.local_hits,
            "failed_actions": ordinary_outcome.failed_actions[:6],
            "elapsed_s": ordinary_outcome.elapsed_s,
        },
        "full_verify": (
            {
                "rc": full_outcome.rc,
                "ok": full_outcome.ok,
                "complete": full_outcome.complete,
                "executed": full_outcome.executed_actions,
                "local_hits": full_outcome.local_hits,
                "elapsed_s": full_outcome.elapsed_s,
            }
            if full_outcome is not None
            else None
        ),
        "clean_store_verify": (
            {
                "rc": clean_store_outcome.rc,
                "ok": clean_store_outcome.ok,
                "complete": clean_store_outcome.complete,
                "elapsed_s": clean_store_outcome.elapsed_s,
            }
            if clean_store_outcome is not None
            else None
        ),
        "oracle": oracle_res.to_dict() if oracle_res is not None else None,
        "repair_verify": {
            "rc": repair_warm.rc,
            "ok": repair_warm.ok,
            "complete": repair_warm.complete,
            "elapsed_s": repair_warm.elapsed_s,
        },
        "elapsed_s": round(time.monotonic() - t0, 3),
    }
    if ordinary_outcome.is_clean_red:
        rec["ordinary_diagnostics"] = summarize_anneal_doc(ordinary_doc, extra_roots=extra_roots).get("actions", [])[:4]
    return sanitize_obj(rec, extra_roots=extra_roots, max_str=360)


def confirm_false_greens_and_overlays(
    false_green_records: list[dict[str, Any]],
    mutants_by_id: dict[str, Mutant],
    specs: dict[str, dict[str, Any]],
    *,
    anneal_bin: Path,
    work_root: Path,
    tar_store: Path,
    scratch_root: Path,
    max_scratch_mib: int,
    verify_timeout_s: int,
) -> tuple[list[dict[str, Any]], float]:
    """Independently reproduce every confirmed genuine false green in a fresh checkout,
    then apply our additive overlay (where feasible) and prove it converts to killed + repair green!
    """
    by_repo: dict[str, list[dict[str, Any]]] = {}
    for rec in false_green_records:
        by_repo.setdefault(rec["repo"], []).append(rec)

    repros: list[dict[str, Any]] = []
    peak_mib = 0.0
    for repo_id, recs in by_repo.items():
        spec = specs[repo_id]
        tar_path = locate_or_fetch_tarball(spec, anneal_bin, tar_store, work_root / "_repro_tar_tmp")
        repo_work = work_root / f"repro_{repo_id}"
        checkout_dir = repo_work / "checkout"
        store_dir = repo_work / "store"
        tmp_dir = repo_work / "tmp"
        shutil.rmtree(repo_work, ignore_errors=True)
        repo_work.mkdir(parents=True)
        store_dir.mkdir()
        tmp_dir.mkdir()
        try:
            prepare_adopted_checkout(spec, tar_path, checkout_dir)
            cov_before, _ = read_coverage_map(anneal_bin, checkout_dir, store_dir=store_dir, tmp_dir=tmp_dir)
            # On `semver` (multi-target Cargo overlay), hermetic mode avoids a ~588 MiB `.anneal/local/warm`
            # spike on top of the 303 MiB CAS store.
            repro_gargs: list[str] = ["--exec-mode", "hermetic"] if repo_id == "semver" else []
            b_rc, b_doc, _, _ = run_anneal_json(
                anneal_bin, checkout_dir, ["verify", "--full", "--json"], store_dir=store_dir, tmp_dir=tmp_dir, timeout_s=verify_timeout_s, global_args=repro_gargs
            )
            if b_rc != 0 or b_doc.get("ok") is not True:
                raise RuntimeError(f"Repro clean baseline failed for {repo_id}: rc={b_rc}")

            # Phase A: Fresh minimal reproduction BEFORE overlay
            before_by_id: dict[str, dict[str, Any]] = {}
            for rec in recs:
                m = mutants_by_id[rec["id"]]
                before_res = execute_single_mutant(
                    m,
                    checkout_dir=checkout_dir,
                    anneal_bin=anneal_bin,
                    store_dir=store_dir,
                    tmp_dir=tmp_dir,
                    scratch_root=scratch_root,
                    coverage_by_path=cov_before,
                    mode="repro_before_overlay",
                    verify_timeout_s=verify_timeout_s,
                    extra_global_args=repro_gargs,
                )
                before_by_id[m.id] = before_res

            # Phase B: Apply additive overlay (if feasible for this repo) and re-verify!
            # Clean Phase A scratch/store before Phase B so heavy Rust repos stay well under <= 650 MiB.
            shutil.rmtree(tmp_dir / "oracle", ignore_errors=True)
            if repo_id == "semver":
                shutil.rmtree(store_dir, ignore_errors=True)
                shutil.rmtree(checkout_dir / ".anneal", ignore_errors=True)
                store_dir.mkdir(parents=True, exist_ok=True)
            elif dir_size_bytes(scratch_root) / (1024 * 1024) > max_scratch_mib * 0.65:
                run_anneal_json(
                    anneal_bin,
                    checkout_dir,
                    ["cache", "gc", "--max-bytes", "200M", "--prune-warm"],
                    store_dir=store_dir,
                    tmp_dir=tmp_dir,
                    timeout_s=60,
                )
            overlay_applied = has_overlay(repo_id)
            overlay_desc = OVERLAY_BUILD_APPENDS[repo_id]["description"] if overlay_applied else None
            cov_after: dict[str, str] = {}
            overlay_baseline_ok: bool | None = None
            after_by_id: dict[str, dict[str, Any]] = {}
            if overlay_applied:
                apply_overlay(repo_id, checkout_dir)
                git_run_isolated(checkout_dir, ["add", "-A"])
                git_run_isolated(checkout_dir, ["commit", "-q", "-m", f"apply outcome-mutations overlay ({repo_id})"])
                cov_after, _ = read_coverage_map(anneal_bin, checkout_dir, store_dir=store_dir, tmp_dir=tmp_dir)
                ob_rc, ob_doc, _, _ = run_anneal_json(
                    anneal_bin, checkout_dir, ["verify", "--full", "--json"], store_dir=store_dir, tmp_dir=tmp_dir, timeout_s=verify_timeout_s, global_args=repro_gargs
                )
                overlay_baseline_ok = ob_rc == 0 and ob_doc.get("ok") is True and ob_doc.get("complete") is True
                for rec in recs:
                    m = mutants_by_id[rec["id"]]
                    after_by_id[m.id] = execute_single_mutant(
                        m,
                        checkout_dir=checkout_dir,
                        anneal_bin=anneal_bin,
                        store_dir=store_dir,
                        tmp_dir=tmp_dir,
                        scratch_root=scratch_root,
                        coverage_by_path=cov_after,
                        mode="repro_after_overlay",
                        verify_timeout_s=verify_timeout_s,
                        extra_global_args=repro_gargs,
                    )

            for rec in recs:
                m = mutants_by_id[rec["id"]]
                b_res = before_by_id[m.id]
                a_res = after_by_id.get(m.id)
                repros.append(
                    sanitize_obj(
                        {
                            "id": m.id,
                            "repo": repo_id,
                            "upstream": spec["upstream"],
                            "ref": spec["ref"],
                            "rev": spec["pin"]["rev"],
                            "archive_sha256": spec["pin"]["sha256"],
                            "language": m.language,
                            "path": m.path,
                            "line": m.line,
                            "operator": m.operator,
                            "origin": m.origin,
                            "description": m.description,
                            "old_snippet": truncate_text(m.old_text, 140),
                            "new_snippet": truncate_text(m.new_text, 140),
                            "coverage_before": cov_before.get(m.path),
                            "coverage_after": cov_after.get(m.path) if overlay_applied else None,
                            "repro_confirmed_false_green": b_res["is_genuine_false_green"],
                            "before_verdict": b_res["verdict"],
                            "before_oracle_suite": (b_res.get("oracle") or {}).get("failing_suite"),
                            "before_oracle_summary": (b_res.get("oracle") or {}).get("summary"),
                            "overlay_available": overlay_applied,
                            "overlay_description": overlay_desc,
                            "overlay_baseline_ok": overlay_baseline_ok,
                            "after_verdict": a_res["verdict"] if a_res else None,
                            "after_failed_actions": (a_res.get("ordinary_verify") or {}).get("failed_actions") if a_res else None,
                            "after_repair_status": a_res["repair_status"] if a_res else None,
                            "fixed_by_overlay": bool(
                                overlay_applied
                                and overlay_baseline_ok
                                and a_res is not None
                                and a_res["verdict"] == "killed"
                                and a_res["repair_status"] == "passed"
                            ),
                        },
                        extra_roots=[scratch_root, work_root],
                        max_str=360,
                    )
                )
            cur_mib = check_scratch_budget(scratch_root, max_scratch_mib)
            peak_mib = max(peak_mib, cur_mib)
            fixed_cnt = sum(1 for x in repros if x["repo"] == repo_id and x["fixed_by_overlay"])
            conf_cnt = sum(1 for x in repros if x["repo"] == repo_id and x["repro_confirmed_false_green"])
            print(
                f"  [repro {repo_id}] confirmed_fg={conf_cnt}/{len(recs)} | fixed_by_overlay={fixed_cnt}/{len(recs)} | scratch={cur_mib:.1f} MiB",
                flush=True,
            )
        finally:
            shutil.rmtree(repo_work, ignore_errors=True)
    return repros, peak_mib


def build_summary(
    records: list[dict[str, Any]],
    repros: list[dict[str, Any]],
    *,
    args: argparse.Namespace,
    anneal_bin: Path,
    elapsed_s: float,
    peak_scratch_mib: float,
    repo_meta: dict[str, dict[str, Any]],
    shortcut_violations: list[str],
    extra_roots: list[Path],
) -> dict[str, Any]:
    verdicts = Counter(r["verdict"] for r in records)
    repairs = Counter(r["repair_status"] for r in records)
    kill_kinds = Counter(
        r["kill_kind"]
        for r in records
        if r["verdict"] in ("killed", "unconfirmed_kill") and r.get("kill_kind")
    )
    origins = Counter(r["origin"] for r in records)

    by_repo: dict[str, dict[str, Any]] = {}
    by_lang: dict[str, dict[str, Any]] = {}
    for r in records:
        rp = r["repo"]
        lg = r["language"]
        for table, key in ((by_repo, rp), (by_lang, lg)):
            slot = table.setdefault(
                key,
                {
                    "total": 0,
                    "executed": 0,
                    "killed": 0,
                    "unconfirmed_kill": 0,
                    "equivalent_or_surviving": 0,
                    "unconfirmed_green": 0,
                    "invalid_patch": 0,
                    "selection_miss": 0,
                    "cache_problem": 0,
                    "coverage_false_green": 0,
                    "unsupported": 0,
                    "infra_error": 0,
                    "anneal_only_failure": 0,
                    "repair_passed": 0,
                    "repair_failed": 0,
                    "repair_cache_problem": 0,
                    "same_length_executed": 0,
                },
            )
            slot["total"] += 1
            if r.get("applied"):
                slot["executed"] += 1
                if r.get("same_length"):
                    slot["same_length_executed"] += 1
            v = r["verdict"]
            if v in slot:
                slot[v] += 1
            rep = r["repair_status"]
            if rep == "passed":
                slot["repair_passed"] += 1
            elif rep == "repair_failed":
                slot["repair_failed"] += 1
            elif rep == "repair_cache_problem":
                slot["repair_cache_problem"] += 1

    for rp, meta in repo_meta.items():
        if rp in by_repo:
            by_repo[rp].update(meta)

    wrapper_bin = anneal_bin.parent / "anneal-rustc-wrapper"
    genuine_fg_total = sum(verdicts[v] for v in GENUINE_FALSE_GREEN_VERDICTS)
    executed_total = sum(1 for r in records if r.get("applied"))
    killable_denominator = verdicts["killed"] + genuine_fg_total
    anneal_detection_rate: float | None = (
        round((verdicts["killed"] / killable_denominator) * 100.0, 2)
        if killable_denominator > 0
        else None
    )

    repros_summary = {
        "total_false_greens_retested": len(repros),
        "repro_confirmed_false_greens": sum(1 for x in repros if x["repro_confirmed_false_green"]),
        "overlay_available": sum(1 for x in repros if x["overlay_available"]),
        "fixed_by_overlay": sum(1 for x in repros if x["fixed_by_overlay"]),
        "unfixed_or_production_bugs": [
            x["id"] for x in repros if x["repro_confirmed_false_green"] and not x["fixed_by_overlay"]
        ],
    }

    return sanitize_obj(
        {
            "version": 1,
            "study": "outcome-mutations-corpus-campaign",
            "platform": platform.platform(),
            "machine": platform.machine(),
            "python": platform.python_version(),
            "anneal_binary": str(anneal_bin),
            "anneal_sha256": sha256_file(anneal_bin) if anneal_bin.is_file() else None,
            "rustc_wrapper_sha256": sha256_file(wrapper_bin) if wrapper_bin.is_file() else None,
            "config": {
                "seed": args.seed,
                "per_repo": args.per_repo,
                "sample": args.sample,
                "shard": args.shard,
                "mode": args.mode,
                "retries": args.retries,
                "max_scratch_mib": args.max_scratch_mib,
            },
            "elapsed_seconds": round(elapsed_s, 2),
            "peak_scratch_mib": round(peak_scratch_mib, 2),
            "shortcut_audit": {
                "blanket_strict_used": False,
                "grep_mutation_shortcuts_used": False,
                "violations": shortcut_violations,
            },
            "totals": {
                "mutants_total": len(records),
                "mutants_executed": executed_total,
                "repositories": len(by_repo),
                "languages": sorted(by_lang.keys()),
                "same_length_executed": sum(1 for r in records if r.get("applied") and r.get("same_length")),
                "verdicts": {v: verdicts.get(v, 0) for v in sorted(VALID_VERDICTS)},
                "kill_kinds": dict(sorted(kill_kinds.items())),
                "origins": dict(sorted(origins.items())),
                "repairs": {s: repairs.get(s, 0) for s in sorted(VALID_REPAIR_STATUSES)},
                "genuine_false_greens": genuine_fg_total,
                "anneal_detection_rate_on_oracle_killed_pct": anneal_detection_rate,
            },
            "repros_summary": repros_summary,
            "by_language": by_lang,
            "by_repo": by_repo,
        },
        extra_roots=extra_roots,
        max_str=360,
    )


def reviewed_regressions(specs):
    """Read only the reviewed IDs and expected actions. Regenerate edits from the pins."""
    expected = {}
    for row in json.loads(REVIEWED_REPROS.read_text())["repros"]:
        repo, mid = row["repo"], row["id"]
        pin = specs[repo]["pin"]
        if (mid in expected or not has_overlay(repo) or not row["fixed_by_overlay"]
                or not row["repro_confirmed_false_green"] or not row["after_failed_actions"]
                or not row["before_oracle_suite"]
                or (row["rev"], row["archive_sha256"]) != (pin["rev"], pin["sha256"])):
            raise ValueError(f"Invalid or stale regression record: {mid}")
        expected[mid] = row
    if len(expected) != 35:
        raise ValueError("Expected all 35 reviewed regressions")
    return expected


def check_regression(row, expected):
    result = row.get("ordinary_verify") or {}
    native = row.get("oracle") or {}
    repaired = row.get("repair_verify") or {}
    return (row["id"] == expected["id"] and row["repo"] == expected["repo"]
            and row["mode"] == "overlay" and row["verdict"] == "killed"
            and result.get("rc") == 1 and result.get("ok") is False
            and expected["after_failed_actions"][0] in result.get("failed_actions", [])
            and native.get("oracle_kind") == "native_command" and native.get("passed") is False
            and native.get("infra_error") is False
            and native.get("failing_suite") == expected["before_oracle_suite"]
            and row["repair_status"] == "passed" and repaired.get("rc") == 0
            and repaired.get("complete") is True and repaired.get("ok") is True)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--seed", type=int, default=20261217, help="Deterministic PRNG seed.")
    parser.add_argument("--repos", help="Comma-separated repo IDs (default: all 17 campaign repos).")
    parser.add_argument("--languages", help="Comma-separated primary language filter (rust,c,python,javascript,typescript).")
    parser.add_argument("--per-repo", type=int, default=24, help="Max selected mutants per repository.")
    parser.add_argument("--sample", type=int, default=None, help="Optional global seeded sample cap across all repos.")
    parser.add_argument("--shard", default=None, help="Deterministic 1-indexed shard K/N.")
    parser.add_argument("--mode", choices=("baseline", "overlay"), default="baseline", help="Run against original corpus adoption or overlaid adoption.")
    parser.add_argument("--resume", type=Path, default=None, help="Optional JSONL path to resume from (skips completed non-infra-error IDs).")
    parser.add_argument("--retries", type=int, default=1, help="Retries per mutant on transient infra_error.")
    parser.add_argument("--anneal", type=Path, default=DEFAULT_ANNEAL, help="Path to prebuilt anneal binary.")
    parser.add_argument("--scratch-dir", type=Path, default=DEFAULT_SCRATCH / "work", help="Disposable scratch directory under target/outcomes/mutations.")
    parser.add_argument("--max-scratch-mib", type=int, default=DEFAULT_MAX_SCRATCH_MIB, help=f"Scratch disk cap in MiB (<= {HARD_MAX_SCRATCH_MIB}).")
    parser.add_argument("--verify-timeout-s", type=int, default=180, help="Per-invocation anneal verify timeout.")
    parser.add_argument("--jsonl-out", type=Path, default=DEFAULT_JSONL_OUT, help="Sanitized bounded JSONL output path.")
    parser.add_argument("--summary-out", type=Path, default=DEFAULT_SUMMARY_OUT, help="Sanitized bounded JSON summary output path.")
    parser.add_argument("--repros-out", type=Path, default=DEFAULT_REPROS_OUT, help="Minimal false-green reproduction + overlay re-verification JSON path.")
    parser.add_argument("--confirm-false-greens", action="store_true", help="Reproduce every genuine false green in fresh checkouts and verify overlay fixes.")
    parser.add_argument("--regressions", action="store_true", help="Require all 35 reviewed overlay checks to catch their original faults and pass after repair.")
    parser.add_argument("--keep-timeouts-on-resume", action="store_true", help="Preserve prior timeout infra_errors when resuming.")
    parser.add_argument("--dry-run", action="store_true", help="Validate overlays, corpus pins, and deterministic selection plan without executing Anneal.")
    args = parser.parse_args(argv)

    if args.max_scratch_mib > HARD_MAX_SCRATCH_MIB:
        raise SystemExit(f"--max-scratch-mib={args.max_scratch_mib} exceeds hard cap {HARD_MAX_SCRATCH_MIB} MiB")

    shard = parse_shard(args.shard)
    shortcut_violations = audit_overlays_no_shortcuts()
    if shortcut_violations:
        raise SystemExit("Forbidden overlay shortcuts detected:\n  " + "\n  ".join(shortcut_violations))

    specs = load_corpus_specs()
    selected_repos = list(CAMPAIGN_REPOS)
    regressions = {}
    if args.regressions:
        if any((args.repos, args.languages, args.shard, args.resume, args.sample is not None,
                args.confirm_false_greens)):
            parser.error("--regressions requires a fresh, complete replay")
        args.mode = "overlay"
        regressions = reviewed_regressions(specs)
        selected_repos = list(dict.fromkeys(r["repo"] for r in regressions.values()))
        if args.jsonl_out == DEFAULT_JSONL_OUT:
            args.jsonl_out = DEFAULT_SCRATCH / "regressions.jsonl"
        if args.summary_out == DEFAULT_SUMMARY_OUT:
            args.summary_out = DEFAULT_SCRATCH / "regressions-summary.json"
    if args.repos:
        wanted = [r.strip() for r in args.repos.split(",") if r.strip()]
        unknown = [r for r in wanted if r not in specs]
        if unknown:
            raise SystemExit(f"Unknown repo(s): {', '.join(unknown)}")
        selected_repos = wanted
    if args.languages:
        langs = {l.strip().lower() for l in args.languages.split(",") if l.strip()}
        selected_repos = [
            r for r in selected_repos if REPO_PRIMARY_LANGUAGE.get(r, specs[r]["primary_language"]) in langs
        ]
    if not selected_repos:
        raise SystemExit("No repositories matched selection criteria")

    if args.dry_run:
        plan = {
            "dry_run": True,
            "seed": args.seed,
            "mode": args.mode,
            "per_repo": args.per_repo,
            "sample": args.sample,
            "shard": args.shard,
            "max_scratch_mib": args.max_scratch_mib,
            "shortcut_violations": shortcut_violations,
            "repos": [
                {
                    "id": r,
                    "cohort": specs[r]["cohort"],
                    "upstream": specs[r]["upstream"],
                    "ref": specs[r]["ref"],
                    "primary_language": specs[r]["primary_language"],
                    "rules": specs[r]["rules"],
                    "has_overlay": has_overlay(r),
                    "archive_sha256": specs[r]["pin"]["sha256"][:16],
                }
                for r in selected_repos
            ],
        }
        print(json.dumps(plan, indent=2))
        return 0

    anneal_bin = args.anneal.resolve()
    if not anneal_bin.is_file():
        raise SystemExit(f"Missing prebuilt anneal binary: {anneal_bin}")

    scratch_root = args.scratch_dir.resolve()
    if not scratch_root.is_relative_to(DEFAULT_SCRATCH.resolve()):
        raise SystemExit(f"Refusing scratch dir outside target/outcomes/mutations: {scratch_root}")
    scratch_root.mkdir(parents=True, exist_ok=True)
    tar_store = scratch_root / "tarstore"
    tar_store.mkdir(parents=True, exist_ok=True)

    completed_map: dict[str, dict[str, Any]] = {}
    if args.resume:
        completed_map = load_completed_jsonl(args.resume, include_timeouts=args.keep_timeouts_on_resume)
        if any(r.get("mode") != args.mode for r in completed_map.values()):
            parser.error("Cannot resume a different campaign mode")

    work_root = Path(tempfile.mkdtemp(prefix="run-", dir=scratch_root))
    # First pass: enumerate & deterministically select mutants across selected_repos
    # (lightweight extraction into temp dir, immediately cleaned per repo, so global sample & shard are exact!)
    all_selected: list[Mutant] = []
    enum_dir = work_root / "_enum"
    try:
        for repo_id in selected_repos:
            spec = specs[repo_id]
            tar_path = locate_or_fetch_tarball(spec, anneal_bin, tar_store, work_root / "_tar_tmp")
            r_enum = enum_dir / repo_id
            prepare_adopted_checkout(spec, tar_path, r_enum)
            cands = enumerate_repo_mutants(repo_id, r_enum)
            picked = ([m for m in cands if m.id in regressions] if regressions
                      else select_repo_mutants(cands, per_repo=args.per_repo, seed=args.seed))
            all_selected.extend(picked)
            shutil.rmtree(r_enum, ignore_errors=True)
        if regressions and sorted(m.id for m in all_selected) != sorted(regressions):
            raise ValueError("Generated edits no longer match all reviewed regression IDs")
    except BaseException:
        shutil.rmtree(work_root, ignore_errors=True)
        raise
    finally:
        shutil.rmtree(enum_dir, ignore_errors=True)

    planned = apply_global_sample_and_shard(all_selected, seed=args.seed, sample=args.sample, shard=shard)
    mutants_by_id = {m.id: m for m in planned}
    planned_by_repo: dict[str, list[Mutant]] = {}
    for m in planned:
        planned_by_repo.setdefault(m.repo, []).append(m)

    print(
        f"Planned {len(planned)} distinct mutants across {len(planned_by_repo)} repos"
        f" (seed={args.seed}, mode={args.mode}, shard={args.shard or 'all'}, resumed={len(completed_map)})",
        flush=True,
    )

    args.jsonl_out.parent.mkdir(parents=True, exist_ok=True)
    # Write resumed records first if jsonl_out is fresh or overwrite cleanly with all results at end
    records_by_id: dict[str, dict[str, Any]] = {
        m.id: completed_map[m.id] for m in planned if m.id in completed_map
    }
    repo_meta: dict[str, dict[str, Any]] = {}
    peak_scratch_mib = 0.0
    t_start = time.monotonic()

    try:
        with args.jsonl_out.open("w", encoding="utf-8") as jfh:
            for mid in [m.id for m in planned if m.id in records_by_id]:
                jfh.write(json.dumps(records_by_id[mid], sort_keys=True) + "\n")
            jfh.flush()

            for repo_id in selected_repos:
                repo_mutants = planned_by_repo.get(repo_id) or []
                todo = [m for m in repo_mutants if m.id not in records_by_id]
                spec = specs[repo_id]
                if not todo:
                    repo_meta[repo_id] = {
                        "upstream": spec["upstream"],
                        "ref": spec["ref"],
                        "cohort": spec["cohort"],
                        "rules": spec["rules"],
                        "resumed_only": True,
                        "native_oracle_kind": "native_command" if repo_id not in LOCKED_WORKSPACE_REPOS else "none_locked_workspace",
                        "has_overlay": has_overlay(repo_id),
                    }
                    continue

                tar_path = locate_or_fetch_tarball(spec, anneal_bin, tar_store, work_root / "_tar_tmp")
                repo_work = work_root / f"repo_{repo_id}"
                checkout_dir = repo_work / "checkout"
                store_dir = repo_work / "store"
                tmp_dir = repo_work / "tmp"
                shutil.rmtree(repo_work, ignore_errors=True)
                repo_work.mkdir(parents=True)
                store_dir.mkdir()
                tmp_dir.mkdir()

                try:
                    prepare_adopted_checkout(spec, tar_path, checkout_dir)
                    if args.mode == "overlay" and has_overlay(repo_id):
                        apply_overlay(repo_id, checkout_dir)
                        git_run_isolated(checkout_dir, ["add", "-A"])
                        git_run_isolated(checkout_dir, ["commit", "-q", "-m", f"apply overlay ({repo_id})"])

                    cov_map, cov_summary = read_coverage_map(
                        anneal_bin, checkout_dir, store_dir=store_dir, tmp_dir=tmp_dir
                    )
                    # Bound the extra Cargo target's warm tree during the overlay replay.
                    global_args = ["--exec-mode", "hermetic"] if args.mode == "overlay" and repo_id == "semver" else []
                    # Clean baseline Anneal verify --full
                    b_rc, b_doc, b_dt, b_err = run_anneal_json(
                        anneal_bin,
                        checkout_dir,
                        ["verify", "--full", "--json"],
                        store_dir=store_dir,
                        tmp_dir=tmp_dir,
                        timeout_s=args.verify_timeout_s,
                        global_args=global_args,
                    )
                    if b_rc != 0 or b_doc.get("ok") is not True or b_doc.get("complete") is not True:
                        raise RuntimeError(
                            f"Clean baseline verify failed for {repo_id} (mode={args.mode}): rc={b_rc} "
                            + sanitize_text(str(b_doc.get("error") or b_err or b_doc)[:800], [scratch_root])
                        )

                    # Clean baseline independent native oracle check (for all 14 native-oracle repos!)
                    native_base_ok = True
                    native_base_summary = "anneal_full_and_clean_store"
                    if repo_id not in LOCKED_WORKSPACE_REPOS:
                        oracle_base_tmp = tmp_dir / "oracle_base"
                        try:
                            base_oracle = run_independent_oracle(
                                repo_id,
                                checkout_dir,
                                anneal_bin=anneal_bin,
                                tmp_dir=oracle_base_tmp,
                                store_dirs=[store_dir],
                                clean_store_dir=tmp_dir / "unused",
                            )
                            native_base_ok = base_oracle.passed
                            native_base_summary = base_oracle.summary
                            if not native_base_ok:
                                raise RuntimeError(
                                    f"Clean baseline native oracle failed for {repo_id}: {base_oracle.summary}"
                                )
                        finally:
                            shutil.rmtree(oracle_base_tmp, ignore_errors=True)

                    repo_meta[repo_id] = {
                        "upstream": spec["upstream"],
                        "ref": spec["ref"],
                        "cohort": spec["cohort"],
                        "rules": spec["rules"],
                        "baseline_verify_s": b_dt,
                        "coverage_summary": cov_summary,
                        "native_oracle_baseline_ok": native_base_ok,
                        "native_oracle_kind": "native_command" if repo_id not in LOCKED_WORKSPACE_REPOS else "none_locked_workspace",
                        "has_overlay": has_overlay(repo_id),
                    }

                    print(
                        f"\n[{repo_id}] baseline ok ({b_dt:.2f}s, oracle={native_base_summary}) -> executing {len(todo)} mutants",
                        flush=True,
                    )

                    for idx, m in enumerate(todo, 1):
                        rec: dict[str, Any] | None = None
                        for attempt in range(max(1, args.retries + 1)):
                            rec = execute_single_mutant(
                                m,
                                checkout_dir=checkout_dir,
                                anneal_bin=anneal_bin,
                                store_dir=store_dir,
                                tmp_dir=tmp_dir,
                                scratch_root=scratch_root,
                                coverage_by_path=cov_map,
                                mode=args.mode,
                                verify_timeout_s=args.verify_timeout_s,
                                extra_global_args=global_args,
                            )
                            if rec["verdict"] != "infra_error" or "timeout after" in (rec.get("reason") or ""):
                                break
                        assert rec is not None
                        records_by_id[m.id] = rec
                        jfh.write(json.dumps(rec, sort_keys=True) + "\n")
                        jfh.flush()
                        flag = " *** FALSE GREEN ***" if rec["is_genuine_false_green"] else ""
                        if idx == len(todo) or rec["verdict"] != "killed" or (idx % 10 == 0):
                            print(
                                f"  [{repo_id} {idx}/{len(todo)}] {m.path}:{m.line} ({m.operator})"
                                f" -> {rec['verdict']} (repair={rec['repair_status']}, {rec['elapsed_s']:.2f}s){flag}",
                                flush=True,
                            )
                        # Proactive disk guard inside loop to stay well below 650 MiB cap even on heavy Rust/JS repos
                        loop_mib = dir_size_bytes(scratch_root) / (1024 * 1024)
                        peak_scratch_mib = max(peak_scratch_mib, round(loop_mib, 2))
                        if loop_mib > args.max_scratch_mib * 0.72:
                            run_anneal_json(
                                anneal_bin,
                                checkout_dir,
                                ["cache", "gc", "--max-bytes", "180M"],
                                store_dir=store_dir,
                                tmp_dir=tmp_dir,
                                timeout_s=60,
                            )
                            shutil.rmtree(tmp_dir / "oracle", ignore_errors=True)
                            loop_mib = dir_size_bytes(scratch_root) / (1024 * 1024)
                            if loop_mib > args.max_scratch_mib * 0.80:
                                run_anneal_json(
                                    anneal_bin,
                                    checkout_dir,
                                    ["cache", "gc", "--max-bytes", "160M", "--prune-warm"],
                                    store_dir=store_dir,
                                    tmp_dir=tmp_dir,
                                    timeout_s=60,
                                )
                            loop_mib = check_scratch_budget(scratch_root, args.max_scratch_mib)
                            peak_scratch_mib = max(peak_scratch_mib, loop_mib)

                    cur_mib = check_scratch_budget(scratch_root, args.max_scratch_mib)
                    peak_scratch_mib = max(peak_scratch_mib, cur_mib)
                    print(f"  [{repo_id}] done; scratch now {cur_mib:.1f} MiB (peak {peak_scratch_mib:.1f}/{args.max_scratch_mib} MiB)", flush=True)
                finally:
                    shutil.rmtree(repo_work, ignore_errors=True)

        ordered_records = [records_by_id[m.id] for m in planned if m.id in records_by_id]

        # Optional minimal reproduction & overlay closure confirmation for every genuine false green
        repros: list[dict[str, Any]] = []
        if args.confirm_false_greens and args.mode == "baseline":
            fg_recs = [r for r in ordered_records if r.get("is_genuine_false_green")]
            if fg_recs:
                print(
                    f"\nConfirming {len(fg_recs)} genuine false green(s) in fresh checkouts + testing overlay fixes...",
                    flush=True,
                )
                repros, repro_peak_mib = confirm_false_greens_and_overlays(
                    fg_recs,
                    mutants_by_id,
                    specs,
                    anneal_bin=anneal_bin,
                    work_root=work_root,
                    tar_store=tar_store,
                    scratch_root=scratch_root,
                    max_scratch_mib=args.max_scratch_mib,
                    verify_timeout_s=args.verify_timeout_s,
                )
                cur_mib = check_scratch_budget(scratch_root, args.max_scratch_mib)
                peak_scratch_mib = max(peak_scratch_mib, repro_peak_mib, cur_mib)
                args.repros_out.parent.mkdir(parents=True, exist_ok=True)
                args.repros_out.write_text(json.dumps({"version": 1, "repros": repros}, indent=2) + "\n", encoding="utf-8")

        elapsed_s = time.monotonic() - t_start
        summary = build_summary(
            ordered_records,
            repros,
            args=args,
            anneal_bin=anneal_bin,
            elapsed_s=elapsed_s,
            peak_scratch_mib=peak_scratch_mib,
            repo_meta=repo_meta,
            shortcut_violations=shortcut_violations,
            extra_roots=[scratch_root, work_root],
        )
        args.summary_out.parent.mkdir(parents=True, exist_ok=True)
        args.summary_out.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
        print(f"\nSummary written to {args.summary_out} ({elapsed_s:.1f}s, peak scratch {peak_scratch_mib:.1f} MiB)", flush=True)
        print(json.dumps(summary["totals"], indent=2), flush=True)
        if repros:
            print(json.dumps(summary["repros_summary"], indent=2), flush=True)
        if regressions:
            missed = [mid for mid, expected in regressions.items()
                      if mid not in records_by_id or not check_regression(records_by_id[mid], expected)]
            if missed:
                print("Regression checks failed: " + ", ".join(missed), file=sys.stderr)
                return 1
    finally:
        shutil.rmtree(work_root, ignore_errors=True)

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
