#!/usr/bin/env python3
"""Measure before/after onboarding and actual nonempty sandboxed verification
on a reviewed subset of digest-pinned public repositories.

Reviewed subset (all SHA-256 verified against scripts/field-adoption/corpus.json):
1. `dialoguer` (Rust cargo_workspace, ready out of the box)
2. `jinja` (Python python_workspace, ready out of the box)
3. `commander` (Node npm_workspace, ready out of the box; observes real TAP cases)
4. `anyhow` (Rust cargo_workspace missing Cargo.lock + .gitignore trap):
   measures honest blocker detection BEFORE prerequisite, then after explicit
   opt-in `cargo generate-lockfile` in the disposable copy measures `doctor`
   readiness transition (`verify_ready: false -> true`) and real sandboxed `verify`.
"""

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import time
from pathlib import Path

from measure_corpus import ROOT, CORPUS_PATH, DEFAULT_ARCHIVES, DEFAULT_SCRATCH, dir_size_bytes, safe_extract, sha256_file


REVIEWED = ["dialoguer", "jinja", "commander", "anyhow"]


def run_cmd(argv: list[str], cwd: Path, env: dict, timeout: int = 180) -> dict:
    t0 = time.monotonic()
    try:
        r = subprocess.run(argv, cwd=cwd, env=env, capture_output=True, text=True, timeout=timeout)
        elapsed_ms = int((time.monotonic() - t0) * 1000)
        parsed = None
        if r.stdout.strip().startswith("{"):
            try:
                parsed = json.loads(r.stdout)
            except json.JSONDecodeError:
                parsed = None
        return {
            "rc": r.returncode,
            "ms": elapsed_ms,
            "json": parsed,
            "stderr_tail": r.stderr[-400:],
            "timed_out": False,
        }
    except subprocess.TimeoutExpired:
        return {"rc": -1, "ms": timeout * 1000, "json": None, "stderr_tail": "timeout", "timed_out": True}


def summarize_verify(res: dict) -> dict:
    if res["timed_out"] or not res["json"]:
        return {"ok": False, "rc": res["rc"], "timed_out": res["timed_out"], "stderr_tail": res["stderr_tail"]}
    j = res["json"]
    if j.get("error"):
        return {"verified": False, "rc": res["rc"], "ms": res["ms"], "ok": False, "error": j["error"]}
    actions = j.get("actions", [])
    cases = [a["cases"] for a in actions if a.get("cases")]
    total = sum(c.get("total", 0) for c in cases)
    failed = sum(c.get("failed", 0) for c in cases)
    skipped = sum(c.get("skipped", 0) for c in cases)
    non_skipped = total - skipped
    verified = (
        res["rc"] == 0
        and j.get("complete") is True
        and j.get("ok") is True
        and non_skipped > 0
        and failed == 0
    )
    return {
        "verified": verified,
        "rc": res["rc"],
        "ms": res["ms"],
        "ok": j.get("ok"),
        "complete": j.get("complete"),
        "non_skipped_cases": non_skipped,
        "failed_cases": failed,
        "skipped_cases": skipped,
        "summary": j.get("summary"),
    }


def evaluate_repo(binary: Path, entry: dict, archives: Path, scratch: Path) -> dict:
    rid = entry["id"]
    archive = archives / f"{rid}-{entry['commit'][:12]}.tar.gz"
    work = (scratch / rid).resolve()
    repo = safe_extract(archive, entry["archive_sha256"], work / "src")
    store = (work / "store").resolve()
    home = (work / "home").resolve()
    home.mkdir(parents=True, exist_ok=True)
    store.mkdir(parents=True, exist_ok=True)

    env = os.environ.copy()
    env["ANNEAL_STORE_DIR"] = str(store)
    env["HOME"] = str(home)
    env["XDG_CONFIG_HOME"] = str(home / "config")
    env["XDG_CACHE_HOME"] = str(home / "cache")
    env.pop("ANNEAL_HOST_TOOLCHAINS", None)
    env.pop("ANNEAL_REMOTE_CACHE", None)

    def anneal(*args: str, timeout: int = 180) -> dict:
        return run_cmd([str(binary), "--workspace-root", str(repo), *args], repo, env, timeout=timeout)

    try:
        init_res = anneal("init")
        doc_res = anneal("doctor", "--json")
        dj = doc_res["json"] or {}
        row = {
            "id": rid,
            "repo": entry["repo"],
            "commit": entry["commit"],
            "archive_sha256": entry["archive_sha256"],
            "init_rc": init_res["rc"],
            "post_init_doctor": {
                "rc": doc_res["rc"],
                "ok": dj.get("ok"),
                "verify_ready": dj.get("verify_ready"),
                "issues": dj.get("issues", []),
                "blockers": [b.get("code") for b in dj.get("blockers", [])],
                "warnings": dj.get("warnings", []),
                "next_steps": dj.get("next_steps", []),
            },
        }

        if rid == "anyhow":
            # Measure actual verify BEFORE prerequisite (expected to fail because Cargo.lock is absent),
            # then apply the explicit opt-in prerequisite (`cargo generate-lockfile` using Nix cargo)
            # and measure doctor readiness transition + actual sandboxed nonempty suite!
            pre_verify = anneal("--jobs", "4", "verify", "--full", "--json", timeout=60)
            row["before_prereq_verify"] = summarize_verify(pre_verify)

            gen = run_cmd(["cargo", "generate-lockfile"], repo, env, timeout=90)
            row["opt_in_cargo_generate_lockfile_rc"] = gen["rc"]
            if gen["rc"] == 0:
                doc_after = anneal("doctor", "--json")
                da = doc_after["json"] or {}
                row["after_prereq_doctor"] = {
                    "rc": doc_after["rc"],
                    "ok": da.get("ok"),
                    "verify_ready": da.get("verify_ready"),
                    "blockers": [b.get("code") for b in da.get("blockers", [])],
                    "next_steps": da.get("next_steps", []),
                }
                cold = anneal("--jobs", "4", "verify", "--full", "--json", timeout=180)
                row["cold_verify"] = summarize_verify(cold)
                if row["cold_verify"].get("verified"):
                    repeat = anneal("--jobs", "4", "verify", "--full", "--json", timeout=120)
                    row["repeat_verify"] = summarize_verify(repeat)
        else:
            cold = anneal("--jobs", "4", "verify", "--full", "--json", timeout=180)
            row["cold_verify"] = summarize_verify(cold)
            if row["cold_verify"].get("verified"):
                repeat = anneal("--jobs", "4", "verify", "--full", "--json", timeout=120)
                row["repeat_verify"] = summarize_verify(repeat)

        row["peak_scratch_mib"] = round(dir_size_bytes(scratch) / (1024 * 1024), 2)
        return row
    finally:
        if work.exists():
            shutil.rmtree(work)


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--binary", type=Path, required=True)
    ap.add_argument("--label", required=True)
    ap.add_argument("--archives", type=Path, default=DEFAULT_ARCHIVES)
    ap.add_argument("--scratch", type=Path, default=DEFAULT_SCRATCH / "verify-subset")
    ap.add_argument("--out", type=Path, required=True)
    args = ap.parse_args()

    binary = args.binary.resolve(strict=True)
    scratch = args.scratch.resolve()
    corpus = {r["id"]: r for r in json.loads(CORPUS_PATH.read_text())["repos"]}
    if scratch.exists():
        shutil.rmtree(scratch)
    scratch.mkdir(parents=True, exist_ok=True)

    rows = []
    try:
        for rid in REVIEWED:
            row = evaluate_repo(binary, corpus[rid], args.archives.resolve(), scratch)
            print(f"[{args.label}] {rid}: cold={row.get('cold_verify')} repeat={row.get('repeat_verify')}", flush=True)
            rows.append(row)
    finally:
        if scratch.exists():
            shutil.rmtree(scratch)

    out = {
        "schema_version": 1,
        "label": args.label,
        "platform": f"{os.uname().sysname.lower()}-{os.uname().machine.lower()}",
        "binary_sha256": sha256_file(binary),
        "toolchain_manifest_sha256": sha256_file(Path(os.environ["ANNEAL_TOOLCHAIN_MANIFEST"]))
        if os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST")
        else None,
        "repos": rows,
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(out, indent=2) + "\n")


if __name__ == "__main__":
    main()
