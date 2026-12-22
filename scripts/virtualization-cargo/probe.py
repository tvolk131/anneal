#!/usr/bin/env python3
"""Check the Cargo behaviour the selected-test dependency checkpoint relies on.

See docs/benchmarks/confidence-cargo.md. Run inside the project Nix shell
whenever the pinned Cargo changes:

    python3 -B scripts/virtualization-cargo/probe.py [--cargo cargo] [--keep]

It builds a tiny offline workspace (`lib` with a build script, `app` depending
on it) with plain Cargo, no Anneal, and checks these properties:

1. `backdated_edit_is_missed`: an edit whose mtime is older than the last
   build is judged Fresh by Cargo. This is why staged mtimes must follow
   content, not the worktree.
2. `restored_mtime_is_fresh`: unchanged bytes with the recorded mtime are
   Fresh, even after the file was rewritten.
3. `newer_mtime_rebuilds_dependents`: a source mtime newer than the last build
   rebuilds that crate and its dependents.
4. `script_refresh_reaches_app`: changing an undeclared build input and
   refreshing only the script source mtime updates the linked application.
5. `settles_after_refresh`: the next build is fresh.

Only the Cargo CLI and its JSON messages are used. The backdated edit is
a control. A Cargo release that detects it without help is also safe.
Prints one JSON object. Exits 1 if any property fails.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path



def write(path: Path, body: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(body)


def fixture(root: Path) -> None:
    write(
        root / "Cargo.toml",
        '[workspace]\nresolver = "2"\nmembers = ["lib", "app"]\n',
    )
    write(
        root / "lib/Cargo.toml",
        '[package]\nname = "lib"\nversion = "0.1.0"\nedition = "2021"\n',
    )
    write(
        root / "lib/build.rs",
        'fn main() {\n    println!("cargo:rerun-if-changed=build.rs");\n'
        '    let value = std::fs::read_to_string("value").unwrap();\n'
        '    println!("cargo:rustc-env=LIB_VALUE={value}");\n}\n',
    )
    write(root / "lib/value", "1")
    write(root / "lib/src/lib.rs", 'pub const VALUE: &str = env!("LIB_VALUE");\n')
    write(
        root / "app/Cargo.toml",
        '[package]\nname = "app"\nversion = "0.1.0"\nedition = "2021"\n'
        '[dependencies]\nlib = { path = "../lib" }\n',
    )
    write(root / "app/src/main.rs", "fn main() { println!(\"{}\", lib::VALUE); }\n")


def build(cargo: str, root: Path) -> tuple[set[str], str]:
    """Return the rebuilt targets and the value embedded in the executable."""
    proc = subprocess.run(
        [cargo, "build", "--message-format=json-render-diagnostics", "--offline"],
        cwd=root,
        capture_output=True,
        text=True,
        env=dict(os.environ, CARGO_TERM_COLOR="never", CARGO_INCREMENTAL="0",
                 CARGO_TARGET_DIR=str(root / "target")),
    )
    if proc.returncode != 0:
        raise SystemExit(proc.stderr)
    artifacts = [row for row in map(json.loads, proc.stdout.splitlines())
                 if row.get("reason") == "compiler-artifact"]
    work = {row["target"]["name"] for row in artifacts if not row["fresh"]}
    executable, = (row["executable"] for row in artifacts if row.get("executable"))
    value = subprocess.check_output([executable], text=True).strip()
    return work, value


def set_mtime(path: Path, seconds: float) -> None:
    os.utime(path, (seconds, seconds))


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--cargo", default="cargo")
    parser.add_argument("--keep", action="store_true")
    args = parser.parse_args()
    version = subprocess.run(
        [args.cargo, "--version"], capture_output=True, text=True, check=True
    ).stdout.strip()
    scratch = Path(tempfile.mkdtemp(prefix="anneal-cargo-probe-"))
    root = scratch / "ws"
    results: dict[str, object] = {"cargo": version}
    try:
        fixture(root)
        _, value = build(args.cargo, root)
        results["initial_value"] = value == "1"
        lib_src = root / "lib/src/lib.rs"
        original = lib_src.read_text()
        old = lib_src.stat().st_mtime
        # Same length, different bytes, mtime from before the last build.
        prefix = 'pub const VALUE: &str = "'
        edited = prefix + "2" * (len(original) - len(prefix) - 3) + '";\n'
        assert len(edited) == len(original)
        write(lib_src, edited)
        set_mtime(lib_src, old - 3600)
        work, value = build(args.cargo, root)
        results["backdated_edit_is_missed"] = not work
        results["backdated_edit_work"] = sorted(work)

        # Restore the original bytes with the original mtime.
        write(lib_src, original)
        set_mtime(lib_src, old)
        if work:
            # The toolchain detected the control edit. Restore the original
            # content with a fresh timestamp before testing the no-op.
            lib_src.touch()
            build(args.cargo, root)
        work, value = build(args.cargo, root)
        results["restored_mtime_is_fresh"] = not work and value == "1"

        # A content change with a time newer than the last build.
        # (Never a future time: that would keep `lib` stale on later builds.)
        time.sleep(0.05)
        write(lib_src, original + "// changed\n")
        work, _ = build(args.cargo, root)
        results["newer_mtime_rebuilds_dependents"] = {"lib", "app"} <= work

        time.sleep(0.05)
        write(root / "lib/value", "2")
        (root / "lib/build.rs").touch()
        work, value = build(args.cargo, root)
        results["script_refresh_reaches_app"] = value == "2"
        results["script_refresh_work"] = sorted(work)
        work, value = build(args.cargo, root)
        results["settles_after_refresh"] = not work and value == "2"
    finally:
        if args.keep:
            results["scratch"] = str(scratch)
        else:
            shutil.rmtree(scratch, ignore_errors=True)
    checks = [
        "initial_value",
        "restored_mtime_is_fresh",
        "newer_mtime_rebuilds_dependents",
        "script_refresh_reaches_app",
        "settles_after_refresh",
    ]
    results["ok"] = all(results.get(name) is True for name in checks)
    print(json.dumps(results, indent=2, sort_keys=True))
    return 0 if results["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
