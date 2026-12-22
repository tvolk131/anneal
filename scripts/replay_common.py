"""Shared toolchain selection, offline environment and logging for acceptance replays."""

from __future__ import annotations

import hashlib
import json
import os
import re
import subprocess
import time
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def resolve_toolchain_manifest(explicit: str | None) -> Path:
    candidates: list[Path] = []
    if explicit:
        candidates.append(Path(explicit))
    env_manifest = os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST")
    if env_manifest:
        candidates.append(Path(env_manifest))
    nix_store = Path("/nix/store")
    if nix_store.is_dir():
        candidates.extend(sorted(nix_store.glob("*-anneal-toolchains.json")))
    result_link = REPO_ROOT / "result"
    if result_link.exists():
        candidates.append(result_link.resolve())

    required = {"rust", "posix-runtime", "node", "python", "nickel"}
    for cand in candidates:
        if not cand.is_file():
            continue
        try:
            data = json.loads(cand.read_text())
            keys = set(data.get("toolchains", {}).keys())
            if required.issubset(keys):
                return cand
        except Exception:
            continue
    raise SystemExit(
        "Could not find an ANNEAL_TOOLCHAIN_MANIFEST with python, node, and nickel toolchains. "
        "Pass --manifest or run inside `nix develop`."
    )


def manifest_tool_paths(manifest_path: Path) -> dict[str, Path]:
    data = json.loads(manifest_path.read_text())
    toolchains = data.get("toolchains", {})
    found: dict[str, Path] = {}
    for tc in toolchains.values():
        for name, tool_path in tc.get("tools", {}).items():
            found[name] = Path(tool_path)
    return found


def build_base_env(manifest_path: Path) -> dict[str, str]:
    env = {
        key: value for key, value in os.environ.items() if not key.startswith(("ANNEAL_", "GIT_"))
    }
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env["UV_OFFLINE"] = "1"
    env["npm_config_offline"] = "true"
    env["ANNEAL_TOOLCHAIN_MANIFEST"] = str(manifest_path)
    tools = manifest_tool_paths(manifest_path)
    extra_bins: list[str] = []
    for key in ("node", "uv", "python3"):
        p = tools.get(key)
        if p and p.parent.is_dir():
            extra_bins.append(str(p.parent))
    # Fallback lookup for uv if not declared in manifest tools
    if "uv" not in tools:
        nix_store = Path("/nix/store")
        for uv_bin in sorted(nix_store.glob("*-uv-*/bin/uv")):
            extra_bins.append(str(uv_bin.parent))
            break
    if extra_bins:
        env["PATH"] = ":".join(extra_bins) + ":" + env.get("PATH", "")
    # Keep Anneal store isolated inside each scratch checkout's .anneal/ directory
    env["ANNEAL_STORE_DIR"] = "local"
    env.setdefault("NO_UPDATE_NOTIFIER", "1")
    return env


def run_cmd(
    argv: list[str],
    cwd: Path,
    env: dict[str, str],
    log_path: Path | None = None,
    timeout_seconds: int | None = None,
) -> dict[str, Any]:
    t0 = time.monotonic()
    proc = subprocess.run(
        argv,
        cwd=str(cwd),
        env=env,
        capture_output=True,
        timeout=timeout_seconds,
        text=True,
    )
    elapsed_ms = round((time.monotonic() - t0) * 1000, 1)
    if log_path is not None:
        log_path.parent.mkdir(parents=True, exist_ok=True)
        log_path.write_text(
            f"$ {' '.join(argv)}\n"
            f"# cwd: {cwd.name}\n"
            f"# exit: {proc.returncode} ({elapsed_ms} ms)\n\n"
            f"--- stdout ---\n{proc.stdout}\n"
            f"--- stderr ---\n{proc.stderr}\n"
        )
    return {
        "exit": proc.returncode,
        "duration_ms": elapsed_ms,
        "stdout": proc.stdout,
        "stderr": proc.stderr,
    }


def parse_pytest_counts(text: str) -> dict[str, int]:
    counts: dict[str, int] = {}
    for label in ("passed", "failed", "errors", "skipped", "warnings"):
        m = re.search(rf"(\d+)\s+{label}", text)
        if m:
            counts[label] = int(m.group(1))
    return counts
