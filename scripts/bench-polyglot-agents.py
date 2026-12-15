"""Measure shared vs private stores across copies of the polyglot release example."""

import argparse
import hashlib
import json
import os
import resource
import shutil
import statistics
import subprocess
import tarfile
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

EXAMPLE = Path(__file__).resolve().parents[1] / "examples/polyglot"


def validate(archive: Path, version: int) -> str:
    """Check each consumer against an external expectation after the timed batch."""
    with tarfile.open(archive, "r:gz") as tar:

        def member(name):
            return tar.extractfile("polyglot-release/" + name).read()

        config = json.loads(member("etc/app.json"))
        web = json.loads(member("share/web/manifest.json"))
        server = archive.with_suffix(".bin")
        server.write_bytes(member("bin/api-server"))
        server.chmod(0o700)
        health = json.loads(subprocess.check_output([server, "--health"], timeout=10))
        server.unlink()
        html = member("share/web/index.html").decode()
        if (
            config["api_version"] != version
            or health["api_version"] != version
            or web["health"] != health
            or f"(v{version})" not in html
            or b"interface HealthResponse" not in member("types/api-types.ts")
        ):
            raise RuntimeError(
                f"expected version {version}, found {config}, {health}, {web}"
            )
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    archive.unlink()
    return digest


def experiment(
    binary: Path, count: int, budget: int, shared: bool, trial: int, debug: str
):
    manifest = os.environ["ANNEAL_TOOLCHAIN_MANIFEST"]
    with tempfile.TemporaryDirectory(prefix="anneal-polyglot-") as temp:
        root = Path(temp).resolve()
        env = {
            k: v
            for k, v in os.environ.items()
            if not k.startswith(("ANNEAL_", "CARGO_", "RUSTC_", "GIT_"))
            and k not in {"CI", "RUSTFLAGS", "RUSTDOCFLAGS"}
        }
        env.update(
            ANNEAL_TOOLCHAIN_MANIFEST=manifest, XDG_CONFIG_HOME=str(root / "settings")
        )
        # Match the local action parallelism. The shared limit cannot throttle
        # isolated stores, so disable it in both arms unless explicitly requested.
        if budget:
            env["ANNEAL_MACHINE_JOBS"] = str(budget)
        trees = [root / f"copy-{i}" for i in range(count)]
        for tree in trees:
            shutil.copytree(
                EXAMPLE,
                tree,
                ignore=shutil.ignore_patterns(
                    ".anneal",
                    "target",
                    "node_modules",
                    "dist",
                    "generated",
                    ".pnpm-store",
                ),
            )
        spec = (EXAMPLE / "config/app.ncl").read_text()
        distinct = list(range(101, 101 + count))
        phases = [
            ("cold", [1] * count),
            ("noop", [1] * count),
            ("diverge", distinct),
            ("exchange", distinct[1:] + distinct[:1]),
            ("restore", [1] * count),
        ]
        known = {}
        for phase, versions in phases:
            for tree, version in zip(trees, versions):
                path = tree / "config/app.ncl"
                new = spec.replace("api_version = 1,", f"api_version = {version},")
                if new != path.read_text():
                    path.write_text(new)

            barrier = threading.Barrier(count + 1, timeout=60)

            def build(i):
                local = dict(
                    env, ANNEAL_STORE_DIR=str(root / "store") if shared else "local"
                )
                barrier.wait()
                start = time.monotonic()
                result = subprocess.run(
                    [
                        binary,
                        "--debug-info",
                        debug,
                        "build",
                        "//release:bundle",
                        "--out",
                        "../out-%d.tar.gz" % i,
                        "--json",
                    ],
                    cwd=trees[i],
                    env=local,
                    timeout=300,
                    text=True,
                    capture_output=True,
                )
                end = time.monotonic()
                if result.returncode:
                    raise RuntimeError(result.stderr[-1500:] + result.stdout[-2500:])
                report = json.loads(result.stdout)
                stats = report["summary"]
                if not report["ok"] or stats["skipped"] or stats["remote_hits"]:
                    raise RuntimeError(report)
                if phase in {"noop", "restore"} and stats["executed"]:
                    raise RuntimeError(f"unexpected cache miss on {phase}: {stats}")
                return end, dict(
                    agent=i,
                    version=versions[i],
                    seconds=round(end - start, 4),
                    executed=stats["executed"],
                    hits=stats["local_hits"],
                )

            with ThreadPoolExecutor(max_workers=count) as pool:
                jobs = [pool.submit(build, i) for i in range(count)]
                before = resource.getrusage(resource.RUSAGE_CHILDREN)
                start = time.monotonic()
                barrier.wait()
                results = [job.result() for job in jobs]
                after = resource.getrusage(resource.RUSAGE_CHILDREN)
            rows = []
            for end, row in results:
                digest = validate(root / f"out-{row['agent']}.tar.gz", row["version"])
                if phase in {"restore", "noop"} and digest != known[row["agent"]]:
                    raise RuntimeError(
                        "same checkout did not recover the original release bytes"
                    )
                if phase == "cold":
                    known[row["agent"]] = digest
                rows.append(row)
            yield dict(
                trial=trial,
                workers=count,
                store="shared" if shared else "private",
                phase=phase,
                debug_info=debug,
                machine_jobs=budget,
                wall_s=round(max(end for end, _ in results) - start, 4),
                cpu_s=round(
                    after.ru_utime + after.ru_stime - before.ru_utime - before.ru_stime,
                    4,
                ),
                median_s=statistics.median(r["seconds"] for r in rows),
                executed=sum(r["executed"] for r in rows),
                hits=sum(r["hits"] for r in rows),
                validated=len(rows),
                jobs=rows,
            )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--workers", type=int, nargs="+", default=[3, 6, 10])
    parser.add_argument("--trials", type=int, default=2)
    parser.add_argument("--machine-jobs", type=int, default=0)
    parser.add_argument("--debug-info", choices=["none", "full"], default="none")
    args = parser.parse_args()
    if min(args.workers) < 2 or args.trials < 1 or args.machine_jobs < 0:
        parser.error("use at least two workers, one trial and a nonnegative job limit")
    for n in args.workers:
        for trial in range(1, args.trials + 1):
            for shared in (False, True) if trial % 2 else (True, False):
                for row in experiment(
                    args.binary.resolve(),
                    n,
                    args.machine_jobs,
                    shared,
                    trial,
                    args.debug_info,
                ):
                    print(json.dumps(row), flush=True)


if __name__ == "__main__":
    main()
