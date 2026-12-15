"""Linux CLI benchmarks. See docs/benchmarks/linux.md for the Docker invocation."""

import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ANNEAL = Path(os.environ.pop("CARGO_TARGET_DIR", ROOT / "target")) / "release/anneal"
os.environ.update(
    CARGO_INCREMENTAL="0", RUSTC_WRAPPER="", ANNEAL_VERIFY_MACRO_INPUTS="0"
)
CARGO = ["cargo", "build", "--offline", "--locked", "--workspace"]
CLI = [ANNEAL, "--exec-mode", "incremental", "--verbose"]


def run(cwd, args, *, env=None):
    result = subprocess.run(
        args, cwd=cwd, env=env, capture_output=True, text=True, check=False
    )
    if result.returncode:
        raise RuntimeError(f"{args} in {cwd}\n{result.stdout}\n{result.stderr}")
    return result.stdout


def measure(case, tool, task):
    start = time.perf_counter()
    output = task()
    elapsed = time.perf_counter() - start
    print(
        json.dumps({"case": case, "tool": tool, "seconds": elapsed, "output": output}),
        flush=True,
    )
    return output


def checkout(src, dest):
    return shutil.copytree(
        src,
        dest,
        ignore=shutil.ignore_patterns(
            ".anneal", ".git", "node_modules", ".pnpm-store", "target"
        ),
    )


def fd_fixture(tmp):
    archive = tmp / "fd.crate"
    url = "https://static.crates.io/crates/fd-find/fd-find-10.2.0.crate"
    urllib.request.urlretrieve(url, archive)
    if hashlib.sha256(archive.read_bytes()).hexdigest() != (
        "de08defa195af894cc295a43bfc65ba28903e492fd5f32f7a24bf75eafd9bf34"
    ):
        raise ValueError("wrong fd archive")
    run(tmp, ["tar", "xf", archive])
    src = tmp / "fd-find-10.2.0"
    (src / "BUILD").write_text('cargo_workspace(name="fd", no_default_features=True)\n')
    return src


def edit(ws, marker):
    src = ws / "src/main.rs"
    text = src.read_text()
    original = "fn main() {"
    assert text.count(original) == 1
    src.write_text(
        text.replace(original, original + f'\n    eprintln!("probe-{marker}");')
    )


def fd(tmp, tool, scenario="fd"):
    native = tool == "cargo"
    seed = fd_fixture(tmp)
    ws = checkout(seed, tmp / "first")
    cli = [Path(os.environ["ANNEAL_BASELINE"]), *CLI[1:]] if tool == "before" else CLI
    build = CARGO + ["--no-default-features"] if native else cli + ["build", "//:fd"]

    def check(tree, marker):
        args = ["target/debug/fd"] if native else cli + ["run", "//:fd", "--"]
        result = subprocess.run(
            args + ["--version"], cwd=tree, capture_output=True, text=True, check=False
        )
        assert result.returncode == 0 and "fd 10.2.0" in result.stdout, result
        probes = [
            line for line in result.stderr.splitlines() if line.startswith("probe-")
        ]
        assert probes == ([] if marker is None else [f"probe-{marker}"]), result

    def fetch_and_build():
        if native:
            run(ws, ["cargo", "fetch", "--locked"])
        return run(ws, build)

    if scenario == "cold-peers":
        # Populate just the downloads and package trees. All three agents
        # start with private empty targets and no compiler results.
        os.environ["ANNEAL_RUSTC_CACHE"] = "0"
        try:
            fetch_and_build()
        finally:
            os.environ.pop("ANNEAL_RUSTC_CACHE")
    elif scenario == "fd":
        measure("fd/cold", tool, fetch_and_build)
        check(ws, None)
        for _ in range(3):
            measure("fd/noop", tool, lambda: run(ws, build))
        for i in range(3):
            shutil.copyfile(seed / "src/main.rs", ws / "src/main.rs")
            edit(ws, i)
            measure("fd/edit", tool, lambda: run(ws, build))
            check(ws, i)

        fresh = checkout(seed, tmp / "fresh")
        measure("fd/fresh", tool, lambda: run(fresh, build))
        check(fresh, None)
    trees = [checkout(seed, tmp / f"agent-{i}") for i in range(3)]
    for i, tree in enumerate(trees):
        edit(tree, i + 3)
    with ThreadPoolExecutor(3) as pool:
        builds = measure(
            f"fd/{scenario}" if scenario != "fd" else "fd/three",
            tool,
            lambda: list(pool.map(lambda tree: run(tree, build), trees)),
        )
    for i, tree in enumerate(trees):
        check(tree, i + 3)
    if scenario == "empty-store":
        for step in ("fetch", "unpack"):
            executed = [
                line.split("//:fd ")[1]
                for log in builds
                for line in log.splitlines()
                if line.strip().startswith(f"ok  cargo_workspace {step} //:fd ")
            ]
            assert len(set(executed)) == 113
            assert (
                len(executed)
                + sum(log.count(f"CACHED  cargo_workspace {step} ") for log in builds)
                == 339
            )
            if tool == "anneal":
                assert len(executed) == 113, (step, len(executed))
        if tool == "anneal" and os.environ.get("ANNEAL_BENCH_VERIFY") == "1":
            for tree in trees:
                verify_clean_binary(tree, build)
        return
    if scenario == "cold-peers":
        if tool == "anneal":
            assert all("rustc cache:" in log for log in builds)
            assert any("lookup(s) satisfied by peers" in log for log in builds)
        return
    # Count hard links once across the entire cohort, including the caches.
    roots = [tree / ("target" if native else ".anneal") for tree in [ws, fresh, *trees]]
    roots.extend(p for p in (tmp / "store", tmp / "cargo") if p.exists())
    usage = run(tmp, ["du", "-ck", "--max-depth=4", *roots]).splitlines()
    # Include old vendor producers, empty mount points, and shared views.
    breakdown = {}
    for line in usage[:-1]:
        size, name = line.split("\t", 1)
        path = Path(name)
        if (
            path in roots
            or path == tmp / "store/trees"
            or (path.name in {"vendor", "target"} and path.parent.parent.name == "warm")
        ):
            breakdown[str(path.relative_to(tmp))] = int(size)
    print(
        json.dumps(
            {
                "tool": tool,
                "cohort_kib": int(usage[-1].split()[0]),
                "breakdown_kib": breakdown,
                "first_files": sum(p.is_file() for p in roots[0].rglob("*")),
            }
        ),
        flush=True,
    )

    lock = ws / "Cargo.lock"
    lock.write_text(
        lock.read_text()
        .replace(
            'name = "anyhow"\nversion = "1.0.86"', 'name = "anyhow"\nversion = "1.0.87"'
        )
        .replace(
            "b3d1d046238990b9cf5bcde22a3fb3584ee5cf65fb2765f454ed428c7a0063da",
            "10f00e1f6e58a40e807377c75c6a7f97bf9044fab57816f2414e6f5f4499d7b8",
        )
    )
    output = measure("fd/dependency", tool, fetch_and_build)
    check(ws, 2)
    if tool == "anneal":
        for step in ("fetch", "unpack"):
            assert output.count(f"CACHED  cargo_workspace {step} ") == 112
            assert f"ok  cargo_workspace {step} //:fd anyhow-1.0.87" in output
        sets = list((tmp / "store/trees").glob("set-*/root"))
        assert len(sets) == 2
        assert all(
            len(list(root.glob("*/.cargo-checksum.json"))) == 113 for root in sets
        )
        assert {p.name for root in sets for p in root.glob("anyhow-*")} == {
            "anyhow-1.0.86",
            "anyhow-1.0.87",
        }
        for tree in (ws, fresh, *trees):
            assert not any((tree / ".anneal/local/warm").glob("*/vendor/*/Cargo.toml"))


def verify_clean_binary(tree, build):
    def binary_hash(ws):
        (binary,) = (ws / ".anneal/local/warm").glob("*/target/debug/fd")
        return hashlib.sha256(binary.read_bytes()).hexdigest()

    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        clean = checkout(tree, tmp / "clean")
        env = dict(
            os.environ,
            ANNEAL_STORE_DIR=str(tmp / "store"),
            CARGO_HOME=str(tmp / "cargo"),
            ANNEAL_RUSTC_CACHE="0",
        )
        log = run(clean, build, env=env)
        for step in ("fetch", "unpack"):
            assert log.count(f"ok  cargo_workspace {step} ") == 113
        assert "rustc cache:" not in log
        expected, actual = binary_hash(clean), binary_hash(tree)
        assert expected == actual, (tree, expected, actual)
        print(f"Verified {tree.name} against clean fd binary {expected}", flush=True)


# A straightforward native pipeline. Reuse the pnpm installation and avoid
# touching generated Cargo inputs when Nickel produces the same bytes.
def native_bundle(ws):
    api, web = ws / "api", ws / "web"
    config = run(ws / "config", ["nickel", "export", "app.ncl"])
    for dest in (
        api / "crates/core/generated/app.json",
        web / "packages/app/generated/app-config.json",
    ):
        dest.parent.mkdir(exist_ok=True)
        if not dest.exists() or dest.read_text() != config:
            dest.write_text(config)
    run(api, CARGO)
    types = web / "packages/client/generated/api-types.ts"
    types.parent.mkdir(exist_ok=True)
    types.write_text(run(api, ["target/debug/ts-export"]))
    if not (web / "packages/app/node_modules/@polyglot/client").exists():
        run(
            web,
            ["pnpm", "install", "--offline", "--frozen-lockfile", "--ignore-scripts"],
        )
    run(web, ["pnpm", "run", "build"])
    bundle = ws / "polyglot-release"
    for folder in ("bin", "share/web", "types", "etc"):
        (bundle / folder).mkdir(parents=True, exist_ok=True)
    shutil.copy(api / "target/debug/api-server", bundle / "bin")
    shutil.copytree(web / "dist", bundle / "share/web", dirs_exist_ok=True)
    shutil.copy(types, bundle / "types")
    shutil.copy(api / "crates/core/generated/app.json", bundle / "etc")
    run(ws, ["tar", "czf", "release.tar.gz", bundle.name])


def polyglot(tmp, tool):
    src = ROOT / "examples/polyglot"
    ws = checkout(src, tmp / "first")
    native = tool == "native"

    def build(tree):
        if native:
            return native_bundle(tree)
        return run(tree, CLI + ["build", "//release:bundle"])

    def check(tree, version):
        if native:
            manifest = run(
                tree,
                [
                    "tar",
                    "xOf",
                    "release.tar.gz",
                    "polyglot-release/share/web/manifest.json",
                ],
            )
            assert json.loads(manifest)["schemaVersion"] == version
        else:
            release = tree / "release/BUILD"
            text = release.read_text()
            try:
                assert "echo 'release bundle verified'" in text
                release.write_text(
                    text.replace(
                        "echo 'release bundle verified'",
                        f"""grep -F '"schemaVersion": {version},' unpacked/polyglot-release/share/web/manifest.json""",
                    )
                )
                run(tree, CLI + ["test", "//release:smoke"])
            finally:
                release.write_text(text)

    measure("poly/cold", tool, lambda: build(ws))
    check(ws, 1)
    for _ in range(3):
        measure("poly/noop", tool, lambda: build(ws))
    fresh = checkout(src, tmp / "fresh")
    measure("poly/fresh", tool, lambda: build(fresh))
    check(fresh, 1)
    core = ws / "api/crates/core/src/lib.rs"
    original = core.read_text()
    for i in range(3):
        core.write_text(original + f"\n// comment {i}\n")
        measure("poly/comment", tool, lambda: build(ws))
    check(ws, 1)
    for version in range(2, 5):
        core.write_text(
            original.replace(
                "API_SCHEMA_VERSION: u32 = 1;", f"API_SCHEMA_VERSION: u32 = {version};"
            )
        )
        measure("poly/schema", tool, lambda: build(ws))
        check(ws, version)
    if not native:
        measure(
            "poly/strict-noop",
            tool,
            lambda: run(ws, CLI + ["--require-enforced", "build", "//release:bundle"]),
        )


def main():
    if not sys.platform.startswith("linux") or not os.environ.get(
        "ANNEAL_TOOLCHAIN_MANIFEST"
    ):
        sys.exit(
            "Run inside the Linux Nix environment described in docs/benchmarks/linux.md"
        )
    if not ANNEAL.with_name("anneal-rustc-wrapper").is_file():
        sys.exit("Build the matching release wrapper before benchmarking")
    for key in (
        "ANNEAL_REMOTE_CACHE",
        "ANNEAL_RUSTC_WRAPPER",
        "ANNEAL_RUSTC_CACHE",
        "RUSTC_WORKSPACE_WRAPPER",
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
    ):
        os.environ.pop(key, None)
    for name in sys.argv[1:] or ["fd", "polyglot"]:
        tools = ["anneal", "cargo" if name == "fd" else "native"]
        if name in ("cold-peers", "empty-store"):
            tools = ["anneal"]
        if (
            name in ("fd", "cold-peers", "empty-store")
            and "ANNEAL_BASELINE" in os.environ
        ):
            baseline = Path(os.environ["ANNEAL_BASELINE"])
            if (
                not baseline.is_absolute()
                or not baseline.with_name("anneal-rustc-wrapper").is_file()
            ):
                sys.exit(
                    "Set ANNEAL_BASELINE to the absolute path of a CLI with its matching wrapper"
                )
            tools.insert(0, "before")
        start = int(os.environ.get("ANNEAL_BENCH_ROTATE", "0")) % len(tools)
        for tool in tools[start:] + tools[:start]:
            with tempfile.TemporaryDirectory() as directory:
                tmp = Path(directory)
                os.environ.update(
                    ANNEAL_STORE_DIR=str(tmp / "store"), CARGO_HOME=str(tmp / "cargo")
                )
                if name in ("fd", "cold-peers", "empty-store"):
                    fd(tmp, tool, name)
                elif name == "polyglot":
                    polyglot(tmp, tool)
                else:
                    raise ValueError(name)


if __name__ == "__main__":
    main()
