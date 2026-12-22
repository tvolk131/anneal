#!/usr/bin/env python3
"""Opt-in live runner and offline replay verifier for `examples/contracts-wasm`.

Exercises the real Rust -> Wasm (`wasm32-unknown-unknown` via pinned Nix
`rustc` + `lld`) -> `wasm-bindgen` -> TypeScript (`tsc --noEmit`) -> Vite
(`vite build`) -> Node 22 runtime (`node --test`) pipeline under Anneal, and
compares against running the same native tools directly without Anneal.

Usage (opt-in live run inside `nix develop`):
  nix develop --command python3 scripts/contracts-wasm/run.py \\
    --live --anneal target/debug/anneal --out docs/benchmarks/contracts-wasm.jsonl

Offline replay verification (no Anneal binary, no network):
  python3 scripts/contracts-wasm/run.py --replay docs/benchmarks/contracts-wasm.jsonl
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[2]
EXAMPLE_DIR = ROOT / "examples" / "contracts-wasm"
SCRATCH_BASE = ROOT / "target" / "contracts" / "wasm"
SCRATCH_LIMIT_BYTES = int(1.4 * (1 << 30))  # 1.4 GiB hard ceiling

ANNEAL_PHASES = [
    "clean",
    "internal_change",
    "public_api_change",
    "breaking_and_stale",
    "recovery",
    "consumer_only_edit",
]
NATIVE_PHASES = [
    "native_clean",
    "native_internal_change",
    "native_public_api_change",
    "native_consumer_only_edit",
]
CACHE_HITS = {"local", "remote"}

# Each edit is (relative_path, before, after). `before` must match exactly once.
EDITS = {
    "internal_change": (
        "rust/src/lib.rs",
        """/// Internal basis-point helper (half-up rounding).
fn apply_bps(amount: u64, bps: u16) -> u64 {
    let clamped = bps.min(MAX_BPS) as u64;
    (amount.saturating_mul(clamped) + 5_000) / 10_000
}""",
        """/// Internal basis-point helper (u128 intermediate half-up rounding).
fn apply_bps(amount: u64, bps: u16) -> u64 {
    if amount == 0 || bps == 0 {
        return 0;
    }
    let clamped = bps.min(MAX_BPS) as u128;
    let numer = (amount as u128) * clamped + 5_000;
    (numer / 10_000) as u64
}""",
    ),
    "public_api_change": (
        "rust/src/lib.rs",
        """#[wasm_bindgen]
pub fn contract_version() -> u32 {
    1
}""",
        """#[wasm_bindgen]
pub fn contract_version() -> u32 {
    1
}

#[wasm_bindgen]
pub fn format_usd_cents(cents: u64) -> String {
    format!("${}.{:02}", cents / 100, cents % 100)
}""",
    ),
    "breaking_and_stale": (
        "rust/src/lib.rs",
        """/// Computes the discounted line total in cents with half-up basis-point rounding.
///
/// ```
/// assert_eq!(invoice_wasm::quote_line_total_cents(1_999, 3, 1_000), 5_397);
/// ```
#[wasm_bindgen]
pub fn quote_line_total_cents(unit_cents: u32, quantity: u32, discount_bps: u16) -> u64 {
    let gross = (unit_cents as u64).saturating_mul(quantity as u64);
    let discount = apply_bps(gross, discount_bps);
    gross.saturating_sub(discount)
}

#[wasm_bindgen]
pub fn calculate_tax_cents(subtotal_cents: u64, tax_bps: u16) -> u64 {
    apply_bps(subtotal_cents, tax_bps)
}

#[wasm_bindgen]
pub fn compute_invoice_quote(
    unit_cents: u32,
    quantity: u32,
    discount_bps: u16,
    tax_bps: u16,
) -> InvoiceQuote {
    let subtotal_cents = quote_line_total_cents(unit_cents, quantity, discount_bps);""",
        """/// Computes the discounted line total in cents with half-up basis-point rounding (v2 rename).
///
/// ```
/// assert_eq!(invoice_wasm::quote_line_total_v2(1_999, 3, 1_000), 5_397);
/// ```
#[wasm_bindgen]
pub fn quote_line_total_v2(unit_cents: u32, quantity: u32, discount_bps: u16) -> u64 {
    let gross = (unit_cents as u64).saturating_mul(quantity as u64);
    let discount = apply_bps(gross, discount_bps);
    gross.saturating_sub(discount)
}

#[wasm_bindgen]
pub fn calculate_tax_cents(subtotal_cents: u64, tax_bps: u16) -> u64 {
    apply_bps(subtotal_cents, tax_bps)
}

#[wasm_bindgen]
pub fn compute_invoice_quote(
    unit_cents: u32,
    quantity: u32,
    discount_bps: u16,
    tax_bps: u16,
) -> InvoiceQuote {
    let subtotal_cents = quote_line_total_v2(unit_cents, quantity, discount_bps);""",
    ),
    "breaking_unit_test_update": (
        "rust/src/lib.rs",
        """    #[test]
    fn discounts_round_half_up() {
        assert_eq!(quote_line_total_cents(1_999, 3, 1_000), 5_397);
        assert_eq!(quote_line_total_cents(500, 2, 0), 1_000);
    }""",
        """    #[test]
    fn discounts_round_half_up() {
        assert_eq!(quote_line_total_v2(1_999, 3, 1_000), 5_397);
        assert_eq!(quote_line_total_v2(500, 2, 0), 1_000);
    }""",
    ),
    "consumer_only_edit": (
        "web/src/app.ts",
        """export function renderReceipt(input: OrderInput): string {
  return priceInvoice(input).receiptLine;
}""",
        """export function renderReceipt(input: OrderInput): string {
  const priced = priceInvoice(input);
  return priced.receiptLine;
}""",
    ),
}

PUBLIC_API_MARKER = "export function format_usd_cents("
BREAKING_STALE_SYMBOL = "export function quote_line_total_cents("

FORBIDDEN_PATH_PATTERNS = [
    re.compile(r"/Users/"),
    re.compile(r"/home/"),
    re.compile(r"/nix/store/"),
    re.compile(r"/private/tmp/"),
    re.compile(r"/tmp/"),
    re.compile(r"file://"),
]


def apply_edit(text: str, edit: tuple[str, str, str]) -> str:
    path, before, after = edit
    count = text.count(before)
    if count != 1:
        raise ValueError(f"{path}: expected exactly 1 match for edit site, found {count}")
    return text.replace(before, after, 1)


def sha256_file(path: Path) -> str | None:
    if not path.is_file():
        return None
    return hashlib.sha256(path.read_bytes()).hexdigest()


def label_of(action_name: str) -> str | None:
    return next((tok for tok in action_name.split() if tok.startswith("//")), None)


def find_action(actions: list[dict], target: str, prefix: str | None = None) -> dict | None:
    for act in actions:
        if label_of(act["action"]) == target:
            if prefix is None or act["action"].startswith(prefix):
                return act
    return None


def summarize_verify(result: dict) -> dict:
    actions = []
    for a in result["actions"]:
        actions.append(
            {
                "action": a["action"],
                "cache": a["cache"],
                "code": a["code"],
                "cases": a.get("cases"),
            }
        )
    return {
        "ok": result["ok"],
        "mode": result["mode"],
        "complete": result["complete"],
        "summary": result["summary"],
        "actions": actions,
    }


def assert_sanitized(obj, path: str = "$") -> None:
    if isinstance(obj, str):
        for pat in FORBIDDEN_PATH_PATTERNS:
            if pat.search(obj):
                raise AssertionError(f"unsanitized string at {path}: matched {pat.pattern!r}")
    elif isinstance(obj, dict):
        for k, v in obj.items():
            assert_sanitized(k, f"{path}.{k}")
            assert_sanitized(v, f"{path}.{k}")
    elif isinstance(obj, list):
        for i, item in enumerate(obj):
            assert_sanitized(item, f"{path}[{i}]")


def check_anneal_phase(record: dict) -> None:
    assert_sanitized(record)
    phase = record["phase"]
    v = record["verify"]
    acts = v["actions"]
    problems: list[str] = []

    if record.get("kind") != "anneal":
        problems.append(f"unexpected kind {record.get('kind')!r}")
    expected_mode = "full" if phase == "clean" else "affected"
    if v["mode"] != expected_mode:
        problems.append(f"mode {v['mode']!r} != {expected_mode!r}")
    if not v["complete"] and phase != "breaking_and_stale":
        problems.append("incomplete verification")

    wasm_act = find_action(acts, "//rust:wasm", "genrule")
    vendor_act = find_action(acts, "//rust:vendor", "genrule")
    pkg_act = find_action(acts, "//bindings:pkg", "genrule")
    dts_act = find_action(acts, "//bindings:dts", "genrule")
    tc_act = find_action(acts, "//web:typecheck", "npm_workspace build")
    bundle_act = find_action(acts, "//web:bundle", "npm_workspace build")
    runtime_act = find_action(acts, "//web:runtime_test", "command_test")

    if phase != "consumer_only_edit":
        for name, act in [
            ("//rust:wasm", wasm_act),
            ("//bindings:pkg", pkg_act),
            ("//bindings:dts", dts_act),
            ("//web:typecheck", tc_act),
            ("//web:bundle", bundle_act),
            ("//web:runtime_test", runtime_act),
        ]:
            if act is None:
                problems.append(f"missing expected action for {name}")

    if phase == "breaking_and_stale":
        failed = [a for a in acts if a["code"] != "ok"]
        if v["ok"] or record["verify_exit"] != 1 or not failed:
            problems.append("breaking API change was not rejected")
        if any(not (label_of(a["action"]) or "").startswith("//web:") for a in failed):
            problems.append("failure escaped consumer //web:* package")
        for producer in [wasm_act, pkg_act, dts_act]:
            if producer and producer["code"] != "ok":
                problems.append(f"producer failed: {producer['action']}")
        if pkg_act and pkg_act["cache"] in CACHE_HITS:
            problems.append("wasm-bindgen reused cached bindings on breaking edit")
        if not tc_act or tc_act["code"] != "action_failed":
            problems.append("TypeScript typecheck did not fail on breaking API change")
        if not bundle_act or bundle_act["code"] == "ok":
            if not runtime_act or runtime_act["code"] == "ok":
                problems.append("neither Vite bundle nor runtime test rejected breaking API")
        if record["check_before"] != 1 or not record["stale_reported"]:
            problems.append("setup --check did not report STALE on breaking phase")
        if not record.get("stale_on_disk_preserved"):
            problems.append("on-disk generated files did not preserve pre-breaking stale copy")
    else:
        if not v["ok"] or record["verify_exit"] != 0 or any(a["code"] != "ok" for a in acts):
            problems.append("verification failed")
        if not runtime_act or runtime_act.get("cases") != {"total": 5, "failed": 0, "skipped": 0}:
            problems.append(f"unexpected runtime_test cases: {runtime_act and runtime_act.get('cases')}")

    if phase == "clean":
        rust_unit = [a for a in acts if a["action"].startswith("cargo_workspace test-run //rust:core")]
        rust_doc = [a for a in acts if a["action"].startswith("cargo_workspace test //rust:core doc")]
        if not rust_unit or rust_unit[0].get("cases") != {"total": 4, "failed": 0, "skipped": 0}:
            problems.append(f"missing 4/4 native Rust unit tests: {rust_unit}")
        if not rust_doc or rust_doc[0]["code"] != "ok" or rust_doc[0].get("cases") != {"total": 2, "failed": 0, "skipped": 0}:
            problems.append(f"unexpected native Rust doc test: {rust_doc}")
        if record["check_before"] != 1 or record["setup_exit"] != 0 or record["check_after"] != 0:
            problems.append("clean setup/check sequence failed")
        for key in ("dts_sha", "js_sha", "wasm_sha"):
            if not record["artifacts"].get(key):
                problems.append(f"missing clean artifact digest {key}")

    if phase == "internal_change":
        if vendor_act and vendor_act["cache"] not in CACHE_HITS:
            problems.append("vendor tree was not cached on internal change")
        if wasm_act and wasm_act["cache"] in CACHE_HITS:
            problems.append("rust:wasm did not recompile on internal change")
        if pkg_act and pkg_act["cache"] in CACHE_HITS:
            problems.append("bindings:pkg did not rerun on internal change")
        if tc_act and tc_act["cache"] not in CACHE_HITS:
            problems.append("web:typecheck did NOT hit cache on unchanged .d.ts contract")
        if bundle_act and bundle_act["cache"] in CACHE_HITS:
            problems.append("web:bundle did not re-bundle changed .wasm binary")
        if record["artifacts"]["dts_sha"] != record["clean_artifacts"]["dts_sha"]:
            problems.append("internal change mutated invoice_wasm.d.ts")
        if record["artifacts"]["wasm_sha"] == record["clean_artifacts"]["wasm_sha"]:
            problems.append("internal change did not alter invoice_wasm_bg.wasm bytes")
        if record["check_before"] != 1 or not record["stale_reported"]:
            problems.append("setup --check did not detect updated .wasm bytes")
        if record["setup_exit"] != 0 or record["check_after"] != 0:
            problems.append("setup did not refresh updated .wasm bytes")

    if phase == "public_api_change":
        if tc_act and tc_act["cache"] in CACHE_HITS:
            problems.append("web:typecheck hit cache despite public API change")
        if bundle_act and bundle_act["cache"] in CACHE_HITS:
            problems.append("web:bundle hit cache despite public API change")
        if record["check_before"] != 1 or not record["stale_reported"]:
            problems.append("drift not reported before setup on public API change")
        if record["setup_exit"] != 0 or record["check_after"] != 0:
            problems.append("setup failed on public API change")
        if not record["public_api_marker_present"]:
            problems.append("materialized invoice_wasm.d.ts missing format_usd_cents")
        if record["artifacts"]["dts_sha"] == record["clean_artifacts"]["dts_sha"]:
            problems.append("public API change did not alter invoice_wasm.d.ts digest")

    if phase == "recovery":
        if record["check_before"] != 1 or record["setup_exit"] != 0 or record["check_after"] != 0:
            problems.append("recovery setup/check sequence failed")
        for key in ("dts_sha", "js_sha", "wasm_sha"):
            if record["artifacts"][key] != record["clean_artifacts"][key]:
                problems.append(f"recovery {key} differs from clean")

    if phase == "consumer_only_edit":
        rust_or_bindings_exec = [
            a
            for a in acts
            if ((label_of(a["action"]) or "").startswith("//rust:") or (label_of(a["action"]) or "").startswith("//bindings:"))
            and a["cache"] not in CACHE_HITS
        ]
        if rust_or_bindings_exec:
            problems.append(f"consumer edit re-executed upstream: {[a['action'] for a in rust_or_bindings_exec]}")
        if not tc_act or tc_act["cache"] in CACHE_HITS:
            problems.append("web:typecheck did not run on consumer edit")
        if not bundle_act or bundle_act["cache"] in CACHE_HITS:
            problems.append("web:bundle did not run on consumer edit")

    if problems:
        raise AssertionError(f"anneal {phase}: {'; '.join(problems)}")


def check_native_phase(record: dict) -> None:
    assert_sanitized(record)
    phase = record["phase"]
    problems: list[str] = []
    if record.get("kind") != "native":
        problems.append(f"unexpected kind {record.get('kind')!r}")
    if phase not in NATIVE_PHASES:
        problems.append(f"unknown native phase {phase!r}")
    if not record.get("ok"):
        problems.append("native pipeline failed")
    stages = record.get("stages", [])
    if not stages or any(s["exit"] != 0 for s in stages):
        problems.append("native stage failed or missing")
    stage_names = [s["name"] for s in stages]
    expected_full = ["cargo_test", "cargo_build_wasm", "wasm_bindgen", "tsc", "vite_build", "node_test"]
    if phase == "native_clean":
        if stage_names != ["npm_ci"] + expected_full:
            problems.append(f"unexpected clean native stages: {stage_names}")
    elif phase in {"native_internal_change", "native_public_api_change"}:
        if stage_names != expected_full:
            problems.append(f"unexpected stages for {phase}: {stage_names}")
    elif phase == "native_consumer_only_edit":
        if stage_names != expected_full:
            problems.append(f"unexpected naive full-pipeline stages: {stage_names}")
        manual = record.get("manual_web_only")
        if not manual or not manual.get("ok") or [s["name"] for s in manual.get("stages", [])] != ["tsc", "vite_build", "node_test"]:
            problems.append("missing or failing manual web-only comparison")
    if problems:
        raise AssertionError(f"native {phase}: {'; '.join(problems)}")


def check_record(record: dict) -> None:
    kind = record.get("kind")
    if kind == "anneal":
        check_anneal_phase(record)
    elif kind == "native":
        check_native_phase(record)
    else:
        raise AssertionError(f"unknown record kind: {kind!r}")


def replay(path: Path) -> None:
    records = [json.loads(line) for line in path.read_text().splitlines() if line.strip()]
    anneal_seen: list[str] = []
    native_seen: list[str] = []
    for rec in records:
        check_record(rec)
        if rec["kind"] == "anneal":
            anneal_seen.append(rec["phase"])
        elif rec["kind"] == "native":
            native_seen.append(rec["phase"])
    if anneal_seen != ANNEAL_PHASES:
        raise AssertionError(f"anneal phases mismatch: got {anneal_seen}, expected {ANNEAL_PHASES}")
    if native_seen and native_seen != NATIVE_PHASES:
        raise AssertionError(f"native phases mismatch: got {native_seen}, expected {NATIVE_PHASES}")
    print(f"replayed {len(records)} sanitized records ({len(anneal_seen)} anneal, {len(native_seen)} native)")


def scratch_bytes(path: Path) -> int:
    total = 0
    for p in path.rglob("*"):
        if p.is_file() and not p.is_symlink():
            total += p.stat().st_size
    return total


def build_wasm_manifest(base_manifest: str) -> Path:
    out = subprocess.check_output(
        [
            "nix",
            "build",
            "--no-link",
            "--print-out-paths",
            "--impure",
            "--file",
            str(EXAMPLE_DIR / "wasm-toolchains.nix"),
            "--argstr",
            "baseManifest",
            base_manifest,
        ],
        text=True,
    ).strip()
    return Path(out)


def copy_example(dest: Path) -> None:
    shutil.copytree(
        EXAMPLE_DIR,
        dest,
        ignore=shutil.ignore_patterns(".anneal", ".git", "node_modules", "target", "dist", "generated"),
    )


def run_cmd(argv: list[str], cwd: Path, env: dict[str, str], timeout: int = 900) -> tuple[subprocess.CompletedProcess, int]:
    t0 = time.monotonic()
    proc = subprocess.run(argv, cwd=cwd, env=env, capture_output=True, text=True, timeout=timeout)
    return proc, round((time.monotonic() - t0) * 1000)


def run_anneal_suite(binary: Path, env: dict[str, str], scratch: Path, out) -> list[dict]:
    work = scratch / "anneal-workspace"
    copy_example(work)
    subprocess.run(["git", "init", "-q"], cwd=work, env=env, check=True)
    subprocess.run(["git", "add", "-A"], cwd=work, env=env, check=True)
    subprocess.run(
        ["git", "-c", "user.name=Contracts", "-c", "user.email=contracts@example.invalid", "commit", "-qm", "init"],
        cwd=work,
        env=env,
        check=True,
    )

    gen_dir = work / "web" / "src" / "generated"
    dts_path = gen_dir / "invoice_wasm.d.ts"
    js_path = gen_dir / "invoice_wasm.js"
    wasm_path = gen_dir / "invoice_wasm_bg.wasm"

    clean_artifacts: dict[str, str | None] = {}
    records: list[dict] = []

    def artifact_hashes() -> dict[str, str | None]:
        return {
            "dts_sha": sha256_file(dts_path),
            "js_sha": sha256_file(js_path),
            "wasm_sha": sha256_file(wasm_path),
        }

    for phase in ANNEAL_PHASES:
        if phase == "internal_change":
            p = work / EDITS["internal_change"][0]
            p.write_text(apply_edit(p.read_text(), EDITS["internal_change"]))
        elif phase == "public_api_change":
            p = work / EDITS["public_api_change"][0]
            p.write_text(apply_edit(p.read_text(), EDITS["public_api_change"]))
        elif phase == "breaking_and_stale":
            p = work / EDITS["breaking_and_stale"][0]
            txt = apply_edit(p.read_text(), EDITS["breaking_and_stale"])
            txt = apply_edit(txt, EDITS["breaking_unit_test_update"])
            p.write_text(txt)
        elif phase == "recovery":
            p = work / "rust/src/lib.rs"
            p.write_text(p.read_text() + "\n")
        elif phase == "consumer_only_edit":
            p = work / EDITS["consumer_only_edit"][0]
            p.write_text(apply_edit(p.read_text(), EDITS["consumer_only_edit"]))

        args = [str(binary), "verify", "--json", "--explain"] + (["--full"] if phase == "clean" else [])
        proc, wall_ms = run_cmd(args, work, env)
        try:
            verify_json = json.loads(proc.stdout)
        except json.JSONDecodeError as exc:
            raise RuntimeError(f"anneal {phase}: invalid JSON output ({exc}); stderr tail: {proc.stderr[-600:]}")

        check_before, _ = run_cmd([str(binary), "setup", "--check"], work, env)
        stale_reported = "STALE" in (check_before.stdout + check_before.stderr)

        record: dict = {
            "kind": "anneal",
            "phase": phase,
            "verify_exit": proc.returncode,
            "wall_ms": wall_ms,
            "verify": summarize_verify(verify_json),
            "check_before": check_before.returncode,
            "stale_reported": stale_reported,
        }

        if phase in {"clean", "internal_change", "public_api_change", "recovery"}:
            setup_proc, setup_ms = run_cmd([str(binary), "setup"], work, env)
            check_after, _ = run_cmd([str(binary), "setup", "--check"], work, env)
            record["setup_exit"] = setup_proc.returncode
            record["setup_ms"] = setup_ms
            record["check_after"] = check_after.returncode

        if phase == "clean":
            clean_artifacts = artifact_hashes()

        record["artifacts"] = artifact_hashes()
        record["clean_artifacts"] = dict(clean_artifacts)
        record["public_api_marker_present"] = dts_path.is_file() and PUBLIC_API_MARKER in dts_path.read_text()
        if phase == "breaking_and_stale":
            record["stale_on_disk_preserved"] = (
                dts_path.is_file() and BREAKING_STALE_SYMBOL in dts_path.read_text()
            )

        if phase in {"internal_change", "public_api_change", "breaking_and_stale", "recovery", "consumer_only_edit"}:
            subprocess.run(["git", "checkout", "--", "."], cwd=work, env=env, check=True)

        check_anneal_phase(record)
        assert_sanitized(record)
        print(json.dumps(record), file=out, flush=True)
        print(
            f"[anneal] {phase:20} exit={proc.returncode} {wall_ms:6}ms {verify_json['summary']}",
            file=sys.stderr,
            flush=True,
        )
        records.append(record)
    return records


def run_native_suite(manifest_path: Path, base_env: dict[str, str], scratch: Path, out) -> list[dict]:
    """Run the same Rust -> Wasm -> wasm-bindgen -> tsc -> Vite -> Node steps without Anneal."""
    manifest = json.loads(manifest_path.read_text())
    tool_bins = []
    for tc_name in ("rust", "wasm-tools", "node", "posix-runtime"):
        tc = manifest["toolchains"][tc_name]
        for tool_path in tc["tools"].values():
            parent = str(Path(tool_path).parent)
            if parent not in tool_bins:
                tool_bins.append(parent)
    env = dict(base_env)
    env["PATH"] = ":".join(tool_bins) + ":" + env.get("PATH", "")
    for k, v in manifest["toolchains"]["rust"].get("env", {}).items():
        env[k] = v

    work = scratch / "native-workspace"
    copy_example(work)
    subprocess.run(["git", "init", "-q"], cwd=work, env=env, check=True)
    subprocess.run(["git", "add", "-A"], cwd=work, env=env, check=True)
    subprocess.run(
        ["git", "-c", "user.name=Native", "-c", "user.email=native@example.invalid", "commit", "-qm", "init"],
        cwd=work,
        env=env,
        check=True,
    )

    # Seed vendor + npm cache offline from the already-populated Anneal local store
    # or let native `cargo` + `npm ci` use the pinned lockfiles in scratch.
    anneal_store = scratch / "anneal-workspace" / ".anneal" / "store"
    rust_dir = work / "rust"
    web_dir = work / "web"
    cargo_home = scratch / "native-cargo-home"
    cargo_home.mkdir(parents=True, exist_ok=True)
    env["CARGO_HOME"] = str(cargo_home)
    env["CARGO_TARGET_DIR"] = str(scratch / "native-cargo-target")

    # Build offline Cargo vendor from Cargo.lock by extracting the pinned crates
    # already fetched into Anneal's CAS (zero extra network downloads!).
    vendor_dir = scratch / "native-vendor"
    vendor_dir.mkdir(parents=True, exist_ok=True)
    objects_dir = anneal_store / "objects"
    lock_text = (rust_dir / "Cargo.lock").read_text()
    pkg_re = re.compile(
        r'\[\[package\]\]\nname = "([^"]+)"\nversion = "([^"]+)"\nsource = "registry\+[^"]+"\nchecksum = "([0-9a-f]{64})"'
    )
    matched = pkg_re.findall(lock_text)
    if len(matched) != 12:
        raise RuntimeError(f"expected 12 registry crates in Cargo.lock, found {len(matched)}")
    for name, ver, sha in matched:
        candidates = [
            objects_dir / sha[:2] / sha[2:],
            objects_dir / sha[:2] / sha,
            objects_dir / sha,
        ]
        blob = next((c for c in candidates if c.is_file()), None)
        if blob is None:
            raise RuntimeError(f"missing cached crate blob for {name}-{ver} ({sha[:12]})")
        subprocess.run(["tar", "xzf", str(blob), "-C", str(vendor_dir)], env=env, check=True)
        (vendor_dir / f"{name}-{ver}" / ".cargo-checksum.json").write_text(
            json.dumps({"files": {}, "package": sha})
        )
    (cargo_home / "config.toml").write_text(
        '[source.crates-io]\nreplace-with = "vendored-sources"\n\n'
        f'[source.vendored-sources]\ndirectory = "{vendor_dir}"\n'
    )

    def run_stage(name: str, argv: list[str], cwd: Path) -> dict:
        proc, ms = run_cmd(argv, cwd, env)
        if proc.returncode != 0:
            raise RuntimeError(f"native stage {name} failed (exit {proc.returncode}): {proc.stderr[-600:]}")
        return {"name": name, "exit": proc.returncode, "wall_ms": ms}

    def run_full_pipeline() -> list[dict]:
        stages = []
        stages.append(run_stage("cargo_test", ["cargo", "test", "--offline", "--frozen"], rust_dir))
        stages.append(
            run_stage(
                "cargo_build_wasm",
                ["cargo", "build", "--offline", "--frozen", "--release", "--target", "wasm32-unknown-unknown"],
                rust_dir,
            )
        )
        wasm_bin = Path(env["CARGO_TARGET_DIR"]) / "wasm32-unknown-unknown" / "release" / "invoice_wasm.wasm"
        out_gen = web_dir / "src" / "generated"
        out_gen.mkdir(parents=True, exist_ok=True)
        stages.append(
            run_stage(
                "wasm_bindgen",
                ["wasm-bindgen", "--target", "web", "--out-dir", str(out_gen), "--out-name", "invoice_wasm", str(wasm_bin)],
                work,
            )
        )
        stages.append(run_stage("tsc", ["npm", "run", "typecheck"], web_dir))
        stages.append(run_stage("vite_build", ["npm", "run", "build"], web_dir))
        stages.append(run_stage("node_test", ["node", "--test", "test/app.test.mjs"], web_dir))
        return stages

    records: list[dict] = []
    for phase in NATIVE_PHASES:
        stages: list[dict] = []
        if phase == "native_clean":
            stages.append(
                run_stage(
                    "npm_ci",
                    ["npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund"],
                    web_dir,
                )
            )
        elif phase == "native_internal_change":
            p = work / EDITS["internal_change"][0]
            p.write_text(apply_edit(p.read_text(), EDITS["internal_change"]))
        elif phase == "native_public_api_change":
            p = work / EDITS["public_api_change"][0]
            p.write_text(apply_edit(p.read_text(), EDITS["public_api_change"]))
        elif phase == "native_consumer_only_edit":
            p = work / EDITS["consumer_only_edit"][0]
            p.write_text(apply_edit(p.read_text(), EDITS["consumer_only_edit"]))

        stages.extend(run_full_pipeline())
        total_ms = sum(s["wall_ms"] for s in stages)
        record: dict = {
            "kind": "native",
            "phase": phase,
            "ok": True,
            "wall_ms": total_ms,
            "stages": stages,
        }

        if phase == "native_consumer_only_edit":
            manual_stages = [
                run_stage("tsc", ["npm", "run", "typecheck"], web_dir),
                run_stage("vite_build", ["npm", "run", "build"], web_dir),
                run_stage("node_test", ["node", "--test", "test/app.test.mjs"], web_dir),
            ]
            record["manual_web_only"] = {
                "ok": True,
                "wall_ms": sum(s["wall_ms"] for s in manual_stages),
                "stages": manual_stages,
            }

        if phase != "native_clean":
            subprocess.run(["git", "checkout", "--", "."], cwd=work, env=env, check=True)

        check_native_phase(record)
        assert_sanitized(record)
        print(json.dumps(record), file=out, flush=True)
        print(f"[native] {phase:26} ok=True {total_ms:6}ms stages={len(stages)}", file=sys.stderr, flush=True)
        records.append(record)

    return records


def main() -> int:
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("--live", action="store_true", help="opt in to executing live Anneal and native builds")
    parser.add_argument("--replay", type=Path, help="verify recorded JSONL evidence offline without running Anneal")
    parser.add_argument("--anneal", type=Path, default=ROOT / "target/debug/anneal", help="path to Anneal CLI binary")
    parser.add_argument("--wasm-manifest", type=Path, help="pre-built Anneal wasm-tools Nix manifest JSON")
    parser.add_argument("--out", type=Path, help="write sanitized JSONL evidence here instead of stdout")
    parser.add_argument("--skip-native", action="store_true", help="skip native tool baseline comparison")
    parser.add_argument("--keep-scratch", action="store_true", help="keep disposable scratch dir after completion")
    args = parser.parse_args()

    if args.replay:
        replay(args.replay)
        return 0

    if not args.live:
        parser.print_help()
        print("\nPass --live to run live verification, or --replay FILE to check recorded evidence.", file=sys.stderr)
        return 0

    binary = args.anneal.resolve()
    if not binary.is_file():
        raise SystemExit(f"Anneal binary not found: {binary}")

    if args.wasm_manifest:
        wasm_manifest = args.wasm_manifest.resolve()
    else:
        base_manifest = os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST")
        if not base_manifest:
            raise SystemExit("ANNEAL_TOOLCHAIN_MANIFEST must be set (run inside `nix develop`) or pass --wasm-manifest")
        wasm_manifest = build_wasm_manifest(base_manifest)

    env = dict(os.environ)
    env["ANNEAL_TOOLCHAIN_MANIFEST"] = str(wasm_manifest)
    env["ANNEAL_STORE_DIR"] = "local"

    SCRATCH_BASE.mkdir(parents=True, exist_ok=True)
    scratch = Path(tempfile.mkdtemp(prefix="run-", dir=SCRATCH_BASE))
    out_stream = args.out.open("w") if args.out else sys.stdout
    try:
        run_anneal_suite(binary, env, scratch, out_stream)
        if not args.skip_native:
            run_native_suite(wasm_manifest, env, scratch, out_stream)
        used = scratch_bytes(scratch)
        print(f"scratch peak footprint: {used / (1 << 20):.1f} MiB (limit {SCRATCH_LIMIT_BYTES / (1 << 20):.0f} MiB)", file=sys.stderr)
        if used > SCRATCH_LIMIT_BYTES:
            raise AssertionError(f"scratch exceeded 1.4 GiB limit: {used} bytes")
    finally:
        if args.out:
            out_stream.close()
        if not args.keep_scratch:
            shutil.rmtree(scratch, ignore_errors=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
