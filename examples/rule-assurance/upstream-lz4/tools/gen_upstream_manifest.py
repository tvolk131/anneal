#!/usr/bin/env python3
"""Release manifest generator for the pinned upstream lz4/lz4 v1.10.0 bundle.

Default mode is deterministic (sorted relative paths, content-addressed
build_id, fixed/SOURCE_DATE_EPOCH timestamp, canonical JSON).
Pass `--flawed` to inject live wall-clock/UUID/cwd nondeterminism as a
negative assurance control.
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

DEFAULT_EPOCH = 946684800  # 2000-01-01T00:00:00Z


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


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release-name", required=True)
    parser.add_argument("--upstream-repo", required=True)
    parser.add_argument("--upstream-rev", required=True)
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--flawed", action="store_true")
    parser.add_argument("inputs", nargs="+")
    args = parser.parse_args(argv)

    normalized = sorted(Path(p).as_posix() for p in args.inputs)
    entries: list[dict[str, object]] = []
    content_hasher = hashlib.sha256()
    content_hasher.update(f"{args.release_name}:{args.upstream_rev}\0".encode("utf-8"))

    for rel in normalized:
        digest, size = sha256_file(Path(rel))
        entries.append({"path": rel, "sha256": digest, "size_bytes": size})
        content_hasher.update(f"{rel}:{digest}:{size}\n".encode("utf-8"))

    payload: dict[str, object] = {
        "schema_version": 1,
        "release_name": args.release_name,
        "upstream": {
            "repo": args.upstream_repo,
            "rev": args.upstream_rev,
        },
        "file_count": len(entries),
        "files": entries,
    }
    if args.flawed:
        payload["build_id"] = str(uuid.uuid4())
        payload["built_at_ns"] = time.time_ns()
        payload["workspace"] = os.getcwd()
    else:
        payload["build_id"] = f"sha256:{content_hasher.hexdigest()[:16]}"
        payload["built_at"] = resolve_timestamp()

    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(
        json.dumps(payload, indent=2, sort_keys=not args.flawed) + "\n",
        encoding="utf-8",
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
