#!/usr/bin/env python3
"""Compare pnpm installation-sharing designs with real pnpm.

Run inside `nix develop`. The script builds a synthetic registry offline
and seeds a pnpm store with `pnpm fetch`, as Anneal's store-seed action
does. It then provisions N worktrees in two ways:

  store-only  every worktree copies the seed and runs its own
              `pnpm install --offline --frozen-lockfile`;
  portable    one install runs Anneal's own portable rewrite, taken
              verbatim from crates/anneal-rules/src/pnpm_workspace.rs,
              and each worktree receives a copy-on-write clone of
              node_modules, as a snapshot restore would.

Each worktree then runs a bin from the root and from a member through
`pnpm run`, after the install directory has been deleted. The script also
installs in two different directories and checks the portable trees are
byte-identical, including symlink targets. Results go to stdout as JSON
lines. Use a scratch directory; everything is deleted on success.
"""

import argparse
import base64
import hashlib
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import time
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
RULE = REPO / "crates/anneal-rules/src/pnpm_workspace.rs"


def portable_js() -> str:
    text = RULE.read_text()
    match = re.search(r'const PORTABLE_MODULES: &str = r##"(.*?)"##;', text, re.S)
    if not match:
        sys.exit("PORTABLE_MODULES not found in pnpm_workspace.rs")
    return match.group(1)


def tgz(name: str, files: dict) -> bytes:
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz", format=tarfile.USTAR_FORMAT) as tar:
        for rel, body in sorted(files.items()):
            data = body.encode()
            info = tarfile.TarInfo(f"package/{rel}")
            info.size, info.mode, info.mtime = len(data), 0o644, 0
            tar.addfile(info, io.BytesIO(data))
    return buf.getvalue()


def registry(count: int, bins: int, out: Path):
    """Packages p0..pN; each depends on up to two earlier ones."""
    out.mkdir(parents=True)
    packages, snapshots = [], []
    for i in range(count):
        deps = {f"p{j}": "1.0.0" for j in (i // 2, i // 3) if j < i}
        manifest = {"name": f"p{i}", "version": "1.0.0", "main": "index.js"}
        if deps:
            manifest["dependencies"] = deps
        files = {"index.js": f"module.exports = {i};\n"}
        if i < bins:
            manifest["bin"] = {f"bin{i}": "cli.js"}
            # Phantom import, resolved through pnpm's hoisted directory.
            files["cli.js"] = "console.log('ok', require('p0'));\n"
        files["package.json"] = json.dumps(manifest)
        data = tgz(f"p{i}", files)
        (out / f"p{i}.tgz").write_bytes(data)
        sri = "sha512-" + base64.b64encode(hashlib.sha512(data).digest()).decode()
        has_bin = "\n    hasBin: true" if i < bins else ""
        packages.append(
            f"  p{i}@1.0.0:\n    resolution: {{integrity: {sri}, "
            f"tarball: http://registry.invalid/p{i}.tgz}}{has_bin}\n"
        )
        if deps:
            lines = "".join(f"      {k}: 1.0.0\n" for k in deps)
            snapshots.append(f"  p{i}@1.0.0:\n    dependencies:\n{lines}")
        else:
            snapshots.append(f"  p{i}@1.0.0: {{}}\n")
    return "\n".join(packages), "\n".join(snapshots)


def workspace(root: Path, count: int, bins: int, members: int, lock_parts):
    packages, snapshots = lock_parts
    top = [f"p{i}" for i in range(count - 1, count - 40, -1)] + [f"p{i}" for i in range(bins)]
    top = sorted(set(top), key=lambda n: int(n[1:]))
    deps = {n: "1.0.0" for n in top}
    names = [f"m{k}" for k in range(members)]
    root.mkdir(parents=True)
    (root / "package.json").write_text(json.dumps({
        "name": "root", "private": True,
        "dependencies": {**deps, **{m: "workspace:*" for m in names}},
        "scripts": {"smoke": "bin0 && bin1"},
    }))
    (root / "pnpm-workspace.yaml").write_text("packages:\n  - packages/*\n")
    importers = ["  .:\n    dependencies:\n" + "".join(
        f"      {n}:\n        specifier: 1.0.0\n        version: 1.0.0\n" for n in top
    ) + "".join(
        f"      {m}:\n        specifier: workspace:*\n        version: link:packages/{m}\n"
        for m in names
    )]
    for m in names:
        member = root / "packages" / m
        member.mkdir(parents=True)
        (member / "package.json").write_text(json.dumps({
            "name": m, "version": "0.0.0",
            "dependencies": {"p0": "1.0.0", "p1": "1.0.0"},
            "scripts": {"smoke": "bin0"},
        }))
        importers.append(
            f"  packages/{m}:\n    dependencies:\n"
            "      p0:\n        specifier: 1.0.0\n        version: 1.0.0\n"
            "      p1:\n        specifier: 1.0.0\n        version: 1.0.0\n"
        )
    (root / "pnpm-lock.yaml").write_text(
        "lockfileVersion: '9.0'\n\nsettings:\n  autoInstallPeers: true\n"
        "  excludeLinksFromLockfile: false\n\nimporters:\n\n"
        + "\n".join(importers) + "\npackages:\n\n" + packages
        + "\nsnapshots:\n\n" + snapshots
    )


def env(home: Path):
    e = {k: v for k, v in os.environ.items() if k in ("PATH", "TMPDIR", "LANG")}
    e.update(HOME=str(home), XDG_CONFIG_HOME=str(home / ".config"),
             XDG_CACHE_HOME=str(home / ".cache"), npm_config_update_notifier="false",
             npm_config_store_dir=".pnpm-store", pnpm_config_verify_deps_before_run="false")
    return e


def run(cmd, cwd, e, **kw):
    subprocess.run(cmd, cwd=cwd, env=e, check=True, stdout=subprocess.DEVNULL,
                   stderr=subprocess.PIPE, **kw)


def pnpm():
    return ["node", shutil.which("pnpm")]


def clone(src: Path, dst: Path):
    # Copy-on-write where the filesystem has it, as the install's seed copy
    # and a snapshot restore do. Symlinks keep their relative targets.
    subprocess.run(["node", "-e", "require('node:fs').cpSync(process.argv[1], process.argv[2], "
                    "{recursive: true, verbatimSymlinks: true, "
                    "mode: require('node:fs').constants.COPYFILE_FICLONE})",
                    str(src), str(dst)], check=True)


def seed(scratch: Path, ws: Path, tarballs: Path, e):
    work = scratch / "seed"
    shutil.copytree(ws, work)
    (work / ".anneal-npm").mkdir()
    lock = (work / "pnpm-lock.yaml").read_text()
    for path in tarballs.iterdir():
        shutil.copy(path, work / ".anneal-npm" / path.name)
        lock = lock.replace(f"http://registry.invalid/{path.name}", f"file:.anneal-npm/{path.name}")
    (work / "pnpm-lock.yaml").write_text(lock)
    run([*pnpm(), "fetch", "--offline", "--ignore-scripts", "--store-dir=.pnpm-store"], work, e)
    return work / ".pnpm-store"


REWRITE = []


def install(target: Path, ws: Path, store: Path, e, js=None):
    shutil.copytree(ws, target)
    clone(store, target / ".pnpm-store")
    subprocess.run(["chmod", "-R", "u+w", str(target / ".pnpm-store")], check=True)
    run([*pnpm(), "install", "--offline", "--frozen-lockfile", "--ignore-scripts",
         "--store-dir=.pnpm-store"], target, e)
    modules = ["node_modules"] + [f"packages/{p.name}/node_modules"
                                  for p in sorted((target / "packages").iterdir())]
    if js is not None:
        t = time.perf_counter()
        run(["node", "-", shutil.which("sh"), "1", *modules], target, e, input=js.encode())
        REWRITE.append(time.perf_counter() - t)
    return modules


def tree_digest(root: Path, modules):
    h = hashlib.sha256()
    for top in modules:
        for dirpath, dirnames, filenames in os.walk(root / top):
            dirnames.sort()
            for name in sorted(dirnames + filenames):
                p = Path(dirpath) / name
                h.update(str(p.relative_to(root)).encode() + b"\0")
                if p.is_symlink():
                    h.update(b"L" + os.readlink(p).encode())
                elif p.is_file():
                    h.update(b"F" + p.read_bytes())
    return h.hexdigest()


def leaks(root: Path, modules, needle: str):
    found = []
    for top in modules:
        for dirpath, dirnames, filenames in os.walk(root / top):
            if (Path(dirpath) / "package.json").exists():
                dirnames[:] = [d for d in dirnames if d == "node_modules"]
            for name in filenames:
                p = Path(dirpath) / name
                if not p.is_symlink() and needle in p.read_text(errors="replace"):
                    found.append(str(p.relative_to(root)))
    return found


def smoke(tree: Path, members, e):
    run([*pnpm(), "run", "smoke"], tree, e)
    for m in members:
        run([*pnpm(), "run", "smoke"], tree / "packages" / m, e)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--scratch", type=Path, required=True)
    ap.add_argument("--worktrees", type=int, default=30)
    ap.add_argument("--packages", type=int, default=400)
    ap.add_argument("--bins", type=int, default=20)
    ap.add_argument("--members", type=int, default=4)
    args = ap.parse_args()
    scratch = args.scratch.resolve()
    if scratch.exists():
        sys.exit(f"{scratch} exists; pass a new directory")
    scratch.mkdir(parents=True)
    e = env(scratch / "home")
    js = portable_js()
    version = subprocess.run([*pnpm(), "--version"], capture_output=True, text=True, env=e).stdout.strip()
    base = {"pnpm": version, "packages": args.packages, "bins": args.bins,
            "members": args.members, "worktrees": args.worktrees, "platform": sys.platform}
    members = [f"m{k}" for k in range(args.members)]

    lock_parts = registry(args.packages, args.bins, scratch / "tarballs")
    ws = scratch / "ws"
    workspace(ws, args.packages, args.bins, args.members, lock_parts)
    t = time.perf_counter()
    store = seed(scratch, ws, scratch / "tarballs", e)
    print(json.dumps({**base, "phase": "seed", "seconds": round(time.perf_counter() - t, 3)}))

    # Store-only sharing: every worktree links its own installation.
    times = []
    for i in range(args.worktrees):
        t = time.perf_counter()
        install(scratch / f"store-only/{i}", ws, store, e)
        times.append(time.perf_counter() - t)
    smoke(scratch / "store-only/0", members, e)
    print(json.dumps({**base, "design": "store-only", "installs": args.worktrees,
                      "seconds_total": round(sum(times), 3),
                      "seconds_median": round(sorted(times)[len(times) // 2], 3)}))

    # Portable: install twice in different directories; trees must match.
    t = time.perf_counter()
    modules = install(scratch / "a/install", ws, store, e, js)
    one = time.perf_counter() - t
    install(scratch / "deeper/dir/b", ws, store, e, js)
    same = tree_digest(scratch / "a/install", modules) == tree_digest(scratch / "deeper/dir/b", modules)
    leaked = leaks(scratch / "a/install", modules, str(scratch / "a/install"))
    restores = []
    for i in range(args.worktrees):
        tree = scratch / f"portable/{i}"
        t = time.perf_counter()
        shutil.copytree(ws, tree)
        for m in modules:
            clone(scratch / "a/install" / m, tree / m)
        restores.append(time.perf_counter() - t)
    shutil.rmtree(scratch / "a")
    shutil.rmtree(scratch / "deeper")
    for i in range(args.worktrees):
        smoke(scratch / f"portable/{i}", members, e)
    print(json.dumps({**base, "design": "portable", "installs": 1,
                      "install_seconds": round(one, 3),
                      "rewrite_seconds": [round(r, 3) for r in REWRITE],
                      "restore_seconds_total": round(sum(restores), 3),
                      "identical_across_directories": same, "leaked_files": leaked,
                      "smoke_after_install_dir_deleted": True}))
    shutil.rmtree(scratch)


if __name__ == "__main__":
    main()
