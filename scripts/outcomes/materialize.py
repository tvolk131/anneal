#!/usr/bin/env python3
"""Exercise a large generated tree, counting Git processes with Git's Trace2."""

import argparse
import json
from pathlib import Path
import platform
import tempfile
import time

from measure import ROOT, environment, invoke, digest, require

BUILD = """
genrule(
    name = "generate",
    out_dirs = ["dist"],
    cmd = "mkdir -p dist && i=0; while [ $i -lt COUNT ]; do echo $i > dist/item-$i; i=$((i+1)); done",
    deterministic = True,
)
command_test(name = "consumer", deps = ["//:generate"], cmd = "exit 1")
"""


def run(binary, count, baseline=False):
    with tempfile.TemporaryDirectory(prefix="anneal-tree-") as scratch:
        root = Path(scratch).resolve()
        repo = root / "project"
        repo.mkdir()
        env = environment(root)
        (repo / "anneal.toml").write_text('[[materialize]]\ntarget = "//:consumer"\n')
        (repo / "BUILD.anneal").write_text(BUILD.replace("COUNT", str(count)))
        ignore = repo / ".gitignore"
        ignore.write_text(".anneal/\n/dist/*\n")
        invoke(env, repo, "git", "init", "-q")
        trace = root / "trace"
        env["GIT_TRACE2_EVENT"] = str(trace)
        record = {}
        for phase, args in (("setup", []), ("check", ["--check"]), ("unignored", [])):
            if phase == "unignored":
                ignore.write_text(f".anneal/\n/dist/*\n!/dist/item-{count-1}\n")
            trace.write_text("")
            start = time.monotonic()
            cmd = invoke(env, repo, binary, "setup", *args, allow_failure=True)
            elapsed = round(1000 * (time.monotonic() - start))
            events = [json.loads(line) for line in trace.read_text().splitlines()]
            calls = sum(e["event"] == "cmd_name" and e.get("name") == "check-ignore" for e in events)
            require(calls > 0, "missing Git trace")
            if not baseline:
                require(calls <= 2, f"{phase}: expected batched Git checks, saw {calls}")
            if phase == "unignored":
                require(cmd.returncode != 0 and f"dist/item-{count-1}" in cmd.stderr,
                        "last unignored destination was not rejected")
            else:
                require(cmd.returncode == 0, f"{phase} failed: {cmd.stderr[:400]}")
                for i in range(count):
                    require((repo / f"dist/item-{i}").read_text() == f"{i}\n", f"incorrect item-{i}")
            record[phase] = {"check_ignore_processes": calls, "wall_ms": elapsed, "exit": cmd.returncode}
        return {"cli_sha256": digest(binary), "phases": record}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", type=Path)
    parser.add_argument("--anneal", type=Path, default=ROOT / "target/debug/anneal")
    parser.add_argument("--files", type=int, default=256)
    parser.add_argument("--out", type=Path)
    args = parser.parse_args()
    require(args.files > 0, "provide at least one destination")
    result = {"version": 1, "platform": platform.system(), "machine": platform.machine(), "files": args.files}
    if args.before:
        result["before"] = run(args.before.resolve(), args.files, baseline=True)
    result["candidate"] = run(args.anneal.resolve(), args.files)
    print(json.dumps(result, indent=2))
    if args.out:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(json.dumps(result, indent=2) + "\n")
