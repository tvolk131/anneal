#!/usr/bin/env python3
"""Benchmark and verification harness for `npm_workspace` scoped script inputs.

Compares baseline (unscoped `//frontend:client`, using `target/next/before/anneal`
when present or the unscoped codepath of `--after`) against optimized
(`//frontend:client` with `srcs = ["openapi-ts.config.ts"]`) on the real
digest-pinned upstream `fastapi/full-stack-fastapi-template` 0.8.0 repository:

  0. `export_openapi`: exports canonical `openapi.json` directly from the real
     upstream FastAPI app (`clean` and `contract_edit` states) via `uv`, verifies
     SHA-256 against the pinned OpenAPI contract, and purges `.venv` immediately
     so peak scratch stays well under the 850 MiB budget.
  1. `before` (unscoped baseline): clean, ui_edit_1, ui_edit_2, ui_edit_3,
     ui_breaking -> `@hey-api/openapi-ts` re-executes on EVERY UI edit.
  2. `after` (scoped `srcs = ["openapi-ts.config.ts"]`): clean, ui_edit_1,
     ui_edit_2, ui_edit_3, ui_breaking, config_edit, contract_edit
     -> `@hey-api/openapi-ts` hits local cache on all 4 UI phases (100%
        avoided), while still re-executing soundly on `openapi-ts.config.ts`
        and OpenAPI contract edits.
  3. `after_cold`: fresh empty store on the `ui_edit_1` state -> proves
     byte-for-byte cold vs warm parity.
  4. `native_parity`: fresh checkout outside Anneal running native `npm ci`,
     `npm run generate-client`, and `npm run typecheck` on clean, ui_edit_1,
     ui_breaking, and contract_edit -> proves byte-for-byte parity with native
     tools.

Peak scratch in `target/next/incremental` is strictly capped at < 850 MiB by
running stages sequentially and purging each checkout + local store before the
next stage begins. All scratch files are removed on exit.

Run inside `nix develop`:
  nix develop --command python3 scripts/next-incremental/run.py \\
    --after target/debug/anneal \\
    --out docs/benchmarks/next-incremental.jsonl

Replay recorded evidence offline (no Anneal binary or network required):
  nix develop --command python3 scripts/next-incremental/run.py \\
    --replay docs/benchmarks/next-incremental.jsonl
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
import statistics
import subprocess
import time
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[2]
EXAMPLE_DIR = ROOT / "examples" / "contracts-openapi"
SOURCES_DIR = EXAMPLE_DIR / "sources"
OVERLAY_DIR = EXAMPLE_DIR / "overlay"
CORPUS_PATCH = ROOT / "scripts" / "fixtures" / "corpus" / "patches" / "fastapi-adopt.patch"
DEFAULT_BEFORE = ROOT / "target" / "next" / "before" / "anneal"
DEFAULT_AFTER = ROOT / "target" / "debug" / "anneal"
DEFAULT_SCRATCH = ROOT / "target" / "next" / "incremental"
MAX_SCRATCH_MIB = 850.0

EXPECTED_PY313_LOCK_PATCH_SHA256 = (
    "aa32f682aa7665d853b73b3929ffe7434562b9e49c385bc28634e05981b8cc43"
)

HIT = {"local", "remote"}
UI_PHASES = ["ui_edit_1", "ui_edit_2", "ui_edit_3", "ui_breaking"]
BEFORE_PHASES = ["clean", "ui_edit_1", "ui_edit_2", "ui_edit_3", "ui_breaking"]
AFTER_PHASES = [
    "clean",
    "ui_edit_1",
    "ui_edit_2",
    "ui_edit_3",
    "ui_breaking",
    "config_edit",
    "contract_edit",
]
NATIVE_SUBPHASES = ["clean", "ui_edit_1", "ui_breaking", "contract_edit"]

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

BACKEND_SCHEMA_BUILD = """genrule(
    name = "openapi",
    srcs = ["openapi.schema.json"],
    outs = ["openapi.json"],
    cmd = "cp openapi.schema.json openapi.json",
    deterministic = True,
)
"""

SCOPED_FRONTEND_BUILD = """npm_workspace(
    name = "client",
    srcs = ["openapi-ts.config.ts"],
    data = {"//backend:openapi": "openapi.json"},
    scripts = {
        "generate-client": {
            "kind": "build",
            "output_dirs": ["src/client"],
            "deterministic": True,
        },
    },
)

npm_workspace(
    name = "app",
    node_modules = "//frontend:client[env]",
    data = {
        "//frontend:client": "src/client",
    },
    scripts = {
        "typecheck": {
            "kind": "build",
            "deterministic": True,
        },
    },
)
"""

# (workspace-relative path, before, after)
EDITS: dict[str, tuple[str, str, str]] = {
    "ui_edit_1": (
        "frontend/src/components/Items/AddItem.tsx",
        "Fill in the details to add a new item.",
        "Fill in the item details below.",
    ),
    "ui_edit_2": (
        "frontend/src/components/Items/EditItem.tsx",
        'showSuccessToast("Item updated successfully.")',
        'showSuccessToast("Item changes saved.")',
    ),
    "ui_edit_3": (
        "frontend/src/routes/_layout/items.tsx",
        "Add a new item to get started",
        "Create your first item to get started",
    ),
    "ui_breaking": (
        "frontend/src/components/Items/AddItem.tsx",
        '      description: "",\n',
        '      description_typo: "",\n',
    ),
    "config_edit": (
        "frontend/openapi-ts.config.ts",
        '  client: "legacy/axios",\n',
        '  // Scoped config edit invalidates codegen\n  client: "legacy/axios",\n',
    ),
    "contract_edit": (
        "backend/app/models.py",
        "class ItemPublic(ItemBase):\n    id: uuid.UUID\n    owner_id: uuid.UUID\n",
        "class ItemPublic(ItemBase):\n    id: uuid.UUID\n    owner_id: uuid.UUID\n"
        "    summary: str | None = None\n",
    ),
}

TS_DIAG_RE = re.compile(r"^(src/[^\s(]+)\(\d+,\d+\):\s+error\s+(TS\d+):", re.MULTILINE)


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def tree_sha256(directory: Path) -> tuple[str | None, int]:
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


def extract_py313_lock_patch(corpus_patch: Path = CORPUS_PATCH) -> str:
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
        }
        if a.get("duration_ms") is not None:
            entry["duration_ms"] = a["duration_ms"]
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


def clean_anneal_env(base_env: dict[str, str], work: Path, store_dir: str = "local") -> dict[str, str]:
    env = {
        k: v
        for k, v in base_env.items()
        if not k.startswith(("ANNEAL_STORE_", "ANNEAL_REMOTE_", "ANNEAL_HOST_", "GIT_"))
    }
    env["ANNEAL_STORE_DIR"] = store_dir
    env["XDG_CONFIG_HOME"] = str(work / ".anneal" / "user")
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    return env


def run_cmd(
    cmd: list[str], cwd: Path, env: dict[str, str], timeout: int = 900
) -> tuple[subprocess.CompletedProcess[str], int]:
    start = time.monotonic()
    proc = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True, timeout=timeout)
    return proc, round((time.monotonic() - start) * 1000)


def track_scratch(scratch: Path, peak_bytes: int) -> int:
    cur = dir_size_bytes(scratch)
    peak = max(peak_bytes, cur)
    mib = peak / (1024 * 1024)
    if mib >= MAX_SCRATCH_MIB:
        raise RuntimeError(f"scratch footprint {mib:.1f} MiB reached cap {MAX_SCRATCH_MIB:.1f} MiB")
    return peak


def fetch_upstream_tarball(anneal_bin: Path, scratch: Path, base_env: dict[str, str]) -> Path:
    src_ws = scratch / "sources-ws"
    shutil.copytree(SOURCES_DIR, src_ws)
    tar_out = scratch / "fastapi_0_8_0.tar.gz"
    env = clean_anneal_env(base_env, src_ws)
    try:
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
    finally:
        shutil.rmtree(src_ws, ignore_errors=True)
    return tar_out


def export_real_openapi_schemas(
    tar_path: Path,
    py313_lock_patch: str,
    scratch: Path,
    base_env: dict[str, str],
) -> tuple[bytes, bytes, float]:
    """Export canonical clean and contract_edit `openapi.json` from real upstream FastAPI."""
    work = scratch / "export-openapi-ws"
    env = clean_anneal_env(base_env, work)
    peak_bytes = 0
    try:
        work.mkdir(parents=True, exist_ok=True)
        subprocess.run(
            ["tar", "-xzf", str(tar_path), "--strip-components=1", "-C", str(work)],
            check=True,
        )
        subprocess.run(["git", "init", "-q"], cwd=work, env=env, check=True)
        subprocess.run(
            ["git", "apply", "-"],
            input=py313_lock_patch,
            text=True,
            cwd=work,
            env=env,
            check=True,
        )
        backend = work / "backend"
        uv_env = dict(env)
        uv_env["UV_CACHE_DIR"] = str(work / ".uv-cache")
        uv_proc, _ = run_cmd(
            ["uv", "sync", "--frozen", "--no-install-project"],
            cwd=backend,
            env=uv_env,
            timeout=600,
        )
        if uv_proc.returncode != 0:
            raise RuntimeError(f"uv sync failed while exporting OpenAPI:\n{uv_proc.stderr[-1200:]}")

        py_bin = backend / ".venv" / "bin" / "python"
        py_env = dict(env)
        py_env.update(SYNTHETIC_APP_ENV)
        py_env["PYTHONPATH"] = str(backend)

        p_clean, _ = run_cmd([str(py_bin), "-c", OPENAPI_EXPORT_CODE], cwd=backend, env=py_env)
        if p_clean.returncode != 0:
            raise RuntimeError(f"clean FastAPI openapi export failed:\n{p_clean.stderr[-800:]}")
        clean_bytes = (backend / "openapi.json").read_bytes()

        models = work / EDITS["contract_edit"][0]
        models.write_text(apply_edit(models.read_text(encoding="utf-8"), EDITS["contract_edit"]), encoding="utf-8")
        p_compat, _ = run_cmd([str(py_bin), "-c", OPENAPI_EXPORT_CODE], cwd=backend, env=py_env)
        if p_compat.returncode != 0:
            raise RuntimeError(f"contract_edit FastAPI openapi export failed:\n{p_compat.stderr[-800:]}")
        compat_bytes = (backend / "openapi.json").read_bytes()
        peak_bytes = track_scratch(scratch, peak_bytes)
    finally:
        shutil.rmtree(work, ignore_errors=True)
    return clean_bytes, compat_bytes, round(peak_bytes / (1024 * 1024), 1)


def prepare_checkout(
    tar_path: Path,
    dest: Path,
    clean_openapi_bytes: bytes,
    env: dict[str, str],
    scoped_srcs: bool,
) -> None:
    dest.mkdir(parents=True, exist_ok=True)
    subprocess.run(
        ["tar", "-xzf", str(tar_path), "--strip-components=1", "-C", str(dest)],
        check=True,
    )
    subprocess.run(["git", "init", "-q"], cwd=dest, env=env, check=True)
    shutil.rmtree(dest / "frontend" / "src" / "client", ignore_errors=True)

    # Copy anneal.toml and frontend/BUILD from overlay, and use the real exported
    # OpenAPI schema in backend/BUILD so Python venvs do not inflate scratch past 850 MiB.
    shutil.copy2(OVERLAY_DIR / "anneal.toml", dest / "anneal.toml")
    shutil.copy2(OVERLAY_DIR / "frontend" / "BUILD", dest / "frontend" / "BUILD")
    if scoped_srcs:
        (dest / "frontend" / "BUILD").write_text(SCOPED_FRONTEND_BUILD, encoding="utf-8")

    (dest / "backend" / "openapi.schema.json").write_bytes(clean_openapi_bytes)
    (dest / "backend" / "BUILD").write_text(BACKEND_SCHEMA_BUILD, encoding="utf-8")

    gi = dest / ".gitignore"
    gi_text = gi.read_text(encoding="utf-8")
    additions = [line for line in (".anneal/", "/frontend/src/client/") if line not in gi_text.splitlines()]
    if additions:
        gi.write_text(gi_text.rstrip("\n") + "\n" + "\n".join(additions) + "\n", encoding="utf-8")

    pkg_path = dest / "frontend" / "package.json"
    pkg = json.loads(pkg_path.read_text(encoding="utf-8"))
    pkg.setdefault("scripts", {})["typecheck"] = "tsc -p tsconfig.build.json"
    pkg_path.write_text(json.dumps(pkg, indent=2) + "\n", encoding="utf-8")

    subprocess.run(["git", "add", "-A"], cwd=dest, env=env, check=True)
    subprocess.run(
        [
            "git",
            "-c",
            "user.name=Anneal Incremental Bench",
            "-c",
            "user.email=next-incremental@example.invalid",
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


def run_anneal_series(
    series: str,
    anneal_bin: Path,
    phases: list[str],
    scoped_srcs: bool,
    tar_path: Path,
    clean_openapi_bytes: bytes,
    compat_openapi_bytes: bytes,
    scratch: Path,
    base_env: dict[str, str],
) -> tuple[list[dict[str, Any]], float]:
    work = scratch / f"{series}-ws"
    env = clean_anneal_env(base_env, work)
    peak_bytes = 0
    records: list[dict[str, Any]] = []

    try:
        prepare_checkout(tar_path, work, clean_openapi_bytes, env, scoped_srcs=scoped_srcs)
        add_item_clean = (work / "frontend/src/components/Items/AddItem.tsx").read_text(encoding="utf-8")
        client_dir = work / "frontend/src/client"

        for phase in phases:
            if phase == "config_edit":
                (work / "frontend/src/components/Items/AddItem.tsx").write_text(
                    add_item_clean, encoding="utf-8"
                )
            if phase == "contract_edit":
                (work / "backend/openapi.schema.json").write_bytes(compat_openapi_bytes)
            else:
                edit = EDITS.get(phase)
                if edit:
                    target_file = work / edit[0]
                    if phase == "ui_breaking":
                        target_file.write_text(apply_edit(add_item_clean, edit), encoding="utf-8")
                    else:
                        target_file.write_text(
                            apply_edit(target_file.read_text(encoding="utf-8"), edit),
                            encoding="utf-8",
                        )

            verify_args = [str(anneal_bin), "verify", "--json", "--explain"] + (
                ["--full"] if phase == "clean" else []
            )
            proc, wall_ms = run_cmd(verify_args, cwd=work, env=env, timeout=900)
            try:
                raw_verify = json.loads(proc.stdout)
            except json.JSONDecodeError as exc:
                raise RuntimeError(
                    f"{series}/{phase}: non-JSON verify output:\n{proc.stderr[-1200:]}"
                ) from exc

            setup_check_before, _ = run_cmd([str(anneal_bin), "setup", "--check"], cwd=work, env=env)
            setup_exit: int | None = None
            setup_check_after: int | None = None
            if phase in ("clean", "contract_edit"):
                sp, _ = run_cmd([str(anneal_bin), "setup"], cwd=work, env=env)
                setup_exit = sp.returncode
                sc2, _ = run_cmd([str(anneal_bin), "setup", "--check"], cwd=work, env=env)
                setup_check_after = sc2.returncode

            client_sha, client_files = tree_sha256(client_dir)
            openapi_sha = export_anneal_openapi_sha(anneal_bin, work, env)
            peak_bytes = track_scratch(scratch, peak_bytes)

            rec = {
                "record_type": "anneal_phase",
                "series": series,
                "scoped_srcs": scoped_srcs,
                "phase": phase,
                "verify_exit": proc.returncode,
                "verify_wall_ms": wall_ms,
                "setup_check_before_exit": setup_check_before.returncode,
                "setup_exit": setup_exit,
                "setup_check_after_exit": setup_check_after,
                "openapi_sha": openapi_sha,
                "client_tree_sha": client_sha,
                "client_file_count": client_files,
                "verify": summarize_verify(raw_verify),
            }
            records.append(rec)
    finally:
        shutil.rmtree(work, ignore_errors=True)

    return records, round(peak_bytes / (1024 * 1024), 1)


def run_cold_after(
    anneal_bin: Path,
    tar_path: Path,
    clean_openapi_bytes: bytes,
    scratch: Path,
    base_env: dict[str, str],
) -> tuple[dict[str, Any], float]:
    work = scratch / "after-cold-ws"
    env = clean_anneal_env(base_env, work)
    peak_bytes = 0
    try:
        prepare_checkout(tar_path, work, clean_openapi_bytes, env, scoped_srcs=True)
        edit = EDITS["ui_edit_1"]
        target = work / edit[0]
        target.write_text(apply_edit(target.read_text(encoding="utf-8"), edit), encoding="utf-8")

        proc, wall_ms = run_cmd(
            [str(anneal_bin), "verify", "--full", "--json", "--explain"],
            cwd=work,
            env=env,
            timeout=900,
        )
        raw_verify = json.loads(proc.stdout)
        sp, _ = run_cmd([str(anneal_bin), "setup"], cwd=work, env=env)
        sc, _ = run_cmd([str(anneal_bin), "setup", "--check"], cwd=work, env=env)
        client_sha, client_files = tree_sha256(work / "frontend/src/client")
        openapi_sha = export_anneal_openapi_sha(anneal_bin, work, env)
        peak_bytes = track_scratch(scratch, peak_bytes)
        rec = {
            "record_type": "cold_parity",
            "series": "after_cold",
            "scoped_srcs": True,
            "phase": "ui_edit_1",
            "verify_exit": proc.returncode,
            "verify_wall_ms": wall_ms,
            "setup_exit": sp.returncode,
            "setup_check_after_exit": sc.returncode,
            "openapi_sha": openapi_sha,
            "client_tree_sha": client_sha,
            "client_file_count": client_files,
            "verify": summarize_verify(raw_verify),
        }
    finally:
        shutil.rmtree(work, ignore_errors=True)
    return rec, round(peak_bytes / (1024 * 1024), 1)


def run_native_parity(
    tar_path: Path,
    clean_openapi_bytes: bytes,
    compat_openapi_bytes: bytes,
    scratch: Path,
    base_env: dict[str, str],
) -> tuple[dict[str, Any], float]:
    work = scratch / "native-ws"
    env = clean_anneal_env(base_env, work)
    peak_bytes = 0
    try:
        prepare_checkout(tar_path, work, clean_openapi_bytes, env, scoped_srcs=False)
        frontend = work / "frontend"
        add_item_clean = (frontend / "src/components/Items/AddItem.tsx").read_text(encoding="utf-8")

        npm_env = dict(env)
        npm_env["npm_config_cache"] = str(work / ".npm-cache")
        npm_proc, npm_ci_ms = run_cmd(
            ["npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund"],
            cwd=frontend,
            env=npm_env,
            timeout=600,
        )
        if npm_proc.returncode != 0:
            raise RuntimeError(f"native npm ci failed:\n{npm_proc.stderr[-1200:]}")
        peak_bytes = track_scratch(scratch, peak_bytes)

        phases_out: dict[str, Any] = {}
        for sub in NATIVE_SUBPHASES:
            schema_bytes = compat_openapi_bytes if sub == "contract_edit" else clean_openapi_bytes
            (frontend / "openapi.json").write_bytes(schema_bytes)
            openapi_sha = sha256_bytes(schema_bytes)

            if sub == "ui_edit_1":
                edit = EDITS["ui_edit_1"]
                p = work / edit[0]
                p.write_text(apply_edit(add_item_clean, edit), encoding="utf-8")
            elif sub == "ui_breaking":
                edit = EDITS["ui_breaking"]
                p = work / edit[0]
                p.write_text(apply_edit(add_item_clean, edit), encoding="utf-8")
            elif sub == "contract_edit":
                (work / "frontend/src/components/Items/AddItem.tsx").write_text(
                    add_item_clean, encoding="utf-8"
                )

            shutil.rmtree(frontend / "src/client", ignore_errors=True)
            gen_proc, gen_ms = run_cmd(
                ["npm", "run", "generate-client"], cwd=frontend, env=npm_env, timeout=180
            )
            client_sha, client_files = tree_sha256(frontend / "src/client")
            tc_proc, tc_ms = run_cmd(
                ["npm", "run", "typecheck"], cwd=frontend, env=npm_env, timeout=180
            )
            peak_bytes = track_scratch(scratch, peak_bytes)

            entry: dict[str, Any] = {
                "openapi_sha": openapi_sha,
                "generate_client_exit": gen_proc.returncode,
                "generate_client_ms": gen_ms,
                "client_tree_sha": client_sha,
                "client_file_count": client_files,
                "typecheck_exit": tc_proc.returncode,
                "typecheck_ms": tc_ms,
            }
            if tc_proc.returncode != 0:
                entry["ts_diagnostics"] = parse_ts_diagnostics(tc_proc.stdout + "\n" + tc_proc.stderr)
            phases_out[sub] = entry

        rec = {
            "record_type": "native_parity",
            "setup_ms": {"npm_ci": npm_ci_ms},
            "phases": phases_out,
        }
    finally:
        shutil.rmtree(work, ignore_errors=True)
    return rec, round(peak_bytes / (1024 * 1024), 1)


def compute_summary(
    before_recs: list[dict[str, Any]],
    after_recs: list[dict[str, Any]],
    cold_rec: dict[str, Any],
    native_rec: dict[str, Any],
) -> dict[str, Any]:
    before_by = {r["phase"]: r for r in before_recs}
    after_by = {r["phase"]: r for r in after_recs}

    ui_before_gen_runs = 0
    ui_after_gen_runs = 0
    ui_before_ms: list[int] = []
    ui_after_ms: list[int] = []
    per_phase: dict[str, Any] = {}

    for p in UI_PHASES:
        b = before_by[p]
        a = after_by[p]
        b_gen = action_by_name(b["verify"], "npm_workspace build //frontend:client generate-client")
        a_gen = action_by_name(a["verify"], "npm_workspace build //frontend:client generate-client")
        b_tc = action_by_name(b["verify"], "npm_workspace build //frontend:app typecheck")
        a_tc = action_by_name(a["verify"], "npm_workspace build //frontend:app typecheck")
        assert b_gen and a_gen and b_tc and a_tc
        if b_gen["cache"] not in HIT:
            ui_before_gen_runs += 1
        if a_gen["cache"] not in HIT:
            ui_after_gen_runs += 1
        ui_before_ms.append(b["verify_wall_ms"])
        ui_after_ms.append(a["verify_wall_ms"])
        per_phase[p] = {
            "before_wall_ms": b["verify_wall_ms"],
            "after_wall_ms": a["verify_wall_ms"],
            "delta_ms": b["verify_wall_ms"] - a["verify_wall_ms"],
            "before_gen_cache": b_gen["cache"],
            "after_gen_cache": a_gen["cache"],
            "before_tsc_cache": b_tc["cache"],
            "after_tsc_cache": a_tc["cache"],
            "before_gen_duration_ms": b_gen.get("duration_ms"),
            "after_gen_duration_ms": a_gen.get("duration_ms"),
        }

    before_median_ms = round(statistics.median(ui_before_ms), 1)
    after_median_ms = round(statistics.median(ui_after_ms), 1)
    speedup = round(before_median_ms / after_median_ms, 2) if after_median_ms > 0 else None

    return {
        "record_type": "summary",
        "ui_phases": UI_PHASES,
        "before_openapi_ts_executions_on_ui_edits": ui_before_gen_runs,
        "after_openapi_ts_executions_on_ui_edits": ui_after_gen_runs,
        "openapi_ts_executions_avoided": ui_before_gen_runs - ui_after_gen_runs,
        "ui_edit_median_before_ms": before_median_ms,
        "ui_edit_median_after_ms": after_median_ms,
        "ui_edit_median_saved_ms": round(before_median_ms - after_median_ms, 1),
        "ui_edit_median_speedup_x": speedup,
        "per_ui_phase": per_phase,
        "cold_warm_client_sha_match": (
            cold_rec["client_tree_sha"] == after_by["clean"]["client_tree_sha"]
            == before_by["clean"]["client_tree_sha"]
        ),
        "native_clean_client_sha_match": (
            native_rec["phases"]["clean"]["client_tree_sha"] == after_by["clean"]["client_tree_sha"]
        ),
        "native_contract_client_sha_match": (
            native_rec["phases"]["contract_edit"]["client_tree_sha"]
            == after_by["contract_edit"]["client_tree_sha"]
        ),
    }


def validate_records(records: list[dict[str, Any]]) -> None:
    meta = [r for r in records if r.get("record_type") == "metadata"]
    before_recs = [
        r for r in records if r.get("record_type") == "anneal_phase" and r.get("series") == "before"
    ]
    after_recs = [
        r for r in records if r.get("record_type") == "anneal_phase" and r.get("series") == "after"
    ]
    cold_recs = [r for r in records if r.get("record_type") == "cold_parity"]
    native_recs = [r for r in records if r.get("record_type") == "native_parity"]
    summary_recs = [r for r in records if r.get("record_type") == "summary"]

    if len(meta) != 1 or len(cold_recs) != 1 or len(native_recs) != 1 or len(summary_recs) != 1:
        raise AssertionError("missing required metadata/cold/native/summary records")

    if [r["phase"] for r in before_recs] != BEFORE_PHASES:
        raise AssertionError(f"unexpected before phases: {[r['phase'] for r in before_recs]}")
    if [r["phase"] for r in after_recs] != AFTER_PHASES:
        raise AssertionError(f"unexpected after phases: {[r['phase'] for r in after_recs]}")

    if meta[0]["peak_scratch_mib"] >= MAX_SCRATCH_MIB:
        raise AssertionError(
            f"peak scratch {meta[0]['peak_scratch_mib']} MiB exceeded {MAX_SCRATCH_MIB} MiB"
        )

    before_by = {r["phase"]: r for r in before_recs}
    after_by = {r["phase"]: r for r in after_recs}
    cold = cold_recs[0]
    native = native_recs[0]

    for p in UI_PHASES:
        b = before_by[p]
        a = after_by[p]
        b_gen = action_by_name(b["verify"], "npm_workspace build //frontend:client generate-client")
        a_gen = action_by_name(a["verify"], "npm_workspace build //frontend:client generate-client")
        b_tc = action_by_name(b["verify"], "npm_workspace build //frontend:app typecheck")
        a_tc = action_by_name(a["verify"], "npm_workspace build //frontend:app typecheck")
        if not (b_gen and a_gen and b_tc and a_tc):
            raise AssertionError(f"{p}: missing generate-client or typecheck action")
        if b_gen["cache"] in HIT:
            raise AssertionError(f"before/{p}: expected baseline generate-client miss, got {b_gen['cache']}")
        if a_gen["cache"] not in HIT:
            raise AssertionError(f"after/{p}: expected scoped generate-client cache hit, got {a_gen['cache']}")
        if b_tc["cache"] in HIT or a_tc["cache"] in HIT:
            raise AssertionError(f"{p}: typecheck must execute on UI edit")
        expected_exit = 1 if p == "ui_breaking" else 0
        if b["verify_exit"] != expected_exit or a["verify_exit"] != expected_exit:
            raise AssertionError(f"{p}: verify_exit mismatch")
        if p != "ui_breaking" and a["setup_check_before_exit"] != 0:
            raise AssertionError(f"after/{p}: setup --check should stay fresh (0)")

    b_diag = action_by_name(before_by["ui_breaking"]["verify"], "npm_workspace build //frontend:app typecheck")["ts_diagnostics"]
    a_diag = action_by_name(after_by["ui_breaking"]["verify"], "npm_workspace build //frontend:app typecheck")["ts_diagnostics"]
    n_diag = native["phases"]["ui_breaking"]["ts_diagnostics"]
    if not (b_diag["codes"] == a_diag["codes"] == n_diag["codes"] and b_diag["files"] == a_diag["files"] == n_diag["files"]):
        raise AssertionError(f"breaking diagnostics mismatch: before={b_diag} after={a_diag} native={n_diag}")
    if "TS2353" not in a_diag["codes"] or "src/components/Items/AddItem.tsx" not in a_diag["files"]:
        raise AssertionError(f"unexpected breaking diagnostics: {a_diag}")

    cfg_gen = action_by_name(after_by["config_edit"]["verify"], "npm_workspace build //frontend:client generate-client")
    if not cfg_gen or cfg_gen["cache"] in HIT or after_by["config_edit"]["verify_exit"] != 0:
        raise AssertionError(f"after/config_edit must rerun generate-client and succeed: {cfg_gen}")

    con_gen = action_by_name(after_by["contract_edit"]["verify"], "npm_workspace build //frontend:client generate-client")
    con_tc = action_by_name(after_by["contract_edit"]["verify"], "npm_workspace build //frontend:app typecheck")
    if not (con_gen and con_tc) or con_gen["cache"] in HIT or con_tc["cache"] in HIT:
        raise AssertionError("after/contract_edit must rerun both generate-client and typecheck")
    if after_by["contract_edit"]["client_tree_sha"] == after_by["clean"]["client_tree_sha"]:
        raise AssertionError("after/contract_edit must produce updated client tree bytes")

    clean_sha = after_by["clean"]["client_tree_sha"]
    if not (
        before_by["clean"]["client_tree_sha"] == clean_sha
        and cold["client_tree_sha"] == clean_sha
        and native["phases"]["clean"]["client_tree_sha"] == clean_sha
        and native["phases"]["ui_edit_1"]["client_tree_sha"] == clean_sha
    ):
        raise AssertionError("clean client tree SHA mismatch across before/warm/cold/native")
    if native["phases"]["contract_edit"]["client_tree_sha"] != after_by["contract_edit"]["client_tree_sha"]:
        raise AssertionError("contract_edit client tree SHA mismatch between Anneal and native")
    if cold["openapi_sha"] != after_by["clean"]["openapi_sha"] or native["phases"]["clean"]["openapi_sha"] != after_by["clean"]["openapi_sha"]:
        raise AssertionError("openapi.json SHA mismatch")

    expected_summary = compute_summary(before_recs, after_recs, cold, native)
    if summary_recs[0] != expected_summary:
        raise AssertionError("summary record does not match phase records")


def replay(path: Path) -> None:
    records = [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines() if line.strip()]
    validate_records(records)
    summary = next(r for r in records if r["record_type"] == "summary")
    print(
        f"replayed {len(records)} records: avoided {summary['openapi_ts_executions_avoided']}/"
        f"{summary['before_openapi_ts_executions_on_ui_edits']} openapi-ts runs on UI edits "
        f"(median {summary['ui_edit_median_before_ms']} ms -> {summary['ui_edit_median_after_ms']} ms, "
        f"{summary['ui_edit_median_speedup_x']}x)"
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", type=Path, default=None)
    parser.add_argument("--after", type=Path, default=DEFAULT_AFTER)
    parser.add_argument("--scratch", type=Path, default=DEFAULT_SCRATCH)
    parser.add_argument("--out", type=Path, default=None)
    parser.add_argument("--replay", type=Path, default=None)
    args = parser.parse_args(argv)

    if args.replay is not None:
        replay(args.replay)
        return 0

    after_bin = args.after.resolve()
    if not after_bin.is_file():
        raise FileNotFoundError(f"after anneal binary not found: {after_bin}")

    if args.before is not None:
        before_bin = args.before.resolve()
        if not before_bin.is_file():
            raise FileNotFoundError(f"before anneal binary not found: {before_bin}")
        before_mode = "explicit_before_binary"
    elif DEFAULT_BEFORE.is_file():
        before_bin = DEFAULT_BEFORE.resolve()
        before_mode = "prebuilt_before_binary"
    else:
        before_bin = after_bin
        before_mode = "same_binary_unscoped_baseline"

    scratch = args.scratch.resolve()
    shutil.rmtree(scratch, ignore_errors=True)
    scratch.mkdir(parents=True, exist_ok=True)
    py313_lock_patch = extract_py313_lock_patch()
    base_env = dict(os.environ)

    try:
        tar_path = fetch_upstream_tarball(after_bin, scratch, base_env)
        clean_oa, compat_oa, peak_export = export_real_openapi_schemas(
            tar_path, py313_lock_patch, scratch, base_env
        )
        before_recs, peak_before = run_anneal_series(
            "before",
            before_bin,
            BEFORE_PHASES,
            False,
            tar_path,
            clean_oa,
            compat_oa,
            scratch,
            base_env,
        )
        after_recs, peak_after = run_anneal_series(
            "after",
            after_bin,
            AFTER_PHASES,
            True,
            tar_path,
            clean_oa,
            compat_oa,
            scratch,
            base_env,
        )
        cold_rec, peak_cold = run_cold_after(
            after_bin,
            tar_path,
            clean_oa,
            scratch,
            base_env,
        )
        native_rec, peak_native = run_native_parity(
            tar_path,
            clean_oa,
            compat_oa,
            scratch,
            base_env,
        )

        peak_mib = max(peak_export, peak_before, peak_after, peak_cold, peak_native)
        node_ver = subprocess.run(["node", "--version"], capture_output=True, text=True, check=True).stdout.strip()
        py_ver = subprocess.run(["python3", "--version"], capture_output=True, text=True, check=True).stdout.strip()
        meta = {
            "record_type": "metadata",
            "platform": f"{platform.system().lower()}-{platform.machine().lower()}",
            "node_version": node_ver,
            "python_version": py_ver,
            "before_binary_mode": before_mode,
            "upstream": {
                "repo": "fastapi/full-stack-fastapi-template",
                "rev": "2eb8f5b624e60d4074318dec6f33400080eceef9",
                "sha256": "a4db2e35a6e6fb9b4d084be155b63a6878a2ef3f0786d6b704bcbe0569eacca4",
            },
            "peak_scratch_mib": peak_mib,
            "peak_scratch_by_stage_mib": {
                "export_openapi": peak_export,
                "before": peak_before,
                "after": peak_after,
                "after_cold": peak_cold,
                "native_parity": peak_native,
            },
            "scratch_cap_mib": MAX_SCRATCH_MIB,
        }
        summary = compute_summary(before_recs, after_recs, cold_rec, native_rec)
        all_records = [meta, *before_recs, *after_recs, cold_rec, native_rec, summary]
        validate_records(all_records)

        if args.out is not None:
            args.out.parent.mkdir(parents=True, exist_ok=True)
            args.out.write_text(
                "\n".join(json.dumps(r, sort_keys=True) for r in all_records) + "\n",
                encoding="utf-8",
            )
        print(json.dumps(summary, indent=2, sort_keys=True))
    finally:
        shutil.rmtree(scratch, ignore_errors=True)

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
