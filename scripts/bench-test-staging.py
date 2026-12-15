#!/usr/bin/env python3
"""Time a selected test across small edits in a large, dependency-free source tree."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time


def prepare(root, files):
    root.mkdir()
    (root / "anneal.toml").touch()
    (root / "BUILD").write_text('cargo_workspace(name="ws", incremental_tests=True)\n')
    (root / "Cargo.toml").write_text(
        '[workspace]\n[package]\nname="app"\nversion="0.1.0"\nedition="2021"\n'
    )
    (root / "Cargo.lock").write_text('version = 4\n[[package]]\nname="app"\nversion="0.1.0"\n')
    for i in range(files):
        path = root / f"src/group{i // 50:03}/item{i}.rs"
        path.parent.mkdir(exist_ok=True, parents=True)
        path.write_text(f"pub const N:usize={i};")


def millis(output, phase):
    match = re.search(rf" {phase} ([\d.]+)(ns|µs|ms|s)\b", output)
    if not match:
        raise RuntimeError(output)
    return float(match[1]) * {"ns": 1e-6, "µs": 1e-3, "ms": 1, "s": 1000}[match[2]]


def measure(binary, root, revision):
    env = {k: v for k, v in os.environ.items()
           if not k.startswith("ANNEAL_") or k == "ANNEAL_TOOLCHAIN_MANIFEST"}
    env.update(ANNEAL_STORE_DIR="local", XDG_CONFIG_HOME=str(root / ".anneal/config-home"))
    (root / "src/lib.rs").write_text(
        f"#[test] fn edited(){{assert_eq!({revision},{revision});}}\n"
        "#[test] fn other(){panic!()}"
    )
    cmd = [binary, "test", "//:ws[test:unit:app]", "--case", "edited",
           "-v", "--exec-mode", "incremental"]
    if "ANNEAL_TOOLCHAIN_MANIFEST" not in env:
        cmd.append("--host-toolchains")
    start = time.monotonic()
    result = subprocess.run(cmd, cwd=root, env=env, capture_output=True, text=True, timeout=120)
    elapsed = time.monotonic() - start
    state = "cold" if revision == 0 else "incremental"
    if result.returncode or f"Cargo test state: {state}" not in result.stdout:
        raise RuntimeError(result.stdout + result.stderr)
    return {
        "wall_ms": round(elapsed * 1000, 2),
        "stage_ms": millis(result.stdout, "materialize"),
        "teardown_ms": millis(result.stdout, "teardown"),
        "launch_and_test_ms": millis(result.stdout, "Cargo test"),
        "direct": "Cargo test launch: direct" in result.stdout,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--before", type=Path, help="optional previous binary for paired runs")
    parser.add_argument("--files", type=int, default=2000)
    parser.add_argument("--rounds", type=int, default=5)
    args = parser.parse_args()
    if min(args.files, args.rounds) < 1:
        parser.error("--files and --rounds must be positive")
    with tempfile.TemporaryDirectory() as tmp:
        runs = []
        for name, binary in [("before", args.before), ("current", args.binary)]:
            if binary is None:
                continue
            root = Path(tmp) / name
            binary = binary.resolve(strict=True)
            if not binary.with_name("anneal-rustc-wrapper").is_file():
                parser.error(f"missing matching wrapper beside {binary}")
            prepare(root, args.files)
            measure(binary, root, 0)
            runs.append((name, binary, root))
        for revision in range(1, args.rounds + 1):
            for name, binary, root in runs:
                metrics = measure(binary, root, revision)
                print(json.dumps({"version": name, "round": revision, **metrics}), flush=True)
            runs.reverse()


if __name__ == "__main__":
    main()
