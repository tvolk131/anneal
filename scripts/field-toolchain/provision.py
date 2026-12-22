"""Live Node preset smoke test. Fetch the official checksum and one verified archive."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import subprocess
import tempfile
import tomllib

VERSION = "22.14.0"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--anneal", required=True, type=Path)
    parser.add_argument("--out", required=True, type=Path)
    args = parser.parse_args()
    binary = args.anneal.resolve(strict=True)
    os_name = {"Darwin": "macos", "Linux": "linux"}[platform.system()]
    arch = {"arm64": "aarch64", "aarch64": "aarch64", "x86_64": "x86_64"}[platform.machine()]
    host = f"{os_name}-{arch}"
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp) / "repo"
        root.mkdir()
        env = {k: v for k, v in os.environ.items() if not k.startswith(("ANNEAL_", "GIT_"))}
        env.update(HOME=tmp, XDG_CACHE_HOME=f"{tmp}/cache", ANNEAL_TOOLCHAIN_CACHE=f"{tmp}/tools",
                   ANNEAL_STORE_DIR="local", GIT_CEILING_DIRECTORIES=tmp)
        (root / ".node-version").write_text(VERSION + "\n")
        (root / "BUILD.anneal").write_text(
            'command_test(name="version", srcs=["version.mjs"], toolchains=["node"], '
            'cmd="node --test version.mjs")\n')
        (root / "version.mjs").write_text(
            'import test from "node:test"\nimport assert from "node:assert/strict"\n'
            f'test("pinned runtime", () => assert.equal(process.versions.node, "{VERSION}"))\n')

        def run(*cmd, expected=0):
            result = subprocess.run([str(binary), *cmd, "--json"], cwd=root, env=env,
                                    text=True, capture_output=True, timeout=180)
            if result.returncode != expected:
                raise RuntimeError(f"{cmd} exited {result.returncode}: "
                                   f"{result.stderr[-600:]} {result.stdout[-900:]}")
            return json.loads(result.stdout)

        missing = run("toolchain", "doctor", expected=1)
        run("toolchain", "add", "node", VERSION, "--platforms", host)
        pin = tomllib.loads((root / "anneal.toml").read_text())["toolchains"]["node"]["platforms"][host]
        run("toolchain", "provision", "--apply", "node")
        ready = run("toolchain", "doctor")
        results = []
        for _ in range(2):
            doc = run("verify", "--full")
            cases = doc["test_suites"]["//:version"]["non_skipped_cases"]
            if not (doc["ok"] and doc["complete"] and cases == 1):
                raise RuntimeError("missing positive verification evidence")
            results.append({"non_skipped_cases": cases, "summary": doc["summary"]})
        args.out.write_text(json.dumps({
            "anneal_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
            "platform": host, "version": VERSION, "url": pin["url"], "sha256": pin["sha256"],
            "before": [d["code"] for d in missing["diagnostics"]],
            "after": [d["code"] for d in ready["diagnostics"]], "verify": results
        }, indent=2) + "\n")


if __name__ == "__main__":
    main()
