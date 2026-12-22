#!/usr/bin/env python3
"""Multi-agent productivity replay harness comparing native, Anneal private, and Anneal shared.

Runs two offline benchmark suites against a real Anneal CLI binary:
1. `polyglot`: 7-phase simultaneous multi-agent development workflow on `examples/polyglot`
   (cold onboarding, noop re-verification, heterogeneous mixed edits with early-cutoff,
   cross-agent peer reuse/handoff, simultaneous failure injection, fix & recovery, and
   baseline restoration) with independent end-to-end correctness oracles.
2. `wide_dag`: Multi-worktree shared cold DAG contention benchmark measuring equal-priority
   action scheduling efficiency when independent workspaces share a store under bounded
   per-workspace `--jobs` and machine-wide `--machine-jobs`.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import platform
import resource
import shutil
import statistics
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parents[1]
EXAMPLE_POLYGLOT = REPO_ROOT / "examples" / "polyglot"

if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from oracles import (  # noqa: E402
    OracleVerdict,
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

STRIP_ENV_PREFIXES = ("ANNEAL_", "CARGO_", "RUSTC_", "GIT_")
STRIP_ENV_EXACT = {"CI", "RUSTFLAGS", "RUSTDOCFLAGS"}


def percentile(values: list[float], p: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    if len(ordered) == 1:
        return ordered[0]
    rank = (p / 100.0) * (len(ordered) - 1)
    lo = int(math.floor(rank))
    hi = int(math.ceil(rank))
    if lo == hi:
        return ordered[lo]
    return ordered[lo] + (ordered[hi] - ordered[lo]) * (rank - lo)


def jains_fairness(values: list[float]) -> float:
    if not values:
        return 1.0
    s = sum(values)
    sq = sum(v * v for v in values)
    if sq == 0.0:
        return 1.0
    return (s * s) / (len(values) * sq)


def dir_size_bytes(path: Path) -> int:
    if not path.exists():
        return 0
    total = 0
    for root, _dirs, files in os.walk(path, followlinks=False):
        for name in files:
            fp = Path(root) / name
            try:
                st = fp.lstat()
                if not os.path.islink(fp):
                    total += st.st_size
            except OSError:
                pass
    return total


def base_clean_env(xdg_root: Path) -> dict[str, str]:
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(STRIP_ENV_PREFIXES) and k not in STRIP_ENV_EXACT
    }
    manifest = os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST")
    if manifest:
        env["ANNEAL_TOOLCHAIN_MANIFEST"] = manifest
    else:
        env["ANNEAL_HOST_TOOLCHAINS"] = "1"
    env["XDG_CONFIG_HOME"] = str(xdg_root)
    return env


class RssSampler:
    """Lightweight background sampler of descendant RSS (KiB -> MiB) via `ps`."""

    def __init__(self, root_pid: int, interval_s: float = 0.08) -> None:
        self.root_pid = root_pid
        self.interval_s = interval_s
        self.peak_kib = 0
        self.samples = 0
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, daemon=True)

    def start(self) -> None:
        self._thread.start()

    def stop(self) -> float:
        self._stop.set()
        self._thread.join(timeout=2.0)
        return round(self.peak_kib / 1024.0, 2)

    def _run(self) -> None:
        while not self._stop.is_set():
            kib = self._sample_once()
            if kib > self.peak_kib:
                self.peak_kib = kib
            self.samples += 1
            self._stop.wait(self.interval_s)

    def _sample_once(self) -> int:
        try:
            out = subprocess.check_output(
                ["ps", "-eo", "pid=,ppid=,rss="],
                text=True,
                stderr=subprocess.DEVNULL,
                timeout=2,
            )
        except Exception:
            return 0
        children: dict[int, list[int]] = {}
        rss_by_pid: dict[int, int] = {}
        for line in out.splitlines():
            parts = line.split()
            if len(parts) != 3:
                continue
            try:
                pid, ppid, rss = int(parts[0]), int(parts[1]), int(parts[2])
            except ValueError:
                continue
            children.setdefault(ppid, []).append(pid)
            rss_by_pid[pid] = rss
        total = 0
        stack = list(children.get(self.root_pid, []))
        seen: set[int] = {self.root_pid}
        while stack:
            p = stack.pop()
            if p in seen:
                continue
            seen.add(p)
            total += rss_by_pid.get(p, 0)
            stack.extend(children.get(p, []))
        return total


def _write_bytes_if_changed(path: Path, payload: bytes) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    if path.exists() and path.read_bytes() == payload:
        return
    path.write_bytes(payload)


def run_native_polyglot_workspace(
    ws_dir: Path,
    out_archive: Path,
    env: dict[str, str],
    cargo_jobs: int = 2,
) -> tuple[int, str]:
    """Run the full native polyglot pipeline (nickel -> cargo test+build -> ts-export -> pnpm -> tar -> smoke)."""
    logs: list[str] = []

    def run_cmd(cmd: list[str], cwd: Path) -> tuple[int, str]:
        p = subprocess.run(
            cmd,
            cwd=cwd,
            env=env,
            capture_output=True,
            text=True,
            timeout=180,
        )
        combined = (p.stdout or "") + (p.stderr or "")
        return p.returncode, combined

    # 1. Nickel export + config_check
    rc, out = run_cmd(["nickel", "export", "--format", "json", "config/app.ncl"], ws_dir)
    if rc != 0:
        return rc, f"[nickel] {out}"
    cfg_bytes = out.encode("utf-8")
    for req in ('"service_name"', '"api_version"', '"port"'):
        if req not in out:
            return 1, f"[config_check] missing {req} in app.json"
    _write_bytes_if_changed(ws_dir / "api/crates/core/generated/app.json", cfg_bytes)
    _write_bytes_if_changed(ws_dir / "web/packages/app/generated/app-config.json", cfg_bytes)

    # 2. Cargo test (unit + doc + integration) & build binaries
    rc, out = run_cmd(
        [
            "cargo",
            "test",
            "--manifest-path",
            "api/Cargo.toml",
            "--offline",
            "--locked",
            f"-j{cargo_jobs}",
        ],
        ws_dir,
    )
    logs.append(out)
    if rc != 0:
        return rc, "\n".join(logs)

    rc, out = run_cmd(
        [
            "cargo",
            "build",
            "--manifest-path",
            "api/Cargo.toml",
            "--offline",
            "--locked",
            f"-j{cargo_jobs}",
            "--bins",
        ],
        ws_dir,
    )
    logs.append(out)
    if rc != 0:
        return rc, "\n".join(logs)

    # 3. Export TypeScript definitions (content-preserving write for fair native early-cutoff)
    rc, out = run_cmd([str(ws_dir / "api/target/debug/ts-export")], ws_dir)
    if rc != 0:
        logs.append(out)
        return rc, "\n".join(logs)
    ts_bytes = out.encode("utf-8")
    _write_bytes_if_changed(ws_dir / "web/packages/client/generated/api-types.ts", ts_bytes)

    # 4. Web workspace install (once), test, build
    web_dir = ws_dir / "web"
    if not (web_dir / "node_modules").exists():
        rc, out = run_cmd(
            ["pnpm", "install", "--offline", "--frozen-lockfile", "--silent"],
            web_dir,
        )
        logs.append(out)
        if rc != 0:
            return rc, "\n".join(logs)

    rc, out = run_cmd(["pnpm", "run", "test"], web_dir)
    logs.append(out)
    if rc != 0:
        return rc, "\n".join(logs)

    rc, out = run_cmd(["pnpm", "run", "build"], web_dir)
    logs.append(out)
    if rc != 0:
        return rc, "\n".join(logs)

    # 5. Package release bundle (matching //release:bundle layout)
    out_archive.parent.mkdir(parents=True, exist_ok=True)
    with tarfile.open(out_archive, "w:gz") as tar:
        entries = [
            (ws_dir / "api/target/debug/api-server", "polyglot-release/bin/api-server", 0o755),
            (ws_dir / "web/dist/manifest.json", "polyglot-release/share/web/manifest.json", 0o644),
            (ws_dir / "web/dist/index.html", "polyglot-release/share/web/index.html", 0o644),
            (ws_dir / "api/crates/core/generated/app.json", "polyglot-release/etc/app.json", 0o644),
            (
                ws_dir / "web/packages/client/generated/api-types.ts",
                "polyglot-release/types/api-types.ts",
                0o644,
            ),
        ]
        for src, arcname, mode in entries:
            ti = tar.gettarinfo(str(src), arcname=arcname)
            ti.mode = mode
            ti.mtime = 0
            ti.uid = 0
            ti.gid = 0
            ti.uname = ""
            ti.gname = ""
            with src.open("rb") as fh:
                tar.addfile(ti, fh)

    # 6. Native release smoke check (equivalent to //release:smoke)
    rc, out = run_cmd([str(ws_dir / "api/target/debug/api-server"), "--health"], ws_dir)
    logs.append(out)
    if rc != 0 or '"service_name":"anneal-polyglot-demo"' not in out:
        return 1, "\n".join(logs)

    return 0, "\n".join(logs)


def inspect_resources(binary: Path, store_dir: Path, ws_dir: Path, env: dict[str, str]) -> dict[str, Any]:
    local_env = dict(env, ANNEAL_STORE_DIR=str(store_dir))
    p = subprocess.run(
        [str(binary), "resources", "--json"],
        cwd=ws_dir,
        env=local_env,
        capture_output=True,
        text=True,
        timeout=30,
    )
    if p.returncode != 0:
        return {"ok": False, "stderr": p.stderr.strip()[:300]}
    return json.loads(p.stdout)


@dataclass
class AgentPhaseRecord:
    agent_id: int
    edit_kind: str
    should_pass: bool
    exit_code: int
    duration_s: float
    executed: int
    local_hits: int
    skipped: int
    rustc_hits: int
    rustc_misses: int
    rustc_peer_reuses: int
    oracle_ok: bool
    contamination: bool
    archive_sha256: str | None
    errors: list[str]


def run_polyglot_arm(
    binary: Path,
    arm: str,
    workers: int,
    trial: int,
    machine_jobs: int | None,
    scratch_parent: Path,
    baseline_sources: dict[str, str],
) -> list[dict[str, Any]]:
    """Run all 7 phases of the polyglot development benchmark for one arm (`native`, `private`, `shared`, `shared-budget`)."""
    plan = build_polyglot_dev_plan(workers)
    phase_records: list[dict[str, Any]] = []

    with tempfile.TemporaryDirectory(
        prefix=f"field-poly-{arm}-w{workers}-t{trial}-",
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
            # Apply workspace mutations before starting the phase timer
            for spec in specs:
                apply_task_to_workspace(trees[spec.agent_id], baseline_sources, spec)

            barrier = threading.Barrier(workers + 1, timeout=60)
            outs_dir = root / "oracle-out" / phase_name
            outs_dir.mkdir(parents=True, exist_ok=True)

            def run_agent(spec: AgentTaskSpec) -> tuple[float, AgentPhaseRecord]:
                i = spec.agent_id
                ws = trees[i]
                archive = outs_dir / f"agent-{i}.tar.gz"

                if arm == "native":
                    agent_env = dict(env)
                    barrier.wait()
                    t0 = time.monotonic()
                    rc, combined = run_native_polyglot_workspace(ws, archive, agent_env, cargo_jobs=2)
                    t1 = time.monotonic()
                    report: dict[str, Any] = {}
                    executed = hits = skipped = r_hits = r_misses = r_peer = 0
                else:
                    store_arg = str(shared_store) if arm.startswith("shared") else "local"
                    agent_env = dict(env, ANNEAL_STORE_DIR=store_arg)
                    cmd = [str(binary), "--debug-info", "none"]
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
                    report = {}
                    if p.stdout.strip().startswith("{"):
                        try:
                            report = json.loads(p.stdout)
                        except json.JSONDecodeError:
                            report = {}
                    summary = report.get("summary", {})
                    rustc = report.get("rustc", {})
                    executed = int(summary.get("executed", 0))
                    hits = int(summary.get("local_hits", 0))
                    skipped = int(summary.get("skipped", 0))
                    r_hits = int(rustc.get("hits", 0))
                    r_misses = int(rustc.get("misses", 0))
                    r_peer = int(rustc.get("peer_reuses", 0))

                # End-to-end oracle verification (outside the timed phase window)
                errors: list[str] = []
                contamination = False
                archive_sha: str | None = None

                if spec.should_pass:
                    if rc != 0:
                        errors.append(f"expected exit 0, got {rc}: {combined[-400:]}")
                    if arm != "native":
                        if report:
                            errors.extend(verify_anneal_action_invariants(arm, spec, report))
                        else:
                            errors.append("missing JSON report from anneal test")
                        # Materialize release bundle from cache for independent oracle check
                        if rc == 0:
                            exp_cmd = [
                                str(binary),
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
                                        f"bundle export unexpectedly executed actions: {exp_rep.get('summary')}"
                                    )
                    if rc == 0:
                        verdict: OracleVerdict = verify_release_bundle(archive, spec)
                        archive_sha = verdict.archive_sha256
                        errors.extend(verdict.errors)
                else:
                    verdict = verify_expected_failure(rc, combined, spec)
                    contamination = verdict.contamination_detected
                    errors.extend(verdict.errors)

                if archive.exists():
                    archive.unlink()

                rec = AgentPhaseRecord(
                    agent_id=i,
                    edit_kind=spec.edit_kind,
                    should_pass=spec.should_pass,
                    exit_code=rc,
                    duration_s=round(t1 - t0, 4),
                    executed=executed,
                    local_hits=hits,
                    skipped=skipped,
                    rustc_hits=r_hits,
                    rustc_misses=r_misses,
                    rustc_peer_reuses=r_peer,
                    oracle_ok=len(errors) == 0,
                    contamination=contamination,
                    archive_sha256=archive_sha,
                    errors=errors,
                )
                return t1, rec

            sampler = RssSampler(os.getpid())
            sampler.start()
            with ThreadPoolExecutor(max_workers=workers) as pool:
                futs = [pool.submit(run_agent, spec) for spec in specs]
                ru_before = resource.getrusage(resource.RUSAGE_CHILDREN)
                t_start = time.monotonic()
                barrier.wait()
                outcomes = [f.result() for f in futs]
                t_end = max(end_ts for end_ts, _ in outcomes)
                ru_after = resource.getrusage(resource.RUSAGE_CHILDREN)
            peak_rss_mib = sampler.stop()

            agent_recs = [rec for _, rec in outcomes]

            # Cross-phase & cross-agent SHA-256 determinism checks for Anneal arms
            if arm != "native":
                if phase_name == "cold_onboard":
                    for rec in agent_recs:
                        if rec.archive_sha256:
                            baseline_digests[rec.agent_id] = rec.archive_sha256
                    uniq = {rec.archive_sha256 for rec in agent_recs if rec.archive_sha256}
                    if len(uniq) != 1:
                        agent_recs[0].errors.append(
                            f"cold_onboard produced {len(uniq)} distinct archive digests across identical workspaces"
                        )
                        agent_recs[0].oracle_ok = False
                elif phase_name == "noop_reverify" or phase_name == "restore_baseline":
                    for rec in agent_recs:
                        expected_sha = baseline_digests.get(rec.agent_id)
                        if expected_sha and rec.archive_sha256 != expected_sha:
                            rec.errors.append(
                                f"{phase_name} archive digest {rec.archive_sha256} != baseline {expected_sha}"
                            )
                            rec.oracle_ok = False
                elif phase_name == "mixed_edits":
                    for rec in agent_recs:
                        if rec.archive_sha256:
                            phase3_digests[rec.agent_id] = rec.archive_sha256
                elif phase_name == "peer_reuse_handoff":
                    for spec, rec in zip(specs, agent_recs):
                        peer_sha = phase3_digests.get(spec.reuse_source_agent or -1)
                        if peer_sha and rec.archive_sha256 != peer_sha:
                            rec.errors.append(
                                f"peer_reuse_handoff digest {rec.archive_sha256} != peer {spec.reuse_source_agent} digest {peer_sha}"
                            )
                            rec.oracle_ok = False

            # Check resource leaks after each Anneal phase
            resource_leaks = 0
            host_pressure = "unknown"
            if arm != "native":
                check_store = shared_store if arm.startswith("shared") else (trees[0] / ".anneal/local")
                snap = inspect_resources(binary, check_store, trees[0], env)
                if snap.get("ok"):
                    host_pressure = snap.get("host", {}).get("memory_pressure", "unknown")
                    resource_leaks = (
                        int(snap.get("summary", {}).get("active_jobs", 0))
                        + int(snap.get("summary", {}).get("waiters", 0))
                        + int(snap.get("recovery", {}).get("stale_records", 0))
                        + int(snap.get("recovery", {}).get("stale_tmp_files", 0))
                    )
                else:
                    resource_leaks = -1

            durations = [r.duration_s for r in agent_recs]
            load1, load5, load15 = os.getloadavg()
            disk_mib = round(dir_size_bytes(root) / (1024 * 1024), 2)
            store_mib = round(dir_size_bytes(shared_store) / (1024 * 1024), 2) if arm.startswith("shared") else 0.0

            phase_rec = {
                "suite": "polyglot",
                "trial": trial,
                "arm": arm,
                "workers": workers,
                "machine_jobs": machine_jobs if arm == "shared-budget" else None,
                "phase": phase_name,
                "wall_s": round(t_end - t_start, 4),
                "cpu_user_s": round(ru_after.ru_utime - ru_before.ru_utime, 4),
                "cpu_sys_s": round(ru_after.ru_stime - ru_before.ru_stime, 4),
                "cpu_total_s": round(
                    (ru_after.ru_utime + ru_after.ru_stime) - (ru_before.ru_utime + ru_before.ru_stime),
                    4,
                ),
                "peak_rss_mib": peak_rss_mib,
                "disk_logical_mib": disk_mib,
                "shared_store_mib": store_mib,
                "worker_min_s": round(min(durations), 4),
                "worker_p50_s": round(percentile(durations, 50), 4),
                "worker_p95_s": round(percentile(durations, 95), 4),
                "worker_max_s": round(max(durations), 4),
                "worker_spread_s": round(max(durations) - min(durations), 4),
                "jains_fairness": round(jains_fairness(durations), 4),
                "executed": sum(r.executed for r in agent_recs),
                "local_hits": sum(r.local_hits for r in agent_recs),
                "skipped": sum(r.skipped for r in agent_recs),
                "rustc_hits": sum(r.rustc_hits for r in agent_recs),
                "rustc_misses": sum(r.rustc_misses for r in agent_recs),
                "rustc_peer_reuses": sum(r.rustc_peer_reuses for r in agent_recs),
                "oracle_passed": sum(1 for r in agent_recs if r.oracle_ok),
                "oracle_total": len(agent_recs),
                "oracle_failures": sum(1 for r in agent_recs if not r.oracle_ok),
                "contaminations": sum(1 for r in agent_recs if r.contamination),
                "resource_leaks": resource_leaks,
                "host_load1": round(load1, 2),
                "host_memory_pressure": host_pressure,
                "agents": [asdict(r) for r in agent_recs],
            }
            phase_records.append(phase_rec)

    return phase_records


def setup_wide_dag_workspace(
    ws_dir: Path,
    modules: int,
    step_sleep_s: float,
    round_tag: str,
) -> tuple[str, str]:
    """Create a multi-module shared DAG with `modules` equal-priority cold components + aggregator."""
    ws_dir.mkdir(parents=True, exist_ok=True)
    lines: list[str] = []
    dep_labels: list[str] = []
    expected_lines: list[str] = []
    for m in range(modules):
        src_name = f"mod_{m:02d}.in"
        payload = f"{round_tag}-module-{m:02d}\n"
        (ws_dir / src_name).write_text(payload, encoding="utf-8")
        lines.append(
            f"""genrule(
    name = "mod_{m:02d}",
    srcs = ["{src_name}"],
    outs = ["mod_{m:02d}.out"],
    cmd = "sleep {step_sleep_s:.3f} && tr a-z A-Z < $(SRCS) > $(OUTS)",
    deterministic = True,
)"""
        )
        dep_labels.append(f'"//:mod_{m:02d}"')
        expected_lines.append(payload.upper())

    deps_str = ", ".join(dep_labels)
    lines.append(
        f"""genrule(
    name = "bundle",
    deps = [{deps_str}],
    outs = ["bundle.txt"],
    cmd = "LC_ALL=C sort $(SRCS) > $(OUTS)",
    deterministic = True,
)"""
    )
    (ws_dir / "BUILD").write_text("\n\n".join(lines) + "\n", encoding="utf-8")
    expected_bundle = "".join(sorted(expected_lines)).encode("utf-8")
    return "//:bundle", hashlib.sha256(expected_bundle).hexdigest()


def run_wide_dag_round(
    binary: Path,
    arm: str,
    workers: int,
    modules: int,
    per_worker_jobs: int,
    machine_jobs: int | None,
    step_sleep_s: float,
    trial: int,
    scratch_parent: Path,
) -> dict[str, Any]:
    """Measure multi-worktree equal-priority shared DAG concurrency with bounded per-worker --jobs."""
    with tempfile.TemporaryDirectory(
        prefix=f"field-widedag-{arm}-w{workers}-j{per_worker_jobs}-t{trial}-",
        dir=scratch_parent,
    ) as td:
        root = Path(td).resolve()
        env = base_clean_env(root / "xdg")
        env["ANNEAL_HOST_TOOLCHAINS"] = "1"
        store_dir = root / "shared-store"
        tag = f"r{trial}-{arm}-j{per_worker_jobs}"

        workspaces: list[Path] = []
        target = "//:bundle"
        expected_sha = ""
        for i in range(workers):
            ws = root / f"ws-{i:02d}"
            target, expected_sha = setup_wide_dag_workspace(ws, modules, step_sleep_s, tag)
            workspaces.append(ws)

        barrier = threading.Barrier(workers + 1, timeout=60)

        def run_one(i: int) -> dict[str, Any]:
            ws = workspaces[i]
            out_file = root / f"out-{i}.txt"
            local_env = dict(
                env,
                ANNEAL_STORE_DIR=str(store_dir) if arm.startswith("shared") else "local",
            )
            cmd = [
                str(binary),
                "--host-toolchains",
                "--jobs",
                str(per_worker_jobs),
            ]
            if arm == "shared-budget" and machine_jobs:
                cmd += ["--machine-jobs", str(machine_jobs)]
            cmd += ["build", target, "--out", str(out_file), "--json"]
            barrier.wait()
            t0 = time.monotonic()
            p = subprocess.run(
                cmd,
                cwd=ws,
                env=local_env,
                capture_output=True,
                text=True,
                timeout=120,
            )
            t1 = time.monotonic()
            ok = p.returncode == 0
            report = json.loads(p.stdout) if ok and p.stdout.strip().startswith("{") else {}
            summary = report.get("summary", {})
            got_sha = hashlib.sha256(out_file.read_bytes()).hexdigest() if out_file.is_file() else None
            return {
                "agent_id": i,
                "exit_code": p.returncode,
                "duration_s": round(t1 - t0, 4),
                "executed": int(summary.get("executed", 0)),
                "local_hits": int(summary.get("local_hits", 0)),
                "oracle_ok": ok and got_sha == expected_sha,
                "stderr": p.stderr.strip()[:200],
            }

        with ThreadPoolExecutor(max_workers=workers) as pool:
            futs = [pool.submit(run_one, i) for i in range(workers)]
            t0 = time.monotonic()
            barrier.wait()
            rows = [f.result() for f in futs]
            wall_s = time.monotonic() - t0

        leaks = 0
        if arm.startswith("shared"):
            snap = inspect_resources(binary, store_dir, workspaces[0], env)
            if snap.get("ok"):
                leaks = (
                    int(snap.get("summary", {}).get("active_jobs", 0))
                    + int(snap.get("summary", {}).get("waiters", 0))
                    + int(snap.get("recovery", {}).get("stale_records", 0))
                    + int(snap.get("recovery", {}).get("stale_tmp_files", 0))
                )

        durations = [r["duration_s"] for r in rows]
        expected_exec = (modules + 1) if arm.startswith("shared") else (modules + 1) * workers
        return {
            "suite": "wide_dag",
            "trial": trial,
            "arm": arm,
            "workers": workers,
            "modules": modules,
            "per_worker_jobs": per_worker_jobs,
            "machine_jobs": machine_jobs if arm == "shared-budget" else None,
            "step_sleep_s": step_sleep_s,
            "wall_s": round(wall_s, 4),
            "worker_p50_s": round(percentile(durations, 50), 4),
            "worker_max_s": round(max(durations), 4),
            "executed": sum(r["executed"] for r in rows),
            "expected_ideal_executed": expected_exec,
            "local_hits": sum(r["local_hits"] for r in rows),
            "oracle_passed": sum(1 for r in rows if r["oracle_ok"]),
            "oracle_total": len(rows),
            "oracle_failures": sum(1 for r in rows if not r["oracle_ok"]),
            "resource_leaks": leaks,
            "ideal_parallel_wall_s": round(
                math.ceil(modules / max(1, min(workers * per_worker_jobs, machine_jobs or workers * per_worker_jobs)))
                * step_sleep_s,
                4,
            ),
            "serial_convoy_wall_s": round(modules * step_sleep_s, 4),
            "agents": rows,
        }


def summarize_polyglot(records: list[dict[str, Any]]) -> dict[str, Any]:
    """Aggregate median per-phase and end-to-end session totals per (workers, arm)."""
    grouped: dict[tuple[int, str], list[dict[str, Any]]] = {}
    for rec in records:
        grouped.setdefault((rec["workers"], rec["arm"]), []).append(rec)

    arm_summaries: list[dict[str, Any]] = []
    for (workers, arm), recs in sorted(grouped.items()):
        by_trial: dict[int, list[dict[str, Any]]] = {}
        by_phase: dict[str, list[dict[str, Any]]] = {}
        for r in recs:
            by_trial.setdefault(r["trial"], []).append(r)
            by_phase.setdefault(r["phase"], []).append(r)

        trial_totals = []
        for trial, trecs in sorted(by_trial.items()):
            trial_totals.append(
                {
                    "trial": trial,
                    "total_wall_s": round(sum(r["wall_s"] for r in trecs), 4),
                    "total_cpu_s": round(sum(r["cpu_total_s"] for r in trecs), 4),
                    "peak_rss_mib": round(max(r["peak_rss_mib"] for r in trecs), 2),
                    "peak_disk_mib": round(max(r["disk_logical_mib"] for r in trecs), 2),
                    "total_executed": sum(r["executed"] for r in trecs),
                    "total_hits": sum(r["local_hits"] for r in trecs),
                    "oracle_failures": sum(r["oracle_failures"] for r in trecs),
                    "contaminations": sum(r["contaminations"] for r in trecs),
                    "resource_leaks": sum(max(0, r["resource_leaks"]) for r in trecs),
                }
            )

        phases_summary = {}
        for phase, precs in by_phase.items():
            phases_summary[phase] = {
                "wall_s_median": round(statistics.median(r["wall_s"] for r in precs), 4),
                "cpu_s_median": round(statistics.median(r["cpu_total_s"] for r in precs), 4),
                "peak_rss_mib_median": round(statistics.median(r["peak_rss_mib"] for r in precs), 2),
                "worker_p50_s_median": round(statistics.median(r["worker_p50_s"] for r in precs), 4),
                "worker_p95_s_median": round(statistics.median(r["worker_p95_s"] for r in precs), 4),
                "executed_median": round(statistics.median(r["executed"] for r in precs), 1),
                "local_hits_median": round(statistics.median(r["local_hits"] for r in precs), 1),
                "oracle_failures": sum(r["oracle_failures"] for r in precs),
                "contaminations": sum(r["contaminations"] for r in precs),
                "resource_leaks": sum(max(0, r["resource_leaks"]) for r in precs),
            }

        arm_summaries.append(
            {
                "workers": workers,
                "arm": arm,
                "trials": len(trial_totals),
                "total_wall_s_median": round(
                    statistics.median(t["total_wall_s"] for t in trial_totals), 4
                ),
                "total_cpu_s_median": round(
                    statistics.median(t["total_cpu_s"] for t in trial_totals), 4
                ),
                "peak_rss_mib_median": round(
                    statistics.median(t["peak_rss_mib"] for t in trial_totals), 2
                ),
                "peak_disk_mib_median": round(
                    statistics.median(t["peak_disk_mib"] for t in trial_totals), 2
                ),
                "total_executed_median": round(
                    statistics.median(t["total_executed"] for t in trial_totals), 1
                ),
                "total_hits_median": round(
                    statistics.median(t["total_hits"] for t in trial_totals), 1
                ),
                "total_oracle_failures": sum(t["oracle_failures"] for t in trial_totals),
                "total_contaminations": sum(t["contaminations"] for t in trial_totals),
                "total_resource_leaks": sum(t["resource_leaks"] for t in trial_totals),
                "phases": phases_summary,
                "trial_totals": trial_totals,
            }
        )
    return {"arms": arm_summaries}


def summarize_wide_dag(records: list[dict[str, Any]]) -> list[dict[str, Any]]:
    grouped: dict[tuple[int, int, str], list[dict[str, Any]]] = {}
    for r in records:
        grouped.setdefault((r["workers"], r["per_worker_jobs"], r["arm"]), []).append(r)
    out = []
    for (workers, j, arm), recs in sorted(grouped.items()):
        out.append(
            {
                "workers": workers,
                "modules": recs[0]["modules"],
                "per_worker_jobs": j,
                "arm": arm,
                "machine_jobs": recs[0]["machine_jobs"],
                "trials": len(recs),
                "wall_s_median": round(statistics.median(r["wall_s"] for r in recs), 4),
                "worker_p50_s_median": round(statistics.median(r["worker_p50_s"] for r in recs), 4),
                "worker_max_s_median": round(statistics.median(r["worker_max_s"] for r in recs), 4),
                "executed_min": min(r["executed"] for r in recs),
                "executed_max": max(r["executed"] for r in recs),
                "expected_ideal_executed": recs[0]["expected_ideal_executed"],
                "ideal_parallel_wall_s": recs[0]["ideal_parallel_wall_s"],
                "serial_convoy_wall_s": recs[0]["serial_convoy_wall_s"],
                "oracle_failures": sum(r["oracle_failures"] for r in recs),
                "resource_leaks": sum(max(0, r["resource_leaks"]) for r in recs),
            }
        )
    return out


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--binary", required=True, type=Path, help="Path to anneal CLI binary")
    ap.add_argument("--label", default="before", help="Run label")
    ap.add_argument("--suite", choices=["polyglot", "wide_dag", "all"], default="all")
    ap.add_argument("--workers", default="4,6", help="Comma-separated worker counts for polyglot")
    ap.add_argument("--trials", type=int, default=2, help="Trials per configuration")
    ap.add_argument("--machine-jobs", type=int, default=4, help="Shared budget slot count")
    ap.add_argument(
        "--arms",
        default="native,private,shared,shared-budget",
        help="Comma-separated arms for polyglot suite",
    )
    ap.add_argument("--wide-workers", type=int, default=4, help="Workers for wide_dag suite")
    ap.add_argument("--wide-modules", type=int, default=8, help="Independent modules for wide_dag suite")
    ap.add_argument("--wide-jobs", default="1,2", help="Per-worker --jobs values for wide_dag suite")
    ap.add_argument("--wide-sleep", type=float, default=0.18, help="Per-module sleep seconds for wide_dag")
    ap.add_argument(
        "--scratch-dir",
        type=Path,
        default=REPO_ROOT / "target/field/productivity",
        help="Scratch parent directory (kept <= 1 GiB and cleaned up after each arm)",
    )
    ap.add_argument("--json-out", type=Path, default=None, help="Summary JSON report output path")
    ap.add_argument("--jsonl-out", type=Path, default=None, help="Per-phase JSONL trace output path")
    args = ap.parse_args()

    binary = args.binary.resolve()
    if not binary.is_file():
        print(f"error: binary not found: {binary}", file=sys.stderr)
        return 2

    args.scratch_dir.mkdir(parents=True, exist_ok=True)
    worker_counts = [int(x.strip()) for x in args.workers.split(",") if x.strip()]
    arms = [x.strip() for x in args.arms.split(",") if x.strip()]
    wide_jobs_list = [int(x.strip()) for x in args.wide_jobs.split(",") if x.strip()]

    wrapper = binary.parent / "anneal-rustc-wrapper"
    baseline_sources = snapshot_baseline_sources(EXAMPLE_POLYGLOT)

    polyglot_records: list[dict[str, Any]] = []
    wide_dag_records: list[dict[str, Any]] = []

    if args.jsonl_out:
        args.jsonl_out.parent.mkdir(parents=True, exist_ok=True)
        args.jsonl_out.write_text("", encoding="utf-8")

    def append_jsonl(rec: dict[str, Any]) -> None:
        if args.jsonl_out:
            with args.jsonl_out.open("a", encoding="utf-8") as fh:
                fh.write(json.dumps(rec) + "\n")

    print(
        f"=== Field Productivity Benchmark [{args.label}] binary={binary} "
        f"suite={args.suite} workers={worker_counts} trials={args.trials} "
        f"machine_jobs={args.machine_jobs} ===",
        flush=True,
    )

    if args.suite in ("polyglot", "all"):
        for w in worker_counts:
            for trial in range(1, args.trials + 1):
                # Alternate arm order across trials to mitigate host-load drift
                order = arms if trial % 2 == 1 else list(reversed(arms))
                for arm in order:
                    recs = run_polyglot_arm(
                        binary=binary,
                        arm=arm,
                        workers=w,
                        trial=trial,
                        machine_jobs=args.machine_jobs,
                        scratch_parent=args.scratch_dir,
                        baseline_sources=baseline_sources,
                    )
                    for r in recs:
                        polyglot_records.append(r)
                        append_jsonl(r)
                    tot_wall = sum(r["wall_s"] for r in recs)
                    tot_cpu = sum(r["cpu_total_s"] for r in recs)
                    tot_exec = sum(r["executed"] for r in recs)
                    tot_hits = sum(r["local_hits"] for r in recs)
                    tot_fail = sum(r["oracle_failures"] for r in recs)
                    tot_contam = sum(r["contaminations"] for r in recs)
                    tot_leaks = sum(max(0, r["resource_leaks"]) for r in recs)
                    peak_disk = max(r["disk_logical_mib"] for r in recs)
                    print(
                        f"  [polyglot] w={w} t={trial} arm={arm:<13} | "
                        f"wall={tot_wall:6.2f}s cpu={tot_cpu:6.2f}s "
                        f"exec={tot_exec:4d} hits={tot_hits:4d} "
                        f"disk={peak_disk:5.1f}MiB fail={tot_fail} contam={tot_contam} leaks={tot_leaks}",
                        flush=True,
                    )
                    if tot_fail > 0:
                        for r in recs:
                            for a in r["agents"]:
                                if not a["oracle_ok"]:
                                    print(
                                        f"    FAIL phase={r['phase']} agent={a['agent_id']} errors={a['errors']}",
                                        flush=True,
                                    )

    if args.suite in ("wide_dag", "all"):
        wide_arms = ["private", "shared", "shared-budget"]
        for j in wide_jobs_list:
            for trial in range(1, args.trials + 1):
                order = wide_arms if trial % 2 == 1 else list(reversed(wide_arms))
                for arm in order:
                    rec = run_wide_dag_round(
                        binary=binary,
                        arm=arm,
                        workers=args.wide_workers,
                        modules=args.wide_modules,
                        per_worker_jobs=j,
                        machine_jobs=args.machine_jobs,
                        step_sleep_s=args.wide_sleep,
                        trial=trial,
                        scratch_parent=args.scratch_dir,
                    )
                    wide_dag_records.append(rec)
                    append_jsonl(rec)
                    print(
                        f"  [wide_dag] w={args.wide_workers} m={args.wide_modules} j={j} t={trial} arm={arm:<13} | "
                        f"wall={rec['wall_s']:5.2f}s (ideal={rec['ideal_parallel_wall_s']:.2f}s convoy={rec['serial_convoy_wall_s']:.2f}s) "
                        f"exec={rec['executed']}/{rec['expected_ideal_executed']} "
                        f"fail={rec['oracle_failures']} leaks={rec['resource_leaks']}",
                        flush=True,
                    )

    report = {
        "label": args.label,
        "binary": str(binary.relative_to(REPO_ROOT)) if binary.is_relative_to(REPO_ROOT) else binary.name,
        "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
        "wrapper_sha256": hashlib.sha256(wrapper.read_bytes()).hexdigest() if wrapper.is_file() else None,
        "platform": platform.platform(),
        "machine": platform.machine(),
        "cpus": os.cpu_count(),
        "loadavg_end": [round(x, 2) for x in os.getloadavg()],
        "config": {
            "suite": args.suite,
            "workers": worker_counts,
            "trials": args.trials,
            "machine_jobs": args.machine_jobs,
            "arms": arms,
            "wide_workers": args.wide_workers,
            "wide_modules": args.wide_modules,
            "wide_jobs": wide_jobs_list,
            "wide_sleep": args.wide_sleep,
        },
        "polyglot_summary": summarize_polyglot(polyglot_records) if polyglot_records else None,
        "wide_dag_summary": summarize_wide_dag(wide_dag_records) if wide_dag_records else None,
    }

    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        print(f"wrote {args.json_out}", flush=True)

    poly_fail = sum(r["oracle_failures"] + r["contaminations"] + max(0, r["resource_leaks"]) for r in polyglot_records)
    wide_fail = sum(r["oracle_failures"] + max(0, r["resource_leaks"]) for r in wide_dag_records)
    return 1 if (poly_fail + wide_fail) > 0 else 0


if __name__ == "__main__":
    raise SystemExit(main())
