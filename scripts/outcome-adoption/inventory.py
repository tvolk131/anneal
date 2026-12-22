#!/usr/bin/env python3
"""Catalog validation and parent-integrable inventory for graduated survey repos.

Validates `scripts/fixtures/corpus/graduates/catalog.toml` against:
- `scripts/fixtures/corpus/survey/sources/BUILD.anneal` (reused digest pins)
- `scripts/fixtures/corpus/catalog.toml` and `scripts/fixtures/corpus/wave/catalog.toml`
  (zero overlap with the existing 32 executable integrations)
- declarative `anneal scenario` specs and reviewed native-parity command allowlists
"""

from __future__ import annotations

import hashlib
import json
import re
import tomllib
from dataclasses import dataclass
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parents[1]

GRADUATES_DIR = REPO_ROOT / "scripts" / "fixtures" / "corpus" / "graduates"
GRADUATES_CATALOG = GRADUATES_DIR / "catalog.toml"
SURVEY_SOURCES_BUILD = (
    REPO_ROOT / "scripts" / "fixtures" / "corpus" / "survey" / "sources" / "BUILD.anneal"
)
SURVEY_CATALOG = (
    REPO_ROOT / "scripts" / "fixtures" / "corpus" / "survey" / "catalog.toml"
)
CORE_CATALOG = REPO_ROOT / "scripts" / "fixtures" / "corpus" / "catalog.toml"
WAVE_CATALOG = REPO_ROOT / "scripts" / "fixtures" / "corpus" / "wave" / "catalog.toml"
INVENTORY_PATH = REPO_ROOT / "docs" / "benchmarks" / "outcome-adoption-inventory.json"

HEX40_RE = re.compile(r"^[0-9a-f]{40}$")
HEX64_RE = re.compile(r"^[0-9a-f]{64}$")
ID_RE = re.compile(r"^[a-z0-9][a-z0-9-]*$")
GITHUB_REPO_BLOCK_RE = re.compile(r"github_repository\s*\((.*?)\n\)", re.DOTALL)
KV_STR_RE = re.compile(r'(\w+)\s*=\s*"([^"]+)"')

ALLOWED_NATIVE_BINS = frozenset(
    {"cargo", "uv", ".venv/bin/python", "python3", "node", "npm", "pnpm"}
)
ALLOWED_PARSERS = frozenset({"cargo", "pytest", "node_test", "vitest"})
ALLOWED_ECOSYSTEMS = frozenset({"rust", "python-uv", "node-npm", "node-pnpm", "c", "cpp"})
FORBIDDEN_SHELL_BINS = frozenset({"sh", "bash", "zsh", "dash", "/bin/sh", "/bin/bash"})


class GraduateCatalogError(ValueError):
    """Graduated cohort catalog or scenario specification is invalid."""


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


def parse_survey_pins(build_path: Path = SURVEY_SOURCES_BUILD) -> dict[str, SourcePin]:
    text = build_path.read_text(encoding="utf-8")
    pins: dict[str, SourcePin] = {}
    for match in GITHUB_REPO_BLOCK_RE.finditer(text):
        kv = dict(KV_STR_RE.findall(match.group(1)))
        for field in ("name", "repo", "rev", "sha256"):
            if field not in kv:
                raise GraduateCatalogError(f"{build_path}: github_repository missing `{field}`")
        if not HEX40_RE.match(kv["rev"]):
            raise GraduateCatalogError(f"{build_path}: {kv['name']} rev is not 40-hex")
        if not HEX64_RE.match(kv["sha256"]):
            raise GraduateCatalogError(f"{build_path}: {kv['name']} sha256 is not 64-hex")
        name = kv["name"]
        if name in pins:
            raise GraduateCatalogError(f"{build_path}: duplicate pin `{name}`")
        pins[name] = SourcePin(name=name, repo=kv["repo"], rev=kv["rev"], sha256=kv["sha256"])
    return pins


def load_existing_32_upstreams(repo_root: Path = REPO_ROOT) -> set[str]:
    existing: set[str] = set()
    for rel in (
        "scripts/fixtures/corpus/catalog.toml",
        "scripts/fixtures/corpus/wave/catalog.toml",
    ):
        cat_path = repo_root / rel
        with cat_path.open("rb") as fh:
            data = tomllib.load(fh)
        for entry in data.get("integrations") or []:
            up = entry.get("upstream")
            if isinstance(up, str) and up:
                existing.add(up.lower())
    return existing


def _validate_argv(cid: str, label: str, argv: Any) -> list[str]:
    if not isinstance(argv, list) or not argv or not all(isinstance(a, str) and a for a in argv):
        raise GraduateCatalogError(f"{cid}: {label} must be a non-empty list of strings")
    exe = argv[0]
    if exe in FORBIDDEN_SHELL_BINS or Path(exe).name in FORBIDDEN_SHELL_BINS:
        raise GraduateCatalogError(f"{cid}: {label} refuses shell wrapper {exe!r}")
    if exe not in ALLOWED_NATIVE_BINS:
        raise GraduateCatalogError(
            f"{cid}: {label} executable {exe!r} not in allowlist {sorted(ALLOWED_NATIVE_BINS)}"
        )
    return list(argv)


def _find_scenario_fault_edit(spec: dict[str, Any]) -> dict[str, Any] | None:
    steps = spec.get("steps") or []
    for idx, step in enumerate(steps):
        if step.get("kind") == "edit":
            # Look ahead for an affected verify expecting failure.
            if idx + 1 < len(steps):
                nxt = steps[idx + 1]
                if nxt.get("kind") == "verify" and (nxt.get("expect") or {}).get("ok") is False:
                    return step
    return None


def validate_graduates(
    repo_root: Path = REPO_ROOT,
    catalog_path: Path = GRADUATES_CATALOG,
    survey_build: Path = SURVEY_SOURCES_BUILD,
) -> tuple[dict[str, Any], dict[str, SourcePin]]:
    with catalog_path.open("rb") as fh:
        catalog = tomllib.load(fh)
    if catalog.get("version") != 1:
        raise GraduateCatalogError(f"{catalog_path}: unsupported version {catalog.get('version')!r}")
    if catalog.get("cohort") != "graduates":
        raise GraduateCatalogError(f"{catalog_path}: cohort must be 'graduates'")
    entries = catalog.get("integrations")
    if not isinstance(entries, list) or not entries:
        raise GraduateCatalogError(f"{catalog_path}: missing non-empty [[integrations]]")

    pins = parse_survey_pins(survey_build)
    existing_32 = load_existing_32_upstreams(repo_root)
    seen_ids: set[str] = set()
    seen_upstreams: set[str] = set()

    for entry in entries:
        cid = entry.get("id")
        if not isinstance(cid, str) or not ID_RE.match(cid):
            raise GraduateCatalogError(f"invalid graduate id {cid!r}")
        if cid in seen_ids:
            raise GraduateCatalogError(f"duplicate graduate id {cid!r}")
        seen_ids.add(cid)

        if entry.get("origin") not in ("new", "prior_promoted"):
            raise GraduateCatalogError(f"{cid}: invalid origin {entry.get('origin')!r}")
        if entry.get("graduated_from") != "survey":
            raise GraduateCatalogError(f"{cid}: graduated_from must be 'survey'")

        upstream = entry.get("upstream")
        if not isinstance(upstream, str) or "/" not in upstream:
            raise GraduateCatalogError(f"{cid}: invalid upstream {upstream!r}")
        if upstream.lower() in existing_32:
            raise GraduateCatalogError(
                f"{cid}: upstream {upstream!r} overlaps existing 32 core+wave repos"
            )
        if upstream.lower() in seen_upstreams:
            raise GraduateCatalogError(f"{cid}: duplicate upstream {upstream!r}")
        seen_upstreams.add(upstream.lower())

        src_targets = entry.get("source_targets") or []
        if not isinstance(src_targets, list) or len(src_targets) != 1:
            raise GraduateCatalogError(f"{cid}: expected exactly one survey source_target")
        target = src_targets[0]
        if not isinstance(target, str) or not target.startswith("//:survey_"):
            raise GraduateCatalogError(f"{cid}: source target {target!r} must reuse //:survey_* pin")
        tname = target[3:]
        if tname not in pins:
            raise GraduateCatalogError(f"{cid}: pin {target!r} not found in {survey_build}")
        if pins[tname].repo != upstream:
            raise GraduateCatalogError(
                f"{cid}: pin {target!r} repo {pins[tname].repo!r} != upstream {upstream!r}"
            )

        scenario_rel = entry.get("scenario")
        if not isinstance(scenario_rel, str) or not scenario_rel:
            raise GraduateCatalogError(f"{cid}: missing scenario")
        scenario_path = repo_root / scenario_rel
        if not scenario_path.is_file():
            raise GraduateCatalogError(f"{cid}: missing scenario file {scenario_rel}")
        scenario_text = scenario_path.read_text(encoding="utf-8")
        if "disallow_unrelated_failures = false" in scenario_text:
            raise GraduateCatalogError(f"{cid}: scenario disables disallow_unrelated_failures")
        if 'provider = "host"' in scenario_text:
            raise GraduateCatalogError(f"{cid}: scenario opts into host toolchains")
        if "[[verify.native]]" in scenario_text:
            raise GraduateCatalogError(f"{cid}: scenario declares [[verify.native]]")

        spec = tomllib.loads(scenario_text)
        if spec.get("version") != 1:
            raise GraduateCatalogError(f"{cid}: scenario version must be 1")
        sources = spec.get("sources") or {}
        if not sources:
            raise GraduateCatalogError(f"{cid}: scenario has no sources")
        for sspec in sources.values():
            if sspec.get("target") != target:
                raise GraduateCatalogError(f"{cid}: scenario target differs from catalog")
            ws = (repo_root / sspec.get("workspace", "")).resolve()
            if ws != survey_build.resolve().parent:
                raise GraduateCatalogError(
                    f"{cid}: scenario must reuse scripts/fixtures/corpus/survey/sources"
                )

        referenced = set((spec.get("setup") or {}).get("patches") or [])
        for step in spec.get("steps") or []:
            if step.get("kind") == "apply_patch":
                referenced.add(step["patch"])
            if step.get("kind") == "swap_source":
                referenced.update(step.get("patches") or [])
        if referenced != set(entry.get("patches") or []):
            raise GraduateCatalogError(f"{cid}: catalog patches differ from scenario")
        for patch_rel in referenced:
            if not (repo_root / patch_rel).is_file():
                raise GraduateCatalogError(f"{cid}: missing patch {patch_rel}")

        steps = spec.get("steps") or []
        kinds = [s.get("kind") for s in steps]
        for req in ("verify", "revert", "compare_clean_vs_warm"):
            if req not in kinds:
                raise GraduateCatalogError(f"{cid}: scenario missing `{req}` step")
        has_fault = any(
            s.get("kind") == "verify"
            and s.get("mode") == "affected"
            and (s.get("expect") or {}).get("ok") is False
            for s in steps
        )
        if not has_fault:
            raise GraduateCatalogError(f"{cid}: scenario missing failing affected fault verify")

        np = entry.get("native_parity")
        if not isinstance(np, dict):
            raise GraduateCatalogError(f"{cid}: missing [integrations.native_parity] table")
        if np.get("ecosystem") not in ALLOWED_ECOSYSTEMS:
            raise GraduateCatalogError(f"{cid}: invalid ecosystem {np.get('ecosystem')!r}")
        if np.get("parser") not in ALLOWED_PARSERS:
            raise GraduateCatalogError(f"{cid}: invalid parser {np.get('parser')!r}")
        for idx, cmd in enumerate(np.get("setup_commands") or []):
            _validate_argv(cid, f"native_parity.setup_commands[{idx}]", cmd)
        for patch_rel in np.get("setup_patches") or []:
            if patch_rel not in referenced or not (repo_root / patch_rel).is_file():
                raise GraduateCatalogError(
                    f"{cid}: native_parity.setup_patches entry {patch_rel!r} must be a declared scenario patch"
                )
        _validate_argv(cid, "native_parity.test_command", np.get("test_command"))

        fault = np.get("fault_edit")
        if not isinstance(fault, dict):
            raise GraduateCatalogError(f"{cid}: missing native_parity.fault_edit")
        for k in ("path", "replace", "with"):
            if not isinstance(fault.get(k), str) or not fault[k]:
                raise GraduateCatalogError(f"{cid}: invalid native_parity.fault_edit.{k}")
        scen_fault = _find_scenario_fault_edit(spec)
        if scen_fault is None:
            raise GraduateCatalogError(f"{cid}: could not locate fault edit step in scenario")
        if (
            scen_fault.get("path") != fault["path"]
            or scen_fault.get("replace") != fault["replace"]
            or scen_fault.get("with") != fault["with"]
        ):
            raise GraduateCatalogError(
                f"{cid}: native_parity.fault_edit must match scenario fault edit step"
            )

        ci_gaps = entry.get("ci_gaps")
        if not isinstance(ci_gaps, list) or not ci_gaps:
            raise GraduateCatalogError(f"{cid}: must document at least one real ci_gaps entry")
        for g in ci_gaps:
            if not isinstance(g, dict) or not all(
                isinstance(g.get(k), str) and g[k] for k in ("category", "ci_command", "reason")
            ):
                raise GraduateCatalogError(f"{cid}: malformed ci_gaps item {g!r}")

    return catalog, pins


def collect_fixture_hashes(
    repo_root: Path = REPO_ROOT,
    catalog_path: Path = GRADUATES_CATALOG,
    survey_build: Path = SURVEY_SOURCES_BUILD,
    catalog: dict[str, Any] | None = None,
) -> dict[str, str]:
    if catalog is None:
        catalog, _ = validate_graduates(repo_root, catalog_path, survey_build)
    paths: set[Path] = {catalog_path, survey_build}
    for entry in catalog["integrations"]:
        paths.add(repo_root / entry["scenario"])
        for patch_rel in entry.get("patches") or []:
            paths.add(repo_root / patch_rel)
    hashes: dict[str, str] = {}
    for p in sorted(paths):
        rel = p.resolve().relative_to(repo_root.resolve()).as_posix()
        hashes[rel] = sha256_file(p)
    return hashes


def build_inventory(
    repo_root: Path = REPO_ROOT,
    catalog_path: Path = GRADUATES_CATALOG,
    survey_build: Path = SURVEY_SOURCES_BUILD,
) -> dict[str, Any]:
    catalog, pins = validate_graduates(repo_root, catalog_path, survey_build)
    entries: list[dict[str, Any]] = []
    ecosystems: dict[str, int] = {}
    rules_count: dict[str, int] = {}
    survey_rel = survey_build.resolve().relative_to(repo_root.resolve()).as_posix()

    for e in catalog["integrations"]:
        tname = e["source_targets"][0][3:]
        pin = pins[tname]
        eco = e["native_parity"]["ecosystem"]
        ecosystems[eco] = ecosystems.get(eco, 0) + 1
        for r in e["rules"]:
            rules_count[r] = rules_count.get(r, 0) + 1
        entries.append(
            {
                "tier": "graduates",
                "id": e["id"],
                "mode": "executable_scenario",
                "graduated_from": "survey",
                "upstream": e["upstream"],
                "ref": e["ref"],
                "ecosystem": eco,
                "tags": sorted(set(e["languages"]) | set(e["rules"]) | {eco}),
                "scenario": e["scenario"],
                "patches": list(e.get("patches") or []),
                "pins": [
                    {
                        "target": "//:" + pin.name,
                        "repo": pin.repo,
                        "rev": pin.rev,
                        "sha256": pin.sha256,
                        "build": survey_rel,
                    }
                ],
                "native_parity": {
                    "parser": e["native_parity"]["parser"],
                    "test_command": list(e["native_parity"]["test_command"]),
                    "setup_commands": [list(c) for c in (e["native_parity"].get("setup_commands") or [])],
                    "allow_loopback": bool(e["native_parity"].get("allow_loopback", False)),
                },
                "ci_gaps_count": len(e["ci_gaps"]),
                "scope_notes": e.get("scope_notes", ""),
            }
        )

    entries.sort(key=lambda row: row["id"])
    return {
        "version": 1,
        "tier": "graduates",
        "generated_by": "scripts/outcome-adoption/run.py inventory --write",
        "catalog": catalog_path.resolve().relative_to(repo_root.resolve()).as_posix(),
        "sources_build": survey_rel,
        "count": len(entries),
        "ecosystems": dict(sorted(ecosystems.items())),
        "rules": dict(sorted(rules_count.items())),
        "entries": entries,
    }


def render_inventory_json(inv: dict[str, Any]) -> str:
    return json.dumps(inv, indent=2, sort_keys=True) + "\n"
