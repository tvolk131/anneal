#!/usr/bin/env python3
"""Offline CAS hash-on-use benchmark workloads, tree manifest decoder, and verifiers.

Provides a 100% offline, deterministic git workspace with three targets:
1. `//:large_bundle` (3 deterministic actions, default 3 x 24 MiB = 72 MiB):
   - `//:large_a` (`large_a.bin`, incompressible deterministic SHAKE-256 blob)
   - `//:large_b` (`large_b.bin`, incompressible deterministic SHAKE-256 blob)
   - `//:large_bundle` (consumes `large_a.bin`, `large_b.bin`, and `large_leaf.txt`;
     hashes both upstream blobs into `large_manifest.json` and emits `large_out.bin`)
   Editing `large_leaf.txt` hits both cached large upstream blobs (2 hits) and
   rebuilds only `//:large_bundle` (1 executed), exercising CAS input verification.

2. `//:tree_bundle` (2 deterministic actions, default 1024 + 256 = 1280 tree files):
   - `//:asset_tree` (`out_dirs = ["assets"]`: nested 16-subdir tree of `tree_files`
     distinct 4 KiB blobs)
   - `//:tree_bundle` (consumes `assets/` + `tree_leaf.txt`, hashes every file in
     sorted order into `tree_summary.json`, and emits `out_dirs = ["processed"]`
     with `tree_out_files` derived 2 KiB blobs across 8 subdirs)
   Editing `tree_leaf.txt` hits the cached 1024-file `//:asset_tree` (1 hit) and
   rebuilds `//:tree_bundle` (1 executed), exercising tree manifest & member-blob
   integrity on both warm hits and active build inputs.

3. `//:mixed_bundle` (10 deterministic actions combining large files + many-file tree
   + 6 parallel shards `shard_0..shard_5`):
   - Ideal for `--cache-sample-percent` (10 eligible actions per build) and
     shared-CAS multi-agent disjoint edits (each agent edits `shard_{w}.txt`,
     reusing cached `large_a`, `large_b`, `asset_tree`, and 5 peer shards while
     rebuilding only `shard_{w}` + `mixed_bundle` = 2 executed / 8 hits).

Also provides:
- `decode_tree_manifest`: pure-Python decoder for `anneal-tree-v1\n` manifests.
- `verify_target_outputs_deep`: compares `anneal outputs --json` against fresh
  cold controls AND directly SHA-256 hashes every referenced CAS blob and tree
  member blob on disk so silent CAS corruption can never pass verification.
- `flip_one_byte_preserving_size`: deterministic 1-byte size-preserving tamper
  helper for single blobs, tree member blobs, and tree manifests.
- `run_process_measured`, `ConcurrentRssMonitor`, `measure_dir_disk`,
  `measure_store_breakdown`, and hard scratch-budget enforcement.
"""

from __future__ import annotations

import json
import os
import struct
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

LARGE_TARGET = "//:large_bundle"
LARGE_EXPECTED_ACTIONS = 3
LARGE_EDIT_EXECUTED = 1
LARGE_EDIT_HITS = 2

TREE_TARGET = "//:tree_bundle"
TREE_EXPECTED_ACTIONS = 2
TREE_EDIT_EXECUTED = 1
TREE_EDIT_HITS = 1

MIXED_TARGET = "//:mixed_bundle"
NUM_SHARDS = 6
MIXED_EXPECTED_ACTIONS = 10  # large_a, large_b, asset_tree, shard_0..5, mixed_bundle
MIXED_DISJOINT_EXECUTED = 2  # shard_i + mixed_bundle
MIXED_DISJOINT_HITS = 8

TREE_MAGIC = b"anneal-tree-v1\n"


def _init_deterministic_git_repo(repo_dir: Path) -> None:
    _process.init_deterministic_git_repo(repo_dir, author="Anneal Integrity Bench", message="initial integrity benchmark fixture")


def stage_integrity_workspace(
    dest: Path,
    *,
    large_file_mib: int = 24,
    tree_files: int = 1024,
    tree_out_files: int = 256,
) -> None:
    """Create a self-contained deterministic offline workspace for CAS integrity benchmarks."""
    if large_file_mib < 1 or large_file_mib > 64:
        raise ValueError(f"large_file_mib must be in [1, 64], got {large_file_mib}")
    if tree_files < 16 or tree_files > 8192:
        raise ValueError(f"tree_files must be in [16, 8192], got {tree_files}")
    if tree_out_files < 8 or tree_out_files > 2048:
        raise ValueError(f"tree_out_files must be in [8, 2048], got {tree_out_files}")

    dest.mkdir(parents=True, exist_ok=True)
    (dest / ".gitignore").write_text(".anneal/\n", encoding="utf-8")
    (dest / "anneal.toml").write_text("# Offline CAS hash-on-use integrity benchmark\n", encoding="utf-8")

    # 1. Large-file generator and consumer scripts
    (dest / "gen_large.py").write_text(
        "import hashlib, sys\n"
        "from pathlib import Path\n"
        "seed = sys.argv[1]\n"
        "size_bytes = int(sys.argv[2]) * 1024 * 1024\n"
        "out_path = Path(sys.argv[3])\n"
        "# High-entropy deterministic incompressible payload via SHAKE-256\n"
        "out_path.write_bytes(hashlib.shake_256(seed.encode('utf-8')).digest(size_bytes))\n",
        encoding="utf-8",
    )

    (dest / "bundle_large.py").write_text(
        "import hashlib, json, sys\n"
        "from pathlib import Path\n"
        "a_path = Path(sys.argv[1])\n"
        "b_path = Path(sys.argv[2])\n"
        "leaf = Path(sys.argv[3]).read_text(encoding='utf-8').strip()\n"
        "out_json = Path(sys.argv[4])\n"
        "out_bin = Path(sys.argv[5])\n"
        "def _sha_and_len(p: Path) -> tuple[str, int]:\n"
        "    h = hashlib.sha256()\n"
        "    n = 0\n"
        "    with p.open('rb') as fh:\n"
        "        for chunk in iter(lambda: fh.read(262144), b''):\n"
        "            h.update(chunk)\n"
        "            n += len(chunk)\n"
        "    return h.hexdigest(), n\n"
        "ha, na = _sha_and_len(a_path)\n"
        "hb, nb = _sha_and_len(b_path)\n"
        "payload = hashlib.shake_256(f'large-bundle:{ha}:{hb}:{leaf}'.encode('utf-8')).digest(na)\n"
        "out_sha = hashlib.sha256(payload).hexdigest()\n"
        "manifest = {\n"
        "    'large_a_sha256': ha,\n"
        "    'large_a_bytes': na,\n"
        "    'large_b_sha256': hb,\n"
        "    'large_b_bytes': nb,\n"
        "    'leaf': leaf,\n"
        "    'out_sha256': out_sha,\n"
        "}\n"
        "out_json.write_text(json.dumps(manifest, indent=2, sort_keys=True) + '\\n', encoding='utf-8')\n"
        "out_bin.write_bytes(payload)\n",
        encoding="utf-8",
    )
    (dest / "large_leaf.txt").write_text("large-leaf-rev=0\n", encoding="utf-8")

    # 2. Many-file directory tree generator and consumer scripts
    (dest / "gen_tree.py").write_text(
        "import hashlib, sys\n"
        "from pathlib import Path\n"
        "out_dir = Path(sys.argv[1])\n"
        "count = int(sys.argv[2])\n"
        "for d in range(16):\n"
        "    (out_dir / f'dir_{d:02d}').mkdir(parents=True, exist_ok=True)\n"
        "for i in range(count):\n"
        "    sub = out_dir / f'dir_{i % 16:02d}'\n"
        "    data = hashlib.shake_256(f'asset-tree-v1:{i}'.encode('utf-8')).digest(4096)\n"
        "    (sub / f'item_{i:04d}.bin').write_bytes(data)\n",
        encoding="utf-8",
    )

    (dest / "consume_tree.py").write_text(
        "import hashlib, json, sys\n"
        "from pathlib import Path\n"
        "in_dir = Path(sys.argv[1])\n"
        "leaf = Path(sys.argv[2]).read_text(encoding='utf-8').strip()\n"
        "out_json = Path(sys.argv[3])\n"
        "out_dir = Path(sys.argv[4])\n"
        "out_count = int(sys.argv[5])\n"
        "entries = {}\n"
        "total_bytes = 0\n"
        "for p in sorted(in_dir.rglob('*.bin')):\n"
        "    rel = p.relative_to(in_dir).as_posix()\n"
        "    raw = p.read_bytes()\n"
        "    total_bytes += len(raw)\n"
        "    entries[rel] = hashlib.sha256(raw).hexdigest()\n"
        "tree_digest = hashlib.sha256(\n"
        "    json.dumps(entries, sort_keys=True, separators=(',', ':')).encode('utf-8')\n"
        ").hexdigest()\n"
        "summary = {\n"
        "    'leaf': leaf,\n"
        "    'input_files': len(entries),\n"
        "    'input_bytes': total_bytes,\n"
        "    'input_tree_digest': tree_digest,\n"
        "    'output_files': out_count,\n"
        "}\n"
        "out_json.write_text(json.dumps(summary, indent=2, sort_keys=True) + '\\n', encoding='utf-8')\n"
        "for s in range(8):\n"
        "    (out_dir / f'out_{s:02d}').mkdir(parents=True, exist_ok=True)\n"
        "for i in range(out_count):\n"
        "    data = hashlib.shake_256(f'proc:{tree_digest}:{leaf}:{i}'.encode('utf-8')).digest(2048)\n"
        "    (out_dir / f'out_{i % 8:02d}' / f'proc_{i:04d}.bin').write_bytes(data)\n",
        encoding="utf-8",
    )
    (dest / "tree_leaf.txt").write_text("tree-leaf-rev=0\n", encoding="utf-8")

    # 3. Mixed multi-shard scripts (combines large blobs + directory tree + 6 parallel shards)
    (dest / "build_shard.py").write_text(
        "import hashlib, json, sys\n"
        "from pathlib import Path\n"
        "idx = int(sys.argv[1])\n"
        "shard_cfg = Path(sys.argv[2]).read_text(encoding='utf-8').strip()\n"
        "large_a = Path(sys.argv[3])\n"
        "assets_dir = Path(sys.argv[4])\n"
        "out_json = Path(sys.argv[5])\n"
        "out_bin = Path(sys.argv[6])\n"
        "# Read a deterministic slice of large_a + two subdirs of assets_dir\n"
        "h_large = hashlib.sha256()\n"
        "with large_a.open('rb') as fh:\n"
        "    fh.seek((idx * 1024 * 1024) % max(1, large_a.stat().st_size))\n"
        "    h_large.update(fh.read(2 * 1024 * 1024))\n"
        "h_tree = hashlib.sha256()\n"
        "files_seen = 0\n"
        "for d in (idx % 16, (idx + 8) % 16):\n"
        "    sub = assets_dir / f'dir_{d:02d}'\n"
        "    if sub.is_dir():\n"
        "        for p in sorted(sub.glob('*.bin')):\n"
        "            h_tree.update(p.name.encode('utf-8'))\n"
        "            h_tree.update(p.read_bytes())\n"
        "            files_seen += 1\n"
        "payload = hashlib.shake_256(\n"
        "    f'shard:{idx}:{shard_cfg}:{h_large.hexdigest()}:{h_tree.hexdigest()}'.encode('utf-8')\n"
        ").digest(256 * 1024)\n"
        "meta = {\n"
        "    'shard': idx,\n"
        "    'cfg': shard_cfg,\n"
        "    'large_slice_sha256': h_large.hexdigest(),\n"
        "    'tree_slice_sha256': h_tree.hexdigest(),\n"
        "    'tree_files_seen': files_seen,\n"
        "    'payload_sha256': hashlib.sha256(payload).hexdigest(),\n"
        "}\n"
        "out_json.write_text(json.dumps(meta, indent=2, sort_keys=True) + '\\n', encoding='utf-8')\n"
        "out_bin.write_bytes(payload)\n",
        encoding="utf-8",
    )

    (dest / "combine_mixed.py").write_text(
        "import hashlib, json, sys\n"
        "from pathlib import Path\n"
        "large_b = Path(sys.argv[1])\n"
        "out_json = Path(sys.argv[2])\n"
        "out_bin = Path(sys.argv[3])\n"
        "shard_dirs = [Path(p) for p in sys.argv[4:]]\n"
        "hb = hashlib.sha256()\n"
        "with large_b.open('rb') as fh:\n"
        "    for chunk in iter(lambda: fh.read(262144), b''):\n"
        "        hb.update(chunk)\n"
        "shards = []\n"
        "h_all = hashlib.sha256(hb.hexdigest().encode('utf-8'))\n"
        "for sd in shard_dirs:\n"
        "    for p in sorted(sd.glob('*.json')):\n"
        "        shards.append(json.loads(p.read_text(encoding='utf-8')))\n"
        "    for p in sorted(sd.glob('*.bin')):\n"
        "        h_all.update(p.read_bytes())\n"
        "digest = h_all.hexdigest()\n"
        "combined = {\n"
        "    'large_b_sha256': hb.hexdigest(),\n"
        "    'shards': shards,\n"
        "    'combined_digest': digest,\n"
        "}\n"
        "out_json.write_text(json.dumps(combined, indent=2, sort_keys=True) + '\\n', encoding='utf-8')\n"
        "out_bin.write_bytes(hashlib.shake_256(digest.encode('utf-8')).digest(512 * 1024))\n",
        encoding="utf-8",
    )

    for idx in range(NUM_SHARDS):
        (dest / f"shard_{idx}.txt").write_text(f"shard-{idx}-rev=0\n", encoding="utf-8")

    # Construct BUILD.anneal
    blocks: list[str] = [
        f'genrule(\n'
        f'    name = "large_a",\n'
        f'    srcs = ["gen_large.py"],\n'
        f'    outs = ["large_a.bin"],\n'
        f'    toolchains = ["python", "posix-runtime"],\n'
        f'    cmd = "python3 gen_large.py large-blob-a-v1 {large_file_mib} large_a.bin",\n'
        f'    deterministic = True,\n'
        f')',
        f'genrule(\n'
        f'    name = "large_b",\n'
        f'    srcs = ["gen_large.py"],\n'
        f'    outs = ["large_b.bin"],\n'
        f'    toolchains = ["python", "posix-runtime"],\n'
        f'    cmd = "python3 gen_large.py large-blob-b-v1 {large_file_mib} large_b.bin",\n'
        f'    deterministic = True,\n'
        f')',
        'genrule(\n'
        '    name = "large_bundle",\n'
        '    srcs = ["bundle_large.py", "large_leaf.txt"],\n'
        '    deps = {"//:large_a": "large_a.bin", "//:large_b": "large_b.bin"},\n'
        '    outs = ["large_manifest.json", "large_out.bin"],\n'
        '    toolchains = ["python", "posix-runtime"],\n'
        '    cmd = "python3 bundle_large.py large_a.bin large_b.bin large_leaf.txt large_manifest.json large_out.bin",\n'
        '    deterministic = True,\n'
        ')',
        f'genrule(\n'
        f'    name = "asset_tree",\n'
        f'    srcs = ["gen_tree.py"],\n'
        f'    out_dirs = ["assets"],\n'
        f'    toolchains = ["python", "posix-runtime"],\n'
        f'    cmd = "python3 gen_tree.py assets {tree_files}",\n'
        f'    deterministic = True,\n'
        f')',
        f'genrule(\n'
        f'    name = "tree_bundle",\n'
        f'    srcs = ["consume_tree.py", "tree_leaf.txt"],\n'
        f'    deps = {{"//:asset_tree": "assets_in"}},\n'
        f'    outs = ["tree_summary.json"],\n'
        f'    out_dirs = ["processed"],\n'
        f'    toolchains = ["python", "posix-runtime"],\n'
        f'    cmd = "python3 consume_tree.py assets_in tree_leaf.txt tree_summary.json processed {tree_out_files}",\n'
        f'    deterministic = True,\n'
        f')',
    ]

    for idx in range(NUM_SHARDS):
        blocks.append(
            f'genrule(\n'
            f'    name = "shard_{idx}",\n'
            f'    srcs = ["build_shard.py", "shard_{idx}.txt"],\n'
            f'    deps = {{"//:large_a": "large_a.bin", "//:asset_tree": "assets_in"}},\n'
            f'    outs = ["shard_{idx}.json", "shard_{idx}.bin"],\n'
            f'    toolchains = ["python", "posix-runtime"],\n'
            f'    cmd = "python3 build_shard.py {idx} shard_{idx}.txt large_a.bin assets_in shard_{idx}.json shard_{idx}.bin",\n'
            f'    deterministic = True,\n'
            f')'
        )

    mixed_deps = ['"//:large_b": "large_b.bin"'] + [
        f'"//:shard_{i}": "shard_{i}_out"' for i in range(NUM_SHARDS)
    ]
    mixed_args = " ".join(f"shard_{i}_out" for i in range(NUM_SHARDS))
    blocks.append(
        'genrule(\n'
        '    name = "mixed_bundle",\n'
        '    srcs = ["combine_mixed.py"],\n'
        '    deps = {\n'
        + "".join(f"        {dep},\n" for dep in mixed_deps)
        + '    },\n'
        '    outs = ["mixed_manifest.json", "mixed_out.bin"],\n'
        '    toolchains = ["python", "posix-runtime"],\n'
        f'    cmd = "python3 combine_mixed.py large_b.bin mixed_manifest.json mixed_out.bin {mixed_args}",\n'
        '    deterministic = True,\n'
        ')'
    )

    (dest / "BUILD.anneal").write_text("\n\n".join(blocks) + "\n", encoding="utf-8")
    _init_deterministic_git_repo(dest)


def apply_large_leaf_edit(ws: Path, *, revision: int) -> None:
    (ws / "large_leaf.txt").write_text(f"large-leaf-rev={revision}\n", encoding="utf-8")


def reset_large_leaf_edit(ws: Path) -> None:
    (ws / "large_leaf.txt").write_text("large-leaf-rev=0\n", encoding="utf-8")


def apply_tree_leaf_edit(ws: Path, *, revision: int) -> None:
    (ws / "tree_leaf.txt").write_text(f"tree-leaf-rev={revision}\n", encoding="utf-8")


def reset_tree_leaf_edit(ws: Path) -> None:
    (ws / "tree_leaf.txt").write_text("tree-leaf-rev=0\n", encoding="utf-8")


def apply_shard_edit(ws: Path, *, shard_idx: int, revision: int) -> None:
    (ws / f"shard_{shard_idx}.txt").write_text(
        f"shard-{shard_idx}-rev={revision}\n", encoding="utf-8"
    )


def cas_blob_path(store_dir: Path, digest: str) -> Path:
    """Return `<store_dir>/objects/<digest[:2]>/<digest[2:]>`."""
    clean = digest.strip().lower()
    if len(clean) != 64:
        raise ValueError(f"Expected 64-hex SHA-256 digest, got {digest!r}")
    return store_dir / "objects" / clean[:2] / clean[2:]


def decode_tree_manifest(data: bytes) -> list[dict[str, Any]]:
    """Decode an `anneal-tree-v1\\n` canonical tree manifest blob into entries."""
    if not data.startswith(TREE_MAGIC):
        raise ValueError("Missing anneal-tree-v1 header")
    pos = len(TREE_MAGIC)
    total = len(data)

    def _take(n: int) -> bytes:
        nonlocal pos
        if pos + n > total:
            raise ValueError("Truncated tree manifest")
        chunk = data[pos : pos + n]
        pos += n
        return chunk

    def _u8() -> int:
        return _take(1)[0]

    def _u64() -> int:
        return struct.unpack("<Q", _take(8))[0]

    def _bytes() -> bytes:
        return _take(_u64())

    count = _u64()
    entries: list[dict[str, Any]] = []
    for _ in range(count):
        path = _bytes().decode("utf-8", errors="replace")
        tag = _u8()
        if tag == 0:
            entries.append({"path": path, "kind": "dir"})
        elif tag == 1:
            exe_flag = _u8()
            if exe_flag not in (0, 1):
                raise ValueError(f"Invalid executable flag {exe_flag}")
            digest_hex = _take(32).hex()
            entries.append(
                {
                    "path": path,
                    "kind": "file",
                    "executable": bool(exe_flag),
                    "digest": digest_hex,
                }
            )
        elif tag == 2:
            target = _bytes().decode("utf-8", errors="replace")
            entries.append({"path": path, "kind": "symlink", "target": target})
        else:
            raise ValueError(f"Invalid tree entry tag {tag}")

    if pos != total:
        raise ValueError("Trailing bytes in tree manifest")
    return entries


def query_target_outputs_detailed(
    *,
    anneal_bin: Path,
    ws: Path,
    store_dir: Path,
    tmpdir: Path,
    target: str,
) -> list[dict[str, Any]]:
    """Return normalized list of `{path, kind, digest, bytes}` from `anneal outputs --json`."""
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
        return []
    try:
        data = json.loads(proc.stdout)
    except json.JSONDecodeError:
        return []
    raw_outputs = data.get("outputs")
    result: list[dict[str, Any]] = []
    if isinstance(raw_outputs, list):
        for item in raw_outputs:
            if not isinstance(item, dict):
                continue
            path = item.get("path") or item.get("name") or item.get("output")
            digest = item.get("digest") or item.get("sha256")
            kind = item.get("kind") or "file"
            if isinstance(path, str) and isinstance(digest, str):
                result.append(
                    {
                        "path": path,
                        "kind": str(kind),
                        "digest": digest.lower(),
                        "bytes": item.get("bytes"),
                    }
                )
    elif isinstance(raw_outputs, dict):
        for path, val in sorted(raw_outputs.items()):
            if isinstance(val, str):
                result.append({"path": path, "kind": "file", "digest": val.lower(), "bytes": None})
            elif isinstance(val, dict):
                digest = val.get("digest") or val.get("sha256")
                if isinstance(digest, str):
                    result.append(
                        {
                            "path": path,
                            "kind": str(val.get("kind") or "file"),
                            "digest": digest.lower(),
                            "bytes": val.get("bytes"),
                        }
                    )
    result.sort(key=lambda r: r["path"])
    return result


def outputs_to_digest_map(outputs: list[dict[str, Any]]) -> dict[str, str]:
    return {item["path"]: item["digest"] for item in outputs}


def verify_cas_outputs_on_disk(
    store_dir: Path,
    outputs: list[dict[str, Any]],
) -> dict[str, Any]:
    """Directly SHA-256 verify every output blob (and every tree member blob) on disk."""
    checked_blobs = 0
    checked_tree_files = 0
    corrupt_blobs: list[str] = []
    missing_blobs: list[str] = []
    manifest_errors: list[str] = []

    for item in outputs:
        digest = item["digest"]
        kind = item.get("kind", "file")
        blob = cas_blob_path(store_dir, digest)
        if not blob.is_file():
            missing_blobs.append(f"{item['path']}:{digest[:16]}")
            continue
        actual_sha = sha256_file(blob)
        checked_blobs += 1
        if actual_sha != digest:
            corrupt_blobs.append(
                f"{item['path']}:expected={digest[:16]},actual={actual_sha[:16]}"
            )
            continue
        if kind == "tree":
            try:
                entries = decode_tree_manifest(blob.read_bytes())
            except Exception as exc:  # noqa: BLE001
                manifest_errors.append(f"{item['path']}:{exc}")
                continue
            for entry in entries:
                if entry.get("kind") != "file":
                    continue
                mdigest = entry["digest"]
                mblob = cas_blob_path(store_dir, mdigest)
                if not mblob.is_file():
                    missing_blobs.append(f"{item['path']}/{entry['path']}:{mdigest[:16]}")
                    continue
                msha = sha256_file(mblob)
                checked_tree_files += 1
                if msha != mdigest:
                    corrupt_blobs.append(
                        f"{item['path']}/{entry['path']}:expected={mdigest[:16]},actual={msha[:16]}"
                    )

    ok = not (corrupt_blobs or missing_blobs or manifest_errors) and len(outputs) > 0
    return {
        "disk_blobs_ok": ok,
        "checked_output_blobs": checked_blobs,
        "checked_tree_member_blobs": checked_tree_files,
        "corrupt_blobs": corrupt_blobs[:10],
        "missing_blobs": missing_blobs[:10],
        "manifest_errors": manifest_errors[:10],
    }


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
            "checked_outputs": 0,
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


def verify_target_outputs_deep(
    *,
    anneal_bin: Path,
    ws: Path,
    store_dir: Path,
    tmpdir: Path,
    target: str,
    control_digests: dict[str, str],
) -> dict[str, Any]:
    """Verify both output digest map match AND actual on-disk CAS blob SHA-256 bytes."""
    detailed = query_target_outputs_detailed(
        anneal_bin=anneal_bin,
        ws=ws,
        store_dir=store_dir,
        tmpdir=tmpdir,
        target=target,
    )
    digest_map = outputs_to_digest_map(detailed)
    map_verdict = verify_outputs_match(digest_map, control_digests)
    disk_verdict = verify_cas_outputs_on_disk(store_dir, detailed)
    matched = bool(map_verdict["matched"] and disk_verdict["disk_blobs_ok"])
    return {
        "matched": matched,
        "map_matched": map_verdict["matched"],
        "disk_blobs_ok": disk_verdict["disk_blobs_ok"],
        "checked_outputs": map_verdict["checked_outputs"],
        "checked_output_blobs": disk_verdict["checked_output_blobs"],
        "checked_tree_member_blobs": disk_verdict["checked_tree_member_blobs"],
        "missing_keys": map_verdict["missing_keys"],
        "extra_keys": map_verdict["extra_keys"],
        "mismatched_keys": map_verdict["mismatched_keys"],
        "corrupt_blobs": disk_verdict["corrupt_blobs"],
        "missing_blobs": disk_verdict["missing_blobs"],
        "manifest_errors": disk_verdict["manifest_errors"],
        "outputs": digest_map,
    }


def flip_one_byte_preserving_size(path: Path, offset: int | None = None) -> tuple[str, str]:
    """Flip 1 byte in `path` without changing size or permissions; returns `(old_sha, new_sha)`."""
    data = bytearray(path.read_bytes())
    if not data:
        raise ValueError(f"Cannot flip byte in empty file: {path}")
    old_sha = sha256_file(path)
    idx = (len(data) // 2) if offset is None else (offset % len(data))
    orig_mode = path.stat().st_mode
    try:
        os.chmod(path, orig_mode | 0o200)
        data[idx] ^= 0xFF
        path.write_bytes(bytes(data))
    finally:
        try:
            os.chmod(path, orig_mode)
        except OSError:
            pass
    new_sha = sha256_file(path)
    return old_sha, new_sha


def run_process_measured(
    cmd: list[str],
    *,
    cwd: Path,
    env: dict[str, str],
    timeout_s: int = 240,
    pid_sink: list[int] | None = None,
) -> dict[str, Any]:
    """Execute a subprocess and capture wall clock, user/sys CPU, and peak RSS via wait4."""
    return _process.run_process_measured(cmd, cwd=cwd, env=env, timeout_s=timeout_s, pid_sink=pid_sink)


class ConcurrentRssMonitor(_process.ConcurrentRssMonitor):
    """Background sampler tracking aggregate RSS of concurrent worker process trees."""

    def __init__(self, pid_provider: Any, interval_s: float = 0.02) -> None:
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
        store_subdirs={"store_trees": "trees"},
        include_quarantined_keys=False,
    )
