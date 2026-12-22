"""Stage a compiled PyO3 cdylib alongside the upstream mixed Python package.

Copies the upstream `pyo3_mixed/` Python package and `tests/test_pyo3_mixed.py`,
installs the freshly built Rust cdylib as `pyo3_mixed/pyo3_mixed.so` (portable
Python extension suffix on macOS and Linux), validates the native binary header
magic, and emits a deterministic JSON receipt of the exact extension bytes.
"""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import sys
from pathlib import Path

UPSTREAM_METADATA = {
    "repo": "PyO3/maturin",
    "tag": "v1.16.0",
    "rev": "3bec0a32ae2b67ad4fac0194f762f44141e51473",
    "archive_sha256": "da9b05ed82a0306692241c6851d631aa4cbe0bf6fa0b40adffebdbcc87629045",
    "subdir": "test-crates/pyo3-mixed",
}


def detect_binary_format(raw: bytes) -> str:
    if len(raw) < 4:
        raise ValueError(f"compiled extension too small ({len(raw)} bytes)")
    magic = raw[:4]
    if magic in (b"\xcf\xfa\xed\xfe", b"\xfe\xed\xfa\xcf"):
        return "macho-64"
    if magic == b"\x7fELF":
        return "elf"
    raise ValueError(f"unexpected native extension magic bytes: {magic.hex()}")


def stage_extension(
    upstream_dir: Path,
    built_lib: Path,
    out_pkg_dir: Path,
    out_tests_dir: Path,
    out_receipt: Path,
) -> dict[str, object]:
    src_pkg = upstream_dir / "pyo3_mixed"
    src_tests = upstream_dir / "tests"
    if not src_pkg.is_dir():
        raise FileNotFoundError(f"missing upstream python package: {src_pkg}")
    if not built_lib.is_file():
        raise FileNotFoundError(f"missing compiled cdylib: {built_lib}")

    if out_pkg_dir.exists():
        shutil.rmtree(out_pkg_dir)
    shutil.copytree(src_pkg, out_pkg_dir)

    if out_tests_dir.exists():
        shutil.rmtree(out_tests_dir)
    out_tests_dir.mkdir(parents=True, exist_ok=True)
    if src_tests.is_dir():
        for entry in sorted(src_tests.iterdir()):
            if entry.is_file() and entry.suffix == ".py":
                shutil.copyfile(entry, out_tests_dir / entry.name)

    ext_dest = out_pkg_dir / "pyo3_mixed.so"
    shutil.copyfile(built_lib, ext_dest)
    os.chmod(ext_dest, 0o755)

    raw = ext_dest.read_bytes()
    binary_format = detect_binary_format(raw)
    receipt: dict[str, object] = {
        "upstream": UPSTREAM_METADATA,
        "module": "pyo3_mixed.pyo3_mixed",
        "extension_relpath": "pyo3_mixed/pyo3_mixed.so",
        "sha256": hashlib.sha256(raw).hexdigest(),
        "size_bytes": len(raw),
        "binary_format": binary_format,
        "source_artifact": built_lib.name,
    }
    out_receipt.write_text(
        json.dumps(receipt, indent=2, sort_keys=True) + "\n",
        encoding="utf-8",
    )
    return receipt


def main(argv: list[str]) -> int:
    if len(argv) != 6:
        print(
            "usage: stage_extension.py <upstream_dir> <built_lib> <out_pkg_dir> <out_tests_dir> <out_receipt>",
            file=sys.stderr,
        )
        return 2
    stage_extension(
        Path(argv[1]),
        Path(argv[2]),
        Path(argv[3]),
        Path(argv[4]),
        Path(argv[5]),
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
