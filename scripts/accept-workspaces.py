#!/usr/bin/env python3
"""Repeatable workspace acceptance checks for real cmark and large Rust workspaces.

Exercises frozen Anneal binaries (default: target/release/anneal + sibling
anneal-rustc-wrapper) completely offline once the cmark 0.31.1 tag archive and
local Cargo registry cache are present on disk.

Suites:
  1. cmark (real upstream cmark 0.31.1 + c2 adoption + out-of-git tables overlay):
     - Verifies tarball SHA-256, upstream Git tree ID, and fixture patch hashes.
     - Removes src/case_fold.inc and src/entities.inc from Git alongside ignored
       src/generated/cmark_options.h and test/generated/cmark_constants.py.
     - Verifies real C compilation, libraries, tests, and CLI link-resolution
       behavior inside the managed graph with all generated tables/headers absent,
       plus repeat 100% cache reuse.
     - Verifies pre-setup native compile/import failures, `anneal setup --check`,
       `anneal setup` materialization, byte-for-byte table parity, real native `cc`
       compilation/link/execution (plus CMake/CTest if available on PATH), and
       hand-edit refusal and verification of generated copies alongside cached actions.
     - Verifies authoritative source edits to both `data/CaseFolding.txt` (Unicode
       U+1C89 <-> U+1C8A link resolution) and `config/cmark.ncl` (Nickel header
       generation + tracked man-page drift boundary), affected rebuilds, and clean
       `anneal setup` refresh with Git dirty only on authoritative source files.
  2. rust (large multi-crate Rust workspace reusing scripts/bench-large-edits.py
     and scripts/stress-worktrees.py helpers):
     - Generates a deterministic multi-layer workspace (default: 32 local crates +
       34 pinned real registry crates, local proc-macro, workspace build.rs)
       locked offline against cargo-external.
     - Verifies `anneal plan` and `anneal verify --quick` affected behavior on
       clean tree, leaf edits, fanout-only dependency edits (catching downstream
       `ws-app` failures without touching `ws-app`), and independent-crate edits.
     - Verifies simultaneous conflicting isolated Git worktrees (mixed pass/fail
       leaf & fanout waves with unique per-worker assertion tokens and zero
       cross-worktree bleed) with exact outcome parity against native Cargo.
     - Verifies SIGTERM in-flight cancellation cleanup & peer/self recovery on the
       shared store, plus `anneal cache gc --warm-max-age-days 0` warm-tree prune
       and CAS-backed recovery.
"""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import json
import os
import platform
import re
import runpy
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import time
from pathlib import Path
from typing import Any

if sys.version_info < (3, 11):
    raise SystemExit(
        "scripts/accept-workspaces.py requires Python 3.11+ (stdlib tomllib). "
        "Run inside `nix develop` or with a Python 3.11+ interpreter."
    )

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPTS_DIR = Path(__file__).resolve().parent
DEFAULT_FIXTURE_DIR = SCRIPTS_DIR / "fixtures" / "accept-workspaces"
DEFAULT_SCRATCH_DIR = REPO_ROOT / "target" / "accept-workspaces"
DEFAULT_BINARY = REPO_ROOT / "target" / "release" / "anneal"

SCHEMA_VERSION = 1

CMARK_TARBALL_NAME = "cmark-0.31.1.tar.gz"
CMARK_TARBALL_URL = "https://github.com/commonmark/cmark/archive/refs/tags/0.31.1.tar.gz"
EXPECTED_CMARK_TARBALL_SHA256 = (
    "3da93db5469c30588cfeb283d9d62edfc6ded9eb0edc10a4f5bbfb7d722ea802"
)
EXPECTED_CMARK_TREE = "cb73a022b4e7c52efda430d1dd4c9776de0953c8"

EXPECTED_PATCH_SHA256 = {
    "cmark-c2.patch": "ce7ddb8270bd605ac29d42c156ac5d0ae036e2dd827f80944392025bece6fd25",
    "cmark-out-of-git.patch": "2d8e79c669e4532f58ad743b53c0dabcffdee674ee7c729c6bd2e5221eb230ce",
}

CMARK_UNTRACKED_GENERATED = (
    "src/generated/cmark_options.h",
    "src/case_fold.inc",
    "src/entities.inc",
    "test/generated/cmark_constants.py",
)

CMARK_LIB_SRCS = (
    "blocks.c",
    "buffer.c",
    "cmark.c",
    "cmark_ctype.c",
    "commonmark.c",
    "houdini_href_e.c",
    "houdini_html_e.c",
    "houdini_html_u.c",
    "html.c",
    "inlines.c",
    "iterator.c",
    "latex.c",
    "man.c",
    "node.c",
    "references.c",
    "render.c",
    "scanners.c",
    "utf8.c",
    "xml.c",
)

CASE_FOLD_ANCHOR = "1C88; C; A64B; # CYRILLIC SMALL LETTER UNBLENDED UK\n"
CASE_FOLD_INSERT = "1C89; C; 1C8A; # CYRILLIC CAPITAL LETTER TJE\n"

NICKEL_DOC_OLD = 'doc = "Default options.",'
NICKEL_DOC_NEW = 'doc = "Default CommonMark options.",'


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def verify_fixture_patches(fixture_dir: Path) -> dict[str, str]:
    hashes: dict[str, str] = {}
    for name, expected in EXPECTED_PATCH_SHA256.items():
        path = fixture_dir / name
        if not path.is_file():
            raise SystemExit(f"Missing required fixture patch: {path}")
        actual = sha256_file(path)
        if actual != expected:
            raise SystemExit(
                f"Fixture patch hash mismatch for {name}: got {actual}, expected {expected}"
            )
        hashes[name] = actual
    return hashes


def resolve_toolchain_manifest(explicit: Path | None) -> Path:
    candidates: list[Path] = []
    if explicit is not None:
        candidates.append(explicit)
    env_manifest = os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST")
    if env_manifest:
        candidates.append(Path(env_manifest))
    nix_store = Path("/nix/store")
    if nix_store.is_dir():
        candidates.extend(sorted(nix_store.glob("*-anneal-toolchains.json")))
    result_link = REPO_ROOT / "result"
    if result_link.exists():
        candidates.append(result_link.resolve())

    required = {"rust", "posix-runtime", "python", "nickel"}
    for cand in candidates:
        if not cand.is_file():
            continue
        try:
            data = json.loads(cand.read_text(encoding="utf-8"))
            keys = set(data.get("toolchains", {}).keys())
            if required.issubset(keys):
                return cand
        except Exception:
            continue
    raise SystemExit(
        "Could not find an ANNEAL_TOOLCHAIN_MANIFEST with rust, posix-runtime, python, "
        "and nickel toolchains. Pass --manifest or run inside `nix develop`."
    )


def manifest_tool_paths(manifest_path: Path) -> dict[str, Path]:
    data = json.loads(manifest_path.read_text(encoding="utf-8"))
    found: dict[str, Path] = {}
    for tc in data.get("toolchains", {}).values():
        for name, tool_path in tc.get("tools", {}).items():
            found[name] = Path(tool_path)
    return found


def build_base_env(manifest_path: Path) -> dict[str, str]:
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("ANNEAL_", "GIT_"))
        and k not in ("RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "CARGO_TARGET_DIR")
    }
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env["GIT_AUTHOR_NAME"] = "Anneal Acceptance"
    env["GIT_AUTHOR_EMAIL"] = "accept@anneal.local"
    env["GIT_COMMITTER_NAME"] = "Anneal Acceptance"
    env["GIT_COMMITTER_EMAIL"] = "accept@anneal.local"
    env["ANNEAL_TOOLCHAIN_MANIFEST"] = str(manifest_path)

    data = json.loads(manifest_path.read_text(encoding="utf-8"))
    for k, v in data.get("toolchains", {}).get("rust", {}).get("env", {}).items():
        # Skip DEVELOPER_DIR: macOS /usr/bin/git is an xcrun shim that fails when
        # DEVELOPER_DIR points to a Nix apple-sdk derivation lacking CLT git.
        if isinstance(v, str) and k != "DEVELOPER_DIR":
            env.setdefault(k, v)

    tools = manifest_tool_paths(manifest_path)
    extra_bins: list[str] = []
    for key in ("cargo", "rustc", "cc", "python3", "nickel"):
        tool = tools.get(key)
        if tool and tool.parent.is_dir():
            parent = str(tool.parent)
            if parent not in extra_bins:
                extra_bins.append(parent)
    if extra_bins:
        env["PATH"] = ":".join(extra_bins) + ":" + env.get("PATH", "/usr/bin:/bin")
    return env


def run_cmd(
    argv: list[str],
    cwd: Path,
    env: dict[str, str],
    *,
    stdin_text: str | None = None,
    timeout: int = 240,
    log_path: Path | None = None,
) -> dict[str, Any]:
    t0 = time.monotonic()
    proc = subprocess.run(
        argv,
        cwd=str(cwd),
        env=env,
        input=stdin_text,
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    elapsed_ms = round((time.monotonic() - t0) * 1000.0, 1)
    if log_path is not None:
        log_path.parent.mkdir(parents=True, exist_ok=True)
        log_path.write_text(
            f"$ {' '.join(argv)}\n"
            f"# cwd: {cwd.name}\n"
            f"# exit: {proc.returncode} ({elapsed_ms} ms)\n\n"
            f"--- stdout ---\n{proc.stdout}\n"
            f"--- stderr ---\n{proc.stderr}\n",
            encoding="utf-8",
        )
    return {
        "exit": proc.returncode,
        "duration_ms": elapsed_ms,
        "stdout": proc.stdout,
        "stderr": proc.stderr,
    }


def git_run(cwd: Path, args: list[str], env: dict[str, str]) -> str:
    # macOS /usr/bin/git is an xcrun shim that fails when DEVELOPER_DIR points
    # to a Nix apple-sdk derivation without CommandLineTools git.
    git_env = {k: v for k, v in env.items() if k != "DEVELOPER_DIR"}
    res = run_cmd(["git", "-c", "core.autocrlf=false", *args], cwd, git_env)
    if res["exit"] != 0:
        raise RuntimeError(f"git {' '.join(args)} failed in {cwd}: {res['stderr']}")
    return res["stdout"]


def ensure_cmark_tarball(
    tarball_path: Path, allow_fetch: bool, env: dict[str, str]
) -> tuple[Path, str]:
    tarball_path.parent.mkdir(parents=True, exist_ok=True)
    if not tarball_path.is_file():
        if not allow_fetch:
            raise SystemExit(
                f"Missing cmark tarball at {tarball_path}. Pass --fetch to download "
                f"{CMARK_TARBALL_URL} or pass --cmark-tarball PATH."
            )
        res = run_cmd(
            ["curl", "-fLsS", "--retry", "3", "-o", str(tarball_path), CMARK_TARBALL_URL],
            tarball_path.parent,
            env,
            timeout=120,
        )
        if res["exit"] != 0:
            raise SystemExit(f"Failed downloading {CMARK_TARBALL_URL}: {res['stderr']}")
    actual = sha256_file(tarball_path)
    if actual != EXPECTED_CMARK_TARBALL_SHA256:
        raise SystemExit(
            f"Unexpected SHA-256 for {tarball_path}: got {actual}, "
            f"expected {EXPECTED_CMARK_TARBALL_SHA256}"
        )
    return tarball_path, actual


def parse_setup_statuses(text: str) -> dict[str, str]:
    """Parse `anneal setup` / `anneal setup --check` status lines into path -> status."""
    statuses: dict[str, str] = {}
    for line in text.splitlines():
        m = re.match(r"^\s+(STALE|fresh|wrote|MODIFIED|CONFLICT|clean)\s+(\S+)\s*$", line)
        if m:
            statuses[m.group(2)] = m.group(1)
    return statuses


def summarize_verify_json(run_result: dict[str, Any]) -> dict[str, Any]:
    data = json.loads(run_result["stdout"].strip())
    actions = data.get("actions", [])
    failed_actions = [
        a["action"]
        for a in actions
        if a.get("code") != "ok" or a.get("exit") not in (0, None)
    ]
    summary = data.get("summary", {})
    return {
        "exit": run_result["exit"],
        "duration_ms": run_result["duration_ms"],
        "ok": bool(data.get("ok")),
        "complete": data.get("complete"),
        "mode": data.get("mode"),
        "actions": len(actions),
        "executed": summary.get("executed", 0),
        "local_hits": summary.get("local_hits", 0),
        "failed_actions": failed_actions,
        "generated_issues": data.get("generated_issues", []),
    }


def check_cmark_link_resolution(
    cmd: list[str],
    cwd: Path,
    env: dict[str, str],
    *,
    expect_link: bool,
    timeout: int = 120,
) -> dict[str, Any]:
    """Exercise bidirectional U+1C89 <-> U+1C8A reference link resolution."""
    results: list[dict[str, Any]] = []
    expected_html = '<p><a href="/target">x</a></p>'
    for a, b in ((0x1C89, 0x1C8A), (0x1C8A, 0x1C89)):
        md = f"[x][{chr(a)}]\n\n[{chr(b)}]: /target\n"
        res = run_cmd(cmd, cwd, env, stdin_text=md, timeout=timeout)
        if res["exit"] != 0:
            raise RuntimeError(f"cmark link probe exited {res['exit']}: {res['stderr']}")
        lines = [ln.strip() for ln in res["stdout"].splitlines() if ln.strip()]
        rendered = lines[-1] if lines else ""
        resolved = rendered == expected_html
        if resolved != expect_link:
            raise RuntimeError(
                f"cmark link resolution mismatch for U+{a:04X}->U+{b:04X}: "
                f"got {rendered!r}, expect_link={expect_link}"
            )
        results.append(
            {
                "pair": f"U+{a:04X}->U+{b:04X}",
                "resolved": resolved,
                "rendered": rendered,
            }
        )
    return {"expect_link": expect_link, "pairs": results, "ok": True}


def native_compile_cmark(
    checkout: Path,
    build_dir: Path,
    cc_bin: Path,
    python_bin: Path,
    env: dict[str, str],
    *,
    timeout: int = 120,
) -> Path:
    """Compile and link cmark natively using materialized src/ tables & headers.

    Generates only CMake's build-directory headers (`cmark_version.h`,
    `cmark_export.h`) into `build_dir` from `tools/gen_from_meta.py` + `cmark-meta.json`
    so the native build consumes `src/generated/cmark_options.h`, `src/case_fold.inc`,
    and `src/entities.inc` directly from the checkout after `anneal setup`.
    """
    if build_dir.exists():
        shutil.rmtree(build_dir)
    build_dir.mkdir(parents=True)
    meta_json = build_dir / "cmark-meta.json"
    tools = manifest_tool_paths(Path(env["ANNEAL_TOOLCHAIN_MANIFEST"]))
    nickel_bin = tools["nickel"]
    n_res = run_cmd(
        [str(nickel_bin), "export", "--format", "json", "config/cmark.ncl"],
        checkout,
        env,
        timeout=timeout,
    )
    if n_res["exit"] != 0:
        raise RuntimeError(f"nickel export failed: {n_res['stderr']}")
    meta_json.write_text(n_res["stdout"], encoding="utf-8")

    for kind, extra, out_name in (
        ("version-h", ["--template", "src/cmark_version.h.in"], "cmark_version.h"),
        ("export-h", [], "cmark_export.h"),
    ):
        g_res = run_cmd(
            [
                str(python_bin),
                "tools/gen_from_meta.py",
                "--meta",
                str(meta_json),
                "--kind",
                kind,
                *extra,
                "--out",
                str(build_dir / out_name),
            ],
            checkout,
            env,
            timeout=timeout,
        )
        if g_res["exit"] != 0:
            raise RuntimeError(f"gen_from_meta {kind} failed: {g_res['stderr']}")

    obj_files: list[str] = []
    for src in (*CMARK_LIB_SRCS, "main.c"):
        obj = build_dir / (src[:-2] + ".o")
        c_res = run_cmd(
            [
                str(cc_bin),
                "-std=c99",
                "-O2",
                "-DCMARK_STATIC_DEFINE",
                "-Isrc",
                "-Isrc/generated",
                f"-I{build_dir}",
                "-c",
                f"src/{src}",
                "-o",
                str(obj),
            ],
            checkout,
            env,
            timeout=timeout,
        )
        if c_res["exit"] != 0:
            raise RuntimeError(f"native cc compile of src/{src} failed:\n{c_res['stderr']}")
        obj_files.append(str(obj))

    exe = build_dir / "cmark-native"
    l_res = run_cmd(
        [str(cc_bin), *obj_files, "-o", str(exe)],
        checkout,
        env,
        timeout=timeout,
    )
    if l_res["exit"] != 0:
        raise RuntimeError(f"native cc link failed:\n{l_res['stderr']}")
    return exe


def sanitize_record(obj: Any, replacements: list[tuple[str, str]]) -> Any:
    if isinstance(obj, dict):
        return {k: sanitize_record(v, replacements) for k, v in obj.items()}
    if isinstance(obj, list):
        return [sanitize_record(v, replacements) for v in obj]
    if isinstance(obj, str):
        out = obj
        for old, new in replacements:
            if old:
                out = out.replace(old, new)
        return out
    return obj


def run_cmark_suite(
    *,
    anneal_bin: Path,
    manifest_path: Path,
    base_env: dict[str, str],
    fixture_dir: Path,
    tarball_path: Path,
    run_dir: Path,
    logs_dir: Path,
    timeout: int,
) -> list[dict[str, Any]]:
    """Run all repeatable cmark acceptance checks in an isolated checkout + store."""
    records: list[dict[str, Any]] = []
    tools = manifest_tool_paths(manifest_path)
    cc_bin = tools["cc"]
    python_bin = tools["python3"]

    checkout = run_dir / "cmark-checkout"
    checkout.mkdir(parents=True)
    store_dir = run_dir / "cmark-store"
    xdg_cfg = run_dir / "cmark-xdg-config"
    xdg_cache = run_dir / "cmark-xdg-cache"
    env = dict(
        base_env,
        ANNEAL_STORE_DIR=str(store_dir),
        XDG_CONFIG_HOME=str(xdg_cfg),
        XDG_CACHE_HOME=str(xdg_cache),
    )

    # Extract upstream cmark 0.31.1 with one path component stripped.
    extract_kwargs: dict[str, Any] = {"filter": "data"} if sys.version_info >= (3, 12) else {}
    with tarfile.open(tarball_path, "r:gz") as tf:
        for member in tf.getmembers():
            parts = Path(member.name).parts
            if len(parts) <= 1:
                continue
            member.name = str(Path(*parts[1:]))
            tf.extract(member, checkout, **extract_kwargs)

    git_run(checkout, ["init", "-q"], env)
    git_run(checkout, ["add", "-f", "."], env)
    upstream_tree = git_run(checkout, ["write-tree"], env).strip()
    if upstream_tree != EXPECTED_CMARK_TREE:
        raise RuntimeError(
            f"cmark upstream tree mismatch: got {upstream_tree}, expected {EXPECTED_CMARK_TREE}"
        )
    git_run(checkout, ["commit", "-q", "-m", "upstream cmark 0.31.1"], env)

    # Apply verified c2 adoption + out-of-git tables overlay, remove tables from Git.
    for patch_name in ("cmark-c2.patch", "cmark-out-of-git.patch"):
        git_run(checkout, ["apply", str(fixture_dir / patch_name)], env)
    git_run(checkout, ["rm", "-q", "src/case_fold.inc", "src/entities.inc"], env)
    git_run(checkout, ["add", "."], env)
    git_run(checkout, ["commit", "-q", "-m", "anneal adoption with generated tables/headers out of git"], env)

    # 1. Hygiene + owners before setup
    tracked_files = set(git_run(checkout, ["ls-files"], env).splitlines())
    out_of_git_paths = (
        *CMARK_UNTRACKED_GENERATED,
        "src/cmark_version.h",
        "src/cmark_export.h",
    )
    tracked_overlap = [p for p in out_of_git_paths if p in tracked_files]
    present_before = [p for p in CMARK_UNTRACKED_GENERATED if (checkout / p).exists()]
    clean_git = git_run(checkout, ["status", "--porcelain"], env).strip() == ""
    if tracked_overlap or present_before or not clean_git:
        raise RuntimeError(
            f"cmark hygiene check failed: tracked={tracked_overlap}, "
            f"present={present_before}, clean_git={clean_git}"
        )

    owners_map: dict[str, Any] = {}
    for rel in ("src/generated/cmark_options.h", "src/case_fold.inc"):
        res = run_cmd(
            [str(anneal_bin), "owners", rel, "--json"],
            checkout,
            env,
            timeout=timeout,
            log_path=logs_dir / f"cmark-owners-{Path(rel).name}.log",
        )
        if res["exit"] != 0:
            raise RuntimeError(f"anneal owners {rel} failed: {res['stderr']}")
        od = json.loads(res["stdout"])
        gen_inputs = od.get("generated_inputs", [])
        producers = sorted(
            {
                entry.get("producer")
                for entry in gen_inputs
                if isinstance(entry, dict) and entry.get("producer")
            }
        )
        owners_map[rel] = {
            "owned": bool(od.get("owned")),
            "package": od.get("package"),
            "producers": producers,
        }
        if not od.get("owned"):
            raise RuntimeError(f"anneal owners did not claim {rel}: {od}")

    records.append(
        {
            "schema_version": SCHEMA_VERSION,
            "suite": "cmark",
            "check": "hygiene_and_owners",
            "ok": True,
            "upstream_tree": upstream_tree,
            "out_of_git_paths": list(out_of_git_paths),
            "tracked_overlap": tracked_overlap,
            "present_before_setup": present_before,
            "clean_git": clean_git,
            "owners": owners_map,
        }
    )

    # 2. Managed graph cold verify, repeat cache reuse, and real CLI behavior with files absent
    cold_res = run_cmd(
        [str(anneal_bin), "verify", "--full", "--json"],
        checkout,
        env,
        timeout=timeout,
        log_path=logs_dir / "cmark-verify-cold.log",
    )
    cold = summarize_verify_json(cold_res)
    if not (cold["ok"] and cold["exit"] == 0 and cold["executed"] > 0 and cold["local_hits"] == 0):
        raise RuntimeError(f"cmark cold verify failed: {cold}")

    present_after_managed = [p for p in CMARK_UNTRACKED_GENERATED if (checkout / p).exists()]
    if present_after_managed:
        raise RuntimeError(
            f"managed build unexpectedly wrote checkout files: {present_after_managed}"
        )

    repeat_res = run_cmd(
        [str(anneal_bin), "verify", "--full", "--json"],
        checkout,
        env,
        timeout=timeout,
        log_path=logs_dir / "cmark-verify-repeat.log",
    )
    repeat = summarize_verify_json(repeat_res)
    if not (
        repeat["ok"]
        and repeat["exit"] == 0
        and repeat["executed"] == 0
        and repeat["local_hits"] == cold["actions"]
    ):
        raise RuntimeError(f"cmark repeat verify did not fully hit cache: {repeat}")

    ver_res = run_cmd(
        [str(anneal_bin), "run", "//:cmark", "--", "--version"],
        checkout,
        env,
        timeout=timeout,
        log_path=logs_dir / "cmark-run-version.log",
    )
    if ver_res["exit"] != 0 or "0.31.1" not in ver_res["stdout"]:
        raise RuntimeError(f"cmark --version check failed: {ver_res}")

    md_res = run_cmd(
        [str(anneal_bin), "run", "//:cmark"],
        checkout,
        env,
        stdin_text="**hello** _anneal_\n",
        timeout=timeout,
    )
    if md_res["exit"] != 0 or "<p><strong>hello</strong> <em>anneal</em></p>" not in md_res["stdout"]:
        raise RuntimeError(f"cmark markdown render failed: {md_res}")

    link_before = check_cmark_link_resolution(
        [str(anneal_bin), "run", "//:cmark"],
        checkout,
        env,
        expect_link=False,
        timeout=timeout,
    )

    records.append(
        {
            "schema_version": SCHEMA_VERSION,
            "suite": "cmark",
            "check": "managed_build_and_behavior",
            "ok": True,
            "cold": cold,
            "repeat": repeat,
            "present_after_managed": present_after_managed,
            "version_ok": True,
            "markdown_render_ok": True,
            "link_resolution_before_edit": link_before,
        }
    )

    # 3. Pre-setup native failure controls, anneal setup, native compilation, hand-edit protection
    pre_cc = run_cmd(
        [str(cc_bin), "-std=c99", "-fsyntax-only", "-Isrc", "-Isrc/generated", "src/utf8.c"],
        checkout,
        env,
        timeout=timeout,
        log_path=logs_dir / "cmark-pre-setup-cc.log",
    )
    pre_py = run_cmd(
        [str(python_bin), "-c", "import sys; sys.path.insert(0, 'test'); import cmark"],
        checkout,
        env,
        timeout=timeout,
        log_path=logs_dir / "cmark-pre-setup-py.log",
    )
    if pre_cc["exit"] == 0 or pre_py["exit"] == 0:
        raise RuntimeError(
            f"expected pre-setup native checks to fail: cc={pre_cc['exit']}, py={pre_py['exit']}"
        )

    check_before = run_cmd(
        [str(anneal_bin), "setup", "--check"],
        checkout,
        env,
        timeout=timeout,
        log_path=logs_dir / "cmark-setup-check-before.log",
    )
    stale_before = parse_setup_statuses(check_before["stdout"] + "\n" + check_before["stderr"])
    skipped_tracked = "Skipping tracked copies for //:tracked_generated" in (
        check_before["stdout"] + "\n" + check_before["stderr"]
    )
    if check_before["exit"] == 0 or sorted(stale_before.keys()) != sorted(CMARK_UNTRACKED_GENERATED):
        raise RuntimeError(
            f"unexpected pre-setup check output: exit={check_before['exit']}, stale={stale_before}"
        )

    setup_run = run_cmd(
        [str(anneal_bin), "setup"],
        checkout,
        env,
        timeout=timeout,
        log_path=logs_dir / "cmark-setup.log",
    )
    wrote_map = parse_setup_statuses(setup_run["stdout"] + "\n" + setup_run["stderr"])
    if setup_run["exit"] != 0 or sorted(wrote_map.keys()) != sorted(CMARK_UNTRACKED_GENERATED):
        raise RuntimeError(f"anneal setup failed: exit={setup_run['exit']}, wrote={wrote_map}")

    git_clean_after_setup = git_run(checkout, ["status", "--porcelain"], env).strip() == ""
    check_after = run_cmd(
        [str(anneal_bin), "setup", "--check"],
        checkout,
        env,
        timeout=timeout,
        log_path=logs_dir / "cmark-setup-check-after.log",
    )
    fresh_after = parse_setup_statuses(check_after["stdout"] + "\n" + check_after["stderr"])
    if (
        not git_clean_after_setup
        or check_after["exit"] != 0
        or any(v != "fresh" for v in fresh_after.values())
    ):
        raise RuntimeError(
            f"post-setup verification failed: clean={git_clean_after_setup}, "
            f"exit={check_after['exit']}, statuses={fresh_after}"
        )

    # Byte-for-byte parity with upstream Python table generators
    gen_cf = run_cmd(
        [str(python_bin), "tools/make_case_fold_inc.py"],
        checkout,
        env,
        stdin_text=(checkout / "data/CaseFolding.txt").read_text(encoding="utf-8"),
        timeout=timeout,
    )
    gen_ent = run_cmd(
        [str(python_bin), "tools/make_entities_inc.py"],
        checkout,
        env,
        timeout=timeout,
    )
    case_fold_exact = (checkout / "src/case_fold.inc").read_text(encoding="utf-8") == gen_cf["stdout"]
    entities_exact = (checkout / "src/entities.inc").read_text(encoding="utf-8") == gen_ent["stdout"]
    if not (case_fold_exact and entities_exact):
        raise RuntimeError(
            f"generated table parity mismatch: case_fold={case_fold_exact}, entities={entities_exact}"
        )

    # Post-setup native Python import + native C compilation & binary behavior check
    post_py = run_cmd(
        [
            str(python_bin),
            "-c",
            "import sys; sys.path.insert(0, 'test/generated'); "
            "import cmark_constants as c; "
            "assert c.CMARK_VERSION_STRING == '0.31.1' and c.CMARK_OPT_UNSAFE == (1 << 17)",
        ],
        checkout,
        env,
        timeout=timeout,
    )
    if post_py["exit"] != 0:
        raise RuntimeError(f"post-setup python constants import failed: {post_py['stderr']}")

    native_build_dir = run_dir / "cmark-native-build-0"
    native_exe = native_compile_cmark(
        checkout, native_build_dir, cc_bin, python_bin, env, timeout=timeout
    )
    native_link_before = check_cmark_link_resolution(
        [str(native_exe)], checkout, env, expect_link=False, timeout=timeout
    )

    # Hand-edit refusal protection (materialized untracked files are read-only by default)
    opt_h = checkout / "src/generated/cmark_options.h"
    opt_h_read_only = not os.access(opt_h, os.W_OK)
    opt_h.chmod(0o644)
    opt_h.write_text(opt_h.read_text(encoding="utf-8") + "\n/* local hand edit */\n", encoding="utf-8")
    hand_check = run_cmd([str(anneal_bin), "setup", "--check"], checkout, env, timeout=timeout)
    hand_setup = run_cmd([str(anneal_bin), "setup"], checkout, env, timeout=timeout)
    hand_preserved = "/* local hand edit */" in opt_h.read_text(encoding="utf-8")
    hand_managed = summarize_verify_json(
        run_cmd([str(anneal_bin), "verify", "--full", "--json"], checkout, env, timeout=timeout)
    )
    edit_reported = (
        hand_managed["exit"] == 1 and not hand_managed["ok"]
        and hand_managed["executed"] == 0 and not hand_managed["failed_actions"]
        and any(i["code"] == "edited_generated" and i["path"] == "src/generated/cmark_options.h"
                for i in hand_managed["generated_issues"])
    )
    if hand_check["exit"] == 0 or hand_setup["exit"] == 0 or not hand_preserved or not edit_reported:
        raise RuntimeError(
            f"hand-edit protection failed: check={hand_check['exit']}, "
            f"setup={hand_setup['exit']}, preserved={hand_preserved}, managed={hand_managed}"
        )
    # Remove hand-edited file and restore intact via setup
    opt_h.unlink()
    restore_setup = run_cmd([str(anneal_bin), "setup"], checkout, env, timeout=timeout)
    if restore_setup["exit"] != 0:
        raise RuntimeError(f"setup restore after hand-edit failed: {restore_setup['stderr']}")

    cmake_available = shutil.which("cmake", path=env.get("PATH")) is not None
    records.append(
        {
            "schema_version": SCHEMA_VERSION,
            "suite": "cmark",
            "check": "setup_and_native_compile",
            "ok": True,
            "pre_setup_cc_failed": pre_cc["exit"] != 0,
            "pre_setup_py_failed": pre_py["exit"] != 0,
            "skipped_tracked_group": skipped_tracked,
            "stale_before_setup": sorted(stale_before.keys()),
            "wrote_on_setup": sorted(wrote_map.keys()),
            "git_clean_after_setup": git_clean_after_setup,
            "case_fold_byte_exact": case_fold_exact,
            "entities_byte_exact": entities_exact,
            "post_setup_py_ok": True,
            "native_cc_compile_ok": True,
            "native_link_before_edit": native_link_before,
            "materialized_read_only": opt_h_read_only,
            "hand_edit_detected": hand_check["exit"] != 0,
            "hand_edit_refused_overwrite": hand_setup["exit"] != 0 and hand_preserved,
            "verify_reports_edited_generated": edit_reported,
            "cmake_on_host": cmake_available,
        }
    )

    # 4a. Authoritative Unicode table edit (data/CaseFolding.txt: U+1C89 -> U+1C8A)
    cf_path = checkout / "data/CaseFolding.txt"
    cf_text = cf_path.read_text(encoding="utf-8")
    if cf_text.count(CASE_FOLD_ANCHOR) != 1:
        raise RuntimeError("CaseFolding.txt anchor not unique")
    cf_path.write_text(
        cf_text.replace(CASE_FOLD_ANCHOR, CASE_FOLD_ANCHOR + CASE_FOLD_INSERT, 1),
        encoding="utf-8",
    )

    git_after_cf_edit = [
        ln.strip() for ln in git_run(checkout, ["status", "--porcelain"], env).splitlines() if ln.strip()
    ]
    if git_after_cf_edit != ["M data/CaseFolding.txt"]:
        raise RuntimeError(f"unexpected git status after CaseFolding edit: {git_after_cf_edit}")

    cf_affected = summarize_verify_json(
        run_cmd(
            [str(anneal_bin), "verify", "--json"],
            checkout,
            env,
            timeout=timeout,
            log_path=logs_dir / "cmark-edit-casefold-verify.log",
        )
    )
    if not (
        cf_affected["ok"]
        and cf_affected["exit"] == 0
        and cf_affected["executed"] > 0
        and cf_affected["local_hits"] > 0
    ):
        raise RuntimeError(f"affected verify after CaseFolding edit unexpected: {cf_affected}")

    managed_link_after = check_cmark_link_resolution(
        [str(anneal_bin), "run", "//:cmark"],
        checkout,
        env,
        expect_link=True,
        timeout=timeout,
    )

    cf_setup_check = run_cmd(
        [str(anneal_bin), "setup", "--check"],
        checkout,
        env,
        timeout=timeout,
        log_path=logs_dir / "cmark-edit-casefold-setup-check.log",
    )
    cf_statuses = parse_setup_statuses(cf_setup_check["stdout"] + "\n" + cf_setup_check["stderr"])
    stale_after_cf = sorted(k for k, v in cf_statuses.items() if v == "STALE")
    fresh_after_cf = sorted(k for k, v in cf_statuses.items() if v == "fresh")
    if cf_setup_check["exit"] == 0 or stale_after_cf != ["src/case_fold.inc"]:
        raise RuntimeError(
            f"expected only src/case_fold.inc stale after CaseFolding edit: {cf_statuses}"
        )

    cf_setup_refresh = run_cmd(
        [str(anneal_bin), "setup"],
        checkout,
        env,
        timeout=timeout,
        log_path=logs_dir / "cmark-edit-casefold-setup-refresh.log",
    )
    cf_refresh_statuses = parse_setup_statuses(
        cf_setup_refresh["stdout"] + "\n" + cf_setup_refresh["stderr"]
    )
    wrote_after_cf = sorted(k for k, v in cf_refresh_statuses.items() if v == "wrote")
    if cf_setup_refresh["exit"] != 0 or wrote_after_cf != ["src/case_fold.inc"]:
        raise RuntimeError(f"expected setup to refresh only src/case_fold.inc: {cf_refresh_statuses}")

    gen_cf_after = run_cmd(
        [str(python_bin), "tools/make_case_fold_inc.py"],
        checkout,
        env,
        stdin_text=cf_path.read_text(encoding="utf-8"),
        timeout=timeout,
    )
    cf_after_exact = (checkout / "src/case_fold.inc").read_text(encoding="utf-8") == gen_cf_after["stdout"]
    if not cf_after_exact:
        raise RuntimeError("refreshed src/case_fold.inc did not match generator output")

    native_build_dir_1 = run_dir / "cmark-native-build-1"
    native_exe_1 = native_compile_cmark(
        checkout, native_build_dir_1, cc_bin, python_bin, env, timeout=timeout
    )
    native_link_after = check_cmark_link_resolution(
        [str(native_exe_1)], checkout, env, expect_link=True, timeout=timeout
    )

    git_after_cf_refresh = [
        ln.strip() for ln in git_run(checkout, ["status", "--porcelain"], env).splitlines() if ln.strip()
    ]
    if git_after_cf_refresh != ["M data/CaseFolding.txt"]:
        raise RuntimeError(f"unexpected git status after setup refresh: {git_after_cf_refresh}")

    records.append(
        {
            "schema_version": SCHEMA_VERSION,
            "suite": "cmark",
            "check": "edit_case_folding_table",
            "ok": True,
            "git_status": git_after_cf_refresh,
            "affected_verify": cf_affected,
            "managed_link_after_edit": managed_link_after,
            "stale_detected": stale_after_cf,
            "fresh_preserved": fresh_after_cf,
            "refreshed_files": wrote_after_cf,
            "refreshed_table_byte_exact": cf_after_exact,
            "native_link_after_edit": native_link_after,
        }
    )

    # 4b. Authoritative Nickel header edit (config/cmark.ncl -> src/generated/cmark_options.h)
    ncl_path = checkout / "config/cmark.ncl"
    ncl_orig = ncl_path.read_text(encoding="utf-8")
    if ncl_orig.count(NICKEL_DOC_OLD) != 1:
        raise RuntimeError("config/cmark.ncl doc anchor not unique")
    ncl_path.write_text(ncl_orig.replace(NICKEL_DOC_OLD, NICKEL_DOC_NEW, 1), encoding="utf-8")

    ncl_verify = summarize_verify_json(
        run_cmd(
            [str(anneal_bin), "verify", "--json"],
            checkout,
            env,
            timeout=timeout,
            log_path=logs_dir / "cmark-edit-nickel-verify.log",
        )
    )
    # Changing option doc propagates to cmark_options.h and triggers tracked man-page drift test
    man_drift_caught = any("cmark_3_drift_test" in a for a in ncl_verify["failed_actions"])
    if ncl_verify["ok"] or not man_drift_caught:
        raise RuntimeError(
            f"expected Nickel doc edit to catch tracked man/man3/cmark.3 drift: {ncl_verify}"
        )

    ncl_setup_check = run_cmd(
        [str(anneal_bin), "setup", "--check"],
        checkout,
        env,
        timeout=timeout,
        log_path=logs_dir / "cmark-edit-nickel-setup-check.log",
    )
    ncl_statuses = parse_setup_statuses(ncl_setup_check["stdout"] + "\n" + ncl_setup_check["stderr"])
    ncl_stale = sorted(k for k, v in ncl_statuses.items() if v == "STALE")
    if ncl_setup_check["exit"] == 0 or ncl_stale != ["src/generated/cmark_options.h"]:
        raise RuntimeError(
            f"expected only src/generated/cmark_options.h stale after Nickel doc edit: {ncl_statuses}"
        )

    ncl_setup = run_cmd(
        [str(anneal_bin), "setup"],
        checkout,
        env,
        timeout=timeout,
        log_path=logs_dir / "cmark-edit-nickel-setup.log",
    )
    ncl_wrote = sorted(
        k
        for k, v in parse_setup_statuses(ncl_setup["stdout"] + "\n" + ncl_setup["stderr"]).items()
        if v == "wrote"
    )
    header_updated = "Default CommonMark options." in opt_h.read_text(encoding="utf-8")
    if ncl_setup["exit"] != 0 or ncl_wrote != ["src/generated/cmark_options.h"] or not header_updated:
        raise RuntimeError(
            f"expected setup to refresh src/generated/cmark_options.h cleanly: "
            f"wrote={ncl_wrote}, updated={header_updated}"
        )

    mat_check = run_cmd(
        [str(anneal_bin), "materialize", "--check"],
        checkout,
        env,
        timeout=timeout,
        log_path=logs_dir / "cmark-edit-nickel-materialize-check.log",
    )
    mat_statuses = parse_setup_statuses(mat_check["stdout"] + "\n" + mat_check["stderr"])
    if mat_check["exit"] == 0 or mat_statuses.get("man/man3/cmark.3") != "STALE":
        raise RuntimeError(f"expected materialize --check to flag man/man3/cmark.3: {mat_statuses}")

    # Revert config/cmark.ncl and verify clean recovery
    ncl_path.write_text(ncl_orig, encoding="utf-8")
    ncl_revert_setup = run_cmd([str(anneal_bin), "setup"], checkout, env, timeout=timeout)
    ncl_revert_verify = summarize_verify_json(
        run_cmd([str(anneal_bin), "verify", "--json"], checkout, env, timeout=timeout)
    )
    if ncl_revert_setup["exit"] != 0 or not ncl_revert_verify["ok"]:
        raise RuntimeError(
            f"revert after Nickel edit failed: setup={ncl_revert_setup['exit']}, "
            f"verify={ncl_revert_verify}"
        )

    records.append(
        {
            "schema_version": SCHEMA_VERSION,
            "suite": "cmark",
            "check": "edit_nickel_header_and_tracked_boundary",
            "ok": True,
            "man_page_drift_caught": man_drift_caught,
            "stale_header_detected": ncl_stale,
            "refreshed_header": ncl_wrote,
            "header_contains_updated_doc": header_updated,
            "tracked_man_flagged_by_materialize_check": mat_statuses.get("man/man3/cmark.3") == "STALE",
            "revert_verify_ok": ncl_revert_verify["ok"],
        }
    )

    return records


def _list_descendants(root_pid: int) -> list[int]:
    res = subprocess.run(
        ["ps", "-eo", "pid=,ppid="],
        capture_output=True,
        text=True,
        check=False,
    )
    by_parent: dict[int, list[int]] = {}
    for line in res.stdout.splitlines():
        parts = line.split()
        if len(parts) == 2 and parts[0].isdigit() and parts[1].isdigit():
            pid_i, ppid_i = int(parts[0]), int(parts[1])
            by_parent.setdefault(ppid_i, []).append(pid_i)
    seen: list[int] = []
    stack = list(by_parent.get(root_pid, []))
    while stack:
        cur = stack.pop()
        if cur not in seen:
            seen.append(cur)
            stack.extend(by_parent.get(cur, []))
    return seen


def _pid_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True


def _kill_process_group(pid: int, sig: int) -> None:
    try:
        os.killpg(os.getpgid(pid), sig)
    except ProcessLookupError:
        pass


def _process_group_alive(pgid: int) -> bool:
    try:
        os.killpg(pgid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True


def run_rust_suite(
    *,
    anneal_bin: Path,
    base_env: dict[str, str],
    source_cargo_home: Path,
    run_dir: Path,
    logs_dir: Path,
    crates: int,
    modules_per_crate: int,
    agents: int,
    machine_jobs: int,
    timeout: int,
) -> list[dict[str, Any]]:
    """Run lightweight large-Rust workspace acceptance checks reusing existing harnesses."""
    ble = runpy.run_path(str(SCRIPTS_DIR / "bench-large-edits.py"))
    sw = runpy.run_path(str(SCRIPTS_DIR / "stress-worktrees.py"))

    records: list[dict[str, Any]] = []
    rust_dir = run_dir / "rust"
    rust_dir.mkdir(parents=True)

    # 1. Seed offline registry cache, audit 34 pinned crates, generate workspace & lockfile
    template_cargo_home = rust_dir / "template-cargo-home"
    template_seed = ble["seed_cargo_home"](
        ble["CARGO_EXTERNAL_LOCK"], source_cargo_home, template_cargo_home
    )
    if not template_seed["cargo_offline_ready"]:
        raise RuntimeError(f"offline cargo seeding incomplete: {template_seed}")
    audit = ble["audit_registry_crates"](
        ble["CARGO_EXTERNAL_LOCK"], template_cargo_home, template_seed["index_dir"]
    )
    if not audit["safe_for_empty_vendor_macro_inputs"]:
        raise RuntimeError(f"registry audit failed: {audit}")

    template_dir = rust_dir / "template-ws"
    ws_info = ble["generate_workspace_template"](
        template_dir,
        crate_count=crates,
        modules_per_crate=modules_per_crate,
    )
    lock_info = ble["generate_offline_lockfile"](
        template_dir, template_cargo_home, base_env, ble["CARGO_EXTERNAL_LOCK"]
    )
    (template_dir / ".gitignore").write_text("/target/\n/.anneal/\n", encoding="utf-8")
    shutil.rmtree(template_cargo_home)

    names = list(ble["AGENT_NAMES"][:agents])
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
    anneal_test_cmd = [
        str(anneal_bin),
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
        str(machine_jobs),
    ]

    # Prepare committed isolated Git worktrees for both modes (cargo + dependencies)
    mode_dirs: dict[str, Path] = {}
    trees_by_mode: dict[str, list[Path]] = {}
    env_makers: dict[str, Any] = {}
    for mode in ("cargo", "dependencies"):
        mdir = rust_dir / f"mode-{mode}"
        mdir.mkdir()
        mode_dirs[mode] = mdir
        seed_info = ble["seed_cargo_home"](
            template_dir / "Cargo.lock", source_cargo_home, mdir / "cargo-home"
        )
        if mode == "cargo" and not seed_info["cargo_offline_ready"]:
            raise RuntimeError(f"offline cargo seeding failed for cargo: {seed_info}")
        if mode != "cargo" and not seed_info["anneal_offline_ready"]:
            raise RuntimeError(f"offline cargo seeding failed for anneal: {seed_info}")

        trees = ble["prepare_worktrees"](template_dir, mdir / "trees", names, mode, base_env)
        # Commit baseline in every worktree so Git diff / `anneal verify` affected mode works cleanly.
        for tree in trees:
            git_run(tree, ["add", "."], base_env)
            git_run(tree, ["commit", "-q", "-m", "workspace baseline"], base_env)
        trees_by_mode[mode] = trees

        def _make_env(m: str, d: Path):
            shared = dict(
                base_env,
                XDG_CONFIG_HOME=str(d / "xdg-config"),
                XDG_CACHE_HOME=str(d / "xdg-cache"),
                CARGO_HOME=str(d / "cargo-home"),
            )
            if m == "cargo":
                shared["CARGO_INCREMENTAL"] = "1"
                return lambda tree: dict(shared, CARGO_TARGET_DIR=str(tree / "target"))
            shared["ANNEAL_STORE_DIR"] = str(d / "anneal-store")
            return lambda _tree: shared

        env_makers[mode] = _make_env(mode, mdir)

    shutil.rmtree(template_dir)

    ws_meta = {
        "local_crates": ws_info["local_crates"],
        "registry_crates": lock_info["registry_crates"],
        "fanout_crates": ws_info["fanout_crates"],
        "independent_crates": ws_info["independent_crates"],
        "modules_per_crate": ws_info["modules_per_crate"],
        "rust_files": ws_info["rust_files"],
        "agents": agents,
        "machine_jobs": machine_jobs,
    }

    # Prime cargo and anneal stores (seed alpha first on anneal so peers reuse shared registry cache)
    prime_wall: dict[str, float] = {}
    for mode in ("cargo", "dependencies"):
        trees = trees_by_mode[mode]
        prime_revs = {t.name: "init-fanout" for t in trees}
        if mode == "cargo":
            run_cmd(
                ["cargo", "fetch", "--locked", "--offline"],
                trees[0],
                env_makers[mode](trees[0]),
                timeout=timeout,
            )
            m = ble["run_batch"](
                "cargo",
                trees,
                cargo_cmd,
                env_makers[mode],
                revisions=prime_revs,
                expected_compiled_crates=("ws-fanout", "ws-app"),
            )
            prime_wall[mode] = m["wall_s"]
        else:
            m0 = ble["run_batch"](
                "dependencies",
                [trees[0]],
                anneal_test_cmd,
                env_makers[mode],
                revisions={trees[0].name: "init-fanout"},
                expected_anneal_state="cold",
            )
            m1 = ble["run_batch"](
                "dependencies",
                trees[1:],
                anneal_test_cmd,
                env_makers[mode],
                revisions={t.name: "init-fanout" for t in trees[1:]},
                expected_anneal_state="cold",
            )
            prime_wall[mode] = round(m0["wall_s"] + m1["wall_s"], 3)

    records.append(
        {
            "schema_version": SCHEMA_VERSION,
            "suite": "rust",
            "check": "workspace_setup_and_prime",
            "ok": True,
            "workspace": ws_meta,
            "audit": {
                "registry_crates_checked": audit["registry_crates_checked"],
                "registry_proc_macros": audit["registry_proc_macros"],
                "registry_build_script_count": len(audit["registry_build_scripts"]),
                "safe_for_empty_vendor_macro_inputs": audit["safe_for_empty_vendor_macro_inputs"],
            },
            "prime_wall_s": prime_wall,
        }
    )

    # 2. Affected verification (`anneal plan` + `anneal verify` + `anneal verify --quick`)
    alpha = trees_by_mode["dependencies"][0]
    alpha_env = env_makers["dependencies"](alpha)
    quick_flags = [
        "--exec-mode",
        "incremental",
        "--incremental-tests",
        "true",
        "--reuse-vendor",
        "true",
        "--machine-jobs",
        str(machine_jobs),
    ]

    # 2a. Clean working tree -> affected verify is a 0-action pass
    clean_res = run_cmd(
        [str(anneal_bin), "verify", "--json"],
        alpha,
        alpha_env,
        timeout=timeout,
        log_path=logs_dir / "rust-affected-clean.log",
    )
    clean_v = summarize_verify_json(clean_res)
    if not (clean_v["ok"] and clean_v["exit"] == 0 and clean_v["actions"] == 0 and clean_v["mode"] == "affected"):
        raise RuntimeError(f"clean affected verify unexpected: {clean_v}")

    # 2b. Leaf edit (broken -> caught by verify --quick -> repaired -> passes)
    ble["apply_leaf_edit"](
        alpha,
        leaf_actual="aff-leaf-bad",
        leaf_expected="aff-leaf-good",
        fanout_expected_tag="init-fanout",
    )
    leaf_plan_raw = run_cmd(
        [str(anneal_bin), "plan", "--json"],
        alpha,
        alpha_env,
        timeout=timeout,
        log_path=logs_dir / "rust-affected-leaf-plan.log",
    )
    leaf_plan = json.loads(leaf_plan_raw["stdout"])
    leaf_focused = [
        s["target"]
        for s in leaf_plan.get("suggestions", [])
        if isinstance(s.get("target"), str) and s["target"].startswith("//:ws[test:")
    ]
    if leaf_focused != ["//:ws[test:unit:ws-app]"]:
        raise RuntimeError(f"leaf plan focused targets unexpected: {leaf_focused}")

    leaf_fail_v = summarize_verify_json(
        run_cmd(
            [str(anneal_bin), "verify", "--quick", "--json", *quick_flags],
            alpha,
            alpha_env,
            timeout=timeout,
            log_path=logs_dir / "rust-affected-leaf-fail.log",
        )
    )
    if leaf_fail_v["ok"] or leaf_fail_v["exit"] != 1:
        raise RuntimeError(f"expected leaf verify --quick to fail: {leaf_fail_v}")

    ble["apply_leaf_edit"](
        alpha,
        leaf_actual="aff-leaf-fixed",
        leaf_expected="aff-leaf-fixed",
        fanout_expected_tag="init-fanout",
    )
    leaf_pass_v = summarize_verify_json(
        run_cmd(
            [str(anneal_bin), "verify", "--quick", "--json", *quick_flags],
            alpha,
            alpha_env,
            timeout=timeout,
            log_path=logs_dir / "rust-affected-leaf-pass.log",
        )
    )
    if not (leaf_pass_v["ok"] and leaf_pass_v["exit"] == 0):
        raise RuntimeError(f"expected repaired leaf verify --quick to pass: {leaf_pass_v}")

    # 2c. Fanout-only edit (WITHOUT editing ws-app -> affected propagation catches downstream ws-app!)
    git_run(alpha, ["checkout", "--", "."], alpha_env)
    fan_file = alpha / "crates/ws-fanout/src/edit_target.rs"
    ble["write_text_fresh"](fan_file, ble["render_fanout_edit_target"]("aff-fanout-only"))
    fan_plan_raw = run_cmd(
        [str(anneal_bin), "plan", "--json"],
        alpha,
        alpha_env,
        timeout=timeout,
        log_path=logs_dir / "rust-affected-fanout-plan.log",
    )
    fan_plan = json.loads(fan_plan_raw["stdout"])
    fan_focused = [
        s["target"]
        for s in fan_plan.get("suggestions", [])
        if isinstance(s.get("target"), str) and s["target"].startswith("//:ws[test:")
    ]
    if "//:ws[test:unit:ws-fanout]" not in fan_focused or "//:ws[test:unit:ws-app]" not in fan_focused:
        raise RuntimeError(
            f"fanout-only plan missed ws-fanout or downstream ws-app: {fan_focused}"
        )

    fan_fail_v = summarize_verify_json(
        run_cmd(
            [str(anneal_bin), "verify", "--quick", "--json", *quick_flags],
            alpha,
            alpha_env,
            timeout=timeout,
            log_path=logs_dir / "rust-affected-fanout-fail.log",
        )
    )
    if fan_fail_v["ok"] or fan_fail_v["exit"] != 1:
        raise RuntimeError(f"expected fanout-only verify --quick to fail downstream ws-app: {fan_fail_v}")

    ble["apply_leaf_edit"](
        alpha,
        leaf_actual="init-leaf",
        leaf_expected="init-leaf",
        fanout_expected_tag="aff-fanout-only",
    )
    fan_pass_v = summarize_verify_json(
        run_cmd(
            [str(anneal_bin), "verify", "--quick", "--json", *quick_flags],
            alpha,
            alpha_env,
            timeout=timeout,
            log_path=logs_dir / "rust-affected-fanout-pass.log",
        )
    )
    if not (fan_pass_v["ok"] and fan_pass_v["exit"] == 0):
        raise RuntimeError(f"expected repaired fanout verify --quick to pass: {fan_pass_v}")

    # 2d. Independent non-fanout crate edit -> plan excludes ws-fanout
    git_run(alpha, ["checkout", "--", "."], alpha_env)
    indep_crate = [
        c for c in ws_info["topology"]["independent_crates"] if c.startswith("ws-dom-")
    ][0]
    indep_file = alpha / f"crates/{indep_crate}/src/m00.rs"
    ble["write_text_fresh"](indep_file, indep_file.read_text(encoding="utf-8") + "\n// probe\n")
    indep_plan = json.loads(
        run_cmd(
            [str(anneal_bin), "plan", "--json"],
            alpha,
            alpha_env,
            timeout=timeout,
            log_path=logs_dir / "rust-affected-indep-plan.log",
        )["stdout"]
    )
    indep_focused = [
        s["target"]
        for s in indep_plan.get("suggestions", [])
        if isinstance(s.get("target"), str) and s["target"].startswith("//:ws[test:")
    ]
    indep_excludes_fanout = "//:ws[test:unit:ws-fanout]" not in indep_focused
    indep_includes_self = f"//:ws[test:unit:{indep_crate}]" in indep_focused
    if not (indep_includes_self and indep_excludes_fanout):
        raise RuntimeError(
            f"independent crate plan unexpected ({indep_crate}): {indep_focused}"
        )
    git_run(alpha, ["checkout", "--", "."], alpha_env)

    records.append(
        {
            "schema_version": SCHEMA_VERSION,
            "suite": "rust",
            "check": "verify_affected",
            "ok": True,
            "clean_tree": clean_v,
            "leaf_plan_focused": leaf_focused,
            "leaf_fail_caught": not leaf_fail_v["ok"] and leaf_fail_v["exit"] == 1,
            "leaf_repaired_pass": leaf_pass_v["ok"] and leaf_pass_v["exit"] == 0,
            "fanout_only_plan_focused_count": len(fan_focused),
            "fanout_only_includes_ws_app": "//:ws[test:unit:ws-app]" in fan_focused,
            "fanout_only_downstream_fail_caught": not fan_fail_v["ok"] and fan_fail_v["exit"] == 1,
            "fanout_repaired_pass": fan_pass_v["ok"] and fan_pass_v["exit"] == 0,
            "independent_crate": indep_crate,
            "independent_plan_focused_count": len(indep_focused),
            "independent_excludes_ws_fanout": indep_excludes_fanout,
        }
    )

    # 3. Simultaneous conflicting isolated worktrees + exact parity vs native Cargo
    current_fan: dict[str, dict[str, str]] = {
        m: {t.name: "init-fanout" for t in trees_by_mode[m]} for m in ("cargo", "dependencies")
    }
    wave_summaries: list[dict[str, Any]] = []

    waves = (
        "leaf_pass",
        "fanout_pass",
        "conflict_fail_leaf",
        "conflict_fail_fanout",
        "conflict_recover",
    )
    for wave in waves:
        per_mode: dict[str, dict[str, Any]] = {}
        for mode in ("cargo", "dependencies"):
            trees = trees_by_mode[mode]
            revs: dict[str, str] = {}
            exp_outcomes: dict[str, str] = {}
            exp_tokens: dict[str, tuple[str, ...]] = {}
            all_fail_tokens: dict[str, tuple[str, str]] = {}

            for idx, tree in enumerate(trees):
                if wave == "leaf_pass":
                    ltag = f"acc-leaf-{tree.name}"
                    revs[tree.name] = ltag
                    exp_outcomes[tree.name] = "pass"
                    ble["apply_leaf_edit"](
                        tree,
                        leaf_actual=ltag,
                        leaf_expected=ltag,
                        fanout_expected_tag=current_fan[mode][tree.name],
                    )
                elif wave == "fanout_pass":
                    ftag = f"acc-fan-{tree.name}"
                    ltag = f"acc-fanleaf-{tree.name}"
                    revs[tree.name] = ftag
                    exp_outcomes[tree.name] = "pass"
                    current_fan[mode][tree.name] = ftag
                    ble["apply_fanout_edit"](
                        tree,
                        fanout_actual_tag=ftag,
                        fanout_expected_tag=ftag,
                        leaf_tag=ltag,
                    )
                elif wave == "conflict_fail_leaf":
                    should_fail = idx % 2 == 1
                    exp_outcomes[tree.name] = "fail" if should_fail else "pass"
                    if should_fail:
                        actual = f"cfl-actual-{tree.name}"
                        expected = f"cfl-expect-{tree.name}"
                        exp_tokens[tree.name] = (actual, expected)
                        all_fail_tokens[tree.name] = (actual, expected)
                    else:
                        actual = expected = f"cfl-pass-{tree.name}"
                    revs[tree.name] = actual
                    ble["apply_leaf_edit"](
                        tree,
                        leaf_actual=actual,
                        leaf_expected=expected,
                        fanout_expected_tag=current_fan[mode][tree.name],
                    )
                elif wave == "conflict_fail_fanout":
                    should_fail = idx % 2 == 0
                    exp_outcomes[tree.name] = "fail" if should_fail else "pass"
                    ltag = f"cff-leaf-{tree.name}"
                    if should_fail:
                        actual = f"cff-actual-{tree.name}"
                        expected = f"cff-expect-{tree.name}"
                        exp_tokens[tree.name] = (actual, expected)
                        all_fail_tokens[tree.name] = (actual, expected)
                    else:
                        actual = expected = f"cff-pass-{tree.name}"
                    revs[tree.name] = actual
                    current_fan[mode][tree.name] = actual
                    ble["apply_fanout_edit"](
                        tree,
                        fanout_actual_tag=actual,
                        fanout_expected_tag=expected,
                        leaf_tag=ltag,
                    )
                else:
                    # conflict_recover: swap bravo onto alpha's prior passing fanout tag
                    # while alpha & charlie take fresh recovering tags.
                    ftag = "acc-fan-alpha" if idx == 1 else f"acc-rec-{tree.name}"
                    ltag = f"acc-rec-leaf-{tree.name}"
                    revs[tree.name] = ftag
                    exp_outcomes[tree.name] = "pass"
                    current_fan[mode][tree.name] = ftag
                    ble["apply_fanout_edit"](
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
                for agent in exp_tokens
            }
            is_leaf_wave = wave in ("leaf_pass", "conflict_fail_leaf")
            exp_compiled = ("ws-app",) if is_leaf_wave else ("ws-fanout", "ws-app")
            min_units = (
                1
                if wave == "leaf_pass"
                else (ws_info["fanout_crates"] if wave == "fanout_pass" else None)
            )
            metrics = ble["run_batch"](
                mode,
                trees,
                cargo_cmd if mode == "cargo" else anneal_test_cmd,
                env_makers[mode],
                expected_outcomes=exp_outcomes,
                revisions=revs,
                expected_tokens_by_agent=exp_tokens,
                forbidden_tokens_by_agent=forbidden_tokens,
                expected_compiled_crates=exp_compiled,
                min_compiled_units=min_units,
                expected_anneal_state="dependencies" if mode == "dependencies" else None,
            )
            per_mode[mode] = {
                "wall_s": metrics["wall_s"],
                "cpu_children_s": metrics["cpu_children_s"],
                "outcomes": {j["agent"]: j["observed_outcome"] for j in metrics["jobs"]},
                "all_verified": all(j.get("result_verified") for j in metrics["jobs"]),
                "compiled_units_by_agent": (
                    {j["agent"]: j.get("compiled_units") for j in metrics["jobs"]}
                    if mode == "cargo"
                    else None
                ),
                "rustc_hits_by_agent": (
                    {j["agent"]: j.get("hits") for j in metrics["jobs"]}
                    if mode == "dependencies"
                    else None
                ),
                "rustc_misses_by_agent": (
                    {j["agent"]: j.get("misses") for j in metrics["jobs"]}
                    if mode == "dependencies"
                    else None
                ),
                "workspace_test_hits_by_agent": (
                    {j["agent"]: j.get("workspace_test_hits") for j in metrics["jobs"]}
                    if mode == "dependencies"
                    else None
                ),
            }

        parity_ok = (
            per_mode["cargo"]["outcomes"] == per_mode["dependencies"]["outcomes"]
            and per_mode["cargo"]["all_verified"]
            and per_mode["dependencies"]["all_verified"]
        )
        if not parity_ok:
            raise RuntimeError(f"Cargo vs Anneal parity failed on wave {wave}: {per_mode}")
        wave_summaries.append(
            {
                "wave": wave,
                "parity_ok": parity_ok,
                "cargo": per_mode["cargo"],
                "anneal": per_mode["dependencies"],
            }
        )

    records.append(
        {
            "schema_version": SCHEMA_VERSION,
            "suite": "rust",
            "check": "concurrent_worktrees_and_cargo_parity",
            "ok": True,
            "agents": names,
            "waves": wave_summaries,
        }
    )

    # 4a. In-flight SIGTERM cancellation cleanup & peer/self recovery on shared store
    anneal_trees = trees_by_mode["dependencies"]
    alpha, bravo = anneal_trees[0], anneal_trees[1]
    store_dir = mode_dirs["dependencies"] / "anneal-store"

    # Give alpha a fresh fanout edit so real compilation runs long enough to interrupt cleanly.
    ble["apply_fanout_edit"](
        alpha,
        fanout_actual_tag="sigterm-fan-alpha",
        fanout_expected_tag="sigterm-fan-alpha",
        leaf_tag="sigterm-leaf-alpha",
    )
    proc = subprocess.Popen(
        anneal_test_cmd,
        cwd=str(alpha),
        env=env_makers["dependencies"](alpha),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        start_new_session=True,
    )
    pgid = os.getpgid(proc.pid)
    sandbox_seen = False
    recorded_descendants: list[int] = []
    deadline = time.monotonic() + 20.0
    while time.monotonic() < deadline and proc.poll() is None:
        desc = _list_descendants(proc.pid)
        if sw["has_any_sandbox_for_pid"](alpha, proc.pid):
            sandbox_seen = True
        if desc or sandbox_seen:
            time.sleep(0.05)
            recorded_descendants = sorted(set(desc) | set(_list_descendants(proc.pid)))
            break
        time.sleep(0.02)

    interrupted_in_flight = proc.poll() is None
    if interrupted_in_flight:
        os.kill(proc.pid, signal.SIGTERM)
    try:
        proc.communicate(timeout=30)
    except subprocess.TimeoutExpired:
        _kill_process_group(proc.pid, signal.SIGKILL)
        proc.communicate(timeout=10)
        raise RuntimeError("anneal did not exit within 30s of SIGTERM")

    if not interrupted_in_flight or proc.returncode == 0:
        raise RuntimeError(
            f"expected SIGTERM to interrupt build in flight: "
            f"interrupted={interrupted_in_flight}, rc={proc.returncode}, "
            f"sandbox_seen={sandbox_seen}, descendants_seen={len(recorded_descendants)}"
        )

    # Wait briefly for any exiting descendants/process-group members to settle
    settle_deadline = time.monotonic() + 5.0
    while time.monotonic() < settle_deadline and (
        _process_group_alive(pgid) or any(_pid_alive(p) for p in recorded_descendants)
    ):
        time.sleep(0.05)
    pgrp_alive_after = _process_group_alive(pgid)
    surviving_descendants = [p for p in recorded_descendants if _pid_alive(p)]
    if pgrp_alive_after or surviving_descendants:
        _kill_process_group(pgid, signal.SIGKILL)
        for p in surviving_descendants:
            try:
                os.kill(p, signal.SIGKILL)
            except ProcessLookupError:
                pass
        raise RuntimeError(
            f"descendant process survived SIGTERM: pgrp={pgrp_alive_after}, "
            f"surviving={surviving_descendants}"
        )

    sandbox_leftover = sw["has_any_sandbox_for_pid"](alpha, proc.pid)
    claim_paths = list((store_dir / "claims").glob("*")) if (store_dir / "claims").is_dir() else []
    store_lock_path = store_dir / "lock"
    locked_after_sigterm = sw["count_locked"](
        ([store_lock_path] if store_lock_path.exists() else []) + claim_paths
    )

    # Immediately verify both the interrupted worktree AND a peer worktree recover cleanly!
    ble["apply_leaf_edit"](
        bravo,
        leaf_actual="post-sigterm-bravo",
        leaf_expected="post-sigterm-bravo",
        fanout_expected_tag=current_fan["dependencies"][bravo.name],
    )
    rec_batch = ble["run_batch"](
        "dependencies",
        [alpha, bravo],
        anneal_test_cmd,
        env_makers["dependencies"],
        revisions={alpha.name: "sigterm-fan-alpha", bravo.name: "post-sigterm-bravo"},
        expected_anneal_state="dependencies",
    )
    if not all(j.get("result_verified") for j in rec_batch["jobs"]) or locked_after_sigterm != 0:
        raise RuntimeError(
            f"post-SIGTERM recovery failed: locked={locked_after_sigterm}, jobs={rec_batch['jobs']}"
        )

    # 4b. Warm-tree prune (`anneal cache gc --warm-max-age-days 0`) + CAS-backed recovery
    stats_before_res = run_cmd(
        [str(anneal_bin), "cache", "stats"], alpha, alpha_env, timeout=timeout
    )
    stats_before = sw["parse_cache_stats"](stats_before_res["stdout"])
    gc_res = run_cmd(
        [str(anneal_bin), "cache", "gc", "--warm-max-age-days", "0"],
        alpha,
        alpha_env,
        timeout=timeout,
        log_path=logs_dir / "rust-warm-prune-gc.log",
    )
    if gc_res["exit"] != 0:
        raise RuntimeError(f"cache gc --warm-max-age-days 0 failed: {gc_res['stderr']}")
    stats_after_res = run_cmd(
        [str(anneal_bin), "cache", "stats"], alpha, alpha_env, timeout=timeout
    )
    stats_after = sw["parse_cache_stats"](stats_after_res["stdout"])
    if stats_after["warm_trees"] != 0 or stats_after["blobs"] == 0:
        raise RuntimeError(
            f"warm-tree prune unexpected stats: before={stats_before}, after={stats_after}"
        )

    ble["apply_leaf_edit"](
        alpha,
        leaf_actual="post-warm-prune-alpha",
        leaf_expected="post-warm-prune-alpha",
        fanout_expected_tag="sigterm-fan-alpha",
    )
    prune_rec = ble["run_batch"](
        "dependencies",
        [alpha],
        anneal_test_cmd,
        env_makers["dependencies"],
        revisions={alpha.name: "post-warm-prune-alpha"},
    )
    prune_job = prune_rec["jobs"][0]
    if not prune_job.get("result_verified") or prune_job.get("hits", 0) <= 0:
        raise RuntimeError(f"post-warm-prune recovery unexpected: {prune_job}")

    records.append(
        {
            "schema_version": SCHEMA_VERSION,
            "suite": "rust",
            "check": "recovery_sigterm_and_warm_prune",
            "ok": True,
            "sigterm": {
                "sandbox_seen_before_signal": sandbox_seen,
                "descendants_seen_before_signal": len(recorded_descendants),
                "surviving_descendants_after": len(surviving_descendants),
                "interrupted_in_flight": interrupted_in_flight,
                "returncode": proc.returncode,
                "pgrp_alive_after": pgrp_alive_after,
                "sandbox_leftover": sandbox_leftover,
                "locked_store_files_after": locked_after_sigterm,
                "post_sigterm_recovery_wall_s": rec_batch["wall_s"],
                "post_sigterm_agents_verified": all(
                    j.get("result_verified") for j in rec_batch["jobs"]
                ),
            },
            "warm_prune": {
                "stats_before": stats_before,
                "stats_after": stats_after,
                "recovery_wall_s": prune_rec["wall_s"],
                "recovery_rustc_hits": prune_job.get("hits"),
                "recovery_rustc_misses": prune_job.get("misses"),
                "recovery_workspace_test_hits": prune_job.get("workspace_test_hits"),
                "recovery_state": prune_job.get("cargo_test", {}).get("state"),
                "recovery_verified": bool(prune_job.get("result_verified")),
            },
        }
    )

    return records


def validate_records(records: list[dict[str, Any]]) -> None:
    """Validate structural completeness and assertions across a full JSONL record stream."""
    if not records:
        raise ValueError("empty acceptance record stream")
    meta = records[0]
    if meta.get("type") != "meta":
        raise ValueError(f"first record must be type='meta', got {meta.get('type')!r}")
    if meta.get("schema_version") != SCHEMA_VERSION:
        raise ValueError(f"unsupported schema_version: {meta.get('schema_version')!r}")

    by_key = {
        (r.get("suite"), r.get("check")): r
        for r in records[1:]
        if r.get("suite") and r.get("check")
    }
    suites = set(meta.get("suites", []))
    if "cmark" in suites:
        for chk in (
            "hygiene_and_owners",
            "managed_build_and_behavior",
            "setup_and_native_compile",
            "edit_case_folding_table",
            "edit_nickel_header_and_tracked_boundary",
        ):
            rec = by_key.get(("cmark", chk))
            if rec is None or not rec.get("ok"):
                raise ValueError(f"missing or failed cmark check {chk!r}: {rec}")
        hyg = by_key[("cmark", "hygiene_and_owners")]
        if hyg["upstream_tree"] != EXPECTED_CMARK_TREE or hyg["tracked_overlap"] or hyg["present_before_setup"]:
            raise ValueError(f"invalid cmark hygiene record: {hyg}")
        mb = by_key[("cmark", "managed_build_and_behavior")]
        if mb["cold"]["local_hits"] != 0 or mb["repeat"]["executed"] != 0:
            raise ValueError(f"invalid cmark cache reuse record: {mb}")
        if mb["repeat"]["local_hits"] != mb["cold"]["actions"]:
            raise ValueError(f"cmark repeat did not hit every action: {mb}")
        if mb["link_resolution_before_edit"]["expect_link"] is not False:
            raise ValueError("expected link_resolution_before_edit expect_link=False")
        setup = by_key[("cmark", "setup_and_native_compile")]
        for flag in (
            "pre_setup_cc_failed",
            "pre_setup_py_failed",
            "skipped_tracked_group",
            "git_clean_after_setup",
            "case_fold_byte_exact",
            "entities_byte_exact",
            "native_cc_compile_ok",
            "hand_edit_detected",
            "hand_edit_refused_overwrite",
            "verify_reports_edited_generated",
        ):
            if not setup.get(flag):
                raise ValueError(f"cmark setup check flag {flag!r} was not true")
        cf = by_key[("cmark", "edit_case_folding_table")]
        if cf["git_status"] != ["M data/CaseFolding.txt"] or cf["stale_detected"] != ["src/case_fold.inc"]:
            raise ValueError(f"cmark CaseFolding edit record invalid: {cf}")
        if not cf["managed_link_after_edit"]["ok"] or not cf["native_link_after_edit"]["ok"]:
            raise ValueError("cmark post-edit link resolution did not pass")
        ncl = by_key[("cmark", "edit_nickel_header_and_tracked_boundary")]
        if (
            not ncl["man_page_drift_caught"]
            or ncl["stale_header_detected"] != ["src/generated/cmark_options.h"]
            or not ncl["header_contains_updated_doc"]
            or not ncl["tracked_man_flagged_by_materialize_check"]
            or not ncl["revert_verify_ok"]
        ):
            raise ValueError(f"cmark Nickel edit record invalid: {ncl}")

    if "rust" in suites:
        for chk in (
            "workspace_setup_and_prime",
            "verify_affected",
            "concurrent_worktrees_and_cargo_parity",
            "recovery_sigterm_and_warm_prune",
        ):
            rec = by_key.get(("rust", chk))
            if rec is None or not rec.get("ok"):
                raise ValueError(f"missing or failed rust check {chk!r}: {rec}")
        aff = by_key[("rust", "verify_affected")]
        for flag in (
            "leaf_fail_caught",
            "leaf_repaired_pass",
            "fanout_only_includes_ws_app",
            "fanout_only_downstream_fail_caught",
            "fanout_repaired_pass",
            "independent_excludes_ws_fanout",
        ):
            if not aff.get(flag):
                raise ValueError(f"rust affected check flag {flag!r} was not true")
        par = by_key[("rust", "concurrent_worktrees_and_cargo_parity")]
        waves = {w["wave"]: w for w in par["waves"]}
        for name in (
            "leaf_pass",
            "fanout_pass",
            "conflict_fail_leaf",
            "conflict_fail_fanout",
            "conflict_recover",
        ):
            if name not in waves or not waves[name].get("parity_ok"):
                raise ValueError(f"rust parity wave {name!r} missing or failed")
        recov = by_key[("rust", "recovery_sigterm_and_warm_prune")]
        st = recov["sigterm"]
        if (
            not st.get("interrupted_in_flight")
            or st.get("returncode") == 0
            or st["pgrp_alive_after"]
            or st["locked_store_files_after"] != 0
            or not st["post_sigterm_agents_verified"]
        ):
            raise ValueError(f"rust SIGTERM recovery failed: {st}")
        wp = recov["warm_prune"]
        if wp["stats_after"]["warm_trees"] != 0 or not wp["recovery_verified"]:
            raise ValueError(f"rust warm-prune recovery failed: {wp}")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--binary",
        type=Path,
        default=DEFAULT_BINARY,
        help="Path to frozen anneal binary (default: target/release/anneal)",
    )
    parser.add_argument(
        "--manifest",
        type=Path,
        default=None,
        help="Path to ANNEAL_TOOLCHAIN_MANIFEST JSON (auto-discovered if omitted)",
    )
    parser.add_argument(
        "--suite",
        choices=("all", "cmark", "rust"),
        default="all",
        help="Acceptance suite to execute (default: all)",
    )
    parser.add_argument(
        "--scratch-dir",
        type=Path,
        default=DEFAULT_SCRATCH_DIR,
        help="Scratch directory for cached tarballs, logs, and disposable runs",
    )
    parser.add_argument(
        "--fixture-dir",
        type=Path,
        default=DEFAULT_FIXTURE_DIR,
        help="Fixture patch directory (default: scripts/fixtures/accept-workspaces)",
    )
    parser.add_argument(
        "--cmark-tarball",
        type=Path,
        default=None,
        help="Local path to cmark-0.31.1.tar.gz (default: <scratch-dir>/tarballs/cmark-0.31.1.tar.gz)",
    )
    parser.add_argument(
        "--fetch",
        action="store_true",
        help="Allow downloading cmark-0.31.1.tar.gz if absent from scratch cache",
    )
    parser.add_argument(
        "--cargo-cache",
        type=Path,
        default=None,
        help="Local CARGO_HOME cache to seed offline Rust crates from (default: CARGO_HOME or ~/.cargo)",
    )
    parser.add_argument(
        "--rust-crates",
        type=int,
        default=32,
        help="Number of local crates in the generated large Rust workspace (default: 32, min: 16)",
    )
    parser.add_argument(
        "--rust-modules",
        type=int,
        default=4,
        help="Modules per crate in the generated large Rust workspace (default: 4, min: 1)",
    )
    parser.add_argument(
        "--rust-agents",
        type=int,
        default=3,
        help="Number of simultaneous isolated Rust Git worktrees (default: 3, range: 2..6)",
    )
    parser.add_argument(
        "--machine-jobs",
        type=int,
        default=6,
        help="Anneal --machine-jobs concurrency limit (default: 6)",
    )
    parser.add_argument(
        "--timeout-seconds",
        type=int,
        default=240,
        help="Per-command timeout in seconds (default: 240)",
    )
    parser.add_argument(
        "--jsonl",
        type=Path,
        default=None,
        help="Write sanitized JSONL records to this file instead of stdout",
    )
    parser.add_argument(
        "--keep-scratch",
        action="store_true",
        help="Keep disposable run checkouts and stores under <scratch-dir> after completion",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.rust_crates < 16:
        parser.error("--rust-crates must be >= 16")
    if args.rust_modules < 1:
        parser.error("--rust-modules must be >= 1")
    if not (2 <= args.rust_agents <= 6):
        parser.error("--rust-agents must be between 2 and 6")
    if args.machine_jobs < 1:
        parser.error("--machine-jobs must be >= 1")
    if args.timeout_seconds < 10:
        parser.error("--timeout-seconds must be >= 10")

    anneal_bin = args.binary.resolve()
    if not anneal_bin.is_file():
        parser.error(f"anneal binary not found: {anneal_bin}")
    wrapper_bin = anneal_bin.with_name("anneal-rustc-wrapper")
    if not wrapper_bin.is_file():
        parser.error(f"sibling anneal-rustc-wrapper not found next to {anneal_bin}")

    manifest_path = resolve_toolchain_manifest(args.manifest)
    base_env = build_base_env(manifest_path)

    scratch_dir = args.scratch_dir.resolve()
    scratch_dir.mkdir(parents=True, exist_ok=True)
    logs_dir = scratch_dir / "logs"
    logs_dir.mkdir(parents=True, exist_ok=True)
    fixture_dir = args.fixture_dir.resolve()

    suites = ["cmark", "rust"] if args.suite == "all" else [args.suite]
    patch_hashes: dict[str, str] = {}
    cmark_tarball_sha: str | None = None
    cmark_tarball = (
        args.cmark_tarball.resolve()
        if args.cmark_tarball
        else scratch_dir / "tarballs" / CMARK_TARBALL_NAME
    )
    if "cmark" in suites:
        patch_hashes = verify_fixture_patches(fixture_dir)
        cmark_tarball, cmark_tarball_sha = ensure_cmark_tarball(
            cmark_tarball, args.fetch, base_env
        )

    source_cargo_home = (
        args.cargo_cache.resolve()
        if args.cargo_cache
        else Path(os.environ.get("CARGO_HOME") or (Path.home() / ".cargo")).resolve()
    )

    t_start = time.monotonic()
    cmake_on_host = shutil.which("cmake", path=base_env.get("PATH")) is not None
    meta: dict[str, Any] = {
        "schema_version": SCHEMA_VERSION,
        "type": "meta",
        "suites": suites,
        "platform": sys.platform,
        "machine": platform.machine(),
        "python": platform.python_version(),
        "host_cpus": os.cpu_count(),
        "binary_profile": anneal_bin.parent.name,
        "binary_sha256": sha256_file(anneal_bin),
        "wrapper_sha256": sha256_file(wrapper_bin),
        "manifest_name": manifest_path.name,
        "cmark_tarball_sha256": cmark_tarball_sha,
        "cmark_upstream_tree": EXPECTED_CMARK_TREE if "cmark" in suites else None,
        "patches_sha256": patch_hashes,
        "cmake_on_host": cmake_on_host,
        "gaps": [],
    }
    if not cmake_on_host and "cmark" in suites:
        meta["gaps"].append(
            "cmake/ctest not installed on host PATH; native cmark build verified via direct "
            "Nix cc compilation/link and link-resolution probe rather than CMake/CTest."
        )
    if "rust" in suites:
        meta["gaps"].extend(
            [
                "Large Rust suite uses the deterministic generated workspace topology from "
                "scripts/bench-large-edits.py (32 local + 34 real crates.io packages by default) "
                "rather than a third-party monorepo.",
                "Cancellation recovery exercises SIGTERM on macOS; SIGKILL, sustained "
                "compiler-slot exhaustion under heavy load, and Linux Docker parity are "
                "outside this lightweight runner.",
            ]
        )

    all_records: list[dict[str, Any]] = [meta]
    with contextlib.ExitStack() as stack:
        if args.keep_scratch:
            run_dir = Path(tempfile.mkdtemp(prefix="run-", dir=scratch_dir))
        else:
            run_dir = Path(
                stack.enter_context(tempfile.TemporaryDirectory(prefix="run-", dir=scratch_dir))
            )

        if "cmark" in suites:
            print("[accept] running cmark suite...", file=sys.stderr, flush=True)
            cmark_recs = run_cmark_suite(
                anneal_bin=anneal_bin,
                manifest_path=manifest_path,
                base_env=base_env,
                fixture_dir=fixture_dir,
                tarball_path=cmark_tarball,
                run_dir=run_dir,
                logs_dir=logs_dir,
                timeout=args.timeout_seconds,
            )
            all_records.extend(cmark_recs)
            print(f"[accept] cmark suite passed ({len(cmark_recs)} checks)", file=sys.stderr, flush=True)

        if "rust" in suites:
            print(
                f"[accept] running rust suite (crates={args.rust_crates}, "
                f"modules={args.rust_modules}, agents={args.rust_agents}, "
                f"machine_jobs={args.machine_jobs})...",
                file=sys.stderr,
                flush=True,
            )
            rust_recs = run_rust_suite(
                anneal_bin=anneal_bin,
                base_env=base_env,
                source_cargo_home=source_cargo_home,
                run_dir=run_dir,
                logs_dir=logs_dir,
                crates=args.rust_crates,
                modules_per_crate=args.rust_modules,
                agents=args.rust_agents,
                machine_jobs=args.machine_jobs,
                timeout=args.timeout_seconds,
            )
            all_records.extend(rust_recs)
            print(f"[accept] rust suite passed ({len(rust_recs)} checks)", file=sys.stderr, flush=True)

    meta["total_wall_s"] = round(time.monotonic() - t_start, 2)
    validate_records(all_records)

    replacements = [
        (str(REPO_ROOT), "<repo>"),
        (str(Path.home()), "<home>"),
        (str(scratch_dir), "<scratch>"),
    ]
    sanitized = [sanitize_record(r, replacements) for r in all_records]

    lines = [json.dumps(r, separators=(",", ":")) for r in sanitized]
    if args.jsonl is not None:
        out_path = args.jsonl.resolve()
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    else:
        for ln in lines:
            print(ln, flush=True)

    print(
        f"[accept] ALL CHECKS PASSED in {meta['total_wall_s']:.2f}s "
        f"({len(sanitized) - 1} check records)",
        file=sys.stderr,
        flush=True,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
