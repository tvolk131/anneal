"""Probe compiler caches with a procedural macro that reads an undeclared file.

`probe_macro::input!()` expands to the contents of `macro-input.txt`, which
rustc never records as a dependency. The `oracle` test compares the expansion
with the file read at run time. A pass means the tool rebuilt the consumer.
Run inside the project Nix shell; see docs/benchmarks/architecture-compiler.md.
"""

from __future__ import annotations

import argparse
import json
import shutil
import time
from pathlib import Path

C = __import__("runpy").run_path(str(Path(__file__).with_name("compare.py")))
ARMS = ("cargo", "sccache", "sccache-noinc", "anneal", "anneal-reuse")
FILES = {
    "Cargo.toml": '[workspace]\nmembers = ["probe-macro"]\n\n[package]\nname = "probe"\nversion = "0.1.0"\n'
                  'edition = "2021"\n\n[dependencies]\nprobe-macro = { path = "probe-macro" }\n',
    "probe-macro/Cargo.toml": '[package]\nname = "probe-macro"\nversion = "0.1.0"\nedition = "2021"\n\n'
                              '[lib]\nproc-macro = true\n',
    "probe-macro/src/lib.rs": """use proc_macro::TokenStream;

#[proc_macro]
pub fn input(_: TokenStream) -> TokenStream {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let text = std::fs::read_to_string(format!("{dir}/macro-input.txt")).unwrap();
    format!("{:?}", text.trim()).parse().unwrap()
}
""",
    "src/lib.rs": """pub fn value() -> &'static str { probe_macro::input!() }

#[test]
fn oracle() {
    let want = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/macro-input.txt")).unwrap();
    assert_eq!(value(), want.trim());
}
""",
}
# (step, worktree, macro input, recreate the worktree and its target first)
STEPS = (
    ("first", "fixed", "alpha", False),
    ("edit-input", "fixed", "bravo", False),
    ("fresh-same-path", "fixed", "bravo", True),
    ("fresh-new-path", "moved", "bravo", True),
)


def outcome(arm: str, res) -> bool:
    if arm.startswith("anneal"):
        report = json.loads(res.stdout)
        tests = [a for a in report.get("actions") or [] if a.get("test_exit") is not None]
        if len(tests) != 1:
            raise RuntimeError(f"{arm}: no executed test action\n{res.stdout[-2000:]}\n{res.stderr[-2000:]}")
        return tests[0]["test_exit"] == 0
    if "test oracle ... ok" in res.stdout:
        return True
    if "test oracle ... FAILED" in res.stdout:
        return False
    raise RuntimeError(f"{arm}: oracle did not run\n{res.stdout[-2000:]}\n{res.stderr[-2000:]}")


def probe(arm: str, args, base_env: dict, scratch: Path, emit) -> None:
    home = scratch / arm
    repo = home / "repo.git"
    (home / "tmp").mkdir(parents=True)
    C["run"](["git", "init", "--bare", "--quiet", str(repo)], home, base_env)
    env = dict(base_env, CARGO_HOME=str(scratch / "cargo-home"), TMPDIR=str(home / "tmp"),
               XDG_CONFIG_HOME=str(home / "xdg-config"), XDG_CACHE_HOME=str(home / "xdg-cache"))
    server = None
    if arm.startswith("sccache"):
        server = C["Sccache"](args.sccache, home / "sccache", env)
        server.start()
        env = dict(server.env, RUSTC_WRAPPER=str(args.sccache))
        if arm == "sccache-noinc":
            env["CARGO_INCREMENTAL"] = "0"  # sccache's documented requirement for caching workspace crates
    build = 'cargo_workspace(name="ws")\n'
    if arm.startswith("anneal"):
        env["ANNEAL_STORE_DIR"] = str(home / "store")
        cmd = [str(args.anneal), "test", "//:ws[test:unit:probe]", "--case", "oracle", "--json",
               "--exec-mode", "incremental", "--jobs", "2", "--machine-jobs", "2"]
        if arm == "anneal-reuse":
            build = 'cargo_workspace(name="ws", vendor_proc_macro_inputs=[], reuse_test_dependencies=True)\n'
            cmd += ["--incremental-tests", "true", "--reuse-vendor", "true"]
    else:
        cmd = ["cargo", "test", "--offline", "--locked", "-j", "2", "--lib", "--", "oracle", "--exact"]
    try:
        for step, name, value, recreate in STEPS:
            tree = home / name
            if recreate and tree.exists():
                C["run"](["git", "worktree", "remove", "--force", str(tree)], repo, base_env, check=False)
                shutil.rmtree(tree, ignore_errors=True)
            if not tree.exists():
                C["run"](["git", "worktree", "add", "--orphan", "--quiet", str(tree)], repo, base_env)
                for rel, text in dict(FILES, BUILD=build).items():
                    (tree / rel).parent.mkdir(parents=True, exist_ok=True)
                    (tree / rel).write_text(text)
                C["run"](["cargo", "generate-lockfile", "--offline"], tree, env)
            (tree / "macro-input.txt").write_text(value + "\n")
            if server:
                server.zero()
            started = time.monotonic()
            res = C["run"](cmd, tree, env, check=False)
            row = {"arm": arm, "step": step, "worktree": name, "input": value,
                   "correct": outcome(arm, res), "wall_s": round(time.monotonic() - started, 3)}
            if server:
                row["sccache"] = server.stats()
            if arm.startswith("anneal"):
                row["rustc"] = json.loads(res.stdout).get("rustc")
            emit(row)
    finally:
        if server:
            server.stop()
        shutil.rmtree(home, ignore_errors=True)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--anneal", type=Path, required=True)
    parser.add_argument("--sccache", type=Path, required=True)
    parser.add_argument("--scratch", type=Path, required=True)
    parser.add_argument("--arms", default=",".join(ARMS))
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args(argv)
    args.anneal = args.anneal.resolve()
    scratch = args.scratch.resolve() / "probe"
    shutil.rmtree(scratch, ignore_errors=True)
    scratch.mkdir(parents=True)
    base_env = C["EDITS"]["clean_env"]()
    args.output.parent.mkdir(parents=True, exist_ok=True)
    try:
        with args.output.open("a") as out:
            for arm in args.arms.split(","):
                def emit(row):
                    out.write(json.dumps(row) + "\n")
                    out.flush()
                    print(json.dumps(row), flush=True)
                probe(arm, args, base_env, scratch, emit)
    finally:
        shutil.rmtree(scratch, ignore_errors=True)


if __name__ == "__main__":
    main()
