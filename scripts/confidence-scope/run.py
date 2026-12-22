"""Measure the opt-in verification scope audit and assert verdicts on an edit sequence."""

import argparse
import hashlib
import json
import os
import resource
from pathlib import Path
import subprocess
import tempfile
import time


def git(root, *args):
    subprocess.run(
        ["git", "-c", "commit.gpgsign=false", "-c", "user.name=Fixture",
         "-c", "user.email=fixture@example.invalid", *args],
        cwd=root, check=True,
    )


def scenario(root, cli, arm, size, trial):
    git(root, "init", "-q")
    (root / ".gitignore").write_text(".anneal/\n")
    for i in range(size):
        pkg = root / f"p{i}"
        pkg.mkdir()
        (pkg / "flag").write_text("yes")
        (pkg / "BUILD").write_text(
            'command_test(name="ok",srcs=["flag"],cmd="test -s flag",deterministic=True)\n'
        )
    git(root, "add", ".")
    git(root, "commit", "-qm", "known good")
    env = dict(os.environ, ANNEAL_STORE_DIR="local", XDG_CONFIG_HOME=str(root / ".anneal/config"))
    for key in ("ANNEAL_REMOTE_CACHE", "ANNEAL_MACHINE_JOBS"):
        env.pop(key, None)
    binary = hashlib.sha256(cli.read_bytes()).hexdigest()[:16]

    def measure(name, *args, expected=0, targets=None):
        before = resource.getrusage(resource.RUSAGE_CHILDREN)
        start = time.monotonic()
        proc = subprocess.run([cli, "--jobs", "2", *args, "--json"], cwd=root,
                              capture_output=True, env=env, text=True, timeout=300)
        elapsed = round(1000 * (time.monotonic() - start), 2)
        after = resource.getrusage(resource.RUSAGE_CHILDREN)
        cpu = (after.ru_utime - before.ru_utime) + (after.ru_stime - before.ru_stime)
        if proc.returncode != expected:
            raise RuntimeError(f"{name}: exit {proc.returncode} {proc.stderr[-500:]} {proc.stdout[:500]}")
        report = json.loads(proc.stdout)
        scope = report.get("scope", report)
        selected = scope.get("targets", [])
        if targets is not None and len(selected) != targets:
            raise RuntimeError(f"{name}: expected {targets} targets, got {selected}")
        return dict(arm=arm, sha=binary, trial=trial, size=size, step=name, targets=len(selected),
                    ms=elapsed, cpu_ms=round(1000 * cpu, 2), load=round(os.getloadavg()[0], 1), exit=proc.returncode,
                    reason=scope.get("audit", {}).get("reason"))

    yield measure("baseline", "baseline", "create", targets=size)
    yield measure("clean", "verify", targets=0)
    (root / "p0/flag").write_text("ok")
    yield measure("plan", "plan", targets=1)
    yield measure("edit", "verify", targets=1)
    variants = ["scoped", "full"]
    if arm == "candidate":
        variants.append("audit")
    for mode in variants[trial % len(variants):] + variants[:trial % len(variants)]:
        args = {"scoped": [], "full": ["--full"], "audit": ["--audit-scope"]}[mode]
        yield measure(mode, "verify", *args, targets=size if mode == "full" else 1)
    if arm == "candidate":
        # Isolate the one failing change outside the worktree diff.
        (root / "p0/flag").write_text("yes")
        (root / "p1/flag").write_text("")
        git(root, "commit", "-qam", "bad edit")
        result = measure("committed failure", "verify", "--audit-scope", targets=size, expected=1)
        if "changed outside selection (//p1:ok)" not in (result["reason"] or ""):
            raise RuntimeError(result)
        yield result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for arm in ("baseline", "candidate"):
        parser.add_argument("--" + arm, type=Path, required=True)
    parser.add_argument("--size", type=int, default=64)
    parser.add_argument("--trials", type=int, default=3)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    if args.size < 2 or args.trials < 1:
        parser.error("need at least two packages and one trial")
    with args.out.open("w") as out:
        for trial in range(args.trials):
            arms = ["baseline", "candidate"]
            for arm in (arms if trial % 2 == 0 else reversed(arms)):
                with tempfile.TemporaryDirectory(prefix="anneal-scope-") as root:
                    for record in scenario(Path(root), getattr(args, arm).resolve(), arm, args.size, trial):
                        print(json.dumps(record, sort_keys=True), file=out, flush=True)


if __name__ == "__main__":
    main()
