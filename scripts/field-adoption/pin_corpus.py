#!/usr/bin/env python3
"""Pin public GitHub repositories by exact HEAD commit SHA + tarball SHA-256.

Reads `candidates.json`, resolves each repository's default-branch HEAD commit
via read-only `git ls-remote`, downloads the corresponding public source
archive from `codeload.github.com` under strict size and safety limits,
verifies that it unpacks safely without path traversal or excessive disk use,
and writes the reproducible pinned manifest `corpus.json`.

Usage (from Anneal repo root inside `nix develop`):
  nix develop --command python3 -B scripts/field-adoption/pin_corpus.py
"""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tarfile
import urllib.error
import urllib.request

ROOT = Path(__file__).resolve().parents[2]
SCRIPT_DIR = Path(__file__).resolve().parent
DEFAULT_CANDIDATES = SCRIPT_DIR / "candidates.json"
DEFAULT_CORPUS = SCRIPT_DIR / "corpus.json"
DEFAULT_CACHE = ROOT / "target/field/adoption/archives"

# Safety and scratch bounds: keep total cached archives comfortably below 800 MiB.
MAX_ARCHIVE_BYTES = 20 * 1024 * 1024  # 20 MiB compressed per repo
MAX_UNPACKED_BYTES = 120 * 1024 * 1024  # 120 MiB uncompressed per repo
MAX_ARCHIVE_MEMBERS = 25_000
MAX_TOTAL_CACHE_BYTES = 450 * 1024 * 1024  # 450 MiB total across all tarballs


def resolve_head_commit(repo: str) -> str:
    url = f"https://github.com/{repo}.git"
    proc = subprocess.run(
        ["git", "ls-remote", url, "HEAD"],
        capture_output=True,
        text=True,
        timeout=30,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"git ls-remote failed for {repo}: {proc.stderr.strip()}")
    for line in proc.stdout.splitlines():
        parts = line.split()
        if len(parts) >= 2 and parts[1] == "HEAD" and len(parts[0]) == 40:
            return parts[0]
    raise RuntimeError(f"no HEAD commit found for {repo}: {proc.stdout!r}")


def download_bounded(url: str, dest: Path, max_bytes: int) -> tuple[str, int]:
    req = urllib.request.Request(url, headers={"User-Agent": "anneal-field-adoption/1"})
    hasher = hashlib.sha256()
    total = 0
    tmp = dest.with_suffix(".part")
    tmp.parent.mkdir(parents=True, exist_ok=True)
    try:
        with urllib.request.urlopen(req, timeout=60) as resp, tmp.open("wb") as out:
            while True:
                chunk = resp.read(65536)
                if not chunk:
                    break
                total += len(chunk)
                if total > max_bytes:
                    raise ValueError(f"archive exceeds {max_bytes} byte limit")
                hasher.update(chunk)
                out.write(chunk)
        tmp.replace(dest)
    except Exception:
        if tmp.exists():
            tmp.unlink()
        raise
    return hasher.hexdigest(), total


def inspect_tar_safety(archive: Path) -> dict[str, int]:
    """Verify tarball has a single root directory, safe paths, and bounded size."""
    members = 0
    unpacked_bytes = 0
    skipped_links = 0
    top_dirs: set[str] = set()
    with tarfile.open(archive, mode="r:gz") as tf:
        for m in tf.getmembers():
            members += 1
            if members > MAX_ARCHIVE_MEMBERS:
                raise ValueError(f"member count exceeds {MAX_ARCHIVE_MEMBERS}")
            name = m.name
            if name == "pax_global_header":
                continue
            if name.startswith("/") or ".." in Path(name).parts:
                raise ValueError(f"unsafe path in archive: {name!r}")
            top = name.split("/", 1)[0]
            if top:
                top_dirs.add(top)
            if m.isreg():
                unpacked_bytes += m.size
                if unpacked_bytes > MAX_UNPACKED_BYTES:
                    raise ValueError(f"unpacked bytes exceed {MAX_UNPACKED_BYTES}")
            elif m.issym() or m.islnk():
                skipped_links += 1
            elif m.isdir():
                continue
            else:
                raise ValueError(f"unsupported special tar entry: {name!r}")
    if len(top_dirs) != 1:
        raise ValueError(f"expected 1 top-level dir, found {sorted(top_dirs)}")
    return {
        "member_count": members,
        "unpacked_bytes": unpacked_bytes,
        "symlink_count": skipped_links,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidates", type=Path, default=DEFAULT_CANDIDATES)
    parser.add_argument("--out", type=Path, default=DEFAULT_CORPUS)
    parser.add_argument("--cache-dir", type=Path, default=DEFAULT_CACHE)
    parser.add_argument("--limit", type=int, default=0, help="Optional cap on number of repos to pin")
    args = parser.parse_args()

    candidates = json.loads(args.candidates.read_text(encoding="utf-8"))
    args.cache_dir.mkdir(parents=True, exist_ok=True)

    pinned = []
    skipped = []
    total_cache_bytes = 0

    for idx, entry in enumerate(candidates, 1):
        if args.limit and len(pinned) >= args.limit:
            break
        repo_id = entry["id"]
        repo = entry["repo"]
        category = entry["category"]
        try:
            commit = resolve_head_commit(repo)
            url = f"https://codeload.github.com/{repo}/tar.gz/{commit}"
            archive = args.cache_dir / f"{repo_id}-{commit[:12]}.tar.gz"
            if archive.is_file():
                raw = archive.read_bytes()
                sha256 = hashlib.sha256(raw).hexdigest()
                size_bytes = len(raw)
            else:
                sha256, size_bytes = download_bounded(url, archive, MAX_ARCHIVE_BYTES)

            if total_cache_bytes + size_bytes > MAX_TOTAL_CACHE_BYTES:
                archive.unlink(missing_ok=True)
                raise ValueError("total cache budget reached")

            stats = inspect_tar_safety(archive)
            total_cache_bytes += size_bytes
            pinned.append(
                {
                    "id": repo_id,
                    "repo": repo,
                    "category": category,
                    "commit": commit,
                    "url": url,
                    "archive_sha256": sha256,
                    "archive_bytes": size_bytes,
                    **stats,
                }
            )
            print(
                f"[{idx}/{len(candidates)}] pinned {repo_id:<22} {repo:<34} "
                f"{commit[:10]}  {size_bytes/1024:7.1f} KiB  ({stats['member_count']} entries)",
                flush=True,
            )
        except Exception as exc:
            skipped.append({"id": repo_id, "repo": repo, "category": category, "reason": str(exc)})
            print(f"[{idx}/{len(candidates)}] SKIP   {repo_id:<22} {repo:<34} -> {exc}", flush=True)

    manifest = {
        "schema_version": 1,
        "count": len(pinned),
        "total_archive_bytes": total_cache_bytes,
        "repos": pinned,
        "skipped_candidates": skipped,
    }
    args.out.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    print(
        f"\nPinned {len(pinned)} repos ({total_cache_bytes / (1024*1024):.1f} MiB cached), "
        f"skipped {len(skipped)}. Wrote {args.out}",
        flush=True,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
