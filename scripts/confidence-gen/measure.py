#!/usr/bin/env python3
"""Measure `anneal gen` on examples/confidence-gen.

Copies the nested example into a scratch Git repository and records, for the
real Rust binary -> OpenAPI -> TypeScript client package -> frontend chain:

  cold        first `anneal gen` (builds the exporter, generator and copies)
  noop        repeated `anneal gen` (cache hits, no writes)
  cutoff      Rust implementation edit with byte-identical OpenAPI
  api         API field added: build leaves copies alone, gen rewrites one model
  watch       `anneal gen --watch`: edit-to-idle latency, self-trigger check

For every phase it records wall time, gen's per-file verbs and whether each
generated file kept its mtime. Run inside the development shell:

  nix develop "$PWD/target/virtualization/dev-profile" --command \\
    python3 scripts/confidence-gen/measure.py --anneal target/debug/anneal
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
EXAMPLE = ROOT / "examples" / "confidence-gen"
SKIP = {".anneal", "target", "node_modules", ".git", "generated", "dist"}
FILES = ["index.ts", "package.json", "models/NewOrder.ts", "models/Order.ts"]


def git(ws: Path, *args: str) -> None:
    env = dict(os.environ, GIT_AUTHOR_NAME="gen", GIT_AUTHOR_EMAIL="gen@anneal.invalid",
               GIT_COMMITTER_NAME="gen", GIT_COMMITTER_EMAIL="gen@anneal.invalid")
    subprocess.run(["git", *args], cwd=ws, env=env, check=True, capture_output=True)


def anneal_cmd(binary: Path, ws: Path, *args: str) -> list[str]:
    return [str(binary), "--workspace-root", str(ws), *args]


def env() -> dict[str, str]:
    e = dict(os.environ, ANNEAL_STORE_DIR="local")
    if "ANNEAL_TOOLCHAIN_MANIFEST" not in e:
        e["ANNEAL_HOST_TOOLCHAINS"] = "1"
    return e


def run(binary: Path, ws: Path, *args: str) -> dict:
    start = time.monotonic()
    proc = subprocess.run(anneal_cmd(binary, ws, *args), env=env(), capture_output=True, text=True)
    verbs: dict[str, list[str]] = {}
    for line in proc.stdout.splitlines():
        parts = line.split()
        if len(parts) == 2 and parts[0] in {"wrote", "unchanged", "pruned", "updated", "fresh", "STALE"}:
            verbs.setdefault(parts[0], []).append(parts[1])
    return {"args": list(args), "exit": proc.returncode, "seconds": round(time.monotonic() - start, 3),
            "verbs": verbs, "cached": [line.split("CACHED", 1)[1].strip() for line in proc.stdout.splitlines()
                                       if line.strip().startswith("CACHED")],
            "stderr_tail": proc.stderr.strip().splitlines()[-3:]}


def stamps(ws: Path) -> dict[str, int]:
    client = ws / "web" / "generated" / "client"
    return {f: (client / f).stat().st_mtime_ns for f in FILES if (client / f).exists()}


def replace(path: Path, old: str, new: str) -> None:
    text = path.read_text()
    if old not in text:
        raise SystemExit(f"{path} lacks {old!r}")
    path.write_text(text.replace(old, new, 1))


def watch(binary: Path, ws: Path) -> dict:
    proc = subprocess.Popen(
        anneal_cmd(binary, ws, "gen", "--watch", "--debounce-ms", "300", "--interval-ms", "100"),
        env=env(), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    idle: list[float] = []
    stdout: list[str] = []

    def read_err() -> None:
        for line in proc.stderr:
            if line.startswith("watching for source edits"):
                idle.append(time.monotonic())

    def read_out() -> None:
        stdout.extend(proc.stdout)

    threads = [threading.Thread(target=read_err, daemon=True), threading.Thread(target=read_out, daemon=True)]
    for t in threads:
        t.start()

    def wait_for(n: int, timeout: float) -> bool:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if len(idle) >= n:
                return True
            time.sleep(0.02)
        return False

    result: dict = {}
    try:
        if not wait_for(1, 300):
            return {"error": "first run did not finish"}
        contract = ws / "api" / "server" / "src" / "contract.rs"
        edited = time.monotonic()
        replace(contract, '"Orders API"', '"Orders API (watch)"')
        result["api_edit_to_idle_seconds"] = round(idle[1] - edited, 3) if wait_for(2, 300) else None
        time.sleep(3)
        result["self_triggered_runs"] = len(idle) - 2
        edited = time.monotonic()
        replace(ws / "api" / "server" / "src" / "lib.rs", "i64 = 2;", "i64 = 3;")
        result["impl_edit_to_idle_seconds"] = round(idle[2] - edited, 3) if wait_for(3, 300) else None
    finally:
        proc.terminate()
        proc.wait(timeout=30)
    result["runs"] = len(idle)
    result["wrote"] = sum(1 for line in stdout if line.split()[:1] == ["wrote"])
    result["updated"] = sum(1 for line in stdout if line.split()[:1] == ["updated"])
    return result


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--anneal", type=Path, default=ROOT / "target" / "debug" / "anneal")
    parser.add_argument("--scratch", type=Path, default=ROOT / "target" / "confidence" / "gen")
    parser.add_argument("--out", type=Path, help="write the JSON report here (default stdout)")
    parser.add_argument("--keep", action="store_true", help="keep the scratch workspace")
    args = parser.parse_args()
    binary = args.anneal.resolve()
    args.scratch.mkdir(parents=True, exist_ok=True)
    ws = Path(tempfile.mkdtemp(prefix="measure-", dir=args.scratch))
    try:
        shutil.copytree(EXAMPLE, ws, dirs_exist_ok=True, ignore=lambda _d, names: [n for n in names if n in SKIP])
        git(ws, "init", "-q")
        git(ws, "add", "-A")
        git(ws, "commit", "-q", "-m", "initial")
        report: dict = {"platform": sys.platform}
        report["check_before"] = run(binary, ws, "gen", "--check")
        report["cold"] = run(binary, ws, "gen")
        before = stamps(ws)
        report["noop"] = run(binary, ws, "gen")
        report["noop"]["mtimes_kept"] = stamps(ws) == before

        report["baseline_build"] = run(binary, ws, "build", "//web:web")
        replace(ws / "api" / "server" / "src" / "lib.rs", "i64 = 1;", "i64 = 2;")
        (ws / "api" / "server" / "src" / "bin" / "openapi.rs").write_text(
            "fn main() {\n    let doc = orders_server::openapi_json();\n"
            "    assert!(doc.ends_with('\\n'));\n    print!(\"{doc}\");\n}\n")
        report["cutoff_build"] = run(binary, ws, "build", "//web:web")
        cached = report["cutoff_build"]["cached"]
        report["cutoff_build"]["frontend_cached"] = (
            "npm_workspace build //codegen:client generate" in cached
            and "npm_workspace build //web:web build" in cached)
        report["cutoff"] = run(binary, ws, "gen")
        report["cutoff"]["mtimes_kept"] = stamps(ws) == before

        replace(ws / "api" / "server" / "src" / "contract.rs",
                'field("quantity", Type::Integer, true),\n',
                'field("quantity", Type::Integer, true),\n                    field("note", Type::String, false),\n')
        report["api_test"] = run(binary, ws, "test", "//web:web")
        report["api_test"]["mtimes_kept"] = stamps(ws) == before
        report["api_check"] = run(binary, ws, "gen", "--check")
        report["api"] = run(binary, ws, "gen")
        after = stamps(ws)
        report["api"]["rewritten"] = sorted(f for f in FILES if after.get(f) != before.get(f))
        git(ws, "add", "-A")
        git(ws, "commit", "-q", "-m", "api")
        report["watch"] = watch(binary, ws)
        text = json.dumps(report, indent=2) + "\n"
        if args.out:
            args.out.write_text(text)
        else:
            sys.stdout.write(text)
        ok = (report["cold"]["exit"] == 0 and report["cutoff_build"]["frontend_cached"] and report["noop"]["mtimes_kept"]
              and report["cutoff"]["mtimes_kept"] and report["api_test"]["mtimes_kept"]
              and report["api_check"]["exit"] == 1 and report["api"]["rewritten"] == ["models/Order.ts"]
              and report["watch"].get("self_triggered_runs") == 0)
        return 0 if ok else 1
    finally:
        if not args.keep:
            subprocess.run(["chmod", "-R", "u+w", str(ws)], check=False)
            shutil.rmtree(ws, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
