#!/usr/bin/env python3
"""Versioned manifest schema and static validator for Anneal Rule Assurance.

Both stock Anneal rules and third-party `.bzl` / custom rules are declared in
the exact same `manifest_version = 1` TOML format and validated through the
exact same public `anneal reproducibility check` workflow.
"""

from __future__ import annotations

import re
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Any

try:
    import tomllib
except ModuleNotFoundError as exc:  # pragma: no cover - Python < 3.11 guard
    raise SystemExit(
        "scripts/rule-assurance requires Python 3.11+ (stdlib tomllib). "
        "Run inside `nix develop --command python3 ...` or with Python 3.11+."
    ) from exc

MANIFEST_VERSION = 1

VALID_ORIGINS: tuple[str, ...] = ("stock", "third_party", "mixed")
VALID_EXPECTATIONS: tuple[str, ...] = ("match", "divergent")
VALID_POLICIES: tuple[str, ...] = ("standard", "normalized", "hermit")

HEX40_RE = re.compile(r"^[0-9a-f]{40}$")
HEX64_RE = re.compile(r"^[0-9a-f]{64}$")
TARGET_LABEL_RE = re.compile(r"^//([A-Za-z0-9_./-]*):([A-Za-z0-9_.-]+)$")
DECLARED_NAME_RE = re.compile(r'\bname\s*=\s*"([^"]+)"')
GITHUB_REPO_BLOCK_RE = re.compile(r"github_repository\s*\((.*?)\)", re.DOTALL)
KV_STR_RE = re.compile(r'(\w+)\s*=\s*"([^"]+)"')


class ManifestValidationError(ValueError):
    """Raised when an assurance manifest fails schema or static workspace checks."""


@dataclass(frozen=True)
class UpstreamPin:
    repo: str
    rev: str
    sha256: str
    build_file: str
    target_name: str


@dataclass(frozen=True)
class CheckSpec:
    id: str
    title: str
    suite: str
    rule_origin: str
    rule_kind: str
    workspace: Path
    workspace_rel: str
    target: str
    expected: str
    expected_by_policy: dict[str, str]
    replicates: int
    requires_network: bool
    tags: tuple[str, ...]
    description: str
    timeout_seconds: int
    declared_by: str | None = None
    upstream_pin: UpstreamPin | None = None

    def expected_for_policy(self, policy: str) -> str:
        return self.expected_by_policy.get(policy, self.expected)


@dataclass(frozen=True)
class AssuranceManifest:
    manifest_version: int
    name: str
    description: str
    manifest_path: Path
    default_replicates: int
    default_execution_policy: str
    default_timeout_seconds: int
    checks: tuple[CheckSpec, ...]


def parse_github_repository_pins(build_path: Path) -> dict[str, dict[str, str]]:
    """Extract `github_repository(...)` blocks from a BUILD / BUILD.anneal file."""
    text = build_path.read_text(encoding="utf-8")
    pins: dict[str, dict[str, str]] = {}
    for match in GITHUB_REPO_BLOCK_RE.finditer(text):
        kv = dict(KV_STR_RE.findall(match.group(1)))
        name = kv.get("name")
        if name:
            pins[name] = kv
    return pins


def _locate_build_file(workspace: Path, package: str) -> Path | None:
    pkg_dir = workspace / package if package else workspace
    for filename in ("BUILD.anneal", "BUILD"):
        candidate = pkg_dir / filename
        if candidate.is_file():
            return candidate
    return None


def _validate_target_exists_in_build(
    check_id: str,
    workspace: Path,
    target: str,
    declared_by: str | None,
) -> None:
    match = TARGET_LABEL_RE.match(target)
    if not match:
        raise ManifestValidationError(
            f"check {check_id!r}: invalid target label {target!r} (expected `//pkg:target` or `//:target`)"
        )
    package, target_name = match.group(1), match.group(2)
    if ".." in Path(package).parts:
        raise ManifestValidationError(
            f"check {check_id!r}: target package {package!r} must not traverse parent directories"
        )
    build_file = _locate_build_file(workspace, package)
    if build_file is None:
        pkg_display = package or "<root>"
        raise ManifestValidationError(
            f"check {check_id!r}: no BUILD or BUILD.anneal found for package {pkg_display} in {workspace}"
        )

    text = build_file.read_text(encoding="utf-8")
    declared_names = set(DECLARED_NAME_RE.findall(text))
    if target_name in declared_names:
        return

    has_bzl_load = "load(" in text
    if declared_by:
        if has_bzl_load and declared_by in declared_names:
            return
        raise ManifestValidationError(
            f"check {check_id!r}: declared_by macro target {declared_by!r} not found in {build_file}"
        )

    if has_bzl_load and any(target_name.startswith(f"{base}_") for base in declared_names):
        return

    raise ManifestValidationError(
        f"check {check_id!r}: target {target!r} (name={target_name!r}) not found in {build_file}"
    )


def _validate_upstream_pin(
    check_id: str,
    workspace: Path,
    raw_pin: dict[str, Any],
) -> UpstreamPin:
    if not isinstance(raw_pin, dict):
        raise ManifestValidationError(f"check {check_id!r}: upstream_pin must be a table")
    for field in ("repo", "rev", "sha256", "target_name"):
        val = raw_pin.get(field)
        if not isinstance(val, str) or not val.strip():
            raise ManifestValidationError(
                f"check {check_id!r}: upstream_pin.{field} must be a non-empty string"
            )
    repo = raw_pin["repo"].strip()
    rev = raw_pin["rev"].strip()
    sha256 = raw_pin["sha256"].strip()
    target_name = raw_pin["target_name"].strip()
    build_file_rel = str(raw_pin.get("build_file") or "BUILD.anneal").strip()

    if not HEX40_RE.match(rev):
        raise ManifestValidationError(
            f"check {check_id!r}: upstream_pin.rev {rev!r} must be a 40-character lowercase hex commit SHA"
        )
    if not HEX64_RE.match(sha256):
        raise ManifestValidationError(
            f"check {check_id!r}: upstream_pin.sha256 {sha256!r} must be a 64-character lowercase hex SHA-256 digest"
        )

    build_path = workspace / build_file_rel
    if not build_path.is_file():
        raise ManifestValidationError(
            f"check {check_id!r}: upstream_pin.build_file {build_file_rel!r} does not exist in {workspace}"
        )

    pins = parse_github_repository_pins(build_path)
    actual = pins.get(target_name)
    if actual is None:
        raise ManifestValidationError(
            f"check {check_id!r}: github_repository(name={target_name!r}) not found in {build_path}"
        )
    for field, expected_val in (("repo", repo), ("rev", rev), ("sha256", sha256)):
        if actual.get(field) != expected_val:
            raise ManifestValidationError(
                f"check {check_id!r}: github_repository {target_name!r} field `{field}` "
                f"mismatch: manifest has {expected_val!r}, {build_path.name} has {actual.get(field)!r}"
            )

    return UpstreamPin(
        repo=repo,
        rev=rev,
        sha256=sha256,
        build_file=build_file_rel,
        target_name=target_name,
    )


def _require_non_empty_str(table: dict[str, Any], key: str, context: str) -> str:
    val = table.get(key)
    if not isinstance(val, str) or not val.strip():
        raise ManifestValidationError(f"{context}: `{key}` must be a non-empty string")
    return val.strip()


def _require_int_at_least(
    val: Any, minimum: int, key: str, context: str
) -> int:
    if isinstance(val, bool) or not isinstance(val, int) or val < minimum:
        raise ManifestValidationError(
            f"{context}: `{key}` must be an integer >= {minimum} (got {val!r})"
        )
    return val


def load_and_validate_manifest(
    manifest_path: Path,
    *,
    display_root: Path | None = None,
) -> AssuranceManifest:
    """Load a versioned `assurance.toml` / `manifest.toml` and validate all checks."""
    resolved_manifest = manifest_path.resolve()
    if not resolved_manifest.is_file():
        raise ManifestValidationError(f"manifest file not found: {manifest_path}")

    try:
        with resolved_manifest.open("rb") as fh:
            raw = tomllib.load(fh)
    except tomllib.TOMLDecodeError as exc:
        raise ManifestValidationError(f"invalid TOML in {manifest_path}: {exc}") from exc

    version = raw.get("manifest_version")
    if version != MANIFEST_VERSION:
        raise ManifestValidationError(
            f"{manifest_path}: unsupported manifest_version {version!r} (expected {MANIFEST_VERSION})"
        )

    name = _require_non_empty_str(raw, "name", str(manifest_path))
    description = str(raw.get("description") or "").strip()

    defaults = raw.get("defaults") or {}
    if not isinstance(defaults, dict):
        raise ManifestValidationError(f"{manifest_path}: [defaults] must be a table")

    default_replicates = _require_int_at_least(
        defaults.get("replicates", 2), 2, "defaults.replicates", str(manifest_path)
    )
    default_policy = str(defaults.get("execution_policy", "standard")).strip()
    if default_policy not in VALID_POLICIES:
        raise ManifestValidationError(
            f"{manifest_path}: defaults.execution_policy {default_policy!r} must be one of {VALID_POLICIES}"
        )
    default_timeout = _require_int_at_least(
        defaults.get("timeout_seconds", 300),
        1,
        "defaults.timeout_seconds",
        str(manifest_path),
    )

    raw_checks = raw.get("checks")
    if not isinstance(raw_checks, list) or not raw_checks:
        raise ManifestValidationError(
            f"{manifest_path}: `[[checks]]` must be a non-empty array of check entries"
        )

    base_dir = resolved_manifest.parent
    seen_ids: set[str] = set()
    checks: list[CheckSpec] = []

    for idx, entry in enumerate(raw_checks):
        ctx = f"{manifest_path} checks[{idx}]"
        if not isinstance(entry, dict):
            raise ManifestValidationError(f"{ctx}: entry must be a table")

        check_id = _require_non_empty_str(entry, "id", ctx)
        if check_id in seen_ids:
            raise ManifestValidationError(f"{ctx}: duplicate check id {check_id!r}")
        seen_ids.add(check_id)

        title = _require_non_empty_str(entry, "title", f"check {check_id!r}")
        suite = _require_non_empty_str(entry, "suite", f"check {check_id!r}")
        rule_origin = _require_non_empty_str(entry, "rule_origin", f"check {check_id!r}")
        if rule_origin not in VALID_ORIGINS:
            raise ManifestValidationError(
                f"check {check_id!r}: rule_origin {rule_origin!r} must be one of {VALID_ORIGINS}"
            )

        rule_kind = _require_non_empty_str(entry, "rule_kind", f"check {check_id!r}")
        workspace_raw = _require_non_empty_str(entry, "workspace", f"check {check_id!r}")
        workspace_path = (base_dir / workspace_raw).resolve()
        if not workspace_path.is_dir():
            raise ManifestValidationError(
                f"check {check_id!r}: workspace directory does not exist: {workspace_path}"
            )

        target = _require_non_empty_str(entry, "target", f"check {check_id!r}")
        expected = _require_non_empty_str(entry, "expected", f"check {check_id!r}")
        if expected not in VALID_EXPECTATIONS:
            raise ManifestValidationError(
                f"check {check_id!r}: expected {expected!r} must be one of {VALID_EXPECTATIONS}"
            )

        raw_by_policy = entry.get("expected_by_policy") or {}
        if not isinstance(raw_by_policy, dict):
            raise ManifestValidationError(
                f"check {check_id!r}: expected_by_policy must be a table"
            )
        expected_by_policy: dict[str, str] = {}
        for pol, exp in raw_by_policy.items():
            if pol not in VALID_POLICIES:
                raise ManifestValidationError(
                    f"check {check_id!r}: expected_by_policy key {pol!r} must be one of {VALID_POLICIES}"
                )
            if exp not in VALID_EXPECTATIONS:
                raise ManifestValidationError(
                    f"check {check_id!r}: expected_by_policy[{pol!r}]={exp!r} must be one of {VALID_EXPECTATIONS}"
                )
            expected_by_policy[pol] = exp

        replicates = _require_int_at_least(
            entry.get("replicates", default_replicates),
            2,
            "replicates",
            f"check {check_id!r}",
        )
        timeout_seconds = _require_int_at_least(
            entry.get("timeout_seconds", default_timeout),
            1,
            "timeout_seconds",
            f"check {check_id!r}",
        )

        requires_network = entry.get("requires_network", False)
        if not isinstance(requires_network, bool):
            raise ManifestValidationError(
                f"check {check_id!r}: requires_network must be a boolean"
            )

        raw_tags = entry.get("tags") or []
        if not isinstance(raw_tags, list) or not all(
            isinstance(t, str) and t.strip() for t in raw_tags
        ):
            raise ManifestValidationError(
                f"check {check_id!r}: tags must be a list of non-empty strings"
            )
        tags = tuple(t.strip() for t in raw_tags)

        declared_by = entry.get("declared_by")
        if declared_by is not None and (
            not isinstance(declared_by, str) or not declared_by.strip()
        ):
            raise ManifestValidationError(
                f"check {check_id!r}: declared_by must be a non-empty string if set"
            )

        _validate_target_exists_in_build(
            check_id, workspace_path, target, declared_by.strip() if declared_by else None
        )

        upstream_pin: UpstreamPin | None = None
        if "upstream_pin" in entry:
            upstream_pin = _validate_upstream_pin(
                check_id, workspace_path, entry["upstream_pin"]
            )

        if display_root is not None:
            try:
                workspace_rel = workspace_path.relative_to(display_root.resolve()).as_posix()
            except ValueError:
                workspace_rel = workspace_raw
        else:
            workspace_rel = workspace_raw

        checks.append(
            CheckSpec(
                id=check_id,
                title=title,
                suite=suite,
                rule_origin=rule_origin,
                rule_kind=rule_kind,
                workspace=workspace_path,
                workspace_rel=workspace_rel,
                target=target,
                expected=expected,
                expected_by_policy=expected_by_policy,
                replicates=replicates,
                requires_network=requires_network,
                tags=tags,
                description=str(entry.get("description") or "").strip(),
                timeout_seconds=timeout_seconds,
                declared_by=declared_by.strip() if declared_by else None,
                upstream_pin=upstream_pin,
            )
        )

    return AssuranceManifest(
        manifest_version=MANIFEST_VERSION,
        name=name,
        description=description,
        manifest_path=resolved_manifest,
        default_replicates=default_replicates,
        default_execution_policy=default_policy,
        default_timeout_seconds=default_timeout,
        checks=tuple(checks),
    )
