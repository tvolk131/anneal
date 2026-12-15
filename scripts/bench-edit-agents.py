"""Synchronized multi-worktree incremental Rust test edit benchmark (macOS/Linux)."""

import argparse
import json
import os
import resource
import runpy
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

BENCH = runpy.run_path(str(Path(__file__).with_name("bench-agents.py")))
VALID_TOOLS = ("cargo", "anneal")
IO_LIMITATIONS = (
    "RUSAGE_CHILDREN ru_inblock/ru_oublock on Linux count 512B backing-store block ops "
    "for waited descendants. Page-cache hits, tmpfs and delayed writeback may be omitted."
    if sys.platform.startswith("linux")
    else "RUSAGE_CHILDREN ru_inblock/ru_oublock on macOS count filesystem block ops "
    "(not byte totals) for waited descendants; unified buffer cache hits, APFS clones, "
    "and async writeback often report 0; unprivileged stdlib cannot sum descendant disk bytes."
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
    env.update(
        GIT_CONFIG_GLOBAL=os.devnull,
        GIT_CONFIG_NOSYSTEM="1",
        RUSTC_WRAPPER="",
        RUSTC_WORKSPACE_WRAPPER="",
    )
    if manifest:
        env["ANNEAL_TOOLCHAIN_MANIFEST"] = manifest
    return env


def run_cmd(cwd: Path, args: list[str], env: dict[str, str]) -> tuple[str, str]:
    res = subprocess.run(
        args, cwd=cwd, env=env, text=True, capture_output=True, check=False, timeout=600
    )
    if res.returncode:
        raise RuntimeError(
            f"{args} in {cwd} failed ({res.returncode}):\n"
            f"{res.stdout[-2500:]}\n{res.stderr[-2500:]}"
        )
    return res.stdout, res.stderr


def apply_edit(tree: Path, base: str, tag: str) -> None:
    src = tree / "src/lib.rs"
    prev_mtime = src.stat().st_mtime_ns
    src.write_text(
        f"{base}\n"
        f'fn edited() -> &\'static str {{ "{tag}" }}\n'
        f'#[test] fn changed() {{ assert_eq!(edited(), "{tag}"); current(); }}\n'
    )
    if src.stat().st_mtime_ns <= prev_mtime:
        bump = prev_mtime + 1_000_000
        os.utime(src, ns=(bump, bump))


def verify_and_parse(tool: str, tree: Path, stdout: str, stderr: str) -> dict:
    if tool == "cargo":
        if (
            "Compiling report " not in stderr
            or "running 1 test" not in stdout
            or "test changed ... ok" not in stdout
            or "test result: ok. 1 passed; 0 failed;" not in stdout
        ):
            raise RuntimeError(
                f"cargo did not compile and pass `changed` in {tree}:\n"
                f"{stdout[-2000:]}\n{stderr[-2000:]}"
            )
        return {}
    report = json.loads(stdout)
    actions = report.get("actions") or []
    tests = [a for a in actions if a.get("test_exit") is not None]
    if (
        not report.get("ok")
        or len(tests) != 1
        or tests[0].get("test_exit") != 0
        or tests[0].get("cache") != "none"
    ):
        raise RuntimeError(f"anneal did not execute and pass `changed` in {tree}: {report}")
    row = dict(report.get("rustc") or {})
    if not row or row.get("hits") is None:
        raise RuntimeError(f"missing compiler telemetry in {tree}")
    row["executed"] = sum(a.get("cache") == "none" for a in actions)
    return row


def io_metrics(inblock: int, oublock: int) -> dict:
    io = {"inblock": inblock, "oublock": oublock, "limitations": IO_LIMITATIONS}
    if sys.platform.startswith("linux"):
        io["read_mib_512b"] = round(inblock / 2048, 4)
        io["write_mib_512b"] = round(oublock / 2048, 4)
    return io


def process_rows():
    """PID, parent PID and RSS in KiB, including in minimal Linux containers."""
    if sys.platform.startswith("linux"):
        for stat in Path("/proc").glob("[0-9]*/status"):
            try:
                info = dict(line.split(":", 1) for line in stat.read_text().splitlines())
                yield int(info["Pid"]), int(info["PPid"]), int(info.get("VmRSS", "0").split()[0])
            except (OSError, KeyError, ValueError):
                continue
    else:
        rows = subprocess.check_output(["ps", "-axo", "pid=,ppid=,rss="], text=True)
        for row in rows.splitlines():
            yield tuple(map(int, row.split()))


def run_batch(
    tool: str,
    trees: list[Path],
    cmd: list[str],
    env_for_tree,
    sample=False,
) -> dict:
    started_at = [0.0]

    def on_release() -> None:
        started_at[0] = time.monotonic()

    barrier = threading.Barrier(len(trees), action=on_release)

    def worker(tree: Path) -> dict:
        barrier.wait(timeout=60)
        t0 = time.monotonic()
        stdout, stderr = run_cmd(tree, cmd, env_for_tree(tree))
        elapsed = time.monotonic() - t0
        row = {"end": t0 + elapsed, "agent": tree.name, "seconds": round(elapsed, 3)}
        row.update(verify_and_parse(tool, tree, stdout, stderr))
        return row

    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    with ThreadPoolExecutor(max_workers=len(trees)) as pool:
        pending = [pool.submit(worker, tree) for tree in trees]
        peak = 0
        while sample and not all(f.done() for f in pending):
            # Only aggregate descendants of this harness. Sum RSS double
            # counts shared pages and the sample can miss short-lived peaks.
            children = {}
            for pid, parent, rss in process_rows():
                children.setdefault(parent, []).append((pid, rss))
            stack = [os.getpid()]
            total = 0
            while stack:
                for pid, rss in children.get(stack.pop(), []):
                    total += rss
                    stack.append(pid)
            peak = max(peak, total)
            time.sleep(0.1)
        jobs = [f.result() for f in pending]
    wall_s = max(job.pop("end") for job in jobs) - started_at[0]
    after = resource.getrusage(resource.RUSAGE_CHILDREN)

    times = [j["seconds"] for j in jobs]
    cpu_user = after.ru_utime - before.ru_utime
    cpu_sys = after.ru_stime - before.ru_stime
    return {
        "sampled_peak_rss_mib": round(peak / 1024, 1) if sample else None,
        "wall_s": round(wall_s, 3),
        "first_s": round(min(times), 3),
        "median_s": round(statistics.median(times), 3),
        "last_s": round(max(times), 3),
        "cpu_children_user_s": round(cpu_user, 4),
        "cpu_children_sys_s": round(cpu_sys, 4),
        "cpu_children_s": round(cpu_user + cpu_sys, 4),
        "io": io_metrics(
            after.ru_inblock - before.ru_inblock, after.ru_oublock - before.ru_oublock
        ),
        "rustc_hits": sum(j.get("hits", 0) for j in jobs) if tool == "anneal" else None,
        "rustc_misses": sum(j.get("misses", 0) for j in jobs) if tool == "anneal" else None,
        "copied_bytes": sum(j.get("copied_bytes", 0) for j in jobs) if tool == "anneal" else None,
        "shared_bytes": sum(j.get("shared_bytes", 0) for j in jobs) if tool == "anneal" else None,
        "reused_bytes": sum(j.get("reused_bytes", 0) for j in jobs) if tool == "anneal" else None,
        "jobs": jobs,
    }


def main() -> None:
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
        "--declared", action="store_true", help="Declare the fixture's empty vendor macro input list"
    )
    parser.add_argument(
        "--require-vendor-hits", action="store_true",
        help="Fail if any timed Anneal edit misses all vendor macro consumer libraries",
    )
    parser.add_argument(
        "--require-private-reuse", action="store_true",
        help="Require more compiler bytes moved than copied per edit (Linux without CoW)",
    )
    parser.add_argument(
        "--require-shared-artifacts", action="store_true",
        help="Enable Linux sharing and require more shared bytes than private copies and moves",
    )
    parser.add_argument("--sample-rss", action="store_true", help="Sample summed process RSS")
    args = parser.parse_args()
    if args.rounds < 1:
        parser.error("--rounds must be >= 1")
    if args.machine_jobs and min(args.machine_jobs) < 1:
        parser.error("--machine-jobs must be >= 1")

    if args.require_vendor_hits and (not args.declared or "anneal" not in args.tools):
        parser.error("--require-vendor-hits requires --declared and the anneal tool")

    if args.require_private_reuse and "anneal" not in args.tools:
        parser.error("--require-private-reuse requires the anneal tool")

    if args.require_shared_artifacts and ("anneal" not in args.tools or args.require_private_reuse):
        parser.error("--require-shared-artifacts needs anneal without --require-private-reuse")

    binary = args.binary.resolve()
    if "anneal" in args.tools:
        if not binary.is_file():
            parser.error(f"anneal binary not found: {binary}")
        if not binary.with_name("anneal-rustc-wrapper").is_file():
            parser.error("anneal requires a matching sibling anneal-rustc-wrapper")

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

    def limit_args(n):
        return ["--machine-jobs", str(n)] if n else []

    if not base_env.get("ANNEAL_TOOLCHAIN_MANIFEST"):
        anneal_cmd.append("--host-toolchains")

    with tempfile.TemporaryDirectory(prefix="anneal-edit-agents-") as scratch:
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

        for tool in args.tools:
            root = tmp / tool
            root.mkdir()
            BENCH["prepare"](root, names, args.declared)
            trees = [root / name for name in names]
            trees_by_tool[tool] = trees
            base_lib[tool] = (trees[0] / "src/lib.rs").read_text()
            for tree in trees:
                apply_edit(tree, base_lib[tool], f"prime-{tree.name}")

        # Prime isolated caches, vendor trees, and per-tree private targets.
        for tool in args.tools:
            trees = trees_by_tool[tool]
            if tool == "cargo":
                run_cmd(trees[0], ["cargo", "fetch", "--locked"], envs[tool](trees[0]))
                run_batch(tool, trees, cmds[tool], envs[tool])
            else:
                # Populate crate downloads once before warming remaining trees concurrently.
                prime = cmds[tool] + limit_args(max(args.machine_jobs or [0]))
                run_batch(tool, [trees[0]], prime, envs[tool])
                if len(trees) > 1:
                    run_batch(tool, trees[1:], prime, envs[tool])

        for round_idx in range(args.rounds):
            order = [(t, n) for t in args.tools for n in (limits if t == "anneal" else [None])]
            if round_idx % 2:
                order.reverse()
            for order_idx, (tool, limit) in enumerate(order):
                trees = trees_by_tool[tool]
                for tree in trees:
                    # Cargo uses the first limit's edit. Extra limits need
                    # distinct edits to avoid reusing an earlier test verdict.
                    revision = f"r{round_idx}-{(limit or limits[0] or 0):02}-{tree.name}"
                    apply_edit(tree, base_lib[tool], revision)
                metrics = run_batch(
                    tool, trees, cmds[tool] + limit_args(limit), envs[tool], args.sample_rss
                )
                if tool == "anneal":
                    metrics["checkpoint_artifact_bytes"] = sum(
                        f.stat().st_size
                        for tree in trees
                        for f in (tree / ".anneal/local/warm").glob("*/artifacts/*")
                    )
                    if args.require_shared_artifacts:
                        for job in metrics["jobs"]:
                            private = job.get("copied_bytes", 0) + job.get("reused_bytes", 0)
                            if job.get("shared_bytes", 0) <= private:
                                raise RuntimeError(f"expected shared bytes to exceed private in {job}")
                if tool == "anneal" and args.require_private_reuse:
                    for job in metrics["jobs"]:
                        if job.get("reused_bytes", 0) <= job.get("copied_bytes", 0):
                            raise RuntimeError(f"expected private reuse to exceed copies in {job}")
                if tool == "anneal" and args.require_vendor_hits:
                    for job in metrics["jobs"]:
                        if not job.get("vendor_test_hits"):
                            raise RuntimeError(f"no vendor library reuse in {job}")
                print(
                    json.dumps(
                        {
                            "round": round_idx,
                            "order": order_idx,
                            "tool": tool,
                            "agents": args.agents,
                            "machine_jobs": limit,
                            "declared": args.declared,
                            "platform": sys.platform,
                            **metrics,
                        }
                    ),
                    flush=True,
                )


if __name__ == "__main__":
    main()
