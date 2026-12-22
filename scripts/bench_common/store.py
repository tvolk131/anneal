"""Store disk accounting, scratch budgets, and `anneal cache` snapshots."""

from __future__ import annotations

import json
import os
import re
import subprocess
from pathlib import Path
from typing import Any


def measure_dir_disk(path: Path) -> dict[str, int]:
    """Return file count, logical bytes, and inode-deduplicated physical bytes."""
    if not path.exists():
        return {"files": 0, "logical_bytes": 0, "physical_bytes": 0}
    files = 0
    logical = 0
    physical = 0
    seen_inodes: set[tuple[int, int]] = set()
    for root, _dirs, fnames in os.walk(path, followlinks=False):
        for fname in fnames:
            fpath = Path(root) / fname
            try:
                st = fpath.lstat()
            except OSError:
                continue
            if os.path.islink(fpath):
                continue
            files += 1
            logical += int(st.st_size)
            key = (int(st.st_dev), int(st.st_ino))
            if key not in seen_inodes:
                seen_inodes.add(key)
                blocks = getattr(st, "st_blocks", 0)
                physical += int(blocks) * 512 if blocks else int(st.st_size)
    return {"files": files, "logical_bytes": logical, "physical_bytes": physical}


def parse_cache_stats_text(text: str) -> dict[str, Any]:
    """Parse `anneal cache stats` text output into structured counts."""
    parsed: dict[str, Any] = {}
    patterns = {
        "blobs_count": r"^\s*blobs\s+(\d+)",
        "actions_count": r"^\s*actions\s+(\d+)",
        "snapshots_count": r"^\s*snapshots\s+(\d+)",
        "warm_trees_count": r"^\s*warm trees\s+(\d+)",
    }
    for key, pat in patterns.items():
        m = re.search(pat, text, flags=re.MULTILINE)
        if m:
            parsed[key] = int(m.group(1))
    return parsed


def check_scratch_budget(scratch_dir: Path, max_bytes: int) -> int:
    """Measure scratch logical disk usage and raise if it exceeds `max_bytes`."""
    used = measure_dir_disk(scratch_dir)["logical_bytes"]
    if used > max_bytes:
        raise RuntimeError(
            f"Scratch disk cap exceeded: {used / (1024 * 1024):.1f} MiB > "
            f"{max_bytes / (1024 * 1024):.1f} MiB"
        )
    return used


def measure_store_breakdown(
    *,
    anneal_bin: Path,
    ws: Path,
    store_dir: Path,
    env: dict[str, str],
    store_subdirs: dict[str, str],
    include_quarantined_keys: bool = False,
) -> dict[str, Any]:
    """Snapshot store disk usage, `anneal cache stats`, and quarantined entries.

    `store_subdirs` maps extra result keys to store-relative directories measured
    alongside `store_total`, `store_objects`, `store_claims`, and the workspace's
    `.anneal/local`.
    """
    result: dict[str, Any] = {
        "store_total": measure_dir_disk(store_dir),
        "store_objects": measure_dir_disk(store_dir / "objects"),
    }
    for key, rel in store_subdirs.items():
        result[key] = measure_dir_disk(store_dir / rel)
    result["store_claims"] = measure_dir_disk(store_dir / "claims")
    result["workspace_local"] = measure_dir_disk(ws / ".anneal" / "local")

    def cache(*args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [str(anneal_bin.resolve()), "--store-dir", str(store_dir), "cache", *args],
            cwd=ws,
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
        )

    stats_proc = cache("stats")
    q_proc = cache("quarantine", "--json")
    quarantined: list[dict[str, Any]] = []
    if q_proc.returncode == 0 and q_proc.stdout.strip():
        try:
            quarantined = list(json.loads(q_proc.stdout).get("quarantined") or [])
        except json.JSONDecodeError:
            pass
    result["cache_stats_cli"] = parse_cache_stats_text(stats_proc.stdout)
    result["quarantined_count"] = len(quarantined)
    if include_quarantined_keys:
        result["quarantined_keys"] = [q.get("key") for q in quarantined]
    return result
