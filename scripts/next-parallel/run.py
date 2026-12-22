#!/usr/bin/env python3
"""Before/after multi-agent parallel coalescing & scheduling benchmark suite.

Compares a frozen baseline CLI (`target/next/before/anneal`) against a candidate
CLI (`target/debug/anneal`) across real offline multi-worktree workloads with
independent end-to-end output verification and resource-leak checks:

1. `polyglot_hermetic`: 7-phase simultaneous workflow on `examples/polyglot`
   (default hermetic mode) at 4 and 6 workers (`shared` and `shared-budget`).
2. `polyglot_incremental`: cold onboard + noop + mixed edits + peer handoff on
   `examples/polyglot` under `--exec-mode incremental` (exercises `StateAccess::Mutate`
   Cargo coalescing alongside deterministic `test-run` and `command_test`).
3. `polyglot_bounded_jobs`: cold onboard on `examples/polyglot` with bounded
   per-workspace `--jobs 1` and `--jobs 2` (exercises claim-aware deferral on an
   unequal-priority real monorepo DAG).
4. `cargo_and_checks`: multi-crate offline Cargo workspace + deterministic
   `command_test` suite + `NonCacheable` control test under both hermetic and
   incremental modes (verifies coalescing AND deterministic eligibility).

All scratch stays inside `--scratch-dir` (default `target/next/parallel`),
enforcing `<= 6` workers and `< 650 MiB` peak scratch, with automatic cleanup.
"""

from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import os
import platform
import resource
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parents[1]
FIELD_DIR = REPO_ROOT / "scripts" / "field-productivity"
EXAMPLE_POLYGLOT = REPO_ROOT / "examples" / "polyglot"

if str(FIELD_DIR) not in sys.path:
    sys.path.insert(0, str(FIELD_DIR))

from oracles import (  # noqa: E402
    verify_anneal_action_invariants,
    verify_expected_failure,
    verify_release_bundle,
)
from workloads import (  # noqa: E402
    AgentTaskSpec,
    apply_task_to_workspace,
    build_polyglot_dev_plan,
    copy_polyglot_workspace,
    snapshot_baseline_sources,
)


def _load_field_run():
    spec = importlib.util.spec_from_file_location("_field_prod_run", FIELD_DIR / "run.py")
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


_FIELD_RUN = _load_field_run()
RssSampler = _FIELD_RUN.RssSampler
base_clean_env = _FIELD_RUN.base_clean_env
dir_size_bytes = _FIELD_RUN.dir_size_bytes
inspect_resources = _FIELD_RUN.inspect_resources
jains_fairness = _FIELD_RUN.jains_fairness
percentile = _FIELD_RUN.percentile

MAX_WORKERS = 6
MAX_SCRATCH_MIB = 650.0


def file_sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        while True:
            chunk = fh.read(65536)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def check_resource_leaks(
    binary: Path, store_dir: Path, ws_dir: Path, env: dict[str, str]
) -> tuple[int, str]:
    snap = inspect_resources(binary, store_dir, ws_dir, env)
    if not snap.get("ok"):
        return -1, "unknown"
    pressure = snap.get("host", {}).get("memory_pressure", "unknown")
    leaks = (
        int(snap.get("summary", {}).get("active_jobs", 0))
        + int(snap.get("summary", {}).get("waiters", 0))
        + int(snap.get("recovery", {}).get("stale_records", 0))
        + int(snap.get("recovery", {}).get("stale_tmp_files", 0))
    )
    return leaks, pressure


def run_polyglot_session(
    binary: Path,
    binary_label: str,
    exec_mode: str,
    arm: str,
    workers: int,
    trial: int,
    machine_jobs: int | None,
    per_worker_jobs: int | None,
    phases_filter: set[str] | None,
    scratch_parent: Path,
    baseline_sources: dict[str, str],
) -> tuple[list[dict[str, Any]], float]:
    """Run polyglot phases with independent release-bundle & runtime oracles."""
    if workers > MAX_WORKERS:
        raise ValueError(f"workers={workers} exceeds limit {MAX_WORKERS}")
    plan = build_polyglot_dev_plan(workers)
    if phases_filter is not None:
        plan = [(name, specs) for name, specs in plan if name in phases_filter]

    phase_records: list[dict[str, Any]] = []
    peak_scratch_mib = 0.0

    with tempfile.TemporaryDirectory(
        prefix=f"np-poly-{binary_label}-{exec_mode}-{arm}-w{workers}-t{trial}-",
        dir=scratch_parent,
    ) as td:
        root = Path(td).resolve()
        env = base_clean_env(root / "xdg")
        shared_store = root / "shared-store"
        trees = [root / f"agent-{i}" for i in range(workers)]
        for tree in trees:
            copy_polyglot_workspace(EXAMPLE_POLYGLOT, tree)

        baseline_digests: dict[int, str] = {}
        phase3_digests: dict[int, str] = {}

        for phase_name, specs in plan:
            for spec in specs:
                apply_task_to_workspace(trees[spec.agent_id], baseline_sources, spec)

            barrier = threading.Barrier(workers + 1, timeout=60)
            outs_dir = root / "oracle-out" / phase_name
            outs_dir.mkdir(parents=True, exist_ok=True)

            def run_agent(spec: AgentTaskSpec) -> tuple[float, dict[str, Any], dict[str, Any]]:
                i = spec.agent_id
                ws = trees[i]
                archive = outs_dir / f"agent-{i}.tar.gz"
                store_arg = str(shared_store) if arm.startswith("shared") else "local"
                agent_env = dict(env, ANNEAL_STORE_DIR=store_arg)
                cmd = [str(binary), "--exec-mode", exec_mode, "--debug-info", "none"]
                if per_worker_jobs is not None:
                    cmd += ["--jobs", str(per_worker_jobs)]
                if arm == "shared-budget" and machine_jobs:
                    cmd += ["--machine-jobs", str(machine_jobs)]
                cmd += ["test", "//...", "--json"]
                barrier.wait()
                t0 = time.monotonic()
                p = subprocess.run(
                    cmd,
                    cwd=ws,
                    env=agent_env,
                    capture_output=True,
                    text=True,
                    timeout=240,
                )
                t1 = time.monotonic()
                rc = p.returncode
                combined = (p.stdout or "") + "\n" + (p.stderr or "")
                report: dict[str, Any] = {}
                if p.stdout.strip().startswith("{"):
                    try:
                        report = json.loads(p.stdout)
                    except json.JSONDecodeError:
                        report = {}

                summary = report.get("summary", {})
                rustc = report.get("rustc", {})
                errors: list[str] = []
                contamination = False
                archive_sha: str | None = None

                if spec.should_pass:
                    if rc != 0:
                        errors.append(f"expected exit 0, got {rc}: {combined[-400:]}")
                    if report:
                        errors.extend(verify_anneal_action_invariants(arm, spec, report))
                    else:
                        errors.append("missing JSON report")
                    if rc == 0:
                        exp_cmd = [
                            str(binary),
                            "--exec-mode",
                            exec_mode,
                            "--debug-info",
                            "none",
                            "build",
                            "//release:bundle",
                            "--out",
                            str(archive),
                            "--json",
                        ]
                        ep = subprocess.run(
                            exp_cmd,
                            cwd=ws,
                            env=agent_env,
                            capture_output=True,
                            text=True,
                            timeout=60,
                        )
                        if ep.returncode != 0:
                            errors.append(f"bundle export failed: {ep.stderr[-300:]}")
                        else:
                            exp_rep = json.loads(ep.stdout)
                            if exp_rep.get("summary", {}).get("executed", 0) != 0:
                                errors.append(
                                    f"bundle export unexpectedly executed: {exp_rep.get('summary')}"
                                )
                        verdict = verify_release_bundle(archive, spec)
                        archive_sha = verdict.archive_sha256
                        errors.extend(verdict.errors)
                else:
                    verdict = verify_expected_failure(rc, combined, spec)
                    contamination = verdict.contamination_detected
                    errors.extend(verdict.errors)

                if archive.exists():
                    archive.unlink()

                rec = {
                    "agent_id": i,
                    "edit_kind": spec.edit_kind,
                    "should_pass": spec.should_pass,
                    "exit_code": rc,
                    "duration_s": round(t1 - t0, 4),
                    "executed": int(summary.get("executed", 0)),
                    "local_hits": int(summary.get("local_hits", 0)),
                    "skipped": int(summary.get("skipped", 0)),
                    "rustc_hits": int(rustc.get("hits", 0)),
                    "rustc_misses": int(rustc.get("misses", 0)),
                    "rustc_peer_reuses": int(rustc.get("peer_reuses", 0)),
                    "oracle_ok": len(errors) == 0,
                    "contamination": contamination,
                    "archive_sha256": archive_sha,
                    "errors": errors,
                }
                return t1, rec, report

            sampler = RssSampler(os.getpid())
            sampler.start()
            with ThreadPoolExecutor(max_workers=workers) as pool:
                futs = [pool.submit(run_agent, spec) for spec in specs]
                ru_before = resource.getrusage(resource.RUSAGE_CHILDREN)
                t_start = time.monotonic()
                barrier.wait()
                outcomes = [f.result() for f in futs]
                t_end = max(end_ts for end_ts, _, _ in outcomes)
                ru_after = resource.getrusage(resource.RUSAGE_CHILDREN)
            peak_rss_mib = sampler.stop()

            agent_recs = [rec for _, rec, _ in outcomes]
            reports = [rep for _, _, rep in outcomes]

            action_exec_breakdown: dict[str, int] = {}
            for rep in reports:
                for act in rep.get("actions", []):
                    name = act.get("action", "")
                    if act.get("cache") != "local":
                        action_exec_breakdown[name] = action_exec_breakdown.get(name, 0) + 1

            if phase_name == "cold_onboard":
                for rec in agent_recs:
                    if rec["archive_sha256"]:
                        baseline_digests[rec["agent_id"]] = rec["archive_sha256"]
                uniq = {r["archive_sha256"] for r in agent_recs if r["archive_sha256"]}
                if len(uniq) != 1:
                    agent_recs[0]["errors"].append(
                        f"cold_onboard produced {len(uniq)} distinct archive digests"
                    )
                    agent_recs[0]["oracle_ok"] = False
            elif phase_name in ("noop_reverify", "restore_baseline"):
                for rec in agent_recs:
                    expected_sha = baseline_digests.get(rec["agent_id"])
                    if expected_sha and rec["archive_sha256"] != expected_sha:
                        rec["errors"].append(
                            f"{phase_name} digest mismatch: {rec['archive_sha256']} != {expected_sha}"
                        )
                        rec["oracle_ok"] = False
            elif phase_name == "mixed_edits":
                for rec in agent_recs:
                    if rec["archive_sha256"]:
                        phase3_digests[rec["agent_id"]] = rec["archive_sha256"]
            elif phase_name == "peer_reuse_handoff":
                for spec, rec in zip(specs, agent_recs):
                    peer_sha = phase3_digests.get(spec.reuse_source_agent or -1)
                    if peer_sha and rec["archive_sha256"] != peer_sha:
                        rec["errors"].append(
                            f"peer_reuse_handoff digest mismatch vs peer {spec.reuse_source_agent}"
                        )
                        rec["oracle_ok"] = False

            check_store = shared_store if arm.startswith("shared") else (trees[0] / ".anneal/local")
            leaks, pressure = check_resource_leaks(binary, check_store, trees[0], env)
            durations = [r["duration_s"] for r in agent_recs]
            load1, _, _ = os.getloadavg()
            disk_mib = round(dir_size_bytes(root) / (1024 * 1024), 2)
            peak_scratch_mib = max(peak_scratch_mib, disk_mib)
            if disk_mib >= MAX_SCRATCH_MIB:
                raise RuntimeError(f"scratch footprint {disk_mib} MiB exceeded {MAX_SCRATCH_MIB} MiB")

            phase_records.append(
                {
                    "suite": f"polyglot_{exec_mode}"
                    if per_worker_jobs is None
                    else f"polyglot_jobs{per_worker_jobs}",
                    "binary": binary_label,
                    "exec_mode": exec_mode,
                    "arm": arm,
                    "workers": workers,
                    "per_worker_jobs": per_worker_jobs,
                    "machine_jobs": machine_jobs if arm == "shared-budget" else None,
                    "trial": trial,
                    "phase": phase_name,
                    "wall_s": round(t_end - t_start, 4),
                    "cpu_user_s": round(ru_after.ru_utime - ru_before.ru_utime, 4),
                    "cpu_sys_s": round(ru_after.ru_stime - ru_before.ru_stime, 4),
                    "cpu_total_s": round(
                        (ru_after.ru_utime + ru_after.ru_stime)
                        - (ru_before.ru_utime + ru_before.ru_stime),
                        4,
                    ),
                    "peak_rss_mib": peak_rss_mib,
                    "disk_logical_mib": disk_mib,
                    "worker_p50_s": round(percentile(durations, 50), 4),
                    "worker_max_s": round(max(durations), 4),
                    "jains_fairness": round(jains_fairness(durations), 4),
                    "executed": sum(r["executed"] for r in agent_recs),
                    "local_hits": sum(r["local_hits"] for r in agent_recs),
                    "skipped": sum(r["skipped"] for r in agent_recs),
                    "oracle_passed": sum(1 for r in agent_recs if r["oracle_ok"]),
                    "oracle_total": len(agent_recs),
                    "oracle_failures": sum(1 for r in agent_recs if not r["oracle_ok"]),
                    "contaminations": sum(1 for r in agent_recs if r["contamination"]),
                    "resource_leaks": leaks,
                    "host_load1": round(load1, 2),
                    "host_memory_pressure": pressure,
                    "action_exec_counts": action_exec_breakdown,
                }
            )

    return phase_records, peak_scratch_mib


def setup_cargo_and_checks_workspace(ws_dir: Path, tag: str) -> None:
    """Create a realistic offline multi-crate Cargo workspace + deterministic & non-cacheable checks."""
    (ws_dir / "crates" / "math" / "src").mkdir(parents=True, exist_ok=True)
    (ws_dir / "crates" / "fmtlib" / "src").mkdir(parents=True, exist_ok=True)
    (ws_dir / "crates" / "app" / "src").mkdir(parents=True, exist_ok=True)
    (ws_dir / "crates" / "app" / "tests").mkdir(parents=True, exist_ok=True)

    (ws_dir / "Cargo.toml").write_text(
        '[workspace]\nmembers = ["crates/math", "crates/fmtlib", "crates/app"]\nresolver = "2"\n',
        encoding="utf-8",
    )
    (ws_dir / "crates" / "math" / "Cargo.toml").write_text(
        '[package]\nname = "np-math"\nversion = "0.1.0"\nedition = "2021"\n',
        encoding="utf-8",
    )
    (ws_dir / "crates" / "math" / "src" / "lib.rs").write_text(
        f"""/// Adds two values.
/// ```
/// assert_eq!(np_math::compute(3, 4), 19);
/// ```
pub fn compute(a: i64, b: i64) -> i64 {{ a * a + b * 2 + 2 }}
pub const TAG: &str = "{tag}";

#[cfg(test)]
mod tests {{
    use super::*;
    #[test]
    fn unit_compute() {{ assert_eq!(compute(3, 4), 19); }}
}}
""",
        encoding="utf-8",
    )
    (ws_dir / "crates" / "fmtlib" / "Cargo.toml").write_text(
        '[package]\nname = "np-fmtlib"\nversion = "0.1.0"\nedition = "2021"\n'
        '[dependencies]\nnp-math = { path = "../math" }\n',
        encoding="utf-8",
    )
    (ws_dir / "crates" / "fmtlib" / "src" / "lib.rs").write_text(
        """pub fn render(a: i64, b: i64) -> String {
    format!("tag={} val={}", np_math::TAG, np_math::compute(a, b))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unit_render() { assert!(render(3, 4).ends_with("val=19")); }
}
""",
        encoding="utf-8",
    )
    (ws_dir / "crates" / "app" / "Cargo.toml").write_text(
        '[package]\nname = "np-app"\nversion = "0.1.0"\nedition = "2021"\n'
        '[dependencies]\nnp-fmtlib = { path = "../fmtlib" }\n',
        encoding="utf-8",
    )
    (ws_dir / "crates" / "app" / "src" / "main.rs").write_text(
        """fn main() {
    println!("{}", np_fmtlib::render(3, 4));
}

#[cfg(test)]
mod tests {
    #[test]
    fn bin_smoke() { assert!(np_fmtlib::render(3, 4).contains("val=19")); }
}
""",
        encoding="utf-8",
    )
    (ws_dir / "crates" / "app" / "tests" / "integration.rs").write_text(
        """#[test]
fn integration_render() {
    assert!(np_fmtlib::render(5, 6).ends_with("val=39"));
}
""",
        encoding="utf-8",
    )
    (ws_dir / "Cargo.lock").write_text(
        """# This file is automatically @generated by Cargo.
version = 4

[[package]]
name = "np-app"
version = "0.1.0"
dependencies = [
 "np-fmtlib",
]

[[package]]
name = "np-fmtlib"
version = "0.1.0"
dependencies = [
 "np-math",
]

[[package]]
name = "np-math"
version = "0.1.0"
""",
        encoding="utf-8",
    )
    (ws_dir / "BUILD").write_text(
        f"""cargo_workspace(name = "ws")

command_test(
    name = "check_bin_output",
    deps = ["//:ws[bin:np-app]"],
    cmd = "sleep 0.12 && ./np-app | grep -F 'tag={tag} val=19' > /dev/null",
    deterministic = True,
)

command_test(
    name = "check_manifest_lint",
    srcs = ["Cargo.toml", "Cargo.lock"],
    cmd = "sleep 0.12 && grep -F 'np-fmtlib' Cargo.lock > /dev/null",
    deterministic = True,
)

command_test(
    name = "check_policy_a",
    srcs = ["crates/math/src/lib.rs"],
    cmd = "sleep 0.12 && grep -F 'pub fn compute' crates/math/src/lib.rs > /dev/null",
    deterministic = True,
)

command_test(
    name = "check_policy_b",
    srcs = ["crates/fmtlib/src/lib.rs"],
    cmd = "sleep 0.12 && grep -F 'pub fn render' crates/fmtlib/src/lib.rs > /dev/null",
    deterministic = True,
)

command_test(
    name = "noncacheable_control",
    srcs = ["Cargo.toml"],
    cmd = "grep -F 'workspace' Cargo.toml > /dev/null",
    deterministic = False,
)
""",
        encoding="utf-8",
    )


def run_cargo_and_checks_round(
    binary: Path,
    binary_label: str,
    exec_mode: str,
    workers: int,
    machine_jobs: int | None,
    trial: int,
    scratch_parent: Path,
) -> tuple[dict[str, Any], float]:
    """Run multi-crate Cargo + deterministic/noncacheable command_test workload."""
    if workers > MAX_WORKERS:
        raise ValueError(f"workers={workers} exceeds limit {MAX_WORKERS}")
    tag = f"t{trial}-{exec_mode}"
    expected_out = f"tag={tag} val=19"

    with tempfile.TemporaryDirectory(
        prefix=f"np-cargo-{binary_label}-{exec_mode}-w{workers}-t{trial}-",
        dir=scratch_parent,
    ) as td:
        root = Path(td).resolve()
        env = base_clean_env(root / "xdg")
        shared_store = root / "shared-store"
        workspaces = [root / f"ws-{i}" for i in range(workers)]
        for ws in workspaces:
            setup_cargo_and_checks_workspace(ws, tag)

        barrier = threading.Barrier(workers + 1, timeout=60)

        def run_one(i: int) -> tuple[float, dict[str, Any], dict[str, Any]]:
            ws = workspaces[i]
            bin_out = root / f"np-app-{i}"
            agent_env = dict(env, ANNEAL_STORE_DIR=str(shared_store))
            cmd = [str(binary), "--exec-mode", exec_mode, "--debug-info", "none"]
            if machine_jobs:
                cmd += ["--machine-jobs", str(machine_jobs)]
            cmd += ["test", "//...", "--json"]
            barrier.wait()
            t0 = time.monotonic()
            p = subprocess.run(
                cmd,
                cwd=ws,
                env=agent_env,
                capture_output=True,
                text=True,
                timeout=240,
            )
            t1 = time.monotonic()
            errors: list[str] = []
            report: dict[str, Any] = {}
            if p.returncode != 0:
                errors.append(f"exit {p.returncode}: {(p.stdout + p.stderr)[-300:]}")
            elif p.stdout.strip().startswith("{"):
                report = json.loads(p.stdout)
            else:
                errors.append("missing JSON report")

            bin_sha: str | None = None
            if p.returncode == 0:
                exp = subprocess.run(
                    [
                        str(binary),
                        "--exec-mode",
                        exec_mode,
                        "--debug-info",
                        "none",
                        "build",
                        "//:ws[bin:np-app]",
                        "--out",
                        str(bin_out),
                        "--json",
                    ],
                    cwd=ws,
                    env=agent_env,
                    capture_output=True,
                    text=True,
                    timeout=60,
                )
                if exp.returncode != 0:
                    errors.append(f"bin export failed: {exp.stderr[-200:]}")
                else:
                    bin_out.chmod(0o700)
                    bin_sha = file_sha256(bin_out)
                    run_bin = subprocess.run(
                        [str(bin_out)], capture_output=True, text=True, timeout=15
                    )
                    if run_bin.returncode != 0 or run_bin.stdout.strip() != expected_out:
                        errors.append(
                            f"binary output mismatch: rc={run_bin.returncode} out={run_bin.stdout!r}"
                        )
                    bin_out.unlink(missing_ok=True)

            summary = report.get("summary", {})
            return (
                t1,
                {
                    "agent_id": i,
                    "duration_s": round(t1 - t0, 4),
                    "executed": int(summary.get("executed", 0)),
                    "local_hits": int(summary.get("local_hits", 0)),
                    "oracle_ok": len(errors) == 0,
                    "bin_sha256": bin_sha,
                    "errors": errors,
                },
                report,
            )

        sampler = RssSampler(os.getpid())
        sampler.start()
        with ThreadPoolExecutor(max_workers=workers) as pool:
            futs = [pool.submit(run_one, i) for i in range(workers)]
            ru_before = resource.getrusage(resource.RUSAGE_CHILDREN)
            t_start = time.monotonic()
            barrier.wait()
            outcomes = [f.result() for f in futs]
            t_end = max(end_ts for end_ts, _, _ in outcomes)
            ru_after = resource.getrusage(resource.RUSAGE_CHILDREN)
        peak_rss_mib = sampler.stop()

        agent_recs = [r for _, r, _ in outcomes]
        reports = [rep for _, _, rep in outcomes]
        action_execs: dict[str, int] = {}
        for rep in reports:
            for act in rep.get("actions", []):
                name = act.get("action", "")
                if act.get("cache") != "local":
                    action_execs[name] = action_execs.get(name, 0) + 1

        # Verify byte-identical binary across all workspaces AND NonCacheable control ran N times
        uniq_bins = {r["bin_sha256"] for r in agent_recs if r["bin_sha256"]}
        if len(uniq_bins) != 1:
            agent_recs[0]["errors"].append(f"expected 1 unique binary sha, got {len(uniq_bins)}")
            agent_recs[0]["oracle_ok"] = False
        noncache_runs = action_execs.get("command_test //:noncacheable_control", 0)
        if noncache_runs != workers:
            agent_recs[0]["errors"].append(
                f"noncacheable_control ran {noncache_runs} times, expected {workers}"
            )
            agent_recs[0]["oracle_ok"] = False

        leaks, pressure = check_resource_leaks(binary, shared_store, workspaces[0], env)
        disk_mib = round(dir_size_bytes(root) / (1024 * 1024), 2)
        if disk_mib >= MAX_SCRATCH_MIB:
            raise RuntimeError(f"scratch footprint {disk_mib} MiB exceeded {MAX_SCRATCH_MIB} MiB")

        durations = [r["duration_s"] for r in agent_recs]
        load1, _, _ = os.getloadavg()
        record = {
            "suite": f"cargo_and_checks_{exec_mode}",
            "binary": binary_label,
            "exec_mode": exec_mode,
            "arm": "shared-budget" if machine_jobs else "shared",
            "workers": workers,
            "machine_jobs": machine_jobs,
            "trial": trial,
            "wall_s": round(t_end - t_start, 4),
            "cpu_user_s": round(ru_after.ru_utime - ru_before.ru_utime, 4),
            "cpu_sys_s": round(ru_after.ru_stime - ru_before.ru_stime, 4),
            "cpu_total_s": round(
                (ru_after.ru_utime + ru_after.ru_stime)
                - (ru_before.ru_utime + ru_before.ru_stime),
                4,
            ),
            "peak_rss_mib": peak_rss_mib,
            "disk_logical_mib": disk_mib,
            "worker_p50_s": round(percentile(durations, 50), 4),
            "worker_max_s": round(max(durations), 4),
            "jains_fairness": round(jains_fairness(durations), 4),
            "executed": sum(r["executed"] for r in agent_recs),
            "local_hits": sum(r["local_hits"] for r in agent_recs),
            "deterministic_executed": sum(
                cnt
                for name, cnt in action_execs.items()
                if name != "command_test //:noncacheable_control"
            ),
            "noncacheable_executed": noncache_runs,
            "oracle_passed": sum(1 for r in agent_recs if r["oracle_ok"]),
            "oracle_total": len(agent_recs),
            "oracle_failures": sum(1 for r in agent_recs if not r["oracle_ok"]),
            "resource_leaks": leaks,
            "host_load1": round(load1, 2),
            "host_memory_pressure": pressure,
            "action_exec_counts": action_execs,
        }
        return record, disk_mib


def summarize_polyglot_sessions(records: list[dict[str, Any]]) -> list[dict[str, Any]]:
    grouped: dict[tuple[str, str, str, int, int | None], list[dict[str, Any]]] = {}
    for rec in records:
        key = (
            rec["suite"],
            rec["binary"],
            rec["arm"],
            rec["workers"],
            rec.get("per_worker_jobs"),
        )
        grouped.setdefault(key, []).append(rec)

    out: list[dict[str, Any]] = []
    for (suite, binary, arm, workers, jobs), recs in sorted(
        grouped.items(), key=lambda kv: (kv[0][0], kv[0][3], kv[0][2], str(kv[0][4]), kv[0][1])
    ):
        by_trial: dict[int, list[dict[str, Any]]] = {}
        cold_recs: list[dict[str, Any]] = []
        for r in recs:
            by_trial.setdefault(r["trial"], []).append(r)
            if r["phase"] == "cold_onboard":
                cold_recs.append(r)
        totals = [
            {
                "wall_s": sum(x["wall_s"] for x in trecs),
                "cpu_s": sum(x["cpu_total_s"] for x in trecs),
                "sys_s": sum(x["cpu_sys_s"] for x in trecs),
                "rss_mib": max(x["peak_rss_mib"] for x in trecs),
                "disk_mib": max(x["disk_logical_mib"] for x in trecs),
                "executed": sum(x["executed"] for x in trecs),
                "local_hits": sum(x["local_hits"] for x in trecs),
            }
            for trecs in by_trial.values()
        ]
        out.append(
            {
                "suite": suite,
                "binary": binary,
                "arm": arm,
                "workers": workers,
                "per_worker_jobs": jobs,
                "trials": len(by_trial),
                "median_total_wall_s": round(statistics.median(t["wall_s"] for t in totals), 3),
                "median_total_cpu_s": round(statistics.median(t["cpu_s"] for t in totals), 3),
                "median_total_sys_s": round(statistics.median(t["sys_s"] for t in totals), 3),
                "median_peak_rss_mib": round(statistics.median(t["rss_mib"] for t in totals), 1),
                "median_peak_disk_mib": round(statistics.median(t["disk_mib"] for t in totals), 1),
                "median_total_executed": round(
                    statistics.median(t["executed"] for t in totals), 1
                ),
                "median_total_local_hits": round(
                    statistics.median(t["local_hits"] for t in totals), 1
                ),
                "median_cold_wall_s": round(
                    statistics.median(r["wall_s"] for r in cold_recs), 3
                )
                if cold_recs
                else None,
                "median_cold_executed": round(
                    statistics.median(r["executed"] for r in cold_recs), 1
                )
                if cold_recs
                else None,
                "oracle_failures": sum(r["oracle_failures"] for r in recs),
                "contaminations": sum(r["contaminations"] for r in recs),
                "resource_leaks": sum(max(0, r["resource_leaks"]) for r in recs),
            }
        )
    return out


def summarize_cargo_rounds(records: list[dict[str, Any]]) -> list[dict[str, Any]]:
    grouped: dict[tuple[str, str, str, int], list[dict[str, Any]]] = {}
    for rec in records:
        grouped.setdefault(
            (rec["suite"], rec["binary"], rec["arm"], rec["workers"]), []
        ).append(rec)

    out: list[dict[str, Any]] = []
    for (suite, binary, arm, workers), recs in sorted(
        grouped.items(), key=lambda kv: (kv[0][0], kv[0][3], kv[0][2], kv[0][1])
    ):
        out.append(
            {
                "suite": suite,
                "binary": binary,
                "arm": arm,
                "workers": workers,
                "trials": len(recs),
                "median_wall_s": round(statistics.median(r["wall_s"] for r in recs), 3),
                "median_cpu_s": round(statistics.median(r["cpu_total_s"] for r in recs), 3),
                "median_peak_rss_mib": round(
                    statistics.median(r["peak_rss_mib"] for r in recs), 1
                ),
                "median_disk_mib": round(
                    statistics.median(r["disk_logical_mib"] for r in recs), 1
                ),
                "median_executed": round(statistics.median(r["executed"] for r in recs), 1),
                "median_det_executed": round(
                    statistics.median(r["deterministic_executed"] for r in recs), 1
                ),
                "median_noncache_executed": round(
                    statistics.median(r["noncacheable_executed"] for r in recs), 1
                ),
                "median_local_hits": round(
                    statistics.median(r["local_hits"] for r in recs), 1
                ),
                "oracle_failures": sum(r["oracle_failures"] for r in recs),
                "resource_leaks": sum(max(0, r["resource_leaks"]) for r in recs),
            }
        )
    return out


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--before", type=Path, default=Path("target/next/before/anneal"))
    ap.add_argument("--after", type=Path, default=Path("target/debug/anneal"))
    ap.add_argument("--workers", default="4,6", help="Comma-separated worker counts (<=6)")
    ap.add_argument("--trials", type=int, default=2)
    ap.add_argument("--machine-jobs", type=int, default=4)
    ap.add_argument(
        "--suites",
        default="polyglot_hermetic,polyglot_incremental,polyglot_bounded_jobs,cargo_and_checks",
    )
    ap.add_argument("--scratch-dir", type=Path, default=Path("target/next/parallel"))
    ap.add_argument("--json-out", type=Path, required=True)
    ap.add_argument("--jsonl-out", type=Path, required=True)
    args = ap.parse_args(argv)

    before_bin = args.before.resolve()
    after_bin = args.after.resolve()
    for p in (before_bin, after_bin):
        if not p.is_file():
            raise SystemExit(f"binary not found: {p}")

    worker_counts = [int(x.strip()) for x in args.workers.split(",") if x.strip()]
    if any(w < 1 or w > MAX_WORKERS for w in worker_counts):
        raise SystemExit(f"worker counts must be in 1..={MAX_WORKERS}: {worker_counts}")

    suites = {s.strip() for s in args.suites.split(",") if s.strip()}
    scratch = args.scratch_dir.resolve()
    scratch.mkdir(parents=True, exist_ok=True)
    baseline_sources = snapshot_baseline_sources(EXAMPLE_POLYGLOT)

    poly_records: list[dict[str, Any]] = []
    cargo_records: list[dict[str, Any]] = []
    peak_scratch_mib = 0.0

    args.jsonl_out.parent.mkdir(parents=True, exist_ok=True)
    args.json_out.parent.mkdir(parents=True, exist_ok=True)

    try:
        with args.jsonl_out.open("w", encoding="utf-8") as jlog:
            def log_records(rows: list[dict[str, Any]]) -> None:
                for row in rows:
                    jlog.write(json.dumps(row) + "\n")
                jlog.flush()

            for trial in range(1, args.trials + 1):
                order = (
                    [("before", before_bin), ("after", after_bin)]
                    if trial % 2 == 1
                    else [("after", after_bin), ("before", before_bin)]
                )

                if "polyglot_hermetic" in suites:
                    for w in worker_counts:
                        for arm in ("shared", "shared-budget"):
                            for label, binary in order:
                                rows, peak = run_polyglot_session(
                                    binary=binary,
                                    binary_label=label,
                                    exec_mode="hermetic",
                                    arm=arm,
                                    workers=w,
                                    trial=trial,
                                    machine_jobs=args.machine_jobs,
                                    per_worker_jobs=None,
                                    phases_filter=None,
                                    scratch_parent=scratch,
                                    baseline_sources=baseline_sources,
                                )
                                peak_scratch_mib = max(peak_scratch_mib, peak)
                                poly_records.extend(rows)
                                log_records(rows)
                                cold = next(r for r in rows if r["phase"] == "cold_onboard")
                                tot_w = sum(r["wall_s"] for r in rows)
                                tot_e = sum(r["executed"] for r in rows)
                                fail = sum(r["oracle_failures"] for r in rows)
                                print(
                                    f"[polyglot_hermetic t{trial} w{w} {arm:13s} {label:6s}] "
                                    f"total={tot_w:5.2f}s exec={tot_e:3d} "
                                    f"cold={cold['wall_s']:5.2f}s(exec={cold['executed']:2d}) fail={fail}",
                                    flush=True,
                                )

                if "polyglot_incremental" in suites:
                    inc_phases = {
                        "cold_onboard",
                        "noop_reverify",
                        "mixed_edits",
                        "peer_reuse_handoff",
                    }
                    for w in worker_counts:
                        for arm in ("shared", "shared-budget"):
                            for label, binary in order:
                                rows, peak = run_polyglot_session(
                                    binary=binary,
                                    binary_label=label,
                                    exec_mode="incremental",
                                    arm=arm,
                                    workers=w,
                                    trial=trial,
                                    machine_jobs=args.machine_jobs,
                                    per_worker_jobs=None,
                                    phases_filter=inc_phases,
                                    scratch_parent=scratch,
                                    baseline_sources=baseline_sources,
                                )
                                peak_scratch_mib = max(peak_scratch_mib, peak)
                                poly_records.extend(rows)
                                log_records(rows)
                                cold = next(r for r in rows if r["phase"] == "cold_onboard")
                                tot_w = sum(r["wall_s"] for r in rows)
                                tot_e = sum(r["executed"] for r in rows)
                                fail = sum(r["oracle_failures"] for r in rows)
                                print(
                                    f"[polyglot_inc      t{trial} w{w} {arm:13s} {label:6s}] "
                                    f"total={tot_w:5.2f}s exec={tot_e:3d} "
                                    f"cold={cold['wall_s']:5.2f}s(exec={cold['executed']:2d}) fail={fail}",
                                    flush=True,
                                )

                if "polyglot_bounded_jobs" in suites:
                    for jobs in (1, 2):
                        for arm in ("shared", "shared-budget"):
                            for label, binary in order:
                                rows, peak = run_polyglot_session(
                                    binary=binary,
                                    binary_label=label,
                                    exec_mode="hermetic",
                                    arm=arm,
                                    workers=min(4, max(worker_counts)),
                                    trial=trial,
                                    machine_jobs=args.machine_jobs,
                                    per_worker_jobs=jobs,
                                    phases_filter={"cold_onboard"},
                                    scratch_parent=scratch,
                                    baseline_sources=baseline_sources,
                                )
                                peak_scratch_mib = max(peak_scratch_mib, peak)
                                poly_records.extend(rows)
                                log_records(rows)
                                cold = rows[0]
                                print(
                                    f"[polyglot_jobs{jobs}    t{trial} w{cold['workers']} {arm:13s} {label:6s}] "
                                    f"cold={cold['wall_s']:5.2f}s(exec={cold['executed']:2d}) fail={cold['oracle_failures']}",
                                    flush=True,
                                )

                if "cargo_and_checks" in suites:
                    for exec_mode in ("hermetic", "incremental"):
                        for w in worker_counts:
                            for mjobs in (None, args.machine_jobs):
                                for label, binary in order:
                                    rec, peak = run_cargo_and_checks_round(
                                        binary=binary,
                                        binary_label=label,
                                        exec_mode=exec_mode,
                                        workers=w,
                                        machine_jobs=mjobs,
                                        trial=trial,
                                        scratch_parent=scratch,
                                    )
                                    peak_scratch_mib = max(peak_scratch_mib, peak)
                                    cargo_records.append(rec)
                                    log_records([rec])
                                    print(
                                        f"[cargo_checks {exec_mode:11s} t{trial} w{w} {rec['arm']:13s} {label:6s}] "
                                        f"wall={rec['wall_s']:5.2f}s det_exec={rec['deterministic_executed']:2d} "
                                        f"noncache={rec['noncacheable_executed']} fail={rec['oracle_failures']}",
                                        flush=True,
                                    )
    finally:
        if scratch.exists():
            shutil.rmtree(scratch, ignore_errors=True)

    summary = {
        "meta": {
            "platform": platform.platform(),
            "cpus": os.cpu_count(),
            "before_binary": str(before_bin),
            "before_sha256": file_sha256(before_bin),
            "after_binary": str(after_bin),
            "after_sha256": file_sha256(after_bin),
            "workers": worker_counts,
            "trials": args.trials,
            "machine_jobs": args.machine_jobs,
            "peak_scratch_mib": round(peak_scratch_mib, 2),
            "scratch_limit_mib": MAX_SCRATCH_MIB,
        },
        "polyglot_summary": summarize_polyglot_sessions(poly_records),
        "cargo_and_checks_summary": summarize_cargo_rounds(cargo_records),
    }
    args.json_out.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")

    total_failures = sum(r["oracle_failures"] for r in poly_records) + sum(
        r["oracle_failures"] for r in cargo_records
    )
    total_leaks = sum(max(0, r["resource_leaks"]) for r in poly_records) + sum(
        max(0, r["resource_leaks"]) for r in cargo_records
    )
    print(
        f"DONE peak_scratch={peak_scratch_mib:.1f} MiB oracle_failures={total_failures} resource_leaks={total_leaks}",
        flush=True,
    )
    return 0 if (total_failures == 0 and total_leaks == 0) else 1


if __name__ == "__main__":
    raise SystemExit(main())
