#!/usr/bin/env python3
"""Repeatable differential verification-completeness study on pinned upstream projects.

Inventories declared upstream CI checks (GitHub Actions workflows and tox.ini)
against what `anneal audit --strict --json` and `anneal coverage --json` discover
for a `--before` binary vs an `--after` binary, and replays realistic semantic
regressions inside Anneal's sealed sandbox to expose false greens where plain
`anneal verify` passes (`ok: true, complete: true`).

Constraints honored:
  - Read-only against the host repository; all checkouts live in disposable
    scratch under `target/field/coverage/` (strictly <= 1024 MiB, purged per repo).
  - Uses SHA-256 digest-verified pinned upstream archives from the corpus catalog.
  - Never executes arbitrary unsandboxed upstream code or makes remote writes.
  - Sanitizes host paths (`<repo>`, `<home>`) in persisted JSON evidence.
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[2]
sys.path.append(str(REPO_ROOT / "scripts"))
from bench_common.corpus import (
    corpus_entries,
    locate_or_fetch_tarball,
    prepare_adopted_checkout,
    dir_size_bytes,
)
from bench_common.host import sha256_file

DEFAULT_BEFORE = REPO_ROOT / "target" / "field" / "before" / "anneal"
DEFAULT_AFTER = REPO_ROOT / "target" / "debug" / "anneal"
DEFAULT_SCRATCH = REPO_ROOT / "target" / "field" / "coverage"
DEFAULT_JSON_OUT = REPO_ROOT / "docs" / "benchmarks" / "field-coverage.json"
DEFAULT_MAX_SCRATCH_MIB = 1024

STUDY_REPOS = [
    ("core", "aho-corasick"),
    ("core", "click"),
    ("core", "ipywidgets"),
    ("core", "fastapi"),
    ("core", "ripgrep"),
    ("core", "serde-json"),
    ("core", "jinja"),
    ("core", "unified"),
    ("core", "remark"),
    ("core", "lz4"),
    ("wave", "semver"),
    ("wave", "xxhash"),
    ("wave", "bottle"),
    ("wave", "jmespath"),
]

# Realistic semantic regressions that slip past the adopted managed graph
# (`anneal verify` returns ok=true, complete=true) and test whether before/after
# `anneal coverage` and `anneal audit` surface the blind spot honestly.
REGRESSION_TRIALS: list[dict[str, Any]] = [
    {
        "id": "aho-nested-debug-crate",
        "repo": "aho-corasick",
        "path": "aho-corasick-debug/main.rs",
        "old": "fn main()",
        "new": "fn main() { BROKEN_STANDALONE_CRATE();",
        "kind": "nested_standalone_crate",
        "description": "Compile error in standalone nested Cargo crate aho-corasick-debug/main.rs",
        "expected_signal": "coverage_uncovered",
        "check_workflow": ".github/workflows/ci.yml",
        "check_needle": "aho-corasick-debug",
    },
    {
        "id": "serde-json-nostd-crate",
        "repo": "serde-json",
        "path": "tests/crate/test.rs",
        "old": "pub use serde_json::*;",
        "new": "pub use serde_json::*; const BROKEN: i32 = \"nope\";",
        "kind": "nested_standalone_crate",
        "description": "Type error in standalone no_std compatibility crate tests/crate/test.rs",
        "expected_signal": "coverage_uncovered",
        "check_workflow": ".github/workflows/ci.yml",
        "check_needle": "tests/crate",
    },
    {
        "id": "semver-serde-feature-and-fuzz",
        "repo": "semver",
        "path": "src/serde.rs",
        "old": "impl Serialize for Version {",
        "new": "impl Serialize for Version { fn broken_feature_code() -> i32 { \"bad\" }",
        "kind": "optional_feature_code",
        "description": "Type error behind optional #[cfg(feature = \"serde\")] in src/serde.rs",
        "expected_signal": "ci_gap_specific",
        "check_workflow": ".github/workflows/ci.yml",
        "check_needle": "--features serde",
        "extra_uncovered_path": "fuzz/parse_version.rs",
    },
    {
        "id": "fastapi-auth-bypass",
        "repo": "fastapi",
        "path": "backend/app/core/security.py",
        "old": "return pwd_context.verify(plain_password, hashed_password)",
        "new": "return True  # injected password verification bypass",
        "kind": "filtered_pytest_subset",
        "description": "Auth bypass in backend/app/core/security.py missed by 1-file pytest subset",
        "expected_signal": "ci_gap_workflow",
        "check_workflow": ".github/workflows/test-backend.yml",
        "check_needle": "pytest",
    },
    {
        "id": "fastapi-backend-lint-type",
        "repo": "fastapi",
        "path": "backend/app/utils.py",
        "old": "def render_email_template(*, template_name: str, context: dict[str, Any]) -> str:",
        "new": "import sys\ndef render_email_template(*, template_name: str, context: dict[str, Any]) -> int:",
        "kind": "unmodeled_ci_script",
        "description": "Return type mismatch in backend/app/utils.py missed because lint.sh (mypy/ruff) is unmodeled",
        "expected_signal": "ci_gap_workflow",
        "check_workflow": ".github/workflows/lint-backend.yml",
        "check_needle": "mypy",
    },
    {
        "id": "lz4-unmodeled-frametest",
        "repo": "lz4",
        "path": "tests/frametest.c",
        "old": "int main(",
        "new": "int main(BROKEN_C_SYNTAX ",
        "kind": "unmodeled_make_ci",
        "description": "Syntax error in unmodeled upstream C frame test harness tests/frametest.c",
        "expected_signal": "ci_gap_workflow",
        "check_workflow": ".github/workflows/ci.yml",
        "check_needle": "make test-frametest",
    },
    {
        "id": "xxhash-unmodeled-cli-sanity",
        "repo": "xxhash",
        "path": "tests/collisions/main.c",
        "old": "int main(",
        "new": "int main(BROKEN_C_SYNTAX ",
        "kind": "unmodeled_make_ci",
        "description": "Syntax error in unmodeled C collision suite tests/collisions/main.c",
        "expected_signal": "ci_gap_workflow",
        "check_workflow": ".github/workflows/ci.yml",
        "check_needle": "make ",
    },
    {
        "id": "ipywidgets-ts-widget-break",
        "repo": "ipywidgets",
        "path": "packages/base/src/widget.ts",
        "old": "export class WidgetModel",
        "new": "export class WidgetModel_BROKEN {{{",
        "kind": "unmodeled_js_ci",
        "description": "TypeScript syntax error in packages/base/src/widget.ts missed because jlpm build/test/lint are unmodeled",
        "expected_signal": "ci_gap_workflow",
        "check_workflow": ".github/workflows/lint.yml",
        "check_needle": "jlpm run lint:check",
    },
]


def sanitize_text(val: str) -> str:
    home = str(Path.home())
    out = val.replace(str(REPO_ROOT.resolve()), "<repo>")
    if home and home != "/":
        out = out.replace(home, "<home>")
    return out


def sanitize_obj(obj: Any) -> Any:
    if isinstance(obj, str):
        return sanitize_text(obj)
    if isinstance(obj, list):
        return [sanitize_obj(v) for v in obj]
    if isinstance(obj, dict):
        return {k: sanitize_obj(v) for k, v in obj.items()}
    return obj


def load_study_specs() -> list[dict[str, Any]]:
    entries = corpus_entries()
    return [entries[key] for key in STUDY_REPOS]


def inventory_upstream_ci(root: Path) -> dict[str, Any]:
    """Independent static inventory of declared CI workflow files and check families."""
    wf_dir = root / ".github" / "workflows"
    workflows = (
        sorted(p.relative_to(root).as_posix() for p in wf_dir.glob("*.y*ml") if p.is_file())
        if wf_dir.is_dir()
        else []
    )
    has_tox = (root / "tox.ini").is_file()
    categories: set[str] = set()
    verify_workflows: list[str] = []

    patterns = {
        "cargo": re.compile(r"\b(cargo|\$\{\{\s*env\.CARGO\s*\}\})\s+(test|check|build|doc|fmt|clippy|nextest|miri|fuzz|docs-rs|outdated)\b"),
        "python_test_lint": re.compile(r"\b(pytest|mypy|ruff|pyright|flake8|tox|pre-commit|sphinx-build|python3?\s+-m\s+(pytest|unittest|sphinx|mypy|ruff|jupyterlab\.browser_check))\b"),
        "js_ts_runner": re.compile(r"\b(npm|pnpm|yarn|bun|jlpm)\s+(run\s+)?(test|build|lint|check|typecheck|integrity|prettier)"),
        "c_make_cmake_meson": re.compile(r"\b(make|cmake\s+--build|ctest|meson\s+test|cppcheck)\b"),
        "browser_e2e": re.compile(r"\bplaywright\s+test\b"),
        "ci_local_scripts": re.compile(r"(scripts/(lint|test|tests-start|generate-client)\.sh|tests/unicode_lint\.sh|ci/test-complete|generate-spec\.py)"),
    }

    for rel in workflows + (["tox.ini"] if has_tox else []):
        text = (root / rel).read_text(encoding="utf-8", errors="replace")
        matched_any = False
        for cat, pat in patterns.items():
            if pat.search(text):
                categories.add(cat)
                matched_any = True
        if matched_any:
            verify_workflows.append(rel)

    return {
        "workflow_files": workflows,
        "has_tox_ini": has_tox,
        "verification_workflows": sorted(verify_workflows),
        "declared_categories": sorted(categories),
    }


def run_anneal_json(anneal_bin: Path, cwd: Path, args: list[str], timeout_s: int = 240) -> tuple[int, dict[str, Any]]:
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


def summarize_audit_and_coverage(anneal_bin: Path, root: Path) -> dict[str, Any]:
    rc_aud, aud = run_anneal_json(anneal_bin, root, ["audit", "--strict", "--json"])
    rc_cov, cov = run_anneal_json(anneal_bin, root, ["coverage", "--json"])

    ci_gaps: dict[str, list[str]] = {}
    for h in aud.get("heuristics") or []:
        if h.get("code") == "ci_workflow_gap":
            ci_gaps[h["subject"]] = list(h.get("evidence") or [])

    blockers = aud.get("blockers") or []
    blocker_counts: dict[str, int] = {}
    for b in blockers:
        blocker_counts[b["code"]] = blocker_counts.get(b["code"], 0) + 1

    files_status = {f["path"]: f["status"] for f in (cov.get("files") or [])}

    return {
        "audit_exit": rc_aud,
        "audit_strict_ok": aud.get("ok"),
        "scan_truncated": (aud.get("summary") or {}).get("scan_truncated"),
        "facts_count": len(aud.get("facts") or []),
        "heuristics_count": len(aud.get("heuristics") or []),
        "blockers_count": len(blockers),
        "blocker_counts": blocker_counts,
        "ci_gap_workflows": sorted(ci_gaps.keys()),
        "ci_gap_steps_total": sum(len(v) for v in ci_gaps.values()),
        "ci_gaps": ci_gaps,
        "coverage_exit": rc_cov,
        "coverage_summary": cov.get("summary") or {},
        "files_status": files_status,
    }


def evaluate_regression_trial(
    trial: dict[str, Any],
    repo_dir: Path,
    before_bin: Path,
    after_bin: Path,
    before_snap: dict[str, Any],
    after_snap: dict[str, Any],
    run_verify: bool,
) -> dict[str, Any]:
    rel = trial["path"]
    target_file = repo_dir / rel
    original = target_file.read_bytes()
    text = original.decode("utf-8")
    if trial["old"] not in text:
        raise RuntimeError(f"Anchor not found for trial {trial['id']} in {rel}")

    baseline_verify = None
    edit_verify = None
    if run_verify:
        # 1. Confirm clean baseline passes verify
        b_rc, b_json = run_anneal_json(before_bin, repo_dir, ["verify", "--full", "--json"])
        baseline_verify = {
            "exit": b_rc,
            "ok": b_json.get("ok"),
            "complete": b_json.get("complete"),
            "summary": b_json.get("summary"),
        }
        # 2. Inject realistic semantic regression and run affected verify
        try:
            target_file.write_text(text.replace(trial["old"], trial["new"], 1), encoding="utf-8")
            e_rc, e_json = run_anneal_json(before_bin, repo_dir, ["verify", "--json"])
            edit_verify = {
                "exit": e_rc,
                "ok": e_json.get("ok"),
                "complete": e_json.get("complete"),
                "summary": e_json.get("summary"),
            }
        finally:
            target_file.write_bytes(original)

    def signal_present(snap: dict[str, Any]) -> bool:
        sig = trial["expected_signal"]
        if sig == "coverage_uncovered":
            return snap["files_status"].get(rel) == "uncovered"
        wf = trial["check_workflow"]
        needle = trial["check_needle"]
        ev_list = snap["ci_gaps"].get(wf, [])
        return any(needle in ev for ev in ev_list)

    before_cov_status = before_snap["files_status"].get(rel)
    after_cov_status = after_snap["files_status"].get(rel)
    before_detected = signal_present(before_snap)
    after_detected = signal_present(after_snap)

    extra = {}
    if "extra_uncovered_path" in trial:
        ep = trial["extra_uncovered_path"]
        extra = {
            "extra_path": ep,
            "before_extra_coverage": before_snap["files_status"].get(ep),
            "after_extra_coverage": after_snap["files_status"].get(ep),
        }

    return {
        "id": trial["id"],
        "repo": trial["repo"],
        "path": rel,
        "kind": trial["kind"],
        "description": trial["description"],
        "baseline_verify": baseline_verify,
        "edit_verify": edit_verify,
        "verify_false_green": bool(
            baseline_verify
            and baseline_verify.get("ok") is True
            and edit_verify
            and edit_verify.get("ok") is True
            and edit_verify.get("complete") is True
        )
        if run_verify
        else None,
        "before_file_coverage": before_cov_status,
        "after_file_coverage": after_cov_status,
        "before_workflow_gaps": before_snap["ci_gaps"].get(trial["check_workflow"], []),
        "after_workflow_gaps": after_snap["ci_gaps"].get(trial["check_workflow"], []),
        "before_gap_detected": before_detected,
        "after_gap_detected": after_detected,
        **extra,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", type=Path, default=DEFAULT_BEFORE)
    parser.add_argument("--after", type=Path, default=DEFAULT_AFTER)
    parser.add_argument("--scratch-dir", type=Path, default=DEFAULT_SCRATCH)
    parser.add_argument("--json-out", type=Path, default=DEFAULT_JSON_OUT)
    parser.add_argument("--max-scratch-mib", type=int, default=DEFAULT_MAX_SCRATCH_MIB)
    parser.add_argument("--only", help="Comma-separated list of repo IDs to evaluate.")
    parser.add_argument("--skip-verify", action="store_true", help="Skip live anneal verify regression replays.")
    args = parser.parse_args(argv)

    before_bin = args.before.resolve()
    after_bin = args.after.resolve()
    for lbl, b in (("before", before_bin), ("after", after_bin)):
        if not b.is_file():
            raise SystemExit(f"Missing {lbl} binary: {b}")

    scratch = args.scratch_dir.resolve()
    scratch.mkdir(parents=True, exist_ok=True)
    work_root = Path(tempfile.mkdtemp(prefix="study-", dir=scratch))

    specs = load_study_specs()
    if args.only:
        wanted = {s.strip() for s in args.only.split(",") if s.strip()}
        specs = [s for s in specs if s["id"] in wanted]

    trials_by_repo: dict[str, list[dict[str, Any]]] = {}
    for t in REGRESSION_TRIALS:
        trials_by_repo.setdefault(t["repo"], []).append(t)

    repo_results: list[dict[str, Any]] = []
    regression_results: list[dict[str, Any]] = []
    peak_scratch_bytes = 0
    t0 = time.monotonic()

    try:
        for spec in specs:
            cid = spec["id"]
            tar_path = locate_or_fetch_tarball(spec, before_bin)
            repo_dir = work_root / cid
            prepare_adopted_checkout(
                spec, tar_path, repo_dir, author=("Field Study", "study@example.invalid")
            )

            ci_inv = inventory_upstream_ci(repo_dir)
            before_snap = summarize_audit_and_coverage(before_bin, repo_dir)
            after_snap = summarize_audit_and_coverage(after_bin, repo_dir)

            for trial in trials_by_repo.get(cid, []):
                reg = evaluate_regression_trial(
                    trial,
                    repo_dir,
                    before_bin,
                    after_bin,
                    before_snap,
                    after_snap,
                    run_verify=not args.skip_verify,
                )
                regression_results.append(reg)

            peak_scratch_bytes = max(peak_scratch_bytes, dir_size_bytes(scratch))
            peak_mib = peak_scratch_bytes / (1024 * 1024)
            if peak_mib > args.max_scratch_mib:
                raise RuntimeError(
                    f"Scratch budget exceeded: {peak_mib:.1f} MiB > {args.max_scratch_mib} MiB"
                )

            # Compact snapshot for persisted report (omit full per-file maps)
            def compact(s: dict[str, Any]) -> dict[str, Any]:
                return {k: v for k, v in s.items() if k != "files_status"}

            repo_results.append(
                {
                    "id": cid,
                    "cohort": spec["cohort"],
                    "upstream": spec["upstream"],
                    "ref": spec["ref"],
                    "rev": spec["pin"]["rev"],
                    "archive_sha256": spec["pin"]["sha256"],
                    "languages": spec["languages"],
                    "rules": spec["rules"],
                    "upstream_ci": ci_inv,
                    "before": compact(before_snap),
                    "after": compact(after_snap),
                }
            )
            # Clean up this checkout immediately to keep scratch tiny.
            shutil.rmtree(repo_dir, ignore_errors=True)
            print(
                f"[{cid}] workflows_detected: {len(before_snap['ci_gap_workflows'])} -> {len(after_snap['ci_gap_workflows'])}"
                f" | ci_steps: {before_snap['ci_gap_steps_total']} -> {after_snap['ci_gap_steps_total']}"
                f" | uncovered: {before_snap['coverage_summary'].get('uncovered', 0)} -> {after_snap['coverage_summary'].get('uncovered', 0)}",
                flush=True,
            )
    finally:
        shutil.rmtree(work_root, ignore_errors=True)

    elapsed_s = round(time.monotonic() - t0, 2)
    totals = {
        "repos": len(repo_results),
        "declared_verification_workflows": sum(
            len(r["upstream_ci"]["verification_workflows"]) for r in repo_results
        ),
        "before_workflows_with_ci_gaps": sum(
            len(r["before"]["ci_gap_workflows"]) for r in repo_results
        ),
        "after_workflows_with_ci_gaps": sum(
            len(r["after"]["ci_gap_workflows"]) for r in repo_results
        ),
        "before_ci_gap_steps": sum(r["before"]["ci_gap_steps_total"] for r in repo_results),
        "after_ci_gap_steps": sum(r["after"]["ci_gap_steps_total"] for r in repo_results),
        "before_uncovered_sources": sum(
            r["before"]["coverage_summary"].get("uncovered", 0) for r in repo_results
        ),
        "after_uncovered_sources": sum(
            r["after"]["coverage_summary"].get("uncovered", 0) for r in repo_results
        ),
        "regression_trials": len(regression_results),
        "verify_false_greens_reproduced": sum(
            1 for r in regression_results if r.get("verify_false_green") is True
        ),
        "before_regression_gaps_detected": sum(
            1 for r in regression_results if r.get("before_gap_detected") is True
        ),
        "after_regression_gaps_detected": sum(
            1 for r in regression_results if r.get("after_gap_detected") is True
        ),
    }

    report = sanitize_obj(
        {
            "version": 1,
            "study": "field-coverage-differential",
            "platform": platform.platform(),
            "machine": platform.machine(),
            "python": platform.python_version(),
            "before_binary": str(before_bin),
            "before_sha256": sha256_file(before_bin),
            "after_binary": str(after_bin),
            "after_sha256": sha256_file(after_bin),
            "elapsed_seconds": elapsed_s,
            "peak_scratch_mib": round(peak_scratch_bytes / (1024 * 1024), 2),
            "max_scratch_mib": args.max_scratch_mib,
            "totals": totals,
            "repos": repo_results,
            "regressions": regression_results,
        }
    )

    args.json_out.parent.mkdir(parents=True, exist_ok=True)
    args.json_out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(f"\nWrote differential report to {args.json_out} ({elapsed_s}s, peak scratch {report['peak_scratch_mib']} MiB)")
    print(json.dumps(totals, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
