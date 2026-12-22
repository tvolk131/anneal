#!/usr/bin/env python3
"""Deliberately flawed release manifest generator (negative assurance control).

Demonstrates four common rule-author nondeterminism bugs that pass a single
build and falsely claim `deterministic = True`, but are immediately caught by
`anneal reproducibility check //:flawed_manifest --replicates 2 --json`:

1. Live wall-clock timestamp (`datetime.now()` / `time.time_ns()`)
2. Random UUID build identifier (`uuid.uuid4()`)
3. Ambient sandbox path (`os.getcwd()`) and process ID (`os.getpid()`)
4. Raw unsorted directory iteration (`os.listdir()`) and non-canonical JSON

See `fixes/gen_manifest_flawed.patch` for the minimal diff that repairs all four.
"""

from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import json
import os
import time
import uuid
from pathlib import Path


def sha256_file(path: Path) -> tuple[str, int]:
    digest = hashlib.sha256()
    size = 0
    with path.open("rb") as fh:
        while True:
            chunk = fh.read(65536)
            if not chunk:
                break
            digest.update(chunk)
            size += len(chunk)
    return digest.hexdigest(), size


def build_manifest(release_name: str, input_paths: list[str]) -> dict[str, object]:
    # BUG 4: Walk parent directories via unsorted os.listdir() instead of sorting
    # declared inputs explicitly.
    discovered: list[str] = []
    seen_dirs: set[str] = set()
    for raw in input_paths:
        parent = Path(raw).parent.as_posix()
        if parent not in seen_dirs:
            seen_dirs.add(parent)
            for name in os.listdir(parent or "."):
                candidate = (Path(parent) / name).as_posix()
                if candidate in input_paths:
                    discovered.append(candidate)

    entries: list[dict[str, object]] = []
    for rel_path in discovered:
        digest, size = sha256_file(Path(rel_path))
        entries.append(
            {
                "path": rel_path,
                "sha256": digest,
                "size_bytes": size,
            }
        )

    return {
        "schema_version": 1,
        "release_name": release_name,
        # BUG 2: Random UUID changes on every replicate.
        "build_id": str(uuid.uuid4()),
        # BUG 1: Live wall clock changes between replicates.
        "built_at": dt.datetime.now(tz=dt.timezone.utc).isoformat(),
        "built_at_ns": time.time_ns(),
        # BUG 3: Ambient workspace directory and PID leak host/sandbox details.
        "workspace": os.getcwd(),
        "pid": os.getpid(),
        "file_count": len(entries),
        "files": entries,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release-name", required=True)
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("inputs", nargs="+")
    args = parser.parse_args(argv)

    manifest = build_manifest(args.release_name, args.inputs)
    args.out.parent.mkdir(parents=True, exist_ok=True)
    # BUG 4 (cont.): Unsorted JSON keys.
    args.out.write_text(
        json.dumps(manifest, indent=2, sort_keys=False) + "\n",
        encoding="utf-8",
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
