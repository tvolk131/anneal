#!/usr/bin/env python3
"""Output parsers, path sanitizer, and native sandbox isolation helpers.

Used by scripts/outcome-adoption/run.py to parse native test outputs across
Rust, Python, and Node/TypeScript ecosystems, sanitize benchmark JSONL records,
and isolate reviewed native test invocations.
"""

from __future__ import annotations

import os
import re
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

CARGO_SUMMARY_RE = re.compile(
    r"test result:\s+(?:ok|FAILED)\.\s+"
    r"(\d+)\s+passed;\s+(\d+)\s+failed;\s+(\d+)\s+ignored;\s+"
    r"(\d+)\s+measured;\s+(\d+)\s+filtered out"
)
CARGO_FAIL_RE = re.compile(r"^test\s+(.+?)\s+\.\.\.\s+FAILED$", re.MULTILINE)

PYTEST_SUMMARY_LINE_RE = re.compile(
    r"^(?:=+\s+)?(\d+\s+(?:passed|failed|skipped|errors?|xfailed|xpassed|deselected)[^\n]*?)\s+in\s+[0-9.]+s(?:\s+\([^)]*\))?(?:\s+=+)?\s*$",
    re.MULTILINE,
)
PYTEST_COUNT_RE = re.compile(
    r"(\d+)\s+(passed|failed|skipped|errors?|xfailed|xpassed|deselected)"
)
PYTEST_FAIL_RE = re.compile(r"^FAILED\s+([^\s]+)", re.MULTILINE)

NODE_STAT_RE = re.compile(
    r"^(?:#|ℹ)\s+(tests|pass|fail|cancelled|skipped|todo)\s+(\d+)\s*$",
    re.MULTILINE,
)
TAP_PLAN_RE = re.compile(r"^1\.\.(\d+)\s*$", re.MULTILINE)
TAP_CASE_RE = re.compile(r"^(ok|not ok)\s+\d+(?:\s+-\s+(.*))?$", re.MULTILINE)

VITEST_TESTS_RE = re.compile(
    r"^\s*Tests\s+(.+?)\s+\((\d+)\)\s*$", re.MULTILINE
)
VITEST_PART_RE = re.compile(r"(\d+)\s+(passed|failed|skipped|todo)")

ANSI_RE = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
USER_HOME_PATH_RE = re.compile(r"/(?:Users|home)/[^/\s\"'<>:]+")
NIX_STORE_RE = re.compile(r"/nix/store/[a-z0-9]{32}-([A-Za-z0-9._+-]+)")
TMP_PATH_RE = re.compile(r"(?:/private)?/(?:tmp|var/folders)/[^\s\"'<>:]+")

SENSITIVE_HOME_SUBPATHS = (
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    ".config/gh",
    ".cargo/credentials",
    ".cargo/credentials.toml",
)


@dataclass
class CaseCounts:
    total: int = 0
    passed: int = 0
    failed: int = 0
    skipped: int = 0
    failed_cases: list[str] = field(default_factory=list)
    parsed: bool = False

    def to_dict(self) -> dict[str, Any]:
        return {
            "total": self.total,
            "passed": self.passed,
            "failed": self.failed,
            "skipped": self.skipped,
            "failed_cases": self.failed_cases[:25],
            "parsed": self.parsed,
        }


def strip_ansi(text: str) -> str:
    return ANSI_RE.sub("", text)


def parse_cargo_test_output(text: str) -> CaseCounts:
    clean = strip_ansi(text)
    passed = failed = skipped = 0
    matches = list(CARGO_SUMMARY_RE.finditer(clean))
    for m in matches:
        passed += int(m.group(1))
        failed += int(m.group(2))
        skipped += int(m.group(3))
    failed_cases = sorted({m.group(1).strip() for m in CARGO_FAIL_RE.finditer(clean)})
    total = passed + failed + skipped
    return CaseCounts(
        total=total,
        passed=passed,
        failed=failed,
        skipped=skipped,
        failed_cases=failed_cases,
        parsed=bool(matches),
    )


def parse_pytest_output(text: str) -> CaseCounts:
    clean = strip_ansi(text)
    matches = list(PYTEST_SUMMARY_LINE_RE.finditer(clean))
    if not matches:
        return CaseCounts(parsed=False)
    summary = matches[-1].group(1)
    counts: dict[str, int] = {}
    for num, label in PYTEST_COUNT_RE.findall(summary):
        key = "error" if label.startswith("error") else label
        counts[key] = counts.get(key, 0) + int(num)
    passed = counts.get("passed", 0) + counts.get("xpassed", 0)
    failed = counts.get("failed", 0) + counts.get("error", 0)
    skipped = counts.get("skipped", 0) + counts.get("xfailed", 0)
    total = passed + failed + skipped
    failed_cases = sorted({m.group(1).strip() for m in PYTEST_FAIL_RE.finditer(clean)})
    return CaseCounts(
        total=total,
        passed=passed,
        failed=failed,
        skipped=skipped,
        failed_cases=failed_cases,
        parsed=True,
    )


def parse_node_test_output(text: str) -> CaseCounts:
    clean = strip_ansi(text)
    stats: dict[str, int] = {}
    for key, num in NODE_STAT_RE.findall(clean):
        stats[key] = int(num)
    failed_cases: list[str] = []
    if stats and "tests" in stats:
        total = stats["tests"]
        passed = stats.get("pass", 0)
        failed = stats.get("fail", 0) + stats.get("cancelled", 0)
        skipped = stats.get("skipped", 0) + stats.get("todo", 0)
        for m in TAP_CASE_RE.finditer(clean):
            if m.group(1) == "not ok":
                name = (m.group(2) or "").strip()
                if name:
                    failed_cases.append(name)
        return CaseCounts(
            total=total,
            passed=passed,
            failed=failed,
            skipped=skipped,
            failed_cases=sorted(set(failed_cases)),
            parsed=True,
        )

    # Fallback to TAP ok / not ok lines if summary footer was omitted.
    cases = list(TAP_CASE_RE.finditer(clean))
    if not cases:
        return CaseCounts(parsed=False)
    passed = failed = skipped = 0
    for m in cases:
        status = m.group(1)
        desc = (m.group(2) or "").strip()
        if status == "not ok":
            failed += 1
            if desc:
                failed_cases.append(desc)
        elif "# SKIP" in desc.upper() or "# TODO" in desc.upper():
            skipped += 1
        else:
            passed += 1
    return CaseCounts(
        total=passed + failed + skipped,
        passed=passed,
        failed=failed,
        skipped=skipped,
        failed_cases=sorted(set(failed_cases)),
        parsed=True,
    )


def parse_vitest_output(text: str) -> CaseCounts:
    clean = strip_ansi(text)
    matches = list(VITEST_TESTS_RE.finditer(clean))
    if not matches:
        return CaseCounts(parsed=False)
    body, total_s = matches[-1].group(1), matches[-1].group(2)
    counts: dict[str, int] = {}
    for num, label in VITEST_PART_RE.findall(body):
        counts[label] = int(num)
    passed = counts.get("passed", 0)
    failed = counts.get("failed", 0)
    skipped = counts.get("skipped", 0) + counts.get("todo", 0)
    return CaseCounts(
        total=int(total_s),
        passed=passed,
        failed=failed,
        skipped=skipped,
        failed_cases=[],
        parsed=True,
    )


PARSERS = {
    "cargo": parse_cargo_test_output,
    "pytest": parse_pytest_output,
    "node_test": parse_node_test_output,
    "vitest": parse_vitest_output,
}


def parse_native_output(parser_name: str, text: str) -> CaseCounts:
    fn = PARSERS.get(parser_name)
    if fn is None:
        raise ValueError(f"unknown native test parser {parser_name!r}")
    return fn(text)


def sanitize_text(
    value: str,
    repo_root: Path,
    scratch_root: Path | None = None,
) -> str:
    """Scrub host-specific paths, home directories, nix store hashes, and tmp paths."""
    out = strip_ansi(value)
    if scratch_root is not None:
        out = out.replace(str(scratch_root.resolve()), "<scratch>")
    out = out.replace(str(repo_root.resolve()), "<repo>")
    home = str(Path.home())
    if home and home != "/":
        out = out.replace(home, "<home>")
    out = USER_HOME_PATH_RE.sub("<home>", out)
    out = NIX_STORE_RE.sub(r"<nix-store>/\1", out)
    out = TMP_PATH_RE.sub("<tmp>", out)
    return out


def sanitize_obj(
    obj: Any,
    repo_root: Path,
    scratch_root: Path | None = None,
) -> Any:
    if isinstance(obj, str):
        return sanitize_text(obj, repo_root, scratch_root)
    if isinstance(obj, list):
        return [sanitize_obj(v, repo_root, scratch_root) for v in obj]
    if isinstance(obj, dict):
        return {k: sanitize_obj(v, repo_root, scratch_root) for k, v in obj.items()}
    return obj


def _sb_escape(path: Path) -> str:
    return str(path.resolve()).replace("\\", "\\\\").replace('"', '\\"')


def build_seatbelt_profile(
    writable_roots: list[Path],
    *,
    real_home: Path | None = None,
    allow_loopback: bool = False,
) -> str:
    """Build a restrictive macOS Seatbelt profile for isolated native test runs.

    - Denies all outbound network (optionally allows localhost loopback if a
      reviewed test suite binds 127.0.0.1).
    - Denies file writes outside explicitly declared scratch/tmp roots and /dev/null.
    - Denies reading sensitive host home directories (~/.ssh, ~/.aws, etc.).
    """
    lines = [
        "(version 1)",
        "(allow default)",
        "(deny network-outbound)",
    ]
    if allow_loopback:
        lines.append('(allow network-outbound (remote ip "localhost:*"))')
        lines.append('(allow network-inbound (local ip "localhost:*"))')
    else:
        lines.append("(deny network-inbound)")
    lines.append("(deny file-write*)")
    lines.append('(allow file-write* (literal "/dev/null") (literal "/dev/tty") (literal "/dev/dtracehelper"))')
    for root in writable_roots:
        esc = _sb_escape(root)
        lines.append(f'(allow file-write* (subpath "{esc}"))')
        # Also allow macOS /private prefix alias when root is under /var or /tmp.
        if not esc.startswith("/private/"):
            alt = Path("/private" + esc)
            if alt.exists():
                lines.append(f'(allow file-write* (subpath "{_sb_escape(alt)}"))')
    host_home = real_home if real_home is not None else Path.home()
    if host_home and str(host_home) != "/":
        for sub in SENSITIVE_HOME_SUBPATHS:
            target = host_home / sub
            esc = _sb_escape(target)
            lines.append(f'(deny file-read* (subpath "{esc}"))')
    return "\n".join(lines) + "\n"


def isolated_env(
    work_dir: Path,
    *,
    base_env: dict[str, str] | None = None,
    include_anneal_manifest: bool = True,
) -> dict[str, str]:
    """Construct a clean, store-redirected environment inside `work_dir`."""
    src = os.environ if base_env is None else base_env
    work_dir = work_dir.resolve()
    env: dict[str, str] = {}
    for key in (
        "PATH",
        "LANG",
        "LC_ALL",
        "SDKROOT",
        "DEVELOPER_DIR",
        "NIX_CFLAGS_COMPILE",
        "NIX_LDFLAGS",
        "NIX_CC_WRAPPER_TARGET_HOST_arm64_apple_darwin",
        "NIX_BINTOOLS_WRAPPER_TARGET_HOST_arm64_apple_darwin",
        "NIX_APPLE_SDK_VERSION",
        "NIX_DONT_SET_RPATH",
        "NIX_NO_SELF_RPATH",
        "NIX_IGNORE_LD_THROUGH_GCC",
        "NIX_HARDENING_ENABLE",
        "SSL_CERT_FILE",
        "NIX_SSL_CERT_FILE",
    ):
        if key in src:
            env[key] = src[key]
    if include_anneal_manifest and src.get("ANNEAL_TOOLCHAIN_MANIFEST"):
        env["ANNEAL_TOOLCHAIN_MANIFEST"] = src["ANNEAL_TOOLCHAIN_MANIFEST"]
    env.setdefault("LANG", "C.UTF-8")
    env["NO_COLOR"] = "1"
    env["CI"] = "true"
    env["HOME"] = str(work_dir / "home")
    env["TMPDIR"] = str(work_dir / "tmp")
    env["XDG_CACHE_HOME"] = str(work_dir / "xdg-cache")
    env["XDG_CONFIG_HOME"] = str(work_dir / "xdg-config")
    env["XDG_DATA_HOME"] = str(work_dir / "xdg-data")
    env["ANNEAL_STORE_DIR"] = str(work_dir / "anneal-store")
    env["CARGO_HOME"] = str(work_dir / "cargo-home")
    env["CARGO_TARGET_DIR"] = str(work_dir / "cargo-target")
    env["UV_CACHE_DIR"] = str(work_dir / "uv-cache")
    env["UV_PYTHON_DOWNLOADS"] = "never"
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    env["PIP_CACHE_DIR"] = str(work_dir / "pip-cache")
    env["npm_config_cache"] = str(work_dir / "npm-cache")
    env["npm_config_update_notifier"] = "false"
    env["PNPM_HOME"] = str(work_dir / "pnpm-home")
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env["GIT_CEILING_DIRECTORIES"] = str(work_dir)
    env["GIT_TERMINAL_PROMPT"] = "0"
    for key in (
        "HOME",
        "TMPDIR",
        "XDG_CACHE_HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "ANNEAL_STORE_DIR",
        "CARGO_HOME",
        "CARGO_TARGET_DIR",
        "UV_CACHE_DIR",
        "PIP_CACHE_DIR",
        "npm_config_cache",
        "PNPM_HOME",
    ):
        Path(env[key]).mkdir(parents=True, exist_ok=True)
    return env
