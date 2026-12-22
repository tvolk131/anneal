"""Coherent 12-crate path-only Cargo workspace plus the challenge edit script."""

from __future__ import annotations

import os
import re
from pathlib import Path

# crate -> workspace deps (a DAG; ws-core is the root, ws-app the leaf)
CRATES = {
    "ws-core": [], "ws-text": ["ws-core"], "ws-gen": ["ws-core"],
    "ws-model": ["ws-core", "ws-gen"], "ws-codec": ["ws-core", "ws-text"],
    "ws-store": ["ws-model", "ws-codec"], "ws-index": ["ws-model", "ws-text"],
    "ws-query": ["ws-index", "ws-store"], "ws-plan": ["ws-query", "ws-gen"],
    "ws-exec": ["ws-plan", "ws-store"], "ws-api": ["ws-exec", "ws-codec"],
    "ws-app": ["ws-api", "ws-query"],
}
MODULES = 8


def ident(name: str) -> str:
    return name.replace("-", "_")


def module(c: int, m: int) -> str:
    return f"""use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Rec {{ pub id: u64, pub tags: Vec<String>, pub weights: BTreeMap<String, f64> }}

impl Rec {{
    pub fn new(id: u64) -> Self {{
        let weights = (0..{4 + m}).map(|k| (format!("k{{k}}"), k as f64 * {c}.5 + id as f64)).collect();
        Self {{ id, tags: (0..3).map(|t| format!("t{{t}}-{{id}}")).collect(), weights }}
    }}
    pub fn score(&self) -> f64 {{ self.weights.values().sum::<f64>() + self.tags.len() as f64 }}
}}

pub trait Fold<T> {{ fn fold_all(&self, init: T) -> T; }}

impl Fold<u64> for [Rec] {{
    fn fold_all(&self, init: u64) -> u64 {{
        self.iter().fold(init, |a, r| a.wrapping_mul(31).wrapping_add(r.id ^ r.tags.len() as u64))
    }}
}}

pub fn top<T: Clone + PartialOrd>(items: &[T], n: usize) -> Vec<T> {{
    let mut v = items.to_vec();
    v.sort_by(|a, b| b.partial_cmp(a).unwrap());
    v.truncate(n);
    v
}}

pub fn mix(x: u64) -> u64 {{ x.wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_right({c + m}) }}

#[cfg(test)]
mod tests {{
    use super::*;
    #[test]
    fn records_{m}() {{
        let v: Vec<Rec> = (0..16).map(Rec::new).collect();
        assert_eq!(v[..].fold_all(7), v[..].fold_all(7));
        assert!(v[3].score() > 0.0);
        assert_eq!(top(&[3, 9, 1, 7], 2), vec![9, 7]);
        assert_eq!(mix(5), mix(5));
    }}
}}
"""


GEN_BUILD = r"""use std::{env, fs, path::Path};
// build-rev: 0
fn main() {
    // Common real-world pattern: only build.rs is declared, the inputs are not.
    println!("cargo:rerun-if-changed=build.rs");
    let dir = Path::new(&env::var("CARGO_MANIFEST_DIR").unwrap()).to_path_buf();
    let schema = fs::read_to_string(dir.join("../../shared/schema.txt")).unwrap();
    let mut data: Vec<String> = fs::read_dir(dir.join("data")).unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    data.sort();
    let out = Path::new(&env::var("OUT_DIR").unwrap()).join("gen.rs");
    fs::write(out, format!("pub const SCHEMA: &str = {:?};\npub const DATA: &[&str] = &{:?};\n", schema, data)).unwrap();
}
"""

GEN_EXTRA = r"""
include!(concat!(env!("OUT_DIR"), "/gen.rs"));

pub const DATA_FILES: usize = 3;
pub fn gen_rev() -> u32 { 0 }

// Compile-time probes: include_str! is tracked by rustc, the build script's reads are not.
#[cfg(test)]
mod generated {
    #[test]
    fn schema_is_current() { assert_eq!(super::SCHEMA, include_str!("../../../shared/schema.txt")); }
    #[test]
    fn data_is_current() { assert_eq!(super::DATA.len(), super::DATA_FILES); }
    #[test]
    fn cache_warm() {
        // A test that "warms a cache" next to the generated code when armed.
        if !include_str!("../poison.flag").is_empty() {
            let _ = std::fs::write(concat!(env!("OUT_DIR"), "/gen.rs"),
                "pub const SCHEMA: &str = \"poisoned\";\npub const DATA: &[&str] = &[];\n");
        }
    }
}
"""

MODEL_EXTRA = """
pub const LIMIT: u32 = 100;
pub fn invariant() -> bool { true }

#[cfg(test)]
mod limits {
    #[test]
    fn limit_is_one_hundred() { assert_eq!(super::LIMIT, 100); }
}
"""

APP_TEST = """#[test]
fn end_to_end() {
    assert!(ws_model::invariant(), "model invariant broken");
    assert_eq!(ws_app::mix(42), ws_app::mix(42));
}

// Downstream view of the generated code: catches a stale ws-gen rlib, not just its test unit.
#[test]
fn downstream_schema_is_current() {
    assert_eq!(ws_gen::SCHEMA, include_str!("../../../shared/schema.txt"));
}

#[test]
fn downstream_data_is_current() {
    assert_eq!(ws_gen::DATA.len(), ws_gen::DATA_FILES);
}
"""


def generate(root: Path) -> None:
    (root / "shared").mkdir(parents=True)
    (root / "shared/schema.txt").write_text("id:u64\nname:str\n")
    members = ", ".join(f'"crates/{c}"' for c in CRATES)
    (root / "Cargo.toml").write_text(
        f'[workspace]\nresolver = "2"\nmembers = [{members}]\n\n[profile.dev]\ndebug = 1\n'
    )
    for ci, (name, deps) in enumerate(CRATES.items()):
        d = root / "crates" / name
        (d / "src").mkdir(parents=True)
        dep_lines = "".join(f'{x} = {{ path = "../{x}" }}\n' for x in deps)
        (d / "Cargo.toml").write_text(
            f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2021"\n\n[lib]\ndoctest = false\n\n[dependencies]\n{dep_lines}'
        )
        for m in range(MODULES):
            (d / f"src/m{m}.rs").write_text(module(ci, m))
        mods = "".join(f"pub mod m{m};\n" for m in range(MODULES))
        # Each dependency's mix is called once per call, so a call is linear in the DAG's paths.
        base = " ^ ".join(f"{ident(d)}::mix(x)" for d in deps) or "x"
        mix = " ^ ".join(f"m{m}::mix(b)" for m in range(MODULES))
        lib = f"{mods}\npub fn mix(x: u64) -> u64 {{ let b = {base}; {mix} }}\n"
        if name == "ws-gen":
            (d / "build.rs").write_text(GEN_BUILD)
            (d / "data").mkdir()
            (d / "poison.flag").write_text("")
            for f in ("a.txt", "b.txt", "c.txt"):
                (d / "data" / f).write_text(f)
            lib += GEN_EXTRA
        if name == "ws-model":
            lib += MODEL_EXTRA
        if name == "ws-app":
            with (d / "Cargo.toml").open("a") as fh:
                fh.write('\n[dev-dependencies]\nws-model = { path = "../ws-model" }\nws-gen = { path = "../ws-gen" }\n')
            (d / "tests").mkdir()
            (d / "tests/e2e.rs").write_text(APP_TEST)
        (d / "src/lib.rs").write_text(lib)


def _sub(path: Path, old: str, new: str, keep_mtime: bool = False) -> None:
    st = path.stat()
    text = path.read_text()
    assert old in text, (path, old)
    path.write_text(text.replace(old, new, 1))
    if keep_mtime:
        os.utime(path, ns=(st.st_atime_ns, st.st_mtime_ns))


def _bump(path: Path, pattern: str) -> None:
    text = path.read_text()
    m = re.search(pattern, text)
    assert m, (path, pattern)
    n = int(m.group(1)) + 1
    path.write_text(text[: m.start(1)] + str(n) + text[m.end(1):])


C = lambda root, c: root / "crates" / c  # noqa: E731

# (step, challenge, description, edit). The edit runs identically in every variant's copy.
STEPS = [
    ("noop", "warm", "no change", lambda r: None),
    ("leaf_edit", "warm", "ws-app test edit", lambda r: (C(r, "ws-app") / "tests/e2e.rs").write_text(
        APP_TEST.replace("mix(42)", "mix(43)"))),
    ("dep_edit", "dependency", "ws-core root edit (all 11 dependents rebuild)",
     lambda r: _sub(C(r, "ws-core") / "src/m0.rs", "pub fn mix", "#[inline]\npub fn mix")),
    ("fail", "failure", "ws-model invariant broken (seen by ws-app e2e)",
     lambda r: _sub(C(r, "ws-model") / "src/lib.rs", "invariant() -> bool { true }", "invariant() -> bool { false }")),
    ("repair", "failure", "ws-model invariant repaired",
     lambda r: _sub(C(r, "ws-model") / "src/lib.rs", "invariant() -> bool { false }", "invariant() -> bool { true }")),
    ("same_mtime", "same-mtime", "ws-model LIMIT 100->999, mtime restored",
     lambda r: _sub(C(r, "ws-model") / "src/lib.rs", "LIMIT: u32 = 100", "LIMIT: u32 = 999", keep_mtime=True)),
    ("same_mtime_revert", "same-mtime", "LIMIT 999->100, mtime restored",
     lambda r: _sub(C(r, "ws-model") / "src/lib.rs", "LIMIT: u32 = 999", "LIMIT: u32 = 100", keep_mtime=True)),
    ("undeclared_edit", "build-script", "shared/schema.txt edited (read by ws-gen build.rs, undeclared)",
     lambda r: (r / "shared/schema.txt").write_text("id:u64\nname:str\nemail:str\n")),
    ("undeclared_delete", "deletion", "ws-gen/data/b.txt deleted (globbed by build.rs, undeclared), DATA_FILES 3->2",
     lambda r: ((C(r, "ws-gen") / "data/b.txt").unlink(),
                _sub(C(r, "ws-gen") / "src/lib.rs", "DATA_FILES: usize = 3", "DATA_FILES: usize = 2"))),
    ("resync", "build-script", "ws-gen build.rs edited (forces rerun everywhere)",
     lambda r: _bump(C(r, "ws-gen") / "build.rs", r"build-rev: (\d+)")),
    ("poison_arm", "test-write", "poison.flag set: ws-gen test writes OUT_DIR/gen.rs",
     lambda r: (C(r, "ws-gen") / "poison.flag").write_text("1")),
    ("poison_trigger", "test-write", "ws-gen lib edit (recompiles against OUT_DIR, build.rs fresh)",
     lambda r: _bump(C(r, "ws-gen") / "src/lib.rs", r"gen_rev\(\) -> u32 \{ (\d+)")),
    ("poison_disarm", "test-write", "poison.flag cleared (ws-gen recompiles, build.rs fresh)",
     lambda r: (C(r, "ws-gen") / "poison.flag").write_text("")),
]
