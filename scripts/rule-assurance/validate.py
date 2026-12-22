#!/usr/bin/env python3
"""Reusable Rule Assurance validation harness for stock and third-party Anneal rules.

Runs the exact same public CLI command on every declared check — whether a
first-party stock rule (`tar_pkg`, `oci_image`, `cargo_workspace`, ...) or a
third-party `.bzl` macro / `genrule`:

    anneal reproducibility check //:target --replicates 2 --json

Return codes from `anneal reproducibility check`:
    0  Replicates matched (reproducible)
    1  Replicates diverged (nondeterminism detected)
    2  Infrastructure, configuration, or unsupported-policy error

Return codes from this harness:
    0  All executed checks matched their expected assurance verdict
    1  One or more checks failed their assurance expectation (unexpected divergence
       or undetected negative control)
    2  Manifest error, CLI/infrastructure failure, invalid JSON output, or bad usage
"""

from __future__ import annotations

import argparse
import json
import os
import shlex
import shutil
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

THIS_DIR = Path(__file__).resolve().parent
REPO_ROOT = THIS_DIR.parents[1]
if str(THIS_DIR) not in sys.path:
    sys.path.insert(0, str(THIS_DIR))

from manifest import (  # noqa: E402
    VALID_ORIGINS,
    VALID_POLICIES,
    AssuranceManifest,
    CheckSpec,
    ManifestValidationError,
    load_and_validate_manifest,
)

REPORT_VERSION = 1

EXIT_PASS = 0
EXIT_FAIL = 1
EXIT_INFRA = 2

DEFAULT_MANIFEST = THIS_DIR / "manifest.toml"


@dataclass(frozen=True)
class CheckResult:
    spec: CheckSpec
    execution_policy: str
    replicates: int
    expected: str
    observed: str
    outcome: str
    exit_code: int | None
    duration_ms: float
    command: tuple[str, ...]
    display_command: str
    cli_json_valid: bool
    cli_report: dict[str, Any] | None
    diagnostic: str | None


def _split_csv_args(values: list[str] | None) -> set[str]:
    out: set[str] = set()
    for raw in values or []:
        for item in raw.split(","):
            stripped = item.strip()
            if stripped:
                out.add(stripped)
    return out


def resolve_anneal_binary(explicit: str | None) -> str | None:
    """Resolve the `anneal` executable explicitly (`--anneal` > `ANNEAL_BIN` > PATH)."""
    candidate = explicit or os.environ.get("ANNEAL_BIN")
    if candidate:
        path = Path(candidate)
        if path.is_file() and os.access(path, os.X_OK):
            return str(path.resolve())
        found = shutil.which(candidate)
        return found
    return shutil.which("anneal")


def build_check_command(
    anneal_bin: str,
    target: str,
    replicates: int,
    *,
    execution_policy: str = "standard",
    explicit_policy: bool = False,
    store_dir: Path | None = None,
    require_enforced: bool = False,
) -> list[str]:
    """Build the unified public `anneal reproducibility check` command."""
    cmd = [anneal_bin]
    if explicit_policy or execution_policy != "standard":
        cmd.extend(["--execution-policy", execution_policy])
    if store_dir is not None:
        cmd.extend(["--store-dir", str(store_dir)])
    if require_enforced:
        cmd.append("--require-enforced")
    cmd.extend(
        [
            "reproducibility",
            "check",
            target,
            "--replicates",
            str(replicates),
            "--json",
        ]
    )
    return cmd


def format_display_command(
    target: str,
    replicates: int,
    *,
    execution_policy: str = "standard",
    explicit_policy: bool = False,
    require_enforced: bool = False,
) -> str:
    """Format the copy-pasteable public CLI command (without host-specific paths)."""
    parts = build_check_command(
        "anneal",
        target,
        replicates,
        execution_policy=execution_policy,
        explicit_policy=explicit_policy,
        store_dir=None,
        require_enforced=require_enforced,
    )
    return shlex.join(parts)


def _extract_diagnostic(
    parsed: dict[str, Any] | None, stderr: str, stdout: str
) -> str | None:
    if isinstance(parsed, dict):
        err = parsed.get("error")
        if isinstance(err, dict) and err.get("message"):
            return str(err["message"])
        if isinstance(err, str) and err.strip():
            return err.strip()
        for key in ("message", "reason", "summary"):
            val = parsed.get(key)
            if isinstance(val, str) and val.strip():
                return val.strip()
        for key in ("diffs", "differences", "mismatches", "divergent_outputs"):
            val = parsed.get(key)
            if isinstance(val, list) and val:
                return f"{len(val)} output difference(s) reported in JSON"
            if isinstance(val, dict) and val:
                return f"{len(val)} divergent entry(ies) reported in JSON"
    err_lines = [line.strip() for line in stderr.splitlines() if line.strip()]
    if err_lines:
        return err_lines[-1][:300]
    out_lines = [line.strip() for line in stdout.splitlines() if line.strip()]
    if out_lines:
        return out_lines[-1][:300]
    return None


def classify_cli_result(
    returncode: int,
    stdout: str,
    stderr: str,
) -> tuple[str, dict[str, Any] | None, bool, str | None]:
    """Classify exit code and stdout JSON from `anneal reproducibility check`."""
    parsed: dict[str, Any] | None = None
    json_valid = False
    stripped = stdout.strip()
    if stripped:
        try:
            loaded = json.loads(stripped)
            if isinstance(loaded, dict):
                parsed = loaded
                json_valid = True
        except json.JSONDecodeError:
            parsed = None
            json_valid = False

    if returncode == 0:
        if not json_valid:
            return (
                "infrastructure_error",
                None,
                False,
                "CLI exited 0 but stdout was not a valid JSON object",
            )
        return ("match", parsed, True, None)

    if returncode == 1:
        if not json_valid:
            return (
                "infrastructure_error",
                None,
                False,
                "CLI exited 1 but stdout was not a valid JSON object",
            )
        return ("divergent", parsed, True, _extract_diagnostic(parsed, stderr, stdout))

    diag = _extract_diagnostic(parsed, stderr, stdout) or (
        f"CLI exited with infrastructure code {returncode}"
    )
    return ("infrastructure_error", parsed, json_valid, diag)


def evaluate_outcome(expected: str, observed: str) -> str:
    if observed == "infrastructure_error":
        return "infrastructure_error"
    if observed == expected:
        return "pass"
    return "fail"


def select_checks(
    manifest: AssuranceManifest,
    *,
    suites: set[str],
    origins: set[str],
    only_ids: set[str],
    tags: set[str],
    include_network: bool,
) -> tuple[list[CheckSpec], list[dict[str, Any]], list[str]]:
    """Filter manifest checks into `(to_run, skipped, filter_errors)`."""
    errors: list[str] = []
    known_ids = {c.id for c in manifest.checks}
    known_suites = {c.suite for c in manifest.checks}

    unknown_ids = sorted(only_ids - known_ids)
    if unknown_ids:
        errors.append(
            f"Unknown check id(s): {', '.join(unknown_ids)} "
            f"(known: {', '.join(sorted(known_ids))})"
        )

    unknown_origins = sorted(origins - set(VALID_ORIGINS))
    if unknown_origins:
        errors.append(
            f"Unknown rule origin(s): {', '.join(unknown_origins)} "
            f"(valid: {', '.join(VALID_ORIGINS)})"
        )

    unknown_suites = sorted(suites - known_suites)
    if unknown_suites:
        errors.append(
            f"Unknown suite(s): {', '.join(unknown_suites)} "
            f"(known: {', '.join(sorted(known_suites))})"
        )

    if errors:
        return [], [], errors

    to_run: list[CheckSpec] = []
    skipped: list[dict[str, Any]] = []

    for check in manifest.checks:
        if suites and check.suite not in suites:
            continue
        if origins and check.rule_origin not in origins:
            continue
        if only_ids and check.id not in only_ids:
            continue
        if tags and not (tags & set(check.tags)):
            continue
        if check.requires_network and not include_network:
            skipped.append(
                {
                    "id": check.id,
                    "suite": check.suite,
                    "rule_origin": check.rule_origin,
                    "rule_kind": check.rule_kind,
                    "workspace": check.workspace_rel,
                    "target": check.target,
                    "reason": "requires_network (pass --include-network to run)",
                }
            )
            continue
        to_run.append(check)

    return to_run, skipped, []


def run_single_check(
    spec: CheckSpec,
    *,
    anneal_bin: str,
    execution_policy: str,
    explicit_policy: bool,
    replicates_override: int | None,
    store_dir: Path | None,
    require_enforced: bool,
    timeout_override: int | None,
) -> CheckResult:
    replicates = replicates_override if replicates_override is not None else spec.replicates
    timeout = timeout_override if timeout_override is not None else spec.timeout_seconds
    expected = spec.expected_for_policy(execution_policy)
    cmd = build_check_command(
        anneal_bin,
        spec.target,
        replicates,
        execution_policy=execution_policy,
        explicit_policy=explicit_policy,
        store_dir=store_dir,
        require_enforced=require_enforced,
    )
    display_cmd = format_display_command(
        spec.target,
        replicates,
        execution_policy=execution_policy,
        explicit_policy=explicit_policy,
        require_enforced=require_enforced,
    )

    started = time.monotonic()
    try:
        proc = subprocess.run(
            cmd,
            cwd=spec.workspace,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=timeout,
            check=False,
        )
        duration_ms = round((time.monotonic() - started) * 1000.0, 2)
        observed, cli_report, json_valid, diagnostic = classify_cli_result(
            proc.returncode, proc.stdout, proc.stderr
        )
        exit_code: int | None = proc.returncode
    except subprocess.TimeoutExpired:
        duration_ms = round((time.monotonic() - started) * 1000.0, 2)
        observed = "infrastructure_error"
        cli_report = None
        json_valid = False
        diagnostic = f"check timed out after {timeout}s"
        exit_code = None
    except OSError as exc:
        duration_ms = round((time.monotonic() - started) * 1000.0, 2)
        observed = "infrastructure_error"
        cli_report = None
        json_valid = False
        diagnostic = f"failed to launch anneal binary: {exc}"
        exit_code = None

    outcome = evaluate_outcome(expected, observed)
    return CheckResult(
        spec=spec,
        execution_policy=execution_policy,
        replicates=replicates,
        expected=expected,
        observed=observed,
        outcome=outcome,
        exit_code=exit_code,
        duration_ms=duration_ms,
        command=tuple(cmd),
        display_command=display_cmd,
        cli_json_valid=json_valid,
        cli_report=cli_report,
        diagnostic=diagnostic,
    )


def build_report(
    manifest: AssuranceManifest,
    *,
    anneal_bin: str,
    execution_policy: str,
    results: list[CheckResult],
    skipped: list[dict[str, Any]],
    display_root: Path | None = None,
) -> dict[str, Any]:
    passed = sum(1 for r in results if r.outcome == "pass")
    failed = sum(1 for r in results if r.outcome == "fail")
    infra = sum(1 for r in results if r.outcome == "infrastructure_error")

    if infra > 0 or len(results) == 0:
        overall_status = "infrastructure_error"
        exit_code = EXIT_INFRA
    elif failed > 0:
        overall_status = "fail"
        exit_code = EXIT_FAIL
    else:
        overall_status = "pass"
        exit_code = EXIT_PASS

    by_origin: dict[str, dict[str, int]] = {}
    for origin in VALID_ORIGINS:
        origin_results = [r for r in results if r.spec.rule_origin == origin]
        if origin_results:
            by_origin[origin] = {
                "executed": len(origin_results),
                "passed": sum(1 for r in origin_results if r.outcome == "pass"),
                "failed": sum(1 for r in origin_results if r.outcome == "fail"),
                "infrastructure_errors": sum(
                    1 for r in origin_results if r.outcome == "infrastructure_error"
                ),
            }

    manifest_display = str(manifest.manifest_path)
    if display_root is not None:
        try:
            manifest_display = manifest.manifest_path.relative_to(
                display_root.resolve()
            ).as_posix()
        except ValueError:
            pass

    serialized_results: list[dict[str, Any]] = []
    for r in results:
        row: dict[str, Any] = {
            "id": r.spec.id,
            "title": r.spec.title,
            "suite": r.spec.suite,
            "rule_origin": r.spec.rule_origin,
            "rule_kind": r.spec.rule_kind,
            "workspace": r.spec.workspace_rel,
            "target": r.spec.target,
            "replicates": r.replicates,
            "execution_policy": r.execution_policy,
            "expected": r.expected,
            "observed": r.observed,
            "outcome": r.outcome,
            "exit_code": r.exit_code,
            "duration_ms": r.duration_ms,
            "display_command": r.display_command,
            "cli_json_valid": r.cli_json_valid,
            "cli_report": r.cli_report,
            "diagnostic": r.diagnostic,
        }
        if r.spec.upstream_pin is not None:
            row["upstream_pin"] = {
                "repo": r.spec.upstream_pin.repo,
                "rev": r.spec.upstream_pin.rev,
                "sha256": r.spec.upstream_pin.sha256,
            }
        serialized_results.append(row)

    return {
        "report_version": REPORT_VERSION,
        "manifest_version": manifest.manifest_version,
        "manifest_name": manifest.name,
        "manifest_path": manifest_display,
        "anneal_bin": Path(anneal_bin).name,
        "execution_policy": execution_policy,
        "overall_status": overall_status,
        "exit_code": exit_code,
        "counts": {
            "total_selected": len(results) + len(skipped),
            "executed": len(results),
            "passed": passed,
            "failed": failed,
            "infrastructure_errors": infra,
            "skipped": len(skipped),
        },
        "by_origin": by_origin,
        "results": serialized_results,
        "skipped": skipped,
    }


def format_human_summary(report: dict[str, Any]) -> str:
    counts = report["counts"]
    lines: list[str] = [
        f"Anneal Rule Assurance — {report['manifest_name']} (manifest v{report['manifest_version']})",
        f"Policy: {report['execution_policy']} | CLI: {report['anneal_bin']} | Status: {report['overall_status'].upper()}",
        (
            f"Summary: {counts['passed']}/{counts['executed']} passed, "
            f"{counts['failed']} failed, {counts['infrastructure_errors']} infra errors, "
            f"{counts['skipped']} skipped"
        ),
    ]

    by_origin = report.get("by_origin") or {}
    if by_origin:
        origin_parts = [
            f"{origin}={stats['passed']}/{stats['executed']} pass"
            for origin, stats in by_origin.items()
        ]
        lines.append("By rule origin (same public check): " + ", ".join(origin_parts))

    results = report.get("results") or []
    if results:
        headers = (
            "ID",
            "ORIGIN",
            "RULE",
            "TARGET",
            "EXPECTED",
            "OBSERVED",
            "EXIT",
            "MS",
            "RESULT",
        )
        rows: list[tuple[str, ...]] = []
        for r in results:
            rows.append(
                (
                    str(r["id"]),
                    str(r["rule_origin"]),
                    str(r["rule_kind"]),
                    str(r["target"]),
                    str(r["expected"]),
                    str(r["observed"]),
                    "-" if r["exit_code"] is None else str(r["exit_code"]),
                    f"{r['duration_ms']:.0f}",
                    str(r["outcome"]).upper(),
                )
            )
        widths = [
            max(len(headers[i]), *(len(row[i]) for row in rows))
            for i in range(len(headers))
        ]
        fmt = "  ".join(f"{{:<{w}}}" for w in widths)
        lines.append("")
        lines.append(fmt.format(*headers))
        lines.append(fmt.format(*("-" * w for w in widths)))
        for row in rows:
            lines.append(fmt.format(*row))

        problem_rows = [r for r in results if r["outcome"] != "pass"]
        if problem_rows:
            lines.append("")
            lines.append("Diagnostics:")
            for r in problem_rows:
                lines.append(
                    f"  - [{r['outcome'].upper()}] {r['id']} ({r['workspace']}): "
                    f"expected={r['expected']} observed={r['observed']} exit={r['exit_code']}"
                )
                if r.get("diagnostic"):
                    lines.append(f"    detail: {r['diagnostic']}")
                lines.append(
                    f"    reproduce: (cd {r['workspace']} && {r['display_command']})"
                )

    skipped = report.get("skipped") or []
    if skipped:
        lines.append("")
        lines.append(
            f"Skipped ({len(skipped)} network-optional check(s); pass --include-network to run):"
        )
        for item in skipped:
            lines.append(
                f"  - {item['id']} [{item['suite']}/{item['rule_origin']}] "
                f"{item['workspace']} {item['target']}"
            )

    return "\n".join(lines) + "\n"


def format_check_list(
    manifest: AssuranceManifest, *, execution_policy: str
) -> str:
    headers = ("ID", "SUITE", "ORIGIN", "RULE", "NET", "EXPECTED", "WORKSPACE", "TARGET")
    rows = [
        (
            c.id,
            c.suite,
            c.rule_origin,
            c.rule_kind,
            "yes" if c.requires_network else "no",
            c.expected_for_policy(execution_policy),
            c.workspace_rel,
            c.target,
        )
        for c in manifest.checks
    ]
    widths = [
        max(len(headers[i]), *(len(row[i]) for row in rows))
        for i in range(len(headers))
    ]
    fmt = "  ".join(f"{{:<{w}}}" for w in widths)
    out = [
        f"Manifest: {manifest.name} (manifest_version={manifest.manifest_version}, policy={execution_policy})",
        "",
        fmt.format(*headers),
        fmt.format(*("-" * w for w in widths)),
    ]
    out.extend(fmt.format(*row) for row in rows)
    return "\n".join(out) + "\n"


def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description=(
            "Validate stock and third-party Anneal rules through the exact same "
            "public `anneal reproducibility check` command and versioned manifest."
        )
    )
    parser.add_argument(
        "--manifest",
        type=Path,
        default=DEFAULT_MANIFEST,
        help=f"Path to versioned assurance manifest TOML (default: {DEFAULT_MANIFEST.relative_to(REPO_ROOT)}).",
    )
    parser.add_argument(
        "--anneal",
        default=None,
        help="Path to `anneal` binary (defaults to $ANNEAL_BIN or `anneal` on PATH).",
    )
    parser.add_argument(
        "--policy",
        choices=VALID_POLICIES,
        default=None,
        help="Execution policy override (`standard`, `normalized`, `hermit`).",
    )
    parser.add_argument(
        "--replicates",
        type=int,
        default=None,
        help="Override replicate count for all selected checks (>= 2).",
    )
    parser.add_argument(
        "--suite",
        action="append",
        default=None,
        help="Filter by suite name (repeatable or comma-separated, e.g. `offline`, `upstream`).",
    )
    parser.add_argument(
        "--origin",
        action="append",
        default=None,
        help="Filter by rule origin (`stock`, `third_party`, `mixed`; repeatable or comma-separated).",
    )
    parser.add_argument(
        "--only",
        action="append",
        default=None,
        help="Run only specific check ID(s) (repeatable or comma-separated).",
    )
    parser.add_argument(
        "--tag",
        action="append",
        default=None,
        help="Filter by check tag (repeatable or comma-separated).",
    )
    parser.add_argument(
        "--include-network",
        action="store_true",
        help="Include checks marked `requires_network = true` (e.g. pinned upstream fetches).",
    )
    parser.add_argument(
        "--store-dir",
        type=Path,
        default=None,
        help="Optional `--store-dir` forwarded to `anneal`.",
    )
    parser.add_argument(
        "--require-enforced",
        action="store_true",
        help="Forward `--require-enforced` to `anneal`.",
    )
    parser.add_argument(
        "--timeout",
        type=int,
        default=None,
        help="Per-check timeout override in seconds.",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        dest="emit_json",
        help="Emit machine-readable JSON summary to stdout.",
    )
    parser.add_argument(
        "--json-out",
        type=Path,
        default=None,
        help="Also write machine-readable JSON summary to this file path.",
    )
    parser.add_argument(
        "--validate-only",
        action="store_true",
        help="Validate manifest schema, workspace BUILD targets, and upstream pins offline without running `anneal`.",
    )
    parser.add_argument(
        "--list",
        action="store_true",
        dest="list_checks",
        help="List checks declared in the manifest and exit.",
    )
    parser.add_argument(
        "--print-commands",
        action="store_true",
        help="Print the exact public `anneal reproducibility check` commands for selected checks and exit.",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)

    if args.replicates is not None and args.replicates < 2:
        print("error: --replicates must be >= 2", file=sys.stderr)
        return EXIT_INFRA
    if args.timeout is not None and args.timeout < 1:
        print("error: --timeout must be >= 1", file=sys.stderr)
        return EXIT_INFRA

    try:
        manifest = load_and_validate_manifest(args.manifest, display_root=REPO_ROOT)
    except ManifestValidationError as exc:
        print(f"manifest error: {exc}", file=sys.stderr)
        return EXIT_INFRA

    explicit_policy = args.policy is not None
    policy = args.policy or manifest.default_execution_policy

    if args.validate_only:
        payload = {
            "report_version": REPORT_VERSION,
            "manifest_version": manifest.manifest_version,
            "manifest_name": manifest.name,
            "valid": True,
            "check_count": len(manifest.checks),
            "suites": sorted({c.suite for c in manifest.checks}),
            "origins": sorted({c.rule_origin for c in manifest.checks}),
        }
        if args.emit_json:
            print(json.dumps(payload, indent=2, sort_keys=True))
        else:
            print(
                f"OK: {manifest.name} (manifest_version={manifest.manifest_version}) "
                f"validated {len(manifest.checks)} checks across origins {payload['origins']}"
            )
        return EXIT_PASS

    if args.list_checks:
        if args.emit_json:
            items = [
                {
                    "id": c.id,
                    "title": c.title,
                    "suite": c.suite,
                    "rule_origin": c.rule_origin,
                    "rule_kind": c.rule_kind,
                    "workspace": c.workspace_rel,
                    "target": c.target,
                    "expected": c.expected_for_policy(policy),
                    "replicates": args.replicates or c.replicates,
                    "requires_network": c.requires_network,
                    "tags": list(c.tags),
                }
                for c in manifest.checks
            ]
            print(json.dumps({"manifest_name": manifest.name, "checks": items}, indent=2))
        else:
            sys.stdout.write(format_check_list(manifest, execution_policy=policy))
        return EXIT_PASS

    to_run, skipped, filter_errors = select_checks(
        manifest,
        suites=_split_csv_args(args.suite),
        origins=_split_csv_args(args.origin),
        only_ids=_split_csv_args(args.only),
        tags=_split_csv_args(args.tag),
        include_network=args.include_network,
    )
    if filter_errors:
        for err in filter_errors:
            print(f"error: {err}", file=sys.stderr)
        return EXIT_INFRA

    if args.print_commands:
        if not to_run:
            if skipped:
                print(
                    "No runnable checks selected without --include-network "
                    f"({len(skipped)} network-optional check(s) skipped).",
                    file=sys.stderr,
                )
                return EXIT_INFRA
            print("No checks matched the given filters.", file=sys.stderr)
            return EXIT_INFRA
        for spec in to_run:
            reps = args.replicates if args.replicates is not None else spec.replicates
            cmd_str = format_display_command(
                spec.target,
                reps,
                execution_policy=policy,
                explicit_policy=explicit_policy,
                require_enforced=args.require_enforced,
            )
            print(f"# [{spec.rule_origin}] {spec.id} (expected={spec.expected_for_policy(policy)})")
            print(f"(cd {spec.workspace_rel} && {cmd_str})")
        return EXIT_PASS

    if not to_run:
        if skipped:
            print(
                f"error: all {len(skipped)} matching check(s) require network access; "
                "pass --include-network to execute them.",
                file=sys.stderr,
            )
        else:
            print("error: no checks matched the given filters.", file=sys.stderr)
        return EXIT_INFRA

    anneal_bin = resolve_anneal_binary(args.anneal)
    if not anneal_bin:
        print(
            "error: could not locate `anneal` binary; pass --anneal /path/to/anneal "
            "or set ANNEAL_BIN or add `anneal` to PATH.",
            file=sys.stderr,
        )
        return EXIT_INFRA

    results = [
        run_single_check(
            spec,
            anneal_bin=anneal_bin,
            execution_policy=policy,
            explicit_policy=explicit_policy,
            replicates_override=args.replicates,
            store_dir=args.store_dir,
            require_enforced=args.require_enforced,
            timeout_override=args.timeout,
        )
        for spec in to_run
    ]

    report = build_report(
        manifest,
        anneal_bin=anneal_bin,
        execution_policy=policy,
        results=results,
        skipped=skipped,
        display_root=REPO_ROOT,
    )

    if args.json_out is not None:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(
            json.dumps(report, indent=2, sort_keys=True) + "\n",
            encoding="utf-8",
        )

    if args.emit_json:
        sys.stdout.write(json.dumps(report, indent=2, sort_keys=True) + "\n")
    else:
        sys.stdout.write(format_human_summary(report))

    return int(report["exit_code"])


if __name__ == "__main__":
    raise SystemExit(main())
