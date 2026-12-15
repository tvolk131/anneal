#!/usr/bin/env python3
"""Reproducible native-check failure replays for FastAPI (f2 + f5) and ipywidgets (w1 + w4).

Recreates the post-handoff and drift failure probes from docs/benchmarks/agent-polyglot-setup.md
against verified upstream tag trees and the original patches in scripts/fixtures/native-checks.

By default, reuses preprovisioned scratch checkouts under target/native-study/checkouts if
present and valid, and runs all experiment commands completely offline. Pass --rebuild to
recreate scratch checkouts from target/native-study/tarballs and local caches.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import time
from contextlib import contextmanager
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_STUDY_DIR = REPO_ROOT / "target" / "native-study"
DEFAULT_PATCH_DIR = REPO_ROOT / "scripts" / "fixtures" / "native-checks"
DEFAULT_ANNEAL = REPO_ROOT / "target" / "debug" / "anneal"
DEFAULT_JSONL = REPO_ROOT / "docs" / "benchmarks" / "native-checks.jsonl"

EXPECTED_TREES = {
    "fastapi": "64193f8a763ba678d4f78f8de1729a59cf9c085d",
    "ipywidgets": "e105be7159476f7e875954fc6deda22f80c9969c",
}

EXPECTED_PATCH_SHA256 = {
    "f2.patch": "311516179b2b52122b34d7da5bda3275e1b9af75cfbe48510df76f76bc310cae",
    "f5.patch": "ff61e74141e64371010fec7e15581d5c72d2da96c1026403705025387888d93e",
    "w1.patch": "15b2d6cc421d160a6522e8583e3edd558c7d6f1ba6944c8645c5e733c818baf7",
    "w4.patch": "9c6f86e4c468f7139313a96ed069906e812e0105dd735fef13c182e2791b22da",
}

EXPECTED_TARBALL_SHA256 = {
    "fastapi-0.8.0.tar.gz": "be0d1ca6b827181c3f28b85281b54877cbe6276957e19a484f62ceb9eced641d",
    "ipywidgets-8.1.7.tar.gz": "c2cea05e05f0d828a7e967a3c794b5a1616d1d23b3abddb5609ae3a7b66c1dd6",
}

TARBALL_URLS = {
    "fastapi-0.8.0.tar.gz": "https://github.com/fastapi/full-stack-fastapi-template/archive/refs/tags/0.8.0.tar.gz",
    "ipywidgets-8.1.7.tar.gz": "https://github.com/jupyter-widgets/ipywidgets/archive/refs/tags/8.1.7.tar.gz",
}

FASTAPI_NATIVE_SCRIPT = r"""
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cp -R frontend/src/client "$tmp/client"
(
  cd backend
  ENVIRONMENT=production \
  PROJECT_NAME="Full Stack FastAPI Project" \
  POSTGRES_SERVER="localhost" \
  POSTGRES_USER="postgres" \
  POSTGRES_PASSWORD="synthetic-check-password" \
  POSTGRES_DB="app" \
  SECRET_KEY="synthetic-check-secret" \
  FIRST_SUPERUSER="admin@example.com" \
  FIRST_SUPERUSER_PASSWORD="synthetic-check-password" \
  ./.venv/bin/python -c 'import app.main, json; print(json.dumps(app.main.app.openapi()))' \
    > "$tmp/openapi.json"
)
(
  cd frontend
  ./node_modules/.bin/openapi-ts -i "$tmp/openapi.json" -o "$tmp/client"
  ./node_modules/.bin/biome format --write "$tmp/client"
)
diff -ru frontend/src/client "$tmp/client"
""".strip()

FASTAPI_VERIFY_NATIVE_TOML = f"""
[[verify.native]]
name = "client_openapi_diff"
cwd = "."
argv = [
  "bash",
  "-euo",
  "pipefail",
  "-c",
  '''
{FASTAPI_NATIVE_SCRIPT}
''',
]
"""

IPYWIDGETS_VERIFY_NATIVE_TOML = """
[[verify.native]]
name = "python_pytest"
cwd = "python/ipywidgets"
argv = ["env", "PYTHONPATH=.", "../../.venv/bin/python", "-m", "pytest", "-q"]
"""


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def resolve_toolchain_manifest(explicit: str | None) -> Path:
    candidates: list[Path] = []
    if explicit:
        candidates.append(Path(explicit))
    env_manifest = os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST")
    if env_manifest:
        candidates.append(Path(env_manifest))
    nix_store = Path("/nix/store")
    if nix_store.is_dir():
        candidates.extend(sorted(nix_store.glob("*-anneal-toolchains.json")))
    result_link = REPO_ROOT / "result"
    if result_link.exists():
        candidates.append(result_link.resolve())

    required = {"rust", "posix-runtime", "node", "python", "nickel"}
    for cand in candidates:
        if not cand.is_file():
            continue
        try:
            data = json.loads(cand.read_text())
            keys = set(data.get("toolchains", {}).keys())
            if required.issubset(keys):
                return cand
        except Exception:
            continue
    raise SystemExit(
        "Could not find an ANNEAL_TOOLCHAIN_MANIFEST with python, node, and nickel toolchains. "
        "Pass --manifest or run inside `nix develop`."
    )


def manifest_tool_paths(manifest_path: Path) -> dict[str, Path]:
    data = json.loads(manifest_path.read_text())
    toolchains = data.get("toolchains", {})
    found: dict[str, Path] = {}
    for tc in toolchains.values():
        for name, tool_path in tc.get("tools", {}).items():
            found[name] = Path(tool_path)
    return found


def build_base_env(manifest_path: Path) -> dict[str, str]:
    env = {
        key: value for key, value in os.environ.items() if not key.startswith(("ANNEAL_", "GIT_"))
    }
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env["UV_OFFLINE"] = "1"
    env["npm_config_offline"] = "true"
    env["ANNEAL_TOOLCHAIN_MANIFEST"] = str(manifest_path)
    tools = manifest_tool_paths(manifest_path)
    extra_bins: list[str] = []
    for key in ("node", "uv", "python3"):
        p = tools.get(key)
        if p and p.parent.is_dir():
            extra_bins.append(str(p.parent))
    # Fallback lookup for uv if not declared in manifest tools
    if "uv" not in tools:
        nix_store = Path("/nix/store")
        for uv_bin in sorted(nix_store.glob("*-uv-*/bin/uv")):
            extra_bins.append(str(uv_bin.parent))
            break
    if extra_bins:
        env["PATH"] = ":".join(extra_bins) + ":" + env.get("PATH", "")
    # Keep Anneal store isolated inside each scratch checkout's .anneal/ directory
    env["ANNEAL_STORE_DIR"] = "local"
    env.setdefault("NO_UPDATE_NOTIFIER", "1")
    return env


def run_cmd(
    argv: list[str],
    cwd: Path,
    env: dict[str, str],
    log_path: Path | None = None,
) -> dict[str, Any]:
    t0 = time.monotonic()
    proc = subprocess.run(
        argv,
        cwd=str(cwd),
        env=env,
        capture_output=True,
        text=True,
    )
    elapsed_ms = round((time.monotonic() - t0) * 1000, 1)
    if log_path is not None:
        log_path.parent.mkdir(parents=True, exist_ok=True)
        log_path.write_text(
            f"$ {' '.join(argv)}\n"
            f"# cwd: {cwd.name}\n"
            f"# exit: {proc.returncode} ({elapsed_ms} ms)\n\n"
            f"--- stdout ---\n{proc.stdout}\n"
            f"--- stderr ---\n{proc.stderr}\n"
        )
    return {
        "exit": proc.returncode,
        "duration_ms": elapsed_ms,
        "stdout": proc.stdout,
        "stderr": proc.stderr,
    }


def cli_supports_with_native(anneal_bin: Path, env: dict[str, str]) -> bool:
    res = run_cmd([str(anneal_bin), "verify", "--help"], REPO_ROOT, env)
    return res["exit"] == 0 and "--with-native" in res["stdout"]


def summarize_verify_json(run_result: dict[str, Any]) -> dict[str, Any]:
    raw_out = run_result["stdout"].strip()
    data = json.loads(raw_out)
    actions = data.get("actions", [])
    failed_actions = [
        a["action"] for a in actions if a.get("code") != "ok" or a.get("exit") not in (0, None)
    ]
    summary = data.get("summary", {})
    native_checks = data.get("native_checks")
    return {
        "exit": run_result["exit"],
        "duration_ms": run_result["duration_ms"],
        "ok": data.get("ok"),
        "complete": data.get("complete"),
        "mode": data.get("mode"),
        "actions": len(actions),
        "executed": summary.get("executed"),
        "local_hits": summary.get("local_hits"),
        "failed_actions": failed_actions,
        "native_checks": native_checks,
        "native_suggestions": [
            t.get("command") for group in data.get("native", []) for t in group.get("tests", [])
        ],
    }


def parse_pytest_counts(text: str) -> dict[str, int]:
    counts: dict[str, int] = {}
    for label in ("passed", "failed", "errors", "skipped", "warnings"):
        m = re.search(rf"(\d+)\s+{label}", text)
        if m:
            counts[label] = int(m.group(1))
    return counts


def extract_diff_excerpt(text: str, max_lines: int = 20) -> list[str]:
    lines = text.splitlines()
    diff_lines = []
    for ln in lines:
        if ln.startswith(("diff ", "--- ", "+++ ", "@@ ", "+", "-")):
            ln = re.sub(r"/(?:var/folders|tmp|private/tmp)/[^\s\t]+?/client", "<tmp>/client", ln)
            if ln.startswith(("--- ", "+++ ")):
                ln = ln.split("\t", 1)[0]
            diff_lines.append(ln)
    return diff_lines[:max_lines]


def verify_patches(patch_dir: Path) -> dict[str, str]:
    hashes: dict[str, str] = {}
    for name, expected in EXPECTED_PATCH_SHA256.items():
        path = patch_dir / name
        if not path.is_file():
            raise SystemExit(f"Missing required patch: {path}")
        actual = sha256_file(path)
        if actual != expected:
            raise SystemExit(f"Patch hash mismatch for {name}: got {actual}, expected {expected}")
        hashes[name] = actual
    return hashes


def ensure_tarballs(study_dir: Path, allow_fetch: bool, env: dict[str, str]) -> dict[str, str]:
    tb_dir = study_dir / "tarballs"
    tb_dir.mkdir(parents=True, exist_ok=True)
    hashes: dict[str, str] = {}
    for filename, url in TARBALL_URLS.items():
        dest = tb_dir / filename
        if not dest.is_file():
            if not allow_fetch:
                raise SystemExit(f"Missing tarball {dest}; pass --fetch to download {url}")
            res = run_cmd(["curl", "-fL", "--retry", "3", "-o", str(dest), url], study_dir, env)
            if res["exit"] != 0:
                raise SystemExit(f"Failed downloading {url}: {res['stderr']}")
        hashes[filename] = sha256_file(dest)
        if hashes[filename] != EXPECTED_TARBALL_SHA256[filename]:
            raise SystemExit(f"Unexpected SHA-256 for {dest}")
    return hashes


def git(cwd: Path, args: list[str], env: dict[str, str]) -> str:
    res = run_cmd(["git", *args], cwd, env)
    if res["exit"] != 0:
        raise RuntimeError(f"git {' '.join(args)} failed in {cwd}: {res['stderr']}")
    return res["stdout"].strip()


def rebuild_checkouts(
    study_dir: Path,
    patch_dir: Path,
    env: dict[str, str],
    manifest_path: Path,
) -> dict[str, str]:
    checkouts = study_dir / "checkouts"
    f5 = checkouts / "fastapi-f5"
    w4 = checkouts / "ipywidgets-w4"
    for d in (f5, w4):
        if d.exists():
            # Rebuild may replace a previous replay, never an unrelated checkout.
            if not (d / ".git").is_dir() or git(d, ["status", "--short"], env):
                raise RuntimeError(f"Refusing to replace unknown or dirty directory {d}")
            original = git(d, ["rev-list", "--max-parents=0", "HEAD"], env)
            if git(d, ["rev-parse", f"{original}^{{tree}}"], env) not in EXPECTED_TREES.values():
                raise RuntimeError(f"Unexpected scratch project in {d}")
            shutil.rmtree(d)
        d.mkdir(parents=True, exist_ok=True)

    # Extract & verify FastAPI 0.8.0 -> f2 -> f5 -> verify.native
    res = run_cmd(
        [
            "tar",
            "-xzf",
            str(study_dir / "tarballs" / "fastapi-0.8.0.tar.gz"),
            "--strip-components=1",
            "-C",
            str(f5),
        ],
        study_dir,
        env,
    )
    if res["exit"] != 0:
        raise RuntimeError(res["stderr"])
    git(f5, ["init", "-q", "-b", "main"], env)
    git(f5, ["config", "user.name", "Anneal Study"], env)
    git(f5, ["config", "user.email", "study@example.com"], env)
    git(f5, ["add", "-f", "-A"], env)
    fastapi_tree = git(f5, ["write-tree"], env)
    if fastapi_tree != EXPECTED_TREES["fastapi"]:
        raise RuntimeError(f"FastAPI tree mismatch: {fastapi_tree} != {EXPECTED_TREES['fastapi']}")
    git(f5, ["commit", "-q", "-m", "upstream fastapi 0.8.0"], env)
    (f5 / ".git" / "info" / "exclude").write_text(".anneal/\n")
    git(f5, ["apply", str(patch_dir / "f2.patch")], env)
    git(f5, ["add", "-A"], env)
    git(f5, ["commit", "-q", "-m", "apply f2"], env)
    git(f5, ["apply", str(patch_dir / "f5.patch")], env)
    git(f5, ["add", "-A"], env)
    git(f5, ["commit", "-q", "-m", "apply f5"], env)
    with (f5 / "anneal.toml").open("a") as fh:
        fh.write(FASTAPI_VERIFY_NATIVE_TOML)
    git(f5, ["add", "anneal.toml"], env)
    git(f5, ["commit", "-q", "-m", "configure verify.native client_openapi_diff"], env)

    # Preprovision FastAPI offline from caches
    uv = shutil.which("uv", path=env["PATH"])
    npm = shutil.which("npm", path=env["PATH"])
    if not uv or not npm:
        raise RuntimeError(f"Missing uv ({uv}) or npm ({npm}) in PATH")
    r_uv = run_cmd(
        [uv, "sync", "--frozen", "--no-install-project", "--offline"], f5 / "backend", env
    )
    if r_uv["exit"] != 0:
        raise RuntimeError(f"FastAPI uv sync offline failed: {r_uv['stderr']}")
    r_npm = run_cmd([npm, "ci", "--ignore-scripts", "--offline"], f5 / "frontend", env)
    if r_npm["exit"] != 0:
        raise RuntimeError(f"FastAPI npm ci offline failed: {r_npm['stderr']}")

    # Extract & verify ipywidgets 8.1.7 -> w1 -> w4 -> verify.native
    res = run_cmd(
        [
            "tar",
            "-xzf",
            str(study_dir / "tarballs" / "ipywidgets-8.1.7.tar.gz"),
            "--strip-components=1",
            "-C",
            str(w4),
        ],
        study_dir,
        env,
    )
    if res["exit"] != 0:
        raise RuntimeError(res["stderr"])
    git(w4, ["init", "-q", "-b", "main"], env)
    git(w4, ["config", "user.name", "Anneal Study"], env)
    git(w4, ["config", "user.email", "study@example.com"], env)
    git(w4, ["add", "-f", "-A"], env)
    widget_tree = git(w4, ["write-tree"], env)
    if widget_tree != EXPECTED_TREES["ipywidgets"]:
        raise RuntimeError(
            f"ipywidgets tree mismatch: {widget_tree} != {EXPECTED_TREES['ipywidgets']}"
        )
    git(w4, ["commit", "-q", "-m", "upstream ipywidgets 8.1.7"], env)
    (w4 / ".git" / "info" / "exclude").write_text(".anneal/\n.venv/\n")
    git(w4, ["apply", str(patch_dir / "w1.patch")], env)
    git(w4, ["add", "-A"], env)
    git(w4, ["commit", "-q", "-m", "apply w1"], env)
    git(w4, ["apply", str(patch_dir / "w4.patch")], env)
    git(w4, ["add", "-A"], env)
    git(w4, ["commit", "-q", "-m", "apply w4"], env)
    with (w4 / "anneal.toml").open("a") as fh:
        fh.write(IPYWIDGETS_VERIFY_NATIVE_TOML)
    git(w4, ["add", "anneal.toml"], env)
    git(w4, ["commit", "-q", "-m", "configure verify.native python_pytest"], env)

    # Preprovision ipywidgets Python pytest venv offline from uv cache
    tools = manifest_tool_paths(manifest_path)
    py313 = str(tools.get("python3") or shutil.which("python3", path=env["PATH"]))
    r_venv = run_cmd([uv, "venv", "--python", py313, str(w4 / ".venv")], w4, env)
    if r_venv["exit"] != 0:
        raise RuntimeError(f"ipywidgets uv venv failed: {r_venv['stderr']}")
    r_pip = run_cmd(
        [
            uv,
            "pip",
            "install",
            "--python",
            str(w4 / ".venv" / "bin" / "python"),
            "--offline",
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
        ],
        w4,
        env,
    )
    if r_pip["exit"] != 0:
        raise RuntimeError(f"ipywidgets uv pip install offline failed: {r_pip['stderr']}")

    return {"fastapi": fastapi_tree, "ipywidgets": widget_tree}


def verify_existing_checkouts(study_dir: Path, env: dict[str, str]) -> dict[str, str]:
    f5 = study_dir / "checkouts" / "fastapi-f5"
    w4 = study_dir / "checkouts" / "ipywidgets-w4"
    trees: dict[str, str] = {}
    for key, repo, dep_check in (
        ("fastapi", f5, f5 / "backend" / ".venv" / "bin" / "python"),
        ("ipywidgets", w4, w4 / ".venv" / "bin" / "pytest"),
    ):
        if not (repo / ".git").is_dir() or not dep_check.exists():
            raise RuntimeError(f"Scratch checkout {repo} is incomplete; run with --rebuild")
        if (
            key == "fastapi"
            and not (f5 / "frontend" / "node_modules" / ".bin" / "openapi-ts").exists()
        ):
            raise RuntimeError(f"Missing frontend/node_modules in {f5}; run with --rebuild")
        root_commit = git(repo, ["rev-list", "--max-parents=0", "HEAD"], env)
        tree = git(repo, ["rev-parse", f"{root_commit}^{{tree}}"], env)
        if tree != EXPECTED_TREES[key]:
            raise RuntimeError(f"Tree ID mismatch for {key}: {tree} != {EXPECTED_TREES[key]}")
        status = git(repo, ["status", "--short"], env)
        if status:
            raise RuntimeError(f"Dirty scratch checkout {repo}:\n{status}")
        trees[key] = tree
    return trees


class Replay:
    """Run one project in a disposable checkout. Host and managed runs share inputs."""

    def __init__(self, args, env, project, directory, patches):
        self.project = project
        self.env = env
        self.root = args.study_dir / "checkouts" / directory
        self.logs = args.study_dir / "logs"
        self.binary = str(args.anneal)
        self.metadata = dict(
            project=project, patches=patches, upstream_tree=EXPECTED_TREES[project]
        )
        store = self.root / ".anneal"
        if store.exists():
            shutil.rmtree(store)

    def command(self, name, *args):
        return run_cmd([self.binary, *args], self.root, self.env, self.logs / f"{name}.log")

    def check(self, name, *args):
        result = self.command(name, *args)
        if result["exit"]:
            raise RuntimeError(f"{name}: {result['stderr']}")
        return result["exit"]

    def verify(self, name, *args):
        return summarize_verify_json(self.command(name, "verify", "--json", *args))

    def direct(self, name, focused=False):
        if self.project == "fastapi":
            cwd = self.root
            argv = ["bash", "-euo", "pipefail", "-c", FASTAPI_NATIVE_SCRIPT]
        else:
            cwd = self.root / "python/ipywidgets"
            argv = ["env", "PYTHONPATH=.", "../../.venv/bin/python", "-m", "pytest", "-q"]
            if focused:
                argv.append("ipywidgets/widgets/tests/test_widget.py")
        raw = run_cmd(argv, cwd, self.env, self.logs / f"{name}.log")
        result = dict(exit=raw["exit"], duration_ms=raw["duration_ms"])
        if self.project == "ipywidgets":
            result["pytest_counts"] = parse_pytest_counts(raw["stdout"])
        elif raw["exit"]:
            result["missing_generated_module"] = "generated_constants" in raw["stderr"]
            result["diff_excerpt"] = extract_diff_excerpt(raw["stdout"])
        return result

    def compare(self, name, *, marker=None, focused=False):
        result = {"managed_full": self.verify(name + ".full", "--full")}
        if focused:
            result["focused_pytest"] = self.direct(name + ".focused", focused=True)
        direct = self.direct(name + ".direct")
        raw = self.command(name + ".combined", "verify", "--with-native", "--full", "--json")
        result.update(direct_native=direct, with_native=summarize_verify_json(raw))
        if marker:
            direct["matched_expected_diff"] = marker in "\n".join(direct.get("diff_excerpt", []))
            result["with_native_matched_expected_diff"] = marker in raw["stderr"]
        if self.project == "ipywidgets":
            result["with_native_pytest_counts"] = parse_pytest_counts(raw["stderr"])
        return result

    @contextmanager
    def edit(self, path, old, new):
        file = self.root / path
        original = file.read_bytes()
        if old is None:
            # HEAD added verify.native, HEAD~1 applied f5. HEAD~2 is the f2 client.
            changed = git(self.root, ["show", f"HEAD~2:{path}"], self.env) + "\n"
        else:
            if original.decode().count(old) != 1:
                raise RuntimeError(f"Expected a unique edit site in {path}")
            changed = original.decode().replace(old, new)
        try:
            file.write_text(changed)
            yield
        finally:
            file.write_bytes(original)
        if git(self.root, ["status", "--short"], self.env):
            raise RuntimeError(f"Dirty scratch checkout after restoring {path}")

    def fault(self, trial, description, path, old, new, marker=None):
        with self.edit(path, old, new):
            affected = self.verify(trial + ".affected")
            result = self.compare(trial, marker=marker, focused=self.project == "ipywidgets")
        row = dict(
            self.metadata,
            trial=trial,
            fault_file=path,
            fault=description,
            managed_affected=affected,
            **result,
        )
        if "focused_pytest" in row:
            row["fault_detected_by_focused_pytest"] = row["focused_pytest"]["exit"] != 0
        for key in ("managed_affected", "managed_full", "direct_native", "with_native"):
            row["fault_detected_by_" + key] = row[key]["exit"] != 0
        row["restored"] = self.compare(trial + ".restored")
        return row


def run_trials(args, env):
    api = Replay(args, env, "fastapi", "fastapi-f5", ["f2.patch", "f5.patch"])
    outputs = ("backend/app/core/generated_constants.py", "frontend/src/generatedConstants.ts")
    for path in outputs:
        (api.root / path).unlink(missing_ok=True)
    before = api.compare("f5.pre_setup")
    before["managed_full_cold"] = before.pop("managed_full")
    before["auto_created_files"] = [p for p in outputs if (api.root / p).exists()]
    setup = api.check("f5.setup", "setup")
    checked = api.check("f5.setup_check", "setup", "--check")
    after = api.compare("f5.clean")
    after["managed_full_warm"] = after.pop("managed_full")
    yield dict(
        api.metadata,
        trial="fastapi_missing_setup",
        fault="Missing generated constants",
        pre_setup=before,
        setup_exit=setup,
        setup_check_exit=checked,
        after_setup=after,
    )

    client = "frontend/src/client/types.gen.ts"
    yield api.fault(
        "fastapi_f5_stale_client_types",
        "Restore the pre-f5 client",
        client,
        None,
        None,
        "has_description",
    )
    model = "class ItemPublic(ItemBase):"
    yield api.fault(
        "fastapi_f2_added_response_field",
        "Add an optional public field",
        "backend/app/models.py",
        model,
        model + "\n    probe_field: str | None = None",
        "probe_field",
    )
    title = "export type ItemPublic = {\n  title: string"
    yield api.fault(
        "fastapi_f2_corrupt_client_title_type",
        "Change the client title type",
        client,
        title,
        title.replace("string", "number"),
        "title: number",
    )

    widgets = Replay(args, env, "ipywidgets", "ipywidgets-w4", ["w1.patch", "w4.patch"])
    baseline = dict(
        setup_exit=widgets.check("w4.setup", "setup"),
        materialize_check_exit=widgets.check("w4.materialize", "materialize", "--check"),
        managed_cold=widgets.verify("w4.cold", "--full"),
    )
    baseline.update(widgets.compare("w4.clean"))
    baseline["managed_warm"] = baseline.pop("managed_full")
    check = "if version.split('.')[0] != PROTOCOL_VERSION_MAJOR:"
    peer = widgets.fault(
        "ipywidgets_w4_inverted_major_version_check",
        "Invert peer compatibility",
        "python/ipywidgets/ipywidgets/widgets/widget.py",
        check,
        check.replace("!=", "=="),
    )
    yield dict(peer, baseline=baseline)

    version = "packages/base/src/version.ts"
    with widgets.edit(version, "'2.2.0'", "'2.9.0'"):
        managed = widgets.verify("w4.drift", "--full")
        combined = widgets.verify("w4.blocked", "--full", "--with-native")
    yield dict(
        widgets.metadata,
        trial="ipywidgets_w1_managed_failure_blocks_native",
        fault="Corrupt tracked protocol version",
        fault_file=version,
        managed_full=managed,
        with_native=combined,
        native_blocked_on_managed_failure=combined["native_checks"][0]["status"] == "blocked",
        restored_with_native=widgets.verify("w4.restored", "--full", "--with-native"),
    )


def validate_results(trials: list[dict[str, Any]]) -> None:
    """A broken environment or an unrelated command error is not a caught fault."""
    for row in trials:
        trial = row["trial"]
        if trial == "fastapi_missing_setup":
            before = row["pre_setup"]
            ok = (
                before["managed_full_cold"]["ok"]
                and before["direct_native"]["missing_generated_module"]
                and not before["auto_created_files"]
                and before["with_native"]["native_checks"][0]["status"] == "failed"
                and row["after_setup"]["with_native"]["ok"]
            )
        elif trial == "ipywidgets_w1_managed_failure_blocks_native":
            ok = (
                not row["managed_full"]["ok"]
                and row["native_blocked_on_managed_failure"]
                and row["restored_with_native"]["ok"]
            )
        else:
            restored = row["restored"]
            ok = (
                row["direct_native"]["exit"] == 1
                and row["with_native"]["exit"] == 1
                and row["with_native"]["native_checks"][0]["status"] == "failed"
                and restored["direct_native"]["exit"] == 0
                and restored["with_native"]["ok"]
                and restored["with_native"]["complete"]
            )
            if row["project"] == "fastapi":
                ok = (
                    ok
                    and row["with_native_matched_expected_diff"]
                    and row["direct_native"]["matched_expected_diff"]
                )
            else:
                ok = ok and row["with_native_pytest_counts"].get("failed") == 7
        if not ok:
            raise RuntimeError(f"Unexpected result for {trial}. Inspect the scratch logs.")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--anneal", type=Path, default=DEFAULT_ANNEAL, help="Path to anneal binary")
    parser.add_argument(
        "--study-dir", type=Path, default=DEFAULT_STUDY_DIR, help="Scratch directory"
    )
    parser.add_argument(
        "--patch-dir",
        type=Path,
        default=DEFAULT_PATCH_DIR,
        help="Directory with f2/f5/w1/w4 patches",
    )
    parser.add_argument(
        "--manifest", type=str, default=None, help="Path to ANNEAL_TOOLCHAIN_MANIFEST JSON"
    )
    parser.add_argument("--jsonl", type=Path, default=DEFAULT_JSONL, help="Output JSONL path")
    parser.add_argument(
        "--rebuild", action="store_true", help="Rebuild scratch checkouts from tarballs and caches"
    )
    parser.add_argument(
        "--fetch", action="store_true", help="Allow fetching upstream tarballs if missing"
    )
    args = parser.parse_args()

    args.anneal = args.anneal.resolve()
    args.study_dir = args.study_dir.resolve()
    args.patch_dir = args.patch_dir.resolve()
    if not args.anneal.is_file():
        raise SystemExit(f"Anneal binary not found: {args.anneal}")

    manifest_path = resolve_toolchain_manifest(args.manifest)
    env = build_base_env(manifest_path)
    patch_hashes = verify_patches(args.patch_dir)
    tarball_hashes = ensure_tarballs(args.study_dir, args.fetch, env)

    if args.rebuild or not (args.study_dir / "checkouts").exists():
        trees = rebuild_checkouts(args.study_dir, args.patch_dir, env, manifest_path)
    else:
        trees = verify_existing_checkouts(args.study_dir, env)

    has_with_native = cli_supports_with_native(args.anneal, env)
    cli_sha256 = sha256_file(args.anneal)
    logs_dir = args.study_dir / "logs"
    logs_dir.mkdir(parents=True, exist_ok=True)

    meta = {
        "record_type": "environment",
        "anneal_sha256": cli_sha256,
        "cli_supports_with_native": has_with_native,
        "trees": trees,
        "tarballs_sha256": tarball_hashes,
        "patches_sha256": patch_hashes,
        "offline_experiments": True,
        "synthetic_credentials": True,
    }

    if not has_with_native:
        raise SystemExit("Build a CLI with verify --with-native support first")
    records = [meta, *run_trials(args, env)]
    validate_results(records[1:])
    args.jsonl.parent.mkdir(parents=True, exist_ok=True)
    with args.jsonl.open("w") as fh:
        for rec in records:
            fh.write(json.dumps(rec, sort_keys=True) + "\n")

    print(f"Validated {len(records)-1} replays against {cli_sha256}. Results in {args.jsonl}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
