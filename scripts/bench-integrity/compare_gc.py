#!/usr/bin/env python3
"""Compare GC inventory scans with identical abandoned staging files.

Both executables must support reporting staging files. Only the synthetic
store inside the temporary directory can be collected.
"""
import argparse
import hashlib
import json
import os
import platform
import statistics
import subprocess
import tempfile
import time
from pathlib import Path


def run(binary, workspace, store, dry_run):
    cmd = [str(binary), "--store-dir", str(store), "cache", "gc"]
    if dry_run:
        cmd.append("--dry-run")
    start = time.perf_counter()
    result = subprocess.run(
        cmd, cwd=workspace, capture_output=True, check=True, text=True, timeout=60,
        env={k: v for k, v in os.environ.items() if not k.startswith("ANNEAL_")},
    )
    return round((time.perf_counter() - start) * 1000, 3), result.stdout


def measure(binaries, count, rounds):
    with tempfile.TemporaryDirectory(prefix="anneal-gc-") as tmp:
        root = Path(tmp).resolve()
        ws, store = root / "workspace", root / "store"
        ws.mkdir()
        (ws / "anneal.toml").touch()
        run(binaries["baseline"], ws, store, True)
        objects = store / "objects"
        for i in range(count):
            payload = i.to_bytes(8, "big")
            digest = hashlib.sha256(payload).hexdigest()
            shard = objects / digest[:2]
            shard.mkdir(exist_ok=True)
            (shard / digest[2:]).write_bytes(payload)

        old = [objects / ".tmp.cow.123.1", objects / ".tmp.stream.123.2",
               shard / ".tmp.123.3"]
        for path in old:
            path.write_bytes(b"abandoned")
            os.utime(path, (1, 1))
        fresh = objects / ".tmp.stream.123.4"
        fresh.write_bytes(b"fresh")
        outside = root / "outside"
        outside.write_bytes(b"sentinel")
        link = objects / ".tmp.cow.123.5"
        link.symlink_to(outside)

        samples = {label: [] for label in binaries}
        expected = None
        for n in range(rounds + 1):
            for label in (list(binaries) if n % 2 else reversed(binaries)):
                elapsed, out = run(binaries[label], ws, store, True)
                if expected is None:
                    expected = out
                if out != expected or " 3 abandoned staging file(s)" not in out or f" {count} blob(s)" not in out:
                    raise RuntimeError(f"unexpected dry-run output from {label}: {out}")
                if n:
                    samples[label].append(elapsed)
        if not all(path.is_file() for path in old):
            raise RuntimeError("dry-run deleted a staging file")
        _, out = run(binaries["candidate"], ws, store, False)
        if "removed 3 abandoned staging file(s)" not in out or any(path.exists() for path in old):
            raise RuntimeError(f"staging files were not reclaimed: {out}")
        if not link.is_symlink() or outside.read_bytes() != b"sentinel" or fresh.read_bytes() != b"fresh":
            raise RuntimeError("GC touched protected entries")
        return dict(samples_ms=samples, dry_run_parity=True, staging_cleanup_verified=True,
                    median_ms={k: statistics.median(v) for k, v in samples.items()})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for option in ("baseline", "candidate", "json-out"):
        parser.add_argument("--" + option, type=Path, required=True)
    parser.add_argument("--blobs", type=int, default=8192)
    parser.add_argument("--rounds", type=int, default=12)
    args = parser.parse_args()
    if not 1 <= args.blobs <= 65536 or not 2 <= args.rounds <= 100 or args.rounds % 2:
        parser.error("use 1–65536 blobs and even rounds from 2 to 100")
    binaries = {"baseline": args.baseline.resolve(), "candidate": args.candidate.resolve()}
    result = dict(platform=platform.platform(), blobs=args.blobs, rounds=args.rounds,
                  binaries={k: hashlib.sha256(p.read_bytes()).hexdigest() for k, p in binaries.items()})
    result.update(measure(binaries, args.blobs, args.rounds))
    args.json_out.parent.mkdir(parents=True, exist_ok=True)
    args.json_out.write_text(json.dumps(result, indent=2) + "\n")
    print(result["median_ms"])


if __name__ == "__main__":
    main()
