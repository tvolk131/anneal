#!/usr/bin/env python3
"""Paired upstream scenario benchmark runner (`anneal scenario`).

Reuses existing digest-pinned upstream scenarios from
`scripts/fixtures/corpus/catalog.toml` and `scripts/fixtures/corpus/scenarios/*.toml`.
Runs one project at a time, interleaving strategies across rounds (AB / BA),
with a live temporary-disk usage monitor enforcing the ~1 GB temporary cap and
immediate cleanup after each trial.
"""

from __future__ import annotations

import json
import re
import shutil
import subprocess
import tempfile
import threading
import time
import tomllib
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from offline_workflows import interleaved_order
from preflight import (
    POLICY_NAME_FOR_STRATEGY,
    anneal_policy_prefix,
    clean_anneal_env,
    dir_size_bytes,
    host_loadavg,
    sanitize_obj,
    sanitize_text,
    sha256_file,
)

DEFAULT_UPSTREAM_PROJECTS = ("unified", "lz4", "click")

HEX40_RE = re.compile(r"^[0-9a-f]{40}$")
HEX64_RE = re.compile(r"^[0-9a-f]{64}$")
GITHUB_REPO_BLOCK_RE = re.compile(r"github_repository\s*\((.*?)\)", re.DOTALL)
KV_STR_RE = re.compile(r'(\w+)\s*=\s*"([^"]+)"')


@dataclass(frozen=True)
class SourcePin:
    name: str
    repo: str
    rev: str
    sha256: str


def parse_source_pins(build_path: Path) -> dict[str, SourcePin]:
    text = build_path.read_text(encoding="utf-8")
    pins: dict[str, SourcePin] = {}
    for match in GITHUB_REPO_BLOCK_RE.finditer(text):
        kv = dict(KV_STR_RE.findall(match.group(1)))
        for field in ("name", "repo", "rev", "sha256"):
            if field not in kv:
                raise ValueError(f"{build_path}: github_repository missing `{field}`")
        if not HEX40_RE.match(kv["rev"]):
            raise ValueError(f"{build_path}: target {kv['name']!r} rev is not 40-hex")
        if not HEX64_RE.match(kv["sha256"]):
            raise ValueError(f"{build_path}: target {kv['name']!r} sha256 is not 64-hex")
        pins[kv["name"]] = SourcePin(
            name=kv["name"], repo=kv["repo"], rev=kv["rev"], sha256=kv["sha256"]
        )
    return pins


def load_selected_entries(
    repo_root: Path,
    project_ids: list[str],
    catalog_path: Path | None = None,
    sources_build: Path | None = None,
) -> tuple[list[dict[str, Any]], dict[str, SourcePin], dict[str, str]]:
    """Load and validate selected upstream corpus entries and collect fixture SHA-256s."""
    cat_path = catalog_path or (repo_root / "scripts" / "fixtures" / "corpus" / "catalog.toml")
    src_path = sources_build or (
        repo_root / "scripts" / "fixtures" / "corpus" / "sources" / "BUILD.anneal"
    )
    with cat_path.open("rb") as fh:
        catalog = tomllib.load(fh)
    if catalog.get("version") != 1:
        raise ValueError(f"Unsupported catalog version: {catalog.get('version')!r}")
    pins = parse_source_pins(src_path)

    by_id = {e["id"]: e for e in catalog.get("integrations") or []}
    selected: list[dict[str, Any]] = []
    fixture_paths: set[Path] = {cat_path, src_path}

    for pid in project_ids:
        if pid not in by_id:
            raise ValueError(
                f"Unknown corpus project {pid!r}; known: {sorted(by_id.keys())}"
            )
        entry = by_id[pid]
        scen_path = repo_root / entry["scenario"]
        if not scen_path.is_file():
            raise FileNotFoundError(f"Missing scenario file {entry['scenario']}")
        with scen_path.open("rb") as fh:
            spec = tomllib.load(fh)
        if spec.get("version") != 1:
            raise ValueError(f"{pid}: scenario version must be 1")
        for target in entry.get("source_targets") or []:
            if not target.startswith("//:") or target[3:] not in pins:
                raise ValueError(f"{pid}: unpinned source target {target!r}")
        fixture_paths.add(scen_path)
        for patch_rel in entry.get("patches") or []:
            pp = repo_root / patch_rel
            if not pp.is_file():
                raise FileNotFoundError(f"{pid}: missing patch {patch_rel}")
            fixture_paths.add(pp)
        selected.append(entry)

    hashes: dict[str, str] = {}
    for p in sorted(fixture_paths):
        rel = p.resolve().relative_to(repo_root.resolve()).as_posix()
        hashes[rel] = sha256_file(p)

    return selected, pins, hashes


def _summarize_verify_obs(obs: dict[str, Any]) -> dict[str, Any]:
    actions = obs.get("actions") or []
    total_cases = sum((a.get("cases") or {}).get("total", 0) for a in actions)
    failed_cases = sum((a.get("cases") or {}).get("failed", 0) for a in actions)
    skipped_cases = sum((a.get("cases") or {}).get("skipped", 0) for a in actions)
    failed_actions = [a["action"] for a in actions if a.get("code") != "ok"]
    summary = obs.get("summary") or {}
    digests: dict[str, dict[str, str]] = {}
    for a in actions:
        od = a.get("output_digests")
        if isinstance(od, dict) and od:
            digests[a["action"]] = {str(k): str(v) for k, v in sorted(od.items())}
    return {
        "ok": obs.get("ok"),
        "complete": obs.get("complete"),
        "mode": obs.get("mode"),
        "wall_ms": obs.get("wall_ms"),
        "executed": summary.get("executed", 0),
        "local_hits": summary.get("local_hits", 0),
        "remote_hits": summary.get("remote_hits", 0),
        "skipped": summary.get("skipped", 0),
        "cases_total": total_cases,
        "cases_failed": failed_cases,
        "cases_skipped": skipped_cases,
        "failed_actions": failed_actions,
        "native_checks_count": obs.get("native_checks_count", 0),
        "output_digests": digests,
    }


def summarize_upstream_report(
    *,
    entry: dict[str, Any],
    pins: dict[str, SourcePin],
    strategy: str,
    round_idx: int,
    order_index: int,
    report: dict[str, Any],
    exit_code: int,
    outer_wall_ms: float,
    peak_scratch_bytes: int,
    disk_cap_exceeded: bool,
    load_before: list[float] | None,
    load_after: list[float] | None,
    repo_root: Path,
) -> dict[str, Any]:
    baseline_obs: dict[str, Any] | None = None
    fault_obs: dict[str, Any] | None = None
    dep_obs: dict[str, Any] | None = None
    parity_obs: dict[str, Any] | None = None
    steps_summary: list[dict[str, Any]] = []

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
            vs = _summarize_verify_obs(det["verify"])
            s_row["verify"] = vs
            if baseline_obs is None and vs.get("mode") == "full" and vs.get("ok"):
                baseline_obs = vs
            elif vs.get("ok") is False and fault_obs is None:
                fault_obs = vs
            elif (
                vs.get("mode") == "affected"
                and vs.get("ok") is True
                and dep_obs is None
            ):
                dep_obs = vs
        elif "warm" in det and "clean" in det:
            warm_s = _summarize_verify_obs(det["warm"])
            clean_s = _summarize_verify_obs(det["clean"])
            parity_obs = {
                "parity_ok": det.get("parity_ok"),
                "warm": warm_s,
                "clean": clean_s,
            }
            s_row["parity"] = parity_obs
        steps_summary.append(s_row)

    complete = bool(
        baseline_obs
        and baseline_obs["complete"]
        and baseline_obs["cases_total"]
        and fault_obs
        and fault_obs["complete"]
        and fault_obs["failed_actions"]
        and fault_obs["cases_failed"]
        and parity_obs
        and parity_obs["parity_ok"]
        and parity_obs["warm"]["local_hits"]
        and all(
            side["ok"] and side["complete"]
            for side in (parity_obs["warm"], parity_obs["clean"])
        )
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

    clean_digests = (
        (parity_obs.get("clean") or {}).get("output_digests") or {}
        if parity_obs
        else {}
    )
    warm_digests = (
        (parity_obs.get("warm") or {}).get("output_digests") or {}
        if parity_obs
        else {}
    )

    record = {
        "record_type": "upstream_trial",
        "project": entry["id"],
        "upstream": entry["upstream"],
        "ref": entry["ref"],
        "languages": entry["languages"],
        "rules": entry["rules"],
        "scenario": entry["scenario"],
        "source_pins": source_pins,
        "strategy": strategy,
        "policy": POLICY_NAME_FOR_STRATEGY.get(strategy),
        "round": round_idx,
        "order_index": order_index,
        "exit_code": exit_code,
        "ok": (
            report.get("ok") is True
            and exit_code == 0
            and complete
            and not disk_cap_exceeded
        ),
        "wall_ms": report.get("wall_ms", outer_wall_ms),
        "outer_wall_ms": outer_wall_ms,
        "baseline_wall_ms": baseline_obs.get("wall_ms") if baseline_obs else None,
        "fault_wall_ms": fault_obs.get("wall_ms") if fault_obs else None,
        "warm_wall_ms": (parity_obs.get("warm") or {}).get("wall_ms") if parity_obs else None,
        "clean_wall_ms": (parity_obs.get("clean") or {}).get("wall_ms") if parity_obs else None,
        "baseline_cases": baseline_obs.get("cases_total", 0) if baseline_obs else 0,
        "fault_cases_failed": fault_obs.get("cases_failed", 0) if fault_obs else 0,
        "warm_local_hits": (parity_obs.get("warm") or {}).get("local_hits", 0) if parity_obs else 0,
        "clean_executed": (parity_obs.get("clean") or {}).get("executed", 0) if parity_obs else 0,
        "parity_ok": parity_obs.get("parity_ok") if parity_obs else False,
        "clean_output_digests": clean_digests,
        "warm_output_digests": warm_digests,
        "peak_scratch_bytes": peak_scratch_bytes,
        "disk_cap_exceeded": disk_cap_exceeded,
        "loadavg_before": load_before,
        "loadavg_after": load_after,
        "steps": steps_summary,
        **({"error": report["error"]} if report.get("error") else {}),
    }
    if disk_cap_exceeded:
        record["error"] = (
            f"Temporary scratch disk exceeded cap ({peak_scratch_bytes / (1024 * 1024):.1f} MiB)"
        )
    elif not complete and report.get("ok"):
        record["error"] = "Missing required baseline, fault, or clean/warm parity evidence"
    return sanitize_obj(record, repo_root)


def run_single_upstream_trial(
    *,
    entry: dict[str, Any],
    pins: dict[str, SourcePin],
    strategy: str,
    round_idx: int,
    order_index: int,
    anneal_bin: Path,
    repo_root: Path,
    scratch_root: Path,
    timeout_s: int = 600,
    max_temp_mib: int = 1024,
) -> dict[str, Any]:
    scratch_root.mkdir(parents=True, exist_ok=True)
    scenario_tmp = Path(
        tempfile.mkdtemp(
            prefix=f"upstream-{entry['id']}-{strategy}-r{round_idx}-",
            dir=scratch_root.resolve(),
        )
    )
    policy = POLICY_NAME_FOR_STRATEGY.get(strategy)
    env = clean_anneal_env(policy=policy, tmpdir=scenario_tmp)
    cmd = (
        anneal_policy_prefix(anneal_bin, policy)
        + ["scenario", entry["scenario"], "--json"]
    )
    max_bytes = max_temp_mib * 1024 * 1024
    peak_bytes = 0
    cap_exceeded = False
    stop_evt = threading.Event()
    load_before = host_loadavg()

    start = time.monotonic()
    proc: subprocess.Popen[str] | None = None
    try:
        proc = subprocess.Popen(
            cmd,
            cwd=repo_root,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )

        def _monitor_disk() -> None:
            nonlocal peak_bytes, cap_exceeded
            while not stop_evt.is_set():
                sz = dir_size_bytes(scenario_tmp)
                if sz > peak_bytes:
                    peak_bytes = sz
                if sz > max_bytes:
                    cap_exceeded = True
                    if proc is not None and proc.poll() is None:
                        proc.terminate()
                    break
                stop_evt.wait(0.25)

        mon = threading.Thread(target=_monitor_disk, daemon=True)
        mon.start()
        try:
            stdout, stderr = proc.communicate(timeout=timeout_s)
            returncode = proc.returncode
        except subprocess.TimeoutExpired:
            proc.kill()
            stdout, stderr = proc.communicate()
            returncode = 124
            stop_evt.set()
            mon.join(timeout=2.0)
            outer_wall_ms = round((time.monotonic() - start) * 1000, 1)
            load_after = host_loadavg()
            return summarize_upstream_report(
                entry=entry,
                pins=pins,
                strategy=strategy,
                round_idx=round_idx,
                order_index=order_index,
                report={
                    "ok": False,
                    "error": f"scenario timed out after {timeout_s}s",
                    "steps": [],
                },
                exit_code=returncode,
                outer_wall_ms=outer_wall_ms,
                peak_scratch_bytes=peak_bytes,
                disk_cap_exceeded=cap_exceeded,
                load_before=load_before,
                load_after=load_after,
                repo_root=repo_root,
            )

        stop_evt.set()
        mon.join(timeout=2.0)
        final_sz = dir_size_bytes(scenario_tmp)
        if final_sz > peak_bytes:
            peak_bytes = final_sz
        outer_wall_ms = round((time.monotonic() - start) * 1000, 1)
        load_after = host_loadavg()

        stdout_s = (stdout or "").strip()
        if stdout_s:
            try:
                report = json.loads(stdout_s)
            except json.JSONDecodeError:
                report = {
                    "ok": False,
                    "error": sanitize_text(
                        (stderr or stdout_s)[-1200:], repo_root
                    ),
                    "steps": [],
                }
        else:
            report = {
                "ok": False,
                "error": sanitize_text((stderr or "")[-1200:], repo_root),
                "steps": [],
            }

        return summarize_upstream_report(
            entry=entry,
            pins=pins,
            strategy=strategy,
            round_idx=round_idx,
            order_index=order_index,
            report=report,
            exit_code=returncode,
            outer_wall_ms=outer_wall_ms,
            peak_scratch_bytes=peak_bytes,
            disk_cap_exceeded=cap_exceeded,
            load_before=load_before,
            load_after=load_after,
            repo_root=repo_root,
        )
    finally:
        stop_evt.set()
        shutil.rmtree(scenario_tmp, ignore_errors=True)


def run_upstream_benchmarks(
    *,
    entries: list[dict[str, Any]],
    pins: dict[str, SourcePin],
    strategies: list[str],
    anneal_bin: Path,
    repo_root: Path,
    scratch_root: Path,
    rounds: int = 2,
    timeout_s: int = 600,
    max_temp_mib: int = 1024,
    on_record: Any = None,
) -> list[dict[str, Any]]:
    """Run selected upstream projects serially, one project at a time, with paired interleaving."""
    records: list[dict[str, Any]] = []
    for p_idx, entry in enumerate(entries, 1):
        for r in range(1, rounds + 1):
            order = interleaved_order(strategies, r)
            for o_idx, strat in enumerate(order):
                print(
                    f"[upstream {p_idx}/{len(entries)}] {entry['id']} "
                    f"round {r}/{rounds} strategy={strat}...",
                    flush=True,
                )
                rec = run_single_upstream_trial(
                    entry=entry,
                    pins=pins,
                    strategy=strat,
                    round_idx=r,
                    order_index=o_idx,
                    anneal_bin=anneal_bin,
                    repo_root=repo_root,
                    scratch_root=scratch_root,
                    timeout_s=timeout_s,
                    max_temp_mib=max_temp_mib,
                )
                records.append(rec)
                if on_record is not None:
                    on_record(rec)
                status = "PASS" if rec["ok"] else f"FAIL (rc={rec['exit_code']})"
                peak_mib = rec["peak_scratch_bytes"] / (1024 * 1024)
                print(
                    f"  -> {status} total={rec['wall_ms'] / 1000:.2f}s "
                    f"warm={((rec['warm_wall_ms'] or 0) / 1000):.2f}s "
                    f"clean={((rec['clean_wall_ms'] or 0) / 1000):.2f}s "
                    f"peak_tmp={peak_mib:.1f} MiB",
                    flush=True,
                )
    return records
