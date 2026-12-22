"""Hashing, host metadata, and tool probing shared by benchmark preflights."""

from __future__ import annotations

import hashlib
import os
import platform
import shutil
import subprocess
from pathlib import Path
from typing import Any


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def host_loadavg() -> list[float] | None:
    try:
        return [round(v, 2) for v in os.getloadavg()]
    except OSError:
        return None


def inspect_host() -> dict[str, Any]:
    return {
        "system": platform.system(),
        "machine": platform.machine(),
        "platform": platform.platform(),
        "python": platform.python_version(),
        "cpu_count": os.cpu_count(),
        "loadavg": host_loadavg(),
    }


def probe_tool_version(argv: list[str], timeout_s: int = 10) -> dict[str, Any]:
    exe = shutil.which(argv[0])
    if not exe:
        return {"available": False, "version": None}
    try:
        proc = subprocess.run(
            argv,
            capture_output=True,
            text=True,
            timeout=timeout_s,
        )
        lines = (proc.stdout or proc.stderr or "").strip().splitlines()
        return {
            "available": proc.returncode == 0,
            "version": lines[0] if lines else "",
        }
    except Exception as exc:  # noqa: BLE001
        return {"available": False, "error": str(exc)}


def extract_diagnostic(stdout: str, stderr: str) -> str:
    combined = (stderr or "").strip() or (stdout or "").strip()
    if not combined:
        return ""
    lines = [line.strip() for line in combined.splitlines() if line.strip()]
    return " | ".join(lines[:3])[:320]
