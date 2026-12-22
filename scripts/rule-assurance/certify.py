#!/usr/bin/env python3
"""Continuous Stock-Rule Certification Harness for Anneal.

Runs the exact public `anneal reproducibility check` CLI across:
  1. Offline stock-rule and third-party `.bzl` workspaces (`examples/rule-assurance`),
  2. Digest-pinned static upstream integrations (`examples/rule-assurance/upstream-lz4`), and
  3. Digest-pinned real upstream corpus fixtures (`scripts/fixtures/corpus/`) spanning
     C, Nickel, Python, TypeScript/JavaScript (`npm_workspace`, `pnpm_workspace`),
     and Rust (`cargo_workspace`).

Governance guarantees:
  - No blanket trust: empirical agreement across cold replicates is scoped strictly
    to the measured binary, toolchain manifest, host platform, execution policy, and
    reproducibility perturbations.
  - No automatic promotion: audited stock rules that begin matching are flagged as
    `candidate_match_requires_review` and never auto-promoted to certified or gated.
  - No silent skipping: every network-gated or out-of-scope rule is explicitly
    recorded in the coverage scope and report.
  - Bounded temporary disk: corpus checkouts stage serially inside a bounded scratch
    directory (hard cap <= 2048 MiB, default 1536 MiB) and are purged immediately.

Exit codes:
  0  All gated checks met expectations and no infrastructure errors occurred
     (audited known-divergent stock rules remain explicitly flagged as
     `uncertified_divergent` unless `--fail-on-any-divergence` is passed).
  1  Gate regression (certified target diverged or negative control missed), or
     an uncertified stock-rule divergence occurred under `--fail-on-any-divergence`.
  2  Manifest/schema error, missing binary, CLI exit 2, staging/scratch budget
     error, timeout, or invalid JSON output.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from typing import Any

try:
    import tomllib
except ModuleNotFoundError as exc:  # pragma: no cover - Python < 3.11 guard
    raise SystemExit(
        "scripts/rule-assurance/certify.py requires Python 3.11+ (stdlib tomllib)."
    ) from exc

THIS_DIR = Path(__file__).resolve().parent
REPO_ROOT = THIS_DIR.parents[1]
if str(THIS_DIR) not in sys.path:
    sys.path.insert(0, str(THIS_DIR))

from manifest import (  # noqa: E402
    DECLARED_NAME_RE,
    HEX40_RE,
    HEX64_RE,
    VALID_EXPECTATIONS,
    VALID_ORIGINS,
    VALID_POLICIES,
    ManifestValidationError,
    UpstreamPin,
    _locate_build_file,
    _validate_upstream_pin,
    parse_github_repository_pins,
)
from validate import (  # noqa: E402
    EXIT_FAIL,
    EXIT_INFRA,
    EXIT_PASS,
    classify_cli_result,
    resolve_anneal_binary,
)

CERTIFICATION_VERSION = 1
CERTIFICATION_REPORT_VERSION = 1
HARD_SCRATCH_CAP_MIB = 2048
DEFAULT_CERTIFICATION_MANIFEST = THIS_DIR / "certification.toml"
DEFAULT_SCRATCH_DIR = REPO_ROOT / "target" / "rule-certification-tmp"

VALID_WORKSPACE_KINDS: tuple[str, ...] = ("static", "corpus_fixture")
VALID_CERT_MODES: tuple[str, ...] = ("gate", "audit")
VALID_EXEC_MODES: tuple[str, ...] = ("incremental", "hermetic")
VALID_DEBUG_INFO: tuple[str, ...] = ("none", "line-tables-only", "full")
VALID_INVENTORY_SCOPES: tuple[str, ...] = (
    "certified_in_suite",
    "uncovered_in_suite",
    "out_of_scope_non_build",
)

TARGET_WITH_GROUP_RE = re.compile(
    r"^//([A-Za-z0-9_./-]*):([A-Za-z0-9_.-]+)(?:\[([A-Za-z0-9_.-]+)\])?$"
)
HOST_USER_PATH_RE = re.compile(r"/(?:Users|home)/[^/\s\"']+")
DARWIN_VAR_TMP_RE = re.compile(r"(?:/private)?/var/folders/[^\s\"',;)]+")
TMP_SUBPATH_RE = re.compile(r"(?:/private)?/tmp/anneal-[^\s\"',;)]+")


@dataclass(frozen=True)
class RuleInventoryEntry:
    rule: str
    scope: str
    category: str
    note: str


@dataclass(frozen=True)
class CorpusFixtureSpec:
    corpus_id: str
    source_target: str
    repo: str
    rev: str
    sha256: str
    patches: tuple[str, ...]
    setup_deletes: tuple[str, ...]


@dataclass(frozen=True)
class CertificationCheckSpec:
    id: str
    title: str
    suite: str
    ecosystem: str
    rule_origin: str
    primary_rule: str
    stock_rules: tuple[str, ...]
    workspace_kind: str
    workspace: Path | None
    workspace_rel: str
    target: str
    certification_mode: str
    is_negative_control: bool
    expected: str
    expected_by_policy: dict[str, str]
    policies: tuple[str, ...]
    replicates: int
    requires_network: bool
    timeout_seconds: int
    tags: tuple[str, ...]
    exec_mode: str | None = None
    debug_info: str | None = None
    declared_by: str | None = None
    known_divergence_reason: str | None = None
    upstream_pin: UpstreamPin | None = None
    corpus_fixture: CorpusFixtureSpec | None = None

    def expected_for_policy(self, policy: str) -> str:
        return self.expected_by_policy.get(policy, self.expected)

    def fixture_group_key(self) -> tuple[Any, ...]:
        if self.workspace_kind == "corpus_fixture" and self.corpus_fixture is not None:
            cf = self.corpus_fixture
            return (
                "corpus_fixture",
                cf.corpus_id,
                cf.source_target,
                cf.patches,
                cf.setup_deletes,
            )
        return ("static", self.workspace_rel)


@dataclass(frozen=True)
class CertificationManifest:
    certification_version: int
    name: str
    description: str
    manifest_path: Path
    corpus_catalog_path: Path
    corpus_sources_build_path: Path
    default_replicates: int
    default_policies: tuple[str, ...]
    default_timeout_seconds: int
    default_max_scratch_mib: int
    rule_inventory: tuple[RuleInventoryEntry, ...]
    checks: tuple[CertificationCheckSpec, ...]


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def dir_size_bytes(path: Path) -> int:
    total = 0
    if not path.exists():
        return 0
    for root, _, files in os.walk(path, followlinks=False):
        for fname in files:
            fpath = Path(root) / fname
            try:
                st = fpath.lstat()
                total += st.st_size
            except OSError:
                continue
    return total


def sanitize_text(
    value: str,
    *,
    repo_root: Path = REPO_ROOT,
    scratch_root: Path | None = None,
) -> str:
    """Remove host-specific absolute paths and usernames before persisting evidence."""
    out = value
    if scratch_root is not None:
        s_res = str(scratch_root.resolve())
        s_raw = str(scratch_root)
        for token in sorted({s_res, s_raw}, key=len, reverse=True):
            if token and token != "/":
                out = out.replace(token, "<scratch>")
    repo_res = str(repo_root.resolve())
    if repo_res and repo_res != "/":
        out = out.replace(repo_res, "<repo>")
    home = str(Path.home())
    if home and home != "/":
        out = out.replace(home, "<home>")
    out = DARWIN_VAR_TMP_RE.sub("<tmp>", out)
    out = TMP_SUBPATH_RE.sub("<tmp>", out)
    out = HOST_USER_PATH_RE.sub("<home>", out)
    return out


def sanitize_obj(
    obj: Any,
    *,
    repo_root: Path = REPO_ROOT,
    scratch_root: Path | None = None,
) -> Any:
    if isinstance(obj, str):
        return sanitize_text(obj, repo_root=repo_root, scratch_root=scratch_root)
    if isinstance(obj, list):
        return [
            sanitize_obj(v, repo_root=repo_root, scratch_root=scratch_root)
            for v in obj
        ]
    if isinstance(obj, dict):
        return {
            str(k): sanitize_obj(v, repo_root=repo_root, scratch_root=scratch_root)
            for k, v in obj.items()
        }
    return obj


def _require_non_empty_str(table: dict[str, Any], key: str, ctx: str) -> str:
    val = table.get(key)
    if not isinstance(val, str) or not val.strip():
        raise ManifestValidationError(f"{ctx}: `{key}` must be a non-empty string")
    return val.strip()


def _require_int_in_range(
    val: Any, minimum: int, maximum: int | None, key: str, ctx: str
) -> int:
    if isinstance(val, bool) or not isinstance(val, int) or val < minimum:
        raise ManifestValidationError(
            f"{ctx}: `{key}` must be an integer >= {minimum} (got {val!r})"
        )
    if maximum is not None and val > maximum:
        raise ManifestValidationError(
            f"{ctx}: `{key}` must be <= {maximum} (got {val!r})"
        )
    return val


def _validate_target_label(check_id: str, target: str) -> tuple[str, str, str | None]:
    m = TARGET_WITH_GROUP_RE.match(target)
    if not m:
        raise ManifestValidationError(
            f"check {check_id!r}: invalid target label {target!r} "
            "(expected `//pkg:target` or `//pkg:target[group]`)"
        )
    package, target_name, group = m.group(1), m.group(2), m.group(3)
    if ".." in Path(package).parts:
        raise ManifestValidationError(
            f"check {check_id!r}: target package {package!r} must not traverse parent directories"
        )
    return package, target_name, group


def _validate_static_target(
    check_id: str, workspace: Path, target: str, declared_by: str | None
) -> None:
    package, target_name, _ = _validate_target_label(check_id, target)
    build_file = _locate_build_file(workspace, package)
    if build_file is None:
        raise ManifestValidationError(
            f"check {check_id!r}: no BUILD or BUILD.anneal found for package {package or '<root>'} in {workspace}"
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
            f"check {check_id!r}: declared_by macro {declared_by!r} not found in {build_file}"
        )
    if has_bzl_load and any(
        target_name.startswith(f"{base}_") for base in declared_names
    ):
        return
    raise ManifestValidationError(
        f"check {check_id!r}: target {target!r} (name={target_name!r}) not found in {build_file}"
    )


def _load_corpus_catalog(catalog_path: Path) -> dict[str, dict[str, Any]]:
    if not catalog_path.is_file():
        raise ManifestValidationError(f"corpus catalog not found: {catalog_path}")
    with catalog_path.open("rb") as fh:
        raw = tomllib.load(fh)
    if raw.get("version") != 1:
        raise ManifestValidationError(
            f"corpus catalog {catalog_path}: unsupported version {raw.get('version')!r}"
        )
    entries = raw.get("integrations")
    if not isinstance(entries, list) or not entries:
        raise ManifestValidationError(
            f"corpus catalog {catalog_path}: missing non-empty [[integrations]]"
        )
    out: dict[str, dict[str, Any]] = {}
    for entry in entries:
        cid = entry.get("id")
        if isinstance(cid, str) and cid:
            out[cid] = entry
    return out


def load_and_validate_certification(
    manifest_path: Path,
    *,
    repo_root: Path = REPO_ROOT,
) -> CertificationManifest:
    """Load and statically validate a `certification_version = 1` TOML manifest."""
    resolved_manifest = manifest_path.resolve()
    if not resolved_manifest.is_file():
        raise ManifestValidationError(
            f"certification manifest not found: {manifest_path}"
        )
    try:
        with resolved_manifest.open("rb") as fh:
            raw = tomllib.load(fh)
    except tomllib.TOMLDecodeError as exc:
        raise ManifestValidationError(
            f"invalid TOML in {manifest_path}: {exc}"
        ) from exc

    version = raw.get("certification_version")
    if version != CERTIFICATION_VERSION:
        raise ManifestValidationError(
            f"{manifest_path}: unsupported certification_version {version!r} "
            f"(expected {CERTIFICATION_VERSION})"
        )

    name = _require_non_empty_str(raw, "name", str(manifest_path))
    description = str(raw.get("description") or "").strip()

    base_dir = resolved_manifest.parent
    catalog_rel = _require_non_empty_str(raw, "corpus_catalog", str(manifest_path))
    sources_rel = _require_non_empty_str(
        raw, "corpus_sources_build", str(manifest_path)
    )
    corpus_catalog_path = (base_dir / catalog_rel).resolve()
    corpus_sources_build_path = (base_dir / sources_rel).resolve()

    corpus_by_id = _load_corpus_catalog(corpus_catalog_path)
    if not corpus_sources_build_path.is_file():
        raise ManifestValidationError(
            f"corpus sources BUILD file not found: {corpus_sources_build_path}"
        )
    corpus_pins = parse_github_repository_pins(corpus_sources_build_path)

    defaults = raw.get("defaults") or {}
    if not isinstance(defaults, dict):
        raise ManifestValidationError(f"{manifest_path}: [defaults] must be a table")
    default_replicates = _require_int_in_range(
        defaults.get("replicates", 2), 2, 16, "defaults.replicates", str(manifest_path)
    )
    raw_def_policies = defaults.get("policies", ["standard", "normalized"])
    if (
        not isinstance(raw_def_policies, list)
        or not raw_def_policies
        or not all(isinstance(p, str) and p in VALID_POLICIES for p in raw_def_policies)
    ):
        raise ManifestValidationError(
            f"{manifest_path}: defaults.policies must be a non-empty list of {VALID_POLICIES}"
        )
    default_policies = tuple(dict.fromkeys(raw_def_policies))
    default_timeout = _require_int_in_range(
        defaults.get("timeout_seconds", 300),
        1,
        None,
        "defaults.timeout_seconds",
        str(manifest_path),
    )
    default_max_scratch = _require_int_in_range(
        defaults.get("max_scratch_mib", 1536),
        64,
        HARD_SCRATCH_CAP_MIB,
        "defaults.max_scratch_mib",
        str(manifest_path),
    )

    raw_inv = raw.get("rule_inventory")
    if not isinstance(raw_inv, dict) or not raw_inv:
        raise ManifestValidationError(
            f"{manifest_path}: [rule_inventory] must be a non-empty table"
        )
    inventory_entries: list[RuleInventoryEntry] = []
    known_rules: set[str] = set()
    for rule_name, entry in sorted(raw_inv.items()):
        if not isinstance(entry, dict):
            raise ManifestValidationError(
                f"{manifest_path}: rule_inventory.{rule_name} must be a table"
            )
        scope = _require_non_empty_str(
            entry, "scope", f"rule_inventory.{rule_name}"
        )
        if scope not in VALID_INVENTORY_SCOPES:
            raise ManifestValidationError(
                f"rule_inventory.{rule_name}: invalid scope {scope!r} "
                f"(expected one of {VALID_INVENTORY_SCOPES})"
            )
        category = _require_non_empty_str(
            entry, "category", f"rule_inventory.{rule_name}"
        )
        note = _require_non_empty_str(entry, "note", f"rule_inventory.{rule_name}")
        inventory_entries.append(
            RuleInventoryEntry(
                rule=rule_name, scope=scope, category=category, note=note
            )
        )
        known_rules.add(rule_name)

    raw_checks = raw.get("checks")
    if not isinstance(raw_checks, list) or not raw_checks:
        raise ManifestValidationError(
            f"{manifest_path}: [[checks]] must be a non-empty array"
        )

    seen_ids: set[str] = set()
    checks: list[CertificationCheckSpec] = []
    covered_rules_in_checks: set[str] = set()

    for idx, entry in enumerate(raw_checks):
        ctx = f"{manifest_path} checks[{idx}]"
        if not isinstance(entry, dict):
            raise ManifestValidationError(f"{ctx}: entry must be a table")
        check_id = _require_non_empty_str(entry, "id", ctx)
        if check_id in seen_ids:
            raise ManifestValidationError(f"{ctx}: duplicate check id {check_id!r}")
        seen_ids.add(check_id)
        cctx = f"check {check_id!r}"

        title = _require_non_empty_str(entry, "title", cctx)
        suite = _require_non_empty_str(entry, "suite", cctx)
        ecosystem = _require_non_empty_str(entry, "ecosystem", cctx)
        rule_origin = _require_non_empty_str(entry, "rule_origin", cctx)
        if rule_origin not in VALID_ORIGINS:
            raise ManifestValidationError(
                f"{cctx}: rule_origin {rule_origin!r} must be one of {VALID_ORIGINS}"
            )
        primary_rule = _require_non_empty_str(entry, "primary_rule", cctx)
        if primary_rule not in known_rules:
            raise ManifestValidationError(
                f"{cctx}: primary_rule {primary_rule!r} is not declared in [rule_inventory]"
            )
        raw_stock_rules = entry.get("stock_rules")
        if (
            not isinstance(raw_stock_rules, list)
            or not raw_stock_rules
            or not all(isinstance(r, str) and r in known_rules for r in raw_stock_rules)
        ):
            raise ManifestValidationError(
                f"{cctx}: stock_rules must be a non-empty list of rules from [rule_inventory]"
            )
        stock_rules = tuple(dict.fromkeys(raw_stock_rules))
        if primary_rule not in stock_rules:
            raise ManifestValidationError(
                f"{cctx}: primary_rule {primary_rule!r} must be listed in stock_rules"
            )
        covered_rules_in_checks.update(stock_rules)

        workspace_kind = _require_non_empty_str(entry, "workspace_kind", cctx)
        if workspace_kind not in VALID_WORKSPACE_KINDS:
            raise ManifestValidationError(
                f"{cctx}: workspace_kind {workspace_kind!r} must be one of {VALID_WORKSPACE_KINDS}"
            )

        target = _require_non_empty_str(entry, "target", cctx)
        _validate_target_label(check_id, target)

        cert_mode = _require_non_empty_str(entry, "certification_mode", cctx)
        if cert_mode not in VALID_CERT_MODES:
            raise ManifestValidationError(
                f"{cctx}: certification_mode {cert_mode!r} must be one of {VALID_CERT_MODES}"
            )

        is_negative_control = entry.get("is_negative_control", False)
        if not isinstance(is_negative_control, bool):
            raise ManifestValidationError(
                f"{cctx}: is_negative_control must be a boolean"
            )

        expected = _require_non_empty_str(entry, "expected", cctx)
        if expected not in VALID_EXPECTATIONS:
            raise ManifestValidationError(
                f"{cctx}: expected {expected!r} must be one of {VALID_EXPECTATIONS}"
            )
        if cert_mode == "audit" and expected != "match":
            raise ManifestValidationError(
                f"{cctx}: audit checks must declare expected = 'match' (observed divergences are tracked honestly as uncertified_divergent)"
            )

        raw_by_policy = entry.get("expected_by_policy") or {}
        if not isinstance(raw_by_policy, dict):
            raise ManifestValidationError(f"{cctx}: expected_by_policy must be a table")
        expected_by_policy: dict[str, str] = {}
        for pol, exp in raw_by_policy.items():
            if pol not in VALID_POLICIES or exp not in VALID_EXPECTATIONS:
                raise ManifestValidationError(
                    f"{cctx}: invalid expected_by_policy[{pol!r}]={exp!r}"
                )
            expected_by_policy[pol] = exp

        raw_policies = entry.get("policies", list(default_policies))
        if (
            not isinstance(raw_policies, list)
            or not raw_policies
            or not all(isinstance(p, str) and p in VALID_POLICIES for p in raw_policies)
        ):
            raise ManifestValidationError(
                f"{cctx}: policies must be a non-empty list of {VALID_POLICIES}"
            )
        policies = tuple(dict.fromkeys(raw_policies))

        replicates = _require_int_in_range(
            entry.get("replicates", default_replicates), 2, 16, "replicates", cctx
        )
        timeout_seconds = _require_int_in_range(
            entry.get("timeout_seconds", default_timeout),
            1,
            None,
            "timeout_seconds",
            cctx,
        )
        requires_network = entry.get("requires_network", False)
        if not isinstance(requires_network, bool):
            raise ManifestValidationError(f"{cctx}: requires_network must be a boolean")

        exec_mode = entry.get("exec_mode")
        if exec_mode is not None:
            if not isinstance(exec_mode, str) or exec_mode not in VALID_EXEC_MODES:
                raise ManifestValidationError(
                    f"{cctx}: exec_mode {exec_mode!r} must be one of {VALID_EXEC_MODES}"
                )

        debug_info = entry.get("debug_info")
        if debug_info is not None:
            if not isinstance(debug_info, str) or debug_info not in VALID_DEBUG_INFO:
                raise ManifestValidationError(
                    f"{cctx}: debug_info {debug_info!r} must be one of {VALID_DEBUG_INFO}"
                )

        raw_tags = entry.get("tags") or []
        if not isinstance(raw_tags, list) or not all(
            isinstance(t, str) and t.strip() for t in raw_tags
        ):
            raise ManifestValidationError(
                f"{cctx}: tags must be a list of non-empty strings"
            )
        tags = tuple(t.strip() for t in raw_tags)

        declared_by = entry.get("declared_by")
        if declared_by is not None and (
            not isinstance(declared_by, str) or not declared_by.strip()
        ):
            raise ManifestValidationError(
                f"{cctx}: declared_by must be a non-empty string if set"
            )
        declared_by_str = declared_by.strip() if declared_by else None

        known_reason = entry.get("known_divergence_reason")
        if known_reason is not None and (
            not isinstance(known_reason, str) or not known_reason.strip()
        ):
            raise ManifestValidationError(
                f"{cctx}: known_divergence_reason must be a non-empty string if set"
            )
        known_reason_str = known_reason.strip() if known_reason else None
        if cert_mode == "audit" and not known_reason_str:
            raise ManifestValidationError(
                f"{cctx}: certification_mode='audit' requires an explicit known_divergence_reason"
            )

        workspace_path: Path | None = None
        workspace_rel = ""
        upstream_pin: UpstreamPin | None = None
        corpus_fixture: CorpusFixtureSpec | None = None

        if workspace_kind == "static":
            if "corpus_fixture" in entry:
                raise ManifestValidationError(
                    f"{cctx}: static check must not define corpus_fixture"
                )
            workspace_raw = _require_non_empty_str(entry, "workspace", cctx)
            workspace_path = (base_dir / workspace_raw).resolve()
            if not workspace_path.is_dir():
                raise ManifestValidationError(
                    f"{cctx}: static workspace directory does not exist: {workspace_path}"
                )
            _validate_static_target(check_id, workspace_path, target, declared_by_str)
            if "upstream_pin" in entry:
                upstream_pin = _validate_upstream_pin(
                    check_id, workspace_path, entry["upstream_pin"]
                )
            try:
                workspace_rel = workspace_path.relative_to(repo_root.resolve()).as_posix()
            except ValueError:
                workspace_rel = workspace_raw
        else:
            if "workspace" in entry or "upstream_pin" in entry:
                raise ManifestValidationError(
                    f"{cctx}: corpus_fixture check must not set static workspace or upstream_pin"
                )
            raw_cf = entry.get("corpus_fixture")
            if not isinstance(raw_cf, dict):
                raise ManifestValidationError(
                    f"{cctx}: corpus_fixture table is required when workspace_kind='corpus_fixture'"
                )
            corpus_id = _require_non_empty_str(
                raw_cf, "corpus_id", f"{cctx}.corpus_fixture"
            )
            if corpus_id not in corpus_by_id:
                raise ManifestValidationError(
                    f"{cctx}: corpus_id {corpus_id!r} not found in {corpus_catalog_path}"
                )
            cat_entry = corpus_by_id[corpus_id]
            source_target = _require_non_empty_str(
                raw_cf, "source_target", f"{cctx}.corpus_fixture"
            )
            if not source_target.startswith("//:"):
                raise ManifestValidationError(
                    f"{cctx}: corpus_fixture.source_target must start with '//:' (got {source_target!r})"
                )
            pin_name = source_target[3:]
            pin_kv = corpus_pins.get(pin_name)
            if pin_kv is None:
                raise ManifestValidationError(
                    f"{cctx}: source_target {source_target!r} not found in {corpus_sources_build_path}"
                )
            pin_repo = pin_kv.get("repo", "")
            pin_rev = pin_kv.get("rev", "")
            pin_sha = pin_kv.get("sha256", "")
            if not HEX40_RE.match(pin_rev) or not HEX64_RE.match(pin_sha):
                raise ManifestValidationError(
                    f"{cctx}: corpus source {source_target!r} has invalid rev/sha256 pin"
                )
            if pin_repo != cat_entry.get("upstream"):
                raise ManifestValidationError(
                    f"{cctx}: corpus source repo {pin_repo!r} != catalog upstream {cat_entry.get('upstream')!r}"
                )
            if source_target not in (cat_entry.get("source_targets") or []):
                raise ManifestValidationError(
                    f"{cctx}: source_target {source_target!r} not listed in catalog entry {corpus_id!r}"
                )

            raw_patches = raw_cf.get("patches")
            if (
                not isinstance(raw_patches, list)
                or not raw_patches
                or not all(isinstance(p, str) and p.strip() for p in raw_patches)
            ):
                raise ManifestValidationError(
                    f"{cctx}: corpus_fixture.patches must be a non-empty list of patch paths"
                )
            patches: list[str] = []
            for p_rel in raw_patches:
                p_path = (repo_root / p_rel).resolve()
                if not p_path.is_file():
                    raise ManifestValidationError(
                        f"{cctx}: corpus patch file does not exist: {p_rel}"
                    )
                patches.append(p_rel.strip())

            raw_deletes = raw_cf.get("setup_deletes") or []
            if not isinstance(raw_deletes, list) or not all(
                isinstance(d, str) and d.strip() for d in raw_deletes
            ):
                raise ManifestValidationError(
                    f"{cctx}: corpus_fixture.setup_deletes must be a list of relative paths"
                )
            setup_deletes: list[str] = []
            for d_rel in raw_deletes:
                dp = Path(d_rel)
                if dp.is_absolute() or ".." in dp.parts:
                    raise ManifestValidationError(
                        f"{cctx}: setup_deletes entry {d_rel!r} must be a safe workspace-relative path"
                    )
                setup_deletes.append(d_rel.strip())

            corpus_fixture = CorpusFixtureSpec(
                corpus_id=corpus_id,
                source_target=source_target,
                repo=pin_repo,
                rev=pin_rev,
                sha256=pin_sha,
                patches=tuple(patches),
                setup_deletes=tuple(setup_deletes),
            )
            workspace_rel = f"corpus:{corpus_id}@{pin_rev[:12]}"

        checks.append(
            CertificationCheckSpec(
                id=check_id,
                title=title,
                suite=suite,
                ecosystem=ecosystem,
                rule_origin=rule_origin,
                primary_rule=primary_rule,
                stock_rules=stock_rules,
                workspace_kind=workspace_kind,
                workspace=workspace_path,
                workspace_rel=workspace_rel,
                target=target,
                certification_mode=cert_mode,
                is_negative_control=is_negative_control,
                expected=expected,
                expected_by_policy=expected_by_policy,
                policies=policies,
                replicates=replicates,
                requires_network=requires_network,
                timeout_seconds=timeout_seconds,
                tags=tags,
                exec_mode=exec_mode,
                debug_info=debug_info,
                declared_by=declared_by_str,
                known_divergence_reason=known_reason_str,
                upstream_pin=upstream_pin,
                corpus_fixture=corpus_fixture,
            )
        )

    # Verify inventory claims match declared checks (prevent stale claims!).
    for inv in inventory_entries:
        if inv.scope == "certified_in_suite" and inv.rule not in covered_rules_in_checks:
            raise ManifestValidationError(
                f"{manifest_path}: rule_inventory.{inv.rule} claims scope='certified_in_suite' "
                "but no check references it in stock_rules"
            )

    return CertificationManifest(
        certification_version=CERTIFICATION_VERSION,
        name=name,
        description=description,
        manifest_path=resolved_manifest,
        corpus_catalog_path=corpus_catalog_path,
        corpus_sources_build_path=corpus_sources_build_path,
        default_replicates=default_replicates,
        default_policies=default_policies,
        default_timeout_seconds=default_timeout,
        default_max_scratch_mib=default_max_scratch,
        rule_inventory=tuple(inventory_entries),
        checks=tuple(checks),
    )


def build_cert_command(
    anneal_bin: str,
    spec: CertificationCheckSpec,
    *,
    policy: str,
    replicates: int,
    store_dir: str | None = None,
    require_enforced: bool = False,
) -> list[str]:
    """Build the exact public `anneal reproducibility check` command."""
    cmd = [anneal_bin]
    if policy != "standard":
        cmd.extend(["--execution-policy", policy])
    if spec.exec_mode is not None:
        cmd.extend(["--exec-mode", spec.exec_mode])
    if spec.debug_info is not None:
        cmd.extend(["--debug-info", spec.debug_info])
    if store_dir is not None:
        cmd.extend(["--store-dir", store_dir])
    if require_enforced:
        cmd.append("--require-enforced")
    cmd.extend(
        [
            "reproducibility",
            "check",
            spec.target,
            "--replicates",
            str(replicates),
            "--json",
        ]
    )
    return cmd


def format_cert_display_command(
    spec: CertificationCheckSpec,
    *,
    policy: str,
    replicates: int,
    require_enforced: bool = False,
) -> str:
    return shlex.join(
        build_cert_command(
            "anneal",
            spec,
            policy=policy,
            replicates=replicates,
            store_dir=None,
            require_enforced=require_enforced,
        )
    )


def classify_ineligible_action(action: dict[str, Any]) -> str:
    """Categorize an ineligible action (`eligible == False`) from observable fields."""
    name = str(action.get("name") or "")
    outputs = action.get("outputs") or {}
    out_keys = set(outputs.keys()) if isinstance(outputs, dict) else set()
    if (
        name.startswith("<redacted-")
        or " fetch " in name
        or name.startswith("github_repository fetch")
        or name.startswith("http_file ")
        or (out_keys and out_keys <= {"crate", "tgz", "whl", "archive"})
    ):
        return "fixed_output_fetch"
    if (
        name.startswith("cargo_workspace build ")
        or name.startswith("pnpm_workspace install ")
        or name.startswith("npm_workspace install ")
    ):
        return "state_owner_or_incremental"
    if (
        name.startswith("npm_workspace build ")
        or name.startswith("pnpm_workspace build ")
        or name.startswith("command_test ")
        or name.startswith("genrule ")
    ):
        return "non_cacheable_or_test_script"
    return "other_ineligible"


def summarize_cli_report(
    cli_report: dict[str, Any] | None,
    *,
    repo_root: Path,
    scratch_root: Path | None,
) -> dict[str, Any]:
    """Extract fine-grained sanitized action accounting from `anneal reproducibility check --json`."""
    if not isinstance(cli_report, dict):
        return {
            "cli_status": None,
            "replicates_requested": None,
            "replicates_completed": None,
            "scope": None,
            "action_summary": {
                "total_actions": 0,
                "matched": 0,
                "conflicts": 0,
                "key_drift": 0,
                "missing_or_added": 0,
                "failed": 0,
                "eligible": 0,
                "ineligible": 0,
                "attested": 0,
                "recorded_conflicts": 0,
            },
            "ineligible_breakdown": {},
            "eligible_actions": [],
            "mismatches_and_failures": [],
            "cli_error": None,
        }

    raw_summary = cli_report.get("summary") or {}
    actions = cli_report.get("actions") or []
    total_actions = int(raw_summary.get("total_actions", len(actions)))
    eligible = int(raw_summary.get("eligible", 0))
    ineligible = max(0, total_actions - eligible)

    action_summary = {
        "total_actions": total_actions,
        "matched": int(raw_summary.get("matched", 0)),
        "conflicts": int(raw_summary.get("conflicts", 0)),
        "key_drift": int(raw_summary.get("key_drift", 0)),
        "missing_or_added": int(raw_summary.get("missing_or_added", 0)),
        "failed": int(raw_summary.get("failed", 0)),
        "eligible": eligible,
        "ineligible": ineligible,
        "attested": int(raw_summary.get("attested", 0)),
        "recorded_conflicts": int(raw_summary.get("recorded_conflicts", 0)),
    }

    ineligible_breakdown: dict[str, int] = {}
    eligible_actions: list[dict[str, Any]] = []
    mismatches_and_failures: list[dict[str, Any]] = []

    for act in actions:
        if not isinstance(act, dict):
            continue
        is_elig = bool(act.get("eligible"))
        act_status = str(act.get("status") or "unknown")
        act_name = sanitize_text(
            str(act.get("name") or ""), repo_root=repo_root, scratch_root=scratch_root
        )
        outputs = act.get("outputs") if isinstance(act.get("outputs"), dict) else {}

        if not is_elig:
            bucket = classify_ineligible_action(act)
            ineligible_breakdown[bucket] = ineligible_breakdown.get(bucket, 0) + 1
        else:
            eligible_actions.append(
                {
                    "name": act_name,
                    "status": act_status,
                    "attested": bool(act.get("attested")),
                    "output_count": len(outputs),
                }
            )

        if act_status != "matched":
            mismatches_and_failures.append(
                sanitize_obj(
                    {
                        "name": act_name,
                        "status": act_status,
                        "eligible": is_elig,
                        "attested": bool(act.get("attested")),
                        "conflict_recorded": bool(act.get("conflict_recorded")),
                        "key_drift": bool(act.get("key_drift")),
                        "exit_code": act.get("exit_code"),
                        "changed_paths": list(act.get("changed_paths") or []),
                        "changes": list(act.get("changes") or []),
                        "status_changes": list(act.get("status_changes") or []),
                        "reason": act.get("reason"),
                        "hint": act.get("hint"),
                    },
                    repo_root=repo_root,
                    scratch_root=scratch_root,
                )
            )

    cli_error = (
        sanitize_obj(
            cli_report["error"], repo_root=repo_root, scratch_root=scratch_root
        )
        if cli_report.get("error") is not None
        else None
    )
    scope = (
        sanitize_obj(
            cli_report["scope"], repo_root=repo_root, scratch_root=scratch_root
        )
        if isinstance(cli_report.get("scope"), dict)
        else None
    )

    return {
        "cli_status": cli_report.get("status"),
        "replicates_requested": cli_report.get("replicates_requested"),
        "replicates_completed": cli_report.get("replicates_completed"),
        "scope": scope,
        "action_summary": action_summary,
        "ineligible_breakdown": dict(sorted(ineligible_breakdown.items())),
        "eligible_actions": eligible_actions,
        "mismatches_and_failures": mismatches_and_failures,
        "cli_error": cli_error,
    }


def evaluate_certification_verdict(
    spec: CertificationCheckSpec, policy: str, observed: str
) -> tuple[str, bool, bool]:
    """Return `(verdict, gate_passed, is_audit_divergence)`.

    Governance contract:
      - `gate` + expected match + observed match -> `empirical_match` (gate_passed=True)
      - `gate` + expected match + observed divergent -> `regression_divergent` (gate_passed=False)
      - `gate` + expected divergent + observed divergent -> `negative_control_caught` (gate_passed=True)
      - `gate` + expected divergent + observed match -> `negative_control_missed` (gate_passed=False)
      - `audit` + observed divergent -> `uncertified_divergent` (gate_passed=True, is_audit_divergence=True)
      - `audit` + observed match -> `candidate_match_requires_review` (gate_passed=True; NEVER auto-promoted!)
      - infrastructure_error -> `infrastructure_error` (gate_passed=False)
    """
    if observed == "infrastructure_error":
        return ("infrastructure_error", False, False)

    expected = spec.expected_for_policy(policy)
    if spec.certification_mode == "audit":
        if observed == "divergent":
            return ("uncertified_divergent", True, True)
        return ("candidate_match_requires_review", True, False)

    if expected == "divergent":
        if observed == "divergent":
            return ("negative_control_caught", True, False)
        return ("negative_control_missed", False, False)

    if observed == "match":
        return ("empirical_match", True, False)
    return ("regression_divergent", False, False)


def _candidate_readonly_object_dirs() -> list[Path]:
    dirs: list[Path] = []
    env_store = os.environ.get("ANNEAL_STORE_DIR")
    if env_store and env_store != "local":
        dirs.append(Path(env_store) / "objects")
    dirs.append(Path.home() / "Library" / "Caches" / "anneal" / "store" / "objects")
    xdg = os.environ.get("XDG_CACHE_HOME")
    if xdg:
        dirs.append(Path(xdg) / "anneal" / "store" / "objects")
    dirs.append(Path.home() / ".cache" / "anneal" / "store" / "objects")
    out: list[Path] = []
    seen: set[Path] = set()
    for d in dirs:
        try:
            rd = d.resolve()
        except OSError:
            continue
        if rd not in seen and rd.is_dir():
            seen.add(rd)
            out.append(rd)
    return out


def fetch_verified_tarball(
    fixture: CorpusFixtureSpec,
    tarball_cache_dir: Path,
    readonly_object_dirs: list[Path],
) -> Path:
    """Locate or download the digest-pinned GitHub commit tarball and verify its SHA-256."""
    sha = fixture.sha256
    for obj_dir in readonly_object_dirs:
        candidate = obj_dir / sha[:2] / sha[2:]
        if candidate.is_file():
            if sha256_file(candidate) == sha:
                return candidate

    tarball_cache_dir.mkdir(parents=True, exist_ok=True)
    cached = tarball_cache_dir / f"{sha}.tar.gz"
    if cached.is_file():
        if sha256_file(cached) == sha:
            return cached
        cached.unlink(missing_ok=True)

    url = f"https://github.com/{fixture.repo}/archive/{fixture.rev}.tar.gz"
    tmp_dl = tarball_cache_dir / f".{sha}.part"
    try:
        req = urllib.request.Request(
            url, headers={"User-Agent": "anneal-rule-certification/1"}
        )
        with urllib.request.urlopen(req, timeout=120) as resp, tmp_dl.open("wb") as out:
            shutil.copyfileobj(resp, out)
        actual = sha256_file(tmp_dl)
        if actual != sha:
            raise RuntimeError(
                f"SHA-256 mismatch downloading {url}: expected {sha}, got {actual}"
            )
        tmp_dl.replace(cached)
        return cached
    finally:
        tmp_dl.unlink(missing_ok=True)


def safe_extract_github_tarball(tar_path: Path, dest: Path) -> None:
    """Safely extract a GitHub commit tarball, stripping its single top-level directory."""
    dest_resolved = dest.resolve()
    with tarfile.open(tar_path, "r:gz") as tf:
        members = tf.getmembers()
        if not members:
            raise RuntimeError(f"empty tarball: {tar_path.name}")
        top_names = {
            m.name.split("/", 1)[0]
            for m in members
            if m.name and m.name != "pax_global_header"
        }
        if len(top_names) != 1:
            raise RuntimeError(
                f"expected single top-level directory in GitHub tarball, found {sorted(top_names)}"
            )
        prefix = next(iter(top_names)) + "/"
        for member in members:
            if member.name == "pax_global_header" or not member.name.startswith(prefix):
                continue
            rel = member.name[len(prefix) :]
            if not rel:
                continue
            rel_path = Path(rel)
            if rel_path.is_absolute() or ".." in rel_path.parts:
                raise RuntimeError(f"unsafe tar entry path: {member.name!r}")
            target = (dest_resolved / rel_path).resolve()
            if not target.is_relative_to(dest_resolved):
                raise RuntimeError(f"tar entry escapes destination: {member.name!r}")
            if member.isdir():
                target.mkdir(parents=True, exist_ok=True)
            elif member.isfile():
                target.parent.mkdir(parents=True, exist_ok=True)
                extracted = tf.extractfile(member)
                if extracted is None:
                    raise RuntimeError(f"failed reading tar member {member.name!r}")
                with extracted, target.open("wb") as out:
                    shutil.copyfileobj(extracted, out)
                os.chmod(target, member.mode & 0o777)
            elif member.issym():
                link = Path(member.linkname)
                if link.is_absolute():
                    raise RuntimeError(
                        f"tar symlink uses absolute target: {member.name!r} -> {member.linkname!r}"
                    )
                resolved_link = (target.parent / link).resolve()
                if not resolved_link.is_relative_to(dest_resolved):
                    raise RuntimeError(
                        f"tar symlink escapes destination: {member.name!r} -> {member.linkname!r}"
                    )
                target.parent.mkdir(parents=True, exist_ok=True)
                os.symlink(member.linkname, target)
            elif member.islnk():
                raise RuntimeError(f"unsupported hardlink in tarball: {member.name!r}")
            else:
                raise RuntimeError(
                    f"unsupported special file in tarball: {member.name!r}"
                )


def stage_corpus_workspace(
    fixture: CorpusFixtureSpec,
    *,
    repo_root: Path,
    dest: Path,
    tarball_cache_dir: Path,
    readonly_object_dirs: list[Path],
) -> None:
    """Materialize a pinned corpus upstream repository and apply its reviewed patches."""
    tar_path = fetch_verified_tarball(fixture, tarball_cache_dir, readonly_object_dirs)
    dest.mkdir(parents=True, exist_ok=True)
    safe_extract_github_tarball(tar_path, dest)

    git_env = {
        **os.environ,
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_CONFIG_NOSYSTEM": "1",
    }
    subprocess.run(
        ["git", "init", "-q"],
        cwd=dest,
        env=git_env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=True,
    )
    for patch_rel in fixture.patches:
        patch_path = (repo_root / patch_rel).resolve()
        proc = subprocess.run(
            ["git", "apply", str(patch_path)],
            cwd=dest,
            env=git_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(
                f"git apply {patch_rel} failed (rc={proc.returncode}): {proc.stderr.strip()}"
            )
    for del_rel in fixture.setup_deletes:
        target = dest / del_rel
        if target.exists():
            target.unlink()


def stage_static_workspace_copy(src: Path, dest: Path) -> None:
    """Copy a checked-in static workspace into scratch without `.anneal` or `target`."""
    shutil.copytree(
        src,
        dest,
        ignore=shutil.ignore_patterns(".anneal", ".git", "target", "__pycache__"),
    )


def _split_csv(values: list[str] | None) -> set[str]:
    out: set[str] = set()
    for raw in values or []:
        for part in raw.split(","):
            s = part.strip()
            if s:
                out.add(s)
    return out


def select_certification_checks(
    manifest: CertificationManifest,
    *,
    suites: set[str],
    ecosystems: set[str],
    rules: set[str],
    only_ids: set[str],
    tags: set[str],
    include_network: bool,
) -> tuple[list[CertificationCheckSpec], list[dict[str, Any]], list[str]]:
    errors: list[str] = []
    known_ids = {c.id for c in manifest.checks}
    known_suites = {c.suite for c in manifest.checks}
    known_ecosystems = {c.ecosystem for c in manifest.checks}
    known_rules = {inv.rule for inv in manifest.rule_inventory}

    for label, unknown, known in (
        ("check id(s)", sorted(only_ids - known_ids), sorted(known_ids)),
        ("suite(s)", sorted(suites - known_suites), sorted(known_suites)),
        (
            "ecosystem(s)",
            sorted(ecosystems - known_ecosystems),
            sorted(known_ecosystems),
        ),
        ("rule(s)", sorted(rules - known_rules), sorted(known_rules)),
    ):
        if unknown:
            errors.append(
                f"Unknown {label}: {', '.join(unknown)} (known: {', '.join(known)})"
            )
    if errors:
        return [], [], errors

    to_run: list[CertificationCheckSpec] = []
    skipped: list[dict[str, Any]] = []
    for c in manifest.checks:
        if suites and c.suite not in suites:
            continue
        if ecosystems and c.ecosystem not in ecosystems:
            continue
        if rules and not (rules & set(c.stock_rules)):
            continue
        if only_ids and c.id not in only_ids:
            continue
        if tags and not (tags & set(c.tags)):
            continue
        if c.requires_network and not include_network:
            skipped.append(
                {
                    "id": c.id,
                    "suite": c.suite,
                    "ecosystem": c.ecosystem,
                    "primary_rule": c.primary_rule,
                    "stock_rules": list(c.stock_rules),
                    "target": c.target,
                    "workspace": c.workspace_rel,
                    "certification_mode": c.certification_mode,
                    "reason": "requires_network (pass --include-network to execute pinned upstream certification)",
                }
            )
            continue
        to_run.append(c)
    return to_run, skipped, []


def collect_fixture_hashes(
    manifest: CertificationManifest, *, repo_root: Path
) -> dict[str, str]:
    paths: set[Path] = {
        manifest.manifest_path,
        manifest.corpus_catalog_path,
        manifest.corpus_sources_build_path,
    }
    for check in manifest.checks:
        if check.corpus_fixture is not None:
            for p_rel in check.corpus_fixture.patches:
                paths.add((repo_root / p_rel).resolve())
        elif check.workspace is not None:
            for bf in ("BUILD.anneal", "BUILD"):
                cand = check.workspace / bf
                if cand.is_file():
                    paths.add(cand.resolve())
    hashes: dict[str, str] = {}
    root_res = repo_root.resolve()
    for p in sorted(paths):
        try:
            key = p.relative_to(root_res).as_posix()
        except ValueError:
            key = p.name
        hashes[key] = sha256_file(p)
    return hashes


def build_metadata_record(
    manifest: CertificationManifest,
    *,
    anneal_bin: str,
    repo_root: Path,
    require_enforced: bool,
    replicates_override: int | None,
    policies_override: tuple[str, ...] | None,
    max_scratch_mib: int,
    fail_on_any_divergence: bool,
) -> dict[str, Any]:
    anneal_path = Path(anneal_bin).resolve()
    wrapper_path = anneal_path.parent / "anneal-rustc-wrapper"
    manifest_env = os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST")
    manifest_sha = (
        sha256_file(Path(manifest_env))
        if manifest_env and Path(manifest_env).is_file()
        else None
    )
    manifest_name = Path(manifest_env).name if manifest_env else None
    try:
        anneal_rel = anneal_path.relative_to(repo_root.resolve()).as_posix()
    except ValueError:
        anneal_rel = anneal_path.name

    version_str = None
    try:
        vproc = subprocess.run(
            [str(anneal_path), "--version"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=15,
            check=False,
        )
        if vproc.returncode == 0 and vproc.stdout.strip():
            version_str = vproc.stdout.strip().splitlines()[0]
    except OSError:
        version_str = None

    sandbox_posture = (
        "enforced (--require-enforced)"
        if require_enforced
        else (
            "macos-seatbelt-loud-best-effort"
            if sys.platform == "darwin"
            else "platform-default-sealed"
        )
    )

    try:
        manifest_rel = manifest.manifest_path.relative_to(repo_root.resolve()).as_posix()
    except ValueError:
        manifest_rel = manifest.manifest_path.name

    return sanitize_obj(
        {
            "record_type": "certification_metadata",
            "report_version": CERTIFICATION_REPORT_VERSION,
            "certification_version": manifest.certification_version,
            "manifest_name": manifest.name,
            "manifest_path": manifest_rel,
            "platform": platform.platform(),
            "system": platform.system(),
            "machine": platform.machine(),
            "python": platform.python_version(),
            "cpu_count": os.cpu_count(),
            "sandbox_posture": sandbox_posture,
            "require_enforced": require_enforced,
            "anneal_binary_rel": anneal_rel,
            "anneal_version": version_str,
            "anneal_sha256": sha256_file(anneal_path) if anneal_path.is_file() else None,
            "wrapper_sha256": (
                sha256_file(wrapper_path) if wrapper_path.is_file() else None
            ),
            "toolchain_manifest_name": manifest_name,
            "toolchain_manifest_sha256": manifest_sha,
            "replicates_override": replicates_override,
            "policies_override": list(policies_override) if policies_override else None,
            "max_scratch_mib": max_scratch_mib,
            "fail_on_any_divergence": fail_on_any_divergence,
            "governance": {
                "blanket_trust": False,
                "automatic_promotion": False,
                "attestation_scope": "local_empirical_replicates_only",
                "promotion_policy": "manual_cross_platform_review_required",
                "note": (
                    "Empirical replicate agreement raises confidence against accidental "
                    "nondeterminism for the measured binary, toolchain manifest, host "
                    "platform, policy, and perturbations; it never proves universal "
                    "determinism and never automatically promotes audited rules."
                ),
            },
            "fixtures_sha256": collect_fixture_hashes(manifest, repo_root=repo_root),
        },
        repo_root=repo_root,
    )


def run_single_policy_check(
    spec: CertificationCheckSpec,
    *,
    work_dir: Path,
    anneal_bin: str,
    policy: str,
    replicates: int,
    store_dir: str,
    require_enforced: bool,
    timeout_seconds: int,
    repo_root: Path,
    scratch_root: Path,
) -> dict[str, Any]:
    cmd = build_cert_command(
        anneal_bin,
        spec,
        policy=policy,
        replicates=replicates,
        store_dir=store_dir,
        require_enforced=require_enforced,
    )
    display_cmd = format_cert_display_command(
        spec, policy=policy, replicates=replicates, require_enforced=require_enforced
    )
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("ANNEAL_HOST_", "ANNEAL_REMOTE_", "ANNEAL_STORE_"))
    }
    env["TMPDIR"] = str((scratch_root / "tmp").resolve())
    (scratch_root / "tmp").mkdir(parents=True, exist_ok=True)
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_NOSYSTEM"] = "1"

    started = time.monotonic()
    try:
        proc = subprocess.run(
            cmd,
            cwd=work_dir,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=timeout_seconds,
            check=False,
        )
        duration_ms = round((time.monotonic() - started) * 1000.0, 2)
        observed, cli_report, json_valid, diagnostic = classify_cli_result(
            proc.returncode, proc.stdout, proc.stderr
        )
        exit_code: int | None = proc.returncode
    except subprocess.TimeoutExpired:
        duration_ms = round((time.monotonic() - started) * 1000.0, 2)
        observed = "infrastructure_error"
        cli_report = None
        json_valid = False
        diagnostic = f"check timed out after {timeout_seconds}s"
        exit_code = None
    except OSError as exc:
        duration_ms = round((time.monotonic() - started) * 1000.0, 2)
        observed = "infrastructure_error"
        cli_report = None
        json_valid = False
        diagnostic = f"failed to launch anneal binary: {exc}"
        exit_code = None

    verdict, gate_passed, is_audit_div = evaluate_certification_verdict(
        spec, policy, observed
    )
    fine = summarize_cli_report(
        cli_report, repo_root=repo_root, scratch_root=scratch_root
    )
    if fine["mismatches_and_failures"] and (
        diagnostic is None or diagnostic.lstrip().startswith("{")
    ):
        asum = fine["action_summary"]
        names = ", ".join(m["name"] for m in fine["mismatches_and_failures"][:3])
        diagnostic = (
            f"{asum['conflicts']} conflict(s), {asum['key_drift']} key_drift(s), "
            f"{asum['missing_or_added']} dag_mismatch(es), {asum['failed']} failed: {names}"
        )
    row: dict[str, Any] = {
        "record_type": "certification_trial",
        "id": spec.id,
        "title": spec.title,
        "suite": spec.suite,
        "ecosystem": spec.ecosystem,
        "rule_origin": spec.rule_origin,
        "primary_rule": spec.primary_rule,
        "stock_rules": list(spec.stock_rules),
        "workspace_kind": spec.workspace_kind,
        "workspace": spec.workspace_rel,
        "target": spec.target,
        "certification_mode": spec.certification_mode,
        "is_negative_control": spec.is_negative_control,
        "execution_policy": policy,
        "exec_mode": spec.exec_mode or "default",
        "debug_info": spec.debug_info or "default",
        "replicates": replicates,
        "expected": spec.expected_for_policy(policy),
        "observed": observed,
        "verdict": verdict,
        "gate_passed": gate_passed,
        "is_audit_divergence": is_audit_div,
        "exit_code": exit_code,
        "duration_ms": duration_ms,
        "display_command": display_cmd,
        "cli_json_valid": json_valid,
        "diagnostic": (
            sanitize_text(diagnostic, repo_root=repo_root, scratch_root=scratch_root)
            if diagnostic
            else None
        ),
        **fine,
    }
    if spec.known_divergence_reason:
        row["known_divergence_reason"] = spec.known_divergence_reason
    if spec.upstream_pin is not None:
        row["upstream_pin"] = {
            "repo": spec.upstream_pin.repo,
            "rev": spec.upstream_pin.rev,
            "sha256": spec.upstream_pin.sha256,
        }
    if spec.corpus_fixture is not None:
        cf = spec.corpus_fixture
        row["upstream_pin"] = {
            "corpus_id": cf.corpus_id,
            "source_target": cf.source_target,
            "repo": cf.repo,
            "rev": cf.rev,
            "sha256": cf.sha256,
            "patches": list(cf.patches),
        }
    return sanitize_obj(row, repo_root=repo_root, scratch_root=scratch_root)


def make_staging_error_trial(
    spec: CertificationCheckSpec,
    *,
    policy: str,
    replicates: int,
    require_enforced: bool,
    diagnostic: str,
    repo_root: Path,
    scratch_root: Path,
) -> dict[str, Any]:
    fine = summarize_cli_report(None, repo_root=repo_root, scratch_root=scratch_root)
    row: dict[str, Any] = {
        "record_type": "certification_trial",
        "id": spec.id,
        "title": spec.title,
        "suite": spec.suite,
        "ecosystem": spec.ecosystem,
        "rule_origin": spec.rule_origin,
        "primary_rule": spec.primary_rule,
        "stock_rules": list(spec.stock_rules),
        "workspace_kind": spec.workspace_kind,
        "workspace": spec.workspace_rel,
        "target": spec.target,
        "certification_mode": spec.certification_mode,
        "is_negative_control": spec.is_negative_control,
        "execution_policy": policy,
        "exec_mode": spec.exec_mode or "default",
        "debug_info": spec.debug_info or "default",
        "replicates": replicates,
        "expected": spec.expected_for_policy(policy),
        "observed": "infrastructure_error",
        "verdict": "infrastructure_error",
        "gate_passed": False,
        "is_audit_divergence": False,
        "exit_code": None,
        "duration_ms": 0.0,
        "display_command": format_cert_display_command(
            spec, policy=policy, replicates=replicates, require_enforced=require_enforced
        ),
        "cli_json_valid": False,
        "diagnostic": sanitize_text(
            diagnostic, repo_root=repo_root, scratch_root=scratch_root
        ),
        **fine,
    }
    if spec.corpus_fixture is not None:
        cf = spec.corpus_fixture
        row["upstream_pin"] = {
            "corpus_id": cf.corpus_id,
            "source_target": cf.source_target,
            "repo": cf.repo,
            "rev": cf.rev,
            "sha256": cf.sha256,
            "patches": list(cf.patches),
        }
    return sanitize_obj(row, repo_root=repo_root, scratch_root=scratch_root)


def build_certification_summary(
    manifest: CertificationManifest,
    metadata: dict[str, Any],
    results: list[dict[str, Any]],
    skipped: list[dict[str, Any]],
    *,
    peak_scratch_mib: float,
    total_wall_s: float,
    fail_on_any_divergence: bool,
) -> dict[str, Any]:
    verdict_counts: dict[str, int] = {}
    for r in results:
        v = str(r["verdict"])
        verdict_counts[v] = verdict_counts.get(v, 0) + 1

    gate_failures = sum(
        1
        for r in results
        if r["verdict"] in ("regression_divergent", "negative_control_missed")
    )
    infra_errors = verdict_counts.get("infrastructure_error", 0)
    audit_divergences = verdict_counts.get("uncertified_divergent", 0)
    candidate_matches = verdict_counts.get("candidate_match_requires_review", 0)
    empirical_matches = verdict_counts.get("empirical_match", 0)
    neg_controls_caught = verdict_counts.get("negative_control_caught", 0)

    if infra_errors > 0 or len(results) == 0:
        overall_status = "infrastructure_error"
        exit_code = EXIT_INFRA
    elif gate_failures > 0:
        overall_status = "fail_gate_regression"
        exit_code = EXIT_FAIL
    elif fail_on_any_divergence and audit_divergences > 0:
        overall_status = "fail_uncertified_divergence"
        exit_code = EXIT_FAIL
    elif audit_divergences > 0:
        overall_status = "pass_with_audited_divergences"
        exit_code = EXIT_PASS
    else:
        overall_status = "pass"
        exit_code = EXIT_PASS

    # Aggregate action-level totals across all executed trials.
    action_totals = {
        "total_actions": 0,
        "matched": 0,
        "conflicts": 0,
        "key_drift": 0,
        "missing_or_added": 0,
        "failed": 0,
        "eligible": 0,
        "ineligible": 0,
        "attested": 0,
        "recorded_conflicts": 0,
    }
    ineligible_totals: dict[str, int] = {}
    for r in results:
        asum = r.get("action_summary") or {}
        for k in action_totals:
            action_totals[k] += int(asum.get(k, 0))
        for k, v in (r.get("ineligible_breakdown") or {}).items():
            ineligible_totals[k] = ineligible_totals.get(k, 0) + int(v)

    # Compute explicit per-rule certification status across all 20 built-in rules.
    rule_matrix: list[dict[str, Any]] = []
    for inv in manifest.rule_inventory:
        rel_trials = [
            r
            for r in results
            if inv.rule in (r.get("stock_rules") or [])
            and not r.get("is_negative_control")
        ]
        skipped_for_rule = [
            s for s in skipped if inv.rule in (s.get("stock_rules") or [])
        ]
        if inv.scope == "out_of_scope_non_build":
            observed_status = "out_of_scope_non_build"
        elif inv.scope == "uncovered_in_suite":
            observed_status = "uncovered_in_suite"
        elif not rel_trials:
            observed_status = (
                "skipped_network_gated" if skipped_for_rule else "not_selected_in_run"
            )
        else:
            verdicts = {r["verdict"] for r in rel_trials}
            if "infrastructure_error" in verdicts:
                observed_status = "infrastructure_error"
            elif "regression_divergent" in verdicts:
                observed_status = "regression_divergent"
            elif "uncertified_divergent" in verdicts:
                observed_status = "divergent_not_certified"
            elif "candidate_match_requires_review" in verdicts:
                observed_status = "candidate_match_requires_review"
            elif verdicts <= {"empirical_match", "negative_control_caught"}:
                observed_status = "empirically_matched"
            else:
                observed_status = "mixed"

        rule_matrix.append(
            {
                "rule": inv.rule,
                "category": inv.category,
                "declared_scope": inv.scope,
                "observed_status": observed_status,
                "trials_executed": len(rel_trials),
                "trials_matched": sum(
                    1 for r in rel_trials if r["observed"] == "match"
                ),
                "trials_divergent": sum(
                    1 for r in rel_trials if r["observed"] == "divergent"
                ),
                "trials_skipped_network": len(skipped_for_rule),
                "ecosystems": sorted({r["ecosystem"] for r in rel_trials}),
                "note": inv.note,
            }
        )

    by_ecosystem: dict[str, dict[str, int]] = {}
    for r in results:
        eco = str(r["ecosystem"])
        bucket = by_ecosystem.setdefault(
            eco,
            {
                "trials": 0,
                "empirical_match": 0,
                "negative_control_caught": 0,
                "uncertified_divergent": 0,
                "candidate_match_requires_review": 0,
                "gate_failures": 0,
                "infrastructure_errors": 0,
            },
        )
        bucket["trials"] += 1
        v = r["verdict"]
        if v in bucket:
            bucket[v] += 1
        elif v in ("regression_divergent", "negative_control_missed"):
            bucket["gate_failures"] += 1
        elif v == "infrastructure_error":
            bucket["infrastructure_errors"] += 1

    mismatches_and_failures = [
        {
            "id": r["id"],
            "suite": r["suite"],
            "ecosystem": r["ecosystem"],
            "primary_rule": r["primary_rule"],
            "workspace": r["workspace"],
            "target": r["target"],
            "execution_policy": r["execution_policy"],
            "exec_mode": r["exec_mode"],
            "debug_info": r["debug_info"],
            "certification_mode": r["certification_mode"],
            "verdict": r["verdict"],
            "exit_code": r["exit_code"],
            "action_summary": r["action_summary"],
            "mismatches_and_failures": r["mismatches_and_failures"],
            "cli_error": r["cli_error"],
            "diagnostic": r["diagnostic"],
            "known_divergence_reason": r.get("known_divergence_reason"),
        }
        for r in results
        if r["verdict"]
        in (
            "uncertified_divergent",
            "regression_divergent",
            "negative_control_missed",
            "infrastructure_error",
        )
    ]

    candidate_promotions_blocked = [
        {
            "id": r["id"],
            "primary_rule": r["primary_rule"],
            "target": r["target"],
            "execution_policy": r["execution_policy"],
            "note": (
                "Audited stock-rule check matched empirically. Automatic promotion is "
                "disabled; review cross-platform Linux+macOS evidence before changing "
                "certification_mode to 'gate'."
            ),
        }
        for r in results
        if r["verdict"] == "candidate_match_requires_review"
    ]

    return {
        "record_type": "certification_summary",
        "report_version": CERTIFICATION_REPORT_VERSION,
        "certification_version": manifest.certification_version,
        "manifest_name": manifest.name,
        "overall_status": overall_status,
        "exit_code": exit_code,
        "metadata": metadata,
        "governance": metadata["governance"],
        "counts": {
            "trials_executed": len(results),
            "empirical_match": empirical_matches,
            "negative_control_caught": neg_controls_caught,
            "uncertified_divergent": audit_divergences,
            "candidate_match_requires_review": candidate_matches,
            "gate_failures": gate_failures,
            "infrastructure_errors": infra_errors,
            "checks_skipped_network": len(skipped),
            "by_verdict": dict(sorted(verdict_counts.items())),
        },
        "action_totals": action_totals,
        "ineligible_totals": dict(sorted(ineligible_totals.items())),
        "coverage_scope": {
            "total_builtin_rules": len(manifest.rule_inventory),
            "rules_empirically_matched": sum(
                1 for x in rule_matrix if x["observed_status"] == "empirically_matched"
            ),
            "rules_divergent_not_certified": sum(
                1
                for x in rule_matrix
                if x["observed_status"] == "divergent_not_certified"
            ),
            "rules_uncovered_in_suite": sum(
                1 for x in rule_matrix if x["observed_status"] == "uncovered_in_suite"
            ),
            "rules_out_of_scope_non_build": sum(
                1
                for x in rule_matrix
                if x["observed_status"] == "out_of_scope_non_build"
            ),
            "rules_skipped_or_unselected": sum(
                1
                for x in rule_matrix
                if x["observed_status"]
                in ("skipped_network_gated", "not_selected_in_run")
            ),
            "suites_executed": sorted({r["suite"] for r in results}),
            "ecosystems_executed": sorted({r["ecosystem"] for r in results}),
            "policies_executed": sorted({r["execution_policy"] for r in results}),
            "rule_matrix": rule_matrix,
        },
        "by_ecosystem": dict(sorted(by_ecosystem.items())),
        "mismatches_and_failures": mismatches_and_failures,
        "candidate_promotions_blocked": candidate_promotions_blocked,
        "resource_bounds": {
            "max_scratch_mib": metadata["max_scratch_mib"],
            "peak_scratch_mib": round(peak_scratch_mib, 2),
            "total_wall_seconds": round(total_wall_s, 2),
        },
        "results": results,
        "skipped": skipped,
    }


def render_markdown_report(summary: dict[str, Any]) -> str:
    meta = summary["metadata"]
    counts = summary["counts"]
    at = summary["action_totals"]
    cov = summary["coverage_scope"]
    rb = summary["resource_bounds"]

    lines: list[str] = [
        "# Continuous Stock-Rule Reproducibility Certification",
        "",
        (
            f"> **Status:** `{summary['overall_status']}` on `{meta['platform']}` "
            f"(`{meta['machine']}`, sandbox posture `{meta['sandbox_posture']}`) "
            f"using `{meta['anneal_binary_rel']}` (`{meta.get('anneal_version') or 'unknown'}`)."
        ),
        "",
        (
            "Harness: [`scripts/rule-assurance/certify.py`](../../scripts/rule-assurance/certify.py) "
            "| Manifest: [`scripts/rule-assurance/certification.toml`](../../scripts/rule-assurance/certification.toml) "
            "| Offline tests: [`scripts/rule-assurance/test_certification.py`](../../scripts/rule-assurance/test_certification.py)"
        ),
        "",
        "## Governance & empirical scope",
        "",
        "- **No blanket trust:** Passing cold replicates provides empirical evidence scoped strictly to the measured Anneal binary, Nix toolchain manifest, host OS/architecture, execution policy, and perturbations (`independent_roots`, `independent_stores`, `cold_no_reuse`, `source_creation_order`, `source_mtimes`, `ambient_host_env`). It does not prove universal determinism across all inputs, hosts, or thread schedules.",
        "- **No automatic promotion:** Audited stock rules (`certification_mode = \"audit\"`) that diverge are explicitly reported as `uncertified_divergent` with `attested = 0`. If an audited rule later matches, the harness flags `candidate_match_requires_review` and refuses to auto-promote it without human review across Linux and macOS.",
        "- **No silent skipping:** Every one of Anneal's 20 built-in rules is enumerated below with its exact observed status; any network-gated or uncovered rule is called out explicitly.",
        "",
        "## Environment & measured binary",
        "",
        "| Component | Observed value |",
        "| --- | --- |",
        f"| Host | `{meta['platform']}` (`{meta['machine']}`, {meta['cpu_count']} CPUs) |",
        f"| Sandbox posture | `{meta['sandbox_posture']}` |",
        f"| Anneal binary | `{meta['anneal_binary_rel']}` (`{meta.get('anneal_version') or 'n/a'}`) |",
        f"| Anneal SHA-256 | `{meta.get('anneal_sha256') or 'n/a'}` |",
        f"| `anneal-rustc-wrapper` SHA-256 | `{meta.get('wrapper_sha256') or 'n/a'}` |",
        f"| Nix toolchain manifest | `{meta.get('toolchain_manifest_name') or 'n/a'}` (`{(meta.get('toolchain_manifest_sha256') or 'n/a')[:16]}…`) |",
        f"| Python | `{meta['python']}` |",
        f"| Scratch budget / peak | `{rb['max_scratch_mib']} MiB` cap / `{rb['peak_scratch_mib']:.2f} MiB` observed peak (cleaned on exit) |",
        f"| Total wall time | `{rb['total_wall_seconds']:.2f} s` |",
        "",
        "## Certification summary",
        "",
        "| Metric | Count |",
        "| --- | ---: |",
        f"| Trials executed (`check × policy`) | {counts['trials_executed']} |",
        f"| Empirical matches (`gate`) | {counts['empirical_match']} |",
        f"| Negative controls caught (`gate`) | {counts['negative_control_caught']} |",
        f"| Uncertified stock-rule divergences (`audit`) | {counts['uncertified_divergent']} |",
        f"| Candidate matches blocked for manual review (`audit`) | {counts['candidate_match_requires_review']} |",
        f"| Gate regressions (`fail`) | {counts['gate_failures']} |",
        f"| Infrastructure errors (`exit 2`) | {counts['infrastructure_errors']} |",
        f"| Checks skipped (`requires_network` without `--include-network`) | {counts['checks_skipped_network']} |",
        f"| Total actions observed across all trials | {at['total_actions']} ({at['matched']} matched, {at['conflicts']} conflicts, {at['key_drift']} key_drift, {at['failed']} failed) |",
        f"| Action eligibility | {at['eligible']} eligible ({at['attested']} attested), {at['ineligible']} ineligible, {at['recorded_conflicts']} recorded conflicts |",
        "",
        "## Explicit built-in rule coverage scope (20/20 rules accounted for)",
        "",
        "| Stock rule | Category | Declared scope | Observed status | Trials (match/div) | Ecosystems | Scope notes |",
        "| --- | --- | --- | --- | ---: | --- | --- |",
    ]
    for rm in cov["rule_matrix"]:
        ecos = ", ".join(rm["ecosystems"]) if rm["ecosystems"] else "—"
        trials_str = (
            f"{rm['trials_executed']} ({rm['trials_matched']}/{rm['trials_divergent']})"
            if rm["trials_executed"]
            else (
                f"0 (skipped:{rm['trials_skipped_network']})"
                if rm["trials_skipped_network"]
                else "0"
            )
        )
        lines.append(
            f"| `{rm['rule']}` | {rm['category']} | `{rm['declared_scope']}` | "
            f"**`{rm['observed_status']}`** | {trials_str} | {ecos} | {rm['note']} |"
        )

    lines.extend(
        [
            "",
            "## Fine-grained trial results",
            "",
            "| Check ID | Ecosystem | Mode | Policy / Flags | Target | Verdict | Actions (M/T) | Elig / Inelig | Attested | Conflicts / Drift | Wall |",
            "| --- | --- | --- | --- | --- | --- | ---: | ---: | ---: | ---: | ---: |",
        ]
    )
    for r in summary["results"]:
        asum = r["action_summary"]
        flags = r["execution_policy"]
        if r["exec_mode"] != "default":
            flags += f", {r['exec_mode']}"
        if r["debug_info"] != "default":
            flags += f", dbg={r['debug_info']}"
        lines.append(
            f"| `{r['id']}` | {r['ecosystem']} | `{r['certification_mode']}` | `{flags}` | "
            f"`{r['target']}` | `{r['verdict']}` | "
            f"{asum['matched']}/{asum['total_actions']} | "
            f"{asum['eligible']}/{asum['ineligible']} | "
            f"{asum['attested']} | "
            f"{asum['conflicts']}/{asum['key_drift']} | "
            f"{r['duration_ms'] / 1000:.2f}s |"
        )

    # Eligible vs ineligible breakdown
    lines.extend(
        [
            "",
            "## Ineligible action accounting",
            "",
            "Ineligible actions are still compared across replicates for DAG membership, keys, and output digests, but are excluded from validation evidence (`attested = false`) by design (`docs/cache-assurance.md`).",
            "",
            "| Ineligible category | Action observations | Explanation |",
            "| --- | ---: | --- |",
        ]
    )
    cat_desc = {
        "fixed_output_fetch": "Digest-pinned `FixedOutput` downloads (GitHub archives, crates.io, PyPI wheels, npm/pnpm tarballs); verified by cryptographic pin rather than cold-replicate attestation.",
        "state_owner_or_incremental": "Actions owning mutable/interleaved state (e.g., incremental `cargo_workspace build`) or phase-separated install state (`pnpm_workspace install`).",
        "non_cacheable_or_test_script": "Scripts without `deterministic = True` (e.g., `npm_workspace` / `pnpm_workspace` `typecheck` stamps) or test actions.",
        "other_ineligible": "Other actions ineligible under the active policy (e.g., empty output set or Hermit policy).",
    }
    if summary["ineligible_totals"]:
        for cat, cnt in summary["ineligible_totals"].items():
            lines.append(
                f"| `{cat}` | {cnt} | {cat_desc.get(cat, 'Ineligible under active policy.')} |"
            )
    else:
        lines.append("| *(none)* | 0 | All observed actions were eligible. |")

    # Mismatches, conflicts, and failures section
    lines.extend(["", "## Mismatches, conflicts & uncertified stock-rule findings", ""])
    findings = summary["mismatches_and_failures"]
    if not findings:
        lines.append("No uncertified divergences, gate regressions, or infrastructure errors observed in this run.")
    else:
        for idx, f in enumerate(findings, 1):
            asum = f["action_summary"]
            lines.append(
                f"### {idx}. `{f['id']}` (`{f['primary_rule']}`, policy=`{f['execution_policy']}`, exec_mode=`{f['exec_mode']}`, debug_info=`{f['debug_info']}`) — `{f['verdict']}`"
            )
            lines.append("")
            lines.append(
                f"- **Scope:** workspace `{f['workspace']}`, target `{f['target']}`, exit code `{f['exit_code']}`, "
                f"actions `{asum['matched']}/{asum['total_actions']}` matched, "
                f"`{asum['eligible']}` eligible / `{asum['ineligible']}` ineligible, "
                f"`{asum['attested']}` attested, `{asum['conflicts']}` conflict(s), "
                f"`{asum['key_drift']}` key drift(s), `{asum['recorded_conflicts']}` recorded conflict(s)."
            )
            if f.get("known_divergence_reason"):
                lines.append(f"- **Tracking note:** {f['known_divergence_reason']}")
            if f.get("cli_error"):
                lines.append(f"- **CLI error:** `{json.dumps(f['cli_error'], sort_keys=True)}`")
            elif f.get("diagnostic") and not f.get("mismatches_and_failures"):
                lines.append(f"- **Diagnostic:** `{f['diagnostic']}`")
            for act in f.get("mismatches_and_failures") or []:
                changed = ", ".join(f"`{p}`" for p in act.get("changed_paths") or []) or "*(none)*"
                lines.append(
                    f"  - Action `{act['name']}`: status=`{act['status']}`, "
                    f"eligible=`{act['eligible']}`, conflict_recorded=`{act['conflict_recorded']}`, "
                    f"changed_paths={changed}. Reason: {act.get('reason') or 'n/a'}"
                )
            lines.append("")

    if summary["candidate_promotions_blocked"]:
        lines.extend(["## Candidate matches blocked (no automatic promotion)", ""])
        for c in summary["candidate_promotions_blocked"]:
            lines.append(
                f"- `{c['id']}` (`{c['primary_rule']}`, `{c['target']}`, `{c['execution_policy']}`): {c['note']}"
            )
        lines.append("")

    if summary["skipped"]:
        lines.extend(
            [
                "## Skipped network-gated checks",
                "",
                f"{len(summary['skipped'])} check(s) required `--include-network` and were explicitly recorded as skipped (not silently omitted):",
                "",
            ]
        )
        for s in summary["skipped"]:
            lines.append(
                f"- `{s['id']}` [{s['suite']}/{s['ecosystem']}] `{s['primary_rule']}` `{s['workspace']}` `{s['target']}`"
            )
        lines.append("")

    lines.extend(
        [
            "## Pinned upstream provenance",
            "",
            "| Upstream repo | Commit SHA (`rev`) | Archive SHA-256 | Used by check IDs |",
            "| --- | --- | --- | --- |",
        ]
    )
    pins_map: dict[tuple[str, str, str], list[str]] = {}
    for r in summary["results"]:
        pin = r.get("upstream_pin")
        if pin:
            key = (pin["repo"], pin["rev"], pin["sha256"])
            pins_map.setdefault(key, [])
            if r["id"] not in pins_map[key]:
                pins_map[key].append(r["id"])
    if pins_map:
        for (repo, rev, sha), ids in sorted(pins_map.items()):
            lines.append(
                f"| `{repo}` | `{rev}` | `{sha}` | {', '.join(f'`{i}`' for i in ids)} |"
            )
    else:
        lines.append("| *(offline-only run)* | — | — | — |")

    lines.extend(
        [
            "",
            "## Reproduce",
            "",
            "```sh",
            "# 1. Offline unit tests and static manifest/corpus-pin validation",
            "nix develop --command python3 -B -m unittest discover -s scripts/rule-assurance -p 'test_*.py' -v",
            "nix develop --command python3 -B scripts/rule-assurance/certify.py --validate-only",
            "",
            "# 2. Offline stock-rule + third-party certification (zero network)",
            "nix develop --command python3 -B scripts/rule-assurance/certify.py --anneal target/assurance/anneal",
            "",
            "# 3. Full continuous certification including all 9 digest-pinned upstreams",
            "nix develop --command python3 -B scripts/rule-assurance/certify.py \\",
            "  --anneal target/assurance/anneal \\",
            "  --include-network \\",
            "  --jsonl docs/benchmarks/certification.jsonl \\",
            "  --summary-json docs/benchmarks/certification-summary.json \\",
            "  --report-md docs/benchmarks/certification.md",
            "```",
            "",
        ]
    )
    return "\n".join(lines)


def format_console_summary(summary: dict[str, Any]) -> str:
    counts = summary["counts"]
    at = summary["action_totals"]
    rb = summary["resource_bounds"]
    lines = [
        f"Anneal Continuous Stock-Rule Certification — {summary['manifest_name']} (v{summary['certification_version']})",
        f"Status: {summary['overall_status'].upper()} (exit={summary['exit_code']}) | Platform: {summary['metadata']['system']}/{summary['metadata']['machine']} | Scratch peak: {rb['peak_scratch_mib']:.2f}/{rb['max_scratch_mib']} MiB",
        (
            f"Trials: {counts['trials_executed']} total | "
            f"match={counts['empirical_match']} neg_ctrl={counts['negative_control_caught']} "
            f"audit_div={counts['uncertified_divergent']} review_blocked={counts['candidate_match_requires_review']} "
            f"gate_fail={counts['gate_failures']} infra={counts['infrastructure_errors']} "
            f"skipped_net={counts['checks_skipped_network']}"
        ),
        (
            f"Actions: {at['matched']}/{at['total_actions']} matched | "
            f"eligible={at['eligible']} (attested={at['attested']}) ineligible={at['ineligible']} | "
            f"conflicts={at['conflicts']} key_drift={at['key_drift']} recorded_conflicts={at['recorded_conflicts']}"
        ),
    ]
    if summary["results"]:
        lines.append("")
        hdr = ("ID", "RULE", "POLICY", "MODE", "VERDICT", "M/T", "ELIG/INEL", "ATT", "MS")
        rows = [
            (
                r["id"],
                r["primary_rule"],
                r["execution_policy"],
                r["certification_mode"],
                r["verdict"],
                f"{r['action_summary']['matched']}/{r['action_summary']['total_actions']}",
                f"{r['action_summary']['eligible']}/{r['action_summary']['ineligible']}",
                str(r["action_summary"]["attested"]),
                f"{r['duration_ms']:.0f}",
            )
            for r in summary["results"]
        ]
        widths = [
            max(len(hdr[i]), *(len(row[i]) for row in rows)) for i in range(len(hdr))
        ]
        fmt = "  ".join(f"{{:<{w}}}" for w in widths)
        lines.append(fmt.format(*hdr))
        lines.append(fmt.format(*("-" * w for w in widths)))
        for row in rows:
            lines.append(fmt.format(*row))
    return "\n".join(lines) + "\n"


def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description=(
            "Continuous stock-rule reproducibility certification harness driving "
            "`anneal reproducibility check` across offline workspaces and digest-pinned "
            "real upstream corpus fixtures."
        )
    )
    parser.add_argument(
        "--manifest",
        type=Path,
        default=DEFAULT_CERTIFICATION_MANIFEST,
        help="Path to certification manifest TOML.",
    )
    parser.add_argument(
        "--anneal",
        default=None,
        help="Path to `anneal` binary (defaults to $ANNEAL_BIN or `anneal` on PATH).",
    )
    parser.add_argument(
        "--policy",
        action="append",
        choices=VALID_POLICIES,
        default=None,
        help="Override execution policy list (repeatable, e.g. --policy standard --policy normalized).",
    )
    parser.add_argument(
        "--replicates",
        type=int,
        default=None,
        help="Override replicate count (2..=16).",
    )
    parser.add_argument(
        "--suite",
        action="append",
        default=None,
        help="Filter by suite name (repeatable or comma-separated).",
    )
    parser.add_argument(
        "--ecosystem",
        action="append",
        default=None,
        help="Filter by ecosystem (repeatable or comma-separated).",
    )
    parser.add_argument(
        "--rule",
        action="append",
        default=None,
        help="Filter by stock rule kind (repeatable or comma-separated).",
    )
    parser.add_argument(
        "--only",
        action="append",
        default=None,
        help="Filter by specific check ID(s) (repeatable or comma-separated).",
    )
    parser.add_argument(
        "--tag",
        action="append",
        default=None,
        help="Filter by tag (repeatable or comma-separated).",
    )
    parser.add_argument(
        "--include-network",
        action="store_true",
        help="Include digest-pinned upstream checks (requires network on uncached fetches).",
    )
    parser.add_argument(
        "--require-enforced",
        action="store_true",
        help="Forward `--require-enforced` to `anneal` (mandatory on Linux CI).",
    )
    parser.add_argument(
        "--fail-on-any-divergence",
        action="store_true",
        help="Exit 1 even on audited known-divergent stock rules.",
    )
    parser.add_argument(
        "--isolate-static",
        action="store_true",
        help="Copy static workspaces into scratch before running (useful on read-only mounts).",
    )
    parser.add_argument(
        "--scratch-dir",
        type=Path,
        default=DEFAULT_SCRATCH_DIR,
        help="Parent directory for temporary staged workspaces (cleaned up on exit).",
    )
    parser.add_argument(
        "--max-scratch-mib",
        type=int,
        default=None,
        help=f"Scratch disk cap in MiB (hard cap <= {HARD_SCRATCH_CAP_MIB} MiB).",
    )
    parser.add_argument(
        "--timeout",
        type=int,
        default=None,
        help="Per-check timeout override in seconds.",
    )
    parser.add_argument(
        "--jsonl",
        type=Path,
        default=None,
        help="Write sanitized JSONL (metadata + per-trial records + summary).",
    )
    parser.add_argument(
        "--summary-json",
        type=Path,
        default=None,
        help="Write sanitized certification summary JSON.",
    )
    parser.add_argument(
        "--report-md",
        type=Path,
        default=None,
        help="Write sanitized Markdown certification report.",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        dest="emit_json",
        help="Emit summary JSON to stdout.",
    )
    parser.add_argument(
        "--validate-only",
        action="store_true",
        help="Validate certification manifest, static BUILD targets, and corpus pins offline.",
    )
    parser.add_argument(
        "--list",
        action="store_true",
        dest="list_checks",
        help="List all declared certification checks and exit.",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)

    if args.replicates is not None and not (2 <= args.replicates <= 16):
        print("error: --replicates must be between 2 and 16", file=sys.stderr)
        return EXIT_INFRA
    if args.timeout is not None and args.timeout < 1:
        print("error: --timeout must be >= 1", file=sys.stderr)
        return EXIT_INFRA

    try:
        manifest = load_and_validate_certification(args.manifest, repo_root=REPO_ROOT)
    except ManifestValidationError as exc:
        print(f"certification manifest error: {exc}", file=sys.stderr)
        return EXIT_INFRA

    max_scratch_mib = (
        args.max_scratch_mib
        if args.max_scratch_mib is not None
        else manifest.default_max_scratch_mib
    )
    if max_scratch_mib < 64 or max_scratch_mib > HARD_SCRATCH_CAP_MIB:
        print(
            f"error: --max-scratch-mib must be between 64 and {HARD_SCRATCH_CAP_MIB}",
            file=sys.stderr,
        )
        return EXIT_INFRA

    if args.validate_only:
        payload = {
            "report_version": CERTIFICATION_REPORT_VERSION,
            "certification_version": manifest.certification_version,
            "manifest_name": manifest.name,
            "valid": True,
            "check_count": len(manifest.checks),
            "builtin_rules_inventoried": len(manifest.rule_inventory),
            "suites": sorted({c.suite for c in manifest.checks}),
            "ecosystems": sorted({c.ecosystem for c in manifest.checks}),
            "upstream_repos": sorted(
                {
                    c.upstream_pin.repo
                    for c in manifest.checks
                    if c.upstream_pin is not None
                }
                | {
                    c.corpus_fixture.repo
                    for c in manifest.checks
                    if c.corpus_fixture is not None
                }
            ),
        }
        if args.emit_json:
            print(json.dumps(payload, indent=2, sort_keys=True))
        else:
            print(
                f"OK: {manifest.name} (v{manifest.certification_version}) validated "
                f"{payload['check_count']} checks across {len(payload['upstream_repos'])} "
                f"pinned upstreams and {payload['builtin_rules_inventoried']} inventoried rules."
            )
        return EXIT_PASS

    if args.list_checks:
        items = [
            {
                "id": c.id,
                "suite": c.suite,
                "ecosystem": c.ecosystem,
                "primary_rule": c.primary_rule,
                "stock_rules": list(c.stock_rules),
                "workspace_kind": c.workspace_kind,
                "workspace": c.workspace_rel,
                "target": c.target,
                "certification_mode": c.certification_mode,
                "requires_network": c.requires_network,
                "policies": list(c.policies),
            }
            for c in manifest.checks
        ]
        if args.emit_json:
            print(json.dumps({"manifest_name": manifest.name, "checks": items}, indent=2))
        else:
            for idx, it in enumerate(items, 1):
                net = "net" if it["requires_network"] else "off"
                print(
                    f"{idx:2d}. {it['id']:42s} [{it['suite']:17s}] [{it['certification_mode']:5s}] "
                    f"[{net}] {it['primary_rule']:17s} {it['target']}"
                )
        return EXIT_PASS

    to_run, skipped, filter_errors = select_certification_checks(
        manifest,
        suites=_split_csv(args.suite),
        ecosystems=_split_csv(args.ecosystem),
        rules=_split_csv(args.rule),
        only_ids=_split_csv(args.only),
        tags=_split_csv(args.tag),
        include_network=args.include_network,
    )
    if filter_errors:
        for err in filter_errors:
            print(f"error: {err}", file=sys.stderr)
        return EXIT_INFRA

    if not to_run:
        if skipped:
            print(
                f"error: no runnable checks without --include-network ({len(skipped)} network-gated check(s) skipped)",
                file=sys.stderr,
            )
        else:
            print("error: no certification checks matched filters", file=sys.stderr)
        return EXIT_INFRA

    anneal_bin = resolve_anneal_binary(args.anneal)
    if anneal_bin is None:
        print(
            "error: could not resolve `anneal` binary (pass --anneal PATH, set $ANNEAL_BIN, or put `anneal` on PATH)",
            file=sys.stderr,
        )
        return EXIT_INFRA

    policies_override = tuple(dict.fromkeys(args.policy)) if args.policy else None
    metadata = build_metadata_record(
        manifest,
        anneal_bin=anneal_bin,
        repo_root=REPO_ROOT,
        require_enforced=args.require_enforced,
        replicates_override=args.replicates,
        policies_override=policies_override,
        max_scratch_mib=max_scratch_mib,
        fail_on_any_divergence=args.fail_on_any_divergence,
    )

    args.scratch_dir.mkdir(parents=True, exist_ok=True)
    run_scratch = Path(
        tempfile.mkdtemp(prefix="cert-run-", dir=args.scratch_dir.resolve())
    )
    tarball_cache = run_scratch / "tarballs"
    readonly_obj_dirs = _candidate_readonly_object_dirs()

    results: list[dict[str, Any]] = []
    peak_scratch_bytes = 0
    started_all = time.monotonic()

    # Group checks by shared fixture so multi-target projects stage once, then purge immediately.
    groups: list[tuple[tuple[Any, ...], list[CertificationCheckSpec]]] = []
    group_map: dict[tuple[Any, ...], list[CertificationCheckSpec]] = {}
    for spec in to_run:
        key = spec.fixture_group_key()
        if key not in group_map:
            group_map[key] = []
            groups.append((key, group_map[key]))
        group_map[key].append(spec)

    if args.jsonl:
        args.jsonl.parent.mkdir(parents=True, exist_ok=True)
        with args.jsonl.open("w", encoding="utf-8") as fh:
            fh.write(json.dumps(metadata, sort_keys=True) + "\n")

    try:
        for g_idx, (_, group_specs) in enumerate(groups, 1):
            first = group_specs[0]
            ws_scratch = run_scratch / f"ws-{g_idx}"
            staging_error: str | None = None
            work_dir: Path | None = None
            store_dir_arg = "local"

            # Enforce scratch cap before staging next project.
            cur_bytes = dir_size_bytes(run_scratch)
            peak_scratch_bytes = max(peak_scratch_bytes, cur_bytes)
            if cur_bytes > max_scratch_mib * 1024 * 1024:
                staging_error = (
                    f"scratch budget exceeded before staging ({cur_bytes / (1024 * 1024):.1f} MiB "
                    f"> {max_scratch_mib} MiB cap)"
                )
            else:
                try:
                    if first.workspace_kind == "corpus_fixture":
                        assert first.corpus_fixture is not None
                        stage_corpus_workspace(
                            first.corpus_fixture,
                            repo_root=REPO_ROOT,
                            dest=ws_scratch,
                            tarball_cache_dir=tarball_cache,
                            readonly_object_dirs=readonly_obj_dirs,
                        )
                        work_dir = ws_scratch
                        store_dir_arg = "local"
                    else:
                        assert first.workspace is not None
                        needs_copy = args.isolate_static or not os.access(
                            first.workspace, os.W_OK
                        )
                        if needs_copy:
                            stage_static_workspace_copy(first.workspace, ws_scratch)
                            work_dir = ws_scratch
                            store_dir_arg = "local"
                        else:
                            work_dir = first.workspace
                            static_store = run_scratch / f"store-{g_idx}"
                            static_store.mkdir(parents=True, exist_ok=True)
                            store_dir_arg = str(static_store)
                except Exception as exc:  # noqa: BLE001
                    staging_error = f"workspace staging failed: {exc}"

            try:
                for spec in group_specs:
                    run_policies = (
                        policies_override if policies_override is not None else spec.policies
                    )
                    replicates = (
                        args.replicates if args.replicates is not None else spec.replicates
                    )
                    timeout = (
                        args.timeout
                        if args.timeout is not None
                        else spec.timeout_seconds
                    )
                    for policy in run_policies:
                        if staging_error is not None or work_dir is None:
                            row = make_staging_error_trial(
                                spec,
                                policy=policy,
                                replicates=replicates,
                                require_enforced=args.require_enforced,
                                diagnostic=staging_error or "missing workspace",
                                repo_root=REPO_ROOT,
                                scratch_root=run_scratch,
                            )
                        else:
                            row = run_single_policy_check(
                                spec,
                                work_dir=work_dir,
                                anneal_bin=anneal_bin,
                                policy=policy,
                                replicates=replicates,
                                store_dir=store_dir_arg,
                                require_enforced=args.require_enforced,
                                timeout_seconds=timeout,
                                repo_root=REPO_ROOT,
                                scratch_root=run_scratch,
                            )
                        results.append(row)
                        if args.jsonl:
                            with args.jsonl.open("a", encoding="utf-8") as fh:
                                fh.write(json.dumps(row, sort_keys=True) + "\n")
                        cur_bytes = dir_size_bytes(run_scratch)
                        peak_scratch_bytes = max(peak_scratch_bytes, cur_bytes)
                        if not args.emit_json:
                            asum = row["action_summary"]
                            print(
                                f"[{len(results)}] {row['id']} ({policy}) -> {row['verdict']} "
                                f"[matched={asum['matched']}/{asum['total_actions']} "
                                f"elig={asum['eligible']} att={asum['attested']} "
                                f"conf={asum['conflicts']} drift={asum['key_drift']}] "
                                f"in {row['duration_ms'] / 1000:.2f}s",
                                flush=True,
                            )
            finally:
                # Immediately purge per-group workspace & store to keep peak temp disk low.
                shutil.rmtree(ws_scratch, ignore_errors=True)
                shutil.rmtree(run_scratch / f"store-{g_idx}", ignore_errors=True)
                shutil.rmtree(run_scratch / "tmp", ignore_errors=True)
    finally:
        shutil.rmtree(run_scratch, ignore_errors=True)
        try:
            if args.scratch_dir.is_dir() and not any(args.scratch_dir.iterdir()):
                args.scratch_dir.rmdir()
        except OSError:
            pass

    total_wall_s = time.monotonic() - started_all
    summary = build_certification_summary(
        manifest,
        metadata,
        results,
        skipped,
        peak_scratch_mib=peak_scratch_bytes / (1024 * 1024),
        total_wall_s=total_wall_s,
        fail_on_any_divergence=args.fail_on_any_divergence,
    )
    summary = sanitize_obj(summary, repo_root=REPO_ROOT, scratch_root=run_scratch)

    if args.jsonl:
        with args.jsonl.open("a", encoding="utf-8") as fh:
            # Write compact summary record (without duplicating full results list).
            summary_tail = {k: v for k, v in summary.items() if k != "results"}
            fh.write(json.dumps(summary_tail, sort_keys=True) + "\n")

    if args.summary_json:
        args.summary_json.parent.mkdir(parents=True, exist_ok=True)
        args.summary_json.write_text(
            json.dumps(summary, indent=2, sort_keys=True) + "\n", encoding="utf-8"
        )

    if args.report_md:
        args.report_md.parent.mkdir(parents=True, exist_ok=True)
        args.report_md.write_text(render_markdown_report(summary), encoding="utf-8")

    if args.emit_json:
        print(json.dumps(summary, indent=2, sort_keys=True))
    else:
        sys.stdout.write("\n" + format_console_summary(summary))

    return int(summary["exit_code"])


if __name__ == "__main__":
    raise SystemExit(main())
