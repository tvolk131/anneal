#!/usr/bin/env python3
"""Before/after onboarding, readiness, and toolchain measurement across the 79 pinned repos.

Safety boundary:
- Reads existing archive cache (`target/field/adoption/archives`) strictly read-only.
- Verifies exact SHA-256 of every archive before safe extraction (`tarfile` data filter + traversal/size caps).
- Never executes repository code, build scripts, or host tools (`cargo`/`npm`/`pnpm`/`uv`/`pytest`).
- Extracts serially into `target/next/onboarding/work` and deletes each checkout immediately,
  keeping peak scratch far below 700 MiB.
"""

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tarfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CORPUS_PATH = ROOT / "scripts/field-adoption/corpus.json"
DEFAULT_ARCHIVES = ROOT / "target/field/adoption/archives"
DEFAULT_SCRATCH = ROOT / "target/next/onboarding"
MAX_UNPACK_BYTES = 120 * 1024 * 1024
MAX_MEMBERS = 25_000


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def safe_extract(archive: Path, expected_sha256: str, dest: Path) -> Path:
    actual = sha256_file(archive)
    if actual != expected_sha256:
        raise ValueError(f"SHA-256 mismatch for {archive.name}: {actual} != {expected_sha256}")
    if dest.exists():
        shutil.rmtree(dest)
    dest.mkdir(parents=True)
    total_size = 0
    with tarfile.open(archive, "r:gz") as tf:
        members = tf.getmembers()
        if len(members) > MAX_MEMBERS:
            raise ValueError(f"{archive.name}: too many entries ({len(members)})")
        for m in members:
            p = Path(m.name)
            if p.is_absolute() or ".." in p.parts:
                raise ValueError(f"{archive.name}: unsafe member path {m.name!r}")
            total_size += max(0, m.size)
            if total_size > MAX_UNPACK_BYTES:
                raise ValueError(f"{archive.name}: exceeds unpack cap")
            if sys.version_info < (3, 12) and not (m.isfile() or m.isdir()):
                raise ValueError(f"{archive.name}: unsupported member type {m.name!r}")
        if sys.version_info >= (3, 12):
            tf.extractall(dest, filter="data")
        else:
            tf.extractall(dest)
    entries = [p for p in dest.iterdir() if p.is_dir()]
    if len(entries) != 1:
        raise ValueError(f"{archive.name}: expected single top-level dir, got {len(entries)}")
    return entries[0]


def dir_size_bytes(path: Path) -> int:
    total = 0
    if not path.exists():
        return 0
    for root, _, files in os.walk(path):
        for fn in files:
            try:
                st = os.lstat(os.path.join(root, fn))
                total += st.st_size
            except OSError:
                pass
    return total


def run_cli(binary: Path, repo: Path, env: dict, args: list[str], timeout: int = 45) -> dict:
    t0 = time.monotonic()
    try:
        r = subprocess.run(
            [str(binary), "--workspace-root", str(repo), *args],
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout,
        )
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
            "stdout": r.stdout,
            "stderr": r.stderr,
            "timed_out": False,
        }
    except subprocess.TimeoutExpired:
        return {"rc": -1, "ms": timeout * 1000, "json": None, "stdout": "", "stderr": "timeout", "timed_out": True}


def inspect_repo(binary: Path, entry: dict, archives: Path, scratch: Path, base_env: dict) -> dict:
    rid = entry["id"]
    archive = archives / f"{rid}-{entry['commit'][:12]}.tar.gz"
    if not archive.is_file():
        raise FileNotFoundError(f"missing cached archive {archive} (do not fetch; read existing cache)")

    work_dir = scratch / "work" / rid
    home_dir = scratch / "home"
    store_dir = scratch / "store"
    home_dir.mkdir(parents=True, exist_ok=True)
    store_dir.mkdir(parents=True, exist_ok=True)

    repo = safe_extract(archive, entry["archive_sha256"], work_dir)
    live_bytes = dir_size_bytes(scratch)

    env = base_env.copy()
    env["ANNEAL_STORE_DIR"] = str(store_dir)
    env["HOME"] = str(home_dir)
    env["XDG_CONFIG_HOME"] = str(home_dir / "config")
    env["XDG_CACHE_HOME"] = str(home_dir / "cache")
    env.pop("ANNEAL_HOST_TOOLCHAINS", None)
    env.pop("ANNEAL_REMOTE_CACHE", None)

    try:
        init_dry = run_cli(binary, repo, env, ["init", "--dry-run", "--json"])
        doc_pre = run_cli(binary, repo, env, ["doctor", "--json"])
        tc_pre = run_cli(binary, repo, env, ["toolchain", "doctor", "--json"])

        ij = init_dry["json"] or {}
        d0 = doc_pre["json"] or {}
        t0 = tc_pre["json"] or {}

        report = ij.get("report", {})
        creates_build = bool(ij.get("summary", {}).get("creates_build"))

        post = None
        host_opt_in_written = False
        standalone_pnpm_hint_in_toml = False
        if creates_build:
            init_run = run_cli(binary, repo, env, ["init"])
            toml_path = repo / "anneal.toml"
            if toml_path.is_file():
                toml_txt = toml_path.read_text(errors="replace")
                host_opt_in_written = any(line.strip() == 'provider = "host"' for line in toml_txt.splitlines())
                standalone_pnpm_hint_in_toml = "anneal toolchain add pnpm " in toml_txt
            desc_post = run_cli(binary, repo, env, ["describe", "--json"])
            doc_post = run_cli(binary, repo, env, ["doctor", "--json"])
            tc_post = run_cli(binary, repo, env, ["toolchain", "doctor", "--json"])
            d1 = doc_post["json"] or {}
            t1 = tc_post["json"] or {}
            dj = desc_post["json"] or {}
            post = {
                "init_rc": init_run["rc"],
                "describe_ok": desc_post["rc"] == 0 and dj.get("ok") is True,
                "loaded_targets": len(dj.get("descriptions", [])),
                "loaded_rules": sorted({d.get("kind", "") for d in dj.get("descriptions", [])}),
                "doctor_rc": doc_post["rc"],
                "doctor_ok": d1.get("ok"),
                "doctor_verify_ready": d1.get("verify_ready"),
                "doctor_warnings": d1.get("warnings", []),
                "doctor_issues": d1.get("issues", []),
                "doctor_blockers": [b.get("code") for b in d1.get("blockers", [])],
                "doctor_next_steps": d1.get("next_steps", []),
                "tc_doctor_rc": tc_post["rc"],
                "tc_doctor_ready": t1.get("ready"),
                "tc_doctor_codes": [d.get("code") for d in t1.get("diagnostics", [])],
                "tc_plan_has_host_trust": any(
                    s.get("effect") == "local_only_host_trust" for s in t1.get("plan", [])
                ),
            }

        notes = ij.get("notes", [])
        next_steps = report.get("next_steps", [])
        gaps = report.get("remaining_gaps", [])
        skipped = report.get("skipped_projects", [])

        return {
            "id": rid,
            "repo": entry["repo"],
            "commit": entry["commit"],
            "archive_sha256": entry["archive_sha256"],
            "live_scratch_mib": round(live_bytes / (1024 * 1024), 2),
            "init_rc": init_dry["rc"],
            "creates_build": creates_build,
            "adopted_rules": sorted({t.get("rule", "") for t in report.get("adopted_targets", [])}),
            "init_verify_ready": report.get("verify_ready"),
            "init_dir_scan_truncated": report.get("dir_scan_truncated"),
            "init_import_scan_truncated": report.get("import_scan_truncated"),
            "init_gap_categories": sorted({g.get("category", "") for g in gaps}),
            "init_has_toolchain_conflict": any(
                g.get("category") == "toolchain" and "Conflicting" in g.get("summary", "")
                for g in gaps
            ),
            "init_notes_count": len(notes),
            "init_gitignore_lock_mentions": sum(
                1 for n in notes if ".gitignore" in n and any(k in n for k in ("Cargo.lock", "package-lock.json", "pnpm-lock.yaml", "uv.lock"))
            ),
            "init_next_steps": next_steps,
            "init_skipped_count": len(skipped),
            "init_pnpm_hint_misleading": any(
                h.get("preset") == "pnpm" and "anneal toolchain add pnpm" in h.get("command", "")
                for h in ij.get("toolchains", {}).get("hints", [])
            ),
            "host_opt_in_written": host_opt_in_written,
            "standalone_pnpm_hint_in_toml": standalone_pnpm_hint_in_toml,
            "pre_doctor_rc": doc_pre["rc"],
            "pre_doctor_verify_ready": d0.get("verify_ready"),
            "pre_doctor_warnings": d0.get("warnings", []),
            "pre_doctor_blockers": [b.get("code") for b in d0.get("blockers", [])],
            "pre_doctor_next_steps": d0.get("next_steps", []),
            "pre_tc_codes": [d.get("code") for d in t0.get("diagnostics", [])],
            "pre_tc_plan_has_host_trust": any(
                s.get("effect") == "local_only_host_trust" for s in t0.get("plan", [])
            ),
            "post": post,
        }
    finally:
        if work_dir.exists():
            shutil.rmtree(work_dir)


def summarize(rows: list[dict]) -> dict:
    scaffolded = [r for r in rows if r["creates_build"]]
    unscaffolded = [r for r in rows if not r["creates_build"]]
    pnpm_repos = [r for r in scaffolded if "pnpm_workspace" in r["adopted_rules"]]

    def has_prereq_before_verify(steps: list[str]) -> bool:
        if not steps:
            return False
        verify_idx = next(
            (
                i
                for i, s in enumerate(steps)
                if s.startswith("Run ") and "anneal verify" in s
            ),
            None,
        )
        prereq_idx = next(
            (
                i
                for i, s in enumerate(steps)
                if any(
                    k in s
                    for k in (
                        "cargo generate-lockfile",
                        "Align the `node` toolchain",
                        "align pnpm",
                        "uv lock",
                        "pnpm install",
                        "npm install --package-lock-only",
                    )
                )
            ),
            None,
        )
        return prereq_idx is not None and (verify_idx is None or prereq_idx < verify_idx)

    def has_concrete_unscaffolded_step(steps: list[str]) -> bool:
        return any(
            any(
                k in s
                for k in (
                    "npm install --package-lock-only",
                    "pnpm install",
                    "uv lock",
                    "vitest run",
                    "pinned binary wheels",
                    "pinned HTTPS",
                    "package-lock.json",
                    ".npmrc",
                    "Yarn/Bun",
                    "Go has no built-in",
                    "CMake",
                    "anneal rules",
                    "command_test",
                )
            )
            for s in steps
        )

    post_with_prereq_warn = [
        r
        for r in scaffolded
        if r["post"]
        and any(
            ("missing Cargo.lock" in w or "requests pnpm@" in w)
            for w in r["post"]["doctor_warnings"]
        )
    ]

    return {
        "total_repos": len(rows),
        "init_ok": sum(1 for r in rows if r["init_rc"] == 0),
        "scaffolded": len(scaffolded),
        "post_describe_ok": sum(1 for r in scaffolded if r["post"] and r["post"]["describe_ok"]),
        "post_doctor_ok": sum(1 for r in scaffolded if r["post"] and r["post"]["doctor_ok"]),
        "post_verify_ready_true": sum(1 for r in scaffolded if r["post"] and r["post"]["doctor_verify_ready"] is True),
        "post_verify_ready_false": sum(1 for r in scaffolded if r["post"] and r["post"]["doctor_verify_ready"] is False),
        "post_verify_ready_absent": sum(1 for r in scaffolded if r["post"] and r["post"]["doctor_verify_ready"] is None),
        "post_prereq_repos": len(post_with_prereq_warn),
        "post_prereq_doctor_ordered_step": sum(
            1 for r in post_with_prereq_warn if has_prereq_before_verify(r["post"]["doctor_next_steps"])
        ),
        "pre_doctor_catches_starter_prereq": sum(
            1
            for r in post_with_prereq_warn
            if any(c in ("cargo_missing_lockfile", "pnpm_version_mismatch") for c in r["pre_doctor_blockers"])
        ),
        "tc_doctor_pnpm_mismatch_detected": sum(
            1
            for r in pnpm_repos
            if r["post"] and "pnpm_version_mismatch" in r["post"]["tc_doctor_codes"]
        ),
        "tc_doctor_version_hints_conflict_repos": sum(
            1 for r in rows if "version_hints_conflict" in r["pre_tc_codes"]
        ),
        "init_toolchain_conflict_repos": sum(1 for r in rows if r["init_has_toolchain_conflict"]),
        "pnpm_misleading_add_hint_repos": sum(
            1 for r in pnpm_repos if r["init_pnpm_hint_misleading"] or r["standalone_pnpm_hint_in_toml"]
        ),
        "unscaffolded_with_concrete_init_step": sum(
            1 for r in unscaffolded if has_concrete_unscaffolded_step(r["init_next_steps"])
        ),
        "gitignore_lockfile_traps_detected": sum(
            1 for r in rows if r["init_gitignore_lock_mentions"] > 0
        ),
        "tc_doctor_uv_lock_missing_detected": sum(
            1 for r in rows if "uv_lock_missing" in r["pre_tc_codes"]
        ),
        "trpc_init_notes_count": next((r["init_notes_count"] for r in rows if r["id"] == "trpc"), None),
        "host_opt_in_written_count": sum(1 for r in rows if r["host_opt_in_written"]),
        "host_trust_in_tc_plan_count": sum(
            1
            for r in rows
            if r["pre_tc_plan_has_host_trust"]
            or (r["post"] and r["post"]["tc_plan_has_host_trust"])
        ),
        "peak_scratch_mib": max((r["live_scratch_mib"] for r in rows), default=0.0),
    }


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--binary", type=Path, required=True)
    ap.add_argument("--label", required=True)
    ap.add_argument("--archives", type=Path, default=DEFAULT_ARCHIVES)
    ap.add_argument("--scratch", type=Path, default=DEFAULT_SCRATCH / "corpus")
    ap.add_argument("--out", type=Path, required=True)
    args = ap.parse_args()

    binary = args.binary.resolve(strict=True)
    corpus = json.loads(CORPUS_PATH.read_text())["repos"]
    if args.scratch.exists():
        shutil.rmtree(args.scratch)
    args.scratch.mkdir(parents=True, exist_ok=True)

    rows = []
    t0 = time.monotonic()
    try:
        for idx, entry in enumerate(corpus, 1):
            row = inspect_repo(binary, entry, args.archives, args.scratch, os.environ)
            rows.append(row)
            if idx % 20 == 0 or idx == len(corpus):
                print(f"[{args.label}] {idx}/{len(corpus)} peak_scratch={row['live_scratch_mib']}MiB", flush=True)
    finally:
        if args.scratch.exists():
            shutil.rmtree(args.scratch)

    result = {
        "schema_version": 1,
        "label": args.label,
        "binary_sha256": sha256_file(binary),
        "toolchain_manifest_sha256": sha256_file(Path(os.environ["ANNEAL_TOOLCHAIN_MANIFEST"]))
        if os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST")
        else None,
        "elapsed_s": round(time.monotonic() - t0, 2),
        "summary": summarize(rows),
        "repos": rows,
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(result, indent=2) + "\n")
    print(json.dumps(result["summary"], indent=2))


if __name__ == "__main__":
    main()
