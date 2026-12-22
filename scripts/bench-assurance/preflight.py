#!/usr/bin/env python3
"""Preflight capability probes for Anneal assurance and caching benchmarks.

Enforces a strict no-silent-skipping contract:
- Probes `baseline` (`anneal build`), `--recheck-cache`, `--cache-sample-percent`,
  and `--local-assurance validated` empirically against the target binary.
- Never silently skips an unsupported candidate flag: unsupported capabilities
  are explicitly recorded with exit code and diagnostic output, and callers can
  require them via `--require-cache-sample-percent`,
  `--require-local-assurance-validated`, or `--require-candidate-flags`.
- Also captures sanitized host, binary SHA-256, toolchain manifest, and tool
  version metadata for reproducible reporting.

The probe framework lives in `bench_common.preflight`; this module pins the
assurance profile and keeps the harness-local API.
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
    "recheck_cache",
    "cache_sample_percent",
    "local_assurance_validated",
)
NATIVE_TOOLS = ("python3", "cc", "ar", "git")


def sanitize_text(value: str, repo_root: Path) -> str:
    """Remove host-specific absolute paths and user home prefixes."""
    return _common.sanitize_text(value, repo_root)


def sanitize_obj(obj: Any, repo_root: Path) -> Any:
    return _common.sanitize_obj(obj, repo_root, sanitize_text)


def clean_anneal_env(
    *,
    store_dir: Path | None = None,
    tmpdir: Path | None = None,
    extra_env: dict[str, str] | None = None,
) -> dict[str, str]:
    """Construct a clean, reproducible environment for invoking `anneal`."""
    return _common.clean_anneal_env(store_dir=store_dir, tmpdir=tmpdir, extra_env=extra_env)


def probe_native_tools() -> dict[str, Any]:
    return _common.probe_native_tools(NATIVE_TOOLS)


PROFILE = _common.PreflightProfile(
    name="assurance",
    capability_keys=CAPABILITY_KEYS,
    required=(("baseline", "`baseline`"), ("recheck_cache", "`--recheck-cache`")),
    probe_comment="preflight probe",
    probe_payload="probe-payload-v1\n",
    native_tools=NATIVE_TOOLS,
    clean_env=clean_anneal_env,
    sanitize=sanitize_obj,
    extra_help_flags={"help_has_execution_policy": "--execution-policy"},
    recheck_reason_target="cached target cold",
    la_reason_probe="warm probe",
)


def run_preflight(
    *,
    anneal_bin: Path,
    repo_root: Path,
    scratch_root: Path | None = None,
) -> dict[str, Any]:
    """Probe binary metadata, toolchain manifest, and exact CLI capabilities."""
    return _common.run_preflight(
        PROFILE, anneal_bin=anneal_bin, repo_root=repo_root, scratch_root=scratch_root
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
