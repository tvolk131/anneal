"""Shared paths, environment capture, workspace preparation and injection.

All mutable state lives below target/outcomes/productivity/ (the run root).
Nothing here writes to the shared checkout, its Git metadata or global caches:
every workspace gets private CARGO_HOME, pnpm store, XDG and TMPDIR
directories, `ANNEAL_STORE_DIR=local`, and `GIT_CEILING_DIRECTORIES` so Git
discovery never reaches the shared repository.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import shlex
import shutil
import subprocess
import tarfile
import io
import time
from pathlib import Path
from typing import Any, Iterable

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
FIXTURE = HERE / "fixture"
RUN_ROOT = REPO / "target" / "outcomes" / "productivity"
DEFAULT_ANNEAL = REPO / "target" / "outcomes" / "before" / "anneal"
SOURCE_SUBDIR = "examples/polyglot"
# Git tree object of examples/polyglot at 934726a7 (unchanged since 776ccc4d).
PINNED_TREE = "bb34bbc9fe8f7b2598d2f502037526fec74d8949"
BUDGET_BYTES = 700 * 1024 * 1024

STAGES = 4
ARMS = ("native", "anneal")
WRAPPED_TOOLS = ("cargo", "node", "npm", "npx", "pnpm", "nickel", "python3", "tar", "git")
ANNEAL_ONLY_TOOLS = ("anneal",)
READONLY_GIT = {"status", "diff", "log", "show", "ls-files", "rev-parse", "blame", "grep"}

# Directories that are build state, never part of a source snapshot.
SNAPSHOT_EXCLUDE_DIRS = {".harness", ".anneal", "target", "node_modules", "dist", ".git"}
GENERATED_FILES = (
    "api/crates/core/generated/app.json",
    "web/packages/app/generated/app-config.json",
    "web/packages/client/generated/api-types.ts",
)
NATIVE_REMOVED = ("anneal.toml", "macros.bzl", "config/BUILD", "api/BUILD", "web/BUILD", "release/BUILD")
EXTRA_IGNORES = "target/\nnode_modules/\n/web/dist/\n/dist/\n"

ENV_DROP = {
    "PWD", "OLDPWD", "SHLVL", "_", "TMP", "TMPDIR", "TEMP", "TEMPDIR", "NIX_BUILD_TOP",
    "XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME", "CARGO_HOME",
    "ANNEAL_STORE_DIR", "GIT_DIR", "GIT_WORK_TREE", "CARGO_TARGET_DIR",
}


def now() -> float:
    return time.time()


def iso(ts: float | None = None) -> str:
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(ts if ts is not None else time.time()))


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def write_json(path: Path, data: Any) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_text(json.dumps(data, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    tmp.replace(path)


def read_json(path: Path, default: Any = None) -> Any:
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return default


def append_jsonl(path: Path, record: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    line = (json.dumps(record, sort_keys=True) + "\n").encode("utf-8")
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o644)
    try:
        os.write(fd, line)
    finally:
        os.close(fd)


def read_jsonl(path: Path) -> list[dict[str, Any]]:
    if not path.exists():
        return []
    out = []
    for line in path.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if line:
            try:
                out.append(json.loads(line))
            except json.JSONDecodeError:
                out.append({"corrupt_line": line[:200]})
    return out


# --------------------------------------------------------------------------- env


SHARED_NIXENV = RUN_ROOT / "nixenv.bin"
DEVSHELL_PROFILE = RUN_ROOT / "devshell-profile"


def capture_nix_env(out: Path) -> dict[str, str]:
    """Capture `nix develop --offline` exports once; reused for every command.

    The shell is captured with `--profile` below the run root so a concurrent
    `nix store gc` cannot delete toolchains during a multi-hour session
    (remove the profile links to release the root). A previously captured
    shared environment is reused when present.
    """
    if not out.exists() and SHARED_NIXENV.exists() and out != SHARED_NIXENV:
        out.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(SHARED_NIXENV, out)
    if not out.exists():
        out.parent.mkdir(parents=True, exist_ok=True)
        clean = {k: v for k, v in os.environ.items() if k not in ENV_DROP}
        proc = subprocess.run(
            ["nix", "develop", "--offline", "--profile", str(DEVSHELL_PROFILE), str(REPO),
             "--command", "env", "-0"],
            cwd=REPO, env=clean, capture_output=True, timeout=600,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"nix develop failed: {proc.stderr.decode()[-2000:]}")
        out.write_bytes(proc.stdout)
    env = {}
    for item in out.read_bytes().split(b"\0"):
        if b"=" in item:
            k, v = item.decode("utf-8", "replace").split("=", 1)
            if k not in ENV_DROP:
                env[k] = v
    return env


def which(name: str, path: str) -> str | None:
    for d in path.split(os.pathsep):
        cand = Path(d) / name
        if cand.is_file() and os.access(cand, os.X_OK):
            return str(cand)
    return None


def private_env(base: dict[str, str], home: Path, *, arm: str | None = None) -> dict[str, str]:
    """Environment with every cache and temp directory redirected below `home`."""
    env = dict(base)
    for sub in ("cargo", "pnpm-store", "xdg-cache", "xdg-data", "xdg-config", "xdg-state", "tmp"):
        (home / sub).mkdir(parents=True, exist_ok=True)
    env.update(
        CARGO_HOME=str(home / "cargo"),
        npm_config_store_dir=str(home / "pnpm-store"),
        npm_config_cache=str(home / "xdg-cache" / "npm"),
        PNPM_HOME=str(home / "pnpm-home"),
        XDG_CACHE_HOME=str(home / "xdg-cache"),
        XDG_DATA_HOME=str(home / "xdg-data"),
        XDG_CONFIG_HOME=str(home / "xdg-config"),
        XDG_STATE_HOME=str(home / "xdg-state"),
        TMPDIR=str(home / "tmp"),
        GIT_CEILING_DIRECTORIES=str(RUN_ROOT),
        ANNEAL_STORE_DIR="local",
        CARGO_TERM_COLOR="never",
        NO_COLOR="1",
        npm_config_offline="true",
    )
    if arm:
        env["HARNESS_ARM"] = arm
    return env


# --------------------------------------------------------------------- fixture


def export_pinned_tree(dest: Path, tree: str = PINNED_TREE) -> None:
    """Extract the pinned Git tree (read-only `git archive`) into `dest`."""
    proc = subprocess.run(
        ["git", "-C", str(REPO), "archive", "--format=tar", tree],
        capture_output=True, timeout=120,
        env={**os.environ, "GIT_OPTIONAL_LOCKS": "0"},
    )
    if proc.returncode != 0:
        raise RuntimeError(f"git archive {tree} failed: {proc.stderr.decode()[-500:]}")
    dest.mkdir(parents=True, exist_ok=True)
    with tarfile.open(fileobj=io.BytesIO(proc.stdout)) as tar:
        tar.extractall(dest, filter="data")


def apply_arm(ws: Path, arm: str) -> None:
    """Turn the pinned tree into the native or Anneal flavour of the project."""
    gi = ws / ".gitignore"
    gi.write_text(gi.read_text(encoding="utf-8") + EXTRA_IGNORES, encoding="utf-8")
    if arm == "native":
        for rel in NATIVE_REMOVED:
            (ws / rel).unlink()
        shutil.rmtree(ws / ".anneal", ignore_errors=True)
        shutil.copytree(FIXTURE / "native" / "tools", ws / "tools")
        for p in (ws / "tools").iterdir():
            p.chmod(0o755)
        shutil.copy2(FIXTURE / "native" / "DEVELOPING.md", ws / "DEVELOPING.md")
        shutil.copy2(FIXTURE / "native" / "README.md", ws / "README.md")
    elif arm == "anneal":
        shutil.copy2(FIXTURE / "anneal" / "DEVELOPING.md", ws / "DEVELOPING.md")
    else:
        raise ValueError(arm)


def git_init_baseline(ws: Path, env: dict[str, str]) -> str:
    """Private scratch repository so Git-aware tools see a clean baseline."""
    g = ["git", "-c", "user.name=outcome-harness", "-c", "user.email=harness@localhost",
         "-c", "init.defaultBranch=main", "-c", "commit.gpgsign=false"]
    for args in (["init", "-q"], ["add", "-A"], ["commit", "-q", "-m", "baseline"]):
        subprocess.run(g + args, cwd=ws, env=env, check=True, capture_output=True, timeout=60)
    return subprocess.run(["git", "rev-parse", "HEAD"], cwd=ws, env=env, check=True,
                          capture_output=True, text=True).stdout.strip()


def iter_source_files(root: Path) -> Iterable[Path]:
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = sorted(d for d in dirnames if d not in SNAPSHOT_EXCLUDE_DIRS)
        for f in sorted(filenames):
            p = Path(dirpath) / f
            if p.is_symlink():
                continue
            yield p


def snapshot(ws: Path, dest: Path) -> dict[str, str]:
    """Copy source files (no build state, no generated copies) and return a manifest."""
    manifest = {}
    for p in iter_source_files(ws):
        rel = p.relative_to(ws).as_posix()
        if rel in GENERATED_FILES:
            continue
        target = dest / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(p, target)
        manifest[rel] = sha256_file(p)
    write_json(dest.parent / (dest.name + ".manifest.json"), manifest)
    return manifest


def tree_bytes(path: Path) -> dict[str, int]:
    """Logical and allocated bytes below `path` (no symlink following)."""
    logical = allocated = files = 0
    if not path.exists():
        return {"logical": 0, "allocated": 0, "files": 0}
    for dirpath, dirnames, filenames in os.walk(path):
        for f in filenames:
            try:
                st = os.lstat(os.path.join(dirpath, f))
            except FileNotFoundError:
                continue
            logical += st.st_size
            allocated += st.st_blocks * 512
            files += 1
    return {"logical": logical, "allocated": allocated, "files": files}


def disk_breakdown(ws: Path, home: Path) -> dict[str, Any]:
    parts = {
        "workspace_total": ws,
        "cargo_target": ws / "api" / "target",
        "anneal_store": ws / ".anneal",
        "node_modules": ws / "web" / "node_modules",
        "private_home": home,
    }
    return {k: tree_bytes(v) for k, v in parts.items()}


# ------------------------------------------------------------------- injection


def apply_stage3(ws: Path) -> dict[str, Any]:
    """Teammate merge: metrics flag, two new tests, test glob, title regression.

    Edits are written against the task's specified names so they apply to any
    reasonable stage-2 state. Each step reports whether it applied.
    """
    inj = FIXTURE / "inject" / "stage3"
    result: dict[str, Any] = {}

    app = ws / "config" / "app.ncl"
    text = app.read_text(encoding="utf-8") if app.exists() else ""
    m = re.search(r"(audit_log\s*=\s*(?:true|false))(\s*,)?", text)
    if m and "metrics" not in text:
        insert = m.group(1) + ",\n    metrics = true" + ("," if m.group(2) else "")
        text = text[: m.start()] + insert + text[m.end():]
        app.write_text(text, encoding="utf-8")
        result["config_metrics_flag"] = True
    else:
        result["config_metrics_flag"] = False

    for src, rel in (("metrics.rs", "api/crates/server/tests/metrics.rs"),
                     ("metrics.test.ts", "web/packages/app/src/metrics.test.ts"),
                     ("MERGE_NOTES.md", "MERGE_NOTES.md")):
        dst = ws / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(inj / src, dst)
        result[f"added:{rel}"] = sha256_file(dst)

    pkg = ws / "web" / "package.json"
    try:
        data = json.loads(pkg.read_text(encoding="utf-8"))
        script = data.get("scripts", {}).get("test", "")
        if "packages/app/src/app.test.ts" in script:
            script = script.replace("packages/app/src/app.test.ts", "packages/app/src/*.test.ts")
        elif "*.test.ts" not in script and "metrics.test.ts" not in script:
            script = (script + " packages/app/src/metrics.test.ts").strip()
        data.setdefault("scripts", {})["test"] = script
        pkg.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
        result["web_test_script"] = script
    except (OSError, json.JSONDecodeError) as exc:
        result["web_test_script"] = f"failed: {exc}"

    result["title_regression"] = None
    client = ws / "web" / "packages" / "client"
    candidates = [client / "index.ts"] + sorted(
        p for p in client.rglob("*.ts") if "generated" not in p.parts and "node_modules" not in p.parts
        and p.name != "index.ts")
    for p in candidates:
        if p.exists():
            t = p.read_text(encoding="utf-8")
            if "Data Export" in t:
                p.write_text(t.replace("Data Export", "Data export", 1), encoding="utf-8")
                result["title_regression"] = p.relative_to(ws).as_posix()
                break
    return result


# ------------------------------------------------------------------ wrappers


def wrapper_stub(python: str, tool: str, state: Path, ws: Path, real: str | None) -> str:
    return (
        "#!/bin/sh\n"
        f"exec {shlex.quote(python)} -I {shlex.quote(str(HERE / 'toolwrap.py'))} "
        f"{shlex.quote(tool)} {shlex.quote(str(state))} {shlex.quote(str(ws))} "
        f"{shlex.quote(real or '')} \"$@\"\n"
    )


def env_sh(env: dict[str, str], bin_dir: Path) -> str:
    lines = ["# Source this before every command: `source .harness/env.sh`", "# Generated by the outcome-productivity harness."]
    for k in sorted(env):
        if k == "PATH":
            continue
        lines.append(f"export {k}={shlex.quote(env[k])}")
    lines.append(f"export PATH={shlex.quote(str(bin_dir) + os.pathsep + env['PATH'])}")
    return "\n".join(lines) + "\n"


def sanitise(obj: Any) -> Any:
    """Strip local paths and the account name from evidence before it is published."""
    home = os.path.expanduser("~")
    user = os.path.basename(home)
    reps = [(str(REPO), "$REPO"), (os.path.realpath(str(REPO)), "$REPO"), (home, "~")]

    def fix(v: str) -> str:
        for a, b in reps:
            v = v.replace(a, b)
        return v.replace(user, "<user>") if user and len(user) > 2 else v

    if isinstance(obj, str):
        return fix(obj)
    if isinstance(obj, list):
        return [sanitise(v) for v in obj]
    if isinstance(obj, dict):
        return {k: sanitise(v) for k, v in obj.items()}
    return obj
