#!/usr/bin/env python3
"""Measure Node installs shared across many Git worktrees.

Run inside `nix develop` (node, npm and pnpm on PATH):

    python3 -B scripts/virtualization-node/run.py --anneal NAME=BIN [...] \
        --scratch target/virtualization/node/bench --out OUT.jsonl

For each binary the script builds one repository with

  web/  a pnpm workspace: PACKAGES synthetic registry packages served from
        loopback (BINS of them with a `bin`), and one workspace member whose
        own `bin` the root script runs;
  fe/   a single npm package whose build script writes tool caches under
        node_modules (`.cache`, `.vite`) and an output file. With
        --npm-deps vite|large it gets a real dependency tree (lockfile
        resolved once from registry.npmjs.org; anneal fetches the pinned
        tarballs itself) and, unless --no-vite, also runs `vite build`;

adds WORKTREES-1 Git worktrees, and runs incremental `verify --full` in each
with one shared `ANNEAL_STORE_DIR`. In the first worktree it then times:

  source-edit     edit web/ and fe/ sources, incremental `verify`;
  npm-warm-edit   edit fe/ only, incremental `verify //fe:app` (warm tree);
  npm-fresh-edit  the same edit, hermetic, so node_modules is staged fresh;
  manifest-edit   edit a member manifest: pnpm reinstalls from the seed.

Set ANNEAL_TREE_CLONE=0 in the environment to time per-file staging.

Each step prints one JSON line: binary, step, worktree, wall ms, how many
fetch/seed/install/build actions executed, and download count. A final
`summary` line per binary adds store and per-worktree disk use. Per-binary
scratch is deleted unless --keep is given; the npm lockfile templates and
npm's metadata cache stay in --scratch for reuse.
"""

import argparse
import base64
import hashlib
import http.server
import io
import json
import os
import shutil
import subprocess
import sys
import tarfile
import threading
import time
from pathlib import Path


def tgz(files: dict) -> bytes:
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz", format=tarfile.USTAR_FORMAT) as tar:
        for rel, body in sorted(files.items()):
            data = body.encode()
            info = tarfile.TarInfo(f"package/{rel}")
            info.size, info.mode, info.mtime = len(data), 0o644, 0
            tar.addfile(info, io.BytesIO(data))
    return buf.getvalue()


class Registry:
    """Serve generated tarballs on loopback and count requests."""

    def __init__(self, count: int, bins: int):
        self.files, self.hits = {}, 0
        self.count, self.bins = count, bins
        registry = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                registry.hits += 1
                body = registry.files.get(self.path.lstrip("/"))
                self.send_response(200 if body is not None else 404)
                self.send_header("Content-Length", str(len(body or b"")))
                self.end_headers()
                self.wfile.write(body or b"")

            def log_message(self, *args):
                pass

        class Server(http.server.ThreadingHTTPServer):
            request_queue_size = 256  # parallel fetches overflow the default 5

        self.server = Server(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"

    def lock_parts(self):
        packages, snapshots = [], []
        for i in range(self.count):
            deps = {f"p{j}": "1.0.0" for j in sorted({i // 2, i // 3}) if j < i}
            manifest = {"name": f"p{i}", "version": "1.0.0", "main": "index.js"}
            files = {"index.js": f"module.exports = {i};\n" + "// pad\n" * 64}
            if deps:
                manifest["dependencies"] = deps
            if i < self.bins:
                manifest["bin"] = {f"bin{i}": "cli.js"}
                files["cli.js"] = "#!/usr/bin/env node\nrequire('p0');\n"
            files["package.json"] = json.dumps(manifest)
            data = tgz(files)
            self.files[f"p{i}.tgz"] = data
            sri = "sha512-" + base64.b64encode(hashlib.sha512(data).digest()).decode()
            has_bin = "\n    hasBin: true" if i < self.bins else ""
            packages.append(
                f"  p{i}@1.0.0:\n    resolution: {{integrity: {sri}, "
                f"tarball: {self.url}/p{i}.tgz}}{has_bin}\n"
            )
            if deps:
                lines = "".join(f"      {k}: 1.0.0\n" for k in deps)
                snapshots.append(f"  p{i}@1.0.0:\n    dependencies:\n{lines}")
            else:
                snapshots.append(f"  p{i}@1.0.0: {{}}\n")
        return "\n".join(packages), "\n".join(snapshots)


def remove(path: Path):
    """Delete scratch data, including the store's sealed read-only templates."""
    if not path.exists():
        return
    for dirpath, dirs, _ in os.walk(path):
        os.chmod(dirpath, 0o755)
        for d in dirs:
            full = os.path.join(dirpath, d)
            if not os.path.islink(full):
                os.chmod(full, 0o755)
    shutil.rmtree(path)


def write(path: Path, text: str):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)


PNPM_BUILD = """
const fs = require('node:fs');
for (const shim of ['node_modules/.bin/bin0', 'node_modules/.bin/tool']) {
  const text = fs.readFileSync(shim, 'utf8');
  if (/NODE_PATH="\\//.test(text)) throw Error('absolute shim ' + shim);
}
if (fs.existsSync('node_modules/.cache')) throw Error('leaked cache');
fs.mkdirSync('node_modules/.cache', { recursive: true });
fs.writeFileSync('answer.txt', String(require('p0')) + fs.readFileSync('src/app.txt', 'utf8'));
"""

NPM_BUILD = """
const fs = require('node:fs');
for (const p of ['node_modules/.cache', 'node_modules/.vite', 'dist']) {
  if (fs.existsSync(p)) throw Error('leaked ' + p);
}
fs.mkdirSync('dist', { recursive: true });
fs.writeFileSync('dist/app.txt', fs.readFileSync('src/ui.txt'));
try {
  fs.mkdirSync('node_modules/.cache/tool', { recursive: true });
  fs.mkdirSync('node_modules/.vite');
} catch (err) { if (!['EROFS', 'EACCES', 'EPERM'].includes(err.code)) throw err; }
"""


VITE_DEPS = {"react": "18.3.1", "react-dom": "18.3.1", "vite": "5.4.11",
             "@vitejs/plugin-react": "4.3.4"}
# Many-file packages for a node_modules closer to a large app's.
LARGE_DEPS = {**VITE_DEPS, "typescript": "5.6.3", "lodash": "4.17.21", "rxjs": "7.8.1",
              "date-fns": "3.6.0", "eslint": "8.57.0", "@mui/icons-material": "6.1.6",
              "@mui/material": "6.1.6", "@emotion/react": "11.13.3", "@emotion/styled": "11.13.0"}


def npm_deps(variant: str) -> dict:
    return VITE_DEPS if variant == "vite" else LARGE_DEPS


def npm_lock(scratch: Path, variant: str) -> str:
    """Resolve the npm fixture's lockfile once (metadata only, cached in scratch)."""
    tmpl = scratch / f"npm-template-{variant}"
    lock = tmpl / "package-lock.json"
    if not lock.exists():
        write(tmpl / "package.json", json.dumps(
            {"name": "fe", "version": "1.0.0", "private": True,
             "dependencies": npm_deps(variant)}))
        subprocess.run(["npm", "install", "--package-lock-only", "--ignore-scripts",
                        "--no-audit", "--no-fund"], cwd=tmpl, check=True,
                       stdout=subprocess.DEVNULL,
                       env={**os.environ, "npm_config_cache": str(scratch / "npm-cache"),
                            "npm_config_userconfig": "/dev/null"})
    return lock.read_text()


def fixture(root: Path, registry: Registry, vite_lock=None, vite_build=True, deps=None):
    packages, snapshots = registry.lock_parts()
    top = sorted({registry.count - 1 - k for k in range(min(40, registry.count))} | set(range(registry.bins)))
    write(root / ".gitignore", ".anneal/\n")
    web = root / "web"
    write(web / "package.json", json.dumps({
        "name": "web", "private": True,
        "dependencies": {**{f"p{i}": "1.0.0" for i in top}, "tool": "workspace:*"},
        "scripts": {"build": "bin0 && tool && node build.js"},
    }))
    write(web / "pnpm-workspace.yaml", "packages:\n  - packages/*\n")
    write(web / "packages/tool/package.json",
          json.dumps({"name": "tool", "version": "1.0.0", "bin": {"tool": "bin.js"}}))
    write(web / "packages/tool/bin.js", "#!/usr/bin/env node\n")
    importers = (
        "  .:\n    dependencies:\n"
        + "".join(f"      p{i}:\n        specifier: 1.0.0\n        version: 1.0.0\n" for i in top)
        + "      tool:\n        specifier: workspace:*\n        version: link:packages/tool\n"
        + "\n  packages/tool: {}\n"
    )
    write(web / "pnpm-lock.yaml",
          "lockfileVersion: '9.0'\n\nsettings:\n  autoInstallPeers: true\n"
          "  excludeLinksFromLockfile: false\n\nimporters:\n\n" + importers
          + "\npackages:\n\n" + packages + "\nsnapshots:\n\n" + snapshots)
    write(web / "build.js", PNPM_BUILD)
    write(web / "src/app.txt", "v0\n")
    write(web / "BUILD", 'pnpm_workspace(name = "app", scripts = {"build": '
          '{"kind": "build", "outputs": ["answer.txt"]}})\n')
    fe = root / "fe"
    if vite_lock is None:
        write(fe / "package.json", json.dumps({
            "name": "fe", "version": "1.0.0", "private": True,
            "scripts": {"build": "node build.js"}}))
        write(fe / "package-lock.json", json.dumps({
            "name": "fe", "version": "1.0.0", "lockfileVersion": 3,
            "packages": {"": {"name": "fe", "version": "1.0.0"}}}))
    else:
        # vite empties only its own outDir, so build.js's dist/app.txt survives.
        write(fe / "package.json", json.dumps({
            "name": "fe", "version": "1.0.0", "private": True, "type": "module",
            "dependencies": deps,
            "scripts": {"build": "node build.cjs" + (
                " && vite build --logLevel warn --outDir dist/web" if vite_build else "")}}))
        write(fe / "package-lock.json", vite_lock)
        write(fe / "vite.config.js", "import { defineConfig } from 'vite';\n"
              "import react from '@vitejs/plugin-react';\n"
              "export default defineConfig({ plugins: [react()] });\n")
        write(fe / "index.html", '<!doctype html><html><body><div id="root"></div>'
              '<script type="module" src="/src/main.jsx"></script></body></html>\n')
        write(fe / "src/main.jsx", "import { createRoot } from 'react-dom/client';\n"
              "createRoot(document.getElementById('root')).render(<h1>app</h1>);\n")
    write(fe / ("build.js" if vite_lock is None else "build.cjs"), NPM_BUILD)
    write(fe / "src/ui.txt", "v0\n")
    write(fe / "BUILD", 'npm_workspace(name = "app", scripts = {"build": '
          '{"kind": "build", "output_dirs": ["dist"]}})\n')


def git(root: Path, *args: str):
    subprocess.run(
        ["git", "-c", "user.name=bench", "-c", "user.email=bench@anneal.invalid",
         "-c", "commit.gpgsign=false", *args],
        cwd=root, check=True, stdout=subprocess.DEVNULL,
        env={**os.environ, "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_NOSYSTEM": "1"})


def du_kib(*paths: Path) -> int:
    paths = [str(p) for p in paths if p.exists()]
    if not paths:
        return 0
    out = subprocess.run(["du", "-skc", *paths], capture_output=True, text=True, check=True)
    return int(out.stdout.strip().splitlines()[-1].split()[0])


def executed(report: dict, prefix: str) -> int:
    return sum(1 for a in report["actions"]
               if a["action"].startswith(prefix) and a["cache"] == "none")


def anneal(binary: Path, root: Path, store: Path, args, incremental=False):
    env = {**os.environ, "ANNEAL_STORE_DIR": str(store),
           "XDG_CONFIG_HOME": str(root / ".anneal/user")}
    env.pop("ANNEAL_REMOTE_CACHE", None)
    if "ANNEAL_TOOLCHAIN_MANIFEST" not in env:
        env["ANNEAL_HOST_TOOLCHAINS"] = "1"
    mode = ["--exec-mode", "incremental"] if incremental else []
    start = time.monotonic()
    out = subprocess.run([str(binary), *mode, *args, "--json"], cwd=root, env=env,
                         capture_output=True, text=True)
    ms = round((time.monotonic() - start) * 1000)
    if out.returncode != 0:
        sys.exit(f"anneal {args} failed in {root}:\n{out.stdout[-4000:]}\n{out.stderr[-4000:]}")
    return ms, json.loads(out.stdout)


def measure(name: str, binary: Path, scratch: Path, a, emit):
    base = scratch / name
    remove(base)
    registry = Registry(a.packages, a.bins)
    main, store = base / "wt0", base / "store"
    real = a.npm_deps != "none"
    fixture(main, registry, npm_lock(scratch, a.npm_deps) if real else None,
            not a.no_vite, npm_deps(a.npm_deps))
    git(main, "init", "-q", "-b", "main")
    git(main, "add", ".")
    git(main, "commit", "-q", "-m", "init")
    trees = [main]
    for i in range(1, a.worktrees):
        trees.append(base / f"wt{i}")
        git(main, "worktree", "add", "-q", "--detach", str(trees[-1]))

    def row(step, tree, ms, report):
        emit({
            "binary": name, "step": step, "worktree": tree, "ms": ms,
            "npm_builds": executed(report, "npm_workspace build "),
            "fetch": executed(report, "pnpm_workspace fetch "),
            "seed": executed(report, "pnpm_workspace store-seed "),
            "pnpm_install": executed(report, "pnpm_workspace install "),
            "npm_install": executed(report, "npm_workspace install "),
            "builds": executed(report, "pnpm_workspace build ") + executed(report, "npm_workspace build "),
            "downloads": registry.hits,
        })

    for i, tree in enumerate(trees):
        ms, report = anneal(binary, tree, store, ["verify", "--full"], incremental=True)
        row("worktree", i, ms, report)
    for k in range(1, a.edits + 1):
        write(main / "web/src/app.txt", f"v{k}\n")
        write(main / "fe/src/ui.txt", f"v{k}\n")
        ms, report = anneal(binary, main, store, ["verify"], incremental=True)
        row("source-edit", 0, ms, report)
    # The same npm-only edit, first in the warm tree (incremental), then
    # hermetic, which stages node_modules fresh (cloned or per file) each run.
    for step, incremental in (("npm-warm-edit", True), ("npm-fresh-edit", False)):
        for k in range(1, a.edits + 1):
            write(main / "fe/src/ui.txt", f"{step}{k}\n")
            ms, report = anneal(binary, main, store, ["verify", "//fe:app"], incremental)
            row(step, 0, ms, report)
    for k in range(1, a.reinstalls + 1):
        member = main / "web/packages/tool/package.json"
        manifest = json.loads(member.read_text())
        manifest["description"] = f"edit {k}"
        member.write_text(json.dumps(manifest))
        ms, report = anneal(binary, main, store, ["verify"], incremental=True)
        row("manifest-edit", 0, ms, report)
    emit({
        "binary": name, "step": "summary", "worktrees": a.worktrees,
        "npm_deps": a.npm_deps, "vite": a.npm_deps != "none" and not a.no_vite,
        "tree_clone": os.environ.get("ANNEAL_TREE_CLONE", "default"),
        "packages": a.packages, "downloads": registry.hits,
        "store_kib": du_kib(store),
        "worktree_anneal_kib": du_kib(*(t / ".anneal" for t in trees)),
    })
    registry.server.shutdown()
    if not a.keep:
        remove(base)


def main():
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("--anneal", action="append", required=True, metavar="NAME=BIN")
    p.add_argument("--scratch", type=Path, required=True)
    p.add_argument("--out", type=Path)
    p.add_argument("--worktrees", type=int, default=30)
    p.add_argument("--packages", type=int, default=300)
    p.add_argument("--bins", type=int, default=20)
    p.add_argument("--edits", type=int, default=5)
    p.add_argument("--reinstalls", type=int, default=3)
    p.add_argument("--npm-deps", choices=["none", "vite", "large"], default="none",
                   help="give fe/ a real vite + react tree, or a larger one (resolves "
                        "its lockfile from registry.npmjs.org once; npm's cache and "
                        "the lockfile stay in --scratch)")
    p.add_argument("--no-vite", action="store_true",
                   help="with --npm-deps, skip `vite build` so npm edits time mostly staging")
    p.add_argument("--keep", action="store_true")
    a = p.parse_args()
    if a.worktrees < 2 or a.bins < 1 or a.packages < a.bins:
        sys.exit("need --worktrees >= 2 and --packages >= --bins >= 1")
    for tool in ("node", "npm", "pnpm", "git"):
        if not shutil.which(tool):
            sys.exit(f"{tool} not on PATH; run inside nix develop")
    a.scratch.mkdir(parents=True, exist_ok=True)
    sink = a.out.open("a") if a.out else None

    def emit(row):
        line = json.dumps(row, sort_keys=True)
        print(line, flush=True)
        if sink:
            sink.write(line + "\n")
            sink.flush()

    for spec in a.anneal:
        name, _, binary = spec.partition("=")
        measure(name, Path(binary).resolve(strict=True), a.scratch.resolve(), a, emit)


if __name__ == "__main__":
    main()
