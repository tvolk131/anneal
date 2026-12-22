#!/usr/bin/env python3
"""Comparable repeated offline workflows for execution-strategy benchmarking.

All workflows here run 100% offline using pinned local toolchains (Nix `python3`,
`node`, `cc`, `ar`) and clean up their temporary directories immediately after
each trial.

Workflows:
1. `api-client`: Derived directly from `examples/api-client` (Python schema ->
   Node codegen -> Node `--test`), measuring cold latency, warm cache-hit
   latency, and generated-artifact digest stability across `native`,
   `native-normalized`, and supported Anneal execution strategies.
2. `c-repro`: Self-contained offline C compilation (`__DATE__`/`__TIME__`) +
   `ar rcs` static archive + linked CLI + Python build-metadata check + explicit
   uncooperative wall-clock probe. Measures both cold/warm timing overhead AND
   empirical byte-level reproducibility across ambient host timezone/locale and
   wall-clock second boundaries.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import tempfile
import time
from pathlib import Path
from typing import Any

from preflight import (
    NORMALIZED_ENV,
    POLICY_NAME_FOR_STRATEGY,
    anneal_policy_prefix,
    clean_anneal_env,
    dir_size_bytes,
    host_loadavg,
    sanitize_obj,
    sanitize_text,
    sha256_file,
)

OFFLINE_WORKFLOWS = ("api-client", "c-repro")

AMBIENT_ENV_A = {
    "TZ": "America/Chicago",
    "LC_ALL": "en_US.UTF-8",
    "LANG": "en_US.UTF-8",
}

AMBIENT_ENV_B = {
    "TZ": "Asia/Tokyo",
    "LC_ALL": "C",
    "LANG": "C",
}


def _init_deterministic_git_repo(repo_dir: Path) -> None:
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith("GIT_")
    }
    env.update(
        {
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_AUTHOR_NAME": "Anneal Bench",
            "GIT_AUTHOR_EMAIL": "bench@anneal.invalid",
            "GIT_COMMITTER_NAME": "Anneal Bench",
            "GIT_COMMITTER_EMAIL": "bench@anneal.invalid",
            "GIT_AUTHOR_DATE": "2000-01-01T00:00:00Z",
            "GIT_COMMITTER_DATE": "2000-01-01T00:00:00Z",
        }
    )
    subprocess.run(
        ["git", "init", "-q", "-b", "main"],
        cwd=repo_dir,
        env=env,
        check=True,
    )
    subprocess.run(["git", "add", "-A"], cwd=repo_dir, env=env, check=True)
    subprocess.run(
        ["git", "commit", "-q", "-m", "initial fixture"],
        cwd=repo_dir,
        env=env,
        check=True,
    )


def _native_env(
    *,
    normalized: bool,
    ambient_env: dict[str, str] | None = None,
    tmpdir: Path | None = None,
) -> dict[str, str]:
    env = {
        k: v
        for k, v in os.environ.items()
        if k not in ("SOURCE_DATE_EPOCH", "TZ", "LC_ALL", "LANG", "ZERO_AR_DATE")
        and not k.startswith("ANNEAL_")
    }
    if tmpdir is not None:
        env["TMPDIR"] = str(tmpdir)
    if ambient_env:
        env.update(ambient_env)
    if normalized:
        env.update(NORMALIZED_ENV)
    return env


def _stage_api_client_workspace(repo_root: Path, dest: Path) -> None:
    src = repo_root / "examples" / "api-client"
    shutil.copytree(
        src,
        dest,
        ignore=shutil.ignore_patterns(".anneal", "client", "item.json", "__pycache__"),
    )
    # Match scripts/comparison: mark web:app test deterministic so warm_noop
    # exercises full local cache reuse cleanly.
    web_build = dest / "web" / "BUILD.anneal"
    web_build.write_text(
        'npm_workspace(\n'
        '    name = "app",\n'
        '    data = {"//codegen:client": "client"},\n'
        '    scripts = {"test": {"kind": "test", "deterministic": True}},\n'
        ')\n',
        encoding="utf-8",
    )
    _init_deterministic_git_repo(dest)


def _stage_c_repro_workspace(dest: Path) -> None:
    dest.mkdir(parents=True, exist_ok=True)
    (dest / ".gitignore").write_text(".anneal/\n", encoding="utf-8")
    (dest / "anneal.toml").write_text("# Offline C + archive reproducibility fixture\n", encoding="utf-8")
    (dest / "libmath.h").write_text(
        "#ifndef LIBMATH_H\n"
        "#define LIBMATH_H\n"
        "int add_pair(int a, int b);\n"
        "const char *build_stamp(void);\n"
        "#endif\n",
        encoding="utf-8",
    )
    (dest / "libmath.c").write_text(
        '#include "libmath.h"\n'
        "int add_pair(int a, int b) { return a + b; }\n"
        'const char *build_stamp(void) { return __DATE__ " " __TIME__; }\n',
        encoding="utf-8",
    )
    (dest / "main.c").write_text(
        "#include <stdio.h>\n"
        '#include "libmath.h"\n'
        "int main(void) {\n"
        '    printf("sum=%d stamp=%s\\n", add_pair(19, 23), build_stamp());\n'
        "    return 0;\n"
        "}\n",
        encoding="utf-8",
    )
    (dest / "emit_meta.py").write_text(
        "import json, os, sys, time\n"
        "from pathlib import Path\n"
        "sde = os.environ.get('SOURCE_DATE_EPOCH')\n"
        "epoch = int(sde) if sde and sde.isdigit() else int(time.time())\n"
        "formatted = time.strftime('%Y-%m-%dT%H:%M:%S%z', time.localtime(epoch))\n"
        "payload = {\n"
        "    'source_date_epoch': sde,\n"
        "    'effective_epoch': epoch,\n"
        "    'formatted_time': formatted,\n"
        "    'tz': os.environ.get('TZ'),\n"
        "    'lc_all': os.environ.get('LC_ALL'),\n"
        "    'lang': os.environ.get('LANG'),\n"
        "    'zero_ar_date': os.environ.get('ZERO_AR_DATE'),\n"
        "}\n"
        "Path(sys.argv[1]).write_text(json.dumps(payload, sort_keys=True) + '\\n', encoding='utf-8')\n",
        encoding="utf-8",
    )
    (dest / "emit_uncoop.py").write_text(
        "import sys, time\n"
        "from pathlib import Path\n"
        "Path(sys.argv[1]).write_text(f'{time.time_ns()}\\n', encoding='utf-8')\n",
        encoding="utf-8",
    )
    (dest / "BUILD.anneal").write_text(
        'genrule(\n'
        '    name = "math_obj",\n'
        '    srcs = ["libmath.c", "libmath.h"],\n'
        '    outs = ["libmath.o"],\n'
        '    toolchains = ["rust", "posix-runtime"],\n'
        '    cmd = "cc -O2 -c libmath.c -o libmath.o",\n'
        '    deterministic = True,\n'
        ')\n\n'
        'genrule(\n'
        '    name = "math_archive",\n'
        '    srcs = [],\n'
        '    deps = {"//:math_obj": "libmath.o"},\n'
        '    outs = ["libmath.a"],\n'
        '    toolchains = ["rust", "posix-runtime"],\n'
        '    cmd = "ar rcs libmath.a libmath.o",\n'
        '    deterministic = True,\n'
        ')\n\n'
        'genrule(\n'
        '    name = "repro_cli",\n'
        '    srcs = ["main.c", "libmath.h"],\n'
        '    deps = {"//:math_archive": "libmath.a"},\n'
        '    outs = ["repro_cli"],\n'
        '    toolchains = ["rust", "posix-runtime"],\n'
        '    cmd = "cc -O2 main.c libmath.a -o repro_cli",\n'
        '    deterministic = True,\n'
        ')\n\n'
        'genrule(\n'
        '    name = "build_meta",\n'
        '    srcs = ["emit_meta.py"],\n'
        '    outs = ["build_meta.json"],\n'
        '    toolchains = ["python", "posix-runtime"],\n'
        '    cmd = "python3 emit_meta.py build_meta.json",\n'
        '    deterministic = True,\n'
        ')\n\n'
        'command_test(\n'
        '    name = "repro_test",\n'
        '    srcs = [],\n'
        '    deps = {\n'
        '        "//:repro_cli": "bin/repro_cli",\n'
        '        "//:build_meta": "build_meta.json",\n'
        '    },\n'
        '    toolchains = ["python", "posix-runtime"],\n'
        '    cmd = """set -u\n'
        'cp bin/repro_cli "$TMPDIR/repro_cli" && chmod 755 "$TMPDIR/repro_cli"\n'
        'OUT=$("$TMPDIR/repro_cli")\n'
        'echo "TAP version 13"\n'
        'echo "1..2"\n'
        'FAIL=0\n'
        'case "$OUT" in\n'
        '  sum=42*) echo "ok 1 - repro_cli_sum" ;;\n'
        '  *) echo "not ok 1 - repro_cli_sum ($OUT)"; FAIL=1 ;;\n'
        'esac\n'
        'if python3 -c "import json; d=json.load(open(\'build_meta.json\')); assert isinstance(d[\'effective_epoch\'], int)"; then\n'
        '  echo "ok 2 - build_meta_json"\n'
        'else\n'
        '  echo "not ok 2 - build_meta_json"; FAIL=1\n'
        'fi\n'
        'exit "$FAIL"\n'
        '""",\n'
        '    deterministic = True,\n'
        ')\n',
        encoding="utf-8",
    )
    _init_deterministic_git_repo(dest)


def _run_api_client_native(
    ws: Path, *, normalized: bool, ambient_env: dict[str, str], tmpdir: Path
) -> dict[str, Any]:
    env = _native_env(normalized=normalized, ambient_env=ambient_env, tmpdir=tmpdir)
    t0 = time.monotonic()
    p1 = subprocess.run(
        ["python3", "schema.py"],
        cwd=ws / "api",
        env=env,
        capture_output=True,
        text=True,
        timeout=60,
    )
    if p1.returncode != 0:
        return {
            "ok": False,
            "exit_code": p1.returncode,
            "wall_ms": round((time.monotonic() - t0) * 1000, 1),
            "error": (p1.stderr or p1.stdout)[-400:],
            "output_digests": {},
        }
    shutil.copy2(ws / "api" / "item.json", ws / "codegen" / "item.json")
    p2 = subprocess.run(
        ["node", "generate.mjs"],
        cwd=ws / "codegen",
        env=env,
        capture_output=True,
        text=True,
        timeout=60,
    )
    if p2.returncode != 0:
        return {
            "ok": False,
            "exit_code": p2.returncode,
            "wall_ms": round((time.monotonic() - t0) * 1000, 1),
            "error": (p2.stderr or p2.stdout)[-400:],
            "output_digests": {},
        }
    web_client = ws / "web" / "client"
    if web_client.exists():
        shutil.rmtree(web_client)
    shutil.copytree(ws / "codegen" / "client", web_client)
    p3 = subprocess.run(
        ["node", "--test", "item.test.mjs"],
        cwd=ws / "web",
        env=env,
        capture_output=True,
        text=True,
        timeout=60,
    )
    wall_ms = round((time.monotonic() - t0) * 1000, 1)
    digests = {
        "item.json": sha256_file(ws / "api" / "item.json"),
        "client/item.mjs": sha256_file(ws / "web" / "client" / "item.mjs"),
    }
    return {
        "ok": p3.returncode == 0,
        "exit_code": p3.returncode,
        "wall_ms": wall_ms,
        "executed": 3,
        "local_hits": 0,
        "output_digests": digests,
        **({"error": (p3.stderr or p3.stdout)[-400:]} if p3.returncode != 0 else {}),
    }


def _run_c_repro_native(
    ws: Path,
    *,
    normalized: bool,
    ambient_env: dict[str, str],
    tmpdir: Path,
    include_uncoop: bool = False,
) -> dict[str, Any]:
    env = _native_env(normalized=normalized, ambient_env=ambient_env, tmpdir=tmpdir)
    build_dir = tmpdir / "c-repro-native-out"
    build_dir.mkdir(parents=True, exist_ok=True)
    t0 = time.monotonic()

    steps = [
        (["cc", "-O2", "-c", str(ws / "libmath.c"), "-o", "libmath.o"], build_dir),
        (["ar", "rcs", "libmath.a", "libmath.o"], build_dir),
        (
            [
                "cc",
                "-O2",
                f"-I{ws}",
                str(ws / "main.c"),
                "libmath.a",
                "-o",
                "repro_cli",
            ],
            build_dir,
        ),
        (["python3", str(ws / "emit_meta.py"), "build_meta.json"], build_dir),
    ]
    for argv, cwd in steps:
        proc = subprocess.run(
            argv, cwd=cwd, env=env, capture_output=True, text=True, timeout=60
        )
        if proc.returncode != 0:
            return {
                "ok": False,
                "exit_code": proc.returncode,
                "wall_ms": round((time.monotonic() - t0) * 1000, 1),
                "error": (proc.stderr or proc.stdout)[-400:],
                "output_digests": {},
            }

    run_cli = subprocess.run(
        [str(build_dir / "repro_cli")],
        cwd=build_dir,
        env=env,
        capture_output=True,
        text=True,
        timeout=30,
    )
    ok = run_cli.returncode == 0 and run_cli.stdout.startswith("sum=42 ")
    wall_ms = round((time.monotonic() - t0) * 1000, 1)
    digests = {
        "libmath.o": sha256_file(build_dir / "libmath.o"),
        "libmath.a": sha256_file(build_dir / "libmath.a"),
        "repro_cli": sha256_file(build_dir / "repro_cli"),
        "build_meta.json": sha256_file(build_dir / "build_meta.json"),
    }
    meta_payload = json.loads(
        (build_dir / "build_meta.json").read_text(encoding="utf-8")
    )
    if include_uncoop:
        subprocess.run(
            ["python3", str(ws / "emit_uncoop.py"), "clock_raw.txt"],
            cwd=build_dir,
            env=env,
            check=True,
            timeout=30,
        )
        digests["clock_raw.txt"] = sha256_file(build_dir / "clock_raw.txt")

    return {
        "ok": ok,
        "exit_code": 0 if ok else (run_cli.returncode or 1),
        "wall_ms": wall_ms,
        "executed": 5,
        "local_hits": 0,
        "output_digests": digests,
        "build_meta": meta_payload,
    }


def _extract_verify_digests(verify_json: dict[str, Any]) -> dict[str, str]:
    digests: dict[str, str] = {}
    for act in verify_json.get("actions") or []:
        act_name = act.get("action") or ""
        od = act.get("output_digests") or {}
        if isinstance(od, dict):
            for out_path, digest in sorted(od.items()):
                digests[f"{act_name}::{out_path}"] = str(digest)
    return digests


def _run_anneal_verify(
    *,
    anneal_bin: Path,
    ws: Path,
    store_dir: Path,
    tmpdir: Path,
    policy: str | None,
    ambient_env: dict[str, str],
    repo_root: Path,
    timeout_s: int = 120,
) -> dict[str, Any]:
    cmd = (
        anneal_policy_prefix(anneal_bin, policy)
        + [
            "--workspace-root",
            str(ws),
            "--store-dir",
            str(store_dir),
            "verify",
            "--full",
            "--json",
            "--explain",
        ]
    )
    env = clean_anneal_env(policy=policy, tmpdir=tmpdir, extra_env=ambient_env)
    t0 = time.monotonic()
    proc = subprocess.run(
        cmd,
        cwd=ws,
        env=env,
        capture_output=True,
        text=True,
        timeout=timeout_s,
    )
    outer_wall_ms = round((time.monotonic() - t0) * 1000, 1)
    if proc.stdout.strip():
        try:
            data = json.loads(proc.stdout)
        except json.JSONDecodeError:
            data = {"ok": False, "error": proc.stdout[-400:]}
    else:
        data = {"ok": False, "error": (proc.stderr or "")[-600:]}

    summary = data.get("summary") or {}
    return {
        "ok": proc.returncode == 0 and data.get("ok") is True,
        "exit_code": proc.returncode,
        "wall_ms": data.get("wall_ms", outer_wall_ms),
        "outer_wall_ms": outer_wall_ms,
        "executed": summary.get("executed", 0),
        "local_hits": summary.get("local_hits", 0),
        "remote_hits": summary.get("remote_hits", 0),
        "skipped": summary.get("skipped", 0),
        "output_digests": _extract_verify_digests(data),
        **(
            {"error": sanitize_text(str(data.get("error") or proc.stderr[-400:]), repo_root)}
            if not (proc.returncode == 0 and data.get("ok") is True)
            else {}
        ),
    }


def _export_anneal_c_repro_outputs(
    *,
    anneal_bin: Path,
    ws: Path,
    store_dir: Path,
    tmpdir: Path,
    policy: str | None,
    ambient_env: dict[str, str],
    out_dir: Path,
) -> tuple[dict[str, str], dict[str, Any]]:
    out_dir.mkdir(parents=True, exist_ok=True)
    targets = [
        ("//:math_obj", "libmath.o"),
        ("//:math_archive", "libmath.a"),
        ("//:repro_cli", "repro_cli"),
        ("//:build_meta", "build_meta.json"),
    ]
    env = clean_anneal_env(policy=policy, tmpdir=tmpdir, extra_env=ambient_env)
    digests: dict[str, str] = {}
    for target, fname in targets:
        dest = out_dir / fname
        cmd = (
            anneal_policy_prefix(anneal_bin, policy)
            + [
                "--workspace-root",
                str(ws),
                "--store-dir",
                str(store_dir),
                "build",
                target,
                "--out",
                str(dest),
            ]
        )
        proc = subprocess.run(
            cmd, cwd=ws, env=env, capture_output=True, text=True, timeout=60
        )
        if proc.returncode == 0 and dest.is_file():
            digests[fname] = sha256_file(dest)
    meta_file = out_dir / "build_meta.json"
    meta_payload = (
        json.loads(meta_file.read_text(encoding="utf-8"))
        if meta_file.is_file()
        else {}
    )
    return digests, meta_payload


def _run_anneal_uncoop_probe(
    *,
    anneal_bin: Path,
    ws: Path,
    store_dir: Path,
    tmpdir: Path,
    policy: str | None,
    ambient_env: dict[str, str],
    out_file: Path,
) -> str | None:
    """Run an isolated uncooperative wall-clock genrule (`time.time_ns()`)."""
    probe_ws = tmpdir / "uncoop-ws"
    probe_ws.mkdir(parents=True, exist_ok=True)
    shutil.copy2(ws / "emit_uncoop.py", probe_ws / "emit_uncoop.py")
    (probe_ws / "anneal.toml").write_text("# uncoop probe\n", encoding="utf-8")
    (probe_ws / "BUILD.anneal").write_text(
        'genrule(\n'
        '    name = "clock_raw",\n'
        '    srcs = ["emit_uncoop.py"],\n'
        '    outs = ["clock_raw.txt"],\n'
        '    toolchains = ["python", "posix-runtime"],\n'
        '    cmd = "python3 emit_uncoop.py clock_raw.txt",\n'
        '    deterministic = False,\n'
        ')\n',
        encoding="utf-8",
    )
    env = clean_anneal_env(policy=policy, tmpdir=tmpdir, extra_env=ambient_env)
    cmd = (
        anneal_policy_prefix(anneal_bin, policy)
        + [
            "--workspace-root",
            str(probe_ws),
            "--store-dir",
            str(store_dir),
            "build",
            "//:clock_raw",
            "--out",
            str(out_file),
        ]
    )
    proc = subprocess.run(
        cmd, cwd=probe_ws, env=env, capture_output=True, text=True, timeout=60
    )
    if proc.returncode == 0 and out_file.is_file():
        return sha256_file(out_file)
    return None


def interleaved_order(strategies: list[str], round_idx: int) -> list[str]:
    """Alternate strategy order across paired rounds (AB, BA, AB, ...)."""
    return list(strategies) if round_idx % 2 == 1 else list(reversed(strategies))


def run_offline_benchmark(
    *,
    workflow: str,
    strategies: list[str],
    anneal_bin: Path,
    repo_root: Path,
    scratch_root: Path,
    rounds: int = 5,
    warmup: int = 1,
    max_temp_mib: int = 1024,
) -> list[dict[str, Any]]:
    """Run paired repeated trials for one offline workflow across strategies."""
    if workflow not in OFFLINE_WORKFLOWS:
        raise ValueError(f"Unknown offline workflow: {workflow!r}")

    scratch_root.mkdir(parents=True, exist_ok=True)
    max_bytes = max_temp_mib * 1024 * 1024
    records: list[dict[str, Any]] = []
    total_rounds = warmup + rounds

    for r in range(1, total_rounds + 1):
        is_warmup = r <= warmup
        measured_round = 0 if is_warmup else (r - warmup)
        order = interleaved_order(strategies, r)

        for strat in order:
            td = Path(
                tempfile.mkdtemp(
                    prefix=f"offline-{workflow}-{strat}-r{r}-",
                    dir=scratch_root.resolve(),
                )
            )
            try:
                ws = td / "ws"
                store = td / "store"
                tmp = td / "tmp"
                store.mkdir()
                tmp.mkdir()
                if workflow == "api-client":
                    _stage_api_client_workspace(repo_root, ws)
                else:
                    _stage_c_repro_workspace(ws)

                load_before = host_loadavg()

                # Cold run
                if strat in ("native", "native-normalized"):
                    is_norm = strat == "native-normalized"
                    cold = (
                        _run_api_client_native(
                            ws, normalized=is_norm, ambient_env=AMBIENT_ENV_A, tmpdir=tmp
                        )
                        if workflow == "api-client"
                        else _run_c_repro_native(
                            ws, normalized=is_norm, ambient_env=AMBIENT_ENV_A, tmpdir=tmp
                        )
                    )
                    # Warm repeat for native (native has no build cache; re-runs full pipeline)
                    warm = (
                        _run_api_client_native(
                            ws, normalized=is_norm, ambient_env=AMBIENT_ENV_A, tmpdir=tmp
                        )
                        if workflow == "api-client"
                        else _run_c_repro_native(
                            ws, normalized=is_norm, ambient_env=AMBIENT_ENV_A, tmpdir=tmp
                        )
                    )
                else:
                    policy = POLICY_NAME_FOR_STRATEGY.get(strat)
                    cold = _run_anneal_verify(
                        anneal_bin=anneal_bin,
                        ws=ws,
                        store_dir=store,
                        tmpdir=tmp,
                        policy=policy,
                        ambient_env=AMBIENT_ENV_A,
                        repo_root=repo_root,
                    )
                    warm = _run_anneal_verify(
                        anneal_bin=anneal_bin,
                        ws=ws,
                        store_dir=store,
                        tmpdir=tmp,
                        policy=policy,
                        ambient_env=AMBIENT_ENV_A,
                        repo_root=repo_root,
                    )

                load_after = host_loadavg()
                used_bytes = dir_size_bytes(td)
                if used_bytes > max_bytes:
                    raise RuntimeError(
                        f"Offline trial scratch exceeded {max_temp_mib} MiB cap "
                        f"({used_bytes / (1024 * 1024):.1f} MiB)"
                    )

                for phase, obs in (("cold", cold), ("warm_noop", warm)):
                    records.append(
                        sanitize_obj(
                            {
                                "record_type": "offline_trial",
                                "workflow": workflow,
                                "strategy": strat,
                                "phase": phase,
                                "round": measured_round,
                                "is_warmup": is_warmup,
                                "order_index": order.index(strat),
                                "ok": obs["ok"],
                                "exit_code": obs["exit_code"],
                                "wall_ms": obs["wall_ms"],
                                "outer_wall_ms": obs.get("outer_wall_ms", obs["wall_ms"]),
                                "executed": obs.get("executed", 0),
                                "local_hits": obs.get("local_hits", 0),
                                "output_digests": obs.get("output_digests", {}),
                                "scratch_bytes": used_bytes,
                                "loadavg_before": load_before,
                                "loadavg_after": load_after,
                                **({"error": obs["error"]} if obs.get("error") else {}),
                            },
                            repo_root,
                        )
                    )
            finally:
                shutil.rmtree(td, ignore_errors=True)

    return records


def run_cross_env_repro_probe(
    *,
    strategies: list[str],
    anneal_bin: Path,
    repo_root: Path,
    scratch_root: Path,
) -> list[dict[str, Any]]:
    """Run paired cold builds separated by >1.1s and distinct ambient TZ/LC_ALL.

    Empirically measures byte-level reproducibility of:
    - `libmath.o` (C compile with `__DATE__`/`__TIME__`)
    - `libmath.a` (`ar rcs` static archive)
    - `repro_cli` (linked C binary)
    - `build_meta.json` (Python cooperative `SOURCE_DATE_EPOCH` + `TZ` metadata)
    - `clock_raw.txt` (uncooperative `time.time_ns()` — demonstrates the boundary
      between cooperative normalization and syscall interception like Hermit)
    """
    scratch_root.mkdir(parents=True, exist_ok=True)
    records: list[dict[str, Any]] = []

    def _run_side(strat: str, ambient_env: dict[str, str], tag: str) -> dict[str, Any]:
        td = Path(
            tempfile.mkdtemp(
                prefix=f"repro-{strat}-{tag}-", dir=scratch_root.resolve()
            )
        )
        try:
            ws = td / "ws"
            store = td / "store"
            tmp = td / "tmp"
            out = td / "exported"
            store.mkdir()
            tmp.mkdir()
            _stage_c_repro_workspace(ws)
            if strat in ("native", "native-normalized"):
                res = _run_c_repro_native(
                    ws,
                    normalized=(strat == "native-normalized"),
                    ambient_env=ambient_env,
                    tmpdir=tmp,
                    include_uncoop=True,
                )
                return {
                    "ok": res["ok"],
                    "wall_ms": res["wall_ms"],
                    "digests": res["output_digests"],
                    "build_meta": res.get("build_meta", {}),
                }
            policy = POLICY_NAME_FOR_STRATEGY.get(strat)
            ver = _run_anneal_verify(
                anneal_bin=anneal_bin,
                ws=ws,
                store_dir=store,
                tmpdir=tmp,
                policy=policy,
                ambient_env=ambient_env,
                repo_root=repo_root,
            )
            digests, meta = _export_anneal_c_repro_outputs(
                anneal_bin=anneal_bin,
                ws=ws,
                store_dir=store,
                tmpdir=tmp,
                policy=policy,
                ambient_env=ambient_env,
                out_dir=out,
            )
            uncoop_sha = _run_anneal_uncoop_probe(
                anneal_bin=anneal_bin,
                ws=ws,
                store_dir=store,
                tmpdir=tmp,
                policy=policy,
                ambient_env=ambient_env,
                out_file=out / "clock_raw.txt",
            )
            if uncoop_sha:
                digests["clock_raw.txt"] = uncoop_sha
            return {
                "ok": ver["ok"] and len(digests) >= 4,
                "wall_ms": ver["wall_ms"],
                "digests": digests,
                "build_meta": meta,
            }
        finally:
            shutil.rmtree(td, ignore_errors=True)

    # Run all strategies for Side A, wait 1.15s to cross a wall-clock second
    # boundary, then run all strategies for Side B under different ambient TZ/LC_ALL.
    side_a: dict[str, dict[str, Any]] = {}
    for strat in strategies:
        side_a[strat] = _run_side(strat, AMBIENT_ENV_A, "a")

    time.sleep(1.15)

    for strat in strategies:
        a = side_a[strat]
        b = _run_side(strat, AMBIENT_ENV_B, "b")
        artifacts = ["libmath.o", "libmath.a", "repro_cli", "build_meta.json", "clock_raw.txt"]
        matches: dict[str, bool | None] = {}
        for art in artifacts:
            da = a["digests"].get(art)
            db = b["digests"].get(art)
            matches[art] = (da == db) if (da and db) else None

        cooperative_arts = ("libmath.o", "libmath.a", "repro_cli", "build_meta.json")
        cooperative_all_match = all(matches.get(k) is True for k in cooperative_arts)

        records.append(
            sanitize_obj(
                {
                    "record_type": "repro_probe",
                    "workflow": "c-repro",
                    "strategy": strat,
                    "ok": bool(a["ok"] and b["ok"]),
                    "ambient_a": AMBIENT_ENV_A,
                    "ambient_b": AMBIENT_ENV_B,
                    "digests_a": a["digests"],
                    "digests_b": b["digests"],
                    "matches": matches,
                    "cooperative_all_match": cooperative_all_match,
                    "uncooperative_clock_match": matches.get("clock_raw.txt"),
                    "build_meta_a": a.get("build_meta", {}),
                    "build_meta_b": b.get("build_meta", {}),
                },
                repo_root,
            )
        )

    return records
