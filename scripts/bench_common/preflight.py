"""Capability-probe framework shared by the assurance and integrity preflights.

Each harness describes itself with a `PreflightProfile` (probe fixture text,
capabilities, CLI wording, record shape) and keeps its own thin module-level
API (`run_preflight`, `check_required_capabilities`, `sanitize_obj`, ...).
Probes never silently skip: unsupported capabilities are recorded with exit
codes and diagnostics, and callers fail non-zero when they are required.
"""

from __future__ import annotations

import json
import os
import re
import subprocess
import tempfile
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable

from .host import extract_diagnostic, inspect_host, probe_tool_version, sha256_file

# Environment prefixes every harness strips before invoking `anneal`.
BASE_STRIPPED_ENV_PREFIXES = (
    "ANNEAL_HOST_",
    "ANNEAL_REMOTE_",
    "ANNEAL_STORE_",
    "ANNEAL_EXECUTION_POLICY",
    "ANNEAL_MACHINE_JOBS",
    "ANNEAL_CACHE_SAMPLE",
    "ANNEAL_LOCAL_ASSURANCE",
    "ANNEAL_RECHECK_CACHE",
)


def sanitize_text(value: str, repo_root: Path, *, tmp_prefixes: tuple[str, ...] = ()) -> str:
    """Replace repo, home and temp paths with `<repo>`, `<home>` and `<tmp>`."""
    home = str(Path.home())
    out = value.replace(str(repo_root.resolve()), "<repo>")
    if home and home != "/":
        out = out.replace(home, "<home>")
    # macOS /private/var/folders or /var/folders temp paths
    out = re.sub(r"(?:/private)?/var/folders/[^\s\"',:;)]+", "<tmp>", out)
    for prefix in tmp_prefixes:
        out = re.sub(rf"(?:/private)?/tmp/{re.escape(prefix)}[^\s\"',:;)]+", "<tmp>", out)
    return out


def sanitize_obj(obj: Any, repo_root: Path, text_fn: Callable[[str, Path], str] = sanitize_text) -> Any:
    if isinstance(obj, str):
        return text_fn(obj, repo_root)
    if isinstance(obj, list):
        return [sanitize_obj(v, repo_root, text_fn) for v in obj]
    if isinstance(obj, dict):
        return {k: sanitize_obj(v, repo_root, text_fn) for k, v in obj.items()}
    return obj


def clean_anneal_env(
    *,
    store_dir: Path | None = None,
    tmpdir: Path | None = None,
    extra_env: dict[str, str] | None = None,
    stripped_prefixes: tuple[str, ...] = BASE_STRIPPED_ENV_PREFIXES,
) -> dict[str, str]:
    """Construct a clean, reproducible environment for invoking `anneal`."""
    env = {k: v for k, v in os.environ.items() if not k.startswith(stripped_prefixes)}
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    if store_dir is not None:
        env["ANNEAL_STORE_DIR"] = str(store_dir)
    if tmpdir is not None:
        env["TMPDIR"] = str(tmpdir)
    if extra_env:
        env.update(extra_env)
    return env


def probe_native_tools(tools: tuple[str, ...]) -> dict[str, Any]:
    return {name: probe_tool_version([name, "--version"]) for name in tools}


@dataclass(frozen=True)
class PreflightProfile:
    """Everything that differs between the harness preflights."""

    name: str  # temp-dir prefix: anneal-<name>-preflight-
    capability_keys: tuple[str, ...]
    # (capability key, label) pairs that always gate a run.
    required: tuple[tuple[str, str], ...]
    probe_comment: str
    probe_payload: str
    native_tools: tuple[str, ...]
    clean_env: Callable[..., dict[str, str]]
    sanitize: Callable[[Any, Path], Any]
    # `--help` substrings recorded as `help_has_*` beyond the common four.
    extra_help_flags: dict[str, str] = field(default_factory=dict)
    discover_integrity_flags: bool = False
    # Whether preflight records (and error messages) carry a `role`.
    record_role: bool = False
    recheck_reason_target: str = "cached target"
    la_reason_probe: str = "probe build"


_PROBE_RULE = (
    'genrule(\n'
    '    name = "probe",\n'
    '    srcs = ["in.txt"],\n'
    '    outs = ["out.txt"],\n'
    '    cmd = "cat in.txt > out.txt",\n'
    '    deterministic = True,\n'
    ')\n'
)

_PROBE_TREE_RULE = (
    '\n'
    'genrule(\n'
    '    name = "probe_tree",\n'
    '    srcs = ["in.txt"],\n'
    '    out_dirs = ["tree_out"],\n'
    '    cmd = "mkdir -p tree_out/sub && cp in.txt tree_out/sub/a.txt",\n'
    '    deterministic = True,\n'
    ')\n'
)


def write_probe_workspace(ws: Path, profile: PreflightProfile) -> None:
    ws.mkdir(parents=True, exist_ok=True)
    (ws / ".gitignore").write_text(".anneal/\n", encoding="utf-8")
    (ws / "anneal.toml").write_text(f"# {profile.probe_comment}\n", encoding="utf-8")
    (ws / "in.txt").write_text(profile.probe_payload, encoding="utf-8")
    tree = _PROBE_TREE_RULE if "tree_outputs" in profile.capability_keys else ""
    (ws / "BUILD.anneal").write_text(_PROBE_RULE + tree, encoding="utf-8")


def run_probe_build(
    anneal_bin: Path,
    ws: Path,
    store_dir: Path,
    env: dict[str, str],
    extra_global_flags: list[str],
    target: str = "//:probe",
    timeout_s: int = 45,
) -> dict[str, Any]:
    cmd = [
        str(anneal_bin.resolve()),
        "--store-dir",
        str(store_dir),
        *extra_global_flags,
        "build",
        target,
        "--json",
    ]
    t0 = time.perf_counter()
    try:
        proc = subprocess.run(cmd, cwd=ws, env=env, capture_output=True, text=True, timeout=timeout_s)
    except subprocess.TimeoutExpired:
        return {
            "returncode": -1,
            "ok": False,
            "elapsed_ms": round((time.perf_counter() - t0) * 1000.0, 2),
            "diagnostic": f"timed out after {timeout_s}s",
            "parsed": None,
        }
    elapsed_ms = round((time.perf_counter() - t0) * 1000.0, 2)
    parsed = None
    if proc.stdout.strip():
        try:
            parsed = json.loads(proc.stdout)
        except json.JSONDecodeError:
            parsed = None
    ok = proc.returncode == 0 and (parsed is None or bool(parsed.get("ok", True)))
    return {
        "returncode": proc.returncode,
        "ok": ok,
        "elapsed_ms": elapsed_ms,
        "diagnostic": extract_diagnostic(proc.stdout, proc.stderr),
        "parsed": parsed,
    }


def discover_integrity_flags(help_text: str, cache_help_text: str) -> dict[str, Any]:
    """Record any CAS-integrity/verification flags or cache subcommands advertised."""
    discovered_flags = sorted(
        set(
            re.findall(
                r"--(?:[a-z0-9-]*(?:verify|integrity|hash|cas|scrub|repair|corrupt)[a-z0-9-]*)",
                help_text,
            )
        )
    )
    cache_subcommands: list[str] = []
    in_cmds = False
    for line in cache_help_text.splitlines():
        if line.strip().startswith("Commands:"):
            in_cmds = True
            continue
        if in_cmds:
            if not line.strip():
                if cache_subcommands:
                    break
                continue
            m = re.match(r"^\s{2,}([a-z][a-z0-9-]+)\s+", line)
            if m:
                cache_subcommands.append(m.group(1))
    return {
        "integrity_flags": discovered_flags,
        "cache_subcommands": sorted(set(cache_subcommands)),
    }


def _run_text(argv: list[str], env: dict[str, str]) -> subprocess.CompletedProcess[str]:
    return subprocess.run(argv, env=env, capture_output=True, text=True, timeout=15)


def probe_help_and_version(anneal_bin: Path, env: dict[str, str], profile: PreflightProfile) -> dict[str, Any]:
    exe = str(anneal_bin.resolve())
    ver = _run_text([exe, "--version"], env)
    hlp = _run_text([exe, "--help"], env)
    help_text = (hlp.stdout or "") + "\n" + (hlp.stderr or "")
    ver_text = (ver.stdout or ver.stderr or "").strip()
    info: dict[str, Any] = {
        "version_rc": ver.returncode,
        "version": ver_text.splitlines()[0] if ver_text else "",
        "help_rc": hlp.returncode,
        "help_has_recheck_cache": "--recheck-cache" in help_text,
        "help_has_cache_sample_percent": "--cache-sample-percent" in help_text,
        "help_has_local_assurance": "--local-assurance" in help_text,
        "help_has_machine_jobs": "--machine-jobs" in help_text,
    }
    for key, flag in profile.extra_help_flags.items():
        info[key] = flag in help_text
    if profile.discover_integrity_flags:
        cache_hlp = _run_text([exe, "cache", "--help"], env)
        cache_help_text = (cache_hlp.stdout or "") + "\n" + (cache_hlp.stderr or "")
        info.update(discover_integrity_flags(help_text, cache_help_text))
    return info


def binary_metadata(anneal_resolved: Path, role: str | None) -> dict[str, Any]:
    manifest_env = os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST")
    manifest_path = Path(manifest_env) if manifest_env else None
    wrapper_path = anneal_resolved.parent / "anneal-rustc-wrapper"
    is_file = anneal_resolved.is_file()
    info: dict[str, Any] = {} if role is None else {"role": role}
    info.update(
        {
            "path": str(anneal_resolved),
            "exists": is_file,
            "executable": os.access(anneal_resolved, os.X_OK),
            "sha256": sha256_file(anneal_resolved) if is_file else None,
            "size_bytes": anneal_resolved.stat().st_size if is_file else None,
            "rustc_wrapper_present": wrapper_path.is_file(),
            "rustc_wrapper_sha256": sha256_file(wrapper_path) if wrapper_path.is_file() else None,
            "toolchain_manifest_env": manifest_path.name if manifest_path else None,
            "toolchain_manifest_exists": bool(manifest_path and manifest_path.is_file()),
            "toolchain_manifest_sha256": (
                sha256_file(manifest_path) if manifest_path and manifest_path.is_file() else None
            ),
        }
    )
    return info


def _summary(probe: dict[str, Any]) -> dict[str, Any]:
    return (probe["parsed"] or {}).get("summary") or {}


def _cold_warm_capability(cold: dict[str, Any], warm: dict[str, Any], ok_reason: str, fail_label: str) -> dict[str, Any]:
    ok = cold["ok"] and warm["ok"]
    return {
        "status": "supported" if ok else "unsupported",
        "help_advertised": True,
        "probe_ok": ok,
        "probe_rc": warm["returncode"] if cold["ok"] else cold["returncode"],
        "cold_summary": (cold["parsed"] or {}).get("summary"),
        "warm_summary": (warm["parsed"] or {}).get("summary"),
        "reason": ok_reason if ok else f"{fail_label} failed: {cold['diagnostic'] or warm['diagnostic']}",
    }


def _probe_capabilities(
    profile: PreflightProfile,
    anneal_bin: Path,
    ws: Path,
    store_dir: Path,
    env: dict[str, str],
    cli: dict[str, Any],
) -> dict[str, dict[str, Any]]:
    def build(flags: list[str], target: str = "//:probe") -> dict[str, Any]:
        return run_probe_build(anneal_bin, ws, store_dir, env, flags, target=target)

    caps: dict[str, dict[str, Any]] = {}

    # Baseline cold + warm.
    caps["baseline"] = _cold_warm_capability(
        build([]), build([]), "Baseline cold + warm build succeeded", "Baseline probe"
    )

    # Directory tree output (`out_dirs`).
    if "tree_outputs" in profile.capability_keys:
        caps["tree_outputs"] = _cold_warm_capability(
            build([], "//:probe_tree"),
            build([], "//:probe_tree"),
            "Directory tree (`out_dirs`) cold + warm build succeeded",
            "Tree output probe",
        )

    # --recheck-cache: advertised AND re-executes the warm target.
    recheck = build(["--recheck-cache"])
    r_sum = _summary(recheck)
    r_help = cli["help_has_recheck_cache"]
    r_reexec = int(r_sum.get("executed", 0)) >= 1
    r_ok = r_help and recheck["ok"] and r_reexec
    if not r_help:
        r_reason = (
            f"`--recheck-cache` not advertised in --help; probe rc={recheck['returncode']} "
            f"({recheck['diagnostic']})"
        )
    elif not recheck["ok"]:
        r_reason = f"`--recheck-cache` probe failed (rc={recheck['returncode']}): {recheck['diagnostic']}"
    elif not r_reexec:
        r_reason = f"`--recheck-cache` accepted by CLI but did not re-execute cached target (summary={r_sum})"
    else:
        r_reason = (
            f"Verified `--recheck-cache` advertised in --help and re-executed {profile.recheck_reason_target} "
            f"(executed={r_sum.get('executed')}, local_hits={r_sum.get('local_hits')})"
        )
    caps["recheck_cache"] = {
        "status": "supported" if r_ok else "unsupported",
        "help_advertised": r_help,
        "probe_ok": r_ok,
        "probe_rc": recheck["returncode"],
        "probe_summary": r_sum or None,
        "diagnostic": recheck["diagnostic"],
        "reason": r_reason,
    }

    # --cache-sample-percent: 100% must re-execute and 0% must hit.
    p100 = build(["--cache-sample-percent", "100"])
    p0 = build(["--cache-sample-percent", "0"])
    s100, s0 = _summary(p100), _summary(p0)
    s_help = cli["help_has_cache_sample_percent"]
    s_behavior = (
        p100["ok"] and p0["ok"] and int(s100.get("executed", 0)) >= 1 and int(s0.get("executed", 0)) == 0
    )
    s_ok = s_help and s_behavior
    if not s_help or not p100["ok"]:
        s_reason = (
            f"`--cache-sample-percent` unsupported by binary (help={s_help}, "
            f"rc={p100['returncode']}): {p100['diagnostic']}"
        )
    elif not p0["ok"]:
        s_reason = f"`--cache-sample-percent 0` failed (rc={p0['returncode']}): {p0['diagnostic']}"
    elif not s_behavior:
        s_reason = (
            "`--cache-sample-percent` accepted by CLI but 100%/0% warm probe did not "
            f"distinguish recheck vs hit (p100={s100}, p0={s0})"
        )
    else:
        s_reason = (
            "Verified `--cache-sample-percent` advertised in --help; "
            f"100% re-executed ({s100}) and 0% hit cache ({s0})"
        )
    caps["cache_sample_percent"] = {
        "status": "supported" if s_ok else "unsupported",
        "help_advertised": s_help,
        "probe_ok": s_ok,
        "probe_rc": p100["returncode"],
        "probe_100_summary": s100 or None,
        "probe_0_summary": s0 or None,
        "diagnostic": p100["diagnostic"] or p0["diagnostic"],
        "reason": s_reason,
    }

    # --local-assurance validated.
    la = build(["--local-assurance", "validated"])
    la_sum = _summary(la)
    la_help = cli["help_has_local_assurance"]
    la_ok = la_help and la["ok"]
    if not la_ok:
        la_reason = (
            f"`--local-assurance validated` unsupported by binary (help={la_help}, "
            f"rc={la['returncode']}): {la['diagnostic']}"
        )
    else:
        la_reason = (
            "Verified `--local-assurance validated` advertised in --help and succeeded "
            f"on {profile.la_reason_probe} (summary={la_sum})"
        )
    caps["local_assurance_validated"] = {
        "status": "supported" if la_ok else "unsupported",
        "help_advertised": la_help,
        "probe_ok": la_ok,
        "probe_rc": la["returncode"],
        "probe_summary": la_sum or None,
        "diagnostic": la["diagnostic"],
        "reason": la_reason,
    }
    return caps


def run_preflight(
    profile: PreflightProfile,
    *,
    anneal_bin: Path,
    repo_root: Path,
    role: str | None = None,
    scratch_root: Path | None = None,
) -> dict[str, Any]:
    """Probe binary metadata, toolchain manifest, and exact CLI capabilities."""
    role = role if profile.record_role else None
    anneal_resolved = anneal_bin.resolve()
    binary_info = binary_metadata(anneal_resolved, role)

    def record(cli_flags: dict[str, Any], capabilities: dict[str, Any]) -> dict[str, Any]:
        rec: dict[str, Any] = {"record_type": "preflight"}
        if role is not None:
            rec["role"] = role
        rec.update(
            {
                "host": inspect_host(),
                "native_tools": probe_native_tools(profile.native_tools),
                "binary": binary_info,
                "cli_flags": cli_flags,
                "capabilities": capabilities,
            }
        )
        return profile.sanitize(rec, repo_root)

    if not (binary_info["exists"] and binary_info["executable"]):
        reason = f"Anneal binary missing or not executable: {anneal_resolved}"
        return record(
            {},
            {
                key: {
                    "status": "unsupported",
                    "help_advertised": False,
                    "probe_ok": False,
                    "probe_rc": None,
                    "reason": reason,
                }
                for key in profile.capability_keys
            },
        )

    if scratch_root is not None:
        scratch_root.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=f"anneal-{profile.name}-preflight-", dir=scratch_root) as td:
        root = Path(td)
        ws = root / "ws"
        tmpdir = root / "tmp"
        tmpdir.mkdir(parents=True, exist_ok=True)
        write_probe_workspace(ws, profile)
        env = profile.clean_env(tmpdir=tmpdir)
        cli_info = probe_help_and_version(anneal_resolved, env, profile)
        binary_info["version"] = cli_info["version"]
        caps = _probe_capabilities(profile, anneal_resolved, ws, root / "store", env, cli_info)
        return record(cli_info, caps)


def check_required_capabilities(
    profile: PreflightProfile,
    preflight: dict[str, Any],
    *,
    require_cache_sample_percent: bool = False,
    require_local_assurance_validated: bool = False,
) -> list[str]:
    """Return error messages for any required capability missing on the binary."""
    prefix = f"[{preflight.get('role', 'binary')}] " if profile.record_role else ""
    caps = preflight.get("capabilities") or {}

    def reason(key: str) -> str:
        return str((caps.get(key) or {}).get("reason", "unknown"))

    def missing(key: str) -> bool:
        return (caps.get(key) or {}).get("status") != "supported"

    errors = [
        f"{prefix}Required {label} capability failed preflight: " + reason(key)
        for key, label in profile.required
        if missing(key)
    ]
    if require_cache_sample_percent and missing("cache_sample_percent"):
        errors.append(
            f"{prefix}Required `--cache-sample-percent` capability unsupported: " + reason("cache_sample_percent")
        )
    if require_local_assurance_validated and missing("local_assurance_validated"):
        errors.append(
            f"{prefix}Required `--local-assurance validated` capability unsupported: "
            + reason("local_assurance_validated")
        )
    return errors
