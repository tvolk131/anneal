#!/usr/bin/env python3
"""Opt-in, local-only deployment contract study for examples/contracts-deploy.

Copies the example into a scratch workspace, then runs `anneal verify --full`
through a scripted sequence of edits:

  baseline -> compatible change with unchanged contract (cutoff)
  -> compatible change that alters the contract -> missing required env
  -> recovery -> mismatched port -> recovery -> omitted release asset
  -> recovery -> unchanged rerun

Only Anneal's fixed-output fetches (digest-pinned podinfo chart, Helm release
and PyYAML sdist) touch the network, and only on a cold store. Rendering,
parsing and checks run sealed with network denied. Nothing is deployed and no
cluster, registry or credential is contacted.

Usage (inside `nix develop`, so the Python toolchain manifest is present):
  python3 scripts/contracts-deploy/run.py [--anneal PATH] [--keep]
      [--jsonl docs/benchmarks/contracts-deploy.jsonl]
      [--summary docs/benchmarks/contracts-deploy-summary.json]
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import shutil
import subprocess
import sys
import time
from dataclasses import dataclass, field
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
EXAMPLE = REPO / "examples" / "contracts-deploy"
SCRATCH = REPO / "target" / "contracts" / "deploy"
LIMIT_BYTES = 700 * 1024 * 1024
CHECKS = ("//:env_contract", "//:port_contract", "//:asset_contract")
WATCHED = ("//:rendered", "//:deploy_contract", "//:release", *CHECKS)


@dataclass(frozen=True)
class Edit:
    path: str
    old: str
    new: str


@dataclass(frozen=True)
class Scenario:
    name: str
    edits: tuple[Edit, ...] = ()
    restore: bool = False
    expect_ok: bool = True
    expect_failed: tuple[str, ...] = ()
    expect_cached: tuple[str, ...] = ()
    note: str = ""
    delete: tuple[str, ...] = field(default=())


ENV_LINE = "  - name: ORDERS_REGION\n    value: local\n"
ASSET_SRC = '        "release/config/features.yaml",\n'

SCENARIOS: tuple[Scenario, ...] = (
    Scenario("baseline", note="cold or warm store; all three contracts hold"),
    Scenario(
        "compatible_replicas",
        edits=(Edit("deploy/values.yaml", "replicaCount: 2\n", "replicaCount: 3\n"),),
        expect_cached=CHECKS,
        note="manifest bytes change, normalized contract does not: checks are cut off",
    ),
    Scenario(
        "compatible_extra_env",
        edits=(Edit("deploy/values.yaml", ENV_LINE, ENV_LINE + "  - name: ORDERS_LOG_LEVEL\n    value: info\n"),),
        note="contract changes but stays compatible: checks rerun and pass",
    ),
    Scenario(
        "missing_required_env",
        restore=True,
        edits=(Edit("deploy/values.yaml", ENV_LINE, ""),),
        expect_ok=False,
        expect_failed=("//:env_contract",),
    ),
    Scenario("recover_env", restore=True, expect_cached=CHECKS, note="back to baseline contract digest"),
    Scenario(
        "mismatched_port",
        edits=(Edit("deploy/values.yaml", "  httpPort: 9898\n", "  httpPort: 8080\n"),),
        expect_ok=False,
        expect_failed=("//:port_contract",),
    ),
    Scenario("recover_port", restore=True, expect_cached=CHECKS),
    Scenario(
        "omitted_release_asset",
        edits=(Edit("BUILD.anneal", ASSET_SRC, ""),),
        delete=("release/config/features.yaml",),
        expect_ok=False,
        expect_failed=("//:asset_contract",),
    ),
    Scenario("recover_asset", restore=True, expect_cached=CHECKS),
    Scenario("unchanged_rerun", expect_cached=WATCHED, note="no edit: every watched action is a local hit"),
)


def find_anneal(explicit: str | None) -> Path:
    binary = Path(explicit) if explicit else REPO / "target/debug/anneal"
    if not binary.is_file() or not os.access(binary, os.X_OK):
        raise SystemExit(f"Anneal binary missing or not executable: {binary}")
    return binary.resolve()


def apply_edit(root: Path, edit: Edit) -> None:
    path = root / edit.path
    text = path.read_text(encoding="utf-8")
    if text.count(edit.old) != 1:
        raise SystemExit(f"edit anchor not unique in {edit.path}: {edit.old!r}")
    path.write_text(text.replace(edit.old, edit.new), encoding="utf-8")


def reset_workspace(ws: Path) -> None:
    for rel in ("BUILD.anneal", "anneal.toml"):
        shutil.copy2(EXAMPLE / rel, ws / rel)
    for sub in ("app", "deploy", "release", "checks"):
        if (ws / sub).exists():
            shutil.rmtree(ws / sub)
        shutil.copytree(EXAMPLE / sub, ws / sub)


def sanitize(text: str) -> str:
    for raw, label in ((str(SCRATCH), "<scratch>"), (str(REPO), "<repo>"), (str(Path.home()), "<home>")):
        text = text.replace(raw, label)
    return text


def summarize_actions(report: dict) -> dict[str, dict]:
    out: dict[str, dict] = {}
    for action in report.get("actions", []):
        label = action["action"].split(" ")[-1]
        if label not in WATCHED:
            continue
        out[label] = {
            "kind": action["action"].split(" ")[0],
            "cache": action["cache"],
            "code": action["code"],
            "message": sanitize((action.get("message") or "").strip())[:400],
        }
    return out


def evaluate(scenario: Scenario, ok: bool, actions: dict[str, dict]) -> list[str]:
    problems = []
    if ok != scenario.expect_ok:
        problems.append(f"verify ok={ok}, expected {scenario.expect_ok}")
    failed = sorted(k for k, v in actions.items() if v["code"] not in ("ok",))
    if sorted(scenario.expect_failed) != failed:
        problems.append(f"failed actions {failed}, expected {sorted(scenario.expect_failed)}")
    for label in scenario.expect_cached:
        if actions.get(label, {}).get("cache") != "local":
            problems.append(f"{label} cache={actions.get(label, {}).get('cache')}, expected local hit")
    return problems


def du(path: Path) -> int:
    total = 0
    for root, _dirs, files in os.walk(path):
        for f in files:
            p = Path(root) / f
            if not p.is_symlink():
                total += p.stat().st_size
    return total


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--anneal")
    ap.add_argument("--keep", action="store_true", help="keep target/contracts/deploy afterwards")
    ap.add_argument("--jsonl", type=Path)
    ap.add_argument("--summary", type=Path)
    args = ap.parse_args(argv)

    if "ANNEAL_TOOLCHAIN_MANIFEST" not in os.environ:
        raise SystemExit("run inside `nix develop` so the Python toolchain manifest is available")
    anneal = find_anneal(args.anneal)
    ws = SCRATCH / "ws"
    if ws.exists():
        shutil.rmtree(ws)
    ws.mkdir(parents=True)
    reset_workspace(ws)
    env = dict(os.environ)
    env.update({
        "ANNEAL_STORE_DIR": str(SCRATCH / "store"),
        "ANNEAL_TOOLCHAIN_CACHE": str(SCRATCH / "toolchains"),
        "XDG_CACHE_HOME": str(SCRATCH / "xdg"),
    })
    for secret in [k for k in env if k.startswith("ANNEAL_REMOTE") or k.endswith("_TOKEN") or k.startswith("KUBE")]:
        env.pop(secret)

    rows = []
    failures = 0
    peak = 0
    for index, scenario in enumerate(SCENARIOS):
        if scenario.restore:
            reset_workspace(ws)
        for edit in scenario.edits:
            apply_edit(ws, edit)
        for rel in scenario.delete:
            (ws / rel).unlink()
        start = time.monotonic()
        proc = subprocess.run(
            [str(anneal), "verify", "--full", "--json"],
            cwd=ws, env=env, capture_output=True, text=True, timeout=900,
        )
        elapsed = time.monotonic() - start
        try:
            report = json.loads(proc.stdout)
        except json.JSONDecodeError:
            report = {"ok": False, "actions": []}
        actions = summarize_actions(report)
        problems = evaluate(scenario, bool(report.get("ok")), actions)
        if proc.returncode != (0 if scenario.expect_ok else 1):
            problems.append(f"unexpected verify exit {proc.returncode}")
        if set(actions) != set(WATCHED):
            problems.append(f"missing actions {sorted(set(WATCHED) - set(actions))}")
        failures += bool(problems)
        peak = max(peak, du(SCRATCH))
        row = {
            "index": index,
            "scenario": scenario.name,
            "note": scenario.note,
            "exit": proc.returncode,
            "ok": bool(report.get("ok")),
            "expected_ok": scenario.expect_ok,
            "matched_expectation": not problems,
            "problems": problems,
            "elapsed_s": round(elapsed, 2),
            "executed": report.get("summary", {}).get("executed"),
            "local_hits": report.get("summary", {}).get("local_hits"),
            "actions": actions,
        }
        if not report.get("actions"):
            row["stderr_tail"] = sanitize(proc.stderr[-800:])
        rows.append(row)
        mark = "ok " if not problems else "BAD"
        print(f"[{mark}] {scenario.name:24s} verify_ok={row['ok']!s:5s} {elapsed:6.1f}s executed={row['executed']} hits={row['local_hits']}"
              + ("" if not problems else "  " + "; ".join(problems)), flush=True)
        if peak > LIMIT_BYTES:
            print(f"scratch exceeded {LIMIT_BYTES} bytes; stopping", file=sys.stderr)
            failures += 1
            break

    summary = {
        "study": "contracts-deploy",
        "date": time.strftime("%Y-%m-%d"),
        "platform": f"{platform.system().lower()}-{platform.machine()}",
        "anneal": sanitize(str(anneal)),
        "upstream": "stefanprodan/podinfo@6b7aab8a10d6ee8b895b0a5048f4ab0966ed29ff charts/podinfo (6.7.1)",
        "helm": "v3.16.4 (pinned archive toolchain)",
        "yaml_parser": "PyYAML 6.0.2 pure-Python (pinned sdist)",
        "scenarios": len(rows),
        "matched": sum(r["matched_expectation"] for r in rows),
        "peak_scratch_mib": round(peak / 1024 / 1024, 1),
        "deployment_or_cluster_access": False,
    }
    if args.jsonl:
        args.jsonl.write_text("".join(json.dumps(r, sort_keys=True) + "\n" for r in rows), encoding="utf-8")
    if args.summary:
        args.summary.write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(json.dumps(summary, sort_keys=True))
    if not args.keep:
        shutil.rmtree(SCRATCH, ignore_errors=True)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
