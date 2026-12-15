"""Concurrent multi-worktree shared-store stress harness for Anneal."""

from __future__ import annotations

import argparse
import fcntl
import hashlib
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

BUILD_FILE = """\
genrule(
    name = "upper",
    srcs = ["in.txt"],
    outs = ["upper.txt"],
    cmd = "tr a-z A-Z < $(SRCS) > $(OUTS)",
    deterministic = True,
)
genrule(
    name = "emit",
    deps = ["//pkg:upper"],
    outs = ["emit.sh"],
    cmd = "printf '#!/bin/sh\\necho OUT=%s\\n' \\"$(cat $(SRCS))\\" > $(OUTS)",
    deterministic = True,
)
genrule(
    name = "slow_upper",
    srcs = ["slow_in.txt", "delay.txt"],
    outs = ["slow_upper.txt"],
    cmd = "set -- $(SRCS); printf 'ready\\n' > .anneal_ready && sleep \\"$(cat \\"$2\\")\\" && tr a-z A-Z < \\"$1\\" > $(OUTS)",
    deterministic = True,
)
genrule(
    name = "slow_emit",
    deps = ["//pkg:slow_upper"],
    outs = ["slow_emit.sh"],
    cmd = "printf '#!/bin/sh\\necho OUT=%s\\n' \\"$(cat $(SRCS))\\" > $(OUTS)",
    deterministic = True,
)
genrule(
    name = "budget_upper",
    srcs = ["budget_in.txt", "budget_delay.txt"],
    outs = ["budget_upper.txt"],
    cmd = "set -- $(SRCS); printf 'active\\n' > .anneal_active && sleep \\"$(cat \\"$2\\")\\" && rm -f .anneal_active && tr a-z A-Z < \\"$1\\" > $(OUTS)",
    deterministic = True,
)
genrule(
    name = "budget_emit",
    deps = ["//pkg:budget_upper"],
    outs = ["budget_emit.sh"],
    cmd = "printf '#!/bin/sh\\necho OUT=%s\\n' \\"$(cat $(SRCS))\\" > $(OUTS)",
    deterministic = True,
)
"""

CMD_TIMEOUT = 90
GC_REMOVED_RE = re.compile(
    r"removed (\d+) action\(s\), (\d+) snapshot\(s\), (\d+) warm tree\(s\), (\d+) blob\(s\)"
)
GC_DRY_RUN_RE = re.compile(
    r"would remove (\d+) action\(s\), (\d+) snapshot\(s\), (\d+) warm tree\(s\), (\d+) blob\(s\)"
)
STATS_PATTERNS = {
    "blobs": re.compile(r"^\s*blobs\s+(\d+)\b", re.MULTILINE),
    "actions": re.compile(r"^\s*actions\s+(\d+)\b", re.MULTILINE),
    "snapshots": re.compile(r"^\s*snapshots\s+(\d+)\b", re.MULTILINE),
    "warm_trees": re.compile(r"^\s*warm trees\s+(\d+)\b", re.MULTILINE),
}

STRIP_ENV = {
    "ANNEAL_AUTO_GC_MAX_AGE_DAYS",
    "ANNEAL_AUTO_GC_MAX_BYTES",
    "ANNEAL_AUTO_GC_TEST_MAX_BYTES",
    "ANNEAL_AUTO_GC_WARM_MAX_AGE_DAYS",
    "ANNEAL_CRASH_AFTER",
    "ANNEAL_INCREMENTAL_TESTS",
    "ANNEAL_JOBS",
    "ANNEAL_MACHINE_JOBS",
    "ANNEAL_PERFORMANCE_PROFILE",
    "ANNEAL_REMOTE_CACHE",
    "ANNEAL_REMOTE_CACHE_NAMESPACE",
    "ANNEAL_REMOTE_CACHE_READ_ONLY",
    "ANNEAL_REUSE_VENDOR",
    "ANNEAL_RUSTC_CACHE",
    "ANNEAL_RUSTC_WRAPPER",
    "ANNEAL_SEED_TEST_TARGET",
    "ANNEAL_SHARED_TEST_ARTIFACTS",
    "ANNEAL_STORE_DIR",
    "ANNEAL_WARM_TESTS",
}

READY_MARKER = ".anneal_ready"
ACTIVE_MARKER = ".anneal_active"
DAY_SECONDS = 86_400


def budget_slot_key(kind: str, slot: int) -> str:
    """Return the SHA-256 hex claim key for a shared machine-jobs budget slot."""
    return hashlib.sha256(f"anneal-budget-v1:{kind}:{slot}".encode("utf-8")).hexdigest()


def assign_wave_inputs(worktree_count: int, round_idx: int) -> list[str]:
    """Assign mixed shared and conflicting equal-length inputs across worktrees."""
    if worktree_count < 3:
        raise ValueError(f"worktree_count must be >= 3, got {worktree_count}")
    inputs: list[str] = []
    shared_a_count = 3 if worktree_count >= 8 else 2
    inputs.extend([f"shra000-r{round_idx:02d}-v1"] * shared_a_count)
    if worktree_count >= 6:
        inputs.extend([f"shrb000-r{round_idx:02d}-v1"] * 2)
    idx = 0
    while len(inputs) < worktree_count:
        inputs.append(f"uniq{idx:03d}-r{round_idx:02d}-v1")
        idx += 1
    return inputs


def assign_conflict_flip_inputs(
    prev_inputs: list[str], round_idx: int
) -> tuple[list[str], set[int]]:
    """Produce same-length conflicting inputs: half cross-worktree cache swaps, half fresh."""
    n = len(prev_inputs)
    distinct = list(dict.fromkeys(prev_inputs))
    if len(distinct) < 2:
        raise ValueError("need at least two distinct prior inputs for conflict flip")
    swap_count = max(1, n // 2)
    new_inputs: list[str] = []
    cached_indices: set[int] = set()
    for i, old in enumerate(prev_inputs):
        if i < swap_count:
            # Pick a cached input previously produced by a different worktree.
            alt = next(val for val in distinct if val != old)
            new_inputs.append(alt)
            cached_indices.add(i)
        else:
            candidate = f"mutx{i:03d}-r{round_idx:02d}-v2"
            if len(candidate) != len(old):
                raise RuntimeError(
                    f"expected equal byte length mutation ({len(candidate)} != {len(old)})"
                )
            new_inputs.append(candidate)
    return new_inputs, cached_indices


def parse_cache_stats(output: str) -> dict[str, int]:
    """Parse counts from `anneal cache stats` output."""
    parsed: dict[str, int] = {}
    for key, pattern in STATS_PATTERNS.items():
        match = pattern.search(output)
        if not match:
            raise RuntimeError(f"could not parse {key!r} from cache stats:\n{output}")
        parsed[key] = int(match.group(1))
    return parsed


def parse_gc_output(output: str, dry_run: bool = False) -> dict[str, int]:
    """Parse removed or reclaimable counts from `anneal cache gc` output."""
    pattern = GC_DRY_RUN_RE if dry_run else GC_REMOVED_RE
    match = pattern.search(output)
    if not match:
        mode = "dry-run" if dry_run else "apply"
        raise RuntimeError(f"could not parse {mode} GC output:\n{output}")
    return {
        "actions": int(match.group(1)),
        "snapshots": int(match.group(2)),
        "warm_trees": int(match.group(3)),
        "blobs": int(match.group(4)),
    }


def is_file_locked(path: Path) -> bool:
    """Return True if another process holds an exclusive flock on `path`."""
    try:
        fd = os.open(path, os.O_RDONLY)
    except OSError:
        return False
    try:
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
        except OSError:
            return False
        else:
            fcntl.flock(fd, fcntl.LOCK_UN)
            return False
    finally:
        os.close(fd)


def count_locked(paths: list[Path]) -> int:
    """Count how many lock files in `paths` are currently exclusively locked."""
    return sum(1 for p in paths if is_file_locked(p))


def find_ready_sandbox(ws: Path, pid: int, marker: str) -> tuple[Path, str] | None:
    """Locate a live sandbox directory for `pid` containing `marker`."""
    sandboxes = ws / ".anneal" / "local" / "sandboxes"
    if not sandboxes.is_dir():
        return None
    token = f"-{pid}-"
    try:
        entries = list(sandboxes.iterdir())
    except OSError:
        return None
    for entry in entries:
        name = entry.name
        if token not in name:
            continue
        if (entry / marker).is_file():
            prefix = name.split("-", 1)[0]
            return entry, prefix
    return None


def count_active_markers(workspaces: list[Path], marker: str = ACTIVE_MARKER) -> int:
    """Count active sandbox marker files across all given worktrees."""
    total = 0
    for ws in workspaces:
        sandboxes = ws / ".anneal" / "local" / "sandboxes"
        if not sandboxes.is_dir():
            continue
        try:
            entries = list(sandboxes.iterdir())
        except OSError:
            continue
        for entry in entries:
            if (entry / marker).is_file():
                total += 1
    return total


def has_any_sandbox_for_pid(ws: Path, pid: int) -> bool:
    """Return True if `ws` currently has any sandbox directory owned by `pid`."""
    sandboxes = ws / ".anneal" / "local" / "sandboxes"
    if not sandboxes.is_dir():
        return False
    token = f"-{pid}-"
    try:
        return any(token in entry.name for entry in sandboxes.iterdir())
    except OSError:
        return False


def find_locked_claim_for_prefix(store: Path, key_prefix: str) -> Path | None:
    """Find the locked claim file under `<store>/claims/` matching `key_prefix`."""
    claims = store / "claims"
    if not claims.is_dir():
        return None
    try:
        candidates = [
            p for p in claims.iterdir() if p.is_file() and p.name.startswith(key_prefix)
        ]
    except OSError:
        return None
    for candidate in candidates:
        if is_file_locked(candidate):
            return candidate
    return None


def pids_with_open_path(pids: list[int], target: Path) -> set[int] | None:
    """Return subset of `pids` that currently have `target` open, or None if unsupported."""
    if not pids:
        return set()
    resolved = str(target.resolve())
    if sys.platform.startswith("linux") and Path("/proc").is_dir():
        matched: set[int] = set()
        for pid in pids:
            fd_dir = Path(f"/proc/{pid}/fd")
            try:
                for fd_entry in fd_dir.iterdir():
                    try:
                        if os.readlink(fd_entry) == resolved:
                            matched.add(pid)
                            break
                    except OSError:
                        continue
            except OSError:
                continue
        return matched

    lsof = shutil.which("lsof") or ("/usr/sbin/lsof" if Path("/usr/sbin/lsof").is_file() else None)
    if lsof is None:
        return None
    proc = subprocess.run(
        [lsof, "-n", "-P", "-p", ",".join(str(p) for p in pids), "-Fn"],
        text=True,
        capture_output=True,
        timeout=10,
        check=False,
    )
    matched = set()
    current_pid: int | None = None
    for line in proc.stdout.splitlines():
        if line.startswith("p"):
            try:
                current_pid = int(line[1:])
            except ValueError:
                current_pid = None
        elif line.startswith("n") and current_pid is not None:
            if line[1:] == resolved:
                matched.add(current_pid)
    return matched


def live_processes() -> dict[int, int]:
    """Map live PIDs to parents, excluding exited processes awaiting reaping."""
    parents = {}
    if sys.platform.startswith("linux"):
        for entry in Path("/proc").glob("[0-9]*/stat"):
            try:
                # The command between parentheses can contain spaces and ')'.
                fields = entry.read_bytes().rsplit(b") ", 1)[1].split()
                if fields[0] != b"Z":
                    parents[int(entry.parent.name)] = int(fields[1])
            except (FileNotFoundError, ProcessLookupError, PermissionError):
                continue
    else:
        output = subprocess.check_output(["ps", "-Ao", "pid=,ppid=,stat="], text=True, timeout=10)
        for line in output.splitlines():
            pid, parent, state = line.split()
            if not state.startswith("Z"):
                parents[int(pid)] = int(parent)
    return parents


def find_descendant_pids(root_pid: int) -> set[int]:
    children: dict[int, list[int]] = {}
    for pid, ppid in live_processes().items():
        children.setdefault(ppid, []).append(pid)
    seen: set[int] = set()
    stack = list(children.get(root_pid, []))
    while stack:
        cur = stack.pop()
        if cur in seen:
            continue
        seen.add(cur)
        stack.extend(children.get(cur, []))
    return seen


def init_ws(
    ws: Path,
    text: str | None = None,
    *,
    slow_text: str | None = None,
    slow_delay: float | None = None,
    budget_text: str | None = None,
    budget_delay: float | None = None,
) -> Path:
    """Create or update a test worktree with BUILD and requested input files."""
    pkg = ws / "pkg"
    pkg.mkdir(parents=True, exist_ok=True)
    build_path = pkg / "BUILD"
    if not build_path.exists():
        build_path.write_text(BUILD_FILE, encoding="utf-8")
    if text is not None:
        (pkg / "in.txt").write_text(f"{text}\n", encoding="utf-8")
    if slow_text is not None:
        (pkg / "slow_in.txt").write_text(f"{slow_text}\n", encoding="utf-8")
    if slow_delay is not None:
        (pkg / "delay.txt").write_text(f"{slow_delay:.2f}\n", encoding="utf-8")
    if budget_text is not None:
        (pkg / "budget_in.txt").write_text(f"{budget_text}\n", encoding="utf-8")
    if budget_delay is not None:
        (pkg / "budget_delay.txt").write_text(f"{budget_delay:.2f}\n", encoding="utf-8")
    return ws


def build_base_env(store: Path, xdg_dir: Path) -> dict[str, str]:
    """Construct a clean, host-config-isolated environment for Anneal invocations."""
    env = {k: v for k, v in os.environ.items() if k not in STRIP_ENV}
    env["ANNEAL_STORE_DIR"] = str(store)
    env["XDG_CONFIG_HOME"] = str(xdg_dir)
    return env


def run_anneal(
    binary: Path,
    ws: Path,
    store: Path,
    env: dict[str, str],
    *args: str,
    timeout: float = CMD_TIMEOUT,
) -> str:
    cmd = [str(binary), *args, "--workspace-root", str(ws), "--store-dir", str(store)]
    proc = subprocess.run(
        cmd, env=env, text=True, capture_output=True, timeout=timeout, check=False
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"failed ({proc.returncode}): {cmd}\n{proc.stdout}\n{proc.stderr}"
        )
    return proc.stdout


def spawn_anneal(
    binary: Path, ws: Path, store: Path, env: dict[str, str], *args: str
) -> subprocess.Popen[str]:
    cmd = [str(binary), *args, "--workspace-root", str(ws), "--store-dir", str(store)]
    return subprocess.Popen(
        cmd, env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE
    )


def verify_output(
    binary: Path,
    ws: Path,
    store: Path,
    env: dict[str, str],
    target: str,
    expected: str,
    *,
    forbidden: set[str] | None = None,
    extra_args: tuple[str, ...] = (),
) -> None:
    out = run_anneal(binary, ws, store, env, "run", target, *extra_args)
    lines = out.splitlines()
    want = f"OUT={expected.upper()}"
    if want not in lines:
        raise RuntimeError(f"{ws.name} ({target}): expected {want!r}, got:\n{out}")
    if forbidden:
        for bad in forbidden:
            if bad == expected:
                continue
            bad_line = f"OUT={bad.upper()}"
            if bad_line in lines:
                raise RuntimeError(
                    f"{ws.name} ({target}): cross-contamination detected ({bad_line!r}):\n{out}"
                )


def build_and_verify(
    binary: Path,
    ws: Path,
    store: Path,
    env: dict[str, str],
    expected: str,
    *,
    target: str = "//pkg:emit",
    barrier: threading.Barrier | None = None,
    extra_args: tuple[str, ...] = (),
    forbidden: set[str] | None = None,
) -> dict:
    if barrier is not None:
        barrier.wait(timeout=30)
    report = json.loads(
        run_anneal(binary, ws, store, env, "build", target, "--json", *extra_args)
    )
    if not report.get("ok") or len(report.get("actions", [])) != 2:
        raise RuntimeError(f"unexpected build report in {ws.name} ({target}): {report}")
    verify_output(
        binary,
        ws,
        store,
        env,
        target,
        expected,
        forbidden=forbidden,
        extra_args=extra_args,
    )
    return report


def run_wave(
    binary: Path,
    store: Path,
    env: dict[str, str],
    jobs: list[tuple[Path, str]],
    *,
    target: str = "//pkg:emit",
    extra_args: tuple[str, ...] = (),
) -> list[dict]:
    barrier = threading.Barrier(len(jobs), timeout=30)
    all_tokens = {token for _, token in jobs}
    with ThreadPoolExecutor(max_workers=len(jobs)) as pool:
        futs = [
            pool.submit(
                build_and_verify,
                binary,
                ws,
                store,
                env,
                token,
                target=target,
                barrier=barrier,
                extra_args=extra_args,
                forbidden=all_tokens,
            )
            for ws, token in jobs
        ]
        return [f.result(timeout=CMD_TIMEOUT * 2) for f in futs]


def check_conflicting_waves(
    binary: Path,
    workspaces: list[Path],
    peer: Path,
    store: Path,
    env: dict[str, str],
    round_idx: int,
) -> tuple[dict, list[tuple[Path, str]]]:
    """Phase 1: cold mixed shared/conflicting wave, peer reuse, and same-length conflict flip."""
    w = len(workspaces)
    wave1_inputs = assign_wave_inputs(w, round_idx)
    unique_count = len(set(wave1_inputs))
    wave1_jobs = [(init_ws(ws, txt), txt) for ws, txt in zip(workspaces, wave1_inputs)]

    t0 = time.monotonic()
    wave1_reports = run_wave(binary, store, env, wave1_jobs)
    wave1_s = round(time.monotonic() - t0, 3)
    cold_exec = sum(rep["summary"]["executed"] for rep in wave1_reports)
    cold_hits = sum(rep["summary"]["local_hits"] for rep in wave1_reports)
    if not (2 * unique_count <= cold_exec <= 2 * w):
        raise RuntimeError(
            f"round {round_idx}: expected {2 * unique_count}..{2 * w} cold executions, got {cold_exec}"
        )

    # Fresh peer worktree must reuse the shared input directly from the shared store.
    init_ws(peer, wave1_inputs[0])
    peer_rep = build_and_verify(binary, peer, store, env, wave1_inputs[0])
    if (
        peer_rep["summary"]["local_hits"] != 2
        or peer_rep["summary"]["executed"] != 0
    ):
        raise RuntimeError(
            f"round {round_idx}: expected shared-store cache hit in peer: {peer_rep}"
        )

    # Wave 2: simultaneous conflicting same-length swap + fresh mutation.
    wave2_inputs, cached_indices = assign_conflict_flip_inputs(wave1_inputs, round_idx)
    wave2_jobs = [(init_ws(ws, txt), txt) for ws, txt in zip(workspaces, wave2_inputs)]
    t1 = time.monotonic()
    wave2_reports = run_wave(binary, store, env, wave2_jobs)
    wave2_s = round(time.monotonic() - t1, 3)

    for idx, rep in enumerate(wave2_reports):
        summary = rep["summary"]
        if idx in cached_indices:
            if summary["local_hits"] != 2 or summary["executed"] != 0:
                raise RuntimeError(
                    f"round {round_idx}: swapped worktree {idx} expected 2 hits / 0 exec, got {summary}"
                )
        else:
            if summary["executed"] != 2 or summary["local_hits"] != 0:
                raise RuntimeError(
                    f"round {round_idx}: mutated worktree {idx} expected 2 exec / 0 hits, got {summary}"
                )

    metrics = {
        "cold_unique_inputs": unique_count,
        "cold_executed": cold_exec,
        "cold_coalesced_hits": cold_hits,
        "cold_wave_s": wave1_s,
        "peer_hits": peer_rep["summary"]["local_hits"],
        "flip_swapped_cached": len(cached_indices),
        "flip_mutated_executed": sum(
            wave2_reports[i]["summary"]["executed"]
            for i in range(w)
            if i not in cached_indices
        ),
        "flip_wave_s": wave2_s,
    }
    return metrics, wave1_jobs


def _cleanup_procs(procs: list[subprocess.Popen[str]]) -> None:
    for proc in procs:
        if proc.poll() is None:
            proc.kill()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass


def _expected_cancel_codes(sig: signal.Signals) -> tuple[int, ...]:
    if sig == signal.SIGKILL:
        return (-int(signal.SIGKILL),)
    return (130, -int(sig))


def check_shared_producer_cancel(
    binary: Path,
    workspaces: list[Path],
    store: Path,
    env: dict[str, str],
    round_idx: int,
    slow_delay: float,
) -> dict:
    """Phase 2: interrupt active shared producer while surviving peers wait on its claim."""
    sig_cycle = (signal.SIGTERM, signal.SIGINT, signal.SIGKILL)
    sig = sig_cycle[round_idx % len(sig_cycle)]
    sig_name = sig.name
    tag = f"prod-r{round_idx:02d}-{sig_name.lower()}"

    producer_ws = workspaces[0]
    peer_workspaces = workspaces[1:]
    for ws in workspaces:
        init_ws(ws, slow_text=tag, slow_delay=slow_delay)

    producer = spawn_anneal(binary, producer_ws, store, env, "build", "//pkg:slow_emit", "--json")
    peers: list[subprocess.Popen[str]] = []
    try:
        # 1. Wait deterministically for producer readiness marker + locked claim file.
        ready_deadline = time.monotonic() + 20.0
        sandbox_info: tuple[Path, str] | None = None
        claim_path: Path | None = None
        while time.monotonic() < ready_deadline:
            if producer.poll() is not None:
                out, err = producer.communicate(timeout=5)
                raise RuntimeError(
                    f"round {round_idx}: producer exited before ready ({producer.returncode}):\n{out}\n{err}"
                )
            if sandbox_info is None:
                sandbox_info = find_ready_sandbox(producer_ws, producer.pid, READY_MARKER)
            if sandbox_info is not None:
                claim_path = find_locked_claim_for_prefix(store, sandbox_info[1])
                if claim_path is not None:
                    break
            time.sleep(0.02)

        if sandbox_info is None or claim_path is None:
            raise RuntimeError(
                f"round {round_idx}: timed out waiting for producer readiness and locked claim"
            )

        # 2. Launch all W-1 surviving peers targeting the exact same action.
        t_peers_launch = time.monotonic()
        peers = [
            spawn_anneal(binary, ws, store, env, "build", "//pkg:slow_emit", "--json")
            for ws in peer_workspaces
        ]

        # 3. Wait deterministically until every peer holds its workspace lock and
        #    has opened the producer's claim file (without relying on a blind sleep).
        attach_deadline = time.monotonic() + max(2.5, slow_delay - 0.3)
        attached_pids: set[int] = set()
        fd_inspection_used = False
        while time.monotonic() < attach_deadline:
            if producer.poll() is not None:
                out, err = producer.communicate(timeout=5)
                raise RuntimeError(
                    f"round {round_idx}: producer finished before peers attached "
                    f"(increase --slow-delay > {slow_delay:.2f}s; rc={producer.returncode}):\n{out}\n{err}"
                )
            for idx, peer_proc in enumerate(peers):
                if peer_proc.poll() is not None:
                    out, err = peer_proc.communicate(timeout=5)
                    raise RuntimeError(
                        f"round {round_idx}: peer {idx} exited before producer cancellation "
                        f"(rc={peer_proc.returncode}):\n{out}\n{err}"
                    )
                if has_any_sandbox_for_pid(peer_workspaces[idx], peer_proc.pid):
                    raise RuntimeError(
                        f"round {round_idx}: peer {idx} created a sandbox while producer still held claim"
                    )

            locked_all_ws = all(
                is_file_locked(ws / ".anneal" / "local" / "lock")
                for ws in peer_workspaces
            )
            pending_pids = [p.pid for p in peers if p.pid not in attached_pids]
            opened = pids_with_open_path(pending_pids, claim_path)
            if opened is not None:
                fd_inspection_used = True
                attached_pids.update(opened)
                if locked_all_ws and len(attached_pids) == len(peers):
                    break
            elif locked_all_ws:
                # Fallback only on platforms with neither /proc nor lsof.
                time.sleep(0.15)
                break
            time.sleep(0.03)

        if fd_inspection_used and len(attached_pids) != len(peers):
            raise RuntimeError(
                f"round {round_idx}: only {len(attached_pids)}/{len(peers)} surviving peers "
                f"attached to producer claim before timeout (slow_delay={slow_delay:.2f}s)"
            )
        peers_attach_s = round(time.monotonic() - t_peers_launch, 3)

        # Final guard against false positives: producer must still be running and holding claim.
        if producer.poll() is not None:
            raise RuntimeError(
                f"round {round_idx}: producer exited right before signal delivery"
            )
        if not is_file_locked(claim_path):
            raise RuntimeError(
                f"round {round_idx}: producer claim was unlocked before signal delivery"
            )
        for idx, peer_proc in enumerate(peers):
            if has_any_sandbox_for_pid(peer_workspaces[idx], peer_proc.pid):
                raise RuntimeError(
                    f"round {round_idx}: peer {idx} started executing before producer was cancelled"
                )

        # Capture the children before signalling. After their parent exits
        # an orphan would already have a different parent PID.
        descendants = find_descendant_pids(producer.pid)
        if not descendants:
            raise RuntimeError("producer had no live sandbox processes before cancellation")

        # 4. Interrupt/kill the shared producer.
        t_cancel = time.monotonic()
        producer.send_signal(sig)
        prod_out, prod_err = producer.communicate(timeout=10)
        cancel_s = round(time.monotonic() - t_cancel, 3)
        if producer.returncode not in _expected_cancel_codes(sig) or cancel_s >= 10.0:
            raise RuntimeError(
                f"round {round_idx}: bad producer cancel ({sig_name}, rc={producer.returncode}, "
                f"{cancel_s}s):\n{prod_out}\n{prod_err}"
            )

        # Verify graceful signals terminated sandboxed child processes without orphans.
        if sig != signal.SIGKILL:
            deadline = time.monotonic() + 1
            while remaining := descendants.intersection(live_processes()):
                if time.monotonic() >= deadline:
                    raise RuntimeError(f"{sig_name} left live descendants {remaining}")
                time.sleep(0.02)

        # 5. All surviving peers must take over, coalesce, succeed, and verify outputs.
        t_takeover = time.monotonic()
        peer_reports: list[dict] = []
        for idx, peer_proc in enumerate(peers):
            out, err = peer_proc.communicate(timeout=CMD_TIMEOUT)
            if peer_proc.returncode != 0:
                raise RuntimeError(
                    f"round {round_idx}: surviving peer {idx} failed after producer {sig_name} "
                    f"(rc={peer_proc.returncode}):\n{out}\n{err}"
                )
            rep = json.loads(out)
            if not rep.get("ok") or len(rep.get("actions", [])) != 2:
                raise RuntimeError(
                    f"round {round_idx}: bad surviving peer {idx} report: {rep}"
                )
            peer_reports.append(rep)
        takeover_s = round(time.monotonic() - t_takeover, 3)
    finally:
        _cleanup_procs([producer, *peers])

    slow_upper_execs = 0
    peer_total_execs = 0
    for idx, (ws, rep) in enumerate(zip(peer_workspaces, peer_reports)):
        peer_total_execs += rep["summary"]["executed"]
        for act in rep["actions"]:
            if ":slow_upper" in act.get("action", "") and act.get("cache") == "none":
                slow_upper_execs += 1
        verify_output(binary, ws, store, env, "//pkg:slow_emit", tag)

    if slow_upper_execs != 1:
        raise RuntimeError(
            f"round {round_idx}: expected exactly 1 surviving peer to take over slow_upper, "
            f"got {slow_upper_execs}/{len(peer_workspaces)}"
        )

    # 6. Cancelled producer checkout must recover cleanly and hit the peer-published result.
    sandbox_left_on_cancel = has_any_sandbox_for_pid(producer_ws, producer.pid)
    if sig != signal.SIGKILL and sandbox_left_on_cancel:
        raise RuntimeError(f"round {round_idx}: {sig_name} left a transient sandbox")
    rec_rep = build_and_verify(
        binary, producer_ws, store, env, tag, target="//pkg:slow_emit"
    )
    if rec_rep["summary"]["local_hits"] != 2 or rec_rep["summary"]["executed"] != 0:
        raise RuntimeError(
            f"round {round_idx}: recovered producer checkout expected 2 hits / 0 exec: {rec_rep}"
        )
    sandbox_swept_on_recovery = not has_any_sandbox_for_pid(producer_ws, producer.pid)
    if not sandbox_swept_on_recovery:
        raise RuntimeError(
            f"round {round_idx}: recovery build did not sweep abandoned sandbox for {sig_name}"
        )

    # 7. Waiter cancellation: interrupting a waiting peer must leave the live producer intact.
    waiter_tag = f"wait-r{round_idx:02d}"
    waiter_delay = 1.2
    init_ws(workspaces[0], slow_text=waiter_tag, slow_delay=waiter_delay)
    init_ws(workspaces[1], slow_text=waiter_tag, slow_delay=waiter_delay)
    live_prod = spawn_anneal(
        binary, workspaces[0], store, env, "build", "//pkg:slow_emit", "--json"
    )
    waiter: subprocess.Popen[str] | None = None
    try:
        deadline = time.monotonic() + 20.0
        w_sandbox: tuple[Path, str] | None = None
        w_claim: Path | None = None
        while time.monotonic() < deadline:
            if live_prod.poll() is not None:
                out, err = live_prod.communicate(timeout=5)
                raise RuntimeError(
                    f"round {round_idx}: waiter-test producer exited early ({live_prod.returncode}):\n{out}\n{err}"
                )
            if w_sandbox is None:
                w_sandbox = find_ready_sandbox(workspaces[0], live_prod.pid, READY_MARKER)
            if w_sandbox is not None:
                w_claim = find_locked_claim_for_prefix(store, w_sandbox[1])
                if w_claim is not None:
                    break
            time.sleep(0.02)
        if w_sandbox is None or w_claim is None:
            raise RuntimeError(
                f"round {round_idx}: waiter-test producer never became ready"
            )

        waiter = spawn_anneal(
            binary, workspaces[1], store, env, "build", "//pkg:slow_emit", "--json"
        )
        w_deadline = time.monotonic() + max(1.0, waiter_delay - 0.15)
        waiter_attached = False
        while time.monotonic() < w_deadline:
            if live_prod.poll() is not None:
                raise RuntimeError(
                    f"round {round_idx}: waiter-test producer finished before waiter attached"
                )
            if waiter.poll() is not None:
                out, err = waiter.communicate(timeout=5)
                raise RuntimeError(
                    f"round {round_idx}: waiter exited before signal ({waiter.returncode}):\n{out}\n{err}"
                )
            ws_locked = is_file_locked(workspaces[1] / ".anneal" / "local" / "lock")
            opened = pids_with_open_path([waiter.pid], w_claim)
            if opened is not None:
                if ws_locked and waiter.pid in opened:
                    waiter_attached = True
                    break
            elif ws_locked:
                time.sleep(0.1)
                waiter_attached = True
                break
            time.sleep(0.02)
        if not waiter_attached:
            raise RuntimeError(f"round {round_idx}: waiter never attached to producer claim")
        if has_any_sandbox_for_pid(workspaces[1], waiter.pid):
            raise RuntimeError(
                f"round {round_idx}: waiter started executing instead of waiting on claim"
            )

        t_wcancel = time.monotonic()
        waiter.terminate()
        w_out, w_err = waiter.communicate(timeout=10)
        waiter_cancel_s = round(time.monotonic() - t_wcancel, 3)
        if waiter.returncode not in (130, -int(signal.SIGTERM)) or waiter_cancel_s >= 10.0:
            raise RuntimeError(
                f"round {round_idx}: bad waiter cancel ({waiter.returncode}, {waiter_cancel_s}s):\n{w_out}\n{w_err}"
            )

        lp_out, lp_err = live_prod.communicate(timeout=CMD_TIMEOUT)
        if live_prod.returncode != 0:
            raise RuntimeError(
                f"round {round_idx}: live producer failed after waiter cancel ({live_prod.returncode}):\n{lp_out}\n{lp_err}"
            )
        lp_rep = json.loads(lp_out)
        if not lp_rep.get("ok") or lp_rep["summary"]["executed"] != 2:
            raise RuntimeError(
                f"round {round_idx}: live producer unexpected report: {lp_rep}"
            )
    finally:
        _cleanup_procs([p for p in (live_prod, waiter) if p is not None])

    verify_output(binary, workspaces[0], store, env, "//pkg:slow_emit", waiter_tag)
    w_rec = build_and_verify(
        binary, workspaces[1], store, env, waiter_tag, target="//pkg:slow_emit"
    )
    if w_rec["summary"]["local_hits"] != 2 or w_rec["summary"]["executed"] != 0:
        raise RuntimeError(
            f"round {round_idx}: recovered waiter expected 2 hits / 0 exec: {w_rec}"
        )

    return {
        "cancel_signal": sig_name,
        "descendants_before_cancel": len(descendants),
        "cancel_code": producer.returncode,
        "cancel_s": cancel_s,
        "peers_count": len(peer_workspaces),
        "peers_attached_via_fd": fd_inspection_used,
        "peers_attach_s": peers_attach_s,
        "takeover_s": takeover_s,
        "surviving_slow_upper_execs": slow_upper_execs,
        "surviving_total_execs": peer_total_execs,
        "sandbox_left_on_cancel": sandbox_left_on_cancel,
        "sandbox_swept_on_recovery": sandbox_swept_on_recovery,
        "producer_recovered_hits": rec_rep["summary"]["local_hits"],
        "waiter_cancel_code": waiter.returncode if waiter else None,
        "waiter_cancel_s": waiter_cancel_s,
    }


def check_shared_budget(
    binary: Path,
    workspaces: list[Path],
    peer: Path,
    store: Path,
    env: dict[str, str],
    round_idx: int,
    machine_jobs: int,
    budget_delay: float,
    cached_peer_input: str,
) -> dict:
    """Phase 3: bounded concurrency, hit bypass, and slot recovery under --machine-jobs."""
    slot_paths = [
        store / "claims" / budget_slot_key("action", slot)
        for slot in range(machine_jobs)
    ]
    extra_args = ("--machine-jobs", str(machine_jobs))

    # Part 3a: All W worktrees run distinct misses concurrently under --machine-jobs B.
    steady_jobs: list[tuple[Path, str]] = []
    for i, ws in enumerate(workspaces):
        tok = f"bgt{i:02d}-r{round_idx:02d}"
        init_ws(ws, budget_text=tok, budget_delay=budget_delay)
        steady_jobs.append((ws, tok))

    stop_sample = threading.Event()
    peak = {"active": 0, "locked_slots": 0, "samples": 0}

    def sampler() -> None:
        while not stop_sample.is_set():
            active = count_active_markers(workspaces, ACTIVE_MARKER)
            locked = count_locked(slot_paths)
            if active > peak["active"]:
                peak["active"] = active
            if locked > peak["locked_slots"]:
                peak["locked_slots"] = locked
            peak["samples"] += 1
            time.sleep(0.015)

    t_steady = time.monotonic()
    monitor = threading.Thread(target=sampler, daemon=True)
    monitor.start()
    try:
        steady_reports = run_wave(
            binary,
            store,
            env,
            steady_jobs,
            target="//pkg:budget_emit",
            extra_args=extra_args,
        )
    finally:
        stop_sample.set()
        monitor.join(timeout=5)
    steady_s = round(time.monotonic() - t_steady, 3)

    if peak["active"] > machine_jobs:
        raise RuntimeError(
            f"round {round_idx}: shared budget violated: observed {peak['active']} "
            f"simultaneous active sandboxes > --machine-jobs {machine_jobs}"
        )
    if peak["locked_slots"] > machine_jobs:
        raise RuntimeError(
            f"round {round_idx}: observed {peak['locked_slots']} locked slots > {machine_jobs}"
        )
    if peak["active"] == 0 or peak["locked_slots"] == 0:
        raise RuntimeError(
            f"round {round_idx}: budget sampler saw zero activity ({peak}); "
            "increase --budget-delay to prevent vacuous check"
        )
    for idx, rep in enumerate(steady_reports):
        if rep["summary"]["executed"] != 2:
            raise RuntimeError(
                f"round {round_idx}: budgeted worktree {idx} expected 2 executions: {rep}"
            )
    leaked_after_steady = count_locked(slot_paths)
    if leaked_after_steady != 0:
        raise RuntimeError(
            f"round {round_idx}: {leaked_after_steady} budget slot(s) still locked after steady wave"
        )

    # Part 3b: Saturate all B slots with slow blockers, verify cache-hit bypass,
    # queue remaining W-B distinct worktrees, cancel blockers, and verify recovery.
    blocker_count = machine_jobs
    blocker_ws = workspaces[:blocker_count]
    queued_ws = workspaces[blocker_count:]
    blocker_tokens = [f"blk{i:02d}-r{round_idx:02d}" for i in range(blocker_count)]
    queued_tokens = [f"que{i:02d}-r{round_idx:02d}" for i in range(len(queued_ws))]

    for ws, tok in zip(blocker_ws, blocker_tokens):
        init_ws(ws, budget_text=tok, budget_delay=15.0)
    for ws, tok in zip(queued_ws, queued_tokens):
        init_ws(ws, budget_text=tok, budget_delay=0.20)

    blocker_sig = signal.SIGTERM if round_idx % 2 == 0 else signal.SIGINT
    blockers: list[subprocess.Popen[str]] = []
    queued: list[subprocess.Popen[str]] = []
    rec_peak = {"active": 0}
    stop_rec_sample = threading.Event()

    def rec_sampler() -> None:
        while not stop_rec_sample.is_set():
            active = count_active_markers(queued_ws, ACTIVE_MARKER)
            if active > rec_peak["active"]:
                rec_peak["active"] = active
            time.sleep(0.015)

    try:
        blockers = [
            spawn_anneal(
                binary, ws, store, env, "build", "//pkg:budget_emit", "--json", *extra_args
            )
            for ws in blocker_ws
        ]
        sat_deadline = time.monotonic() + 20.0
        while time.monotonic() < sat_deadline:
            for idx, proc in enumerate(blockers):
                if proc.poll() is not None:
                    out, err = proc.communicate(timeout=5)
                    raise RuntimeError(
                        f"round {round_idx}: budget blocker {idx} exited early ({proc.returncode}):\n{out}\n{err}"
                    )
            if (
                count_active_markers(blocker_ws, ACTIVE_MARKER) == blocker_count
                and count_locked(slot_paths) == blocker_count
            ):
                break
            time.sleep(0.02)
        if (
            count_active_markers(blocker_ws, ACTIVE_MARKER) != blocker_count
            or count_locked(slot_paths) != blocker_count
        ):
            raise RuntimeError(
                f"round {round_idx}: failed to saturate all {blocker_count} action budget slots"
            )

        # While all B action slots are saturated, a cached peer build MUST bypass the budget.
        t_bypass = time.monotonic()
        init_ws(peer, cached_peer_input)
        bypass_rep = build_and_verify(
            binary,
            peer,
            store,
            env,
            cached_peer_input,
            target="//pkg:emit",
            extra_args=extra_args,
        )
        bypass_s = round(time.monotonic() - t_bypass, 3)
        if (
            bypass_rep["summary"]["local_hits"] != 2
            or bypass_rep["summary"]["executed"] != 0
        ):
            raise RuntimeError(
                f"round {round_idx}: hit-bypass check did not hit cache: {bypass_rep}"
            )

        # Launch W-B distinct queued worktrees under the saturated budget.
        queued = [
            spawn_anneal(
                binary, ws, store, env, "build", "//pkg:budget_emit", "--json", *extra_args
            )
            for ws in queued_ws
        ]
        q_deadline = time.monotonic() + 15.0
        while time.monotonic() < q_deadline:
            for idx, proc in enumerate(blockers):
                if proc.poll() is not None:
                    raise RuntimeError(
                        f"round {round_idx}: blocker {idx} exited before queued peers attached"
                    )
            for idx, proc in enumerate(queued):
                if proc.poll() is not None:
                    out, err = proc.communicate(timeout=5)
                    raise RuntimeError(
                        f"round {round_idx}: queued peer {idx} bypassed saturated budget "
                        f"(rc={proc.returncode}):\n{out}\n{err}"
                    )
            if all(is_file_locked(ws / ".anneal" / "local" / "lock") for ws in queued_ws):
                break
            time.sleep(0.02)
        if not all(is_file_locked(ws / ".anneal" / "local" / "lock") for ws in queued_ws):
            raise RuntimeError(
                f"round {round_idx}: queued peers did not acquire workspace locks in time"
            )
        # Hold briefly while saturated to verify queued peers stay blocked on the budget.
        soak_deadline = time.monotonic() + 0.25
        while time.monotonic() < soak_deadline:
            for idx, proc in enumerate(blockers):
                if proc.poll() is not None:
                    raise RuntimeError(
                        f"round {round_idx}: blocker {idx} exited during saturation soak"
                    )
            for idx, proc in enumerate(queued):
                if proc.poll() is not None:
                    out, err = proc.communicate(timeout=5)
                    raise RuntimeError(
                        f"round {round_idx}: queued peer {idx} finished during saturation soak "
                        f"(rc={proc.returncode}):\n{out}\n{err}"
                    )
            if count_active_markers(queued_ws, ACTIVE_MARKER) != 0:
                raise RuntimeError(
                    f"round {round_idx}: queued peer entered sandbox while all {blocker_count} slots were busy"
                )
            time.sleep(0.02)

        # Cancel all B blockers and monitor queued peers draining under the B cap.
        rec_monitor = threading.Thread(target=rec_sampler, daemon=True)
        rec_monitor.start()
        t_b_cancel = time.monotonic()
        for proc in blockers:
            proc.send_signal(blocker_sig)
        for idx, proc in enumerate(blockers):
            out, err = proc.communicate(timeout=10)
            if proc.returncode not in _expected_cancel_codes(blocker_sig):
                raise RuntimeError(
                    f"round {round_idx}: blocker {idx} bad cancel ({blocker_sig.name}, "
                    f"rc={proc.returncode}):\n{out}\n{err}"
                )
        blocker_cancel_s = round(time.monotonic() - t_b_cancel, 3)

        t_drain = time.monotonic()
        queued_reports: list[dict] = []
        for idx, proc in enumerate(queued):
            out, err = proc.communicate(timeout=CMD_TIMEOUT)
            if proc.returncode != 0:
                raise RuntimeError(
                    f"round {round_idx}: queued peer {idx} failed after blocker cancel "
                    f"(rc={proc.returncode}):\n{out}\n{err}"
                )
            rep = json.loads(out)
            if not rep.get("ok") or rep["summary"]["executed"] != 2:
                raise RuntimeError(
                    f"round {round_idx}: queued peer {idx} unexpected report: {rep}"
                )
            queued_reports.append(rep)
        drain_s = round(time.monotonic() - t_drain, 3)
    finally:
        stop_rec_sample.set()
        _cleanup_procs([*blockers, *queued])

    if rec_peak["active"] > machine_jobs:
        raise RuntimeError(
            f"round {round_idx}: post-cancel queued drain exceeded budget: "
            f"{rec_peak['active']} > {machine_jobs}"
        )

    all_queued_tokens = set(queued_tokens)
    for ws, tok in zip(queued_ws, queued_tokens):
        verify_output(
            binary,
            ws,
            store,
            env,
            "//pkg:budget_emit",
            tok,
            forbidden=all_queued_tokens,
            extra_args=extra_args,
        )

    # Recover all cancelled blocker checkouts with fast delay under the same shared budget.
    recovery_jobs = []
    for ws, tok in zip(blocker_ws, blocker_tokens):
        init_ws(ws, budget_text=tok, budget_delay=0.05)
        recovery_jobs.append((ws, tok))
    run_wave(
        binary,
        store,
        env,
        recovery_jobs,
        target="//pkg:budget_emit",
        extra_args=extra_args,
    )

    leaked_final = count_locked(slot_paths)
    if leaked_final != 0:
        raise RuntimeError(
            f"round {round_idx}: {leaked_final} budget slot(s) leaked after recovery"
        )

    return {
        "machine_jobs": machine_jobs,
        "steady_peak_active": peak["active"],
        "steady_peak_locked_slots": peak["locked_slots"],
        "steady_samples": peak["samples"],
        "steady_s": steady_s,
        "hit_bypass_s": bypass_s,
        "blocker_signal": blocker_sig.name,
        "blocker_cancel_s": blocker_cancel_s,
        "queued_count": len(queued_ws),
        "queued_drain_s": drain_s,
        "queued_peak_active": rec_peak["active"],
        "leaked_slots": leaked_final,
    }


def _list_action_files(store: Path) -> set[Path]:
    actions_dir = store / "actions"
    if not actions_dir.is_dir():
        return set()
    return {p for p in actions_dir.rglob("*") if p.is_file()}


def check_gc_and_retention(
    binary: Path,
    workspaces: list[Path],
    peer: Path,
    store: Path,
    env: dict[str, str],
    round_idx: int,
    wave1_jobs: list[tuple[Path, str]],
) -> dict:
    """Phase 4: auto-GC busy skip, idle auto-GC grace vs expiry, dry-run, concurrent manual GC."""
    fresh_token = wave1_jobs[0][1]
    auto_stamp = store / ".last-auto-gc"

    # Prepare a dedicated entry whose action files will be backdated >24h for auto-GC expiry.
    aged_token = f"aged000-r{round_idx:02d}-v1"
    before_actions = _list_action_files(store)
    init_ws(workspaces[0], aged_token)
    aged_build = build_and_verify(binary, workspaces[0], store, env, aged_token)
    if aged_build["summary"]["executed"] != 2:
        raise RuntimeError(
            f"round {round_idx}: expected fresh aged-target build, got {aged_build}"
        )
    new_aged_actions = _list_action_files(store) - before_actions
    if not new_aged_actions:
        raise RuntimeError(f"round {round_idx}: could not locate newly written action entries")

    old_ts = time.time() - 3 * DAY_SECONDS
    for path in new_aged_actions:
        os.utime(path, (old_ts, old_ts))

    # Ensure auto-GC is eligible on every round (remove prior stamp if present from an earlier round).
    if auto_stamp.exists():
        auto_stamp.unlink()

    # 4a. Busy-store automatic retention MUST skip without blocking or stamping.
    busy_token = f"gcbusy-r{round_idx:02d}"
    init_ws(workspaces[0], slow_text=busy_token, slow_delay=1.2)
    busy_proc = spawn_anneal(
        binary, workspaces[0], store, env, "build", "//pkg:slow_emit", "--json"
    )
    try:
        deadline = time.monotonic() + 20.0
        while time.monotonic() < deadline:
            if busy_proc.poll() is not None:
                out, err = busy_proc.communicate(timeout=5)
                raise RuntimeError(
                    f"round {round_idx}: busy-GC build exited early ({busy_proc.returncode}):\n{out}\n{err}"
                )
            if find_ready_sandbox(workspaces[0], busy_proc.pid, READY_MARKER) is not None:
                break
            time.sleep(0.02)
        else:
            raise RuntimeError(f"round {round_idx}: busy-GC build never reached ready state")

        auto_env = dict(env)
        auto_env["ANNEAL_AUTO_GC_MAX_AGE_DAYS"] = "1"
        auto_env["ANNEAL_AUTO_GC_MAX_BYTES"] = "1"
        init_ws(peer, fresh_token)
        busy_skip_rep = build_and_verify(binary, peer, store, auto_env, fresh_token)
        if busy_skip_rep["summary"]["local_hits"] != 2:
            raise RuntimeError(
                f"round {round_idx}: busy auto-GC build should hit cache: {busy_skip_rep}"
            )
        busy_skipped_stamp = not auto_stamp.exists()
        if not busy_skipped_stamp:
            raise RuntimeError(
                f"round {round_idx}: auto-GC stamped .last-auto-gc while another build held store lock"
            )
        out, err = busy_proc.communicate(timeout=CMD_TIMEOUT)
        if busy_proc.returncode != 0:
            raise RuntimeError(
                f"round {round_idx}: busy-GC build failed ({busy_proc.returncode}):\n{out}\n{err}"
            )
    finally:
        _cleanup_procs([busy_proc])

    # 4b. Idle-store automatic retention: evicts >24h aged entry, preserves <24h fresh entry, writes stamp.
    auto_env = dict(env)
    auto_env["ANNEAL_AUTO_GC_MAX_AGE_DAYS"] = "1"
    auto_env["ANNEAL_AUTO_GC_MAX_BYTES"] = "1"
    init_ws(peer, fresh_token)
    idle_auto_rep = build_and_verify(binary, peer, store, auto_env, fresh_token)
    if not auto_stamp.exists():
        raise RuntimeError(
            f"round {round_idx}: idle auto-GC did not create .last-auto-gc stamp"
        )
    if idle_auto_rep["summary"]["local_hits"] != 2:
        raise RuntimeError(
            f"round {round_idx}: fresh entry did not survive auto-GC 24h grace period: {idle_auto_rep}"
        )

    # Confirm the backdated (>24h) entry was evicted by auto-GC.
    init_ws(workspaces[0], aged_token)
    aged_rebuild = build_and_verify(binary, workspaces[0], store, env, aged_token)
    if aged_rebuild["summary"]["executed"] != 2:
        raise RuntimeError(
            f"round {round_idx}: backdated entry was NOT evicted by auto-GC: {aged_rebuild}"
        )

    # Confirm 24-hour rate-limiting: a newly aged entry must NOT be evicted while .last-auto-gc is fresh.
    rate_token = f"rate000-r{round_idx:02d}-v1"
    before_rate_actions = _list_action_files(store)
    init_ws(workspaces[0], rate_token)
    build_and_verify(binary, workspaces[0], store, env, rate_token)
    new_rate_actions = _list_action_files(store) - before_rate_actions
    if not new_rate_actions:
        raise RuntimeError(f"round {round_idx}: could not locate rate-limit action entries")
    for path in new_rate_actions:
        os.utime(path, (old_ts, old_ts))
    init_ws(peer, rate_token)
    rate_rep = build_and_verify(binary, peer, store, auto_env, rate_token)
    if rate_rep["summary"]["local_hits"] != 2 or rate_rep["summary"]["executed"] != 0:
        raise RuntimeError(
            f"round {round_idx}: auto-GC ignored fresh .last-auto-gc rate limit: {rate_rep}"
        )

    # 4c. Manual stats + dry-run GC (must not delete anything).
    stats_before = parse_cache_stats(
        run_anneal(binary, workspaces[0], store, env, "cache", "stats")
    )
    if stats_before["actions"] == 0 or stats_before["blobs"] == 0:
        raise RuntimeError(
            f"round {round_idx}: expected populated store before GC, got {stats_before}"
        )
    dry_run = parse_gc_output(
        run_anneal(
            binary, workspaces[0], store, env, "cache", "gc", "--dry-run", "--max-bytes", "0"
        ),
        dry_run=True,
    )
    if dry_run["actions"] == 0 or dry_run["blobs"] == 0:
        raise RuntimeError(
            f"round {round_idx}: dry-run GC reported nothing reclaimable: {dry_run}"
        )
    init_ws(peer, fresh_token)
    after_dry = build_and_verify(binary, peer, store, env, fresh_token)
    if after_dry["summary"]["local_hits"] != 2 or after_dry["summary"]["executed"] != 0:
        raise RuntimeError(
            f"round {round_idx}: dry-run GC unexpectedly evicted cached entries: {after_dry}"
        )

    # 4d. Concurrent manual GC while an active build holds shared store lock.
    race_token = f"gcrace-r{round_idx:02d}"
    init_ws(workspaces[0], slow_text=race_token, slow_delay=1.0)
    race_build = spawn_anneal(
        binary, workspaces[0], store, env, "build", "//pkg:slow_emit", "--json"
    )
    gc_proc: subprocess.Popen[str] | None = None
    try:
        deadline = time.monotonic() + 20.0
        while time.monotonic() < deadline:
            if race_build.poll() is not None:
                out, err = race_build.communicate(timeout=5)
                raise RuntimeError(
                    f"round {round_idx}: GC-race build exited early ({race_build.returncode}):\n{out}\n{err}"
                )
            if find_ready_sandbox(workspaces[0], race_build.pid, READY_MARKER) is not None:
                break
            time.sleep(0.02)
        else:
            raise RuntimeError(f"round {round_idx}: GC-race build never became ready")

        # Launch manual GC while build is actively executing inside sandbox.
        gc_proc = spawn_anneal(
            binary, workspaces[1], store, env, "cache", "gc", "--max-bytes", "0"
        )
        t_build_done: float | None = None
        t_gc_done: float | None = None
        wait_deadline = time.monotonic() + CMD_TIMEOUT
        while (t_build_done is None or t_gc_done is None) and time.monotonic() < wait_deadline:
            if t_build_done is None and race_build.poll() is not None:
                t_build_done = time.monotonic()
            if t_gc_done is None and gc_proc.poll() is not None:
                t_gc_done = time.monotonic()
            if t_build_done is None or t_gc_done is None:
                time.sleep(0.01)

        rb_out, rb_err = race_build.communicate(timeout=10)
        gc_out, gc_err = gc_proc.communicate(timeout=10)
        if race_build.returncode != 0:
            raise RuntimeError(
                f"round {round_idx}: GC-race build failed ({race_build.returncode}):\n{rb_out}\n{rb_err}"
            )
        if gc_proc.returncode != 0:
            raise RuntimeError(
                f"round {round_idx}: concurrent manual GC failed ({gc_proc.returncode}):\n{gc_out}\n{gc_err}"
            )
        rb_rep = json.loads(rb_out)
        if not rb_rep.get("ok") or len(rb_rep.get("actions", [])) != 2:
            raise RuntimeError(
                f"round {round_idx}: GC-race build unexpected report: {rb_rep}"
            )
        if t_build_done is not None and t_gc_done is not None and t_gc_done + 0.05 < t_build_done:
            raise RuntimeError(
                f"round {round_idx}: manual GC finished before active build released store lock "
                f"(delta={t_gc_done - t_build_done:.3f}s)"
            )
    finally:
        _cleanup_procs([p for p in (race_build, gc_proc) if p is not None])

    gc_applied = parse_gc_output(gc_out, dry_run=False)
    if gc_applied["actions"] == 0 or gc_applied["blobs"] == 0:
        raise RuntimeError(
            f"round {round_idx}: manual GC did not evict entries:\n{gc_out}"
        )

    # Exclusive GC must sweep dormant claim files and clear actions/blobs.
    claims_dir = store / "claims"
    remaining_claims = (
        [p.name for p in claims_dir.iterdir()] if claims_dir.is_dir() else []
    )
    if remaining_claims:
        raise RuntimeError(
            f"round {round_idx}: exclusive GC left dormant claim files behind: {remaining_claims}"
        )
    stats_after = parse_cache_stats(
        run_anneal(binary, workspaces[0], store, env, "cache", "stats")
    )
    if stats_after["actions"] != 0 or stats_after["blobs"] != 0:
        raise RuntimeError(
            f"round {round_idx}: expected empty cache after --max-bytes 0 GC, got {stats_after}"
        )

    # 4e. Full post-GC rebuild across all W worktrees.
    wave1_inputs = [tok for _, tok in wave1_jobs]
    unique_count = len(set(wave1_inputs))
    rebuilt_jobs = [(init_ws(ws, tok), tok) for ws, tok in wave1_jobs]
    t_post = time.monotonic()
    post_reports = run_wave(binary, store, env, rebuilt_jobs)
    post_s = round(time.monotonic() - t_post, 3)
    post_exec = sum(rep["summary"]["executed"] for rep in post_reports)
    if not (2 * unique_count <= post_exec <= 2 * len(workspaces)):
        raise RuntimeError(
            f"round {round_idx}: expected {2 * unique_count}..{2 * len(workspaces)} "
            f"post-GC executions, got {post_exec}"
        )

    return {
        "auto_gc_busy_skipped": busy_skipped_stamp,
        "auto_gc_fresh_survived": True,
        "auto_gc_aged_evicted": True,
        "auto_gc_rate_limited": True,
        "stats_before_actions": stats_before["actions"],
        "stats_before_blobs": stats_before["blobs"],
        "dry_run_actions": dry_run["actions"],
        "dry_run_blobs": dry_run["blobs"],
        "gc_actions": gc_applied["actions"],
        "gc_blobs": gc_applied["blobs"],
        "gc_claims_swept": len(remaining_claims) == 0,
        "stats_after_actions": stats_after["actions"],
        "stats_after_blobs": stats_after["blobs"],
        "post_gc_executed": post_exec,
        "post_gc_wave_s": post_s,
    }


def sanitize_record(record: dict) -> dict:
    """Validate that a JSONL output record contains no absolute host paths."""
    serialized = json.dumps(record, sort_keys=True)
    for forbidden in ("/Users/", "/home/", "/private/var/", "/var/folders/", "/tmp/"):
        if forbidden in serialized:
            raise ValueError(
                f"unsanitized host path fragment {forbidden!r} found in JSONL record"
            )
    return record


def run_stress(
    binary: Path,
    *,
    rounds: int = 3,
    worktrees: int = 4,
    machine_jobs: int | None = None,
    slow_delay: float = 3.5,
    budget_delay: float = 0.35,
    jsonl_path: Path | None = None,
) -> list[dict]:
    """Execute the full multi-round concurrent worktree stress suite."""
    if rounds < 1:
        raise ValueError("--rounds must be >= 1")
    if worktrees < 3:
        raise ValueError("--worktrees must be >= 3")
    if machine_jobs is None:
        machine_jobs = min(2, worktrees - 1)
    if machine_jobs < 1 or machine_jobs >= worktrees:
        raise ValueError(
            f"--machine-jobs must be between 1 and worktrees-1 ({worktrees - 1}), got {machine_jobs}"
        )

    records: list[dict] = []
    with tempfile.TemporaryDirectory(prefix="anneal-stress-") as scratch:
        # Resolve symlinks (e.g., /var -> /private/var on macOS) so lsof/proc paths match.
        root = Path(scratch).resolve()
        store = root / "store"
        xdg = root / "xdg"
        xdg.mkdir(parents=True, exist_ok=True)
        env = build_base_env(store, xdg)

        workspaces = [init_ws(root / f"wt-{i:02d}") for i in range(worktrees)]
        peer = init_ws(root / "peer")

        for r in range(rounds):
            t0 = time.monotonic()
            wave_metrics, wave1_jobs = check_conflicting_waves(
                binary, workspaces, peer, store, env, r
            )
            producer_metrics = check_shared_producer_cancel(
                binary, workspaces, store, env, r, slow_delay
            )
            budget_metrics = check_shared_budget(
                binary,
                workspaces,
                peer,
                store,
                env,
                r,
                machine_jobs,
                budget_delay,
                wave1_jobs[0][1],
            )
            gc_metrics = check_gc_and_retention(
                binary, workspaces, peer, store, env, r, wave1_jobs
            )

            record = sanitize_record(
                {
                    "worktrees": worktrees,
                    "machine_jobs": machine_jobs,
                    "round": r,
                    "seconds": round(time.monotonic() - t0, 3),
                    "conflicting_waves": wave_metrics,
                    "shared_producer_cancel": producer_metrics,
                    "shared_budget": budget_metrics,
                    "gc_retention": gc_metrics,
                    # Legacy top-level summary keys preserved for quick inspection.
                    "cold_executed": wave_metrics["cold_executed"],
                    "peer_hits": wave_metrics["peer_hits"],
                    "cancel_code": producer_metrics["cancel_code"],
                    "gc_actions": gc_metrics["gc_actions"],
                    "post_gc_executed": gc_metrics["post_gc_executed"],
                }
            )
            records.append(record)
            line = json.dumps(record)
            print(line, flush=True)
            if jsonl_path is not None:
                jsonl_path.parent.mkdir(parents=True, exist_ok=True)
                with jsonl_path.open("a", encoding="utf-8") as fh:
                    fh.write(line + "\n")
    return records


def main(argv: list[str] | None = None) -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="Path to the anneal binary")
    parser.add_argument("--rounds", type=int, default=3, help="Number of stress rounds")
    parser.add_argument(
        "--worktrees",
        type=int,
        default=4,
        help="Number of concurrent worktrees (>= 3, default 4)",
    )
    parser.add_argument(
        "--machine-jobs",
        type=int,
        default=None,
        help="Shared --machine-jobs budget (< worktrees, default min(2, worktrees-1))",
    )
    parser.add_argument(
        "--slow-delay",
        type=float,
        default=3.5,
        help="Seconds for shared-producer cancel target (default 3.5)",
    )
    parser.add_argument(
        "--budget-delay",
        type=float,
        default=0.35,
        help="Seconds for steady budgeted action target (default 0.35)",
    )
    parser.add_argument(
        "--jsonl",
        type=Path,
        default=None,
        help="Optional path to append sanitized JSONL round records",
    )
    args = parser.parse_args(argv)
    binary = args.binary.resolve()
    if not binary.is_file():
        parser.error(f"anneal binary not found: {binary}")
    try:
        run_stress(
            binary,
            rounds=args.rounds,
            worktrees=args.worktrees,
            machine_jobs=args.machine_jobs,
            slow_delay=args.slow_delay,
            budget_delay=args.budget_delay,
            jsonl_path=args.jsonl,
        )
    except ValueError as exc:
        parser.error(str(exc))


if __name__ == "__main__":
    main()
