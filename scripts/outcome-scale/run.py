#!/usr/bin/env python3
"""10 / 20 / 30 simultaneous Anneal workspace scale benchmark & contention harness.

Builds on `scripts/next-parallel/` to stress real offline multi-workspace
concurrency at 10, 20, and 30 simultaneous Anneal processes under bounded
machine-wide admission (`--machine-jobs <= 4`):

1. `scalable_dag`: Multi-stage DAG (shared deterministic diamond + per-workspace
   unique deterministic actions + NonCacheable control) stressing cross-process
   coalescing AND real machine-wide budget queue contention across 10/20/30
   workspaces.
2. `cargo_scale`: 3-crate offline Cargo workspace + deterministic/NonCacheable
   checks across two phases:
   - `cold_shared`: simultaneous identical cold builds/tests (action coalescing).
   - `divergent_leaf_edit`: every workspace edits its own leaf crate (`np-app`),
     forcing N simultaneous Cargo builds sharing `np-math` + `np-fmtlib` via
     `anneal-rustc-wrapper` compiler cache under `--machine-jobs <= 4`.
3. `pnpm_scale`: Real offline multi-package `pnpm_workspace` with a SHA-512
   pinned external npm tarball (served on one-shot loopback HTTP) and
   deterministic `build`/`test` scripts across two phases:
   - `cold_shared`: simultaneous identical cold install + build + test.
   - `divergent_src_edit`: every workspace edits its JS source while lockfile
     and manifests stay unchanged (verifies install reuse + workspace isolation).
4. `polyglot_scale`: Real `examples/polyglot` (Nickel -> Cargo -> rust_ts_types
   -> multi-package pnpm_workspace -> tar_pkg + command_test) cold onboard at
   10/20/30 simultaneous workspaces with independent release-bundle verification.

Guardrails:
- Enforces `machine_jobs <= 4` and scratch footprint `< 650 MiB` inside
  `--scratch-dir` (default `target/outcomes/scale`), always purging scratch.
- Captures live lease/waiter observations via `anneal resources --json`,
  post-run leak checks, descendant peak RSS, child user/sys CPU, wall/tail
  latencies, Jain's fairness, rustc cache stats, and independent oracles.
"""

from __future__ import annotations

import argparse
import base64
import gzip
import hashlib
import http.server
import importlib.util
import io
import json
import os
import platform
import resource
import shutil
import socketserver
import statistics
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parents[1]
FIELD_DIR = REPO_ROOT / "scripts" / "field-productivity"
NEXT_PARALLEL_DIR = REPO_ROOT / "scripts" / "next-parallel"
EXAMPLE_POLYGLOT = REPO_ROOT / "examples" / "polyglot"

if str(FIELD_DIR) not in sys.path:
    sys.path.insert(0, str(FIELD_DIR))

from oracles import verify_release_bundle  # noqa: E402
from workloads import (  # noqa: E402
    AgentTaskSpec,
    copy_polyglot_workspace,
)


def _load_module(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


_FIELD_RUN = _load_module("_field_prod_run_scale", FIELD_DIR / "run.py")
_NEXT_PAR = _load_module("_next_parallel_run_scale", NEXT_PARALLEL_DIR / "run.py")

RssSampler = _FIELD_RUN.RssSampler
base_clean_env = _FIELD_RUN.base_clean_env
dir_size_bytes = _FIELD_RUN.dir_size_bytes
inspect_resources = _FIELD_RUN.inspect_resources
jains_fairness = _FIELD_RUN.jains_fairness
percentile = _FIELD_RUN.percentile
file_sha256 = _NEXT_PAR.file_sha256
check_resource_leaks = _NEXT_PAR.check_resource_leaks
setup_cargo_and_checks_workspace = _NEXT_PAR.setup_cargo_and_checks_workspace

MAX_WORKERS = 30
MAX_MACHINE_JOBS = 4
MAX_SCRATCH_MIB = 650.0


def validate_bounds(workers: int, machine_jobs: int) -> None:
    if workers < 1 or workers > MAX_WORKERS:
        raise ValueError(f"workers={workers} outside allowed 1..={MAX_WORKERS}")
    if machine_jobs < 1 or machine_jobs > MAX_MACHINE_JOBS:
        raise ValueError(
            f"machine_jobs={machine_jobs} outside allowed 1..={MAX_MACHINE_JOBS}"
        )


def check_scratch_budget(root: Path) -> float:
    disk_mib = round(dir_size_bytes(root) / (1024 * 1024), 2)
    if disk_mib >= MAX_SCRATCH_MIB:
        raise RuntimeError(
            f"scratch footprint {disk_mib} MiB exceeded cap {MAX_SCRATCH_MIB} MiB"
        )
    return disk_mib


class LeaseSampler:
    """Periodic read-only observer of `anneal resources --json` during load."""

    def __init__(
        self,
        binary: Path,
        store_dir: Path,
        ws_dir: Path,
        env: dict[str, str],
        machine_jobs: int,
        interval_s: float = 0.20,
    ) -> None:
        self.binary = binary
        self.store_dir = store_dir
        self.ws_dir = ws_dir
        self.env = env
        self.machine_jobs = machine_jobs
        self.interval_s = interval_s
        self.samples = 0
        self.max_action_active = 0
        self.max_action_waiters = 0
        self.max_rustc_active = 0
        self.max_rustc_waiters = 0
        self.max_total_waiters = 0
        self.max_distinct_workspaces = 0
        self.budget_limit_violations = 0
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, daemon=True)

    def start(self) -> None:
        self._thread.start()

    def stop(self) -> dict[str, Any]:
        self._stop.set()
        self._thread.join(timeout=3.0)
        return {
            "samples": self.samples,
            "max_action_active": self.max_action_active,
            "max_action_waiters": self.max_action_waiters,
            "max_rustc_active": self.max_rustc_active,
            "max_rustc_waiters": self.max_rustc_waiters,
            "max_total_waiters": self.max_total_waiters,
            "max_distinct_workspaces": self.max_distinct_workspaces,
            "budget_limit_violations": self.budget_limit_violations,
        }

    def _run(self) -> None:
        while not self._stop.is_set():
            try:
                snap = inspect_resources(
                    self.binary, self.store_dir, self.ws_dir, self.env
                )
            except OSError:
                break
            if snap.get("ok"):
                self.samples += 1
                summary = snap.get("summary", {})
                self.max_total_waiters = max(
                    self.max_total_waiters, int(summary.get("waiters", 0))
                )
                self.max_distinct_workspaces = max(
                    self.max_distinct_workspaces,
                    int(summary.get("distinct_workspaces", 0)),
                )
                for pool in snap.get("pools", []):
                    name = pool.get("pool")
                    active = int(pool.get("active", 0))
                    waiting = int(pool.get("waiting", 0))
                    if active > self.machine_jobs:
                        self.budget_limit_violations += 1
                    if name == "action":
                        self.max_action_active = max(self.max_action_active, active)
                        self.max_action_waiters = max(self.max_action_waiters, waiting)
                    elif name == "rustc":
                        self.max_rustc_active = max(self.max_rustc_active, active)
                        self.max_rustc_waiters = max(self.max_rustc_waiters, waiting)
            self._stop.wait(self.interval_s)


def make_npm_tgz_bytes(value: int = 42) -> tuple[bytes, str]:
    """Create a deterministic in-memory npm tarball (`tiny@1.0.0`) + SHA-512 SRI."""
    buf = io.BytesIO()
    with gzip.GzipFile(filename="", mode="wb", fileobj=buf, mtime=0) as gz:
        with tarfile.open(fileobj=gz, mode="w") as tf:
            files = {
                "package/package.json": (
                    b'{"name":"tiny","version":"1.0.0","main":"index.js","bin":{"tiny":"cli.js"}}\n',
                    0o644,
                ),
                "package/index.js": (f"module.exports = {value};\n".encode("utf-8"), 0o644),
                "package/cli.js": (
                    f"#!/usr/bin/env node\nif (require('./index') !== {value}) process.exit(1);\n".encode(
                        "utf-8"
                    ),
                    0o755,
                ),
            }
            for name, (data, mode) in files.items():
                info = tarfile.TarInfo(name=name)
                info.size = len(data)
                info.mode = mode
                info.mtime = 0
                info.uid = 0
                info.gid = 0
                info.uname = ""
                info.gname = ""
                tf.addfile(info, io.BytesIO(data))
    raw = buf.getvalue()
    sri = "sha512-" + base64.b64encode(hashlib.sha512(raw).digest()).decode("ascii")
    return raw, sri


class LocalTarballServer:
    """Thread-safe loopback HTTP server serving one pinned npm tarball and counting hits."""

    def __init__(self, payload: bytes) -> None:
        self.payload = payload
        self.requests = 0
        self._lock = threading.Lock()
        parent = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:  # noqa: N802
                with parent._lock:
                    parent.requests += 1
                self.send_response(200)
                self.send_header("Content-Type", "application/gzip")
                self.send_header("Content-Length", str(len(parent.payload)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(parent.payload)

            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                pass

        class ThreadedServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
            daemon_threads = True
            allow_reuse_address = True

        self._server = ThreadedServer(("127.0.0.1", 0), Handler)
        host, port = self._server.server_address
        self.url = f"http://{host}:{port}/tiny-1.0.0.tgz"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)

    def __enter__(self) -> LocalTarballServer:
        self._thread.start()
        return self

    def __exit__(self, *args: Any) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=2.0)


def setup_scalable_dag_workspace(ws_dir: Path, ws_id: int, tag: str) -> None:
    """Lightweight multi-stage DAG: 8 shared det + 2 unique det + 1 NonCacheable."""
    ws_dir.mkdir(parents=True, exist_ok=True)
    (ws_dir / "shared.txt").write_text(f"shared-seed-{tag}\n", encoding="utf-8")
    (ws_dir / "private.txt").write_text(f"ws-{ws_id:02d}-{tag}\n", encoding="utf-8")
    (ws_dir / "BUILD").write_text(
        """genrule(
    name = "stage0_a",
    srcs = ["shared.txt"],
    outs = ["s0a.txt"],
    cmd = "sleep 0.06 && printf 's0a:' > $(OUTS) && cat shared.txt >> $(OUTS)",
    deterministic = True,
)

genrule(
    name = "stage0_b",
    srcs = ["shared.txt"],
    outs = ["s0b.txt"],
    cmd = "sleep 0.06 && printf 's0b:' > $(OUTS) && cat shared.txt >> $(OUTS)",
    deterministic = True,
)

genrule(
    name = "stage0_c",
    srcs = ["shared.txt"],
    outs = ["s0c.txt"],
    cmd = "sleep 0.06 && printf 's0c:' > $(OUTS) && cat shared.txt >> $(OUTS)",
    deterministic = True,
)

genrule(
    name = "stage0_d",
    srcs = ["shared.txt"],
    outs = ["s0d.txt"],
    cmd = "sleep 0.06 && printf 's0d:' > $(OUTS) && cat shared.txt >> $(OUTS)",
    deterministic = True,
)

genrule(
    name = "stage1_left",
    deps = ["//:stage0_a", "//:stage0_b"],
    outs = ["s1l.txt"],
    cmd = "sleep 0.05 && cat s0a.txt s0b.txt > $(OUTS)",
    deterministic = True,
)

genrule(
    name = "stage1_right",
    deps = ["//:stage0_c", "//:stage0_d"],
    outs = ["s1r.txt"],
    cmd = "sleep 0.05 && cat s0c.txt s0d.txt > $(OUTS)",
    deterministic = True,
)

genrule(
    name = "stage2_shared",
    deps = ["//:stage1_left", "//:stage1_right"],
    outs = ["shared_bundle.txt"],
    cmd = "sleep 0.04 && cat s1l.txt s1r.txt > $(OUTS)",
    deterministic = True,
)

command_test(
    name = "shared_verify",
    deps = ["//:stage2_shared"],
    cmd = "sleep 0.04 && grep -F 's0d:' shared_bundle.txt > /dev/null",
    deterministic = True,
)

genrule(
    name = "ws_unique_prep",
    srcs = ["private.txt"],
    outs = ["priv_prep.txt"],
    cmd = "sleep 0.04 && printf 'prep:' > $(OUTS) && cat private.txt >> $(OUTS)",
    deterministic = True,
)

genrule(
    name = "ws_bundle",
    deps = ["//:stage2_shared", "//:ws_unique_prep"],
    outs = ["ws_bundle.txt"],
    cmd = "sleep 0.03 && cat shared_bundle.txt priv_prep.txt > $(OUTS)",
    deterministic = True,
)

command_test(
    name = "noncacheable_control",
    srcs = ["private.txt"],
    cmd = "grep -F 'ws-' private.txt > /dev/null",
    deterministic = False,
)
""",
        encoding="utf-8",
    )


def run_scalable_dag_round(
    binary: Path,
    binary_label: str,
    workers: int,
    machine_jobs: int,
    per_worker_jobs: int,
    trial: int,
    scratch_parent: Path,
) -> tuple[dict[str, Any], float]:
    validate_bounds(workers, machine_jobs)
    tag = f"dag-t{trial}"

    with tempfile.TemporaryDirectory(
        prefix=f"os-dag-{binary_label}-w{workers}-t{trial}-",
        dir=scratch_parent,
    ) as td:
        root = Path(td).resolve()
        env = base_clean_env(root / "xdg")
        shared_store = root / "shared-store"
        workspaces = [root / f"ws-{i:02d}" for i in range(workers)]
        for i, ws in enumerate(workspaces):
            setup_scalable_dag_workspace(ws, i, tag)

        barrier = threading.Barrier(workers + 1, timeout=120)

        def run_one(i: int) -> tuple[float, dict[str, Any], dict[str, Any]]:
            ws = workspaces[i]
            agent_env = dict(env, ANNEAL_STORE_DIR=str(shared_store))
            cmd = [
                str(binary),
                "--jobs",
                str(per_worker_jobs),
                "--machine-jobs",
                str(machine_jobs),
                "test",
                "//...",
                "--json",
            ]
            barrier.wait()
            t0 = time.monotonic()
            p = subprocess.run(
                cmd,
                cwd=ws,
                env=agent_env,
                capture_output=True,
                text=True,
                timeout=300,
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

            out_file = root / f"bundle-{i:02d}.txt"
            if p.returncode == 0:
                exp = subprocess.run(
                    [
                        str(binary),
                        "build",
                        "//:ws_bundle",
                        "--out",
                        str(out_file),
                        "--json",
                    ],
                    cwd=ws,
                    env=agent_env,
                    capture_output=True,
                    text=True,
                    timeout=60,
                )
                if exp.returncode != 0:
                    errors.append(f"export failed: {exp.stderr[-200:]}")
                else:
                    body = out_file.read_text(encoding="utf-8")
                    expected_priv = f"prep:ws-{i:02d}-{tag}"
                    if expected_priv not in body or f"s0d:shared-seed-{tag}" not in body:
                        errors.append(f"bundle oracle mismatch for ws-{i:02d}: {body!r}")
                    out_file.unlink(missing_ok=True)

            summary = report.get("summary", {})
            return (
                t1,
                {
                    "agent_id": i,
                    "duration_s": round(t1 - t0, 4),
                    "executed": int(summary.get("executed", 0)),
                    "local_hits": int(summary.get("local_hits", 0)),
                    "oracle_ok": len(errors) == 0,
                    "errors": errors,
                },
                report,
            )

        rss_sampler = RssSampler(os.getpid())
        lease_sampler = LeaseSampler(
            binary, shared_store, workspaces[0], env, machine_jobs
        )
        rss_sampler.start()
        lease_sampler.start()
        try:
            with ThreadPoolExecutor(max_workers=workers) as pool:
                futs = [pool.submit(run_one, i) for i in range(workers)]
                ru_before = resource.getrusage(resource.RUSAGE_CHILDREN)
                t_start = time.monotonic()
                barrier.wait()
                outcomes = [f.result() for f in futs]
                t_end = max(ts for ts, _, _ in outcomes)
                ru_after = resource.getrusage(resource.RUSAGE_CHILDREN)
        finally:
            peak_rss_mib = rss_sampler.stop()
            lease_obs = lease_sampler.stop()

        agent_recs = [r for _, r, _ in outcomes]
        reports = [rep for _, _, rep in outcomes]
        action_execs: dict[str, int] = {}
        for rep in reports:
            for act in rep.get("actions", []):
                if act.get("cache") != "local":
                    name = act.get("action", "")
                    action_execs[name] = action_execs.get(name, 0) + 1

        shared_execs = sum(
            cnt
            for name, cnt in action_execs.items()
            if name
            not in (
                "genrule //:ws_unique_prep",
                "genrule //:ws_bundle",
                "command_test //:noncacheable_control",
            )
        )
        noncache_runs = action_execs.get("command_test //:noncacheable_control", 0)
        if noncache_runs != workers:
            agent_recs[0]["errors"].append(
                f"noncacheable_control ran {noncache_runs} times, expected {workers}"
            )
            agent_recs[0]["oracle_ok"] = False

        leaks, pressure = check_resource_leaks(binary, shared_store, workspaces[0], env)
        disk_mib = check_scratch_budget(root)
        durations = [r["duration_s"] for r in agent_recs]
        load1, _, _ = os.getloadavg()

        record = {
            "suite": "scalable_dag",
            "phase": "mixed_shared_and_unique",
            "binary": binary_label,
            "workers": workers,
            "machine_jobs": machine_jobs,
            "per_worker_jobs": per_worker_jobs,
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
            "worker_p95_s": round(percentile(durations, 95), 4),
            "worker_max_s": round(max(durations), 4),
            "jains_fairness": round(jains_fairness(durations), 4),
            "executed": sum(r["executed"] for r in agent_recs),
            "shared_det_executed": shared_execs,
            "noncacheable_executed": noncache_runs,
            "local_hits": sum(r["local_hits"] for r in agent_recs),
            "oracle_passed": sum(1 for r in agent_recs if r["oracle_ok"]),
            "oracle_total": len(agent_recs),
            "oracle_failures": sum(1 for r in agent_recs if not r["oracle_ok"]),
            "sample_errors": [e for r in agent_recs for e in r["errors"]][:5],
            "resource_leaks": leaks,
            "leases": lease_obs,
            "host_load1": round(load1, 2),
            "host_memory_pressure": pressure,
            "action_exec_counts": action_execs,
        }
        return record, disk_mib


def setup_cargo_scale_workspace(ws_dir: Path, tag: str, bin_prefix: str = "") -> None:
    """Offline Cargo workspace with 2 vendored crates (`scale-math`, `scale-fmt`)
    so `anneal-rustc-wrapper` exercises real cross-workspace compiler-state
    sharing on macOS and Linux, plus deterministic and NonCacheable checks."""
    (ws_dir / ".cargo").mkdir(parents=True, exist_ok=True)
    (ws_dir / "vendor" / "scale-math" / "src").mkdir(parents=True, exist_ok=True)
    (ws_dir / "vendor" / "scale-fmt" / "src").mkdir(parents=True, exist_ok=True)
    (ws_dir / "crates" / "app" / "src").mkdir(parents=True, exist_ok=True)
    (ws_dir / "crates" / "app" / "tests").mkdir(parents=True, exist_ok=True)

    (ws_dir / ".cargo" / "config.toml").write_text(
        '[source.crates-io]\nreplace-with = "vendored-sources"\n\n'
        '[source.vendored-sources]\ndirectory = "vendor"\n',
        encoding="utf-8",
    )
    (ws_dir / "vendor" / "scale-math" / "Cargo.toml").write_text(
        '[package]\nname = "scale-math"\nversion = "0.1.0"\nedition = "2021"\n',
        encoding="utf-8",
    )
    (ws_dir / "vendor" / "scale-math" / "src" / "lib.rs").write_text(
        "pub fn compute(a: i64, b: i64) -> i64 { a * a + b * 2 + 2 }\n",
        encoding="utf-8",
    )
    (ws_dir / "vendor" / "scale-math" / ".cargo-checksum.json").write_text(
        '{"files":{}}',
        encoding="utf-8",
    )
    (ws_dir / "vendor" / "scale-fmt" / "Cargo.toml").write_text(
        '[package]\nname = "scale-fmt"\nversion = "0.1.0"\nedition = "2021"\n'
        '[dependencies]\nscale-math = "0.1.0"\n',
        encoding="utf-8",
    )
    (ws_dir / "vendor" / "scale-fmt" / "src" / "lib.rs").write_text(
        'pub fn render(tag: &str, a: i64, b: i64) -> String {\n'
        '    format!("tag={tag} val={}", scale_math::compute(a, b))\n'
        '}\n',
        encoding="utf-8",
    )
    (ws_dir / "vendor" / "scale-fmt" / ".cargo-checksum.json").write_text(
        '{"files":{}}',
        encoding="utf-8",
    )

    (ws_dir / "Cargo.toml").write_text(
        '[workspace]\nmembers = ["crates/app"]\nresolver = "2"\n',
        encoding="utf-8",
    )
    (ws_dir / "crates" / "app" / "Cargo.toml").write_text(
        '[package]\nname = "np-app"\nversion = "0.1.0"\nedition = "2021"\n'
        '[dependencies]\nscale-fmt = "0.1.0"\n',
        encoding="utf-8",
    )
    prefix_expr = f"{bin_prefix} " if bin_prefix else ""
    (ws_dir / "crates" / "app" / "src" / "main.rs").write_text(
        f"""fn main() {{
    println!("{prefix_expr}{{}}", scale_fmt::render("{tag}", 3, 4));
}}

#[cfg(test)]
mod tests {{
    #[test]
    fn bin_smoke() {{ assert!(scale_fmt::render("{tag}", 3, 4).contains("val=19")); }}
}}
""",
        encoding="utf-8",
    )
    (ws_dir / "crates" / "app" / "tests" / "integration.rs").write_text(
        f"""#[test]
fn integration_render() {{
    assert!(scale_fmt::render("{tag}", 5, 6).ends_with("val=39"));
}}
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
 "scale-fmt",
]

[[package]]
name = "scale-fmt"
version = "0.1.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
dependencies = [
 "scale-math",
]

[[package]]
name = "scale-math"
version = "0.1.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
""",
        encoding="utf-8",
    )
    (ws_dir / "BUILD").write_text(
        f"""cargo_workspace(name = "ws")

command_test(
    name = "check_bin_output",
    deps = ["//:ws[bin:np-app]"],
    cmd = "sleep 0.08 && ./np-app | grep -F 'tag={tag} val=19' > /dev/null",
    deterministic = True,
)

command_test(
    name = "check_manifest_lint",
    srcs = ["Cargo.toml", "Cargo.lock"],
    cmd = "sleep 0.08 && grep -F 'scale-fmt' Cargo.lock > /dev/null",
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


def run_cargo_scale_round(
    binary: Path,
    binary_label: str,
    workers: int,
    machine_jobs: int,
    per_worker_jobs: int,
    trial: int,
    scratch_parent: Path,
) -> tuple[list[dict[str, Any]], float]:
    """2-phase Cargo scale stress:
    - `cold_shared`: identical workspaces on shared store (action coalescing).
    - `cold_divergent_rustc`: fresh shared store with unique leaf `main.rs` per
      workspace, stressing in-flight `rustc_cache` sharing of vendored crates
      (`scale-math`, `scale-fmt`) + `Pool::Rustc` bounded admission.
    """
    validate_bounds(workers, machine_jobs)
    tag = f"cs-t{trial}"
    records: list[dict[str, Any]] = []
    peak_disk = 0.0

    for phase in ("cold_shared", "cold_divergent_rustc"):
        with tempfile.TemporaryDirectory(
            prefix=f"os-cargo-{phase}-{binary_label}-w{workers}-t{trial}-",
            dir=scratch_parent,
        ) as td:
            root = Path(td).resolve()
            env = base_clean_env(root / "xdg")
            shared_store = root / "shared-store"
            workspaces = [root / f"ws-{i:02d}" for i in range(workers)]
            for i, ws in enumerate(workspaces):
                setup_cargo_scale_workspace(
                    ws,
                    tag,
                    bin_prefix=f"ws-{i:02d}" if phase == "cold_divergent_rustc" else "",
                )

            barrier = threading.Barrier(workers + 1, timeout=120)

            def run_one(i: int) -> tuple[float, dict[str, Any], dict[str, Any]]:
                ws = workspaces[i]
                agent_env = dict(env, ANNEAL_STORE_DIR=str(shared_store))
                cmd = [
                    str(binary),
                    "--exec-mode",
                    "hermetic",
                    "--debug-info",
                    "none",
                    "--jobs",
                    str(per_worker_jobs),
                    "--machine-jobs",
                    str(machine_jobs),
                ]
                if phase == "cold_shared":
                    cmd += ["test", "//...", "--json"]
                else:
                    cmd += ["build", "//:ws[bin:np-app]", "--json"]
                barrier.wait()
                t0 = time.monotonic()
                p = subprocess.run(
                    cmd,
                    cwd=ws,
                    env=agent_env,
                    capture_output=True,
                    text=True,
                    timeout=360,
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
                    bin_out = root / f"np-app-{phase}-{i:02d}"
                    exp = subprocess.run(
                        [
                            str(binary),
                            "--exec-mode",
                            "hermetic",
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
                        expected = (
                            f"tag={tag} val=19"
                            if phase == "cold_shared"
                            else f"ws-{i:02d} tag={tag} val=19"
                        )
                        if run_bin.returncode != 0 or run_bin.stdout.strip() != expected:
                            errors.append(
                                f"binary output mismatch: got {run_bin.stdout!r}, expected {expected!r}"
                            )
                        bin_out.unlink(missing_ok=True)

                summary = report.get("summary", {})
                rustc = report.get("rustc", {})
                return (
                    t1,
                    {
                        "agent_id": i,
                        "duration_s": round(t1 - t0, 4),
                        "executed": int(summary.get("executed", 0)),
                        "local_hits": int(summary.get("local_hits", 0)),
                        "rustc_hits": int(rustc.get("hits", 0)),
                        "rustc_misses": int(rustc.get("misses", 0)),
                        "rustc_peer_reuses": int(rustc.get("peer_reuses", 0)),
                        "bin_sha256": bin_sha,
                        "oracle_ok": len(errors) == 0,
                        "errors": errors,
                    },
                    report,
                )

            rss_sampler = RssSampler(os.getpid())
            lease_sampler = LeaseSampler(
                binary, shared_store, workspaces[0], env, machine_jobs
            )
            rss_sampler.start()
            lease_sampler.start()
            try:
                with ThreadPoolExecutor(max_workers=workers) as pool:
                    futs = [pool.submit(run_one, i) for i in range(workers)]
                    ru_before = resource.getrusage(resource.RUSAGE_CHILDREN)
                    t_start = time.monotonic()
                    barrier.wait()
                    outcomes = [f.result() for f in futs]
                    t_end = max(ts for ts, _, _ in outcomes)
                    ru_after = resource.getrusage(resource.RUSAGE_CHILDREN)
            finally:
                peak_rss_mib = rss_sampler.stop()
                lease_obs = lease_sampler.stop()

            agent_recs = [r for _, r, _ in outcomes]
            reports = [rep for _, _, rep in outcomes]
            action_execs: dict[str, int] = {}
            for rep in reports:
                for act in rep.get("actions", []):
                    if act.get("cache") != "local":
                        name = act.get("action", "")
                        action_execs[name] = action_execs.get(name, 0) + 1

            uniq_bins = {r["bin_sha256"] for r in agent_recs if r["bin_sha256"]}
            if phase == "cold_shared":
                if len(uniq_bins) != 1:
                    agent_recs[0]["errors"].append(
                        f"cold_shared expected 1 binary sha, got {len(uniq_bins)}"
                    )
                    agent_recs[0]["oracle_ok"] = False
                noncache_runs = action_execs.get("command_test //:noncacheable_control", 0)
                if noncache_runs != workers:
                    agent_recs[0]["errors"].append(
                        f"noncacheable_control ran {noncache_runs}, expected {workers}"
                    )
                    agent_recs[0]["oracle_ok"] = False
            else:
                if len(uniq_bins) != workers:
                    agent_recs[0]["errors"].append(
                        f"cold_divergent_rustc expected {workers} distinct binaries, got {len(uniq_bins)}"
                    )
                    agent_recs[0]["oracle_ok"] = False

            leaks, pressure = check_resource_leaks(binary, shared_store, workspaces[0], env)
            disk_mib = check_scratch_budget(root)
            peak_disk = max(peak_disk, disk_mib)
            durations = [r["duration_s"] for r in agent_recs]
            load1, _, _ = os.getloadavg()

            records.append(
                {
                    "suite": "cargo_scale",
                    "phase": phase,
                    "binary": binary_label,
                    "workers": workers,
                    "machine_jobs": machine_jobs,
                    "per_worker_jobs": per_worker_jobs,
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
                    "worker_p95_s": round(percentile(durations, 95), 4),
                    "worker_max_s": round(max(durations), 4),
                    "jains_fairness": round(jains_fairness(durations), 4),
                    "executed": sum(r["executed"] for r in agent_recs),
                    "local_hits": sum(r["local_hits"] for r in agent_recs),
                    "rustc_hits": sum(r["rustc_hits"] for r in agent_recs),
                    "rustc_misses": sum(r["rustc_misses"] for r in agent_recs),
                    "rustc_peer_reuses": sum(r["rustc_peer_reuses"] for r in agent_recs),
                    "oracle_passed": sum(1 for r in agent_recs if r["oracle_ok"]),
                    "oracle_total": len(agent_recs),
                    "oracle_failures": sum(1 for r in agent_recs if not r["oracle_ok"]),
                    "sample_errors": [e for r in agent_recs for e in r["errors"]][:5],
                    "resource_leaks": leaks,
                    "leases": lease_obs,
                    "host_load1": round(load1, 2),
                    "host_memory_pressure": pressure,
                    "action_exec_counts": action_execs,
                }
            )

    return records, peak_disk


def setup_pnpm_scale_workspace(
    ws_dir: Path, tarball_url: str, sri: str, marker: str
) -> None:
    """Real multi-package pnpm workspace with external SHA-512 npm dep + det scripts."""
    web = ws_dir / "web"
    (web / "packages" / "client").mkdir(parents=True, exist_ok=True)
    (web / "packages" / "app").mkdir(parents=True, exist_ok=True)

    (web / "pnpm-workspace.yaml").write_text("packages:\n  - 'packages/*'\n", encoding="utf-8")
    (web / "package.json").write_text(
        json.dumps(
            {
                "name": "scale-web",
                "version": "0.1.0",
                "private": True,
                "dependencies": {"tiny": "1.0.0"},
                "scripts": {
                    "build": "tiny && node packages/app/build.js",
                    "test": "node packages/app/test.js",
                },
            },
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )
    (web / "packages" / "client" / "package.json").write_text(
        json.dumps(
            {
                "name": "@scale/client",
                "version": "0.1.0",
                "main": "index.js",
            },
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )
    (web / "packages" / "client" / "index.js").write_text(
        f"const tiny = require('tiny');\nexports.banner = () => 'marker={marker}:tiny=' + tiny;\n",
        encoding="utf-8",
    )
    (web / "packages" / "app" / "package.json").write_text(
        json.dumps(
            {
                "name": "@scale/app",
                "version": "0.1.0",
                "dependencies": {"@scale/client": "workspace:*"},
            },
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )
    (web / "packages" / "app" / "build.js").write_text(
        "const fs = require('node:fs');\n"
        "const { banner } = require('@scale/client');\n"
        "fs.mkdirSync('dist', { recursive: true });\n"
        "fs.writeFileSync('dist/out.txt', banner() + '\\n');\n",
        encoding="utf-8",
    )
    (web / "packages" / "app" / "test.js").write_text(
        "const assert = require('node:assert');\n"
        "const { banner } = require('@scale/client');\n"
        "assert.ok(banner().endsWith(':tiny=42'));\n"
        "console.log('PNPM_SCALE_OK:' + banner());\n",
        encoding="utf-8",
    )
    (web / "pnpm-lock.yaml").write_text(
        f"""lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .:
    dependencies:
      tiny:
        specifier: 1.0.0
        version: 1.0.0

  packages/app:
    dependencies:
      '@scale/client':
        specifier: workspace:*
        version: link:../client

  packages/client: {{}}

packages:

  tiny@1.0.0:
    resolution: {{integrity: {sri}, tarball: {tarball_url}}}
    hasBin: true

snapshots:
  tiny@1.0.0: {{}}
""",
        encoding="utf-8",
    )
    (web / "BUILD").write_text(
        """pnpm_workspace(
    name = "web",
    scripts = {
        "build": {
            "kind": "build",
            "output_dirs": ["dist"],
            "deterministic": True,
        },
        "test": {
            "kind": "test",
            "deterministic": True,
        },
    },
)

genrule(
    name = "bundle_check",
    deps = ["//web:web"],
    outs = ["checked.txt"],
    cmd = "cat dist/out.txt > $(OUTS)",
    deterministic = True,
)
""",
        encoding="utf-8",
    )


def run_pnpm_scale_round(
    binary: Path,
    binary_label: str,
    workers: int,
    machine_jobs: int,
    per_worker_jobs: int,
    trial: int,
    scratch_parent: Path,
) -> tuple[list[dict[str, Any]], float]:
    """2-phase pnpm scale stress: cold_shared + divergent_src_edit."""
    validate_bounds(workers, machine_jobs)
    tgz_bytes, sri = make_npm_tgz_bytes(42)
    records: list[dict[str, Any]] = []
    peak_disk = 0.0

    with tempfile.TemporaryDirectory(
        prefix=f"os-pnpm-{binary_label}-w{workers}-t{trial}-",
        dir=scratch_parent,
    ) as td:
        root = Path(td).resolve()
        env = base_clean_env(root / "xdg")
        shared_store = root / "shared-store"
        workspaces = [root / f"ws-{i:02d}" for i in range(workers)]

        with LocalTarballServer(tgz_bytes) as srv:
            base_marker = f"pnpm-t{trial}"
            for ws in workspaces:
                setup_pnpm_scale_workspace(ws, srv.url, sri, base_marker)

            for phase in ("cold_shared", "divergent_src_edit"):
                if phase == "divergent_src_edit":
                    for i, ws in enumerate(workspaces):
                        (ws / "web" / "packages" / "client" / "index.js").write_text(
                            f"const tiny = require('tiny');\n"
                            f"exports.banner = () => 'marker=ws-{i:02d}-{base_marker}:tiny=' + tiny;\n",
                            encoding="utf-8",
                        )

                barrier = threading.Barrier(workers + 1, timeout=120)

                def run_one(i: int) -> tuple[float, dict[str, Any], dict[str, Any]]:
                    ws = workspaces[i]
                    agent_env = dict(env, ANNEAL_STORE_DIR=str(shared_store))
                    cmd = [
                        str(binary),
                        "--jobs",
                        str(per_worker_jobs),
                        "--machine-jobs",
                        str(machine_jobs),
                        "test",
                        "//...",
                        "--json",
                    ]
                    barrier.wait()
                    t0 = time.monotonic()
                    p = subprocess.run(
                        cmd,
                        cwd=ws,
                        env=agent_env,
                        capture_output=True,
                        text=True,
                        timeout=360,
                    )
                    t1 = time.monotonic()
                    errors: list[str] = []
                    report: dict[str, Any] = {}
                    if p.returncode != 0:
                        errors.append(
                            f"exit {p.returncode}: {(p.stdout + p.stderr)[-300:]}"
                        )
                    elif p.stdout.strip().startswith("{"):
                        report = json.loads(p.stdout)
                    else:
                        errors.append("missing JSON report")

                    if p.returncode == 0:
                        out_file = root / f"pnpm-out-{phase}-{i:02d}.txt"
                        exp = subprocess.run(
                            [
                                str(binary),
                                "build",
                                "//web:bundle_check",
                                "--out",
                                str(out_file),
                                "--json",
                            ],
                            cwd=ws,
                            env=agent_env,
                            capture_output=True,
                            text=True,
                            timeout=60,
                        )
                        if exp.returncode != 0:
                            errors.append(f"export failed: {exp.stderr[-200:]}")
                        else:
                            got = out_file.read_text(encoding="utf-8").strip()
                            expected = (
                                f"marker={base_marker}:tiny=42"
                                if phase == "cold_shared"
                                else f"marker=ws-{i:02d}-{base_marker}:tiny=42"
                            )
                            if got != expected:
                                errors.append(
                                    f"pnpm output mismatch: got {got!r}, expected {expected!r}"
                                )
                            out_file.unlink(missing_ok=True)

                    summary = report.get("summary", {})
                    return (
                        t1,
                        {
                            "agent_id": i,
                            "duration_s": round(t1 - t0, 4),
                            "executed": int(summary.get("executed", 0)),
                            "local_hits": int(summary.get("local_hits", 0)),
                            "oracle_ok": len(errors) == 0,
                            "errors": errors,
                        },
                        report,
                    )

                rss_sampler = RssSampler(os.getpid())
                lease_sampler = LeaseSampler(
                    binary, shared_store, workspaces[0], env, machine_jobs
                )
                rss_sampler.start()
                lease_sampler.start()
                with ThreadPoolExecutor(max_workers=workers) as pool:
                    futs = [pool.submit(run_one, i) for i in range(workers)]
                    ru_before = resource.getrusage(resource.RUSAGE_CHILDREN)
                    t_start = time.monotonic()
                    barrier.wait()
                    outcomes = [f.result() for f in futs]
                    t_end = max(ts for ts, _, _ in outcomes)
                    ru_after = resource.getrusage(resource.RUSAGE_CHILDREN)
                peak_rss_mib = rss_sampler.stop()
                lease_obs = lease_sampler.stop()

                agent_recs = [r for _, r, _ in outcomes]
                reports = [rep for _, _, rep in outcomes]
                action_execs: dict[str, int] = {}
                for rep in reports:
                    for act in rep.get("actions", []):
                        if act.get("cache") != "local":
                            name = act.get("action", "")
                            action_execs[name] = action_execs.get(name, 0) + 1

                leaks, pressure = check_resource_leaks(
                    binary, shared_store, workspaces[0], env
                )
                disk_mib = check_scratch_budget(root)
                peak_disk = max(peak_disk, disk_mib)
                durations = [r["duration_s"] for r in agent_recs]
                load1, _, _ = os.getloadavg()

                records.append(
                    {
                        "suite": "pnpm_scale",
                        "phase": phase,
                        "binary": binary_label,
                        "workers": workers,
                        "machine_jobs": machine_jobs,
                        "per_worker_jobs": per_worker_jobs,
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
                        "worker_p95_s": round(percentile(durations, 95), 4),
                        "worker_max_s": round(max(durations), 4),
                        "jains_fairness": round(jains_fairness(durations), 4),
                        "executed": sum(r["executed"] for r in agent_recs),
                        "local_hits": sum(r["local_hits"] for r in agent_recs),
                        "pnpm_install_executed": action_execs.get(
                            "pnpm_workspace install //web:web", 0
                        ),
                        "pnpm_seed_executed": action_execs.get(
                            "pnpm_workspace store-seed //web:web", 0
                        ),
                        "tarball_http_requests": srv.requests,
                        "oracle_passed": sum(1 for r in agent_recs if r["oracle_ok"]),
                        "oracle_total": len(agent_recs),
                        "oracle_failures": sum(
                            1 for r in agent_recs if not r["oracle_ok"]
                        ),
                        "sample_errors": [e for r in agent_recs for e in r["errors"]][:5],
                        "resource_leaks": leaks,
                        "leases": lease_obs,
                        "host_load1": round(load1, 2),
                        "host_memory_pressure": pressure,
                        "action_exec_counts": action_execs,
                    }
                )

    return records, peak_disk


def run_polyglot_scale_round(
    binary: Path,
    binary_label: str,
    workers: int,
    machine_jobs: int,
    per_worker_jobs: int,
    trial: int,
    scratch_parent: Path,
) -> tuple[dict[str, Any], float]:
    """Simultaneous cold onboard of `examples/polyglot` across 10/20/30 workspaces."""
    validate_bounds(workers, machine_jobs)

    with tempfile.TemporaryDirectory(
        prefix=f"os-poly-{binary_label}-w{workers}-t{trial}-",
        dir=scratch_parent,
    ) as td:
        root = Path(td).resolve()
        env = base_clean_env(root / "xdg")
        shared_store = root / "shared-store"
        workspaces = [root / f"ws-{i:02d}" for i in range(workers)]
        for ws in workspaces:
            copy_polyglot_workspace(EXAMPLE_POLYGLOT, ws)

        barrier = threading.Barrier(workers + 1, timeout=120)

        def run_one(i: int) -> tuple[float, dict[str, Any], dict[str, Any]]:
            ws = workspaces[i]
            agent_env = dict(env, ANNEAL_STORE_DIR=str(shared_store))
            cmd = [
                str(binary),
                "--exec-mode",
                "hermetic",
                "--debug-info",
                "none",
                "--jobs",
                str(per_worker_jobs),
                "--machine-jobs",
                str(machine_jobs),
                "test",
                "//...",
                "--json",
            ]
            barrier.wait()
            t0 = time.monotonic()
            p = subprocess.run(
                cmd,
                cwd=ws,
                env=agent_env,
                capture_output=True,
                text=True,
                timeout=360,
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

            archive_sha: str | None = None
            if p.returncode == 0:
                archive = root / f"poly-{i:02d}.tar.gz"
                exp = subprocess.run(
                    [
                        str(binary),
                        "--exec-mode",
                        "hermetic",
                        "--debug-info",
                        "none",
                        "build",
                        "//release:bundle",
                        "--out",
                        str(archive),
                        "--json",
                    ],
                    cwd=ws,
                    env=agent_env,
                    capture_output=True,
                    text=True,
                    timeout=60,
                )
                if exp.returncode != 0:
                    errors.append(f"bundle export failed: {exp.stderr[-200:]}")
                else:
                    spec = AgentTaskSpec(
                        phase="cold_onboard",
                        agent_id=i,
                        edit_kind="baseline",
                        should_pass=True,
                    )
                    verdict = verify_release_bundle(archive, spec)
                    archive_sha = verdict.archive_sha256
                    errors.extend(verdict.errors)
                    archive.unlink(missing_ok=True)

            summary = report.get("summary", {})
            rustc = report.get("rustc", {})
            return (
                t1,
                {
                    "agent_id": i,
                    "duration_s": round(t1 - t0, 4),
                    "executed": int(summary.get("executed", 0)),
                    "local_hits": int(summary.get("local_hits", 0)),
                    "rustc_hits": int(rustc.get("hits", 0)),
                    "rustc_misses": int(rustc.get("misses", 0)),
                    "archive_sha256": archive_sha,
                    "oracle_ok": len(errors) == 0,
                    "errors": errors,
                },
                report,
            )

        rss_sampler = RssSampler(os.getpid())
        lease_sampler = LeaseSampler(
            binary, shared_store, workspaces[0], env, machine_jobs
        )
        rss_sampler.start()
        lease_sampler.start()
        try:
            with ThreadPoolExecutor(max_workers=workers) as pool:
                futs = [pool.submit(run_one, i) for i in range(workers)]
                ru_before = resource.getrusage(resource.RUSAGE_CHILDREN)
                t_start = time.monotonic()
                barrier.wait()
                outcomes = [f.result() for f in futs]
                t_end = max(ts for ts, _, _ in outcomes)
                ru_after = resource.getrusage(resource.RUSAGE_CHILDREN)
        finally:
            peak_rss_mib = rss_sampler.stop()
            lease_obs = lease_sampler.stop()

        agent_recs = [r for _, r, _ in outcomes]
        reports = [rep for _, _, rep in outcomes]
        action_execs: dict[str, int] = {}
        for rep in reports:
            for act in rep.get("actions", []):
                if act.get("cache") != "local":
                    name = act.get("action", "")
                    action_execs[name] = action_execs.get(name, 0) + 1

        uniq_archives = {r["archive_sha256"] for r in agent_recs if r["archive_sha256"]}
        if len(uniq_archives) != 1:
            agent_recs[0]["errors"].append(
                f"expected 1 unique release bundle digest, got {len(uniq_archives)}"
            )
            agent_recs[0]["oracle_ok"] = False

        leaks, pressure = check_resource_leaks(binary, shared_store, workspaces[0], env)
        disk_mib = check_scratch_budget(root)
        durations = [r["duration_s"] for r in agent_recs]
        load1, _, _ = os.getloadavg()

        record = {
            "suite": "polyglot_scale",
            "phase": "cold_onboard",
            "binary": binary_label,
            "workers": workers,
            "machine_jobs": machine_jobs,
            "per_worker_jobs": per_worker_jobs,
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
            "worker_p95_s": round(percentile(durations, 95), 4),
            "worker_max_s": round(max(durations), 4),
            "jains_fairness": round(jains_fairness(durations), 4),
            "executed": sum(r["executed"] for r in agent_recs),
            "local_hits": sum(r["local_hits"] for r in agent_recs),
            "pnpm_install_executed": action_execs.get(
                "pnpm_workspace install //web:web", 0
            ),
            "oracle_passed": sum(1 for r in agent_recs if r["oracle_ok"]),
            "oracle_total": len(agent_recs),
            "oracle_failures": sum(1 for r in agent_recs if not r["oracle_ok"]),
            "sample_errors": [e for r in agent_recs for e in r["errors"]][:5],
            "resource_leaks": leaks,
            "leases": lease_obs,
            "host_load1": round(load1, 2),
            "host_memory_pressure": pressure,
            "action_exec_counts": action_execs,
        }
        return record, disk_mib


def summarize_records(records: list[dict[str, Any]]) -> list[dict[str, Any]]:
    grouped: dict[tuple[str, str, int, str], list[dict[str, Any]]] = {}
    for rec in records:
        key = (rec["suite"], rec["phase"], rec["workers"], rec["binary"])
        grouped.setdefault(key, []).append(rec)

    out: list[dict[str, Any]] = []
    for (suite, phase, workers, binary), recs in sorted(grouped.items()):
        out.append(
            {
                "suite": suite,
                "phase": phase,
                "workers": workers,
                "binary": binary,
                "trials": len(recs),
                "median_wall_s": round(statistics.median(r["wall_s"] for r in recs), 3),
                "median_cpu_total_s": round(
                    statistics.median(r["cpu_total_s"] for r in recs), 3
                ),
                "median_cpu_sys_s": round(
                    statistics.median(r["cpu_sys_s"] for r in recs), 3
                ),
                "median_peak_rss_mib": round(
                    statistics.median(r["peak_rss_mib"] for r in recs), 1
                ),
                "median_disk_mib": round(
                    statistics.median(r["disk_logical_mib"] for r in recs), 1
                ),
                "median_worker_p50_s": round(
                    statistics.median(r["worker_p50_s"] for r in recs), 3
                ),
                "median_worker_p95_s": round(
                    statistics.median(r["worker_p95_s"] for r in recs), 3
                ),
                "median_jains_fairness": round(
                    statistics.median(r["jains_fairness"] for r in recs), 4
                ),
                "median_executed": round(
                    statistics.median(r["executed"] for r in recs), 1
                ),
                "median_local_hits": round(
                    statistics.median(r["local_hits"] for r in recs), 1
                ),
                "max_action_active": max(
                    r["leases"]["max_action_active"] for r in recs
                ),
                "max_rustc_active": max(r["leases"]["max_rustc_active"] for r in recs),
                "max_waiters": max(r["leases"]["max_total_waiters"] for r in recs),
                "budget_limit_violations": sum(
                    r["leases"]["budget_limit_violations"] for r in recs
                ),
                "oracle_failures": sum(r["oracle_failures"] for r in recs),
                "resource_leaks": sum(max(0, r["resource_leaks"]) for r in recs),
            }
        )
    return out


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description="10/20/30 simultaneous Anneal scale harness")
    p.add_argument("--before", type=Path, help="Baseline anneal binary")
    p.add_argument("--after", type=Path, help="Candidate anneal binary")
    p.add_argument(
        "--workers",
        default="10,20,30",
        help="Comma-separated worker counts (1..=30, default 10,20,30)",
    )
    p.add_argument(
        "--suites",
        default="scalable_dag,cargo_scale,pnpm_scale,polyglot_scale",
        help="Comma-separated suites to run",
    )
    p.add_argument("--machine-jobs", type=int, default=4, help="Bounded <= 4")
    p.add_argument("--per-worker-jobs", type=int, default=2, help="Per-workspace --jobs")
    p.add_argument("--trials", type=int, default=1)
    p.add_argument(
        "--scratch-dir",
        type=Path,
        default=REPO_ROOT / "target" / "outcomes" / "scale",
    )
    p.add_argument("--json-out", type=Path)
    p.add_argument("--jsonl-out", type=Path)
    return p.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    worker_counts = [int(x.strip()) for x in args.workers.split(",") if x.strip()]
    suites = [s.strip() for s in args.suites.split(",") if s.strip()]
    for w in worker_counts:
        validate_bounds(w, args.machine_jobs)

    binaries: list[tuple[str, Path]] = []
    if args.before:
        binaries.append(("before", args.before.resolve()))
    if args.after:
        binaries.append(("after", args.after.resolve()))
    if not binaries:
        raise SystemExit("Pass at least one of --before or --after")
    for label, path in binaries:
        if not path.is_file():
            raise SystemExit(f"missing {label} binary: {path}")

    scratch = args.scratch_dir.resolve()
    scratch.mkdir(parents=True, exist_ok=True)
    scratch = Path(tempfile.mkdtemp(prefix="scale-", dir=scratch))
    all_records: list[dict[str, Any]] = []
    peak_scratch_mib = 0.0

    def emit(rec: dict[str, Any]) -> None:
        all_records.append(rec)
        if args.jsonl_out:
            args.jsonl_out.parent.mkdir(parents=True, exist_ok=True)
            with args.jsonl_out.open("a", encoding="utf-8") as fh:
                fh.write(json.dumps(rec) + "\n")
        print(
            f"[{rec['suite']}:{rec['phase']}] {rec['binary']} w={rec['workers']} t={rec['trial']} "
            f"wall={rec['wall_s']}s cpu={rec['cpu_total_s']}s (sys={rec['cpu_sys_s']}s) "
            f"rss={rec['peak_rss_mib']}MiB disk={rec['disk_logical_mib']}MiB "
            f"exec={rec['executed']} hits={rec['local_hits']} "
            f"leases(act={rec['leases']['max_action_active']},rustc={rec['leases']['max_rustc_active']},"
            f"wait={rec['leases']['max_total_waiters']}) "
            f"fails={rec['oracle_failures']} leaks={rec['resource_leaks']}",
            flush=True,
        )

    try:
        for trial in range(1, args.trials + 1):
            order = binaries if trial % 2 == 1 else list(reversed(binaries))
            for workers in worker_counts:
                for suite in suites:
                    for label, binary in order:
                        if suite == "scalable_dag":
                            rec, disk = run_scalable_dag_round(
                                binary,
                                label,
                                workers,
                                args.machine_jobs,
                                args.per_worker_jobs,
                                trial,
                                scratch,
                            )
                            peak_scratch_mib = max(peak_scratch_mib, disk)
                            emit(rec)
                        elif suite == "cargo_scale":
                            recs, disk = run_cargo_scale_round(
                                binary,
                                label,
                                workers,
                                args.machine_jobs,
                                args.per_worker_jobs,
                                trial,
                                scratch,
                            )
                            peak_scratch_mib = max(peak_scratch_mib, disk)
                            for rec in recs:
                                emit(rec)
                        elif suite == "pnpm_scale":
                            recs, disk = run_pnpm_scale_round(
                                binary,
                                label,
                                workers,
                                args.machine_jobs,
                                args.per_worker_jobs,
                                trial,
                                scratch,
                            )
                            peak_scratch_mib = max(peak_scratch_mib, disk)
                            for rec in recs:
                                emit(rec)
                        elif suite == "polyglot_scale":
                            rec, disk = run_polyglot_scale_round(
                                binary,
                                label,
                                workers,
                                args.machine_jobs,
                                args.per_worker_jobs,
                                trial,
                                scratch,
                            )
                            peak_scratch_mib = max(peak_scratch_mib, disk)
                            emit(rec)
                        else:
                            raise ValueError(f"unknown suite: {suite}")
    finally:
        shutil.rmtree(scratch, ignore_errors=True)

    summary = {
        "host": {
            "platform": platform.platform(),
            "machine": platform.machine(),
            "cpus": os.cpu_count(),
        },
        "config": {
            "workers": worker_counts,
            "suites": suites,
            "machine_jobs": args.machine_jobs,
            "per_worker_jobs": args.per_worker_jobs,
            "trials": args.trials,
            "max_scratch_mib": MAX_SCRATCH_MIB,
            "peak_scratch_mib": round(peak_scratch_mib, 2),
        },
        "summary": summarize_records(all_records),
    }
    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
