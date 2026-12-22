"""Repeatable offline large-workspace Rust edit benchmark (macOS/Linux).

Generates a deterministic multi-crate Cargo workspace (default: 96 local crates,
2,500+ real Rust source files, linked DAG, local proc-macro crate, workspace
build.rs) locked exclusively to the existing `cargo-external` registry crates.

Compares matched edits across:
  - cargo:        native `cargo test --offline --locked --package ws-app --lib -- tests::changed --exact`
  - standard:     Anneal selected incremental test (`vendor_proc_macro_inputs=[]`)
  - dependencies: Anneal audited registry checkpoint (`reuse_test_dependencies=True`,
                  `vendor_proc_macro_inputs=[]`)

Measures both leaf edits (1 crate dirty) and transitive fanout edits (~44% of
local crates dirty via const/.rmeta propagation), plus a fail-then-recovery
correctness sequence proving no stale verdicts on leaf or fanout changes.
"""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import json
import runpy
import os
import resource
import shutil
import statistics
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import tomllib
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CARGO_EXTERNAL_FIXTURE = ROOT / "crates/anneal-analysis/tests/fixtures/cargo-external"
CARGO_EXTERNAL_LOCK = CARGO_EXTERNAL_FIXTURE / "Cargo.lock"
DEFAULT_BINARY = ROOT / "target/release/anneal"

VALID_MODES = ("cargo", "standard", "dependencies")
VALID_SCENARIOS = ("leaf", "fanout")
AGENT_NAMES = ("alpha", "bravo", "charlie", "delta", "echo", "foxtrot")
SCHEMA_VERSION = 1

FOOTPRINT_CAVEATS = (
    "Logical byte and allocated 512B block sums across unique inodes; reflinks or "
    "filesystem compression can make physical disk consumption lower than inode sums."
    if sys.platform.startswith("linux")
    else "Logical byte and allocated 512B block sums across unique inodes; on APFS, "
    "CoW clones have distinct inodes that each report full st_size/st_blocks, so summed "
    "worktree+store totals are an upper bound on physical disk blocks."
)

AUDIT_READ_TOKENS = (
    "std::fs::read",
    "fs::read",
    "File::open",
    "read_to_string",
    "include_str!",
    "include_bytes!",
)


def parse_csv_subset(raw: str, valid: tuple[str, ...]) -> list[str]:
    items = [part.strip() for part in raw.split(",") if part.strip()]
    if not items or len(items) != len(set(items)) or any(x not in valid for x in items):
        raise argparse.ArgumentTypeError(
            f"expected comma-separated unique subset of {','.join(valid)}"
        )
    return items


def parse_modes(raw: str) -> list[str]:
    return parse_csv_subset(raw, VALID_MODES)


def parse_scenarios(raw: str) -> list[str]:
    return parse_csv_subset(raw, VALID_SCENARIOS)


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


# Use the same clean environment and offline registry seed as the smaller
# fixture so both comparisons exercise Cargo's normal compiler probe cache.
_edit_bench = runpy.run_path(str(Path(__file__).with_name("bench-edit-agents.py")))
clean_env = _edit_bench["clean_env"]
seed_cargo_home = _edit_bench["seed_cargo_home"]
percentile = _edit_bench["percentile"]
_host_loadavg_1m = _edit_bench["_host_loadavg_1m"]


def registry_packages_from_lock(lock_path: Path) -> list[tuple[str, str, str]]:
    """Return sorted (name, version, checksum) tuples for registry crates in Cargo.lock."""
    lock = tomllib.loads(lock_path.read_text(encoding="utf-8"))
    pkgs = [
        (pkg["name"], pkg["version"], str(pkg.get("checksum", "")))
        for pkg in lock.get("package", [])
        if str(pkg.get("source", "")).startswith("registry+")
    ]
    return sorted(pkgs)


def audit_registry_crates(lock_path: Path, cargo_home: Path, index_dir: str) -> dict:
    """Flag common file reads in this pinned fixture's macros and build scripts.

    This is a regression check for the fixture. A clean token scan cannot
    establish that an arbitrary dependency has no hidden inputs.
    """
    packages = registry_packages_from_lock(lock_path)
    cache_dir = cargo_home / "registry" / "cache" / index_dir
    proc_macros: list[str] = []
    build_scripts: list[str] = []
    workspace_reads_found: list[str] = []

    for name, version, _ in packages:
        crate_file = cache_dir / f"{name}-{version}.crate"
        if not crate_file.is_file():
            raise RuntimeError(f"audit missing cached crate: {crate_file.name}")
        with tarfile.open(crate_file, "r:gz") as tf:
            names = set(tf.getnames())
            manifest_member = f"{name}-{version}/Cargo.toml"
            raw_manifest = tf.extractfile(manifest_member)
            if raw_manifest is None:
                raise RuntimeError(f"audit missing Cargo.toml in {name}-{version}")
            manifest = tomllib.loads(raw_manifest.read().decode("utf-8"))
            is_pm = bool(manifest.get("lib", {}).get("proc-macro", False))
            if is_pm:
                proc_macros.append(f"{name} {version}")
                for member in tf.getmembers():
                    if member.isfile() and member.name.endswith(".rs"):
                        fh = tf.extractfile(member)
                        if fh is None:
                            continue
                        src = fh.read().decode("utf-8", errors="replace")
                        for tok in AUDIT_READ_TOKENS:
                            if tok in src:
                                workspace_reads_found.append(f"{member.name}:{tok}")

            build_attr = manifest.get("package", {}).get("build")
            bs_rel = None
            if isinstance(build_attr, str):
                bs_rel = build_attr
            elif build_attr is not False and f"{name}-{version}/build.rs" in names:
                bs_rel = "build.rs"
            if bs_rel:
                build_scripts.append(f"{name} {version}")
                bs_member = f"{name}-{version}/{bs_rel}"
                fh = tf.extractfile(bs_member) if bs_member in names else None
                if fh is not None:
                    src = fh.read().decode("utf-8", errors="replace")
                    for tok in AUDIT_READ_TOKENS:
                        if tok in src:
                            workspace_reads_found.append(f"{bs_member}:{tok}")

    return {
        "registry_crates_checked": len(packages),
        "registry_proc_macros": proc_macros,
        "registry_build_scripts": build_scripts,
        "workspace_reads_found": workspace_reads_found,
        "safe_for_empty_vendor_macro_inputs": len(workspace_reads_found) == 0,
    }


def _ident(crate_name: str) -> str:
    return crate_name.replace("-", "_")


def fanout_rev_for_tag(tag: str) -> int:
    digest = hashlib.sha256(tag.encode("utf-8")).digest()
    return int.from_bytes(digest[:8], "little") | 1


def plan_workspace_topology(crate_count: int) -> dict:
    """Build deterministic multi-layer crate DAG plan with a controlled fanout cone."""
    if crate_count < 16:
        raise ValueError(f"crate_count must be >= 16, got {crate_count}")

    middle = crate_count - 6
    n_dom = max(4, middle // 3)
    n_svc = max(4, middle // 3)
    n_feat = middle - n_dom - n_svc
    if n_feat < 2:
        raise ValueError(f"invalid layer split for crate_count={crate_count}")

    fan_dom = max(1, min(n_dom - 1, n_dom // 2))
    fan_svc = max(1, min(n_svc - 1, n_svc // 2))
    fan_feat = max(1, min(n_feat - 1, n_feat // 3))

    dom_names = [f"ws-dom-{i:02d}" for i in range(n_dom)]
    svc_names = [f"ws-svc-{i:02d}" for i in range(n_svc)]
    feat_names = [f"ws-feat-{i:02d}" for i in range(n_feat)]

    deps: dict[str, list[str]] = {
        "ws-macros": [],
        "ws-build-info": [],
        "ws-core": ["ws-build-info"],
        "ws-fanout": ["ws-core"],
    }

    # Layer 1: domain crates. First `fan_dom` depend on ws-fanout; remaining do not.
    for i, name in enumerate(dom_names):
        d = ["ws-core"]
        if i < fan_dom:
            d.append("ws-fanout")
            if i > 0 and i % 3 != 0:
                d.append(dom_names[i - 1])
        else:
            local_idx = i - fan_dom
            if local_idx > 0 and local_idx % 3 != 0:
                d.append(dom_names[i - 1])
        deps[name] = d

    # Layer 2: service crates linked to 2-3 domain crates within the matching cone.
    for i, name in enumerate(svc_names):
        d = ["ws-core"]
        if i < fan_svc:
            pool = dom_names[:fan_dom]
            j = i
        else:
            pool = dom_names[fan_dom:]
            j = i - fan_svc
        for dep in (
            pool[j % len(pool)],
            pool[(j * 2 + 1) % len(pool)],
            pool[(j * 3 + 2) % len(pool)],
        ):
            if dep not in d:
                d.append(dep)
        deps[name] = d

    # Guarantee every domain crate is referenced by at least one service crate in its cone.
    for cone_doms, cone_svcs in (
        (dom_names[:fan_dom], svc_names[:fan_svc]),
        (dom_names[fan_dom:], svc_names[fan_svc:]),
    ):
        covered = {dep for s in cone_svcs for dep in deps[s]}
        for k, dom in enumerate(cone_doms):
            if dom not in covered:
                deps[cone_svcs[k % len(cone_svcs)]].append(dom)

    # Layer 3: feature crates linked to 2-3 service crates within the matching cone.
    for i, name in enumerate(feat_names):
        d: list[str] = []
        if i < fan_feat:
            pool = svc_names[:fan_svc]
            j = i
        else:
            pool = svc_names[fan_svc:]
            j = i - fan_feat
        for dep in (
            pool[j % len(pool)],
            pool[(j * 2 + 1) % len(pool)],
            pool[(j * 3 + 2) % len(pool)],
        ):
            if dep not in d:
                d.append(dep)
        deps[name] = d

    # Guarantee every service crate is referenced by at least one feature crate in its cone.
    for cone_svcs, cone_feats in (
        (svc_names[:fan_svc], feat_names[:fan_feat]),
        (svc_names[fan_svc:], feat_names[fan_feat:]),
    ):
        covered = {dep for f in cone_feats for dep in deps[f]}
        for k, svc in enumerate(cone_svcs):
            if svc not in covered:
                deps[cone_feats[k % len(cone_feats)]].append(svc)

    # Layer 4: codec (local + vendored proc-macro consumer) and leaf app.
    deps["ws-codec"] = ["ws-core", "ws-build-info", "ws-macros"]
    deps["ws-app"] = ["ws-core", "ws-build-info", "ws-fanout", "ws-codec", "ws-macros"] + list(
        feat_names
    )

    ordered = (
        ["ws-macros", "ws-build-info", "ws-core", "ws-fanout"]
        + dom_names
        + svc_names
        + feat_names
        + ["ws-codec", "ws-app"]
    )

    # Compute exact transitive dependents of ws-fanout.
    fanout_set = {"ws-fanout"}
    for name in ordered:
        if any(dep in fanout_set for dep in deps[name]):
            fanout_set.add(name)

    return {
        "ordered": ordered,
        "deps": deps,
        "dom_names": dom_names,
        "svc_names": svc_names,
        "feat_names": feat_names,
        "fanout_crates": sorted(fanout_set),
        "independent_crates": sorted(set(ordered) - fanout_set),
    }


def _render_module(crate_idx: int, mod_idx: int) -> str:
    salt = ((crate_idx + 1) * 0x10001 + (mod_idx + 1) * 0x45D9F3B) & 0xFFFFFFFF
    threshold = 17 + (mod_idx % 29)
    return (
        f"#[derive(Clone, Copy, Debug, PartialEq, Eq)]\n"
        f"pub enum Stage{mod_idx:02d} {{\n"
        f"    Idle(u64),\n"
        f"    Active(u64, u32),\n"
        f"    Settled(u64),\n"
        f"}}\n\n"
        f"#[derive(Clone, Copy, Debug)]\n"
        f"pub struct Bucket{mod_idx:02d} {{\n"
        f"    pub key: u64,\n"
        f"    pub weight: u32,\n"
        f"    pub state: Stage{mod_idx:02d},\n"
        f"}}\n\n"
        f"impl Bucket{mod_idx:02d} {{\n"
        f"    pub const SALT: u64 = 0x{salt:08x};\n\n"
        f"    pub const fn new(seed: u64) -> Self {{\n"
        f"        let k = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ Self::SALT;\n"
        f"        Self {{\n"
        f"            key: k,\n"
        f"            weight: {threshold},\n"
        f"            state: Stage{mod_idx:02d}::Idle(k.rotate_left({(mod_idx % 13) + 1})),\n"
        f"        }}\n"
        f"    }}\n\n"
        f"    pub fn advance(&mut self, rounds: u32) -> u64 {{\n"
        f"        let mut acc = self.key ^ (self.weight as u64);\n"
        f"        for step in 0..rounds {{\n"
        f"            acc = acc.wrapping_mul(0xbf58_476d_1ce4_e5b9) ^ ((step as u64) << 7) ^ Self::SALT;\n"
        f"            self.state = match self.state {{\n"
        f"                Stage{mod_idx:02d}::Idle(v) => Stage{mod_idx:02d}::Active(v ^ acc, step + 1),\n"
        f"                Stage{mod_idx:02d}::Active(v, n) => {{\n"
        f"                    if n >= 2 {{ Stage{mod_idx:02d}::Settled(v.wrapping_add(acc)) }}\n"
        f"                    else {{ Stage{mod_idx:02d}::Active(v.rotate_left(5) ^ acc, n + 1) }}\n"
        f"                }}\n"
        f"                Stage{mod_idx:02d}::Settled(v) => Stage{mod_idx:02d}::Settled(v ^ acc.rotate_right(3)),\n"
        f"            }};\n"
        f"        }}\n"
        f"        match self.state {{\n"
        f"            Stage{mod_idx:02d}::Idle(v) | Stage{mod_idx:02d}::Active(v, _) | Stage{mod_idx:02d}::Settled(v) => v ^ acc,\n"
        f"        }}\n"
        f"    }}\n"
        f"}}\n\n"
        f"pub fn evaluate(seed: u64) -> u64 {{\n"
        f"    let mut bucket = Bucket{mod_idx:02d}::new(seed);\n"
        f"    bucket.advance(3)\n"
        f"}}\n"
    )


def render_fanout_edit_target(tag: str) -> str:
    rev = fanout_rev_for_tag(tag)
    return (
        f"pub const FANOUT_REV: u64 = 0x{rev:016x};\n"
        f'pub const FANOUT_TAG: &str = "{tag}";\n\n'
        f"#[inline]\n"
        f"pub fn fanout_tag() -> &'static str {{\n"
        f"    FANOUT_TAG\n"
        f"}}\n\n"
        f"#[inline]\n"
        f"pub fn fanout_signature() -> u64 {{\n"
        f"    FANOUT_REV ^ 0x517c_c1b7_2722_0a95\n"
        f"}}\n"
    )


def render_leaf_edit_target(
    leaf_actual: str,
    leaf_expected: str,
    fanout_expected_tag: str,
    fanout_expected_rev: int,
) -> str:
    return (
        f'pub const LEAF_TAG: &str = "{leaf_actual}";\n'
        f'pub const EXPECTED_LEAF_TAG: &str = "{leaf_expected}";\n'
        f'pub const EXPECTED_FANOUT_TAG: &str = "{fanout_expected_tag}";\n'
        f"pub const EXPECTED_FANOUT_REV: u64 = 0x{fanout_expected_rev:016x};\n\n"
        f"pub fn leaf_token() -> &'static str {{\n"
        f"    LEAF_TAG\n"
        f"}}\n"
    )


def _bump_mtime(path: Path, prev_mtime_ns: int | None) -> None:
    if prev_mtime_ns is not None and path.stat().st_mtime_ns <= prev_mtime_ns:
        bumped = prev_mtime_ns + 1_000_000
        os.utime(path, ns=(bumped, bumped))


def write_text_fresh(path: Path, content: str) -> None:
    prev = path.stat().st_mtime_ns if path.exists() else None
    path.write_text(content, encoding="utf-8")
    _bump_mtime(path, prev)


def apply_leaf_edit(
    tree: Path,
    *,
    leaf_actual: str,
    leaf_expected: str,
    fanout_expected_tag: str,
) -> None:
    """Edit only ws-app/src/edit_target.rs (1 local crate dirty)."""
    target = tree / "crates/ws-app/src/edit_target.rs"
    write_text_fresh(
        target,
        render_leaf_edit_target(
            leaf_actual=leaf_actual,
            leaf_expected=leaf_expected,
            fanout_expected_tag=fanout_expected_tag,
            fanout_expected_rev=fanout_rev_for_tag(fanout_expected_tag),
        ),
    )


def apply_fanout_edit(
    tree: Path,
    *,
    fanout_actual_tag: str,
    fanout_expected_tag: str,
    leaf_tag: str,
) -> None:
    """Edit ws-fanout/src/edit_target.rs and update ws-app/src/edit_target.rs expectations."""
    fanout_file = tree / "crates/ws-fanout/src/edit_target.rs"
    write_text_fresh(fanout_file, render_fanout_edit_target(fanout_actual_tag))
    apply_leaf_edit(
        tree,
        leaf_actual=leaf_tag,
        leaf_expected=leaf_tag,
        fanout_expected_tag=fanout_expected_tag,
    )


def _write_module_set(src_dir: Path, crate_idx: int, modules_per_crate: int) -> tuple[str, str]:
    mod_decls = []
    mod_calls = []
    for m in range(modules_per_crate):
        mod_name = f"m{m:02d}"
        (src_dir / f"{mod_name}.rs").write_text(
            _render_module(crate_idx, m), encoding="utf-8"
        )
        mod_decls.append(f"pub mod {mod_name};")
        mod_calls.append(f"    acc = acc.wrapping_add({mod_name}::evaluate(acc ^ {m + 1}));")
    return "\n".join(mod_decls), "\n".join(mod_calls)


def generate_workspace_template(
    dest: Path,
    *,
    crate_count: int = 96,
    modules_per_crate: int = 26,
    initial_leaf_tag: str = "init-leaf",
    initial_fanout_tag: str = "init-fanout",
    revision_number: int = 42,
) -> dict:
    """Generate a deterministic multi-crate Cargo workspace using only cargo-external deps."""
    topo = plan_workspace_topology(crate_count)
    ordered = topo["ordered"]
    deps = topo["deps"]
    dest.mkdir(parents=True, exist_ok=True)
    crates_dir = dest / "crates"
    crates_dir.mkdir(exist_ok=True)

    # Root Cargo.toml
    members_toml = ",\n".join(f'    "crates/{name}"' for name in ordered)
    (dest / "Cargo.toml").write_text(
        f"[workspace]\nresolver = \"2\"\nmembers = [\n{members_toml}\n]\n",
        encoding="utf-8",
    )

    # 1. ws-macros (local proc-macro crate using stdlib proc_macro only)
    pm_dir = crates_dir / "ws-macros"
    (pm_dir / "src").mkdir(parents=True)
    (pm_dir / "Cargo.toml").write_text(
        '[package]\nname = "ws-macros"\nversion = "0.1.0"\nedition = "2021"\n\n'
        "[lib]\nproc-macro = true\n",
        encoding="utf-8",
    )
    (pm_dir / "src/util.rs").write_text(
        "pub fn extract_struct_name(stream: &str) -> String {\n"
        "    let mut prev_struct = false;\n"
        "    for tok in stream.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {\n"
        "        if tok.is_empty() { continue; }\n"
        "        if prev_struct { return tok.to_owned(); }\n"
        '        if tok == "struct" { prev_struct = true; }\n'
        "    }\n"
        '    "Unknown".to_owned()\n'
        "}\n",
        encoding="utf-8",
    )
    (pm_dir / "src/hash.rs").write_text(
        "pub fn fnv1a_64(bytes: &[u8]) -> u64 {\n"
        "    let mut h: u64 = 0xcbf2_9ce4_8422_2325;\n"
        "    for &b in bytes {\n"
        "        h ^= b as u64;\n"
        "        h = h.wrapping_mul(0x0100_0000_01b3);\n"
        "    }\n"
        "    h\n"
        "}\n",
        encoding="utf-8",
    )
    (pm_dir / "src/lib.rs").write_text(
        "extern crate proc_macro;\n"
        "mod hash;\n"
        "mod util;\n\n"
        "use proc_macro::TokenStream;\n\n"
        "#[proc_macro_derive(CatalogMeta)]\n"
        "pub fn derive_catalog_meta(input: TokenStream) -> TokenStream {\n"
        "    let src = input.to_string();\n"
        "    let name = util::extract_struct_name(&src);\n"
        "    let fp = hash::fnv1a_64(name.as_bytes());\n"
        "    let code = format!(\n"
        '        "impl {name} {{ pub const META_FINGERPRINT: u64 = 0x{fp:016x}; '
        'pub fn catalog_meta_tag(&self) -> &\'static str {{ \\"{name}\\" }} }}"\n'
        "    );\n"
        "    code.parse().expect(\"valid derive expansion\")\n"
        "}\n",
        encoding="utf-8",
    )

    # 2. ws-build-info (workspace crate with build.rs reading revision.txt)
    bi_dir = crates_dir / "ws-build-info"
    (bi_dir / "src").mkdir(parents=True)
    (bi_dir / "Cargo.toml").write_text(
        '[package]\nname = "ws-build-info"\nversion = "0.1.0"\nedition = "2021"\n',
        encoding="utf-8",
    )
    (bi_dir / "revision.txt").write_text(f"{revision_number}\n", encoding="utf-8")
    (bi_dir / "build.rs").write_text(
        "use std::{env, fs, path::PathBuf};\n\n"
        "fn main() {\n"
        '    println!("cargo:rerun-if-changed=revision.txt");\n'
        '    let revision: u32 = fs::read_to_string("revision.txt")\n'
        "        .unwrap()\n"
        "        .trim()\n"
        "        .parse()\n"
        "        .unwrap();\n"
        '    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());\n'
        '    fs::write(out.join("revision.rs"), format!("{revision}u32")).unwrap();\n'
        "}\n",
        encoding="utf-8",
    )
    decls, calls = _write_module_set(bi_dir / "src", 1, modules_per_crate)
    (bi_dir / "src/lib.rs").write_text(
        f"{decls}\n\n"
        "pub const CRATE_SIG: u64 = 0x0001_0001_0001_0001;\n\n"
        "pub fn workspace_revision() -> u32 {\n"
        '    include!(concat!(env!("OUT_DIR"), "/revision.rs"))\n'
        "}\n\n"
        "pub fn evaluate(seed: u64) -> u64 {\n"
        "    let mut acc = seed ^ (workspace_revision() as u64) ^ CRATE_SIG;\n"
        f"{calls}\n"
        "    acc\n"
        "}\n",
        encoding="utf-8",
    )

    # 3. ws-core (foundation library using ws-build-info + sha2)
    core_dir = crates_dir / "ws-core"
    (core_dir / "src").mkdir(parents=True)
    (core_dir / "Cargo.toml").write_text(
        '[package]\nname = "ws-core"\nversion = "0.1.0"\nedition = "2021"\n\n'
        "[dependencies]\n"
        'ws-build-info = { path = "../ws-build-info" }\n'
        'sha2 = "0.11.0"\n',
        encoding="utf-8",
    )
    decls, calls = _write_module_set(core_dir / "src", 2, modules_per_crate)
    (core_dir / "src/lib.rs").write_text(
        f"{decls}\n\n"
        "use sha2::{Digest, Sha256};\n\n"
        "pub const CRATE_SIG: u64 = ws_build_info::CRATE_SIG ^ 0x0002_0002_0002_0002;\n\n"
        "pub const fn mix64(a: u64, b: u64) -> u64 {\n"
        "    let mut x = a ^ b.wrapping_add(0x9e37_79b9_7f4a_7c15)\n"
        "        .wrapping_add(a << 6)\n"
        "        .wrapping_add(a >> 2);\n"
        "    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);\n"
        "    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);\n"
        "    x ^ (x >> 31)\n"
        "}\n\n"
        "pub fn sha256_hex(input: &str) -> String {\n"
        "    Sha256::digest(input.as_bytes())\n"
        "        .iter()\n"
        '        .map(|b| format!("{b:02x}"))\n'
        "        .collect()\n"
        "}\n\n"
        "pub fn evaluate(seed: u64) -> u64 {\n"
        "    let mut acc = mix64(seed, ws_build_info::evaluate(CRATE_SIG));\n"
        f"{calls}\n"
        "    acc\n"
        "}\n",
        encoding="utf-8",
    )

    # 4. ws-fanout (fanout edit hub using ws-core + regex)
    fan_dir = crates_dir / "ws-fanout"
    (fan_dir / "src").mkdir(parents=True)
    (fan_dir / "Cargo.toml").write_text(
        '[package]\nname = "ws-fanout"\nversion = "0.1.0"\nedition = "2021"\n\n'
        "[dependencies]\n"
        'ws-core = { path = "../ws-core" }\n'
        'regex = "1.12.3"\n',
        encoding="utf-8",
    )
    (fan_dir / "src/edit_target.rs").write_text(
        render_fanout_edit_target(initial_fanout_tag), encoding="utf-8"
    )
    decls, calls = _write_module_set(fan_dir / "src", 3, modules_per_crate)
    (fan_dir / "src/lib.rs").write_text(
        "pub mod edit_target;\n"
        f"{decls}\n\n"
        "pub use edit_target::{FANOUT_REV, FANOUT_TAG, fanout_signature, fanout_tag};\n"
        "use regex::Regex;\n\n"
        "pub const CRATE_SIG: u64 = ws_core::mix64(ws_core::CRATE_SIG, FANOUT_REV);\n\n"
        "pub fn validate_tag(tag: &str) -> bool {\n"
        '    Regex::new("^[a-z0-9._-]+$").unwrap().is_match(tag)\n'
        "}\n\n"
        "pub fn evaluate(seed: u64) -> u64 {\n"
        "    let mut acc = ws_core::mix64(seed, fanout_signature() ^ CRATE_SIG);\n"
        f"{calls}\n"
        "    acc\n"
        "}\n",
        encoding="utf-8",
    )

    # 5. Middle DAG crates (dom, svc, feat)
    middle_names = topo["dom_names"] + topo["svc_names"] + topo["feat_names"]
    for idx, name in enumerate(middle_names, start=4):
        cdir = crates_dir / name
        (cdir / "src").mkdir(parents=True)
        local_deps = deps[name]
        dep_lines = [f'{d} = {{ path = "../{d}" }}' for d in local_deps]
        if idx % 7 == 0:
            dep_lines.append('sha2 = "0.11.0"')
        elif idx % 11 == 0:
            dep_lines.append('regex = "1.12.3"')
        (cdir / "Cargo.toml").write_text(
            f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2021"\n\n'
            "[dependencies]\n"
            + "\n".join(dep_lines)
            + "\n",
            encoding="utf-8",
        )
        decls, calls = _write_module_set(cdir / "src", idx, modules_per_crate)
        # Const signature chains all upstream CRATE_SIG values so a fanout edit
        # changes .rmeta across the entire fanout cone.
        sig_expr = f"0x{(idx * 0x1010101 + 0x55AA) & 0xFFFFFFFF:016x}u64"
        for dep in local_deps:
            sig_expr = f"({sig_expr}).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ {_ident(dep)}::CRATE_SIG"
        dep_evals = "\n".join(
            f"    acc = acc.wrapping_add({_ident(dep)}::evaluate(acc ^ {d_i + 1}));"
            for d_i, dep in enumerate(local_deps)
        )
        (cdir / "src/lib.rs").write_text(
            f"{decls}\n\n"
            f"pub const CRATE_SIG: u64 = {sig_expr};\n\n"
            "pub fn evaluate(seed: u64) -> u64 {\n"
            "    let mut acc = seed ^ CRATE_SIG;\n"
            f"{dep_evals}\n"
            f"{calls}\n"
            "    acc\n"
            "}\n",
            encoding="utf-8",
        )

    # 6. ws-codec (exercises serde_derive + ws-macros + toml + serde_json + regex + sha2)
    codec_idx = 4 + len(middle_names)
    codec_dir = crates_dir / "ws-codec"
    (codec_dir / "src").mkdir(parents=True)
    (codec_dir / "Cargo.toml").write_text(
        '[package]\nname = "ws-codec"\nversion = "0.1.0"\nedition = "2021"\n\n'
        "[dependencies]\n"
        'ws-core = { path = "../ws-core" }\n'
        'ws-build-info = { path = "../ws-build-info" }\n'
        'ws-macros = { path = "../ws-macros" }\n'
        'regex = "1.12.3"\n'
        'serde = { version = "1.0.228", features = ["derive"] }\n'
        'serde_json = "1.0.150"\n'
        'sha2 = "0.11.0"\n'
        'toml = "0.8.23"\n',
        encoding="utf-8",
    )
    (codec_dir / "entry.toml").write_text('name = "anneal"\n', encoding="utf-8")
    decls, calls = _write_module_set(codec_dir / "src", codec_idx, modules_per_crate)
    (codec_dir / "src/lib.rs").write_text(
        f"{decls}\n\n"
        "use regex::Regex;\n"
        "use serde::{Deserialize, Serialize};\n"
        "use ws_macros::CatalogMeta;\n\n"
        "pub const CRATE_SIG: u64 = ws_core::CRATE_SIG ^ 0x00c0_dec0_0000_0001;\n\n"
        "#[derive(Deserialize, Serialize, CatalogMeta)]\n"
        "pub struct CodecEntry {\n"
        "    pub name: String,\n"
        "}\n\n"
        "pub fn codec_report() -> String {\n"
        "    let rev = ws_build_info::workspace_revision();\n"
        '    let entry: CodecEntry = toml::from_str(include_str!("../entry.toml")).unwrap();\n'
        '    assert!(Regex::new("^[a-z]+$").unwrap().is_match(&entry.name));\n'
        "    let digest = ws_core::sha256_hex(&entry.name);\n"
        '    format!("{rev}:{}:{}:{digest}", entry.catalog_meta_tag(), serde_json::to_string(&entry).unwrap())\n'
        "}\n\n"
        "pub fn evaluate(seed: u64) -> u64 {\n"
        "    let mut acc = ws_core::mix64(seed, CodecEntry::META_FINGERPRINT ^ CRATE_SIG);\n"
        f"{calls}\n"
        "    acc\n"
        "}\n",
        encoding="utf-8",
    )

    # 7. ws-app (leaf edit target + selected unit test package)
    app_idx = codec_idx + 1
    app_dir = crates_dir / "ws-app"
    (app_dir / "src").mkdir(parents=True)
    app_dep_lines = [
        'ws-core = { path = "../ws-core" }',
        'ws-build-info = { path = "../ws-build-info" }',
        'ws-fanout = { path = "../ws-fanout" }',
        'ws-codec = { path = "../ws-codec" }',
        'ws-macros = { path = "../ws-macros" }',
        'regex = "1.12.3"',
        'serde = { version = "1.0.228", features = ["derive"] }',
        'serde_json = "1.0.150"',
        'sha2 = "0.11.0"',
        'toml = "0.8.23"',
    ] + [f'{f} = {{ path = "../{f}" }}' for f in topo["feat_names"]]
    (app_dir / "Cargo.toml").write_text(
        '[package]\nname = "ws-app"\nversion = "0.1.0"\nedition = "2021"\n\n'
        "[dependencies]\n"
        + "\n".join(app_dep_lines)
        + "\n",
        encoding="utf-8",
    )
    (app_dir / "src/edit_target.rs").write_text(
        render_leaf_edit_target(
            leaf_actual=initial_leaf_tag,
            leaf_expected=initial_leaf_tag,
            fanout_expected_tag=initial_fanout_tag,
            fanout_expected_rev=fanout_rev_for_tag(initial_fanout_tag),
        ),
        encoding="utf-8",
    )
    decls, calls = _write_module_set(app_dir / "src", app_idx, modules_per_crate)
    feat_sig_expr = "ws_codec::CRATE_SIG ^ ws_fanout::CRATE_SIG"
    for f in topo["feat_names"]:
        feat_sig_expr = f"({feat_sig_expr}).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ {_ident(f)}::CRATE_SIG"
    feat_evals = "\n".join(
        f"    acc = acc.wrapping_add({_ident(f)}::evaluate(acc ^ {i + 1}));"
        for i, f in enumerate(topo["feat_names"])
    )
    expected_name_sha = hashlib.sha256(b"anneal").hexdigest()
    expected_codec = f'{revision_number}:CodecEntry:{{"name":"anneal"}}:{expected_name_sha}'
    (app_dir / "src/lib.rs").write_text(
        "pub mod edit_target;\n"
        f"{decls}\n\n"
        "use serde::{Deserialize, Serialize};\n"
        "use ws_macros::CatalogMeta;\n\n"
        f"pub const WORKSPACE_DAG_SIG: u64 = {feat_sig_expr};\n\n"
        "#[derive(Deserialize, Serialize, CatalogMeta)]\n"
        "pub struct AppVerdict {\n"
        "    pub leaf: String,\n"
        "    pub fanout: String,\n"
        "    pub dag_sig: u64,\n"
        "}\n\n"
        "pub fn summarize() -> AppVerdict {\n"
        "    let mut acc = ws_codec::evaluate(WORKSPACE_DAG_SIG ^ AppVerdict::META_FINGERPRINT);\n"
        f"{feat_evals}\n"
        f"{calls}\n"
        "    AppVerdict {\n"
        "        leaf: edit_target::leaf_token().to_owned(),\n"
        "        fanout: ws_fanout::fanout_tag().to_owned(),\n"
        "        dag_sig: acc ^ WORKSPACE_DAG_SIG,\n"
        "    }\n"
        "}\n\n"
        "#[cfg(test)]\n"
        "mod tests {\n"
        "    use super::*;\n\n"
        "    #[test]\n"
        "    fn changed() {\n"
        f'        assert_eq!(ws_codec::codec_report(), r#"{expected_codec}"#);\n'
        "        assert!(ws_fanout::validate_tag(ws_fanout::fanout_tag()));\n"
        "        let verdict = summarize();\n"
        '        assert_eq!(verdict.catalog_meta_tag(), "AppVerdict");\n'
        "        assert_ne!(verdict.dag_sig, 0);\n"
        "        assert_eq!(verdict.leaf, edit_target::EXPECTED_LEAF_TAG);\n"
        "        assert_eq!(verdict.fanout, edit_target::EXPECTED_FANOUT_TAG);\n"
        "        assert_eq!(ws_fanout::FANOUT_REV, edit_target::EXPECTED_FANOUT_REV);\n"
        "        let encoded = serde_json::to_string(&verdict).unwrap();\n"
        "        assert!(encoded.contains(edit_target::EXPECTED_LEAF_TAG));\n"
        "    }\n"
        "}\n",
        encoding="utf-8",
    )

    rust_files = sum(1 for p in crates_dir.rglob("*.rs") if p.is_file())
    return {
        "local_crates": len(ordered),
        "fanout_crates": len(topo["fanout_crates"]),
        "independent_crates": len(topo["independent_crates"]),
        "modules_per_crate": modules_per_crate,
        "rust_files": rust_files,
        "proc_macro_crates": 1,
        "build_script_crates": 1,
        "topology": topo,
    }


def generate_offline_lockfile(
    workspace_dir: Path,
    cargo_home: Path,
    base_env: dict[str, str],
    reference_lock: Path = CARGO_EXTERNAL_LOCK,
) -> dict:
    """Generate Cargo.lock offline and verify exact registry match with cargo-external."""
    env = dict(base_env, CARGO_HOME=str(cargo_home))
    run_cmd(workspace_dir, ["cargo", "generate-lockfile", "--offline"], env)
    gen_lock = workspace_dir / "Cargo.lock"
    if not gen_lock.is_file():
        raise RuntimeError(f"cargo generate-lockfile did not create {gen_lock}")

    expected_pkgs = registry_packages_from_lock(reference_lock)
    actual_pkgs = registry_packages_from_lock(gen_lock)
    if actual_pkgs != expected_pkgs:
        expected_set = set(expected_pkgs)
        actual_set = set(actual_pkgs)
        raise RuntimeError(
            "generated Cargo.lock registry packages drifted from cargo-external: "
            f"extra={sorted(actual_set - expected_set)}, "
            f"missing={sorted(expected_set - actual_set)}"
        )
    return {
        "registry_crates": len(actual_pkgs),
        "lock_matches_cargo_external": True,
    }


def build_file_content(mode: str) -> str:
    if mode == "standard":
        return 'cargo_workspace(name="ws", vendor_proc_macro_inputs=[])\n'
    if mode == "dependencies":
        return (
            'cargo_workspace(name="ws", vendor_proc_macro_inputs=[], '
            "reuse_test_dependencies=True)\n"
        )
    raise ValueError(f"no BUILD file for mode {mode!r}")


def prepare_worktrees(
    template_dir: Path,
    mode_root: Path,
    names: list[str],
    mode: str,
    env: dict[str, str],
) -> list[Path]:
    """Create isolated Git worktrees populated from the locked workspace template."""
    mode_root.mkdir(parents=True, exist_ok=True)
    repo = mode_root / "repo.git"
    run_cmd(mode_root, ["git", "init", "--bare", "--quiet", str(repo)], env)
    trees: list[Path] = []
    for name in names:
        tree = mode_root / name
        run_cmd(repo, ["git", "worktree", "add", "--orphan", "--quiet", str(tree)], env)
        shutil.copytree(
            template_dir,
            tree,
            dirs_exist_ok=True,
            ignore=shutil.ignore_patterns("target", ".anneal"),
        )
        if mode in ("standard", "dependencies"):
            (tree / "BUILD").write_text(build_file_content(mode), encoding="utf-8")
        trees.append(tree)
    return trees


def run_cmd(
    cwd: Path,
    args: list[str],
    env: dict[str, str],
    *,
    allow_failure: bool = False,
    timeout: int = 900,
) -> tuple[str, str, int]:
    res = subprocess.run(
        args, cwd=cwd, env=env, text=True, capture_output=True, check=False, timeout=timeout
    )
    if res.returncode and not allow_failure:
        raise RuntimeError(
            f"{args} failed ({res.returncode}):\n"
            f"STDOUT:\n{res.stdout[-2500:]}\nSTDERR:\n{res.stderr[-2500:]}"
        )
    return res.stdout, res.stderr, res.returncode


def verify_and_parse(
    mode: str,
    stdout: str,
    stderr: str,
    *,
    returncode: int = 0,
    expected_outcome: str = "pass",
    expected_tokens: tuple[str, ...] = (),
    forbidden_tokens: tuple[str, ...] = (),
    expected_compiled_crates: tuple[str, ...] = (),
    min_compiled_units: int | None = None,
    expected_anneal_state: str | None = None,
    require_vendor_test_hits: bool = False,
) -> dict:
    """Validate execution verdict, fresh compilation, and extract sanitized telemetry."""
    if expected_outcome not in ("pass", "fail"):
        raise ValueError(f"unsupported expected_outcome: {expected_outcome!r}")

    if mode == "cargo":
        compiled_crates = [
            line.lstrip().split()[1]
            for line in stderr.splitlines()
            if line.lstrip().startswith("Compiling ") and len(line.lstrip().split()) >= 2
        ]
        compiled_units = len(compiled_crates)
        if expected_outcome == "pass":
            if (
                returncode != 0
                or "running 1 test" not in stdout
                or "test tests::changed ... ok" not in stdout
                or "test result: ok. 1 passed; 0 failed;" not in stdout
            ):
                raise RuntimeError(
                    f"cargo did not pass `tests::changed` (rc={returncode}):\n"
                    f"{stdout[-2000:]}\n{stderr[-2000:]}"
                )
        else:
            if (
                returncode == 0
                or "running 1 test" not in stdout
                or "test tests::changed ... FAILED" not in stdout
                or "test result: FAILED. 0 passed; 1 failed;" not in stdout
            ):
                raise RuntimeError(
                    f"cargo did not fail `tests::changed` as expected (rc={returncode}):\n"
                    f"{stdout[-2000:]}\n{stderr[-2000:]}"
                )
            for tok in expected_tokens:
                if tok not in stdout:
                    raise RuntimeError(
                        f"cargo failure missing expected token {tok!r}:\n{stdout[-2000:]}"
                    )
            for tok in forbidden_tokens:
                if tok and tok in stdout:
                    raise RuntimeError(
                        f"cargo cross-contamination: found sibling token {tok!r}"
                    )
        for crate in expected_compiled_crates:
            if crate not in compiled_crates:
                raise RuntimeError(
                    f"cargo did not compile expected crate {crate!r}; saw {compiled_crates[:20]}"
                )
        if min_compiled_units is not None and compiled_units < min_compiled_units:
            raise RuntimeError(
                f"cargo compiled only {compiled_units} units, expected >= {min_compiled_units}"
            )
        row: dict = {
            "expected_outcome": expected_outcome,
            "observed_outcome": expected_outcome,
            "compiled_units": compiled_units,
            "result_verified": True,
        }
        if expected_outcome == "fail" and expected_tokens:
            row["verified_tokens"] = list(expected_tokens)
        return row

    # Anneal mode (`standard` or `dependencies`)
    try:
        report = json.loads(stdout)
    except json.JSONDecodeError as exc:
        raise RuntimeError(
            f"anneal emitted invalid JSON (rc={returncode}): {exc}\n"
            f"{stdout[-1500:]}\n{stderr[-1500:]}"
        ) from exc

    actions = report.get("actions") or []
    tests = [a for a in actions if a.get("test_exit") is not None]
    summary = report.get("summary") or {}

    if expected_outcome == "pass":
        if (
            returncode != 0
            or not report.get("ok")
            or len(tests) != 1
            or tests[0].get("test_exit") != 0
            or tests[0].get("cache") != "none"
        ):
            raise RuntimeError(
                f"anneal did not execute and pass `tests::changed` (rc={returncode}): {report}"
            )
        verified_tokens: list[str] = []
    else:
        if (
            returncode == 0
            or report.get("ok")
            or len(tests) != 1
            or tests[0].get("code") != "test_failed"
            or not tests[0].get("test_exit")
            or tests[0].get("cache") != "none"
        ):
            raise RuntimeError(
                f"anneal did not execute and fail `tests::changed` (rc={returncode}): {report}"
            )
        failed_names = {
            c.get("name") for c in (tests[0].get("failed_cases") or []) if isinstance(c, dict)
        }
        message = tests[0].get("message") or ""
        if "tests::changed" not in failed_names and "test tests::changed ... FAILED" not in message:
            raise RuntimeError(
                f"anneal failure did not report `tests::changed`: {tests[0]}"
            )
        for tok in expected_tokens:
            if tok not in message:
                raise RuntimeError(
                    f"anneal failure missing expected token {tok!r}:\n{message[-2000:]}"
                )
        for tok in forbidden_tokens:
            if tok and tok in message:
                raise RuntimeError(
                    f"anneal cross-contamination: found sibling token {tok!r}"
                )
        verified_tokens = list(expected_tokens)

    rustc = dict(report.get("rustc") or {})
    if not rustc or rustc.get("hits") is None:
        raise RuntimeError("missing rustc telemetry in anneal JSON report")

    cargo_test = tests[0].get("cargo_test")
    if not isinstance(cargo_test, dict):
        raise RuntimeError("missing actions[].cargo_test phase telemetry (-v --json required)")

    if expected_anneal_state and cargo_test.get("state") != expected_anneal_state:
        raise RuntimeError(
            f"expected cargo_test.state={expected_anneal_state!r}, got {cargo_test.get('state')!r}"
        )
    if require_vendor_test_hits and not rustc.get("vendor_test_hits"):
        raise RuntimeError(f"expected vendor_test_hits > 0 in standard mode, got {rustc}")

    row = {
        "expected_outcome": expected_outcome,
        "observed_outcome": expected_outcome,
        "result_verified": True,
        "executed": sum(a.get("cache") == "none" for a in actions),
        "action_local_hits": int(
            summary.get("local_hits", sum(a.get("cache") == "local" for a in actions))
        ),
        "hits": int(rustc.get("hits", 0)),
        "misses": int(rustc.get("misses", 0)),
        "vendor_test_hits": int(rustc.get("vendor_test_hits", 0)),
        "workspace_test_hits": int(rustc.get("workspace_test_hits", 0)),
        "stores": int(rustc.get("stores", 0)),
        "peer_reuses": int(rustc.get("peer_reuses", 0)),
        "copied_bytes": int(rustc.get("copied_bytes", 0)),
        "reused_bytes": int(rustc.get("reused_bytes", 0)),
        "shared_bytes": int(rustc.get("shared_bytes", 0)),
        "cargo_test": {
            k: cargo_test[k]
            for k in (
                "state",
                "direct",
                "materialize_ms",
                "compile_ms",
                "checkpoint_ms",
                "test_ms",
                "teardown_ms",
                "total_ms",
            )
            if k in cargo_test
        },
    }
    if verified_tokens:
        row["verified_tokens"] = verified_tokens
    return row


def compute_fairness(jobs: list[dict]) -> dict:
    times = [float(j["seconds"]) for j in jobs]
    ordered = sorted(times)
    min_s = ordered[0]
    max_s = ordered[-1]
    mean_s = statistics.fmean(times)
    median_s = statistics.median(ordered)
    p95_s = percentile(ordered, 95.0)
    stddev_s = statistics.pstdev(times) if len(times) > 1 else 0.0
    sum_sq = sum(t * t for t in times)
    jain = ((sum(times) ** 2) / (len(times) * sum_sq)) if sum_sq > 0 else 1.0
    return {
        "min_s": round(min_s, 3),
        "mean_s": round(mean_s, 3),
        "median_s": round(median_s, 3),
        "p95_s": round(p95_s, 3),
        "max_s": round(max_s, 3),
        "spread_s": round(max_s - min_s, 3),
        "stddev_s": round(stddev_s, 3),
        "jain_index": round(jain, 4),
    }


def measure_dir_footprint(paths: list[Path]) -> dict:
    logical_bytes = 0
    unique_inode_bytes = 0
    allocated_bytes = 0
    file_count = 0
    seen_inodes: set[tuple[int, int]] = set()

    def walk(directory: Path) -> None:
        nonlocal logical_bytes, unique_inode_bytes, allocated_bytes, file_count
        try:
            entries = list(os.scandir(directory))
        except OSError:
            return
        for entry in entries:
            try:
                if entry.is_symlink():
                    continue
                if entry.is_dir(follow_symlinks=False):
                    walk(Path(entry.path))
                elif entry.is_file(follow_symlinks=False):
                    st = entry.stat(follow_symlinks=False)
                    file_count += 1
                    logical_bytes += st.st_size
                    ino_key = (st.st_dev, st.st_ino)
                    if ino_key not in seen_inodes:
                        seen_inodes.add(ino_key)
                        unique_inode_bytes += st.st_size
                        allocated_bytes += getattr(st, "st_blocks", 0) * 512
            except OSError:
                continue

    for path in paths:
        if path.is_dir():
            walk(path)
    return {
        "logical_bytes": logical_bytes,
        "unique_inode_bytes": unique_inode_bytes,
        "allocated_bytes": allocated_bytes,
        "file_count": file_count,
    }


def measure_mode_footprint(mode: str, mode_dir: Path, trees: list[Path]) -> dict:
    cargo_home = measure_dir_footprint([mode_dir / "cargo-home"])
    if mode == "cargo":
        worktrees = measure_dir_footprint([t / "target" for t in trees])
        store = {"logical_bytes": 0, "unique_inode_bytes": 0, "allocated_bytes": 0, "file_count": 0}
    else:
        worktrees = measure_dir_footprint([t / ".anneal" for t in trees])
        store = measure_dir_footprint([mode_dir / "anneal-store"])
    total_logical = (
        worktrees["logical_bytes"] + store["logical_bytes"] + cargo_home["logical_bytes"]
    )
    total_allocated = (
        worktrees["allocated_bytes"] + store["allocated_bytes"] + cargo_home["allocated_bytes"]
    )
    return {
        "worktrees_state_mib": round(worktrees["logical_bytes"] / (1024 * 1024), 2),
        "shared_store_mib": round(store["logical_bytes"] / (1024 * 1024), 2),
        "cargo_home_mib": round(cargo_home["logical_bytes"] / (1024 * 1024), 2),
        "total_mib": round(total_logical / (1024 * 1024), 2),
        "total_allocated_mib": round(total_allocated / (1024 * 1024), 2),
        "caveats": FOOTPRINT_CAVEATS,
    }


def run_batch(
    mode: str,
    trees: list[Path],
    cmd: list[str],
    env_for_tree,
    *,
    expected_outcomes: dict[str, str] | None = None,
    revisions: dict[str, str] | None = None,
    expected_tokens_by_agent: dict[str, tuple[str, ...]] | None = None,
    forbidden_tokens_by_agent: dict[str, tuple[str, ...]] | None = None,
    expected_compiled_crates: tuple[str, ...] = (),
    min_compiled_units: int | None = None,
    expected_anneal_state: str | None = None,
    require_vendor_test_hits: bool = False,
) -> dict:
    started_at = [0.0]

    def on_release() -> None:
        started_at[0] = time.monotonic()

    barrier = threading.Barrier(len(trees), action=on_release)

    def worker(tree: Path) -> dict:
        agent = tree.name
        expected_outcome = (expected_outcomes or {}).get(agent, "pass")
        expected_toks = (expected_tokens_by_agent or {}).get(agent, ())
        forbidden_toks = (forbidden_tokens_by_agent or {}).get(agent, ())
        barrier.wait(timeout=60)
        t0 = time.monotonic()
        stdout, stderr, rc = run_cmd(
            tree, cmd, env_for_tree(tree), allow_failure=(expected_outcome == "fail")
        )
        t1 = time.monotonic()
        row = {
            "agent": agent,
            "seconds": round(t1 - t0, 3),
            "start": t0,
            "end": t1,
        }
        if revisions and agent in revisions:
            row["revision"] = revisions[agent]
        row.update(
            verify_and_parse(
                mode,
                stdout,
                stderr,
                returncode=rc,
                expected_outcome=expected_outcome,
                expected_tokens=expected_toks,
                forbidden_tokens=forbidden_toks,
                expected_compiled_crates=expected_compiled_crates,
                min_compiled_units=min_compiled_units,
                expected_anneal_state=expected_anneal_state,
                require_vendor_test_hits=require_vendor_test_hits,
            )
        )
        return row

    before_children = resource.getrusage(resource.RUSAGE_CHILDREN)
    before_self = resource.getrusage(resource.RUSAGE_SELF)
    with ThreadPoolExecutor(max_workers=len(trees)) as pool:
        pending = [pool.submit(worker, tree) for tree in trees]
        jobs = [f.result() for f in pending]
    after_children = resource.getrusage(resource.RUSAGE_CHILDREN)
    after_self = resource.getrusage(resource.RUSAGE_SELF)

    batch_start = started_at[0]
    ends = []
    for job in jobs:
        j_start = job.pop("start")
        j_end = job.pop("end")
        ends.append(j_end)
        job["start_offset_s"] = round(max(0.0, j_start - batch_start), 4)
        job["finish_offset_s"] = round(max(0.0, j_end - batch_start), 4)
    rank_order = sorted(
        range(len(jobs)), key=lambda idx: (jobs[idx]["finish_offset_s"], jobs[idx]["agent"])
    )
    for rank, idx in enumerate(rank_order, 1):
        jobs[idx]["finish_rank"] = rank

    wall_s = max(ends) - batch_start
    fairness = compute_fairness(jobs)
    cpu_user = after_children.ru_utime - before_children.ru_utime
    cpu_sys = after_children.ru_stime - before_children.ru_stime
    cpu_children = cpu_user + cpu_sys
    cpu_harness = (after_self.ru_utime - before_self.ru_utime) + (
        after_self.ru_stime - before_self.ru_stime
    )

    if mode == "cargo":
        rustc_hits = None
        rustc_misses = None
        rustc_vendor_test_hits = None
        compiled_units_total = sum(int(j.get("compiled_units", 0)) for j in jobs)
    else:
        rustc_hits = sum(int(j.get("hits", 0)) for j in jobs)
        rustc_misses = sum(int(j.get("misses", 0)) for j in jobs)
        rustc_vendor_test_hits = sum(int(j.get("vendor_test_hits", 0)) for j in jobs)
        compiled_units_total = None

    return {
        "wall_s": round(wall_s, 3),
        "first_s": fairness["min_s"],
        "median_s": fairness["median_s"],
        "p95_s": fairness["p95_s"],
        "last_s": fairness["max_s"],
        "fairness": fairness,
        "cpu_children_user_s": round(cpu_user, 4),
        "cpu_children_sys_s": round(cpu_sys, 4),
        "cpu_children_s": round(cpu_children, 4),
        "cpu_harness_s": round(cpu_harness, 4),
        "host_loadavg_1m": _host_loadavg_1m(),
        "compiled_units_total": compiled_units_total,
        "rustc_hits": rustc_hits,
        "rustc_misses": rustc_misses,
        "rustc_vendor_test_hits": rustc_vendor_test_hits,
        "jobs": jobs,
    }


def sanitize_record(record: dict) -> dict:
    """Assert no absolute host home/temp paths leaked into a serialized record."""
    raw = json.dumps(record)
    home = str(Path.home())
    for forbidden in (home, "/Users/", "/private/var/folders/"):
        if forbidden and forbidden in raw:
            raise RuntimeError(f"unsanitized path fragment {forbidden!r} found in JSONL record")
    return record


def format_summary_table(records: list[dict]) -> str:
    """Render a compact summary of median wall, CPU, and Anneal phases."""
    edit_rows = [r for r in records if r.get("phase") == "edit"]
    if not edit_rows:
        return ""
    grouped: dict[tuple[str, str], list[dict]] = {}
    for r in edit_rows:
        grouped.setdefault((r["scenario"], r["mode"]), []).append(r)

    lines = [
        "",
        "Scenario | Mode         | Rounds | Med Wall (s) | Med CPU (s) | Hits/Misses (or Units) | Phases ms (mat/comp/chk/test/tear)",
        "---------+--------------+--------+--------------+-------------+------------------------+-----------------------------------",
    ]
    for scenario in VALID_SCENARIOS:
        for mode in VALID_MODES:
            rows = grouped.get((scenario, mode))
            if not rows:
                continue
            med_wall = statistics.median(r["wall_s"] for r in rows)
            med_cpu = statistics.median(r["cpu_children_s"] for r in rows)
            if mode == "cargo":
                med_units = int(statistics.median(r["compiled_units_total"] for r in rows))
                work_col = f"{med_units} compiled"
                phase_col = "-"
            else:
                med_hits = int(statistics.median(r["rustc_hits"] for r in rows))
                med_misses = int(statistics.median(r["rustc_misses"] for r in rows))
                work_col = f"{med_hits}/{med_misses}"
                phases = [j["cargo_test"] for r in rows for j in r["jobs"] if "cargo_test" in j]
                if phases:
                    p_str = "/".join(
                        str(int(round(statistics.median(p[k] for p in phases))))
                        for k in ("materialize_ms", "compile_ms", "checkpoint_ms", "test_ms", "teardown_ms")
                    )
                    phase_col = p_str
                else:
                    phase_col = "-"
            lines.append(
                f"{scenario:<8} | {mode:<12} | {len(rows):>6} | {med_wall:>12.3f} | "
                f"{med_cpu:>11.2f} | {work_col:<22} | {phase_col}"
            )
    return "\n".join(lines)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument(
        "binary",
        nargs="?",
        type=Path,
        default=DEFAULT_BINARY,
        help=f"Path to the Anneal binary (default: {DEFAULT_BINARY.relative_to(ROOT)})",
    )
    parser.add_argument(
        "--modes",
        type=parse_modes,
        default=list(VALID_MODES),
        help="Comma-separated modes: cargo,standard,dependencies (default: all three)",
    )
    parser.add_argument(
        "--scenarios",
        type=parse_scenarios,
        default=list(VALID_SCENARIOS),
        help="Comma-separated edit scenarios: leaf,fanout (default: leaf,fanout)",
    )
    parser.add_argument(
        "--crates",
        type=int,
        default=96,
        help="Total local workspace crates in DAG (default: 96, min: 16)",
    )
    parser.add_argument(
        "--modules-per-crate",
        type=int,
        default=26,
        help="Number of real Rust submodules per non-macro crate (default: 26)",
    )
    parser.add_argument(
        "--agents",
        type=int,
        choices=range(1, len(AGENT_NAMES) + 1),
        default=1,
        help="Concurrent Git worktrees per mode (default: 1)",
    )
    parser.add_argument(
        "--rounds",
        type=int,
        default=3,
        help="Matched timed edit rounds per scenario (default: 3)",
    )
    parser.add_argument(
        "--machine-jobs",
        type=int,
        default=8,
        help="Anneal --machine-jobs limit (default: 8 to respect shared host)",
    )
    parser.add_argument(
        "--cargo-jobs",
        type=int,
        default=None,
        help="Optional CARGO_BUILD_JOBS cap for native Cargo (default: unset / native)",
    )
    parser.add_argument(
        "--cargo-cache",
        type=Path,
        help="Local CARGO_HOME cache to seed from (default: ambient CARGO_HOME or ~/.cargo)",
    )
    parser.add_argument(
        "--scratch-dir",
        type=Path,
        default=ROOT / "target/large-edits",
        help="Parent directory for disposable benchmark scratch (default: target/large-edits)",
    )
    parser.add_argument(
        "--max-scratch-gib",
        type=float,
        default=5.0,
        help="Warn when scratch footprint exceeds this many GiB (default: 5.0)",
    )
    parser.add_argument(
        "--skip-fail-recovery",
        action="store_true",
        help="Skip the post-benchmark failing-edit + recovery verification rounds",
    )
    parser.add_argument(
        "--keep-prime-records",
        action="store_true",
        help="Also emit JSONL records for initial priming batches",
    )
    parser.add_argument(
        "--label",
        type=str,
        default=None,
        help="Variant label recorded in JSONL rows (default: derived from binary parent/name)",
    )
    parser.add_argument(
        "--output",
        type=Path,
        help="Write sanitized JSONL records to this file instead of stdout",
    )
    parser.add_argument(
        "--append",
        action="store_true",
        help="Append to --output instead of overwriting",
    )
    return parser


def main(argv: list[str] | None = None) -> None:
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.crates < 16:
        parser.error("--crates must be >= 16")
    if args.modules_per_crate < 1:
        parser.error("--modules-per-crate must be >= 1")
    if args.rounds < 1:
        parser.error("--rounds must be >= 1")
    if args.machine_jobs < 1:
        parser.error("--machine-jobs must be >= 1")
    if args.cargo_jobs is not None and args.cargo_jobs < 1:
        parser.error("--cargo-jobs must be >= 1")

    needs_anneal = any(m != "cargo" for m in args.modes)
    binary = args.binary.resolve()
    variant_label = args.label or (
        f"{binary.parent.name}-{binary.name}" if needs_anneal else "cargo-only"
    )
    binary_sha = None
    wrapper_sha = None
    if needs_anneal:
        if not binary.is_file():
            parser.error(f"anneal binary not found: {binary}")
        wrapper = binary.with_name("anneal-rustc-wrapper")
        if not wrapper.is_file():
            parser.error(f"matching sibling anneal-rustc-wrapper not found next to {binary}")
        binary_sha = sha256_file(binary)
        wrapper_sha = sha256_file(wrapper)

    source_cargo_home = (
        args.cargo_cache.resolve()
        if args.cargo_cache
        else Path(os.environ.get("CARGO_HOME") or (Path.home() / ".cargo")).resolve()
    )

    base_env = clean_env()
    os.environ.clear()
    os.environ.update(base_env)

    names = list(AGENT_NAMES[: args.agents])
    cargo_cmd = [
        "cargo",
        "test",
        "--offline",
        "--locked",
        "--package",
        "ws-app",
        "--lib",
        "--",
        "tests::changed",
        "--exact",
    ]
    anneal_cmd = [
        str(binary),
        "test",
        "//:ws[test:unit:ws-app]",
        "--case",
        "tests::changed",
        "--json",
        "-v",
        "--exec-mode",
        "incremental",
        "--incremental-tests",
        "true",
        "--reuse-vendor",
        "true",
        "--machine-jobs",
        str(args.machine_jobs),
    ]
    if not base_env.get("ANNEAL_TOOLCHAIN_MANIFEST"):
        anneal_cmd.append("--host-toolchains")

    scratch_parent = args.scratch_dir.resolve()
    scratch_parent.mkdir(parents=True, exist_ok=True)
    emitted: list[dict] = []

    with contextlib.ExitStack() as stack:
        out_fh = None
        if args.output:
            out_path = args.output.resolve()
            out_path.parent.mkdir(parents=True, exist_ok=True)
            out_fh = stack.enter_context(
                out_path.open("a" if args.append else "w", encoding="utf-8")
            )

        def emit(record: dict) -> None:
            clean = sanitize_record(record)
            emitted.append(clean)
            line = json.dumps(clean, separators=(",", ":"))
            if out_fh is not None:
                out_fh.write(line + "\n")
                out_fh.flush()
            else:
                print(line, flush=True)

        tmp = Path(
            stack.enter_context(
                tempfile.TemporaryDirectory(prefix="run-", dir=scratch_parent)
            )
        )

        # 1. Seed a temporary CARGO_HOME to lock the generated workspace offline & audit crates.
        template_cargo_home = tmp / "template-cargo-home"
        template_seed = seed_cargo_home(
            CARGO_EXTERNAL_LOCK, source_cargo_home, template_cargo_home
        )
        if not template_seed["cargo_offline_ready"]:
            raise RuntimeError(
                f"offline cargo seeding incomplete from local cache: {template_seed}"
            )
        audit = audit_registry_crates(
            CARGO_EXTERNAL_LOCK, template_cargo_home, template_seed["index_dir"]
        )
        if "dependencies" in args.modes and not audit["safe_for_empty_vendor_macro_inputs"]:
            raise RuntimeError(
                f"registry audit failed for reuse_test_dependencies=True: {audit}"
            )

        # 2. Generate deterministic workspace template and offline Cargo.lock.
        template_dir = tmp / "template-ws"
        ws_info = generate_workspace_template(
            template_dir,
            crate_count=args.crates,
            modules_per_crate=args.modules_per_crate,
        )
        lock_info = generate_offline_lockfile(
            template_dir, template_cargo_home, base_env, CARGO_EXTERNAL_LOCK
        )
        shutil.rmtree(template_cargo_home)

        ws_meta = {
            "local_crates": ws_info["local_crates"],
            "registry_crates": lock_info["registry_crates"],
            "fanout_crates": ws_info["fanout_crates"],
            "independent_crates": ws_info["independent_crates"],
            "modules_per_crate": ws_info["modules_per_crate"],
            "rust_files": ws_info["rust_files"],
            "proc_macro_crates": ws_info["proc_macro_crates"],
            "build_script_crates": ws_info["build_script_crates"],
        }
        print(
            f"[setup] local_crates={ws_meta['local_crates']} "
            f"registry_crates={ws_meta['registry_crates']} "
            f"fanout_crates={ws_meta['fanout_crates']} "
            f"rust_files={ws_meta['rust_files']} "
            f"audit_ok={audit['safe_for_empty_vendor_macro_inputs']}",
            file=sys.stderr,
            flush=True,
        )

        # 3. Prepare per-mode isolated worktrees, CARGO_HOME, and Anneal stores.
        trees_by_mode: dict[str, list[Path]] = {}
        mode_dirs: dict[str, Path] = {}
        env_makers: dict[str, object] = {}
        cmds = {
            "cargo": cargo_cmd,
            "standard": anneal_cmd,
            "dependencies": anneal_cmd,
        }
        current_fanout_tag: dict[str, dict[str, str]] = {}
        current_leaf_tag: dict[str, dict[str, str]] = {}

        for mode in args.modes:
            mdir = tmp / f"mode-{mode}"
            mdir.mkdir()
            mode_dirs[mode] = mdir
            seed_info = seed_cargo_home(
                template_dir / "Cargo.lock", source_cargo_home, mdir / "cargo-home"
            )
            if mode == "cargo" and not seed_info["cargo_offline_ready"]:
                raise RuntimeError(f"offline cargo seeding incomplete: {seed_info}")
            if mode != "cargo" and not seed_info["anneal_offline_ready"]:
                raise RuntimeError(f"offline anneal seeding incomplete: {seed_info}")

            trees = prepare_worktrees(template_dir, mdir / "trees", names, mode, base_env)
            trees_by_mode[mode] = trees
            current_fanout_tag[mode] = {}
            current_leaf_tag[mode] = {}
            for tree in trees:
                ftag = f"prime-fan-{tree.name}"
                ltag = f"prime-leaf-{tree.name}"
                current_fanout_tag[mode][tree.name] = ftag
                current_leaf_tag[mode][tree.name] = ltag
                apply_fanout_edit(
                    tree,
                    fanout_actual_tag=ftag,
                    fanout_expected_tag=ftag,
                    leaf_tag=ltag,
                )

            def make_env_fn(m: str, d: Path):
                shared = dict(
                    base_env,
                    XDG_CONFIG_HOME=str(d / "xdg-config"),
                    XDG_CACHE_HOME=str(d / "xdg-cache"),
                    CARGO_HOME=str(d / "cargo-home"),
                )
                if m == "cargo":
                    shared["CARGO_INCREMENTAL"] = "1"
                    if args.cargo_jobs is not None:
                        shared["CARGO_BUILD_JOBS"] = str(args.cargo_jobs)
                    return lambda tree: dict(shared, CARGO_TARGET_DIR=str(tree / "target"))
                shared["ANNEAL_STORE_DIR"] = str(d / "anneal-store")
                return lambda _tree: shared

            env_makers[mode] = make_env_fn(mode, mdir)

        shutil.rmtree(template_dir)

        def base_record(
            mode: str,
            phase: str,
            scenario: str,
            round_idx: int | None,
            order_idx: int | None,
        ) -> dict:
            return {
                "schema_version": SCHEMA_VERSION,
                "variant": variant_label,
                "binary_sha256": binary_sha if mode != "cargo" else None,
                "wrapper_sha256": wrapper_sha if mode != "cargo" else None,
                "mode": mode,
                "tool": "cargo" if mode == "cargo" else "anneal",
                "reuse_test_dependencies": (mode == "dependencies") if mode != "cargo" else None,
                "phase": phase,
                "scenario": scenario,
                "round": round_idx,
                "order": order_idx,
                "agents": args.agents,
                "machine_jobs": args.machine_jobs if mode != "cargo" else None,
                "cargo_jobs": args.cargo_jobs if mode == "cargo" else None,
                "platform": sys.platform,
                "host_cpus": os.cpu_count(),
                "workspace": ws_meta,
                "audit": {
                    "registry_crates_checked": audit["registry_crates_checked"],
                    "registry_proc_macros": audit["registry_proc_macros"],
                    "registry_build_script_count": len(audit["registry_build_scripts"]),
                    "safe_for_empty_vendor_macro_inputs": audit[
                        "safe_for_empty_vendor_macro_inputs"
                    ],
                },
            }

        def check_scratch_budget() -> float:
            fp = measure_dir_footprint([tmp])
            total_gib = fp["logical_bytes"] / (1024**3)
            if total_gib > args.max_scratch_gib:
                print(
                    f"[warn] scratch footprint {total_gib:.2f} GiB exceeded "
                    f"--max-scratch-gib {args.max_scratch_gib:.2f}",
                    file=sys.stderr,
                    flush=True,
                )
            return round(total_gib, 3)

        # 4. Prime every mode so caches, vendor trees, and checkpoints are warm.
        for mode in args.modes:
            trees = trees_by_mode[mode]
            prime_revs = {t.name: f"prime-{t.name}" for t in trees}
            if mode == "cargo":
                run_cmd(
                    trees[0],
                    ["cargo", "fetch", "--locked", "--offline"],
                    env_makers[mode](trees[0]),
                )
                prime_metrics = run_batch(
                    mode,
                    trees,
                    cmds[mode],
                    env_makers[mode],
                    revisions=prime_revs,
                    expected_compiled_crates=("ws-fanout", "ws-app"),
                )
            else:
                seed_metrics = run_batch(
                    mode,
                    [trees[0]],
                    cmds[mode],
                    env_makers[mode],
                    revisions={trees[0].name: prime_revs[trees[0].name]},
                    expected_anneal_state="cold",
                )
                rest_metrics = None
                if len(trees) > 1:
                    rest_metrics = run_batch(
                        mode,
                        trees[1:],
                        cmds[mode],
                        env_makers[mode],
                        revisions={t.name: prime_revs[t.name] for t in trees[1:]},
                        expected_anneal_state="cold",
                    )
                prime_metrics = {
                    "wall_s": round(
                        seed_metrics["wall_s"]
                        + (rest_metrics["wall_s"] if rest_metrics else 0.0),
                        3,
                    ),
                    "cpu_children_s": round(
                        seed_metrics["cpu_children_s"]
                        + (rest_metrics["cpu_children_s"] if rest_metrics else 0.0),
                        4,
                    ),
                    "jobs": seed_metrics["jobs"]
                    + (rest_metrics["jobs"] if rest_metrics else []),
                }
            fp = measure_mode_footprint(mode, mode_dirs[mode], trees)
            scratch_gib = check_scratch_budget()
            if args.keep_prime_records:
                rec = base_record(mode, "prime", "prime", None, None)
                rec["disk_footprint"] = fp
                rec["total_scratch_gib"] = scratch_gib
                rec.update(prime_metrics)
                emit(rec)
            print(
                f"[prime] mode={mode:<12} wall={prime_metrics['wall_s']:.2f}s "
                f"mode_mib={fp['total_mib']:.1f} scratch_gib={scratch_gib:.2f}",
                file=sys.stderr,
                flush=True,
            )

        # 5. Timed matched edit rounds (rotated mode order per round).
        for scenario in args.scenarios:
            for round_idx in range(args.rounds):
                shift = round_idx % len(args.modes)
                ordered_modes = args.modes[shift:] + args.modes[:shift]
                for order_idx, mode in enumerate(ordered_modes):
                    trees = trees_by_mode[mode]
                    revisions: dict[str, str] = {}
                    for tree in trees:
                        if scenario == "leaf":
                            ltag = f"leaf-r{round_idx}-{tree.name}"
                            revisions[tree.name] = ltag
                            current_leaf_tag[mode][tree.name] = ltag
                            apply_leaf_edit(
                                tree,
                                leaf_actual=ltag,
                                leaf_expected=ltag,
                                fanout_expected_tag=current_fanout_tag[mode][tree.name],
                            )
                        else:
                            ftag = f"fan-r{round_idx}-{tree.name}"
                            ltag = f"fanleaf-r{round_idx}-{tree.name}"
                            revisions[tree.name] = ftag
                            current_fanout_tag[mode][tree.name] = ftag
                            current_leaf_tag[mode][tree.name] = ltag
                            apply_fanout_edit(
                                tree,
                                fanout_actual_tag=ftag,
                                fanout_expected_tag=ftag,
                                leaf_tag=ltag,
                            )

                    exp_compiled = (
                        ("ws-app",) if scenario == "leaf" else ("ws-fanout", "ws-app")
                    )
                    min_units = 1 if scenario == "leaf" else ws_info["fanout_crates"]
                    exp_state = (
                        None
                        if mode == "cargo"
                        else ("incremental" if mode == "standard" else "dependencies")
                    )
                    req_vendor_hits = mode == "standard"

                    metrics = run_batch(
                        mode,
                        trees,
                        cmds[mode],
                        env_makers[mode],
                        revisions=revisions,
                        expected_compiled_crates=exp_compiled,
                        min_compiled_units=min_units,
                        expected_anneal_state=exp_state,
                        require_vendor_test_hits=req_vendor_hits,
                    )
                    fp = measure_mode_footprint(mode, mode_dirs[mode], trees)
                    rec = base_record(mode, "edit", scenario, round_idx, order_idx)
                    rec["disk_footprint"] = fp
                    rec.update(metrics)
                    emit(rec)
                    print(
                        f"[{scenario:<6} r={round_idx}] mode={mode:<12} "
                        f"wall={metrics['wall_s']:.3f}s cpu={metrics['cpu_children_s']:.2f}s",
                        file=sys.stderr,
                        flush=True,
                    )

        # 6. Fail-then-recovery verification (leaf failure -> fanout failure -> recovery).
        if not args.skip_fail_recovery:
            for order_idx, mode in enumerate(args.modes):
                trees = trees_by_mode[mode]
                exp_state = (
                    None
                    if mode == "cargo"
                    else ("incremental" if mode == "standard" else "dependencies")
                )

                # Step 1: Failing leaf edit (mixed pass/fail when agents > 1)
                for step_name in ("fail_leaf", "fail_fanout", "recover"):
                    revisions = {}
                    expected_outcomes: dict[str, str] = {}
                    expected_tokens: dict[str, tuple[str, ...]] = {}
                    all_fail_tokens: dict[str, tuple[str, str]] = {}

                    for idx, tree in enumerate(trees):
                        if step_name == "recover":
                            should_fail = False
                        elif len(trees) == 1:
                            should_fail = True
                        elif step_name == "fail_leaf":
                            should_fail = idx % 2 == 1
                        else:
                            should_fail = idx % 2 == 0

                        expected_outcomes[tree.name] = "fail" if should_fail else "pass"
                        if step_name == "fail_leaf":
                            if should_fail:
                                actual = f"fail-leaf-actual-{tree.name}"
                                expected = f"fail-leaf-expected-{tree.name}"
                                revisions[tree.name] = actual
                                expected_tokens[tree.name] = (actual, expected)
                                all_fail_tokens[tree.name] = (actual, expected)
                            else:
                                actual = expected = f"pass-leaf-{tree.name}"
                                revisions[tree.name] = actual
                            current_leaf_tag[mode][tree.name] = actual
                            apply_leaf_edit(
                                tree,
                                leaf_actual=actual,
                                leaf_expected=expected,
                                fanout_expected_tag=current_fanout_tag[mode][tree.name],
                            )
                        elif step_name == "fail_fanout":
                            ltag = f"check-fan-leaf-{tree.name}"
                            current_leaf_tag[mode][tree.name] = ltag
                            if should_fail:
                                actual = f"fail-fan-actual-{tree.name}"
                                expected = f"fail-fan-expected-{tree.name}"
                                revisions[tree.name] = actual
                                expected_tokens[tree.name] = (actual, expected)
                                all_fail_tokens[tree.name] = (actual, expected)
                            else:
                                actual = expected = f"pass-fan-{tree.name}"
                                revisions[tree.name] = actual
                            current_fanout_tag[mode][tree.name] = actual
                            apply_fanout_edit(
                                tree,
                                fanout_actual_tag=actual,
                                fanout_expected_tag=expected,
                                leaf_tag=ltag,
                            )
                        else:
                            ftag = f"recover-fan-{tree.name}"
                            ltag = f"recover-leaf-{tree.name}"
                            revisions[tree.name] = ftag
                            current_fanout_tag[mode][tree.name] = ftag
                            current_leaf_tag[mode][tree.name] = ltag
                            apply_fanout_edit(
                                tree,
                                fanout_actual_tag=ftag,
                                fanout_expected_tag=ftag,
                                leaf_tag=ltag,
                            )

                    forbidden_tokens = {
                        agent: tuple(
                            tok
                            for other, toks in all_fail_tokens.items()
                            if other != agent
                            for tok in toks
                        )
                        for agent in expected_tokens
                    }
                    exp_compiled = (
                        ("ws-app",) if step_name == "fail_leaf" else ("ws-fanout", "ws-app")
                    )
                    metrics = run_batch(
                        mode,
                        trees,
                        cmds[mode],
                        env_makers[mode],
                        expected_outcomes=expected_outcomes,
                        revisions=revisions,
                        expected_tokens_by_agent=expected_tokens,
                        forbidden_tokens_by_agent=forbidden_tokens,
                        expected_compiled_crates=exp_compiled,
                        expected_anneal_state=exp_state,
                    )
                    rec = base_record(mode, "fail_recovery", step_name, None, order_idx)
                    rec["verification"] = {
                        "passed_agents": [
                            j["agent"] for j in metrics["jobs"] if j["observed_outcome"] == "pass"
                        ],
                        "failed_agents": [
                            j["agent"] for j in metrics["jobs"] if j["observed_outcome"] == "fail"
                        ],
                        "all_verified": all(j.get("result_verified") for j in metrics["jobs"]),
                    }
                    rec.update(metrics)
                    emit(rec)
                    print(
                        f"[{step_name:<11}] mode={mode:<12} wall={metrics['wall_s']:.3f}s "
                        f"verified={rec['verification']['all_verified']}",
                        file=sys.stderr,
                        flush=True,
                    )

        table = format_summary_table(emitted)
        if table:
            print(table, file=sys.stderr, flush=True)


if __name__ == "__main__":
    main()
