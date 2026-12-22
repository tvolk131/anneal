#!/usr/bin/env python3
"""Opt-in regression replay turning the 8 field-coverage false greens into
real failing executable checks and passing repairs using actual `anneal`.

Design constraints enforced by this runner:
  - Executes upstream code ONLY through sealed `anneal` actions on SHA-256 /
    SHA-512 hash-pinned archives and lockfiles.
  - Never uses blanket `anneal verify --strict` or grep-the-mutation shortcuts.
  - Leaves the original corpus (`scripts/fixtures/corpus/`, `scripts/field-coverage/`,
    `docs/benchmarks/field-coverage.*`) completely untouched.
  - Processes repositories serially in disposable scratch under
    `target/next/verification/` (default cap: 1600 MiB <= 1.6 GiB), cleaning
    each checkout immediately after its trial(s).
  - Emits sanitized JSON evidence (`<repo>`, `<home>`, `<scratch>`) with
    independent assertions on baseline, injected failure, and repair.
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

from overlays import (
    MANIFEST_PATH,
    OVERLAYS_DIR,
    REPO_ROOT,
    assert_clean_run,
    assert_injected_failure,
    apply_overlay,
    audit_overlays_no_shortcuts,
    dir_size_bytes,
    load_manifest,
    sanitize_obj,
    sha256_file,
    summarize_actions,
    validate_lockfile_hashes,
)

from bench_common.corpus import (
    corpus_entries,
    git_run,
    locate_or_fetch_tarball,
    prepare_adopted_checkout,
)

AUTHOR = ("Next Verification", "verification@example.invalid")
DEFAULT_ANNEAL = REPO_ROOT / "target" / "next" / "before" / "anneal"
FALLBACK_ANNEAL = REPO_ROOT / "target" / "debug" / "anneal"
DEFAULT_SCRATCH = REPO_ROOT / "target" / "next" / "verification"
DEFAULT_JSON_OUT = REPO_ROOT / "docs" / "benchmarks" / "next-verification.json"
DEFAULT_MAX_SCRATCH_MIB = 1600  # <= 1.6 GiB


def resolve_default_anneal() -> Path:
    if DEFAULT_ANNEAL.is_file():
        return DEFAULT_ANNEAL
    if FALLBACK_ANNEAL.is_file():
        return FALLBACK_ANNEAL
    return DEFAULT_ANNEAL


def load_corpus_specs() -> dict[str, dict[str, Any]]:
    return {cid: entry for (_, cid), entry in corpus_entries().items()}


def run_anneal_json(
    anneal_bin: Path, cwd: Path, args: list[str], timeout_s: int = 300
) -> tuple[int, dict[str, Any]]:
    if "--strict" in args:
        raise ValueError("Refusing to invoke anneal with blanket --strict policy")
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("ANNEAL_HOST_", "ANNEAL_REMOTE_", "ANNEAL_STORE_"))
    }
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    proc = subprocess.run(
        [str(anneal_bin), "--workspace-root", str(cwd), *args],
        capture_output=True,
        text=True,
        env=env,
        timeout=timeout_s,
    )
    out = proc.stdout.strip()
    if out.startswith("{"):
        return proc.returncode, json.loads(out)
    return proc.returncode, {"ok": False, "error": proc.stderr[-800:]}


def read_coverage_snapshot(anneal_bin: Path, root: Path, mutated_paths: list[str]) -> dict[str, Any]:
    rc, cov = run_anneal_json(anneal_bin, root, ["coverage", "--json"])
    status_by_path = {f["path"]: f["status"] for f in (cov.get("files") or [])}
    return {
        "exit": rc,
        "summary": cov.get("summary") or {},
        "mutated_files_status": {p: status_by_path.get(p) for p in mutated_paths},
    }


def compact_verify_record(
    rc: int,
    doc: dict[str, Any],
    assertion_errors: list[str],
    include_actions: bool = True,
) -> dict[str, Any]:
    rec: dict[str, Any] = {
        "exit": rc,
        "ok": doc.get("ok"),
        "complete": doc.get("complete"),
        "blockers_count": len(doc.get("blockers") or []),
        "summary": doc.get("summary"),
        "assertions_passed": len(assertion_errors) == 0,
        "assertion_errors": assertion_errors,
    }
    if include_actions:
        rec["actions"] = summarize_actions(doc)
    return rec


def run_repo_trials(
    repo_id: str,
    repo_trials: list[dict[str, Any]],
    spec: dict[str, Any],
    manifest: dict[str, Any],
    anneal_bin: Path,
    work_root: Path,
    skip_pre_overlay: bool,
) -> tuple[list[dict[str, Any]], int]:
    """Run all trials belonging to `repo_id` serially inside one disposable checkout."""
    tar_path = locate_or_fetch_tarball(spec, anneal_bin)
    repo_dir = work_root / repo_id
    mutated_paths = [t["mutation_path"] for t in repo_trials]
    results: list[dict[str, Any]] = []
    local_peak = 0

    try:
        prepare_adopted_checkout(
            spec, tar_path, repo_dir, author=AUTHOR
        )
        cov_before = read_coverage_snapshot(anneal_bin, repo_dir, mutated_paths)

        # Phase 0: confirm pre-overlay false greens on original corpus adoption
        pre_overlay_by_trial: dict[str, dict[str, Any] | None] = {}
        if skip_pre_overlay:
            for t in repo_trials:
                pre_overlay_by_trial[t["id"]] = None
        else:
            pre_base_rc, pre_base_doc = run_anneal_json(
                anneal_bin, repo_dir, ["verify", "--full", "--json"]
            )
            if pre_base_rc != 0 or pre_base_doc.get("ok") is not True or pre_base_doc.get("complete") is not True:
                raise RuntimeError(
                    f"Pre-overlay clean baseline failed for {repo_id}: rc={pre_base_rc}"
                )
            for t in repo_trials:
                target_file = repo_dir / t["mutation_path"]
                orig = target_file.read_bytes()
                text = orig.decode("utf-8")
                if t["mutation_old"] not in text:
                    raise RuntimeError(f"Mutation anchor missing for {t['id']} in {t['mutation_path']}")
                try:
                    target_file.write_text(
                        text.replace(t["mutation_old"], t["mutation_new"], 1),
                        encoding="utf-8",
                    )
                    fg_rc, fg_doc = run_anneal_json(anneal_bin, repo_dir, ["verify", "--json"])
                finally:
                    target_file.write_bytes(orig)

                fg_confirmed = (
                    fg_rc == 0
                    and fg_doc.get("ok") is True
                    and fg_doc.get("complete") is True
                )
                if not fg_confirmed:
                    raise RuntimeError(
                        f"Expected pre-overlay false green for {t['id']}, got rc={fg_rc} ok={fg_doc.get('ok')} complete={fg_doc.get('complete')}"
                    )
                pre_overlay_by_trial[t["id"]] = {
                    "clean_baseline": {
                        "exit": pre_base_rc,
                        "ok": pre_base_doc.get("ok"),
                        "complete": pre_base_doc.get("complete"),
                        "summary": pre_base_doc.get("summary"),
                    },
                    "mutated_verify": {
                        "exit": fg_rc,
                        "ok": fg_doc.get("ok"),
                        "complete": fg_doc.get("complete"),
                        "summary": fg_doc.get("summary"),
                    },
                    "false_green_confirmed": fg_confirmed,
                }

        # Apply reusable additive overlay and commit to disposable checkout
        touched_files = apply_overlay(repo_id, repo_dir, manifest=manifest)
        git_run(repo_dir, ["add", "-A"], author=AUTHOR)
        git_run(repo_dir, ["commit", "-q", "-m", f"apply additive overlay ({repo_id})"], author=AUTHOR)
        cov_after = read_coverage_snapshot(anneal_bin, repo_dir, mutated_paths)

        # Phase 1: overlaid clean baseline
        base_rc, base_doc = run_anneal_json(anneal_bin, repo_dir, ["verify", "--full", "--json"])

        for t in repo_trials:
            base_errors = assert_clean_run(base_rc, base_doc, t, phase="baseline")

            # Phase 2: inject semantic regression and run ordinary affected verify (NO --strict)
            target_file = repo_dir / t["mutation_path"]
            orig = target_file.read_bytes()
            text = orig.decode("utf-8")
            if t["mutation_old"] not in text:
                raise RuntimeError(f"Mutation anchor missing for {t['id']} in {t['mutation_path']}")
            try:
                target_file.write_text(
                    text.replace(t["mutation_old"], t["mutation_new"], 1),
                    encoding="utf-8",
                )
                inj_rc, inj_doc = run_anneal_json(anneal_bin, repo_dir, ["verify", "--json"])
            finally:
                # Phase 3 setup: repair (revert mutation)
                target_file.write_bytes(orig)

            inj_errors = assert_injected_failure(inj_rc, inj_doc, t)

            # Phase 3: overlaid repair verification
            rep_rc, rep_doc = run_anneal_json(anneal_bin, repo_dir, ["verify", "--full", "--json"])
            rep_errors = assert_clean_run(rep_rc, rep_doc, t, phase="repair")

            trial_passed = not (base_errors or inj_errors or rep_errors)
            results.append(
                {
                    "number": t["number"],
                    "id": t["id"],
                    "repo": repo_id,
                    "cohort": spec["cohort"],
                    "upstream": spec["upstream"],
                    "ref": spec["ref"],
                    "rev": spec["pin"]["rev"],
                    "archive_sha256": spec["pin"]["sha256"],
                    "classification": t["classification"],
                    "upstream_ci_reference": t["upstream_ci_reference"],
                    "mutation_path": t["mutation_path"],
                    "summary": t["summary"],
                    "overlay_description": manifest["overlays"][repo_id]["description"],
                    "overlay_files_touched": touched_files,
                    "coverage_before_overlay": {
                        "summary": cov_before["summary"],
                        "file_status": cov_before["mutated_files_status"].get(t["mutation_path"]),
                    },
                    "coverage_after_overlay": {
                        "summary": cov_after["summary"],
                        "file_status": cov_after["mutated_files_status"].get(t["mutation_path"]),
                    },
                    "pre_overlay": pre_overlay_by_trial[t["id"]],
                    "overlay_baseline": compact_verify_record(base_rc, base_doc, base_errors),
                    "overlay_injected_failure": compact_verify_record(inj_rc, inj_doc, inj_errors),
                    "overlay_repair": compact_verify_record(rep_rc, rep_doc, rep_errors),
                    "all_independent_assertions_passed": trial_passed,
                    "unsupported_cases": t.get("unsupported_cases") or [],
                    "unexecuted_cases": t.get("unexecuted_cases") or [],
                }
            )
            print(
                f"[{t['number']}/8 {t['id']}] class={t['classification']}"
                f" | pre_fg={pre_overlay_by_trial[t['id']]['false_green_confirmed'] if pre_overlay_by_trial[t['id']] else 'skipped'}"
                f" | base={'PASS' if not base_errors else 'FAIL'}"
                f" | injected={'CAUGHT' if not inj_errors else 'MISS'}"
                f" | repair={'PASS' if not rep_errors else 'FAIL'}",
                flush=True,
            )
            if not trial_passed:
                for err in base_errors + inj_errors + rep_errors:
                    print(f"  ASSERTION ERROR: {err}", flush=True)

        local_peak = dir_size_bytes(work_root)
    finally:
        shutil.rmtree(repo_dir, ignore_errors=True)

    return results, local_peak


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--anneal", type=Path, default=None)
    parser.add_argument("--scratch-dir", type=Path, default=DEFAULT_SCRATCH)
    parser.add_argument("--json-out", type=Path, default=DEFAULT_JSON_OUT)
    parser.add_argument("--max-scratch-mib", type=int, default=DEFAULT_MAX_SCRATCH_MIB)
    parser.add_argument(
        "--only",
        help="Comma-separated list of trial IDs or repo IDs to replay.",
    )
    parser.add_argument(
        "--skip-pre-overlay",
        action="store_true",
        help="Skip re-confirming the pre-overlay false green before applying overlays.",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Validate manifest, lockfile hashes, and shortcut audit offline without running anneal.",
    )
    args = parser.parse_args(argv)

    manifest = load_manifest(MANIFEST_PATH)
    shortcut_violations = audit_overlays_no_shortcuts(manifest, OVERLAYS_DIR)
    if shortcut_violations:
        raise SystemExit("Forbidden shortcuts detected:\n  " + "\n  ".join(shortcut_violations))

    lockfile_audits: dict[str, dict[str, Any]] = {}
    for repo_id, overlay in manifest["overlays"].items():
        for lf_rel in overlay.get("lockfiles") or []:
            info = validate_lockfile_hashes(OVERLAYS_DIR / lf_rel)
            if info["missing_hashes"]:
                raise SystemExit(
                    f"Unpinned dependencies in {lf_rel}: {info['missing_hashes']}"
                )
            lockfile_audits[lf_rel] = info

    trials = list(manifest["trials"])
    if args.only:
        wanted = {s.strip() for s in args.only.split(",") if s.strip()}
        trials = [t for t in trials if t["id"] in wanted or t["repo"] in wanted]
        if not trials:
            raise SystemExit(f"No trials matched --only={args.only}")

    if args.dry_run:
        plan = {
            "dry_run": True,
            "trials_selected": [
                {"number": t["number"], "id": t["id"], "repo": t["repo"], "classification": t["classification"]}
                for t in trials
            ],
            "lockfile_audits": lockfile_audits,
            "shortcut_violations": shortcut_violations,
        }
        print(json.dumps(plan, indent=2))
        return 0

    anneal_bin = (args.anneal if args.anneal is not None else resolve_default_anneal()).resolve()
    if not anneal_bin.is_file():
        raise SystemExit(f"Missing anneal binary: {anneal_bin}")
    wrapper_bin = anneal_bin.parent / "anneal-rustc-wrapper"

    corpus_specs = load_corpus_specs()
    scratch = args.scratch_dir.resolve()
    scratch.mkdir(parents=True, exist_ok=True)
    work_root = Path(tempfile.mkdtemp(prefix="replay-", dir=scratch))

    # Group trials by repository while preserving trial order
    repos_order: list[str] = []
    trials_by_repo: dict[str, list[dict[str, Any]]] = {}
    for t in trials:
        r = t["repo"]
        if r not in trials_by_repo:
            repos_order.append(r)
            trials_by_repo[r] = []
        trials_by_repo[r].append(t)

    all_results: list[dict[str, Any]] = []
    peak_scratch_bytes = 0
    t0 = time.monotonic()

    try:
        for repo_id in repos_order:
            repo_results, local_peak = run_repo_trials(
                repo_id=repo_id,
                repo_trials=trials_by_repo[repo_id],
                spec=corpus_specs[repo_id],
                manifest=manifest,
                anneal_bin=anneal_bin,
                work_root=work_root,
                skip_pre_overlay=args.skip_pre_overlay,
            )
            all_results.extend(repo_results)
            peak_scratch_bytes = max(peak_scratch_bytes, local_peak, dir_size_bytes(scratch))
            peak_mib = peak_scratch_bytes / (1024 * 1024)
            if peak_mib > args.max_scratch_mib:
                raise RuntimeError(
                    f"Scratch budget exceeded after {repo_id}: {peak_mib:.1f} MiB > {args.max_scratch_mib} MiB"
                )
    finally:
        shutil.rmtree(work_root, ignore_errors=True)

    all_results.sort(key=lambda r: r["number"])
    elapsed_s = round(time.monotonic() - t0, 2)

    taxonomy_counts = {
        "real_upstream_check": sum(1 for r in all_results if r["classification"] == "real_upstream_check"),
        "focused_new_behavioral_test": sum(1 for r in all_results if r["classification"] == "focused_new_behavioral_test"),
        "unsupported_ci_lanes_documented": sum(len(r["unsupported_cases"]) for r in all_results),
        "unexecuted_ci_lanes_documented": sum(len(r["unexecuted_cases"]) for r in all_results),
    }

    totals = {
        "trials": len(all_results),
        "repositories": len(repos_order),
        "pre_overlay_false_greens_confirmed": sum(
            1 for r in all_results if (r.get("pre_overlay") or {}).get("false_green_confirmed") is True
        ),
        "overlay_baselines_passed": sum(
            1 for r in all_results if r["overlay_baseline"]["assertions_passed"]
        ),
        "overlay_injected_failures_caught": sum(
            1 for r in all_results if r["overlay_injected_failure"]["assertions_passed"]
        ),
        "overlay_repairs_passed": sum(
            1 for r in all_results if r["overlay_repair"]["assertions_passed"]
        ),
        "trials_passing_all_independent_assertions": sum(
            1 for r in all_results if r["all_independent_assertions_passed"]
        ),
        **taxonomy_counts,
    }

    report = sanitize_obj(
        {
            "version": 1,
            "study": "next-verification-false-green-closure",
            "platform": platform.platform(),
            "machine": platform.machine(),
            "python": platform.python_version(),
            "anneal_binary": str(anneal_bin),
            "anneal_sha256": sha256_file(anneal_bin),
            "rustc_wrapper_sha256": sha256_file(wrapper_bin) if wrapper_bin.is_file() else None,
            "elapsed_seconds": elapsed_s,
            "peak_scratch_mib": round(peak_scratch_bytes / (1024 * 1024), 2),
            "max_scratch_mib": args.max_scratch_mib,
            "shortcut_audit": {
                "blanket_strict_used": False,
                "grep_mutation_shortcuts_used": False,
                "violations": shortcut_violations,
            },
            "lockfile_audits": lockfile_audits,
            "totals": totals,
            "trials": all_results,
        },
        extra_roots=[scratch],
    )

    args.json_out.parent.mkdir(parents=True, exist_ok=True)
    args.json_out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(
        f"\nWrote sanitized verification evidence to {args.json_out}"
        f" ({elapsed_s}s, peak scratch {report['peak_scratch_mib']} MiB / {args.max_scratch_mib} MiB)",
        flush=True,
    )
    print(json.dumps(totals, indent=2), flush=True)

    if totals["trials_passing_all_independent_assertions"] != totals["trials"]:
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
