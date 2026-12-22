#!/usr/bin/env python3
"""Reproducible managed-graph acceptance replays for FastAPI (f2 + f5) and ipywidgets (w1 + w4).

Demonstrates that plain `anneal verify` (affected and `--full`, WITHOUT `--with-native`)
catches or structurally eliminates all four historic regressions from
docs/benchmarks/native-checks.md when:
  - FastAPI models OpenAPI export -> TypeScript client directory -> TypeScript check/build
    and offline tests in the managed graph, removes `frontend/src/client/` from Git, and
    uses `anneal setup` for editor copies.
  - ipywidgets models the full 319-test Python widget protocol pytest suite in the managed
    graph, migrates all five generated version files out of Git, and uses `anneal setup`
    for editor copies.

Reads baseline checkouts under target/native-study/checkouts strictly read-only (or builds
from target/native-study/tarballs + scripts/fixtures/native-checks if --from-tarballs is
passed), provisions explicit read-only local toolchain roots under target/managed-study/toolchains,
and runs all experiment commands completely offline inside Anneal's sealed sandbox.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import sys
from contextlib import contextmanager
from functools import partial
from pathlib import Path
from typing import Any

from replay_common import (
    build_base_env,
    manifest_tool_paths,
    parse_pytest_counts,
    resolve_toolchain_manifest,
    run_cmd as _run_cmd,
    sha256_file,
)

run_cmd = partial(_run_cmd, timeout_seconds=300)
REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_STUDY_DIR = REPO_ROOT / "target" / "managed-study"
DEFAULT_BASELINE_DIR = REPO_ROOT / "target" / "native-study"
DEFAULT_FIXTURE_DIR = REPO_ROOT / "scripts" / "fixtures" / "managed-checks"
DEFAULT_NATIVE_PATCH_DIR = REPO_ROOT / "scripts" / "fixtures" / "native-checks"
DEFAULT_RELEASE_ANNEAL = REPO_ROOT / "target" / "release" / "anneal"
DEFAULT_DEBUG_ANNEAL = REPO_ROOT / "target" / "debug" / "anneal"
DEFAULT_JSONL = REPO_ROOT / "docs" / "benchmarks" / "managed-checks.jsonl"

EXPECTED_UPSTREAM_TREES = {
    "fastapi": "64193f8a763ba678d4f78f8de1729a59cf9c085d",
    "ipywidgets": "e105be7159476f7e875954fc6deda22f80c9969c",
}

EXPECTED_BASELINE_TREES = {
    "fastapi_f2": "50ba449485806ae0bb47b17c5995cea029349a8a",
    "fastapi_f5": "d2c1a8c629d66de7d5f042e1c86aec1936723ccd",
    "ipywidgets_w1": "bd7f6c6e4e86c0b5768b990971e8578f0475be10",
    "ipywidgets_w4": "36f2ddf8a69b704f0a169c007ba9350bdf0389de",
}

FASTAPI_GENERATED_PATHS = (
    "backend/app/core/generated_constants.py",
    "frontend/src/generatedConstants.ts",
    "frontend/src/client",
)

IPYWIDGETS_GENERATED_FILES = (
    "packages/base/src/version.ts",
    "packages/controls/src/version.ts",
    "python/ipywidgets/ipywidgets/_version.py",
    "python/jupyterlab_widgets/jupyterlab_widgets/_version.py",
    "python/widgetsnbextension/widgetsnbextension/_version.py",
)

IPYWIDGETS_PIP_SPECS = (
    "comm>=0.1.3",
    "ipython>=6.1.0",
    "traitlets>=4.3.1",
    "widgetsnbextension~=4.0.14",
    "jupyterlab_widgets~=3.0.15",
    "jsonschema",
    "ipykernel<7",
    "pytest>=3.6.0",
    "pytest-cov",
    "pytz",
)


def default_anneal_bin() -> Path:
    if DEFAULT_RELEASE_ANNEAL.is_file():
        return DEFAULT_RELEASE_ANNEAL
    return DEFAULT_DEBUG_ANNEAL


def hash_directory_files(root: Path) -> dict[str, str]:
    out: dict[str, str] = {}
    for p in sorted(root.rglob("*")):
        if p.is_file() and not p.name.startswith("."):
            out[p.relative_to(root).as_posix()] = sha256_file(p)
    return out


def git(cwd: Path, args: list[str], env: dict[str, str]) -> str:
    res = run_cmd(["git", *args], cwd, env)
    if res["exit"] != 0:
        raise RuntimeError(f"git {' '.join(args)} failed in {cwd}: {res['stderr']}")
    return res["stdout"].strip()


def snapshot_baseline_state(baseline_dir: Path, env: dict[str, str]) -> dict[str, dict[str, str]]:
    """Read-only fingerprint of target/native-study/checkouts to prove zero mutation."""
    state: dict[str, dict[str, str]] = {}
    for key, dirname, expected_upstream, expected_base in (
        ("fastapi", "fastapi-f5", EXPECTED_UPSTREAM_TREES["fastapi"], EXPECTED_BASELINE_TREES["fastapi_f5"]),
        ("ipywidgets", "ipywidgets-w4", EXPECTED_UPSTREAM_TREES["ipywidgets"], EXPECTED_BASELINE_TREES["ipywidgets_w4"]),
    ):
        repo = baseline_dir / "checkouts" / dirname
        if not (repo / ".git").is_dir():
            raise RuntimeError(f"Missing read-only baseline checkout: {repo}")
        root_commit = git(repo, ["rev-list", "--max-parents=0", "HEAD"], env)
        upstream_tree = git(repo, ["rev-parse", f"{root_commit}^{{tree}}"], env)
        if upstream_tree != expected_upstream:
            raise RuntimeError(f"Unexpected upstream tree for {repo}: {upstream_tree}")
        head = git(repo, ["rev-parse", "HEAD"], env)
        base_tree = git(repo, ["rev-parse", "HEAD~1^{tree}"], env)
        if base_tree != expected_base:
            raise RuntimeError(f"Unexpected HEAD~1 tree for {repo}: {base_tree} != {expected_base}")
        status = git(repo, ["status", "--short"], env)
        if status:
            raise RuntimeError(f"Baseline checkout {repo} is dirty:\n{status}")
        state[key] = {
            "head": head,
            "upstream_tree": upstream_tree,
            "base_tree": base_tree,
            "status": status,
        }
    return state


def provision_toolchains(
    study_dir: Path,
    fastapi_source: Path,
    manifest_path: Path,
    env: dict[str, str],
    rebuild: bool,
) -> dict[str, str]:
    """Provision explicit read-only local toolchain roots under target/managed-study/toolchains."""
    tc_base = study_dir / "toolchains"
    if rebuild and tc_base.exists():
        shutil.rmtree(tc_base)
    tc_base.mkdir(parents=True, exist_ok=True)

    uv = shutil.which("uv", path=env["PATH"])
    npm = shutil.which("npm", path=env["PATH"])
    if not uv or not npm:
        raise RuntimeError(f"Missing uv ({uv}) or npm ({npm}) in PATH")

    # 1. FastAPI backend Python venv from locked pyproject.toml + uv.lock
    fa_py_env = tc_base / "fastapi" / "py-env"
    fa_py_venv = fa_py_env / ".venv"
    fa_py_env.mkdir(parents=True, exist_ok=True)
    for fname in ("pyproject.toml", "uv.lock"):
        shutil.copy2(fastapi_source / "backend" / fname, fa_py_env / fname)
    if not (fa_py_venv / "bin" / "python").exists():
        r = run_cmd([uv, "sync", "--frozen", "--no-install-project", "--offline"], fa_py_env, env)
        if r["exit"] != 0:
            raise RuntimeError(f"FastAPI uv sync offline failed:\n{r['stderr']}")

    fa_py_base = run_cmd(
        [
            str(fa_py_venv / "bin" / "python"),
            "-c",
            "import pathlib, sys; print(pathlib.Path(sys.base_prefix).resolve())",
        ],
        fa_py_env,
        env,
    )
    if fa_py_base["exit"] != 0:
        raise RuntimeError(f"Resolving FastAPI Python base_prefix failed:\n{fa_py_base['stderr']}")

    # 2. FastAPI frontend node_modules from locked package.json + package-lock.json
    fa_node_env = tc_base / "fastapi" / "node-env"
    fa_node_modules = fa_node_env / "node_modules"
    fa_node_env.mkdir(parents=True, exist_ok=True)
    for fname in ("package.json", "package-lock.json"):
        shutil.copy2(fastapi_source / "frontend" / fname, fa_node_env / fname)
    if not (fa_node_modules / ".bin" / "tsc").exists():
        r = run_cmd([npm, "ci", "--ignore-scripts", "--offline"], fa_node_env, env)
        if r["exit"] != 0:
            raise RuntimeError(f"FastAPI npm ci offline failed:\n{r['stderr']}")

    # 3. ipywidgets Python pytest venv built on Nix Python 3.13
    iw_py_env = tc_base / "ipywidgets" / "py-env"
    iw_py_venv = iw_py_env / ".venv"
    iw_py_env.mkdir(parents=True, exist_ok=True)
    tools = manifest_tool_paths(manifest_path)
    py3 = str(tools.get("python3") or shutil.which("python3", path=env["PATH"]))
    if not (iw_py_venv / "bin" / "pytest").exists():
        r_venv = run_cmd([uv, "venv", "--python", py3, str(iw_py_venv)], iw_py_env, env)
        if r_venv["exit"] != 0:
            raise RuntimeError(f"ipywidgets uv venv failed:\n{r_venv['stderr']}")
        r_pip = run_cmd(
            [
                uv,
                "pip",
                "install",
                "--python",
                str(iw_py_venv / "bin" / "python"),
                "--offline",
                *IPYWIDGETS_PIP_SPECS,
            ],
            iw_py_env,
            env,
        )
        if r_pip["exit"] != 0:
            raise RuntimeError(f"ipywidgets uv pip install offline failed:\n{r_pip['stderr']}")

    return {
        "FASTAPI_PY_VENV": str(fa_py_venv.resolve()),
        "FASTAPI_PY_BASE": fa_py_base["stdout"].strip(),
        "FASTAPI_NODE_ENV": str(fa_node_env.resolve()),
        "FASTAPI_NODE_MODULES": str(fa_node_modules.resolve()),
        "IPYWIDGETS_PY_VENV": str(iw_py_venv.resolve()),
    }


def render_template(template_path: Path, values: dict[str, str]) -> str:
    text = template_path.read_text(encoding="utf-8")
    for key, val in values.items():
        text = text.replace(f"@{key}@", val)
    unresolved = re.findall(r"@[A-Z0-9_]+@", text)
    if unresolved:
        raise RuntimeError(f"Unresolved placeholders in {template_path}: {unresolved}")
    return text


def prepare_from_tarballs(
    dest: Path,
    tarball: Path,
    patches: list[Path],
    expected_upstream: str,
    expected_final: str,
    env: dict[str, str],
) -> None:
    dest.mkdir(parents=True, exist_ok=True)
    r = run_cmd(["tar", "-xzf", str(tarball), "--strip-components=1", "-C", str(dest)], dest.parent, env)
    if r["exit"] != 0:
        raise RuntimeError(f"tar extract {tarball} failed: {r['stderr']}")
    git(dest, ["init", "-q", "-b", "main"], env)
    git(dest, ["config", "user.name", "Anneal Study"], env)
    git(dest, ["config", "user.email", "study@example.com"], env)
    git(dest, ["add", "-f", "-A"], env)
    tree = git(dest, ["write-tree"], env)
    if tree != expected_upstream:
        raise RuntimeError(f"Upstream tree mismatch in {dest}: {tree} != {expected_upstream}")
    git(dest, ["commit", "-q", "-m", "upstream"], env)
    for patch in patches:
        git(dest, ["apply", str(patch)], env)
        git(dest, ["add", "-A"], env)
        git(dest, ["commit", "-q", "-m", f"apply {patch.name}"], env)
    final_tree = git(dest, ["rev-parse", "HEAD^{tree}"], env)
    if final_tree != expected_final:
        raise RuntimeError(f"Final baseline tree mismatch in {dest}: {final_tree} != {expected_final}")


def prepare_managed_checkouts(
    study_dir: Path,
    baseline_dir: Path,
    fixture_dir: Path,
    native_patch_dir: Path,
    from_tarballs: bool,
    manifest_path: Path,
    env: dict[str, str],
    rebuild_toolchains: bool,
) -> tuple[dict[str, Path], dict[str, str], dict[str, str]]:
    """Build clean disposable managed checkouts under target/managed-study/checkouts."""
    checkouts_dir = study_dir / "checkouts"
    fa_dir = checkouts_dir / "fastapi-managed"
    iw_dir = checkouts_dir / "ipywidgets-managed"
    for d in (fa_dir, iw_dir):
        if d.exists():
            shutil.rmtree(d)
    checkouts_dir.mkdir(parents=True, exist_ok=True)

    if from_tarballs:
        prepare_from_tarballs(
            fa_dir,
            baseline_dir / "tarballs" / "fastapi-0.8.0.tar.gz",
            [native_patch_dir / "f2.patch", native_patch_dir / "f5.patch"],
            EXPECTED_UPSTREAM_TREES["fastapi"],
            EXPECTED_BASELINE_TREES["fastapi_f5"],
            env,
        )
        prepare_from_tarballs(
            iw_dir,
            baseline_dir / "tarballs" / "ipywidgets-8.1.7.tar.gz",
            [native_patch_dir / "w1.patch", native_patch_dir / "w4.patch"],
            EXPECTED_UPSTREAM_TREES["ipywidgets"],
            EXPECTED_BASELINE_TREES["ipywidgets_w4"],
            env,
        )
    else:
        for src_name, dst, expected_tree in (
            ("fastapi-f5", fa_dir, EXPECTED_BASELINE_TREES["fastapi_f5"]),
            ("ipywidgets-w4", iw_dir, EXPECTED_BASELINE_TREES["ipywidgets_w4"]),
        ):
            src = baseline_dir / "checkouts" / src_name
            r = run_cmd(["git", "clone", "--no-hardlinks", "-q", str(src), str(dst)], checkouts_dir, env)
            if r["exit"] != 0:
                raise RuntimeError(f"git clone {src} failed: {r['stderr']}")
            # HEAD~1 is exact f5 / w4 before replay-native-checks appended [[verify.native]].
            git(dst, ["checkout", "-q", "-B", "main", "HEAD~1"], env)
            git(dst, ["config", "user.name", "Anneal Study"], env)
            git(dst, ["config", "user.email", "study@example.com"], env)
            actual_tree = git(dst, ["rev-parse", "HEAD^{tree}"], env)
            if actual_tree != expected_tree:
                raise RuntimeError(f"Tree mismatch for {dst}: {actual_tree} != {expected_tree}")

    tc_values = provision_toolchains(study_dir, fa_dir, manifest_path, env, rebuild_toolchains)

    # Apply FastAPI managed graph fixtures and remove frontend/src/client from Git
    (fa_dir / ".git" / "info" / "exclude").write_text(".anneal/\n")
    git(fa_dir, ["rm", "-q", "-r", "frontend/src/client"], env)
    fa_gi = fa_dir / ".gitignore"
    fa_gi.write_text(fa_gi.read_text(encoding="utf-8").rstrip("\n") + "\n/frontend/src/client/\n")
    (fa_dir / "anneal.toml").write_text(
        render_template(fixture_dir / "fastapi" / "anneal.toml.tmpl", tc_values),
        encoding="utf-8",
    )
    shutil.copy2(fixture_dir / "fastapi" / "backend.BUILD", fa_dir / "backend" / "BUILD")
    shutil.copy2(fixture_dir / "fastapi" / "frontend.BUILD", fa_dir / "frontend" / "BUILD")
    git(fa_dir, ["add", "-A"], env)
    git(fa_dir, ["commit", "-q", "-m", "adopt managed OpenAPI/client/build graph"], env)

    # Apply ipywidgets managed graph fixtures and migrate all 5 generated version files out of Git
    (iw_dir / ".git" / "info" / "exclude").write_text(".anneal/\n")
    git(iw_dir, ["rm", "-q", *IPYWIDGETS_GENERATED_FILES], env)
    iw_gi = iw_dir / ".gitignore"
    iw_gi.write_text(
        iw_gi.read_text(encoding="utf-8").rstrip("\n")
        + "\n"
        + "\n".join("/" + f for f in IPYWIDGETS_GENERATED_FILES)
        + "\n"
    )
    (iw_dir / "anneal.toml").write_text(
        render_template(fixture_dir / "ipywidgets" / "anneal.toml.tmpl", tc_values),
        encoding="utf-8",
    )
    iw_fix = fixture_dir / "ipywidgets"
    for src_name, dst_rel in (
        ("macros.bzl", "tools/anneal/macros.bzl"),
        ("packages.base.BUILD.anneal", "packages/base/BUILD.anneal"),
        ("packages.controls.BUILD.anneal", "packages/controls/BUILD.anneal"),
        ("python.ipywidgets.BUILD.anneal", "python/ipywidgets/BUILD.anneal"),
        ("python.jupyterlab_widgets.BUILD.anneal", "python/jupyterlab_widgets/BUILD.anneal"),
        ("python.widgetsnbextension.BUILD.anneal", "python/widgetsnbextension/BUILD.anneal"),
    ):
        shutil.copy2(iw_fix / src_name, iw_dir / dst_rel)
    git(iw_dir, ["add", "-A"], env)
    git(iw_dir, ["commit", "-q", "-m", "adopt managed protocol pytest and migrate version files"], env)

    managed_trees = {
        "fastapi_managed": git(fa_dir, ["rev-parse", "HEAD^{tree}"], env),
        "ipywidgets_managed": git(iw_dir, ["rev-parse", "HEAD^{tree}"], env),
    }
    return {"fastapi": fa_dir, "ipywidgets": iw_dir}, tc_values, managed_trees


def summarize_verify_json(run_result: dict[str, Any]) -> dict[str, Any]:
    data = json.loads(run_result["stdout"].strip())
    actions = data.get("actions", [])
    failed_actions = []
    failure_messages: dict[str, str] = {}
    for a in actions:
        if a.get("code") != "ok" or a.get("exit") not in (0, None):
            failed_actions.append(a["action"])
            if a.get("message"):
                failure_messages[a["action"]] = a["message"]
    summary = data.get("summary", {})
    scope = data.get("scope") or {}
    return {
        "exit": run_result["exit"],
        "duration_ms": run_result["duration_ms"],
        "ok": data.get("ok"),
        "generated_issues": data.get("generated_issues", []),
        "complete": data.get("complete"),
        "mode": data.get("mode"),
        "actions": len(actions),
        "executed": summary.get("executed"),
        "local_hits": summary.get("local_hits"),
        "skipped": summary.get("skipped"),
        "failed_actions": failed_actions,
        "cases": {a["action"]: a["cases"] for a in actions if a.get("cases")},
        "failure_messages": failure_messages,
        "warnings": data.get("warnings", []),
        "native_checks": data.get("native_checks"),
        "input_groups": len(scope.get("input_groups") or []),
        "unsupported": scope.get("unsupported") or [],
    }


class ManagedProject:
    def __init__(self, project: str, root: Path, anneal_bin: Path, logs_dir: Path, env: dict[str, str]):
        self.project = project
        self.root = root
        self.binary = str(anneal_bin)
        self.logs = logs_dir
        self.env = env
        self.metadata = {
            "project": project,
            "upstream_tree": EXPECTED_UPSTREAM_TREES[project],
            "managed_tree": git(root, ["rev-parse", "HEAD^{tree}"], env),
        }

    def wipe_store(self) -> None:
        store = self.root / ".anneal"
        if store.exists():
            shutil.rmtree(store)

    def remove_paths(self, rel_paths: tuple[str, ...]) -> None:
        for rel in rel_paths:
            p = self.root / rel
            if p.is_dir():
                shutil.rmtree(p)
            elif p.exists() or p.is_symlink():
                p.unlink()

    def cmd(self, log_name: str, *args: str) -> dict[str, Any]:
        return run_cmd([self.binary, *args], self.root, self.env, self.logs / f"{log_name}.log")

    def verify(self, log_name: str, *args: str) -> dict[str, Any]:
        if "--with-native" in args:
            raise AssertionError("Managed replay must never invoke --with-native")
        return summarize_verify_json(self.cmd(log_name, "verify", "--json", *args))

    def setup(self, log_name: str, check: bool = False) -> dict[str, Any]:
        args = ("setup", "--check") if check else ("setup",)
        r = self.cmd(log_name, *args)
        return {
            "exit": r["exit"],
            "duration_ms": r["duration_ms"],
            "stdout": r["stdout"].strip(),
            "stderr": r["stderr"].strip(),
        }

    def outputs_digest(self, log_name: str, target: str) -> str:
        r = self.cmd(log_name, "outputs", target, "--json")
        if r["exit"] != 0:
            raise RuntimeError(f"outputs {target} failed: {r['stderr']}")
        data = json.loads(r["stdout"])
        return data["outputs"][0]["digest"]

    def git_status(self) -> list[str]:
        out = git(self.root, ["status", "--short"], self.env)
        return [ln.strip() for ln in out.splitlines() if ln.strip()]

    @contextmanager
    def edit_file(self, rel_path: str, old: str, new: str):
        path = self.root / rel_path
        original = path.read_bytes()
        text = original.decode("utf-8")
        if text.count(old) != 1:
            raise RuntimeError(f"Expected unique match in {rel_path} for {old!r}")
        try:
            path.write_text(text.replace(old, new, 1), encoding="utf-8")
            yield
        finally:
            path.write_bytes(original)


def compare_fastapi_client_to_baseline(managed_client: Path, baseline_client: Path) -> dict[str, Any]:
    managed_files = sorted(p.relative_to(managed_client).as_posix() for p in managed_client.rglob("*") if p.is_file())
    baseline_files = sorted(p.relative_to(baseline_client).as_posix() for p in baseline_client.rglob("*") if p.is_file())
    only_in_baseline = sorted(set(baseline_files) - set(managed_files))
    only_in_managed = sorted(set(managed_files) - set(baseline_files))
    common = sorted(set(baseline_files) & set(managed_files))
    differing = [f for f in common if (managed_client / f).read_bytes() != (baseline_client / f).read_bytes()]
    return {
        "managed_file_count": len(managed_files),
        "baseline_file_count": len(baseline_files),
        "only_in_baseline": only_in_baseline,
        "only_in_managed": only_in_managed,
        "differing_common_files": differing,
        "all_generated_files_byte_identical": not only_in_managed and not differing,
    }


def run_fastapi_trials(
    fa: ManagedProject,
    baseline_fastapi: Path | None,
) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []

    # Trial 1: Cold/warm verification with generated client & constants absent, editor setup, cold-vs-cold determinism
    fa.wipe_store()
    fa.remove_paths(FASTAPI_GENERATED_PATHS)
    cold1 = fa.verify("fa.t1.cold1", "--full")
    auto_created = [p for p in FASTAPI_GENERATED_PATHS if (fa.root / p).exists()]
    cold1_digests = {
        t: fa.outputs_digest(f"fa.t1.cold1.out.{t.split(':')[1]}", t)
        for t in ("//backend:openapi", "//frontend:client", "//frontend:build")
    }
    warm = fa.verify("fa.t1.warm", "--full")
    setup_res = fa.setup("fa.t1.setup")
    setup_check = fa.setup("fa.t1.setup_check", check=True)
    git_after_setup = fa.git_status()
    client_parity = (
        compare_fastapi_client_to_baseline(
            fa.root / "frontend/src/client",
            baseline_fastapi / "frontend/src/client",
        )
        if baseline_fastapi is not None
        else None
    )

    # Cold 2 determinism verification from an empty store (editor copies remain on disk; managed graph ignores them)
    fa.wipe_store()
    cold2 = fa.verify("fa.t1.cold2", "--full")
    cold2_digests = {
        t: fa.outputs_digest(f"fa.t1.cold2.out.{t.split(':')[1]}", t)
        for t in ("//backend:openapi", "//frontend:client", "//frontend:build")
    }
    # Re-run setup to recreate materialization manifest inside the fresh .anneal store
    setup_re = fa.setup("fa.t1.setup_re")
    setup_re_check = fa.setup("fa.t1.setup_re_check", check=True)
    # Wait: after wiping .anneal, the pre-existing read-only copies on disk are unowned unless cleaned first!
    # Clean and run setup cleanly so subsequent trials have an intact materialization manifest.
    if setup_re["exit"] != 0:
        fa.remove_paths(FASTAPI_GENERATED_PATHS)
        setup_re = fa.setup("fa.t1.setup_re_clean")
        setup_re_check = fa.setup("fa.t1.setup_re_clean_check", check=True)

    rows.append(
        {
            **fa.metadata,
            "trial": "fastapi_cold_warm_setup_determinism",
            "cold1": cold1,
            "warm": warm,
            "cold2": cold2,
            "auto_created_files": auto_created,
            "setup_exit": setup_res["exit"],
            "setup_check_exit": setup_check["exit"],
            "setup_after_store_reset_exit": setup_re["exit"],
            "setup_after_store_reset_check_exit": setup_re_check["exit"],
            "git_status_after_setup": git_after_setup,
            "client_parity_vs_f5": client_parity,
            "cold1_digests": cold1_digests,
            "cold2_digests": cold2_digests,
            "cold_reproducible": cold1_digests == cold2_digests,
        }
    )

    # Trial 2 (Historic Regression #1): Stale pre-f5 client (missing has_description)
    # A. Client is out of Git; tampering the ignored editor copy is detected by setup --check and refused by setup,
    #    and verify reports the edit independently of the managed actions.
    f2_client_types = git(fa.root, ["show", "HEAD~2:frontend/src/client/types.gen.ts"], fa.env) + "\n"
    client_types_path = fa.root / "frontend/src/client/types.gen.ts"
    os.chmod(client_types_path, 0o644)
    client_types_path.write_text(f2_client_types, encoding="utf-8")
    tamper_verify = fa.verify("fa.t2.tamper.full", "--full")
    tamper_setup_check = fa.setup("fa.t2.tamper.setup_check", check=True)
    tamper_setup_refused = fa.setup("fa.t2.tamper.setup_refused")
    client_types_path.unlink()
    tamper_restore_setup = fa.setup("fa.t2.tamper.restore_setup")
    tamper_restore_check = fa.setup("fa.t2.tamper.restore_check", check=True)

    # B. Removing the real computed_field has_description from backend/app/models.py is caught by plain `anneal verify`.
    has_desc_block = (
        "    @computed_field  # type: ignore[prop-decorator]\n"
        "    @property\n"
        "    def has_description(self) -> bool:\n"
        "        return bool(self.description and self.description.strip())\n"
    )
    with fa.edit_file("backend/app/models.py", has_desc_block, ""):
        drop_affected = fa.verify("fa.t2.drop_has_desc.affected")
        drop_full = fa.verify("fa.t2.drop_has_desc.full", "--full")
    drop_restored = fa.verify("fa.t2.drop_has_desc.restored", "--full")

    rows.append(
        {
            **fa.metadata,
            "trial": "fastapi_f5_stale_client_and_missing_has_description",
            "historic_regression": "Restore pre-f5 TypeScript client (missing has_description)",
            "resolution": "structurally_eliminated_and_backend_drop_caught",
            "client_tracked_in_git": bool(
                run_cmd(["git", "ls-files", "frontend/src/client"], fa.root, fa.env)["stdout"].strip()
            ),
            "editor_tamper": {
                "managed_full": tamper_verify,
                "setup_check_exit": tamper_setup_check["exit"],
                "setup_refused_exit": tamper_setup_refused["exit"],
                "restored_setup_exit": tamper_restore_setup["exit"],
                "restored_setup_check_exit": tamper_restore_check["exit"],
            },
            "backend_drop_affected": drop_affected,
            "backend_drop_full": drop_full,
            "typecheck_reported_missing_has_description": "has_description"
            in drop_affected["failure_messages"].get("command_test //frontend:typecheck", ""),
            "restored": drop_restored,
        }
    )

    # Trial 3 (Historic Regression #2): Adding optional probe_field to ItemPublic
    # Structurally eliminated: 1-file edit in backend/app/models.py regenerates client inside the graph.
    model_anchor = "class ItemPublic(ItemBase):"
    with fa.edit_file(
        "backend/app/models.py",
        model_anchor,
        model_anchor + "\n    probe_field: str | None = None",
    ):
        probe_affected = fa.verify("fa.t3.probe.affected")
        probe_setup_stale = fa.setup("fa.t3.probe.setup_check_before", check=True)
        probe_setup_refresh = fa.setup("fa.t3.probe.setup_refresh")
        probe_setup_clean = fa.setup("fa.t3.probe.setup_check_after", check=True)
        probe_in_client = "probe_field?: string | null" in client_types_path.read_text(encoding="utf-8")
        probe_git_status = fa.git_status()
    probe_restore_verify = fa.verify("fa.t3.probe.restored", "--full")
    probe_restore_setup = fa.setup("fa.t3.probe.restored_setup")
    probe_restore_check = fa.setup("fa.t3.probe.restored_check", check=True)

    rows.append(
        {
            **fa.metadata,
            "trial": "fastapi_f2_added_response_field",
            "historic_regression": "Add optional probe_field to ItemPublic response model",
            "resolution": "structurally_eliminated",
            "affected_verify": probe_affected,
            "setup_check_before_refresh_exit": probe_setup_stale["exit"],
            "setup_refresh_exit": probe_setup_refresh["exit"],
            "setup_check_after_refresh_exit": probe_setup_clean["exit"],
            "probe_field_in_generated_client": probe_in_client,
            "git_status_during_edit": probe_git_status,
            "restored": probe_restore_verify,
            "restored_setup_exit": probe_restore_setup["exit"],
            "restored_setup_check_exit": probe_restore_check["exit"],
        }
    )

    # Trial 4 (Historic Regression #3): Corrupt client title type (string -> number)
    # A. Tampering ignored editor copy is detected by setup --check and refused by setup; verify also reports the edit.
    orig_client_text = client_types_path.read_text(encoding="utf-8")
    title_snippet = "export type ItemPublic = {\n  title: string"
    assert orig_client_text.count(title_snippet) == 1
    os.chmod(client_types_path, 0o644)
    client_types_path.write_text(
        orig_client_text.replace(title_snippet, title_snippet.replace("string", "number"), 1),
        encoding="utf-8",
    )
    t4_tamper_verify = fa.verify("fa.t4.tamper.full", "--full")
    t4_tamper_check = fa.setup("fa.t4.tamper.setup_check", check=True)
    t4_tamper_refused = fa.setup("fa.t4.tamper.setup_refused")
    client_types_path.unlink()
    t4_tamper_restore = fa.setup("fa.t4.tamper.restore_setup")
    t4_tamper_restore_check = fa.setup("fa.t4.tamper.restore_check", check=True)

    # B. Changing authoritative backend ItemBase.title from str -> int causes OpenAPI + client to emit
    #    `title: number` and plain `anneal verify` catches TS2322 in //frontend:typecheck (and //backend:item_tests).
    with fa.edit_file(
        "backend/app/models.py",
        "class ItemBase(SQLModel):\n    title: str = Field(",
        "class ItemBase(SQLModel):\n    title: int = Field(",
    ):
        title_affected = fa.verify("fa.t4.title_int.affected")
        title_full = fa.verify("fa.t4.title_int.full", "--full")
    title_restored = fa.verify("fa.t4.title_int.restored", "--full")

    rows.append(
        {
            **fa.metadata,
            "trial": "fastapi_f2_corrupt_client_title_type",
            "historic_regression": "Change ItemPublic title type from string to number",
            "resolution": "structurally_eliminated_and_backend_type_caught",
            "editor_tamper": {
                "managed_full": t4_tamper_verify,
                "setup_check_exit": t4_tamper_check["exit"],
                "setup_refused_exit": t4_tamper_refused["exit"],
                "restored_setup_exit": t4_tamper_restore["exit"],
                "restored_setup_check_exit": t4_tamper_restore_check["exit"],
            },
            "backend_title_int_affected": title_affected,
            "backend_title_int_full": title_full,
            "typecheck_reported_ts2322": "TS2322"
            in title_affected["failure_messages"].get("command_test //frontend:typecheck", ""),
            "restored": title_restored,
        }
    )

    return rows


def run_ipywidgets_trials(
    iw: ManagedProject,
    baseline_ipywidgets: Path | None,
) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []

    # Trial 5: Cold/warm verification with all 5 generated version files absent, then editor setup & parity check
    iw.wipe_store()
    iw.remove_paths(IPYWIDGETS_GENERATED_FILES)
    cold = iw.verify("iw.t5.cold", "--full")
    auto_created = [p for p in IPYWIDGETS_GENERATED_FILES if (iw.root / p).exists()]
    warm = iw.verify("iw.t5.warm", "--full")
    setup_res = iw.setup("iw.t5.setup")
    setup_check = iw.setup("iw.t5.setup_check", check=True)
    git_after_setup = iw.git_status()
    byte_identical_all_five = (
        all(
            (iw.root / f).read_bytes() == (baseline_ipywidgets / f).read_bytes()
            for f in IPYWIDGETS_GENERATED_FILES
        )
        if baseline_ipywidgets is not None
        else None
    )
    tracked_version_files = run_cmd(
        ["git", "ls-files", *IPYWIDGETS_GENERATED_FILES], iw.root, iw.env
    )["stdout"].strip()

    rows.append(
        {
            **iw.metadata,
            "trial": "ipywidgets_cold_warm_setup",
            "cold": cold,
            "warm": warm,
            "auto_created_files": auto_created,
            "setup_exit": setup_res["exit"],
            "setup_check_exit": setup_check["exit"],
            "git_status_after_setup": git_after_setup,
            "migrated_version_files_tracked_in_git": bool(tracked_version_files),
            "all_five_versions_byte_identical_to_w4": byte_identical_all_five,
        }
    )

    # Trial 6 (Historic Regression #4): Invert major version check in Widget.handle_comm_opened
    # Caught directly by plain `anneal verify` (both affected and --full, NO --with-native).
    check_line = "if version.split('.')[0] != PROTOCOL_VERSION_MAJOR:"
    with iw.edit_file(
        "python/ipywidgets/ipywidgets/widgets/widget.py",
        check_line,
        check_line.replace("!=", "=="),
    ):
        w4_affected = iw.verify("iw.t6.w4.affected")
        w4_full = iw.verify("iw.t6.w4.full", "--full")
    w4_restored = iw.verify("iw.t6.w4.restored", "--full")

    affected_msg = w4_affected["failure_messages"].get("command_test //python/ipywidgets:protocol_pytest", "")
    full_msg = w4_full["failure_messages"].get("command_test //python/ipywidgets:protocol_pytest", "")

    rows.append(
        {
            **iw.metadata,
            "trial": "ipywidgets_w4_inverted_major_version_check",
            "historic_regression": "Invert major version check in Widget.handle_comm_opened",
            "resolution": "caught_by_plain_verify",
            "fault_file": "python/ipywidgets/ipywidgets/widgets/widget.py",
            "affected_verify": w4_affected,
            "full_verify": w4_full,
            "affected_pytest_counts": parse_pytest_counts(affected_msg),
            "full_pytest_counts": parse_pytest_counts(full_msg),
            "restored": w4_restored,
        }
    )

    # Trial 7 (Control + Migration verification):
    # A. Tampering ignored editor copy packages/base/src/version.ts ('2.2.0' -> '2.9.0') is caught by setup --check
    #    and refused by setup, and verify reports the edit independently of the managed actions.
    base_ver = iw.root / "packages/base/src/version.ts"
    orig_base_ver = base_ver.read_text(encoding="utf-8")
    assert "'2.2.0'" in orig_base_ver
    os.chmod(base_ver, 0o644)
    base_ver.write_text(orig_base_ver.replace("'2.2.0'", "'2.9.0'", 1), encoding="utf-8")
    t7_tamper_verify = iw.verify("iw.t7.tamper.full", "--full")
    t7_tamper_check = iw.setup("iw.t7.tamper.setup_check", check=True)
    t7_tamper_refused = iw.setup("iw.t7.tamper.setup_refused")
    base_ver.unlink()
    t7_tamper_restore = iw.setup("iw.t7.tamper.restore_setup")
    t7_tamper_restore_check = iw.setup("iw.t7.tamper.restore_check", check=True)

    # B. Editing spec/versions.ncl alone propagates live into protocol_pytest and release:bundle_smoke
    #    (catching the hardcoded 2.2.0 assertions), and updating those two test files passes with zero
    #    generated version files touched in Git while setup refreshes only the 2 changed editor copies.
    spec_path = "spec/versions.ncl"
    test_path = "python/ipywidgets/ipywidgets/widgets/tests/test_protocol_version.py"
    release_path = "release/BUILD.anneal"
    with iw.edit_file(spec_path, 'jupyter_widgets = "2.2.0"', 'jupyter_widgets = "2.3.0"'):
        spec_only_affected = iw.verify("iw.t7.spec_only.affected")
        test_orig = (iw.root / test_path).read_text(encoding="utf-8")
        release_orig = (iw.root / release_path).read_text(encoding="utf-8")
        try:
            (iw.root / test_path).write_text(test_orig.replace("'2.2.0'", "'2.3.0'"), encoding="utf-8")
            (iw.root / release_path).write_text(
                release_orig.replace('"2.2.0"', '"2.3.0"'), encoding="utf-8"
            )
            spec_and_test_affected = iw.verify("iw.t7.spec_and_test.affected")
            spec_setup_stale = iw.setup("iw.t7.spec.setup_check_before", check=True)
            spec_setup_refresh = iw.setup("iw.t7.spec.setup_refresh")
            spec_setup_clean = iw.setup("iw.t7.spec.setup_check_after", check=True)
            spec_git_status = iw.git_status()
            written_on_refresh = [
                ln.split()[-1]
                for ln in spec_setup_refresh["stdout"].splitlines()
                if ln.strip().startswith("wrote ")
            ]
        finally:
            (iw.root / test_path).write_text(test_orig, encoding="utf-8")
            (iw.root / release_path).write_text(release_orig, encoding="utf-8")

    t7_restored = iw.verify("iw.t7.restored", "--full")
    t7_restored_setup = iw.setup("iw.t7.restored_setup")
    t7_restored_check = iw.setup("iw.t7.restored_check", check=True)

    rows.append(
        {
            **iw.metadata,
            "trial": "ipywidgets_w1_migrated_versions_and_spec_propagation",
            "editor_tamper": {
                "managed_full": t7_tamper_verify,
                "setup_check_exit": t7_tamper_check["exit"],
                "setup_refused_exit": t7_tamper_refused["exit"],
                "restored_setup_exit": t7_tamper_restore["exit"],
                "restored_setup_check_exit": t7_tamper_restore_check["exit"],
            },
            "spec_only_affected": spec_only_affected,
            "spec_and_test_affected": spec_and_test_affected,
            "setup_check_before_refresh_exit": spec_setup_stale["exit"],
            "setup_refresh_exit": spec_setup_refresh["exit"],
            "setup_check_after_refresh_exit": spec_setup_clean["exit"],
            "written_files_on_2_3_0_refresh": written_on_refresh,
            "git_status_during_2_3_0_edit": spec_git_status,
            "restored": t7_restored,
            "restored_setup_exit": t7_restored_setup["exit"],
            "restored_setup_check_exit": t7_restored_check["exit"],
        }
    )

    return rows


def validate_results(trials: list[dict[str, Any]]) -> None:
    """Assert every trial achieved the expected detection, structural elimination, and recovery."""
    by_name = {r["trial"]: r for r in trials}
    expected_trials = {
        "fastapi_cold_warm_setup_determinism",
        "fastapi_f5_stale_client_and_missing_has_description",
        "fastapi_f2_added_response_field",
        "fastapi_f2_corrupt_client_title_type",
        "ipywidgets_cold_warm_setup",
        "ipywidgets_w4_inverted_major_version_check",
        "ipywidgets_w1_migrated_versions_and_spec_propagation",
    }
    if set(by_name) != expected_trials:
        raise RuntimeError(f"Trial mismatch: got {sorted(by_name)}, expected {sorted(expected_trials)}")

    t1 = by_name["fastapi_cold_warm_setup_determinism"]
    assert t1["cold1"]["ok"] and t1["cold1"]["complete"] and t1["cold1"]["native_checks"] is None
    assert t1["cold1"]["executed"] == 13 and t1["cold1"]["local_hits"] == 0
    assert t1["warm"]["ok"] and t1["warm"]["complete"] and t1["warm"]["executed"] == 0 and t1["warm"]["local_hits"] == 13
    assert not t1["auto_created_files"]
    assert t1["setup_exit"] == 0 and t1["setup_check_exit"] == 0
    assert t1["git_status_after_setup"] == []
    assert t1["cold_reproducible"]
    if t1["client_parity_vs_f5"] is not None:
        assert t1["client_parity_vs_f5"]["all_generated_files_byte_identical"]
        assert t1["client_parity_vs_f5"]["only_in_baseline"] == ["schemas.gen.ts"]

    t2 = by_name["fastapi_f5_stale_client_and_missing_has_description"]
    assert not t2["client_tracked_in_git"]
    tamper = t2["editor_tamper"]["managed_full"]
    assert tamper["exit"] == 1 and not tamper["ok"] and not tamper["failed_actions"], tamper
    assert tamper["generated_issues"][0]["code"] == "edited_generated", tamper
    assert t2["editor_tamper"]["setup_check_exit"] == 1 and t2["editor_tamper"]["setup_refused_exit"] != 0
    assert t2["editor_tamper"]["restored_setup_exit"] == 0 and t2["editor_tamper"]["restored_setup_check_exit"] == 0
    assert t2["backend_drop_affected"]["exit"] == 1 and not t2["backend_drop_affected"]["ok"]
    assert "command_test //frontend:typecheck" in t2["backend_drop_affected"]["failed_actions"]
    assert "command_test //backend:item_tests" in t2["backend_drop_affected"]["failed_actions"]
    assert t2["typecheck_reported_missing_has_description"]
    assert t2["backend_drop_full"]["exit"] == 1 and not t2["backend_drop_full"]["ok"]
    assert t2["restored"]["ok"] and t2["restored"]["complete"] and t2["restored"]["local_hits"] == 13

    t3 = by_name["fastapi_f2_added_response_field"]
    assert t3["affected_verify"]["ok"] and t3["affected_verify"]["complete"]
    assert t3["setup_check_before_refresh_exit"] == 1
    assert t3["setup_refresh_exit"] == 0 and t3["setup_check_after_refresh_exit"] == 0
    assert t3["probe_field_in_generated_client"]
    assert t3["git_status_during_edit"] == ["M backend/app/models.py"]
    assert t3["restored"]["ok"] and t3["restored"]["complete"] and t3["restored"]["local_hits"] == 13
    assert t3["restored_setup_exit"] == 0 and t3["restored_setup_check_exit"] == 0

    t4 = by_name["fastapi_f2_corrupt_client_title_type"]
    tamper = t4["editor_tamper"]["managed_full"]
    assert tamper["exit"] == 1 and not tamper["ok"] and not tamper["failed_actions"], tamper
    assert tamper["generated_issues"][0]["code"] == "edited_generated", tamper
    assert t4["editor_tamper"]["setup_check_exit"] == 1 and t4["editor_tamper"]["setup_refused_exit"] != 0
    assert t4["editor_tamper"]["restored_setup_exit"] == 0 and t4["editor_tamper"]["restored_setup_check_exit"] == 0
    assert t4["backend_title_int_affected"]["exit"] == 1 and not t4["backend_title_int_affected"]["ok"]
    assert "command_test //frontend:typecheck" in t4["backend_title_int_affected"]["failed_actions"]
    assert t4["typecheck_reported_ts2322"]
    assert t4["backend_title_int_full"]["exit"] == 1 and not t4["backend_title_int_full"]["ok"]
    assert t4["restored"]["ok"] and t4["restored"]["complete"] and t4["restored"]["local_hits"] == 13

    t5 = by_name["ipywidgets_cold_warm_setup"]
    assert t5["cold"]["ok"] and t5["cold"]["complete"] and t5["cold"]["native_checks"] is None
    assert t5["cold"]["executed"] == 49 and t5["cold"]["local_hits"] == 0
    assert t5["warm"]["ok"] and t5["warm"]["complete"] and t5["warm"]["executed"] == 0 and t5["warm"]["local_hits"] == 49
    assert not t5["auto_created_files"]
    assert t5["setup_exit"] == 0 and t5["setup_check_exit"] == 0
    assert t5["git_status_after_setup"] == []
    assert not t5["migrated_version_files_tracked_in_git"]
    if t5["all_five_versions_byte_identical_to_w4"] is not None:
        assert t5["all_five_versions_byte_identical_to_w4"]

    t6 = by_name["ipywidgets_w4_inverted_major_version_check"]
    assert t6["affected_verify"]["exit"] == 1 and not t6["affected_verify"]["ok"]
    assert t6["affected_verify"]["failed_actions"] == ["command_test //python/ipywidgets:protocol_pytest"]
    assert t6["affected_pytest_counts"].get("failed") == 7 and t6["affected_pytest_counts"].get("passed") == 312
    assert t6["full_verify"]["exit"] == 1 and not t6["full_verify"]["ok"]
    assert t6["full_pytest_counts"].get("failed") == 7 and t6["full_pytest_counts"].get("passed") == 312
    suite = "command_test //python/ipywidgets:protocol_pytest"
    assert t6["affected_verify"]["cases"][suite] == {"total": 319, "failed": 7, "skipped": 0}
    assert t6["restored"]["cases"][suite] == {"total": 319, "failed": 0, "skipped": 0}
    assert t6["restored"]["ok"] and t6["restored"]["complete"] and t6["restored"]["local_hits"] == 49

    t7 = by_name["ipywidgets_w1_migrated_versions_and_spec_propagation"]
    tamper = t7["editor_tamper"]["managed_full"]
    assert tamper["exit"] == 1 and not tamper["ok"] and not tamper["failed_actions"], tamper
    assert tamper["generated_issues"][0]["code"] == "edited_generated", tamper
    assert t7["editor_tamper"]["setup_check_exit"] == 1 and t7["editor_tamper"]["setup_refused_exit"] != 0
    assert t7["editor_tamper"]["restored_setup_exit"] == 0 and t7["editor_tamper"]["restored_setup_check_exit"] == 0
    assert t7["spec_only_affected"]["exit"] == 1 and not t7["spec_only_affected"]["ok"]
    assert "command_test //python/ipywidgets:protocol_pytest" in t7["spec_only_affected"]["failed_actions"]
    assert t7["spec_and_test_affected"]["ok"] and t7["spec_and_test_affected"]["complete"]
    assert t7["setup_check_before_refresh_exit"] == 1
    assert t7["setup_refresh_exit"] == 0 and t7["setup_check_after_refresh_exit"] == 0
    assert sorted(t7["written_files_on_2_3_0_refresh"]) == [
        "packages/base/src/version.ts",
        "python/ipywidgets/ipywidgets/_version.py",
    ]
    assert sorted(t7["git_status_during_2_3_0_edit"]) == [
        "M python/ipywidgets/ipywidgets/widgets/tests/test_protocol_version.py",
        "M release/BUILD.anneal",
        "M spec/versions.ncl",
    ]
    assert t7["restored"]["ok"] and t7["restored"]["complete"] and t7["restored"]["local_hits"] == 49
    assert t7["restored_setup_exit"] == 0 and t7["restored_setup_check_exit"] == 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--anneal",
        type=Path,
        default=default_anneal_bin(),
        help="Path to frozen anneal binary (defaults to target/release/anneal if present)",
    )
    parser.add_argument(
        "--study-dir",
        type=Path,
        default=DEFAULT_STUDY_DIR,
        help="Scratch directory for managed checkouts, provisioned toolchains, and logs",
    )
    parser.add_argument(
        "--baseline-dir",
        type=Path,
        default=DEFAULT_BASELINE_DIR,
        help="Read-only native-study directory containing checkouts/ and tarballs/",
    )
    parser.add_argument(
        "--fixture-dir",
        type=Path,
        default=DEFAULT_FIXTURE_DIR,
        help="Directory containing managed-checks fixtures",
    )
    parser.add_argument(
        "--manifest",
        type=str,
        default=None,
        help="Path to ANNEAL_TOOLCHAIN_MANIFEST JSON",
    )
    parser.add_argument(
        "--jsonl",
        type=Path,
        default=DEFAULT_JSONL,
        help="Output JSONL path",
    )
    parser.add_argument(
        "--from-tarballs",
        action="store_true",
        help="Extract upstream tarballs and apply native-checks patches instead of cloning baseline checkouts",
    )
    parser.add_argument(
        "--rebuild-toolchains",
        action="store_true",
        help="Recreate provisioned local toolchain roots under study-dir/toolchains",
    )
    args = parser.parse_args()

    args.anneal = args.anneal.resolve()
    args.study_dir = args.study_dir.resolve()
    args.baseline_dir = args.baseline_dir.resolve()
    args.fixture_dir = args.fixture_dir.resolve()
    if not args.anneal.is_file():
        raise SystemExit(f"Anneal binary not found: {args.anneal}")

    manifest_path = resolve_toolchain_manifest(args.manifest)
    env = build_base_env(manifest_path)

    baseline_before = None
    if not args.from_tarballs:
        baseline_before = snapshot_baseline_state(args.baseline_dir, env)

    fixtures_sha256 = hash_directory_files(args.fixture_dir)
    cli_sha256 = sha256_file(args.anneal)
    manifest_sha256 = sha256_file(manifest_path)

    # The harness replaces its own checkout and log directories on rerun.
    # Never clear a caller-provided directory belonging to another project.
    args.study_dir.mkdir(parents=True, exist_ok=True)
    marker = args.study_dir / ".anneal-managed-replay"
    if not marker.is_file() and any(args.study_dir.iterdir()):
        raise SystemExit(f"Choose an empty scratch directory with --study-dir: {args.study_dir}")
    marker.touch()
    for name in ("checkouts", "toolchains", "logs"):
        if (args.study_dir / name).is_symlink():
            raise SystemExit(f"Refusing symlink under scratch directory: {name}")
    logs_dir = args.study_dir / "logs"
    if logs_dir.exists():
        shutil.rmtree(logs_dir)
    logs_dir.mkdir(parents=True, exist_ok=True)

    checkouts, tc_values, managed_trees = prepare_managed_checkouts(
        args.study_dir,
        args.baseline_dir,
        args.fixture_dir,
        DEFAULT_NATIVE_PATCH_DIR,
        args.from_tarballs,
        manifest_path,
        env,
        args.rebuild_toolchains,
    )

    fa = ManagedProject("fastapi", checkouts["fastapi"], args.anneal, logs_dir, env)
    iw = ManagedProject("ipywidgets", checkouts["ipywidgets"], args.anneal, logs_dir, env)

    baseline_fa = None if args.from_tarballs else (args.baseline_dir / "checkouts" / "fastapi-f5")
    baseline_iw = None if args.from_tarballs else (args.baseline_dir / "checkouts" / "ipywidgets-w4")

    trials = [
        *run_fastapi_trials(fa, baseline_fa),
        *run_ipywidgets_trials(iw, baseline_iw),
    ]
    validate_results(trials)

    if baseline_before is not None:
        baseline_after = snapshot_baseline_state(args.baseline_dir, env)
        if baseline_before != baseline_after:
            raise RuntimeError("Read-only baseline checkouts changed during run!")

    meta = {
        "record_type": "environment",
        "anneal_binary_kind": args.anneal.parent.name,
        "anneal_sha256": cli_sha256,
        "manifest_sha256": manifest_sha256,
        "fixtures_sha256": fixtures_sha256,
        "upstream_trees": EXPECTED_UPSTREAM_TREES,
        "baseline_trees": EXPECTED_BASELINE_TREES,
        "managed_trees": managed_trees,
        "with_native_used": False,
        "offline_experiments": True,
        "synthetic_credentials": True,
        "baseline_checkouts_unchanged": baseline_before is not None,
        "provisioned_toolchain_names": sorted(tc_values.keys()),
    }

    args.jsonl.parent.mkdir(parents=True, exist_ok=True)
    with args.jsonl.open("w", encoding="utf-8") as fh:
        for rec in [meta, *trials]:
            line = json.dumps(rec, sort_keys=True)
            for path, token in ((args.study_dir, "<scratch>"), (args.baseline_dir, "<baseline>"),
                                (REPO_ROOT, "<repo>"), (Path.home(), "<home>")):
                line = line.replace(str(path), token)
            fh.write(line + "\n")

    print(
        f"Validated {len(trials)} managed-graph trials against {args.anneal.parent.name}/anneal "
        f"({cli_sha256[:12]}). Results in {args.jsonl}"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
