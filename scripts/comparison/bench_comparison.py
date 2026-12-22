#!/usr/bin/env python3
"""Reproducible comparative benchmark runner.

Compares Native, Anneal, Bazel, Buck2, and Nx across two representative
workflows:
  1. ``api-client`` (cross-language Python -> JSON -> Node codegen -> Node test)
  2. ``rust-fanout`` (12-crate Rust workspace: core -> svc_01..svc_10 -> app)

Measures:
  - Cold fresh builds (including daemon startup)
  - Clean empty-cache builds (warm daemon for Bazel/Buck2)
  - Warm no-op builds
  - Incremental edits & content-based early cutoff
  - Real fault / repair cycles and macOS sandbox / undeclared-input boundaries
  - Adoption footprint (config files, LOC, manifest authority, tool disk size)
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import shutil
import statistics
import subprocess
import sys
import time
import tempfile
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent.parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from fetch_tools import (  # noqa: E402
    DEFAULT_SCRATCH_ROOT,
    DEFAULT_TOOLS_DIR,
    NX_TARBALL_INTEGRITY,
    NX_VERSION,
    PINNED_DARWIN_ARM64,
    dir_size_bytes,
    ensure_binary,
    ensure_nx,
    verify_platform,
    sha256_file,
)
from fixtures import (  # noqa: E402
    TOOLS,
    WORKFLOWS,
    AdoptionMetrics,
    HostToolchain,
    create_api_client_workspace,
    create_rust_fanout_workspace,
    detect_host_toolchain,
)

DEFAULT_ANNEAL_BIN = REPO_ROOT / "target" / "release" / "anneal"


@dataclass
class RunResult:
    returncode: int
    duration_ms: float
    stdout: str
    stderr: str


def run_cmd(cmd: list[str], cwd: Path, env: dict[str, str], timeout: int = 180) -> RunResult:
    t0 = time.perf_counter()
    proc = subprocess.run(
        cmd,
        cwd=cwd,
        env=env,
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    return RunResult(
        returncode=proc.returncode,
        duration_ms=round(elapsed_ms, 2),
        stdout=proc.stdout,
        stderr=proc.stderr,
    )


def summarize_ms(samples: list[float]) -> dict[str, object]:
    ordered = sorted(samples)
    return {
        "rounds": len(samples),
        "median_ms": round(statistics.median(ordered), 2),
        "min_ms": round(ordered[0], 2),
        "max_ms": round(ordered[-1], 2),
        "samples_ms": [round(x, 2) for x in samples],
    }


def _host_metadata(anneal_bin: Path, tools: dict[str, Path], tools_dir: Path) -> dict[str, object]:
    def version_line(cmd: list[str], env: dict[str, str] | None = None) -> str:
        r = subprocess.run(cmd, env=env, capture_output=True, text=True)
        out = (r.stdout or r.stderr).strip().splitlines()
        return out[0] if out else f"exit={r.returncode}"

    loadavg = os.getloadavg()
    hw_model = ""
    try:
        hw_model = subprocess.run(
            ["sysctl", "-n", "machdep.cpu.brand_string"], capture_output=True, text=True
        ).stdout.strip()
    except OSError:
        pass

    tool_info = {}
    if "anneal" in tools:
        tool_info["anneal"] = {
            "path": str(anneal_bin),
            "version": version_line([str(anneal_bin), "--version"]),
            "sha256": sha256_file(anneal_bin),
            "bytes": anneal_bin.stat().st_size,
        }
    if "bazel" in tools:
        tool_info["bazel"] = {
            "path": str(tools["bazel"]),
            "version": PINNED_DARWIN_ARM64["bazel"].version,
            "sha256": sha256_file(tools["bazel"]),
            "bytes": tools["bazel"].stat().st_size,
        }
    if "buck2" in tools:
        tool_info["buck2"] = {
            "path": str(tools["buck2"]),
            "version": PINNED_DARWIN_ARM64["buck2"].version,
            "cli_version": version_line([str(tools["buck2"]), "--version"]),
            "archive_sha256": PINNED_DARWIN_ARM64["buck2"].archive_sha256,
            "binary_sha256": sha256_file(tools["buck2"]),
            "bytes": tools["buck2"].stat().st_size,
        }
    if "nx" in tools:
        tool_info["nx"] = {
            "path": str(tools["nx"]),
            "version": NX_VERSION,
            "tarball_integrity": NX_TARBALL_INTEGRITY,
            "tree_bytes": dir_size_bytes(tools_dir / "nx"),
        }

    return {
        "timestamp_utc": datetime.now(timezone.utc).isoformat(),
        "os": f"{platform.system()} {platform.release()}",
        "arch": platform.machine(),
        "cpu_model": hw_model or platform.processor(),
        "logical_cpus": os.cpu_count(),
        "loadavg_start": [round(x, 2) for x in loadavg],
        "runtimes": {
            "python3": version_line(["python3", "--version"]),
            "node": version_line(["node", "--version"]),
            "rustc": version_line(["rustc", "--version"]),
            "cargo": version_line(["cargo", "--version"]),
        },
        "tools": tool_info,
    }


class ToolRunner:
    """Encapsulates isolated execution, cleanup, and daemon lifecycle for one (workflow, tool)."""

    def __init__(
        self,
        workflow: str,
        tool: str,
        ws: Path,
        state_dir: Path,
        tc: HostToolchain,
        anneal_bin: Path,
        tools: dict[str, Path],
        isolation_tag: str,
    ) -> None:
        self.workflow = workflow
        self.tool = tool
        self.ws = ws
        self.state_dir = state_dir
        self.tc = tc
        self.anneal_bin = anneal_bin
        self.tools = tools
        self.isolation_tag = isolation_tag
        self.state_dir.mkdir(parents=True, exist_ok=True)

    @property
    def command_description(self) -> str:
        if self.workflow == "api-client":
            return {
                "native": "./run.sh",
                "anneal": "anneal test //web:app",
                "bazel": "bazel test //web:app",
                "buck2": "buck2 build //web:app",
                "nx": "nx run web:test (NX_DAEMON=false)",
            }[self.tool]
        return {
            "native": "CARGO_INCREMENTAL=0 cargo test --offline --locked --workspace --lib",
            "anneal": "anneal test //:ws",
            "bazel": "bazel test //crates/...",
            "buck2": "buck2 build //crates/...",
            "nx": "CARGO_INCREMENTAL=0 nx run-many -t test --parallel=4 (NX_DAEMON=false)",
        }[self.tool]

    def _build_cmd_and_env(self) -> tuple[list[str], dict[str, str]]:
        env = os.environ.copy()
        if self.tool == "native":
            if self.workflow == "api-client":
                return [str(self.ws / "run.sh")], env
            env["CARGO_INCREMENTAL"] = "0"
            env["CARGO_TARGET_DIR"] = str(self.state_dir / "cargo-target")
            return [self.tc.cargo_bin, "test", "--offline", "--locked", "--workspace", "--lib"], env

        if self.tool == "anneal":
            env["ANNEAL_STORE_DIR"] = str(self.state_dir / "anneal-store")
            target = "//web:app" if self.workflow == "api-client" else "//:ws"
            return [str(self.anneal_bin), "test", target], env

        if self.tool == "bazel":
            bazel_root = self.state_dir / "bazel-root"
            target = "//web:app" if self.workflow == "api-client" else "//crates/..."
            return [str(self.tools["bazel"]), f"--output_user_root={bazel_root}", "test", target], env

        if self.tool == "buck2":
            buck_home = self.state_dir / "buck-home"
            buck_home.mkdir(parents=True, exist_ok=True)
            env["HOME"] = str(buck_home)
            target = "//web:app" if self.workflow == "api-client" else "//crates/..."
            return [str(self.tools["buck2"]), "--isolation-dir", self.isolation_tag, "build", target], env

        if self.tool == "nx":
            env["NX_CACHE_DIRECTORY"] = str(self.state_dir / "nx-cache")
            env["NX_DAEMON"] = "false"
            if self.workflow == "api-client":
                return [str(self.tools["nx"]), "run", "web:test"], env
            env["CARGO_INCREMENTAL"] = "0"
            env["CARGO_TARGET_DIR"] = str(self.state_dir / "nx-cargo-target")
            return [str(self.tools["nx"]), "run-many", "-t", "test", "--parallel=4"], env

        raise ValueError(f"Unknown tool: {self.tool}")

    def run(self) -> RunResult:
        cmd, env = self._build_cmd_and_env()
        return run_cmd(cmd, cwd=self.ws, env=env)

    def clean_cache_keep_daemon(self) -> None:
        """Clear build outputs & caches while keeping persistent daemons warm."""
        if self.tool == "native":
            if self.workflow == "api-client":
                for rel in ("api/item.json", "codegen/item.json", "codegen/client", "web/client"):
                    p = self.ws / rel
                    if p.is_dir():
                        shutil.rmtree(p)
                    elif p.exists():
                        p.unlink()
            else:
                shutil.rmtree(self.state_dir / "cargo-target", ignore_errors=True)
            return

        if self.tool == "anneal":
            shutil.rmtree(self.state_dir / "anneal-store", ignore_errors=True)
            shutil.rmtree(self.ws / ".anneal", ignore_errors=True)
            return

        if self.tool == "bazel":
            bazel_root = self.state_dir / "bazel-root"
            subprocess.run(
                [str(self.tools["bazel"]), f"--output_user_root={bazel_root}", "clean"],
                cwd=self.ws,
                capture_output=True,
            )
            return

        if self.tool == "buck2":
            buck_home = self.state_dir / "buck-home"
            buck_home.mkdir(parents=True, exist_ok=True)
            env = os.environ.copy()
            env["HOME"] = str(buck_home)
            subprocess.run(
                [str(self.tools["buck2"]), "--isolation-dir", self.isolation_tag, "clean"],
                cwd=self.ws,
                env=env,
                capture_output=True,
            )
            return

        if self.tool == "nx":
            shutil.rmtree(self.state_dir / "nx-cache", ignore_errors=True)
            shutil.rmtree(self.state_dir / "nx-cargo-target", ignore_errors=True)
            if self.workflow == "api-client":
                for rel in ("api/item.json", "codegen/item.json", "codegen/client", "web/client"):
                    p = self.ws / rel
                    if p.is_dir():
                        shutil.rmtree(p)
                    elif p.exists():
                        p.unlink()
            return

    def shutdown(self) -> None:
        if self.tool == "bazel":
            bazel_root = self.state_dir / "bazel-root"
            if bazel_root.exists():
                subprocess.run(
                    [str(self.tools["bazel"]), f"--output_user_root={bazel_root}", "shutdown"],
                    cwd=self.ws,
                    capture_output=True,
                )
        elif self.tool == "buck2":
            buck_home = self.state_dir / "buck-home"
            if buck_home.exists():
                env = os.environ.copy()
                env["HOME"] = str(buck_home)
                subprocess.run(
                    [str(self.tools["buck2"]), "--isolation-dir", self.isolation_tag, "kill"],
                    cwd=self.ws,
                    env=env,
                    capture_output=True,
                )


def _extract_action_note(tool: str, res: RunResult) -> str:
    combined = res.stdout + "\n" + res.stderr
    if tool == "anneal":
        for line in reversed(res.stdout.splitlines()):
            if "action(s) demanded" in line:
                return line.strip()
    elif tool == "bazel":
        for line in reversed(res.stderr.splitlines()):
            if "processes:" in line or "total actions" in line:
                return line.strip()
    elif tool == "buck2":
        for line in reversed(res.stderr.splitlines()):
            if "Commands:" in line:
                return line.strip()
        if "BUILD SUCCEEDED" in combined:
            return "Commands: 0 (in-memory DICE cache hit)"
    elif tool == "nx":
        for line in res.stdout.splitlines():
            if "Cache:" in line:
                return line.strip()
        hits = combined.count("[existing outputs match the cache") + combined.count("[local cache]")
        if hits:
            return f"nx cache hits observed ({hits} task(s))"
    return ""


def _make_workspace(
    workflow: str,
    ws: Path,
    tool: str,
    tc: HostToolchain,
    nx_node_modules: Path,
) -> AdoptionMetrics:
    if workflow == "api-client":
        return create_api_client_workspace(ws, tool, tc, nx_node_modules=nx_node_modules)
    return create_rust_fanout_workspace(ws, tool, tc, nx_node_modules=nx_node_modules)


def run_workflow_benchmarks(
    workflow: str,
    tools_list: list[str],
    run_root: Path,
    tc: HostToolchain,
    anneal_bin: Path,
    tools: dict[str, Path],
    tools_dir: Path,
    cold_rounds: int,
    warm_rounds: int,
    jsonl_records: list[dict[str, object]],
) -> dict[str, object]:
    nx_nm = tools_dir / "nx" / "node_modules"
    wf_dir = run_root / workflow
    wf_dir.mkdir(parents=True, exist_ok=True)
    secret_file = run_root / "ambient-secret.txt"
    secret_file.write_text("TRACK_F_UNDECLARED_HOST_SECRET\n", encoding="utf-8")

    adoption: dict[str, dict[str, object]] = {}
    timings: dict[str, dict[str, dict[str, object]]] = {t: {} for t in tools_list}
    faults: dict[str, dict[str, dict[str, object]]] = {t: {} for t in tools_list}
    commands: dict[str, str] = {}
    extra_notes: dict[str, object] = {}

    for tool in tools_list:
        print(f"[{workflow}] benchmarking {tool}...", flush=True)
        tool_dir = wf_dir / tool
        ws_cold_base = tool_dir / "cold"

        # 1. Cold fresh runs (fresh workspace + empty cache + cold daemon)
        cold_samples: list[float] = []
        cold_note = ""
        for r_idx in range(cold_rounds):
            c_ws = ws_cold_base / f"r{r_idx}" / "ws"
            c_state = ws_cold_base / f"r{r_idx}" / "state"
            metrics = _make_workspace(workflow, c_ws, tool, tc, nx_nm)
            if r_idx == 0:
                adoption[tool] = metrics.to_dict()
            runner = ToolRunner(
                workflow, tool, c_ws, c_state, tc, anneal_bin, tools, f"{workflow}-{tool}-cold-{r_idx}"
            )
            commands[tool] = runner.command_description
            try:
                res = runner.run()
                if res.returncode != 0:
                    raise RuntimeError(
                        f"{workflow}/{tool} cold_fresh round {r_idx} failed (rc={res.returncode}):\n"
                        f"STDOUT:\n{res.stdout[-800:]}\nSTDERR:\n{res.stderr[-800:]}"
                    )
                cold_samples.append(res.duration_ms)
                cold_note = _extract_action_note(tool, res)
                jsonl_records.append(
                    {
                        "kind": "timing",
                        "workflow": workflow,
                        "tool": tool,
                        "scenario": "cold_fresh",
                        "round": r_idx,
                        "duration_ms": res.duration_ms,
                        "returncode": res.returncode,
                        "note": cold_note,
                    }
                )
            finally:
                runner.shutdown()
                shutil.rmtree(ws_cold_base / f"r{r_idx}", ignore_errors=True)

        timings[tool]["cold_fresh"] = {**summarize_ms(cold_samples), "note": cold_note}

        # 2. Steady workspace for clean_warm_daemon, warm_noop, edits, and fault/repair
        ws = tool_dir / "steady" / "ws"
        state = tool_dir / "steady" / "state"
        _make_workspace(workflow, ws, tool, tc, nx_nm)
        runner = ToolRunner(
            workflow, tool, ws, state, tc, anneal_bin, tools, f"{workflow}-{tool}-steady"
        )
        try:
            # Prime daemon + initial warm build
            prime = runner.run()
            if prime.returncode != 0:
                raise RuntimeError(f"{workflow}/{tool} prime failed: {prime.stderr[-800:]}")

            # 2a. Clean empty cache (with warm daemon for Bazel/Buck2)
            clean_samples: list[float] = []
            clean_note = ""
            for r_idx in range(cold_rounds):
                runner.clean_cache_keep_daemon()
                res = runner.run()
                if res.returncode != 0:
                    raise RuntimeError(f"{workflow}/{tool} clean_warm_daemon failed: {res.stderr[-800:]}")
                clean_samples.append(res.duration_ms)
                clean_note = _extract_action_note(tool, res)
                jsonl_records.append(
                    {
                        "kind": "timing",
                        "workflow": workflow,
                        "tool": tool,
                        "scenario": "clean_warm_daemon",
                        "round": r_idx,
                        "duration_ms": res.duration_ms,
                        "returncode": res.returncode,
                        "note": clean_note,
                    }
                )
            timings[tool]["clean_warm_daemon"] = {**summarize_ms(clean_samples), "note": clean_note}

            # 2b. Warm no-op (1 warmup + warm_rounds measured)
            _ = runner.run()
            warm_samples: list[float] = []
            warm_note = ""
            for r_idx in range(warm_rounds):
                res = runner.run()
                if res.returncode != 0:
                    raise RuntimeError(f"{workflow}/{tool} warm_noop failed: {res.stderr[-800:]}")
                warm_samples.append(res.duration_ms)
                warm_note = _extract_action_note(tool, res)
                jsonl_records.append(
                    {
                        "kind": "timing",
                        "workflow": workflow,
                        "tool": tool,
                        "scenario": "warm_noop",
                        "round": r_idx,
                        "duration_ms": res.duration_ms,
                        "returncode": res.returncode,
                        "note": warm_note,
                    }
                )
            timings[tool]["warm_noop"] = {**summarize_ms(warm_samples), "note": warm_note}

            # 2c. Workflow-specific incremental edit scenarios + fault/repair tests
            if workflow == "api-client":
                schema_path = ws / "api/schema.py"
                codegen_path = ws / "codegen/generate.mjs"
                test_path = ws / "web/item.test.mjs"
                orig_schema = schema_path.read_text(encoding="utf-8")
                orig_codegen = codegen_path.read_text(encoding="utf-8")
                orig_test = test_path.read_text(encoding="utf-8")

                # Scenario: comment_edit_cutoff (schema.py comment only -> identical item.json bytes)
                cutoff_samples: list[float] = []
                cutoff_note = ""
                for r_idx in range(warm_rounds):
                    schema_path.write_text(orig_schema + f"\n# cutoff round {r_idx}\n", encoding="utf-8")
                    res = runner.run()
                    if res.returncode != 0:
                        raise RuntimeError(f"{workflow}/{tool} comment_edit_cutoff failed: {res.stderr[-600:]}")
                    cutoff_samples.append(res.duration_ms)
                    cutoff_note = _extract_action_note(tool, res)
                    jsonl_records.append(
                        {
                            "kind": "timing",
                            "workflow": workflow,
                            "tool": tool,
                            "scenario": "comment_edit_cutoff",
                            "round": r_idx,
                            "duration_ms": res.duration_ms,
                            "returncode": res.returncode,
                            "note": cutoff_note,
                        }
                    )
                schema_path.write_text(orig_schema, encoding="utf-8")
                _ = runner.run()
                timings[tool]["comment_edit_cutoff"] = {**summarize_ms(cutoff_samples), "note": cutoff_note}

                # Scenario: codegen_edit (generate.mjs output changes -> codegen + web test rerun, api cached)
                cg_samples: list[float] = []
                cg_note = ""
                for r_idx in range(warm_rounds):
                    edited = orig_codegen.replace(
                        "const schema = ${JSON.stringify(schema)}",
                        f"// codegen rev {r_idx}\nconst schema = ${{JSON.stringify(schema)}}",
                    )
                    codegen_path.write_text(edited, encoding="utf-8")
                    res = runner.run()
                    if res.returncode != 0:
                        raise RuntimeError(f"{workflow}/{tool} codegen_edit failed: {res.stderr[-600:]}")
                    cg_samples.append(res.duration_ms)
                    cg_note = _extract_action_note(tool, res)
                    jsonl_records.append(
                        {
                            "kind": "timing",
                            "workflow": workflow,
                            "tool": tool,
                            "scenario": "codegen_edit",
                            "round": r_idx,
                            "duration_ms": res.duration_ms,
                            "returncode": res.returncode,
                            "note": cg_note,
                        }
                    )
                codegen_path.write_text(orig_codegen, encoding="utf-8")
                _ = runner.run()
                timings[tool]["codegen_edit"] = {**summarize_ms(cg_samples), "note": cg_note}

                # Scenario: leaf_test_edit (web/item.test.mjs edit only -> api + codegen cached)
                leaf_samples: list[float] = []
                leaf_note = ""
                for r_idx in range(warm_rounds):
                    test_path.write_text(orig_test + f"\n// leaf test rev {r_idx}\n", encoding="utf-8")
                    res = runner.run()
                    if res.returncode != 0:
                        raise RuntimeError(f"{workflow}/{tool} leaf_test_edit failed: {res.stderr[-600:]}")
                    leaf_samples.append(res.duration_ms)
                    leaf_note = _extract_action_note(tool, res)
                    jsonl_records.append(
                        {
                            "kind": "timing",
                            "workflow": workflow,
                            "tool": tool,
                            "scenario": "leaf_test_edit",
                            "round": r_idx,
                            "duration_ms": res.duration_ms,
                            "returncode": res.returncode,
                            "note": leaf_note,
                        }
                    )
                test_path.write_text(orig_test, encoding="utf-8")
                _ = runner.run()
                timings[tool]["leaf_test_edit"] = {**summarize_ms(leaf_samples), "note": leaf_note}

                # Fault 1: Schema breaking change (title: str -> title: int) and repair
                schema_path.write_text(orig_schema.replace("title: str", "title: int"), encoding="utf-8")
                f_break = runner.run()
                schema_path.write_text(orig_schema, encoding="utf-8")
                f_repair = runner.run()
                faults[tool]["schema_break_repair"] = {
                    "fault_caught": f_break.returncode != 0,
                    "fault_rc": f_break.returncode,
                    "fault_ms": f_break.duration_ms,
                    "repair_passed": f_repair.returncode == 0,
                    "repair_rc": f_repair.returncode,
                    "repair_ms": f_repair.duration_ms,
                }
                jsonl_records.append(
                    {"kind": "fault", "workflow": workflow, "tool": tool, "test": "schema_break_repair", **faults[tool]["schema_break_repair"]}
                )

                # Fault 2: Stale worktree web/client/item.mjs while schema.py is broken
                stale_dir = ws / "web/client"
                if tool == "anneal":
                    # Use Anneal's documented editor materialization (`anneal setup`) so the stale
                    # worktree copy is materialized cleanly, then break schema.py without re-running setup.
                    setup_env = os.environ.copy()
                    setup_env["ANNEAL_STORE_DIR"] = str(state / "anneal-store")
                    setup_res = run_cmd([str(anneal_bin), "setup"], cwd=ws, env=setup_env)
                    if setup_res.returncode != 0 or not (stale_dir / "item.mjs").exists():
                        raise RuntimeError(f"anneal setup failed before stale test: {setup_res.stderr}")
                else:
                    stale_dir.mkdir(parents=True, exist_ok=True)
                    stale_client = stale_dir / "item.mjs"
                    stale_client.write_text(
                        'const schema = {"has_description":"boolean","title":"string"}\n'
                        'export function decode(item) {\n'
                        '  for (const [field, kind] of Object.entries(schema)) {\n'
                        '    if (typeof item[field] !== kind) throw new TypeError("Invalid " + field)\n'
                        '  }\n'
                        '  return item\n'
                        '}\n',
                        encoding="utf-8",
                    )
                schema_path.write_text(orig_schema.replace("title: str", "title: int"), encoding="utf-8")
                if tool == "native":
                    # Also record the unwrapped developer failure mode: running node --test directly
                    unwrapped = run_cmd([tc.node_bin, "--test", "item.test.mjs"], cwd=ws / "web", env=os.environ.copy())
                    extra_notes["native_unwrapped_stale_test_control"] = {
                        "command": "cd web && node --test item.test.mjs (with stale web/client/item.mjs)",
                        "returncode": unwrapped.returncode,
                        "silently_passed_despite_broken_schema": unwrapped.returncode == 0,
                        "duration_ms": unwrapped.duration_ms,
                    }
                f_stale = runner.run()
                schema_path.write_text(orig_schema, encoding="utf-8")
                if tool == "anneal":
                    clean_env = os.environ.copy()
                    clean_env["ANNEAL_STORE_DIR"] = str(state / "anneal-store")
                    run_cmd([str(anneal_bin), "materialize", "//web:app", "--clean"], cwd=ws, env=clean_env)
                elif stale_dir.exists() and tool in ("bazel", "buck2"):
                    shutil.rmtree(stale_dir, ignore_errors=True)
                f_stale_repair = runner.run()
                faults[tool]["stale_worktree_artifact"] = {
                    "fault_caught": f_stale.returncode != 0,
                    "fault_rc": f_stale.returncode,
                    "fault_ms": f_stale.duration_ms,
                    "repair_passed": f_stale_repair.returncode == 0,
                    "repair_rc": f_stale_repair.returncode,
                    "repair_ms": f_stale_repair.duration_ms,
                }
                jsonl_records.append(
                    {"kind": "fault", "workflow": workflow, "tool": tool, "test": "stale_worktree_artifact", **faults[tool]["stale_worktree_artifact"]}
                )

                # Fault 3: Undeclared workspace sibling read
                sibling = ws / "api/undeclared_sibling.txt"
                sibling.write_text("UNDECLARED_SIBLING_DATA\n", encoding="utf-8")
                schema_path.write_text(
                    orig_schema + "\n_sib = Path(__file__).with_name('undeclared_sibling.txt').read_text()\n",
                    encoding="utf-8",
                )
                f_sib = runner.run()
                schema_path.write_text(orig_schema, encoding="utf-8")
                sibling.unlink()
                f_sib_repair = runner.run()
                faults[tool]["undeclared_sibling_read"] = {
                    "blocked": f_sib.returncode != 0,
                    "fault_rc": f_sib.returncode,
                    "fault_ms": f_sib.duration_ms,
                    "repair_passed": f_sib_repair.returncode == 0,
                }
                jsonl_records.append(
                    {"kind": "fault", "workflow": workflow, "tool": tool, "test": "undeclared_sibling_read", **faults[tool]["undeclared_sibling_read"]}
                )

                # Fault 4: Undeclared external host path read outside workspace
                schema_path.write_text(
                    orig_schema + f"\n_ext = Path({str(secret_file)!r}).read_text()\n",
                    encoding="utf-8",
                )
                f_ext = runner.run()
                schema_path.write_text(orig_schema, encoding="utf-8")
                f_ext_repair = runner.run()
                faults[tool]["undeclared_external_read"] = {
                    "blocked": f_ext.returncode != 0,
                    "fault_rc": f_ext.returncode,
                    "fault_ms": f_ext.duration_ms,
                    "repair_passed": f_ext_repair.returncode == 0,
                }
                jsonl_records.append(
                    {"kind": "fault", "workflow": workflow, "tool": tool, "test": "undeclared_external_read", **faults[tool]["undeclared_external_read"]}
                )

            else:
                # Workflow 2: rust-fanout
                core_path = ws / "crates/core/src/lib.rs"
                svc01_path = ws / "crates/svc_01/src/lib.rs"
                svc05_path = ws / "crates/svc_05/src/lib.rs"
                orig_core = core_path.read_text(encoding="utf-8")
                orig_svc01 = svc01_path.read_text(encoding="utf-8")
                orig_svc05 = svc05_path.read_text(encoding="utf-8")

                # Scenario: leaf_edit_svc01 (code edit in svc_01 affecting svc_01 + fanout_app only)
                leaf_samples = []
                leaf_note = ""
                for r_idx in range(warm_rounds):
                    edited = orig_svc01.replace(
                        "let weighted = SERVICE_ID * 17;",
                        f"let _rev = {r_idx}u64;\n    let weighted = SERVICE_ID * 17 + (_rev ^ _rev);",
                    )
                    svc01_path.write_text(edited, encoding="utf-8")
                    res = runner.run()
                    if res.returncode != 0:
                        raise RuntimeError(f"{workflow}/{tool} leaf_edit_svc01 failed: {res.stderr[-800:]}")
                    leaf_samples.append(res.duration_ms)
                    leaf_note = _extract_action_note(tool, res)
                    jsonl_records.append(
                        {
                            "kind": "timing",
                            "workflow": workflow,
                            "tool": tool,
                            "scenario": "leaf_edit_svc01",
                            "round": r_idx,
                            "duration_ms": res.duration_ms,
                            "returncode": res.returncode,
                            "note": leaf_note,
                        }
                    )
                svc01_path.write_text(orig_svc01, encoding="utf-8")
                _ = runner.run()
                timings[tool]["leaf_edit_svc01"] = {**summarize_ms(leaf_samples), "note": leaf_note}

                # Scenario: root_edit_core (code edit in fanout_core -> fans out across all 10 svc + app)
                root_samples = []
                root_note = ""
                for r_idx in range(warm_rounds):
                    edited = orig_core.replace(
                        "v ^ (v >> 27)",
                        f"(v ^ (v >> 27)) ^ ({r_idx}u64 ^ {r_idx}u64)",
                    )
                    core_path.write_text(edited, encoding="utf-8")
                    res = runner.run()
                    if res.returncode != 0:
                        raise RuntimeError(f"{workflow}/{tool} root_edit_core failed: {res.stderr[-800:]}")
                    root_samples.append(res.duration_ms)
                    root_note = _extract_action_note(tool, res)
                    jsonl_records.append(
                        {
                            "kind": "timing",
                            "workflow": workflow,
                            "tool": tool,
                            "scenario": "root_edit_core",
                            "round": r_idx,
                            "duration_ms": res.duration_ms,
                            "returncode": res.returncode,
                            "note": root_note,
                        }
                    )
                core_path.write_text(orig_core, encoding="utf-8")
                _ = runner.run()
                timings[tool]["root_edit_core"] = {**summarize_ms(root_samples), "note": root_note}

                # Fault 1: Root fan-out regression in fanout_core
                core_path.write_text(orig_core.replace("v ^ (v >> 27)", "(v ^ (v >> 27)) ^ 1"), encoding="utf-8")
                f_core = runner.run()
                core_path.write_text(orig_core, encoding="utf-8")
                f_core_rep = runner.run()
                faults[tool]["core_break_repair"] = {
                    "fault_caught": f_core.returncode != 0,
                    "fault_rc": f_core.returncode,
                    "fault_ms": f_core.duration_ms,
                    "repair_passed": f_core_rep.returncode == 0,
                    "repair_rc": f_core_rep.returncode,
                    "repair_ms": f_core_rep.duration_ms,
                }
                jsonl_records.append(
                    {"kind": "fault", "workflow": workflow, "tool": tool, "test": "core_break_repair", **faults[tool]["core_break_repair"]}
                )

                # Fault 2: Single-leaf regression in svc_05 (only implementation line, not test)
                svc05_path.write_text(
                    orig_svc05.replace("let weighted = SERVICE_ID * 17;", "let weighted = SERVICE_ID * 18;"),
                    encoding="utf-8",
                )
                f_svc = runner.run()
                svc05_path.write_text(orig_svc05, encoding="utf-8")
                f_svc_rep = runner.run()
                faults[tool]["leaf_svc05_break_repair"] = {
                    "fault_caught": f_svc.returncode != 0,
                    "fault_rc": f_svc.returncode,
                    "fault_ms": f_svc.duration_ms,
                    "repair_passed": f_svc_rep.returncode == 0,
                    "repair_rc": f_svc_rep.returncode,
                    "repair_ms": f_svc_rep.duration_ms,
                }
                jsonl_records.append(
                    {"kind": "fault", "workflow": workflow, "tool": tool, "test": "leaf_svc05_break_repair", **faults[tool]["leaf_svc05_break_repair"]}
                )

                # Fault 3: Undeclared external host read inside svc_01 unit test
                svc01_path.write_text(
                    orig_svc01.replace(
                        'assert_eq!(tag(), "svc_01");',
                        f'let _leak = std::fs::read_to_string({json.dumps(str(secret_file))}).unwrap();\n        assert_eq!(tag(), "svc_01");',
                    ),
                    encoding="utf-8",
                )
                f_ext = runner.run()
                svc01_path.write_text(orig_svc01, encoding="utf-8")
                f_ext_rep = runner.run()
                faults[tool]["undeclared_external_read"] = {
                    "blocked": f_ext.returncode != 0,
                    "fault_rc": f_ext.returncode,
                    "fault_ms": f_ext.duration_ms,
                    "repair_passed": f_ext_rep.returncode == 0,
                }
                jsonl_records.append(
                    {"kind": "fault", "workflow": workflow, "tool": tool, "test": "undeclared_external_read", **faults[tool]["undeclared_external_read"]}
                )
        finally:
            runner.shutdown()

    # Also measure Anneal's default `examples/api-client` (without deterministic=True on web test)
    if workflow == "api-client" and "anneal" in tools_list:
        def_ws = wf_dir / "anneal-default-check" / "ws"
        def_store = wf_dir / "anneal-default-check" / "store"
        shutil.copytree(REPO_ROOT / "examples/api-client", def_ws, ignore=shutil.ignore_patterns(".anneal", ".git", "node_modules", "target"))
        subprocess.run(["git", "init", "-q"], cwd=def_ws, check=True)
        subprocess.run(["git", "config", "user.email", "bench@example.invalid"], cwd=def_ws, check=True)
        subprocess.run(["git", "config", "user.name", "Anneal Bench"], cwd=def_ws, check=True)
        subprocess.run(["git", "add", "."], cwd=def_ws, check=True)
        subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=def_ws, check=True)
        env = os.environ.copy()
        env["ANNEAL_STORE_DIR"] = str(def_store)
        r1 = run_cmd([str(anneal_bin), "verify", "--full", "--json"], cwd=def_ws, env=env)
        r2 = run_cmd([str(anneal_bin), "verify", "--full", "--json"], cwd=def_ws, env=env)
        if r1.returncode == 0 and r2.returncode == 0:
            d2 = json.loads(r2.stdout)
            extra_notes["anneal_examples_api_client_default_verify"] = {
                "cold_ms": r1.duration_ms,
                "warm_ms": r2.duration_ms,
                "warm_summary": d2.get("summary"),
                "note": "In examples/api-client without deterministic=True on web:app test, Anneal intentionally re-runs the test action while caching the other 6 actions.",
            }
        shutil.rmtree(wf_dir / "anneal-default-check", ignore_errors=True)

    return {
        "workflow": workflow,
        "commands": commands,
        "adoption": adoption,
        "timings": timings,
        "faults": faults,
        "extra_notes": extra_notes,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run comparative benchmarks.")
    parser.add_argument("--workflows", nargs="+", choices=WORKFLOWS, default=list(WORKFLOWS))
    parser.add_argument("--tools", nargs="+", choices=TOOLS, default=list(TOOLS))
    parser.add_argument("--cold-rounds", type=int, default=3)
    parser.add_argument("--warm-rounds", type=int, default=5)
    parser.add_argument("--anneal-bin", type=Path, default=DEFAULT_ANNEAL_BIN)
    parser.add_argument("--tools-dir", type=Path, default=DEFAULT_TOOLS_DIR)
    parser.add_argument("--scratch-root", type=Path, default=DEFAULT_SCRATCH_ROOT)
    parser.add_argument("--jsonl", type=Path, default=REPO_ROOT / "docs/benchmarks/comparison.jsonl")
    parser.add_argument("--summary-json", type=Path, default=REPO_ROOT / "docs/benchmarks/comparison-summary.json")
    parser.add_argument("--keep-scratch", action="store_true", help="Keep scratch workspaces and caches after run.")
    args = parser.parse_args(argv)

    if min(args.cold_rounds, args.warm_rounds) < 1:
        parser.error("both round counts must be positive")
    args.anneal_bin = args.anneal_bin.resolve()
    args.tools_dir = args.tools_dir.resolve()
    tc = detect_host_toolchain()
    tools = {}
    if "anneal" in args.tools:
        if not args.anneal_bin.is_file():
            parser.error(f"build Anneal or select an executable with --anneal-bin ({args.anneal_bin})")
        tools["anneal"] = args.anneal_bin
    for name, spec in PINNED_DARWIN_ARM64.items():
        if name in args.tools:
            verify_platform()
            tools[name] = ensure_binary(spec, args.tools_dir)
    if "nx" in args.tools:
        verify_platform()
        tools["nx"] = ensure_nx(args.tools_dir)
    meta = _host_metadata(args.anneal_bin, tools, args.tools_dir)

    # Only remove the private directory created by this invocation.
    args.scratch_root.mkdir(parents=True, exist_ok=True)
    run_root = Path(tempfile.mkdtemp(dir=args.scratch_root.resolve(), prefix="run-"))
    if args.keep_scratch:
        print(f"Keeping scratch workspaces at {run_root}", flush=True)

    jsonl_records: list[dict[str, object]] = []
    results_by_workflow: dict[str, object] = {}

    try:
        for wf in args.workflows:
            results_by_workflow[wf] = run_workflow_benchmarks(
                workflow=wf,
                tools_list=args.tools,
                run_root=run_root,
                tc=tc,
                anneal_bin=args.anneal_bin,
                tools=tools,
                tools_dir=args.tools_dir,
                cold_rounds=args.cold_rounds,
                warm_rounds=args.warm_rounds,
                jsonl_records=jsonl_records,
            )
    finally:
        if not args.keep_scratch and run_root.exists():
            shutil.rmtree(run_root, ignore_errors=True)

    meta["loadavg_end"] = [round(x, 2) for x in os.getloadavg()]
    summary = {
        "schema_version": 1,
        "meta": meta,
        "config": {
            "workflows": args.workflows,
            "tools": args.tools,
            "cold_rounds": args.cold_rounds,
            "warm_rounds": args.warm_rounds,
        },
        "workflows": results_by_workflow,
    }

    args.jsonl.parent.mkdir(parents=True, exist_ok=True)
    with args.jsonl.open("w", encoding="utf-8") as f:
        for rec in jsonl_records:
            f.write(json.dumps(rec, sort_keys=True) + "\n")

    args.summary_json.parent.mkdir(parents=True, exist_ok=True)
    args.summary_json.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    print(f"Wrote {len(jsonl_records)} records to {args.jsonl} and summary to {args.summary_json}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
