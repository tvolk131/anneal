#!/usr/bin/env python3
"""Reproducible 5-phase verification and native-parity runner for examples/contracts-tauri.

Copies examples/contracts-tauri into a disposable Git checkout under
target/contracts/tauri with a cold ANNEAL_STORE_DIR and isolated HOME /
CARGO_HOME / pnpm store (no host writes, no Docker, no global installs) and
executes five contract lifecycle phases with the real Anneal CLI:

  clean       verify --full, setup --check (missing -> setup -> fresh),
              owners check, read-only materialization check, native parity
              (cargo test, tsc --noEmit, node --test)
  cutoff      internal Rust body edit in src-tauri/src/commands.rs that leaves
              ts-rs output byte-identical: backend & export-ts re-run,
              //web:web typecheck & test are cache hits, materialized TS stays
              fresh with the exact clean SHA-256
  compatible  additive optional field (trace_id?: string) on ApiResponse:
              codegen + typecheck + consumer tests re-run and pass, setup
              detects STALE drift and regenerates, native parity passes
  breaking    incompatible RequestBody edit (id: i32 -> request_id: String):
              Rust backend and ts-rs codegen succeed, only //web:web fails
              (real tsc error + semantic test failure), setup --check reports
              STALE, and native tsc/node fail with matching diagnostics
  repair      migrate web/src/client.ts & client.test.ts to request_id while
              keeping the breaking Rust change: Rust & ts-rs hit local cache,
              //web:web typecheck & test re-run and pass, setup regenerates
              materialized bindings, and native parity passes

Usage (inside `nix develop`):
  python3 scripts/contracts-tauri/run.py --out docs/benchmarks/contracts-tauri.jsonl
  python3 scripts/contracts-tauri/run.py --replay docs/benchmarks/contracts-tauri.jsonl
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
EXAMPLE_DIR = ROOT / "examples/contracts-tauri"
SCRATCH_ROOT = ROOT / "target/contracts/tauri"
SCRATCH_LIMIT_BYTES = int(1.4 * (1 << 30))  # 1.4 GiB hard ceiling

UPSTREAM_COMMIT = "e8a798648533627cda58889c09ec970a47e56dc8"
UPSTREAM_SHA256 = "f07a3f74c18507f25ea565b5566bd9a47582b6459da767e6dabbf20dc5ce8b6e"

PHASES = ["clean", "cutoff", "compatible", "breaking", "repair"]
CACHE_HITS = {"local", "remote"}

RUST_UNIT_CASES = 6
WEB_TEST_CASES = 5

MATERIALIZED_UPSTREAM = "src-tauri/upstream/cmd.rs"
MATERIALIZED_TS = "web/src/generated/tauri-contract.ts"

# Each edit is (relative_path, before, after). `before` must occur exactly once.
PHASE_EDITS: dict[str, list[tuple[str, str, str]]] = {
    "cutoff": [
        (
            "src-tauri/src/commands.rs",
            '        Some(text) => format!("[audit] {event}: {text}"),\n',
            '        Some(text) => format!("[audit-v2] {event}: {text}"),\n',
        ),
    ],
    "compatible": [
        (
            "src-tauri/src/contract.rs",
            "pub struct ApiResponse {\n    pub message: String,\n}\n",
            (
                "pub struct ApiResponse {\n"
                "    pub message: String,\n"
                '    #[serde(default, skip_serializing_if = "Option::is_none")]\n'
                "    #[ts(optional)]\n"
                "    pub trace_id: Option<String>,\n"
                "}\n"
            ),
        ),
        (
            "src-tauri/src/contract.rs",
            'impl ApiResponse {\n    /// Representative valid response value for runtime contract schema emission.\n    pub fn contract_sample() -> Self {\n        Self {\n            message: "message response".to_owned(),\n        }\n    }\n}\n',
            'impl ApiResponse {\n    /// Representative valid response value for runtime contract schema emission.\n    pub fn contract_sample() -> Self {\n        Self {\n            message: "message response".to_owned(),\n            trace_id: None,\n        }\n    }\n}\n',
        ),
        (
            "src-tauri/src/commands.rs",
            '    ApiResponse {\n        message: "message response".to_owned(),\n    }\n',
            '    ApiResponse {\n        message: "message response".to_owned(),\n        trace_id: None,\n    }\n',
        ),
    ],
    "breaking": [
        (
            "src-tauri/src/contract.rs",
            "pub struct RequestBody {\n    pub id: i32,\n    pub name: String,\n}\n",
            "pub struct RequestBody {\n    pub request_id: String,\n    pub name: String,\n}\n",
        ),
        (
            "src-tauri/src/contract.rs",
            '        Self {\n            id: 1,\n            name: "sample".to_owned(),\n        }\n',
            '        Self {\n            request_id: "req-1".to_owned(),\n            name: "sample".to_owned(),\n        }\n',
        ),
        (
            "src-tauri/src/commands.rs",
            '    let _summary = format!("{endpoint} #{} ({})", body.id, body.name);\n',
            '    let _summary = format!("{endpoint} #{} ({})", body.request_id, body.name);\n',
        ),
    ],
    "repair": [
        (
            "web/src/client.ts",
            (
                "    async submitItem(id: number, name: string): Promise<RequestReceipt> {\n"
                "      const body: RequestBody = { id, name };\n"
                "      const response: ApiResponse = await commands.performRequest({\n"
                "        endpoint: options.defaultEndpoint,\n"
                "        body,\n"
                "      });\n"
                "      return {\n"
                "        endpoint: options.defaultEndpoint,\n"
                "        requestKey: `${body.id}:${body.name}`,\n"
                "        message: response.message,\n"
                "      };\n"
                "    },\n"
            ),
            (
                "    async submitItem(requestId: string, name: string): Promise<RequestReceipt> {\n"
                "      const body: RequestBody = { request_id: requestId, name };\n"
                "      const response: ApiResponse = await commands.performRequest({\n"
                "        endpoint: options.defaultEndpoint,\n"
                "        body,\n"
                "      });\n"
                "      return {\n"
                "        endpoint: options.defaultEndpoint,\n"
                "        requestKey: `${body.request_id}:${body.name}`,\n"
                "        message: response.message,\n"
                "      };\n"
                "    },\n"
            ),
        ),
        (
            "web/src/client.test.ts",
            (
                '  const receipt = await api.submitItem(5, "test");\n'
                "  assert.deepEqual(receipt, {\n"
                '    endpoint: "dummy endpoint arg",\n'
                '    requestKey: "5:test",\n'
                '    message: "message response",\n'
                "  });\n"
            ),
            (
                '  const receipt = await api.submitItem("req-5", "test");\n'
                "  assert.deepEqual(receipt, {\n"
                '    endpoint: "dummy endpoint arg",\n'
                '    requestKey: "req-5:test",\n'
                '    message: "message response",\n'
                "  });\n"
            ),
        ),
    ],
}

TS_ERROR_RE = re.compile(r"\bTS\d{4}\b")


def apply_edit(text: str, before: str, after: str) -> str:
    count = text.count(before)
    if count != 1:
        raise ValueError(f"expected exactly 1 occurrence of edit site, found {count}: {before!r}")
    return text.replace(before, after, 1)


def apply_phase_edits(workdir: Path, phase: str) -> list[dict[str, str]]:
    applied = []
    for rel_path, before, after in PHASE_EDITS.get(phase, []):
        path = workdir / rel_path
        updated = apply_edit(path.read_text(encoding="utf-8"), before, after)
        path.write_text(updated, encoding="utf-8")
        applied.append({"path": rel_path})
    return applied


def sha256_file(path: Path) -> str | None:
    if not path.exists():
        return None
    return hashlib.sha256(path.read_bytes()).hexdigest()


def is_read_only(path: Path) -> bool:
    if not path.exists():
        return False
    mode = stat.S_IMODE(path.stat().st_mode)
    return (mode & 0o222) == 0


def label_of(action: str) -> str | None:
    return next((word for word in action.split() if word.startswith("//")), None)


def summarize_verify(result: dict) -> dict:
    actions = []
    for act in result.get("actions", []):
        name = act["action"]
        # Omit repetitive per-crate/per-tarball fetch/unpack noise from compact
        # action table only? No: keep all actions sanitized so totals match summary!
        actions.append(
            {
                "action": name,
                "cache": act.get("cache"),
                "code": act.get("code"),
                "cases": act.get("cases"),
            }
        )
    return {
        "ok": result["ok"],
        "mode": result["mode"],
        "complete": result["complete"],
        "summary": result["summary"],
        "actions": actions,
    }


def extract_ts_codes(text: str) -> list[str]:
    return sorted(set(TS_ERROR_RE.findall(text)))


def find_action(actions: list[dict], exact: str) -> dict | None:
    return next((a for a in actions if a["action"] == exact), None)


def check_phase(record: dict) -> None:
    """Validate all invariants for one phase record (used live and in offline --replay)."""
    phase = record["phase"]
    v = record["verify"]
    acts = v["actions"]
    problems: list[str] = []

    rust_build = find_action(acts, "cargo_workspace build //src-tauri:backend")
    rust_unit = find_action(
        acts, "cargo_workspace test-run //src-tauri:backend contracts-tauri-backend unit"
    )
    codegen = find_action(acts, "genrule //src-tauri:ts_bindings")
    web_tc = find_action(acts, "pnpm_workspace build //web:web typecheck")
    web_test = find_action(acts, "pnpm_workspace test //web:web test")

    expected_mode = "full" if phase == "clean" else "affected"
    if v["mode"] != expected_mode:
        problems.append(f"expected mode {expected_mode}, got {v['mode']}")

    for name, act in [
        ("rust_build", rust_build),
        ("codegen", codegen),
        ("web_typecheck", web_tc),
        ("web_test", web_test),
    ]:
        if act is None:
            problems.append(f"missing {name} action")

    if problems:
        raise AssertionError(f"{phase}: {'; '.join(problems)}")

    assert rust_build is not None
    assert codegen is not None
    assert web_tc is not None
    assert web_test is not None

    if phase != "breaking":
        if not v["ok"] or record["verify_exit"] != 0:
            problems.append("verification failed")
        if not v["complete"]:
            problems.append("verification incomplete")
        if any(a["code"] != "ok" for a in acts):
            problems.append("non-ok action in passing phase")
        if rust_unit is not None:
            c = rust_unit.get("cases") or {}
            if (c.get("total"), c.get("failed"), c.get("skipped")) != (RUST_UNIT_CASES, 0, 0):
                problems.append(f"unexpected rust unit cases: {c}")
        wc = web_test.get("cases") or {}
        if (wc.get("total"), wc.get("failed"), wc.get("skipped")) != (WEB_TEST_CASES, 0, 0):
            problems.append(f"unexpected web test cases: {wc}")
    else:
        failed = [a for a in acts if a["code"] != "ok"]
        if v["ok"] or record["verify_exit"] != 1 or not failed:
            problems.append("breaking edit was not rejected")
        if any(label_of(a["action"]) != "//web:web" for a in failed):
            problems.append("failure leaked outside //web:web")
        if rust_build["code"] != "ok" or codegen["code"] != "ok":
            problems.append("backend or ts_bindings failed instead of //web:web")
        if codegen["cache"] in CACHE_HITS:
            problems.append("ts_bindings reused stale cache on breaking edit")
        if web_tc["code"] != "action_failed":
            problems.append(f"expected //web:web typecheck action_failed, got {web_tc['code']}")
        if record.get("anneal_typecheck_exit") != 2:
            problems.append(
                f"expected //web:web typecheck exit=2 (tsc), got {record.get('anneal_typecheck_exit')}"
            )
        if web_test["code"] != "test_failed":
            problems.append(f"expected //web:web test test_failed, got {web_test['code']}")
        if "submitItem invokes perform_request with typed RequestBody" not in (
            record.get("anneal_failed_test_cases") or []
        ):
            problems.append("missing expected failing consumer test case in breaking phase")

    if phase == "clean":
        if rust_unit is None:
            problems.append("missing rust unit test action on clean")
        if record["check_before"] != 1:
            problems.append("expected setup --check=1 before initial setup")
        if record.get("setup_exit") != 0 or record.get("check_after") != 0:
            problems.append("clean setup failed")
        if record.get("upstream_sha") != UPSTREAM_SHA256:
            problems.append("materialized upstream cmd.rs SHA mismatch")
        if not record.get("ts_sha") or not record.get("ts_read_only"):
            problems.append("materialized TS file missing or not read-only")
        if not record.get("owners_ok"):
            problems.append("anneal owners check failed")

    if phase == "cutoff":
        if rust_build["cache"] in CACHE_HITS:
            problems.append("rust backend did not rebuild on internal edit")
        if codegen["cache"] in CACHE_HITS:
            problems.append("ts_bindings did not re-run on internal edit")
        if web_tc["cache"] not in CACHE_HITS:
            problems.append("web typecheck re-ran despite byte-identical TS contract")
        if web_test["cache"] not in CACHE_HITS:
            problems.append("web test re-ran despite byte-identical TS contract")
        if record["check_before"] != 0:
            problems.append("cutoff reported stale materialized TS")
        if record.get("ts_sha") != record.get("clean_ts_sha"):
            problems.append("cutoff altered materialized TS bytes")

    if phase == "compatible":
        if codegen["cache"] in CACHE_HITS:
            problems.append("ts_bindings hit cache on compatible contract edit")
        if web_tc["cache"] in CACHE_HITS or web_test["cache"] in CACHE_HITS:
            problems.append("web actions hit cache on changed TS contract")
        if record["check_before"] != 1 or not record.get("stale_reported"):
            problems.append("compatible drift not reported by setup --check")
        if record.get("setup_exit") != 0 or record.get("check_after") != 0:
            problems.append("compatible setup did not refresh")
        if not record.get("marker_present") or record.get("ts_sha") == record.get("clean_ts_sha"):
            problems.append("compatible regenerated TS missing trace_id?: string")

    if phase == "breaking":
        if record["check_before"] != 1 or not record.get("stale_reported"):
            problems.append("breaking drift not reported by setup --check")

    if phase == "repair":
        if rust_build["cache"] not in CACHE_HITS:
            problems.append("rust backend rebuilt during TS-only repair")
        if codegen["cache"] not in CACHE_HITS:
            problems.append("ts_bindings re-ran during TS-only repair")
        if web_tc["cache"] in CACHE_HITS or web_test["cache"] in CACHE_HITS:
            problems.append("web actions did not re-run on TS repair")
        if record["check_before"] != 1 or not record.get("stale_reported"):
            problems.append("expected STALE before repair setup")
        if record.get("setup_exit") != 0 or record.get("check_after") != 0:
            problems.append("repair setup failed")
        if not record.get("marker_present") or record.get("ts_sha") == record.get("clean_ts_sha"):
            problems.append("repaired TS missing request_id: string")

    native = record.get("native_parity")
    if native is not None:
        if phase in {"clean", "compatible", "repair"}:
            if native.get("tsc_exit") != 0 or native.get("node_test_exit") != 0:
                problems.append(f"native web parity failed in {phase}: {native}")
            if phase in {"clean", "repair"} and native.get("cargo_test_exit") != 0:
                problems.append(f"native cargo test parity failed in {phase}: {native}")
        elif phase == "breaking":
            if native.get("tsc_exit") != 2:
                problems.append(
                    f"expected native tsc exit=2 on breaking contract, got {native.get('tsc_exit')}"
                )
            native_codes = native.get("tsc_error_codes") or []
            if not {"TS2339", "TS2353"}.issubset(set(native_codes)):
                problems.append(
                    f"expected TS2339 & TS2353 from native tsc, got {native_codes}"
                )
            if "TS1005" in native_codes or "TS1434" in native_codes:
                problems.append(f"unexpected syntax error codes in native tsc: {native_codes}")
            if native.get("node_test_exit", 0) == 0:
                problems.append("native node --test unexpectedly passed on breaking contract")
            if not native.get("breaking_export_sha"):
                problems.append("missing native breaking_export_sha")

    if problems:
        raise AssertionError(f"{phase}: {'; '.join(problems)}")


class CommandRunner:
    def __init__(self, workdir: Path, env: dict[str, str]):
        self.workdir = workdir
        self.env = env

    def run(
        self, argv: list[str], cwd: Path | None = None, timeout: int = 600
    ) -> tuple[subprocess.CompletedProcess[str], int]:
        start = time.monotonic()
        proc = subprocess.run(
            argv,
            cwd=cwd or self.workdir,
            env=self.env,
            capture_output=True,
            text=True,
            timeout=timeout,
        )
        return proc, round((time.monotonic() - start) * 1000)


def scratch_bytes(path: Path) -> int:
    total = 0
    for entry in path.rglob("*"):
        if entry.is_file() and not entry.is_symlink():
            total += entry.stat().st_size
    return total


def assert_scratch_budget(scratch: Path) -> int:
    used = scratch_bytes(scratch)
    if used > SCRATCH_LIMIT_BYTES:
        raise RuntimeError(
            f"scratch budget exceeded: {used} bytes > {SCRATCH_LIMIT_BYTES} bytes"
        )
    return used


def run_native_web_check(
    runner: CommandRunner, web_dir: Path, pnpm_store: Path, install_first: bool
) -> dict:
    if install_first:
        last_out = ""
        for attempt in range(3):
            proc, _ = runner.run(
                [
                    "pnpm",
                    "install",
                    "--frozen-lockfile",
                    "--ignore-scripts",
                    "--store-dir",
                    str(pnpm_store),
                ],
                cwd=web_dir,
            )
            if proc.returncode == 0:
                break
            last_out = (proc.stdout + "\n" + proc.stderr)[-800:]
            if attempt == 2:
                raise RuntimeError(f"native pnpm install failed: {last_out}")
            time.sleep(1)

    tsc_proc, tsc_ms = runner.run(["pnpm", "run", "typecheck"], cwd=web_dir)
    test_proc, test_ms = runner.run(["pnpm", "test"], cwd=web_dir)
    return {
        "tsc_exit": tsc_proc.returncode,
        "tsc_ms": tsc_ms,
        "tsc_error_codes": extract_ts_codes(tsc_proc.stdout + "\n" + tsc_proc.stderr),
        "node_test_exit": test_proc.returncode,
        "node_test_ms": test_ms,
    }


def run_native_cargo_test(runner: CommandRunner, rust_dir: Path) -> dict:
    proc, ms = runner.run(["cargo", "test", "--locked"], cwd=rust_dir)
    return {
        "cargo_test_exit": proc.returncode,
        "cargo_test_ms": ms,
    }


def run_live(
    anneal_bin: Path, out_stream, keep_scratch: bool = False, skip_native: bool = False
) -> None:
    anneal_bin = anneal_bin.resolve()
    if not anneal_bin.exists():
        raise FileNotFoundError(f"Anneal binary not found: {anneal_bin}")

    SCRATCH_ROOT.mkdir(parents=True, exist_ok=True)
    scratch = Path(tempfile.mkdtemp(prefix="run-", dir=SCRATCH_ROOT))
    try:
        work = scratch / "work"
        store = scratch / "store"
        fake_home = scratch / "home"
        cargo_home = scratch / "cargo-home"
        cargo_target = scratch / "cargo-target"
        pnpm_store = scratch / "pnpm-store"
        for d in [store, fake_home, cargo_home, cargo_target, pnpm_store]:
            d.mkdir(parents=True, exist_ok=True)

        shutil.copytree(
            EXAMPLE_DIR,
            work,
            ignore=shutil.ignore_patterns(
                ".anneal", ".git", "node_modules", "target", "dist", "generated", "upstream"
            ),
        )
        # Re-copy upstream/BUILD.anneal (only src-tauri/upstream/ is ignored, not top-level upstream/)
        shutil.copytree(EXAMPLE_DIR / "upstream", work / "upstream")
        (work / MATERIALIZED_TS).unlink(missing_ok=True)
        (work / MATERIALIZED_UPSTREAM).unlink(missing_ok=True)

        env = os.environ.copy()
        env.update(
            {
                "ANNEAL_STORE_DIR": str(store),
                "HOME": str(fake_home),
                "CARGO_HOME": str(cargo_home),
                "CARGO_TARGET_DIR": str(cargo_target),
                "XDG_CACHE_HOME": str(scratch / "xdg-cache"),
                "XDG_CONFIG_HOME": str(scratch / "xdg-config"),
                "XDG_DATA_HOME": str(scratch / "xdg-data"),
            }
        )
        wrapper = anneal_bin.parent / "anneal-rustc-wrapper"
        if wrapper.exists():
            env["ANNEAL_RUSTC_WRAPPER"] = str(wrapper)

        runner = CommandRunner(work, env)
        for git_cmd in [
            ["git", "init", "-q"],
            ["git", "add", "-A"],
            [
                "git",
                "-c",
                "user.name=ContractsTauri",
                "-c",
                "user.email=contracts-tauri@example.invalid",
                "commit",
                "-qm",
                "Initial contracts-tauri workspace",
            ],
        ]:
            proc, _ = runner.run(git_cmd)
            if proc.returncode != 0:
                raise RuntimeError(f"git command failed {git_cmd}: {proc.stderr}")

        ts_path = work / MATERIALIZED_TS
        upstream_path = work / MATERIALIZED_UPSTREAM
        clean_ts_sha: str | None = None
        native_installed = False

        for phase in PHASES:
            edits_applied = apply_phase_edits(work, phase)

            verify_cmd = [str(anneal_bin), "verify", "--json", "--explain"]
            if phase == "clean":
                verify_cmd.append("--full")
            proc, wall_ms = runner.run(verify_cmd)
            try:
                result = json.loads(proc.stdout)
            except json.JSONDecodeError as exc:
                raise RuntimeError(
                    f"{phase}: verify did not return JSON (exit={proc.returncode}): {proc.stderr[-800:]}"
                ) from exc

            check_before_proc, _ = runner.run([str(anneal_bin), "setup", "--check"])
            stale_reported = "STALE" in (check_before_proc.stdout + check_before_proc.stderr)

            record: dict = {
                "example": "contracts-tauri",
                "phase": phase,
                "upstream_tag": "tauri-v2.13.1",
                "upstream_commit": UPSTREAM_COMMIT,
                "upstream_sha256": UPSTREAM_SHA256,
                "edited_files": [e["path"] for e in edits_applied],
                "verify_exit": proc.returncode,
                "wall_ms": wall_ms,
                "verify": summarize_verify(result),
                "check_before": check_before_proc.returncode,
                "stale_reported": stale_reported,
            }

            if phase == "breaking":
                raw_actions = {a["action"]: a for a in result.get("actions", [])}
                raw_tc = raw_actions.get("pnpm_workspace build //web:web typecheck", {})
                raw_test = raw_actions.get("pnpm_workspace test //web:web test", {})
                record["anneal_typecheck_exit"] = raw_tc.get("exit")
                record["anneal_tsc_diagnostics"] = [
                    d.get("code") for d in raw_tc.get("diagnostics", []) if d.get("code")
                ]
                record["anneal_tsc_files"] = sorted({
                    d["location"]["workspace_file"] for d in raw_tc.get("diagnostics", [])
                    if (d.get("location") or {}).get("workspace_file")
                })
                record["anneal_failed_test_cases"] = [
                    fc.get("name") for fc in raw_test.get("failed_cases", []) if fc.get("name")
                ]
                record["anneal_test_diagnostic_codes"] = [
                    d.get("code") for d in raw_test.get("diagnostics", []) if d.get("code")
                ]

            if phase in {"clean", "compatible", "repair"}:
                setup_proc, setup_ms = runner.run([str(anneal_bin), "setup"])
                check_after_proc, _ = runner.run([str(anneal_bin), "setup", "--check"])
                record.update(
                    setup_exit=setup_proc.returncode,
                    setup_ms=setup_ms,
                    check_after=check_after_proc.returncode,
                )

            if phase == "clean":
                clean_ts_sha = sha256_file(ts_path)
                owners_proc, _ = runner.run(
                    [str(anneal_bin), "owners", MATERIALIZED_TS]
                )
                record["owners_ok"] = (
                    owners_proc.returncode == 0
                    and "//src-tauri:ts_bindings" in owners_proc.stdout
                )
                record["upstream_sha"] = sha256_file(upstream_path)

            ts_text = ts_path.read_text(encoding="utf-8") if ts_path.exists() else ""
            marker = {
                "compatible": "trace_id?: string",
                "repair": "request_id: string",
            }.get(phase)
            record.update(
                materialized_ts=MATERIALIZED_TS,
                ts_sha=sha256_file(ts_path),
                clean_ts_sha=clean_ts_sha,
                ts_read_only=is_read_only(ts_path),
                marker=marker,
                marker_present=(marker in ts_text) if marker else None,
            )

            if not skip_native:
                if phase == "clean":
                    native = run_native_web_check(
                        runner, work / "web", pnpm_store, install_first=True
                    )
                    native_installed = True
                    native.update(run_native_cargo_test(runner, work / "src-tauri"))
                    record["native_parity"] = native
                elif phase == "compatible":
                    record["native_parity"] = run_native_web_check(
                        runner, work / "web", pnpm_store, install_first=not native_installed
                    )
                elif phase == "breaking":
                    # Test native parity on the breaking TS contract in an isolated side copy
                    # so work's materialized TS stays untouched (STALE) until repair runs setup.
                    side_web = scratch / "native-breaking-web"
                    shutil.rmtree(side_web, ignore_errors=True)
                    shutil.copytree(work / "web", side_web, symlinks=True)
                    export_proc, _ = runner.run(
                        ["cargo", "run", "--locked", "--quiet", "--bin", "export-ts"],
                        cwd=work / "src-tauri",
                    )
                    if export_proc.returncode != 0 or not export_proc.stdout.startswith(
                        "// Generated by"
                    ):
                        raise RuntimeError(
                            f"failed to run native export-ts for breaking parity: {export_proc.stderr[-400:]}"
                        )
                    side_ts = side_web / "src/generated/tauri-contract.ts"
                    side_ts.parent.mkdir(parents=True, exist_ok=True)
                    if side_ts.exists():
                        side_ts.chmod(0o644)
                    side_ts.write_text(export_proc.stdout, encoding="utf-8")
                    record["native_parity"] = run_native_web_check(
                        runner, side_web, pnpm_store, install_first=False
                    )
                    record["native_parity"]["breaking_export_sha"] = sha256_file(side_ts)
                    shutil.rmtree(side_web, ignore_errors=True)
                elif phase == "repair":
                    native = run_native_web_check(
                        runner, work / "web", pnpm_store, install_first=not native_installed
                    )
                    native.update(run_native_cargo_test(runner, work / "src-tauri"))
                    record["native_parity"] = native

            record["scratch_mb"] = round(assert_scratch_budget(scratch) / (1024 * 1024), 2)

            check_phase(record)
            print(json.dumps(record, sort_keys=True), file=out_stream, flush=True)
            print(
                f"contracts-tauri {phase:10} exit={proc.returncode} {wall_ms:6}ms "
                f"exec={result['summary']['executed']} hit={result['summary']['local_hits']} "
                f"scratch={record['scratch_mb']}MB",
                file=sys.stderr,
                flush=True,
            )

            # Revert disposable checkout between independent phases; keep breaking edits for repair.
            if phase in {"cutoff", "compatible"}:
                proc, _ = runner.run(["git", "checkout", "--", "."])
                if proc.returncode != 0:
                    raise RuntimeError(f"git checkout failed after {phase}: {proc.stderr}")
    finally:
        if not keep_scratch:
            shutil.rmtree(scratch, ignore_errors=True)
            if SCRATCH_ROOT.exists() and not any(SCRATCH_ROOT.iterdir()):
                SCRATCH_ROOT.rmdir()


def replay(path: Path) -> int:
    lines = [line for line in path.read_text(encoding="utf-8").splitlines() if line.strip()]
    records = [json.loads(line) for line in lines]
    seen: list[str] = []
    by_phase: dict[str, dict] = {}
    for record in records:
        check_phase(record)
        seen.append(record["phase"])
        by_phase[record["phase"]] = record
    if seen != PHASES:
        raise AssertionError(f"expected phases {PHASES}, got {seen}")
    breaking_native = (by_phase["breaking"].get("native_parity") or {}).get("breaking_export_sha")
    if breaking_native and by_phase["repair"].get("ts_sha") != breaking_native:
        raise AssertionError(
            "native export-ts SHA in breaking phase does not match Anneal materialized TS SHA in repair"
        )
    return len(records)


def main() -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--anneal", type=Path, default=ROOT / "target/debug/anneal")
    parser.add_argument("--out", type=Path, help="write sanitized JSONL evidence to this path")
    parser.add_argument(
        "--replay", type=Path, help="re-verify recorded JSONL evidence offline without Anneal"
    )
    parser.add_argument("--skip-native-parity", action="store_true")
    parser.add_argument("--keep-scratch", action="store_true")
    args = parser.parse_args()

    if args.replay:
        count = replay(args.replay)
        print(f"replayed {count} records across phases {PHASES}")
        return 0

    if args.out:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        with args.out.open("w", encoding="utf-8") as fh:
            run_live(
                args.anneal,
                fh,
                keep_scratch=args.keep_scratch,
                skip_native=args.skip_native_parity,
            )
    else:
        run_live(
            args.anneal,
            sys.stdout,
            keep_scratch=args.keep_scratch,
            skip_native=args.skip_native_parity,
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
