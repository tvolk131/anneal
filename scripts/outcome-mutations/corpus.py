#!/usr/bin/env python3
"""Pinned upstream corpus loader, sandboxed checkout setup, Anneal runner, and sanitizer.

Design constraints:
- Uses only Python standard library.
- Never mutates the enclosing repository's Git state or files outside disposable scratch.
- Redirects ANNEAL_STORE_DIR, TMPDIR, and XDG_CACHE_HOME under scratch (<= 650 MiB).
- Verifies SHA-256 on every pinned archive before extraction and preserves safe +x bits.
- Sanitizes all emitted strings/paths (<repo>, <home>, <scratch>, <user>) and bounds output.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tomllib
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parents[1]

CORE_CATALOG = REPO_ROOT / "scripts" / "fixtures" / "corpus" / "catalog.toml"
CORE_SOURCES = REPO_ROOT / "scripts" / "fixtures" / "corpus" / "sources" / "BUILD.anneal"
WAVE_CATALOG = REPO_ROOT / "scripts" / "fixtures" / "corpus" / "wave" / "catalog.toml"
WAVE_SOURCES = REPO_ROOT / "scripts" / "fixtures" / "corpus" / "wave" / "sources" / "BUILD.anneal"

DEFAULT_ANNEAL = REPO_ROOT / "target" / "debug" / "anneal"
DEFAULT_SCRATCH = REPO_ROOT / "target" / "outcomes" / "mutations"
HARD_MAX_SCRATCH_MIB = 650
DEFAULT_MAX_SCRATCH_MIB = 600

# Campaign repositories spanning Rust, C, Python, and JavaScript/TypeScript
# across core & wave tiers and all major Anneal rule types.
CAMPAIGN_REPOS: tuple[str, ...] = (
    # Rust (cargo_workspace)
    "rust-shlex",
    "rust-fnv",
    "semver",
    # C (genrule, command_test, tar_pkg)
    "cjson",
    "lz4",
    "xxhash",
    "inih",
    "jsmn",
    "sds",
    # Python (command_test, tar_pkg, python_workspace)
    "tomli",
    "jmespath",
    "bottle",
    "click",
    # JavaScript / TypeScript (command_test, npm_workspace, pnpm_workspace)
    "trough",
    "zwitch",
    "unified",
    "remark",
)

REPO_PRIMARY_LANGUAGE: dict[str, str] = {
    "rust-shlex": "rust",
    "rust-fnv": "rust",
    "semver": "rust",
    "cjson": "c",
    "lz4": "c",
    "xxhash": "c",
    "inih": "c",
    "jsmn": "c",
    "sds": "c",
    "tomli": "python",
    "jmespath": "python",
    "bottle": "python",
    "click": "python",
    "trough": "javascript",
    "zwitch": "javascript",
    "unified": "typescript",
    "remark": "typescript",
}


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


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


def truncate_text(val: str, limit: int = 400) -> str:
    if len(val) <= limit:
        return val
    marker = " ... [truncated] ... "
    if limit <= len(marker) + 4:
        return val[:limit]
    half = (limit - len(marker)) // 2
    return f"{val[:half]}{marker}{val[-half:]}"


def sanitize_text(val: str, extra_roots: list[Path] | None = None) -> str:
    out = val
    for root in extra_roots or []:
        r_str = str(root.resolve())
        if r_str and r_str != "/":
            out = out.replace(r_str, "<scratch>")
    repo_str = str(REPO_ROOT.resolve())
    if repo_str and repo_str != "/":
        out = out.replace(repo_str, "<repo>")
    home = str(Path.home())
    if home and home != "/":
        # A clipped path such as ers/root/… still needs full redaction
        # when HOME is /root. Only substitute a complete home prefix here.
        out = re.sub(r"(?<![\w./-])" + re.escape(home) + r"(?![\w.-])", "<home>", out)
    user = os.environ.get("USER") or Path.home().name
    if user and len(user) >= 3:
        out = out.replace(f"/Users/{user}", "<home>")
        out = out.replace(f"/home/{user}", "<home>")
        out = re.sub(
            r"[A-Za-z0-9_./-]*" + re.escape(user) + r"/[^\s\"']*",
            "<sanitized-path>",
            out,
        )
        out = out.replace(user, "<user>")
    return out


def sanitize_obj(obj: Any, extra_roots: list[Path] | None = None, max_str: int | None = None) -> Any:
    if isinstance(obj, str):
        s = sanitize_text(obj, extra_roots=extra_roots)
        if max_str is not None:
            s = truncate_text(s, limit=max_str)
        return s
    if isinstance(obj, list):
        return [sanitize_obj(v, extra_roots=extra_roots, max_str=max_str) for v in obj]
    if isinstance(obj, dict):
        return {str(k): sanitize_obj(v, extra_roots=extra_roots, max_str=max_str) for k, v in obj.items()}
    return obj


def parse_source_pins(build_path: Path) -> dict[str, dict[str, str]]:
    text = build_path.read_text(encoding="utf-8")
    pins: dict[str, dict[str, str]] = {}
    for m in re.finditer(r"github_repository\s*\((.*?)\)", text, re.S):
        kv = dict(re.findall(r'(\w+)\s*=\s*"([^"]+)"', m.group(1)))
        if "name" in kv:
            pins[kv["name"]] = kv
    return pins


def load_corpus_specs() -> dict[str, dict[str, Any]]:
    catalogs = {
        "core": (
            tomllib.loads(CORE_CATALOG.read_text(encoding="utf-8")),
            parse_source_pins(CORE_SOURCES),
            CORE_SOURCES.parent,
        ),
        "wave": (
            tomllib.loads(WAVE_CATALOG.read_text(encoding="utf-8")),
            parse_source_pins(WAVE_SOURCES),
            WAVE_SOURCES.parent,
        ),
    }
    specs: dict[str, dict[str, Any]] = {}
    for cohort, (cat, pins, src_ws) in catalogs.items():
        for entry in cat["integrations"]:
            cid = entry["id"]
            target = entry["source_targets"][-1]
            pin = pins[target[3:]]
            specs[cid] = {
                "cohort": cohort,
                "id": cid,
                "upstream": entry["upstream"],
                "ref": entry["ref"],
                "languages": list(entry["languages"]),
                "primary_language": REPO_PRIMARY_LANGUAGE.get(cid, entry["languages"][0]),
                "rules": list(entry["rules"]),
                "target": target,
                "source_workspace": src_ws,
                "pin": pin,
                "scenario": REPO_ROOT / entry["scenario"],
            }
    return specs


def _host_readonly_cache_root() -> Path:
    if sys.platform == "darwin":
        return Path.home() / "Library" / "Caches" / "anneal" / "store" / "objects"
    xdg = os.environ.get("XDG_CACHE_HOME")
    base = Path(xdg) if xdg else (Path.home() / ".cache")
    return base / "anneal" / "store" / "objects"


def build_clean_env(store_dir: Path, tmp_dir: Path, extra: dict[str, str] | None = None) -> dict[str, str]:
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("ANNEAL_HOST_", "ANNEAL_REMOTE_", "ANNEAL_STORE_", "GIT_"))
    }
    env["ANNEAL_STORE_DIR"] = str(store_dir.resolve())
    env["TMPDIR"] = str(tmp_dir.resolve())
    env["XDG_CACHE_HOME"] = str((tmp_dir / "xdg_cache").resolve())
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    (tmp_dir / "xdg_cache").mkdir(parents=True, exist_ok=True)
    if extra:
        env.update(extra)
    return env


def locate_or_fetch_tarball(
    spec: dict[str, Any],
    anneal_bin: Path,
    tar_store: Path,
    tmp_dir: Path,
) -> Path:
    """Locate SHA-256-verified archive read-only from host CAS or fetch into redirected tar_store."""
    sha = spec["pin"]["sha256"]
    candidates = [
        _host_readonly_cache_root() / sha[:2] / sha[2:],
        tar_store / "objects" / sha[:2] / sha[2:],
    ]
    for cand in candidates:
        if cand.is_file():
            actual = sha256_file(cand)
            if actual != sha:
                raise RuntimeError(f"SHA-256 mismatch for cached {spec['id']}: {actual} != {sha}")
            return cand

    tar_store.mkdir(parents=True, exist_ok=True)
    tmp_dir.mkdir(parents=True, exist_ok=True)
    env = build_clean_env(tar_store, tmp_dir)
    last_detail = ""
    obj = tar_store / "objects" / sha[:2] / sha[2:]
    import time

    for attempt in range(3):
        proc = subprocess.run(
            [
                str(anneal_bin),
                "--workspace-root",
                str(spec["source_workspace"]),
                "build",
                spec["target"],
                "--json",
            ],
            capture_output=True,
            text=True,
            env=env,
            timeout=120,
            check=False,
        )
        if proc.returncode == 0 and obj.is_file():
            break
        last_detail = (proc.stderr[-200:] + " | " + proc.stdout[-200:]).strip()
        if attempt < 2:
            time.sleep(2 * (attempt + 1))

    if not obj.is_file():
        raise RuntimeError(
            f"Failed to fetch pinned archive {spec['target']} ({sha[:12]}): {last_detail}"
        )
    actual = sha256_file(obj)
    if actual != sha:
        raise RuntimeError(f"SHA-256 mismatch for fetched {spec['id']}: {actual} != {sha}")
    return obj


def extract_tarball_safely(tar_path: Path, dest: Path) -> None:
    if dest.exists():
        shutil.rmtree(dest)
    dest.mkdir(parents=True, exist_ok=True)
    dest_resolved = dest.resolve()
    with tarfile.open(tar_path, "r:gz") as tf:
        members = tf.getmembers()
        if not members:
            raise RuntimeError(f"Empty tarball: {tar_path}")
        prefix = members[0].name.split("/")[0] + "/"
        for m in members:
            if not m.name.startswith(prefix):
                continue
            rel = m.name[len(prefix) :]
            if not rel or rel.startswith("/") or ".." in Path(rel).parts:
                continue
            if m.issym() or m.islnk():
                continue
            target = (dest / rel).resolve()
            if dest_resolved not in target.parents and target != dest_resolved:
                continue
            if m.isdir():
                target.mkdir(parents=True, exist_ok=True)
            elif m.isfile():
                target.parent.mkdir(parents=True, exist_ok=True)
                src = tf.extractfile(m)
                if src is not None:
                    with src, target.open("wb") as dst:
                        shutil.copyfileobj(src, dst)
                    # Preserve safe executable bit without widening group/world write bits.
                    os.chmod(target, 0o755 if (m.mode & 0o111) else 0o644)


def git_run_isolated(cwd: Path, args: list[str]) -> None:
    """Run git strictly inside a disposable checkout under scratch (never in REPO_ROOT)."""
    cwd_resolved = cwd.resolve()
    if cwd_resolved == REPO_ROOT.resolve() or REPO_ROOT.resolve() not in cwd_resolved.parents:
        raise ValueError(f"Refusing to run git outside scratch checkout: {cwd}")
    if DEFAULT_SCRATCH.resolve() not in cwd_resolved.parents:
        raise ValueError(f"Refusing to run git outside target/outcomes/mutations: {cwd}")
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    git_exe = shutil.which("git") or "/usr/bin/git"
    if git_exe == "/usr/bin/git":
        for k in ("DEVELOPER_DIR", "SDKROOT", "DYLD_LIBRARY_PATH", "DYLD_FALLBACK_LIBRARY_PATH"):
            env.pop(k, None)
    subprocess.run(
        [
            git_exe,
            "-c",
            "user.name=Outcome Mutations",
            "-c",
            "user.email=mutations@example.invalid",
            "-c",
            "commit.gpgsign=false",
            # Disposable checkouts can be deleted immediately after commit.
            # Background repacks would race removal of .git/objects/info.
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            *args,
        ],
        cwd=cwd,
        env=env,
        check=True,
        capture_output=True,
        text=True,
    )


def prepare_adopted_checkout(spec: dict[str, Any], tar_path: Path, dest: Path) -> None:
    extract_tarball_safely(tar_path, dest)
    git_run_isolated(dest, ["init", "-q", "-b", "main"])
    git_run_isolated(dest, ["add", "-A"])
    git_run_isolated(dest, ["commit", "-q", "-m", "upstream"])

    scen = tomllib.loads(spec["scenario"].read_text(encoding="utf-8"))
    setup = scen.get("setup") or {}
    for patch_rel in setup.get("patches") or []:
        git_run_isolated(dest, ["apply", str(REPO_ROOT / patch_rel)])

    for edit in setup.get("edits") or []:
        p = dest / edit["path"]
        if edit.get("delete"):
            if p.exists():
                p.unlink()
        elif "content" in edit:
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(edit["content"], encoding="utf-8")
        elif "replace" in edit:
            text = p.read_text(encoding="utf-8")
            if edit["replace"] not in text:
                raise RuntimeError(f"replace anchor missing in {spec['id']}/{edit['path']}")
            p.write_text(text.replace(edit["replace"], edit["with"], 1), encoding="utf-8")

    excl = dest / ".git" / "info" / "exclude"
    existing = excl.read_text(encoding="utf-8") if excl.is_file() else ""
    if ".anneal/" not in existing:
        excl.write_text(existing + "\n.anneal/\n", encoding="utf-8")
    git_run_isolated(dest, ["add", "-A"])
    git_run_isolated(dest, ["commit", "-q", "--allow-empty", "-m", "adopted"])


def run_anneal_json(
    anneal_bin: Path,
    workspace_dir: Path,
    args: list[str],
    *,
    store_dir: Path,
    tmp_dir: Path,
    timeout_s: int = 180,
    global_args: list[str] | None = None,
) -> tuple[int, dict[str, Any], float, str]:
    """Run `anneal` with redirected store & tmp, returning (rc, parsed_json, elapsed_s, raw_err)."""
    if "--strict" in args:
        raise ValueError("Refusing to invoke anneal with blanket --strict policy")
    import time

    store_dir.mkdir(parents=True, exist_ok=True)
    tmp_dir.mkdir(parents=True, exist_ok=True)
    env = build_clean_env(store_dir, tmp_dir)
    t0 = time.monotonic()
    with subprocess.Popen(
        [str(anneal_bin), "--workspace-root", str(workspace_dir), *(global_args or []), *args],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=env,
    ) as proc:
        try:
            stdout, stderr = proc.communicate(timeout=timeout_s)
        except subprocess.TimeoutExpired as exc:
            # Anneal supervises actions in separate process groups. A hard
            # kill of the CLI leaves timed-out mutants running indefinitely.
            proc.terminate()
            try:
                proc.communicate(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
            return (
                124,
                {"ok": False, "infra_timeout": True, "error": f"timeout after {timeout_s}s"},
                round(time.monotonic() - t0, 3),
                str(exc),
            )
    dt = round(time.monotonic() - t0, 3)
    out = stdout.strip()
    if out.startswith("{"):
        try:
            return proc.returncode, json.loads(out), dt, stderr[-600:]
        except json.JSONDecodeError as exc:
            return (
                proc.returncode or 2,
                {"ok": False, "json_decode_error": str(exc), "raw_stdout": out[-400:]},
                dt,
                stderr[-600:],
            )
    return (
        proc.returncode if proc.returncode != 0 else 2,
        {"ok": False, "non_json_output": True, "raw_stdout": out[-400:]},
        dt,
        stderr[-600:],
    )


def summarize_anneal_doc(doc: dict[str, Any], extra_roots: list[Path] | None = None) -> dict[str, Any]:
    actions_summary = []
    failed_actions = []
    failed_cases: list[str] = []
    for act in doc.get("actions") or []:
        if not isinstance(act, dict):
            continue
        code = act.get("code")
        name = act.get("action")
        cases = act.get("cases") or {}
        cache = act.get("cache")
        diags = []
        for d in (act.get("diagnostics") or [])[:3]:
            if isinstance(d, dict):
                diags.append(
                    {
                        "code": d.get("code"),
                        "file": sanitize_text(str((d.get("location") or {}).get("file") or ""), extra_roots),
                        "line": (d.get("location") or {}).get("line"),
                        "message": truncate_text(
                            sanitize_text(str(d.get("message") or ""), extra_roots), 200
                        ),
                    }
                )
        row = {
            "action": name,
            "code": code,
            "cache": cache,
            "cases_total": int(cases.get("total", 0)) if isinstance(cases, dict) else 0,
            "cases_failed": int(cases.get("failed", 0)) if isinstance(cases, dict) else 0,
        }
        if diags:
            row["diagnostics"] = diags
        actions_summary.append(row)
        if code and code != "ok":
            failed_actions.append(str(name))
            for fc in (cases.get("failed_cases") or [])[:5] if isinstance(cases, dict) else []:
                failed_cases.append(truncate_text(sanitize_text(str(fc), extra_roots), 160))
    return {
        "ok": doc.get("ok"),
        "complete": doc.get("complete"),
        "summary": doc.get("summary"),
        "actions_count": len(actions_summary),
        "failed_actions": failed_actions[:10],
        "failed_cases": failed_cases[:10],
        "actions": actions_summary[:12],
    }


def check_scratch_budget(scratch_root: Path, max_mib: int) -> float:
    if max_mib > HARD_MAX_SCRATCH_MIB:
        raise ValueError(f"max_scratch_mib={max_mib} exceeds hard cap {HARD_MAX_SCRATCH_MIB} MiB")
    mib = dir_size_bytes(scratch_root) / (1024 * 1024)
    if mib > max_mib:
        raise RuntimeError(f"Scratch disk budget exceeded: {mib:.1f} MiB > {max_mib} MiB")
    return round(mib, 2)
