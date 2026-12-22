"""Measured `anneal` processes, RSS telemetry, and barrier-started concurrent batches.

Shared by the assurance and integrity runners: per-process wall clock, user/sys
CPU and peak RSS via `os.wait4`; a process-tree RSS sampler for aggregate
concurrent memory pressure; `anneal build --json` result normalization; and
deterministic git fixtures.
"""

from __future__ import annotations

import json
import os
import statistics
import subprocess
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any, Callable

from .records import extract_failed_actions


def init_deterministic_git_repo(repo_dir: Path, *, author: str, message: str) -> None:
    """Commit everything under `repo_dir` with fixed identity, dates, and no user config."""
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(
        {
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_AUTHOR_NAME": author,
            "GIT_AUTHOR_EMAIL": "bench@anneal.invalid",
            "GIT_COMMITTER_NAME": author,
            "GIT_COMMITTER_EMAIL": "bench@anneal.invalid",
            "GIT_AUTHOR_DATE": "2000-01-01T00:00:00Z",
            "GIT_COMMITTER_DATE": "2000-01-01T00:00:00Z",
        }
    )
    subprocess.run(["git", "init", "-q", "-b", "main"], cwd=repo_dir, env=env, check=True)
    subprocess.run(["git", "add", "-A"], cwd=repo_dir, env=env, check=True)
    subprocess.run(["git", "commit", "-q", "-m", message], cwd=repo_dir, env=env, check=True)


def rusage_maxrss_bytes(ru_maxrss: int) -> int:
    """Normalize `rusage.ru_maxrss` to bytes (bytes on macOS, KiB on Linux)."""
    if sys.platform == "darwin":
        return int(ru_maxrss)
    return int(ru_maxrss) * 1024


def run_process_measured(
    cmd: list[str],
    *,
    cwd: Path,
    env: dict[str, str],
    timeout_s: int = 180,
    pid_sink: list[int] | None = None,
) -> dict[str, Any]:
    """Execute a subprocess and capture wall clock, user/sys CPU, and peak RSS via wait4."""
    t0 = time.perf_counter()
    proc = subprocess.Popen(cmd, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    if pid_sink is not None:
        pid_sink.append(proc.pid)

    stdout_chunks: list[bytes] = []
    stderr_chunks: list[bytes] = []

    def _drain(stream: Any, sink: list[bytes]) -> None:
        try:
            while True:
                data = stream.read(65536)
                if not data:
                    break
                sink.append(data)
        finally:
            try:
                stream.close()
            except OSError:
                pass

    t_out = threading.Thread(target=_drain, args=(proc.stdout, stdout_chunks), daemon=True)
    t_err = threading.Thread(target=_drain, args=(proc.stderr, stderr_chunks), daemon=True)
    t_out.start()
    t_err.start()

    timed_out = False
    rusage = None
    status = 0

    def _kill_on_timeout() -> None:
        nonlocal timed_out
        timed_out = True
        try:
            proc.kill()
        except OSError:
            pass

    timer = threading.Timer(timeout_s, _kill_on_timeout)
    timer.start()
    try:
        _pid, status, rusage = os.wait4(proc.pid, 0)
    finally:
        timer.cancel()
        t_out.join(timeout=5)
        t_err.join(timeout=5)

    elapsed_ms = round((time.perf_counter() - t0) * 1000.0, 2)
    if os.WIFEXITED(status):
        rc = os.WEXITSTATUS(status)
    elif os.WIFSIGNALED(status):
        rc = -os.WTERMSIG(status)
    else:
        rc = -1

    # Sync Popen internal returncode so __del__ does not warn or re-wait
    proc.returncode = rc

    return {
        "returncode": rc,
        "timed_out": timed_out,
        "elapsed_ms": elapsed_ms,
        "peak_rss_bytes": rusage_maxrss_bytes(rusage.ru_maxrss) if rusage is not None else 0,
        "user_cpu_ms": round(rusage.ru_utime * 1000.0, 2) if rusage is not None else 0.0,
        "sys_cpu_ms": round(rusage.ru_stime * 1000.0, 2) if rusage is not None else 0.0,
        "stdout": b"".join(stdout_chunks).decode("utf-8", errors="replace"),
        "stderr": b"".join(stderr_chunks).decode("utf-8", errors="replace"),
    }


def parse_ps_rss_snapshot(ps_output: str, root_pids: set[int]) -> tuple[int, int]:
    """Sum RSS (bytes) and process count across all descendants of `root_pids`."""
    if not root_pids:
        return 0, 0
    children: dict[int, list[int]] = {}
    rss_kib: dict[int, int] = {}
    for line in ps_output.splitlines():
        parts = line.strip().split()
        if len(parts) < 3:
            continue
        try:
            pid = int(parts[0])
            ppid = int(parts[1])
            rss = int(parts[2])
        except ValueError:
            continue
        rss_kib[pid] = rss
        children.setdefault(ppid, []).append(pid)

    visited: set[int] = set()
    stack = [pid for pid in root_pids if pid in rss_kib]
    while stack:
        cur = stack.pop()
        if cur in visited:
            continue
        visited.add(cur)
        for ch in children.get(cur, ()):
            if ch not in visited:
                stack.append(ch)
    total_bytes = sum(rss_kib.get(pid, 0) for pid in visited) * 1024
    return total_bytes, len(visited)


class ConcurrentRssMonitor:
    """Background sampler tracking aggregate RSS of concurrent worker process trees."""

    def __init__(self, pid_provider: Any, interval_s: float = 0.08) -> None:
        self._pid_provider = pid_provider
        self._interval_s = interval_s
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None
        self.peak_rss_bytes = 0
        self.peak_process_count = 0
        self.samples = 0

    def start(self) -> None:
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._thread.start()

    def stop(self) -> dict[str, Any]:
        self._stop.set()
        if self._thread is not None:
            self._thread.join(timeout=2.0)
        return {
            "peak_aggregate_rss_bytes": self.peak_rss_bytes,
            "peak_aggregate_rss_mib": round(self.peak_rss_bytes / (1024.0 * 1024.0), 2),
            "peak_process_count": self.peak_process_count,
            "samples": self.samples,
        }

    def _run(self) -> None:
        while not self._stop.is_set():
            pids = set(self._pid_provider())
            if pids:
                try:
                    proc = subprocess.run(
                        ["ps", "-axo", "pid=,ppid=,rss="],
                        capture_output=True,
                        text=True,
                        timeout=1.5,
                    )
                    if proc.returncode == 0:
                        rss_bytes, count = parse_ps_rss_snapshot(proc.stdout, pids)
                        self.samples += 1
                        if rss_bytes > self.peak_rss_bytes:
                            self.peak_rss_bytes = rss_bytes
                        if count > self.peak_process_count:
                            self.peak_process_count = count
                except Exception:  # noqa: BLE001
                    pass
            self._stop.wait(self._interval_s)


def parse_json_stdout(stdout: str) -> dict[str, Any] | None:
    if not stdout.strip():
        return None
    try:
        return json.loads(stdout)
    except json.JSONDecodeError:
        return None


def extract_action_cache_map(parsed: dict[str, Any] | None) -> dict[str, str]:
    if not parsed:
        return {}
    out: dict[str, str] = {}
    for row in parsed.get("actions") or []:
        if isinstance(row, dict) and isinstance(row.get("action"), str):
            out[row["action"]] = str(row.get("cache", ""))
    return out


def run_anneal_build(
    *,
    anneal_bin: Path,
    ws: Path,
    store_dir: Path,
    env: dict[str, str],
    target: str,
    extra_global_flags: list[str] | None = None,
    pid_sink: list[int] | None = None,
    timeout_s: int = 180,
    action_cache_map: bool = False,
) -> dict[str, Any]:
    """Run `anneal build <target> --json` measured, and normalize its summary counts."""
    cmd = [
        str(anneal_bin.resolve()),
        "--store-dir",
        str(store_dir),
        *(extra_global_flags or []),
        "build",
        target,
        "--json",
    ]
    proc = run_process_measured(cmd, cwd=ws, env=env, timeout_s=timeout_s, pid_sink=pid_sink)
    parsed = parse_json_stdout(proc["stdout"])
    summary = (parsed or {}).get("summary") or {}
    ok = proc["returncode"] == 0 and bool((parsed or {}).get("ok", False))
    result = {
        "returncode": proc["returncode"],
        "timed_out": proc["timed_out"],
        "ok": ok,
        "elapsed_ms": proc["elapsed_ms"],
        "peak_rss_bytes": proc["peak_rss_bytes"],
        "peak_rss_mib": round(proc["peak_rss_bytes"] / (1024.0 * 1024.0), 2),
        "user_cpu_ms": proc["user_cpu_ms"],
        "sys_cpu_ms": proc["sys_cpu_ms"],
        "executed": int(summary.get("executed", 0)),
        "local_hits": int(summary.get("local_hits", 0)),
        "remote_hits": int(summary.get("remote_hits", 0)),
        "skipped": int(summary.get("skipped", 0)),
    }
    if action_cache_map:
        result["action_cache_map"] = extract_action_cache_map(parsed)
    result["failed_actions"] = extract_failed_actions(parsed)
    result["stderr_head"] = (proc["stderr"] or "").strip()[:300]
    return result


def run_reproducibility_check(
    *,
    anneal_bin: Path,
    ws: Path,
    store_dir: Path,
    env: dict[str, str],
    target: str,
    timeout_s: int,
) -> tuple[dict[str, Any], dict[str, Any]]:
    """Run `anneal --local-assurance validated reproducibility check`; return (process, report)."""
    proc = run_process_measured(
        [
            str(anneal_bin.resolve()),
            "--store-dir",
            str(store_dir),
            "--local-assurance",
            "validated",
            "reproducibility",
            "check",
            target,
            "--json",
        ],
        cwd=ws,
        env=env,
        timeout_s=timeout_s,
    )
    return proc, parse_json_stdout(proc["stdout"]) or {}


def run_concurrent_batch(
    n: int,
    run_worker: Callable[[int, list[int]], dict[str, Any]],
    *,
    rss_interval_s: float = 0.015,
) -> dict[str, Any]:
    """Start `n` workers behind a barrier and aggregate latency, CPU, RSS and cache counts.

    `run_worker(idx, pid_sink)` runs one worker's measured build(s); every pid it
    appends to `pid_sink` is tracked by the aggregate RSS monitor. Each result
    must carry the `run_anneal_build` keys. `makespan_ms` covers exactly the
    `run_worker` calls.
    """
    barrier = threading.Barrier(n)
    active_pids: list[int] = []
    pid_lock = threading.Lock()

    def _get_pids() -> list[int]:
        with pid_lock:
            return list(active_pids)

    class _SyncList(list):
        def append(self, val: int) -> None:
            super().append(val)
            with pid_lock:
                active_pids.append(val)

    def _worker(idx: int) -> dict[str, Any]:
        sync_pids = _SyncList()
        barrier.wait()
        res = run_worker(idx, sync_pids)
        res["worker_id"] = idx
        return res

    rss_monitor = ConcurrentRssMonitor(_get_pids, interval_s=rss_interval_s)
    rss_monitor.start()
    t0 = time.perf_counter()
    with ThreadPoolExecutor(max_workers=n) as pool:
        worker_results = list(pool.map(_worker, range(n)))
    makespan_ms = round((time.perf_counter() - t0) * 1000.0, 2)
    rss_stats = rss_monitor.stop()

    worker_times = [w["elapsed_ms"] for w in worker_results]
    peak_rss = [w["peak_rss_bytes"] for w in worker_results]
    return {
        "workers": n,
        "makespan_ms": makespan_ms,
        "throughput_builds_per_sec": round(n / (makespan_ms / 1000.0), 3) if makespan_ms > 0 else 0.0,
        "worker_elapsed_min_ms": min(worker_times),
        "worker_elapsed_median_ms": round(statistics.median(worker_times), 2),
        "worker_elapsed_max_ms": max(worker_times),
        "all_ok": all(w["ok"] for w in worker_results),
        "failed_workers": sum(1 for w in worker_results if not w["ok"]),
        "total_executed": sum(w["executed"] for w in worker_results),
        "total_local_hits": sum(w["local_hits"] for w in worker_results),
        "max_worker_peak_rss_mib": round(max(peak_rss) / (1024.0 * 1024.0), 2),
        "sum_worker_peak_rss_mib": round(sum(peak_rss) / (1024.0 * 1024.0), 2),
        "aggregate_rss_monitor": rss_stats,
        "total_user_cpu_ms": round(sum(w["user_cpu_ms"] for w in worker_results), 2),
        "total_sys_cpu_ms": round(sum(w["sys_cpu_ms"] for w in worker_results), 2),
        "worker_results": worker_results,
    }
