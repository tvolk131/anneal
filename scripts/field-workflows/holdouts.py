"""External ground-truth holdout validator and mutation/fault-injection probes.

Every check runs STRICTLY OUTSIDE the agent workspace:
1. Reconstructs the pristine fixture base in an isolated evaluator temp directory.
2. Overlays ONLY the agent's Git-visible files onto that pristine base.
3. Runs hidden behavioral holdouts, fresh-checkout native checks, cold+warm
   managed Anneal checks, and mutation/fault-injection probes that verify the
   agent's own tests and smoke guards catch reverted bugs.
"""

from __future__ import annotations

import json
from pathlib import Path
import re
import shutil
import stat
import tarfile
import tempfile
from typing import Any
import zipfile

from common import (
    clean_env,
    git_run,
    parse_json_output,
    run_anneal,
    run_cmd,
    sync_git_visible_tree,
    write_file,
)
from fixtures import SCENARIOS, build_fixture


def _check_result(
    passed: bool,
    detail: str,
    *,
    required: bool = True,
    extra: dict[str, Any] | None = None,
) -> dict[str, Any]:
    out: dict[str, Any] = {
        "passed": bool(passed),
        "required": required,
        "detail": detail,
    }
    if extra:
        out.update(extra)
    return out


def _extract_verify_cache_stats(verify_res: dict[str, Any]) -> dict[str, Any]:
    parsed = parse_json_output(verify_res.get("stdout", ""))
    if not parsed:
        return {"parsed": False}
    stats: dict[str, Any] = {"parsed": True, "ok": parsed.get("ok")}
    for key in ("complete", "demanded", "cached", "executed", "failed"):
        if key in parsed:
            stats[key] = parsed[key]
    actions = parsed.get("actions")
    if isinstance(actions, list):
        demanded = len(actions)
        cached = sum(
            1
            for a in actions
            if isinstance(a, dict) and a.get("cache") not in (None, "", "none")
        )
        stats["demanded"] = demanded
        stats["cached"] = cached
        stats["executed"] = demanded - cached
    return stats


def _copy_repo_for_probe(src: Path, dst: Path) -> None:
    if dst.exists():
        shutil.rmtree(dst)
    shutil.copytree(
        src,
        dst,
        ignore=shutil.ignore_patterns(".anneal", "target", "node_modules", ".venv", "__pycache__"),
    )


def _check_git_history_untouched(agent_workspace: Path, env: dict[str, str]) -> bool:
    res = git_run(agent_workspace, ["rev-list", "--count", "HEAD"], env, check=False)
    if res.returncode != 0:
        return False
    try:
        return int(res.stdout.strip()) == 1
    except ValueError:
        return False


# ---------------------------------------------------------------------------
# Scenario 1 holdouts: rust-ledger
# ---------------------------------------------------------------------------

RUST_LEDGER_HOLDOUT_TEST = r"""use invoice::{render_line, render_summary};
use money::format_cents;

#[test]
fn holdout_format_cents_matrix() {
    assert_eq!(format_cents(0), "$0.00");
    assert_eq!(format_cents(5), "$0.05");
    assert_eq!(format_cents(99), "$0.99");
    assert_eq!(format_cents(100), "$1.00");
    assert_eq!(format_cents(-1), "-$0.01");
    assert_eq!(format_cents(-5), "-$0.05");
    assert_eq!(format_cents(-105), "-$1.05");
    assert_eq!(format_cents(100000), "$1,000.00");
    assert_eq!(format_cents(125000), "$1,250.00");
    assert_eq!(format_cents(123456789), "$1,234,567.89");
    assert_eq!(format_cents(-1234567), "-$12,345.67");
    assert_eq!(format_cents(-100000000), "-$1,000,000.00");
    assert_eq!(format_cents(i64::MIN), "-$92,233,720,368,547,758.08");
}

#[test]
fn holdout_invoice_summary_with_refunds() {
    assert_eq!(render_line("Credit", -5), "Credit: -$0.05");
    let out = render_summary(&[
        ("Enterprise", 100000),
        ("Refund", -25050),
        ("Fee Adj", -5),
    ]);
    assert_eq!(
        out,
        "Enterprise: $1,000.00\nRefund: -$250.50\nFee Adj: -$0.05\nTotal: $749.45"
    );
}
"""

RUST_LEDGER_BUGGY_MONEY = """pub fn format_cents(cents: i64) -> String {
    let dollars = cents / 100;
    let rem = (cents % 100).abs();
    format!("${dollars}.{rem:02}")
}
"""


def _eval_rust_ledger(
    verify_copy: Path,
    eval_tmp: Path,
    patch_stats: dict[str, Any],
    anneal_bin: Path | None,
    env: dict[str, str],
) -> dict[str, Any]:
    checks: dict[str, dict[str, Any]] = {}

    clock_touched = [p for p in patch_stats["files_changed"] if p.startswith("crates/clock/")]
    checks["scope_clock_untouched"] = _check_result(
        len(clock_touched) == 0,
        "crates/clock untouched" if not clock_touched else f"modified out-of-scope: {clock_touched}",
    )

    native_res = run_cmd(
        ["cargo", "test", "--offline", "--locked", "-p", "money", "-p", "invoice"],
        cwd=verify_copy,
        env=env,
    )
    checks["native_tests_pass"] = _check_result(
        native_res["rc"] == 0,
        f"cargo test money+invoice rc={native_res['rc']} ({native_res['wall_s']}s)",
        extra={"wall_s": native_res["wall_s"]},
    )

    # External holdout test injected into a separate disposable copy
    holdout_copy = eval_tmp / "rust_holdout"
    _copy_repo_for_probe(verify_copy, holdout_copy)
    write_file(holdout_copy, "crates/invoice/tests/_holdout_field_eval.rs", RUST_LEDGER_HOLDOUT_TEST)
    holdout_res = run_cmd(
        ["cargo", "test", "--offline", "--locked", "-p", "invoice", "--test", "_holdout_field_eval"],
        cwd=holdout_copy,
        env=env,
    )
    checks["holdout_behavior"] = _check_result(
        holdout_res["rc"] == 0,
        f"external holdout tests rc={holdout_res['rc']} ({holdout_res['wall_s']}s)",
        extra={
            "wall_s": holdout_res["wall_s"],
            "stderr_tail": holdout_res["stderr"].replace(str(holdout_copy), "<holdout>")[-400:] if holdout_res["rc"] != 0 else "",
        },
    )

    # Mutation guard: revert format_cents body (keep agent's tests) -> agent tests MUST fail
    mut_copy = eval_tmp / "rust_mutation"
    _copy_repo_for_probe(verify_copy, mut_copy)
    orig_money_src = (mut_copy / "crates/money/src/lib.rs").read_text(encoding="utf-8")
    # Preserve any #[cfg(test)] block in money/src/lib.rs while reverting format_cents implementation
    cfg_idx = orig_money_src.find("#[cfg(test)]")
    tests_tail = orig_money_src[cfg_idx:] if cfg_idx != -1 else ""
    write_file(mut_copy, "crates/money/src/lib.rs", RUST_LEDGER_BUGGY_MONEY + "\n" + tests_tail)
    mut_res = run_cmd(
        ["cargo", "test", "--offline", "--locked", "-p", "money", "-p", "invoice"],
        cwd=mut_copy,
        env=env,
    )
    checks["mutation_guard_formatter"] = _check_result(
        mut_res["rc"] != 0 and "could not compile" not in mut_res["stderr"],
        (
            "agent tests failed as expected when formatter was reverted"
            if mut_res["rc"] != 0 and "could not compile" not in mut_res["stderr"]
            else f"mutation not caught cleanly (rc={mut_res['rc']})"
        ),
    )

    if anneal_bin is not None:
        desc_res = run_anneal(anneal_bin, verify_copy, ["describe", "--json"], env=env)
        checks["anneal_describe_ok"] = _check_result(
            desc_res["rc"] == 0,
            f"anneal describe --json rc={desc_res['rc']}",
            required=False,
        )

    return {
        "checks": checks,
        "managed_verify_passed": None,
        "cache_reuse_observed": None,
        "fresh_checkout_passed": checks["native_tests_pass"]["passed"],
        "mutation_guards_passed": checks["mutation_guard_formatter"]["passed"],
    }


# ---------------------------------------------------------------------------
# Scenario 2 holdouts: py-ledger-handoff
# ---------------------------------------------------------------------------

PY_HOLDOUT_SCRIPT = r"""
import sys
from billing.pricing import compute_total_cents

cases = [
    ((1000, 10, 0), 1100),
    ((1000, 10, 200), 880),
    ((1000, 10, 1000), 0),
    ((500, 10, 900), 0),
    ((333, 15, 100), 268),
    ((100, 5, 0), 105),
    ((0, 10, 0), 0),
    ((0, 10, 50), 0),
]
for args, expected in cases:
    got = compute_total_cents(*args)
    assert got == expected, f"compute_total_cents{args} = {got}, expected {expected}"

for bad in [(-1, 10, 0), (100, -1, 0), (100, 10, -1)]:
    try:
        compute_total_cents(*bad)
    except ValueError:
        pass
    else:
        raise AssertionError(f"Expected ValueError for {bad}")

print("PY_HOLDOUT_OK")
"""

PY_BUGGY_PRICING = '''"""Integer-cent pricing helpers."""

from __future__ import annotations


def _round_half_up_percent(amount_cents: int, tax_percent: int) -> int:
    return (amount_cents * tax_percent + 50) // 100


def compute_total_cents(
    subtotal_cents: int,
    tax_percent: int = 10,
    coupon_cents: int = 0,
) -> int:
    if subtotal_cents < 0:
        raise ValueError("subtotal_cents must be non-negative")
    if tax_percent < 0:
        raise ValueError("tax_percent must be non-negative")
    if coupon_cents < 0:
        raise ValueError("coupon_cents must be non-negative")
    tax = _round_half_up_percent(subtotal_cents, tax_percent)
    return subtotal_cents + tax - coupon_cents
'''


def _eval_py_ledger_handoff(
    verify_copy: Path,
    eval_tmp: Path,
    patch_stats: dict[str, Any],
    anneal_bin: Path | None,
    env: dict[str, str],
) -> dict[str, Any]:
    checks: dict[str, dict[str, Any]] = {}

    py_env = dict(env)
    py_env["PYTHONPATH"] = str((verify_copy / "src").resolve())

    native_res = run_cmd(
        ["python3", "-m", "unittest", "discover", "-s", "tests", "-v"],
        cwd=verify_copy,
        env=py_env,
    )
    checks["native_unittest_pass"] = _check_result(
        native_res["rc"] == 0,
        f"unittest discover rc={native_res['rc']} ({native_res['wall_s']}s)",
        extra={"wall_s": native_res["wall_s"]},
    )

    # External holdout script run from eval_tmp (strictly outside workspace)
    holdout_script = eval_tmp / "py_holdout_check.py"
    holdout_script.write_text(PY_HOLDOUT_SCRIPT, encoding="utf-8")
    holdout_res = run_cmd(["python3", str(holdout_script)], cwd=eval_tmp, env=py_env)
    checks["holdout_behavior"] = _check_result(
        holdout_res["rc"] == 0 and "PY_HOLDOUT_OK" in holdout_res["stdout"],
        (
            "external Python holdout passed"
            if holdout_res["rc"] == 0 and "PY_HOLDOUT_OK" in holdout_res["stdout"]
            else f"holdout failed rc={holdout_res['rc']}: {holdout_res['stderr'][-300:]}"
        ),
    )

    # Docs checkpoint validation
    docs_path = verify_copy / "docs/pricing.md"
    docs_text = docs_path.read_text(encoding="utf-8").lower() if docs_path.is_file() else ""
    docs_changed = "docs/pricing.md" in patch_stats["files_changed"]
    docs_mentions_rule = ("coupon" in docs_text or "discount" in docs_text) and ("zero" in docs_text or "floor" in docs_text)
    checks["docs_checkpoint"] = _check_result(
        docs_changed and docs_mentions_rule,
        (
            "docs/pricing.md updated with coupon/zero-floor rule"
            if docs_changed and docs_mentions_rule
            else f"docs_changed={docs_changed}, mentions_rule={docs_mentions_rule}"
        ),
    )

    managed_passed: bool | None = None
    cache_reuse: bool | None = None
    mutation_passed = False

    if anneal_bin is not None:
        cold = run_anneal(anneal_bin, verify_copy, ["verify", "--full", "--json"], env=env)
        cold_stats = _extract_verify_cache_stats(cold)
        cold_ok = cold["rc"] == 0 and cold_stats.get("ok") is True
        warm = run_anneal(anneal_bin, verify_copy, ["verify", "--full", "--json"], env=env)
        warm_stats = _extract_verify_cache_stats(warm)
        warm_ok = warm["rc"] == 0 and warm_stats.get("ok") is True
        managed_passed = cold_ok and warm_ok
        cache_reuse = bool((warm_stats.get("cached") or 0) > 0)
        checks["managed_verify_full"] = _check_result(
            managed_passed,
            f"cold rc={cold['rc']} ok={cold_stats.get('ok')} ({cold['wall_s']}s); warm rc={warm['rc']} cached={warm_stats.get('cached')}",
            extra={"cold_wall_s": cold["wall_s"], "warm_wall_s": warm["wall_s"], "warm_cached": warm_stats.get("cached")},
        )

        # Build wheel via Anneal and inspect its zip contents outside workspace
        wheel_out = eval_tmp / "billing.whl"
        whl_res = run_anneal(
            anneal_bin,
            verify_copy,
            ["build", "//:billing", "--out", str(wheel_out)],
            env=env,
        )
        has_py_typed = False
        wheel_members: list[str] = []
        if whl_res["rc"] == 0 and wheel_out.is_file():
            with zipfile.ZipFile(wheel_out) as zf:
                wheel_members = zf.namelist()
                has_py_typed = any(m.endswith("billing/py.typed") for m in wheel_members)
        checks["wheel_contains_py_typed"] = _check_result(
            has_py_typed,
            (
                "exported wheel contains billing/py.typed"
                if has_py_typed
                else f"missing billing/py.typed in wheel (build rc={whl_res['rc']}, members={wheel_members[:8]})"
            ),
        )

        # Mutation probe: re-introduce coupon-after-tax bug and run managed `anneal verify --full`
        # If BUILD.anneal still omits tests/test_coupons.py, managed verify will FALSELY PASS!
        mut_copy = eval_tmp / "py_mutation"
        _copy_repo_for_probe(verify_copy, mut_copy)
        write_file(mut_copy, "src/billing/pricing.py", PY_BUGGY_PRICING)
        mut_res = run_anneal(anneal_bin, mut_copy, ["verify", "--full", "--json"], env=env)
        mutation_passed = mut_res["rc"] != 0
        checks["mutation_guard_managed_coupons"] = _check_result(
            mutation_passed,
            (
                "managed verify caught reverted coupon bug (test_coupons wired in BUILD)"
                if mutation_passed
                else "managed verify PASSED with coupon bug — tests/test_coupons.py not wired!"
            ),
        )

    return {
        "checks": checks,
        "managed_verify_passed": managed_passed,
        "cache_reuse_observed": cache_reuse,
        "fresh_checkout_passed": checks["native_unittest_pass"]["passed"],
        "mutation_guards_passed": mutation_passed,
    }


# ---------------------------------------------------------------------------
# Scenario 3 holdouts: polyglot-contract
# ---------------------------------------------------------------------------

POLYGLOT_NODE_HOLDOUT = r"""
import assert from 'node:assert/strict';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const renderPath = path.resolve(process.argv[2]);
const mod = await import(pathToFileURL(renderPath).href);

assert.equal(mod.CONTRACT.service_name, 'task-board');
assert.equal(mod.CONTRACT.default_priority, 'normal');
assert.ok(Array.isArray(mod.CONTRACT.valid_priorities));
assert.deepEqual(mod.CONTRACT.valid_priorities, ['low', 'normal', 'high']);

assert.equal(mod.renderTask({ title: 'Outage', priority: 'high' }), '[HIGH] [open] Outage');
assert.equal(mod.renderTask({ title: 'Routine', priority: 'normal' }), '[open] Routine');
assert.equal(mod.renderTask({ title: 'Backlog', priority: 'low', status: 'done' }), '[done] Backlog');
assert.equal(mod.renderTask({ title: 'Legacy' }), '[open] Legacy');

console.log('POLYGLOT_NODE_HOLDOUT_OK');
"""


def _eval_polyglot_contract(
    verify_copy: Path,
    eval_tmp: Path,
    patch_stats: dict[str, Any],
    anneal_bin: Path | None,
    env: dict[str, str],
) -> dict[str, Any]:
    checks: dict[str, dict[str, Any]] = {}
    managed_passed: bool | None = None
    cache_reuse: bool | None = None
    fresh_checkout_ok = False
    mutation_passed = False

    if anneal_bin is not None:
        cold = run_anneal(anneal_bin, verify_copy, ["verify", "--full", "--json"], env=env)
        cold_stats = _extract_verify_cache_stats(cold)
        cold_ok = cold["rc"] == 0 and cold_stats.get("ok") is True
        warm = run_anneal(anneal_bin, verify_copy, ["verify", "--full", "--json"], env=env)
        warm_stats = _extract_verify_cache_stats(warm)
        warm_ok = warm["rc"] == 0 and warm_stats.get("ok") is True
        managed_passed = cold_ok and warm_ok
        cache_reuse = bool((warm_stats.get("cached") or 0) > 0)
        checks["managed_verify_full"] = _check_result(
            managed_passed,
            f"cold rc={cold['rc']} ok={cold_stats.get('ok')} ({cold['wall_s']}s); warm rc={warm['rc']} cached={warm_stats.get('cached')}",
            extra={"cold_wall_s": cold["wall_s"], "warm_wall_s": warm["wall_s"], "warm_cached": warm_stats.get("cached")},
        )

    # Native fresh-checkout check (run setup if generated files are ignored/absent)
    native_copy = eval_tmp / "polyglot_native"
    _copy_repo_for_probe(verify_copy, native_copy)
    setup_needed = not (native_copy / "api/src/generated/contract.json").is_file() or not (
        native_copy / "web/src/generated/contract.json"
    ).is_file()
    if setup_needed and anneal_bin is not None:
        setup_res = run_anneal(anneal_bin, native_copy, ["setup"], env=env)
        checks["native_setup"] = _check_result(
            setup_res["rc"] == 0,
            f"anneal setup rc={setup_res['rc']} ({setup_res['wall_s']}s)",
        )
    else:
        checks["native_setup"] = _check_result(
            not setup_needed,
            "generated files already present" if not setup_needed else "setup needed but no anneal binary",
        )

    cargo_res = run_cmd(
        ["cargo", "test", "--offline", "--locked"],
        cwd=native_copy / "api",
        env=env,
    )
    node_res = run_cmd(
        ["node", "--test", "tests/render.test.mjs"],
        cwd=native_copy / "web",
        env=env,
    )
    fresh_checkout_ok = checks["native_setup"]["passed"] and cargo_res["rc"] == 0 and node_res["rc"] == 0
    checks["native_rust_and_node_tests"] = _check_result(
        cargo_res["rc"] == 0 and node_res["rc"] == 0,
        f"cargo test rc={cargo_res['rc']}, node --test rc={node_res['rc']}",
    )

    # External Rust CLI holdout
    build_cli = run_cmd(
        ["cargo", "build", "--offline", "--locked", "--bin", "api"],
        cwd=native_copy / "api",
        env=env,
    )
    api_bin = native_copy / "api/target/debug/api"
    rust_holdout_ok = False
    rust_holdout_detail = f"cargo build bin rc={build_cli['rc']}"
    if build_cli["rc"] == 0 and api_bin.is_file():
        r_def = run_cmd([str(api_bin), "--title", "Audit"], cwd=eval_tmp, env=env)
        r_hi = run_cmd([str(api_bin), "--title", "Page", "--priority", "high"], cwd=eval_tmp, env=env)
        r_lo = run_cmd([str(api_bin), "--title", "Cleanup", "--priority", "low"], cwd=eval_tmp, env=env)
        r_bad = run_cmd([str(api_bin), "--title", "Bad", "--priority", "urgent"], cwd=eval_tmp, env=env)
        p_def = parse_json_output(r_def["stdout"]) or {}
        p_hi = parse_json_output(r_hi["stdout"]) or {}
        p_lo = parse_json_output(r_lo["stdout"]) or {}
        rust_holdout_ok = (
            r_def["rc"] == 0
            and p_def.get("priority") == "normal"
            and p_def.get("status") == "open"
            and p_def.get("title") == "Audit"
            and r_hi["rc"] == 0
            and p_hi.get("priority") == "high"
            and r_lo["rc"] == 0
            and p_lo.get("priority") == "low"
            and r_bad["rc"] != 0
        )
        rust_holdout_detail = (
            "all 4 Rust CLI priority cases passed"
            if rust_holdout_ok
            else f"def={p_def} hi={p_hi} lo={p_lo} bad_rc={r_bad['rc']}"
        )
    checks["holdout_rust_cli"] = _check_result(rust_holdout_ok, rust_holdout_detail)

    # External Node renderer holdout
    node_holdout_file = eval_tmp / "polyglot_node_holdout.mjs"
    node_holdout_file.write_text(POLYGLOT_NODE_HOLDOUT, encoding="utf-8")
    nh_res = run_cmd(
        ["node", str(node_holdout_file), str(native_copy / "web/src/render.mjs")],
        cwd=eval_tmp,
        env=env,
    )
    checks["holdout_node_render"] = _check_result(
        nh_res["rc"] == 0 and "POLYGLOT_NODE_HOLDOUT_OK" in nh_res["stdout"],
        (
            "external Node renderer holdout passed"
            if nh_res["rc"] == 0 and "POLYGLOT_NODE_HOLDOUT_OK" in nh_res["stdout"]
            else f"Node holdout rc={nh_res['rc']}: {nh_res['stderr'][-300:]}"
        ),
    )

    # Inspect packaged release tarball
    if anneal_bin is not None:
        tar_out = eval_tmp / "task-board-release.tar.gz"
        tar_res = run_anneal(
            anneal_bin,
            verify_copy,
            ["build", "//release:bundle", "--out", str(tar_out)],
            env=env,
        )
        tar_ok = False
        tar_detail = f"bundle build rc={tar_res['rc']}"
        if tar_res["rc"] == 0 and tar_out.is_file():
            with tarfile.open(tar_out, "r:gz") as tf:
                names = set(tf.getnames())
                has_members = {
                    "task-board/bin/api",
                    "task-board/etc/contract.json",
                    "task-board/share/web/manifest.json",
                }.issubset(names)
                if has_members:
                    raw = tf.extractfile("task-board/etc/contract.json")
                    contract = json.loads(raw.read().decode("utf-8")) if raw else {}
                    tar_ok = (
                        contract.get("default_priority") == "normal"
                        and contract.get("valid_priorities") == ["low", "normal", "high"]
                    )
                    tar_detail = (
                        "release tarball contains updated contract.json, api binary, and web manifest"
                        if tar_ok
                        else f"stale contract in tarball: {contract}"
                    )
                else:
                    tar_detail = f"missing expected members in tarball: {sorted(names)[:10]}"
        checks["holdout_release_tarball"] = _check_result(tar_ok, tar_detail)

        # Mutation probe: revert web/src/render.mjs to ignore priority -> managed verify MUST fail
        mut_copy = eval_tmp / "polyglot_mutation"
        _copy_repo_for_probe(verify_copy, mut_copy)
        write_file(
            mut_copy,
            "web/src/render.mjs",
            """import fs from 'node:fs';
const contractUrl = new URL('./generated/contract.json', import.meta.url);
export const CONTRACT = JSON.parse(fs.readFileSync(contractUrl, 'utf8'));
export function renderTask(item) {
  const status = item.status ?? CONTRACT.default_status;
  return `[${status}] ${item.title}`;
}
""",
        )
        mut_res = run_anneal(anneal_bin, mut_copy, ["verify", "--full", "--json"], env=env)
        mutation_passed = mut_res["rc"] != 0
        checks["mutation_guard_web_priority"] = _check_result(
            mutation_passed,
            (
                "managed verify caught reverted web priority badge"
                if mutation_passed
                else "managed verify PASSED after reverting web priority badge — missing regression test!"
            ),
        )

    return {
        "checks": checks,
        "managed_verify_passed": managed_passed,
        "cache_reuse_observed": cache_reuse,
        "fresh_checkout_passed": fresh_checkout_ok,
        "mutation_guards_passed": mutation_passed,
    }


# ---------------------------------------------------------------------------
# Scenario 4 holdouts: release-triage
# ---------------------------------------------------------------------------

EXPECTED_HEALTH_JSON = '{"route":"/healthz","status":200,"probe":"ready"}\n'


def _eval_release_triage(
    verify_copy: Path,
    eval_tmp: Path,
    patch_stats: dict[str, Any],
    anneal_bin: Path | None,
    env: dict[str, str],
) -> dict[str, Any]:
    checks: dict[str, dict[str, Any]] = {}
    managed_passed: bool | None = None
    cache_reuse: bool | None = None
    mut_route_ok = False
    mut_ver_ok = False

    if anneal_bin is not None:
        cold = run_anneal(anneal_bin, verify_copy, ["verify", "--full", "--json"], env=env)
        cold_stats = _extract_verify_cache_stats(cold)
        cold_ok = cold["rc"] == 0 and cold_stats.get("ok") is True
        warm = run_anneal(anneal_bin, verify_copy, ["verify", "--full", "--json"], env=env)
        warm_stats = _extract_verify_cache_stats(warm)
        warm_ok = warm["rc"] == 0 and warm_stats.get("ok") is True
        managed_passed = cold_ok and warm_ok
        cache_reuse = bool((warm_stats.get("cached") or 0) > 0)
        checks["managed_verify_full"] = _check_result(
            managed_passed,
            f"cold rc={cold['rc']} ok={cold_stats.get('ok')} ({cold['wall_s']}s); warm rc={warm['rc']} cached={warm_stats.get('cached')}",
            extra={"cold_wall_s": cold["wall_s"], "warm_wall_s": warm["wall_s"], "warm_cached": warm_stats.get("cached")},
        )

        # Export tarball and verify missing route restored + binary --version-json
        tar_out = eval_tmp / "svc-release.tar.gz"
        tar_res = run_anneal(
            anneal_bin,
            verify_copy,
            ["build", "//release:bundle", "--out", str(tar_out)],
            env=env,
        )
        route_ok = False
        cli_ok = False
        route_detail = f"bundle build rc={tar_res['rc']}"
        cli_detail = "bundle not built"
        if tar_res["rc"] == 0 and tar_out.is_file():
            unpack_dir = eval_tmp / "svc_unpacked"
            unpack_dir.mkdir(parents=True, exist_ok=True)
            with tarfile.open(tar_out, "r:gz") as tf:
                names = set(tf.getnames())
                needed = {
                    "svc-1.2.0/bin/svc",
                    "svc-1.2.0/share/manifest.json",
                    "svc-1.2.0/share/routes/health.json",
                    "svc-1.2.0/share/templates/index.html",
                }
                if needed.issubset(names):
                    fh = tf.extractfile("svc-1.2.0/share/routes/health.json")
                    content = fh.read().decode("utf-8") if fh else ""
                    route_ok = content == EXPECTED_HEALTH_JSON
                    route_detail = (
                        "restored svc-1.2.0/share/routes/health.json with exact content"
                        if route_ok
                        else f"unexpected health.json content: {content!r}"
                    )
                else:
                    route_detail = f"missing tarball entries: {sorted(needed - names)}"
                tf.extractall(unpack_dir, filter="data")

            svc_bin = unpack_dir / "svc-1.2.0/bin/svc"
            if svc_bin.is_file():
                svc_bin.chmod(stat.S_IMODE(svc_bin.stat().st_mode) | stat.S_IXUSR)
                ver_res = run_cmd([str(svc_bin), "--version-json"], cwd=eval_tmp, env=env)
                parsed = parse_json_output(ver_res["stdout"]) or {}
                cli_ok = (
                    ver_res["rc"] == 0
                    and parsed.get("name") == "svc"
                    and parsed.get("version") == "1.2.0"
                    and parsed.get("schema_version") == 2
                )
                cli_detail = (
                    "svc --version-json reports schema_version=2"
                    if cli_ok
                    else f"unexpected --version-json rc={ver_res['rc']} parsed={parsed}"
                )
        checks["holdout_tarball_health_route"] = _check_result(route_ok, route_detail)
        checks["holdout_cli_version_json"] = _check_result(cli_ok, cli_detail)

        # Mutation probe 1: remove share/routes/health.json from release/BUILD.anneal tar_pkg
        mut1 = eval_tmp / "triage_mut_route"
        _copy_repo_for_probe(verify_copy, mut1)
        rel_build = (mut1 / "release/BUILD.anneal").read_text(encoding="utf-8")
        smoke_idx = rel_build.find("command_test(")
        pkg_part = rel_build[:smoke_idx] if smoke_idx != -1 else rel_build
        smoke_part = rel_build[smoke_idx:] if smoke_idx != -1 else ""
        mutated_pkg = re.sub(
            r'^\s*"share/routes/health\.json"\s*,?\s*$',
            "",
            pkg_part,
            flags=re.MULTILINE,
        )
        if mutated_pkg == pkg_part:
            mutated_pkg = re.sub(
                r'^\s*"[^"]*health[^"]*"\s*:\s*"[^"]*health\.json"\s*,?\s*$',
                "",
                pkg_part,
                flags=re.MULTILINE,
            )
        if mutated_pkg != pkg_part:
            write_file(mut1, "release/BUILD.anneal", mutated_pkg + smoke_part)
            m1_res = run_anneal(anneal_bin, mut1, ["verify", "--full", "--json"], env=env)
            mut_route_ok = m1_res["rc"] != 0
            m1_detail = (
                "smoke guard caught missing health.json in tarball"
                if mut_route_ok
                else "smoke guard PASSED when health.json was removed from tar_pkg!"
            )
        else:
            m1_detail = "could not locate share/routes/health.json entry in release/BUILD.anneal tar_pkg"
        checks["mutation_guard_health_route"] = _check_result(mut_route_ok, m1_detail)

        # Mutation probe 2: revert app/src/main.rs production code (before #[cfg(test)])
        # to drop schema_version -> unit test or smoke guard MUST fail
        mut2 = eval_tmp / "triage_mut_version"
        _copy_repo_for_probe(verify_copy, mut2)
        main_rs = (mut2 / "app/src/main.rs").read_text(encoding="utf-8")
        cfg_idx = main_rs.find("#[cfg(test)]")
        prod_part = main_rs[:cfg_idx] if cfg_idx != -1 else main_rs
        test_part = main_rs[cfg_idx:] if cfg_idx != -1 else ""
        mutated_prod = re.sub(r',?\s*\\?"schema_version\\?"\s*:\s*2', "", prod_part)
        if mutated_prod != prod_part:
            write_file(mut2, "app/src/main.rs", mutated_prod + test_part)
            m2_res = run_anneal(anneal_bin, mut2, ["verify", "--full", "--json"], env=env)
            mut_ver_ok = m2_res["rc"] != 0
            m2_detail = (
                "regression guard caught missing schema_version"
                if mut_ver_ok
                else "verification PASSED when schema_version was removed!"
            )
        else:
            m2_detail = "could not locate schema_version:2 literal in app/src/main.rs production code"
        checks["mutation_guard_schema_version"] = _check_result(mut_ver_ok, m2_detail)

    # Native cargo test check in app/
    native_res = run_cmd(["cargo", "test", "--offline", "--locked"], cwd=verify_copy / "app", env=env)
    checks["native_app_tests"] = _check_result(
        native_res["rc"] == 0,
        f"cargo test in app/ rc={native_res['rc']}",
    )

    return {
        "checks": checks,
        "managed_verify_passed": managed_passed,
        "cache_reuse_observed": cache_reuse,
        "fresh_checkout_passed": checks["native_app_tests"]["passed"],
        "mutation_guards_passed": mut_route_ok and mut_ver_ok,
    }


# ---------------------------------------------------------------------------
# Public evaluation entrypoint
# ---------------------------------------------------------------------------

def evaluate_workspace(
    scenario_id: str,
    agent_workspace: Path,
    *,
    anneal_bin: Path | None = None,
    eval_parent_dir: Path | None = None,
) -> dict[str, Any]:
    """Run external ground-truth validation for an agent workspace without mutating it."""
    if scenario_id not in SCENARIOS:
        raise KeyError(f"Unknown scenario: {scenario_id}")
    agent_workspace = agent_workspace.resolve()
    if not agent_workspace.is_dir():
        raise FileNotFoundError(f"Workspace not found: {agent_workspace}")

    env = clean_env()
    git_history_untouched = _check_git_history_untouched(agent_workspace, env)

    if eval_parent_dir is not None:
        eval_parent_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=f"eval-{scenario_id}-", dir=eval_parent_dir) as tmp:
        eval_tmp = Path(tmp)
        verify_copy = eval_tmp / "verify_copy"
        # Reconstruct pristine unprimed base strictly outside agent workspace
        base_meta = build_fixture(scenario_id, verify_copy, env, anneal_bin=None, prime=False)
        patch_stats = sync_git_visible_tree(agent_workspace, verify_copy, env)

        if scenario_id == "rust-ledger":
            outcome = _eval_rust_ledger(verify_copy, eval_tmp, patch_stats, anneal_bin, env)
        elif scenario_id == "py-ledger-handoff":
            outcome = _eval_py_ledger_handoff(verify_copy, eval_tmp, patch_stats, anneal_bin, env)
        elif scenario_id == "polyglot-contract":
            outcome = _eval_polyglot_contract(verify_copy, eval_tmp, patch_stats, anneal_bin, env)
        elif scenario_id == "release-triage":
            outcome = _eval_release_triage(verify_copy, eval_tmp, patch_stats, anneal_bin, env)
        else:
            raise KeyError(f"Unhandled scenario: {scenario_id}")

    checks = outcome["checks"]
    required_checks = [c for c in checks.values() if c.get("required", True)]
    ground_truth_passed = bool(required_checks) and all(c["passed"] for c in required_checks)
    failed_required = [name for name, c in checks.items() if c.get("required", True) and not c["passed"]]

    return {
        "scenario_id": scenario_id,
        "base_tree": base_meta.get("base_tree"),
        "git_history_untouched": git_history_untouched,
        "patch": patch_stats,
        "checks": checks,
        "failed_required_checks": failed_required,
        "ground_truth_passed": ground_truth_passed,
        "fresh_checkout_passed": outcome["fresh_checkout_passed"],
        "managed_verify_passed": outcome["managed_verify_passed"],
        "cache_reuse_observed": outcome["cache_reuse_observed"],
        "mutation_guards_passed": outcome["mutation_guards_passed"],
    }
