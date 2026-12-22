#!/usr/bin/env python3
"""Unified Anneal repository corpus: inventory, selection and run profiles.

Four tiers share one inventory and one selector:

- `core` and `wave`: reviewed, executable `anneal scenario` integrations
  (scripts/fixtures/corpus/{,wave/}catalog.toml, run by scripts/corpus/run.py).
- `survey`: 79 pinned adoption-survey repositories. Discovery only.
- `examples`: the nine contract examples checked offline by
  scripts/contracts/check.py.

    python3 -B scripts/corpus/corpus.py validate
    python3 -B scripts/corpus/corpus.py inventory --check
    python3 -B scripts/corpus/corpus.py list --tier survey --tag rust --shard 1/4
    python3 -B scripts/corpus/corpus.py run --profile ci --anneal target/debug/anneal --dry-run
"""

from __future__ import annotations

import argparse
import ast
import json
import os
import re
import subprocess
import sys
import time
import tomllib
from pathlib import Path
from typing import Any, Iterable

CORPUS_DIR = Path(__file__).resolve().parent
REPO_ROOT = CORPUS_DIR.parents[1]
if str(CORPUS_DIR) not in sys.path:
    sys.path.insert(0, str(CORPUS_DIR))

import run as corpus_run  # noqa: E402
import survey  # noqa: E402

TIERS = ("core", "wave", "survey", "examples")
PROFILES = CORPUS_DIR / "profiles.toml"
CONTRACTS_CHECK = REPO_ROOT / "scripts" / "contracts" / "check.py"
EXAMPLES_DIR = REPO_ROOT / "examples"
INVENTORY_SNAPSHOT = REPO_ROOT / "docs" / "benchmarks" / "next-corpus-inventory.json"
STEPS = ("validate", "unit", "analyze", "examples", "survey", "scenarios")
NEEDS_BINARY = {"analyze", "examples", "survey", "scenarios"}
SKIP_DIRS = {".anneal", ".git", ".venv", "node_modules", "target", "__pycache__"}
KV_RE = re.compile(r'(\w+)\s*=\s*"([^"]*)"')
REPO_RULE_RE = re.compile(r"\b(github_repository|git_repository)\s*\((.*?)\n\)", re.DOTALL)


class CorpusError(ValueError):
    """The unified corpus is inconsistent."""


def _rel(path: Path) -> str:
    return path.resolve().relative_to(REPO_ROOT.resolve()).as_posix()


# --------------------------------------------------------------------------
# Inventory
# --------------------------------------------------------------------------


def load_profiles(path: Path = PROFILES) -> dict[str, Any]:
    with path.open("rb") as fh:
        data = tomllib.load(fh)
    if data.get("version") != 1:
        raise CorpusError(f"{path}: unsupported version")
    expected = (data.get("tiers") or {}).get("expected") or {}
    if set(expected) != set(TIERS):
        raise CorpusError(f"{path}: [tiers].expected must name exactly {TIERS}")
    for name, prof in (data.get("profiles") or {}).items():
        steps = prof.get("steps") or []
        if not steps or any(s not in STEPS for s in steps) or len(set(steps)) != len(steps):
            raise CorpusError(f"{path}: profile {name!r} has invalid steps {steps!r}")
        if "survey" in steps and prof.get("survey_selection") not in ("smoke", "all"):
            raise CorpusError(f"{path}: profile {name!r} needs survey_selection smoke|all")
        if "scenarios" in steps and prof.get("scenario_cohort") not in ("core", "wave", "all"):
            raise CorpusError(f"{path}: profile {name!r} needs scenario_cohort core|wave|all")
    return data


def contract_cases(path: Path = CONTRACTS_CHECK) -> dict[str, tuple[str, list[str]]]:
    """Read CASES from scripts/contracts/check.py without importing it."""
    tree = ast.parse(path.read_text(encoding="utf-8"), filename=str(path))
    for node in tree.body:
        if isinstance(node, ast.Assign) and any(
            isinstance(t, ast.Name) and t.id == "CASES" for t in node.targets
        ):
            cases = ast.literal_eval(node.value)
            return {name: (src, list(checks)) for name, (src, checks) in cases.items()}
    raise CorpusError(f"{path}: no CASES table")


def workspace_label(build: Path, name: str) -> str:
    """Label of `name` relative to the nearest enclosing anneal.toml workspace."""
    pkg_dir = build.parent
    for root in (pkg_dir, *pkg_dir.parents):
        if (root / "anneal.toml").is_file():
            pkg = pkg_dir.relative_to(root).as_posix()
            return f"//{'' if pkg == '.' else pkg}:{name}"
        if root == REPO_ROOT:
            break
    raise CorpusError(f"{_rel(build)}: no enclosing anneal.toml workspace")


def parse_repo_rules(build: Path) -> list[dict[str, str]]:
    """Tolerant parse of github_repository/git_repository pins in one BUILD file."""
    pins = []
    for match in REPO_RULE_RE.finditer(build.read_text(encoding="utf-8")):
        kv = dict(KV_RE.findall(match.group(2)))
        repo = kv.get("repo") or re.sub(
            r"^https://github\.com/|\.git$", "", kv.get("remote", "")
        )
        if not kv.get("name") or not repo or not corpus_run.HEX40_RE.match(kv.get("rev", "")):
            raise CorpusError(f"{_rel(build)}: unpinned or malformed {match.group(1)}")
        digest = kv.get("sha256") or kv.get("sha512")
        if not digest:
            raise CorpusError(f"{_rel(build)}: {kv['name']} has no archive digest")
        pins.append({
            "target": workspace_label(build, kv["name"]),
            "repo": repo,
            "rev": kv["rev"],
            "sha256": digest,
            "build": _rel(build),
        })
    return pins


def example_builds(root: Path) -> list[Path]:
    found = []
    for cur, dirs, files in os.walk(root):
        dirs[:] = sorted(d for d in dirs if d not in SKIP_DIRS)
        for name in sorted(files):
            if name in ("BUILD", "BUILD.anneal"):
                found.append(Path(cur) / name)
    return found


def _pin_row(pin: corpus_run.SourcePin, build: Path) -> dict[str, str]:
    return {"target": "//:" + pin.name, "repo": pin.repo, "rev": pin.rev,
            "sha256": pin.sha256, "build": _rel(build)}


def load_inventory(repo_root: Path = REPO_ROOT) -> dict[str, Any]:
    entries: list[dict[str, Any]] = []
    for cohort, build in (("core", corpus_run.DEFAULT_SOURCES_BUILD), ("wave", corpus_run.WAVE_SOURCES_BUILD)):
        catalog, pins, _ = corpus_run.load_cohort(repo_root, cohort)
        for e in catalog["integrations"]:
            entries.append({
                "tier": cohort,
                "id": e["id"],
                "mode": "executable_scenario",
                "upstream": e["upstream"],
                "tags": sorted(set(e["languages"]) | set(e["rules"])),
                "scenario": e["scenario"],
                "pins": [_pin_row(pins[t[3:]], build) for t in e["source_targets"]],
            })

    survey.validate()
    repos, _ = survey.load_manifest()
    _, survey_pins = survey.load_survey()
    for r in repos:
        entries.append({
            "tier": "survey",
            "id": r.id,
            "mode": "discovery_only",
            "upstream": r.repo,
            "tags": [r.category],
            "archive_bytes": r.archive_bytes,
            "pins": [_pin_row(survey_pins[r.target_name], survey.SURVEY_BUILD)],
        })

    for name, (source, checks) in sorted(contract_cases().items()):
        root = EXAMPLES_DIR / f"contracts-{name}"
        if not root.is_dir():
            raise CorpusError(f"examples: missing {_rel(root)}")
        pins = [p for b in example_builds(root) for p in parse_repo_rules(b)]
        entries.append({
            "tier": "examples",
            "id": name,
            "mode": "offline_contract",
            "upstream": None,
            "tags": ["contracts"],
            "path": _rel(root),
            "edit": source,
            "expected": checks,
            "pins": pins,
        })
    return {"entries": entries, "overlaps": overlaps(entries)}


def overlaps(entries: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Group pins of the same upstream across tiers; fail on inconsistent digests."""
    by_repo: dict[str, list[dict[str, Any]]] = {}
    digests: dict[tuple[str, str], tuple[str, str]] = {}
    for e in entries:
        for p in e["pins"]:
            key = (p["repo"].lower(), p["rev"])
            where = f"{e['tier']}:{e['id']} {p['target']}"
            prior = digests.setdefault(key, (p["sha256"], where))
            if prior[0] != p["sha256"]:
                raise CorpusError(
                    f"{p['repo']}@{p['rev'][:12]} has different archive digests in {prior[1]} and {where}"
                )
            by_repo.setdefault(p["repo"].lower(), []).append(
                {"tier": e["tier"], "id": e["id"], "target": p["target"], "rev": p["rev"]}
            )
    groups = []
    for repo, refs in sorted(by_repo.items()):
        tiers = {r["tier"] for r in refs}
        if len(tiers) < 2:
            continue
        refs = sorted(refs, key=lambda r: (TIERS.index(r["tier"]), r["id"], r["target"]))
        revs = sorted({r["rev"] for r in refs})
        groups.append({
            "repo": repo,
            "relation": "shared_revision" if len(revs) == 1 else "distinct_revisions",
            "revisions": len(revs),
            "refs": refs,
        })
    return groups


def validate_inventory(inv: dict[str, Any], profiles: dict[str, Any]) -> dict[str, int]:
    counts = {t: sum(e["tier"] == t for e in inv["entries"]) for t in TIERS}
    expected = profiles["tiers"]["expected"]
    if counts != expected:
        raise CorpusError(f"tier sizes {counts} differ from profiles.toml {expected}")
    keys = [(e["tier"], e["id"]) for e in inv["entries"]]
    if len(keys) != len(set(keys)):
        raise CorpusError("duplicate tier/id in inventory")
    # Executable tiers must not run the same upstream twice (run.py also checks).
    exec_up = [e["upstream"].lower() for e in inv["entries"] if e["mode"] == "executable_scenario"]
    if len(exec_up) != len(set(exec_up)):
        raise CorpusError("an upstream appears in more than one executable integration")
    # Survey repositories are never an executable tier's revision in disguise.
    for g in inv["overlaps"]:
        tiers = {r["tier"] for r in g["refs"]}
        if "survey" in tiers and tiers & {"core", "wave"}:
            survey_revs = {r["rev"] for r in g["refs"] if r["tier"] == "survey"}
            exec_revs = {r["rev"] for r in g["refs"] if r["tier"] in ("core", "wave")}
            if survey_revs & exec_revs:
                raise CorpusError(f"{g['repo']}: survey pins a reviewed executable revision")
    return counts


def snapshot(inv: dict[str, Any], counts: dict[str, int]) -> str:
    entries = []
    for e in inv["entries"]:
        row = {k: e[k] for k in ("tier", "id", "mode", "upstream", "tags") if k in e}
        row["pins"] = [{k: p[k] for k in ("target", "repo", "rev", "sha256", "build")} for p in e["pins"]]
        for k in ("scenario", "path", "edit", "expected", "archive_bytes"):
            if k in e:
                row[k] = e[k]
        entries.append(row)
    doc = {
        "version": 1,
        "generated_by": "scripts/corpus/corpus.py inventory --write",
        "tiers": counts,
        "pins": sum(len(e["pins"]) for e in entries),
        "overlaps": inv["overlaps"],
        "entries": entries,
    }
    return json.dumps(doc, indent=1, sort_keys=True) + "\n"


def validate_all(profiles: dict[str, Any] | None = None, check_snapshot: bool = True) -> dict[str, Any]:
    profiles = profiles or load_profiles()
    corpus_run.load_cohort(REPO_ROOT, "all")
    survey_summary = survey.validate()
    inv = load_inventory()
    counts = validate_inventory(inv, profiles)
    if check_snapshot:
        if not INVENTORY_SNAPSHOT.is_file() or INVENTORY_SNAPSHOT.read_text(encoding="utf-8") != snapshot(inv, counts):
            raise CorpusError(
                f"stale {_rel(INVENTORY_SNAPSHOT)}; run `python3 -B scripts/corpus/corpus.py inventory --write`"
            )
    return {"tiers": counts, "overlaps": inv["overlaps"], "survey": survey_summary, "inventory": inv}


# --------------------------------------------------------------------------
# Selection
# --------------------------------------------------------------------------


def select_entries(
    entries: list[dict[str, Any]],
    *,
    tiers: Iterable[str] | None = None,
    only: Iterable[str] | None = None,
    tags: Iterable[str] | None = None,
    survey_selection: str = "all",
    sample: int | None = None,
    seed: int = 0,
    shard: tuple[int, int] | None = None,
) -> list[dict[str, Any]]:
    """Deterministic selection. Order is (tier order, id); shards partition it."""
    tiers = list(tiers or TIERS)
    unknown = set(tiers) - set(TIERS)
    if unknown:
        raise CorpusError(f"unknown tier(s): {sorted(unknown)}")
    items = [e for e in entries if e["tier"] in tiers]
    if survey_selection == "smoke":
        repos, _ = survey.load_manifest()
        smoke = {r.id for r in survey.smoke_selection(repos, survey.compute_overlaps(repos, survey.executable_pins()))}
        items = [e for e in items if e["tier"] != "survey" or e["id"] in smoke]
    elif survey_selection != "all":
        raise CorpusError(f"unknown survey selection {survey_selection!r}")
    if only:
        wanted = set(only)
        matched = {w for w in wanted for e in items if w in (e["id"], f"{e['tier']}:{e['id']}")}
        missing = wanted - matched
        if missing:
            raise CorpusError(f"unknown or filtered-out id(s): {sorted(missing)}")
        items = [e for e in items if e["id"] in wanted or f"{e['tier']}:{e['id']}" in wanted]
    if tags:
        tagset = {t.lower() for t in tags}
        items = [e for e in items if tagset & {t.lower() for t in e.get("tags", [])}]
    items.sort(key=lambda e: (TIERS.index(e["tier"]), e["id"]))
    items = survey.sample_items(items, sample, seed, key=lambda e: f"{e['tier']}:{e['id']}")
    return survey.apply_shard(items, shard)


# --------------------------------------------------------------------------
# Profiles
# --------------------------------------------------------------------------


def plan_profile(
    name: str,
    profiles: dict[str, Any],
    inv: dict[str, Any],
    *,
    anneal: Path | None,
    shard: tuple[int, int] | None,
    scratch: Path,
    out_dir: Path,
) -> list[dict[str, Any]]:
    prof = (profiles.get("profiles") or {}).get(name)
    if prof is None:
        raise CorpusError(f"unknown profile {name!r}; choose from {sorted(profiles.get('profiles') or {})}")
    py = sys.executable
    plan: list[dict[str, Any]] = []
    for step in prof["steps"]:
        row: dict[str, Any] = {"step": step}
        if step in NEEDS_BINARY and anneal is None:
            raise CorpusError(f"profile {name!r} step {step!r} needs --anneal")
        if step == "unit":
            row["argv"] = [py, "-B", "-m", "unittest", "discover", "-s", "scripts/corpus", "-p", "test_*.py"]
        elif step == "analyze":
            row["argv"] = [py, "-B", "scripts/corpus/survey.py", "check", "--anneal", str(anneal)]
        elif step == "examples":
            chosen = select_entries(inv["entries"], tiers=["examples"], shard=shard)
            row["ids"] = [e["id"] for e in chosen]
            row["argv"] = [py, "-B", _rel(CONTRACTS_CHECK), "--anneal", str(anneal), "--only", "<id>"]
        elif step == "survey":
            chosen = select_entries(
                inv["entries"], tiers=["survey"], survey_selection=prof["survey_selection"], shard=shard
            )
            row["ids"] = [e["id"] for e in chosen]
            row["selection"] = prof["survey_selection"]
            row["max_scratch_mib"] = prof.get("max_scratch_mib", survey.DEFAULT_MAX_SCRATCH_MIB)
            row["jsonl"] = str(out_dir / "survey.jsonl")
            row["commands"] = list(survey.DISCOVERY_COMMANDS)
        elif step == "scenarios":
            cohort = prof["scenario_cohort"]
            tiers = ["core", "wave"] if cohort == "all" else [cohort]
            chosen = select_entries(inv["entries"], tiers=tiers, shard=shard)
            row["ids"] = [e["id"] for e in chosen]
            row["argv"] = [
                py, "-B", "scripts/corpus/run.py", "--cohort", cohort, "--anneal", str(anneal),
                "--keep-going", "--jsonl", str(out_dir / "scenarios.jsonl"),
                "--scratch-dir", str(scratch / "scenarios"),
                "--max-scratch-mib", str(prof.get("scenario_max_scratch_mib", corpus_run.DEFAULT_MAX_SCRATCH_MIB)),
                "--timeout", str(prof.get("scenario_timeout_s", 600)),
                "--only", ",".join(row["ids"]),
            ]
            if "scenario_edit_seed" in prof:
                row["argv"].extend(["--edit-seed", str(prof["scenario_edit_seed"])])
            row["executes_reviewed_code"] = True
        plan.append(row)
    return plan


def run_step(
    row: dict[str, Any], prof: dict[str, Any], *, anneal: Path | None, scratch: Path, out_dir: Path
) -> dict[str, Any]:
    step = row["step"]
    t0 = time.monotonic()
    result: dict[str, Any] = {"step": step}
    timeout = prof.get("timeout_s", survey.DEFAULT_TIMEOUT_S)
    budget = prof.get("max_scratch_mib", survey.DEFAULT_MAX_SCRATCH_MIB)
    if step == "validate":
        summary = validate_all()
        result.update(ok=True, tiers=summary["tiers"], overlaps=len(summary["overlaps"]))
    elif step in ("unit", "analyze"):
        proc = subprocess.run(row["argv"], cwd=REPO_ROOT, capture_output=True, text=True)
        result.update(ok=proc.returncode == 0, rc=proc.returncode,
                      tail=(proc.stderr or proc.stdout)[-600:].strip())
    elif step == "examples":
        examples_tmp = scratch / "examples"
        examples_tmp.mkdir(parents=True, exist_ok=True)
        env = {k: v for k, v in os.environ.items() if not k.startswith(("ANNEAL_HOST_", "ANNEAL_REMOTE_"))}
        env.update(TMPDIR=str(examples_tmp.resolve()), GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
        cases = []
        for ex in row["ids"]:
            argv = [a if a != "<id>" else ex for a in row["argv"]]
            res = survey.run_bounded(
                argv, cwd=REPO_ROOT, env=env, timeout_s=timeout, watch=scratch,
                budget_bytes=budget * 1024 * 1024,
            )
            cases.append({
                "id": ex, "ok": res.rc == 0 and not res.over_budget, "rc": res.rc,
                "wall_ms": res.wall_ms, "peak_mib": round(res.peak_bytes / 1048576, 1),
                "detail": (res.stdout.strip().splitlines() or [""])[-1] if res.rc == 0
                else corpus_run.sanitize_text((res.stderr or res.stdout)[-400:], REPO_ROOT),
            })
            print(f"  examples {ex}: {'PASS' if cases[-1]['ok'] else 'FAIL'} {cases[-1]['detail']}", flush=True)
        survey._force_rmtree(examples_tmp)
        result.update(ok=all(c["ok"] for c in cases), cases=cases)
    elif step == "survey":
        repos, _ = survey.load_manifest()
        chosen = [r for r in repos if r.id in set(row["ids"])]
        records = survey.discover(
            chosen, anneal=anneal, scratch_root=scratch / "survey", budget_mib=row["max_scratch_mib"],
            timeout_s=timeout, jsonl=Path(row["jsonl"]),
        )
        failed = [r["id"] for r in records if not r["ok"]]
        result.update(ok=not failed, discovered=len(records) - len(failed), failed=failed,
                      jsonl=Path(row["jsonl"]).name)
    elif step == "scenarios":
        if not row["ids"]:
            result.update(ok=True, skipped="no scenarios in this shard")
        else:
            proc = subprocess.run(row["argv"], cwd=REPO_ROOT)
            result.update(ok=proc.returncode == 0, rc=proc.returncode)
    result["wall_ms"] = round((time.monotonic() - t0) * 1000)
    return result


def run_profile(
    name: str,
    *,
    anneal: Path | None,
    shard: tuple[int, int] | None,
    scratch: Path,
    out_dir: Path,
    dry_run: bool,
    allow_reviewed_execution: bool,
) -> int:
    profiles = load_profiles()
    inv = load_inventory()
    if anneal is not None:
        anneal = anneal.resolve()
    plan = plan_profile(name, profiles, inv, anneal=anneal, shard=shard, scratch=scratch, out_dir=out_dir)
    executes = any(r.get("executes_reviewed_code") for r in plan)
    if dry_run:
        print(json.dumps({"profile": name, "shard": shard, "plan": plan}, indent=1, default=str))
        return 0
    if executes and not allow_reviewed_execution:
        raise CorpusError(
            f"profile {name!r} runs reviewed scenario code in Anneal sandboxes; "
            "pass --allow-reviewed-execution to confirm"
        )
    if anneal is not None and any(r["step"] in NEEDS_BINARY for r in plan) and not os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST"):
        raise CorpusError("ANNEAL_TOOLCHAIN_MANIFEST is not set; run inside `nix develop`")
    prof = profiles["profiles"][name]
    out_dir.mkdir(parents=True, exist_ok=True)
    results = []
    for row in plan:
        print(f"== {row['step']}" + (f" ({len(row['ids'])} selected)" if "ids" in row else ""), flush=True)
        try:
            res = run_step(row, prof, anneal=anneal, scratch=scratch, out_dir=out_dir)
        except (CorpusError, survey.SurveyError, ValueError, FileNotFoundError) as exc:
            res = {"step": row["step"], "ok": False, "error": str(exc)}
        results.append(res)
        print(f"   {'PASS' if res['ok'] else 'FAIL'} {row['step']}" + (f": {res.get('error')}" if res.get("error") else ""), flush=True)
    summary = {"profile": name, "shard": list(shard) if shard else None,
               "ok": all(r["ok"] for r in results), "steps": results}
    (out_dir / "summary.json").write_text(
        json.dumps(corpus_run.sanitize_obj(summary, REPO_ROOT), indent=1, sort_keys=True) + "\n",
        encoding="utf-8",
    )
    return 0 if summary["ok"] else 1


# --------------------------------------------------------------------------
# CLI
# --------------------------------------------------------------------------


def _split(value: str | None) -> list[str] | None:
    return [x.strip() for x in value.split(",") if x.strip()] if value else None


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("validate", help="Offline validation of every tier and the inventory snapshot.")
    inv_p = sub.add_parser("inventory", help="Print, write or check the unified inventory snapshot.")
    group = inv_p.add_mutually_exclusive_group()
    group.add_argument("--write", action="store_true")
    group.add_argument("--check", action="store_true")
    group.add_argument("--overlaps", action="store_true", help="Print only cross-tier overlaps.")
    lst = sub.add_parser("list", help="List selected entries across tiers.")
    for p in (lst,):
        p.add_argument("--tier", help=f"Comma-separated tiers: {', '.join(TIERS)}.")
        p.add_argument("--only", help="Comma-separated ids, optionally tier-qualified (survey:ripgrep).")
        p.add_argument("--tag", help="Survey category, scenario language or rule, or `contracts`.")
        p.add_argument("--survey-selection", choices=("all", "smoke"), default="all")
        p.add_argument("--sample", type=int)
        p.add_argument("--seed", type=int, default=0)
        p.add_argument("--shard", type=survey.parse_shard)
        p.add_argument("--json", action="store_true")
    prof_p = sub.add_parser("run", help="Run a profile from scripts/corpus/profiles.toml.")
    prof_p.add_argument("--profile", required=True)
    prof_p.add_argument("--anneal", type=Path)
    prof_p.add_argument("--shard", type=survey.parse_shard)
    prof_p.add_argument("--scratch-dir", type=Path, default=survey.DEFAULT_SCRATCH)
    prof_p.add_argument("--out-dir", type=Path, default=REPO_ROOT / "target" / "corpus" / "results")
    prof_p.add_argument("--dry-run", action="store_true", help="Print the resolved plan and exit.")
    prof_p.add_argument("--allow-reviewed-execution", action="store_true",
                        help="Required for profiles that run the reviewed core/wave scenarios.")
    sub.add_parser("profiles", help="List profiles.")
    args = parser.parse_args(argv)

    try:
        if args.command == "validate":
            s = validate_all()
            print(f"OK: tiers {s['tiers']}; {len(s['overlaps'])} cross-tier upstream overlap(s); "
                  f"inventory snapshot current.")
            return 0
        if args.command == "profiles":
            for name, prof in load_profiles()["profiles"].items():
                print(f"{name:10s} {' -> '.join(prof['steps'])}\n           {prof.get('description', '')}")
            return 0
        if args.command == "inventory":
            profiles = load_profiles()
            inv = load_inventory()
            counts = validate_inventory(inv, profiles)
            text = snapshot(inv, counts)
            if args.write:
                INVENTORY_SNAPSHOT.write_text(text, encoding="utf-8")
                print(f"wrote {_rel(INVENTORY_SNAPSHOT)}")
            elif args.check:
                if not INVENTORY_SNAPSHOT.is_file() or INVENTORY_SNAPSHOT.read_text(encoding="utf-8") != text:
                    raise CorpusError(f"stale {_rel(INVENTORY_SNAPSHOT)}; rerun with --write")
                print(f"OK: {_rel(INVENTORY_SNAPSHOT)} is current")
            elif args.overlaps:
                for g in inv["overlaps"]:
                    refs = "; ".join(f"{r['tier']}:{r['id']} {r['target']} @{r['rev'][:12]}" for r in g["refs"])
                    print(f"{g['repo']:40s} {g['relation']:18s} {refs}")
            else:
                sys.stdout.write(text)
            return 0
        if args.command == "list":
            inv = load_inventory()
            items = select_entries(
                inv["entries"], tiers=_split(args.tier), only=_split(args.only), tags=_split(args.tag),
                survey_selection=args.survey_selection, sample=args.sample, seed=args.seed, shard=args.shard,
            )
            if args.json:
                print(json.dumps(items, indent=1, sort_keys=True))
            else:
                for e in items:
                    pins = ", ".join(f"{p['target']}@{p['rev'][:12]}" for p in e["pins"]) or "-"
                    print(f"{e['tier']:8s} {e['id']:22s} {e['mode']:19s} {e['upstream'] or e.get('path', ''):38s} {pins}")
                print(f"{len(items)} entr{'y' if len(items) == 1 else 'ies'}")
            return 0
        if args.command == "run":
            return run_profile(
                args.profile, anneal=args.anneal, shard=args.shard, scratch=args.scratch_dir,
                out_dir=args.out_dir, dry_run=args.dry_run,
                allow_reviewed_execution=args.allow_reviewed_execution,
            )
    except (CorpusError, survey.SurveyError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
