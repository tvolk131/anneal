#!/usr/bin/env python3
"""Opt-in FastAPI -> OpenAPI -> TypeScript verification and native-parity runner.

Exercises the real digest-pinned upstream `fastapi/full-stack-fastapi-template`
0.8.0 repository with the real Anneal CLI, real `@hey-api/openapi-ts` client
generator, real `tsc -p tsconfig.build.json` frontend typecheck, and real
offline SQLite FastAPI `pytest` suite across six phases:

  clean         verify --full, setup, setup --check (frontend/src/client/ out of Git)
  cutoff        internal-only backend route edit (byte-identical openapi.json):
                backend check/generate/test execute; both openapi-ts and tsc hit cache
  compatible    additive optional field on ItemPublic: openapi-ts and tsc re-run and
                pass; setup --check reports STALE; setup writes new field
  breaking      rename ItemBase.description -> details: backend OpenAPI export,
                backend pytest (4/4), and openapi-ts all succeed; ONLY frontend tsc
                fails with real TS2339/TS2353 diagnostics
  recovery      restored models.py (+ newline): openapi-ts and tsc hit cache;
                setup restores exact clean client tree bytes
  native_parity fresh native checkout (uv + openapi-ts + tsc + pytest outside Anneal)
                verifies byte-for-byte OpenAPI & client parity and matching verdicts
                on clean, compatible, and breaking edits

Run inside `nix develop`:
  nix develop --command python3 scripts/contracts-openapi/run.py \\
    --anneal target/debug/anneal --out docs/benchmarks/contracts-openapi.jsonl

Replay recorded evidence offline (no Anneal binary or network required):
  nix develop --command python3 scripts/contracts-openapi/run.py \\
    --replay docs/benchmarks/contracts-openapi.jsonl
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
from dataclasses import dataclass
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[2]
EXAMPLE_DIR = ROOT / "examples" / "contracts-openapi"
SOURCES_DIR = EXAMPLE_DIR / "sources"
OVERLAY_DIR = EXAMPLE_DIR / "overlay"
CORPUS_PATCH = ROOT / "scripts" / "fixtures" / "corpus" / "patches" / "fastapi-adopt.patch"
DEFAULT_ANNEAL = ROOT / "target" / "debug" / "anneal"
DEFAULT_SCRATCH = ROOT / "target" / "contracts" / "openapi"
MAX_SCRATCH_MIB = 1600

EXPECTED_PIN = {
    "name": "fastapi_0_8_0",
    "repo": "fastapi/full-stack-fastapi-template",
    "rev": "2eb8f5b624e60d4074318dec6f33400080eceef9",
    "sha256": "a4db2e35a6e6fb9b4d084be155b63a6878a2ef3f0786d6b704bcbe0569eacca4",
}
EXPECTED_PY313_LOCK_PATCH_SHA256 = (
    "aa32f682aa7665d853b73b3929ffe7434562b9e49c385bc28634e05981b8cc43"
)

ANNEAL_PHASES = ["clean", "cutoff", "compatible", "breaking", "recovery"]
NATIVE_SUBPHASES = ["clean", "compatible", "breaking"]
HIT = {"local", "remote"}
BACKEND_CASES = 4
COMPATIBLE_MARKER = "summary?:"
EXPECTED_BREAKING_CODES = {"TS2339", "TS2353"}
EXPECTED_BREAKING_FILES = {
    "src/components/Items/AddItem.tsx",
    "src/components/Items/EditItem.tsx",
    "src/routes/_layout/items.tsx",
}

SYNTHETIC_APP_ENV = {
    "ENVIRONMENT": "production",
    "PROJECT_NAME": "Full Stack FastAPI Project",
    "POSTGRES_SERVER": "localhost",
    "POSTGRES_USER": "postgres",
    "POSTGRES_PASSWORD": "synthetic-check-password",
    "POSTGRES_DB": "app",
    "SECRET_KEY": "synthetic-check-secret",
    "FIRST_SUPERUSER": "admin@example.com",
    "FIRST_SUPERUSER_PASSWORD": "synthetic-check-password",
}

OPENAPI_EXPORT_CODE = (
    "import json, pathlib, app.main; "
    "pathlib.Path('openapi.json').write_text("
    "json.dumps(app.main.app.openapi(), sort_keys=True), encoding='utf-8')"
)

# Each edit is (workspace-relative path, before, after). `before` must occur once.
EDITS: dict[str, tuple[str, str, str]] = {
    "cutoff": (
        "backend/app/api/routes/items.py",
        "    if current_user.is_superuser:\n",
        "    # Internal-only query comment (byte-identical OpenAPI contract)\n"
        "    if current_user.is_superuser:\n",
    ),
    "compatible": (
        "backend/app/models.py",
        "class ItemPublic(ItemBase):\n    id: uuid.UUID\n    owner_id: uuid.UUID\n",
        "class ItemPublic(ItemBase):\n    id: uuid.UUID\n    owner_id: uuid.UUID\n"
        "    summary: str | None = None\n",
    ),
    "breaking": (
        "backend/app/models.py",
        "    description: str | None = Field(default=None, max_length=255)\n",
        "    details: str | None = Field(default=None, max_length=255)\n",
    ),
}

HEX40_RE = re.compile(r"^[0-9a-f]{40}$")
HEX64_RE = re.compile(r"^[0-9a-f]{64}$")
GITHUB_REPO_RE = re.compile(r"github_repository\s*\((.*?)\)", re.DOTALL)
KV_STR_RE = re.compile(r'(\w+)\s*=\s*"([^"]+)"')
TS_DIAG_RE = re.compile(r"^(src/[^\s(]+)\(\d+,\d+\):\s+error\s+(TS\d+):", re.MULTILINE)
PYTEST_PASSED_RE = re.compile(r"(\d+)\s+passed")
PYTEST_FAILED_RE = re.compile(r"(\d+)\s+failed")


@dataclass(frozen=True)
class SourcePin:
    name: str
    repo: str
    rev: str
    sha256: str


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def tree_sha256(directory: Path) -> tuple[str | None, int]:
    """Deterministic SHA-256 over all regular files under `directory`."""
    if not directory.is_dir():
        return None, 0
    files = sorted(p for p in directory.rglob("*") if p.is_file() and not p.is_symlink())
    if not files:
        return None, 0
    h = hashlib.sha256()
    for p in files:
        rel = p.relative_to(directory).as_posix()
        h.update(rel.encode("utf-8"))
        h.update(b"\0")
        h.update(p.read_bytes())
        h.update(b"\0")
    return h.hexdigest(), len(files)


def dir_size_bytes(path: Path) -> int:
    total = 0
    if not path.exists():
        return 0
    for root, _dirs, files in os.walk(path):
        for name in files:
            fp = Path(root) / name
            try:
                st = fp.lstat()
                if stat.S_ISREG(st.st_mode):
                    total += st.st_size
            except OSError:
                pass
    return total


def parse_source_pin(build_path: Path) -> SourcePin:
    text = build_path.read_text(encoding="utf-8")
    matches = list(GITHUB_REPO_RE.finditer(text))
    if len(matches) != 1:
        raise ValueError(f"{build_path}: expected 1 github_repository block, got {len(matches)}")
    kv = dict(KV_STR_RE.findall(matches[0].group(1)))
    for field in ("name", "repo", "rev", "sha256"):
        if field not in kv:
            raise ValueError(f"{build_path}: missing {field!r}")
    if not HEX40_RE.match(kv["rev"]):
        raise ValueError(f"{build_path}: rev {kv['rev']!r} is not a 40-hex commit SHA")
    if not HEX64_RE.match(kv["sha256"]):
        raise ValueError(f"{build_path}: sha256 {kv['sha256']!r} is not a 64-hex digest")
    pin = SourcePin(name=kv["name"], repo=kv["repo"], rev=kv["rev"], sha256=kv["sha256"])
    if (
        pin.name != EXPECTED_PIN["name"]
        or pin.repo != EXPECTED_PIN["repo"]
        or pin.rev != EXPECTED_PIN["rev"]
        or pin.sha256 != EXPECTED_PIN["sha256"]
    ):
        raise ValueError(f"{build_path}: unexpected source pin {pin}")
    return pin


def extract_py313_lock_patch(corpus_patch: Path = CORPUS_PATCH) -> str:
    """Extract only backend/pyproject.toml and backend/uv.lock hunks and verify digest."""
    text = corpus_patch.read_text(encoding="utf-8")
    parts = text.split("diff --git ")
    hunks = [
        "diff --git " + part
        for part in parts[1:]
        if part.splitlines()[0].startswith(("a/backend/pyproject.toml ", "a/backend/uv.lock "))
    ]
    if len(hunks) != 2:
        raise ValueError(f"{corpus_patch}: expected 2 Python lock hunks, found {len(hunks)}")
    patch_text = "".join(hunks)
    digest = sha256_bytes(patch_text.encode("utf-8"))
    if digest != EXPECTED_PY313_LOCK_PATCH_SHA256:
        raise ValueError(
            f"Python 3.13 lock patch digest mismatch: {digest} != {EXPECTED_PY313_LOCK_PATCH_SHA256}"
        )
    return patch_text


def apply_edit(text: str, edit: tuple[str, str, str]) -> str:
    _, before, after = edit
    count = text.count(before)
    if count != 1:
        raise ValueError(f"expected 1 edit site for {before!r}, found {count}")
    return text.replace(before, after, 1)


def parse_ts_diagnostics(message: str) -> dict[str, Any]:
    matches = TS_DIAG_RE.findall(message or "")
    files = sorted({m[0] for m in matches})
    codes = sorted({m[1] for m in matches})
    return {"count": len(matches), "codes": codes, "files": files}


def summarize_verify(result: dict[str, Any]) -> dict[str, Any]:
    """Keep all non-fetch actions and summarize fixed-output fetches without host paths."""
    raw_actions = result.get("actions") or []
    fetch_summary = {"total": 0, "executed": 0, "local_hits": 0, "remote_hits": 0, "failed": 0}
    actions: list[dict[str, Any]] = []
    for a in raw_actions:
        name = a.get("action", "")
        cache = a.get("cache", "none")
        code = a.get("code", "unknown")
        if " fetch " in name:
            fetch_summary["total"] += 1
            if cache == "local":
                fetch_summary["local_hits"] += 1
            elif cache == "remote":
                fetch_summary["remote_hits"] += 1
            else:
                fetch_summary["executed"] += 1
            if code != "ok":
                fetch_summary["failed"] += 1
            continue
        entry: dict[str, Any] = {
            "action": name,
            "cache": cache,
            "code": code,
            "cases": a.get("cases"),
        }
        if code != "ok":
            entry["ts_diagnostics"] = parse_ts_diagnostics(a.get("message") or "")
        actions.append(entry)
    return {
        "ok": result.get("ok"),
        "mode": result.get("mode"),
        "complete": result.get("complete"),
        "summary": result.get("summary"),
        "fetch_summary": fetch_summary,
        "actions": actions,
    }


def action_by_name(verify: dict[str, Any], name: str) -> dict[str, Any] | None:
    return next((a for a in verify.get("actions") or [] if a["action"] == name), None)


def check_phase(record: dict[str, Any]) -> None:
    """Validate an Anneal phase record against the FastAPI -> OpenAPI -> TS contract."""
    phase = record["phase"]
    v = record["verify"]
    problems: list[str] = []

    if phase not in ANNEAL_PHASES:
        raise AssertionError(f"unknown phase {phase!r}")
    if not v["complete"]:
        problems.append("incomplete verification")
    expected_mode = "full" if phase == "clean" else "affected"
    if v["mode"] != expected_mode:
        problems.append(f"expected mode {expected_mode!r}, got {v['mode']!r}")

    py_check = action_by_name(v, "python_workspace check //backend:openapi")
    py_gen = action_by_name(v, "python_workspace generate //backend:openapi")
    py_test = action_by_name(v, "python_workspace test //backend:openapi")
    ts_gen = action_by_name(v, "npm_workspace build //frontend:client generate-client")
    ts_chk = action_by_name(v, "npm_workspace build //frontend:app typecheck")

    for label, act in [
        ("py_check", py_check),
        ("py_gen", py_gen),
        ("py_test", py_test),
        ("ts_gen", ts_gen),
        ("ts_chk", ts_chk),
    ]:
        if act is None:
            problems.append(f"missing {label} action")
    if problems:
        raise AssertionError(f"{phase}: {'; '.join(problems)}")

    assert py_check and py_gen and py_test and ts_gen and ts_chk

    # Every phase must pass backend OpenAPI generation, backend pytest (4/4), and openapi-ts.
    for label, act in [("py_check", py_check), ("py_gen", py_gen), ("py_test", py_test), ("ts_gen", ts_gen)]:
        if act["code"] != "ok":
            problems.append(f"{label} failed with {act['code']!r}")
    cases = py_test.get("cases") or {}
    if (cases.get("total"), cases.get("failed"), cases.get("skipped")) != (BACKEND_CASES, 0, 0):
        problems.append(f"unexpected backend pytest cases {cases}")

    if not record.get("openapi_sha"):
        problems.append("missing openapi_sha")
    if not record.get("clean_openapi_sha") or not record.get("clean_client_tree_sha"):
        problems.append("missing clean reference digests")

    if phase == "breaking":
        failed = [a for a in v["actions"] if a["code"] != "ok"]
        if v["ok"] or record["verify_exit"] != 1:
            problems.append("breaking edit was not rejected")
        if [a["action"] for a in failed] != ["npm_workspace build //frontend:app typecheck"]:
            problems.append(f"unexpected failed actions: {[a['action'] for a in failed]}")
        if ts_chk["code"] != "action_failed":
            problems.append(f"expected typecheck action_failed, got {ts_chk['code']!r}")
        if ts_gen["cache"] in HIT or ts_chk["cache"] in HIT:
            problems.append("breaking edit reused cached frontend action")
        diag = ts_chk.get("ts_diagnostics") or {}
        if not EXPECTED_BREAKING_CODES.issubset(set(diag.get("codes") or [])):
            problems.append(f"missing expected TS error codes: {diag.get('codes')}")
        if not EXPECTED_BREAKING_FILES.issubset(set(diag.get("files") or [])):
            problems.append(f"missing expected TS consumer files: {diag.get('files')}")
        if record["openapi_sha"] == record["clean_openapi_sha"]:
            problems.append("breaking edit did not change openapi.json")
        if record["check_before"] != 1 or not record["stale_reported"]:
            problems.append("breaking edit did not report stale client")
        if record.get("setup_exit") is not None:
            problems.append("setup should not run on breaking phase")
    else:
        if not v["ok"] or record["verify_exit"] != 0 or any(a["code"] != "ok" for a in v["actions"]):
            problems.append("verification failed")

    if phase == "clean":
        if record["check_before"] != 1:
            problems.append("clean check_before should fail before first setup")
        if record.get("setup_exit") != 0 or record.get("check_after") != 0:
            problems.append("clean setup failed")
        if record["client_file_count"] < 8:
            problems.append(f"unexpected client file count {record['client_file_count']}")
        if record["marker_present"]:
            problems.append("clean client unexpectedly contains compatible marker")

    elif phase == "cutoff":
        if py_check["cache"] in HIT or py_gen["cache"] in HIT or py_test["cache"] in HIT:
            problems.append("backend actions did not re-run on cutoff")
        if ts_gen["cache"] not in HIT:
            problems.append("openapi-ts re-ran on byte-identical openapi.json")
        if ts_chk["cache"] not in HIT:
            problems.append("typecheck re-ran on byte-identical client")
        if record["openapi_sha"] != record["clean_openapi_sha"]:
            problems.append("cutoff changed openapi.json bytes")
        if record["check_before"] != 0 or record["stale_reported"]:
            problems.append("cutoff falsely reported stale client")
        if record["client_tree_sha"] != record["clean_client_tree_sha"]:
            problems.append("cutoff changed materialized client tree")

    elif phase == "compatible":
        if ts_gen["cache"] in HIT or ts_chk["cache"] in HIT:
            problems.append("compatible edit hit cache instead of regenerating/rechecking")
        if record["openapi_sha"] == record["clean_openapi_sha"]:
            problems.append("compatible edit did not change openapi.json")
        if record["check_before"] != 1 or not record["stale_reported"]:
            problems.append("compatible edit did not report drift before setup")
        if record.get("setup_exit") != 0 or record.get("check_after") != 0:
            problems.append("compatible setup did not refresh client")
        if not record["marker_present"] or record["client_tree_sha"] == record["clean_client_tree_sha"]:
            problems.append("regenerated client missing compatible field")

    elif phase == "recovery":
        if ts_gen["cache"] not in HIT or ts_chk["cache"] not in HIT:
            problems.append("recovery did not reuse cached clean frontend actions")
        if record["openapi_sha"] != record["clean_openapi_sha"]:
            problems.append("recovered openapi.json differs from clean")
        if record["check_before"] != 1 or not record["stale_reported"]:
            problems.append("recovery did not detect stale compatible client before setup")
        if record.get("setup_exit") != 0 or record.get("check_after") != 0:
            problems.append("recovery setup failed")
        if record["client_tree_sha"] != record["clean_client_tree_sha"]:
            problems.append("recovered client tree differs from clean bytes")
        if record["marker_present"]:
            problems.append("recovered client still contains compatible marker")

    if problems:
        raise AssertionError(f"{phase}: {'; '.join(problems)}")


def check_native_parity(
    native_record: dict[str, Any], anneal_records: dict[str, dict[str, Any]]
) -> None:
    """Validate native toolchain parity against Anneal across clean, compatible, breaking."""
    problems: list[str] = []
    if native_record.get("uv_sync_exit") != 0 or native_record.get("npm_ci_exit") != 0:
        problems.append("native dependency install failed")
    phases = native_record.get("phases") or {}
    for sub in NATIVE_SUBPHASES:
        if sub not in phases or sub not in anneal_records:
            problems.append(f"missing parity subphase {sub!r}")
            continue
        nat = phases[sub]
        ann = anneal_records[sub]
        if nat.get("openapi_exit") != 0 or nat.get("generate_client_exit") != 0:
            problems.append(f"{sub}: native openapi or generate-client failed")
        if nat.get("pytest_exit") != 0 or nat.get("pytest_passed") != BACKEND_CASES or nat.get("pytest_failed") != 0:
            problems.append(f"{sub}: native pytest mismatch ({nat.get('pytest_passed')}/{nat.get('pytest_failed')})")
        if nat.get("openapi_sha") != ann["openapi_sha"]:
            problems.append(f"{sub}: native openapi_sha != anneal openapi_sha")
        if sub in ("clean", "compatible"):
            if nat.get("client_tree_sha") != ann["client_tree_sha"]:
                problems.append(f"{sub}: native client_tree_sha != anneal client_tree_sha")
            if nat.get("typecheck_exit") != 0:
                problems.append(f"{sub}: native typecheck failed with rc={nat.get('typecheck_exit')}")
            if sub == "compatible" and not nat.get("marker_present"):
                problems.append("compatible: native client missing compatible marker")
        elif sub == "breaking":
            if nat.get("typecheck_exit", 0) == 0:
                problems.append("breaking: native typecheck unexpectedly passed")
            ann_diag = action_by_name(ann["verify"], "npm_workspace build //frontend:app typecheck")["ts_diagnostics"]
            nat_diag = nat.get("ts_diagnostics") or {}
            if nat_diag.get("codes") != ann_diag.get("codes"):
                problems.append(f"breaking: TS codes mismatch native={nat_diag.get('codes')} anneal={ann_diag.get('codes')}")
            if nat_diag.get("files") != ann_diag.get("files"):
                problems.append(f"breaking: TS files mismatch native={nat_diag.get('files')} anneal={ann_diag.get('files')}")
    if problems:
        raise AssertionError(f"native_parity: {'; '.join(problems)}")


def replay(path: Path) -> None:
    records = [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines() if line.strip()]
    meta = [r for r in records if r.get("record_type") == "metadata"]
    anneal_recs = {r["phase"]: r for r in records if r.get("record_type") == "anneal_phase"}
    native_recs = [r for r in records if r.get("record_type") == "native_parity"]
    if len(meta) != 1:
        raise AssertionError(f"expected 1 metadata record, got {len(meta)}")
    if list(anneal_recs.keys()) != ANNEAL_PHASES:
        raise AssertionError(f"expected phases {ANNEAL_PHASES}, got {list(anneal_recs.keys())}")
    for phase in ANNEAL_PHASES:
        check_phase(anneal_recs[phase])
    if len(native_recs) != 1:
        raise AssertionError(f"expected 1 native_parity record, got {len(native_recs)}")
    check_native_parity(native_recs[0], anneal_recs)
    print(
        f"replayed {len(records)} records (5 Anneal phases + native parity across {len(NATIVE_SUBPHASES)} states)"
    )


def clean_anneal_env(base_env: dict[str, str], store_dir: str = "local") -> dict[str, str]:
    env = {
        k: v
        for k, v in base_env.items()
        if not k.startswith(("ANNEAL_STORE_", "ANNEAL_REMOTE_", "ANNEAL_HOST_", "GIT_"))
    }
    env["ANNEAL_STORE_DIR"] = store_dir
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    return env


def run_cmd(cmd: list[str], cwd: Path, env: dict[str, str], timeout: int = 900) -> tuple[subprocess.CompletedProcess[str], int]:
    start = time.monotonic()
    proc = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True, timeout=timeout)
    return proc, round((time.monotonic() - start) * 1000)


def fetch_upstream_tarball(anneal_bin: Path, run_tmp: Path, env: dict[str, str]) -> Path:
    """Use Anneal itself to fetch and SHA-256 verify the pinned upstream repo."""
    src_ws = run_tmp / "sources-ws"
    shutil.copytree(SOURCES_DIR, src_ws)
    tar_out = run_tmp / "fastapi_0_8_0.tar.gz"
    proc, _ = run_cmd(
        [
            str(anneal_bin),
            "--workspace-root",
            str(src_ws),
            "build",
            "//:export_fastapi_0_8_0",
            "--out",
            str(tar_out),
        ],
        cwd=ROOT,
        env=env,
        timeout=300,
    )
    if proc.returncode != 0 or not tar_out.is_file():
        raise RuntimeError(f"failed to fetch pinned upstream source:\n{proc.stderr[-1200:]}")
    shutil.rmtree(src_ws, ignore_errors=True)
    return tar_out


def prepare_checkout(tar_path: Path, dest: Path, py313_lock_patch: str, env: dict[str, str]) -> None:
    """Extract digest-pinned upstream repo and apply the clean OpenAPI adoption overlay."""
    dest.mkdir(parents=True, exist_ok=True)
    subprocess.run(
        ["tar", "-xzf", str(tar_path), "--strip-components=1", "-C", str(dest)],
        check=True,
    )
    subprocess.run(["git", "init", "-q"], cwd=dest, env=env, check=True)
    subprocess.run(
        ["git", "apply", "-"],
        input=py313_lock_patch,
        text=True,
        cwd=dest,
        env=env,
        check=True,
    )
    # Remove committed generated client so Anneal owns frontend/src/client/ cleanly.
    shutil.rmtree(dest / "frontend" / "src" / "client", ignore_errors=True)
    # Copy reviewed overlay files (anneal.toml, backend/BUILD, frontend/BUILD, offline test).
    for src in OVERLAY_DIR.rglob("*"):
        if src.is_file():
            rel = src.relative_to(OVERLAY_DIR)
            target = dest / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(src, target)
    # Add .anneal/ and /frontend/src/client/ to .gitignore.
    gi = dest / ".gitignore"
    gi_text = gi.read_text(encoding="utf-8")
    additions = [line for line in (".anneal/", "/frontend/src/client/") if line not in gi_text.splitlines()]
    if additions:
        gi.write_text(gi_text.rstrip("\n") + "\n" + "\n".join(additions) + "\n", encoding="utf-8")
    # Add explicit `typecheck` script to frontend/package.json (reusing upstream tsconfig.build.json).
    pkg_path = dest / "frontend" / "package.json"
    pkg = json.loads(pkg_path.read_text(encoding="utf-8"))
    pkg.setdefault("scripts", {})["typecheck"] = "tsc -p tsconfig.build.json"
    pkg_path.write_text(json.dumps(pkg, indent=2) + "\n", encoding="utf-8")

    subprocess.run(["git", "add", "-A"], cwd=dest, env=env, check=True)
    subprocess.run(
        [
            "git",
            "-c",
            "user.name=Anneal OpenAPI Contract",
            "-c",
            "user.email=contracts-openapi@example.invalid",
            "commit",
            "-qm",
            "Adopt FastAPI OpenAPI -> TypeScript workspace",
        ],
        cwd=dest,
        env=env,
        check=True,
    )


def export_anneal_openapi_sha(anneal_bin: Path, work: Path, env: dict[str, str]) -> str:
    export_rel = ".anneal/exported-openapi.json"
    export_abs = work / export_rel
    export_abs.unlink(missing_ok=True)
    proc, _ = run_cmd(
        [str(anneal_bin), "build", "//backend:openapi", "--out", export_rel],
        cwd=work,
        env=env,
        timeout=300,
    )
    if proc.returncode != 0 or not export_abs.is_file():
        raise RuntimeError(f"failed to export openapi.json from CAS: {proc.stderr[-800:]}")
    digest = sha256_file(export_abs)
    export_abs.unlink(missing_ok=True)
    return digest


def run_anneal_phases(
    anneal_bin: Path,
    tar_path: Path,
    py313_lock_patch: str,
    run_tmp: Path,
    env: dict[str, str],
) -> tuple[dict[str, dict[str, Any]], float]:
    work = run_tmp / "anneal-ws"
    prepare_checkout(tar_path, work, py313_lock_patch, env)
    client_dir = work / "frontend" / "src" / "client"
    types_file = client_dir / "types.gen.ts"

    records: dict[str, dict[str, Any]] = {}
    clean_openapi_sha: str | None = None
    clean_client_tree_sha: str | None = None
    peak_bytes = 0

    try:
        for phase in ANNEAL_PHASES:
            edit = EDITS.get(phase)
            if edit:
                target_file = work / edit[0]
                target_file.write_text(apply_edit(target_file.read_text(encoding="utf-8"), edit), encoding="utf-8")
            elif phase == "recovery":
                # Restore clean models.py plus trailing newline so affected runs from //backend:openapi.
                models_file = work / "backend/app/models.py"
                models_file.write_text(models_file.read_text(encoding="utf-8") + "\n", encoding="utf-8")

            verify_args = [str(anneal_bin), "verify", "--json", "--explain"] + (
                ["--full"] if phase == "clean" else []
            )
            proc, wall_ms = run_cmd(verify_args, cwd=work, env=env, timeout=900)
            try:
                raw_verify = json.loads(proc.stdout)
            except json.JSONDecodeError as exc:
                raise RuntimeError(f"{phase}: non-JSON verify output:\n{proc.stderr[-1200:]}") from exc

            openapi_sha = export_anneal_openapi_sha(anneal_bin, work, env)
            chk_before, chk_before_ms = run_cmd([str(anneal_bin), "setup", "--check"], cwd=work, env=env)
            stale_reported = "STALE" in (chk_before.stdout + chk_before.stderr)

            setup_exit: int | None = None
            setup_ms: int | None = None
            chk_after: int | None = None
            if phase in ("clean", "compatible", "recovery"):
                setup_proc, setup_ms = run_cmd([str(anneal_bin), "setup"], cwd=work, env=env)
                setup_exit = setup_proc.returncode
                after_proc, _ = run_cmd([str(anneal_bin), "setup", "--check"], cwd=work, env=env)
                chk_after = after_proc.returncode

            client_sha, client_files = tree_sha256(client_dir)
            if phase == "clean":
                clean_openapi_sha = openapi_sha
                clean_client_tree_sha = client_sha

            marker_present = types_file.is_file() and COMPATIBLE_MARKER in types_file.read_text(encoding="utf-8")
            peak_bytes = max(peak_bytes, dir_size_bytes(run_tmp))
            scratch_mib = round(peak_bytes / (1024 * 1024), 1)
            if scratch_mib > MAX_SCRATCH_MIB:
                raise RuntimeError(f"scratch exceeded budget: {scratch_mib} MiB > {MAX_SCRATCH_MIB} MiB")

            record: dict[str, Any] = {
                "record_type": "anneal_phase",
                "phase": phase,
                "edit": None
                if not edit
                else {"path": edit[0], "summary": f"edit {edit[0]} ({phase})"},
                "verify_exit": proc.returncode,
                "wall_ms": wall_ms,
                "verify": summarize_verify(raw_verify),
                "openapi_sha": openapi_sha,
                "clean_openapi_sha": clean_openapi_sha,
                "check_before": chk_before.returncode,
                "check_before_ms": chk_before_ms,
                "stale_reported": stale_reported,
                "setup_exit": setup_exit,
                "setup_ms": setup_ms,
                "check_after": chk_after,
                "client_tree_sha": client_sha,
                "clean_client_tree_sha": clean_client_tree_sha,
                "client_file_count": client_files,
                "marker_present": marker_present,
                "peak_scratch_mib": scratch_mib,
            }
            check_phase(record)
            records[phase] = record

            if phase in ("cutoff", "compatible", "breaking"):
                subprocess.run(["git", "checkout", "--", "."], cwd=work, env=env, check=True)

            print(
                f"anneal  {phase:10} exit={proc.returncode} {wall_ms:6}ms "
                f"exec={raw_verify['summary']['executed']:3} hits={raw_verify['summary']['local_hits']:3} "
                f"openapi={openapi_sha[:10]} client={(client_sha or 'none')[:10]}",
                file=sys.stderr,
                flush=True,
            )
    finally:
        # Remove Anneal checkout & local store before native parity to keep peak scratch low.
        shutil.rmtree(work, ignore_errors=True)

    return records, round(peak_bytes / (1024 * 1024), 1)


def parse_pytest_counts(output: str) -> tuple[int, int]:
    passed = int(m.group(1)) if (m := PYTEST_PASSED_RE.search(output)) else 0
    failed = int(m.group(1)) if (m := PYTEST_FAILED_RE.search(output)) else 0
    return passed, failed


def run_native_parity(
    tar_path: Path,
    py313_lock_patch: str,
    run_tmp: Path,
    anneal_records: dict[str, dict[str, Any]],
) -> dict[str, Any]:
    """Run native uv + FastAPI OpenAPI + pytest + openapi-ts + tsc outside Anneal."""
    work = run_tmp / "native-ws"
    uv_cache = run_tmp / "native-uv-cache"
    npm_cache = run_tmp / "native-npm-cache"
    git_env = clean_anneal_env(dict(os.environ))
    prepare_checkout(tar_path, work, py313_lock_patch, git_env)

    native_env = dict(git_env)
    native_env.update(SYNTHETIC_APP_ENV)
    native_env["UV_CACHE_DIR"] = str(uv_cache)
    native_env["npm_config_cache"] = str(npm_cache)
    native_env["npm_config_update_notifier"] = "false"

    backend_dir = work / "backend"
    frontend_dir = work / "frontend"
    client_dir = frontend_dir / "src" / "client"
    types_file = client_dir / "types.gen.ts"
    venv_python = backend_dir / ".venv" / "bin" / "python"

    peak_bytes = 0
    try:
        uv_proc, uv_ms = run_cmd(
            ["uv", "sync", "--frozen", "--no-install-project"],
            cwd=backend_dir,
            env=native_env,
            timeout=300,
        )
        npm_proc, npm_ms = run_cmd(
            ["npm", "ci", "--no-audit", "--no-fund"],
            cwd=frontend_dir,
            env=native_env,
            timeout=300,
        )

        py_env = {**native_env, "PYTHONPATH": str(backend_dir)}
        phases: dict[str, dict[str, Any]] = {}

        for sub in NATIVE_SUBPHASES:
            edit = EDITS.get(sub)
            if edit:
                target_file = work / edit[0]
                target_file.write_text(apply_edit(target_file.read_text(encoding="utf-8"), edit), encoding="utf-8")

            openapi_path = backend_dir / "openapi.json"
            openapi_path.unlink(missing_ok=True)
            shutil.rmtree(client_dir, ignore_errors=True)

            oa_proc, oa_ms = run_cmd(
                [str(venv_python), "-c", OPENAPI_EXPORT_CODE],
                cwd=backend_dir,
                env=py_env,
                timeout=120,
            )
            openapi_sha = sha256_file(openapi_path) if openapi_path.is_file() else None
            if openapi_path.is_file():
                shutil.copy2(openapi_path, frontend_dir / "openapi.json")

            pt_proc, pt_ms = run_cmd(
                [str(venv_python), "-m", "pytest", "-v", "--tb=short", "app/tests/test_openapi_contract.py"],
                cwd=backend_dir,
                env=py_env,
                timeout=120,
            )
            pt_passed, pt_failed = parse_pytest_counts(pt_proc.stdout + "\n" + pt_proc.stderr)

            gen_proc, gen_ms = run_cmd(
                ["npm", "run", "generate-client"],
                cwd=frontend_dir,
                env=native_env,
                timeout=120,
            )
            client_sha, client_files = tree_sha256(client_dir)
            marker_present = types_file.is_file() and COMPATIBLE_MARKER in types_file.read_text(encoding="utf-8")

            tc_proc, tc_ms = run_cmd(
                ["npm", "run", "typecheck"],
                cwd=frontend_dir,
                env=native_env,
                timeout=120,
            )

            peak_bytes = max(peak_bytes, dir_size_bytes(run_tmp))
            scratch_mib = round(peak_bytes / (1024 * 1024), 1)
            if scratch_mib > MAX_SCRATCH_MIB:
                raise RuntimeError(f"native scratch exceeded budget: {scratch_mib} MiB > {MAX_SCRATCH_MIB} MiB")

            phases[sub] = {
                "openapi_exit": oa_proc.returncode,
                "openapi_ms": oa_ms,
                "openapi_sha": openapi_sha,
                "pytest_exit": pt_proc.returncode,
                "pytest_ms": pt_ms,
                "pytest_passed": pt_passed,
                "pytest_failed": pt_failed,
                "generate_client_exit": gen_proc.returncode,
                "generate_client_ms": gen_ms,
                "client_tree_sha": client_sha,
                "client_file_count": client_files,
                "marker_present": marker_present,
                "typecheck_exit": tc_proc.returncode,
                "typecheck_ms": tc_ms,
                "ts_diagnostics": parse_ts_diagnostics(tc_proc.stdout + "\n" + tc_proc.stderr),
            }

            if edit:
                subprocess.run(["git", "checkout", "--", "."], cwd=work, env=git_env, check=True)

            print(
                f"native  {sub:10} oa={oa_proc.returncode} pt={pt_passed}/{pt_failed} "
                f"gen={gen_proc.returncode} tsc={tc_proc.returncode} "
                f"openapi={(openapi_sha or 'none')[:10]} client={(client_sha or 'none')[:10]}",
                file=sys.stderr,
                flush=True,
            )

        record = {
            "record_type": "native_parity",
            "uv_sync_exit": uv_proc.returncode,
            "uv_sync_ms": uv_ms,
            "npm_ci_exit": npm_proc.returncode,
            "npm_ci_ms": npm_ms,
            "phases": phases,
            "peak_scratch_mib": round(peak_bytes / (1024 * 1024), 1),
        }
        check_native_parity(record, anneal_records)
        return record
    finally:
        shutil.rmtree(work, ignore_errors=True)
        shutil.rmtree(uv_cache, ignore_errors=True)
        shutil.rmtree(npm_cache, ignore_errors=True)


def assert_sanitized(text: str) -> None:
    forbidden = ("/Users/", "/home/", "/nix/store/", "@resolvr")
    for needle in forbidden:
        if needle in text:
            raise AssertionError(f"unsanitized output contains {needle!r}")


def main() -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--anneal", type=Path, default=DEFAULT_ANNEAL, help="path to Anneal binary")
    parser.add_argument("--scratch", type=Path, default=DEFAULT_SCRATCH, help="scratch root under target/contracts/openapi")
    parser.add_argument("--out", type=Path, help="write sanitized JSONL evidence to this file instead of stdout")
    parser.add_argument("--replay", type=Path, help="verify recorded JSONL offline without running Anneal")
    parser.add_argument("--skip-native", action="store_true", help="skip native parity phase (not valid for full replay)")
    args = parser.parse_args()

    if args.replay:
        replay(args.replay)
        return 0

    pin = parse_source_pin(SOURCES_DIR / "BUILD.anneal")
    py313_lock_patch = extract_py313_lock_patch(CORPUS_PATCH)
    anneal_bin = args.anneal.resolve()
    if not anneal_bin.is_file():
        raise FileNotFoundError(f"Anneal binary not found: {anneal_bin}")

    args.scratch.mkdir(parents=True, exist_ok=True)
    run_tmp = Path(tempfile.mkdtemp(prefix="run-", dir=args.scratch.resolve()))
    env = clean_anneal_env(dict(os.environ), store_dir="local")

    records: list[dict[str, Any]] = []
    try:
        tar_path = fetch_upstream_tarball(anneal_bin, run_tmp, env)
        anneal_records, anneal_peak_mib = run_anneal_phases(
            anneal_bin, tar_path, py313_lock_patch, run_tmp, env
        )

        anneal_rel = (
            anneal_bin.relative_to(ROOT.resolve()).as_posix()
            if anneal_bin.is_relative_to(ROOT.resolve())
            else anneal_bin.name
        )
        meta: dict[str, Any] = {
            "record_type": "metadata",
            "version": 1,
            "upstream": pin.repo,
            "ref": "0.8.0",
            "rev": pin.rev,
            "archive_sha256": pin.sha256,
            "py313_lock_patch_sha256": EXPECTED_PY313_LOCK_PATCH_SHA256,
            "anneal_binary_rel": anneal_rel,
            "anneal_sha256": sha256_file(anneal_bin),
            "platform": f"{platform.system().lower()}-{platform.machine()}",
            "python": platform.python_version(),
            "max_scratch_mib": MAX_SCRATCH_MIB,
            "anneal_peak_scratch_mib": anneal_peak_mib,
        }

        native_record: dict[str, Any] | None = None
        if not args.skip_native:
            native_record = run_native_parity(tar_path, py313_lock_patch, run_tmp, anneal_records)
            meta["native_peak_scratch_mib"] = native_record["peak_scratch_mib"]
            meta["overall_peak_scratch_mib"] = max(anneal_peak_mib, native_record["peak_scratch_mib"])
        else:
            meta["overall_peak_scratch_mib"] = anneal_peak_mib

        records.append(meta)
        for phase in ANNEAL_PHASES:
            records.append(anneal_records[phase])
        if native_record is not None:
            records.append(native_record)

        lines = [json.dumps(r, sort_keys=True) for r in records]
        payload = "\n".join(lines) + "\n"
        assert_sanitized(payload)

        if args.out:
            args.out.parent.mkdir(parents=True, exist_ok=True)
            args.out.write_text(payload, encoding="utf-8")
        else:
            sys.stdout.write(payload)
            sys.stdout.flush()
    finally:
        shutil.rmtree(run_tmp, ignore_errors=True)

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
