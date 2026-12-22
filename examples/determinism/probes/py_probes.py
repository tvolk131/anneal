#!/usr/bin/env python3
"""Nondeterminism regression corpus probes and stable controls (Python).

Every probe writes a Schema v1 JSON envelope to its declared output path:

    {
      "schema_version": 1,
      "probe_id": "<id>",
      "category": "<category>",
      "kind": "probe" | "control",
      "status": "ok" | "unsupported" | "error",
      "reason": null | "<explanation>",
      "os": "<sys.platform>",
      "arch": "<normalized arch>",
      "signal_digest": "<64-hex sha256 or null>",
      "summary": { ... non-sensitive structural metadata ... }
    }

Design invariants:
- Raw random bytes are NEVER written to the output file; RNG probes hash sampled
  entropy with SHA-256 and emit only the digest and byte-count metadata.
- Host usernames, absolute host paths, and hostnames are hashed into
  `signal_digest` rather than written verbatim so saved artifacts stay clean.
- Missing OS primitives or devices report `status = "unsupported"` rather than
  silently falling back to a fake success.
"""

from __future__ import annotations

import ctypes
import datetime
import hashlib
import io
import json
import locale
import os
import platform
import random
import secrets
import socket
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import uuid
from pathlib import Path
from typing import Any


SCHEMA_VERSION = 1


def normalize_arch() -> str:
    machine = platform.machine().lower()
    if machine in ("amd64", "x86_64"):
        return "x86_64"
    if machine in ("arm64", "aarch64"):
        return "arm64"
    return machine


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_json(obj: Any) -> str:
    payload = json.dumps(obj, sort_keys=True, separators=(",", ":")).encode("utf-8")
    return sha256_bytes(payload)


def make_envelope(
    *,
    probe_id: str,
    category: str,
    kind: str,
    status: str,
    signal_digest: str | None,
    summary: dict[str, Any],
    reason: str | None = None,
) -> dict[str, Any]:
    return {
        "schema_version": SCHEMA_VERSION,
        "probe_id": probe_id,
        "category": category,
        "kind": kind,
        "status": status,
        "reason": reason,
        "os": sys.platform,
        "arch": normalize_arch(),
        "signal_digest": signal_digest,
        "summary": summary,
    }


# ---------------------------------------------------------------------------
# 1. Wall & monotonic time
# ---------------------------------------------------------------------------


def probe_time_wall_clock() -> dict[str, Any]:
    wall_ns = time.time_ns()
    realtime_ns: int | None = None
    if hasattr(time, "clock_gettime_ns") and hasattr(time, "CLOCK_REALTIME"):
        realtime_ns = time.clock_gettime_ns(time.CLOCK_REALTIME)
    utc_iso = datetime.datetime.fromtimestamp(
        wall_ns / 1_000_000_000, tz=datetime.timezone.utc
    ).isoformat()
    digest = sha256_json(
        {
            "time_ns": wall_ns,
            "clock_realtime_ns": realtime_ns,
            "utc_iso": utc_iso,
        }
    )
    return make_envelope(
        probe_id="time_wall_clock",
        category="time",
        kind="probe",
        status="ok",
        signal_digest=digest,
        summary={
            "has_clock_realtime": realtime_ns is not None,
            "source_date_epoch_present": "SOURCE_DATE_EPOCH" in os.environ,
        },
    )


def probe_time_monotonic() -> dict[str, Any]:
    mono_ns = time.monotonic_ns()
    perf_ns = time.perf_counter_ns()
    proc_ns = time.process_time_ns()
    clock_mono_ns: int | None = None
    if hasattr(time, "clock_gettime_ns") and hasattr(time, "CLOCK_MONOTONIC"):
        clock_mono_ns = time.clock_gettime_ns(time.CLOCK_MONOTONIC)
    digest = sha256_json(
        {
            "monotonic_ns": mono_ns,
            "perf_counter_ns": perf_ns,
            "process_time_ns": proc_ns,
            "clock_monotonic_ns": clock_mono_ns,
        }
    )
    return make_envelope(
        probe_id="time_monotonic",
        category="time",
        kind="probe",
        status="ok",
        signal_digest=digest,
        summary={
            "has_clock_monotonic": clock_mono_ns is not None,
        },
    )


def probe_time_source_date_epoch() -> dict[str, Any]:
    """Build-tool-style timestamp probe sensitive to SOURCE_DATE_EPOCH & TZ/locale.

    When SOURCE_DATE_EPOCH is set (e.g., under `--execution-policy normalized`),
    uses that exact epoch seconds value without touching live wall time. When
    unset, falls back to live wall-clock nanoseconds (`time.time_ns()`), matching
    unnormalized tool behavior without accidental same-second collisions.
    """
    raw_sde = os.environ.get("SOURCE_DATE_EPOCH")
    if raw_sde is not None and raw_sde.strip() != "":
        epoch_sec = int(raw_sde.strip())
        timestamp_source = "source_date_epoch"
        timestamp_ns = epoch_sec * 1_000_000_000
    else:
        timestamp_source = "wall_clock_fallback"
        timestamp_ns = time.time_ns()

    dt = datetime.datetime.fromtimestamp(
        timestamp_ns / 1_000_000_000, tz=datetime.timezone.utc
    )
    formatted_utc = dt.strftime("%Y-%m-%dT%H:%M:%SZ")
    tz_env = os.environ.get("TZ", "")
    lc_all_env = os.environ.get("LC_ALL", "")
    lang_env = os.environ.get("LANG", "")
    preferred_encoding = locale.getpreferredencoding(False)

    digest = sha256_json(
        {
            "timestamp_source": timestamp_source,
            "timestamp_ns": timestamp_ns,
            "formatted_utc": formatted_utc,
            "tz": tz_env,
            "lc_all": lc_all_env,
            "lang": lang_env,
            "tzname": list(time.tzname),
            "preferred_encoding": preferred_encoding,
        }
    )
    return make_envelope(
        probe_id="time_source_date_epoch",
        category="time",
        kind="probe",
        status="ok",
        signal_digest=digest,
        summary={
            "timestamp_source": timestamp_source,
            "tz": tz_env,
            "lc_all": lc_all_env,
            "lang": lang_env,
        },
    )


# ---------------------------------------------------------------------------
# 2. RNG via APIs and device (NO raw random bytes ever emitted)
# ---------------------------------------------------------------------------


def _sample_direct_os_csprng(nbytes: int) -> tuple[str, bytes | None]:
    if hasattr(os, "getrandom"):
        return "os.getrandom", os.getrandom(nbytes, 0)
    if sys.platform == "darwin":
        libc = ctypes.CDLL(None)
        if hasattr(libc, "getentropy"):
            buf = ctypes.create_string_buffer(nbytes)
            rc = libc.getentropy(buf, ctypes.c_size_t(nbytes))
            if rc == 0:
                return "libc.getentropy", buf.raw
            raise OSError(f"getentropy returned {rc}")
    return "unavailable", None


def probe_rng_os_api() -> dict[str, Any]:
    sample_a = os.urandom(32)
    sample_b = secrets.token_bytes(32)
    direct_api, sample_c = _sample_direct_os_csprng(32)

    h = hashlib.sha256()
    h.update(b"os.urandom:")
    h.update(sample_a)
    h.update(b"|secrets.token_bytes:")
    h.update(sample_b)
    if sample_c is not None:
        h.update(b"|direct:")
        h.update(sample_c)

    return make_envelope(
        probe_id="rng_os_api",
        category="rng",
        kind="probe",
        status="ok",
        signal_digest=h.hexdigest(),
        summary={
            "apis": ["os.urandom", "secrets.token_bytes"]
            + ([direct_api] if sample_c is not None else []),
            "total_sampled_bytes": len(sample_a)
            + len(sample_b)
            + (len(sample_c) if sample_c is not None else 0),
        },
    )


def probe_rng_dev_urandom() -> dict[str, Any]:
    dev_path = Path("/dev/urandom")
    if not dev_path.exists():
        return make_envelope(
            probe_id="rng_dev_urandom",
            category="rng",
            kind="probe",
            status="unsupported",
            signal_digest=None,
            reason="/dev/urandom does not exist in this sandbox",
            summary={"device": "/dev/urandom", "available": False},
        )
    try:
        with dev_path.open("rb") as fh:
            raw = fh.read(32)
    except OSError as exc:
        return make_envelope(
            probe_id="rng_dev_urandom",
            category="rng",
            kind="probe",
            status="unsupported",
            signal_digest=None,
            reason=f"cannot read /dev/urandom: {exc}",
            summary={"device": "/dev/urandom", "available": False},
        )
    if len(raw) != 32:
        return make_envelope(
            probe_id="rng_dev_urandom",
            category="rng",
            kind="probe",
            status="error",
            signal_digest=None,
            reason=f"short read from /dev/urandom: got {len(raw)} bytes",
            summary={"device": "/dev/urandom", "bytes_read": len(raw)},
        )
    return make_envelope(
        probe_id="rng_dev_urandom",
        category="rng",
        kind="probe",
        status="ok",
        signal_digest=sha256_bytes(b"dev_urandom:" + raw),
        summary={"device": "/dev/urandom", "bytes_read": len(raw)},
    )


def probe_rng_unseeded_prng() -> dict[str, Any]:
    rng = random.Random()
    words = [rng.getrandbits(64) for _ in range(4)]
    u4 = uuid.uuid4().bytes
    str_hash = hash("anneal-nondeterminism-hash-seed-probe")

    h = hashlib.sha256()
    for w in words:
        h.update(w.to_bytes(8, "big"))
    h.update(u4)
    h.update(str_hash.to_bytes(16, "big", signed=True))

    return make_envelope(
        probe_id="rng_unseeded_prng",
        category="rng",
        kind="probe",
        status="ok",
        signal_digest=h.hexdigest(),
        summary={
            "sources": ["random.Random()", "uuid.uuid4()", "hash(str)"],
            "word_count": len(words),
        },
    )


# ---------------------------------------------------------------------------
# 3. Filesystem metadata and directory enumeration order
# ---------------------------------------------------------------------------


def probe_fs_inode_mtime() -> dict[str, Any]:
    input_path = Path("inputs/alpha.txt")
    input_st = input_path.stat()

    with tempfile.TemporaryDirectory(prefix="fs-meta-") as td:
        fresh_file = Path(td) / "ephemeral.txt"
        fresh_file.write_text("ephemeral probe payload\n", encoding="utf-8")
        fresh_st = fresh_file.stat()
        dir_st = Path(td).stat()

        payload = {
            "input_ino": input_st.st_ino,
            "input_dev": input_st.st_dev,
            "input_mtime_ns": input_st.st_mtime_ns,
            "input_ctime_ns": input_st.st_ctime_ns,
            "fresh_ino": fresh_st.st_ino,
            "fresh_dev": fresh_st.st_dev,
            "fresh_mtime_ns": fresh_st.st_mtime_ns,
            "fresh_ctime_ns": fresh_st.st_ctime_ns,
            "fresh_birthtime_ns": getattr(fresh_st, "st_birthtime_ns", None),
            "dir_ino": dir_st.st_ino,
            "dir_mtime_ns": dir_st.st_mtime_ns,
        }

    return make_envelope(
        probe_id="fs_inode_mtime",
        category="fs",
        kind="probe",
        status="ok",
        signal_digest=sha256_json(payload),
        summary={
            "inspected_input": "inputs/alpha.txt",
            "has_birthtime_ns": payload["fresh_birthtime_ns"] is not None,
        },
    )


def probe_fs_readdir_order() -> dict[str, Any]:
    staged_order = os.listdir("inputs")
    names = [f"entry_{i:02d}_probe.dat" for i in range(24)]
    with tempfile.TemporaryDirectory(prefix="fs-readdir-") as td:
        base = Path(td)
        # Create in non-lexicographical order (odds then reversed evens) to
        # exercise hash-indexed or insertion-order filesystems.
        creation_order = [n for idx, n in enumerate(names) if idx % 2 == 1] + list(
            reversed([n for idx, n in enumerate(names) if idx % 2 == 0])
        )
        for name in creation_order:
            (base / name).write_bytes(b"x")
        scratch_order = os.listdir(base)

    digest = sha256_json(
        {
            "staged_inputs_order": staged_order,
            "scratch_readdir_order": scratch_order,
        }
    )
    return make_envelope(
        probe_id="fs_readdir_order",
        category="fs",
        kind="probe",
        status="ok",
        signal_digest=digest,
        summary={
            "staged_entry_count": len(staged_order),
            "scratch_entry_count": len(scratch_order),
            "staged_is_sorted": staged_order == sorted(staged_order),
            "scratch_is_sorted": scratch_order == sorted(scratch_order),
        },
    )


def probe_fs_sandbox_paths() -> dict[str, Any]:
    cwd = os.getcwd()
    real_cwd = os.path.realpath(".")
    home = os.environ.get("HOME", "")
    tmpdir = os.environ.get("TMPDIR", "")
    pwd_env = os.environ.get("PWD", "")

    digest = sha256_json(
        {
            "cwd": cwd,
            "real_cwd": real_cwd,
            "home": home,
            "tmpdir": tmpdir,
            "pwd_env": pwd_env,
        }
    )
    return make_envelope(
        probe_id="fs_sandbox_paths",
        category="fs",
        kind="probe",
        status="ok",
        signal_digest=digest,
        summary={
            "cwd_is_canonical_work": cwd == "/work",
            "home_is_canonical_anneal": home == "/home/anneal",
            "tmpdir_is_canonical_tmp": tmpdir == "/tmp",
        },
    )


# ---------------------------------------------------------------------------
# 4. PID / Host / Environment
# ---------------------------------------------------------------------------


def probe_proc_pid() -> dict[str, Any]:
    pid = os.getpid()
    ppid = os.getppid()
    pgrp = os.getpgrp()
    sid: int | None
    try:
        sid = os.getsid(0)
    except OSError:
        sid = None

    digest = sha256_json({"pid": pid, "ppid": ppid, "pgrp": pgrp, "sid": sid})
    return make_envelope(
        probe_id="proc_pid",
        category="process_env",
        kind="probe",
        status="ok",
        signal_digest=digest,
        summary={
            "has_sid": sid is not None,
            "pid_is_low_namespaced": pid <= 16,
        },
    )


def probe_proc_host_identity() -> dict[str, Any]:
    u = os.uname()
    hostname = socket.gethostname()
    uid = os.getuid()
    gid = os.getgid()
    cpus = os.cpu_count()

    digest = sha256_json(
        {
            "hostname": hostname,
            "sysname": u.sysname,
            "nodename": u.nodename,
            "release": u.release,
            "version": u.version,
            "machine": u.machine,
            "uid": uid,
            "gid": gid,
            "cpu_count": cpus,
        }
    )
    return make_envelope(
        probe_id="proc_host_identity",
        category="process_env",
        kind="probe",
        status="ok",
        signal_digest=digest,
        summary={
            "hostname_is_anneal": hostname == "anneal",
            "uid_is_1000": uid == 1000,
            "gid_is_1000": gid == 1000,
            "sysname": u.sysname,
            "machine": u.machine,
        },
    )


INSPECTED_ENV_KEYS = (
    "ANNEAL_DET_PERTURB",
    "TZ",
    "LC_ALL",
    "LANG",
    "SOURCE_DATE_EPOCH",
    "PYTHONHASHSEED",
    "USER",
    "HOSTNAME",
    "TERM",
)


def probe_env_host_perturbation() -> dict[str, Any]:
    """Observes whether host-side env perturbations leak into the sandbox."""
    observed = {k: os.environ.get(k) for k in INSPECTED_ENV_KEYS}
    digest = sha256_json(observed)
    return make_envelope(
        probe_id="env_host_perturbation",
        category="process_env",
        kind="probe",
        status="ok",
        signal_digest=digest,
        summary={
            "perturb_var_leaked": "ANNEAL_DET_PERTURB" in os.environ,
            "source_date_epoch_present": "SOURCE_DATE_EPOCH" in os.environ,
            "tz": observed["TZ"],
            "lc_all": observed["LC_ALL"],
            "lang": observed["LANG"],
            "user": observed["USER"],
            "hostname_env": observed["HOSTNAME"],
            "total_env_keys": len(os.environ),
        },
    )


# ---------------------------------------------------------------------------
# 5. Subprocesses
# ---------------------------------------------------------------------------


def probe_subproc_fanout() -> dict[str, Any]:
    worker_count = 6
    worker_code = (
        "import os, sys; "
        "i = int(sys.argv[1]); "
        "acc = 0\n"
        "for k in range(2500): acc = (acc + k * (i + 3)) & 0xFFFF\n"
        "print(f'{i}:{os.getpid()}:{acc}')"
    )
    procs: dict[int, tuple[int, subprocess.Popen[str]]] = {}
    for idx in range(worker_count):
        proc = subprocess.Popen(
            [sys.executable, "-I", "-c", worker_code, str(idx)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        procs[proc.pid] = (idx, proc)

    completion_order: list[int] = []
    child_records: list[dict[str, Any]] = []
    remaining = set(procs.keys())
    while remaining:
        finished_pid, status = os.waitpid(-1, 0)
        if finished_pid not in remaining:
            continue
        remaining.remove(finished_pid)
        idx, proc = procs[finished_pid]
        stdout = proc.stdout.read().strip() if proc.stdout else ""
        stderr = proc.stderr.read().strip() if proc.stderr else ""
        if proc.stdout:
            proc.stdout.close()
        if proc.stderr:
            proc.stderr.close()
        proc.returncode = os.waitstatus_to_exitcode(status)
        if proc.returncode != 0:
            return make_envelope(
                probe_id="subproc_fanout",
                category="subprocess",
                kind="probe",
                status="error",
                signal_digest=None,
                reason=f"child {idx} failed with rc={proc.returncode}: {stderr}",
                summary={"worker_count": worker_count},
            )
        completion_order.append(idx)
        child_records.append({"idx": idx, "pid": finished_pid, "stdout": stdout})

    digest = sha256_json(
        {
            "completion_order": completion_order,
            "children": child_records,
        }
    )
    return make_envelope(
        probe_id="subproc_fanout",
        category="subprocess",
        kind="probe",
        status="ok",
        signal_digest=digest,
        summary={
            "worker_count": worker_count,
            "completed": len(completion_order),
        },
    )


def probe_subproc_pipe_interleave() -> dict[str, Any]:
    worker_count = 6
    lines_per_worker = 16
    r_fd, w_fd = os.pipe()
    worker_code = (
        "import os, sys\n"
        "idx = int(sys.argv[1])\n"
        "fd = int(sys.argv[2])\n"
        "n = int(sys.argv[3])\n"
        "for k in range(n):\n"
        "    os.write(fd, f'{idx}:{k}\\n'.encode('ascii'))\n"
    )
    procs: list[subprocess.Popen[bytes]] = []
    try:
        for idx in range(worker_count):
            procs.append(
                subprocess.Popen(
                    [
                        sys.executable,
                        "-I",
                        "-c",
                        worker_code,
                        str(idx),
                        str(w_fd),
                        str(lines_per_worker),
                    ],
                    pass_fds=(w_fd,),
                    close_fds=True,
                )
            )
    finally:
        os.close(w_fd)

    chunks: list[bytes] = []
    try:
        while True:
            buf = os.read(r_fd, 4096)
            if not buf:
                break
            chunks.append(buf)
    finally:
        os.close(r_fd)

    exit_codes = [p.wait() for p in procs]
    if any(rc != 0 for rc in exit_codes):
        return make_envelope(
            probe_id="subproc_pipe_interleave",
            category="subprocess",
            kind="probe",
            status="error",
            signal_digest=None,
            reason=f"child exited non-zero: {exit_codes}",
            summary={"worker_count": worker_count},
        )

    stream = b"".join(chunks)
    lines = stream.splitlines()
    digest = sha256_bytes(stream)
    return make_envelope(
        probe_id="subproc_pipe_interleave",
        category="subprocess",
        kind="probe",
        status="ok",
        signal_digest=digest,
        summary={
            "worker_count": worker_count,
            "total_lines": len(lines),
            "expected_lines": worker_count * lines_per_worker,
        },
    )


# ---------------------------------------------------------------------------
# 6. Threads & Scheduling
# ---------------------------------------------------------------------------


def probe_threads_race_order() -> dict[str, Any]:
    thread_count = 8
    rounds = 12
    barrier = threading.Barrier(thread_count)
    lock = threading.Lock()
    events: list[tuple[int, int]] = []

    def worker(tid: int) -> None:
        barrier.wait()
        for r in range(rounds):
            acc = 0
            for k in range(300):
                acc = (acc + k * (tid + 1)) & 0xFFFF
            time.sleep(0)
            with lock:
                events.append((tid, r))

    threads = [threading.Thread(target=worker, args=(i,)) for i in range(thread_count)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()

    digest = sha256_json(events)
    return make_envelope(
        probe_id="threads_race_order",
        category="threads",
        kind="probe",
        status="ok",
        signal_digest=digest,
        summary={
            "thread_count": thread_count,
            "rounds": rounds,
            "total_events": len(events),
        },
    )


def probe_threads_native_id() -> dict[str, Any]:
    thread_count = 4
    lock = threading.Lock()
    observed: list[dict[str, Any]] = []

    def worker(idx: int) -> None:
        ident = threading.get_ident()
        native_id = (
            threading.get_native_id() if hasattr(threading, "get_native_id") else None
        )
        with lock:
            observed.append({"idx": idx, "ident": ident, "native_id": native_id})

    threads = [threading.Thread(target=worker, args=(i,)) for i in range(thread_count)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()

    digest = sha256_json(
        {
            "main_ident": threading.get_ident(),
            "main_native_id": (
                threading.get_native_id()
                if hasattr(threading, "get_native_id")
                else None
            ),
            "workers": observed,
        }
    )
    return make_envelope(
        probe_id="threads_native_id",
        category="threads",
        kind="probe",
        status="ok",
        signal_digest=digest,
        summary={
            "thread_count": thread_count,
            "has_native_id": hasattr(threading, "get_native_id"),
        },
    )


# ---------------------------------------------------------------------------
# 8. Stable Controls (must ALWAYS converge across workspaces/stores/perturbations)
# ---------------------------------------------------------------------------


def control_pure_hash() -> dict[str, Any]:
    inputs_dir = Path("inputs")
    entries = sorted(p.name for p in inputs_dir.iterdir() if p.is_file())
    h = hashlib.sha256()
    total_bytes = 0
    for name in entries:
        data = (inputs_dir / name).read_bytes()
        total_bytes += len(data)
        h.update(name.encode("utf-8"))
        h.update(b"\x00")
        h.update(data)
        h.update(b"\x00")

    return make_envelope(
        probe_id="control_pure_hash",
        category="control",
        kind="control",
        status="ok",
        signal_digest=h.hexdigest(),
        summary={
            "file_count": len(entries),
            "total_bytes": total_bytes,
            "files": entries,
        },
    )


def control_seeded_prng() -> dict[str, Any]:
    rng = random.Random(0x5EED1234)
    h = hashlib.sha256()
    count = 1024
    for _ in range(count):
        h.update(rng.getrandbits(32).to_bytes(4, "big"))
    return make_envelope(
        probe_id="control_seeded_prng",
        category="control",
        kind="control",
        status="ok",
        signal_digest=h.hexdigest(),
        summary={
            "seed_hex": "0x5eed1234",
            "sample_count": count,
        },
    )


def control_canonical_tar() -> dict[str, Any]:
    inputs_dir = Path("inputs")
    entries = sorted(p.name for p in inputs_dir.iterdir() if p.is_file())
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w", format=tarfile.USTAR_FORMAT) as tf:
        for name in entries:
            data = (inputs_dir / name).read_bytes()
            info = tarfile.TarInfo(name=f"inputs/{name}")
            info.size = len(data)
            info.mtime = 0
            info.uid = 0
            info.gid = 0
            info.uname = "anneal"
            info.gname = "anneal"
            info.mode = 0o644
            tf.addfile(info, io.BytesIO(data))
    archive_bytes = buf.getvalue()
    return make_envelope(
        probe_id="control_canonical_tar",
        category="control",
        kind="control",
        status="ok",
        signal_digest=sha256_bytes(archive_bytes),
        summary={
            "file_count": len(entries),
            "archive_bytes": len(archive_bytes),
        },
    )


PROBES = {
    "time_wall_clock": probe_time_wall_clock,
    "time_monotonic": probe_time_monotonic,
    "time_source_date_epoch": probe_time_source_date_epoch,
    "rng_os_api": probe_rng_os_api,
    "rng_dev_urandom": probe_rng_dev_urandom,
    "rng_unseeded_prng": probe_rng_unseeded_prng,
    "fs_inode_mtime": probe_fs_inode_mtime,
    "fs_readdir_order": probe_fs_readdir_order,
    "fs_sandbox_paths": probe_fs_sandbox_paths,
    "proc_pid": probe_proc_pid,
    "proc_host_identity": probe_proc_host_identity,
    "env_host_perturbation": probe_env_host_perturbation,
    "subproc_fanout": probe_subproc_fanout,
    "subproc_pipe_interleave": probe_subproc_pipe_interleave,
    "threads_race_order": probe_threads_race_order,
    "threads_native_id": probe_threads_native_id,
    "control_pure_hash": control_pure_hash,
    "control_seeded_prng": control_seeded_prng,
    "control_canonical_tar": control_canonical_tar,
}


def main(argv: list[str] | None = None) -> int:
    args = sys.argv[1:] if argv is None else argv
    if len(args) != 2:
        print(
            f"usage: {sys.argv[0]} <probe_id> <out_json_path>",
            file=sys.stderr,
        )
        return 2
    probe_id, out_path = args
    fn = PROBES.get(probe_id)
    if fn is None:
        print(f"unknown probe_id: {probe_id}", file=sys.stderr)
        return 2

    envelope = fn()
    out = Path(out_path)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(
        json.dumps(envelope, sort_keys=True, indent=2) + "\n",
        encoding="utf-8",
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
