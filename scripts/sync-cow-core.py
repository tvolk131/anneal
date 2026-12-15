"""Verify the vendored cow-core or refresh it from a local Cargo Cow checkout."""

import argparse
import hashlib
from pathlib import Path

VENDOR = Path(__file__).resolve().parents[1] / "third_party" / "cow-core"
PIN = VENDOR.with_suffix(".sha256")


def snapshot(root):
    files = {}
    for path in sorted(root.rglob("*")):
        name = path.relative_to(root).as_posix()
        if path.is_symlink():
            raise SystemExit(f"Unexpected symlink {path}")
        if path.is_dir():
            continue
        if name != "Cargo.toml" and not (
            name.startswith("src/") and name.endswith(".rs")
        ):
            raise SystemExit(f"Unexpected file {path}")
        files[name] = path.read_bytes()
    if not {"Cargo.toml", "src/lib.rs"} <= files.keys():
        raise SystemExit(f"Missing cow-core sources in {root}")
    return files


def digest(files):
    sha = hashlib.sha256()
    for name, content in sorted(files.items()):
        sha.update(name.encode() + b"\0" + hashlib.sha256(content).digest())
    return sha.hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--update", type=Path, metavar="CARGO_COW")
    modes.add_argument("--check-source", type=Path, metavar="CARGO_COW")
    args = parser.parse_args()
    current = {}
    if VENDOR.exists() or PIN.exists() or not args.update:
        current = snapshot(VENDOR)
        if digest(current) != PIN.read_text().strip():
            raise SystemExit(
                "Vendored cow-core differs from its pin. Resolve local edits first."
            )
    if args.update or args.check_source:
        source = snapshot((args.update or args.check_source) / "crates" / "cow-core")
        if args.check_source and source != current:
            raise SystemExit("Cargo Cow differs from the pinned copy.")
        if args.update:
            for name in current.keys() - source.keys():
                (VENDOR / name).unlink()
            for name, data in source.items():
                dest = VENDOR / name
                dest.parent.mkdir(parents=True, exist_ok=True)
                dest.write_bytes(data)
            PIN.write_text(digest(source) + "\n")
    print("cow-core", digest(snapshot(VENDOR)))


if __name__ == "__main__":
    main()
