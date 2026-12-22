#!/usr/bin/env python3
"""Count Darwin compiler-cache misses caused by per-run sandbox paths.

Builds a three-crate Cargo workspace with no registry dependencies
(`base` <- `mid` <- `app`) in a scratch directory and runs one Anneal unit
test selector over a short edit sequence in a single checkout:

  cold        first run
  test-edit   only `app`'s test body changes; `base` and `mid` are unchanged
  repeat     the same test-edit content again in a fresh sandbox (an
              action-cache hit is expected, so nothing compiles)
  mid-edit    `mid` changes; `base` is unchanged

Every step checks the test result against an oracle token, so a stale
compiler output fails the run. Each row records the CLI's rustc cache
counters (`hits`, `misses`, `stores`, `skipped`) and wall time.

On Linux the sandbox is `/work`, so unchanged workspace crates hit. On
Darwin their keys hash the live sandbox path, which is unique per run, so
the parent declines them (`bound`). The difference between `misses` here
and the number of crates whose sources changed is the work a stable,
leased macOS sandbox path would recover without normalizing any key.

Run inside the project dev shell:

  python3 -I scripts/confidence-macos/compiler_paths.py \
      --anneal target/virtualization/guarded/anneal \
      --scratch target/confidence/macos/compiler --out OUT.jsonl
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

LIB = """pub fn {name}() -> &'static str {{ "{token}" }}
"""
APP = """pub fn chain() -> String {{ format!("{{}}+{{}}", mid::mid(), "{app}") }}

#[cfg(test)]
mod tests {{
    #[test]
    fn oracle() {{
        assert_eq!(super::chain(), "{want}");
    }}
}}
"""


def write(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    if path.exists() and path.read_text() == text:
        return
    old = path.stat().st_mtime_ns if path.exists() else 0
    path.write_text(text)
    if path.stat().st_mtime_ns <= old:
        os.utime(path, ns=(old + 1_000_000, old + 1_000_000))


def workspace(root: Path, base: str, mid: str, app: str) -> str:
    write(root / "Cargo.toml", '[workspace]\nmembers = ["base", "mid", "app"]\nresolver = "2"\n')
    write(root / "BUILD", 'cargo_workspace(name="ws")\n')
    for name, deps in (("base", ""), ("mid", 'base = { path = "../base" }\n'),
                       ("app", 'mid = { path = "../mid" }\n')):
        write(root / name / "Cargo.toml",
              f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\n{deps}')
    write(root / "base/src/lib.rs", LIB.format(name="base", token=base))
    write(root / "mid/src/lib.rs",
          f'pub fn mid() -> String {{ format!("{{}}:{{}}", base::base(), "{mid}") }}\n')
    want = f"{base}:{mid}+{app}"
    write(root / "app/src/lib.rs", APP.format(app=app, want=want))
    return want


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--anneal", type=Path, required=True)
    ap.add_argument("--scratch", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()
    anneal = args.anneal.resolve()
    scratch = args.scratch.resolve()
    if scratch.exists():
        sys.exit(f"{scratch} exists; refusing to reuse scratch")
    ws = scratch / "ws"
    env = dict(os.environ, ANNEAL_STORE_DIR=str(scratch / "store"), TMPDIR=str(scratch / "tmp"),
               CARGO_HOME=str(scratch / "cargo-home"), XDG_CACHE_HOME=str(scratch / "xdg"))
    (scratch / "tmp").mkdir(parents=True)
    rows = []
    try:
        workspace(ws, "b1", "m1", "a1")
        subprocess.run(["git", "init", "--quiet", str(ws)], check=True)
        subprocess.run(["cargo", "generate-lockfile", "--offline"], cwd=ws, env=env, check=True,
                       capture_output=True)
        steps = (("cold", "b1", "m1", "a1"), ("test-edit", "b1", "m1", "a2"),
                 ("repeat", "b1", "m1", "a2"), ("mid-edit", "b1", "m2", "a2"))
        for step, b, m, a in steps:
            workspace(ws, b, m, a)
            cmd = [str(anneal), "test", "//:ws[test:unit:app]", "--case", "tests::oracle", "--json", "-v"]
            if not env.get("ANNEAL_TOOLCHAIN_MANIFEST"):
                cmd.append("--host-toolchains")
            t = time.monotonic()
            res = subprocess.run(cmd, cwd=ws, env=env, capture_output=True, text=True, timeout=900)
            wall = time.monotonic() - t
            try:
                report = json.loads(res.stdout)
            except json.JSONDecodeError:
                sys.stderr.write(res.stdout[-3000:] + res.stderr[-3000:])
                raise
            tests = [x for x in report.get("actions") or [] if x.get("test_exit") is not None]
            ok = res.returncode == 0 and report.get("ok") and all(x["test_exit"] == 0 for x in tests)
            rustc = report.get("rustc") or {}
            row = {"step": step, "ok": bool(ok), "wall_s": round(wall, 2),
                   "loadavg_1m": round(os.getloadavg()[0], 1),
                   "test_cache": tests[0].get("cache") if tests else None,
                   **{k: rustc.get(k) for k in ("hits", "misses", "stores", "skipped")}}
            rows.append(row)
            print(json.dumps(row), flush=True)
            if not ok:
                sys.stderr.write(res.stdout[-3000:] + res.stderr[-3000:])
                return 1
    finally:
        with args.out.open("a") as f:
            for row in rows:
                f.write(json.dumps({"kind": "compiler-paths", "platform": sys.platform, **row}) + "\n")
        if not args.keep:
            shutil.rmtree(scratch, ignore_errors=True)
            if scratch.exists():
                subprocess.run(["chmod", "-R", "u+w", str(scratch)], check=False)
                shutil.rmtree(scratch, ignore_errors=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
