"""Synchronized multi-worktree incremental Rust test edit benchmark (macOS/Linux)."""

from __future__ import annotations

import argparse
import contextlib
import json
import math
import os
import resource
import runpy
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

BENCH = runpy.run_path(str(Path(__file__).with_name("bench-agents.py")))
VALID_TOOLS = ("cargo", "anneal")
SCHEMA_VERSION = 2
IO_LIMITATIONS = (
    "RUSAGE_CHILDREN ru_inblock/ru_oublock on Linux count 512B backing-store block ops "
    "for waited descendants. Page-cache hits, tmpfs and delayed writeback may be omitted."
    if sys.platform.startswith("linux")
    else "RUSAGE_CHILDREN ru_inblock/ru_oublock on macOS count filesystem block ops "
    "(not byte totals) for waited descendants; unified buffer cache hits, APFS clones, "
    "and async writeback often report 0; unprivileged stdlib cannot sum descendant disk bytes."
)
FOOTPRINT_CAVEATS = (
    "Logical byte and allocated 512B block sums across unique inodes; reflinks or "
    "filesystem compression can make physical disk consumption lower than inode sums."
    if sys.platform.startswith("linux")
    else "Logical byte and allocated 512B block sums across unique inodes; on APFS, "
    "CoW clones have distinct inodes that each report full st_size/st_blocks, so summed "
    "worktree+store totals are an upper bound on physical disk blocks."
)
RSS_ESTIMATE_CAVEATS = (
    "Sampled sum of descendant RSS at fixed polling intervals; double-counts shared "
    "pages (shared libraries, mmap, CoW), can miss sub-interval peaks, and excludes "
    "reparented orphans. Treated as an estimate, not exact cgroup memory.peak."
)


def parse_tools(raw: str) -> list[str]:
    tools = [part.strip() for part in raw.split(",") if part.strip()]
    if not tools or len(tools) != len(set(tools)) or any(t not in VALID_TOOLS for t in tools):
        raise argparse.ArgumentTypeError(
            f"expected comma-separated subset of {','.join(VALID_TOOLS)}"
        )
    return tools


def clean_env() -> dict[str, str]:
    """Scrub ambient Cargo/Rust/Anneal/Git/XDG overrides; preserve toolchain manifest."""
    manifest = os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST")
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("ANNEAL_", "GIT_", "CARGO_", "RUSTC_"))
        and k not in ("RUSTFLAGS", "RUSTDOCFLAGS", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "CI")
    }
    # Leave wrapper variables absent. Cargo 1.95 tries to fingerprint an
    # empty path if they are set to "", disabling its compiler probe cache.
    env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
    if manifest:
        env["ANNEAL_TOOLCHAIN_MANIFEST"] = manifest
    return env


def _sparse_index_relpath(crate_name: str) -> Path:
    low = crate_name.lower()
    if len(low) == 1:
        return Path("1") / low
    if len(low) == 2:
        return Path("2") / low
    if len(low) == 3:
        return Path("3") / low[0] / low
    return Path(low[:2]) / low[2:4] / low


def seed_cargo_home(
    lock_path: Path, source_cargo_home: Path, dest_cargo_home: Path
) -> dict:
    """Copy locked crates.io archives and sparse index entries into an isolated CARGO_HOME."""
    lock = tomllib.loads(lock_path.read_text(encoding="utf-8"))
    packages = [
        (pkg["name"], pkg["version"])
        for pkg in lock.get("package", [])
        if str(pkg.get("source", "")).startswith("registry+")
    ]
    cache_root = source_cargo_home / "registry" / "cache"
    index_root = source_cargo_home / "registry" / "index"
    candidate_dirs = (
        sorted(p for p in cache_root.iterdir() if p.is_dir())
        if cache_root.is_dir()
        else []
    )
    chosen_index = None
    best_missing: list[str] = [f"{n}-{v}.crate" for n, v in packages]
    for cand in candidate_dirs:
        missing = [
            f"{n}-{v}.crate"
            for n, v in packages
            if not (cand / f"{n}-{v}.crate").is_file()
        ]
        if len(missing) < len(best_missing):
            best_missing = missing
            chosen_index = cand.name
        if not missing:
            break

    if not chosen_index or best_missing:
        return {
            "seeded_crates": 0,
            "required_crates": len(packages),
            "missing_crates": best_missing,
            "missing_index_entries": [],
            "index_dir": chosen_index,
            "cargo_offline_ready": False,
            "anneal_offline_ready": False,
        }

    src_cache = cache_root / chosen_index
    dst_cache = dest_cargo_home / "registry" / "cache" / chosen_index
    dst_cache.mkdir(parents=True, exist_ok=True)

    src_idx = index_root / chosen_index
    dst_idx = dest_cargo_home / "registry" / "index" / chosen_index
    has_index_config = (src_idx / "config.json").is_file()
    if has_index_config:
        dst_idx.mkdir(parents=True, exist_ok=True)
        for meta in ("config.json", ".last-updated"):
            if (src_idx / meta).is_file():
                shutil.copy2(src_idx / meta, dst_idx / meta)

    missing_index: list[str] = []
    seen_names: set[str] = set()
    for name, version in packages:
        fname = f"{name}-{version}.crate"
        shutil.copy2(src_cache / fname, dst_cache / fname)
        if has_index_config and name not in seen_names:
            seen_names.add(name)
            rel = _sparse_index_relpath(name)
            src_entry = src_idx / ".cache" / rel
            if src_entry.is_file():
                dst_entry = dst_idx / ".cache" / rel
                dst_entry.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(src_entry, dst_entry)
            else:
                missing_index.append(name)

    return {
        "seeded_crates": len(packages),
        "required_crates": len(packages),
        "missing_crates": [],
        "missing_index_entries": missing_index,
        "index_dir": chosen_index,
        "cargo_offline_ready": has_index_config and not missing_index,
        "anneal_offline_ready": True,
    }


def run_cmd(
    cwd: Path,
    args: list[str],
    env: dict[str, str],
    *,
    allow_failure: bool = False,
) -> tuple[str, str, int]:
    res = subprocess.run(
        args, cwd=cwd, env=env, text=True, capture_output=True, check=False, timeout=600
    )
    if res.returncode and not allow_failure:
        raise RuntimeError(
            f"{args} in {cwd} failed ({res.returncode}):\n"
            f"{res.stdout[-2500:]}\n{res.stderr[-2500:]}"
        )
    return res.stdout, res.stderr, res.returncode


def conflict_tokens(tag: str) -> tuple[str, str]:
    """Return unique (actual, expected) assertion tokens for a conflicting fail edit."""
    return f"conflict-actual-{tag}", f"conflict-expected-{tag}"


def apply_edit(tree: Path, base: str, tag: str, *, fail_conflict: bool = False) -> None:
    src = tree / "src/lib.rs"
    prev_mtime = src.stat().st_mtime_ns
    if fail_conflict:
        actual_tok, expected_tok = conflict_tokens(tag)
        body = (
            f"{base}\n"
            f'fn edited() -> &\'static str {{ "{actual_tok}" }}\n'
            f'#[test] fn changed() {{ assert_eq!(edited(), "{expected_tok}"); current(); }}\n'
        )
    else:
        body = (
            f"{base}\n"
            f'fn edited() -> &\'static str {{ "{tag}" }}\n'
            f'#[test] fn changed() {{ assert_eq!(edited(), "{tag}"); current(); }}\n'
        )
    src.write_text(body, encoding="utf-8")
    if src.stat().st_mtime_ns <= prev_mtime:
        bump = prev_mtime + 1_000_000
        os.utime(src, ns=(bump, bump))


def verify_and_parse(
    tool: str,
    tree: Path,
    stdout: str,
    stderr: str,
    *,
    returncode: int = 0,
    expected_outcome: str = "pass",
    expected_tokens: tuple[str, ...] = (),
    forbidden_tokens: tuple[str, ...] = (),
) -> dict:
    if expected_outcome not in ("pass", "fail"):
        raise ValueError(f"unsupported expected_outcome: {expected_outcome!r}")

    if tool == "cargo":
        compiled_units = sum(
            1 for line in stderr.splitlines() if line.lstrip().startswith("Compiling ")
        )
        if expected_outcome == "pass":
            if (
                returncode != 0
                or "Compiling report " not in stderr
                or "running 1 test" not in stdout
                or "test changed ... ok" not in stdout
                or "test result: ok. 1 passed; 0 failed;" not in stdout
            ):
                raise RuntimeError(
                    f"cargo did not compile and pass `changed` in {tree} (rc={returncode}):\n"
                    f"{stdout[-2000:]}\n{stderr[-2000:]}"
                )
            return {
                "expected_outcome": "pass",
                "observed_outcome": "pass",
                "compiled_units": compiled_units,
                "result_verified": True,
            }
        # Conflicting failure expectation for Cargo.
        if (
            returncode == 0
            or "Compiling report " not in stderr
            or "running 1 test" not in stdout
            or "test changed ... FAILED" not in stdout
            or "test result: FAILED. 0 passed; 1 failed;" not in stdout
        ):
            raise RuntimeError(
                f"cargo did not compile and fail `changed` as expected in {tree} (rc={returncode}):\n"
                f"{stdout[-2000:]}\n{stderr[-2000:]}"
            )
        for tok in expected_tokens:
            if tok not in stdout:
                raise RuntimeError(
                    f"cargo conflict failure in {tree} missing expected token {tok!r}:\n"
                    f"{stdout[-2000:]}"
                )
        for tok in forbidden_tokens:
            if tok and tok in stdout:
                raise RuntimeError(
                    f"cargo cross-contamination in {tree}: found sibling token {tok!r}:\n"
                    f"{stdout[-2000:]}"
                )
        return {
            "expected_outcome": "fail",
            "observed_outcome": "fail",
            "compiled_units": compiled_units,
            "verified_tokens": list(expected_tokens),
            "result_verified": True,
        }

    try:
        report = json.loads(stdout)
    except json.JSONDecodeError as exc:
        raise RuntimeError(
            f"anneal emitted invalid JSON in {tree} (rc={returncode}): {exc}\n"
            f"{stdout[-1500:]}\n{stderr[-1500:]}"
        ) from exc

    actions = report.get("actions") or []
    tests = [a for a in actions if a.get("test_exit") is not None]
    summary = report.get("summary") or {}

    if expected_outcome == "pass":
        if (
            returncode != 0
            or not report.get("ok")
            or len(tests) != 1
            or tests[0].get("test_exit") != 0
            or tests[0].get("cache") != "none"
        ):
            raise RuntimeError(
                f"anneal did not execute and pass `changed` in {tree} (rc={returncode}): {report}"
            )
        observed_outcome = "pass"
        verified_tokens: list[str] = []
    else:
        if (
            returncode == 0
            or report.get("ok")
            or len(tests) != 1
            or tests[0].get("code") != "test_failed"
            or not tests[0].get("test_exit")
            or tests[0].get("cache") != "none"
        ):
            raise RuntimeError(
                f"anneal did not execute and fail `changed` as expected in {tree} (rc={returncode}): {report}"
            )
        failed_names = {
            c.get("name") for c in (tests[0].get("failed_cases") or []) if isinstance(c, dict)
        }
        message = tests[0].get("message") or ""
        if "changed" not in failed_names and "test changed ... FAILED" not in message:
            raise RuntimeError(
                f"anneal conflict failure in {tree} did not report failed case `changed`: {tests[0]}"
            )
        for tok in expected_tokens:
            if tok not in message:
                raise RuntimeError(
                    f"anneal conflict failure in {tree} missing expected token {tok!r}:\n"
                    f"{message[-2000:]}"
                )
        for tok in forbidden_tokens:
            if tok and tok in message:
                raise RuntimeError(
                    f"anneal cross-contamination in {tree}: found sibling token {tok!r}:\n"
                    f"{message[-2000:]}"
                )
        observed_outcome = "fail"
        verified_tokens = list(expected_tokens)

    row = dict(report.get("rustc") or {})
    if not row or row.get("hits") is None:
        raise RuntimeError(f"missing compiler telemetry in {tree}")
    if "cargo_test" in tests[0]:
        row["cargo_test"] = tests[0]["cargo_test"]
    row["executed"] = sum(a.get("cache") == "none" for a in actions)
    row["action_local_hits"] = int(
        summary.get("local_hits", sum(a.get("cache") == "local" for a in actions))
    )
    row["action_remote_hits"] = int(
        summary.get("remote_hits", sum(a.get("cache") == "remote" for a in actions))
    )
    row["action_skipped"] = int(summary.get("skipped", 0))
    row["expected_outcome"] = expected_outcome
    row["observed_outcome"] = observed_outcome
    if verified_tokens:
        row["verified_tokens"] = verified_tokens
    row["result_verified"] = True
    return row


def io_metrics(inblock: int, oublock: int) -> dict:
    io = {"inblock": inblock, "oublock": oublock, "limitations": IO_LIMITATIONS}
    if sys.platform.startswith("linux"):
        io["read_mib_512b"] = round(inblock / 2048, 4)
        io["write_mib_512b"] = round(oublock / 2048, 4)
    return io


def percentile(sorted_vals: list[float], pct: float) -> float:
    """Linear-interpolated percentile over a non-empty sorted sequence."""
    if not sorted_vals:
        raise ValueError("percentile requires at least one value")
    if len(sorted_vals) == 1:
        return float(sorted_vals[0])
    pos = (pct / 100.0) * (len(sorted_vals) - 1)
    lo = int(math.floor(pos))
    hi = int(math.ceil(pos))
    if lo == hi:
        return float(sorted_vals[lo])
    frac = pos - lo
    return float(sorted_vals[lo] + frac * (sorted_vals[hi] - sorted_vals[lo]))


def compute_fairness(jobs: list[dict]) -> dict:
    """Compute per-agent latency spread and fairness indicators."""
    if not jobs:
        raise ValueError("compute_fairness requires at least one job")
    times = [float(j["seconds"]) for j in jobs]
    ordered = sorted(times)
    min_s = ordered[0]
    max_s = ordered[-1]
    mean_s = statistics.fmean(times)
    median_s = statistics.median(ordered)
    p90_s = percentile(ordered, 90.0)
    p95_s = percentile(ordered, 95.0)
    stddev_s = statistics.pstdev(times) if len(times) > 1 else 0.0
    sum_sq = sum(t * t for t in times)
    jain = ((sum(times) ** 2) / (len(times) * sum_sq)) if sum_sq > 0 else 1.0
    fastest = min(jobs, key=lambda j: (j["seconds"], j["agent"]))["agent"]
    straggler = max(jobs, key=lambda j: (j["seconds"], j["agent"]))["agent"]
    return {
        "min_s": round(min_s, 3),
        "mean_s": round(mean_s, 3),
        "median_s": round(median_s, 3),
        "p90_s": round(p90_s, 3),
        "p95_s": round(p95_s, 3),
        "max_s": round(max_s, 3),
        "spread_s": round(max_s - min_s, 3),
        "stddev_s": round(stddev_s, 3),
        "max_min_ratio": round(max_s / min_s, 3) if min_s > 0 else None,
        "max_median_ratio": round(max_s / median_s, 3) if median_s > 0 else None,
        "cv": round(stddev_s / mean_s, 4) if mean_s > 0 else 0.0,
        "jain_index": round(jain, 4),
        "fastest_agent": fastest,
        "straggler_agent": straggler,
    }


def measure_dir_footprint(paths: list[Path]) -> dict:
    """Sum logical bytes, unique-inode bytes, and allocated 512B blocks across paths."""
    logical_bytes = 0
    unique_inode_bytes = 0
    allocated_bytes = 0
    file_count = 0
    hardlink_count = 0
    seen_inodes: set[tuple[int, int]] = set()

    def walk(directory: Path) -> None:
        nonlocal logical_bytes, unique_inode_bytes, allocated_bytes, file_count, hardlink_count
        try:
            entries = list(os.scandir(directory))
        except OSError:
            return
        for entry in entries:
            try:
                if entry.is_symlink():
                    continue
                if entry.is_dir(follow_symlinks=False):
                    walk(Path(entry.path))
                elif entry.is_file(follow_symlinks=False):
                    st = entry.stat(follow_symlinks=False)
                    file_count += 1
                    logical_bytes += st.st_size
                    ino_key = (st.st_dev, st.st_ino)
                    if ino_key in seen_inodes:
                        hardlink_count += 1
                    else:
                        seen_inodes.add(ino_key)
                        unique_inode_bytes += st.st_size
                        allocated_bytes += getattr(st, "st_blocks", 0) * 512
            except OSError:
                continue

    for path in paths:
        if path.is_dir():
            walk(path)
        elif path.is_file() and not path.is_symlink():
            try:
                st = path.stat()
                file_count += 1
                logical_bytes += st.st_size
                ino_key = (st.st_dev, st.st_ino)
                if ino_key not in seen_inodes:
                    seen_inodes.add(ino_key)
                    unique_inode_bytes += st.st_size
                    allocated_bytes += getattr(st, "st_blocks", 0) * 512
            except OSError:
                continue

    return {
        "logical_bytes": logical_bytes,
        "unique_inode_bytes": unique_inode_bytes,
        "allocated_bytes": allocated_bytes,
        "file_count": file_count,
        "hardlink_count": hardlink_count,
    }


def measure_tool_footprint(tool: str, tmp: Path, trees: list[Path]) -> dict:
    """Snapshot disk footprint of worktree build state, shared store, and isolated CARGO_HOME."""
    cargo_home = measure_dir_footprint([tmp / f"{tool}-cargo-home"])
    if tool == "cargo":
        worktrees = measure_dir_footprint([tree / "target" for tree in trees])
        shared_store = {
            "logical_bytes": 0,
            "unique_inode_bytes": 0,
            "allocated_bytes": 0,
            "file_count": 0,
            "hardlink_count": 0,
        }
    else:
        worktrees = measure_dir_footprint([tree / ".anneal" for tree in trees])
        shared_store = measure_dir_footprint([tmp / "anneal-store"])

    total_logical = (
        worktrees["logical_bytes"]
        + shared_store["logical_bytes"]
        + cargo_home["logical_bytes"]
    )
    total_allocated = (
        worktrees["allocated_bytes"]
        + shared_store["allocated_bytes"]
        + cargo_home["allocated_bytes"]
    )
    return {
        "worktrees_state_bytes": worktrees["logical_bytes"],
        "worktrees_state_allocated_bytes": worktrees["allocated_bytes"],
        "worktrees_state_files": worktrees["file_count"],
        "shared_store_bytes": shared_store["logical_bytes"],
        "shared_store_allocated_bytes": shared_store["allocated_bytes"],
        "shared_store_files": shared_store["file_count"],
        "cargo_home_bytes": cargo_home["logical_bytes"],
        "total_bytes": total_logical,
        "total_allocated_bytes": total_allocated,
        "total_mib": round(total_logical / (1024 * 1024), 2),
        "total_allocated_mib": round(total_allocated / (1024 * 1024), 2),
        "caveats": FOOTPRINT_CAVEATS,
    }


def footprint_delta(before: dict, after: dict) -> dict:
    """Attach per-batch footprint growth deltas to the after snapshot."""
    merged = dict(after)
    merged["delta_worktrees_state_bytes"] = (
        after["worktrees_state_bytes"] - before["worktrees_state_bytes"]
    )
    merged["delta_shared_store_bytes"] = (
        after["shared_store_bytes"] - before["shared_store_bytes"]
    )
    merged["delta_total_bytes"] = after["total_bytes"] - before["total_bytes"]
    merged["delta_total_allocated_bytes"] = (
        after["total_allocated_bytes"] - before["total_allocated_bytes"]
    )
    return merged


def aggregate_cache_telemetry(tool: str, jobs: list[dict]) -> dict:
    """Summarize cache and compiler reuse telemetry across all agents in a batch."""
    if tool == "cargo":
        return {
            "available": False,
            "compiled_units": sum(int(j.get("compiled_units", 0)) for j in jobs),
            "note": (
                "Native Cargo uses isolated per-worktree target dirs and emits no "
                "cross-worktree compiler cache counters; compiled_units counts "
                "'Compiling ' lines in Cargo stderr."
            ),
        }
    hits = sum(int(j.get("hits", 0)) for j in jobs)
    misses = sum(int(j.get("misses", 0)) for j in jobs)
    lookups = hits + misses
    return {
        "available": True,
        "action_local_hits": sum(int(j.get("action_local_hits", 0)) for j in jobs),
        "action_remote_hits": sum(int(j.get("action_remote_hits", 0)) for j in jobs),
        "action_executed": sum(int(j.get("executed", 0)) for j in jobs),
        "action_skipped": sum(int(j.get("action_skipped", 0)) for j in jobs),
        "rustc_hits": hits,
        "rustc_misses": misses,
        "rustc_hit_rate": round(hits / lookups, 4) if lookups > 0 else None,
        "rustc_vendor_test_hits": sum(int(j.get("vendor_test_hits", 0)) for j in jobs),
        "rustc_workspace_test_hits": sum(int(j.get("workspace_test_hits", 0)) for j in jobs),
        "rustc_remote_hits": sum(int(j.get("remote_hits", 0)) for j in jobs),
        "rustc_stores": sum(int(j.get("stores", 0)) for j in jobs),
        "rustc_peer_reuses": sum(int(j.get("peer_reuses", 0)) for j in jobs),
        "rustc_shared_artifacts": sum(int(j.get("shared_artifacts", 0)) for j in jobs),
        "copied_bytes": sum(int(j.get("copied_bytes", 0)) for j in jobs),
        "shared_bytes": sum(int(j.get("shared_bytes", 0)) for j in jobs),
        "reused_bytes": sum(int(j.get("reused_bytes", 0)) for j in jobs),
    }


def process_rows():
    """Yield (pid, ppid, rss_kib), excluding any helper ps subprocess on macOS."""
    if sys.platform.startswith("linux"):
        for stat in Path("/proc").glob("[0-9]*/status"):
            try:
                info = {}
                for line in stat.read_text(encoding="utf-8").splitlines():
                    if ":" in line:
                        k, v = line.split(":", 1)
                        info[k] = v
                yield (
                    int(info["Pid"]),
                    int(info["PPid"]),
                    int(info.get("VmRSS", "0").split()[0]),
                )
            except (OSError, KeyError, ValueError):
                continue
    else:
        proc = subprocess.Popen(
            ["ps", "-axo", "pid=,ppid=,rss="],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
        )
        ps_pid = proc.pid
        stdout, _ = proc.communicate()
        for row in stdout.splitlines():
            parts = row.split()
            if len(parts) != 3:
                continue
            try:
                pid, ppid, rss = int(parts[0]), int(parts[1]), int(parts[2])
            except ValueError:
                continue
            if pid == ps_pid:
                continue
            yield pid, ppid, rss


def descendant_rss_snapshot(
    root_pid: int, rows, *, exclude_pids: set[int] | None = None
) -> tuple[int, int]:
    """Sum RSS (KiB) and process count across all descendants of root_pid."""
    excluded = exclude_pids or set()
    children: dict[int, list[tuple[int, int]]] = {}
    for pid, parent, rss in rows:
        if pid in excluded:
            continue
        children.setdefault(parent, []).append((pid, rss))
    stack = [root_pid]
    visited = {root_pid}
    total_kib = 0
    proc_count = 0
    while stack:
        current = stack.pop()
        for pid, rss in children.get(current, []):
            if pid in visited:
                continue
            visited.add(pid)
            total_kib += max(0, rss)
            proc_count += 1
            stack.append(pid)
    return total_kib, proc_count


def _host_loadavg_1m() -> float | None:
    try:
        return round(os.getloadavg()[0], 2)
    except OSError:
        return None


def run_batch(
    tool: str,
    trees: list[Path],
    cmd: list[str],
    env_for_tree,
    sample: bool = False,
    *,
    rss_interval_ms: int = 100,
    expected_outcomes: dict[str, str] | None = None,
    revisions: dict[str, str] | None = None,
    expected_tokens_by_agent: dict[str, tuple[str, ...]] | None = None,
    forbidden_tokens_by_agent: dict[str, tuple[str, ...]] | None = None,
) -> dict:
    started_at = [0.0]

    def on_release() -> None:
        started_at[0] = time.monotonic()

    barrier = threading.Barrier(len(trees), action=on_release)

    def worker(tree: Path) -> dict:
        agent = tree.name
        expected_outcome = (expected_outcomes or {}).get(agent, "pass")
        expected_toks = (expected_tokens_by_agent or {}).get(agent, ())
        forbidden_toks = (forbidden_tokens_by_agent or {}).get(agent, ())
        barrier.wait(timeout=60)
        t0 = time.monotonic()
        stdout, stderr, returncode = run_cmd(
            tree, cmd, env_for_tree(tree), allow_failure=(expected_outcome == "fail")
        )
        t1 = time.monotonic()
        elapsed = t1 - t0
        row = {
            "end": t1,
            "start": t0,
            "agent": agent,
            "seconds": round(elapsed, 3),
        }
        if revisions and agent in revisions:
            row["revision"] = revisions[agent]
        row.update(
            verify_and_parse(
                tool,
                tree,
                stdout,
                stderr,
                returncode=returncode,
                expected_outcome=expected_outcome,
                expected_tokens=expected_toks,
                forbidden_tokens=forbidden_toks,
            )
        )
        return row

    before_children = resource.getrusage(resource.RUSAGE_CHILDREN)
    before_self = resource.getrusage(resource.RUSAGE_SELF)
    interval_s = max(0.01, rss_interval_ms / 1000.0)
    peak_kib = 0
    peak_procs = 0
    sample_count = 0
    nonzero_samples = 0
    sum_nonzero_kib = 0
    root_pid = os.getpid()

    with ThreadPoolExecutor(max_workers=len(trees)) as pool:
        pending = [pool.submit(worker, tree) for tree in trees]
        while sample and not all(f.done() for f in pending):
            total_kib, proc_count = descendant_rss_snapshot(root_pid, process_rows())
            sample_count += 1
            if total_kib > 0:
                nonzero_samples += 1
                sum_nonzero_kib += total_kib
            if total_kib > peak_kib:
                peak_kib = total_kib
            if proc_count > peak_procs:
                peak_procs = proc_count
            time.sleep(interval_s)
        jobs = [f.result() for f in pending]

    after_children = resource.getrusage(resource.RUSAGE_CHILDREN)
    after_self = resource.getrusage(resource.RUSAGE_SELF)

    batch_start = started_at[0]
    ends = []
    for job in jobs:
        job_start = job.pop("start")
        job_end = job.pop("end")
        ends.append(job_end)
        job["start_offset_s"] = round(max(0.0, job_start - batch_start), 4)
        job["finish_offset_s"] = round(max(0.0, job_end - batch_start), 4)
    rank_order = sorted(
        range(len(jobs)), key=lambda idx: (jobs[idx]["finish_offset_s"], jobs[idx]["agent"])
    )
    for rank, idx in enumerate(rank_order, 1):
        jobs[idx]["finish_rank"] = rank

    wall_s = max(ends) - batch_start
    fairness = compute_fairness(jobs)
    cpu_user = after_children.ru_utime - before_children.ru_utime
    cpu_sys = after_children.ru_stime - before_children.ru_stime
    cpu_children = cpu_user + cpu_sys
    cpu_harness = (after_self.ru_utime - before_self.ru_utime) + (
        after_self.ru_stime - before_self.ru_stime
    )
    cpu_notes = (
        f"RUSAGE_CHILDREN includes {sample_count} macOS ps sampler subprocesses."
        if (sample and not sys.platform.startswith("linux"))
        else (
            "Linux /proc RSS polling is accounted in cpu_harness_s (RUSAGE_SELF), not RUSAGE_CHILDREN."
            if sample
            else "RUSAGE_CHILDREN across waited descendants only."
        )
    )
    rss_estimate = (
        {
            "is_estimate": True,
            "method": "sampled_sum_descendant_rss",
            "platform": sys.platform,
            "source": (
                "/proc/<pid>/status VmRSS"
                if sys.platform.startswith("linux")
                else "ps -axo pid=,ppid=,rss= (excluding ps)"
            ),
            "interval_ms": rss_interval_ms,
            "samples": sample_count,
            "nonzero_samples": nonzero_samples,
            "peak_mib": round(peak_kib / 1024, 1),
            "mean_nonzero_mib": (
                round((sum_nonzero_kib / nonzero_samples) / 1024, 1)
                if nonzero_samples
                else 0.0
            ),
            "peak_descendant_procs": peak_procs,
            "caveats": RSS_ESTIMATE_CAVEATS,
        }
        if sample
        else None
    )
    cache_telemetry = aggregate_cache_telemetry(tool, jobs)

    return {
        "sampled_peak_rss_mib": round(peak_kib / 1024, 1) if sample else None,
        "rss_estimate": rss_estimate,
        "wall_s": round(wall_s, 3),
        "first_s": fairness["min_s"],
        "median_s": fairness["median_s"],
        "p95_s": fairness["p95_s"],
        "last_s": fairness["max_s"],
        "fairness": fairness,
        "cpu_children_user_s": round(cpu_user, 4),
        "cpu_children_sys_s": round(cpu_sys, 4),
        "cpu_children_s": round(cpu_children, 4),
        "cpu_harness_s": round(cpu_harness, 4),
        "cpu_utilization_cores": round(cpu_children / wall_s, 3) if wall_s > 0 else None,
        "cpu_per_agent_s": round(cpu_children / len(trees), 4),
        "cpu_notes": cpu_notes,
        "host_loadavg_1m": _host_loadavg_1m(),
        "io": io_metrics(
            after_children.ru_inblock - before_children.ru_inblock,
            after_children.ru_oublock - before_children.ru_oublock,
        ),
        "rustc_hits": cache_telemetry["rustc_hits"] if tool == "anneal" else None,
        "rustc_misses": cache_telemetry["rustc_misses"] if tool == "anneal" else None,
        "copied_bytes": cache_telemetry["copied_bytes"] if tool == "anneal" else None,
        "shared_bytes": cache_telemetry["shared_bytes"] if tool == "anneal" else None,
        "reused_bytes": cache_telemetry["reused_bytes"] if tool == "anneal" else None,
        "cache_telemetry": cache_telemetry,
        "jobs": jobs,
    }


def _anneal_checkpoint_artifact_bytes(trees: list[Path]) -> int:
    return sum(
        f.stat().st_size
        for tree in trees
        for f in (tree / ".anneal/local/warm").glob("*/artifacts/*")
        if f.is_file()
    )


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="Path to the Anneal binary")
    parser.add_argument("--agents", type=int, choices=range(1, 11), default=4)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument(
        "--machine-jobs",
        type=int,
        action="append",
        help="Anneal --machine-jobs limit, repeat to compare limits",
    )
    parser.add_argument(
        "--tools",
        type=parse_tools,
        default=list(VALID_TOOLS),
        help="Comma-separated tools to run: cargo,anneal or subset",
    )
    parser.add_argument(
        "--declared",
        action="store_true",
        help="Declare the fixture's empty vendor macro input list",
    )
    parser.add_argument(
        "--reuse-test-dependencies",
        action="store_true",
        help="Opt into audited registry checkpoints and require them on every timed Anneal edit",
    )
    parser.add_argument(
        "--require-vendor-hits",
        action="store_true",
        help="Fail if any timed Anneal edit misses all vendor macro consumer libraries",
    )
    parser.add_argument(
        "--require-private-reuse",
        action="store_true",
        help="Require more compiler bytes moved than copied per edit (Linux without CoW)",
    )
    parser.add_argument(
        "--require-shared-artifacts",
        action="store_true",
        help="Enable Linux sharing and require more shared bytes than private copies and moves",
    )
    parser.add_argument(
        "--sample-rss", action="store_true", help="Sample summed descendant process RSS (estimate)"
    )
    parser.add_argument(
        "--rss-interval-ms",
        type=int,
        default=100,
        help="Descendant RSS polling interval in milliseconds (default: 100)",
    )
    parser.add_argument(
        "--offline",
        action="store_true",
        help="Seed isolated CARGO_HOME from local Cargo cache and prohibit network fetches",
    )
    parser.add_argument(
        "--cargo-cache",
        type=Path,
        help="Local CARGO_HOME cache to seed from (default: ambient CARGO_HOME or ~/.cargo)",
    )
    parser.add_argument(
        "--verify-conflicts",
        action="store_true",
        help="Run concurrent mixed pass/fail conflicting edit checks after timed rounds",
    )
    parser.add_argument(
        "--keep-prime-records",
        action="store_true",
        help="Also emit JSONL records for initial priming batches (phase='prime')",
    )
    parser.add_argument(
        "--scratch-dir",
        type=Path,
        help="Parent directory for independent disposable benchmark workspaces",
    )
    parser.add_argument(
        "--output",
        type=Path,
        help="Write JSONL records to this file instead of stdout (avoids shell banner noise)",
    )
    return parser


def main(argv: list[str] | None = None) -> None:
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.rounds < 1:
        parser.error("--rounds must be >= 1")
    if args.machine_jobs and min(args.machine_jobs) < 1:
        parser.error("--machine-jobs must be >= 1")
    if args.rss_interval_ms < 10:
        parser.error("--rss-interval-ms must be >= 10")

    if args.require_vendor_hits and (not args.declared or "anneal" not in args.tools):
        parser.error("--require-vendor-hits requires --declared and the anneal tool")
    if args.reuse_test_dependencies and (
        not args.declared or "anneal" not in args.tools
        or args.require_vendor_hits or args.require_private_reuse or args.require_shared_artifacts
    ):
        parser.error("--reuse-test-dependencies needs --declared and anneal without compiler-hit requirements")

    if args.require_private_reuse and "anneal" not in args.tools:
        parser.error("--require-private-reuse requires the anneal tool")

    if args.require_shared_artifacts and (
        "anneal" not in args.tools or args.require_private_reuse
    ):
        parser.error("--require-shared-artifacts needs anneal without --require-private-reuse")

    binary = args.binary.resolve()
    if "anneal" in args.tools:
        if not binary.is_file():
            parser.error(f"anneal binary not found: {binary}")
        if not binary.with_name("anneal-rustc-wrapper").is_file():
            parser.error("anneal requires a matching sibling anneal-rustc-wrapper")

    # Capture host CARGO_HOME before scrubbing ambient env overrides.
    source_cargo_home = (
        args.cargo_cache.resolve()
        if args.cargo_cache
        else Path(os.environ.get("CARGO_HOME") or (Path.home() / ".cargo")).resolve()
    )

    base_env = clean_env()
    os.environ.clear()
    os.environ.update(base_env)

    names = BENCH["NAMES"][: args.agents]
    cargo_cmd = [
        "cargo",
        "test",
        "--offline",
        "--locked",
        "--package",
        "report",
        "--lib",
        "--",
        "changed",
        "--exact",
    ]
    anneal_cmd = [
        str(binary),
        "test",
        "//:ws[test:unit:report]",
        "--case",
        "changed",
        "--json",
        "-v",
        "--exec-mode",
        "incremental",
        "--incremental-tests",
        "true",
        "--reuse-vendor",
        "true",
    ]
    if args.require_shared_artifacts:
        anneal_cmd.extend(["--shared-test-artifacts", "true"])
    limits = args.machine_jobs or [None]
    if len(set(limits)) != len(limits):
        parser.error("duplicate machine limit")

    def limit_args(n: int | None) -> list[str]:
        return ["--machine-jobs", str(n)] if n else []

    if not base_env.get("ANNEAL_TOOLCHAIN_MANIFEST"):
        anneal_cmd.append("--host-toolchains")

    scratch_parent = None
    if args.scratch_dir:
        scratch_parent = args.scratch_dir.resolve()
        scratch_parent.mkdir(parents=True, exist_ok=True)

    with contextlib.ExitStack() as stack:
        out_fh = None
        if args.output:
            out_path = args.output.resolve()
            out_path.parent.mkdir(parents=True, exist_ok=True)
            out_fh = stack.enter_context(out_path.open("w", encoding="utf-8"))

        def emit(record: dict) -> None:
            if record["tool"] == "anneal" and args.reuse_test_dependencies:
                record["reuse_test_dependencies"] = True
            line = json.dumps(record)
            if out_fh is not None:
                out_fh.write(line + "\n")
                out_fh.flush()
            else:
                print(line, flush=True)

        scratch = stack.enter_context(
            tempfile.TemporaryDirectory(prefix="anneal-edit-agents-", dir=scratch_parent)
        )
        tmp = Path(scratch)

        def tool_env(tool: str):
            shared = dict(
                base_env,
                XDG_CONFIG_HOME=str(tmp / f"{tool}-xdg-config"),
                XDG_CACHE_HOME=str(tmp / f"{tool}-xdg-cache"),
                CARGO_HOME=str(tmp / f"{tool}-cargo-home"),
            )
            if tool == "anneal":
                shared["ANNEAL_STORE_DIR"] = str(tmp / "anneal-store")
                return lambda _tree: shared
            shared["CARGO_INCREMENTAL"] = "1"
            return lambda tree: dict(shared, CARGO_TARGET_DIR=str(tree / "target"))

        trees_by_tool: dict[str, list[Path]] = {}
        base_lib: dict[str, str] = {}
        cmds = {"cargo": cargo_cmd, "anneal": anneal_cmd}
        envs = {tool: tool_env(tool) for tool in args.tools}
        seed_info_by_tool: dict[str, dict] = {}

        for tool in args.tools:
            root = tmp / tool
            root.mkdir()
            BENCH["prepare"](root, names, args.declared)
            trees = [root / name for name in names]
            trees_by_tool[tool] = trees
            base_lib[tool] = (trees[0] / "src/lib.rs").read_text(encoding="utf-8")
            for tree in trees:
                if tool == "anneal" and args.reuse_test_dependencies:
                    (tree / "BUILD").write_text(
                        'cargo_workspace(name="ws", vendor_proc_macro_inputs=[], reuse_test_dependencies=True)\n'
                    )
                apply_edit(tree, base_lib[tool], f"prime-{tree.name}")
            seed_info = seed_cargo_home(
                trees[0] / "Cargo.lock", source_cargo_home, tmp / f"{tool}-cargo-home"
            )
            seed_info_by_tool[tool] = seed_info
            if args.offline:
                if tool == "cargo" and not seed_info["cargo_offline_ready"]:
                    raise RuntimeError(
                        f"offline cargo seeding incomplete from {source_cargo_home}: {seed_info}"
                    )
                if tool == "anneal" and not seed_info["anneal_offline_ready"]:
                    raise RuntimeError(
                        f"offline anneal seeding incomplete from {source_cargo_home}: {seed_info}"
                    )

        # Prime isolated caches, vendor trees, and per-tree private targets.
        for tool in args.tools:
            trees = trees_by_tool[tool]
            before_fp = measure_tool_footprint(tool, tmp, trees)
            prime_revs = {tree.name: f"prime-{tree.name}" for tree in trees}
            if tool == "cargo":
                fetch_cmd = ["cargo", "fetch", "--locked"]
                if args.offline or seed_info_by_tool[tool]["cargo_offline_ready"]:
                    fetch_cmd.append("--offline")
                run_cmd(trees[0], fetch_cmd, envs[tool](trees[0]))
                prime_metrics = run_batch(
                    tool,
                    trees,
                    cmds[tool],
                    envs[tool],
                    args.sample_rss,
                    rss_interval_ms=args.rss_interval_ms,
                    revisions=prime_revs,
                )
            else:
                # Populate crate downloads once before warming remaining trees concurrently.
                prime_limit = max(args.machine_jobs or [0]) or None
                prime = cmds[tool] + limit_args(prime_limit)
                seed_metrics = run_batch(
                    tool,
                    [trees[0]],
                    prime,
                    envs[tool],
                    args.sample_rss,
                    rss_interval_ms=args.rss_interval_ms,
                    revisions={trees[0].name: prime_revs[trees[0].name]},
                )
                if len(trees) > 1:
                    rest_metrics = run_batch(
                        tool,
                        trees[1:],
                        prime,
                        envs[tool],
                        args.sample_rss,
                        rss_interval_ms=args.rss_interval_ms,
                        revisions={t.name: prime_revs[t.name] for t in trees[1:]},
                    )
                else:
                    rest_metrics = None
                prime_metrics = {
                    "seed_batch": seed_metrics,
                    "warm_remaining_batch": rest_metrics,
                    "wall_s": round(
                        seed_metrics["wall_s"]
                        + (rest_metrics["wall_s"] if rest_metrics else 0.0),
                        3,
                    ),
                    "cpu_children_s": round(
                        seed_metrics["cpu_children_s"]
                        + (rest_metrics["cpu_children_s"] if rest_metrics else 0.0),
                        4,
                    ),
                    "sampled_peak_rss_mib": (
                        max(
                            seed_metrics["sampled_peak_rss_mib"] or 0.0,
                            (rest_metrics["sampled_peak_rss_mib"] or 0.0)
                            if rest_metrics
                            else 0.0,
                        )
                        if args.sample_rss
                        else None
                    ),
                }
            after_fp = measure_tool_footprint(tool, tmp, trees)
            if args.keep_prime_records:
                prime_record = {
                    "schema_version": SCHEMA_VERSION,
                    "phase": "prime",
                    "round": None,
                    "order": None,
                    "tool": tool,
                    "agents": args.agents,
                    "machine_jobs": (max(args.machine_jobs or [0]) or None)
                    if tool == "anneal"
                    else None,
                    "declared": args.declared,
                    "offline": args.offline,
                    "platform": sys.platform,
                    "host_cpus": os.cpu_count(),
                    "disk_footprint": footprint_delta(before_fp, after_fp),
                    **prime_metrics,
                }
                if tool == "anneal":
                    prime_record["checkpoint_artifact_bytes"] = (
                        _anneal_checkpoint_artifact_bytes(trees)
                    )
                emit(prime_record)

        # Timed matched edit rounds.
        for round_idx in range(args.rounds):
            order = [
                (t, n) for t in args.tools for n in (limits if t == "anneal" else [None])
            ]
            if round_idx % 2:
                order.reverse()
            for order_idx, (tool, limit) in enumerate(order):
                trees = trees_by_tool[tool]
                revisions: dict[str, str] = {}
                for tree in trees:
                    # Cargo uses the first limit's edit. Extra limits need
                    # distinct edits to avoid reusing an earlier test verdict.
                    revision = f"r{round_idx}-{(limit or limits[0] or 0):02}-{tree.name}"
                    revisions[tree.name] = revision
                    apply_edit(tree, base_lib[tool], revision)
                before_fp = measure_tool_footprint(tool, tmp, trees)
                metrics = run_batch(
                    tool,
                    trees,
                    cmds[tool] + limit_args(limit),
                    envs[tool],
                    args.sample_rss,
                    rss_interval_ms=args.rss_interval_ms,
                    revisions=revisions,
                )
                after_fp = measure_tool_footprint(tool, tmp, trees)
                metrics["disk_footprint"] = footprint_delta(before_fp, after_fp)
                if tool == "anneal":
                    metrics["checkpoint_artifact_bytes"] = (
                        _anneal_checkpoint_artifact_bytes(trees)
                    )
                    if args.require_shared_artifacts:
                        for job in metrics["jobs"]:
                            private = job.get("copied_bytes", 0) + job.get(
                                "reused_bytes", 0
                            )
                            if job.get("shared_bytes", 0) <= private:
                                raise RuntimeError(
                                    f"expected shared bytes to exceed private in {job}"
                                )
                if tool == "anneal" and args.require_private_reuse:
                    for job in metrics["jobs"]:
                        if job.get("reused_bytes", 0) <= job.get("copied_bytes", 0):
                            raise RuntimeError(
                                f"expected private reuse to exceed copies in {job}"
                            )
                if tool == "anneal" and args.require_vendor_hits:
                    for job in metrics["jobs"]:
                        if not job.get("vendor_test_hits"):
                            raise RuntimeError(f"no vendor library reuse in {job}")
                if tool == "anneal" and args.reuse_test_dependencies:
                    for job in metrics["jobs"]:
                        if job.get("cargo_test", {}).get("state") != "dependencies":
                            raise RuntimeError(f"missing registry checkpoint in {job}")
                emit(
                    {
                        "schema_version": SCHEMA_VERSION,
                        "phase": "edit",
                        "round": round_idx,
                        "order": order_idx,
                        "tool": tool,
                        "agents": args.agents,
                        "machine_jobs": limit,
                        "declared": args.declared,
                        "offline": args.offline,
                        "platform": sys.platform,
                        "host_cpus": os.cpu_count(),
                        **metrics,
                    }
                )

        # Optional two-step concurrent conflicting-verdict verification.
        if args.verify_conflicts:
            verify_configs = [
                (t, n) for t in args.tools for n in (limits if t == "anneal" else [None])
            ]
            for order_idx, (tool, limit) in enumerate(verify_configs):
                trees = trees_by_tool[tool]
                for step in (1, 2):
                    revisions = {}
                    expected_outcomes: dict[str, str] = {}
                    expected_tokens_by_agent: dict[str, tuple[str, ...]] = {}
                    all_conflict_tokens: dict[str, tuple[str, str]] = {}
                    for idx, tree in enumerate(trees):
                        tag = f"c{step}-{(limit or 0):02}-{tree.name}"
                        revisions[tree.name] = tag
                        if len(trees) == 1:
                            fail_conflict = step == 2
                        else:
                            fail_conflict = (idx % 2 == 1) if step == 1 else (idx % 2 == 0)
                        apply_edit(tree, base_lib[tool], tag, fail_conflict=fail_conflict)
                        expected_outcomes[tree.name] = "fail" if fail_conflict else "pass"
                        if fail_conflict:
                            toks = conflict_tokens(tag)
                            expected_tokens_by_agent[tree.name] = toks
                            all_conflict_tokens[tree.name] = toks
                    forbidden_tokens_by_agent = {
                        agent: tuple(
                            tok
                            for other_agent, toks in all_conflict_tokens.items()
                            if other_agent != agent
                            for tok in toks
                        )
                        for agent in expected_tokens_by_agent
                    }
                    before_fp = measure_tool_footprint(tool, tmp, trees)
                    metrics = run_batch(
                        tool,
                        trees,
                        cmds[tool] + limit_args(limit),
                        envs[tool],
                        args.sample_rss,
                        rss_interval_ms=args.rss_interval_ms,
                        expected_outcomes=expected_outcomes,
                        revisions=revisions,
                        expected_tokens_by_agent=expected_tokens_by_agent,
                        forbidden_tokens_by_agent=forbidden_tokens_by_agent,
                    )
                    after_fp = measure_tool_footprint(tool, tmp, trees)
                    metrics["disk_footprint"] = footprint_delta(before_fp, after_fp)
                    if tool == "anneal":
                        metrics["checkpoint_artifact_bytes"] = (
                            _anneal_checkpoint_artifact_bytes(trees)
                        )
                    passed_agents = [
                        j["agent"] for j in metrics["jobs"] if j["observed_outcome"] == "pass"
                    ]
                    failed_agents = [
                        j["agent"] for j in metrics["jobs"] if j["observed_outcome"] == "fail"
                    ]
                    emit(
                        {
                            "schema_version": SCHEMA_VERSION,
                            "phase": "conflict_verify",
                            "conflict_step": step,
                            "round": None,
                            "order": order_idx,
                            "tool": tool,
                            "agents": args.agents,
                            "machine_jobs": limit,
                            "declared": args.declared,
                            "offline": args.offline,
                            "platform": sys.platform,
                            "host_cpus": os.cpu_count(),
                            "conflict_verification": {
                                "passed_agents": passed_agents,
                                "failed_agents": failed_agents,
                                "cross_contamination_detected": False,
                                "all_verified": all(
                                    j.get("result_verified") for j in metrics["jobs"]
                                ),
                            },
                            **metrics,
                        }
                    )


if __name__ == "__main__":
    main()
