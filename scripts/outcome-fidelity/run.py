#!/usr/bin/env python3
"""Outcome-fidelity replay for digest-pinned GitHub archives.

For each pin, an independent oracle indexes the archive *without extracting
it* (regular-file SHA-256, executable bit, symlink text) and classifies each
symlink as contained or unsafe by resolving it physically against the
archive's own index. Each Anneal binary then materializes the same
`github_repository` into a private scratch checkout. The harness compares
that checkout with the oracle, runs `materialize --check`, and, for pins
that declare one, a dependency-free upstream test file both natively in the
checkout and inside an Anneal sandbox.

Run inside `nix develop` (for ANNEAL_TOOLCHAIN_MANIFEST and node):

    python3 -B scripts/outcome-fidelity/run.py \
        --baseline target/outcomes/before/anneal --candidate target/debug/anneal \
        --scratch target/outcomes/fidelity --out docs/benchmarks/outcome-fidelity.jsonl

The native test executes pinned upstream fixture code on the host. Only pins
reviewed below carry one.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import posixpath
import shutil
import stat
import subprocess
import sys
import tarfile
import time
import urllib.request
from pathlib import Path

PINS = [
    {
        # Reviewed: tests/fixtures/pm is a small commander CLI and pm-install
        # prints `install`. The test file uses node:test with no packages.
        "id": "commander",
        "repo": "tj/commander.js",
        "rev": "6d7d1143f1a681dae2116f216cf255212a6208f8",
        "sha256": "891ade0f6b1c279093210e2f896e9a99f0f182b90dc3c84f5b103e0cefe7dfb7",
        "upstream_test": "tests/command.executableSubcommand.lookup.test.js",
    },
    {
        "id": "serde",
        "repo": "serde-rs/serde",
        "rev": "0233d417233589e5429d6235cacdb93d738d543a",
        "sha256": "df0187f790a2cfba71559626c76e7685e825ecbd1e336cb8824826fcc91c5d53",
    },
    {
        "id": "ripgrep",
        "repo": "BurntSushi/ripgrep",
        "rev": "3e85c6c148fdce38a99ceeb9d2780dc7b03b4a4f",
        "sha256": "4941908703b03d836d49aba11fc4ac12d919969b0bb4b53894ce7d55b4716999",
    },
    {
        "id": "clap",
        "repo": "clap-rs/clap",
        "rev": "275db34ea9ac56b0f07bba784ab77a535bb492cc",
        "sha256": "1a5d8c59e7ffd921a083abfd63b2017eea5ecac7c2852d3f0cab4fe5301b421b",
    },
]

CHECKOUT = "checkout"
MAX_HOPS = 40


class FidelityError(Exception):
    pass


# --- Oracle -----------------------------------------------------------------

Index = dict  # rel path -> ("file", sha256, executable) | ("link", target)


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def archive_index(archive: Path) -> Index:
    """Index a GitHub tarball by streaming it; nothing is written to disk."""
    entries: Index = {}
    prefix = None
    with tarfile.open(archive, mode="r|gz") as stream:
        for item in stream:
            if item.type == tarfile.XGLTYPE or item.name == "pax_global_header":
                continue
            top, _, name = item.name.partition("/")
            if prefix is None:
                prefix = top
            if top != prefix or top in ("", ".", ".."):
                raise FidelityError("invalid GitHub archive prefix")
            name = name.rstrip("/")
            if not name or item.isdir():
                continue
            if any(part in ("", ".", "..") for part in name.split("/")) or name in entries:
                raise FidelityError(f"invalid or duplicate member {name!r}")
            if item.issym():
                entries[name] = ("link", item.linkname)
            elif item.isfile():
                with stream.extractfile(item) as src:
                    entries[name] = ("file", sha256_bytes(src.read()), bool(item.mode & 0o111))
            else:
                raise FidelityError(f"unsupported member type for {name!r}")
    return entries


def link_risk(index: Index, link: str, target: str) -> str | None:
    """Resolve a link physically against the archive index (independent of Anneal)."""
    if not target or "\0" in target:
        return "malformed"
    if target.startswith("/"):
        return "absolute"
    cur = [p for p in posixpath.dirname(link).split("/") if p]
    pending = target.split("/")
    hops = 0
    while pending:
        part = pending.pop(0)
        if part in ("", "."):
            continue
        if part == "..":
            if not cur:
                return "escapes"
            cur.pop()
            continue
        cur.append(part)
        node = index.get("/".join(cur))
        if node and node[0] == "link":
            hops += 1
            if hops > MAX_HOPS:
                return "loop"
            cur.pop()
            nxt = node[1]
            if not nxt or "\0" in nxt:
                return "malformed"
            if nxt.startswith("/"):
                return "absolute"
            pending = nxt.split("/") + pending
        elif node and node[0] == "file" and pending:
            return None
    return None


def checkout_index(root: Path) -> Index:
    entries: Index = {}
    for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
        base = Path(dirpath)
        for name in list(dirnames) + filenames:
            path = base / name
            rel = path.relative_to(root).as_posix()
            st = path.lstat()
            if stat.S_ISLNK(st.st_mode):
                entries[rel] = ("link", os.readlink(path))
                if name in dirnames:
                    dirnames.remove(name)
            elif stat.S_ISREG(st.st_mode):
                entries[rel] = ("file", sha256_file(path), bool(st.st_mode & 0o111))
    return entries


def compare(expected: Index, actual: Index) -> dict:
    files = {k: v for k, v in expected.items() if v[0] == "file"}
    links = {k: v for k, v in expected.items() if v[0] == "link"}
    safe = {k: v for k, v in links.items() if link_risk(expected, k, v[1]) is None}
    unsafe = {k: link_risk(expected, k, v[1]) for k, v in links.items() if k not in safe}
    bytes_match = sum(1 for k, v in files.items() if actual.get(k, (None,))[:2] == v[:2])
    exec_expected = sum(1 for v in files.values() if v[2])
    exec_match = sum(
        1 for k, v in files.items() if v[2] and actual.get(k) == v
    )
    mode_mismatch = sorted(
        k for k, v in files.items() if k in actual and actual[k][:2] == v[:2] and actual[k] != v
    )
    links_exact = sum(1 for k, v in safe.items() if actual.get(k) == v)
    unsafe_present = sorted(k for k in unsafe if k in actual)
    extra = sorted(k for k in actual if k not in expected)
    return {
        "files": len(files),
        "files_bytes_match": bytes_match,
        "exec_expected": exec_expected,
        "exec_match": exec_match,
        "mode_mismatch": mode_mismatch[:10],
        "links": len(links),
        "links_contained": len(safe),
        "links_exact": links_exact,
        "links_unsafe": {k: unsafe[k] for k in sorted(unsafe)},
        "unsafe_present": unsafe_present,
        "extra": extra[:10],
        "exact": bytes_match == len(files)
        and exec_match == exec_expected
        and not mode_mismatch
        and links_exact == len(safe)
        and not unsafe_present
        and not extra,
    }


# --- Harness ----------------------------------------------------------------


def fetch(pin: dict, archives: Path) -> Path:
    path = archives / f"{pin['id']}.tar.gz"
    if not (path.is_file() and sha256_file(path) == pin["sha256"]):
        url = f"https://codeload.github.com/{pin['repo']}/tar.gz/{pin['rev']}"
        tmp = path.with_suffix(".part")
        with urllib.request.urlopen(url, timeout=120) as resp, tmp.open("wb") as out:
            shutil.copyfileobj(resp, out)
        if sha256_file(tmp) != pin["sha256"]:
            tmp.unlink()
            raise FidelityError(f"{pin['id']}: archive digest mismatch")
        tmp.replace(path)
    return path


def build_file(pin: dict) -> str:
    text = (
        "# Scratch wrapper written by scripts/outcome-fidelity/run.py.\n"
        "github_repository(\n"
        '    name = "pin",\n'
        f'    repo = "{pin["repo"]}",\n'
        f'    rev = "{pin["rev"]}",\n'
        f'    sha256 = "{pin["sha256"]}",\n'
        ")\n\n"
        "command_test(\n"
        '    name = "checkout",\n'
        f'    deps = {{"//:pin": "{CHECKOUT}"}},\n'
        '    cmd = "exit 1",\n'
        ")\n"
    )
    if pin.get("upstream_test"):
        text += (
            "\ncommand_test(\n"
            '    name = "upstream_test",\n'
            '    deps = {"//:pin": "repo"},\n'
            '    toolchains = ["node"],\n'
            f'    cmd = "cd repo && node --test {pin["upstream_test"]}",\n'
            ")\n"
        )
    return text


def clean_env(ws: Path, store: Path) -> dict:
    env = {k: v for k, v in os.environ.items() if not k.startswith(("ANNEAL_", "GIT_"))}
    if os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST"):
        env["ANNEAL_TOOLCHAIN_MANIFEST"] = os.environ["ANNEAL_TOOLCHAIN_MANIFEST"]
    env["ANNEAL_STORE_DIR"] = str(store)
    tmp = ws.parent / "tmp"
    tmp.mkdir(exist_ok=True)
    env["TMPDIR"] = str(tmp)
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env["GIT_CEILING_DIRECTORIES"] = str(ws.parent)
    env["GIT_TERMINAL_PROMPT"] = "0"
    return env


def run(argv: list, env: dict, cwd: Path, timeout: int) -> tuple[int, str, str, int]:
    start = time.monotonic()
    proc = subprocess.run(argv, env=env, cwd=cwd, capture_output=True, text=True, timeout=timeout)
    return proc.returncode, proc.stdout, proc.stderr, int((time.monotonic() - start) * 1000)


def du_mib(path: Path) -> float:
    total = 0
    for dirpath, _, filenames in os.walk(path, followlinks=False):
        for name in filenames:
            try:
                total += os.lstat(os.path.join(dirpath, name)).st_blocks * 512
            except FileNotFoundError:
                pass
    return round(total / (1 << 20), 1)


def node_counts(out: str) -> dict:
    counts = {}
    for line in out.splitlines():
        parts = line.strip().split()
        if len(parts) == 3 and parts[0] in ("#", "ℹ") and parts[1] in ("pass", "fail", "tests"):
            counts[parts[1]] = int(parts[2])
    return counts


def survey(pin: dict, cohort: str, binary: Path, scratch: Path, expected: Index, cap: float) -> dict:
    base = scratch / cohort / pin["id"]
    shutil.rmtree(base, ignore_errors=True)
    ws = base / "ws"
    store = base / "store"
    ws.mkdir(parents=True)
    (ws / "BUILD").write_text(build_file(pin))
    (ws / ".gitignore").write_text(f"/{CHECKOUT}/\n")
    env = clean_env(ws, store)
    for args in (["init", "-q"], ["add", "BUILD", ".gitignore"]):
        subprocess.run(["git", *args], cwd=ws, env=env, check=True, capture_output=True)
    row = {"repo": pin["repo"], "rev": pin["rev"][:12], "cohort": cohort}
    anneal = [str(binary.resolve()), "--workspace-root", str(ws)]
    rc, out, err, ms = run([*anneal, "materialize", "//:checkout"], env, ws, 900)
    skipped = [line.split()[1] for line in err.splitlines() if line.strip().startswith("skipped")]
    row["materialize"] = {"rc": rc, "wall_ms": ms, "skipped_unsafe": len(skipped)}
    if rc != 0:
        row["materialize"]["stderr_tail"] = err[-400:].replace(str(base), "<scratch>")
    row["fidelity"] = compare(expected, checkout_index(ws / CHECKOUT)) if (ws / CHECKOUT).is_dir() else None
    rc, out, _, _ = run([*anneal, "materialize", "//:checkout", "--check"], env, ws, 900)
    row["check"] = {"rc": rc, "stale": sum(1 for l in out.splitlines() if "STALE" in l)}
    if pin.get("upstream_test") and (ws / CHECKOUT).is_dir():
        host_env = {"PATH": os.environ["PATH"], "HOME": str(base / "tmp"), "TMPDIR": str(base / "tmp")}
        rc, out, err, ms = run(["node", "--test", pin["upstream_test"]], host_env, ws / CHECKOUT, 120)
        row["native_upstream_test"] = {"rc": rc, **node_counts(out + err)}
        rc, out, err, ms = run([*anneal, "test", "//:upstream_test"], env, ws, 900)
        row["sandbox_upstream_test"] = {"rc": rc, "wall_ms": ms}
        if rc != 0:
            row["sandbox_upstream_test"]["tail"] = (out + err)[-600:].replace(str(base), "<scratch>")
    row["scratch_mib"] = du_mib(base)
    if row["scratch_mib"] > cap:
        raise FidelityError(f"scratch {row['scratch_mib']} MiB exceeds cap {cap} MiB")
    run([*anneal, "materialize", "--clean"], env, ws, 300)
    for root, dirs, _ in os.walk(base):
        for d in dirs:
            p = Path(root) / d
            if not p.is_symlink():
                p.chmod(0o755)
    shutil.rmtree(base)
    return row


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--baseline", type=Path, required=True)
    ap.add_argument("--candidate", type=Path, required=True)
    ap.add_argument("--scratch", type=Path, default=Path("target/outcomes/fidelity"))
    ap.add_argument("--max-scratch-mib", type=float, default=600)
    ap.add_argument("--only", default="")
    ap.add_argument("--out", type=Path)
    args = ap.parse_args()
    if not os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST"):
        raise FidelityError("ANNEAL_TOOLCHAIN_MANIFEST is not set; run inside `nix develop`")
    pins = [p for p in PINS if not args.only or p["id"] in args.only.split(",")]
    args.scratch = args.scratch.resolve()
    archives = args.scratch / "archives"
    archives.mkdir(parents=True, exist_ok=True)
    meta = {
        "platform": f"{platform.system().lower()}-{platform.machine()}",
        "binaries": {
            name: {"name": path.name, "sha256": sha256_file(path)[:12]}
            for name, path in (("baseline", args.baseline), ("candidate", args.candidate))
        },
    }
    rows = []
    for pin in pins:
        expected = archive_index(fetch(pin, archives))
        for cohort, binary in (("baseline", args.baseline), ("candidate", args.candidate)):
            row = survey(pin, cohort, binary, args.scratch, expected, args.max_scratch_mib)
            rows.append(row)
            fid = row["fidelity"] or {}
            print(
                f"{pin['id']:10} {cohort:9} rc={row['materialize']['rc']} "
                f"bytes={fid.get('files_bytes_match')}/{fid.get('files')} "
                f"exec={fid.get('exec_match')}/{fid.get('exec_expected')} "
                f"links={fid.get('links_exact')}/{fid.get('links_contained')} "
                f"unsafe_present={len(fid.get('unsafe_present', []))} exact={fid.get('exact')} "
                f"check={row['check']['rc']} native={row.get('native_upstream_test')} "
                f"sandbox={row.get('sandbox_upstream_test', {}).get('rc')}",
                flush=True,
            )
    shutil.rmtree(archives)
    if args.out:
        with args.out.open("w") as f:
            f.write(json.dumps({"meta": meta}) + "\n")
            for row in rows:
                f.write(json.dumps(row, sort_keys=True) + "\n")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except FidelityError as e:
        print(f"error: {e}", file=sys.stderr)
        sys.exit(2)
