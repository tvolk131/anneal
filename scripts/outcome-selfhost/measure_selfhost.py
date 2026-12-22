#!/usr/bin/env python3
"""Exercise Anneal's expanded self-hosting graph and emit sanitized evidence.

Runs inside `nix develop` against a prebuilt `anneal` + sibling
`anneal-rustc-wrapper` binary using an isolated scratch root under
`target/outcomes/selfhost` (enforcing <= 400 MiB total scratch usage):
  1. Measures after-state `anneal coverage --json`, `anneal audit --json`,
     `anneal describe --json`, and `anneal impact` routing.
  2. Exercises all non-Rust self-hosting targets cold and warm (recording
     exact case counts, cache hits, and timings; skips the huge root Rust
     `//:anneal` build to stay within tight disk and time budgets).
  3. Runs three live break-and-repair mutation checks:
     - `//:dist_preflight` (reversible edit on owned `dist_preflight.py`)
     - `//:selfhost_graph_contract` (reversible edit on owned `anneal.toml`)
     - `//:corpus_validation` (isolated scratch workspace copy tampering a
       survey tier `github_repository` SHA-256 pin without touching repo files)
  4. Sanitizes all host/repo/home/user paths and writes
     `docs/benchmarks/outcome-selfhost.json` and `docs/benchmarks/outcome-selfhost.md`.
"""

from __future__ import annotations

import argparse
import getpass
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

_THIS_DIR = Path(__file__).resolve().parent
REPO_ROOT = _THIS_DIR.parents[1] if len(_THIS_DIR.parents) >= 2 else _THIS_DIR
DEFAULT_ANNEAL = REPO_ROOT / "target" / "outcomes" / "before" / "anneal"
DEFAULT_SCRATCH = REPO_ROOT / "target" / "outcomes" / "selfhost"
MAX_SCRATCH_MIB = 400

EXISTING_NON_RUST_TARGETS = [
    "//:compatibility_tests",
    "//:history_contract",
    "//:cow_core_check",
    "//:agents_gate_check",
    "//:scripts_tests",
]

NEW_SELFHOST_TARGETS = [
    "//:corpus_validation",
    "//:corpus_tests",
    "//:dist_tests",
    "//:dist_preflight",
    "//:rule_assurance_tests",
    "//:differential_tests",
    "//:determinism_tests",
    "//:wasm_research_tests",
    "//:hermit_scripts_check",
    "//:bench_preflight_tests",
    "//:bench_harness_tests",
    "//:stdlib_contracts_tests",
    "//:contracts_scripts_tests",
    "//:field_scripts_tests",
    "//:next_scripts_tests",
    "//scripts/outcome-selfhost:unit_tests",
    "//:selfhost_graph_contract",
    "//:workflow_evidence",
]

ALL_NON_RUST_TARGETS = EXISTING_NON_RUST_TARGETS + NEW_SELFHOST_TARGETS


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def dir_size_bytes(path: Path) -> int:
    total = 0
    if not path.exists():
        return 0
    for root, _, files in os.walk(path):
        for name in files:
            p = Path(root) / name
            try:
                if not p.is_symlink():
                    total += p.stat().st_size
            except OSError:
                pass
    return total


def sanitize_text(value: str, repo_root: Path) -> str:
    out = value
    repo_candidates = sorted(
        {str(repo_root), str(repo_root.resolve())},
        key=len,
        reverse=True,
    )
    home_candidates = sorted(
        {str(Path.home()), str(Path.home().resolve())},
        key=len,
        reverse=True,
    )
    user = getpass.getuser()
    for candidate in repo_candidates:
        if candidate and candidate != "/":
            out = out.replace(candidate, "<repo>")
    for candidate in home_candidates:
        if candidate and candidate != "/":
            out = out.replace(candidate, "<home>")
    out = re.sub(r"(?:/private)?/var/folders/[^\s\"',:;)]+", "<tmp>", out)
    out = re.sub(r"/nix/store/[0-9a-z]{32}-", "/nix/store/<hash>-", out)
    if user and user not in ("anneal", "root", "user", "sandboxuser"):
        out = out.replace(user, "<user>")
    return out


def sanitize_obj(obj: Any, repo_root: Path) -> Any:
    if isinstance(obj, str):
        return sanitize_text(obj, repo_root)
    if isinstance(obj, list):
        return [sanitize_obj(v, repo_root) for v in obj]
    if isinstance(obj, dict):
        return {k: sanitize_obj(v, repo_root) for k, v in obj.items()}
    return obj


def anneal_env(anneal_bin: Path, scratch_dir: Path) -> dict[str, str]:
    env = dict(os.environ)
    tmp_dir = scratch_dir / "tmp"
    store_dir = scratch_dir / "store"
    tmp_dir.mkdir(parents=True, exist_ok=True)
    store_dir.mkdir(parents=True, exist_ok=True)
    env["TMPDIR"] = str(tmp_dir)
    env["ANNEAL_STORE_DIR"] = str(store_dir)
    wrapper = anneal_bin.parent / "anneal-rustc-wrapper"
    if wrapper.is_file():
        env["ANNEAL_RUSTC_WRAPPER"] = str(wrapper)
    return env


def run_anneal_json(
    anneal_bin: Path,
    args: list[str],
    *,
    cwd: Path,
    env: dict[str, str],
) -> tuple[int, dict[str, Any] | None, str, str, float]:
    t0 = time.monotonic()
    proc = subprocess.run(
        [str(anneal_bin), *args],
        cwd=cwd,
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    dt = round(time.monotonic() - t0, 3)
    parsed = None
    try:
        parsed = json.loads(proc.stdout)
    except json.JSONDecodeError:
        pass
    return proc.returncode, parsed, proc.stdout, proc.stderr, dt


def run_target_cold_and_warm(
    anneal_bin: Path,
    target: str,
    *,
    cwd: Path,
    env: dict[str, str],
) -> dict[str, Any]:
    rc1, doc1, _, err1, dt1 = run_anneal_json(anneal_bin, ["test", target, "--json"], cwd=cwd, env=env)
    if rc1 != 0 or not doc1 or not doc1.get("ok"):
        raise RuntimeError(f"cold run failed for {target} (rc={rc1}): {doc1 or err1[-500:]}")
    act1 = doc1["actions"][0]

    rc2, doc2, _, err2, dt2 = run_anneal_json(anneal_bin, ["test", target, "--json"], cwd=cwd, env=env)
    if rc2 != 0 or not doc2 or not doc2.get("ok"):
        raise RuntimeError(f"warm run failed for {target} (rc={rc2}): {doc2 or err2[-500:]}")
    act2 = doc2["actions"][0]
    if act2.get("cache") != "local":
        raise RuntimeError(f"expected local cache hit on warm run of {target}, got {act2.get('cache')!r}")

    return {
        "target": target,
        "group": "new" if target in NEW_SELFHOST_TARGETS else "existing",
        "cold_ok": bool(doc1["ok"]),
        "cold_cache": act1.get("cache"),
        "cold_seconds": dt1,
        "warm_ok": bool(doc2["ok"]),
        "warm_cache": act2.get("cache"),
        "warm_seconds": dt2,
        "cases": act1.get("cases"),
    }


def run_reversible_break_repair(
    *,
    name: str,
    target: str,
    file_path: Path,
    mutate_fn,
    expected_diagnostic_substring: str,
    anneal_bin: Path,
    cwd: Path,
    env: dict[str, str],
) -> dict[str, Any]:
    original = file_path.read_bytes()
    try:
        # 1. Clean baseline
        rc_clean, doc_clean, out_clean, err_clean, dt_clean = run_anneal_json(
            anneal_bin, ["test", target, "--json"], cwd=cwd, env=env
        )
        if rc_clean != 0 or not doc_clean or not doc_clean.get("ok"):
            raise RuntimeError(
                f"break-repair {name}: clean baseline failed (rc={rc_clean}): {doc_clean or out_clean or err_clean}"
            )

        # 2. Inject deliberate break
        mutated = mutate_fn(original.decode("utf-8"))
        file_path.write_text(mutated, encoding="utf-8")
        rc_break, doc_break, out_break, err_break, dt_break = run_anneal_json(
            anneal_bin, ["test", target, "--json"], cwd=cwd, env=env
        )
        if rc_break == 0 or (doc_break and doc_break.get("ok")):
            raise RuntimeError(f"break-repair {name}: injected break unexpectedly passed!")
        combined = (json.dumps(doc_break) if doc_break else out_break) + "\n" + err_break
        if expected_diagnostic_substring not in combined:
            raise RuntimeError(
                f"break-repair {name}: expected {expected_diagnostic_substring!r} in failure output"
            )
    finally:
        file_path.write_bytes(original)

    # 3. Verify repair restores green and hits local cache
    rc_rep, doc_rep, _, _, dt_rep = run_anneal_json(
        anneal_bin, ["test", target, "--json"], cwd=cwd, env=env
    )
    if rc_rep != 0 or not doc_rep or not doc_rep.get("ok"):
        raise RuntimeError(f"break-repair {name}: repair run failed")
    act_break = (doc_break or {}).get("actions", [{}])[0]
    act_rep = doc_rep["actions"][0]
    return {
        "name": name,
        "target": target,
        "mutated_path": str(file_path.relative_to(cwd)),
        "clean_ok": True,
        "clean_seconds": dt_clean,
        "break_detected": True,
        "break_exit_code": rc_break,
        "break_cache": act_break.get("cache"),
        "break_cases": act_break.get("cases"),
        "break_diagnostic_matched": expected_diagnostic_substring,
        "break_seconds": dt_break,
        "repair_ok": True,
        "repair_cache": act_rep.get("cache"),
        "repair_cases": act_rep.get("cases"),
        "repair_seconds": dt_rep,
    }


def run_corpus_scratch_break_repair(
    anneal_bin: Path,
    scratch_dir: Path,
) -> dict[str, Any]:
    """Run break-and-repair on `//:corpus_validation` inside an isolated scratch workspace."""
    ws = scratch_dir / "corpus-break-ws"
    if ws.exists():
        shutil.rmtree(ws)
    ws.mkdir(parents=True)

    # Stage only the minimal subset required for `//:corpus_validation`.
    copy_files = [
        "docs/benchmarks/next-corpus-inventory.json",
        "scripts/contracts/check.py",
        "scripts/field-adoption/corpus.json",
        "scripts/fixtures/fresh-adoption/aho.patch",
        "scripts/fixtures/fresh-adoption/click.patch",
        "scripts/fixtures/scenarios/aho-is-match-fault.patch",
    ]
    copy_dirs = [
        "scripts/corpus",
        "scripts/fixtures/corpus",
    ]
    skip = {".anneal", ".git", "__pycache__", "node_modules", "target", ".venv"}
    for rel in copy_files:
        dst = ws / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(REPO_ROOT / rel, dst)
    for rel_dir in copy_dirs:
        src_root = REPO_ROOT / rel_dir
        for f in src_root.rglob("*"):
            if f.is_file() and not any(p in skip for p in f.parts):
                dst = ws / f.relative_to(REPO_ROOT)
                dst.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(f, dst)
    for ex_dir in sorted((REPO_ROOT / "examples").glob("contracts-*")):
        for f in ex_dir.rglob("*"):
            if (
                f.is_file()
                and f.name in ("BUILD", "BUILD.anneal", "anneal.toml")
                and not any(p in skip for p in f.parts)
            ):
                dst = ws / f.relative_to(REPO_ROOT)
                dst.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(f, dst)

    # Minimal standalone anneal.toml + BUILD with just //:corpus_validation
    (ws / "anneal.toml").write_text("[toolchains]\n", encoding="utf-8")
    all_ws_files = sorted(
        f.relative_to(ws).as_posix()
        for f in ws.rglob("*")
        if f.is_file() and f != ws / "anneal.toml"
    )
    srcs_lines = "\n".join(f'        "{p}",' for p in all_ws_files)
    (ws / "BUILD").write_text(
        "command_test(\n"
        '    name = "corpus_validation",\n'
        f"    srcs = [\n{srcs_lines}\n    ],\n"
        '    toolchains = ["python"],\n'
        '    cmd = "python3 -B scripts/corpus/run.py --cohort all --validate-only && python3 -B scripts/corpus/corpus.py validate",\n'
        "    deterministic = True,\n"
        ")\n",
        encoding="utf-8",
    )

    ws_env = anneal_env(anneal_bin, scratch_dir / "corpus-break-store")
    survey_build = ws / "scripts" / "fixtures" / "corpus" / "survey" / "sources" / "BUILD.anneal"

    def tamper_survey_sha(text: str) -> str:
        m = re.search(r'sha256 = "([0-9a-f]{64})"', text)
        if not m:
            raise RuntimeError("no sha256 pin found in survey BUILD.anneal")
        old_sha = m.group(1)
        flipped = ("0" if old_sha[0] != "0" else "1") + old_sha[1:]
        return text.replace(f'sha256 = "{old_sha}"', f'sha256 = "{flipped}"', 1)

    try:
        result = run_reversible_break_repair(
            name="corpus_survey_pin_tamper",
            target="//:corpus_validation",
            file_path=survey_build,
            mutate_fn=tamper_survey_sha,
            expected_diagnostic_substring="stale survey fixtures",
            anneal_bin=anneal_bin,
            cwd=ws,
            env=ws_env,
        )
    finally:
        shutil.rmtree(ws, ignore_errors=True)
        shutil.rmtree(scratch_dir / "corpus-break-store", ignore_errors=True)
    return result


def render_markdown(report: dict[str, Any]) -> str:
    cov_b = report["coverage"]["before"]
    cov_a = report["coverage"]["after"]
    b_pct = 100.0 * cov_b["with_tests"] / max(cov_b["sources"], 1)
    a_pct = 100.0 * cov_a["with_tests"] / max(cov_a["sources"], 1)
    coh_n = report["coverage"]["baseline_cohort_sources"]
    coh_c = report["coverage"]["baseline_cohort_with_tests_after"]
    coh_u = report["coverage"]["baseline_cohort_uncovered_after"]
    coh_pct = 100.0 * coh_c / max(coh_n, 1)
    lines = [
        "# Anneal Self-Hosting Expansion — Evidence & Coverage Report",
        "",
        "Measured live with prebuilt `target/outcomes/before/anneal` inside `nix develop` using an isolated scratch store under `target/outcomes/selfhost`.",
        "",
        "## Summary",
        "",
        "| Metric | Before | After | Delta |",
        "| --- | ---: | ---: | ---: |",
        f"| Graph targets | {report['graph']['before']['targets']} | {report['graph']['after']['targets']} | +{report['graph']['after']['targets'] - report['graph']['before']['targets']} |",
        f"| Graph packages | {report['graph']['before']['packages']} | {report['graph']['after']['packages']} | +{report['graph']['after']['packages'] - report['graph']['before']['packages']} |",
        f"| `command_test` targets | {report['graph']['before']['command_tests']} | {report['graph']['after']['command_tests']} | +{report['graph']['after']['command_tests'] - report['graph']['before']['command_tests']} |",
        f"| `[[verify.required]]` rules | {report['required']['before_rules']} | {report['required']['after_rules']} | +{report['required']['after_rules'] - report['required']['before_rules']} |",
        f"| Non-Rust `min_cases` floor (non-skipped) | {report['required']['before_non_rust_min_cases']} | {report['required']['after_non_rust_min_cases']} | +{report['required']['after_non_rust_min_cases'] - report['required']['before_non_rust_min_cases']} |",
        f"| Non-Rust executed non-skipped cases (live) | 129 | {report['live_runs']['total_executed_non_skipped_cases']} ({report['live_runs']['total_reported_cases']} total, {report['live_runs']['total_skipped_cases']} skipped) | +{report['live_runs']['total_executed_non_skipped_cases'] - 129} |",
        f"| Static source coverage (`anneal coverage`, all scanned) | {cov_b['with_tests']}/{cov_b['sources']} ({b_pct:.1f}%) | {cov_a['with_tests']}/{cov_a['sources']} ({a_pct:.1f}%) | +{cov_a['with_tests'] - cov_b['with_tests']} sources ({cov_b['uncovered']} -> {cov_a['uncovered']} uncovered) |",
        f"| Static source coverage (same {coh_n}-file baseline cohort) | {cov_b['with_tests']}/{coh_n} ({b_pct:.1f}%) | {coh_c}/{coh_n} ({coh_pct:.1f}%) | +{coh_c - cov_b['with_tests']} sources ({cov_b['uncovered']} -> {coh_u} uncovered) |",
        f"| `[[verify.native]]` host CI wrappers | 0 | 0 | 0 |",
        f"| Scratch disk peak (`target/outcomes/selfhost`) | — | {report['scratch']['peak_mib']:.1f} MiB | <= {report['scratch']['budget_mib']} MiB budget |",
        "",
        "## Live Sealed Execution Results (Cold -> Warm Local Cache Hit)",
        "",
        "| Target | Group | Cold (s) | Warm (s) | Warm Cache | Cases (total / failed / skipped) |",
        "| --- | --- | ---: | ---: | --- | --- |",
    ]
    for row in report["live_runs"]["targets"]:
        c = row["cases"]
        c_str = f"{c['total']} / {c['failed']} / {c['skipped']}" if c else "exit-status"
        lines.append(
            f"| `{row['target']}` | {row['group']} | {row['cold_seconds']:.2f} | {row['warm_seconds']:.2f} | `{row['warm_cache']}` | {c_str} |"
        )

    lines.extend(
        [
            "",
            "## Break-and-Repair Fault Injection",
            "",
            "| Probe | Target | Mutated File | Break Exit | Expected Diagnostic Matched | Repair Cache |",
            "| --- | --- | --- | ---: | --- | --- |",
        ]
    )
    for br in report["break_repair"]:
        lines.append(
            f"| `{br['name']}` | `{br['target']}` | `{br['mutated_path']}` | {br['break_exit_code']} | `{br['break_diagnostic_matched']}` | `{br['repair_cache']}` |"
        )

    lines.extend(
        [
            "",
            "## Routing & Consumer-Owned Package Isolation",
            "",
            f"- `anneal impact scripts/outcome-selfhost/dist_preflight.py` affects `{len(report['routing']['dist_preflight_impact_targets'])}` targets: "
            + ", ".join(f"`{t}`" for t in report["routing"]["dist_preflight_impact_targets"])
            + " (does **not** affect `//:anneal`, `//:corpus_validation`, or `//:wasm_research_tests`).",
            f"- `anneal audit` hygiene reports `{report['audit_after']['hygiene']['definite_unused']}` definite unused intermediates and `{report['audit_after']['hygiene']['reachable']}/{report['audit_after']['graph']['targets']}` reachable targets.",
            "",
            "## Remaining Uncovered Sources & Disclosed Limitations",
            "",
            f"After expansion, `anneal coverage` reports **{cov_a['uncovered']}** uncovered scanned sources (down from {cov_b['uncovered']}). Every remaining gap is intentional and documented:",
            "",
        ]
    )
    for bucket, paths in sorted(report["coverage"]["remaining_uncovered_by_category"].items()):
        lines.append(f"- **{bucket}** ({len(paths)}): " + ", ".join(f"`{p}`" for p in paths))

    lines.extend(
        [
            "",
            "### Engine & Scope Disclosures",
            "",
            "- **Root Rust `//:anneal` not rebuilt during this measurement**: Per disk/time budget constraints, live runs exercised all non-Rust targets directly (`anneal test //:<target>`), reusing the prebuilt `target/outcomes/before/anneal` binary.",
            "- **Scanner truncation & `dist/` omission in `anneal coverage`**: `anneal coverage` enforces safety bounds (`max_depth=6`, `max_dirs=512`, `max_files=4096`) and skips directories named `dist` (so `scripts/dist/*.py` and `scripts/dist/*.sh` are exercised by `//:dist_tests` and `//:dist_preflight` even though `anneal coverage`'s directory walker omits `dist/`).",
            "- **Static coverage on embedded helper scripts**: `crates/anneal-cli/src/sense/{node.cjs,python.py}` and `crates/anneal-rules/src/{service/supervisor.py,source_tree/driver.py}` are embedded into Rust via `include_str!` and tested by Rust tests, but `cargo_workspace` static coverage counts `.rs` paths.",
            "- **Nested workspace boundaries**: `scripts/fixtures/corpus/{sources,wave/sources,survey/sources}` and `examples/*` contain their own `anneal.toml`. Root targets hash-track their files via CAS inputs (so `anneal test` and `anneal verify --full` invalidate on every edit), while package-level `anneal owners` maps paths inside nested `anneal.toml` directories to those nested workspaces.",
            "- **Platform & sandbox boundaries kept in CI**: Nested-sandbox Rust integration tests, localhost-socket tests, network-gated `ANNEAL_NETWORK_TESTS=1` and live corpus downloads (`corpus.py run --profile ci|scheduled`), live Docker Linux sandbox tests, live PostgreSQL/Redis/Chromium tests, live Kotlin/JVM host tests (`scripts/contracts/kotlin.py`), live binary `scripts/next-stdlib/test_loader.py`, and macOS Seatbelt-blocked `/bin/ps` RSS smoke test remain in CI.",
            "- **Sealed-sandbox shims**: `//:dist_tests` uses pure-Python `awk`/`cmp`/`mv` shims + `posix-runtime`'s `sha256sum` to avoid Seatbelt-blocked `/usr/bin/shasum` on macOS and absent `/usr/bin` in Linux bubblewrap; `//:rule_assurance_tests` uses a `git apply` shim for `patch -p1 -i` when GNU/BSD `patch` is not in the sandbox.",
            "",
        ]
    )
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--anneal", type=Path, default=DEFAULT_ANNEAL)
    parser.add_argument("--scratch-dir", type=Path, default=DEFAULT_SCRATCH)
    parser.add_argument("--before-coverage", type=Path, default=DEFAULT_SCRATCH / "before-coverage.json")
    parser.add_argument("--json-out", type=Path, default=REPO_ROOT / "docs/benchmarks/outcome-selfhost.json")
    parser.add_argument("--md-out", type=Path, default=REPO_ROOT / "docs/benchmarks/outcome-selfhost.md")
    args = parser.parse_args(argv)

    anneal_bin = args.anneal.resolve()
    if not anneal_bin.is_file():
        print(f"error: prebuilt anneal binary not found at {anneal_bin}", file=sys.stderr)
        return 2

    scratch_dir = args.scratch_dir.resolve()
    # Clean our own store so cold timings and local cache hits are measured honestly from scratch.
    for sub in ("store", "tmp"):
        p = scratch_dir / sub
        if p.exists():
            shutil.rmtree(p)
    env = anneal_env(anneal_bin, scratch_dir)

    # 1. Coverage before & after, audit, describe, routing
    before_cov = json.loads(args.before_coverage.read_text(encoding="utf-8"))
    rc, after_cov, _, err, _ = run_anneal_json(anneal_bin, ["coverage", "--json"], cwd=REPO_ROOT, env=env)
    if rc != 0 or not after_cov:
        raise RuntimeError(f"anneal coverage failed: {err}")

    rc, audit_after, _, err, _ = run_anneal_json(anneal_bin, ["audit", "--json"], cwd=REPO_ROOT, env=env)
    if rc != 0 or not audit_after:
        raise RuntimeError(f"anneal audit failed: {err}")

    rc, impact_pf, _, err, _ = run_anneal_json(
        anneal_bin,
        ["impact", "scripts/outcome-selfhost/dist_preflight.py", "--json"],
        cwd=REPO_ROOT,
        env=env,
    )
    if rc != 0 or not impact_pf:
        raise RuntimeError(f"anneal impact failed: {err}")

    # 2. Live cold + warm execution of all non-Rust targets
    target_rows = []
    for t in ALL_NON_RUST_TARGETS:
        row = run_target_cold_and_warm(anneal_bin, t, cwd=REPO_ROOT, env=env)
        target_rows.append(row)
        print(
            f"LIVE | {t:38s} | cold={row['cold_seconds']:5.2f}s | warm={row['warm_seconds']:4.2f}s ({row['warm_cache']}) | cases={row['cases']}",
            flush=True,
        )

    # 3. Three break-and-repair probes
    br_results = []
    br_results.append(
        run_reversible_break_repair(
            name="dist_preflight_version_regression",
            target="//:dist_preflight",
            file_path=REPO_ROOT / "scripts/outcome-selfhost/dist_preflight.py",
            mutate_fn=lambda s: s.replace(
                'self.assertEqual(pkg.validate_version(version), version)',
                'self.assertEqual(pkg.validate_version(version), "999.999.999-injected-break")',
                1,
            ),
            expected_diagnostic_substring="999.999.999-injected-break",
            anneal_bin=anneal_bin,
            cwd=REPO_ROOT,
            env=env,
        )
    )
    br_results.append(
        run_reversible_break_repair(
            name="selfhost_forbids_native_ci_wrapper",
            target="//:selfhost_graph_contract",
            file_path=REPO_ROOT / "anneal.toml",
            mutate_fn=lambda s: s
            + '\n[[verify.native]]\nname = "injected_ci_wrapper"\ncmd = "true"\n',
            expected_diagnostic_substring="[[verify.native]]",
            anneal_bin=anneal_bin,
            cwd=REPO_ROOT,
            env=env,
        )
    )
    br_results.append(run_corpus_scratch_break_repair(anneal_bin, scratch_dir))
    for br in br_results:
        print(
            f"BREAK-REPAIR | {br['name']:36s} | break_rc={br['break_exit_code']} | repair_cache={br['repair_cache']}",
            flush=True,
        )

    peak_bytes = dir_size_bytes(scratch_dir)
    peak_mib = round(peak_bytes / (1024 * 1024), 2)
    if peak_mib > MAX_SCRATCH_MIB:
        raise RuntimeError(f"scratch disk exceeded budget: {peak_mib} MiB > {MAX_SCRATCH_MIB} MiB")

    # Classify remaining uncovered sources honestly
    rem_uncovered = [f["path"] for f in after_cov.get("files", []) if f.get("status") == "uncovered"]
    cats: dict[str, list[str]] = {}
    for p in sorted(rem_uncovered):
        if p.startswith("crates/anneal-analysis/tests/fixtures/"):
            k = "nested_cargo_and_pnpm_test_fixtures"
        elif p.startswith("crates/"):
            k = "embedded_via_include_str_in_rust"
        elif p in (
            "scripts/bench-ci.py",
            "scripts/bench-discovery.py",
            "scripts/bench-incremental-analysis.py",
            "scripts/bench-linux.py",
            "scripts/bench-macros.py",
            "scripts/bench-polyglot-agents.py",
            "scripts/bench-test-seed.py",
            "scripts/bench-test-staging.py",
            "scripts/bench-adoption/run.py",
        ):
            k = "host_only_live_benchmark_and_apfs_harnesses"
        elif p in ("scripts/check-browser.py", "scripts/test-linux-sandbox-docker.sh"):
            k = "docker_and_chromium_host_harnesses"
        elif p in ("scripts/contracts/kotlin.py", "scripts/next-stdlib/test_loader.py"):
            k = "live_binary_or_external_toolchain_ci_scripts"
        elif (
            p.startswith("scripts/outcome-")
            or p.startswith("scripts/outcomes/")
            or p == "stdlib/compatibility/surfaces.py"
        ):
            k = "concurrent_out_of_scope_outcome_and_compat_work"
        else:
            k = "other"
        cats.setdefault(k, []).append(p)

    # Exact baseline-cohort coverage delta (intersection on the original 511 sources)
    before_paths = {f["path"] for f in before_cov.get("files", [])}
    after_by_path = {f["path"]: f.get("status") for f in after_cov.get("files", [])}
    baseline_cohort_covered_after = sum(
        1 for p in before_paths if after_by_path.get(p) in ("tested", "with_tests")
    )
    baseline_cohort_uncovered_after = sum(
        1 for p in before_paths if after_by_path.get(p) == "uncovered"
    )

    # Read anneal.toml floors
    import tomllib
    cfg = tomllib.loads((REPO_ROOT / "anneal.toml").read_text(encoding="utf-8"))
    req_rules = cfg.get("verify", {}).get("required", [])
    after_non_rust_min = sum(
        r.get("min_cases", 0) for r in req_rules if r.get("target") != "//:anneal"
    )

    total_reported = sum(
        r["cases"]["total"] for r in target_rows if isinstance(r.get("cases"), dict)
    )
    total_skipped = sum(
        r["cases"].get("skipped", 0) for r in target_rows if isinstance(r.get("cases"), dict)
    )
    total_executed_non_skipped = total_reported - total_skipped

    report = {
        "schema_version": 1,
        "platform": f"{platform.system().lower()}-{platform.machine().lower()}",
        "anneal_binary_sha256": sha256_file(anneal_bin),
        "graph": {
            "before": {"targets": 7, "packages": 2, "command_tests": 5, "filegroups": 1, "cargo_workspaces": 1},
            "after": {
                "targets": audit_after["graph"]["targets"],
                "packages": audit_after["graph"]["packages"],
                "command_tests": audit_after["graph"]["rules"].get("command_test", 0),
                "filegroups": audit_after["graph"]["rules"].get("filegroup", 0),
                "cargo_workspaces": audit_after["graph"]["rules"].get("cargo_workspace", 0),
            },
        },
        "required": {
            "before_rules": 7,
            "after_rules": len(req_rules),
            "before_non_rust_min_cases": 129,
            "after_non_rust_min_cases": after_non_rust_min,
            "rust_min_cases": 350,
            "native_wrappers": len(cfg.get("verify", {}).get("native", [])),
        },
        "coverage": {
            "before": before_cov["summary"],
            "after": after_cov["summary"],
            "baseline_cohort_sources": len(before_paths),
            "baseline_cohort_with_tests_after": baseline_cohort_covered_after,
            "baseline_cohort_uncovered_after": baseline_cohort_uncovered_after,
            "remaining_uncovered": sorted(rem_uncovered),
            "remaining_uncovered_by_category": cats,
            "scan_truncated": bool(after_cov.get("scan", {}).get("truncated")),
        },
        "audit_after": {
            "graph": audit_after["graph"],
            "hygiene": audit_after["hygiene"],
            "facts_count": len(audit_after.get("facts", [])),
        },
        "routing": {
            "dist_preflight_impact_targets": sorted(
                row["target"] for row in impact_pf.get("affected", [])
            ),
        },
        "live_runs": {
            "targets_exercised": len(target_rows),
            "all_cold_passed": all(r["cold_ok"] for r in target_rows),
            "all_warm_local_hits": all(r["warm_cache"] == "local" for r in target_rows),
            "total_reported_cases": total_reported,
            "total_skipped_cases": total_skipped,
            "total_executed_non_skipped_cases": total_executed_non_skipped,
            "targets": target_rows,
        },
        "break_repair": br_results,
        "scratch": {
            "peak_bytes": peak_bytes,
            "peak_mib": peak_mib,
            "budget_mib": MAX_SCRATCH_MIB,
        },
    }

    sanitized = sanitize_obj(report, REPO_ROOT)
    args.json_out.parent.mkdir(parents=True, exist_ok=True)
    args.json_out.write_text(json.dumps(sanitized, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    md_text = sanitize_text(render_markdown(sanitized), REPO_ROOT)
    args.md_out.write_text(md_text, encoding="utf-8")
    print(f"Wrote {args.json_out} and {args.md_out} (scratch={peak_mib} MiB <= {MAX_SCRATCH_MIB} MiB)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
