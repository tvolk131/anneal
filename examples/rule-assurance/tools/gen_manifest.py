#!/usr/bin/env python3
"""Deterministic release manifest generator (fixed third-party rule example).

Produces a byte-identical JSON manifest from declared input files:
- Explicit sorted POSIX relative paths (never relies on raw directory order)
- Content-addressed build_id derived from sorted input digests (no random UUIDs)
- Deterministic timestamp from SOURCE_DATE_EPOCH with fixed epoch fallback
  (946684800 = 2000-01-01T00:00:00Z) so it is reproducible under both
  `standard` and `normalized` execution policies
- No ambient workspace paths, hostnames, or process IDs
- Canonical JSON serialization (sort_keys=True, trailing newline)
"""

from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import json
import os
from pathlib import Path

DEFAULT_EPOCH = 946684800  # 2000-01-01T00:00:00Z (matches anneal-normalize-v1)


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


def resolve_timestamp() -> str:
    raw = os.environ.get("SOURCE_DATE_EPOCH", "").strip()
    epoch = int(raw) if raw.isdigit() else DEFAULT_EPOCH
    return dt.datetime.fromtimestamp(epoch, tz=dt.timezone.utc).strftime(
        "%Y-%m-%dT%H:%M:%SZ"
    )


def build_manifest(release_name: str, input_paths: list[str]) -> dict[str, object]:
    normalized_paths = sorted(Path(p).as_posix() for p in input_paths)
    entries: list[dict[str, object]] = []
    content_hasher = hashlib.sha256()
    content_hasher.update(release_name.encode("utf-8"))
    content_hasher.update(b"\0")

    for rel_path in normalized_paths:
        digest, size = sha256_file(Path(rel_path))
        entries.append(
            {
                "path": rel_path,
                "sha256": digest,
                "size_bytes": size,
            }
        )
        content_hasher.update(f"{rel_path}:{digest}:{size}\n".encode("utf-8"))

    return {
        "schema_version": 1,
        "release_name": release_name,
        "build_id": f"sha256:{content_hasher.hexdigest()[:16]}",
        "built_at": resolve_timestamp(),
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
    args.out.write_text(
        json.dumps(manifest, indent=2, sort_keys=True) + "\n",
        encoding="utf-8",
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
