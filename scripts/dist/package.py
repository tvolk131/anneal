#!/usr/bin/env python3
"""Build deterministic macOS/Linux distribution archives for Anneal.

Packages matching `anneal` + `anneal-rustc-wrapper` binaries together with the
portable agent skill (`skills/anneal/`), a machine-readable `manifest.json`, and
a POSIX-verifiable `MANIFEST.sha256` inside a single versioned root directory:

    anneal-<version>-<platform>.tar.gz
      anneal-<version>-<platform>/
        bin/anneal
        bin/anneal-rustc-wrapper
        share/anneal/skills/anneal/SKILL.md
        share/anneal/skills/anneal/agents/openai.yaml
        manifest.json
        MANIFEST.sha256

All tar headers (uid/gid/uname/gname/mtime/mode/order) and gzip metadata
(filename="", mtime=SOURCE_DATE_EPOCH, compresslevel=9) are normalized so
repeated runs over identical inputs produce bit-for-bit identical archives.
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import io
import json
import os
import re
import stat
import subprocess
import sys
import tarfile
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from portability import CANONICAL_PLATFORMS, audit_binaries, detect_host_platform  # noqa: E402

REPO_ROOT = SCRIPT_DIR.parents[1]
REQUIRED_SKILL_FILES = ("SKILL.md", "agents/openai.yaml")
VERSION_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._+-]{0,63}$")
ARCHIVE_SUFFIXES = (".tar.gz", ".tar.xz")


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while True:
            chunk = f.read(1024 * 1024)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def validate_version(version: str) -> str:
    v = version.strip()
    if not v or ".." in v or "/" in v or "\\" in v or not VERSION_RE.match(v):
        raise ValueError(
            f"invalid version `{version}`: must match {VERSION_RE.pattern} and contain no path separators or `..`"
        )
    return v


def infer_version_from_cargo(repo_root: Path) -> str:
    cargo_toml = repo_root / "Cargo.toml"
    if not cargo_toml.is_file():
        raise ValueError(f"cannot infer version: {cargo_toml} not found")
    in_pkg = False
    for raw in cargo_toml.read_text(encoding="utf-8").splitlines():
        line = raw.strip()
        if line.startswith("["):
            in_pkg = line == "[workspace.package]"
            continue
        if in_pkg:
            m = re.match(r'^version\s*=\s*"([^"]+)"', line)
            if m:
                return validate_version(m.group(1))
    raise ValueError(f"cannot infer version from [workspace.package] in {cargo_toml}")


def resolve_executable(path: Path, label: str) -> Path:
    if not path.exists():
        raise FileNotFoundError(f"missing {label} binary: {path}")
    resolved = path.resolve(strict=True)
    st = resolved.stat()
    if not stat.S_ISREG(st.st_mode):
        raise ValueError(f"{label} is not a regular file: {path}")
    if (st.st_mode & 0o111) == 0:
        raise ValueError(f"{label} is not executable: {path}")
    return resolved


def collect_skill_files(skill_dir: Path) -> List[Tuple[str, Path]]:
    if not skill_dir.is_dir():
        raise FileNotFoundError(f"portable skill directory not found: {skill_dir}")
    if skill_dir.is_symlink():
        raise ValueError(f"refusing symlinked skill directory: {skill_dir}")

    collected: List[Tuple[str, Path]] = []
    for root, dirs, files in os.walk(skill_dir, followlinks=False):
        dirs.sort()
        files.sort()
        root_path = Path(root)
        for dname in list(dirs):
            dpath = root_path / dname
            if dpath.is_symlink():
                raise ValueError(f"refusing symlink inside skill directory: {dpath}")
            if dname.startswith(".") or dname == "__pycache__":
                dirs.remove(dname)
        for fname in files:
            if fname == ".DS_Store":
                continue
            fpath = root_path / fname
            if fpath.is_symlink():
                raise ValueError(f"refusing symlink inside skill directory: {fpath}")
            if not fpath.is_file():
                raise ValueError(f"non-regular file inside skill directory: {fpath}")
            rel = fpath.relative_to(skill_dir).as_posix()
            collected.append((rel, fpath))

    rel_set = {rel for rel, _ in collected}
    missing = [req for req in REQUIRED_SKILL_FILES if req not in rel_set]
    if missing:
        raise ValueError(
            f"skill directory {skill_dir} missing required file(s): {', '.join(missing)}"
        )

    collected.sort(key=lambda item: item[0])
    return collected


def _add_dir_entry(tar: tarfile.TarFile, arcname: str, mtime: int) -> None:
    info = tarfile.TarInfo(name=arcname)
    info.type = tarfile.DIRTYPE
    info.mode = 0o755
    info.uid = 0
    info.gid = 0
    info.uname = ""
    info.gname = ""
    info.mtime = mtime
    info.size = 0
    tar.addfile(info)


def _add_file_entry(
    tar: tarfile.TarFile, arcname: str, data: bytes, mode: int, mtime: int
) -> None:
    info = tarfile.TarInfo(name=arcname)
    info.type = tarfile.REGTYPE
    info.mode = mode
    info.uid = 0
    info.gid = 0
    info.uname = ""
    info.gname = ""
    info.mtime = mtime
    info.size = len(data)
    tar.addfile(info, io.BytesIO(data))


def _ensure_parent_dirs(
    tar: tarfile.TarFile, created_dirs: set, rel_path: str, mtime: int
) -> None:
    parts = rel_path.split("/")[:-1]
    accum = ""
    for part in parts:
        accum = f"{accum}/{part}" if accum else part
        if accum not in created_dirs:
            _add_dir_entry(tar, accum, mtime)
            created_dirs.add(accum)


def write_checksums_file(out_dir: Path, checksums_name: str = "SHA256SUMS") -> Path:
    """Write a deterministic, sorted SHA256SUMS file for all release archives in out_dir."""
    archives = sorted(
        p
        for p in out_dir.iterdir()
        if p.is_file()
        and not p.is_symlink()
        and any(p.name.endswith(sfx) for sfx in ARCHIVE_SUFFIXES)
    )
    if not archives:
        raise FileNotFoundError(f"no release archives found in {out_dir}")

    lines: List[str] = []
    for archive in archives:
        digest = sha256_file(archive)
        lines.append(f"{digest}  {archive.name}\n")

    checksums_path = out_dir / checksums_name
    tmp_path = out_dir / f".{checksums_name}.tmp.{os.getpid()}"
    tmp_path.write_text("".join(lines), encoding="utf-8")
    os.replace(tmp_path, checksums_path)
    return checksums_path


def package_release(
    *,
    anneal_bin: Path,
    wrapper_bin: Path,
    skill_dir: Path,
    version: str,
    target_platform: str,
    out_dir: Path,
    source_date_epoch: int = 0,
    portability_check: str = "strict",
    archive_format: str = "tar.gz",
    checksums_name: str = "SHA256SUMS",
) -> Dict[str, Any]:
    """Build one deterministic distribution archive and checksum files."""
    version = validate_version(version)
    if target_platform not in CANONICAL_PLATFORMS:
        raise ValueError(
            f"unsupported platform `{target_platform}`; expected one of: "
            + ", ".join(sorted(CANONICAL_PLATFORMS))
        )
    if archive_format != "tar.gz":
        raise ValueError(f"unsupported archive format `{archive_format}`; supported: tar.gz")
    if portability_check not in ("strict", "warn", "off"):
        raise ValueError(f"invalid portability_check mode: {portability_check}")

    anneal_path = resolve_executable(anneal_bin, "anneal")
    wrapper_path = resolve_executable(wrapper_bin, "anneal-rustc-wrapper")
    skill_files = collect_skill_files(skill_dir)

    if portability_check == "off":
        portability_report: Dict[str, Any] = {
            "platform": target_platform,
            "checked": False,
            "portable": True,
            "inspector": "none",
            "binaries": {},
        }
    else:
        portability_report = audit_binaries(
            {
                "bin/anneal": anneal_path,
                "bin/anneal-rustc-wrapper": wrapper_path,
            },
            target_platform,
        )
        if not portability_report["portable"]:
            details = []
            for bname, info in portability_report["binaries"].items():
                if info["non_portable"]:
                    details.append(f"{bname}: {', '.join(info['non_portable'])}")
            summary = "; ".join(details)
            if portability_check == "strict":
                raise RuntimeError(
                    f"portability check failed for {target_platform}: {summary}. "
                    "Rebuild outside Nix (or pass --portability-check warn for local dev testing)."
                )
            print(
                f"warning: non-portable binary dependencies detected ({target_platform}): {summary}",
                file=sys.stderr,
            )

    root_name = f"anneal-{version}-{target_platform}"
    archive_name = f"{root_name}.{archive_format}"

    # Collect payload entries: (rel_path, bytes, mode, role)
    payload: List[Tuple[str, bytes, int, str]] = [
        ("bin/anneal", anneal_path.read_bytes(), 0o755, "binary"),
        ("bin/anneal-rustc-wrapper", wrapper_path.read_bytes(), 0o755, "wrapper"),
    ]
    for rel_skill, fpath in skill_files:
        payload.append((f"share/anneal/skills/anneal/{rel_skill}", fpath.read_bytes(), 0o644, "skill"))
    payload.sort(key=lambda item: item[0])

    file_records: List[Dict[str, Any]] = []
    manifest_sha_lines: List[str] = []
    for rel_path, data, mode, role in payload:
        digest = sha256_bytes(data)
        file_records.append(
            {
                "mode": f"{mode:04o}",
                "path": rel_path,
                "role": role,
                "sha256": digest,
                "size": len(data),
            }
        )
        manifest_sha_lines.append(f"{digest}  {rel_path}\n")

    manifest_obj = {
        "archive": archive_name,
        "files": file_records,
        "name": "anneal",
        "platform": target_platform,
        "portability": portability_report,
        "rust_target": CANONICAL_PLATFORMS[target_platform]["rust_target"],
        "schema_version": 1,
        "source_date_epoch": source_date_epoch,
        "version": version,
    }
    manifest_json_bytes = (json.dumps(manifest_obj, indent=2, sort_keys=True) + "\n").encode("utf-8")
    manifest_sha_bytes = "".join(manifest_sha_lines).encode("utf-8")

    # Build deterministic tar.gz in memory / atomic temp write
    all_entries: List[Tuple[str, bytes, int]] = [
        (rel_path, data, mode) for rel_path, data, mode, _ in payload
    ]
    all_entries.append(("MANIFEST.sha256", manifest_sha_bytes, 0o644))
    all_entries.append(("manifest.json", manifest_json_bytes, 0o644))
    all_entries.sort(key=lambda item: item[0])

    out_dir.mkdir(parents=True, exist_ok=True)
    archive_path = out_dir / archive_name
    tmp_archive = out_dir / f".{archive_name}.tmp.{os.getpid()}"

    with tmp_archive.open("wb") as raw_out:
        with gzip.GzipFile(
            filename="",
            mode="wb",
            fileobj=raw_out,
            compresslevel=9,
            mtime=source_date_epoch,
        ) as gz:
            with tarfile.open(fileobj=gz, mode="w", format=tarfile.USTAR_FORMAT) as tar:
                created_dirs: set = set()
                _add_dir_entry(tar, root_name, source_date_epoch)
                created_dirs.add(root_name)
                for rel_path, data, mode in all_entries:
                    arcname = f"{root_name}/{rel_path}"
                    _ensure_parent_dirs(tar, created_dirs, arcname, source_date_epoch)
                    _add_file_entry(tar, arcname, data, mode, source_date_epoch)

    os.replace(tmp_archive, archive_path)
    archive_sha256 = sha256_file(archive_path)
    archive_size = archive_path.stat().st_size

    sidecar_path = out_dir / f"{archive_name}.sha256"
    tmp_sidecar = out_dir / f".{archive_name}.sha256.tmp.{os.getpid()}"
    tmp_sidecar.write_text(f"{archive_sha256}  {archive_name}\n", encoding="utf-8")
    os.replace(tmp_sidecar, sidecar_path)

    checksums_path = write_checksums_file(out_dir, checksums_name=checksums_name)

    return {
        "archive": str(archive_path),
        "archive_name": archive_name,
        "checksums_file": str(checksums_path),
        "platform": target_platform,
        "portable": portability_report["portable"],
        "sha256": archive_sha256,
        "sidecar": str(sidecar_path),
        "size": archive_size,
        "source_date_epoch": source_date_epoch,
        "version": version,
    }


def merge_checksums(input_dirs: Sequence[Path], out_file: Path) -> Dict[str, Any]:
    """Scan directories for release archives, compute/verify SHA-256, and write a unified SHA256SUMS."""
    seen: Dict[str, Tuple[str, Path]] = {}
    for d in input_dirs:
        if not d.is_dir():
            raise FileNotFoundError(f"input directory not found: {d}")
        for p in sorted(d.rglob("*")):
            if not p.is_file() or p.is_symlink():
                continue
            if not any(p.name.endswith(sfx) for sfx in ARCHIVE_SUFFIXES):
                continue
            digest = sha256_file(p)
            # If a sidecar exists beside the archive, verify it matches!
            sidecar = p.with_name(p.name + ".sha256")
            if sidecar.is_file():
                expected = sidecar.read_text(encoding="utf-8").strip().split()[0].lower()
                if expected != digest:
                    raise RuntimeError(
                        f"sidecar checksum mismatch for {p}: expected {expected}, actual {digest}"
                    )
            if p.name in seen and seen[p.name][0] != digest:
                raise RuntimeError(
                    f"conflicting checksums for duplicate archive {p.name}: "
                    f"{seen[p.name][1]} ({seen[p.name][0]}) vs {p} ({digest})"
                )
            seen[p.name] = (digest, p)

    if not seen:
        raise FileNotFoundError("no release archives found in input directories")

    out_file.parent.mkdir(parents=True, exist_ok=True)
    lines = [f"{seen[name][0]}  {name}\n" for name in sorted(seen)]
    tmp = out_file.with_name(f".{out_file.name}.tmp.{os.getpid()}")
    tmp.write_text("".join(lines), encoding="utf-8")
    os.replace(tmp, out_file)

    return {
        "checksums_file": str(out_file),
        "count": len(seen),
        "entries": {name: seen[name][0] for name in sorted(seen)},
    }


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Build deterministic Anneal macOS/Linux distribution archives with checksums."
    )
    parser.add_argument(
        "--bin-dir",
        type=Path,
        default=None,
        help="Directory containing both `anneal` and `anneal-rustc-wrapper`.",
    )
    parser.add_argument(
        "--anneal",
        type=Path,
        default=None,
        help="Explicit path to `anneal` executable (overrides --bin-dir).",
    )
    parser.add_argument(
        "--wrapper",
        type=Path,
        default=None,
        help="Explicit path to `anneal-rustc-wrapper` executable (overrides --bin-dir).",
    )
    parser.add_argument(
        "--skill-dir",
        type=Path,
        default=REPO_ROOT / "skills" / "anneal",
        help="Path to portable agent skill directory (default: skills/anneal).",
    )
    parser.add_argument(
        "--version",
        default=None,
        help="Release version string (default: read from root Cargo.toml [workspace.package]).",
    )
    parser.add_argument(
        "--platform",
        default=None,
        choices=sorted(CANONICAL_PLATFORMS),
        help="Target platform key (default: auto-detect host platform).",
    )
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=REPO_ROOT / "target" / "dist",
        help="Output directory for archive, sidecar .sha256, and SHA256SUMS.",
    )
    parser.add_argument(
        "--source-date-epoch",
        type=int,
        default=int(os.environ.get("SOURCE_DATE_EPOCH", "0")),
        help="Fixed UNIX timestamp for tar/gzip headers (default: $SOURCE_DATE_EPOCH or 0).",
    )
    parser.add_argument(
        "--portability-check",
        choices=("strict", "warn", "off"),
        default="strict",
        help="Dynamic linkage/architecture audit mode (default: strict).",
    )
    parser.add_argument(
        "--merge-checksums",
        nargs="+",
        type=Path,
        default=None,
        metavar="DIR",
        help="Merge/verify archives across one or more directories into a single SHA256SUMS.",
    )
    parser.add_argument(
        "--checksums-out",
        type=Path,
        default=None,
        help="Destination file for --merge-checksums (default: <out-dir>/SHA256SUMS).",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        dest="json_output",
        help="Emit machine-readable JSON summary.",
    )
    return parser


def main(argv: Optional[Sequence[str]] = None) -> int:
    args = _build_parser().parse_args(argv)

    try:
        if args.merge_checksums is not None:
            out_file = args.checksums_out or (args.out_dir / "SHA256SUMS")
            result = merge_checksums(args.merge_checksums, out_file)
            if args.json_output:
                print(json.dumps(result, indent=2, sort_keys=True))
            else:
                print(f"Wrote {result['checksums_file']} ({result['count']} archive(s))")
            return 0

        if args.anneal is None and args.bin_dir is None:
            raise ValueError("specify --bin-dir <DIR> or both --anneal <PATH> and --wrapper <PATH>")
        anneal_bin = args.anneal or (args.bin_dir / "anneal")
        wrapper_bin = args.wrapper or (
            (args.bin_dir / "anneal-rustc-wrapper")
            if args.bin_dir is not None
            else (anneal_bin.parent / "anneal-rustc-wrapper")
        )
        version = args.version or infer_version_from_cargo(REPO_ROOT)
        target_platform = args.platform or detect_host_platform()

        result = package_release(
            anneal_bin=anneal_bin,
            wrapper_bin=wrapper_bin,
            skill_dir=args.skill_dir,
            version=version,
            target_platform=target_platform,
            out_dir=args.out_dir,
            source_date_epoch=args.source_date_epoch,
            portability_check=args.portability_check,
        )
    except Exception as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    if args.json_output:
        print(json.dumps(result, indent=2, sort_keys=True))
    else:
        print(f"Packaged:  {result['archive']} ({result['size']} bytes)")
        print(f"SHA-256:   {result['sha256']}")
        print(f"Sidecar:   {result['sidecar']}")
        print(f"Checksums: {result['checksums_file']}")
        print(f"Portable:  {result['portable']}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
