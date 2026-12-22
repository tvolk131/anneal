"""Stage a compiled Rust cdylib as an importable Python extension module.

Usage: stage_extension.py --lib LIB --module PKG/MOD --out-dir DIR --receipt FILE [--package SRC]

Copies the Python sources from `--package` (if any) into DIR, then the
library to DIR/PKG/MOD.so (or .pyd on Windows). The receipt records the
module path and the library's SHA-256 so consumers can assert provenance.
"""

import argparse
import hashlib
import json
import os
import shutil
import sys


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--lib", required=True)
    ap.add_argument("--module", required=True)
    ap.add_argument("--out-dir", required=True)
    ap.add_argument("--receipt", required=True)
    ap.add_argument("--package")
    args = ap.parse_args(argv)
    os.makedirs(args.out_dir, exist_ok=True)
    if args.package:
        if not os.path.isdir(args.package):
            raise SystemExit(f"stage_extension: package directory {args.package} not found")
        shutil.copytree(args.package, args.out_dir, dirs_exist_ok=True,
                        ignore=shutil.ignore_patterns("__pycache__", "*.pyc", "*.so", "*.pyd"))
    suffix = ".pyd" if sys.platform == "win32" else ".so"
    dest = os.path.join(args.out_dir, *args.module.split("/")) + suffix
    os.makedirs(os.path.dirname(dest) or ".", exist_ok=True)
    shutil.copyfile(args.lib, dest)
    os.chmod(dest, 0o755)
    with open(args.lib, "rb") as f:
        digest = hashlib.sha256(f.read()).hexdigest()
    receipt = {"module": args.module.replace("/", "."), "path": os.path.relpath(dest, args.out_dir), "sha256": digest}
    with open(args.receipt, "w", encoding="utf-8") as f:
        f.write(json.dumps(receipt, sort_keys=True, indent=2) + "\n")


if __name__ == "__main__":
    sys.exit(main())
