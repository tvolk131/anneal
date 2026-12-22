"""Check a vendored copy of the contract library against its VENDOR.json.

Run by the `vendored` test in the library's BUILD.anneal, so `anneal verify`
reports hand edits to vendored files. Usage: verify_vendor.py [DIR]
"""

import hashlib
import json
import os
import sys


def main(argv=None):
    argv = sys.argv[1:] if argv is None else argv
    root = argv[0] if argv else "."
    lock_path = os.path.join(root, "VENDOR.json")
    if not os.path.isfile(lock_path):
        print("not ok VENDOR.json missing: vendor with scripts/next-stdlib/vendor.py")
        return 1
    with open(lock_path, encoding="utf-8") as f:
        lock = json.load(f)
    failures = 0
    for rel, digest in sorted(lock.get("files", {}).items()):
        path = os.path.join(root, rel)
        if not os.path.isfile(path):
            print(f"not ok {rel}: missing")
            failures += 1
            continue
        with open(path, "rb") as f:
            actual = hashlib.sha256(f.read()).hexdigest()
        if actual != digest:
            print(f"not ok {rel}: edited after vendoring (re-vendor instead of editing)")
            failures += 1
        else:
            print(f"ok {rel}")
    print(f"anneal-contracts {lock.get('version')}: {failures} problem(s)")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
