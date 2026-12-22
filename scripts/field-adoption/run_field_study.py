#!/usr/bin/env python3
"""Run a reproducible, read-only/non-executing field adoption study over pinned public repos.

For each commit + SHA-256 pinned repository in `corpus.json`:
  1. Verifies the downloaded tarball's SHA-256 digest.
  2. Safely extracts it into bounded serial scratch under `target/field/adoption/work/<id>`
     using Python's `data` tar filter and strict size/entry bounds.
  3. Collects static ground-truth manifest/lockfile/CI metadata without executing project code.
  4. Runs Anneal's non-executing first-use workflow:
       - `anneal describe --json` (pre-init read-only discovery)
       - `anneal init --dry-run --json` (read-only proposal & adoption report)
       - `anneal doctor --json` (pre-init readiness)
       - `anneal init` (non-destructive BUILD/anneal.toml scaffolding in scratch)
       - `anneal describe --json` (post-init Starlark/graph load validation)
       - `anneal doctor --json` (post-init workspace readiness & prerequisite check)
  5. Deletes the extracted scratch directory immediately before processing the next repo.

Never executes project scripts, build.rs, Cargo/npm/uv, or untrusted code.

Usage (inside `nix develop`):
  nix develop --command python3 -B scripts/field-adoption/run_field_study.py \
      --binary target/field/before/anneal \
      --label before \
      --json-out target/field/adoption/before.json
"""

from __future__ import annotations

import argparse
from collections import Counter, defaultdict
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import time
import urllib.request

ROOT = Path(__file__).resolve().parents[2]
SCRIPT_DIR = Path(__file__).resolve().parent
DEFAULT_CORPUS = SCRIPT_DIR / "corpus.json"
DEFAULT_SCRATCH = ROOT / "target/field/adoption"

MAX_ARCHIVE_BYTES = 20 * 1024 * 1024
MAX_UNPACKED_BYTES = 120 * 1024 * 1024
MAX_ARCHIVE_MEMBERS = 25_000
SCRATCH_BUDGET_BYTES = 800 * 1024 * 1024

SKIP_WALK_DIRS = {
    ".git",
    ".hg",
    ".svn",
    ".anneal",
    "target",
    "node_modules",
    "vendor",
    ".venv",
    "venv",
    "__pycache__",
    "dist",
    "build",
    "out",
}


def dir_size_bytes(path: Path) -> int:
    if not path.exists():
        return 0
    total = 0
    for root, _dirs, files in os.walk(path, followlinks=False):
        for fname in files:
            fpath = Path(root) / fname
            try:
                st = fpath.lstat()
                if not os.path.islink(fpath):
                    total += st.st_size
            except OSError:
                pass
    return total


def clean_env(scratch_root: Path, store_dir: Path) -> dict[str, str]:
    env = {k: v for k, v in os.environ.items() if not k.startswith(("ANNEAL_", "GIT_"))}
    if "ANNEAL_TOOLCHAIN_MANIFEST" in os.environ:
        env["ANNEAL_TOOLCHAIN_MANIFEST"] = os.environ["ANNEAL_TOOLCHAIN_MANIFEST"]
    env["ANNEAL_STORE_DIR"] = str(store_dir)
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env["GIT_CEILING_DIRECTORIES"] = str(scratch_root.resolve())
    return env


def ensure_archive(entry: dict, cache_dir: Path, allow_fetch: bool) -> Path:
    archive = cache_dir / f"{entry['id']}-{entry['commit'][:12]}.tar.gz"
    expected_sha = entry["archive_sha256"]
    if not archive.is_file():
        if not allow_fetch:
            raise FileNotFoundError(
                f"missing cached archive {archive} (pass --fetch to download pinned tarball)"
            )
        archive.parent.mkdir(parents=True, exist_ok=True)
        req = urllib.request.Request(
            entry["url"], headers={"User-Agent": "anneal-field-adoption/1"}
        )
        hasher = hashlib.sha256()
        total = 0
        tmp = archive.with_suffix(".part")
        try:
            with urllib.request.urlopen(req, timeout=60) as resp, tmp.open("wb") as out:
                while True:
                    chunk = resp.read(65536)
                    if not chunk:
                        break
                    total += len(chunk)
                    if total > MAX_ARCHIVE_BYTES:
                        raise ValueError("archive exceeds MAX_ARCHIVE_BYTES")
                    hasher.update(chunk)
                    out.write(chunk)
            if hasher.hexdigest() != expected_sha:
                raise ValueError(
                    f"SHA-256 mismatch for {entry['id']}: {hasher.hexdigest()} != {expected_sha}"
                )
            tmp.replace(archive)
        except Exception:
            tmp.unlink(missing_ok=True)
            raise
    else:
        actual = hashlib.sha256(archive.read_bytes()).hexdigest()
        if actual != expected_sha:
            raise ValueError(f"cached SHA-256 mismatch for {entry['id']}: {actual} != {expected_sha}")
    return archive


def safe_extract(archive: Path, dest_dir: Path) -> Path:
    if dest_dir.exists():
        shutil.rmtree(dest_dir)
    dest_dir.mkdir(parents=True, exist_ok=True)

    members = 0
    unpacked = 0
    with tarfile.open(archive, mode="r:gz") as tf:
        for m in tf.getmembers():
            members += 1
            if members > MAX_ARCHIVE_MEMBERS:
                raise ValueError("member count exceeds safety cap")
            if m.name == "pax_global_header":
                continue
            if m.name.startswith("/") or ".." in Path(m.name).parts:
                raise ValueError(f"unsafe archive path: {m.name!r}")
            if m.isreg():
                unpacked += m.size
                if unpacked > MAX_UNPACKED_BYTES:
                    raise ValueError("unpacked bytes exceed safety cap")
        tf.extractall(dest_dir, filter="data")

    subdirs = [p for p in dest_dir.iterdir() if p.is_dir() and not p.is_symlink()]
    if len(subdirs) != 1:
        raise ValueError(f"expected 1 extracted root dir, found {len(subdirs)}")
    return subdirs[0]


def sanitize_text(text: str, repo_root: Path, scratch_root: Path) -> str:
    s = text.replace(str(repo_root.resolve()), "<repo>")
    s = s.replace(str(repo_root), "<repo>")
    s = s.replace(str(scratch_root.resolve()), "<scratch>")
    s = s.replace(str(ROOT.resolve()), "<anneal-root>")
    return s.strip()


def run_anneal(
    binary: Path, repo: Path, args: list[str], env: dict[str, str], timeout: int = 60
) -> dict:
    t0 = time.monotonic()
    try:
        proc = subprocess.run(
            [str(binary), "--workspace-root", str(repo), *args],
            cwd=repo,
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout,
        )
        wall_ms = round((time.monotonic() - t0) * 1000, 1)
        return {
            "rc": proc.returncode,
            "wall_ms": wall_ms,
            "stdout": proc.stdout,
            "stderr": proc.stderr,
            "timed_out": False,
        }
    except subprocess.TimeoutExpired:
        wall_ms = round((time.monotonic() - t0) * 1000, 1)
        return {
            "rc": -1,
            "wall_ms": wall_ms,
            "stdout": "",
            "stderr": f"timeout after {timeout}s",
            "timed_out": True,
        }


def parse_json_safe(raw: str) -> dict | None:
    text = raw.strip()
    if not text:
        return None
    try:
        val = json.loads(text)
        return val if isinstance(val, dict) else None
    except json.JSONDecodeError:
        return None


def inspect_ground_truth(repo: Path) -> dict:
    """Strictly read-only static inspection of manifests, lockfiles, and CI workflows."""
    manifests = Counter()
    root_files = set()
    for p in repo.iterdir():
        if not p.is_symlink():
            root_files.add(p.name)

    max_depth = 4
    visited = 0
    for cur_root, dirs, files in os.walk(repo, followlinks=False):
        rel = Path(cur_root).relative_to(repo)
        depth = 0 if str(rel) == "." else len(rel.parts)
        if depth > max_depth or visited > 1000:
            dirs[:] = []
            continue
        visited += 1
        dirs[:] = sorted(d for d in dirs if not d.startswith(".") and d not in SKIP_WALK_DIRS)
        for f in files:
            if f in {
                "Cargo.toml",
                "Cargo.lock",
                "package.json",
                "pnpm-lock.yaml",
                "pnpm-workspace.yaml",
                "package-lock.json",
                "yarn.lock",
                "bun.lock",
                "bun.lockb",
                ".npmrc",
                "pyproject.toml",
                "uv.lock",
                "poetry.lock",
                "pdm.lock",
                "Pipfile",
                "requirements.txt",
                "setup.py",
                "go.mod",
                "CMakeLists.txt",
                "Makefile",
                "flake.nix",
                "rust-toolchain.toml",
                "rust-toolchain",
                ".node-version",
                ".nvmrc",
                ".tool-versions",
                "BUILD",
                "BUILD.bazel",
                "BUILD.anneal",
            }:
                manifests[f] += 1
            elif f.endswith(".ncl"):
                manifests["*.ncl"] += 1

    # Check GitHub Actions workflows
    wf_dir = repo / ".github" / "workflows"
    wf_count = 0
    if wf_dir.is_dir() and not wf_dir.is_symlink():
        for wf in wf_dir.iterdir():
            if wf.is_file() and not wf.is_symlink() and wf.suffix in {".yml", ".yaml"}:
                wf_count += 1

    # Inspect root package.json scripts & packageManager if present
    root_pkg_scripts: list[str] = []
    root_pkg_manager: str | None = None
    root_pkg_workspaces = False
    pkg_json = repo / "package.json"
    if pkg_json.is_file() and not pkg_json.is_symlink():
        try:
            data = json.loads(pkg_json.read_text(encoding="utf-8", errors="replace"))
            if isinstance(data, dict):
                if isinstance(data.get("scripts"), dict):
                    root_pkg_scripts = sorted(str(k) for k in data["scripts"].keys())
                if isinstance(data.get("packageManager"), str):
                    root_pkg_manager = data["packageManager"]
                root_pkg_workspaces = "workspaces" in data
        except Exception:
            pass

    # Inspect root Cargo.toml workspace/package flags
    root_cargo_workspace = False
    root_cargo_package = False
    cargo_toml = repo / "Cargo.toml"
    if cargo_toml.is_file() and not cargo_toml.is_symlink():
        try:
            txt = cargo_toml.read_text(encoding="utf-8", errors="replace")
            root_cargo_workspace = bool(re.search(r"^\[workspace\]", txt, re.MULTILINE))
            root_cargo_package = bool(re.search(r"^\[package\]", txt, re.MULTILINE))
        except Exception:
            pass

    # Determine observed ecosystem tags
    ecosystems: list[str] = []
    if manifests["Cargo.toml"] > 0:
        ecosystems.append("rust")
    if manifests["package.json"] > 0:
        if manifests["pnpm-lock.yaml"] > 0 or manifests["pnpm-workspace.yaml"] > 0:
            ecosystems.append("node-pnpm")
        elif manifests["package-lock.json"] > 0:
            ecosystems.append("node-npm")
        elif manifests["yarn.lock"] > 0:
            ecosystems.append("node-yarn")
        elif manifests["bun.lock"] > 0 or manifests["bun.lockb"] > 0:
            ecosystems.append("node-bun")
        else:
            ecosystems.append("node-unlocked")
    if manifests["pyproject.toml"] > 0 or manifests["setup.py"] > 0 or manifests["requirements.txt"] > 0:
        if manifests["uv.lock"] > 0:
            ecosystems.append("python-uv")
        else:
            ecosystems.append("python-non-uv")
    if manifests["go.mod"] > 0:
        ecosystems.append("go")
    if manifests["CMakeLists.txt"] > 0:
        ecosystems.append("cmake")
    if manifests["*.ncl"] > 0:
        ecosystems.append("nickel")

    if len(ecosystems) == 0:
        primary = "other"
    elif len(ecosystems) == 1:
        primary = ecosystems[0]
    else:
        primary = "polyglot"

    has_build_dir_collision = any(name.lower() == "build" for name in root_files)

    return {
        "ecosystems_present": ecosystems,
        "observed_primary": primary,
        "manifest_counts": dict(sorted(manifests.items())),
        "root_has_cargo_toml": "Cargo.toml" in root_files,
        "root_has_cargo_lock": "Cargo.lock" in root_files,
        "root_has_vendor": (repo / "vendor").is_dir() and not (repo / "vendor").is_symlink(),
        "root_cargo_workspace": root_cargo_workspace,
        "root_cargo_package": root_cargo_package,
        "root_has_package_json": "package.json" in root_files,
        "root_pkg_manager": root_pkg_manager,
        "root_pkg_workspaces": root_pkg_workspaces,
        "root_pkg_script_count": len(root_pkg_scripts),
        "root_pkg_scripts_sample": root_pkg_scripts[:20],
        "root_has_pyproject": "pyproject.toml" in root_files,
        "root_has_uv_lock": "uv.lock" in root_files,
        "has_build_name_collision": has_build_dir_collision,
        "github_workflows": wf_count,
    }


def classify_blocker(text: str) -> str:
    low = text.lower()
    if "without uv.lock" in low or "instead of uv.lock" in low or "missing uv.lock" in low:
        return "python_missing_uv_lock"
    if "no sha-256 pinned binary wheels" in low or "uses unsupported `registry`" in low:
        return "python_uv_sdist_no_wheel"
    if "uses unsupported `git`" in low or "uses unsupported `direct`" in low:
        return "python_uv_unsupported_source"
    if "uv.lock" in low and ("escapes" in low or "not a `.whl`" in low or "missing" in low):
        return "python_uv_local_or_path_dep"
    if "pytest, which is not locked" in low:
        return "python_pytest_not_locked"
    if "requirements.txt" in low or "setup.py" in low or "pipfile" in low:
        return "python_legacy_manifest"
    if "yarn.lock" in low:
        return "node_yarn_unmodeled"
    if "bun.lock" in low:
        return "node_bun_unmodeled"
    if "without a lockfile" in low:
        return "node_missing_lockfile"
    if "could not be scaffolded automatically" in low:
        return "node_unlocked_silent_skip"
    if "without pnpm-lock.yaml" in low or "missing pnpm-lock.yaml" in low:
        return "node_pnpm_missing_lockfile"
    if "requests pnpm@" in low and ("supplies pnpm@" in low or "toolchain" in low):
        return "node_pnpm_version_mismatch"
    if "declares npm workspace" in low:
        return "node_npm_workspaces_unsupported"
    if ".npmrc" in low or "npm-shrinkwrap" in low:
        return "node_npm_npmrc_or_shrinkwrap"
    if "not an https npm registry tarball" in low or "local link, bundled package" in low or "lacks sha-512" in low:
        return "node_npm_lockfile_entry_unsupported"
    if "no safe verifiable pnpm script" in low or "needs a declared npm script" in low:
        return "node_no_safe_verifiable_script"
    if "watch-mode" in low or "bare `vitest`" in low:
        return "node_watch_mode_script_skipped"
    if "network, browser-e2e, container, or destructive" in low:
        return "node_unsafe_script_skipped"
    if "missing cargo.lock" in low or "has no cargo.lock" in low or "needs a regular cargo.lock" in low:
        return "cargo_missing_lockfile"
    if "ignores `cargo.lock`" in low:
        return "cargo_lockfile_gitignored"
    if "includes git dependencies" in low:
        return "cargo_git_dependencies"
    if "escapes the package directory" in low or "escapes the workspace directory" in low:
        return "cargo_escaping_path_dep"
    if "inherits from an enclosing cargo workspace" in low or "belongs to external workspace" in low:
        return "cargo_nested_workspace_member"
    if "not a valid anneal package segment" in low:
        return "invalid_package_dir_name"
    if "go.mod" in low or "go has no built-in" in low:
        return "unmodeled_go"
    if "cmakelists.txt" in low or "cmake project" in low:
        return "unmodeled_cmake"
    if "already exists" in low or "preserve them" in low:
        return "existing_build_file"
    if "no toolchain manifest" in low:
        return "missing_toolchain_config"
    if "safety cap" in low:
        return "scan_depth_or_dir_cap"
    return "other"


def evaluate_repo(
    entry: dict,
    binary: Path,
    cache_dir: Path,
    work_root: Path,
    scratch_root: Path,
    env: dict[str, str],
    allow_fetch: bool,
) -> dict:
    repo_id = entry["id"]
    archive = ensure_archive(entry, cache_dir, allow_fetch)
    work_dir = work_root / repo_id
    try:
        repo_dir = safe_extract(archive, work_dir)
        gt = inspect_ground_truth(repo_dir)

        # 1. Pre-init read-only discovery
        desc_pre = run_anneal(binary, repo_dir, ["describe", "--json"], env)
        desc_pre_json = parse_json_safe(desc_pre["stdout"])

        # 2. Read-only init proposal (--dry-run --json)
        dry = run_anneal(binary, repo_dir, ["init", "--dry-run", "--json"], env)
        dry_json = parse_json_safe(dry["stdout"])

        # 3. Pre-init doctor (--json)
        doc_pre = run_anneal(binary, repo_dir, ["doctor", "--json"], env)
        doc_pre_json = parse_json_safe(doc_pre["stdout"])

        # 4. Non-destructive init scaffolding (no project code execution)
        init_res = run_anneal(binary, repo_dir, ["init"], env)

        # Check which files were created by `anneal init`
        created_files: list[str] = []
        for line in init_res["stdout"].splitlines():
            m = re.match(r"^\s*created\s+(.+?)\s*$", line)
            if m:
                created_files.append(m.group(1))

        # 5. Post-init describe (--json) to verify every generated BUILD loads cleanly
        desc_post = run_anneal(binary, repo_dir, ["describe", "--json"], env)
        desc_post_json = parse_json_safe(desc_post["stdout"])

        # 6. Post-init doctor (--json) workspace readiness
        doc_post = run_anneal(binary, repo_dir, ["doctor", "--json"], env)
        doc_post_json = parse_json_safe(doc_post["stdout"])

        # Summarize dry-run report
        report = (dry_json or {}).get("report") or {}
        summary = (dry_json or {}).get("summary") or {}
        adopted_targets = report.get("adopted_targets") or []
        skipped_projects = report.get("skipped_projects") or []
        ci_checks = report.get("ci_checks") or []
        remaining_gaps = report.get("remaining_gaps") or []
        inferred_edges = report.get("inferred_edges") or []
        service_needs = report.get("service_needs") or []
        tool_needs = report.get("tool_needs") or []
        tc_hints = ((dry_json or {}).get("toolchains") or {}).get("hints") or []
        dry_notes = (dry_json or {}).get("notes") or []

        # Summarize post-init describe
        post_descs = (desc_post_json or {}).get("descriptions") or []
        post_targets = (desc_post_json or {}).get("targets") or []
        post_rules = sorted({d.get("kind", "") for d in post_descs if d.get("kind")})
        post_supports = sorted({s for d in post_descs for s in (d.get("supports") or [])})
        has_configured_test = any("test" in (d.get("supports") or []) for d in post_descs)

        # Summarize post-init doctor
        doc_post_ok = bool((doc_post_json or {}).get("ok"))
        doc_post_issues = [
            sanitize_text(x, repo_dir, scratch_root) for x in ((doc_post_json or {}).get("issues") or [])
        ]
        doc_post_warnings = [
            sanitize_text(x, repo_dir, scratch_root)
            for x in ((doc_post_json or {}).get("warnings") or [])
        ]
        doc_post_next = [
            sanitize_text(x, repo_dir, scratch_root)
            for x in ((doc_post_json or {}).get("next_steps") or [])
        ]

        # Classify concrete blockers across skipped_projects, high-severity prereq gaps,
        # skip notes, and post-init doctor warnings (exclude informational/advisory notes).
        blocker_codes: list[str] = []
        for sp in skipped_projects:
            blocker_codes.append(classify_blocker(sp.get("reason", "")))
        for gap in remaining_gaps:
            if gap.get("category") in {"cargo_lock", "pnpm_version", "discovery"}:
                code = classify_blocker(gap.get("summary", "") + " " + gap.get("action", ""))
                if code != "other":
                    blocker_codes.append(code)
        for note in dry_notes:
            code = classify_blocker(note)
            if code != "other":
                blocker_codes.append(code)
        for warn in doc_post_warnings:
            code = classify_blocker(warn)
            if code != "other":
                blocker_codes.append(code)
        blocker_codes = sorted(set(blocker_codes))

        # Determine adoption tier
        creates_build = bool(summary.get("creates_build"))
        supported_ecos = {"rust", "node-pnpm", "node-npm", "node-yarn", "node-bun", "node-unlocked", "python-uv", "python-non-uv", "nickel"}
        has_supported_eco = any(e in supported_ecos for e in gt["ecosystems_present"])

        post_load_ok = (desc_post["rc"] == 0) and bool((desc_post_json or {}).get("ok"))
        prereq_warnings = [
            w for w in doc_post_warnings if classify_blocker(w) in {
                "cargo_missing_lockfile",
                "cargo_lockfile_gitignored",
                "node_pnpm_missing_lockfile",
                "node_pnpm_version_mismatch",
                "python_missing_uv_lock",
                "missing_toolchain_config",
            }
        ]
        has_cargo_git_note = "cargo_git_dependencies" in blocker_codes

        if creates_build:
            if not post_load_ok or not doc_post_ok:
                tier = "scaffolded_load_error"
            elif prereq_warnings or has_cargo_git_note:
                tier = "scaffolded_needs_prereq"
            elif has_configured_test:
                tier = "ready_for_verify_with_test"
            else:
                tier = "scaffolded_build_only"
        else:
            if has_supported_eco:
                tier = "not_scaffolded_supported_ecosystem"
            else:
                tier = "not_scaffolded_unmodeled_ecosystem"

        ci_covered = sum(1 for c in ci_checks if c.get("covered_by_init"))
        ci_uncovered = len(ci_checks) - ci_covered

        # Measure live scratch usage WHILE extracted repo is still present on disk
        # (true peak scratch rather than residual-only).
        live_scratch_bytes = dir_size_bytes(scratch_root)
        if live_scratch_bytes > SCRATCH_BUDGET_BYTES:
            raise RuntimeError(
                f"live scratch usage {live_scratch_bytes} exceeded 800 MiB budget ({SCRATCH_BUDGET_BYTES})"
            )

        return {
            "id": repo_id,
            "repo": entry["repo"],
            "commit": entry["commit"],
            "archive_sha256": entry["archive_sha256"],
            "archive_bytes": entry["archive_bytes"],
            "live_scratch_mib": round(live_scratch_bytes / (1024 * 1024), 2),
            "stratum": entry["category"],
            "ground_truth": gt,
            "adoption_tier": tier,
            "blocker_codes": blocker_codes,
            "timings_ms": {
                "describe_pre": desc_pre["wall_ms"],
                "init_dry_run_json": dry["wall_ms"],
                "doctor_pre": doc_pre["wall_ms"],
                "init": init_res["wall_ms"],
                "describe_post": desc_post["wall_ms"],
                "doctor_post": doc_post["wall_ms"],
            },
            "pre_init": {
                "describe_rc": desc_pre["rc"],
                "describe_ok": bool((desc_pre_json or {}).get("ok")),
                "describe_native_count": len((desc_pre_json or {}).get("native") or []),
                "doctor_rc": doc_pre["rc"],
                "doctor_targets": (doc_pre_json or {}).get("targets"),
                "doctor_warnings_count": len((doc_pre_json or {}).get("warnings") or []),
                "doctor_next_steps_count": len((doc_pre_json or {}).get("next_steps") or []),
            },
            "init_proposal": {
                "rc": dry["rc"],
                "ok": bool((dry_json or {}).get("ok")),
                "creates_build": creates_build,
                "existing_build": bool(summary.get("existing_build")),
                "would_create": summary.get("would_create", 0),
                "skipped_existing": summary.get("skipped_existing", 0),
                "scan_truncated": bool(report.get("scan_truncated")),
                "scanned_dirs": report.get("scanned_dirs", 0),
                "adopted_target_count": len(adopted_targets),
                "adopted_targets": [
                    {
                        "label": t.get("label"),
                        "rule": t.get("rule"),
                        "dir": t.get("dir"),
                        "build_file": t.get("build_file"),
                    }
                    for t in adopted_targets
                ],
                "skipped_project_count": len(skipped_projects),
                "skipped_projects": [
                    {
                        "dir": sp.get("dir"),
                        "manifest": sp.get("manifest"),
                        "ecosystem": sp.get("ecosystem"),
                        "blocker": classify_blocker(sp.get("reason", "")),
                        "reason": sanitize_text(sp.get("reason", ""), repo_dir, scratch_root)[:220],
                    }
                    for sp in skipped_projects[:15]
                ],
                "ci_checks_total": len(ci_checks),
                "ci_checks_covered": ci_covered,
                "ci_checks_uncovered": ci_uncovered,
                "ci_categories": dict(sorted(Counter(c.get("category", "unknown") for c in ci_checks).items())),
                "inferred_edges_count": len(inferred_edges),
                "service_needs": sorted({s.get("name", "") for s in service_needs if s.get("name")}),
                "tool_needs_count": len(tool_needs),
                "toolchain_hints": [
                    {"preset": h.get("preset"), "version": h.get("version"), "source": h.get("source")}
                    for h in tc_hints
                ],
                "remaining_gap_categories": dict(
                    sorted(Counter(g.get("category", "unknown") for g in remaining_gaps).items())
                ),
                "notes_sample": [
                    sanitize_text(n, repo_dir, scratch_root)[:220] for n in dry_notes[:10]
                ],
            },
            "post_init": {
                "init_rc": init_res["rc"],
                "init_stderr": sanitize_text(init_res["stderr"], repo_dir, scratch_root)[:300]
                if init_res["rc"] != 0
                else "",
                "created_files": created_files,
                "describe_rc": desc_post["rc"],
                "describe_ok": post_load_ok,
                "describe_stderr": sanitize_text(desc_post["stderr"], repo_dir, scratch_root)[:300]
                if desc_post["rc"] != 0
                else "",
                "loaded_target_count": len(post_targets),
                "loaded_rules": post_rules,
                "loaded_supports": post_supports,
                "has_configured_test": has_configured_test,
                "doctor_rc": doc_post["rc"],
                "doctor_ok": doc_post_ok,
                "doctor_targets": (doc_post_json or {}).get("targets"),
                "doctor_issues": doc_post_issues[:10],
                "doctor_warnings": doc_post_warnings[:10],
                "doctor_next_steps": doc_post_next[:5],
            },
        }
    finally:
        if work_dir.exists():
            shutil.rmtree(work_dir, ignore_errors=True)


def summarize_results(results: list[dict]) -> dict:
    total = len(results)
    tier_counts = Counter(r["adoption_tier"] for r in results)
    by_stratum: dict[str, Counter] = defaultdict(Counter)
    by_observed_eco: dict[str, Counter] = defaultdict(Counter)
    blockers_overall = Counter()
    blockers_by_stratum: dict[str, Counter] = defaultdict(Counter)
    rules_adopted = Counter()

    total_ci_checks = 0
    total_ci_covered = 0
    repos_with_ci = 0
    repos_with_ci_checks_parsed = 0
    repos_with_any_ci_covered = 0
    repos_scaffolded = 0
    repos_loaded_clean = 0
    repos_doctor_ok = 0
    repos_with_test = 0
    repos_with_prereq_warning = 0
    repos_with_build_collision = 0
    repos_used_build_anneal = 0
    repos_scan_truncated = 0

    for r in results:
        tier = r["adoption_tier"]
        stratum = r["stratum"]
        obs_eco = r["ground_truth"]["observed_primary"]
        by_stratum[stratum][tier] += 1
        by_observed_eco[obs_eco][tier] += 1

        for b in r["blocker_codes"]:
            blockers_overall[b] += 1
            blockers_by_stratum[stratum][b] += 1

        prop = r["init_proposal"]
        post = r["post_init"]
        if prop["creates_build"]:
            repos_scaffolded += 1
            if post["describe_ok"]:
                repos_loaded_clean += 1
            if post["doctor_ok"]:
                repos_doctor_ok += 1
            if post["has_configured_test"]:
                repos_with_test += 1
            if any("BUILD.anneal" in f for f in post["created_files"]):
                repos_used_build_anneal += 1
        if tier == "scaffolded_needs_prereq":
            repos_with_prereq_warning += 1
        if r["ground_truth"]["has_build_name_collision"]:
            repos_with_build_collision += 1
        if prop["scan_truncated"]:
            repos_scan_truncated += 1
        for t in prop["adopted_targets"]:
            if t.get("rule"):
                rules_adopted[t["rule"]] += 1

        if r["ground_truth"]["github_workflows"] > 0:
            repos_with_ci += 1
        if prop["ci_checks_total"] > 0:
            repos_with_ci_checks_parsed += 1
            total_ci_checks += prop["ci_checks_total"]
            total_ci_covered += prop["ci_checks_covered"]
            if prop["ci_checks_covered"] > 0:
                repos_with_any_ci_covered += 1

    def median_ms(key: str) -> float:
        vals = sorted(r["timings_ms"][key] for r in results)
        if not vals:
            return 0.0
        mid = len(vals) // 2
        return vals[mid] if len(vals) % 2 else round((vals[mid - 1] + vals[mid]) / 2, 1)

    return {
        "total_repos": total,
        "funnel": {
            "init_dry_run_ok": sum(1 for r in results if r["init_proposal"]["ok"]),
            "scaffolded_any_target": repos_scaffolded,
            "post_init_describe_load_ok": repos_loaded_clean,
            "post_init_doctor_ok": repos_doctor_ok,
            "configured_with_test_target": repos_with_test,
            "ready_for_verify_with_test_static": tier_counts["ready_for_verify_with_test"],
            "scaffolded_needs_prereq": tier_counts["scaffolded_needs_prereq"],
            "scaffolded_build_only": tier_counts["scaffolded_build_only"],
            "scaffolded_load_error": tier_counts["scaffolded_load_error"],
            "not_scaffolded_supported_ecosystem": tier_counts["not_scaffolded_supported_ecosystem"],
            "not_scaffolded_unmodeled_ecosystem": tier_counts["not_scaffolded_unmodeled_ecosystem"],
        },
        "ci_vs_configured": {
            "repos_with_github_workflows": repos_with_ci,
            "repos_with_parsed_ci_checks": repos_with_ci_checks_parsed,
            "repos_with_any_ci_check_covered": repos_with_any_ci_covered,
            "total_parsed_ci_checks": total_ci_checks,
            "total_ci_checks_covered_by_init": total_ci_covered,
            "ci_check_coverage_pct": round(100.0 * total_ci_covered / total_ci_checks, 1)
            if total_ci_checks
            else 0.0,
        },
        "safety_and_collisions": {
            "repos_with_build_name_collision": repos_with_build_collision,
            "repos_used_build_anneal": repos_used_build_anneal,
            "repos_scan_truncated": repos_scan_truncated,
            "post_init_load_errors": tier_counts["scaffolded_load_error"],
        },
        "rules_adopted_targets": dict(rules_adopted.most_common()),
        "by_stratum": {k: dict(v) for k, v in sorted(by_stratum.items())},
        "by_observed_ecosystem": {k: dict(v) for k, v in sorted(by_observed_eco.items())},
        "blockers_overall": dict(blockers_overall.most_common()),
        "blockers_by_stratum": {
            k: dict(v.most_common()) for k, v in sorted(blockers_by_stratum.items())
        },
        "median_timings_ms": {
            k: median_ms(k)
            for k in [
                "describe_pre",
                "init_dry_run_json",
                "doctor_pre",
                "init",
                "describe_post",
                "doctor_post",
            ]
        },
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--corpus", type=Path, default=DEFAULT_CORPUS)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--label", type=str, default="run")
    parser.add_argument("--scratch", type=Path, default=DEFAULT_SCRATCH)
    parser.add_argument("--json-out", type=Path, required=True)
    parser.add_argument("--fetch", action="store_true", help="Allow downloading missing pinned tarballs")
    parser.add_argument("--limit", type=int, default=0, help="Optional limit for smoke runs")
    args = parser.parse_args()

    binary = args.binary.resolve()
    if not binary.is_file():
        print(f"error: binary not found: {binary}", file=sys.stderr)
        return 2

    corpus = json.loads(args.corpus.read_text(encoding="utf-8"))
    repos = corpus["repos"]
    if args.limit:
        repos = repos[: args.limit]

    scratch = args.scratch.resolve()
    cache_dir = scratch / "archives"
    work_root = scratch / "work"
    store_dir = scratch / "store"
    for d in (cache_dir, work_root, store_dir):
        d.mkdir(parents=True, exist_ok=True)

    env = clean_env(scratch, store_dir)
    binary_sha256 = hashlib.sha256(binary.read_bytes()).hexdigest()

    results = []
    peak_scratch_bytes = dir_size_bytes(scratch)
    t_start = time.monotonic()

    for idx, entry in enumerate(repos, 1):
        res = evaluate_repo(entry, binary, cache_dir, work_root, scratch, env, args.fetch)
        results.append(res)
        live_bytes = int(res["live_scratch_mib"] * 1024 * 1024)
        cur_bytes = dir_size_bytes(scratch)
        peak_scratch_bytes = max(peak_scratch_bytes, live_bytes, cur_bytes)
        if peak_scratch_bytes > SCRATCH_BUDGET_BYTES:
            raise RuntimeError(
                f"scratch usage {peak_scratch_bytes} exceeded 800 MiB budget ({SCRATCH_BUDGET_BYTES})"
            )
        print(
            f"[{idx:2d}/{len(repos)}] {entry['id']:<22} {res['ground_truth']['observed_primary']:<13} "
            f"tier={res['adoption_tier']:<34} targets={res['post_init']['loaded_target_count']:<2d} "
            f"ci={res['init_proposal']['ci_checks_covered']}/{res['init_proposal']['ci_checks_total']:<3d} "
            f"blockers={','.join(res['blocker_codes'][:3])}",
            flush=True,
        )

    total_wall_s = round(time.monotonic() - t_start, 2)
    summary = summarize_results(results)

    out = {
        "schema_version": 1,
        "label": args.label,
        "binary_sha256": binary_sha256,
        "corpus_count": len(results),
        "host": {
            "platform": platform.platform(),
            "machine": platform.machine(),
            "nix_manifest_active": "ANNEAL_TOOLCHAIN_MANIFEST" in env,
        },
        "execution_boundary": {
            "mode": "read_only_discovery_init_doctor_no_untrusted_code_execution",
            "verify_executed": False,
            "network_during_anneal": False,
            "serial_scratch_peak_mib": round(peak_scratch_bytes / (1024 * 1024), 2),
            "serial_scratch_residual_mib": round(dir_size_bytes(scratch) / (1024 * 1024), 2),
            "total_wall_s": total_wall_s,
        },
        "summary": summary,
        "repos": results,
    }

    args.json_out.parent.mkdir(parents=True, exist_ok=True)
    args.json_out.write_text(json.dumps(out, indent=2) + "\n", encoding="utf-8")

    print("\n=== SUMMARY ===", flush=True)
    print(json.dumps(summary, indent=2), flush=True)
    print(
        f"\nCompleted {len(results)} repos in {total_wall_s}s "
        f"(peak scratch {out['execution_boundary']['serial_scratch_peak_mib']} MiB <= 800 MiB). "
        f"Wrote {args.json_out}",
        flush=True,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
