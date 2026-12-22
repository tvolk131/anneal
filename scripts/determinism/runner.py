#!/usr/bin/env python3
"""Runner for Anneal's permanent nondeterminism regression corpus.

Executes real `BUILD.anneal` targets in `examples/determinism/` across
independent fresh workspaces and fresh `--store-dir` stores with controlled
host perturbations, then compares authoritative Anneal CAS output hashes.

Core guarantees:
1. Independent fresh workspaces + fresh stores per replicate (zero cache reuse;
   verified via `summary.executed >= 1` and `local_hits == 0`).
2. Measure rather than assert chance: nondeterminism probes are measured as
   `converged`, `diverged`, `unsupported`, or `error`; only stable `control`
   targets fail the run on divergence.
3. Strict no unsupported-as-success:
   - Architecture/CPU-feature-gated probes emitting `status: "unsupported"`
     ALWAYS classify as `unsupported` (never `converged`, even when hashes match).
   - Requesting `--policy normalized` or `--policy hermit` on an `anneal` binary
     without `--execution-policy`, or `--policy hermit` on non-x86_64 Linux,
     reports `policy_status: "unsupported"` and exits with code 3 (never falls
     back to `standard` or exits 0).
4. No raw random data in reports: reports contain only SHA-256 output digests,
   verdicts, statuses, counts, and sanitized metadata.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any, Callable

DETERMINISM_DIR = Path(__file__).resolve().parent
REPO_ROOT = DETERMINISM_DIR.parents[1]
if str(DETERMINISM_DIR) not in sys.path:
    sys.path.insert(0, str(DETERMINISM_DIR))

from catalog import (  # noqa: E402
    CATEGORIES,
    PROBE_SPECS,
    SPECS_BY_ID,
    ProbeSpec,
    validate_corpus,
)

SUPPORTED_POLICIES: tuple[str, ...] = ("standard", "normalized", "hermit")
EXIT_OK = 0
EXIT_FAILURE = 1
EXIT_USAGE = 2
EXIT_UNSUPPORTED_POLICY = 3

SHA256_RE = re.compile(r"^[0-9a-f]{64}$")

DEFAULT_WORKSPACE_SRC = REPO_ROOT / "examples" / "determinism"
DEFAULT_ANNEAL_BIN = REPO_ROOT / "target" / "debug" / "anneal"


def normalize_os(raw: str | None = None) -> str:
    val = (raw or sys.platform).lower()
    if val.startswith("darwin"):
        return "darwin"
    if val.startswith("linux"):
        return "linux"
    return val


def normalize_arch(raw: str | None = None) -> str:
    val = (raw or platform.machine()).lower()
    if val in ("x86_64", "amd64"):
        return "x86_64"
    if val in ("arm64", "aarch64"):
        return "arm64"
    return val


# ---------------------------------------------------------------------------
# Policy resolution & strict gating
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class PolicyPlan:
    policy: str
    supported: bool
    cli_args: tuple[str, ...]
    cli_mode: str
    reason: str | None = None


def detect_execution_policy_flag(anneal_bin: Path) -> bool:
    """Return True if `anneal --help` advertises `--execution-policy`."""
    proc = subprocess.run(
        [str(anneal_bin), "--help"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=False,
    )
    combined = f"{proc.stdout}\n{proc.stderr}"
    return "--execution-policy" in combined


def resolve_policy_plan(
    policy: str,
    *,
    cli_supports_flag: bool,
    host_os: str,
    host_arch: str,
) -> PolicyPlan:
    """Resolve CLI arguments and strict support status for an execution policy."""
    if policy not in SUPPORTED_POLICIES:
        raise ValueError(f"unknown execution policy: {policy!r}")

    os_norm = normalize_os(host_os)
    arch_norm = normalize_arch(host_arch)

    if policy == "standard":
        if cli_supports_flag:
            return PolicyPlan(
                policy="standard",
                supported=True,
                cli_args=("--execution-policy", "standard"),
                cli_mode="explicit_flag",
            )
        return PolicyPlan(
            policy="standard",
            supported=True,
            cli_args=(),
            cli_mode="omitted_default_standard",
            reason=(
                "anneal binary does not yet expose --execution-policy; "
                "omitting flag executes the default standard policy"
            ),
        )

    if policy == "normalized":
        if not cli_supports_flag:
            return PolicyPlan(
                policy="normalized",
                supported=False,
                cli_args=(),
                cli_mode="unsupported_cli",
                reason=(
                    "anneal binary does not expose --execution-policy; "
                    "refusing to fall back to standard for normalized policy"
                ),
            )
        return PolicyPlan(
            policy="normalized",
            supported=True,
            cli_args=("--execution-policy", "normalized"),
            cli_mode="explicit_flag",
        )

    # policy == "hermit"
    if not (os_norm == "linux" and arch_norm == "x86_64"):
        if not cli_supports_flag:
            return PolicyPlan(
                policy="hermit",
                supported=False,
                cli_args=(),
                cli_mode="unsupported_cli_and_platform",
                reason=(
                    f"hermit policy is strictly x86_64 Linux only (host is {os_norm}/{arch_norm}) "
                    "and this anneal binary does not expose --execution-policy"
                ),
            )
        return PolicyPlan(
            policy="hermit",
            supported=False,
            cli_args=("--execution-policy", "hermit"),
            cli_mode="unsupported_platform",
            reason=f"hermit policy is strictly x86_64 Linux only (host is {os_norm}/{arch_norm})",
        )

    if not cli_supports_flag:
        return PolicyPlan(
            policy="hermit",
            supported=False,
            cli_args=(),
            cli_mode="unsupported_cli",
            reason=(
                "anneal binary does not expose --execution-policy; "
                "refusing to fall back to standard for hermit policy"
            ),
        )

    return PolicyPlan(
        policy="hermit",
        supported=True,
        cli_args=("--execution-policy", "hermit"),
        cli_mode="explicit_flag",
    )


# ---------------------------------------------------------------------------
# Controlled host perturbations & independent workspace staging
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class PerturbationProfile:
    replicate_index: int
    workspace_tag: str
    copy_order: str  # "asc" | "desc" | "rotated"
    mtime_offset_sec: int
    pre_delay_sec: float
    host_env_overrides: dict[str, str]


_TAGS = ("alpha", "bravo", "charlie", "delta", "echo", "foxtrot")
_TZS = ("America/New_York", "Asia/Tokyo", "Europe/London", "Pacific/Auckland")
_LOCALES = ("C", "en_US.UTF-8", "POSIX", "C.UTF-8")
_COPY_ORDERS = ("asc", "desc", "rotated")


def build_perturbation_profiles(
    replicates: int,
    *,
    enable_sleep: bool = True,
) -> list[PerturbationProfile]:
    if replicates < 2:
        raise ValueError("replicates must be >= 2 to compare outputs")
    profiles: list[PerturbationProfile] = []
    for idx in range(replicates):
        tag = f"rep{idx}-{_TAGS[idx % len(_TAGS)]}"
        profiles.append(
            PerturbationProfile(
                replicate_index=idx,
                workspace_tag=tag,
                copy_order=_COPY_ORDERS[idx % len(_COPY_ORDERS)],
                mtime_offset_sec=idx * 137,
                pre_delay_sec=(0.0 if (idx == 0 or not enable_sleep) else 0.06),
                host_env_overrides={
                    "ANNEAL_DET_PERTURB": f"perturb-{tag}-{idx + 1}",
                    "TZ": _TZS[idx % len(_TZS)],
                    "LC_ALL": _LOCALES[idx % len(_LOCALES)],
                    "LANG": _LOCALES[idx % len(_LOCALES)],
                    "SOURCE_DATE_EPOCH": str(1700000001 + idx * 1009),
                    "PYTHONHASHSEED": str(101 + idx * 97),
                },
            )
        )
    return profiles


def _collect_workspace_files(src_dir: Path) -> list[Path]:
    files: list[Path] = []
    for root, dirs, names in os.walk(src_dir):
        dirs[:] = sorted(
            d for d in dirs if d not in (".anneal", "__pycache__", ".git")
        )
        rel_root = Path(root).relative_to(src_dir)
        for name in sorted(names):
            if name.endswith(".pyc") or name == ".DS_Store":
                continue
            files.append(rel_root / name)
    return files


def stage_fresh_workspace(
    src_dir: Path,
    dst_dir: Path,
    profile: PerturbationProfile,
    *,
    base_mtime: int = 1700000000,
) -> list[str]:
    """Copy `src_dir` into a fresh `dst_dir` using perturbed file order and mtimes."""
    rel_files = _collect_workspace_files(src_dir)
    if profile.copy_order == "desc":
        ordered = list(reversed(rel_files))
    elif profile.copy_order == "rotated" and len(rel_files) > 1:
        shift = len(rel_files) // 2
        ordered = rel_files[shift:] + rel_files[:shift]
    else:
        ordered = list(rel_files)

    dst_dir.mkdir(parents=True, exist_ok=True)
    for pos, rel in enumerate(ordered):
        src = src_dir / rel
        dst = dst_dir / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(src, dst)
        shutil.copymode(src, dst)
        ts = base_mtime + profile.mtime_offset_sec + pos
        os.utime(dst, (ts, ts))

    return [p.as_posix() for p in ordered]


# ---------------------------------------------------------------------------
# Replicate observation & authoritative classification
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class ReplicateObservation:
    replicate_index: int
    workspace_tag: str
    build_ok: bool
    executed: int
    local_hits: int
    remote_hits: int
    output_hash: str | None
    output_bytes: int | None
    envelope_status: str | None  # "ok" | "unsupported" | "error"
    envelope_reason: str | None
    error_message: str | None
    duration_ms: float
    policy_unsupported: bool = False


@dataclass(frozen=True)
class ProbeResult:
    probe_id: str
    target: str
    category: str
    kind: str
    arch_gate: str | None
    verdict: str  # "converged" | "diverged" | "unsupported" | "error"
    output_hashes: list[str | None]
    unique_hash_count: int
    output_bytes: list[int | None]
    replicate_statuses: list[str]
    executed_counts: list[int]
    unsupported_reason: str | None
    error_message: str | None
    duration_ms: float


def validate_probe_envelope(
    spec: ProbeSpec,
    payload: Any,
) -> tuple[str | None, str | None, str | None]:
    """Validate Schema v1 probe envelope.

    Returns (status, reason, validation_error). Never exposes raw payload contents.
    """
    if not isinstance(payload, dict):
        return None, None, "probe output is not a JSON object"
    if payload.get("schema_version") != 1:
        return None, None, f"unexpected schema_version: {payload.get('schema_version')!r}"
    if payload.get("probe_id") != spec.id:
        return (
            None,
            None,
            f"probe_id mismatch: expected {spec.id!r}, got {payload.get('probe_id')!r}",
        )
    status = payload.get("status")
    if status not in ("ok", "unsupported", "error"):
        return None, None, f"invalid probe envelope status: {status!r}"
    reason = payload.get("reason")
    if reason is not None and not isinstance(reason, str):
        return None, None, "envelope reason must be string or null"

    digest = payload.get("signal_digest")
    if status == "ok":
        if not isinstance(digest, str) or not SHA256_RE.match(digest):
            return None, None, "ok probe envelope missing valid 64-hex signal_digest"
    elif status == "unsupported":
        if not reason or not reason.strip():
            return None, None, "unsupported probe envelope missing explicit reason"
    return status, reason, None


def classify_probe_replicates(
    spec: ProbeSpec,
    replicates: list[ReplicateObservation],
) -> ProbeResult:
    """Classify a probe/control strictly from independent replicate observations."""
    hashes = [r.output_hash for r in replicates]
    byte_sizes = [r.output_bytes for r in replicates]
    executed_counts = [r.executed for r in replicates]
    total_ms = round(sum(r.duration_ms for r in replicates), 2)
    rep_statuses = [
        (
            r.envelope_status
            if (r.build_ok and r.error_message is None and r.envelope_status is not None)
            else "error"
        )
        for r in replicates
    ]
    non_null_hashes = [h for h in hashes if h is not None]
    unique_count = len(set(non_null_hashes))

    if len(replicates) < 2:
        return ProbeResult(
            probe_id=spec.id,
            target=spec.target,
            category=spec.category,
            kind=spec.kind,
            arch_gate=spec.arch_gate,
            verdict="error",
            output_hashes=hashes,
            unique_hash_count=unique_count,
            output_bytes=byte_sizes,
            replicate_statuses=rep_statuses,
            executed_counts=executed_counts,
            unsupported_reason=None,
            error_message=f"expected >= 2 replicates, got {len(replicates)}",
            duration_ms=total_ms,
        )

    # 1. Any build, transport, schema, or cold-execution invariant failure -> error
    for rep in replicates:
        if not rep.build_ok or rep.error_message is not None:
            return ProbeResult(
                probe_id=spec.id,
                target=spec.target,
                category=spec.category,
                kind=spec.kind,
                arch_gate=spec.arch_gate,
                verdict="error",
                output_hashes=hashes,
                unique_hash_count=unique_count,
                output_bytes=byte_sizes,
                replicate_statuses=rep_statuses,
                executed_counts=executed_counts,
                unsupported_reason=None,
                error_message=rep.error_message or f"replicate {rep.replicate_index} build failed",
                duration_ms=total_ms,
            )
        if rep.executed < 1 or rep.local_hits != 0 or rep.remote_hits != 0:
            return ProbeResult(
                probe_id=spec.id,
                target=spec.target,
                category=spec.category,
                kind=spec.kind,
                arch_gate=spec.arch_gate,
                verdict="error",
                output_hashes=hashes,
                unique_hash_count=unique_count,
                output_bytes=byte_sizes,
                replicate_statuses=rep_statuses,
                executed_counts=executed_counts,
                unsupported_reason=None,
                error_message=(
                    f"replicate {rep.replicate_index} violated fresh-store cold execution "
                    f"(executed={rep.executed}, local_hits={rep.local_hits}, remote_hits={rep.remote_hits})"
                ),
                duration_ms=total_ms,
            )
        if rep.envelope_status == "error":
            return ProbeResult(
                probe_id=spec.id,
                target=spec.target,
                category=spec.category,
                kind=spec.kind,
                arch_gate=spec.arch_gate,
                verdict="error",
                output_hashes=hashes,
                unique_hash_count=unique_count,
                output_bytes=byte_sizes,
                replicate_statuses=rep_statuses,
                executed_counts=executed_counts,
                unsupported_reason=None,
                error_message=rep.envelope_reason or "probe reported error status",
                duration_ms=total_ms,
            )

    # 2. Strict no unsupported-as-success: ANY unsupported replicate -> unsupported
    for rep in replicates:
        if rep.envelope_status == "unsupported":
            return ProbeResult(
                probe_id=spec.id,
                target=spec.target,
                category=spec.category,
                kind=spec.kind,
                arch_gate=spec.arch_gate,
                verdict="unsupported",
                output_hashes=hashes,
                unique_hash_count=unique_count,
                output_bytes=byte_sizes,
                replicate_statuses=rep_statuses,
                executed_counts=executed_counts,
                unsupported_reason=rep.envelope_reason or "probe reported unsupported",
                error_message=None,
                duration_ms=total_ms,
            )

    # 3. Ensure all replicates are ok with valid SHA-256 hashes
    if any(
        rep.envelope_status != "ok"
        or rep.output_hash is None
        or not SHA256_RE.match(rep.output_hash)
        for rep in replicates
    ):
        return ProbeResult(
            probe_id=spec.id,
            target=spec.target,
            category=spec.category,
            kind=spec.kind,
            arch_gate=spec.arch_gate,
            verdict="error",
            output_hashes=hashes,
            unique_hash_count=unique_count,
            output_bytes=byte_sizes,
            replicate_statuses=rep_statuses,
            executed_counts=executed_counts,
            unsupported_reason=None,
            error_message="missing valid SHA-256 output digest on ok replicate",
            duration_ms=total_ms,
        )

    verdict = "converged" if unique_count == 1 else "diverged"
    return ProbeResult(
        probe_id=spec.id,
        target=spec.target,
        category=spec.category,
        kind=spec.kind,
        arch_gate=spec.arch_gate,
        verdict=verdict,
        output_hashes=hashes,
        unique_hash_count=unique_count,
        output_bytes=byte_sizes,
        replicate_statuses=rep_statuses,
        executed_counts=executed_counts,
        unsupported_reason=None,
        error_message=None,
        duration_ms=total_ms,
    )


# ---------------------------------------------------------------------------
# Anneal subprocess execution
# ---------------------------------------------------------------------------


def _looks_like_policy_unsupported(stderr_or_msg: str, policy: str) -> bool:
    low = stderr_or_msg.lower()
    if policy == "hermit" and "hermit" in low:
        return any(
            needle in low
            for needle in (
                "unsupported",
                "unavailable",
                "not available",
                "not found",
                "not installed",
                "only supported",
                "x86_64",
                "x86-64",
            )
        )
    return "unsupported execution policy" in low or (
        "execution policy" in low and ("unsupported" in low or "unavailable" in low)
    )


def _parse_json_output(raw: str) -> dict[str, Any] | None:
    text = raw.strip()
    if not text:
        return None
    try:
        parsed = json.loads(text)
    except json.JSONDecodeError:
        return None
    return parsed if isinstance(parsed, dict) else None


def _summarize_build_failure(
    proc: subprocess.CompletedProcess[str],
    parsed: dict[str, Any] | None,
) -> str:
    if parsed:
        err = parsed.get("error")
        if isinstance(err, dict) and err.get("message"):
            return str(err["message"])
        for action in parsed.get("actions", []):
            if isinstance(action, dict) and action.get("code") != "ok":
                msg = action.get("message") or action.get("code")
                return f"{action.get('action', 'action')}: {msg}"
    detail = (proc.stderr or proc.stdout or "").strip()
    if len(detail) > 400:
        detail = detail[:400] + "..."
    return f"anneal build exited {proc.returncode}: {detail}"


def run_anneal_replicate(
    *,
    anneal_bin: Path,
    workspace_dir: Path,
    store_dir: Path,
    policy_plan: PolicyPlan,
    spec: ProbeSpec,
    profile: PerturbationProfile,
    require_enforced: bool = False,
) -> ReplicateObservation:
    """Build one target in a fresh workspace+store and inspect its CAS output."""
    t0 = time.monotonic()
    env = os.environ.copy()
    env.update(profile.host_env_overrides)

    base_cmd = [
        str(anneal_bin),
        *policy_plan.cli_args,
        "--workspace-root",
        str(workspace_dir),
        "--store-dir",
        str(store_dir),
        "--exec-mode",
        "hermetic",
    ]
    if require_enforced:
        base_cmd.append("--require-enforced")

    build_proc = subprocess.run(
        [*base_cmd, "build", "--json", spec.target],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=env,
        check=False,
    )
    build_json = _parse_json_output(build_proc.stdout)
    if build_proc.returncode != 0 or not build_json or not build_json.get("ok"):
        msg = _summarize_build_failure(build_proc, build_json)
        pol_unsup = _looks_like_policy_unsupported(
            f"{msg}\n{build_proc.stderr}", policy_plan.policy
        )
        return ReplicateObservation(
            replicate_index=profile.replicate_index,
            workspace_tag=profile.workspace_tag,
            build_ok=False,
            executed=0,
            local_hits=0,
            remote_hits=0,
            output_hash=None,
            output_bytes=None,
            envelope_status=None,
            envelope_reason=None,
            error_message=msg,
            duration_ms=round((time.monotonic() - t0) * 1000.0, 2),
            policy_unsupported=pol_unsup,
        )

    summary = build_json.get("summary") or {}
    executed = int(summary.get("executed", 0))
    local_hits = int(summary.get("local_hits", 0))
    remote_hits = int(summary.get("remote_hits", 0))

    # Query authoritative CAS output digest via `anneal outputs --json`
    outputs_cmd = [
        str(anneal_bin),
        "--workspace-root",
        str(workspace_dir),
        "--store-dir",
        str(store_dir),
        "outputs",
        "--json",
        spec.target,
    ]
    out_proc = subprocess.run(
        outputs_cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=env,
        check=False,
    )
    out_json = _parse_json_output(out_proc.stdout)
    if out_proc.returncode != 0 or not out_json or not out_json.get("ok"):
        return ReplicateObservation(
            replicate_index=profile.replicate_index,
            workspace_tag=profile.workspace_tag,
            build_ok=False,
            executed=executed,
            local_hits=local_hits,
            remote_hits=remote_hits,
            output_hash=None,
            output_bytes=None,
            envelope_status=None,
            envelope_reason=None,
            error_message=f"anneal outputs failed (rc={out_proc.returncode}): {out_proc.stderr.strip()}",
            duration_ms=round((time.monotonic() - t0) * 1000.0, 2),
        )

    outputs = out_json.get("outputs") or []
    matching = [o for o in outputs if o.get("path") == spec.output_file]
    if len(matching) != 1:
        return ReplicateObservation(
            replicate_index=profile.replicate_index,
            workspace_tag=profile.workspace_tag,
            build_ok=False,
            executed=executed,
            local_hits=local_hits,
            remote_hits=remote_hits,
            output_hash=None,
            output_bytes=None,
            envelope_status=None,
            envelope_reason=None,
            error_message=f"expected 1 output {spec.output_file!r}, found {len(matching)}",
            duration_ms=round((time.monotonic() - t0) * 1000.0, 2),
        )

    cas_digest = matching[0].get("digest")
    cas_bytes = matching[0].get("bytes")

    # Inspect probe JSON envelope via `anneal inspect --json --text`
    inspect_cmd = [
        str(anneal_bin),
        "--workspace-root",
        str(workspace_dir),
        "--store-dir",
        str(store_dir),
        "inspect",
        "--json",
        "--text",
        spec.target,
        spec.output_file,
    ]
    insp_proc = subprocess.run(
        inspect_cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=env,
        check=False,
    )
    insp_json = _parse_json_output(insp_proc.stdout)
    if insp_proc.returncode != 0 or not insp_json or not insp_json.get("ok"):
        return ReplicateObservation(
            replicate_index=profile.replicate_index,
            workspace_tag=profile.workspace_tag,
            build_ok=False,
            executed=executed,
            local_hits=local_hits,
            remote_hits=remote_hits,
            output_hash=cas_digest,
            output_bytes=cas_bytes,
            envelope_status=None,
            envelope_reason=None,
            error_message=f"anneal inspect failed (rc={insp_proc.returncode}): {insp_proc.stderr.strip()}",
            duration_ms=round((time.monotonic() - t0) * 1000.0, 2),
        )

    text_body = insp_json.get("text")
    if not isinstance(text_body, str):
        return ReplicateObservation(
            replicate_index=profile.replicate_index,
            workspace_tag=profile.workspace_tag,
            build_ok=False,
            executed=executed,
            local_hits=local_hits,
            remote_hits=remote_hits,
            output_hash=cas_digest,
            output_bytes=cas_bytes,
            envelope_status=None,
            envelope_reason=None,
            error_message="anneal inspect response missing UTF-8 text payload",
            duration_ms=round((time.monotonic() - t0) * 1000.0, 2),
        )

    # Cross-check CAS digest against inspected text bytes
    text_sha = hashlib.sha256(text_body.encode("utf-8")).hexdigest()
    if cas_digest != text_sha:
        return ReplicateObservation(
            replicate_index=profile.replicate_index,
            workspace_tag=profile.workspace_tag,
            build_ok=False,
            executed=executed,
            local_hits=local_hits,
            remote_hits=remote_hits,
            output_hash=cas_digest,
            output_bytes=cas_bytes,
            envelope_status=None,
            envelope_reason=None,
            error_message=f"CAS digest {cas_digest} != inspected text SHA-256 {text_sha}",
            duration_ms=round((time.monotonic() - t0) * 1000.0, 2),
        )

    envelope_obj = _parse_json_output(text_body)
    env_status, env_reason, val_err = validate_probe_envelope(spec, envelope_obj)
    return ReplicateObservation(
        replicate_index=profile.replicate_index,
        workspace_tag=profile.workspace_tag,
        build_ok=val_err is None,
        executed=executed,
        local_hits=local_hits,
        remote_hits=remote_hits,
        output_hash=cas_digest,
        output_bytes=int(cas_bytes) if cas_bytes is not None else None,
        envelope_status=env_status,
        envelope_reason=env_reason,
        error_message=val_err,
        duration_ms=round((time.monotonic() - t0) * 1000.0, 2),
    )


# ---------------------------------------------------------------------------
# Corpus orchestration & report assembly
# ---------------------------------------------------------------------------


def evaluate_policy_run(
    *,
    policy: str,
    specs: list[ProbeSpec],
    anneal_bin: Path,
    workspace_src: Path,
    replicates: int = 2,
    enable_sleep: bool = True,
    require_enforced: bool = False,
    host_os: str | None = None,
    host_arch: str | None = None,
    cli_supports_flag: bool | None = None,
    executor: Callable[..., ReplicateObservation] = run_anneal_replicate,
) -> dict[str, Any]:
    """Run all selected specs under one execution policy and return a sanitized report."""
    os_norm = normalize_os(host_os)
    arch_norm = normalize_arch(host_arch)
    has_flag = (
        detect_execution_policy_flag(anneal_bin)
        if cli_supports_flag is None
        else cli_supports_flag
    )
    plan = resolve_policy_plan(
        policy,
        cli_supports_flag=has_flag,
        host_os=os_norm,
        host_arch=arch_norm,
    )

    if not plan.supported:
        return {
            "policy": policy,
            "policy_status": "unsupported",
            "policy_cli_mode": plan.cli_mode,
            "policy_reason": plan.reason,
            "host": {"os": os_norm, "arch": arch_norm},
            "replicates": replicates,
            "perturbations": [],
            "results": [],
            "summary": {
                "total": len(specs),
                "controls_total": sum(1 for s in specs if s.kind == "control"),
                "controls_converged": 0,
                "controls_failed": 0,
                "probes_total": sum(1 for s in specs if s.kind == "probe"),
                "probes_converged": 0,
                "probes_diverged": 0,
                "probes_unsupported": 0,
                "errors": 0,
            },
        }

    profiles = build_perturbation_profiles(replicates, enable_sleep=enable_sleep)
    observations_by_id: dict[str, list[ReplicateObservation]] = {
        spec.id: [] for spec in specs
    }
    policy_rejected_reason: str | None = None

    with tempfile.TemporaryDirectory(prefix="anneal-det-") as tmp_root:
        root_path = Path(tmp_root)
        for profile in profiles:
            if profile.pre_delay_sec > 0:
                time.sleep(profile.pre_delay_sec)
            rep_ws = root_path / f"ws-{profile.workspace_tag}"
            rep_store = root_path / f"store-{profile.workspace_tag}"
            stage_fresh_workspace(workspace_src, rep_ws, profile)

            for spec in specs:
                obs = executor(
                    anneal_bin=anneal_bin,
                    workspace_dir=rep_ws,
                    store_dir=rep_store,
                    policy_plan=plan,
                    spec=spec,
                    profile=profile,
                    require_enforced=require_enforced,
                )
                if obs.policy_unsupported:
                    policy_rejected_reason = (
                        obs.error_message
                        or f"anneal rejected --execution-policy {policy} as unsupported"
                    )
                    break
                observations_by_id[spec.id].append(obs)
            if policy_rejected_reason is not None:
                break

    if policy_rejected_reason is not None:
        return {
            "policy": policy,
            "policy_status": "unsupported",
            "policy_cli_mode": "runtime_rejected_unsupported",
            "policy_reason": policy_rejected_reason,
            "host": {"os": os_norm, "arch": arch_norm},
            "replicates": replicates,
            "perturbations": [],
            "results": [],
            "summary": {
                "total": len(specs),
                "controls_total": sum(1 for s in specs if s.kind == "control"),
                "controls_converged": 0,
                "controls_failed": 0,
                "probes_total": sum(1 for s in specs if s.kind == "probe"),
                "probes_converged": 0,
                "probes_diverged": 0,
                "probes_unsupported": 0,
                "errors": 0,
            },
        }

    results = [
        classify_probe_replicates(spec, observations_by_id[spec.id]) for spec in specs
    ]

    controls = [r for r in results if r.kind == "control"]
    probes = [r for r in results if r.kind == "probe"]
    controls_converged = sum(1 for r in controls if r.verdict == "converged")
    controls_failed = sum(1 for r in controls if r.verdict != "converged")
    errors_count = sum(1 for r in results if r.verdict == "error")

    policy_status = "ok" if (controls_failed == 0 and errors_count == 0) else "failed"

    sanitized_perturbations = [
        {
            "replicate_index": p.replicate_index,
            "workspace_tag": p.workspace_tag,
            "copy_order": p.copy_order,
            "mtime_offset_sec": p.mtime_offset_sec,
            "pre_delay_sec": p.pre_delay_sec,
            "host_env_keys": sorted(p.host_env_overrides.keys()),
        }
        for p in profiles
    ]

    return {
        "policy": policy,
        "policy_status": policy_status,
        "policy_cli_mode": plan.cli_mode,
        "policy_reason": plan.reason,
        "host": {"os": os_norm, "arch": arch_norm},
        "replicates": replicates,
        "perturbations": sanitized_perturbations,
        "results": [asdict(r) for r in results],
        "summary": {
            "total": len(results),
            "controls_total": len(controls),
            "controls_converged": controls_converged,
            "controls_failed": controls_failed,
            "probes_total": len(probes),
            "probes_converged": sum(1 for r in probes if r.verdict == "converged"),
            "probes_diverged": sum(1 for r in probes if r.verdict == "diverged"),
            "probes_unsupported": sum(1 for r in probes if r.verdict == "unsupported"),
            "errors": errors_count,
        },
    }


def determine_exit_code(
    policy_reports: list[dict[str, Any]],
    *,
    fail_on_unsupported_probes: bool = False,
) -> int:
    """Compute strict exit code across one or more policy reports."""
    any_policy_unsupported = False
    for rep in policy_reports:
        status = rep["policy_status"]
        if status == "unsupported":
            any_policy_unsupported = True
        elif status != "ok":
            return EXIT_FAILURE
        if fail_on_unsupported_probes and rep["summary"]["probes_unsupported"] > 0:
            return EXIT_FAILURE
    if any_policy_unsupported:
        return EXIT_UNSUPPORTED_POLICY
    return EXIT_OK


def select_specs(
    *,
    only: str | None = None,
    category: str | None = None,
) -> list[ProbeSpec]:
    specs = list(PROBE_SPECS)
    if category:
        wanted_cats = {c.strip() for c in category.split(",") if c.strip()}
        unknown_cats = sorted(wanted_cats - set(CATEGORIES))
        if unknown_cats:
            raise ValueError(f"unknown category filter(s): {unknown_cats}")
        specs = [s for s in specs if s.category in wanted_cats]
    if only:
        wanted_ids = [item.strip() for item in only.split(",") if item.strip()]
        unknown_ids = sorted(set(wanted_ids) - set(SPECS_BY_ID.keys()))
        if unknown_ids:
            raise ValueError(f"unknown probe id(s): {unknown_ids}")
        wanted_set = set(wanted_ids)
        specs = [s for s in specs if s.id in wanted_set]
    if not specs:
        raise ValueError("filters matched zero probes/controls")
    return specs


def format_human_report(report: dict[str, Any]) -> str:
    lines: list[str] = []
    for run in report["runs"]:
        host = run["host"]
        lines.append(
            f"=== Policy: {run['policy']} | status={run['policy_status']} "
            f"| cli_mode={run['policy_cli_mode']} | host={host['os']}/{host['arch']} ==="
        )
        if run.get("policy_reason"):
            lines.append(f"  note: {run['policy_reason']}")
        if run["results"]:
            lines.append(
                f"  {'ID':<26} {'CATEGORY':<12} {'KIND':<8} {'VERDICT':<12} {'HASHES':<7} {'MS':>7}  DETAIL"
            )
            lines.append("  " + "-" * 96)
            for row in run["results"]:
                hashes_str = f"{row['unique_hash_count']}/{len(row['output_hashes'])}"
                detail = (
                    row["error_message"]
                    or row["unsupported_reason"]
                    or (row["output_hashes"][0][:12] if row["output_hashes"][0] else "-")
                )
                lines.append(
                    f"  {row['probe_id']:<26} {row['category']:<12} {row['kind']:<8} "
                    f"{row['verdict']:<12} {hashes_str:<7} {row['duration_ms']:>7.1f}  {detail}"
                )
        s = run["summary"]
        lines.append(
            f"  summary: controls={s['controls_converged']}/{s['controls_total']} converged "
            f"(failed={s['controls_failed']}), probes: diverged={s['probes_diverged']}, "
            f"converged={s['probes_converged']}, unsupported={s['probes_unsupported']}, "
            f"errors={s['errors']}"
        )
    return "\n".join(lines)


def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Run Anneal's permanent nondeterminism regression corpus."
    )
    parser.add_argument(
        "--anneal",
        type=Path,
        default=DEFAULT_ANNEAL_BIN,
        help=f"Path to anneal binary (default: {DEFAULT_ANNEAL_BIN})",
    )
    parser.add_argument(
        "--workspace-src",
        type=Path,
        default=DEFAULT_WORKSPACE_SRC,
        help=f"Path to determinism example workspace (default: {DEFAULT_WORKSPACE_SRC})",
    )
    parser.add_argument(
        "--policy",
        action="append",
        help="Execution policy to run: standard, normalized, or hermit (repeatable or comma-separated; default: standard)",
    )
    parser.add_argument(
        "--replicates",
        type=int,
        default=2,
        help="Independent fresh workspaces/stores per policy (default: 2, min: 2)",
    )
    parser.add_argument(
        "--only",
        help="Comma-separated probe/control IDs to run",
    )
    parser.add_argument(
        "--category",
        help=f"Comma-separated categories ({', '.join(CATEGORIES)})",
    )
    parser.add_argument(
        "--list",
        action="store_true",
        help="List all registered probes and controls and exit",
    )
    parser.add_argument(
        "--validate-only",
        action="store_true",
        help="Validate catalog against examples/determinism/BUILD.anneal without running anneal",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Print JSON report to stdout instead of a human table",
    )
    parser.add_argument(
        "--json-out",
        type=Path,
        help="Write structured JSON report to this path",
    )
    parser.add_argument(
        "--no-sleep-perturbation",
        action="store_true",
        help="Disable inter-replicate sleep delay (faster, but keeps env/path/mtime perturbations)",
    )
    parser.add_argument(
        "--require-enforced",
        action="store_true",
        help="Pass --require-enforced to anneal (fails on macOS Seatbelt by design)",
    )
    parser.add_argument(
        "--fail-on-unsupported-probes",
        action="store_true",
        help="Exit non-zero if any selected probe reports unsupported",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)

    if args.list:
        for spec in PROBE_SPECS:
            gate = f" [{spec.arch_gate}]" if spec.arch_gate else ""
            print(f"{spec.id:<26} {spec.category:<12} {spec.kind:<8}{gate}  {spec.description}")
        return EXIT_OK

    validation_errors = validate_corpus(args.workspace_src)
    if validation_errors:
        for err in validation_errors:
            print(f"validation error: {err}", file=sys.stderr)
        return EXIT_USAGE

    try:
        specs = select_specs(only=args.only, category=args.category)
    except ValueError as exc:
        print(f"argument error: {exc}", file=sys.stderr)
        return EXIT_USAGE

    if args.validate_only:
        print(
            f"determinism corpus valid: {len(specs)} selected targets across "
            f"{len({s.category for s in specs})} categories"
        )
        return EXIT_OK

    if args.replicates < 2:
        print("argument error: --replicates must be >= 2", file=sys.stderr)
        return EXIT_USAGE

    raw_policies = args.policy or ["standard"]
    policies: list[str] = []
    for item in raw_policies:
        for part in item.split(","):
            p = part.strip()
            if p:
                if p not in SUPPORTED_POLICIES:
                    print(
                        f"argument error: unknown policy {p!r} (expected one of {', '.join(SUPPORTED_POLICIES)})",
                        file=sys.stderr,
                    )
                    return EXIT_USAGE
                if p not in policies:
                    policies.append(p)

    anneal_bin = args.anneal.resolve()
    if not anneal_bin.is_file():
        print(f"error: anneal binary not found at {anneal_bin}", file=sys.stderr)
        return EXIT_USAGE

    runs: list[dict[str, Any]] = []
    for policy in policies:
        runs.append(
            evaluate_policy_run(
                policy=policy,
                specs=specs,
                anneal_bin=anneal_bin,
                workspace_src=args.workspace_src.resolve(),
                replicates=args.replicates,
                enable_sleep=not args.no_sleep_perturbation,
                require_enforced=args.require_enforced,
            )
        )

    report = {
        "schema_version": 1,
        "corpus": "examples/determinism",
        "runs": runs,
    }

    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(
            json.dumps(report, sort_keys=True, indent=2) + "\n",
            encoding="utf-8",
        )

    if args.json:
        print(json.dumps(report, sort_keys=True, indent=2))
    else:
        print(format_human_report(report))

    return determine_exit_code(
        runs,
        fail_on_unsupported_probes=args.fail_on_unsupported_probes,
    )


if __name__ == "__main__":
    raise SystemExit(main())
