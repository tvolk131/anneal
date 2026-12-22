#!/usr/bin/env python3
"""Build sanitized combined evidence JSON (`docs/benchmarks/field-adoption.json`) from before/after runs."""

from __future__ import annotations

import argparse
import json
from pathlib import Path


def compact_repo(r: dict) -> dict:
    return {
        "id": r["id"],
        "repo": r["repo"],
        "commit": r["commit"],
        "archive_sha256": r["archive_sha256"],
        "archive_bytes": r["archive_bytes"],
        "stratum": r["stratum"],
        "observed_primary": r["ground_truth"]["observed_primary"],
        "ecosystems_present": r["ground_truth"]["ecosystems_present"],
        "github_workflows": r["ground_truth"]["github_workflows"],
        "has_build_name_collision": r["ground_truth"]["has_build_name_collision"],
        "adoption_tier": r["adoption_tier"],
        "blocker_codes": r["blocker_codes"],
        "adopted_target_count": r["init_proposal"]["adopted_target_count"],
        "loaded_target_count": r["post_init"]["loaded_target_count"],
        "loaded_rules": r["post_init"]["loaded_rules"],
        "loaded_supports": r["post_init"]["loaded_supports"],
        "has_configured_test": r["post_init"]["has_configured_test"],
        "used_build_anneal": any("BUILD.anneal" in f for f in r["post_init"]["created_files"]),
        "describe_post_ok": r["post_init"]["describe_ok"],
        "doctor_post_ok": r["post_init"]["doctor_ok"],
        "ci_checks_covered": r["init_proposal"]["ci_checks_covered"],
        "ci_checks_total": r["init_proposal"]["ci_checks_total"],
        "remaining_gap_categories": r["init_proposal"]["remaining_gap_categories"],
        "toolchain_hints": r["init_proposal"]["toolchain_hints"],
        "service_needs": r["init_proposal"]["service_needs"],
        "timings_ms": r["timings_ms"],
        "live_scratch_mib": r.get("live_scratch_mib"),
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", type=Path, required=True)
    parser.add_argument("--after", type=Path)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()

    before = json.loads(args.before.read_text(encoding="utf-8"))
    out = {
        "schema_version": 1,
        "corpus_manifest": "scripts/field-adoption/corpus.json",
        "corpus_count": before["corpus_count"],
        "host": before["host"],
        "before": {
            "label": before["label"],
            "binary_sha256": before["binary_sha256"],
            "execution_boundary": before["execution_boundary"],
            "summary": before["summary"],
            "repos": [compact_repo(r) for r in before["repos"]],
        },
    }

    if args.after and args.after.is_file():
        after = json.loads(args.after.read_text(encoding="utf-8"))
        b_map = {r["id"]: r for r in before["repos"]}
        a_map = {r["id"]: r for r in after["repos"]}
        deltas = []
        for rid, br in b_map.items():
            ar = a_map[rid]
            change = {}
            if br["adoption_tier"] != ar["adoption_tier"]:
                change["tier"] = [br["adoption_tier"], ar["adoption_tier"]]
            if br["post_init"]["loaded_target_count"] != ar["post_init"]["loaded_target_count"]:
                change["loaded_target_count"] = [
                    br["post_init"]["loaded_target_count"],
                    ar["post_init"]["loaded_target_count"],
                ]
            if br["post_init"]["has_configured_test"] != ar["post_init"]["has_configured_test"]:
                change["has_configured_test"] = [
                    br["post_init"]["has_configured_test"],
                    ar["post_init"]["has_configured_test"],
                ]
            if br["init_proposal"]["ci_checks_covered"] != ar["init_proposal"]["ci_checks_covered"]:
                change["ci_checks_covered"] = [
                    br["init_proposal"]["ci_checks_covered"],
                    ar["init_proposal"]["ci_checks_covered"],
                ]
            if br["blocker_codes"] != ar["blocker_codes"]:
                change["blocker_codes"] = [br["blocker_codes"], ar["blocker_codes"]]
            b_pnpm_gap = br["init_proposal"]["remaining_gap_categories"].get("pnpm_version", 0)
            a_pnpm_gap = ar["init_proposal"]["remaining_gap_categories"].get("pnpm_version", 0)
            if b_pnpm_gap != a_pnpm_gap:
                change["init_pnpm_version_gap"] = [b_pnpm_gap, a_pnpm_gap]
            if change:
                deltas.append({"id": rid, "repo": br["repo"], **change})

        out["after"] = {
            "label": after["label"],
            "binary_sha256": after["binary_sha256"],
            "execution_boundary": after["execution_boundary"],
            "summary": after["summary"],
            "repos": [compact_repo(r) for r in after["repos"]],
        }
        out["deltas"] = deltas

    # Verify zero local path leaks in serialized JSON.
    encoded = json.dumps(out, indent=2) + "\n"
    for forbidden in ("/Users/", "/home/", "/private/var/"):
        if forbidden in encoded:
            raise RuntimeError(f"sanitization check failed: found {forbidden!r} in output")

    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(encoded, encoding="utf-8")
    print(f"Wrote sanitized evidence ({len(encoded)} bytes) to {args.out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
