#!/usr/bin/env python3
"""Vendor the Anneal contract library into a workspace, or check a vendored copy.

  python3 scripts/next-stdlib/vendor.py WORKSPACE            # copy or update
  python3 scripts/next-stdlib/vendor.py WORKSPACE --check    # stale or edited? (needs this checkout)
  python3 scripts/next-stdlib/vendor.py WORKSPACE --verify   # edited since vendoring? (lock only)

Anneal's loader resolves `load()` only inside the workspace, so the library
is copied to `<WORKSPACE>/<dest>` (default `third_party/anneal_contracts`).
The copy is byte-identical to `stdlib/contracts/` except `location.bzl`,
which records the destination package so macros can route their helper
scripts, and the package labels in `BUILD.anneal` for a non-default --dest.
`VENDOR.json` pins the library version and every file's SHA-256.
Re-vendoring removes files the previous lock listed and the library no
longer ships; it never deletes files it did not write.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "stdlib" / "contracts"
DEFAULT_DEST = "third_party/anneal_contracts"
LOCK = "VENDOR.json"
GENERATED = "location.bzl"


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def library_version(source: Path = SOURCE) -> str:
    m = re.search(r'^VERSION = "([^"]+)"', (source / "core.bzl").read_text(encoding="utf-8"), re.M)
    if not m:
        raise SystemExit("vendor: VERSION not found in core.bzl")
    return m.group(1)


def source_files(source: Path = SOURCE) -> dict[str, bytes]:
    files = {}
    for path in sorted(source.rglob("*")):
        rel = path.relative_to(source).as_posix()
        if path.is_dir() or "__pycache__" in rel or rel == GENERATED or path.name.startswith("."):
            continue
        # Only a consumer workspace owns these labels and VENDOR.json.
        # Loading the template as a package in Anneal itself breaks its graph.
        if rel == "BUILD.anneal.in":
            rel = "BUILD.anneal"
        files[rel] = path.read_bytes()
    return files


def location(dest: str) -> bytes:
    text = (SOURCE / GENERATED).read_text(encoding="utf-8")
    text, n = re.subn(r'^STDLIB = ".*"$', f'STDLIB = "//{dest}"', text, flags=re.M)
    if n != 1:
        raise SystemExit("vendor: STDLIB assignment not found in location.bzl")
    return text.encode("utf-8")


def validate_dest(dest: str) -> str:
    dest = dest.rstrip("/")
    if not dest or any(p in ("", ".", "..") for p in dest.split("/")) or not re.fullmatch(r"[A-Za-z0-9_./-]+", dest):
        raise SystemExit(f"vendor: --dest must be a clean relative package path, got {dest!r}")
    return dest


def expected(dest: str) -> dict[str, bytes]:
    files = source_files()
    files[GENERATED] = location(dest)
    # The self-check in BUILD.anneal names its helper labels by package.
    build = files["BUILD.anneal"].decode("utf-8")
    files["BUILD.anneal"] = build.replace(f'"//{DEFAULT_DEST}:', f'"//{dest}:').encode("utf-8")
    return files


def lock_bytes(dest: str, files: dict[str, bytes]) -> bytes:
    lock = {
        "library": "anneal-contracts",
        "version": library_version(),
        "source": "stdlib/contracts",
        "package": f"//{dest}",
        "files": {rel: sha256(data) for rel, data in sorted(files.items())},
    }
    return (json.dumps(lock, indent=2, sort_keys=True) + "\n").encode("utf-8")


def read_lock(target: Path) -> dict | None:
    try:
        return json.loads((target / LOCK).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None


def preflight(workspace: Path, dest: str, *, writing: bool) -> None:
    """Check all paths before changing any file, including stale lock entries."""
    def validate_path(base, rel):
        if any(part in ("", ".", "..") for part in rel.split("/")) or "\0" in rel:
            raise SystemExit(f"vendor: unsafe path {rel!r}")
        path = base
        for part in rel.split("/"):
            path = path / part
            if path.is_symlink():
                raise SystemExit(f"vendor: refusing symlink {path}")
        return path

    target = validate_path(workspace, dest)
    lock_path = validate_path(target, LOCK)
    lock = read_lock(target)
    if lock_path.exists() and (
        not isinstance(lock, dict) or lock.get("library") != "anneal-contracts"
        or lock.get("package") != f"//{dest}" or not isinstance(lock.get("files"), dict)
        or not lock["files"]
    ):
        raise SystemExit(f"vendor: invalid or unrelated {lock_path}")
    old = lock["files"] if lock else {}
    new = expected(dest)
    for rel in sorted(set(old) | set(new) | {LOCK}):
        path = validate_path(target, rel)
        if not path.exists():
            continue
        if not path.is_file() or (writing and path.stat().st_nlink != 1):
            raise SystemExit(f"vendor: expected a private regular file at {path}")
        if writing and rel != LOCK:
            if rel not in old and path.read_bytes() != new[rel]:
                raise SystemExit(f"vendor: refusing to overwrite unrelated {path}")
            if rel not in new and sha256(path.read_bytes()) != old[rel]:
                raise SystemExit(f"vendor: refusing to delete modified {path}")


def vendor(workspace: Path, dest: str) -> list[str]:
    target = workspace / dest
    files = expected(dest)
    old = read_lock(target) or {}
    changed = []
    for rel in sorted(set(old.get("files", {})) - set(files)):
        stale = target / rel
        if stale.is_file():
            stale.unlink()
            changed.append(f"removed {rel}")
    for rel, data in files.items():
        out = target / rel
        if out.is_file() and out.read_bytes() == data:
            continue
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_bytes(data)
        changed.append(f"wrote {rel}")
    lock = lock_bytes(dest, files)
    if not (target / LOCK).is_file() or (target / LOCK).read_bytes() != lock:
        (target / LOCK).write_bytes(lock)
        changed.append(f"wrote {LOCK}")
    return changed


def check(workspace: Path, dest: str) -> list[str]:
    """Problems relative to this checkout's library (staleness and local edits)."""
    target = workspace / dest
    files = expected(dest)
    problems = []
    for rel, data in files.items():
        path = target / rel
        if not path.is_file():
            problems.append(f"missing {rel}")
        elif path.read_bytes() != data:
            problems.append(f"differs {rel}")
    lock = read_lock(target)
    if lock is None:
        problems.append(f"missing {LOCK}")
    else:
        for rel in sorted(set(lock.get("files", {})) - set(files)):
            if (target / rel).exists():
                problems.append(f"stale {rel} (no longer shipped)")
        if (target / LOCK).read_bytes() != lock_bytes(dest, files):
            problems.append(f"differs {LOCK} (vendored {lock.get('version')}, library {library_version()})")
    return problems


def verify(workspace: Path, dest: str) -> list[str]:
    """Problems relative to VENDOR.json only: hand edits or deletions after vendoring."""
    target = workspace / dest
    lock = read_lock(target)
    if lock is None:
        return [f"missing or unreadable {LOCK}"]
    problems = []
    if lock.get("package") != f"//{dest}":
        problems.append(f"{LOCK} was written for {lock.get('package')}, not //{dest}")
    for rel, digest in sorted(lock.get("files", {}).items()):
        path = target / rel
        if not path.is_file():
            problems.append(f"missing {rel}")
        elif sha256(path.read_bytes()) != digest:
            problems.append(f"edited {rel}")
    return problems


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("workspace", type=Path)
    ap.add_argument("--dest", default=DEFAULT_DEST, help=f"package path inside the workspace (default {DEFAULT_DEST})")
    mode = ap.add_mutually_exclusive_group()
    mode.add_argument("--check", action="store_true", help="fail if the copy differs from this checkout's library")
    mode.add_argument("--verify", action="store_true", help="fail if the copy differs from its VENDOR.json")
    args = ap.parse_args(argv)
    dest = validate_dest(args.dest)
    workspace = args.workspace.resolve()
    if not workspace.is_dir():
        raise SystemExit(f"vendor: workspace {workspace} does not exist")
    preflight(workspace, dest, writing=not (args.check or args.verify))
    if args.check or args.verify:
        problems = check(workspace, dest) if args.check else verify(workspace, dest)
        for p in problems:
            print(f"{dest}: {p}")
        if problems:
            print(f"vendor: {len(problems)} problem(s); rerun `python3 scripts/next-stdlib/vendor.py {args.workspace}`"
                  + (f" --dest {dest}" if dest != DEFAULT_DEST else ""), file=sys.stderr)
            return 1
        print(f"vendor: //{dest} matches anneal-contracts {library_version()}")
        return 0
    changed = vendor(workspace, dest)
    for c in changed:
        print(f"{dest}: {c}")
    print(f"vendor: //{dest} is anneal-contracts {library_version()} ({len(changed)} change(s))")
    print(f'load("//{dest}:core.bzl", ...)  # also openapi, rust, postgres, protobuf, graphql, deploy')
    return 0


if __name__ == "__main__":
    sys.exit(main())
