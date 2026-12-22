"""Benchmark post-compile sharing. See docs/benchmarks/macros.md."""

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
FIXTURE = ROOT / "crates/anneal-analysis/tests/fixtures/cargo-external"
CONSUMERS = ("serde", "serde_spanned", "toml_datetime", "toml_edit", "toml")
TREES = ("alpha", "bravo", "charlie")


def run(cwd, args, env):
    result = subprocess.run(
        args, cwd=cwd, env=env, text=True, capture_output=True, check=False
    )
    if result.returncode:
        raise RuntimeError(f"{args} in {cwd}\n{result.stdout}\n{result.stderr}")
    return result


def worktrees(tmp, env):
    repo = tmp / "repo.git"
    run(tmp, ["git", "init", "--bare", "--quiet", repo], env)
    for revision, name in enumerate(TREES, 1):
        tree = tmp / name
        run(repo, ["git", "worktree", "add", "--orphan", "--quiet", tree], env)
        for file in (
            "Cargo.lock",
            "Cargo.toml",
            "build.rs",
            "src/main.rs",
            "src/lib.rs",
        ):
            dest = tree / file
            dest.parent.mkdir(exist_ok=True)
            shutil.copyfile(FIXTURE / file, dest)
        (tree / "BUILD").write_text('cargo_workspace(name = "ws")\n')
        (tree / "revision.txt").write_text(f"{revision}\n")
        (tree / "entry.toml").write_text(f'name = "{name}"\n')


def outputs(tree, revision, env):
    (target,) = (tree / ".anneal/local/warm").glob("*/target/debug")
    name = tree.name
    digest = hashlib.sha256(name.encode()).hexdigest()
    expected = f'{revision}:{{"name":"{name}"}}:{digest}\n'
    actual = run(tree, [target / "report"], env).stdout
    if actual != expected:
        raise RuntimeError(f"{tree}: expected {expected!r}, got {actual!r}")

    consumers = []
    for crate in CONSUMERS:
        for ext in ("rlib", "rmeta"):
            (artifact,) = (target / "deps").glob(f"lib{crate}-*.{ext}")
            consumers.append(artifact)
    files = [target / "report", target / "libreport.rlib", *consumers]
    hashes = {p.name: hashlib.sha256(p.read_bytes()).hexdigest() for p in files}
    return hashes, sum(p.stat().st_size for p in consumers)


def measure(cli, tree, env, mode, case, require_sharing):
    start = time.perf_counter()
    build = run(tree, [cli, "--exec-mode", "incremental", "-v", "build", "//:ws"], env)
    elapsed = time.perf_counter() - start
    log = build.stdout

    def check(condition, message):
        if not condition:
            raise RuntimeError(f"{mode}/{tree.name}/{case}: {message}\n{log}")

    actions = re.search(r"demanded \((\d+) executed, (\d+) cached,", log)
    check(actions, "missing action summary")
    executed, cached = map(int, actions.groups())
    cache = re.search(
        r"rustc cache: (\d+) crate hit\(s\), (\d+) miss\(es\), (\d+) stored", log
    )
    hits, misses, stored = map(int, cache.groups()) if cache else (0, 0, 0)
    dedup = re.search(r"rustc dedup: (\d+)", log)
    shared = int(dedup[1]) if dedup else 0
    clone_count = re.search(r"(\d+) CoW clone\(s\)", log)
    clones = int(clone_count[1]) if clone_count else 0
    skipped = [line for line in build.stderr.splitlines() if "op=skipped" in line]
    if case == "noop":
        check(
            executed == 0
            and cached > 0
            and "CACHED  cargo_workspace build //:ws" in log,
            "expected a fully cached build",
        )
        check(
            "rustc cache:" not in log and "[rustc-cache]" not in build.stderr,
            "unexpected compiler activity on no-op",
        )
    else:
        check("ok  cargo_workspace build //:ws" in log, "Cargo did not execute")
        if mode == "reference":
            check(
                "rustc cache:" not in log and "[rustc-cache]" not in build.stderr,
                "cold reference used the compiler cache",
            )
        else:
            for crate in CONSUMERS:
                check(
                    any(
                        f"/lib{crate}-" in line and ".rlib" in line for line in skipped
                    ),
                    f"missing fresh compile of {crate}",
                )
            if case == "seed":
                check(hits == 0 and stored >= 20, "compiler cache did not populate")
            elif case == "warm":
                check(executed == 1, "expected only the Cargo build to execute")
                check(hits >= 20, "expected at least 20 cross-worktree compiler hits")
    if mode != "on" or case == "noop":
        check(not shared, "unexpected post-compile sharing")
    elif case == "warm" and (require_sharing or clones):
        check(shared > 0, "expected post-compile sharing on a clone-capable volume")
    timing = next(
        (
            line
            for line in log.splitlines()
            if line.startswith("timing  cargo_workspace build ")
        ),
        None,
    )
    return {
        "mode": mode,
        "tree": tree.name,
        "case": case,
        "seconds": round(elapsed, 4),
        "executed": executed,
        "cached": cached,
        "hits": hits,
        "misses": misses,
        "stored": stored,
        "clones": clones,
        "shared": shared,
        "cargo_timing": timing,
    }


def concurrent_batch(cli, tmp, env, jobs, reference):
    # Race three distinct builds against one empty store. Any participant
    # may be the producer for a particular crate, so check aggregate reuse.
    env = dict(
        env,
        ANNEAL_STORE_DIR=str(tmp / "concurrent"),
        ANNEAL_MACHINE_JOBS=str(jobs),
        ANNEAL_RUSTC_CACHE="1",
        ANNEAL_DEDUP_MACRO_OUTPUTS="0",
    )
    with ThreadPoolExecutor(len(TREES)) as pool:
        for case in ("race", "noop"):
            start = time.perf_counter()
            tasks = [
                pool.submit(measure, cli, tmp / name, env, "concurrent", case, False)
                for name in TREES
            ]
            rows = [task.result() for task in tasks]
            elapsed = round(time.perf_counter() - start, 4)
            for revision, row in enumerate(rows, 1):
                name = row["tree"]
                hashes, size = outputs(tmp / name, revision, env)
                if hashes != reference[name]:
                    raise RuntimeError(f"concurrent/{name}/{case} differs from cold")
                row.update(
                    machine_jobs=jobs,
                    batch_seconds=elapsed,
                    consumer_bytes=size,
                    report_sha256=hashes["report"],
                )
                print(json.dumps(row), flush=True)
            if case == "race" and sum(r["hits"] for r in rows) < 20 * (len(TREES) - 1):
                raise RuntimeError("insufficient compiler reuse across racing builds")


def benchmark(cli, tmp, env, args):
    worktrees(tmp, env)
    reference = {}
    modes = ("on", "off") if args.on_first else ("off", "on")
    for mode in ("reference", *modes):
        env.update(
            ANNEAL_STORE_DIR=str(tmp / mode),
            ANNEAL_RUSTC_CACHE="0" if mode == "reference" else "1",
            ANNEAL_DEDUP_MACRO_OUTPUTS="1" if mode == "on" else "0",
        )
        for revision, name in enumerate(TREES, 1):
            tree = tmp / name
            first = "seed" if revision == 1 else "warm"
            cases = ("cold",) if mode == "reference" else (first, "noop")
            for case in cases:
                row = measure(cli, tree, env, mode, case, args.require_sharing)
                hashes, size = outputs(tree, revision, env)
                if mode == "reference":
                    reference[name] = hashes
                elif hashes != reference[name]:
                    diff = {
                        k
                        for k in hashes.keys() | reference[name].keys()
                        if hashes.get(k) != reference[name].get(k)
                    }
                    raise RuntimeError(
                        f"{mode}/{name}/{case} differs from cold: {diff}"
                    )
                row.update(consumer_bytes=size, report_sha256=hashes["report"])
                print(json.dumps(row), flush=True)
        # Keep the paths fixed for debug info, but never carry targets between modes.
        for old in [*(tmp / name / ".anneal" for name in TREES), tmp / mode]:
            # Stored dependency templates are read-only.
            subprocess.run(["chmod", "-R", "u+rwX", str(old)], check=True)
            shutil.rmtree(old)
    if args.concurrent_jobs:
        concurrent_batch(cli, tmp, env, args.concurrent_jobs, reference)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target"))
    parser.add_argument("--anneal", type=Path, default=target / "debug/anneal")
    parser.add_argument(
        "--on-first",
        action="store_true",
        help="measure enabled sharing before disabled sharing",
    )
    parser.add_argument(
        "--require-sharing",
        action="store_true",
        help="require post-compile sharing even if no CoW clones are reported",
    )
    parser.add_argument(
        "--concurrent-jobs",
        type=int,
        metavar="N",
        help="also race all worktrees with a shared budget of N jobs",
    )
    args = parser.parse_args()
    if args.concurrent_jobs is not None and args.concurrent_jobs <= 0:
        parser.error("--concurrent-jobs must be positive")
    cli = args.anneal.resolve()
    wrapper = cli.with_name("anneal-rustc-wrapper")
    if not cli.is_file() or not wrapper.is_file():
        parser.error(f"build anneal and anneal-rustc-wrapper in {cli.parent}")
    if not os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST"):
        parser.error("run under nix develop with ANNEAL_TOOLCHAIN_MANIFEST")
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("GIT_", "CARGO_", "RUSTC_", "ANNEAL_"))
        and k != "RUSTFLAGS"
    }
    with tempfile.TemporaryDirectory(prefix="anneal-macros-") as directory:
        tmp = Path(directory).resolve()
        env.update(
            ANNEAL_TOOLCHAIN_MANIFEST=os.environ["ANNEAL_TOOLCHAIN_MANIFEST"],
            ANNEAL_RUSTC_WRAPPER=str(wrapper),
            ANNEAL_RUSTC_CACHE_DEBUG="1",
            ANNEAL_VERIFY_MACRO_INPUTS="0",
            CARGO_HOME=str(tmp / "cargo"),
            CARGO_INCREMENTAL="0",
            RUSTC_WRAPPER="",
            GIT_CONFIG_GLOBAL=os.devnull,
        )
        benchmark(cli, tmp, env, args)


if __name__ == "__main__":
    main()
