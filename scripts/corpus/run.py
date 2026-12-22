#!/usr/bin/env python3
"""Runnable deep acceptance corpus harness for Anneal.

Executes declarative `anneal scenario` manifests from
`scripts/fixtures/corpus/catalog.toml` against digest-pinned upstream
repositories using an existing frozen `anneal` binary and sibling
`anneal-rustc-wrapper`.

Runs scenarios serially with an isolated per-scenario temporary directory
(purged immediately after each scenario) to keep peak disk usage modest.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time
import tomllib
from dataclasses import dataclass
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[2]
DEFAULT_CATALOG = REPO_ROOT / "scripts" / "fixtures" / "corpus" / "catalog.toml"
DEFAULT_SOURCES_BUILD = (
    REPO_ROOT / "scripts" / "fixtures" / "corpus" / "sources" / "BUILD.anneal"
)
WAVE_CATALOG = REPO_ROOT / "scripts" / "fixtures" / "corpus" / "wave" / "catalog.toml"
WAVE_SOURCES_BUILD = (
    REPO_ROOT / "scripts" / "fixtures" / "corpus" / "wave" / "sources" / "BUILD.anneal"
)
DEFAULT_ANNEAL = REPO_ROOT / "target" / "debug" / "anneal"
DEFAULT_SCRATCH = REPO_ROOT / "target" / "corpus" / "run-tmp"
DEFAULT_MAX_SCRATCH_MIB = 1536

HEX40_RE = re.compile(r"^[0-9a-f]{40}$")
HEX64_RE = re.compile(r"^[0-9a-f]{64}$")
GITHUB_REPO_BLOCK_RE = re.compile(
    r"github_repository\s*\((.*?)\)", re.DOTALL
)
KV_STR_RE = re.compile(r'(\w+)\s*=\s*"([^"]+)"')


@dataclass(frozen=True)
class SourcePin:
    name: str
    repo: str
    rev: str
    sha256: str


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def parse_source_pins(build_path: Path) -> dict[str, SourcePin]:
    """Parse github_repository(...) declarations from sources/BUILD.anneal."""
    text = build_path.read_text(encoding="utf-8")
    pins: dict[str, SourcePin] = {}
    for match in GITHUB_REPO_BLOCK_RE.finditer(text):
        kv = dict(KV_STR_RE.findall(match.group(1)))
        for field in ("name", "repo", "rev", "sha256"):
            if field not in kv:
                raise ValueError(
                    f"{build_path}: github_repository block missing `{field}`"
                )
        if not HEX40_RE.match(kv["rev"]):
            raise ValueError(
                f"{build_path}: target {kv['name']!r} rev {kv['rev']!r} is not a 40-hex commit SHA"
            )
        if not HEX64_RE.match(kv["sha256"]):
            raise ValueError(
                f"{build_path}: target {kv['name']!r} sha256 {kv['sha256']!r} is not a 64-hex digest"
            )
        name = kv["name"]
        if name in pins:
            raise ValueError(f"{build_path}: duplicate source target {name!r}")
        pins[name] = SourcePin(
            name=name, repo=kv["repo"], rev=kv["rev"], sha256=kv["sha256"]
        )
    return pins


def load_catalog(catalog_path: Path) -> dict[str, Any]:
    with catalog_path.open("rb") as fh:
        data = tomllib.load(fh)
    if data.get("version") != 1:
        raise ValueError(
            f"{catalog_path}: unsupported catalog version {data.get('version')!r}"
        )
    entries = data.get("integrations")
    if not isinstance(entries, list) or not entries:
        raise ValueError(f"{catalog_path}: missing non-empty `[[integrations]]`")
    return data


def validate_catalog(
    repo_root: Path, catalog_path: Path, sources_build: Path
) -> tuple[dict[str, Any], dict[str, SourcePin]]:
    """Validate catalog structure, source pins, scenarios, and referenced patches."""
    catalog = load_catalog(catalog_path)
    pins = parse_source_pins(sources_build)
    seen_ids: set[str] = set()

    for entry in catalog["integrations"]:
        cid = entry.get("id")
        if not cid or not isinstance(cid, str):
            raise ValueError("Catalog entry missing string `id`")
        if not re.fullmatch(r"[a-zA-Z0-9_-]+", cid):
            raise ValueError(f"Invalid corpus integration id {cid!r}")
        if cid in seen_ids:
            raise ValueError(f"Duplicate integration id {cid!r}")
        seen_ids.add(cid)

        if entry.get("origin") not in ("prior_promoted", "new"):
            raise ValueError(f"{cid}: invalid origin {entry.get('origin')!r}")

        scenario_rel = entry.get("scenario")
        if not scenario_rel:
            raise ValueError(f"{cid}: missing `scenario`")
        scenario_path = repo_root / scenario_rel
        if not scenario_path.is_file():
            raise FileNotFoundError(f"{cid}: missing scenario file {scenario_rel}")

        with scenario_path.open("rb") as fh:
            spec = tomllib.load(fh)
        if spec.get("version") != 1:
            raise ValueError(f"{cid}: scenario {scenario_rel} must have version = 1")
        if not spec.get("steps"):
            raise ValueError(f"{cid}: scenario {scenario_rel} has no steps")

        # Validate every source target referenced in catalog & scenario exists and is digest-pinned.
        src_targets = entry.get("source_targets") or []
        if not src_targets:
            raise ValueError(f"{cid}: missing `source_targets`")
        for target in src_targets:
            if not target.startswith("//:"):
                raise ValueError(f"{cid}: invalid source target {target!r}")
            tname = target[3:]
            if tname not in pins:
                raise ValueError(
                    f"{cid}: source target {target!r} not found in {sources_build}"
                )
            if pins[tname].repo != entry.get("upstream"):
                raise ValueError(
                    f"{cid}: source target {target!r} repo {pins[tname].repo!r} "
                    f"!= catalog upstream {entry.get('upstream')!r}"
                )

        # Validate scenario sources match pinned targets
        scenario_sources = spec.get("sources") or (
            {"default": spec["source"]} if "source" in spec else {}
        )
        if not scenario_sources:
            raise ValueError(f"{cid}: scenario {scenario_rel} defines no sources")
        for sname, sspec in scenario_sources.items():
            target = sspec.get("target")
            if not target or not target.startswith("//:") or target[3:] not in pins:
                raise ValueError(
                    f"{cid}: scenario source {sname!r} must reference a pinned target in {sources_build}"
                )

        if {s["target"] for s in scenario_sources.values()} != set(src_targets):
            raise ValueError(f"{cid}: declared source targets differ from scenario")
        for source in scenario_sources.values():
            workspace = (repo_root / source.get("workspace", ".")).resolve()
            if workspace != sources_build.resolve().parent:
                raise ValueError(f"{cid}: scenario must use the pinned source workspace")

        # The evidence hashes the catalog patch list. Require it to cover
        # exactly the overlays the scenario actually uses.
        referenced = set((spec.get("setup") or {}).get("patches") or [])
        for step in spec["steps"]:
            if step.get("kind") == "apply_patch":
                referenced.add(step["patch"])
            if step.get("kind") == "swap_source":
                referenced.update(step.get("patches") or [])
        if referenced != set(entry.get("patches") or []):
            raise ValueError(f"{cid}: patch list differs from scenario")
        for patch_rel in referenced:
            if not (repo_root / patch_rel).is_file():
                raise FileNotFoundError(f"{cid}: missing patch {patch_rel}")

        # Enforce depth: every corpus scenario must include baseline verify, fault, revert, and clean-vs-warm parity.
        kinds = [step.get("kind") for step in spec["steps"]]
        if "verify" not in kinds:
            raise ValueError(f"{cid}: scenario lacks a `verify` step")
        if "revert" not in kinds:
            raise ValueError(f"{cid}: scenario lacks a `revert` step")
        if "compare_clean_vs_warm" not in kinds:
            raise ValueError(f"{cid}: scenario lacks a `compare_clean_vs_warm` step")
        has_fault_verify = any(
            step.get("kind") == "verify"
            and (step.get("expect") or {}).get("ok") is False
            for step in spec["steps"]
        )
        if not has_fault_verify:
            raise ValueError(f"{cid}: scenario lacks a failing fault `verify` step")

        seeded_edit = entry.get("seeded_edit")
        if seeded_edit is not None:
            if not isinstance(seeded_edit, dict):
                raise ValueError(f"{cid}: `seeded_edit` must be a table")
            se_path = seeded_edit.get("path")
            se_prefix = seeded_edit.get("comment_prefix")
            if not isinstance(se_path, str) or not se_path or se_path.startswith("/") or ".." in Path(se_path).parts:
                raise ValueError(f"{cid}: invalid `seeded_edit.path` {se_path!r}")
            if se_prefix not in ("//", "#", "/*"):
                raise ValueError(f"{cid}: invalid `seeded_edit.comment_prefix` {se_prefix!r}")

    return catalog, pins


def load_cohort(
    repo_root: Path,
    cohort: str,
    catalog_path: Path | None = None,
    sources_build: Path | None = None,
) -> tuple[dict[str, Any], dict[str, SourcePin], list[tuple[Path, Path]]]:
    """Load and validate one cohort (`core`, `wave`) or combined (`all`) catalogs."""
    if catalog_path is not None or sources_build is not None:
        cat_p = catalog_path or DEFAULT_CATALOG
        src_p = sources_build or DEFAULT_SOURCES_BUILD
        cat, pins = validate_catalog(repo_root, cat_p, src_p)
        for e in cat["integrations"]:
            e.setdefault("cohort", cat.get("cohort", "core"))
        return cat, pins, [(cat_p, src_p)]

    pairs: list[tuple[str, Path, Path]]
    if cohort == "core":
        pairs = [("core", DEFAULT_CATALOG, DEFAULT_SOURCES_BUILD)]
    elif cohort == "wave":
        pairs = [("wave", WAVE_CATALOG, WAVE_SOURCES_BUILD)]
    elif cohort == "all":
        pairs = [
            ("core", DEFAULT_CATALOG, DEFAULT_SOURCES_BUILD),
            ("wave", WAVE_CATALOG, WAVE_SOURCES_BUILD),
        ]
    else:
        raise ValueError(f"Unsupported cohort {cohort!r}")

    combined_entries: list[dict[str, Any]] = []
    combined_pins: dict[str, SourcePin] = {}
    seen_ids: set[str] = set()
    seen_upstreams: set[str] = set()
    sources_used: list[tuple[Path, Path]] = []

    for cohort_name, cat_p, src_p in pairs:
        cat, pins = validate_catalog(repo_root, cat_p, src_p)
        sources_used.append((cat_p, src_p))
        for k, v in pins.items():
            if k in combined_pins:
                raise ValueError(f"Duplicate pinned source target {k!r} across cohorts")
            combined_pins[k] = v
        for entry in cat["integrations"]:
            cid = entry["id"]
            upstream = entry["upstream"]
            if cid in seen_ids:
                raise ValueError(f"Duplicate integration id {cid!r} across cohorts")
            if upstream in seen_upstreams:
                raise ValueError(
                    f"Duplicate upstream repository {upstream!r} across cohorts"
                )
            seen_ids.add(cid)
            seen_upstreams.add(upstream)
            entry_copy = dict(entry)
            entry_copy.setdefault("cohort", cohort_name)
            combined_entries.append(entry_copy)

    return (
        {"version": 1, "cohort": cohort, "integrations": combined_entries},
        combined_pins,
        sources_used,
    )


def collect_fixture_hashes(
    repo_root: Path,
    catalog_path: Path,
    sources_build: Path,
    catalog: dict[str, Any],
    extra_paths: list[Path] | None = None,
) -> dict[str, str]:
    paths: set[Path] = {catalog_path, sources_build}
    if extra_paths:
        paths.update(extra_paths)
    for entry in catalog["integrations"]:
        paths.add(repo_root / entry["scenario"])
        for patch_rel in entry.get("patches") or []:
            paths.add(repo_root / patch_rel)
    hashes: dict[str, str] = {}
    for p in sorted(paths):
        rel = p.resolve().relative_to(repo_root.resolve()).as_posix()
        hashes[rel] = sha256_file(p)
    return hashes


def dir_size_bytes(path: Path) -> int:
    total = 0
    if not path.exists():
        return 0
    for root, _dirs, files in os.walk(path):
        for name in files:
            fp = Path(root) / name
            try:
                meta = fp.lstat()
                if stat.S_ISREG(meta.st_mode):
                    total += meta.st_size
            except OSError:
                pass
    return total


def seeded_edit_token(edit_seed: int, integration_id: str) -> str:
    return hashlib.sha256(f"{edit_seed}:{integration_id}".encode("utf-8")).hexdigest()[:12]


def build_seeded_scenario_toml(
    repo_root: Path,
    entry: dict[str, Any],
    edit_seed: int,
    dest_path: Path,
) -> tuple[Path, str]:
    """Derive a reproducible seeded-edit scenario TOML in `dest_path` without mutating fixtures."""
    se = entry.get("seeded_edit")
    if not se:
        raise ValueError(f"{entry['id']}: does not declare `seeded_edit` for --edit-seed")
    orig_path = repo_root / entry["scenario"]
    raw_text = orig_path.read_text(encoding="utf-8")
    token = seeded_edit_token(edit_seed, entry["id"])
    prefix = se["comment_prefix"]
    comment_line = (
        f"/* anneal-seeded-edit seed={edit_seed} token={token} */"
        if prefix == "/*"
        else f"{prefix} anneal-seeded-edit seed={edit_seed} token={token}"
    )
    append_str = json.dumps(f"\n{comment_line}\n")
    path_str = json.dumps(se["path"])
    allow_zero = (
        "allow_zero_case_actions = true\n"
        if "cargo_workspace" in (entry.get("rules") or [])
        else ""
    )
    seeded_block = (
        "\n[[steps]]\n"
        'name = "seeded-benign-edit"\n'
        'kind = "edit"\n'
        f"path = {path_str}\n"
        f"append = {append_str}\n\n"
        "[[steps]]\n"
        'name = "seeded-benign-verify"\n'
        'kind = "verify"\n'
        'mode = "affected"\n\n'
        "[steps.expect]\n"
        "ok = true\n"
        "complete = true\n"
        "min_total_cases = 1\n"
        "failed_cases_count = 0\n"
        f"{allow_zero}\n"
        "[[steps]]\n"
        'name = "revert-seeded-benign-edit"\n'
        'kind = "revert"\n'
    )
    # Insert seeded steps immediately before the second [[steps]] block (right after full-baseline).
    step_markers = [m.start() for m in re.finditer(r"(?m)^\[\[steps\]\]\s*$", raw_text)]
    if len(step_markers) < 2:
        raise ValueError(f"{entry['id']}: scenario has fewer than 2 [[steps]] blocks")
    insert_at = step_markers[1]
    derived = raw_text[:insert_at] + seeded_block + "\n" + raw_text[insert_at:]
    dest_path.write_text(derived, encoding="utf-8")
    return dest_path, token


def sanitize_text(value: str, repo_root: Path) -> str:
    """Remove host-specific absolute paths before persisting benchmark JSONL."""
    home = str(Path.home())
    out = value.replace(str(repo_root.resolve()), "<repo>")
    if home and home != "/":
        out = out.replace(home, "<home>")
    return out


def sanitize_obj(obj: Any, repo_root: Path) -> Any:
    if isinstance(obj, str):
        return sanitize_text(obj, repo_root)
    if isinstance(obj, list):
        return [sanitize_obj(v, repo_root) for v in obj]
    if isinstance(obj, dict):
        return {k: sanitize_obj(v, repo_root) for k, v in obj.items()}
    return obj


def summarize_verify_obs(obs: dict[str, Any]) -> dict[str, Any]:
    actions = obs.get("actions") or []
    total_cases = sum((a.get("cases") or {}).get("total", 0) for a in actions)
    failed_cases = sum((a.get("cases") or {}).get("failed", 0) for a in actions)
    skipped_cases = sum((a.get("cases") or {}).get("skipped", 0) for a in actions)
    failed_actions = [a["action"] for a in actions if a.get("code") != "ok"]
    summary = obs.get("summary") or {}
    return {
        "ok": obs.get("ok"),
        "complete": obs.get("complete"),
        "mode": obs.get("mode"),
        "wall_ms": obs.get("wall_ms"),
        "targets_count": len(obs.get("targets") or []),
        "actions_count": len(actions),
        "executed": summary.get("executed", 0),
        "local_hits": summary.get("local_hits", 0),
        "remote_hits": summary.get("remote_hits", 0),
        "skipped": summary.get("skipped", 0),
        "cases_total": total_cases,
        "cases_failed": failed_cases,
        "cases_skipped": skipped_cases,
        "failed_actions": failed_actions,
        "native_checks_count": obs.get("native_checks_count", 0),
    }


def summarize_scenario_report(
    entry: dict[str, Any],
    pins: dict[str, SourcePin],
    report: dict[str, Any],
    exit_code: int,
    outer_wall_ms: int,
    repo_root: Path,
    edit_seed: int | None = None,
    seeded_token: str | None = None,
    scratch_mib: float | None = None,
    max_scratch_mib: int | None = None,
) -> dict[str, Any]:
    steps_summary: list[dict[str, Any]] = []
    baseline_obs: dict[str, Any] | None = None
    seeded_obs: dict[str, Any] | None = None
    fault_obs: dict[str, Any] | None = None
    dep_or_upgrade_obs: dict[str, Any] | None = None
    parity_obs: dict[str, Any] | None = None

    for step in report.get("steps") or []:
        det = step.get("details") or {}
        s_row: dict[str, Any] = {
            "index": step.get("index"),
            "name": step.get("name"),
            "kind": step.get("kind"),
            "status": step.get("status"),
            "ok": step.get("ok"),
            "wall_ms": step.get("wall_ms"),
        }
        if step.get("mismatches"):
            s_row["mismatches"] = step["mismatches"]
        if "verify" in det:
            vs = summarize_verify_obs(det["verify"])
            s_row["verify"] = vs
            if baseline_obs is None and vs.get("mode") == "full" and vs.get("ok"):
                baseline_obs = vs
            elif step.get("name") == "seeded-benign-verify":
                seeded_obs = vs
            elif vs.get("ok") is False and fault_obs is None:
                fault_obs = vs
            elif (
                vs.get("mode") == "affected"
                and vs.get("ok") is True
                and dep_or_upgrade_obs is None
            ):
                dep_or_upgrade_obs = vs
        elif "warm" in det and "clean" in det:
            warm_s = summarize_verify_obs(det["warm"])
            clean_s = summarize_verify_obs(det["clean"])
            p_row = {
                "parity_ok": det.get("parity_ok"),
                "warm": warm_s,
                "clean": clean_s,
            }
            s_row["parity"] = p_row
            parity_obs = p_row
        steps_summary.append(s_row)

    seeded_ok = (
        edit_seed is None
        or (seeded_obs is not None and seeded_obs.get("ok") is True and seeded_obs.get("complete") is True)
    )
    scratch_ok = (
        max_scratch_mib is None
        or scratch_mib is None
        or scratch_mib <= max_scratch_mib
    )
    complete = bool(
        baseline_obs and baseline_obs["complete"] and baseline_obs["cases_total"]
        and seeded_ok
        and scratch_ok
        and fault_obs and fault_obs["complete"] and fault_obs["mode"] == "affected"
        and fault_obs["failed_actions"] and fault_obs["cases_failed"]
        and parity_obs and parity_obs["parity_ok"]
        and parity_obs["warm"]["local_hits"]
        and all(side["ok"] and side["complete"] for side in (parity_obs["warm"], parity_obs["clean"]))
        and all(step.get("ok") is True for step in steps_summary)
    )
    source_pins = [
        {
            "target": t,
            "repo": pins[t[3:]].repo,
            "rev": pins[t[3:]].rev,
            "sha256": pins[t[3:]].sha256,
        }
        for t in entry["source_targets"]
    ]

    record: dict[str, Any] = {
        "record_type": "integration_trial",
        "id": entry["id"],
        "cohort": entry.get("cohort", "core"),
        "origin": entry["origin"],
        "upstream": entry["upstream"],
        "ref": entry["ref"],
        "languages": entry["languages"],
        "rules": entry["rules"],
        "capabilities": entry["capabilities"],
        "scenario": entry["scenario"],
        "source_pins": source_pins,
        "exit_code": exit_code,
        "ok": report.get("ok") is True and exit_code == 0 and complete,
        "wall_ms": report.get("wall_ms", outer_wall_ms),
        "outer_wall_ms": outer_wall_ms,
        "summary": report.get("summary"),
        "baseline": baseline_obs,
        "dep_or_upgrade": dep_or_upgrade_obs,
        "fault": fault_obs,
        "parity": parity_obs,
        "steps": steps_summary,
        **({"error": report["error"]} if report.get("error") else {}),
        "scope_notes": entry.get("scope_notes", ""),
    }
    if edit_seed is not None:
        record["edit_seed"] = edit_seed
        record["seeded_edit_token"] = seeded_token
        record["seeded_benign"] = seeded_obs
    if scratch_mib is not None:
        record["scratch_mib"] = scratch_mib
    if not scratch_ok:
        record["error"] = (
            f"Scratch directory exceeded budget ({scratch_mib:.1f} MiB > {max_scratch_mib} MiB)"
        )
    elif not complete and report.get("ok"):
        record["error"] = "Missing required baseline, fault or clean/warm evidence"
    return sanitize_obj(record, repo_root)


def linux_scenario(root: Path, entry: dict[str, Any]) -> str | None:
    """Keep the measured macOS fixtures immutable. Specialize only these two pinned cases."""
    rel = entry["scenario"]
    if rel == "scripts/fixtures/corpus/scenarios/ripgrep.toml":
        # Three additional Linux-only tests in this exact upstream revision.
        text = (root / rel).read_text()
        lines = text.splitlines(keepends=True)
        if lines.count("total_cases = 1106\n") != 4 or lines.count("failed_cases_count = 128\n") != 1:
            raise ValueError("Review the pinned ripgrep case counts for Linux")
        # The injected globset fault also triggers one fewer failure on Linux.
        updates = {"total_cases = 1106\n": "total_cases = 1109\n",
                   "failed_cases_count = 128\n": "failed_cases_count = 127\n"}
        return "".join(updates.get(line, line) for line in lines)
    if rel == "scripts/fixtures/corpus/scenarios/jinja.toml":
        # This upstream loader test calls os.utime. Give it one writable
        # private input, leaving all other test data on read-only mounts.
        return (root / rel).read_text() + """
[[setup.edits]]
path = "BUILD.anneal"
replace = 'name = "jinja",'
with = 'name = "jinja", writable_test_srcs = ["tests/res/templates/test.html"],'
expected_matches = 1
"""
    return None


def run_single_scenario(
    entry: dict[str, Any],
    pins: dict[str, SourcePin],
    anneal_bin: Path,
    repo_root: Path,
    scratch_root: Path,
    timeout_s: int,
    edit_seed: int | None = None,
    max_scratch_mib: int | None = DEFAULT_MAX_SCRATCH_MIB,
) -> dict[str, Any]:
    scratch_root.mkdir(parents=True, exist_ok=True)
    scenario_tmp = Path(
        tempfile.mkdtemp(prefix=f"corpus-{entry['id']}-", dir=scratch_root.resolve())
    )
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("ANNEAL_HOST_", "ANNEAL_REMOTE_", "ANNEAL_STORE_"))
    }
    env["TMPDIR"] = str(scenario_tmp)
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_NOSYSTEM"] = "1"

    start = time.monotonic()
    peak_bytes = 0
    try:
        scenario_arg = entry["scenario"]
        seeded_token: str | None = None
        if sys.platform == "linux" and (adapted := linux_scenario(repo_root, entry)):
            if edit_seed is not None and entry.get("seeded_edit"):
                raise ValueError("Review the seeded edit for this Linux scenario")
            local_spec = scenario_tmp / "linux.toml"
            local_spec.write_text(adapted)
            scenario_arg = str(local_spec)
        if edit_seed is not None and entry.get("seeded_edit"):
            derived_path, seeded_token = build_seeded_scenario_toml(
                repo_root, entry, edit_seed,
                scenario_tmp / f"{entry['id']}-seeded-{edit_seed}.toml",
            )
            scenario_arg = str(derived_path)

        cmd = [str(anneal_bin.resolve()), "scenario", scenario_arg, "--json"]
        with subprocess.Popen(
            cmd, cwd=repo_root, env=env, text=True,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        ) as proc:
            try:
                # The CLI cleans its workspace before returning. Sample while
                # it is alive, and drain both pipes between samples.
                while True:
                    remaining = timeout_s - (time.monotonic() - start)
                    if remaining <= 0:
                        raise subprocess.TimeoutExpired(cmd, timeout_s)
                    try:
                        stdout, stderr = proc.communicate(timeout=min(remaining, 1.0))
                    except subprocess.TimeoutExpired:
                        peak_bytes = max(peak_bytes, dir_size_bytes(scenario_tmp))
                        if max_scratch_mib is None or peak_bytes <= max_scratch_mib * 1024**2:
                            continue
                        proc.terminate()
                        try:
                            proc.communicate(timeout=3)
                        except subprocess.TimeoutExpired:
                            proc.kill()
                        stdout = stderr = ""
                    break
            finally:
                if proc.poll() is None:
                    proc.kill()
        outer_wall_ms = round((time.monotonic() - start) * 1000)
        peak_bytes = max(peak_bytes, dir_size_bytes(scenario_tmp))
        scratch_mib = peak_bytes / (1024 * 1024)
        stdout = stdout.strip()
        if stdout:
            report = json.loads(stdout)
        else:
            report = {
                "ok": False,
                "error": sanitize_text(stderr[-1200:], repo_root),
                "steps": [],
            }
        return summarize_scenario_report(
            entry,
            pins,
            report,
            proc.returncode,
            outer_wall_ms,
            repo_root,
            edit_seed=edit_seed if seeded_token is not None else None,
            seeded_token=seeded_token,
            scratch_mib=scratch_mib,
            max_scratch_mib=max_scratch_mib,
        )
    except subprocess.TimeoutExpired:
        outer_wall_ms = round((time.monotonic() - start) * 1000)
        return sanitize_obj(
            {
                "record_type": "integration_trial",
                "id": entry["id"],
                "cohort": entry.get("cohort", "core"),
                "origin": entry["origin"],
                "upstream": entry["upstream"],
                "ref": entry["ref"],
                "languages": entry["languages"],
                "rules": entry["rules"],
                "capabilities": entry["capabilities"],
                "scenario": entry["scenario"],
                "exit_code": 124,
                "ok": False,
                "wall_ms": outer_wall_ms,
                "outer_wall_ms": outer_wall_ms,
                "error": f"scenario timed out after {timeout_s}s",
                "steps": [],
            },
            repo_root,
        )
    finally:
        shutil.rmtree(scenario_tmp, ignore_errors=True)


def render_summary_table(records: list[dict[str, Any]]) -> str:
    lines = [
        "| # | Integration | Origin | Languages / Rules | Cases | Baseline | Dep/Upgrade | Fault Caught | Clean vs Warm | Status |",
        "| --- | --- | --- | --- | ---: | ---: | --- | --- | --- | --- |",
    ]
    for idx, rec in enumerate(records, 1):
        base = rec.get("baseline") or {}
        fault = rec.get("fault") or {}
        dep = rec.get("dep_or_upgrade")
        parity = rec.get("parity") or {}
        warm = parity.get("warm") or {}
        clean = parity.get("clean") or {}
        cases = base.get("cases_total", 0)
        base_str = (
            f"{base.get('wall_ms', 0) / 1000:.2f}s ({base.get('executed', 0)}e/{base.get('local_hits', 0)}h)"
            if base
            else "n/a"
        )
        dep_str = (
            f"{dep.get('wall_ms', 0) / 1000:.2f}s ({dep.get('executed', 0)}e/{dep.get('local_hits', 0)}h)"
            if dep
            else "—"
        )
        fault_str = (
            f"{fault.get('cases_failed', 0)} failed / {len(fault.get('failed_actions') or [])} act"
            if fault
            else "n/a"
        )
        parity_str = (
            f"{warm.get('wall_ms', 0) / 1000:.2f}s ({warm.get('local_hits', 0)}h) vs {clean.get('wall_ms', 0) / 1000:.2f}s"
            if parity.get("parity_ok")
            else "FAIL"
        )
        status = "PASS" if rec.get("ok") else f"FAIL (rc={rec.get('exit_code')})"
        langs_rules = f"{', '.join(rec['languages'])} / {', '.join(rec['rules'])}"
        origin_lbl = "new" if rec["origin"] == "new" else "prior"
        lines.append(
            f"| {idx} | `{rec['id']}` (`{rec['upstream']}` {rec['ref']}) | {origin_lbl} | {langs_rules} | {cases} | {base_str} | {dep_str} | {fault_str} | {parity_str} | {status} |"
        )
    return "\n".join(lines)


def build_metadata_record(
    repo_root: Path,
    catalog_path: Path,
    sources_build: Path,
    catalog: dict[str, Any],
    anneal_bin: Path,
    cohort: str = "core",
    edit_seed: int | None = None,
    extra_fixture_paths: list[Path] | None = None,
) -> dict[str, Any]:
    wrapper_bin = anneal_bin.parent / "anneal-rustc-wrapper"
    manifest_env = os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST")
    manifest_sha = (
        sha256_file(Path(manifest_env))
        if manifest_env and Path(manifest_env).is_file()
        else None
    )
    manifest_name = Path(manifest_env).name if manifest_env else None
    meta: dict[str, Any] = {
        "record_type": "corpus_metadata",
        "version": 1,
        "cohort": cohort,
        "platform": platform.platform(),
        "machine": platform.machine(),
        "python": platform.python_version(),
        "cpu_count": os.cpu_count(),
        "anneal_binary_rel": anneal_bin.resolve()
        .relative_to(repo_root.resolve())
        .as_posix()
        if anneal_bin.resolve().is_relative_to(repo_root.resolve())
        else anneal_bin.name,
        "anneal_sha256": sha256_file(anneal_bin),
        "wrapper_sha256": sha256_file(wrapper_bin) if wrapper_bin.is_file() else None,
        "toolchain_manifest_name": manifest_name,
        "toolchain_manifest_sha256": manifest_sha,
        "integration_count": len(catalog["integrations"]),
        "fixtures_sha256": collect_fixture_hashes(
            repo_root, catalog_path, sources_build, catalog, extra_paths=extra_fixture_paths
        ),
    }
    if sys.platform == "linux":
        meta["linux_scenarios_sha256"] = {
            entry["id"]: hashlib.sha256(text.encode()).hexdigest()
            for entry in catalog["integrations"]
            if (text := linux_scenario(repo_root, entry))
        }
    if edit_seed is not None:
        meta["edit_seed"] = edit_seed
    return meta


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--cohort",
        choices=("core", "wave", "all"),
        default="core",
        help="Select corpus cohort: `core` (10 repos, default), `wave` (22 expanded repos), or `all` (32 repos).",
    )
    parser.add_argument("--catalog", type=Path, default=None)
    parser.add_argument("--sources-build", type=Path, default=None)
    parser.add_argument("--anneal", type=Path, default=DEFAULT_ANNEAL)
    parser.add_argument("--scratch-dir", type=Path, default=DEFAULT_SCRATCH)
    parser.add_argument(
        "--max-scratch-mib",
        type=int,
        default=DEFAULT_MAX_SCRATCH_MIB,
        help="Fail a trial if its per-scenario scratch directory exceeds this size in MiB (default: 1536).",
    )
    parser.add_argument(
        "--edit-seed",
        type=int,
        default=None,
        help="Inject a reproducible seeded benign source edit + affected verify + revert before fault injection.",
    )
    parser.add_argument(
        "--only",
        help="Comma-separated list of integration IDs to run.",
    )
    parser.add_argument(
        "--origin",
        choices=("new", "prior_promoted"),
        help="Filter integrations by origin.",
    )
    parser.add_argument(
        "--language",
        help="Filter integrations exercising a given language (e.g. rust, python, typescript, javascript, c).",
    )
    parser.add_argument(
        "--rule",
        help="Filter integrations exercising a given Anneal rule (e.g. cargo_workspace, command_test, tar_pkg).",
    )
    parser.add_argument(
        "--list", action="store_true", help="List catalog integrations and exit."
    )
    parser.add_argument(
        "--validate-only",
        action="store_true",
        help="Validate catalog, pins, scenarios, and patches without running builds.",
    )
    parser.add_argument(
        "--jsonl", type=Path, help="Write structured JSONL metadata + trial records."
    )
    parser.add_argument(
        "--resume-jsonl",
        action="store_true",
        help="Resume an interrupted --jsonl run after verifying matching metadata/fixture hashes.",
    )
    parser.add_argument(
        "--summary-md",
        type=Path,
        help="Write a Markdown summary table of the executed trials.",
    )
    parser.add_argument("--timeout", type=int, default=600)
    parser.add_argument(
        "--keep-going",
        action="store_true",
        help="Continue running remaining integrations after a failure.",
    )
    args = parser.parse_args(argv)

    if args.max_scratch_mib <= 0 or args.timeout <= 0:
        parser.error("scratch budget and timeout must be positive")
    if args.resume_jsonl and not args.jsonl:
        parser.error("--resume-jsonl requires --jsonl")

    catalog, pins, sources_used = load_cohort(
        REPO_ROOT, args.cohort, args.catalog, args.sources_build
    )
    entries = list(catalog["integrations"])

    if args.only:
        wanted = {x.strip() for x in args.only.split(",") if x.strip()}
        known = {e["id"] for e in entries}
        unknown = wanted - known
        if unknown:
            print(f"error: unknown integration id(s): {sorted(unknown)}", file=sys.stderr)
            return 2
        entries = [e for e in entries if e["id"] in wanted]
    if args.origin:
        entries = [e for e in entries if e["origin"] == args.origin]
    if args.language:
        lang = args.language.lower()
        entries = [e for e in entries if lang in [l.lower() for l in e["languages"]]]
    if args.rule:
        rule = args.rule.lower()
        entries = [e for e in entries if rule in [r.lower() for r in e["rules"]]]

    if not entries:
        parser.error("No corpus entries match the selected filters")

    if args.list:
        for i, e in enumerate(entries, 1):
            print(
                f"{i:2d}. {e['id']:22s} [{e.get('cohort', 'core'):4s}/{e['origin']:14s}] {e['upstream']:36s} "
                f"{e['ref']:16s} langs={','.join(e['languages'])} rules={','.join(e['rules'])}"
            )
        return 0

    if args.validate_only:
        print(
            f"OK: validated {len(entries)} corpus integration(s) ({args.cohort}) and {len(pins)} pinned github_repository source(s)."
        )
        return 0

    anneal_bin = args.anneal
    if not anneal_bin.is_file():
        print(f"error: anneal binary not found at {anneal_bin}", file=sys.stderr)
        return 2
    wrapper_bin = anneal_bin.parent / "anneal-rustc-wrapper"
    if not wrapper_bin.is_file():
        print(
            f"error: sibling anneal-rustc-wrapper not found beside {anneal_bin}",
            file=sys.stderr,
        )
        return 2
    if not os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST"):
        print(
            "error: ANNEAL_TOOLCHAIN_MANIFEST is not set; run inside `nix develop --command ...`",
            file=sys.stderr,
        )
        return 2

    primary_cat, primary_src = sources_used[0]
    extra_paths = [p for pair in sources_used[1:] for p in pair]
    meta = build_metadata_record(
        REPO_ROOT,
        primary_cat,
        primary_src,
        catalog,
        anneal_bin,
        cohort=args.cohort,
        edit_seed=args.edit_seed,
        extra_fixture_paths=extra_paths,
    )
    meta["scratch_sampling_seconds"] = 1
    meta["max_scratch_mib"] = args.max_scratch_mib
    records: list[dict[str, Any]] = []
    completed_ids: set[str] = set()
    if args.jsonl:
        if args.resume_jsonl and args.jsonl.is_file():
            existing_lines = [
                json.loads(line)
                for line in args.jsonl.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            if not existing_lines or existing_lines[0].get("record_type") != "corpus_metadata":
                print(f"error: cannot resume {args.jsonl}: missing corpus_metadata header", file=sys.stderr)
                return 2
            prev_meta = existing_lines[0]
            for key in (
                "cohort", "platform", "machine", "anneal_sha256", "wrapper_sha256",
                "toolchain_manifest_sha256", "fixtures_sha256", "edit_seed",
                "scratch_sampling_seconds", "max_scratch_mib", "linux_scenarios_sha256",
            ):
                if prev_meta.get(key) != meta.get(key):
                    print(
                        f"error: cannot resume {args.jsonl}: metadata mismatch on `{key}`",
                        file=sys.stderr,
                    )
                    return 2
            kept_trials = [
                r for r in existing_lines[1:]
                if r.get("record_type") == "integration_trial" and r.get("ok") is True
            ]
            completed_ids = {r["id"] for r in kept_trials}
            if len(completed_ids) != len(kept_trials):
                print("error: duplicate passed trial in resume file", file=sys.stderr)
                return 2
            selected = {entry["id"] for entry in entries}
            records.extend(r for r in kept_trials if r["id"] in selected)
            # A crash while rewriting must not destroy the previous checkpoint.
            with tempfile.NamedTemporaryFile(
                mode="w", dir=args.jsonl.parent, delete=False, encoding="utf-8"
            ) as fh:
                replacement = Path(fh.name)
                fh.write(json.dumps(prev_meta, sort_keys=True) + "\n")
                for r in kept_trials:
                    fh.write(json.dumps(r, sort_keys=True) + "\n")
            os.replace(replacement, args.jsonl)
        else:
            args.jsonl.parent.mkdir(parents=True, exist_ok=True)
            with args.jsonl.open("w", encoding="utf-8") as fh:
                fh.write(json.dumps(meta, sort_keys=True) + "\n")

    any_failed = False
    for idx, entry in enumerate(entries, 1):
        if entry["id"] in completed_ids:
            print(
                f"[{idx}/{len(entries)}] skipping {entry['id']} (already passed in {args.jsonl})",
                flush=True,
            )
            continue
        print(
            f"[{idx}/{len(entries)}] running {entry['id']} ({entry['upstream']} {entry['ref']})...",
            flush=True,
        )
        rec = run_single_scenario(
            entry,
            pins,
            anneal_bin,
            REPO_ROOT,
            args.scratch_dir,
            args.timeout,
            edit_seed=args.edit_seed,
            max_scratch_mib=args.max_scratch_mib,
        )
        records.append(rec)
        if args.jsonl:
            with args.jsonl.open("a", encoding="utf-8") as fh:
                fh.write(json.dumps(rec, sort_keys=True) + "\n")

        status = "PASS" if rec["ok"] else f"FAIL (rc={rec['exit_code']})"
        base_cases = (rec.get("baseline") or {}).get("cases_total", 0)
        print(
            f"  -> {status} in {rec['wall_ms'] / 1000:.2f}s (baseline cases={base_cases})",
            flush=True,
        )
        if not rec["ok"]:
            any_failed = True
            if rec.get("error"):
                print(f"     {rec['error']}", file=sys.stderr)
            for step in rec.get("steps") or []:
                if step.get("status") == "failed":
                    print(
                        f"     failed step {step['index']} ({step['name']}): {step.get('mismatches')}",
                        file=sys.stderr,
                    )
            if not args.keep_going:
                break

    table = render_summary_table(records)
    print("\n" + table)
    if args.summary_md:
        args.summary_md.parent.mkdir(parents=True, exist_ok=True)
        args.summary_md.write_text(table + "\n", encoding="utf-8")

    return 1 if any_failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
