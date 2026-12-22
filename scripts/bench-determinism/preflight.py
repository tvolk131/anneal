#!/usr/bin/env python3
"""Preflight capability probes for Anneal execution policies and native baselines.

Never silently compares an unsupported execution policy:
- Verifies binary + sibling `anneal-rustc-wrapper` + `ANNEAL_TOOLCHAIN_MANIFEST`.
- Checks CLI acceptance of `--execution-policy standard|normalized|hermit`.
- Runs a minimal sealed action probe to confirm cooperative normalization
  actually sets `SOURCE_DATE_EPOCH=946684800`, `TZ=UTC`, `LC_ALL=C`, `LANG=C`,
  `ZERO_AR_DATE=1` under `normalized`.
- Runs a minimal digest-pinned local `anneal scenario` probe to confirm
  `anneal scenario` forwards `--execution-policy` / `ANNEAL_EXECUTION_POLICY`
  to child `anneal verify` invocations.
- Explicitly checks Hermit platform availability (Linux x86_64 only; unavailable
  on macOS arm64) and records the CLI diagnostic if `--execution-policy hermit`
  is supported by the binary.
"""

from __future__ import annotations

import io
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
from pathlib import Path
from typing import Any

_SCRIPTS_DIR = str(Path(__file__).resolve().parent.parent)
if _SCRIPTS_DIR not in sys.path:
    # Appended so harness-local modules (preflight, report, ...) keep precedence.
    sys.path.append(_SCRIPTS_DIR)

from bench_common.host import (  # noqa: E402,F401
    sha256_file,
    sha256_bytes,
    host_loadavg,
    inspect_host as _inspect_host,
    probe_tool_version,
)

from bench_common import preflight as _common  # noqa: E402

NORMALIZED_ENV: dict[str, str] = {
    "SOURCE_DATE_EPOCH": "946684800",
    "TZ": "UTC",
    "LC_ALL": "C.UTF-8",
    "LANG": "C.UTF-8",
    "ZERO_AR_DATE": "1",
}

ACCEPTED_NORMALIZED_VALUES: dict[str, tuple[str, ...]] = {
    "SOURCE_DATE_EPOCH": ("946684800",),
    "TZ": ("UTC",),
    "LC_ALL": ("C.UTF-8", "C"),
    "LANG": ("C.UTF-8", "C"),
    "ZERO_AR_DATE": ("1",),
}

POLICY_STRATEGIES = ("anneal-standard", "anneal-normalized", "anneal-hermit")
ALL_STRATEGIES = (
    "native",
    "native-normalized",
    "anneal-baseline",
    "anneal-standard",
    "anneal-normalized",
    "anneal-hermit",
)

POLICY_NAME_FOR_STRATEGY: dict[str, str] = {
    "anneal-standard": "standard",
    "anneal-normalized": "normalized",
    "anneal-hermit": "hermit",
}


def sanitize_text(value: str, repo_root: Path) -> str:
    """Remove host-specific absolute paths before persisting benchmark data."""
    home = str(Path.home())
    out = value.replace(str(repo_root.resolve()), "<repo>")
    if home and home != "/":
        out = out.replace(home, "<home>")
    return out


def sanitize_obj(obj: Any, repo_root: Path) -> Any:
    return _common.sanitize_obj(obj, repo_root, sanitize_text)


def clean_anneal_env(
    *,
    policy: str | None = None,
    tmpdir: Path | None = None,
    extra_env: dict[str, str] | None = None,
) -> dict[str, str]:
    """Build a clean subprocess environment for invoking `anneal`."""
    env = _common.clean_anneal_env(
        tmpdir=tmpdir,
        stripped_prefixes=("ANNEAL_HOST_", "ANNEAL_REMOTE_", "ANNEAL_STORE_", "ANNEAL_EXECUTION_POLICY"),
    )
    if policy is not None:
        env["ANNEAL_EXECUTION_POLICY"] = policy
    if extra_env:
        env.update(extra_env)
    return env


def anneal_policy_prefix(anneal_bin: Path, policy: str | None) -> list[str]:
    """Return `[anneal_bin, '--execution-policy', policy]` or `[anneal_bin]`."""
    cmd = [str(anneal_bin.resolve())]
    if policy is not None:
        cmd.extend(["--execution-policy", policy])
    return cmd


def dir_size_bytes(path: Path) -> int:
    total = 0
    if not path.exists():
        return 0
    for root, _dirs, files in os.walk(path, followlinks=False):
        for fname in files:
            fpath = Path(root) / fname
            try:
                if not fpath.is_symlink():
                    total += fpath.stat().st_size
            except OSError:
                pass
    return total


def inspect_host() -> dict[str, Any]:
    host = _inspect_host()
    sys_name, machine = host["system"], host["machine"]
    hermit_platform_ok = sys_name == "Linux" and machine in ("x86_64", "amd64")
    return {
        **host,
        "hermit_platform_supported": hermit_platform_ok,
        "hermit_platform_note": (
            "Linux x86_64 host (eligible for opt-in Hermit backend if binary is configured)"
            if hermit_platform_ok
            else f"Hermit requires Linux x86_64; host is {sys_name} {machine} (unavailable)"
        ),
    }


def _probe_tool_version(argv: list[str], timeout_s: int = 10) -> dict[str, Any]:
    result = probe_tool_version(argv, timeout_s)
    if result.get("version", "") is None:
        # Preserve the determinism schema for a missing executable.
        result["path"] = None
    return result


def probe_native_tools() -> dict[str, Any]:
    tools = {
        "python3": _probe_tool_version(["python3", "--version"]),
        "node": _probe_tool_version(["node", "--version"]),
        "cc": _probe_tool_version(["cc", "--version"]),
        "ar": _probe_tool_version(["ar", "--version"]),
    }
    # macOS/BSD `ar --version` may exit non-zero while `which ar` exists.
    if not tools["ar"]["available"] and shutil.which("ar"):
        tools["ar"] = {"available": True, "version": "posix-ar (available in PATH)"}
    all_ok = all(t["available"] for t in tools.values())
    return {
        "supported": all_ok,
        "tools": tools,
        "reason": (
            "All native baseline tools (python3, node, cc, ar) available"
            if all_ok
            else "Missing native tool(s): "
            + ", ".join(k for k, v in tools.items() if not v["available"])
        ),
    }


def _parse_probe_env(text: str) -> dict[str, str]:
    parsed: dict[str, str] = {}
    for line in text.splitlines():
        if "=" in line:
            k, v = line.split("=", 1)
            parsed[k.strip()] = v.strip()
    return parsed


def _write_direct_probe_workspace(ws: Path) -> None:
    ws.mkdir(parents=True, exist_ok=True)
    (ws / "anneal.toml").write_text("# preflight env probe\n", encoding="utf-8")
    (ws / "BUILD.anneal").write_text(
        'genrule(\n'
        '    name = "env_probe",\n'
        '    srcs = [],\n'
        '    outs = ["env.txt"],\n'
        '    toolchains = ["posix-runtime"],\n'
        '    cmd = """printf \'SOURCE_DATE_EPOCH=%s\\nTZ=%s\\nLC_ALL=%s\\nLANG=%s\\nZERO_AR_DATE=%s\\n\' '
        '"${SOURCE_DATE_EPOCH:-}" "${TZ:-}" "${LC_ALL:-}" "${LANG:-}" "${ZERO_AR_DATE:-}" > env.txt""",\n'
        '    deterministic = True,\n'
        ')\n',
        encoding="utf-8",
    )


def _create_scenario_probe_bundle(
    root: Path, *, expect_normalized: bool
) -> Path:
    """Create a tiny local digest-pinned `.tar.gz` + `anneal scenario` manifest."""
    tar_path = root / "probe-src.tar.gz"
    if expect_normalized:
        check_lines = [
            'check_eq() { if [ "$2" = "$3" ]; then echo "ok $1 - $4"; else echo "not ok $1 - $4 (got=$2 expected=$3)"; FAIL=1; fi; }',
            'check_c_locale() { case "$2" in C|C.UTF-8) echo "ok $1 - $3" ;; *) echo "not ok $1 - $3 (got=$2 expected=C|C.UTF-8)"; FAIL=1 ;; esac; }',
            'check_eq 1 "${SOURCE_DATE_EPOCH:-}" "946684800" "SOURCE_DATE_EPOCH"',
            'check_eq 2 "${TZ:-}" "UTC" "TZ"',
            'check_c_locale 3 "${LC_ALL:-}" "LC_ALL"',
            'check_c_locale 4 "${LANG:-}" "LANG"',
            'check_eq 5 "${ZERO_AR_DATE:-}" "1" "ZERO_AR_DATE"',
        ]
        plan_n = 5
    else:
        check_lines = [
            'if [ -z "${SOURCE_DATE_EPOCH:-}" ]; then echo "ok 1 - SOURCE_DATE_EPOCH_unset"; else echo "not ok 1 - unexpected SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH}"; FAIL=1; fi',
        ]
        plan_n = 1

    build_text = (
        'command_test(\n'
        '    name = "env_check",\n'
        '    srcs = [],\n'
        '    toolchains = ["posix-runtime"],\n'
        '    cmd = """set -u\n'
        'echo "TAP version 13"\n'
        f'echo "1..{plan_n}"\n'
        'FAIL=0\n'
        + "\n".join(check_lines)
        + '\nexit "$FAIL"\n'
        '""",\n'
        ')\n'
    )
    files = {
        "anneal.toml": "# scenario forwarding probe\n",
        "BUILD.anneal": build_text,
    }
    with tarfile.open(tar_path, "w:gz") as tf:
        for name, content in files.items():
            raw = content.encode("utf-8")
            info = tarfile.TarInfo(name=name)
            info.size = len(raw)
            info.mtime = 946684800
            info.mode = 0o644
            tf.addfile(info, io.BytesIO(raw))

    digest = sha256_file(tar_path)
    manifest = root / "probe-scenario.toml"
    manifest.write_text(
        f'version = 1\n'
        f'name = "preflight-scenario-probe"\n'
        f'\n'
        f'[source]\n'
        f'archive = "probe-src.tar.gz"\n'
        f'sha256 = "{digest}"\n'
        f'\n'
        f'[[steps]]\n'
        f'name = "verify-env"\n'
        f'kind = "verify"\n'
        f'mode = "full"\n'
        f'\n'
        f'[steps.expect]\n'
        f'ok = true\n'
        f'complete = true\n'
        f'total_cases = {plan_n}\n'
        f'failed_cases_count = 0\n',
        encoding="utf-8",
    )
    return manifest


def _probe_direct_build(
    anneal_bin: Path,
    *,
    policy: str | None,
    scratch_root: Path,
    repo_root: Path,
    timeout_s: int = 30,
) -> dict[str, Any]:
    scratch_root.mkdir(parents=True, exist_ok=True)
    td = Path(tempfile.mkdtemp(prefix="preflight-direct-", dir=scratch_root.resolve()))
    try:
        ws = td / "ws"
        store = td / "store"
        tmp = td / "tmp"
        out_file = td / "env.txt"
        store.mkdir()
        tmp.mkdir()
        _write_direct_probe_workspace(ws)

        cmd = (
            anneal_policy_prefix(anneal_bin, policy)
            + [
                "--workspace-root",
                str(ws),
                "--store-dir",
                str(store),
                "build",
                "//:env_probe",
                "--out",
                str(out_file),
            ]
        )
        env = clean_anneal_env(
            policy=policy,
            tmpdir=tmp,
            extra_env={"TZ": "America/Chicago", "LC_ALL": "en_US.UTF-8"},
        )
        t0 = time.monotonic()
        proc = subprocess.run(
            cmd,
            cwd=ws,
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout_s,
        )
        wall_ms = round((time.monotonic() - t0) * 1000, 1)
        observed = (
            _parse_probe_env(out_file.read_text(encoding="utf-8"))
            if proc.returncode == 0 and out_file.is_file()
            else {}
        )
        stderr_snip = sanitize_text((proc.stderr or proc.stdout or "").strip()[-600:], repo_root)
        return {
            "ok": proc.returncode == 0 and out_file.is_file(),
            "exit_code": proc.returncode,
            "wall_ms": wall_ms,
            "observed_env": observed,
            "diagnostic": stderr_snip if proc.returncode != 0 else "",
        }
    except subprocess.TimeoutExpired:
        return {
            "ok": False,
            "exit_code": 124,
            "wall_ms": timeout_s * 1000.0,
            "observed_env": {},
            "diagnostic": f"direct probe timed out after {timeout_s}s",
        }
    finally:
        shutil.rmtree(td, ignore_errors=True)


def _probe_scenario(
    anneal_bin: Path,
    *,
    policy: str | None,
    expect_normalized: bool,
    scratch_root: Path,
    repo_root: Path,
    timeout_s: int = 45,
) -> dict[str, Any]:
    scratch_root.mkdir(parents=True, exist_ok=True)
    td = Path(tempfile.mkdtemp(prefix="preflight-scenario-", dir=scratch_root.resolve()))
    try:
        tmp = td / "tmp"
        tmp.mkdir()
        manifest = _create_scenario_probe_bundle(
            td, expect_normalized=expect_normalized
        )
        cmd = (
            anneal_policy_prefix(anneal_bin, policy)
            + [
                "--workspace-root",
                str(td),
                "scenario",
                manifest.name,
                "--json",
            ]
        )
        env = clean_anneal_env(
            policy=policy,
            tmpdir=tmp,
            extra_env={"TZ": "America/Chicago", "LC_ALL": "en_US.UTF-8"},
        )
        t0 = time.monotonic()
        proc = subprocess.run(
            cmd,
            cwd=td,
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout_s,
        )
        wall_ms = round((time.monotonic() - t0) * 1000, 1)
        report_ok = False
        diag = ""
        if proc.stdout.strip():
            try:
                rep = json.loads(proc.stdout)
                report_ok = rep.get("ok") is True
                if not report_ok:
                    mismatches = []
                    for step in rep.get("steps") or []:
                        mismatches.extend(step.get("mismatches") or [])
                    diag = "; ".join(mismatches) or str(rep.get("error") or "")
            except json.JSONDecodeError:
                diag = proc.stdout.strip()[-400:]
        if not diag and proc.returncode != 0:
            diag = (proc.stderr or proc.stdout or "").strip()[-600:]
        return {
            "ok": proc.returncode == 0 and report_ok,
            "exit_code": proc.returncode,
            "wall_ms": wall_ms,
            "diagnostic": sanitize_text(diag, repo_root),
        }
    except subprocess.TimeoutExpired:
        return {
            "ok": False,
            "exit_code": 124,
            "wall_ms": timeout_s * 1000.0,
            "diagnostic": f"scenario probe timed out after {timeout_s}s",
        }
    finally:
        shutil.rmtree(td, ignore_errors=True)


def inspect_anneal_binary(
    anneal_bin: Path, repo_root: Path
) -> dict[str, Any]:
    resolved = anneal_bin.resolve()
    rel = (
        resolved.relative_to(repo_root.resolve()).as_posix()
        if resolved.is_relative_to(repo_root.resolve())
        else resolved.name
    )
    wrapper_bin = anneal_bin.parent / "anneal-rustc-wrapper"
    manifest_env = os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST")
    manifest_path = Path(manifest_env) if manifest_env else None
    manifest_ok = bool(manifest_path and manifest_path.is_file())

    info: dict[str, Any] = {
        "binary_rel": rel,
        "exists": anneal_bin.is_file(),
        "sha256": sha256_file(anneal_bin) if anneal_bin.is_file() else None,
        "wrapper_exists": wrapper_bin.is_file(),
        "wrapper_sha256": sha256_file(wrapper_bin) if wrapper_bin.is_file() else None,
        "toolchain_manifest_set": manifest_ok,
        "toolchain_manifest_name": manifest_path.name if manifest_ok and manifest_path else None,
        "toolchain_manifest_sha256": (
            sha256_file(manifest_path) if manifest_ok and manifest_path else None
        ),
        "version": None,
        "cli_has_execution_policy_flag": False,
        "cli_execution_policy_help_line": None,
    }
    if not anneal_bin.is_file():
        return info

    try:
        ver = subprocess.run(
            [str(resolved), "--version"], capture_output=True, text=True, timeout=10
        )
        if ver.returncode == 0:
            info["version"] = ver.stdout.strip()
    except Exception:  # noqa: BLE001
        pass

    try:
        hlp = subprocess.run(
            [str(resolved), "--help"], capture_output=True, text=True, timeout=10
        )
        help_text = (hlp.stdout or "") + "\n" + (hlp.stderr or "")
        for line in help_text.splitlines():
            if "--execution-policy" in line:
                info["cli_has_execution_policy_flag"] = True
                info["cli_execution_policy_help_line"] = line.strip()
                break
    except Exception:  # noqa: BLE001
        pass

    return info


def run_preflight(
    *,
    anneal_bin: Path,
    repo_root: Path,
    scratch_root: Path,
    probe_scenario_forwarding: bool = True,
    timeout_s: int = 45,
) -> dict[str, Any]:
    """Run explicit capability & forwarding preflight across all strategies."""
    host = inspect_host()
    native = probe_native_tools()
    binary = inspect_anneal_binary(anneal_bin, repo_root)

    strategies: dict[str, dict[str, Any]] = {}

    # Independent native baselines
    strategies["native"] = {
        "status": "supported" if native["supported"] else "unsupported",
        "kind": "independent_native",
        "direct_supported": native["supported"],
        "scenario_supported": False,
        "reason": native["reason"] + " (offline workflows only; upstream scenarios use anneal scenario)",
    }
    strategies["native-normalized"] = {
        "status": "supported" if native["supported"] else "unsupported",
        "kind": "independent_native",
        "direct_supported": native["supported"],
        "scenario_supported": False,
        "normalized_env": NORMALIZED_ENV,
        "reason": (
            "Native tools with cooperative normalized env (SOURCE_DATE_EPOCH/TZ/LC_ALL/LANG/ZERO_AR_DATE); offline workflows only"
            if native["supported"]
            else native["reason"]
        ),
    }

    prereq_err: str | None = None
    if not binary["exists"]:
        prereq_err = f"anneal binary not found at {binary['binary_rel']}"
    elif not binary["wrapper_exists"]:
        prereq_err = f"sibling anneal-rustc-wrapper not found beside {binary['binary_rel']}"
    elif not binary["toolchain_manifest_set"]:
        prereq_err = "ANNEAL_TOOLCHAIN_MANIFEST is not set (run inside `nix develop --command ...`)"

    # Anneal pre-policy baseline (no --execution-policy flag passed)
    if prereq_err:
        strategies["anneal-baseline"] = {
            "status": "unsupported",
            "kind": "anneal_baseline",
            "direct_supported": False,
            "scenario_supported": False,
            "reason": prereq_err,
        }
    else:
        direct = _probe_direct_build(
            anneal_bin,
            policy=None,
            scratch_root=scratch_root,
            repo_root=repo_root,
            timeout_s=timeout_s,
        )
        scen = (
            _probe_scenario(
                anneal_bin,
                policy=None,
                expect_normalized=False,
                scratch_root=scratch_root,
                repo_root=repo_root,
                timeout_s=timeout_s,
            )
            if (direct["ok"] and probe_scenario_forwarding)
            else {"ok": direct["ok"], "diagnostic": ""}
        )
        ok = bool(direct["ok"] and (scen["ok"] if probe_scenario_forwarding else True))
        strategies["anneal-baseline"] = {
            "status": "supported" if ok else "unsupported",
            "kind": "anneal_baseline",
            "direct_supported": bool(direct["ok"]),
            "scenario_supported": bool(scen["ok"]) if probe_scenario_forwarding else None,
            "observed_env": direct.get("observed_env", {}),
            "reason": (
                "Baseline Anneal invocation without --execution-policy flag"
                if ok
                else f"Baseline probe failed: {direct.get('diagnostic') or scen.get('diagnostic')}"
            ),
        }

    # Explicit execution policies: standard, normalized, hermit
    for strat in POLICY_STRATEGIES:
        policy = POLICY_NAME_FOR_STRATEGY[strat]
        if prereq_err:
            strategies[strat] = {
                "status": "unsupported",
                "kind": "anneal_policy",
                "policy": policy,
                "direct_supported": False,
                "scenario_supported": False,
                "reason": prereq_err,
            }
            continue

        if not binary["cli_has_execution_policy_flag"]:
            extra = (
                f" ({host['hermit_platform_note']})"
                if policy == "hermit" and not host["hermit_platform_supported"]
                else ""
            )
            strategies[strat] = {
                "status": "unsupported",
                "kind": "anneal_policy",
                "policy": policy,
                "direct_supported": False,
                "scenario_supported": False,
                "reason": (
                    f"Binary {binary['binary_rel']} does not support `--execution-policy`; "
                    f"refusing to silently compare via ignored ANNEAL_EXECUTION_POLICY env{extra}"
                ),
            }
            continue

        # Binary advertises --execution-policy: empirically probe it!
        direct = _probe_direct_build(
            anneal_bin,
            policy=policy,
            scratch_root=scratch_root,
            repo_root=repo_root,
            timeout_s=timeout_s,
        )
        observed = direct.get("observed_env") or {}

        if policy == "hermit":
            if not host["hermit_platform_supported"]:
                strategies[strat] = {
                    "status": "unsupported",
                    "kind": "anneal_policy",
                    "policy": policy,
                    "direct_supported": False,
                    "scenario_supported": False,
                    "observed_env": observed,
                    "diagnostic": direct.get("diagnostic", ""),
                    "reason": (
                        f"{host['hermit_platform_note']}"
                        + (
                            f"; CLI probe returned rc={direct['exit_code']}: {direct['diagnostic']}"
                            if not direct["ok"] and direct.get("diagnostic")
                            else (
                                "; WARNING: CLI probe unexpectedly exited 0 on non-Linux-x86_64 host — refusing to treat as Hermit"
                                if direct["ok"]
                                else ""
                            )
                        )
                    ),
                }
                continue
            if not direct["ok"]:
                strategies[strat] = {
                    "status": "unsupported",
                    "kind": "anneal_policy",
                    "policy": policy,
                    "direct_supported": False,
                    "scenario_supported": False,
                    "diagnostic": direct.get("diagnostic", ""),
                    "reason": f"Hermit probe failed (rc={direct['exit_code']}): {direct.get('diagnostic')}",
                }
                continue
            scen = (
                _probe_scenario(
                    anneal_bin,
                    policy=policy,
                    expect_normalized=True,
                    scratch_root=scratch_root,
                    repo_root=repo_root,
                    timeout_s=timeout_s,
                )
                if probe_scenario_forwarding
                else {"ok": True, "diagnostic": ""}
            )
            strategies[strat] = {
                "status": "supported" if direct["ok"] else "unsupported",
                "kind": "anneal_policy",
                "policy": policy,
                "direct_supported": True,
                "scenario_supported": bool(scen["ok"]) if probe_scenario_forwarding else None,
                "observed_env": observed,
                "diagnostic": scen.get("diagnostic", ""),
                "reason": (
                    "Hermit backend verified on Linux x86_64"
                    + (
                        ""
                        if (not probe_scenario_forwarding or scen["ok"])
                        else f" (direct ok, but scenario forwarding failed: {scen.get('diagnostic')})"
                    )
                ),
            }
            continue

        if policy == "normalized":
            env_mismatches = [
                f"{k}={observed.get(k)!r} (expected one of {vals!r})"
                for k, vals in ACCEPTED_NORMALIZED_VALUES.items()
                if observed.get(k) not in vals
            ]
            if not direct["ok"]:
                strategies[strat] = {
                    "status": "unsupported",
                    "kind": "anneal_policy",
                    "policy": policy,
                    "direct_supported": False,
                    "scenario_supported": False,
                    "diagnostic": direct.get("diagnostic", ""),
                    "reason": f"`--execution-policy normalized` probe failed (rc={direct['exit_code']}): {direct.get('diagnostic')}",
                }
                continue
            if env_mismatches:
                strategies[strat] = {
                    "status": "unsupported",
                    "kind": "anneal_policy",
                    "policy": policy,
                    "direct_supported": False,
                    "scenario_supported": False,
                    "observed_env": observed,
                    "reason": (
                        "Binary accepted `--execution-policy normalized` but sealed action did not "
                        "observe expected normalized env: " + ", ".join(env_mismatches)
                    ),
                }
                continue
            scen = (
                _probe_scenario(
                    anneal_bin,
                    policy=policy,
                    expect_normalized=True,
                    scratch_root=scratch_root,
                    repo_root=repo_root,
                    timeout_s=timeout_s,
                )
                if probe_scenario_forwarding
                else {"ok": True, "diagnostic": ""}
            )
            strategies[strat] = {
                "status": "supported",
                "kind": "anneal_policy",
                "policy": policy,
                "direct_supported": True,
                "scenario_supported": bool(scen["ok"]) if probe_scenario_forwarding else None,
                "observed_env": observed,
                "diagnostic": scen.get("diagnostic", ""),
                "reason": (
                    "Verified `--execution-policy normalized` + ANNEAL_EXECUTION_POLICY=normalized "
                    "(direct + scenario forwarding confirmed)"
                    if (not probe_scenario_forwarding or scen["ok"])
                    else (
                        "Direct `--execution-policy normalized` verified, BUT `anneal scenario` "
                        f"did not forward normalized env to child verify: {scen.get('diagnostic')}"
                    )
                ),
            }
            continue

        # policy == "standard"
        if not direct["ok"]:
            strategies[strat] = {
                "status": "unsupported",
                "kind": "anneal_policy",
                "policy": policy,
                "direct_supported": False,
                "scenario_supported": False,
                "diagnostic": direct.get("diagnostic", ""),
                "reason": f"`--execution-policy standard` probe failed (rc={direct['exit_code']}): {direct.get('diagnostic')}",
            }
            continue
        if observed.get("SOURCE_DATE_EPOCH") == NORMALIZED_ENV["SOURCE_DATE_EPOCH"]:
            strategies[strat] = {
                "status": "unsupported",
                "kind": "anneal_policy",
                "policy": policy,
                "direct_supported": False,
                "scenario_supported": False,
                "observed_env": observed,
                "reason": (
                    "Unexpected SOURCE_DATE_EPOCH=946684800 under `--execution-policy standard`; "
                    "cannot distinguish standard from normalized"
                ),
            }
            continue
        scen = (
            _probe_scenario(
                anneal_bin,
                policy=policy,
                expect_normalized=False,
                scratch_root=scratch_root,
                repo_root=repo_root,
                timeout_s=timeout_s,
            )
            if probe_scenario_forwarding
            else {"ok": True, "diagnostic": ""}
        )
        strategies[strat] = {
            "status": "supported",
            "kind": "anneal_policy",
            "policy": policy,
            "direct_supported": True,
            "scenario_supported": bool(scen["ok"]) if probe_scenario_forwarding else None,
            "observed_env": observed,
            "diagnostic": scen.get("diagnostic", ""),
            "reason": (
                "Verified `--execution-policy standard` + ANNEAL_EXECUTION_POLICY=standard "
                "(direct + scenario forwarding confirmed)"
                if (not probe_scenario_forwarding or scen["ok"])
                else f"Direct standard ok, but scenario probe failed: {scen.get('diagnostic')}"
            ),
        }

    return sanitize_obj(
        {
            "record_type": "preflight",
            "version": 1,
            "host": host,
            "native_tools": native,
            "binary": binary,
            "strategies": strategies,
        },
        repo_root,
    )
