"""Shared constants, Rust edit fixtures, sanitizers, and report renderer for contracts-native."""

from __future__ import annotations

import getpass
import hashlib
import json
import os
import re
import socket
from pathlib import Path
from typing import Any

SCRATCH_BUDGET_BYTES = int(1.6 * 1024 * 1024 * 1024)  # 1.6 GiB

UPSTREAM_PIN: dict[str, Any] = {
    "repo": "PyO3/maturin",
    "tag": "v1.16.0",
    "rev": "3bec0a32ae2b67ad4fac0194f762f44141e51473",
    "archive_sha256": "da9b05ed82a0306692241c6851d631aa4cbe0bf6fa0b40adffebdbcc87629045",
    "subdir": "test-crates/pyo3-mixed",
    "cargo_lock_crates": 15,
    "maturin_native_version": "1.12.6",
}

INTERNAL_EDIT_LIB_RS = """use pyo3::prelude::*;
use std::env;

#[inline(never)]
fn compute_answer_half() -> usize {
    let factors = [3usize, 7usize];
    factors[0] * factors[1]
}

#[pyfunction]
fn get_21() -> usize {
    compute_answer_half()
}

/// Prints the CLI arguments, once from Rust's point of view and once from Python's point of view.
#[pyfunction]
fn print_cli_args(py: Python) -> PyResult<()> {
    println!("{:?}", env::args().collect::<Vec<_>>());
    println!(
        "{:?}",
        py.import("sys")?
            .getattr("argv")?
            .extract::<Vec<String>>()?
    );
    Ok(())
}

#[pymodule]
fn pyo3_mixed(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_wrapped(wrap_pyfunction!(get_21))?;
    m.add_wrapped(wrap_pyfunction!(print_cli_args))?;

    Ok(())
}
"""

INCOMPATIBLE_LIB_RS = """use pyo3::prelude::*;
use std::env;

/// Breaking Rust -> Python contract change: now requires a positional `scale` argument.
/// Rust compiles cleanly; Python callers (`pyo3_mixed.get_42()`) must fail with TypeError.
#[pyfunction]
fn get_21(scale: usize) -> usize {
    21 * scale
}

/// Prints the CLI arguments, once from Rust's point of view and once from Python's point of view.
#[pyfunction]
fn print_cli_args(py: Python) -> PyResult<()> {
    println!("{:?}", env::args().collect::<Vec<_>>());
    println!(
        "{:?}",
        py.import("sys")?
            .getattr("argv")?
            .extract::<Vec<String>>()?
    );
    Ok(())
}

#[pymodule]
fn pyo3_mixed(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_wrapped(wrap_pyfunction!(get_21))?;
    m.add_wrapped(wrap_pyfunction!(print_cli_args))?;

    Ok(())
}
"""

STALE_POISON_LIB_RS = """use pyo3::prelude::*;
use std::env;

/// Poisoned stale extension variant returning 999 (so get_42() would return 1998 if loaded).
#[pyfunction]
fn get_21() -> usize {
    999
}

#[pyfunction]
fn print_cli_args(py: Python) -> PyResult<()> {
    println!("{:?}", env::args().collect::<Vec<_>>());
    println!(
        "{:?}",
        py.import("sys")?
            .getattr("argv")?
            .extract::<Vec<String>>()?
    );
    Ok(())
}

#[pymodule]
fn pyo3_mixed(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_wrapped(wrap_pyfunction!(get_21))?;
    m.add_wrapped(wrap_pyfunction!(print_cli_args))?;

    Ok(())
}
"""


def find_anneal_binary(repo_root: Path) -> Path:
    candidates = [
        repo_root / "target" / "debug" / "anneal",
    ]
    for candidate in candidates:
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    raise FileNotFoundError(
        "No prebuilt Anneal binary found at target/debug/anneal"
    )


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def dir_size_bytes(path: Path) -> int:
    if not path.exists():
        return 0
    total = 0
    seen_inodes: set[tuple[int, int]] = set()
    for root, _dirs, files in os.walk(path):
        for name in files:
            p = Path(root) / name
            try:
                st = p.lstat()
            except OSError:
                continue
            key = (st.st_dev, st.st_ino)
            if key not in seen_inodes:
                seen_inodes.add(key)
                total += st.st_size
    return total


GENERIC_HOSTNAMES = {"mac", "macbook", "localhost", "darwin", "linux", "host", "runner"}


def build_sanitizer_replacements(
    repo_root: Path,
    scratch_root: Path | None = None,
    home_dir: Path | None = None,
    username: str | None = None,
    hostname: str | None = None,
) -> list[tuple[str, str]]:
    home = home_dir or Path.home()
    user = username if username is not None else getpass.getuser()
    host = hostname if hostname is not None else socket.gethostname()
    pairs: list[tuple[str, str]] = []
    if scratch_root is not None:
        pairs.append((str(scratch_root.resolve()), "<SCRATCH>"))
        pairs.append((str(scratch_root), "<SCRATCH>"))
    pairs.append((str(repo_root.resolve()), "<REPO_ROOT>"))
    pairs.append((str(repo_root), "<REPO_ROOT>"))
    pairs.append((str(home.resolve()), "<HOME>"))
    pairs.append((str(home), "<HOME>"))
    if host and len(host) >= 4 and host.lower() not in GENERIC_HOSTNAMES:
        pairs.append((host, "<HOST>"))
        short_host = host.split(".")[0]
        if (
            short_host
            and len(short_host) >= 4
            and short_host.lower() not in GENERIC_HOSTNAMES
            and short_host != host
        ):
            pairs.append((short_host, "<HOST>"))
    if user and len(user) >= 2:
        pairs.append((f"/Users/{user}", "/Users/<USER>"))
        pairs.append((f"/home/{user}", "/home/<USER>"))
        pairs.append((user, "<USER>"))
    # Longest patterns first so more specific prefixes match before generic ones.
    dedup: dict[str, str] = {}
    for old, new in sorted(pairs, key=lambda item: len(item[0]), reverse=True):
        if old and old not in dedup:
            dedup[old] = new
    return list(dedup.items())


def sanitize_text(text: str, replacements: list[tuple[str, str]]) -> str:
    out = text
    for old, new in replacements:
        out = out.replace(old, new)
    # Normalize Nix store hashes to keep evidence readable while preserving package names.
    out = re.sub(r"/nix/store/[a-z0-9]{32}-", "/nix/store/<NIX_HASH>-", out)
    # Normalize transient Anneal sandbox directory ids.
    out = re.sub(r"sandboxes/[0-9a-f]{16}-\d+-\d+", "sandboxes/<SANDBOX_ID>", out)
    return out


def sanitize_obj(obj: Any, replacements: list[tuple[str, str]]) -> Any:
    if isinstance(obj, str):
        return sanitize_text(obj, replacements)
    if isinstance(obj, list):
        return [sanitize_obj(v, replacements) for v in obj]
    if isinstance(obj, dict):
        return {
            sanitize_text(str(k), replacements): sanitize_obj(v, replacements)
            for k, v in obj.items()
        }
    return obj


def parse_anneal_test_output(output: str) -> dict[str, Any]:
    summary: dict[str, Any] = {
        "cases_reported": None,
        "cases_failed": None,
        "cases_skipped": None,
        "rustc_cache_hits": None,
        "rustc_cache_misses": None,
        "cargo_build_cached": "CACHED  cargo_workspace build //:pyo3_mixed_ext" in output,
        "stage_cached": "CACHED  genrule //:pyo3_mixed_package" in output,
        "py_env_cached": (
            "CACHED  python_workspace env //py:contract_test" in output
            or "ok  python_workspace env //py:contract_test" not in output
        ),
        "actions_demanded": None,
        "actions_cached": None,
    }
    m_cases = re.search(
        r"python_workspace test //py:contract_test\s+—\s+(\d+) cases reported,\s+(\d+) failed,\s+(\d+) skipped",
        output,
    )
    if m_cases:
        summary["cases_reported"] = int(m_cases.group(1))
        summary["cases_failed"] = int(m_cases.group(2))
        summary["cases_skipped"] = int(m_cases.group(3))

    m_rustc = re.search(
        r"rustc cache:\s+(\d+) crate hit\(s\),\s+(\d+) miss\(es\)",
        output,
    )
    if m_rustc:
        summary["rustc_cache_hits"] = int(m_rustc.group(1))
        summary["rustc_cache_misses"] = int(m_rustc.group(2))

    m_actions = re.search(
        r"\((\d+)/\d+ action\(s\) demanded,\s+(\d+) cached",
        output,
    )
    if m_actions:
        summary["actions_demanded"] = int(m_actions.group(1))
        summary["actions_cached"] = int(m_actions.group(2))

    return summary


def render_report_md(evidence: dict[str, Any]) -> str:
    env = evidence["environment"]
    upstream = evidence["upstream"]
    anneal = evidence["anneal"]
    native = evidence["native"]
    scratch = evidence["scratch"]

    def fmt_s(val: Any) -> str:
        return f"{val:.2f}s" if isinstance(val, (int, float)) else "n/a"

    def short_sha(val: Any) -> str:
        return f"`{val[:12]}`" if isinstance(val, str) and len(val) >= 12 else "`n/a`"

    lines = [
        "# Rust → PyO3/maturin → Python Extension Testing (`contracts-native`)",
        "",
        "Sanitized empirical evidence for building, staging, importing, and contract-testing a",
        "real compiled Rust PyO3/maturin Python extension under Anneal versus a clean native",
        "`maturin` workflow.",
        "",
        "## 1. Pinned Upstream Target & Environment",
        "",
        f"- **Upstream repo**: `{upstream['repo']}` (`{upstream['tag']}`, commit `{upstream['rev']}`)",
        f"- **Archive SHA-256**: `{upstream['archive_sha256']}`",
        f"- **Subtree**: `{upstream['subdir']}` (mixed Rust `cdylib` + Python wrapper package, {upstream['cargo_lock_crates']} locked crates)",
        f"- **Host OS / Arch**: `{env['os']}` / `{env['arch']}`",
        f"- **Toolchain**: `{env['rustc_version']}`, `{env['python_version']}`, `{env['uv_version']}`, native `{env['maturin_version']}`",
        f"- **Anneal binary**: `{env['anneal_binary']}` (with sibling `anneal-rustc-wrapper`, zero rebuild)",
        f"- **Peak scratch size**: `{scratch['peak_mib']:.1f} MiB` (budget `<= {scratch['budget_mib']:.1f} MiB`; cleaned up: `{scratch['cleaned_up']}`)",
        "",
        "## 2. Side-by-Side Comparison: Anneal vs Clean Native (`maturin`)",
        "",
        "| Scenario | Anneal (hermetic) | Native (`maturin` + Python) | Key Proof |",
        "| --- | --- | --- | --- |",
        f"| Cold build + Python test | {fmt_s(anneal['cold']['wall_s'])} (exit `{anneal['cold']['exit_code']}`, {anneal['cold']['summary'].get('cases_reported')} cases) | {fmt_s(native['cold']['wall_s'])} (build {fmt_s(native['cold'].get('build_wall_s'))} + import {fmt_s(native['cold'].get('probe_wall_s'))}, exit `{native['cold']['exit_code']}`) | Real Mach-O `cdylib` ({anneal['cold']['receipt']['size_bytes']:,} B) imported into Python |",
        f"| Loaded extension SHA-256 | {short_sha(anneal['cold']['receipt']['sha256'])} (`pyo3_mixed/pyo3_mixed.so`) | {short_sha(native['cold']['loaded_sha256'])} (`pyo3_mixed.cpython-313-darwin.so`, editable) | Exact path & bytes verified; no `libpython` linkage |",
        f"| Stale installed copy isolation | **Isolated & Passed** ({fmt_s(anneal['stale_isolation']['wall_s'])}, exit `{anneal['stale_isolation']['exit_code']}`) | **False Pass on stale editable `.so`** ({fmt_s(native['stale_hazard'].get('probe_wall_s'))}, exit `{native['stale_hazard']['exit_code']}`, old {short_sha(native['stale_hazard']['loaded_sha256'])}) | Anneal ignores poisoned `.venv` & in-tree `.cpython-*.so` ({short_sha(anneal['stale_isolation']['poison_sha256'])}) |",
        f"| Internal Rust edit | {fmt_s(anneal['internal_edit']['wall_s'])} (exit `{anneal['internal_edit']['exit_code']}`, new {short_sha(anneal['internal_edit']['receipt']['sha256'])}) | {fmt_s(native['internal_edit']['wall_s'])} (exit `{native['internal_edit']['exit_code']}`, new {short_sha(native['internal_edit']['loaded_sha256'])}) | Recompiled binary digest changed; Python contract still passes |",
        f"| Incompatible Rust change | Rust build exit `{anneal['incompatible']['rust_build_exit_code']}` ({fmt_s(anneal['incompatible'].get('rust_build_wall_s'))}); Python test **FAILED** (`exit {anneal['incompatible']['test_exit_code']}`, {anneal['incompatible'].get('summary', {}).get('failed_count')} failed: `{anneal['incompatible']['error_excerpt']}`) | Only fails after manual `maturin develop` ({fmt_s(native['incompatible_after_rebuild'].get('wall_s'))}, exit `{native['incompatible_after_rebuild']['exit_code']}`) | Rust accepts breaking arity change; Python rejects it with `TypeError` |",
        f"| Recovery to baseline | {fmt_s(anneal['recovery']['wall_s'])} (exit `{anneal['recovery']['exit_code']}`, cargo cached=`{anneal['recovery']['summary']['cargo_build_cached']}`, stage cached=`{anneal['recovery']['summary']['stage_cached']}`) | {fmt_s(native['recovery']['wall_s'])} (exit `{native['recovery']['exit_code']}`, recompile + reinstall) | Exact baseline SHA-256 {short_sha(anneal['recovery']['receipt']['sha256'])} restored from CAS |",
        "",
        "## 3. Incremental Mode & Full Verify",
        "",
        f"- **Anneal incremental internal edit** (`--exec-mode incremental`): `{fmt_s(anneal['incremental_internal_edit']['wall_s'])}` "
        f"(exit `{anneal['incremental_internal_edit']['exit_code']}`, receipt {short_sha(anneal['incremental_internal_edit']['receipt']['sha256'])}, "
        f"local action hits={anneal['incremental_internal_edit']['summary'].get('actions_cached')}/{anneal['incremental_internal_edit']['summary'].get('actions_demanded')}, "
        f"rustc hits={anneal['incremental_internal_edit']['summary'].get('rustc_cache_hits')}, "
        f"misses={anneal['incremental_internal_edit']['summary'].get('rustc_cache_misses')}).",
        f"- **Anneal `verify --full`**: `{fmt_s(anneal['verify_full']['wall_s'])}` (exit `{anneal['verify_full']['exit_code']}`), exercising both `cargo_workspace` (`check`/`test`/`build`) and `python_workspace` (`check`/`test`).",
        "",
        "## 4. Loaded Path, Bytes & Linkage Proofs",
        "",
        "### Anneal compiled extension (`otool -L`)",
        "```text",
        anneal["cold"]["otool_l"].strip(),
        "```",
        "",
        "### Native `maturin develop` extension (`otool -L`)",
        "```text",
        native["cold"]["otool_l"].strip(),
        "```",
        "",
        "### Stale Installed Copy Isolation Proof",
        "",
        f"1. Compiled a real poisoned Mach-O `cdylib` (`get_21() -> 999`, verified directly to return `get_42() == {anneal['stale_isolation']['poison_direct_get_42']}`, SHA-256 `{anneal['stale_isolation']['poison_sha256']}`).",
        "2. Planted that poisoned extension in BOTH `py/.venv/lib/python3.13/site-packages/pyo3_mixed/pyo3_mixed.cpython-313-darwin.so` and `py/pyo3_mixed/pyo3_mixed.cpython-313-darwin.so` inside the workspace directory.",
        f"3. Ran `anneal test //py:contract_test` with `ANNEAL_FORBIDDEN_STALE_SHA256={anneal['stale_isolation']['poison_sha256']}`: Anneal ignored both workspace decoys, staged only the freshly compiled `pyo3_mixed/pyo3_mixed.so` (`{anneal['stale_isolation']['receipt']['sha256']}`), and passed all {anneal['stale_isolation']['summary'].get('cases_reported')} contract assertions (`get_42() == 42`).",
        f"4. By contrast, in the native `maturin` workspace, applying the breaking Rust edit and running Python tests without re-running `maturin develop` exited `{native['stale_hazard']['exit_code']}` (`get_42() == {native['stale_hazard']['observed_get_42']}`), silently executing the stale installed copy at `{native['stale_hazard']['loaded_path']}`.",
        "",
        "## 5. Concrete Limitations",
        "",
        "1. **No first-class `maturin` wheel/packaging rule in Anneal**: Anneal builds the Rust `cdylib` cleanly via `cargo_workspace` (`features = [\"pyo3/extension-module\"]`, `native_libs = [\"python\"]`), but staging the shared library into Python's package tree (`lib<name>.dylib`/`.so` → `<pkg>/<mod>.so`) currently requires a small `genrule` (`stage_extension.py`) and does not emit a PEP 427 `.whl` or console entry-point wrappers (`[project.scripts]` such as `print_cli_args`).",
        "2. **Darwin link flags must be overlaid in `.cargo/config.toml`**: `maturin` automatically supplies `-C link-arg=-undefined -C link-arg=dynamic_lookup` on macOS. Under `cargo_workspace` (where `RUSTFLAGS` is reserved for Anneal axes), an explicit `.cargo/config.toml` overlay (`cargo_ext.toml`) is required on Darwin—and setting `-Wl,-install_name,@rpath/pyo3_mixed.so` is necessary to keep Anneal's transient sandbox path out of Mach-O `LC_ID_DYLIB`. Note also that enabling non-default `RUSTFLAGS`-emitting axes (`--lto`, `--sanitizer`, `--coverage`, non-full `--debug-info`) overrides `.cargo/config.toml` target rustflags in Cargo.",
        "3. **Portable `.so` suffix vs ABI-tagged `.cpython-<ver>-<platform>.so`**: Staging as `<mod>.so` works across macOS and Linux because `importlib.machinery.EXTENSION_SUFFIXES` includes `.so` after `.cpython-*` and `.abi3.so`. Inside Anneal's clean sandbox no stale `.cpython-*.so` coexists, so `.so` always resolves uniquely; however, if a developer materializes into a dirty tree containing an older `maturin develop` `.cpython-313-darwin.so`, Python's suffix search order will prefer the older `.cpython-*` file over `.so`.",
        "4. **ABI / interpreter coupling**: Without `abi3`, the compiled `cdylib` targets the exact Nix Python minor version (`3.13`) mounted via `native_libs = [\"python\"]`. Cross-version Python matrices require multiple Python toolchains or `pyo3/abi3-*`.",
        "5. **Rust `cargo_workspace` unit tests vs `extension-module`**: Compiling with `features = [\"pyo3/extension-module\"]` suppresses linking `libpython`; pure-Rust unit tests that call into `pyo3` APIs without a Python interpreter require a separate `cargo_workspace` target without `extension-module` (or `auto-initialize`), whereas `pyo3-mixed` has 0 Rust unit tests so `verify --full` succeeds.",
        "6. **macOS Mach-O debug `cdylib` non-determinism across workspaces**: Even with `-Wl,-install_name,@rpath/pyo3_mixed.so`, Darwin `ld` embeds transient sandbox paths in Mach-O `N_OSO` debug map entries and `LC_UUID` in debug `cdylib` outputs. Rebuilding the same `INTERNAL_EDIT_LIB_RS` in a second workspace sharing the same Anneal store triggered Anneal's action-cache divergence quarantine (`output target/debug/libpyo3_mixed.dylib diverged`). Cross-workspace binary determinism on Darwin therefore requires stripping/normalizing Mach-O debug maps (or `--debug-info none` / normalized linking), and the incremental comparison uses its own store.",
        "7. **macOS sandbox & Nix dylib closure**: On macOS, Anneal runs with `loud-best-effort` sandboxing (unlike Linux Bubblewrap namespaces), and the compiled `.dylib` dynamically links Nix `libiconv.2.dylib` from `/nix/store/...`, so the binary is tied to the Nix closure rather than a standalone `auditwheel`/`delocate` redistributable wheel.",
        "",
        "## 6. Reproducing",
        "",
        "```bash",
        "# Offline harness unit tests (no network, no builds):",
        "python3 -m unittest discover -s scripts/contracts-native -p 'test_*.py' -v",
        "",
        "# Full opt-in study inside Nix dev shell (cleans scratch automatically):",
        "nix develop --command python3 scripts/contracts-native/run_study.py --run --write-docs",
        "```",
        "",
    ]
    return "\n".join(lines)
