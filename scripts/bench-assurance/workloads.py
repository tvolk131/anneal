#!/usr/bin/env python3
"""Offline assurance benchmark workloads, resource telemetry, and control verifiers.

Provides:
- `stage_assurance_workspace`: 100% offline, deterministic git workspace with:
  * `//:bundle` (14 deterministic actions across 3 tiers: core codegen/C lib,
    6 parallel C modules, 3 archive groups, linked app binary, and payload bundle)
  * `//:cutoff_bundle` (1 nondeterministic uncached `deterministic = False`
    upstream emitting volatile runtime telemetry to stderr + byte-stable declared
    outputs, feeding 6 downstream `deterministic = True` compiled targets)
- `stage_flaky_quarantine_workspace`: isolated workspace for testing durable
  quarantine detection under `--recheck-cache` without polluting clean CAS stores.
- `run_process_measured`: per-process wall clock, user/sys CPU, and peak RSS via
  `os.wait4` (normalized to bytes across macOS and Linux).
- `ConcurrentRssMonitor`: lightweight process-tree RSS sampler for aggregate
  concurrent memory pressure at 1/3/6 workers.
- `measure_dir_disk` & `measure_store_breakdown`: logical bytes, inode-deduped
  physical allocated bytes (`st_blocks * 512`), `claims/` accumulation, and
  `anneal cache stats` / `anneal cache quarantine --json` snapshots.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Any

from preflight import clean_anneal_env, sha256_file

_SCRIPTS_DIR = str(Path(__file__).resolve().parent.parent)
if _SCRIPTS_DIR not in sys.path:
    # Appended so harness-local modules (preflight, report, ...) keep precedence.
    sys.path.append(_SCRIPTS_DIR)

from bench_common import process as _process  # noqa: E402
from bench_common.process import parse_ps_rss_snapshot  # noqa: E402,F401
from bench_common.store import (  # noqa: E402,F401
    check_scratch_budget,
    measure_dir_disk,
    measure_store_breakdown as _store_breakdown,
    parse_cache_stats_text,
)

MAIN_TARGET = "//:bundle"
MAIN_EXPECTED_ACTIONS = 14
MAIN_LEAF_REBUILD_ACTIONS = 4  # mod_i, grp_{i//2}, app_bin, bundle
MAIN_LEAF_CACHE_HITS = MAIN_EXPECTED_ACTIONS - MAIN_LEAF_REBUILD_ACTIONS  # 10

CUTOFF_TARGET = "//:cutoff_bundle"
CUTOFF_UPSTREAM_ACTION = "//:nondet_upstream"
CUTOFF_EXPECTED_TOTAL_ACTIONS = 7
CUTOFF_EXPECTED_DOWNSTREAM_ACTIONS = 6
CUTOFF_EXPECTED_STABLE_EXECUTED = 1
CUTOFF_EXPECTED_STABLE_HITS = 6

NUM_MODULES = 6
NUM_CUTOFF_MODULES = 4


def _init_deterministic_git_repo(repo_dir: Path) -> None:
    _process.init_deterministic_git_repo(repo_dir, author="Anneal Assurance Bench", message="initial assurance fixture")


def _mod_source(idx: int, multiplier: int = 1, bias: int = 0) -> str:
    return (
        '#include "core.h"\n'
        f"unsigned int mod_{idx}_compute(unsigned int seed) {{\n"
        "    unsigned int acc = seed ^ core_lookup((seed + "
        f"{idx * 17 + 3}u) % CORE_TABLE_LEN);\n"
        f"    for (unsigned int i = 0; i < 256; ++i) {{\n"
        f"        acc = (acc * {1664525 + idx * 2}u + {1013904223 + idx * 13}u) "
        f"^ core_lookup((acc + i) % CORE_TABLE_LEN);\n"
        "    }\n"
        f"    return acc * {multiplier}u + {bias}u;\n"
        "}\n"
    )


def _cutoff_mod_source(idx: int) -> str:
    return (
        '#include "cutoff_defs.h"\n'
        f"unsigned int cutoff_mod_{idx}(unsigned int x) {{\n"
        f"    unsigned int v = (x ^ CUTOFF_MAGIC_{idx}) + CUTOFF_SCHEMA_REV;\n"
        "    for (unsigned int i = 0; i < 128; ++i) {\n"
        f"        v = ((v << 5) ^ (v >> 3)) + (i * {idx + 7}u) + CUTOFF_SALT;\n"
        "    }\n"
        "    return v;\n"
        "}\n"
    )


def stage_assurance_workspace(dest: Path, *, payload_kib: int = 256) -> None:
    """Create a self-contained, deterministic offline Anneal workspace."""
    dest.mkdir(parents=True, exist_ok=True)
    (dest / ".gitignore").write_text(".anneal/\n", encoding="utf-8")
    (dest / "anneal.toml").write_text("# Offline assurance benchmark workspace\n", encoding="utf-8")

    (dest / "core_spec.json").write_text(
        json.dumps(
            {
                "version": 1,
                "seed": 1337,
                "table_len": 4096,
                "payload_bytes": payload_kib * 1024,
            },
            indent=2,
            sort_keys=True,
        )
        + "\n",
        encoding="utf-8",
    )

    (dest / "gen_core.py").write_text(
        "import hashlib, json, sys\n"
        "from pathlib import Path\n"
        "spec = json.loads(Path(sys.argv[1]).read_text(encoding='utf-8'))\n"
        "table_len = int(spec['table_len'])\n"
        "seed = int(spec['seed'])\n"
        "payload_bytes = int(spec['payload_bytes'])\n"
        "header = (\n"
        "    '#ifndef CORE_H\\n'\n"
        "    '#define CORE_H\\n'\n"
        "    f'#define CORE_TABLE_LEN {table_len}u\\n'\n"
        "    f'#define CORE_SPEC_VERSION {int(spec[\"version\"])}u\\n'\n"
        "    'unsigned int core_lookup(unsigned int idx);\\n'\n"
        "    '#endif\\n'\n"
        ")\n"
        "Path(sys.argv[2]).write_text(header, encoding='utf-8')\n"
        "vals = []\n"
        "x = seed & 0xFFFFFFFF\n"
        "for _ in range(table_len):\n"
        "    x = (x * 1103515245 + 12345) & 0xFFFFFFFF\n"
        "    vals.append(f'{x}u')\n"
        "rows = []\n"
        "for i in range(0, len(vals), 8):\n"
        "    rows.append('    ' + ', '.join(vals[i:i+8]) + ',')\n"
        "src = (\n"
        "    '#include \"core.h\"\\n'\n"
        "    'static const unsigned int CORE_TABLE[CORE_TABLE_LEN] = {\\n'\n"
        "    + '\\n'.join(rows) + '\\n};\\n'\n"
        "    'unsigned int core_lookup(unsigned int idx) { return CORE_TABLE[idx % CORE_TABLE_LEN]; }\\n'\n"
        ")\n"
        "Path(sys.argv[3]).write_text(src, encoding='utf-8')\n"
        "buf = bytearray()\n"
        "block = 0\n"
        "while len(buf) < payload_bytes:\n"
        "    buf.extend(hashlib.sha256(f'{seed}:{spec[\"version\"]}:{block}'.encode()).digest())\n"
        "    block += 1\n"
        "Path(sys.argv[4]).write_bytes(bytes(buf[:payload_bytes]))\n",
        encoding="utf-8",
    )

    for idx in range(NUM_MODULES):
        (dest / f"mod_{idx}.c").write_text(_mod_source(idx), encoding="utf-8")

    decls = "\n".join(
        f"unsigned int mod_{idx}_compute(unsigned int seed);" for idx in range(NUM_MODULES)
    )
    calls = "\n".join(
        f'    unsigned int r{idx} = mod_{idx}_compute(42u + {idx}u);' for idx in range(NUM_MODULES)
    )
    fmt_parts = " ".join(f"m{idx}=%u" for idx in range(NUM_MODULES))
    args = ", ".join(f"r{idx}" for idx in range(NUM_MODULES))
    (dest / "main.c").write_text(
        "#include <stdio.h>\n"
        '#include "core.h"\n'
        f"{decls}\n"
        "int main(void) {\n"
        f"{calls}\n"
        "    unsigned int total = "
        + " ^ ".join(f"r{idx}" for idx in range(NUM_MODULES))
        + ";\n"
        f'    printf("ver=%u {fmt_parts} total=%u\\n", CORE_SPEC_VERSION, {args}, total);\n'
        "    return 0;\n"
        "}\n",
        encoding="utf-8",
    )

    (dest / "make_bundle.py").write_text(
        "import hashlib, json, subprocess, sys\n"
        "from pathlib import Path\n"
        "app_bin = Path(sys.argv[1])\n"
        "seed_bin = Path(sys.argv[2])\n"
        "out_json = Path(sys.argv[3])\n"
        "out_bin = Path(sys.argv[4])\n"
        "proc = subprocess.run([str(app_bin.resolve())], capture_output=True, text=True, check=True)\n"
        "seed_data = seed_bin.read_bytes()\n"
        "summary_line = proc.stdout.strip()\n"
        "digest = hashlib.sha256(summary_line.encode('utf-8') + b'\\n' + seed_data).hexdigest()\n"
        "manifest = {\n"
        "    'app_output': summary_line,\n"
        "    'seed_bytes': len(seed_data),\n"
        "    'seed_sha256': hashlib.sha256(seed_data).hexdigest(),\n"
        "    'bundle_digest': digest,\n"
        "}\n"
        "manifest_bytes = (json.dumps(manifest, indent=2, sort_keys=True) + '\\n').encode('utf-8')\n"
        "out_json.write_bytes(manifest_bytes)\n"
        "# Deterministic 2x payload blob so CAS blob verification does real SHA-256 work\n"
        "out_bin.write_bytes(manifest_bytes + seed_data + hashlib.sha256(manifest_bytes).digest())\n",
        encoding="utf-8",
    )

    # --- Early-cutoff subgraph files ---
    (dest / "cutoff_spec.json").write_text(
        json.dumps(
            {
                "schema_rev": 1,
                "salt": 9001,
                "magics": [0x1111, 0x2222, 0x3333, 0x4444],
                "payload_bytes": payload_kib * 1024,
            },
            indent=2,
            sort_keys=True,
        )
        + "\n",
        encoding="utf-8",
    )

    (dest / "nondet_upstream.py").write_text(
        "import json, os, sys, time\n"
        "from pathlib import Path\n"
        "spec = json.loads(Path(sys.argv[1]).read_text(encoding='utf-8'))\n"
        "# Volatile runtime entropy: proves this uncached action actually executed,\n"
        "# while NEVER leaking into the canonical declared outputs.\n"
        "nonce = f'pid={os.getpid()} ns={time.time_ns()} rand={os.urandom(8).hex()}'\n"
        "Path('volatile_scratch.log').write_text(nonce + '\\n', encoding='utf-8')\n"
        "sys.stderr.write(f'[nondet_upstream] {nonce}\\n')\n"
        "magics = spec['magics']\n"
        "header_lines = [\n"
        "    '#ifndef CUTOFF_DEFS_H',\n"
        "    '#define CUTOFF_DEFS_H',\n"
        "    f'#define CUTOFF_SCHEMA_REV {int(spec[\"schema_rev\"])}u',\n"
        "    f'#define CUTOFF_SALT {int(spec[\"salt\"])}u',\n"
        "]\n"
        "for i, m in enumerate(magics):\n"
        "    header_lines.append(f'#define CUTOFF_MAGIC_{i} {int(m)}u')\n"
        "header_lines.append('#endif')\n"
        "Path(sys.argv[2]).write_text('\\n'.join(header_lines) + '\\n', encoding='utf-8')\n"
        "canonical = {\n"
        "    'schema_rev': int(spec['schema_rev']),\n"
        "    'salt': int(spec['salt']),\n"
        "    'magics': [int(m) for m in magics],\n"
        "    'payload_bytes': int(spec['payload_bytes']),\n"
        "}\n"
        "Path(sys.argv[3]).write_text(json.dumps(canonical, sort_keys=True) + '\\n', encoding='utf-8')\n",
        encoding="utf-8",
    )

    for idx in range(NUM_CUTOFF_MODULES):
        (dest / f"cutoff_mod_{idx}.c").write_text(_cutoff_mod_source(idx), encoding="utf-8")

    c_decls = "\n".join(
        f"unsigned int cutoff_mod_{idx}(unsigned int x);" for idx in range(NUM_CUTOFF_MODULES)
    )
    c_calls = " ^ ".join(
        f"cutoff_mod_{idx}({100 + idx}u)" for idx in range(NUM_CUTOFF_MODULES)
    )
    (dest / "cutoff_main.c").write_text(
        "#include <stdio.h>\n"
        '#include "cutoff_defs.h"\n'
        f"{c_decls}\n"
        "int main(void) {\n"
        f"    unsigned int v = {c_calls};\n"
        '    printf("cutoff_rev=%u digest=%u\\n", CUTOFF_SCHEMA_REV, v);\n'
        "    return 0;\n"
        "}\n",
        encoding="utf-8",
    )

    (dest / "make_cutoff_bundle.py").write_text(
        "import hashlib, json, subprocess, sys\n"
        "from pathlib import Path\n"
        "norm = json.loads(Path(sys.argv[1]).read_text(encoding='utf-8'))\n"
        "bin_path = Path(sys.argv[2])\n"
        "out_json = Path(sys.argv[3])\n"
        "out_bin = Path(sys.argv[4])\n"
        "proc = subprocess.run([str(bin_path.resolve())], capture_output=True, text=True, check=True)\n"
        "line = proc.stdout.strip()\n"
        "payload_len = int(norm['payload_bytes'])\n"
        "buf = bytearray()\n"
        "blk = 0\n"
        "while len(buf) < payload_len:\n"
        "    buf.extend(hashlib.sha256(f'{line}:{blk}'.encode()).digest())\n"
        "    blk += 1\n"
        "payload = bytes(buf[:payload_len])\n"
        "report = {\n"
        "    'schema_rev': norm['schema_rev'],\n"
        "    'runtime_line': line,\n"
        "    'payload_sha256': hashlib.sha256(payload).hexdigest(),\n"
        "}\n"
        "out_json.write_text(json.dumps(report, indent=2, sort_keys=True) + '\\n', encoding='utf-8')\n"
        "out_bin.write_bytes(payload)\n",
        encoding="utf-8",
    )

    # Construct BUILD.anneal
    build_blocks: list[str] = [
        'genrule(\n'
        '    name = "core_gen",\n'
        '    srcs = ["core_spec.json", "gen_core.py"],\n'
        '    outs = ["core.h", "core.c", "payload_seed.bin"],\n'
        '    toolchains = ["python", "posix-runtime"],\n'
        '    cmd = "python3 gen_core.py core_spec.json core.h core.c payload_seed.bin",\n'
        '    deterministic = True,\n'
        ')',
        'genrule(\n'
        '    name = "core_obj",\n'
        '    srcs = [],\n'
        '    deps = {"//:core_gen": "core_gen"},\n'
        '    outs = ["core.o"],\n'
        '    toolchains = ["rust", "posix-runtime"],\n'
        '    cmd = "cc -O2 -fno-ident -Icore_gen -c core_gen/core.c -o core.o",\n'
        '    deterministic = True,\n'
        ')',
        'genrule(\n'
        '    name = "core_lib",\n'
        '    srcs = [],\n'
        '    deps = {"//:core_obj": "core.o"},\n'
        '    outs = ["libcore.a"],\n'
        '    toolchains = ["rust", "posix-runtime"],\n'
        '    env = {"ZERO_AR_DATE": "1"},\n'
        '    cmd = "ar rcs libcore.a core.o",\n'
        '    deterministic = True,\n'
        ')',
    ]

    for idx in range(NUM_MODULES):
        build_blocks.append(
            f'genrule(\n'
            f'    name = "mod_{idx}",\n'
            f'    srcs = ["mod_{idx}.c"],\n'
            f'    deps = {{"//:core_gen": "core_gen"}},\n'
            f'    outs = ["mod_{idx}.o"],\n'
            f'    toolchains = ["rust", "posix-runtime"],\n'
            f'    cmd = "cc -O2 -fno-ident -Icore_gen -c mod_{idx}.c -o mod_{idx}.o",\n'
            f'    deterministic = True,\n'
            f')'
        )

    for grp in range(3):
        a = grp * 2
        b = grp * 2 + 1
        build_blocks.append(
            f'genrule(\n'
            f'    name = "grp_{grp}",\n'
            f'    srcs = [],\n'
            f'    deps = {{"//:mod_{a}": "mod_{a}.o", "//:mod_{b}": "mod_{b}.o"}},\n'
            f'    outs = ["libgrp_{grp}.a"],\n'
            f'    toolchains = ["rust", "posix-runtime"],\n'
            f'    env = {{"ZERO_AR_DATE": "1"}},\n'
            f'    cmd = "ar rcs libgrp_{grp}.a mod_{a}.o mod_{b}.o",\n'
            f'    deterministic = True,\n'
            f')'
        )

    build_blocks.append(
        'genrule(\n'
        '    name = "app_bin",\n'
        '    srcs = ["main.c"],\n'
        '    deps = {\n'
        '        "//:core_gen": "core_gen",\n'
        '        "//:core_lib": "libcore.a",\n'
        '        "//:grp_0": "libgrp_0.a",\n'
        '        "//:grp_1": "libgrp_1.a",\n'
        '        "//:grp_2": "libgrp_2.a",\n'
        '    },\n'
        '    outs = ["app_bin"],\n'
        '    toolchains = ["rust", "posix-runtime"],\n'
        '    cmd = "cc -O2 -fno-ident -Icore_gen main.c libcore.a libgrp_0.a libgrp_1.a libgrp_2.a -o app_bin",\n'
        '    deterministic = True,\n'
        ')'
    )

    build_blocks.append(
        'genrule(\n'
        '    name = "bundle",\n'
        '    srcs = ["make_bundle.py"],\n'
        '    deps = {"//:app_bin": "app_bin", "//:core_gen": "core_gen_out"},\n'
        '    outs = ["bundle.json", "bundle.bin"],\n'
        '    toolchains = ["python", "posix-runtime"],\n'
        '    cmd = "cp app_bin run_app && chmod 755 run_app && python3 make_bundle.py run_app core_gen_out/payload_seed.bin bundle.json bundle.bin",\n'
        '    deterministic = True,\n'
        ')'
    )

    # --- Early-cutoff subgraph targets ---
    build_blocks.append(
        'genrule(\n'
        '    name = "nondet_upstream",\n'
        '    srcs = ["cutoff_spec.json", "nondet_upstream.py"],\n'
        '    outs = ["cutoff_defs.h", "cutoff_norm.json"],\n'
        '    toolchains = ["python", "posix-runtime"],\n'
        '    cmd = "python3 nondet_upstream.py cutoff_spec.json cutoff_defs.h cutoff_norm.json",\n'
        '    deterministic = False,\n'
        ')'
    )

    for idx in range(NUM_CUTOFF_MODULES):
        build_blocks.append(
            f'genrule(\n'
            f'    name = "cutoff_mod_{idx}",\n'
            f'    srcs = ["cutoff_mod_{idx}.c"],\n'
            f'    deps = {{"//:nondet_upstream": "nondet_out"}},\n'
            f'    outs = ["cutoff_mod_{idx}.o"],\n'
            f'    toolchains = ["rust", "posix-runtime"],\n'
            f'    cmd = "cc -O2 -fno-ident -Inondet_out -c cutoff_mod_{idx}.c -o cutoff_mod_{idx}.o",\n'
            f'    deterministic = True,\n'
            f')'
        )

    cutoff_lib_deps = ", ".join(
        f'"//:cutoff_mod_{idx}": "cutoff_mod_{idx}.o"' for idx in range(NUM_CUTOFF_MODULES)
    )
    cutoff_objs = " ".join(f"cutoff_mod_{idx}.o" for idx in range(NUM_CUTOFF_MODULES))
    build_blocks.append(
        'genrule(\n'
        '    name = "cutoff_lib",\n'
        '    srcs = [],\n'
        f'    deps = {{{cutoff_lib_deps}}},\n'
        '    outs = ["libcutoff.a"],\n'
        '    toolchains = ["rust", "posix-runtime"],\n'
        '    env = {"ZERO_AR_DATE": "1"},\n'
        f'    cmd = "ar rcs libcutoff.a {cutoff_objs}",\n'
        '    deterministic = True,\n'
        ')'
    )

    build_blocks.append(
        'genrule(\n'
        '    name = "cutoff_bundle",\n'
        '    srcs = ["cutoff_main.c", "make_cutoff_bundle.py"],\n'
        '    deps = {"//:nondet_upstream": "nondet_out", "//:cutoff_lib": "libcutoff.a"},\n'
        '    outs = ["cutoff_report.json", "cutoff_payload.bin"],\n'
        '    toolchains = ["rust", "python", "posix-runtime"],\n'
        '    cmd = "cc -O2 -fno-ident -Inondet_out cutoff_main.c libcutoff.a -o cutoff_bin && '
        'python3 make_cutoff_bundle.py nondet_out/cutoff_norm.json cutoff_bin cutoff_report.json cutoff_payload.bin",\n'
        '    deterministic = True,\n'
        ')'
    )

    (dest / "BUILD.anneal").write_text("\n\n".join(build_blocks) + "\n", encoding="utf-8")
    _init_deterministic_git_repo(dest)


def apply_leaf_edit(ws: Path, *, mod_idx: int, revision: int) -> None:
    """Apply a localized leaf edit to `mod_{mod_idx}.c`."""
    target = ws / f"mod_{mod_idx}.c"
    target.write_text(
        _mod_source(mod_idx, multiplier=revision + 3, bias=revision * 11 + mod_idx),
        encoding="utf-8",
    )


def apply_shared_edit(ws: Path, *, revision: int, payload_kib: int = 256) -> None:
    """Apply an upstream core edit to `core_spec.json` invalidating the whole graph."""
    (ws / "core_spec.json").write_text(
        json.dumps(
            {
                "version": revision + 10,
                "seed": 1337 + revision * 97,
                "table_len": 4096 + revision * 16,
                "payload_bytes": payload_kib * 1024,
            },
            indent=2,
            sort_keys=True,
        )
        + "\n",
        encoding="utf-8",
    )


def reset_leaf_edit(ws: Path, *, mod_idx: int) -> None:
    """Restore `mod_{mod_idx}.c` to its initial baseline contents."""
    (ws / f"mod_{mod_idx}.c").write_text(_mod_source(mod_idx), encoding="utf-8")


def apply_cutoff_spec_edit(ws: Path, *, revision: int, payload_kib: int = 256) -> None:
    """Change the logical input to `//:nondet_upstream` so its declared output changes."""
    (ws / "cutoff_spec.json").write_text(
        json.dumps(
            {
                "schema_rev": revision + 1,
                "salt": 9001 + revision * 131,
                "magics": [0x1111 + revision, 0x2222 + revision, 0x3333, 0x4444],
                "payload_bytes": payload_kib * 1024,
            },
            indent=2,
            sort_keys=True,
        )
        + "\n",
        encoding="utf-8",
    )


def stage_flaky_quarantine_workspace(dest: Path) -> None:
    """Create an isolated workspace with a misdeclared nondeterministic target."""
    dest.mkdir(parents=True, exist_ok=True)
    (dest / ".gitignore").write_text(".anneal/\n", encoding="utf-8")
    (dest / "anneal.toml").write_text("# Isolated quarantine probe\n", encoding="utf-8")
    (dest / "emit_flaky.py").write_text(
        "import os, sys, time\n"
        "from pathlib import Path\n"
        "Path(sys.argv[1]).write_text(f'{time.time_ns()}-{os.getpid()}-{os.urandom(8).hex()}\\n', encoding='utf-8')\n",
        encoding="utf-8",
    )
    (dest / "BUILD.anneal").write_text(
        'genrule(\n'
        '    name = "flaky_product",\n'
        '    srcs = ["emit_flaky.py"],\n'
        '    outs = ["flaky.txt"],\n'
        '    toolchains = ["python", "posix-runtime"],\n'
        '    cmd = "python3 emit_flaky.py flaky.txt",\n'
        '    deterministic = True,\n'
        ')\n',
        encoding="utf-8",
    )
    _init_deterministic_git_repo(dest)


def run_process_measured(
    cmd: list[str],
    *,
    cwd: Path,
    env: dict[str, str],
    timeout_s: int = 180,
    pid_sink: list[int] | None = None,
) -> dict[str, Any]:
    """Execute a subprocess and capture wall clock, user/sys CPU, and peak RSS via wait4."""
    return _process.run_process_measured(cmd, cwd=cwd, env=env, timeout_s=timeout_s, pid_sink=pid_sink)


class ConcurrentRssMonitor(_process.ConcurrentRssMonitor):
    """Background sampler tracking aggregate RSS of concurrent worker process trees."""

    def __init__(self, pid_provider: Any, interval_s: float = 0.08) -> None:
        super().__init__(pid_provider, interval_s)


def measure_store_breakdown(
    *,
    anneal_bin: Path,
    ws: Path,
    store_dir: Path,
    tmpdir: Path,
) -> dict[str, Any]:
    """Snapshot store disk breakdown, cache stats, and quarantine count."""
    return _store_breakdown(
        anneal_bin=anneal_bin,
        ws=ws,
        store_dir=store_dir,
        env=clean_anneal_env(tmpdir=tmpdir),
        store_subdirs={"store_actions": "actions", "store_quarantine_dir": "actions/quarantine"},
        include_quarantined_keys=True,
    )


def query_target_outputs(
    *,
    anneal_bin: Path,
    ws: Path,
    store_dir: Path,
    tmpdir: Path,
    target: str,
) -> dict[str, str]:
    """Return `{output_name: sha256}` from `anneal outputs --json <target>`."""
    env = clean_anneal_env(tmpdir=tmpdir)
    proc = subprocess.run(
        [
            str(anneal_bin.resolve()),
            "--store-dir",
            str(store_dir),
            "outputs",
            target,
            "--json",
        ],
        cwd=ws,
        env=env,
        capture_output=True,
        text=True,
        timeout=30,
    )
    if proc.returncode != 0 or not proc.stdout.strip():
        return {}
    try:
        data = json.loads(proc.stdout)
    except json.JSONDecodeError:
        return {}
    digests: dict[str, str] = {}
    outputs = data.get("outputs")
    if isinstance(outputs, list):
        for item in outputs:
            if not isinstance(item, dict):
                continue
            name = item.get("name") or item.get("path") or item.get("output")
            digest = item.get("digest") or item.get("sha256")
            if isinstance(name, str) and isinstance(digest, str):
                digests[name] = digest
    elif isinstance(outputs, dict):
        for name, val in outputs.items():
            if isinstance(val, str):
                digests[name] = val
            elif isinstance(val, dict):
                digest = val.get("digest") or val.get("sha256")
                if isinstance(digest, str):
                    digests[name] = digest
    return digests


def extract_cas_digests_from_store(store_dir: Path) -> list[Path]:
    """List blob paths under `<store_dir>/objects`."""
    obj_root = store_dir / "objects"
    if not obj_root.exists():
        return []
    blobs: list[Path] = []
    for root, _dirs, files in os.walk(obj_root, followlinks=False):
        for fname in sorted(files):
            p = Path(root) / fname
            if p.is_file() and not p.is_symlink():
                blobs.append(p)
    return blobs


def flip_one_byte_preserving_size(path: Path) -> tuple[str, str]:
    """Flip 1 byte in `path` without changing its file size; returns `(old_sha, new_sha)`."""
    data = bytearray(path.read_bytes())
    if not data:
        raise ValueError(f"Cannot flip byte in empty file: {path}")
    old_sha = sha256_file(path)
    orig_mode = path.stat().st_mode
    try:
        os.chmod(path, orig_mode | 0o200)
        data[len(data) // 2] ^= 0xFF
        path.write_bytes(bytes(data))
    finally:
        try:
            os.chmod(path, orig_mode)
        except OSError:
            pass
    new_sha = sha256_file(path)
    return old_sha, new_sha


def verify_outputs_match(
    actual: dict[str, str],
    control: dict[str, str],
) -> dict[str, Any]:
    """Compare output digest maps strictly against a fresh cold control."""
    if not control:
        return {
            "matched": False,
            "reason": "Fresh control produced empty output digest map",
            "missing_keys": [],
            "extra_keys": sorted(actual.keys()),
            "mismatched_keys": [],
        }
    missing = sorted(set(control.keys()) - set(actual.keys()))
    extra = sorted(set(actual.keys()) - set(control.keys()))
    mismatched = sorted(
        k for k in set(control.keys()) & set(actual.keys()) if actual[k] != control[k]
    )
    ok = not (missing or extra or mismatched)
    return {
        "matched": ok,
        "reason": "all output digests match fresh control" if ok else "output digest mismatch",
        "missing_keys": missing,
        "extra_keys": extra,
        "mismatched_keys": mismatched,
        "checked_outputs": len(control),
    }


def export_primary_output_sha(
    *,
    anneal_bin: Path,
    ws: Path,
    store_dir: Path,
    tmpdir: Path,
    target: str,
    export_rel: str,
) -> str | None:
    """Export target's single output if applicable or read outputs map."""
    out_file = ws / export_rel
    if out_file.exists():
        out_file.unlink()
    env = clean_anneal_env(tmpdir=tmpdir)
    proc = subprocess.run(
        [
            str(anneal_bin.resolve()),
            "--store-dir",
            str(store_dir),
            "build",
            target,
            "--out",
            export_rel,
        ],
        cwd=ws,
        env=env,
        capture_output=True,
        text=True,
        timeout=60,
    )
    if proc.returncode == 0 and out_file.is_file():
        digest = sha256_file(out_file)
        out_file.unlink()
        return digest
    return None
