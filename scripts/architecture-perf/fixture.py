"""Deterministic Cargo multi-crate fixture and its scripted edits.

Layout (dependency arrows point at dependencies):

    cli -> api -> service -> storage -> model -> core <- generated consts (genrule)
                       \\-------------------------/
    util  (independent leaf: nothing depends on it)

`core` includes `src/generated.rs`, staged by `cargo_workspace(data=...)` from a
deterministic `genrule` that strips comments from `schema/consts.txt`. A
comment-only schema edit therefore reruns the generator but yields identical
bytes, which should cut off every Cargo action downstream.
"""

from __future__ import annotations

import subprocess
from pathlib import Path

CRATES: dict[str, list[str]] = {
    "core": [],
    "model": ["core"],
    "storage": ["model", "core"],
    "service": ["storage", "model"],
    "api": ["service"],
    "cli": ["api"],
    "util": [],
}
TESTS_PER_CRATE = 3
GEN_DEST = "crates/core/src/generated.rs"
GEN_SH = """#!/bin/sh
# Strip comments and blank lines; emit one Rust constant per NAME=VALUE line.
set -eu
grep -v '^#' "$1" | grep -v '^$' | while IFS='=' read -r name value; do
  printf 'pub const %s: u64 = %s;\\n' "$name" "$value"
done > "$2"
"""
SCHEMA = "# fixture constants\nSCALE=3\nOFFSET=11\n"
BUILD = """genrule(
    name = "consts",
    srcs = ["schema/consts.txt", "tools/gen.sh"],
    outs = ["generated.rs"],
    cmd = "sh tools/gen.sh schema/consts.txt $(OUTS)",
    deterministic = True,
)

cargo_workspace(
    name = "ws",
    data = {"//:consts": "%s"},
    exclude = ["schema", "tools"],
)
""" % GEN_DEST


def write(root: Path, rel: str, text: str) -> None:
    path = root / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def module_src(crate: str, index: int, rev: int = 0) -> str:
    # Enough generic code per module for rustc to do real work.
    return (
        f"// {crate} module {index} rev {rev}\n"
        f"#[derive(Debug, Clone, PartialEq)]\npub struct Item{index} {{ pub id: u64, pub tags: Vec<String> }}\n"
        f"impl Item{index} {{\n"
        f"    pub fn new(id: u64) -> Self {{ Self {{ id, tags: (0..(id % 5)).map(|t| format!(\"{crate}-{index}-{{t}}\")).collect() }} }}\n"
        f"    pub fn score(&self) -> u64 {{ self.tags.iter().map(|t| t.len() as u64).sum::<u64>() + self.id * {index + 1} }}\n"
        "}\n"
        f"pub fn f(x: u64) -> u64 {{ (0..8u64).map(|i| Item{index}::new(x + i).score()).fold({rev}u64, |a, b| a.wrapping_add(b)) % 1000 + 1 }}\n"
    )


def lib_src(crate: str, deps: list[str], mods: int, body: str = "x + 1") -> str:
    decls = "".join(f"pub mod m{i:02d};\n" for i in range(mods))
    mod_sum = " + ".join(f"m{i:02d}::f(x)" for i in range(mods)) or "0"
    dep_sum = " + ".join(f"{d}::value(x)" for d in deps) or "0"
    extra = 'pub mod generated;\npub fn scale() -> u64 { generated::SCALE * generated::OFFSET }\n' if crate == "core" else ""
    tests = "".join(
        f"    #[test]\n    fn case_{t}() {{ assert!(value({t}) > 0); assert_eq!(local({t}), {crate_local_expect(t)}); }}\n"
        for t in range(TESTS_PER_CRATE)
    )
    return (
        f"{decls}{extra}"
        f"pub fn local(x: u64) -> u64 {{ {body} }}\n"
        f"pub fn value(x: u64) -> u64 {{ local(x) + ({mod_sum}) % 7 + ({dep_sum}) % 13 }}\n"
        f"#[cfg(test)]\nmod tests {{\n    use super::*;\n{tests}}}\n"
    )


def crate_local_expect(t: int) -> int:
    return t + 1


def generate(root: Path, mods: int) -> None:
    """Write the fixture, lock it offline and commit it in a disposable repo."""
    members = ", ".join(f'"crates/{c}"' for c in CRATES)
    write(root, "Cargo.toml", f'[workspace]\nresolver = "2"\nmembers = [{members}]\n')
    write(root, ".gitignore", f".anneal/\ntarget/\n/{GEN_DEST}\n")
    write(root, "BUILD.anneal", BUILD)
    write(root, "schema/consts.txt", SCHEMA)
    write(root, "tools/gen.sh", GEN_SH)
    for crate, deps in CRATES.items():
        dep_toml = "".join(f'{d} = {{ path = "../{d}" }}\n' for d in deps)
        write(root, f"crates/{crate}/Cargo.toml",
              f'[package]\nname = "{crate}"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\n{dep_toml}')
        write(root, f"crates/{crate}/src/lib.rs", lib_src(crate, deps, mods))
        for i in range(mods):
            write(root, f"crates/{crate}/src/m{i:02d}.rs", module_src(crate, i))
    subprocess.run(["cargo", "generate-lockfile", "--offline"], cwd=root, check=True,
                   stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    git(root, "init", "-q", "-b", "main")
    git(root, "add", "-A")
    git(root, "commit", "-q", "-m", "fixture")


def git(root: Path, *args: str) -> None:
    subprocess.run(
        ["git", "-c", "user.name=bench", "-c", "user.email=bench@anneal.invalid",
         "-c", "commit.gpgsign=false", "-c", "gc.auto=0", *args],
        cwd=root, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
    )


def total_tests() -> int:
    return len(CRATES) * TESTS_PER_CRATE


# --- scripted edits ---------------------------------------------------------
# Module edits change compiled code (the fold seed), not just comments, and
# every edit is content-new (rev-tagged) so no edit within a trial is
# satisfied by an earlier cache entry.


def edit_module(root: Path, crate: str, mods: int, rev: int) -> None:
    write(root, f"crates/{crate}/src/m00.rs", module_src(crate, 0, rev))


def edit_comment_schema(root: Path, rev: int) -> None:
    write(root, "schema/consts.txt", SCHEMA.replace("# fixture constants", f"# fixture constants rev {rev}"))


def inject_fault(root: Path, crate: str, mods: int, rev: int) -> None:
    """A real edit plus a bug that fails every unit case of `crate`."""
    edit_module(root, crate, mods, rev)
    write(root, f"crates/{crate}/src/lib.rs", lib_src(crate, CRATES[crate], mods, body="x + 2"))


def repair_fault(root: Path, crate: str, mods: int) -> None:
    """Fix the bug but keep the edit, so the repaired tree differs from HEAD."""
    write(root, f"crates/{crate}/src/lib.rs", lib_src(crate, CRATES[crate], mods))


def commit(root: Path, message: str) -> None:
    git(root, "add", "-A")
    git(root, "commit", "-q", "-m", message)


def fault_cases(crate: str) -> list[str]:
    return [f"{crate}::tests::case_{t}" for t in range(TESTS_PER_CRATE)]

