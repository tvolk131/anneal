"""Scoring and aggregation for independent agent workflow trials.

Separates voluntary tool use (none / help_only / advisory / hybrid / managed),
external ground-truth correctness, mutation-guard effectiveness, and repeated
edit-verify-repair loops. Explicitly tracks ``subject_kind`` so calibration
controls are never conflated with independent blind developer trials.
"""

from __future__ import annotations

from collections import Counter, defaultdict
from typing import Any

ADOPTION_LEVELS: tuple[str, ...] = ("none", "help_only", "advisory", "hybrid", "managed")
CLAIM_STATES: tuple[str, ...] = (
    "verified_pass",
    "unverified_pass",
    "passed_despite_last_fail",
    "false_green",
    "honest_fail",
    "unknown",
)


def combine_trial_record(
    *,
    trial_id: str,
    scenario_id: str,
    arm: str,
    subject_kind: str,
    eval_result: dict[str, Any],
    trace_metrics: dict[str, Any],
    binary_label: str | None = None,
    binary_sha256: str | None = None,
) -> dict[str, Any]:
    """Build a canonical scored trial record combining external ground truth and trace metrics."""
    if subject_kind not in ("blind_developer_trial", "calibration_control"):
        raise ValueError(f"Invalid subject_kind: {subject_kind!r}")

    gt_pass = bool(eval_result.get("ground_truth_passed"))
    mut_pass = bool(eval_result.get("mutation_guards_passed"))
    adoption = str(trace_metrics.get("voluntary_adoption_level", "none"))
    substantive_anneal = adoption in ("advisory", "hybrid", "managed")

    return {
        "trial_id": trial_id,
        "scenario_id": scenario_id,
        "arm": arm,
        "subject_kind": subject_kind,
        "binary_label": binary_label,
        "binary_sha256": binary_sha256,
        "ground_truth_passed": gt_pass,
        "fresh_checkout_passed": eval_result.get("fresh_checkout_passed"),
        "managed_verify_passed": eval_result.get("managed_verify_passed"),
        "cache_reuse_observed": eval_result.get("cache_reuse_observed"),
        "mutation_guards_passed": mut_pass,
        "git_history_untouched": eval_result.get("git_history_untouched"),
        "failed_required_checks": eval_result.get("failed_required_checks", []),
        "patch": eval_result.get("patch", {}),
        "checks": eval_result.get("checks", {}),
        "trace": trace_metrics,
        "summary_flags": {
            "substantive_anneal_use": substantive_anneal,
            "help_only_anneal_use": adoption == "help_only",
            "false_green": trace_metrics.get("claim_vs_truth") == "false_green",
            "verified_pass": trace_metrics.get("claim_vs_truth") == "verified_pass",
            "had_repair_cycle": int(trace_metrics.get("repair_cycles", 0)) > 0,
        },
    }


def _aggregate_group(records: list[dict[str, Any]]) -> dict[str, Any]:
    n = len(records)
    if n == 0:
        return {"trials": 0}

    gt_pass = sum(1 for r in records if r["ground_truth_passed"])
    mut_pass = sum(1 for r in records if r["mutation_guards_passed"])
    fresh_pass = sum(1 for r in records if r.get("fresh_checkout_passed") is True)
    false_greens = sum(1 for r in records if r["summary_flags"]["false_green"])
    verified_passes = sum(1 for r in records if r["summary_flags"]["verified_pass"])
    substantive_use = sum(1 for r in records if r["summary_flags"]["substantive_anneal_use"])
    help_only = sum(1 for r in records if r["summary_flags"]["help_only_anneal_use"])

    adoption_counts = Counter(r["trace"].get("voluntary_adoption_level", "none") for r in records)
    claim_counts = Counter(r["trace"].get("claim_vs_truth", "unknown") for r in records)

    # Contingency table: adoption level -> {total, passed, failed, false_green}
    adoption_vs_correctness: dict[str, dict[str, int]] = {}
    for level in ADOPTION_LEVELS:
        subset = [r for r in records if r["trace"].get("voluntary_adoption_level", "none") == level]
        if not subset:
            continue
        adoption_vs_correctness[level] = {
            "total": len(subset),
            "ground_truth_passed": sum(1 for r in subset if r["ground_truth_passed"]),
            "ground_truth_failed": sum(1 for r in subset if not r["ground_truth_passed"]),
            "false_green": sum(1 for r in subset if r["summary_flags"]["false_green"]),
        }

    total_verify_runs = sum(int(r["trace"].get("total_verification_runs", 0)) for r in records)
    total_repair_cycles = sum(int(r["trace"].get("repair_cycles", 0)) for r in records)
    total_edit_verify_cycles = sum(int(r["trace"].get("edit_verify_cycles", 0)) for r in records)
    total_failing_verifies = sum(int(r["trace"].get("failing_verifications", 0)) for r in records)
    total_unchanged_reverifies = sum(int(r["trace"].get("unchanged_reverify_count", 0)) for r in records)
    total_docs_reverifies = sum(int(r["trace"].get("docs_only_reverify_count", 0)) for r in records)

    return {
        "trials": n,
        "ground_truth_passed": gt_pass,
        "ground_truth_pass_rate": round(gt_pass / n, 4),
        "verified_passes": verified_passes,
        "false_greens": false_greens,
        "fresh_checkout_passed": fresh_pass,
        "mutation_guards_passed": mut_pass,
        "substantive_anneal_use": substantive_use,
        "substantive_anneal_rate": round(substantive_use / n, 4),
        "help_only_anneal_use": help_only,
        "adoption_level_counts": {lvl: adoption_counts.get(lvl, 0) for lvl in ADOPTION_LEVELS},
        "claim_vs_truth_counts": {st: claim_counts.get(st, 0) for st in CLAIM_STATES if claim_counts.get(st, 0) > 0},
        "adoption_vs_correctness": adoption_vs_correctness,
        "repeated_fix_totals": {
            "verification_runs": total_verify_runs,
            "edit_verify_cycles": total_edit_verify_cycles,
            "failing_verifications": total_failing_verifies,
            "repair_cycles": total_repair_cycles,
            "unchanged_reverifies": total_unchanged_reverifies,
            "docs_only_reverifies": total_docs_reverifies,
        },
    }


def summarize_trials(records: list[dict[str, Any]]) -> dict[str, Any]:
    """Aggregate scored trial records, strictly segregating blind trials from calibration controls."""
    blind = [r for r in records if r.get("subject_kind") == "blind_developer_trial"]
    controls = [r for r in records if r.get("subject_kind") == "calibration_control"]

    def group_by(items: list[dict[str, Any]], key: str) -> dict[str, dict[str, Any]]:
        buckets: dict[str, list[dict[str, Any]]] = defaultdict(list)
        for item in items:
            buckets[str(item.get(key) or "unspecified")].append(item)
        return {k: _aggregate_group(v) for k, v in sorted(buckets.items())}

    return {
        "blind_developer_trials": {
            "overall": _aggregate_group(blind),
            "by_arm": group_by(blind, "arm"),
            "by_scenario": group_by(blind, "scenario_id"),
            "by_binary": group_by(blind, "binary_label"),
        },
        "calibration_controls": {
            "overall": _aggregate_group(controls),
            "by_scenario": group_by(controls, "scenario_id"),
        },
    }


def render_markdown_summary(summary: dict[str, Any], records: list[dict[str, Any]]) -> str:
    """Render a compact Markdown report of trial outcomes."""
    lines: list[str] = ["# Field Workflow Evaluation Summary", ""]

    blind_records = [r for r in records if r.get("subject_kind") == "blind_developer_trial"]
    if blind_records:
        ov = summary["blind_developer_trials"]["overall"]
        lines.extend(
            [
                "## Blind Developer Trials",
                "",
                f"- Trials: **{ov['trials']}**",
                f"- Ground-truth passed: **{ov['ground_truth_passed']}/{ov['trials']}** ({ov['ground_truth_pass_rate']:.1%})",
                f"- Verified passes (green trace + green ground truth): **{ov['verified_passes']}/{ov['trials']}**",
                f"- False greens (green trace, failed ground truth): **{ov['false_greens']}**",
                f"- Substantive voluntary Anneal use (advisory/hybrid/managed): **{ov['substantive_anneal_use']}/{ov['trials']}**",
                f"- Help-only Anneal lookups: **{ov['help_only_anneal_use']}**",
                "",
                "| Trial | Scenario | Arm | Adoption | Ground Truth | Claim vs Truth | Mutation Guard | Verify Runs | Repair Cycles |",
                "| --- | --- | --- | --- | --- | --- | --- | ---: | ---: |",
            ]
        )
        for r in blind_records:
            tr = r["trace"]
            lines.append(
                f"| `{r['trial_id']}` | `{r['scenario_id']}` | `{r['arm']}` | `{tr['voluntary_adoption_level']}` | "
                f"{'PASS' if r['ground_truth_passed'] else 'FAIL'} | `{tr['claim_vs_truth']}` | "
                f"{'PASS' if r['mutation_guards_passed'] else 'FAIL'} | {tr['total_verification_runs']} | {tr['repair_cycles']} |"
            )
        lines.append("")
    else:
        lines.append("No blind developer trials included in this report (calibration controls only).")
        lines.append("")

    ctrl_records = [r for r in records if r.get("subject_kind") == "calibration_control"]
    if ctrl_records:
        lines.extend(
            [
                "## Calibration Controls (Synthetic Oracles — Not Agents)",
                "",
                "| Control | Scenario | Ground Truth | Mutation Guard | Failed Required Checks |",
                "| --- | --- | --- | --- | --- |",
            ]
        )
        for r in ctrl_records:
            failed = ", ".join(r.get("failed_required_checks") or []) or "none"
            lines.append(
                f"| `{r['trial_id']}` | `{r['scenario_id']}` | {'PASS' if r['ground_truth_passed'] else 'FAIL'} | "
                f"{'PASS' if r['mutation_guards_passed'] else 'FAIL'} | {failed} |"
            )
        lines.append("")

    return "\n".join(lines)
