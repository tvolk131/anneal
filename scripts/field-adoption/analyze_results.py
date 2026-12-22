#!/usr/bin/env python3
"""Analyze and compare field adoption study JSON outputs (`before.json` and optional `after.json`)."""

from __future__ import annotations

import argparse
from collections import Counter, defaultdict
import json
from pathlib import Path


def inspect_single(data: dict) -> None:
    s = data["summary"]
    f = s["funnel"]
    print(f"=== {data['label']} ({data['corpus_count']} repos, wall={data['execution_boundary']['total_wall_s']}s, peak_scratch={data['execution_boundary']['serial_scratch_peak_mib']} MiB) ===")
    print("Funnel:", json.dumps(f, indent=2))
    print("CI vs configured:", json.dumps(s["ci_vs_configured"], indent=2))
    print("Safety & collisions:", json.dumps(s["safety_and_collisions"], indent=2))
    print("Blockers overall:", json.dumps(s["blockers_overall"], indent=2))
    print("By observed ecosystem:", json.dumps(s["by_observed_ecosystem"], indent=2))

    # Surface any post-init load errors!
    load_errs = [r for r in data["repos"] if r["adoption_tier"] == "scaffolded_load_error"]
    if load_errs:
        print(f"\n!!! LOAD ERRORS ({len(load_errs)}) !!!")
        for r in load_errs:
            print(f"  {r['id']} ({r['repo']}): desc_rc={r['post_init']['describe_rc']} doc_ok={r['post_init']['doctor_ok']}")
            if r["post_init"]["describe_stderr"]:
                print(f"    desc_stderr: {r['post_init']['describe_stderr']}")
            if r["post_init"]["doctor_issues"]:
                print(f"    doc_issues: {r['post_init']['doctor_issues']}")

    # Inspect skipped reasons and notes for every supported-ecosystem repo that wasn't scaffolded
    print("\n=== NOT SCAFFOLDED (SUPPORTED ECOSYSTEM) ===")
    for r in data["repos"]:
        if r["adoption_tier"] == "not_scaffolded_supported_ecosystem":
            sp = r["init_proposal"]["skipped_projects"]
            notes = r["init_proposal"]["notes_sample"]
            scripts = r["ground_truth"]["root_pkg_scripts_sample"]
            print(f"  {r['id']:<22} [{r['ground_truth']['observed_primary']:<13}] blockers={r['blocker_codes']}")
            for p in sp[:3]:
                print(f"    skip {p['dir']}/{p['manifest']}: {p['reason']}")
            for n in notes[:3]:
                print(f"    note: {n}")
            if scripts:
                print(f"    root scripts: {scripts}")

    # Inspect build-only repos
    print("\n=== SCAFFOLDED BUILD-ONLY (NO TEST TARGET) ===")
    for r in data["repos"]:
        if r["adoption_tier"] == "scaffolded_build_only":
            print(f"  {r['id']:<22} [{r['ground_truth']['observed_primary']:<13}] rules={r['post_init']['loaded_rules']} supports={r['post_init']['loaded_supports']}")
            for n in r["init_proposal"]["notes_sample"][:4]:
                print(f"    note: {n}")
            if r["ground_truth"]["root_pkg_scripts_sample"]:
                print(f"    root scripts: {r['ground_truth']['root_pkg_scripts_sample']}")

    # Inspect 'other' notes/skipped reasons to see if there are recurring unclassified issues
    other_reasons = Counter()
    for r in data["repos"]:
        for p in r["init_proposal"]["skipped_projects"]:
            if p["blocker"] == "other":
                other_reasons[f"{p['manifest']}: {p['reason'][:120]}"] += 1
        for n in r["init_proposal"]["notes_sample"]:
            if "add `.anneal/`" in n:
                continue
            other_reasons[f"note: {n[:120]}"] += 1
    print("\n=== TOP UNCLASSIFIED / INTERESTING SKIPPED REASONS & NOTES ===")
    for msg, cnt in other_reasons.most_common(35):
        print(f"  [{cnt:2d}] {msg}")

    # Inspect scaffolded_needs_prereq breakdown
    print("\n=== SCAFFOLDED NEEDS PREREQ ===")
    for r in data["repos"]:
        if r["adoption_tier"] == "scaffolded_needs_prereq":
            print(
                f"  {r['id']:<22} [{r['ground_truth']['observed_primary']:<13}] "
                f"targets={r['post_init']['loaded_target_count']} "
                f"warnings={r['post_init']['doctor_warnings'][:2]}"
            )


def compare(before: dict, after: dict) -> None:
    print("\n=== BEFORE vs AFTER COMPARISON ===")
    bf = before["summary"]["funnel"]
    af = after["summary"]["funnel"]
    for k in bf:
        if bf[k] != af[k]:
            print(f"  funnel.{k}: {bf[k]} -> {af[k]} ({af[k] - bf[k]:+d})")
        else:
            print(f"  funnel.{k}: {bf[k]} (unchanged)")

    bci = before["summary"]["ci_vs_configured"]
    aci = after["summary"]["ci_vs_configured"]
    print(
        f"  ci_checks_covered: {bci['total_ci_checks_covered_by_init']}/{bci['total_parsed_ci_checks']} "
        f"({bci['ci_check_coverage_pct']}%) -> "
        f"{aci['total_ci_checks_covered_by_init']}/{aci['total_parsed_ci_checks']} "
        f"({aci['ci_check_coverage_pct']}%)"
    )

    b_by_id = {r["id"]: r for r in before["repos"]}
    a_by_id = {r["id"]: r for r in after["repos"]}
    print("\n=== PER-REPO CHANGES ===")
    changed = 0
    for rid, br in b_by_id.items():
        ar = a_by_id[rid]
        diffs = []
        if br["adoption_tier"] != ar["adoption_tier"]:
            diffs.append(f"tier: {br['adoption_tier']} -> {ar['adoption_tier']}")
        if br["post_init"]["loaded_target_count"] != ar["post_init"]["loaded_target_count"]:
            diffs.append(
                f"targets: {br['post_init']['loaded_target_count']} -> {ar['post_init']['loaded_target_count']}"
            )
        if br["post_init"]["has_configured_test"] != ar["post_init"]["has_configured_test"]:
            diffs.append(
                f"has_test: {br['post_init']['has_configured_test']} -> {ar['post_init']['has_configured_test']}"
            )
        if br["init_proposal"]["ci_checks_covered"] != ar["init_proposal"]["ci_checks_covered"]:
            diffs.append(
                f"ci_covered: {br['init_proposal']['ci_checks_covered']}/{br['init_proposal']['ci_checks_total']} -> "
                f"{ar['init_proposal']['ci_checks_covered']}/{ar['init_proposal']['ci_checks_total']}"
            )
        if br["blocker_codes"] != ar["blocker_codes"]:
            added = sorted(set(ar["blocker_codes"]) - set(br["blocker_codes"]))
            removed = sorted(set(br["blocker_codes"]) - set(ar["blocker_codes"]))
            if added or removed:
                diffs.append(f"blockers: -{removed} +{added}")
        if diffs:
            changed += 1
            print(f"  {rid:<22}: " + "; ".join(diffs))
    print(f"Total repos with changed outcome: {changed}/{len(b_by_id)}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path, nargs="?")
    args = parser.parse_args()

    bdata = json.loads(args.before.read_text(encoding="utf-8"))
    inspect_single(bdata)
    if args.after:
        adata = json.loads(args.after.read_text(encoding="utf-8"))
        compare(bdata, adata)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
