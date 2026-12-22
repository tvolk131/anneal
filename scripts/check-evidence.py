#!/usr/bin/env python3
"""Verify the offline benchmark archives and optionally export the raw reports."""

from __future__ import annotations

import argparse
import difflib
import hashlib
import json
import zipfile
from pathlib import Path

REPORTS = Path(__file__).resolve().parents[1] / "docs/benchmarks"


def check(export: Path | None) -> None:
    expected = (REPORTS / "evidence.sha256").read_text(encoding="utf-8").splitlines()
    hashes = []
    reports = {}
    for path in sorted(REPORTS.glob("*.zip")):
        with zipfile.ZipFile(path) as archive:
            for item in archive.infolist():
                name = item.filename
                if (
                    Path(name).name != name
                    or "\\" in name
                    or name in reports
                    or not name.endswith((".json", ".jsonl"))
                ):
                    raise ValueError(f"{path}: unexpected or duplicate member {name!r}")
                data = archive.read(item)
                hashes.append(f"{hashlib.sha256(data).hexdigest()}  {path.name}/{name}")
                if name.endswith(".jsonl"):
                    for row in data.splitlines():
                        json.loads(row)
                else:
                    json.loads(data)
                reports[name] = data

    if not hashes or hashes != expected:
        diff = difflib.unified_diff(expected, hashes, "evidence.sha256", "archives", lineterm="")
        raise ValueError("benchmark archive mismatch\n" + "\n".join(diff))
    if export:
        export.mkdir(parents=True, exist_ok=False)
        for name, data in reports.items():
            (export / name).write_bytes(data)
    print(f"Verified {len(reports)} archived benchmark reports")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--export", type=Path, help="copy reports to a new directory")
    check(parser.parse_args().export)
