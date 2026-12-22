#!/usr/bin/env python3
"""Download and verify pinned official build tools locally into target/track-f/tools.

No privileged or system-wide installation is performed. All downloads, caches,
and extracted binaries stay inside the specified tools directory (default:
``target/track-f/tools``).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import shutil
import stat
import subprocess
import sys
import urllib.request
from dataclasses import dataclass
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent.parent
DEFAULT_SCRATCH_ROOT = REPO_ROOT / "target" / "track-f"
DEFAULT_TOOLS_DIR = DEFAULT_SCRATCH_ROOT / "tools"


@dataclass(frozen=True)
class ToolSpec:
    name: str
    version: str
    url: str
    archive_sha256: str
    compressed: str  # "none" or "zst"
    license_note: str


# Official pinned releases verified for Darwin arm64 (Apple Silicon).
PINNED_DARWIN_ARM64: dict[str, ToolSpec] = {
    "bazel": ToolSpec(
        name="bazel",
        version="9.3.3",
        url="https://github.com/bazelbuild/bazel/releases/download/9.3.3/bazel-9.3.3-darwin-arm64",
        archive_sha256="5bcb76f9e94651f1eeec72243a69b03b4cd589c104611c583a59d4abbf9ea15a",
        compressed="none",
        license_note="Apache-2.0 (bazelbuild/bazel official release + .sha256)",
    ),
    "buck2": ToolSpec(
        name="buck2",
        version="2026-12-15",
        url="https://github.com/meta/buck2/releases/download/2026-12-15/buck2-aarch64-apple-darwin.zst",
        archive_sha256="84378678f0745db798e765652390fe7b6bcf32867d03bd05cafdb520c448c564",
        compressed="zst",
        license_note="Apache-2.0 OR MIT (meta/buck2 date-pinned release + GitHub asset sha256)",
    ),
}

NX_VERSION = "24.1.1"
NX_TARBALL_INTEGRITY = (
    "sha512-OITPcvD/ac/JY7TvCnp41sRRG5wRVHfPExgD3MoIRYBgpb4W16FRsacEhka1j0E/Pjft1RiWTWBdn0Vdajvbzg=="
)


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while True:
            chunk = f.read(1024 * 1024)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def verify_platform() -> tuple[str, str]:
    sys_name = platform.system()
    machine = platform.machine()
    if sys_name != "Darwin" or machine != "arm64":
        raise RuntimeError(
            f"Pinned tool hashes are configured for Darwin/arm64, found {sys_name}/{machine}. "
            "Add pinned official release URLs and SHA-256 checksums for this platform in "
            "scripts/comparison/fetch_tools.py before running."
        )
    return sys_name, machine


def download_file(url: str, dest: Path) -> None:
    dest.parent.mkdir(parents=True, exist_ok=True)
    tmp = dest.with_suffix(dest.suffix + ".part")
    req = urllib.request.Request(url, headers={"User-Agent": "anneal-track-f-benchmark/1"})
    with urllib.request.urlopen(req, timeout=120) as resp, tmp.open("wb") as out:
        shutil.copyfileobj(resp, out)
    tmp.replace(dest)


def ensure_binary(spec: ToolSpec, tools_dir: Path, verify_only: bool = False) -> Path:
    bin_dir = tools_dir / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    target_bin = bin_dir / spec.name
    meta_path = bin_dir / f"{spec.name}.verified.json"

    if target_bin.exists() and meta_path.exists():
        meta = json.loads(meta_path.read_text())
        if (
            meta.get("version") == spec.version
            and meta.get("archive_sha256") == spec.archive_sha256
            and sha256_file(target_bin) == meta.get("binary_sha256")
        ):
            return target_bin

    if target_bin.exists() and spec.compressed == "none":
        actual = sha256_file(target_bin)
        if actual == spec.archive_sha256:
            meta_path.write_text(
                json.dumps(
                    {
                        "name": spec.name,
                        "version": spec.version,
                        "url": spec.url,
                        "archive_sha256": spec.archive_sha256,
                        "binary_sha256": actual,
                    },
                    indent=2,
                )
                + "\n"
            )
            return target_bin

    if verify_only:
        raise RuntimeError(
            f"{spec.name} {spec.version} is not present or failed verification at {target_bin}. "
            "Run scripts/comparison/fetch_tools.py without --verify-only to fetch it."
        )

    downloads_dir = tools_dir.parent / "downloads"
    downloads_dir.mkdir(parents=True, exist_ok=True)
    archive_path = downloads_dir / f"{spec.name}-{spec.version}"
    if spec.compressed == "zst":
        archive_path = archive_path.with_suffix(".zst")

    try:
        download_file(spec.url, archive_path)
        actual_archive_sha = sha256_file(archive_path)
        if actual_archive_sha != spec.archive_sha256:
            raise RuntimeError(
                f"SHA-256 mismatch for {spec.name} ({spec.url}): "
                f"expected {spec.archive_sha256}, got {actual_archive_sha}"
            )

        if spec.compressed == "none":
            shutil.copy2(archive_path, target_bin)
        elif spec.compressed == "zst":
            zstd = shutil.which("zstd")
            if not zstd:
                raise RuntimeError("zstd is required to extract buck2; run inside `nix develop --command`.")
            subprocess.run([zstd, "-d", "-f", str(archive_path), "-o", str(target_bin)], check=True)
        else:
            raise RuntimeError(f"Unsupported compression: {spec.compressed}")

        target_bin.chmod(target_bin.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
        binary_sha = sha256_file(target_bin)
        meta_path.write_text(
            json.dumps(
                {
                    "name": spec.name,
                    "version": spec.version,
                    "url": spec.url,
                    "archive_sha256": actual_archive_sha,
                    "binary_sha256": binary_sha,
                },
                indent=2,
            )
            + "\n"
        )
    finally:
        if downloads_dir.exists():
            shutil.rmtree(downloads_dir, ignore_errors=True)

    return target_bin


def ensure_nx(tools_dir: Path, verify_only: bool = False) -> Path:
    nx_dir = tools_dir / "nx"
    nx_bin = nx_dir / "node_modules" / ".bin" / "nx"
    lock_src = SCRIPT_DIR / "nx-package-lock.json"
    pkg_src = SCRIPT_DIR / "nx-package.json"

    if not lock_src.exists() or not pkg_src.exists():
        raise RuntimeError(f"Missing pinned Nx lockfiles next to {__file__}")

    lock_data = json.loads(lock_src.read_text())
    nx_pkg_meta = lock_data.get("packages", {}).get("node_modules/nx", {})
    if nx_pkg_meta.get("version") != NX_VERSION or nx_pkg_meta.get("integrity") != NX_TARBALL_INTEGRITY:
        raise RuntimeError("Pinned nx-package-lock.json does not match expected Nx version/integrity hash.")

    if nx_bin.exists():
        installed_pkg = nx_dir / "node_modules" / "nx" / "package.json"
        if installed_pkg.exists():
            installed_ver = json.loads(installed_pkg.read_text()).get("version")
            if installed_ver == NX_VERSION:
                return nx_bin

    if verify_only:
        raise RuntimeError(
            f"Nx {NX_VERSION} is not installed at {nx_dir}. "
            "Run scripts/comparison/fetch_tools.py without --verify-only to install it."
        )

    npm = shutil.which("npm")
    if not npm:
        raise RuntimeError("npm is required to install local Nx; run inside `nix develop --command`.")

    nx_dir.mkdir(parents=True, exist_ok=True)
    shutil.copy2(pkg_src, nx_dir / "package.json")
    shutil.copy2(lock_src, nx_dir / "package-lock.json")
    npm_cache = tools_dir.parent / "npm-cache"
    try:
        subprocess.run(
            [npm, "ci", "--no-audit", "--no-fund", "--cache", str(npm_cache)],
            cwd=nx_dir,
            check=True,
        )
    finally:
        if npm_cache.exists():
            shutil.rmtree(npm_cache, ignore_errors=True)

    if not nx_bin.exists():
        raise RuntimeError(f"Expected Nx binary at {nx_bin} after npm ci")
    return nx_bin


def ensure_all_tools(tools_dir: Path = DEFAULT_TOOLS_DIR, verify_only: bool = False) -> dict[str, Path]:
    verify_platform()
    tools: dict[str, Path] = {}
    for name, spec in PINNED_DARWIN_ARM64.items():
        tools[name] = ensure_binary(spec, tools_dir, verify_only=verify_only)
    tools["nx"] = ensure_nx(tools_dir, verify_only=verify_only)
    return tools


def dir_size_bytes(path: Path) -> int:
    if not path.exists():
        return 0
    if path.is_file() or path.is_symlink():
        return path.lstat().st_size
    total = 0
    for root, _dirs, files in os.walk(path):
        for fname in files:
            p = Path(root) / fname
            try:
                total += p.lstat().st_size
            except OSError:
                pass
    return total


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Fetch and verify pinned comparison tools.")
    parser.add_argument("--tools-dir", type=Path, default=DEFAULT_TOOLS_DIR)
    parser.add_argument("--verify-only", action="store_true")
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args(argv)

    tools = ensure_all_tools(args.tools_dir, verify_only=args.verify_only)
    report = {
        "platform": f"{platform.system()}/{platform.machine()}",
        "tools": {
            "bazel": {
                "version": PINNED_DARWIN_ARM64["bazel"].version,
                "path": str(tools["bazel"]),
                "sha256": sha256_file(tools["bazel"]),
                "bytes": tools["bazel"].stat().st_size,
            },
            "buck2": {
                "version": PINNED_DARWIN_ARM64["buck2"].version,
                "path": str(tools["buck2"]),
                "archive_sha256": PINNED_DARWIN_ARM64["buck2"].archive_sha256,
                "binary_sha256": sha256_file(tools["buck2"]),
                "bytes": tools["buck2"].stat().st_size,
            },
            "nx": {
                "version": NX_VERSION,
                "path": str(tools["nx"]),
                "tarball_integrity": NX_TARBALL_INTEGRITY,
                "tree_bytes": dir_size_bytes(args.tools_dir / "nx"),
            },
        },
    }
    if args.json:
        print(json.dumps(report, indent=2))
    else:
        for k, v in report["tools"].items():
            print(f"{k}: version={v['version']} path={v['path']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
