#!/usr/bin/env python3
"""Preflight capability probes and path sanitization for CAS hash-on-use benchmarks.

Enforces a strict no-silent-skipping contract:
- Probes `baseline`, `tree_outputs`, `recheck_cache`, `cache_sample_percent`,
  and `local_assurance_validated` empirically against each measured binary.
- Also discovers any additional integrity/verification CLI flags or `cache`
  subcommands exposed in `--help` without assuming their presence.
- Never silently skips unsupported flags: unsupported capabilities are recorded
  explicitly with probe exit codes and diagnostic lines, and fail non-zero when
  required via CLI flags.
- Sanitizes all host-specific paths (`<repo>`, `<home>`, `<tmp>`) before output.

The probe framework lives in `bench_common.preflight`; this module pins the
integrity profile (role-tagged records, tree probe) and keeps the harness API.
"""

from __future__ import annotations

import sys
from pathlib import Path
from typing import Any

_SCRIPTS_DIR = str(Path(__file__).resolve().parent.parent)
if _SCRIPTS_DIR not in sys.path:
    # Appended so harness-local modules (preflight, report, ...) keep precedence.
    sys.path.append(_SCRIPTS_DIR)

from bench_common import preflight as _common  # noqa: E402
from bench_common.host import (  # noqa: E402,F401
    sha256_file,
    sha256_bytes,
    host_loadavg,
    inspect_host,
)

CAPABILITY_KEYS = (
    "baseline",
    "tree_outputs",
    "recheck_cache",
    "cache_sample_percent",
    "local_assurance_validated",
)
NATIVE_TOOLS = ("python3", "git")
STRIPPED_ENV_PREFIXES = _common.BASE_STRIPPED_ENV_PREFIXES + ("ANNEAL_CAS_VERIFY", "ANNEAL_VERIFY_")


def sanitize_text(value: str, repo_root: Path) -> str:
    """Remove host-specific absolute paths, user home prefixes, and temp paths."""
    return _common.sanitize_text(value, repo_root, tmp_prefixes=("anneal-bench-integrity-",))


def sanitize_obj(obj: Any, repo_root: Path) -> Any:
    return _common.sanitize_obj(obj, repo_root, sanitize_text)


def clean_anneal_env(
    *,
    store_dir: Path | None = None,
    tmpdir: Path | None = None,
    extra_env: dict[str, str] | None = None,
) -> dict[str, str]:
    """Construct a clean, reproducible environment for invoking `anneal`."""
    return _common.clean_anneal_env(
        store_dir=store_dir,
        tmpdir=tmpdir,
        extra_env=extra_env,
        stripped_prefixes=STRIPPED_ENV_PREFIXES,
    )


def probe_native_tools() -> dict[str, Any]:
    return _common.probe_native_tools(NATIVE_TOOLS)


PROFILE = _common.PreflightProfile(
    name="integrity",
    capability_keys=CAPABILITY_KEYS,
    required=(
        ("baseline", "baseline"),
        ("tree_outputs", "tree_outputs (`out_dirs`)"),
        ("recheck_cache", "`--recheck-cache`"),
    ),
    probe_comment="integrity preflight probe",
    probe_payload="integrity-probe-v1\n",
    native_tools=NATIVE_TOOLS,
    clean_env=clean_anneal_env,
    sanitize=sanitize_obj,
    discover_integrity_flags=True,
    record_role=True,
)


def run_preflight(
    *,
    anneal_bin: Path,
    repo_root: Path,
    role: str = "baseline",
    scratch_root: Path | None = None,
) -> dict[str, Any]:
    """Probe binary metadata, toolchain manifest, and exact CLI capabilities."""
    return _common.run_preflight(
        PROFILE, anneal_bin=anneal_bin, repo_root=repo_root, role=role, scratch_root=scratch_root
    )


def check_required_capabilities(
    preflight: dict[str, Any],
    *,
    require_cache_sample_percent: bool = False,
    require_local_assurance_validated: bool = False,
) -> list[str]:
    """Return error messages for any required capability missing on the binary."""
    return _common.check_required_capabilities(
        PROFILE,
        preflight,
        require_cache_sample_percent=require_cache_sample_percent,
        require_local_assurance_validated=require_local_assurance_validated,
    )
