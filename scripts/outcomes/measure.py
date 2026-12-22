#!/usr/bin/env python3
"""Run a small, network-free developer workflow on every change.

The native oracle rebuilds the web client from current inputs independently.
This measures tool time for a scripted change. Human and agent editing time
belongs in a separate experiment. See docs/outcomes.md.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import resource
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[2]
FIXTURE = ROOT / "examples/api-client"
INPUTS = (
    "anneal.toml", ".gitignore", "api/BUILD.anneal", "api/schema.py", "api/pyproject.toml",
    "api/uv.lock", "codegen/BUILD.anneal", "codegen/package.json", "codegen/package-lock.json",
    "codegen/generate.mjs", "web/BUILD.anneal", "web/package.json", "web/package-lock.json",
    "web/item.test.mjs",
)
PHASES = ("cold", "warm", "internal", "breaking", "repair", "consumer", "final")
GENERATOR = "npm_workspace build //codegen:client generate"
TEST = "npm_workspace test //web:app test"
EXTRA_CHECK = """
test("the contract requires a boolean in_stock", () => {
  const item = {title: "Example", has_description: true}
  assert.throws(() => decode(item), /Invalid in_stock/)
  assert.throws(() => decode({...item, in_stock: 1}), /Invalid in_stock/)
})
"""


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def fixture_hash():
    return hashlib.sha256(json.dumps([(p, digest(FIXTURE / p)) for p in INPUTS]).encode()).hexdigest()


def environment(root):
    env = {k: os.environ[k] for k in ("PATH", "ANNEAL_TOOLCHAIN_MANIFEST", "LANG") if k in os.environ}
    env.update(HOME=str(root), TMPDIR=str(root), XDG_CACHE_HOME=str(root / "cache"),
               ANNEAL_STORE_DIR=str(root / "store"), GIT_CONFIG_GLOBAL=os.devnull,
               GIT_CONFIG_NOSYSTEM="1", GIT_CEILING_DIRECTORIES=str(root),
               GIT_TERMINAL_PROMPT="0", npm_config_offline="true", UV_OFFLINE="1")
    return env


def invoke(env, cwd, *args, allow_failure=False):
    proc = subprocess.run(args, cwd=cwd, env=env, capture_output=True, text=True, timeout=120)
    if proc.returncode and not allow_failure:
        raise ValueError(f"{args[0]} exited {proc.returncode}: {(proc.stderr or proc.stdout)[-500:]}")
    return proc


def native(env, source, dest):
    dest.mkdir()
    for name in ("api/schema.py", "codegen/generate.mjs", "web/item.test.mjs"):
        shutil.copyfile(source / name, dest / Path(name).name)
    invoke(env, dest, sys.executable, "-I", "schema.py")
    invoke(env, dest, "node", "generate.mjs")
    run = invoke(env, dest, "node", "--test", "--test-reporter=tap", "item.test.mjs", allow_failure=True)
    require(run.returncode in (0, 1) and "# tests " in run.stdout, "native suite did not run")
    if run.returncode:
        require("Invalid in_stock" in run.stdout, "unrelated native failure")
    return run.returncode


def adoption(binary, env, workspace, generated):
    # Feed the native-generated decoder to a fresh standalone npm project.
    workspace.mkdir()
    for name in ("package.json", "package-lock.json", "item.test.mjs"):
        shutil.copyfile(FIXTURE / "web" / name, workspace / name)
    shutil.copytree(generated / "client", workspace / "client")
    start = time.monotonic()
    invoke(env, workspace, binary, "init")
    doctor = json.loads(invoke(env, workspace, binary, "doctor", "--json").stdout)
    report = json.loads(invoke(env, workspace, binary, "verify", "--full", "--json").stdout)
    return {"ready": doctor["verify_ready"], "ok": report["ok"], "complete": report["complete"],
            "non_skipped": sum(t["non_skipped_cases"] for t in report["test_suites"].values()),
            "wall_ms": round(1000 * (time.monotonic() - start))}


def measure(binary, env, repo, phase, expected):
    args = ["verify", "--json"]
    if phase in ("cold", "warm", "final"):
        args.append("--full")
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    start = time.monotonic()
    cmd = invoke(env, repo, binary, *args, allow_failure=True)
    wall = time.monotonic() - start
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    cpu = (after.ru_utime - before.ru_utime) + (after.ru_stime - before.ru_stime)
    doc = json.loads(cmd.stdout)
    require("actions" in doc, f"{phase}: verify failed before execution, exit {cmd.returncode}")
    actions = doc["actions"]
    return {
        "phase": phase, "native_exit": expected, "exit": cmd.returncode, "mode": doc["mode"],
        "ok": doc["ok"], "complete": doc["complete"], "wall_ms": round(wall*1000),
        "cpu_ms": round(cpu*1000), "executed": doc["summary"]["executed"],
        "generator": next((a["cache"] for a in actions if a["action"] == GENERATOR), None),
        "failures": {a["action"]: a["code"] for a in actions if a["code"] != "ok"},
        "web": next((a["cases"] for a in actions if a["action"] == TEST), None),
    }


def run_once(binary, root):
    env = environment(root)
    repo = root / "app"
    for name in INPUTS:
        (repo / name).parent.mkdir(exist_ok=True, parents=True)
        shutil.copyfile(FIXTURE / name, repo / name)
    for cmd in [("init", "-q"), ("add", "."), ("commit", "-qm", "baseline")]:
        invoke(env, repo, "git", "-c", "core.hooksPath=/dev/null", "-c", "user.name=fixture",
               "-c", "user.email=fixture@example.invalid", *cmd)
    schema, suite = repo / "api/schema.py", repo / "web/item.test.mjs"
    rows = []
    for phase in PHASES:
        if phase == "internal":
            schema.write_text(schema.read_text() + "\n# Internal change with identical schema bytes.\n")
        elif phase == "breaking":
            schema.write_text(schema.read_text().replace("has_description: bool",
                                                         "has_description: bool\n    in_stock: bool"))
        elif phase == "repair":
            suite.write_text(suite.read_text().replace("has_description: false",
                                                       "has_description: false, in_stock: true"))
        elif phase == "consumer":
            suite.write_text(suite.read_text() + EXTRA_CHECK)
        dest = root / ("native-" + phase)
        expected = native(env, repo, dest)
        row = measure(binary, env, repo, phase, expected)
        rows.append(row)
        require(row["exit"] == expected,
                f"{phase}: native exit {expected}, Anneal exit {row['exit']}, failures {row['failures']}")
        if phase in ("cold", "final"):
            invoke(env, repo, binary, "setup")
            row["client_matches"] = digest(repo / "web/client/item.mjs") == digest(dest / "client/item.mjs")
    # Do not let the already-configured project's install/test results make
    # first adoption look faster than it is.
    fresh = root / "onboarding"
    fresh.mkdir()
    setup = adoption(binary, environment(fresh), fresh / "new", root / "native-cold")
    return {"adoption": setup, "rows": rows,
            "store_bytes": sum(p.stat().st_size for p in (root / "store").rglob("*")
                               if not p.is_symlink() and p.is_file())}


def summarize(runs):
    require(runs, "empty sample")
    for run in runs:
        first = run["adoption"]
        require(first["ok"] and first["complete"] and first["ready"] and first["non_skipped"] > 0,
                "init did not lead to a verified suite")
        require([r["phase"] for r in run["rows"]] == list(PHASES), "missing or reordered phases")
        for row in run["rows"]:
            phase = row["phase"]
            broken = phase == "breaking"
            expected_mode = "full" if phase in ("cold", "warm", "final") else "affected"
            require(row["mode"] == expected_mode, f"{phase}: incorrect selection")
            require(row["wall_ms"] >= 0 and row["cpu_ms"] >= 0, f"{phase}: invalid measurement")
            require(row["native_exit"] == row["exit"] == int(broken) and row["ok"] is (not broken),
                    f"{phase}: unexpected verdict")
            require(row["failures"] == ({TEST: "test_failed"} if broken else {}),
                    f"{phase}: unexpected failure location")
            require(broken or row["complete"], f"{phase}: incomplete")
            cases = row["web"]
            require(cases and cases["failed"] == int(broken) and
                    cases["total"] - cases["skipped"] >= (2 if phase in ("consumer", "final") else 1),
                    f"{phase}: missing web coverage")
            require(row["generator"] == ("none" if phase in ("cold", "breaking") else "local"),
                    f"{phase}: wrong codegen reuse")
            if phase in ("cold", "final"):
                require(row["client_matches"], f"{phase}: client bytes diverged from native")
    def median(fn):
        return statistics.median(fn(run) for run in runs)
    return {
        "samples": len(runs),
        "native_agreements": len(PHASES)*len(runs),
        "caught_regressions": len(runs),
        "first_suite_ms": median(lambda r: r["adoption"]["wall_ms"]),
        "phase_ms": {p: median(lambda r: r["rows"][i]["wall_ms"]) for i, p in enumerate(PHASES)},
        "verify_cpu_ms": median(lambda r: sum(a["cpu_ms"] for a in r["rows"])),
        "store_bytes": median(lambda r: r["store_bytes"]),
        "change_verify_ms": median(lambda r: sum(a["wall_ms"] for a in r["rows"]
                                                if a["phase"] in ("breaking", "repair", "consumer", "final"))),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--anneal", type=Path, default=ROOT / "target/debug/anneal")
    parser.add_argument("--rounds", type=int, default=1)
    parser.add_argument("--out", type=Path)
    parser.add_argument("--replay", type=Path)
    args = parser.parse_args()
    if args.replay:
        doc = json.loads(args.replay.read_text())
        require(doc["version"] == 1, "unsupported report version")
        require(doc["fixture_sha256"] == fixture_hash(), "fixture changed")
        require(doc["summary"] == summarize(doc["runs"]), "summary mismatch")
    else:
        require(args.rounds > 0, "rounds must be positive")
        binary = args.anneal.resolve(strict=True)
        doc = {"version": 1, "fixture_sha256": fixture_hash(), "cli_sha256": digest(binary),
               "os": sys.platform, "machine": platform.machine(), "runs": []}
        for _ in range(args.rounds):
            with tempfile.TemporaryDirectory(prefix="anneal-outcomes-") as scratch:
                doc["runs"].append(run_once(binary, Path(scratch).resolve()))
        # Largest child over this process's lifetime, including native tools.
        scale = 1 if sys.platform == "darwin" else 1024
        doc["max_child_rss_bytes"] = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss * scale
        try:
            doc["summary"] = summarize(doc["runs"])
        finally:
            if args.out:
                args.out.parent.mkdir(parents=True, exist_ok=True)
                args.out.write_text(json.dumps(doc, indent=2) + "\n")
    print(json.dumps(doc["summary"], indent=2))


if __name__ == "__main__":
    main()
