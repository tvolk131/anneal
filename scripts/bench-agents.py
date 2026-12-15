"""Linux multi-worktree workload and cgroup telemetry. See docs/benchmarks/agents.md."""

import argparse
import bisect
import hashlib
import json
import os
import random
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

ROOT = Path(__file__).resolve().parents[1]
FIXTURE = ROOT / "crates/anneal-analysis/tests/fixtures/cargo-external"
CLI = ROOT / "target/release/anneal"
NAMES = [
    "alpha",
    "bravo",
    "charlie",
    "delta",
    "echo",
    "foxtrot",
    "golf",
    "hotel",
    "india",
    "juliet",
]


def run(cwd, *args):
    result = subprocess.run(
        args, check=False, cwd=cwd, text=True, capture_output=True, timeout=600
    )
    if result.returncode:
        raise RuntimeError(
            f"{args} in {cwd}: {result.stdout[-2500:]} {result.stderr[-2500:]}"
        )
    return result.stdout


def edit(tree, revision):
    name = tree.name
    (tree / "revision.txt").write_text(f"{revision}\n")
    (tree / "entry.toml").write_text(f'name = "{name}"\n')
    expected = (
        f'{revision}:{{"name":"{name}"}}:{hashlib.sha256(name.encode()).hexdigest()}'
    )
    (tree / "expected.txt").write_text(expected)
    return expected


def prepare(tmp, names, declared):
    repo = tmp / "repo.git"
    run(tmp, "git", "init", "--bare", "--quiet", repo)
    for index, name in enumerate(names, 1):
        tree = tmp / name
        run(repo, "git", "worktree", "add", "--orphan", "--quiet", tree)
        shutil.copytree(
            FIXTURE,
            tree,
            dirs_exist_ok=True,
            ignore=shutil.ignore_patterns("target", ".anneal"),
        )
        inputs = ", vendor_proc_macro_inputs=[]" if declared else ""
        (tree / "BUILD").write_text(f'cargo_workspace(name="ws"{inputs})\n')
        with (tree / "src/lib.rs").open("a") as lib:
            lib.write(
                '\n#[test] fn current() { assert_eq!(report(), include_str!("../expected.txt")); }\n'
            )
        edit(tree, index)


def counter(path, key):
    for line in path.read_text().splitlines():
        if line.startswith(key + " "):
            return int(line.split()[-1].split("=")[-1])
    raise ValueError(f"{key} missing in {path}")


def read_probe(tmp, names, device, evict):
    """Replay identical random reads from our disposable Cargo targets."""
    block = 16 * 1024
    count = 128
    stat = Path("/sys/class/block") / device / "stat"
    work = []
    files = []
    total = 0
    for index, name in enumerate(names):
        ends = []
        paths = []
        seen = set()
        blocks = 0
        for path in sorted((tmp / name / "target").rglob("*")):
            if path.is_symlink() or not path.is_file():
                continue
            info = path.stat()
            if info.st_ino in seen or info.st_size < block:
                continue
            seen.add(info.st_ino)
            paths.append(path)
            blocks += info.st_size // block
            ends.append(blocks)
        rng = random.Random(101 + index)
        plan = []
        for _ in range(count):
            pos = rng.randrange(blocks)
            i = bisect.bisect_right(ends, pos)
            plan.append((paths[i], (pos - (ends[i - 1] if i else 0)) * block))
        work.append(plan)
        files.extend(paths)
        total += blocks

    def disk():
        fields = stat.read_text().split()
        return [int(fields[i]) for i in (0, 2, 6, 9)]

    def worker(plan, barrier):
        barrier.wait(timeout=30)
        digest = hashlib.sha256()
        latency = []
        for path, offset in plan:
            start = time.monotonic()
            with path.open("rb", buffering=0) as f:
                os.posix_fadvise(f.fileno(), 0, 0, os.POSIX_FADV_RANDOM)
                data = os.pread(f.fileno(), block, offset)
            latency.append(time.monotonic() - start)
            if len(data) != block:
                raise RuntimeError("short artifact read")
            digest.update(data)
        return digest.digest(), latency

    expected = None
    phases = ["first", "repeat"]
    if evict:
        phases.extend(["after_advice", "repeat_after_advice"])
    # Let asynchronous writes settle without flushing a shared host.
    time.sleep(10)
    for phase in phases:
        if phase == "after_advice":
            # Only files we just built. The kernel can ignore this advice.
            for path in files:
                with path.open("rb", buffering=0) as f:
                    os.fdatasync(f.fileno())
                    os.posix_fadvise(f.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
        barrier = threading.Barrier(len(names))
        with ThreadPoolExecutor(len(names)) as pool:
            before = disk()
            start = time.monotonic()
            results = list(pool.map(worker, work, [barrier] * len(names)))
            elapsed = time.monotonic() - start
            reads, sectors, writes, busy = (
                a - b for a, b in zip(disk(), before, strict=True)
            )
        digests = [r[0] for r in results]
        if expected is not None and digests != expected:
            raise RuntimeError("artifact contents changed on replay")
        expected = digests
        latency = sorted(t for _, times in results for t in times)
        print(
            json.dumps(
                {
                    "tool": "cargo",
                    "phase": f"read_{phase}",
                    "corpus_mib": total * block / 2**20,
                    "requests": len(latency),
                    "read_bytes": block,
                    "wall_s": round(elapsed, 5),
                    "p50_ms": round(statistics.median(latency) * 1000, 3),
                    "p95_ms": round(latency[int(len(latency) * 0.95)] * 1000, 3),
                    "device_busy_s": busy / 1000,
                    "device_reads": reads,
                    "device_read_mib": sectors / 2048,
                    "device_write_mib": writes / 2048,
                }
            ),
            flush=True,
        )


def batch(tmp, tool, phase, names, device, zfs_stats):
    # Run in a fresh scope per batch so memory.peak is independent of prior builds.
    group = Path("/sys/fs/cgroup") / Path(
        Path("/proc/self/cgroup").read_text().split("::")[1].strip()
    ).relative_to("/")
    dev = tmp.stat().st_dev
    stat = (
        Path("/sys/class/block") / device / "stat"
        if device
        else Path(f"/sys/dev/block/{os.major(dev)}:{os.minor(dev)}/stat")
    )
    barrier = threading.Barrier(len(names))
    testing = phase == "test"
    cargo = tool == "cargo"

    def job(name):
        tree = tmp / name
        if cargo:
            args = [
                "cargo",
                "test" if testing else "build",
                "--workspace",
                "--locked",
                "--offline",
            ]
            if testing:
                args.append("--lib")
        else:
            args = [CLI, "--exec-mode", "incremental", "--host-toolchains"]
            args += (
                ["test", "//:ws[test:unit:report]"] if testing else ["build", "//:ws"]
            )
            args.append("--json")
        barrier.wait(timeout=30)
        started = time.monotonic()
        output = run(tree, *args)
        row = {"agent": name, "seconds": round(time.monotonic() - started, 3)}
        if cargo:
            if testing and "1 passed" not in output:
                raise RuntimeError(output)
        else:
            result = json.loads(output)
            actions = result["actions"]
            if (
                not result["ok"]
                or not actions
                or (testing and not any(a["test_exit"] == 0 for a in actions))
            ):
                raise RuntimeError(output)
            row.update(result["rustc"])
            row["executed"] = sum(a["cache"] == "none" for a in actions)
            if phase == "noop" and row["executed"]:
                raise RuntimeError("uncached no-op")
        return row

    def sample():
        usage = resource.getrusage(resource.RUSAGE_CHILDREN)
        disk = stat.read_text().split()
        stats = {
            "cpu_s": counter(group / "cpu.stat", "usage_usec") / 1e6,
            "io_stall_s": counter(group / "io.pressure", "some") / 1e6,
            "memory_stall_s": counter(group / "memory.pressure", "some") / 1e6,
            "read_mib": usage.ru_inblock / 2048,
            "write_mib": usage.ru_oublock / 2048,
            "device_busy_s": int(disk[9]) / 1000,
            "device_read_mib": int(disk[2]) / 2048,
            "device_write_mib": int(disk[6]) / 2048,
        }
        if zfs_stats:
            stats["dataset_read_mib"] = counter(zfs_stats, "nread") / 2**20
            stats["dataset_write_mib"] = counter(zfs_stats, "nwritten") / 2**20
        return stats

    before = sample()
    start = time.monotonic()
    peak = 0
    with ThreadPoolExecutor(len(names)) as pool:
        futures = [pool.submit(job, name) for name in names]
        while not all(f.done() for f in futures):
            peak = max(peak, counter(group / "memory.stat", "anon"))
            time.sleep(0.025)
        jobs = [f.result() for f in futures]
    elapsed = time.monotonic() - start
    delta = {k: round(v - before[k], 4) for k, v in sample().items()}
    times = [r["seconds"] for r in jobs]
    peak_total = int((group / "memory.peak").read_text())
    if not testing:
        for i, name in enumerate(names, 1):
            tree = tmp / name
            binary = tree / "target/debug/report"
            if not cargo:
                (binary,) = (tree / ".anneal/local/warm").glob("*/target/debug/report")
            revision = i + (100 if phase == "edit" else 0)
            expected = f'{revision}:{{"name":"{name}"}}:{hashlib.sha256(name.encode()).hexdigest()}'
            if run(tree, binary).strip() != expected:
                raise RuntimeError(f"stale result in {tree}")
    print(
        json.dumps(
            dict(
                tool=tool,
                phase=phase,
                jobs=jobs,
                wall_s=round(elapsed, 3),
                first_s=min(times),
                median_s=statistics.median(times),
                last_s=max(times),
                peak_anon_mib=round(peak / 2**20),
                peak_total_mib=round(peak_total / 2**20),
                **delta,
            )
        ),
        flush=True,
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tool", choices=["cargo", "unlimited", "2", "4", "4-declared"])
    parser.add_argument("--scratch", type=Path, default=ROOT)
    parser.add_argument(
        "--device", help="Underlying Linux block device name for device-wide counters"
    )
    parser.add_argument(
        "--zfs-stats", type=Path, help="Dataset objset file under /proc/spl/kstat/zfs"
    )
    parser.add_argument("--agents", type=int, choices=range(1, 11), default=10)
    parser.add_argument(
        "--read-probe",
        action="store_true",
        help="Replay random reads from native Cargo targets",
    )
    parser.add_argument(
        "--evict-probe-files",
        action="store_true",
        help="Also advise Linux to drop just the generated target files before another replay",
    )
    parser.add_argument("--batch", nargs=2, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.read_probe and (args.tool != "cargo" or not args.device):
        parser.error("--read-probe requires cargo and --device")
    if args.evict_probe_files and not args.read_probe:
        parser.error("--evict-probe-files requires --read-probe")
    names = NAMES[: args.agents]
    if args.batch:
        batch(
            Path(args.batch[0]),
            args.tool,
            args.batch[1],
            names,
            args.device,
            args.zfs_stats,
        )
        return
    telemetry = []
    if args.device:
        telemetry.extend(["--device", args.device])
    if args.zfs_stats:
        telemetry.extend(["--zfs-stats", args.zfs_stats.resolve()])
    with tempfile.TemporaryDirectory(
        dir=args.scratch.resolve(), prefix=".agents-"
    ) as folder:
        tmp = Path(folder)
        for key in list(os.environ):
            if key.startswith(("ANNEAL_", "GIT_")) or key in (
                "CARGO_TARGET_DIR",
                "RUSTFLAGS",
            ):
                del os.environ[key]
        os.environ.update(
            ANNEAL_STORE_DIR=str(tmp / "store"),
            RUSTC_WRAPPER="",
            CARGO_INCREMENTAL="0",
            ANNEAL_VERIFY_MACRO_INPUTS="0",
            GIT_CONFIG_GLOBAL=os.devnull,
        )
        limit = args.tool.split("-")[0]
        if limit.isdigit():
            os.environ["ANNEAL_MACHINE_JOBS"] = limit
        prepare(tmp, names + ["seed"], args.tool.endswith("-declared"))
        if args.tool == "cargo":
            run(tmp / "seed", "cargo", "fetch", "--locked")
        else:
            # Prepare only package downloads and extractions. The seed has
            # distinct inputs, a separate target and compiler caching disabled.
            run(
                tmp / "seed",
                "env",
                "ANNEAL_RUSTC_CACHE=0",
                CLI,
                "--host-toolchains",
                "--exec-mode",
                "incremental",
                "build",
                "//:ws",
            )
        for phase in ("fresh", "noop", "edit", "test"):
            if phase == "edit":
                for i, name in enumerate(names, 1):
                    edit(tmp / name, i + 100)
            subprocess.run(
                [
                    "systemd-run",
                    "--user",
                    "--scope",
                    "--quiet",
                    sys.executable,
                    str(Path(__file__).resolve()),
                    args.tool,
                    "--agents",
                    str(args.agents),
                    *telemetry,
                    "--batch",
                    tmp,
                    phase,
                ],
                check=True,
            )
        if args.read_probe:
            read_probe(tmp, names, args.device, args.evict_probe_files)


if __name__ == "__main__":
    main()
