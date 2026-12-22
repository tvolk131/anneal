#!/usr/bin/env python3
"""Audit Anneal release binaries for macOS/Linux host portability.

Checks that packaged `anneal` and `anneal-rustc-wrapper` executables match the
declared target platform and do not dynamically link against non-portable paths
such as `/nix/store`, `/opt/homebrew`, `/usr/local`, or build-directory RPATHs.
"""

from __future__ import annotations

import argparse
import json
import os
import platform as py_platform
import re
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

CANONICAL_PLATFORMS: Dict[str, Dict[str, Any]] = {
    "macos-aarch64": {
        "os": "macos",
        "arch": "aarch64",
        "rust_target": "aarch64-apple-darwin",
        "macho_arches": ("arm64",),
    },
    "macos-x86_64": {
        "os": "macos",
        "arch": "x86_64",
        "rust_target": "x86_64-apple-darwin",
        "macho_arches": ("x86_64",),
    },
    "linux-x86_64": {
        "os": "linux",
        "arch": "x86_64",
        "rust_target": "x86_64-unknown-linux-gnu",
        "elf_machines": ("x86-64", "amd64", "advanced micro devices x86-64"),
    },
    "linux-aarch64": {
        "os": "linux",
        "arch": "aarch64",
        "rust_target": "aarch64-unknown-linux-gnu",
        "elf_machines": ("aarch64", "arm64"),
    },
}

MACOS_ALLOWED_LIB_PREFIXES = (
    "/usr/lib/",
    "/System/Library/Frameworks/",
    "/System/Library/PrivateFrameworks/",
)

MACOS_ALLOWED_EXACT_LIBS = {
    "/usr/lib/libSystem.B.dylib",
    "/usr/lib/libiconv.2.dylib",
    "/usr/lib/libc++.1.dylib",
    "/usr/lib/libz.1.dylib",
    "/usr/lib/libobjc.A.dylib",
}

LINUX_ALLOWED_NEEDED = {
    "libc.so.6",
    "libm.so.6",
    "libdl.so.2",
    "librt.so.1",
    "libpthread.so.0",
    "libutil.so.1",
    "libgcc_s.so.1",
    "ld-linux-x86-64.so.2",
    "ld-linux-aarch64.so.1",
    "ld-musl-x86_64.so.1",
    "ld-musl-aarch64.so.1",
    "linux-vdso.so.1",
}

LINUX_ALLOWED_INTERPRETERS = {
    "/lib64/ld-linux-x86-64.so.2",
    "/lib/ld-linux-aarch64.so.1",
    "/lib/ld-musl-x86_64.so.1",
    "/lib/ld-musl-aarch64.so.1",
}

FORBIDDEN_PATH_MARKERS = (
    "/nix/store/",
    "/opt/homebrew/",
    "/usr/local/",
    "/home/",
    "/Users/",
    "/tmp/",
    "/var/",
)


def detect_host_platform() -> str:
    sys_name = py_platform.system().lower()
    machine = py_platform.machine().lower()

    if sys_name == "darwin":
        os_key = "macos"
    elif sys_name == "linux":
        os_key = "linux"
    else:
        raise ValueError(f"unsupported host OS: {sys_name}")

    if machine in ("arm64", "aarch64"):
        arch_key = "aarch64"
    elif machine in ("x86_64", "amd64"):
        arch_key = "x86_64"
    else:
        raise ValueError(f"unsupported host architecture: {machine}")

    return f"{os_key}-{arch_key}"


def parse_otool_l(output: str) -> List[str]:
    """Parse `otool -L <binary>` output into a sorted list of linked dylib paths."""
    deps: List[str] = []
    lines = output.splitlines()
    for line in lines[1:]:
        stripped = line.strip()
        if not stripped:
            continue
        # Format: "\t/usr/lib/libSystem.B.dylib (compatibility version ...)"
        path_part = stripped.split(" (", 1)[0].strip()
        if path_part:
            deps.append(path_part)
    return sorted(set(deps))


def parse_readelf_dynamic(output: str) -> Tuple[List[str], List[str]]:
    """Parse `readelf -d <binary>` into (needed_libs, rpaths)."""
    needed: List[str] = []
    rpaths: List[str] = []
    needed_re = re.compile(r"\(NEEDED\)\s+Shared library:\s+\[([^\]]+)\]")
    rpath_re = re.compile(r"\((?:RPATH|RUNPATH)\)\s+Library (?:rpath|runpath):\s+\[([^\]]+)\]")
    for line in output.splitlines():
        m = needed_re.search(line)
        if m:
            needed.append(m.group(1).strip())
            continue
        m = rpath_re.search(line)
        if m:
            for entry in m.group(1).split(":"):
                entry = entry.strip()
                if entry:
                    rpaths.append(entry)
    return sorted(set(needed)), sorted(set(rpaths))


def parse_readelf_interp(output: str) -> Optional[str]:
    m = re.search(r"Requesting program interpreter:\s+([^\]]+)\]", output)
    if m:
        return m.group(1).strip()
    return None


def parse_readelf_glibc_versions(output: str) -> List[str]:
    versions = sorted(set(re.findall(r"GLIBC_(\d+\.\d+(?:\.\d+)?)", output)), key=_ver_key)
    return [f"GLIBC_{v}" for v in versions]


def _ver_key(ver: str) -> Tuple[int, ...]:
    return tuple(int(part) for part in ver.split("."))


def parse_ldd(output: str) -> Tuple[List[str], List[str]]:
    """Parse `ldd <binary>` into (sonames, resolved_paths)."""
    sonames: List[str] = []
    resolved: List[str] = []
    for line in output.splitlines():
        stripped = line.strip()
        if not stripped or "not a dynamic executable" in stripped or "statically linked" in stripped:
            continue
        if "=>" in stripped:
            left, right = stripped.split("=>", 1)
            soname = left.strip()
            if soname:
                sonames.append(soname)
            right_path = right.strip().split(" (", 1)[0].strip()
            if right_path and right_path != "not found":
                resolved.append(right_path)
        else:
            path_part = stripped.split(" (", 1)[0].strip()
            if path_part:
                sonames.append(Path(path_part).name)
                if path_part.startswith("/"):
                    resolved.append(path_part)
    return sorted(set(sonames)), sorted(set(resolved))


def classify_macos_deps(deps: Sequence[str]) -> List[str]:
    """Return any macOS dynamic library dependencies outside the baseline Apple SDK."""
    non_portable: List[str] = []
    for dep in deps:
        if any(marker in dep for marker in FORBIDDEN_PATH_MARKERS):
            non_portable.append(dep)
            continue
        if dep in MACOS_ALLOWED_EXACT_LIBS:
            continue
        if dep.startswith(MACOS_ALLOWED_LIB_PREFIXES):
            continue
        non_portable.append(dep)
    return sorted(set(non_portable))


def classify_linux_deps(
    needed: Sequence[str],
    rpaths: Sequence[str] = (),
    interpreter: Optional[str] = None,
    resolved_paths: Sequence[str] = (),
) -> List[str]:
    """Return non-portable ELF dependencies, interpreters, or RPATH/RUNPATH entries."""
    issues: List[str] = []
    for lib in needed:
        if any(marker in lib for marker in FORBIDDEN_PATH_MARKERS):
            issues.append(f"needed:{lib}")
        elif lib not in LINUX_ALLOWED_NEEDED:
            issues.append(f"needed:{lib}")
    for rp in rpaths:
        issues.append(f"rpath:{rp}")
    if interpreter and interpreter not in LINUX_ALLOWED_INTERPRETERS:
        issues.append(f"interp:{interpreter}")
    for rp in resolved_paths:
        if any(marker in rp for marker in FORBIDDEN_PATH_MARKERS):
            issues.append(f"resolved:{rp}")
    return sorted(set(issues))


def _run_cmd(args: Sequence[str]) -> Tuple[int, str, str]:
    proc = subprocess.run(
        list(args),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=False,
    )
    return proc.returncode, proc.stdout, proc.stderr


def _check_binary_arch(binary: Path, expected_platform: str) -> Tuple[Optional[str], Optional[str]]:
    """Return (detected_file_desc, mismatch_reason_or_none)."""
    file_bin = shutil.which("file")
    if not file_bin:
        return None, None
    rc, stdout, _ = _run_cmd([file_bin, "-b", str(binary)])
    if rc != 0:
        return None, None
    desc = stdout.strip()
    desc_lower = desc.lower()
    spec = CANONICAL_PLATFORMS[expected_platform]
    if spec["os"] == "macos":
        if "mach-o" not in desc_lower:
            return desc, f"expected Mach-O binary for {expected_platform}, got: {desc}"
        if not any(arch in desc_lower for arch in spec["macho_arches"]):
            return desc, f"architecture mismatch for {expected_platform}: {desc}"
    elif spec["os"] == "linux":
        if "elf" not in desc_lower:
            return desc, f"expected ELF binary for {expected_platform}, got: {desc}"
        if not any(m in desc_lower for m in spec["elf_machines"]):
            return desc, f"architecture mismatch for {expected_platform}: {desc}"
    return desc, None


def inspect_binary(binary: Path, target_platform: str) -> Dict[str, Any]:
    """Inspect one executable for platform match and dynamic library portability."""
    if target_platform not in CANONICAL_PLATFORMS:
        raise ValueError(
            f"unsupported platform `{target_platform}`; expected one of: "
            + ", ".join(sorted(CANONICAL_PLATFORMS))
        )

    spec = CANONICAL_PLATFORMS[target_platform]
    target_os = spec["os"]
    host_os = "macos" if py_platform.system().lower() == "darwin" else py_platform.system().lower()

    report: Dict[str, Any] = {
        "binary": binary.name,
        "platform": target_platform,
        "checked": False,
        "portable": True,
        "inspector": "none",
        "deps": [],
        "non_portable": [],
        "warnings": [],
    }

    file_desc, arch_error = _check_binary_arch(binary, target_platform)
    if file_desc:
        report["file_type"] = file_desc
    if arch_error:
        report["portable"] = False
        report["non_portable"].append(arch_error)

    if target_os == "macos":
        otool = shutil.which("otool")
        if otool and host_os == "macos":
            rc, stdout, stderr = _run_cmd([otool, "-L", str(binary)])
            if rc != 0:
                report["warnings"].append(f"otool -L failed: {stderr.strip()}")
            else:
                deps = parse_otool_l(stdout)
                non_portable = classify_macos_deps(deps)
                report["checked"] = True
                report["inspector"] = "otool"
                report["deps"] = deps
                report["non_portable"].extend(non_portable)
                if non_portable:
                    report["portable"] = False
        else:
            report["warnings"].append(
                "otool unavailable on this host; skipping Mach-O dynamic library inspection"
            )
    elif target_os == "linux":
        readelf = shutil.which("readelf")
        ldd = shutil.which("ldd")
        if readelf:
            rc_d, out_d, err_d = _run_cmd([readelf, "-d", str(binary)])
            rc_l, out_l, _ = _run_cmd([readelf, "-l", str(binary)])
            rc_v, out_v, _ = _run_cmd([readelf, "-V", str(binary)])
            if rc_d != 0:
                report["warnings"].append(f"readelf -d failed: {err_d.strip()}")
            else:
                needed, rpaths = parse_readelf_dynamic(out_d)
                interp = parse_readelf_interp(out_l) if rc_l == 0 else None
                glibc_versions = parse_readelf_glibc_versions(out_v) if rc_v == 0 else []
                non_portable = classify_linux_deps(needed, rpaths=rpaths, interpreter=interp)
                report["checked"] = True
                report["inspector"] = "readelf"
                report["deps"] = needed
                if rpaths:
                    report["rpaths"] = rpaths
                if interp:
                    report["interpreter"] = interp
                if glibc_versions:
                    report["max_glibc"] = glibc_versions[-1]
                report["non_portable"].extend(non_portable)
                if non_portable:
                    report["portable"] = False
        elif ldd and host_os == "linux":
            rc, stdout, stderr = _run_cmd([ldd, str(binary)])
            if rc != 0 and "not a dynamic executable" not in (stdout + stderr):
                report["warnings"].append(f"ldd failed: {stderr.strip()}")
            else:
                sonames, resolved = parse_ldd(stdout)
                non_portable = classify_linux_deps(sonames, resolved_paths=resolved)
                report["checked"] = True
                report["inspector"] = "ldd"
                report["deps"] = sonames
                report["non_portable"].extend(non_portable)
                if non_portable:
                    report["portable"] = False
        else:
            report["warnings"].append(
                "readelf/ldd unavailable on this host; skipping ELF dynamic library inspection"
            )

    report["non_portable"] = sorted(set(report["non_portable"]))
    if report["non_portable"]:
        report["portable"] = False
    return report


def audit_binaries(
    binaries: Dict[str, Path], target_platform: str
) -> Dict[str, Any]:
    """Audit a mapping of archive-relative binary paths to host file paths."""
    per_binary: Dict[str, Any] = {}
    all_portable = True
    any_checked = False
    inspectors: List[str] = []

    for rel_path in sorted(binaries):
        res = inspect_binary(binaries[rel_path], target_platform)
        per_binary[rel_path] = res
        if res["checked"]:
            any_checked = True
        if res["inspector"] != "none":
            inspectors.append(res["inspector"])
        if not res["portable"]:
            all_portable = False

    unique_inspectors = sorted(set(inspectors))
    return {
        "platform": target_platform,
        "checked": any_checked,
        "portable": all_portable,
        "inspector": ",".join(unique_inspectors) if unique_inspectors else "none",
        "binaries": per_binary,
    }


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Audit Anneal binaries for non-Nix macOS/Linux host portability."
    )
    parser.add_argument(
        "binaries",
        nargs="+",
        type=Path,
        help="Executable files to inspect (e.g. anneal and anneal-rustc-wrapper).",
    )
    parser.add_argument(
        "--platform",
        default=None,
        choices=sorted(CANONICAL_PLATFORMS),
        help="Expected target platform (defaults to current host).",
    )
    parser.add_argument(
        "--strict",
        action="store_true",
        help="Exit non-zero if any binary has non-portable dependencies or arch mismatch.",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        dest="json_output",
        help="Print machine-readable JSON audit report.",
    )
    return parser


def main(argv: Optional[Sequence[str]] = None) -> int:
    args = _build_parser().parse_args(argv)
    target_platform = args.platform or detect_host_platform()

    mapping: Dict[str, Path] = {}
    for p in args.binaries:
        if not p.is_file():
            print(f"error: binary not found: {p}", file=sys.stderr)
            return 2
        mapping[p.name] = p

    report = audit_binaries(mapping, target_platform)
    if args.json_output:
        print(json.dumps(report, indent=2, sort_keys=True))
    else:
        status = "PORTABLE" if report["portable"] else "NON-PORTABLE"
        print(f"Portability audit ({target_platform}, inspector={report['inspector']}): {status}")
        for name, item in report["binaries"].items():
            line_status = "ok" if item["portable"] else "FAIL"
            extra = f" (max_glibc={item['max_glibc']})" if "max_glibc" in item else ""
            print(f"  - {name}: {line_status}{extra}")
            for dep in item["deps"]:
                tag = " [NON-PORTABLE]" if dep in item["non_portable"] else ""
                print(f"      dep: {dep}{tag}")
            for issue in item["non_portable"]:
                if issue not in item["deps"]:
                    print(f"      issue: {issue}")
            for warn in item["warnings"]:
                print(f"      warning: {warn}")

    if args.strict and not report["portable"]:
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
