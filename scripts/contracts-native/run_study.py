#!/usr/bin/env python3
"""Opt-in repeatable study runner for Rust -> PyO3/maturin -> Python extension testing.

Runs strictly inside `target/contracts/native/` (private Anneal store, private uv
cache, private Cargo home, private scratch workspaces), enforces the <= 1.6 GiB
scratch budget, cleans up scratch automatically unless `--keep-scratch` is set,
and emits sanitized JSON + Markdown evidence.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import shutil
import subprocess
import sys
import tarfile
import time
import urllib.request
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent.parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from common import (  # noqa: E402
    INCOMPATIBLE_LIB_RS,
    INTERNAL_EDIT_LIB_RS,
    SCRATCH_BUDGET_BYTES,
    STALE_POISON_LIB_RS,
    UPSTREAM_PIN,
    build_sanitizer_replacements,
    dir_size_bytes,
    find_anneal_binary,
    parse_anneal_test_output,
    render_report_md,
    sanitize_obj,
    sanitize_text,
    sha256_file,
)


def run_cmd(
    cmd: list[str],
    *,
    cwd: Path,
    env: dict[str, str],
    check: bool = False,
) -> dict[str, Any]:
    t0 = time.monotonic()
    proc = subprocess.run(
        cmd,
        cwd=str(cwd),
        env=env,
        capture_output=True,
        text=True,
    )
    elapsed = time.monotonic() - t0
    combined = (proc.stdout or "") + ("\n" + proc.stderr if proc.stderr else "")
    if check and proc.returncode != 0:
        raise RuntimeError(
            f"command failed (exit {proc.returncode}): {' '.join(cmd)}\n{combined}"
        )
    return {
        "cmd": cmd,
        "exit_code": proc.returncode,
        "wall_s": round(elapsed, 3),
        "stdout": proc.stdout,
        "stderr": proc.stderr,
        "combined": combined,
    }


def extract_receipt_from_anneal(
    anneal_bin: Path,
    ws_dir: Path,
    store_dir: Path,
    env: dict[str, str],
    *,
    exec_mode: str | None = None,
) -> tuple[dict[str, Any], Path]:
    cmd = [
        str(anneal_bin),
        "--workspace-root",
        str(ws_dir),
        "--store-dir",
        str(store_dir),
    ]
    if exec_mode is not None:
        cmd.extend(["--exec-mode", exec_mode])
    cmd.extend(["materialize", "//py:contract_test"])
    run_cmd(
        cmd,
        cwd=REPO_ROOT,
        env=env,
        check=True,
    )
    receipt_path = ws_dir / "py" / "extension_receipt.json"
    so_path = ws_dir / "py" / "pyo3_mixed" / "pyo3_mixed.so"
    receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
    return receipt, so_path


def cleanup_materialized(ws_dir: Path) -> None:
    for rel in ("py/extension_receipt.json", "py/pyo3_mixed", "py/upstream_tests"):
        p = ws_dir / rel
        if p.is_dir():
            shutil.rmtree(p)
        elif p.exists():
            p.unlink()


def otool_or_ldd(binary_path: Path, env: dict[str, str]) -> str:
    if platform.system() == "Darwin":
        res = run_cmd(["otool", "-L", str(binary_path)], cwd=REPO_ROOT, env=env, check=True)
        return res["stdout"]
    res = run_cmd(["ldd", str(binary_path)], cwd=REPO_ROOT, env=env)
    return res["stdout"] or res["stderr"]


def set_rust_override(ws_dir: Path, lib_rs_content: str | None) -> None:
    override_file = ws_dir / "override_lib.rs"
    build_file = ws_dir / "BUILD.anneal"
    base_build = (REPO_ROOT / "examples" / "contracts-native" / "BUILD.anneal").read_text(
        encoding="utf-8"
    )
    if lib_rs_content is None:
        if override_file.exists():
            override_file.unlink()
        build_file.write_text(base_build, encoding="utf-8")
        return

    override_file.write_text(lib_rs_content, encoding="utf-8")
    target_snippet = '        ".cargo/config.toml": "cargo_ext.toml",\n    },'
    replacement = (
        '        ".cargo/config.toml": "cargo_ext.toml",\n'
        '        "src/lib.rs": "override_lib.rs",\n'
        "    },"
    )
    if target_snippet not in base_build:
        raise RuntimeError("Could not patch overlay_tree in BUILD.anneal")
    build_file.write_text(base_build.replace(target_snippet, replacement, 1), encoding="utf-8")


def set_forbidden_stale_env(ws_dir: Path, forbidden_sha: str | None) -> None:
    py_build = ws_dir / "py" / "BUILD.anneal"
    base_py_build = (
        REPO_ROOT / "examples" / "contracts-native" / "py" / "BUILD.anneal"
    ).read_text(encoding="utf-8")
    if not forbidden_sha:
        py_build.write_text(base_py_build, encoding="utf-8")
        return
    injected = base_py_build.replace(
        '    test = ["-m", "unittest", "-v", "test_contract.py"],\n)',
        f'    test = ["-m", "unittest", "-v", "test_contract.py"],\n'
        f'    env = {{"ANNEAL_FORBIDDEN_STALE_SHA256": "{forbidden_sha}"}},\n)',
        1,
    )
    py_build.write_text(injected, encoding="utf-8")


def record_peak(scratch_root: Path, state: dict[str, int]) -> None:
    sz = dir_size_bytes(scratch_root)
    if sz > state["peak_bytes"]:
        state["peak_bytes"] = sz
    if sz > SCRATCH_BUDGET_BYTES:
        raise RuntimeError(
            f"Scratch size {sz / (1024**3):.2f} GiB exceeded 1.6 GiB budget!"
        )


def download_and_verify_upstream_tarball(dest_tarball: Path) -> None:
    url = f"https://github.com/{UPSTREAM_PIN['repo']}/archive/{UPSTREAM_PIN['rev']}.tar.gz"
    req = urllib.request.Request(url, headers={"User-Agent": "anneal-contracts-native"})
    with urllib.request.urlopen(req, timeout=60) as resp, dest_tarball.open("wb") as out:
        shutil.copyfileobj(resp, out)
    actual = sha256_file(dest_tarball)
    if actual != UPSTREAM_PIN["archive_sha256"]:
        dest_tarball.unlink(missing_ok=True)
        raise RuntimeError(
            f"Upstream archive SHA-256 mismatch: expected {UPSTREAM_PIN['archive_sha256']}, got {actual}"
        )


def extract_upstream_subdir(tarball: Path, subdir: str, dest_dir: Path) -> None:
    dest_dir.mkdir(parents=True, exist_ok=True)
    with tarfile.open(tarball, "r:gz") as tf:
        members = tf.getmembers()
        if not members:
            raise RuntimeError("Empty upstream archive")
        top_prefix = members[0].name.split("/")[0]
        full_prefix = f"{top_prefix}/{subdir}/"
        for member in members:
            if not member.name.startswith(full_prefix):
                continue
            rel = member.name[len(full_prefix) :]
            if not rel or rel.startswith("/") or ".." in Path(rel).parts:
                continue
            out_path = dest_dir / rel
            if member.isdir():
                out_path.mkdir(parents=True, exist_ok=True)
            elif member.isfile():
                out_path.parent.mkdir(parents=True, exist_ok=True)
                src = tf.extractfile(member)
                assert src is not None
                with out_path.open("wb") as f:
                    shutil.copyfileobj(src, f)


def run_native_probe(venv_python: Path, cwd: Path, env: dict[str, str]) -> dict[str, Any]:
    probe_code = """
import hashlib, json
from pathlib import Path
import pyo3_mixed
import pyo3_mixed.pyo3_mixed as native_ext

loaded = Path(native_ext.__file__).resolve()
sha = hashlib.sha256(loaded.read_bytes()).hexdigest()
val21 = pyo3_mixed.get_21()
val42 = pyo3_mixed.get_42()
assert val21 == 21, f"expected 21, got {val21}"
assert val42 == 42, f"expected 42, got {val42}"
print(json.dumps({
    "loaded_path": str(loaded),
    "loaded_sha256": sha,
    "size_bytes": loaded.stat().st_size,
    "observed_get_21": val21,
    "observed_get_42": val42,
}))
"""
    res = run_cmd([str(venv_python), "-I", "-c", probe_code], cwd=cwd, env=env)
    parsed: dict[str, Any] = {
        "exit_code": res["exit_code"],
        "probe_wall_s": res["wall_s"],
        "stdout": res["stdout"].strip(),
        "stderr": res["stderr"].strip(),
    }
    if res["exit_code"] == 0 and res["stdout"].strip():
        parsed.update(json.loads(res["stdout"].strip().splitlines()[-1]))
    else:
        for line in reversed(res["stderr"].splitlines()):
            if "TypeError" in line or "AssertionError" in line:
                parsed["error_excerpt"] = line.strip()
                break
    return parsed


def execute_study(args: argparse.Namespace) -> dict[str, Any]:
    if not os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST"):
        raise RuntimeError(
            "ANNEAL_TOOLCHAIN_MANIFEST is not set. Run inside `nix develop --command python3 ...`."
        )

    anneal_bin = find_anneal_binary(REPO_ROOT)
    scratch_root = (REPO_ROOT / args.scratch_dir).resolve()
    if scratch_root.exists():
        shutil.rmtree(scratch_root)
    scratch_root.mkdir(parents=True, exist_ok=True)

    peak_state = {"peak_bytes": 0}
    tmp_dir = scratch_root / "tmp"
    tmp_dir.mkdir(parents=True, exist_ok=True)

    base_env = dict(os.environ)
    base_env["TMPDIR"] = str(tmp_dir)
    base_env["UV_CACHE_DIR"] = str(scratch_root / "uv-cache")
    base_env["PIP_CACHE_DIR"] = str(scratch_root / "pip-cache")
    base_env["CARGO_HOME"] = str(scratch_root / "cargo-home")
    base_env["PYTHONNOUSERSITE"] = "1"

    rustc_ver = run_cmd(["rustc", "--version"], cwd=REPO_ROOT, env=base_env, check=True)["stdout"].strip()
    py_ver = run_cmd(["python3", "--version"], cwd=REPO_ROOT, env=base_env, check=True)["stdout"].strip()
    uv_ver = run_cmd(["uv", "--version"], cwd=REPO_ROOT, env=base_env, check=True)["stdout"].strip()

    try:
        # ------------------------------------------------------------------
        # ANNEAL WORKFLOW
        # ------------------------------------------------------------------
        anneal_ws = scratch_root / "anneal-ws"
        anneal_store = scratch_root / "anneal-store"
        shutil.copytree(REPO_ROOT / "examples" / "contracts-native", anneal_ws)

        def run_anneal(extra_args: list[str], *, check: bool = False) -> dict[str, Any]:
            cmd = [
                str(anneal_bin),
                "--workspace-root",
                str(anneal_ws),
                "--store-dir",
                str(anneal_store),
                *extra_args,
            ]
            res = run_cmd(cmd, cwd=REPO_ROOT, env=base_env, check=check)
            record_peak(scratch_root, peak_state)
            return res

        # 1. Cold build + contract test (hermetic)
        cold_res = run_anneal(["test", "//py:contract_test"], check=True)
        cold_receipt, cold_so = extract_receipt_from_anneal(anneal_bin, anneal_ws, anneal_store, base_env)
        cold_otool = otool_or_ldd(cold_so, base_env)
        cleanup_materialized(anneal_ws)
        cold_summary = parse_anneal_test_output(cold_res["combined"])

        # 2. Full workspace verify on clean baseline
        verify_res = run_anneal(["verify", "--full"], check=True)

        # 3. Stale installed copy isolation proof:
        # Build a REAL poisoned Mach-O/ELF extension (get_21() == 999) in a separate scratch workspace,
        # verify directly that it returns 1998, then plant it into anneal-ws/py/.venv/site-packages
        # AND anneal-ws/py/pyo3_mixed/pyo3_mixed.cpython-*.so!
        poison_ws = scratch_root / "poison-ws"
        shutil.copytree(REPO_ROOT / "examples" / "contracts-native", poison_ws)
        set_rust_override(poison_ws, STALE_POISON_LIB_RS)
        run_cmd(
            [
                str(anneal_bin),
                "--workspace-root",
                str(poison_ws),
                "--store-dir",
                str(anneal_store),
                "build",
                "//:pyo3_mixed_package",
            ],
            cwd=REPO_ROOT,
            env=base_env,
            check=True,
        )
        poison_receipt, poison_so = extract_receipt_from_anneal(
            anneal_bin, poison_ws, anneal_store, base_env
        )
        poison_sha = poison_receipt["sha256"]
        assert poison_sha != cold_receipt["sha256"], "poisoned extension must differ from baseline"
        # Directly import the poisoned package outside Anneal to prove it returns 1998.
        poison_check = run_cmd(
            [
                "python3",
                "-I",
                "-c",
                "import sys; sys.path.insert(0, '.'); import pyo3_mixed; print(pyo3_mixed.get_42())",
            ],
            cwd=poison_ws / "py",
            env=base_env,
            check=True,
        )
        poison_direct_get_42 = int(poison_check["stdout"].strip())
        assert poison_direct_get_42 == 1998, f"expected 1998, got {poison_direct_get_42}"

        ext_suffix = run_cmd(
            ["python3", "-c", "import sysconfig; print(sysconfig.get_config_var('EXT_SUFFIX'))"],
            cwd=REPO_ROOT,
            env=base_env,
            check=True,
        )["stdout"].strip()
        py_mm = f"{sys.version_info.major}.{sys.version_info.minor}"

        # Plant poisoned copies into anneal-ws/py/.venv/... and anneal-ws/py/pyo3_mixed/
        decoy_site_pkg = (
            anneal_ws / "py" / ".venv" / "lib" / f"python{py_mm}" / "site-packages" / "pyo3_mixed"
        )
        shutil.copytree(poison_ws / "py" / "pyo3_mixed", decoy_site_pkg)
        shutil.copyfile(poison_so, decoy_site_pkg / f"pyo3_mixed{ext_suffix}")

        decoy_in_tree = anneal_ws / "py" / "pyo3_mixed"
        shutil.copytree(poison_ws / "py" / "pyo3_mixed", decoy_in_tree)
        shutil.copyfile(poison_so, decoy_in_tree / f"pyo3_mixed{ext_suffix}")

        set_forbidden_stale_env(anneal_ws, poison_sha)
        stale_res = run_anneal(["test", "//py:contract_test"], check=True)
        stale_summary = parse_anneal_test_output(stale_res["combined"])

        # Clean up planted decoys + env override before next phases
        shutil.rmtree(anneal_ws / "py" / ".venv")
        shutil.rmtree(decoy_in_tree)
        shutil.rmtree(poison_ws)
        set_forbidden_stale_env(anneal_ws, None)

        stale_receipt, _ = extract_receipt_from_anneal(anneal_bin, anneal_ws, anneal_store, base_env)
        cleanup_materialized(anneal_ws)
        assert stale_receipt["sha256"] == cold_receipt["sha256"]

        # 4. Internal Rust edit (preserves Python API & return value, changes compiled bytes)
        set_rust_override(anneal_ws, INTERNAL_EDIT_LIB_RS)
        internal_res = run_anneal(["test", "//py:contract_test"], check=True)
        internal_summary = parse_anneal_test_output(internal_res["combined"])
        internal_receipt, _ = extract_receipt_from_anneal(
            anneal_bin, anneal_ws, anneal_store, base_env
        )
        cleanup_materialized(anneal_ws)
        assert internal_receipt["sha256"] != cold_receipt["sha256"], (
            "internal Rust edit must produce distinct compiled .so bytes"
        )

        # 5. Incompatible Rust change rejected by Python
        set_rust_override(anneal_ws, INCOMPATIBLE_LIB_RS)
        incompat_rust_res = run_anneal(["build", "//:pyo3_mixed_ext[lib:pyo3-mixed]"], check=True)
        incompat_test_res = run_anneal(["test", "--json", "//py:contract_test"], check=False)
        assert incompat_test_res["exit_code"] != 0, (
            "Python contract test must reject breaking Rust signature change!"
        )
        incompat_json_text = incompat_test_res["combined"]
        assert "TypeError" in incompat_json_text, (
            f"Expected TypeError in failure output:\n{incompat_json_text}"
        )
        incompat_failed_cases: list[str] = []
        incompat_excerpt = "TypeError"
        incompat_cases_total = None
        try:
            incompat_payload = json.loads(incompat_test_res["stdout"])
            for entry in incompat_payload.get("actions", []):
                if entry.get("code") == "test_failed":
                    cases_obj = entry.get("cases") or {}
                    incompat_cases_total = cases_obj.get("total")
                    for fc in entry.get("failed_cases", []):
                        incompat_failed_cases.append(fc.get("name", ""))
                    for diag in entry.get("diagnostics", []):
                        if diag.get("code") == "TypeError" and diag.get("message"):
                            incompat_excerpt = f"TypeError: {diag['message']}"
                            break
        except json.JSONDecodeError:
            pass
        incompat_summary = {
            "cases_reported": incompat_cases_total,
            "failed_cases": incompat_failed_cases,
            "failed_count": len(incompat_failed_cases),
        }
        incompat_receipt, _ = extract_receipt_from_anneal(
            anneal_bin, anneal_ws, anneal_store, base_env
        )
        cleanup_materialized(anneal_ws)

        # 6. Recovery to baseline (proves CAS hit on Rust + stage while test executes fresh)
        set_rust_override(anneal_ws, None)
        recovery_res = run_anneal(["test", "//py:contract_test"], check=True)
        recovery_summary = parse_anneal_test_output(recovery_res["combined"])
        recovery_receipt, _ = extract_receipt_from_anneal(
            anneal_bin, anneal_ws, anneal_store, base_env
        )
        cleanup_materialized(anneal_ws)
        assert recovery_receipt["sha256"] == cold_receipt["sha256"], (
            "recovery must restore exact baseline extension digest"
        )

        # 7. Incremental mode internal edit comparison (isolated store so Darwin
        # debug cdylib N_OSO/UUID non-determinism across workspaces does not collide
        # with the hermetic store entry).
        inc_ws = scratch_root / "anneal-inc-ws"
        inc_store = scratch_root / "anneal-inc-store"
        shutil.copytree(REPO_ROOT / "examples" / "contracts-native", inc_ws)
        run_cmd(
            [
                str(anneal_bin),
                "--exec-mode",
                "incremental",
                "--workspace-root",
                str(inc_ws),
                "--store-dir",
                str(inc_store),
                "test",
                "//py:contract_test",
            ],
            cwd=REPO_ROOT,
            env=base_env,
            check=True,
        )
        set_rust_override(inc_ws, INTERNAL_EDIT_LIB_RS)
        inc_edit_res = run_cmd(
            [
                str(anneal_bin),
                "--exec-mode",
                "incremental",
                "--workspace-root",
                str(inc_ws),
                "--store-dir",
                str(inc_store),
                "test",
                "--json",
                "//py:contract_test",
            ],
            cwd=REPO_ROOT,
            env=base_env,
            check=True,
        )
        inc_payload = json.loads(inc_edit_res["stdout"])
        inc_summary = {
            "actions_demanded": inc_payload["summary"]["executed"]
            + inc_payload["summary"]["local_hits"]
            + inc_payload["summary"]["remote_hits"],
            "actions_cached": inc_payload["summary"]["local_hits"],
            "rustc_cache_hits": inc_payload["rustc"]["hits"],
            "rustc_cache_misses": inc_payload["rustc"]["misses"],
        }
        inc_receipt, _ = extract_receipt_from_anneal(
            anneal_bin, inc_ws, inc_store, base_env, exec_mode="incremental"
        )
        cleanup_materialized(inc_ws)
        record_peak(scratch_root, peak_state)

        # ------------------------------------------------------------------
        # CLEAN NATIVE `maturin` COMPARISON
        # ------------------------------------------------------------------
        native_root = scratch_root / "native"
        native_ws = native_root / "pyo3-mixed"
        native_venv = native_root / "venv"
        native_tarball = native_root / "maturin-upstream.tar.gz"
        native_root.mkdir(parents=True, exist_ok=True)

        download_and_verify_upstream_tarball(native_tarball)
        extract_upstream_subdir(native_tarball, UPSTREAM_PIN["subdir"], native_ws)
        # Keep Cargo from walking up into the outer Anneal repository Cargo.toml.
        native_cargo_toml = native_ws / "Cargo.toml"
        native_cargo_text = native_cargo_toml.read_text(encoding="utf-8")
        if "[workspace]" not in native_cargo_text:
            native_cargo_toml.write_text(
                native_cargo_text.rstrip() + "\n\n[workspace]\n",
                encoding="utf-8",
            )
        original_lib_rs = (native_ws / "src" / "lib.rs").read_text(encoding="utf-8")

        py_bin = shutil.which("python3")
        assert py_bin is not None
        run_cmd(
            ["uv", "venv", "--python", py_bin, str(native_venv)],
            cwd=native_root,
            env=base_env,
            check=True,
        )
        venv_python = native_venv / "bin" / "python"
        run_cmd(
            [
                "uv",
                "pip",
                "install",
                "--python",
                str(venv_python),
                f"maturin=={UPSTREAM_PIN['maturin_native_version']}",
            ],
            cwd=native_root,
            env=base_env,
            check=True,
        )
        maturin_bin = native_venv / "bin" / "maturin"
        maturin_ver = run_cmd([str(maturin_bin), "--version"], cwd=native_root, env=base_env, check=True)["stdout"].strip()
        native_env = {**base_env, "VIRTUAL_ENV": str(native_venv)}

        # Native cold: maturin develop + Python probe
        t0 = time.monotonic()
        nat_cold_build = run_cmd(
            [str(maturin_bin), "develop", "--uv", "--manifest-path", str(native_ws / "Cargo.toml")],
            cwd=native_ws,
            env=native_env,
            check=True,
        )
        # Run probe outside native_ws so Python imports the installed site-packages copy (standard installed workflow)
        nat_cold_probe = run_native_probe(venv_python, native_root, native_env)
        nat_cold_wall = round(time.monotonic() - t0, 3)
        assert nat_cold_probe["exit_code"] == 0, nat_cold_probe
        nat_cold_otool = otool_or_ldd(Path(nat_cold_probe["loaded_path"]), native_env)
        record_peak(scratch_root, peak_state)

        # Native internal edit: edit src/lib.rs, maturin develop + Python probe
        (native_ws / "src" / "lib.rs").write_text(INTERNAL_EDIT_LIB_RS, encoding="utf-8")
        t0 = time.monotonic()
        nat_int_build = run_cmd(
            [str(maturin_bin), "develop", "--uv", "--manifest-path", str(native_ws / "Cargo.toml")],
            cwd=native_ws,
            env=native_env,
            check=True,
        )
        nat_int_probe = run_native_probe(venv_python, native_root, native_env)
        nat_int_wall = round(time.monotonic() - t0, 3)
        assert nat_int_probe["exit_code"] == 0, nat_int_probe
        assert nat_int_probe["loaded_sha256"] != nat_cold_probe["loaded_sha256"]
        record_peak(scratch_root, peak_state)

        # Native stale-copy hazard: apply breaking Rust edit, run Python tests WITHOUT maturin develop
        (native_ws / "src" / "lib.rs").write_text(INCOMPATIBLE_LIB_RS, encoding="utf-8")
        nat_stale_hazard = run_native_probe(venv_python, native_root, native_env)
        assert nat_stale_hazard["exit_code"] == 0, (
            "Expected native stale .venv copy to falsely pass before maturin develop"
        )
        assert nat_stale_hazard["loaded_sha256"] == nat_int_probe["loaded_sha256"]

        # Native incompatible change AFTER manual maturin develop
        t0 = time.monotonic()
        nat_incompat_build = run_cmd(
            [str(maturin_bin), "develop", "--uv", "--manifest-path", str(native_ws / "Cargo.toml")],
            cwd=native_ws,
            env=native_env,
            check=True,
        )
        nat_incompat_probe = run_native_probe(venv_python, native_root, native_env)
        nat_incompat_wall = round(time.monotonic() - t0, 3)
        assert nat_incompat_probe["exit_code"] != 0
        record_peak(scratch_root, peak_state)

        # Native recovery: restore src/lib.rs, maturin develop + Python probe
        (native_ws / "src" / "lib.rs").write_text(original_lib_rs, encoding="utf-8")
        t0 = time.monotonic()
        nat_rec_build = run_cmd(
            [str(maturin_bin), "develop", "--uv", "--manifest-path", str(native_ws / "Cargo.toml")],
            cwd=native_ws,
            env=native_env,
            check=True,
        )
        nat_rec_probe = run_native_probe(venv_python, native_root, native_env)
        nat_rec_wall = round(time.monotonic() - t0, 3)
        assert nat_rec_probe["exit_code"] == 0
        record_peak(scratch_root, peak_state)

        peak_bytes = peak_state["peak_bytes"]
        cleaned_up = False
        if not args.keep_scratch:
            shutil.rmtree(scratch_root)
            cleaned_up = not scratch_root.exists()

        raw_evidence: dict[str, Any] = {
            "schema_version": 1,
            "upstream": UPSTREAM_PIN,
            "environment": {
                "os": f"{platform.system()} {platform.release()}",
                "arch": platform.machine(),
                "rustc_version": rustc_ver,
                "python_version": py_ver,
                "uv_version": uv_ver,
                "maturin_version": maturin_ver,
                "anneal_binary": str(anneal_bin),
            },
            "scratch": {
                "path": str(scratch_root),
                "peak_bytes": peak_bytes,
                "peak_mib": round(peak_bytes / (1024 * 1024), 2),
                "budget_mib": round(SCRATCH_BUDGET_BYTES / (1024 * 1024), 2),
                "within_budget": peak_bytes <= SCRATCH_BUDGET_BYTES,
                "cleaned_up": cleaned_up,
            },
            "anneal": {
                "cold": {
                    "exit_code": cold_res["exit_code"],
                    "wall_s": cold_res["wall_s"],
                    "summary": cold_summary,
                    "receipt": cold_receipt,
                    "otool_l": cold_otool,
                },
                "verify_full": {
                    "exit_code": verify_res["exit_code"],
                    "wall_s": verify_res["wall_s"],
                },
                "stale_isolation": {
                    "exit_code": stale_res["exit_code"],
                    "wall_s": stale_res["wall_s"],
                    "summary": stale_summary,
                    "receipt": stale_receipt,
                    "poison_sha256": poison_sha,
                    "poison_direct_get_42": poison_direct_get_42,
                    "planted_decoys": [
                        f"py/.venv/lib/python{py_mm}/site-packages/pyo3_mixed/pyo3_mixed{ext_suffix}",
                        f"py/pyo3_mixed/pyo3_mixed{ext_suffix}",
                    ],
                },
                "internal_edit": {
                    "exit_code": internal_res["exit_code"],
                    "wall_s": internal_res["wall_s"],
                    "summary": internal_summary,
                    "receipt": internal_receipt,
                    "sha256_changed_vs_baseline": internal_receipt["sha256"] != cold_receipt["sha256"],
                },
                "incompatible": {
                    "rust_build_exit_code": incompat_rust_res["exit_code"],
                    "rust_build_wall_s": incompat_rust_res["wall_s"],
                    "test_exit_code": incompat_test_res["exit_code"],
                    "test_wall_s": incompat_test_res["wall_s"],
                    "summary": incompat_summary,
                    "error_excerpt": incompat_excerpt,
                    "receipt": incompat_receipt,
                },
                "recovery": {
                    "exit_code": recovery_res["exit_code"],
                    "wall_s": recovery_res["wall_s"],
                    "summary": recovery_summary,
                    "receipt": recovery_receipt,
                    "matches_baseline_sha256": recovery_receipt["sha256"] == cold_receipt["sha256"],
                },
                "incremental_internal_edit": {
                    "exit_code": inc_edit_res["exit_code"],
                    "wall_s": inc_edit_res["wall_s"],
                    "summary": inc_summary,
                    "receipt": inc_receipt,
                },
            },
            "native": {
                "cold": {
                    **nat_cold_probe,
                    "build_wall_s": nat_cold_build["wall_s"],
                    "wall_s": nat_cold_wall,
                    "otool_l": nat_cold_otool,
                },
                "internal_edit": {
                    **nat_int_probe,
                    "build_wall_s": nat_int_build["wall_s"],
                    "wall_s": nat_int_wall,
                    "sha256_changed_vs_baseline": nat_int_probe["loaded_sha256"] != nat_cold_probe["loaded_sha256"],
                },
                "stale_hazard": {
                    **nat_stale_hazard,
                    "skipped_rebuild": True,
                    "false_pass": nat_stale_hazard["exit_code"] == 0,
                    "loaded_stale_sha256_matches_prior": (
                        nat_stale_hazard.get("loaded_sha256") == nat_int_probe.get("loaded_sha256")
                    ),
                    "wall_s": nat_stale_hazard["probe_wall_s"],
                },
                "incompatible_after_rebuild": {
                    **nat_incompat_probe,
                    "build_wall_s": nat_incompat_build["wall_s"],
                    "wall_s": nat_incompat_wall,
                },
                "recovery": {
                    **nat_rec_probe,
                    "build_wall_s": nat_rec_build["wall_s"],
                    "wall_s": nat_rec_wall,
                },
            },
        }

        replacements = build_sanitizer_replacements(REPO_ROOT, scratch_root=scratch_root)
        sanitized = sanitize_obj(raw_evidence, replacements)
        return sanitized
    finally:
        if not args.keep_scratch and scratch_root.exists():
            shutil.rmtree(scratch_root, ignore_errors=True)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Repeatable opt-in Rust -> PyO3/maturin -> Python extension study runner."
    )
    parser.add_argument(
        "--run",
        action="store_true",
        help="Actually execute the network-backed build/test/comparison study (opt-in).",
    )
    parser.add_argument(
        "--scratch-dir",
        default="target/contracts/native/run",
        help="Scratch directory under repo root (default: target/contracts/native/run).",
    )
    parser.add_argument(
        "--keep-scratch",
        action="store_true",
        help="Retain scratch directory after completion for manual inspection.",
    )
    parser.add_argument(
        "--write-docs",
        action="store_true",
        help="Write sanitized evidence to docs/benchmarks/contracts-native.{json,md}.",
    )
    parser.add_argument(
        "--out-json",
        default=None,
        help="Optional explicit path for sanitized JSON output.",
    )
    parser.add_argument(
        "--out-md",
        default=None,
        help="Optional explicit path for sanitized Markdown report output.",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if not args.run:
        plan = {
            "mode": "dry-run (pass --run inside `nix develop` to execute)",
            "upstream_pin": UPSTREAM_PIN,
            "scratch_dir": args.scratch_dir,
            "scratch_budget_mib": round(SCRATCH_BUDGET_BYTES / (1024 * 1024), 1),
            "phases": [
                "anneal cold hermetic build + 5-case Python contract test",
                "anneal verify --full",
                "anneal stale installed copy isolation (poisoned .venv + in-tree .cpython-*.so)",
                "anneal internal Rust edit (new binary digest, passing Python contract)",
                "anneal incompatible Rust signature edit (Rust compiles, Python rejects with TypeError)",
                "anneal recovery to baseline (CAS restore + uncached Python test pass)",
                "anneal incremental mode internal edit",
                "clean native maturin comparison (cold, internal edit, stale-copy false pass, rebuild rejection, recovery)",
            ],
        }
        print(json.dumps(plan, indent=2))
        return 0

    evidence = execute_study(args)
    report_md = render_report_md(evidence)
    replacements = build_sanitizer_replacements(
        REPO_ROOT, scratch_root=(REPO_ROOT / args.scratch_dir).resolve()
    )
    report_md = sanitize_text(report_md, replacements)

    out_json = Path(args.out_json) if args.out_json else (
        REPO_ROOT / "docs" / "benchmarks" / "contracts-native.json" if args.write_docs else None
    )
    out_md = Path(args.out_md) if args.out_md else (
        REPO_ROOT / "docs" / "benchmarks" / "contracts-native.md" if args.write_docs else None
    )

    if out_json is not None:
        out_json.parent.mkdir(parents=True, exist_ok=True)
        out_json.write_text(json.dumps(evidence, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    if out_md is not None:
        out_md.parent.mkdir(parents=True, exist_ok=True)
        out_md.write_text(report_md, encoding="utf-8")

    print(json.dumps(evidence["scratch"], indent=2))
    print(
        f"Anneal cold: {evidence['anneal']['cold']['wall_s']}s | "
        f"internal edit: {evidence['anneal']['internal_edit']['wall_s']}s | "
        f"recovery: {evidence['anneal']['recovery']['wall_s']}s"
    )
    print(
        f"Native cold: {evidence['native']['cold']['wall_s']}s | "
        f"internal edit: {evidence['native']['internal_edit']['wall_s']}s | "
        f"stale false-pass: {evidence['native']['stale_hazard']['false_pass']}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
