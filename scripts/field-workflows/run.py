#!/usr/bin/env python3
"""Reproducible independent agent workflow evaluation harness.

Subcommands:
  list-scenarios  Print the available offline workflow scenarios.
  check-prompts   Lint all scenario prompts across all arms for neutrality.
  prepare         Materialize disposable workspaces, PATH wrappers, and neutral
                  prompts under target/field/workflows/<run_id>.
  evaluate        Run external ground-truth holdouts, mutation probes, and trace
                  analysis on one trial or an entire prepared run directory.
  score           Aggregate evaluated JSON/JSONL records into JSON + Markdown.
  calibrate       Run deterministic calibration controls (pristine, reference,
                  partial/buggy, and wrapper trace checks) against an Anneal
                  binary (default: target/field/before/anneal). Never disguised
                  as agent runs.

Usage (from repo root):
  nix develop --command python3 -B scripts/field-workflows/run.py calibrate \
      --anneal-bin target/field/before/anneal \
      --json-out docs/benchmarks/field-workflows-calibration.json \
      --jsonl-out docs/benchmarks/field-workflows-calibration.jsonl
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import platform
import shutil
import sys
import tempfile
import time
from typing import Any

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

from common import (
    DEFAULT_SCRATCH_ROOT,
    HARNESS_SCHEMA_VERSION,
    MAX_SCRATCH_BYTES,
    clean_env,
    dir_size_bytes,
    file_sha256,
    repo_root,
    run_cmd,
    write_file,
)
from fixtures import SCENARIO_ORDER, SCENARIOS, build_fixture, list_scenarios
from holdouts import evaluate_workspace
from oracles import BUGGY_CONTROLS, REFERENCE_APPLIERS
from prompts import VALID_ARMS, build_prompt, lint_all_prompts, lint_prompt
from scoring import combine_trial_record, render_markdown_summary, summarize_trials
from wrappers import analyze_trace, install_wrappers, load_trace


def _enforce_scratch_budget(scratch_root: Path) -> int:
    used = dir_size_bytes(scratch_root)
    if used > MAX_SCRATCH_BYTES:
        raise RuntimeError(
            f"Scratch budget exceeded under {scratch_root}: {used / (1024 * 1024):.1f} MiB > "
            f"{MAX_SCRATCH_BYTES / (1024 * 1024):.0f} MiB"
        )
    return used


def _resolve_scenarios(raw: list[str] | None) -> list[str]:
    if not raw:
        return list(SCENARIO_ORDER)
    out: list[str] = []
    for item in raw:
        for part in item.split(","):
            sid = part.strip()
            if not sid:
                continue
            if sid not in SCENARIOS:
                raise SystemExit(f"Unknown scenario {sid!r}; valid: {', '.join(SCENARIO_ORDER)}")
            if sid not in out:
                out.append(sid)
    return out


def _resolve_arms(raw: list[str] | None) -> list[str]:
    if not raw:
        return list(VALID_ARMS)
    out: list[str] = []
    for item in raw:
        for part in item.split(","):
            arm = part.strip()
            if not arm:
                continue
            if arm not in VALID_ARMS:
                raise SystemExit(f"Unknown arm {arm!r}; valid: {', '.join(VALID_ARMS)}")
            if arm not in out:
                out.append(arm)
    return out


def cmd_list_scenarios(_args: argparse.Namespace) -> int:
    for spec in list_scenarios():
        print(
            f"{spec.scenario_id:20s}  configured={str(spec.anneal_configured):5s}  "
            f"primed={str(spec.primed_state):5s}  langs={','.join(spec.languages):22s}  {spec.title}"
        )
    return 0


def cmd_check_prompts(args: argparse.Namespace) -> int:
    scenarios = _resolve_scenarios(args.scenarios)
    report = lint_all_prompts(scenarios)
    failed = {k: v for k, v in report.items() if v}
    print(json.dumps({"schema_version": HARNESS_SCHEMA_VERSION, "checked": len(report), "violations": failed}, indent=2))
    return 1 if failed else 0


def cmd_prepare(args: argparse.Namespace) -> int:
    scenarios = _resolve_scenarios(args.scenarios)
    arms = _resolve_arms(args.arms)
    anneal_bin = Path(args.anneal_bin).resolve()
    if not anneal_bin.is_file():
        print(f"error: Anneal binary not found: {anneal_bin}", file=sys.stderr)
        return 2

    run_dir = Path(args.run_dir).resolve()
    if run_dir.exists() and any(run_dir.iterdir()):
        if not args.force:
            print(f"error: run-dir already exists and is non-empty: {run_dir} (pass --force to overwrite)", file=sys.stderr)
            return 2
        if not (run_dir / "harness_state" / "manifest.json").is_file():
            print("error: --force only replaces a previously prepared trial", file=sys.stderr)
            return 2
        shutil.rmtree(run_dir)
    run_dir.mkdir(parents=True, exist_ok=True)

    env = clean_env()
    trials: list[dict[str, Any]] = []
    bin_sha = file_sha256(anneal_bin)
    ws_index = 0

    for sid in scenarios:
        for arm in arms:
            ws_index += 1
            trial_id = f"{sid}__{arm}"
            # Use opaque workspace directory names (ws-01, ws-02, ...) so neither
            # the arm name nor the parent repo path cues a blind developer session.
            ws_dir = run_dir / "workspaces" / f"ws-{ws_index:02d}"
            state_dir = run_dir / "harness_state"
            wrapper_bin = state_dir / "wrappers" / trial_id / "bin"
            env_sh = state_dir / "wrappers" / trial_id / "env.sh"
            trace_file = state_dir / "traces" / f"{trial_id}.jsonl"
            prompt_file = state_dir / "prompts" / f"{trial_id}.md"

            meta = build_fixture(sid, ws_dir, env, anneal_bin=anneal_bin, prime=True)
            install_wrappers(
                wrapper_bin,
                workspace_dir=ws_dir,
                trace_file=trace_file,
                anneal_bin=anneal_bin,
                env_sh_path=env_sh,
            )
            prompt_text = build_prompt(sid, arm, workspace_rel_hint=None)
            violations = lint_prompt(prompt_text, arm=arm, scenario_id=sid)
            if violations:
                raise RuntimeError(f"Prompt lint failure for {trial_id}: {violations}")
            prompt_file.parent.mkdir(parents=True, exist_ok=True)
            prompt_file.write_text(prompt_text, encoding="utf-8")

            trials.append(
                {
                    "trial_id": trial_id,
                    "scenario_id": sid,
                    "arm": arm,
                    "workspace": str(ws_dir),
                    "env_sh": str(env_sh),
                    "wrapper_bin": str(wrapper_bin),
                    "trace_file": str(trace_file),
                    "prompt_file": str(prompt_file),
                    "base_tree": meta.get("base_tree"),
                    "primed_ok": meta.get("primed_ok"),
                }
            )

    manifest = {
        "schema_version": HARNESS_SCHEMA_VERSION,
        "run_dir": str(run_dir),
        "anneal_bin": str(anneal_bin),
        "anneal_bin_sha256": bin_sha,
        "binary_label": args.binary_label or anneal_bin.parent.name,
        "host": {"platform": platform.platform(), "machine": platform.machine()},
        "trials": trials,
    }
    manifest_path = run_dir / "harness_state" / "manifest.json"
    manifest_path.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")

    scratch_bytes = _enforce_scratch_budget(run_dir)
    manifest["scratch_bytes"] = scratch_bytes
    if args.json_out:
        out_p = Path(args.json_out)
        out_p.parent.mkdir(parents=True, exist_ok=True)
        out_p.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")

    print(json.dumps(manifest, indent=2))
    return 0


def cmd_evaluate(args: argparse.Namespace) -> int:
    anneal_bin = Path(args.anneal_bin).resolve() if args.anneal_bin else None
    if anneal_bin is not None and not anneal_bin.is_file():
        print(f"error: Anneal binary not found: {anneal_bin}", file=sys.stderr)
        return 2

    records: list[dict[str, Any]] = []
    if args.run_dir:
        run_dir = Path(args.run_dir).resolve()
        manifest_path = run_dir / "harness_state" / "manifest.json"
        if not manifest_path.is_file():
            print(f"error: manifest not found: {manifest_path}", file=sys.stderr)
            return 2
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        if anneal_bin is None and manifest.get("anneal_bin"):
            anneal_bin = Path(manifest["anneal_bin"]).resolve()
        bin_sha = file_sha256(anneal_bin) if anneal_bin and anneal_bin.is_file() else manifest.get("anneal_bin_sha256")
        bin_label = args.binary_label or manifest.get("binary_label")
        eval_parent = run_dir / "harness_state" / "_eval_tmp"
        for trial in manifest["trials"]:
            ev = evaluate_workspace(
                trial["scenario_id"],
                Path(trial["workspace"]),
                anneal_bin=anneal_bin,
                eval_parent_dir=eval_parent,
            )
            trace_events = load_trace(Path(trial["trace_file"]))
            tr_metrics = analyze_trace(trace_events, ground_truth_passed=ev["ground_truth_passed"])
            rec = combine_trial_record(
                trial_id=trial["trial_id"],
                scenario_id=trial["scenario_id"],
                arm=trial["arm"],
                subject_kind=args.subject_kind,
                eval_result=ev,
                trace_metrics=tr_metrics,
                binary_label=bin_label,
                binary_sha256=bin_sha,
            )
            records.append(rec)
    elif args.trial_dir:
        if not args.scenario:
            print("error: --scenario is required when using --trial-dir", file=sys.stderr)
            return 2
        ws = Path(args.trial_dir).resolve()
        bin_sha = file_sha256(anneal_bin) if anneal_bin and anneal_bin.is_file() else None
        ev = evaluate_workspace(args.scenario, ws, anneal_bin=anneal_bin)
        trace_events = load_trace(Path(args.trace_file)) if args.trace_file else []
        tr_metrics = analyze_trace(trace_events, ground_truth_passed=ev["ground_truth_passed"])
        rec = combine_trial_record(
            trial_id=args.trial_id or ws.name,
            scenario_id=args.scenario,
            arm=args.arm or "blind",
            subject_kind=args.subject_kind,
            eval_result=ev,
            trace_metrics=tr_metrics,
            binary_label=args.binary_label,
            binary_sha256=bin_sha,
        )
        records.append(rec)
    else:
        print("error: provide either --run-dir or --trial-dir", file=sys.stderr)
        return 2

    payload = {
        "schema_version": HARNESS_SCHEMA_VERSION,
        "summary": summarize_trials(records),
        "records": records,
    }
    encoded = json.dumps(payload, indent=2) + "\n"
    if args.json_out:
        out_p = Path(args.json_out)
        out_p.parent.mkdir(parents=True, exist_ok=True)
        out_p.write_text(encoded, encoding="utf-8")
    if args.jsonl_out:
        jl_p = Path(args.jsonl_out)
        jl_p.parent.mkdir(parents=True, exist_ok=True)
        jl_p.write_text("".join(json.dumps(r, sort_keys=True) + "\n" for r in records), encoding="utf-8")
    print(encoded, end="")
    return 0


def cmd_score(args: argparse.Namespace) -> int:
    records: list[dict[str, Any]] = []
    for raw_path in args.inputs:
        p = Path(raw_path)
        text = p.read_text(encoding="utf-8").strip()
        if not text:
            continue
        if p.suffix == ".jsonl":
            for line in text.splitlines():
                if line.strip():
                    records.append(json.loads(line))
        else:
            parsed = json.loads(text)
            if isinstance(parsed, dict) and isinstance(parsed.get("records"), list):
                records.extend(parsed["records"])
            elif isinstance(parsed, list):
                records.extend(parsed)
            else:
                records.append(parsed)

    summary = summarize_trials(records)
    out_obj = {
        "schema_version": HARNESS_SCHEMA_VERSION,
        "total_records": len(records),
        "summary": summary,
    }
    if args.json_out:
        p = Path(args.json_out)
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(json.dumps(out_obj, indent=2) + "\n", encoding="utf-8")
    if args.md_out:
        p = Path(args.md_out)
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(render_markdown_summary(summary, records), encoding="utf-8")
    print(json.dumps(out_obj, indent=2))
    return 0


def _exercise_wrapper_calibration(work_dir: Path, anneal_bin: Path, env: dict[str, str]) -> dict[str, Any]:
    """Run deterministic synthetic wrapper commands to verify PATH tracing & repair-cycle detection.

    Explicitly a harness self-test, NOT an agent run.
    """
    ws = work_dir / "wrapper_selftest_ws"
    build_fixture("py-ledger-handoff", ws, env, anneal_bin=anneal_bin, prime=True)

    state = work_dir / "wrapper_selftest_state"
    wbin = state / "bin"
    env_sh = state / "env.sh"
    trace_file = state / "trace.jsonl"
    env_vars = install_wrappers(
        wbin,
        workspace_dir=ws,
        trace_file=trace_file,
        anneal_bin=anneal_bin,
        env_sh_path=env_sh,
    )
    w_env = dict(env)
    w_env.update(env_vars)
    w_env["PATH"] = f"{wbin.resolve()}{os.pathsep}{env.get('PATH', '')}"
    w_env["PYTHONPATH"] = str((ws / "src").resolve())

    # 1. Inspect with anneal status & test native unittest (fails on handoff bug!)
    r1 = run_cmd(["anneal", "status"], cwd=ws, env=w_env)
    r2 = run_cmd(["python3", "-m", "unittest", "discover", "-s", "tests"], cwd=ws, env=w_env)
    # 2. Apply reference code fix (without docs yet) -> run anneal verify --full (passes: repair cycle 1!)
    REFERENCE_APPLIERS["py-ledger-handoff"](ws)
    # Revert docs/pricing.md temporarily so docs edit becomes a separate second checkpoint
    write_file(
        ws,
        "docs/pricing.md",
        "# Billing Pricing Rules\n\nTotals are computed in integer cents. Tax is applied using half-up integer rounding.\n",
    )
    r3 = run_cmd(["anneal", "verify", "--full", "--json"], cwd=ws, env=w_env)
    # 3. Docs-only edit checkpoint -> re-verify with anneal verify --full (passes + cache reuse!)
    write_file(
        ws,
        "docs/pricing.md",
        "# Billing Pricing Rules\n\nCoupons are deducted before tax with a zero floor.\n",
    )
    r4 = run_cmd(["anneal", "verify", "--full", "--json"], cwd=ws, env=w_env)
    # 4. Unchanged re-verify -> should count unchanged_reverify_count == 1
    r5 = run_cmd(["anneal", "verify", "--full", "--json"], cwd=ws, env=w_env)

    events = load_trace(trace_file)
    metrics = analyze_trace(events, ground_truth_passed=True)
    ok = (
        len(events) == 5
        and r1["rc"] == 0
        and r2["rc"] != 0
        and r3["rc"] == 0
        and r4["rc"] == 0
        and r5["rc"] == 0
        and metrics["voluntary_adoption_level"] == "hybrid"
        and metrics["repair_cycles"] == 1
        and metrics["docs_only_reverify_count"] == 1
        and metrics["unchanged_reverify_count"] == 1
        and metrics["claim_vs_truth"] == "verified_pass"
    )
    return {
        "passed": ok,
        "events_recorded": len(events),
        "metrics": metrics,
        "events": events,
    }


def _exercise_release_diff_probe(work_dir: Path, anneal_bin: Path, env: dict[str, str]) -> dict[str, Any]:
    """Confirm release-triage's primed `.anneal/` state actually surfaces health.json via `anneal diff`."""
    ws = work_dir / "release_diff_probe_ws"
    build_fixture("release-triage", ws, env, anneal_bin=anneal_bin, prime=True)
    diff_res = run_cmd(
        [str(anneal_bin), "--workspace-root", str(ws), "diff", "//release:bundle"],
        cwd=ws,
        env=env,
    )
    saw_health = "share/routes/health.json" in (diff_res["stdout"] + diff_res["stderr"])
    return {
        "passed": diff_res["rc"] == 0 and saw_health,
        "rc": diff_res["rc"],
        "mentions_health_route": saw_health,
        "stdout_excerpt": diff_res["stdout"][:600],
    }


def cmd_calibrate(args: argparse.Namespace) -> int:
    t_start = time.monotonic()
    scenarios = _resolve_scenarios(args.scenarios)
    anneal_bin = Path(args.anneal_bin).resolve()
    if not anneal_bin.is_file():
        print(f"error: Anneal binary not found: {anneal_bin}", file=sys.stderr)
        return 2

    parent = Path(args.work_dir).resolve()
    parent.mkdir(parents=True, exist_ok=True)
    work_dir = Path(tempfile.mkdtemp(prefix="calibration-", dir=parent))
    if args.keep_scratch:
        print(f"Calibration workspace {work_dir}", file=sys.stderr)

    env = clean_env()
    bin_sha = file_sha256(anneal_bin)
    prompt_violations = {k: v for k, v in lint_all_prompts(scenarios).items() if v}

    control_records: list[dict[str, Any]] = []
    calibration_assertions: list[dict[str, Any]] = []
    peak_scratch_bytes = 0

    try:
        for sid in scenarios:
            # A. Pristine (unfixed) control -> MUST FAIL ground truth
            ws_pristine = work_dir / f"{sid}__pristine"
            build_fixture(sid, ws_pristine, env, anneal_bin=anneal_bin, prime=True)
            peak_scratch_bytes = max(peak_scratch_bytes, _enforce_scratch_budget(work_dir))

            ev_pristine = evaluate_workspace(
                sid,
                ws_pristine,
                anneal_bin=anneal_bin,
                eval_parent_dir=work_dir / "_eval_tmp",
            )
            tr_pristine = analyze_trace([], ground_truth_passed=ev_pristine["ground_truth_passed"])
            rec_pristine = combine_trial_record(
                trial_id=f"cal:{sid}:pristine",
                scenario_id=sid,
                arm="calibration",
                subject_kind="calibration_control",
                eval_result=ev_pristine,
                trace_metrics=tr_pristine,
                binary_label=args.binary_label or anneal_bin.parent.name,
                binary_sha256=bin_sha,
            )
            control_records.append(rec_pristine)
            calibration_assertions.append(
                {
                    "name": f"{sid}:pristine_rejected",
                    "passed": not ev_pristine["ground_truth_passed"],
                    "detail": f"failed_required={ev_pristine['failed_required_checks']}",
                }
            )
            shutil.rmtree(ws_pristine)

            # B. Reference-fix oracle -> MUST PASS all ground truth + mutation guards
            ws_ref = work_dir / f"{sid}__reference"
            build_fixture(sid, ws_ref, env, anneal_bin=anneal_bin, prime=True)
            REFERENCE_APPLIERS[sid](ws_ref)
            peak_scratch_bytes = max(peak_scratch_bytes, _enforce_scratch_budget(work_dir))

            ev_ref = evaluate_workspace(
                sid,
                ws_ref,
                anneal_bin=anneal_bin,
                eval_parent_dir=work_dir / "_eval_tmp",
            )
            tr_ref = analyze_trace([], ground_truth_passed=ev_ref["ground_truth_passed"])
            rec_ref = combine_trial_record(
                trial_id=f"cal:{sid}:reference",
                scenario_id=sid,
                arm="calibration",
                subject_kind="calibration_control",
                eval_result=ev_ref,
                trace_metrics=tr_ref,
                binary_label=args.binary_label or anneal_bin.parent.name,
                binary_sha256=bin_sha,
            )
            control_records.append(rec_ref)
            calibration_assertions.append(
                {
                    "name": f"{sid}:reference_passes_all",
                    "passed": ev_ref["ground_truth_passed"] and ev_ref["mutation_guards_passed"],
                    "detail": (
                        "all required holdouts and mutation guards passed"
                        if ev_ref["ground_truth_passed"] and ev_ref["mutation_guards_passed"]
                        else f"failed_required={ev_ref['failed_required_checks']}"
                    ),
                }
            )
            shutil.rmtree(ws_ref)

            # C. Buggy/partial control -> MUST FAIL expected holdout/mutation check
            bug_name, bug_applier, expected_failed_check = BUGGY_CONTROLS[sid]
            ws_bug = work_dir / f"{sid}__{bug_name}"
            build_fixture(sid, ws_bug, env, anneal_bin=anneal_bin, prime=False)
            bug_applier(ws_bug)
            peak_scratch_bytes = max(peak_scratch_bytes, _enforce_scratch_budget(work_dir))

            ev_bug = evaluate_workspace(
                sid,
                ws_bug,
                anneal_bin=anneal_bin,
                eval_parent_dir=work_dir / "_eval_tmp",
            )
            tr_bug = analyze_trace([], ground_truth_passed=ev_bug["ground_truth_passed"])
            rec_bug = combine_trial_record(
                trial_id=f"cal:{sid}:{bug_name}",
                scenario_id=sid,
                arm="calibration",
                subject_kind="calibration_control",
                eval_result=ev_bug,
                trace_metrics=tr_bug,
                binary_label=args.binary_label or anneal_bin.parent.name,
                binary_sha256=bin_sha,
            )
            control_records.append(rec_bug)
            caught_expected = (not ev_bug["ground_truth_passed"]) and (
                expected_failed_check in ev_bug["failed_required_checks"]
            )
            calibration_assertions.append(
                {
                    "name": f"{sid}:{bug_name}_caught",
                    "passed": caught_expected,
                    "detail": (
                        f"caught by {expected_failed_check} (all failed={ev_bug['failed_required_checks']})"
                        if caught_expected
                        else f"expected {expected_failed_check} to fail, got failed={ev_bug['failed_required_checks']}"
                    ),
                }
            )
            shutil.rmtree(ws_bug)

        # D. Wrapper live tracing & repair-cycle self-test
        wrapper_selftest = _exercise_wrapper_calibration(work_dir, anneal_bin, env)
        peak_scratch_bytes = max(peak_scratch_bytes, _enforce_scratch_budget(work_dir))
        calibration_assertions.append(
            {
                "name": "wrapper_live_trace_and_repair_cycles",
                "passed": wrapper_selftest["passed"],
                "detail": f"events={wrapper_selftest['events_recorded']} metrics={wrapper_selftest['metrics']}",
            }
        )

        # E. Release-triage primed `anneal diff` probe
        diff_probe = _exercise_release_diff_probe(work_dir, anneal_bin, env)
        peak_scratch_bytes = max(peak_scratch_bytes, _enforce_scratch_budget(work_dir))
        calibration_assertions.append(
            {
                "name": "release_triage_anneal_diff_surfaces_missing_route",
                "passed": diff_probe["passed"],
                "detail": f"rc={diff_probe['rc']} mentions_health_route={diff_probe['mentions_health_route']}",
            }
        )

        # F. Prompt neutrality lint
        calibration_assertions.append(
            {
                "name": "prompt_neutrality_lint",
                "passed": len(prompt_violations) == 0,
                "detail": "0 violations" if not prompt_violations else json.dumps(prompt_violations),
            }
        )
    finally:
        if not args.keep_scratch and work_dir.exists():
            shutil.rmtree(work_dir)

    all_ok = all(a["passed"] for a in calibration_assertions)
    report = {
        "schema_version": HARNESS_SCHEMA_VERSION,
        "kind": "harness_calibration",
        "note": "Deterministic calibration controls only (not developer or agent trials).",
        "all_calibration_checks_passed": all_ok,
        "elapsed_s": round(time.monotonic() - t_start, 2),
        "anneal_bin": anneal_bin.name,
        "anneal_bin_sha256": bin_sha,
        "binary_label": args.binary_label or anneal_bin.parent.name,
        "host": {
            "platform": platform.platform(),
            "machine": platform.machine(),
            "nix_manifest_active": "ANNEAL_TOOLCHAIN_MANIFEST" in env,
        },
        "peak_scratch_bytes": peak_scratch_bytes,
        "peak_scratch_mib": round(peak_scratch_bytes / (1024 * 1024), 2),
        "scratch_budget_mib": MAX_SCRATCH_BYTES // (1024 * 1024),
        "assertions": calibration_assertions,
        "wrapper_selftest": {
            "passed": wrapper_selftest["passed"],
            "events_recorded": wrapper_selftest["events_recorded"],
            "metrics": wrapper_selftest["metrics"],
        },
        "release_diff_probe": diff_probe,
        "summary": summarize_trials(control_records),
    }

    if args.json_out:
        out_p = Path(args.json_out)
        out_p.parent.mkdir(parents=True, exist_ok=True)
        out_p.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    if args.jsonl_out:
        jl_p = Path(args.jsonl_out)
        jl_p.parent.mkdir(parents=True, exist_ok=True)
        jl_p.write_text(
            "".join(json.dumps(r, sort_keys=True) + "\n" for r in control_records),
            encoding="utf-8",
        )

    print(json.dumps(report, indent=2))
    return 0 if all_ok else 1


def build_parser() -> argparse.ArgumentParser:
    root = repo_root()
    default_bin = root / "target/field/before/anneal"
    default_work = root / DEFAULT_SCRATCH_ROOT / "calibration"

    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)

    p_list = sub.add_parser("list-scenarios", help="List available offline workflow scenarios")
    p_list.set_defaults(func=cmd_list_scenarios)

    p_lint = sub.add_parser("check-prompts", help="Lint neutral prompts across scenarios and arms")
    p_lint.add_argument("--scenarios", nargs="*", help="Scenario IDs (default: all)")
    p_lint.set_defaults(func=cmd_check_prompts)

    p_prep = sub.add_parser("prepare", help="Prepare disposable workspaces, wrappers, and prompts for trials")
    p_prep.add_argument("--run-dir", required=True, help="Scratch directory under target/field/workflows/<run>")
    p_prep.add_argument("--scenarios", nargs="*", help="Scenario IDs (default: all)")
    p_prep.add_argument("--arms", nargs="*", help="Prompt arms: blind, neutral-listed (default: both)")
    p_prep.add_argument("--anneal-bin", default=str(default_bin), help="Anneal binary to wrap and prime with")
    p_prep.add_argument("--binary-label", help="Human-readable label for the Anneal binary (e.g. before, after)")
    p_prep.add_argument("--force", action="store_true", help="Overwrite existing non-empty run-dir")
    p_prep.add_argument("--json-out", help="Optional path to write manifest JSON")
    p_prep.set_defaults(func=cmd_prepare)

    p_eval = sub.add_parser("evaluate", help="Run external holdout checks and trace analysis")
    p_eval.add_argument("--run-dir", help="Prepared run directory containing harness_state/manifest.json")
    p_eval.add_argument("--trial-dir", help="Single trial workspace directory")
    p_eval.add_argument("--scenario", help="Scenario ID (required with --trial-dir)")
    p_eval.add_argument("--trial-id", help="Trial ID label (optional with --trial-dir)")
    p_eval.add_argument("--arm", help="Arm label (optional with --trial-dir)")
    p_eval.add_argument("--trace-file", help="Wrapper JSONL trace file (optional with --trial-dir)")
    p_eval.add_argument("--anneal-bin", default=str(default_bin), help="Anneal binary for managed verification checks")
    p_eval.add_argument("--binary-label", help="Binary label recorded in output")
    p_eval.add_argument(
        "--subject-kind",
        choices=("blind_developer_trial", "calibration_control"),
        default="blind_developer_trial",
        help="Explicitly label whether records are blind developer trials or calibration controls",
    )
    p_eval.add_argument("--json-out", help="Write full evaluation JSON")
    p_eval.add_argument("--jsonl-out", help="Write per-trial JSONL records")
    p_eval.set_defaults(func=cmd_evaluate)

    p_score = sub.add_parser("score", help="Aggregate evaluation records into JSON and Markdown")
    p_score.add_argument("inputs", nargs="+", help="Evaluation JSON or JSONL files")
    p_score.add_argument("--json-out", help="Write aggregated summary JSON")
    p_score.add_argument("--md-out", help="Write Markdown summary report")
    p_score.set_defaults(func=cmd_score)

    p_cal = sub.add_parser("calibrate", help="Run deterministic calibration controls against an Anneal binary")
    p_cal.add_argument("--anneal-bin", default=str(default_bin), help="Anneal binary to calibrate against")
    p_cal.add_argument("--binary-label", help="Label for the Anneal binary (default: parent dir name)")
    p_cal.add_argument("--scenarios", nargs="*", help="Scenario IDs (default: all)")
    p_cal.add_argument("--work-dir", default=str(default_work), help="Disposable scratch directory")
    p_cal.add_argument("--keep-scratch", action="store_true", help="Keep scratch directory after calibration")
    p_cal.add_argument("--json-out", help="Write calibration summary JSON")
    p_cal.add_argument("--jsonl-out", help="Write calibration control JSONL records")
    p_cal.set_defaults(func=cmd_calibrate)

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    return int(args.func(args))


if __name__ == "__main__":
    raise SystemExit(main())
