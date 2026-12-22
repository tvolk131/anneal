"""Shared utilities for the independent field-workflows evaluation harness.

Strictly enforces workspace isolation, deterministic Git repository setup,
scratch-size budgeting, and sanitized Git-visible exports so ground-truth
evaluation never trusts or mutates an agent's workspace.
"""

from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import time
from typing import Any

HARNESS_SCHEMA_VERSION = 1
DEFAULT_SCRATCH_ROOT = Path("target/field/workflows")
MAX_SCRATCH_BYTES = 500 * 1024 * 1024  # 500 MiB hard ceiling

FIXED_GIT_DATE = "2025-01-01T00:00:00Z"
FIXED_GIT_NAME = "Field Harness"
FIXED_GIT_EMAIL = "harness@example.invalid"

EXCLUDED_EXPORT_DIRS = frozenset(
    {
        ".git",
        ".anneal",
        "target",
        "node_modules",
        ".venv",
        "__pycache__",
        ".pytest_cache",
        "dist",
    }
)


def repo_root() -> Path:
    return Path(__file__).resolve().parents[2]


def write_file(root: Path, rel: str, content: str | bytes) -> Path:
    path = root / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    if isinstance(content, bytes):
        path.write_bytes(content)
    else:
        path.write_text(content, encoding="utf-8")
    return path


def clean_env(
    *,
    extra: dict[str, str] | None = None,
    preserve_toolchain_manifest: bool = True,
) -> dict[str, str]:
    """Return a clean subprocess environment isolated from outer Anneal/Git state."""
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("ANNEAL_", "GIT_", "FIELD_WORKFLOW_"))
    }
    if preserve_toolchain_manifest and "ANNEAL_TOOLCHAIN_MANIFEST" in os.environ:
        env["ANNEAL_TOOLCHAIN_MANIFEST"] = os.environ["ANNEAL_TOOLCHAIN_MANIFEST"]
    env["ANNEAL_STORE_DIR"] = "local"
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    if extra:
        env.update(extra)
    return env


def run_cmd(
    argv: list[str],
    *,
    cwd: Path,
    env: dict[str, str],
    timeout: int = 180,
) -> dict[str, Any]:
    """Execute a subprocess and capture exit code, stdout, stderr, and monotonic wall time."""
    t0 = time.monotonic()
    try:
        proc = subprocess.run(
            argv,
            cwd=cwd,
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout,
        )
        wall_s = round(time.monotonic() - t0, 4)
        return {
            "argv": argv,
            "rc": proc.returncode,
            "wall_s": wall_s,
            "stdout": proc.stdout,
            "stderr": proc.stderr,
            "timed_out": False,
        }
    except subprocess.TimeoutExpired as exc:
        wall_s = round(time.monotonic() - t0, 4)
        stdout = exc.stdout.decode("utf-8", errors="replace") if isinstance(exc.stdout, bytes) else (exc.stdout or "")
        stderr = exc.stderr.decode("utf-8", errors="replace") if isinstance(exc.stderr, bytes) else (exc.stderr or "")
        return {
            "argv": argv,
            "rc": 124,
            "wall_s": wall_s,
            "stdout": stdout,
            "stderr": stderr,
            "timed_out": True,
        }


def run_anneal(
    binary: Path,
    workspace: Path,
    args: list[str],
    *,
    env: dict[str, str],
    timeout: int = 180,
) -> dict[str, Any]:
    return run_cmd(
        [str(binary), "--workspace-root", str(workspace), *args],
        cwd=workspace,
        env=env,
        timeout=timeout,
    )


def git_run(repo: Path, args: list[str], env: dict[str, str], *, check: bool = True) -> subprocess.CompletedProcess[str]:
    git_env = dict(env)
    git_env.setdefault("GIT_AUTHOR_DATE", FIXED_GIT_DATE)
    git_env.setdefault("GIT_COMMITTER_DATE", FIXED_GIT_DATE)
    return subprocess.run(
        [
            "git",
            "-c",
            f"user.name={FIXED_GIT_NAME}",
            "-c",
            f"user.email={FIXED_GIT_EMAIL}",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.autocrlf=false",
            *args,
        ],
        cwd=repo,
        env=git_env,
        check=check,
        capture_output=True,
        text=True,
    )


def init_git_repo(repo: Path, env: dict[str, str], message: str = "Initial fixture") -> str:
    """Initialize a deterministic disposable Git repository and return HEAD^{tree}."""
    git_run(repo, ["init", "-q", "-b", "main"], env)
    git_run(repo, ["add", "-A"], env)
    git_run(repo, ["commit", "-q", "-m", message], env)
    return git_tree_hash(repo, env)


def commit_all(repo: Path, env: dict[str, str], message: str) -> str:
    git_run(repo, ["add", "-A"], env)
    git_run(repo, ["commit", "-q", "-m", message], env)
    return git_tree_hash(repo, env)


def git_tree_hash(repo: Path, env: dict[str, str], rev: str = "HEAD") -> str:
    res = git_run(repo, ["rev-parse", f"{rev}^{{tree}}"], env)
    return res.stdout.strip()


def git_head_commit(repo: Path, env: dict[str, str]) -> str:
    res = git_run(repo, ["rev-parse", "HEAD"], env)
    return res.stdout.strip()


def list_git_visible_files(repo: Path, env: dict[str, str]) -> list[str]:
    """Return sorted workspace-relative paths of all tracked + untracked non-ignored files that exist on disk."""
    res = git_run(
        repo,
        ["ls-files", "-z", "--cached", "--others", "--exclude-standard"],
        env,
    )
    paths: list[str] = []
    seen: set[str] = set()
    for raw in res.stdout.split("\0"):
        if not raw:
            continue
        if raw in seen:
            continue
        seen.add(raw)
        parts = Path(raw).parts
        if any(part in EXCLUDED_EXPORT_DIRS for part in parts):
            continue
        full = repo / raw
        if full.is_file() or full.is_symlink():
            paths.append(raw)
    paths.sort()
    return paths


def git_dirty_summary(repo: Path, env: dict[str, str]) -> tuple[list[str], str]:
    """Return sorted dirty file paths (tracked modified + untracked non-ignored) and a content signature."""
    status = git_run(repo, ["status", "--porcelain=v1", "-uall", "-z"], env, check=False)
    if status.returncode != 0:
        return [], "no-git"
    dirty: list[str] = []
    entries = status.stdout.split("\0")
    i = 0
    while i < len(entries):
        entry = entries[i]
        i += 1
        if not entry or len(entry) < 4:
            continue
        code = entry[:2]
        path = entry[3:]
        if "R" in code or "C" in code:
            # Skip old path token following rename/copy in -z output
            i += 1
        parts = Path(path).parts
        if any(p in EXCLUDED_EXPORT_DIRS for p in parts):
            continue
        dirty.append(path)
    dirty = sorted(set(dirty))
    h = hashlib.sha256()
    head = git_run(repo, ["rev-parse", "HEAD"], env, check=False).stdout.strip()
    h.update(head.encode("utf-8"))
    h.update(b"\0")
    for rel in dirty:
        h.update(rel.encode("utf-8"))
        h.update(b"\0")
        p = repo / rel
        if p.is_file():
            h.update(b"F")
            h.update(p.read_bytes())
        else:
            h.update(b"D")
        h.update(b"\0")
    return dirty, h.hexdigest()[:16]


def sync_git_visible_tree(src_repo: Path, dst_repo: Path, env: dict[str, str]) -> dict[str, Any]:
    """Overlay src_repo's Git-visible files onto an initialized pristine dst_repo.

    Preserves dst_repo's `.git` history (from the pristine fixture base) while
    making dst_repo's working tree match src_repo's exact Git-visible state.
    Deletes files tracked in dst_repo that are no longer present in src_repo,
    copies all Git-visible files from src_repo, and computes exact patch metrics
    relative to dst_repo's pristine HEAD.
    """
    src_files = set(list_git_visible_files(src_repo, env))
    dst_files = set(list_git_visible_files(dst_repo, env))

    # Remove files deleted in src_repo
    for rel in sorted(dst_files - src_files):
        target = dst_repo / rel
        if target.is_file() or target.is_symlink():
            target.unlink()

    # Copy all Git-visible files from src_repo
    for rel in sorted(src_files):
        s = src_repo / rel
        d = dst_repo / rel
        d.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(s, d)
        mode = stat.S_IMODE(s.stat().st_mode)
        d.chmod(mode | stat.S_IWUSR)

    # Compute diff stats against pristine HEAD
    diff_numstat = git_run(dst_repo, ["diff", "--numstat", "HEAD"], env)
    added = 0
    deleted = 0
    changed_files: set[str] = set()
    for line in diff_numstat.stdout.splitlines():
        parts = line.split("\t")
        if len(parts) == 3:
            a_s, d_s, rel = parts
            changed_files.add(rel)
            if a_s.isdigit():
                added += int(a_s)
            if d_s.isdigit():
                deleted += int(d_s)

    untracked_res = git_run(dst_repo, ["ls-files", "--others", "--exclude-standard"], env)
    untracked = [p for p in untracked_res.stdout.splitlines() if p]
    for rel in untracked:
        changed_files.add(rel)
        try:
            added += len((dst_repo / rel).read_text(encoding="utf-8", errors="replace").splitlines())
        except OSError:
            pass

    patch_hasher = hashlib.sha256()
    diff_raw = git_run(dst_repo, ["diff", "--binary", "HEAD"], env).stdout.encode("utf-8", errors="replace")
    patch_hasher.update(diff_raw)
    for rel in sorted(untracked):
        patch_hasher.update(b"\n+++UNTRACKED:")
        patch_hasher.update(rel.encode("utf-8"))
        patch_hasher.update(b"\n")
        patch_hasher.update((dst_repo / rel).read_bytes())

    return {
        "files_changed": sorted(changed_files),
        "files_changed_count": len(changed_files),
        "untracked_files": sorted(untracked),
        "lines_added": added,
        "lines_deleted": deleted,
        "patch_sha256": patch_hasher.hexdigest(),
    }


def file_sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        while chunk := fh.read(65536):
            h.update(chunk)
    return h.hexdigest()


def dir_size_bytes(path: Path) -> int:
    if not path.exists():
        return 0
    total = 0
    for root, _dirs, files in os.walk(path):
        for name in files:
            p = Path(root) / name
            try:
                if not p.is_symlink():
                    total += p.stat().st_size
            except OSError:
                pass
    return total


def parse_json_output(text: str) -> dict[str, Any] | None:
    stripped = text.strip()
    if not stripped:
        return None
    try:
        parsed = json.loads(stripped)
        return parsed if isinstance(parsed, dict) else {"value": parsed}
    except json.JSONDecodeError:
        return None
