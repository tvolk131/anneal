#!/usr/bin/env python3
"""Reusable additive adoption overlay loader, applicator, and independent verifier.

This module intentionally uses only the Python standard library so both the
opt-in replay runner (`replay.py`) and the fast offline test suite
(`test_verification.py`) work without external dependencies or network access.
"""

from __future__ import annotations

import json
import os
import re
import sys
import tomllib
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[2]
sys.path.append(str(REPO_ROOT / "scripts"))
from bench_common.corpus import dir_size_bytes
from bench_common.host import sha256_file

SCRIPT_DIR = Path(__file__).resolve().parent
FIXTURES_DIR = SCRIPT_DIR / "fixtures"
OVERLAYS_DIR = FIXTURES_DIR / "overlays"
MANIFEST_PATH = FIXTURES_DIR / "manifest.toml"

VALID_CLASSIFICATIONS = frozenset(
    {
        "real_upstream_check",
        "focused_new_behavioral_test",
        "unsupported",
        "unexecuted",
    }
)

# Forbidden shortcut patterns that must never appear in overlay BUILD/test/config files.
FORBIDDEN_SHORTCUT_PATTERNS: tuple[tuple[str, re.Pattern[str]], ...] = (
    ("blanket_strict_flag", re.compile(r"(?<![\w-])--strict(?![\w-])")),
    ("mutation_marker_grep", re.compile(r"BROKEN_STANDALONE_CRATE|BROKEN_C_SYNTAX|WidgetModel_BROKEN|broken_feature_code|injected password verification bypass")),
)


def load_manifest(path: Path = MANIFEST_PATH) -> dict[str, Any]:
    data = tomllib.loads(path.read_text(encoding="utf-8"))
    if data.get("version") != 1:
        raise ValueError(f"Unsupported manifest version: {data.get('version')}")
    return data


def sanitize_text(val: str, extra_roots: list[Path] | None = None) -> str:
    out = val
    for root in extra_roots or []:
        r_str = str(root.resolve())
        if r_str and r_str != "/":
            out = out.replace(r_str, "<scratch>")
    repo_str = str(REPO_ROOT.resolve())
    if repo_str and repo_str != "/":
        out = out.replace(repo_str, "<repo>")
    home = str(Path.home())
    if home and home != "/":
        # A clipped path such as ers/root/… still needs full redaction
        # when HOME is /root. Only substitute a complete home prefix here.
        out = re.sub(r"(?<![\w./-])" + re.escape(home) + r"(?![\w.-])", "<home>", out)
    user = os.environ.get("USER") or Path.home().name
    if user and len(user) >= 3:
        out = out.replace(f"/Users/{user}", "<home>")
        out = out.replace(f"/home/{user}", "<home>")
        # Also scrub truncated leading path fragments (e.g. `ers/<user>/...` when
        # Anneal trims the start of long tool stdout).
        out = re.sub(
            r"[A-Za-z0-9_./-]*" + re.escape(user) + r"/[^\s\"']*",
            "<sanitized-path>",
            out,
        )
        out = out.replace(user, "<user>")
    return out


def sanitize_obj(obj: Any, extra_roots: list[Path] | None = None) -> Any:
    if isinstance(obj, str):
        return sanitize_text(obj, extra_roots=extra_roots)
    if isinstance(obj, list):
        return [sanitize_obj(v, extra_roots=extra_roots) for v in obj]
    if isinstance(obj, dict):
        return {k: sanitize_obj(v, extra_roots=extra_roots) for k, v in obj.items()}
    return obj


def _unescape_anchor(anchor: str) -> str:
    return anchor.replace("\\n", "\n")


def apply_overlay(
    repo_id: str,
    checkout_dir: Path,
    manifest: dict[str, Any] | None = None,
    overlays_dir: Path = OVERLAYS_DIR,
) -> list[str]:
    """Apply a reusable additive adoption overlay to `checkout_dir`.

    Returns the list of workspace-relative paths created or updated.
    """
    m = manifest if manifest is not None else load_manifest()
    overlay = m["overlays"].get(repo_id)
    if overlay is None:
        raise KeyError(f"Unknown overlay repo_id: {repo_id}")

    touched: list[str] = []
    for op in overlay["ops"]:
        kind = op["kind"]
        dest_rel = op["dest"]
        src_path = overlays_dir / op["src"]
        if not src_path.is_file():
            raise FileNotFoundError(f"Missing overlay fixture file: {src_path}")
        content = src_path.read_text(encoding="utf-8")
        dest_path = checkout_dir / dest_rel
        # Prevent path traversal outside checkout_dir
        dest_resolved = dest_path.resolve()
        checkout_resolved = checkout_dir.resolve()
        if checkout_resolved not in dest_resolved.parents and dest_resolved != checkout_resolved:
            raise ValueError(f"Overlay destination escapes checkout: {dest_rel}")

        if kind == "write":
            dest_path.parent.mkdir(parents=True, exist_ok=True)
            dest_path.write_text(content, encoding="utf-8")
        elif kind == "append":
            if not dest_path.is_file():
                raise FileNotFoundError(f"Cannot append to missing file: {dest_path}")
            existing = dest_path.read_text(encoding="utf-8")
            if content.strip() not in existing:
                sep = "" if existing.endswith("\n") else "\n"
                dest_path.write_text(existing + sep + content, encoding="utf-8")
        elif kind == "insert_before":
            if not dest_path.is_file():
                raise FileNotFoundError(f"Cannot insert into missing file: {dest_path}")
            existing = dest_path.read_text(encoding="utf-8")
            anchor = _unescape_anchor(op["anchor"])
            if anchor not in existing:
                raise ValueError(f"Anchor not found in {dest_rel} for overlay {repo_id}")
            if content.strip() not in existing:
                dest_path.write_text(existing.replace(anchor, content + anchor, 1), encoding="utf-8")
        else:
            raise ValueError(f"Unsupported overlay op kind: {kind}")

        touched.append(dest_rel)
    return touched


def validate_lockfile_hashes(lockfile_path: Path) -> dict[str, Any]:
    """Verify every external dependency in a Cargo.lock, uv.lock, or package-lock.json is hash-pinned."""
    name = lockfile_path.name
    if name == "Cargo.lock":
        doc = tomllib.loads(lockfile_path.read_text(encoding="utf-8"))
        pkgs = doc.get("package") or []
        external = [p for p in pkgs if "source" in p]
        missing = [p["name"] for p in external if not re.fullmatch(r"[0-9a-f]{64}", str(p.get("checksum", "")))]
        return {
            "kind": "cargo",
            "total_packages": len(pkgs),
            "external_packages": len(external),
            "missing_hashes": missing,
            "sha256": sha256_file(lockfile_path),
        }
    if name == "uv.lock":
        doc = tomllib.loads(lockfile_path.read_text(encoding="utf-8"))
        pkgs = doc.get("package") or []
        external = [p for p in pkgs if (p.get("source") or {}).get("registry")]
        missing = []
        for p in external:
            wheels = p.get("wheels") or []
            sdist = p.get("sdist")
            hashes = [w.get("hash", "") for w in wheels]
            if isinstance(sdist, dict) and sdist.get("hash"):
                hashes.append(sdist["hash"])
            if not hashes or not all(str(h).startswith("sha256:") for h in hashes):
                missing.append(p["name"])
        return {
            "kind": "uv",
            "total_packages": len(pkgs),
            "external_packages": len(external),
            "missing_hashes": missing,
            "sha256": sha256_file(lockfile_path),
        }
    if name == "package-lock.json":
        doc = json.loads(lockfile_path.read_text(encoding="utf-8"))
        if doc.get("lockfileVersion") not in (2, 3):
            raise ValueError(f"Unsupported npm lockfileVersion: {doc.get('lockfileVersion')}")
        pkgs = {k: v for k, v in (doc.get("packages") or {}).items() if k}
        missing = [
            k for k, v in pkgs.items()
            if not str(v.get("integrity", "")).startswith("sha512-")
        ]
        return {
            "kind": "npm",
            "total_packages": len(pkgs),
            "external_packages": len(pkgs),
            "missing_hashes": missing,
            "sha256": sha256_file(lockfile_path),
        }
    raise ValueError(f"Unrecognized lockfile format: {lockfile_path}")


def audit_overlays_no_shortcuts(
    manifest: dict[str, Any] | None = None,
    overlays_dir: Path = OVERLAYS_DIR,
) -> list[str]:
    """Return a list of violation messages if any overlay fixture uses forbidden shortcuts."""
    m = manifest if manifest is not None else load_manifest()
    violations: list[str] = []
    for repo_id, overlay in m["overlays"].items():
        lock_set = set(overlay.get("lockfiles") or [])
        for op in overlay["ops"]:
            src_rel = op["src"]
            if src_rel in lock_set:
                continue
            text = (overlays_dir / src_rel).read_text(encoding="utf-8")
            for label, pat in FORBIDDEN_SHORTCUT_PATTERNS:
                if pat.search(text):
                    violations.append(f"{repo_id}/{src_rel}: matched forbidden pattern {label}")
    return violations


def _actions_by_name(doc: dict[str, Any]) -> dict[str, dict[str, Any]]:
    return {a["action"]: a for a in (doc.get("actions") or []) if isinstance(a, dict) and "action" in a}


def assert_clean_run(
    exit_code: int,
    doc: dict[str, Any],
    trial: dict[str, Any],
    phase: str,
) -> list[str]:
    """Independently assert that a clean baseline or repaired Anneal run passed cleanly.

    Returns a list of assertion error messages (empty list means all assertions passed).
    """
    errors: list[str] = []
    if exit_code != 0:
        errors.append(f"{phase}: expected exit 0, got {exit_code}")
    if doc.get("ok") is not True:
        errors.append(f"{phase}: expected ok=True, got {doc.get('ok')!r}")
    if doc.get("complete") is not True:
        errors.append(f"{phase}: expected complete=True, got {doc.get('complete')!r}")
    if doc.get("blockers"):
        errors.append(f"{phase}: unexpected policy blockers present: {doc.get('blockers')}")

    by_name = _actions_by_name(doc)
    for req in trial.get("baseline_actions") or []:
        act_name = req["action"]
        min_cases = int(req.get("min_cases", 0))
        act = by_name.get(act_name)
        if act is None:
            errors.append(f"{phase}: required action missing: {act_name}")
            continue
        if act.get("code") != "ok":
            errors.append(f"{phase}: required action {act_name} had code={act.get('code')!r}")
        cases = act.get("cases") or {}
        if min_cases > 0:
            total = int(cases.get("total", 0))
            failed = int(cases.get("failed", 0))
            if total < min_cases:
                errors.append(f"{phase}: {act_name} ran {total} cases, expected >= {min_cases}")
            if failed != 0:
                errors.append(f"{phase}: {act_name} had {failed} failed cases")
    return errors


def assert_injected_failure(
    exit_code: int,
    doc: dict[str, Any],
    trial: dict[str, Any],
) -> list[str]:
    """Independently assert that an injected regression failed via real executable checks.

    Verifies:
      - exit == 1 and ok is False
      - zero blanket `--strict` policy blockers
      - every required action actually failed with an allowed failure code
      - real compiler / linter / test diagnostics cite the mutated file and expected patterns
      - expected failed test case names appeared (when applicable)
      - expected unaffected actions remained passing (when applicable)
    """
    errors: list[str] = []
    if exit_code != 1:
        errors.append(f"injected: expected exit 1, got {exit_code}")
    if doc.get("ok") is not False:
        errors.append(f"injected: expected ok=False, got {doc.get('ok')!r}")
    if doc.get("blockers"):
        errors.append(f"injected: must fail via real checks, not policy blockers: {doc.get('blockers')}")

    by_name = _actions_by_name(doc)
    allowed_codes = set(trial.get("required_failure_codes") or ["action_failed", "test_failed"])

    failed_actions: list[dict[str, Any]] = []
    for req_act in trial.get("required_failed_actions") or []:
        act = by_name.get(req_act)
        if act is None:
            errors.append(f"injected: expected failing action missing from output: {req_act}")
            continue
        if act.get("code") not in allowed_codes:
            errors.append(
                f"injected: expected {req_act} code in {sorted(allowed_codes)}, got {act.get('code')!r}"
            )
        else:
            failed_actions.append(act)

    # Aggregate structured diagnostics, failed case names, and messages across failed actions
    combined_text_parts: list[str] = []
    combined_files: set[str] = set()
    observed_failed_cases: set[str] = set()

    for act in failed_actions:
        if act.get("message"):
            combined_text_parts.append(str(act["message"]))
        loc = act.get("location") or {}
        for k in ("file", "workspace_file"):
            if loc.get(k):
                combined_files.add(str(loc[k]))
        for d in act.get("diagnostics") or []:
            if d.get("code"):
                combined_text_parts.append(str(d["code"]))
            if d.get("message"):
                combined_text_parts.append(str(d["message"]))
            dloc = d.get("location") or {}
            for k in ("file", "workspace_file"):
                if dloc.get(k):
                    combined_files.add(str(dloc[k]))
        for fc in act.get("failed_cases") or []:
            if fc.get("name"):
                observed_failed_cases.add(str(fc["name"]))
                combined_text_parts.append(str(fc["name"]))

    combined_text = "\n".join(combined_text_parts)

    for req_file in trial.get("required_diagnostic_files") or []:
        in_structured = any(req_file in f for f in combined_files)
        in_message = req_file in combined_text
        if not (in_structured or in_message):
            errors.append(
                f"injected: diagnostic file {req_file!r} not found in failed action diagnostics/messages"
            )

    for pat in trial.get("required_diagnostic_patterns") or []:
        if pat not in combined_text:
            errors.append(f"injected: expected diagnostic pattern {pat!r} not found in failure output")

    for req_case in trial.get("required_failed_cases") or []:
        if req_case not in observed_failed_cases:
            errors.append(
                f"injected: expected failed test case {req_case!r} not in {sorted(observed_failed_cases)}"
            )

    for ok_act in trial.get("expected_passing_actions") or []:
        act = by_name.get(ok_act)
        if act is None:
            errors.append(f"injected: expected unaffected passing action missing: {ok_act}")
        elif act.get("code") != "ok":
            errors.append(f"injected: expected {ok_act} to remain ok, got {act.get('code')!r}")

    return errors


def summarize_actions(doc: dict[str, Any], max_message_chars: int = 600) -> list[dict[str, Any]]:
    """Compact sanitized summary of Anneal verify actions for JSON evidence."""
    out: list[dict[str, Any]] = []
    for a in doc.get("actions") or []:
        if not isinstance(a, dict):
            continue
        item: dict[str, Any] = {
            "action": a.get("action"),
            "code": a.get("code"),
            "exit": a.get("exit"),
            "test_exit": a.get("test_exit"),
            "cache": a.get("cache"),
        }
        if a.get("cases") is not None:
            item["cases"] = a["cases"]
        if a.get("code") != "ok":
            item["failed_cases"] = [fc.get("name") for fc in (a.get("failed_cases") or []) if fc.get("name")]
            item["diagnostics"] = [
                {
                    "code": d.get("code"),
                    "message": d.get("message"),
                    "file": (d.get("location") or {}).get("workspace_file") or (d.get("location") or {}).get("file"),
                    "line": (d.get("location") or {}).get("line"),
                }
                for d in (a.get("diagnostics") or [])[:8]
            ]
            msg = str(a.get("message") or "")
            if len(msg) > max_message_chars:
                msg = msg[:max_message_chars] + "... [truncated]"
            item["message_excerpt"] = msg
        out.append(item)
    return out
