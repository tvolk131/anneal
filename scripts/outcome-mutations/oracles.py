#!/usr/bin/env python3
"""Independent native/full oracles for the pinned upstream mutation corpus.

Every native oracle executes ONLY small, reviewed, deterministic, non-dangerous
commands via the Nix-provided toolchains (cc, c++, python3, node, cargo --offline)
with strict timeouts and all scratch/temp paths redirected under target/outcomes/mutations.
"""

from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import time
import tomllib
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

from corpus import (
    _host_readonly_cache_root,
    build_clean_env,
    run_anneal_json,
    sanitize_text,
    sha256_file,
    truncate_text,
)


@dataclass(frozen=True)
class OracleResult:
    passed: bool
    oracle_kind: str  # native_command | anneal_full_and_clean_store
    failure_kind: str | None  # compile_or_syntax_error | type_or_lint_error | test_failure | build_failure | infra_error | None
    summary: str
    elapsed_s: float
    infra_error: bool = False
    failing_suite: str | None = None

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


def _oracle_env(tmp_dir: Path, extra: dict[str, str] | None = None) -> dict[str, str]:
    tmp_dir.mkdir(parents=True, exist_ok=True)
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("ANNEAL_", "GIT_", "CARGO_TARGET_DIR"))
    }
    env["TMPDIR"] = str(tmp_dir.resolve())
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    env["XDG_CACHE_HOME"] = str((tmp_dir / "xdg").resolve())
    (tmp_dir / "xdg").mkdir(parents=True, exist_ok=True)
    if extra:
        env.update(extra)
    return env


def _run_cmd(
    cmd: list[str],
    *,
    cwd: Path,
    env: dict[str, str],
    timeout_s: int = 45,
    stdin_bytes: bytes | None = None,
) -> tuple[int, str, str]:
    proc = subprocess.run(
        cmd, cwd=cwd, env=env, input=stdin_bytes, capture_output=True,
        timeout=timeout_s, check=False,
    )
    return (proc.returncode, proc.stdout.decode("utf-8", errors="replace"),
            proc.stderr.decode("utf-8", errors="replace"))


def _prepare_cargo_offline_vendor(
    checkout_dir: Path,
    vendor_dir: Path,
    store_dirs: list[Path],
) -> tuple[bool, Path | None, str]:
    """Build an offline Cargo vendor dir strictly from SHA-256-verified .crate blobs."""
    lock_path = checkout_dir / "Cargo.lock"
    if not lock_path.is_file():
        return False, None, "missing Cargo.lock"
    doc = tomllib.loads(lock_path.read_text(encoding="utf-8"))
    pkgs = [p for p in (doc.get("package") or []) if "source" in p]
    if not pkgs:
        return True, None, "no external crates"

    vendor_dir.mkdir(parents=True, exist_ok=True)
    obj_roots = [d / "objects" for d in store_dirs if (d / "objects").is_dir()]
    host_objs = _host_readonly_cache_root()
    if host_objs.is_dir():
        obj_roots.append(host_objs)

    missing: list[str] = []
    for pkg in pkgs:
        name = pkg["name"]
        version = pkg["version"]
        cksum = pkg.get("checksum")
        if not cksum or not re.fullmatch(r"[0-9a-f]{64}", str(cksum)):
            missing.append(f"{name}-{version}(no-checksum)")
            continue
        crate_dst = vendor_dir / f"{name}-{version}"
        if (crate_dst / ".cargo-checksum.json").is_file():
            continue
        blob: Path | None = None
        for root in obj_roots:
            cand = root / cksum[:2] / cksum[2:]
            if cand.is_file():
                if sha256_file(cand) == cksum:
                    blob = cand
                    break
        if blob is None:
            missing.append(f"{name}-{version}")
            continue
        crate_dst.mkdir(parents=True, exist_ok=True)
        with tarfile.open(blob, "r:gz") as tf:
            members = tf.getmembers()
            prefix = members[0].name.split("/")[0] + "/" if members else ""
            for m in members:
                if not m.name.startswith(prefix):
                    continue
                rel = m.name[len(prefix) :]
                if not rel or rel.startswith("/") or ".." in Path(rel).parts or m.issym() or m.islnk():
                    continue
                dst = crate_dst / rel
                if m.isdir():
                    dst.mkdir(parents=True, exist_ok=True)
                elif m.isfile():
                    dst.parent.mkdir(parents=True, exist_ok=True)
                    src = tf.extractfile(m)
                    if src is not None:
                        with src, dst.open("wb") as fh:
                            shutil.copyfileobj(src, fh)
        (crate_dst / ".cargo-checksum.json").write_text(
            json.dumps({"files": {}, "package": cksum}), encoding="utf-8"
        )

    if missing:
        return False, None, f"missing cached crates: {', '.join(missing[:6])}"

    cargo_cfg = vendor_dir / "config.toml"
    cargo_cfg.write_text(
        f"""[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "{vendor_dir.resolve().as_posix()}"
""",
        encoding="utf-8",
    )
    return True, cargo_cfg, "ok"


# ---------------------------------------------------------------------------
# Per-repo independent native oracles
# ---------------------------------------------------------------------------

def _oracle_rust_cargo(
    repo: str,
    checkout_dir: Path,
    tmp_dir: Path,
    store_dirs: list[Path],
    feature_matrix: list[list[str]],
) -> OracleResult:
    t0 = time.monotonic()
    target_dir = tmp_dir / f"cargo_target_{repo}"
    vendor_dir = tmp_dir / f"cargo_vendor_{repo}"
    shadow_ws = tmp_dir / f"cargo_ws_{repo}"
    shutil.rmtree(shadow_ws, ignore_errors=True)
    shutil.copytree(
        checkout_dir,
        shadow_ws,
        ignore=shutil.ignore_patterns(".git", ".anneal", "target"),
    )
    manifest = shadow_ws / "Cargo.toml"
    if manifest.is_file():
        m_txt = manifest.read_text(encoding="utf-8")
        if "[workspace]" not in m_txt:
            manifest.write_text(m_txt + "\n[workspace]\n", encoding="utf-8")

    ok_v, cfg_path, v_msg = _prepare_cargo_offline_vendor(shadow_ws, vendor_dir, store_dirs)
    if not ok_v:
        shutil.rmtree(shadow_ws, ignore_errors=True)
        return OracleResult(
            passed=False,
            oracle_kind="native_command",
            failure_kind="infra_error",
            summary=f"offline cargo vendor unavailable: {v_msg}",
            elapsed_s=round(time.monotonic() - t0, 3),
            infra_error=True,
        )
    env = _oracle_env(
        tmp_dir,
        {
            "CARGO_TARGET_DIR": str(target_dir.resolve()),
            "CARGO_INCREMENTAL": "0",
            "RUSTFLAGS": "-C debuginfo=0",
        },
    )
    extra_cfg = ["--config", str(cfg_path)] if cfg_path is not None else []
    try:
        for extra_args in feature_matrix:
            cmd = ["cargo", *extra_cfg, "test", "--offline", *extra_args]
            rc, out, err = _run_cmd(cmd, cwd=shadow_ws, env=env, timeout_s=60)
            if rc != 0:
                combined = out + "\n" + err
                fkind = "compile_or_syntax_error" if ("could not compile" in combined or "error[E" in combined) else "test_failure"
                suite = f"cargo test {' '.join(extra_args)}".strip()
                return OracleResult(
                    passed=False,
                    oracle_kind="native_command",
                    failure_kind=fkind,
                    summary=truncate_text(sanitize_text(f"{suite} failed: {combined.strip()[-260:]}"), 300),
                    elapsed_s=round(time.monotonic() - t0, 3),
                    failing_suite=suite,
                )
        return OracleResult(
            passed=True,
            oracle_kind="native_command",
            failure_kind=None,
            summary=f"all {len(feature_matrix)} native cargo test configuration(s) passed",
            elapsed_s=round(time.monotonic() - t0, 3),
        )
    finally:
        shutil.rmtree(shadow_ws, ignore_errors=True)
        if repo == "semver":
            shutil.rmtree(target_dir, ignore_errors=True)


def _oracle_cjson(checkout_dir: Path, tmp_dir: Path) -> OracleResult:
    """Compile and run all 19 upstream cJSON + cJSON_Utils Unity test suites."""
    t0 = time.monotonic()
    bin_dir = tmp_dir / "cjson_bin"
    shutil.rmtree(bin_dir, ignore_errors=True)
    bin_dir.mkdir(parents=True, exist_ok=True)
    env = _oracle_env(tmp_dir)

    core_suites = [
        "parse_number",
        "parse_string",
        "parse_object",
        "parse_array",
        "parse_value",
        "parse_hex4",
        "parse_with_opts",
        "print_object",
        "print_array",
        "print_number",
        "print_string",
        "print_value",
        "compare_tests",
        "minify_tests",
        "cjson_add",
        "misc_tests",
    ]
    utils_suites = [
        "json_patch_tests",
        "misc_utils_tests",
        "old_utils_tests",
    ]

    try:
        # Compile unity.o once
        unity_o = bin_dir / "unity.o"
        rc, _, err = _run_cmd(
            ["cc", "-O2", "-I.", "-Itests/unity/src", "-c", "tests/unity/src/unity.c", "-o", str(unity_o)],
            cwd=checkout_dir,
            env=env,
            timeout_s=20,
        )
        if rc != 0:
            return OracleResult(False, "native_command", "infra_error", f"unity.c compile failed: {err[-200:]}", round(time.monotonic() - t0, 3), infra_error=True)

        # Core suites (include cJSON.c directly via tests/common.h or link)
        for t in core_suites:
            exe = bin_dir / t
            rc, out, err = _run_cmd(
                ["cc", "-O2", "-I.", "-Itests/unity/src", str(unity_o), f"tests/{t}.c", "-lm", "-o", str(exe)],
                cwd=checkout_dir,
                env=env,
                timeout_s=20,
            )
            if rc != 0:
                return OracleResult(False, "native_command", "compile_or_syntax_error", truncate_text(f"cc failed on {t}: {err.strip()[-220:]}", 280), round(time.monotonic() - t0, 3), failing_suite=t)
            rc, out, err = _run_cmd([str(exe)], cwd=checkout_dir, env=env, timeout_s=15)
            if rc != 0:
                return OracleResult(False, "native_command", "test_failure", truncate_text(f"Unity suite {t} failed: {(out + err).strip()[-220:]}", 280), round(time.monotonic() - t0, 3), failing_suite=t)

        # Utils suites (cJSON.c + cJSON_Utils.c)
        for t in utils_suites:
            exe = bin_dir / t
            rc, out, err = _run_cmd(
                ["cc", "-O2", "-I.", "-Itests/unity/src", str(unity_o), "cJSON_Utils.c", f"tests/{t}.c", "-lm", "-o", str(exe)],
                cwd=checkout_dir,
                env=env,
                timeout_s=20,
            )
            if rc != 0:
                return OracleResult(False, "native_command", "compile_or_syntax_error", truncate_text(f"cc failed on {t}: {err.strip()[-220:]}", 280), round(time.monotonic() - t0, 3), failing_suite=t)
            run_cwd = (checkout_dir / "tests") if t == "json_patch_tests" else checkout_dir
            rc, out, err = _run_cmd([str(exe)], cwd=run_cwd, env=env, timeout_s=15)
            if rc != 0:
                return OracleResult(False, "native_command", "test_failure", truncate_text(f"Unity utils suite {t} failed: {(out + err).strip()[-220:]}", 280), round(time.monotonic() - t0, 3), failing_suite=t)

        return OracleResult(True, "native_command", None, f"all {len(core_suites) + len(utils_suites)} cJSON + cJSON_Utils Unity suites passed", round(time.monotonic() - t0, 3))
    finally:
        shutil.rmtree(bin_dir, ignore_errors=True)


def _oracle_lz4(checkout_dir: Path, tmp_dir: Path) -> OracleResult:
    """Compile and run lz4 upstream C tests + frametest -v -s1 -i3 + CLI -1 & -9 (HC) roundtrip."""
    t0 = time.monotonic()
    bin_dir = tmp_dir / "lz4_bin"
    shutil.rmtree(bin_dir, ignore_errors=True)
    bin_dir.mkdir(parents=True, exist_ok=True)
    env = _oracle_env(tmp_dir)
    lib_c = ["lib/lz4.c", "lib/lz4hc.c", "lib/lz4frame.c", "lib/xxhash.c"]

    try:
        # 1. Core decompress-partial & decompress-partial-usingDict & roundTripTest
        c_checks = [
            ("decompress-partial", ["lib/lz4.c", "tests/decompress-partial.c"], []),
            ("decompress-partial-usingDict", ["lib/lz4.c", "tests/decompress-partial-usingDict.c"], []),
            ("roundTripTest", ["lib/lz4.c", "lib/lz4hc.c", "lib/xxhash.c", "tests/roundTripTest.c"], ["-1", "README.md"]),
            ("frametest", [*lib_c, "tests/frametest.c"], ["-v", "-s1", "-i3"]),
        ]
        for name, srcs, run_args in c_checks:
            exe = bin_dir / name
            rc, _, err = _run_cmd(
                ["cc", "-O2", "-Ilib", "-Iprograms", *srcs, "-o", str(exe)],
                cwd=checkout_dir,
                env=env,
                timeout_s=30,
            )
            if rc != 0:
                return OracleResult(False, "native_command", "compile_or_syntax_error", truncate_text(f"lz4 {name} compile failed: {err.strip()[-220:]}", 280), round(time.monotonic() - t0, 3), failing_suite=name)
            rc, out, err = _run_cmd([str(exe), *run_args], cwd=checkout_dir, env=env, timeout_s=25)
            if rc != 0:
                return OracleResult(False, "native_command", "test_failure", truncate_text(f"lz4 {name} failed: {(out + err).strip()[-220:]}", 280), round(time.monotonic() - t0, 3), failing_suite=name)

        # 2. CLI roundtrip at -1 (fast) and -9 (HC high compression)
        prog_c = sorted(str(p.relative_to(checkout_dir)) for p in (checkout_dir / "programs").glob("*.c"))
        cli = bin_dir / "lz4"
        rc, _, err = _run_cmd(
            ["cc", "-O2", "-Ilib", "-Iprograms", *lib_c, "lib/lz4file.c", *prog_c, "-o", str(cli)],
            cwd=checkout_dir,
            env=env,
            timeout_s=30,
        )
        if rc != 0:
            return OracleResult(False, "native_command", "compile_or_syntax_error", truncate_text(f"lz4 cli compile failed: {err.strip()[-220:]}", 280), round(time.monotonic() - t0, 3), failing_suite="lz4_cli")

        sample = (checkout_dir / "README.md").read_bytes()
        for level in ("-1", "-9"):
            p_c = subprocess.run([str(cli), level, "-c"], cwd=checkout_dir, env=env, input=sample, capture_output=True, timeout=15)
            if p_c.returncode != 0 or not p_c.stdout:
                return OracleResult(False, "native_command", "test_failure", f"lz4 {level} compression failed", round(time.monotonic() - t0, 3), failing_suite=f"cli_{level}")
            p_d = subprocess.run([str(cli), "-d", "-c"], cwd=checkout_dir, env=env, input=p_c.stdout, capture_output=True, timeout=15)
            if p_d.returncode != 0 or p_d.stdout != sample:
                return OracleResult(False, "native_command", "test_failure", f"lz4 {level} roundtrip mismatch", round(time.monotonic() - t0, 3), failing_suite=f"cli_{level}")

        return OracleResult(True, "native_command", None, "lz4 decompress-partial + roundTripTest + frametest + CLI(-1,-9) passed", round(time.monotonic() - t0, 3))
    finally:
        shutil.rmtree(bin_dir, ignore_errors=True)


def _oracle_xxhash(checkout_dir: Path, tmp_dir: Path) -> OracleResult:
    """Compile xxhsum + verify empty vectors and nonempty checksum round trips + collisionsTest."""
    t0 = time.monotonic()
    bin_dir = tmp_dir / "xxhash_bin"
    shutil.rmtree(bin_dir, ignore_errors=True)
    bin_dir.mkdir(parents=True, exist_ok=True)
    env = _oracle_env(tmp_dir)
    try:
        cli = bin_dir / "xxhsum"
        rc, _, err = _run_cmd(
            [
                "cc", "-O2", "-I.",
                "xxhash.c", "cli/xxhsum.c", "cli/xsum_os_specific.c",
                "cli/xsum_output.c", "cli/xsum_sanity_check.c", "cli/xsum_bench.c",
                "-o", str(cli),
            ],
            cwd=checkout_dir,
            env=env,
            timeout_s=25,
        )
        if rc != 0:
            return OracleResult(False, "native_command", "compile_or_syntax_error", truncate_text(f"xxhsum compile failed: {err.strip()[-220:]}", 280), round(time.monotonic() - t0, 3), failing_suite="xxhsum_compile")

        # Empty vectors across all 4 hash families: XXH32(-H0), XXH64(-H1), XXH128(-H2), XXH3_64(-H3)
        empty_checks = [
            ("-H0", "02cc5d05"),
            ("-H1", "ef46db3751d8e999"),
            ("-H2", "99aa06d3014798d86001c324468d497f"),
            ("-H3", "2d06800538d394c2"),
        ]
        for flag, expected in empty_checks:
            rc, out, err = _run_cmd([str(cli), flag], cwd=checkout_dir, env=env, timeout_s=10, stdin_bytes=b"")
            if rc != 0 or expected not in out:
                return OracleResult(False, "native_command", "test_failure", f"xxhsum {flag} empty mismatch: got {out.strip()!r}", round(time.monotonic() - t0, 3), failing_suite=f"empty_{flag}")

        # Verify that xxhsum accepts its own checksums for a nonempty file.
        for flag in ("-H0", "-H1", "-H2", "-H3"):
            p = subprocess.run([str(cli), flag, "README.md"], cwd=checkout_dir, env=env, capture_output=True, timeout=10)
            if p.returncode != 0:
                return OracleResult(False, "native_command", "test_failure", f"xxhsum {flag} README.md failed", round(time.monotonic() - t0, 3), failing_suite=f"readme_{flag}")
            ck = subprocess.run([str(cli), "-c"], cwd=checkout_dir, env=env, input=p.stdout, capture_output=True, timeout=10)
            if ck.returncode != 0:
                return OracleResult(False, "native_command", "test_failure", f"xxhsum -c {flag} failed", round(time.monotonic() - t0, 3), failing_suite=f"check_{flag}")

        coll = bin_dir / "collisionsTest"
        pool_o = bin_dir / "pool.o"
        thr_o = bin_dir / "threading.o"
        dum_o = bin_dir / "dummy.o"
        main_o = bin_dir / "main.o"
        sort_o = bin_dir / "sort.o"
        c_objs = [
            ("tests/collisions/pool.c", pool_o),
            ("tests/collisions/threading.c", thr_o),
            ("tests/collisions/allcodecs/dummy.c", dum_o),
            ("tests/collisions/main.c", main_o),
        ]
        for src_c, obj_p in c_objs:
            rc, _, err = _run_cmd(
                ["cc", "-O2", "-std=c11", "-I.", "-Itests/collisions", "-Itests/collisions/allcodecs", "-c", src_c, "-o", str(obj_p)],
                cwd=checkout_dir, env=env, timeout_s=20,
            )
            if rc != 0:
                return OracleResult(False, "native_command", "compile_or_syntax_error", truncate_text(f"collisions {src_c} compile failed: {err.strip()[-200:]}", 280), round(time.monotonic() - t0, 3), failing_suite="collisions_compile")
        rc, _, err = _run_cmd(
            ["c++", "-O2", "-std=c++11", "-I.", "-Itests/collisions", "-c", "tests/collisions/sort.cc", "-o", str(sort_o)],
            cwd=checkout_dir, env=env, timeout_s=20,
        )
        if rc != 0:
            return OracleResult(False, "native_command", "compile_or_syntax_error", truncate_text(f"collisions sort.cc compile failed: {err.strip()[-200:]}", 280), round(time.monotonic() - t0, 3), failing_suite="collisions_compile")
        rc, _, err = _run_cmd(
            ["c++", "-O2", str(main_o), str(pool_o), str(thr_o), str(dum_o), str(sort_o), "-lpthread", "-o", str(coll)],
            cwd=checkout_dir, env=env, timeout_s=20,
        )
        if rc != 0:
            return OracleResult(False, "native_command", "compile_or_syntax_error", truncate_text(f"collisions link failed: {err.strip()[-200:]}", 280), round(time.monotonic() - t0, 3), failing_suite="collisions_link")
        rc, out, err = _run_cmd([str(coll), "--nbh=100000"], cwd=checkout_dir, env=env, timeout_s=20)
        if rc != 0:
            return OracleResult(False, "native_command", "test_failure", truncate_text(f"collisionsTest failed: {(out + err).strip()[-220:]}", 280), round(time.monotonic() - t0, 3), failing_suite="collisionsTest")

        # Invoke built-in upstream XSUM_sanityCheck() (tests XXH32/64/XXH3_64/XXH3_128 streaming + seeded vectors!)
        rc_s, out_s, err_s = _run_cmd([str(cli), "-b1", "-i0"], cwd=checkout_dir, env=env, timeout_s=15)
        if rc_s != 0:
            return OracleResult(False, "native_command", "test_failure", truncate_text(f"xxhsum -b1 -i0 (XSUM_sanityCheck) failed: {(out_s + err_s).strip()[-220:]}", 280), round(time.monotonic() - t0, 3), failing_suite="XSUM_sanityCheck")

        return OracleResult(True, "native_command", None, "xxhsum (-H0/-H1/-H2/-H3) + XSUM_sanityCheck + collisionsTest passed", round(time.monotonic() - t0, 3))
    finally:
        shutil.rmtree(bin_dir, ignore_errors=True)


def _oracle_inih(checkout_dir: Path, tmp_dir: Path) -> OracleResult:
    """Run 7 upstream C golden flag baselines + C++ INIReader golden tests."""
    t0 = time.monotonic()
    bin_dir = tmp_dir / "inih_bin"
    shutil.rmtree(bin_dir, ignore_errors=True)
    bin_dir.mkdir(parents=True, exist_ok=True)
    env = _oracle_env(tmp_dir)
    try:
        c_cases = [
            ("unittest_multi", "tests/unittest.c", [], "tests/baseline_multi.txt"),
            ("unittest_single", "tests/unittest.c", ["-DINI_ALLOW_MULTILINE=0"], "tests/baseline_single.txt"),
            ("unittest_string", "tests/unittest_string.c", ["-DINI_MAX_LINE=20"], "tests/baseline_string.txt"),
            ("unittest_stop", "tests/unittest.c", ["-DINI_STOP_ON_FIRST_ERROR=1"], "tests/baseline_stop_on_first_error.txt"),
            ("unittest_lineno", "tests/unittest.c", ["-DINI_HANDLER_LINENO=1"], "tests/baseline_handler_lineno.txt"),
            ("unittest_heap", "tests/unittest.c", ["-DINI_USE_STACK=0"], "tests/baseline_heap.txt"),
            ("unittest_noval", "tests/unittest.c", ["-DINI_ALLOW_NO_VALUE=1"], "tests/baseline_allow_no_value.txt"),
        ]
        for name, src, flags, baseline_rel in c_cases:
            baseline_p = checkout_dir / baseline_rel
            if not baseline_p.is_file():
                continue
            exe = bin_dir / name
            rc, _, err = _run_cmd(["cc", "-O2", "-I.", *flags, "ini.c", src, "-o", str(exe)], cwd=checkout_dir, env=env, timeout_s=15)
            if rc != 0:
                return OracleResult(False, "native_command", "compile_or_syntax_error", truncate_text(f"inih {name} compile failed: {err.strip()[-200:]}", 280), round(time.monotonic() - t0, 3), failing_suite=name)
            rc, out, err = _run_cmd([str(exe)], cwd=checkout_dir / "tests", env=env, timeout_s=10)
            expected = baseline_p.read_text(encoding="utf-8")
            if rc != 0 or out != expected:
                return OracleResult(False, "native_command", "test_failure", f"inih {name} golden mismatch (rc={rc})", round(time.monotonic() - t0, 3), failing_suite=name)

        # C++ INIReader wrapper golden tests
        cpp_cases = [
            ("cpp_example", "examples/INIReaderExample.cpp", "examples/cpptest.txt"),
            ("cpp_errors", "examples/INIReaderExampleErrors.cpp", "examples/cpptesterrors.txt"),
        ]
        for name, src, baseline_rel in cpp_cases:
            baseline_p = checkout_dir / baseline_rel
            if not baseline_p.is_file():
                continue
            exe = bin_dir / name
            rc, _, err = _run_cmd(
                ["c++", "-O2", "-I.", "-Icpp", "ini.c", "cpp/INIReader.cpp", src, "-o", str(exe)],
                cwd=checkout_dir, env=env, timeout_s=15,
            )
            if rc != 0:
                return OracleResult(False, "native_command", "compile_or_syntax_error", truncate_text(f"inih {name} c++ compile failed: {err.strip()[-200:]}", 280), round(time.monotonic() - t0, 3), failing_suite=name)
            rc, out, err = _run_cmd([str(exe)], cwd=checkout_dir / "examples", env=env, timeout_s=10)
            expected = baseline_p.read_text(encoding="utf-8")
            if rc != 0 or out != expected:
                return OracleResult(False, "native_command", "test_failure", f"inih {name} golden mismatch (rc={rc})", round(time.monotonic() - t0, 3), failing_suite=name)

        return OracleResult(True, "native_command", None, "all inih C flag baselines + C++ INIReader golden tests passed", round(time.monotonic() - t0, 3))
    finally:
        shutil.rmtree(bin_dir, ignore_errors=True)


def _oracle_jsmn(checkout_dir: Path, tmp_dir: Path) -> OracleResult:
    t0 = time.monotonic()
    bin_dir = tmp_dir / "jsmn_bin"
    shutil.rmtree(bin_dir, ignore_errors=True)
    bin_dir.mkdir(parents=True, exist_ok=True)
    env = _oracle_env(tmp_dir)
    try:
        modes = [
            ("default", []),
            ("strict", ["-DJSMN_STRICT"]),
            ("parent_links", ["-DJSMN_PARENT_LINKS"]),
            ("strict_parent", ["-DJSMN_STRICT", "-DJSMN_PARENT_LINKS"]),
        ]
        for name, flags in modes:
            exe = bin_dir / f"jsmn_{name}"
            rc, _, err = _run_cmd(["cc", "-O2", "-I.", *flags, "test/tests.c", "-o", str(exe)], cwd=checkout_dir, env=env, timeout_s=15)
            if rc != 0:
                return OracleResult(False, "native_command", "compile_or_syntax_error", truncate_text(f"jsmn {name} compile failed: {err.strip()[-200:]}", 280), round(time.monotonic() - t0, 3), failing_suite=name)
            rc, out, err = _run_cmd([str(exe)], cwd=checkout_dir, env=env, timeout_s=10)
            if rc != 0 or "FAILED: 0" not in (out + err):
                return OracleResult(False, "native_command", "test_failure", truncate_text(f"jsmn {name} failed: {(out + err).strip()[-200:]}", 280), round(time.monotonic() - t0, 3), failing_suite=name)
        return OracleResult(True, "native_command", None, "all 4 jsmn compile/test flag modes passed", round(time.monotonic() - t0, 3))
    finally:
        shutil.rmtree(bin_dir, ignore_errors=True)


def _oracle_sds(checkout_dir: Path, tmp_dir: Path) -> OracleResult:
    t0 = time.monotonic()
    bin_dir = tmp_dir / "sds_bin"
    shutil.rmtree(bin_dir, ignore_errors=True)
    bin_dir.mkdir(parents=True, exist_ok=True)
    env = _oracle_env(tmp_dir)
    try:
        exe = bin_dir / "sds_test"
        rc, _, err = _run_cmd(["cc", "-O2", "-DSDS_TEST_MAIN", "-I.", "sds.c", "-o", str(exe)], cwd=checkout_dir, env=env, timeout_s=15)
        if rc != 0:
            return OracleResult(False, "native_command", "compile_or_syntax_error", truncate_text(f"sds compile failed: {err.strip()[-200:]}", 280), round(time.monotonic() - t0, 3), failing_suite="sds_compile")
        rc, out, err = _run_cmd([str(exe)], cwd=checkout_dir, env=env, timeout_s=15)
        if rc != 0 or ": FAILED" in (out + err):
            return OracleResult(False, "native_command", "test_failure", truncate_text(f"sds_test failed: {(out + err).strip()[-220:]}", 280), round(time.monotonic() - t0, 3), failing_suite="sds_test")
        return OracleResult(True, "native_command", None, "sds 44-case SDS_TEST_MAIN suite passed", round(time.monotonic() - t0, 3))
    finally:
        shutil.rmtree(bin_dir, ignore_errors=True)


def _oracle_tomli(checkout_dir: Path, tmp_dir: Path) -> OracleResult:
    """Run upstream tomli test_error, test_misc, AND full test_data (900+ toml-test fixtures)."""
    t0 = time.monotonic()
    env = _oracle_env(tmp_dir, {"PYTHONPATH": str((checkout_dir / "src").resolve())})
    script = """
import sys, unittest
sys.path.insert(0, "src")
loader = unittest.defaultTestLoader
suite = loader.loadTestsFromNames(["tests.test_error", "tests.test_misc", "tests.test_data"])
res = unittest.TextTestRunner(verbosity=0, failfast=True).run(suite)
sys.exit(0 if res.wasSuccessful() else 1)
"""
    rc, out, err = _run_cmd([sys.executable, "-B", "-c", script], cwd=checkout_dir, env=env, timeout_s=30)
    if rc != 0:
        combined = out + "\n" + err
        fkind = "compile_or_syntax_error" if "SyntaxError" in combined else "test_failure"
        return OracleResult(False, "native_command", fkind, truncate_text(f"tomli full suite failed: {combined.strip()[-240:]}", 280), round(time.monotonic() - t0, 3), failing_suite="tomli_full_unittest")
    return OracleResult(True, "native_command", None, "tomli test_error + test_misc + test_data passed", round(time.monotonic() - t0, 3))


def _oracle_jmespath(checkout_dir: Path, tmp_dir: Path) -> OracleResult:
    """Run jmespath 5 unittest modules PLUS official tests/compliance/*.json compliance suite."""
    t0 = time.monotonic()
    env = _oracle_env(tmp_dir, {"PYTHONPATH": str(checkout_dir.resolve())})
    script = """
import glob, json, os, sys, unittest
sys.path.insert(0, ".")
import jmespath
from jmespath.exceptions import JMESPathError

loader = unittest.defaultTestLoader
suite = loader.loadTestsFromNames([
    "tests.test_lexer", "tests.test_parser", "tests.test_functions",
    "tests.test_custom_functions", "tests.test_search",
])
res = unittest.TextTestRunner(verbosity=0, failfast=True).run(suite)
if not res.wasSuccessful():
    sys.exit(1)

# Run official upstream tests/compliance/*.json (excluding benchmarks.json)
for path in sorted(glob.glob("tests/compliance/*.json")):
    if os.path.basename(path) == "benchmarks.json":
        continue
    with open(path, "r", encoding="utf-8") as fh:
        groups = json.load(fh)
    for group in groups:
        given = group["given"]
        for case in group["cases"]:
            expr = case["expression"]
            if "error" in case:
                try:
                    jmespath.search(expr, given)
                except (JMESPathError, ValueError):
                    continue
                print(f"COMPLIANCE FAIL ({path}): expected error for {expr!r}", file=sys.stderr)
                sys.exit(1)
            else:
                actual = jmespath.search(expr, given)
                if actual != case["result"]:
                    print(f"COMPLIANCE FAIL ({path}): {expr!r} -> {actual!r} != {case['result']!r}", file=sys.stderr)
                    sys.exit(1)
sys.exit(0)
"""
    rc, out, err = _run_cmd([sys.executable, "-B", "-c", script], cwd=checkout_dir, env=env, timeout_s=30)
    if rc != 0:
        combined = out + "\n" + err
        fkind = "compile_or_syntax_error" if "SyntaxError" in combined else "test_failure"
        suite = "tests/compliance/*.json" if "COMPLIANCE FAIL" in combined else "jmespath_unittest"
        return OracleResult(False, "native_command", fkind, truncate_text(f"{suite} failed: {combined.strip()[-240:]}", 280), round(time.monotonic() - t0, 3), failing_suite=suite)
    return OracleResult(True, "native_command", None, "jmespath 5 unittest modules + official compliance JSON suite passed", round(time.monotonic() - t0, 3))


def _oracle_bottle(checkout_dir: Path, tmp_dir: Path) -> OracleResult:
    t0 = time.monotonic()
    env = _oracle_env(tmp_dir, {"PYTHONPATH": str(checkout_dir.resolve())})
    script = """
import sys, unittest
sys.path.insert(0, ".")
suite = unittest.defaultTestLoader.discover(start_dir="test", pattern="test_*.py", top_level_dir=".")
res = unittest.TextTestRunner(verbosity=0, failfast=True).run(suite)
sys.exit(0 if res.wasSuccessful() else 1)
"""
    rc, out, err = _run_cmd([sys.executable, "-B", "-c", script], cwd=checkout_dir, env=env, timeout_s=30)
    if rc != 0:
        combined = out + "\n" + err
        fkind = "compile_or_syntax_error" if "SyntaxError" in combined else "test_failure"
        return OracleResult(False, "native_command", fkind, truncate_text(f"bottle unittest failed: {combined.strip()[-240:]}", 280), round(time.monotonic() - t0, 3), failing_suite="bottle_unittest")
    return OracleResult(True, "native_command", None, "bottle 359-case unittest suite passed", round(time.monotonic() - t0, 3))


def _oracle_node_test(repo: str, checkout_dir: Path, tmp_dir: Path) -> OracleResult:
    t0 = time.monotonic()
    env = _oracle_env(tmp_dir)
    rc, out, err = _run_cmd(["node", "--test", "test.js"], cwd=checkout_dir, env=env, timeout_s=20)
    if rc != 0:
        combined = out + "\n" + err
        fkind = "compile_or_syntax_error" if "SyntaxError" in combined else "test_failure"
        return OracleResult(False, "native_command", fkind, truncate_text(f"{repo} node --test failed: {combined.strip()[-240:]}", 280), round(time.monotonic() - t0, 3), failing_suite="node_test")
    return OracleResult(True, "native_command", None, f"{repo} native node --test passed", round(time.monotonic() - t0, 3))


def run_independent_oracle(
    repo: str,
    checkout_dir: Path,
    *,
    anneal_bin: Path,
    tmp_dir: Path,
    store_dirs: list[Path],
    clean_store_dir: Path,
) -> OracleResult:
    """Run the independent native (or full+clean-store for locked workspaces) oracle."""
    started = time.monotonic()
    try:
        return _dispatch_oracle(repo, checkout_dir.resolve(), anneal_bin, tmp_dir.resolve(),
                                store_dirs, clean_store_dir.resolve())
    except subprocess.TimeoutExpired as exc:
        # A stalled command provides no evidence that a test rejected the edit.
        return OracleResult(False, "native_command", "infra_error",
                            f"{repo} native command timed out after {exc.timeout}s",
                            round(time.monotonic() - started, 3), infra_error=True)


def _dispatch_oracle(
    repo: str, checkout_dir: Path, anneal_bin: Path, tmp_dir: Path,
    store_dirs: list[Path], clean_store_dir: Path,
) -> OracleResult:
    if repo == "rust-shlex":
        return _oracle_rust_cargo(repo, checkout_dir, tmp_dir, store_dirs, [[]])
    if repo == "rust-fnv":
        return _oracle_rust_cargo(repo, checkout_dir, tmp_dir, store_dirs, [[]])
    if repo == "semver":
        return _oracle_rust_cargo(
            repo,
            checkout_dir,
            tmp_dir,
            store_dirs,
            [[], ["--features", "serde"], ["--no-default-features", "--features", "serde"]],
        )
    if repo == "cjson":
        return _oracle_cjson(checkout_dir, tmp_dir)
    if repo == "lz4":
        return _oracle_lz4(checkout_dir, tmp_dir)
    if repo == "xxhash":
        return _oracle_xxhash(checkout_dir, tmp_dir)
    if repo == "inih":
        return _oracle_inih(checkout_dir, tmp_dir)
    if repo == "jsmn":
        return _oracle_jsmn(checkout_dir, tmp_dir)
    if repo == "sds":
        return _oracle_sds(checkout_dir, tmp_dir)
    if repo == "tomli":
        return _oracle_tomli(checkout_dir, tmp_dir)
    if repo == "jmespath":
        return _oracle_jmespath(checkout_dir, tmp_dir)
    if repo == "bottle":
        return _oracle_bottle(checkout_dir, tmp_dir)
    if repo in ("trough", "zwitch"):
        return _oracle_node_test(repo, checkout_dir, tmp_dir)

    # Locked external-dependency workspaces (click, unified, remark):
    # Independently verify with `anneal verify --full --json` against an isolated store
    # (honestly labeled `anneal_full_and_clean_store` rather than claiming host-native).
    t0 = time.monotonic()
    rc, doc, dt, err = run_anneal_json(
        anneal_bin,
        checkout_dir,
        ["verify", "--full", "--json"],
        store_dir=clean_store_dir,
        tmp_dir=tmp_dir,
        timeout_s=180,
    )
    if doc.get("infra_timeout") or doc.get("non_json_output") or doc.get("json_decode_error"):
        return OracleResult(
            passed=False,
            oracle_kind="anneal_full_and_clean_store",
            failure_kind="infra_error",
            summary=truncate_text(f"full oracle infra error: {err[-200:]}", 280),
            elapsed_s=round(time.monotonic() - t0, 3),
            infra_error=True,
        )
    passed = rc == 0 and doc.get("ok") is True and doc.get("complete") is True
    fkind = None
    if not passed:
        failed_codes = [a.get("code") for a in (doc.get("actions") or []) if isinstance(a, dict) and a.get("code") != "ok"]
        if "test_failed" in failed_codes:
            fkind = "test_failure"
        elif "action_failed" in failed_codes:
            fkind = "build_failure"
        else:
            fkind = "test_failure"
    return OracleResult(
        passed=passed,
        oracle_kind="anneal_full_and_clean_store",
        failure_kind=fkind,
        summary="full+clean-store verify passed" if passed else f"full+clean-store verify failed (rc={rc})",
        elapsed_s=round(time.monotonic() - t0, 3),
    )
