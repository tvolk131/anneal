"""Trace every rustc-cache RPC of `anneal test` across worktrees.

See docs/benchmarks/virtualization-compiler.md. Run inside the project Nix shell:

    python3 -B scripts/virtualization-compiler/trace.py --anneal BIN \
        --scratch target/virtualization/compiler --output OUT.jsonl

Uses the `cargo-external` fixture and oracle from
scripts/architecture-compiler/compare.py. Each step records, per compiled
unit, whether its lookups hit, missed or stored, so stores that can never be
read again show up as `store` rows whose K1 never recurs.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import resource
import runpy
import shutil
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
CMP = runpy.run_path(str(ROOT / "scripts/architecture-compiler/compare.py"))
EDITS = CMP["EDITS"]
FIXTURE = CMP["FIXTURE"]
DEBUG = re.compile(r"^\[rustc-cache\] op=(\w+) req=(\{.*\}) resp=(\{.*\})$")

# (step, worktree, revision, name override). `clone` repeats `peer` bytes at a new path;
# `edit` then changes one workspace file in that same worktree.
STEPS = (
    ("cold", "alpha", 1, None),
    ("peer", "bravo", 2, None),
    ("clone", "charlie", 2, "bravo"),
    ("edit", "charlie", 3, "bravo"),
)


def remove(path: Path) -> None:
    """Delete a run directory, including read-only store templates."""
    def retry(func, name, _exc):
        os.chmod(os.path.dirname(name), 0o755)
        if os.path.isdir(name) and not os.path.islink(name):
            os.chmod(name, 0o755)
        func(name)
    if path.exists():
        shutil.rmtree(path, onexc=retry)


def unit(req: dict) -> str:
    files = req.get("files") or []
    out = req.get("out_dir", "")
    return ",".join(files) or out


def trace(args, base_env, scratch, cargo_home, emit, trial):
    home = scratch / f"t{trial}"
    repo = home / "repo.git"
    home.mkdir()
    CMP["run"](["git", "init", "--bare", "--quiet", str(repo)], home, base_env)
    env, cmd, build, cache, _ = CMP["arm_setup"](args.arm, args, base_env, home, cargo_home)
    env["ANNEAL_RUSTC_CACHE_DEBUG"] = "1"
    seen_k1: dict[str, str] = {}
    try:
        for step, tree_name, revision, name in STEPS:
            tree = home / tree_name
            token = f"tok{revision}t{trial}"
            CMP["write_tree"](repo, tree, base_env, name=name or tree_name, revision=revision, token=token,
                              no_assert=False, precise=False, build=build)
            before = resource.getrusage(resource.RUSAGE_CHILDREN)
            started = time.monotonic()
            res = CMP["run"](cmd, tree, env, check=False)
            wall = time.monotonic() - started
            after = resource.getrusage(resource.RUSAGE_CHILDREN)
            row = {"kind": "trace", "label": args.label, "arm": args.arm, "trial": trial, "step": step, "worktree": tree_name,
                   "wall_s": round(wall, 3),
                   "cpu_s": round(after.ru_utime - before.ru_utime + after.ru_stime - before.ru_stime, 3)}
            row.update(CMP["verify"](args.arm, res, fail=False, token=token))
            units = []
            for line in res.stderr.splitlines():
                m = DEBUG.match(line.strip())
                if not m:
                    continue
                op, req, resp = m.group(1), json.loads(m.group(2)), json.loads(m.group(3))
                if op == "store":
                    k1 = req["k1"]
                    units.append({"op": "store", "unit": unit(req), "k1": k1[:16], "bound": bool(req.get("bound")),
                                  "k1_seen_before": k1 in seen_k1, "out_dir": req.get("out_dir"),
                                  "dep_paths": len(req.get("dep_paths") or []),
                                  "env_deps": [d for d in req.get("dep_paths") or [] if d.startswith("env:")]})
                    seen_k1.setdefault(k1, step)
                elif op == "manifest":
                    units.append({"op": "manifest", "k1": req["k1"][:16], "ok": resp.get("ok"),
                                  "bound": bool(req.get("bound")), "bypass": bool(resp.get("bypass"))})
                elif op == "fetch":
                    units.append({"op": "fetch", "k2": req["k2"][:16], "ok": resp.get("ok"),
                                  "bound": bool(req.get("bound")), "bypass": bool(resp.get("bypass")),
                                  "out_dir": req.get("out_dir")})
            stores = [u for u in units if u["op"] == "store"]
            # A store RPC from an older wrapper carries no `bound` flag; one whose K1 recurs
            # while its K2 entry is never fetched again is still dead.
            row["store_rpcs"] = len(stores)
            row["bound_store_rpcs"] = sum(u["bound"] for u in stores)
            row["repeat_k1_store_rpcs"] = sum(u["k1_seen_before"] for u in stores)
            row["bypassed_lookups"] = sum(u.get("bypass", False) for u in units)
            row["stored_units"] = sorted(u["unit"].split(",")[0] for u in stores if u["k1_seen_before"] or u["bound"])
            row["ops"] = units if args.verbose else None
            row["cache_kib"] = CMP["du_kib"](cache)
            if args.raw:
                args.raw.mkdir(parents=True, exist_ok=True)
                (args.raw / f"t{trial}-{step}.stderr").write_text(res.stderr)
            emit(row)
    finally:
        remove(home)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--anneal", type=Path, required=True)
    parser.add_argument("--scratch", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--label", default="", help="build label copied into every row")
    parser.add_argument("--arm", default="anneal", choices=("anneal", "anneal-reuse"))
    parser.add_argument("--trials", type=int, default=1)
    parser.add_argument("--jobs", type=int, default=2)
    parser.add_argument("--verbose", action="store_true")
    parser.add_argument("--raw", type=Path, help="directory for each step's raw stderr")
    parser.add_argument("--cargo-cache", type=Path, default=Path.home() / ".cargo")
    args = parser.parse_args(argv)
    args.anneal = args.anneal.resolve()
    scratch = args.scratch.resolve() / "trace"
    remove(scratch)
    scratch.mkdir(parents=True)
    base_env = EDITS["clean_env"]()
    cargo_home = scratch / "cargo-home"
    seed = EDITS["seed_cargo_home"](FIXTURE / "Cargo.lock", args.cargo_cache.resolve(), cargo_home)
    if not seed["cargo_offline_ready"]:
        raise SystemExit(f"cannot seed an offline Cargo home: {seed}")
    meta = {"kind": "meta", "probe": "trace", "label": args.label, "anneal_sha256": hashlib.sha256(args.anneal.read_bytes()).hexdigest(),
            "wrapper_sha256": hashlib.sha256(args.anneal.with_name("anneal-rustc-wrapper").read_bytes()).hexdigest(),
            "platform": sys.platform, "jobs": args.jobs,
            "loadavg_1m": round(os.getloadavg()[0], 1)}
    args.output.parent.mkdir(parents=True, exist_ok=True)
    with args.output.open("a") as out:
        def emit(row):
            out.write(json.dumps(row) + "\n")
            out.flush()
            print(json.dumps({k: v for k, v in row.items() if k != "ops"}), flush=True)
        emit(meta)
        try:
            for trial in range(1, args.trials + 1):
                trace(args, base_env, scratch, cargo_home, emit, trial)
        finally:
            remove(scratch)


if __name__ == "__main__":
    main()
