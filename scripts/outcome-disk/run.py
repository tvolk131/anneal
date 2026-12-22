#!/usr/bin/env python3
"""Bounded, real-filesystem evidence for pressure-aware retention.

Creates a small sparse APFS disk image (default 160 MiB) under
target/outcomes/disk, mounts it privately, and runs every workspace, store,
Cargo home and ballast file inside it. The host disk is never filled: the
image can grow to at most its declared size. The image is detached and
deleted on exit, leaving only JSONL results and logs.

Usage (inside `nix develop`, macOS only):
    python3 scripts/outcome-disk/run.py \
        --before target/outcomes/before/anneal \
        --candidate target/debug/anneal \
        --out docs/benchmarks/outcome-disk.jsonl
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import random
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

MIB = 1 << 20
DAY = 86_400


def sh(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


class Volume:
    """A private APFS volume backed by a sparse image under `scratch`."""

    def __init__(self, scratch: Path, size_mib: int):
        self.image = scratch / "vol.sparseimage"
        self.mount = scratch / "mnt"
        self.size_mib = size_mib

    def __enter__(self):
        if sys.platform != "darwin":
            raise SystemExit("this harness needs macOS hdiutil and APFS")
        self.mount.mkdir(parents=True, exist_ok=True)
        r = sh(["hdiutil", "create", "-quiet", "-size", f"{self.size_mib}m", "-type", "SPARSE",
                "-fs", "APFS", "-volname", "anneal-outcome-disk", str(self.image.with_suffix(""))])
        if r.returncode:
            raise SystemExit(f"hdiutil create failed: {r.stderr}")
        r = sh(["hdiutil", "attach", "-quiet", "-nobrowse", "-noverify", "-owners", "on",
                "-mountpoint", str(self.mount), str(self.image)])
        if r.returncode:
            self.image.unlink(missing_ok=True)
            raise SystemExit(f"hdiutil attach failed: {r.stderr}")
        self.device = self.mount.stat().st_dev
        if not self.mount.is_mount() or self.device == self.image.stat().st_dev:
            self.__exit__(None, None, None)
            raise SystemExit("refusing to fill an unverified scratch filesystem")
        return self

    def __exit__(self, *exc):
        for _ in range(5):
            if sh(["hdiutil", "detach", "-quiet", str(self.mount)]).returncode == 0:
                break
            time.sleep(1)
        else:
            if sh(["hdiutil", "detach", "-force", "-quiet", str(self.mount)]).returncode:
                raise SystemExit(f"could not detach {self.mount}, leaving image in place")
        self.image.unlink(missing_ok=True)
        self.mount.rmdir()

    def free(self) -> int:
        if self.mount.stat().st_dev != self.device:
            raise SystemExit("scratch volume changed during the run")
        s = os.statvfs(self.mount)
        return s.f_bavail * s.f_frsize

    def total(self) -> int:
        s = os.statvfs(self.mount)
        return s.f_blocks * s.f_frsize


class Harness:
    def __init__(self, args, vol: Volume, scratch: Path):
        self.args = args
        self.vol = vol
        self.ws = vol.mount / "ws"
        self.xdg = scratch / "xdg"
        self.cargo_home = vol.mount / "cargo-home"
        self.rows = []
        self.logs = scratch / "logs"
        self.logs.mkdir(parents=True, exist_ok=True)

    def env(self, extra=None):
        env = {k: v for k, v in os.environ.items() if not k.startswith("ANNEAL_AUTO_GC_")}
        env.update(ANNEAL_STORE_DIR="local", XDG_CONFIG_HOME=str(self.xdg),
                   CARGO_HOME=str(self.cargo_home), CARGO_TARGET_DIR="")
        env.pop("CARGO_TARGET_DIR")
        env.update(extra or {})
        return env

    def anneal(self, binary, *args, extra=None, check=True):
        cmd = [str(binary), *args, "--workspace-root", str(self.ws)]
        t0 = time.monotonic()
        r = sh(cmd, env=self.env(extra))
        dt = time.monotonic() - t0
        with open(self.logs / "commands.log", "a") as f:
            f.write(f"$ {' '.join(args)} [{binary}] rc={r.returncode} {dt:.3f}s\n{r.stdout}{r.stderr}\n")
        if check and r.returncode:
            raise SystemExit(f"{args} failed ({binary}):\n{r.stdout}\n{r.stderr}")
        return r, dt

    def record(self, phase, **fields):
        row = {"phase": phase, "volume_free_bytes": self.vol.free(),
               "volume_total_bytes": self.vol.total(), **fields}
        self.rows.append(row)
        print(json.dumps(row, sort_keys=True))

    # Fixture -----------------------------------------------------------

    def fixture(self):
        gen = self.ws / "gen"
        gen.mkdir(parents=True)
        rng = random.Random(7)
        build = []
        dup = rng.randbytes(2 * MIB)
        for i in range(12):
            # t08..t11 carry identical content: one blob, four action roots.
            data = dup if i >= 8 else rng.randbytes(2 * MIB)
            (gen / f"t{i:02}.src").write_bytes(data)
            build.append(
                f'genrule(name = "t{i:02}", srcs = ["t{i:02}.src"], outs = ["t{i:02}.out"], '
                f'cmd = "cat $(SRCS) > $(OUTS)", deterministic = True)')
        (gen / "BUILD").write_text("\n".join(build) + "\n")

        app = self.ws / "app"
        (app / "src").mkdir(parents=True)
        dep = app / "vendor/shared_core"
        (dep / "src").mkdir(parents=True)
        (dep / "Cargo.toml").write_text(
            '[package]\nname = "shared_core"\nversion = "0.1.0"\nedition = "2021"\n')
        (dep / "src/lib.rs").write_text("pub fn double(x: i32) -> i32 { x * 2 }\n")
        (dep / ".cargo-checksum.json").write_text('{"files":{}}')
        (app / ".cargo").mkdir()
        (app / ".cargo/config.toml").write_text(
            '[source.crates-io]\nreplace-with = "vendored-sources"\n\n'
            '[source.vendored-sources]\ndirectory = "vendor"\n')
        (app / "Cargo.toml").write_text(
            '[package]\nname = "app"\nversion = "0.1.0"\nedition = "2021"\n\n'
            '[dependencies]\nshared_core = "0.1.0"\n\n[workspace]\n')
        (app / "src/main.rs").write_text(
            'fn main() { println!("{}", shared_core::double(21)); }\n')
        (app / "BUILD").write_text('cargo_workspace(name = "ws")\n')
        r = sh(["cargo", "generate-lockfile", "--offline"], cwd=app, env=self.env())
        if r.returncode:
            raise SystemExit(f"generate-lockfile: {r.stderr}")
        self.xdg.mkdir(parents=True, exist_ok=True)

    def listing_digest(self):
        h = hashlib.sha256()
        root = self.ws / ".anneal"
        for p in sorted(root.rglob("*")):
            if p.is_file() and not p.is_symlink() and p.name != "lock":
                h.update(f"{p.relative_to(root)}\0{p.stat().st_size}\0".encode())
        return h.hexdigest()[:16]

    def cached_entries(self):
        """Paths of every retained result: CAS blobs, action records, warm trees."""
        root = self.ws / ".anneal"
        out = set()
        for sub in ("store/objects", "store/actions", "local/warm"):
            base = root / sub
            if base.exists():
                out.update(str(p.relative_to(root)) for p in base.rglob("*") if "locks" not in p.parts)
        return out

    def age(self, seconds):
        when = time.time() - seconds
        store = self.ws / ".anneal/store"
        for kind in ("actions", "objects"):
            for p in (store / kind).rglob("*"):
                if p.is_file() and not p.is_symlink() and "locks" not in p.parts:
                    os.utime(p, (when, when))
        for p in (self.ws / ".anneal/local/warm-meta").glob("*/inputs"):
            os.utime(p, (when, when))

    def ballast_to(self, free_target, tag="b"):
        """Fill the private volume until `free_target` bytes remain free."""
        ballast = self.vol.mount / "ballast"
        ballast.mkdir(exist_ok=True)
        i = 0
        remaining = self.vol.size_mib * MIB
        while (free := self.vol.free()) > free_target + MIB:
            chunk = min(8 * MIB, free - free_target)
            remaining -= chunk
            if remaining < 0:
                raise SystemExit("ballast would exceed the size of the private volume")
            (ballast / f"{tag}{i:04}").write_bytes(os.urandom(chunk))
            i += 1
        return sum(p.stat().st_size for p in ballast.iterdir())

    def stats(self, binary, *flags):
        r, _ = self.anneal(binary, "cache", "stats", *flags, check=False)
        return r

    # Scenarios -----------------------------------------------------------

    def run(self):
        a = self.args
        self.fixture()
        self.record("fixture", workspace_sources_bytes=12 * 2 * MIB)

        # Populate with the candidate. Cargo makes a warm tree whose rustc
        # outputs are APFS clones of CAS blobs.
        for i in range(12):
            self.anneal(a.candidate, "build", f"//gen:t{i:02}")
        _, cargo_s = self.anneal(a.candidate, "build", "//app:ws", "--exec-mode", "incremental")
        cand = json.loads(self.stats(a.candidate, "--json", "--physical").stdout)
        before_text = self.stats(a.before).stdout
        before_json_rc = self.stats(a.before, "--json").returncode
        self.record("accounting", cargo_build_s=round(cargo_s, 2),
                    logical=cand["logical"], dedup=cand["dedup"], physical=cand["physical"],
                    filesystem=cand["filesystem"], retention=cand["retention"],
                    before_stats_text=before_text.strip().splitlines(),
                    before_has_json=before_json_rc == 0)

        # Age everything three days, then reuse t00..t03 so they are recent.
        self.age(3 * DAY)
        for i in range(4):
            self.anneal(a.candidate, "build", f"//gen:t{i:02}")

        # Simulate pressure on the private volume only.
        floor_pct = a.floor_percent
        floor = self.vol.total() * floor_pct // 100
        ballast = self.ballast_to(floor - 6 * MIB)
        self.record("pressure", floor_percent=floor_pct, floor_bytes=floor,
                    ballast_bytes=ballast, below_floor=self.vol.free() < floor)

        # Baseline: no pressure control exists; its manual GC only drops garbage.
        digest = self.listing_digest()
        r, _ = self.anneal(a.before, "cache", "gc", "--dry-run", check=False)
        self.record("before_manual_dry_run", stdout=r.stdout.strip(), rc=r.returncode)
        free0 = self.vol.free()
        r, _ = self.anneal(a.before, "build", "//gen:t00", check=False)
        self.record("before_build_under_pressure", rc=r.returncode,
                    freed_bytes=self.vol.free() - free0,
                    stderr_tail=r.stderr.strip().splitlines()[-2:])

        # Candidate dry run: full plan, nothing changes.
        r, dry_s = self.anneal(a.candidate, "cache", "gc", "--dry-run", "--json",
                               "--min-free", f"{floor_pct}%")
        plan = json.loads(r.stdout)
        unchanged = self.listing_digest() == digest
        self.record("candidate_dry_run", seconds=round(dry_s, 3), unchanged=unchanged,
                    removed=plan["removed"], pressure=plan["pressure"])

        # Unconfigured candidate build under pressure: deletes nothing.
        free0 = self.vol.free()
        r, _ = self.anneal(a.candidate, "build", "//gen:t01")
        self.record("candidate_build_unconfigured", freed_bytes=self.vol.free() - free0,
                    unchanged=self.listing_digest() == digest,
                    stderr=[l for l in r.stderr.splitlines() if "free" in l])

        # Opted in: four concurrent builds race for one automatic pass.
        free0 = self.vol.free()
        env = {"ANNEAL_AUTO_GC_MIN_FREE": f"{floor_pct}%"}
        with ThreadPoolExecutor(4) as pool:
            results = list(pool.map(
                lambda t: self.anneal(a.candidate, "build", f"//gen:t{t:02}", extra=env,
                                      check=False),
                range(4)))
        notes = [l for r, _ in results for l in r.stderr.splitlines() if "automatic relief" in l]
        after = json.loads(self.stats(a.candidate, "--json").stdout)
        self.record("candidate_concurrent_auto", rcs=[r.returncode for r, _ in results],
                    relief_notes=notes, freed_bytes=self.vol.free() - free0,
                    stamps=sorted(p.name for p in (self.ws / ".anneal").rglob(".last-pressure*")),
                    actions_left=after["logical"]["actions"]["count"],
                    warm_left=after["logical"]["warm_trees"]["count"])

        # Recent results survived the automatic pass and still hit.
        r, _ = self.anneal(a.candidate, "build", "//gen:t02", extra=env)
        self.record("recent_hit_after_relief", cached="CACHED" in r.stdout)

        # Within the hourly cooldown a further build never re-scans.
        self.ballast_to(floor - 3 * MIB, tag="c")
        free0 = self.vol.free()
        r, _ = self.anneal(a.candidate, "build", "//gen:t03", extra=env)
        self.record("candidate_cooldown", freed_bytes=self.vol.free() - free0,
                    relief_notes=[l for l in r.stderr.splitlines() if "automatic relief" in l])

        # The baseline has no pressure option at all.
        r, _ = self.anneal(a.before, "cache", "gc", "--dry-run", "--min-free", "25%", check=False)
        self.record("before_min_free", rc=r.returncode, stderr=r.stderr.strip().splitlines()[:1])

        # Manual relief has no 24-hour grace: preview, then apply.
        digest = self.listing_digest()
        r, _ = self.anneal(a.candidate, "cache", "gc", "--dry-run", "--json",
                           "--min-free", f"{floor_pct}%")
        plan = json.loads(r.stdout)
        self.record("candidate_manual_dry_run", unchanged=self.listing_digest() == digest,
                    removed=plan["removed"], pressure=plan["pressure"])
        free0 = self.vol.free()
        r, man_s = self.anneal(a.candidate, "cache", "gc", "--json", "--min-free", f"{floor_pct}%")
        manual = json.loads(r.stdout)
        self.record("candidate_manual", seconds=round(man_s, 3), freed_bytes=self.vol.free() - free0,
                    removed=manual["removed"], pressure=manual["pressure"])

        # Evicted results rebuild; the warm tree recovers.
        r, t = self.anneal(a.candidate, "build", "//gen:t10")
        r2, t2 = self.anneal(a.candidate, "build", "//app:ws", "--exec-mode", "incremental")
        self.record("recovery", gen_rebuilt="CACHED" not in r.stdout, gen_s=round(t, 2),
                    cargo_s=round(t2, 2))

        # Nearly full with no floor configured: advise, never delete. A cache
        # hit still succeeds; a rebuild that needs space fails identically
        # in both binaries, but only the candidate says what to do.
        self.ballast_to(self.vol.total() * 4 // 100, tag="d")
        entries = self.cached_entries()
        free0 = self.vol.free()
        hit_b, _ = self.anneal(a.before, "build", "//gen:t10", check=False)
        hit_c, _ = self.anneal(a.candidate, "build", "//gen:t10", check=False)
        removed = sorted(entries - self.cached_entries())
        freed = self.vol.free() - free0
        miss_b, _ = self.anneal(a.before, "build", "//gen:t02", check=False)
        miss_c, _ = self.anneal(a.candidate, "build", "//gen:t02", check=False)
        free_lines = lambda r: [l for l in r.stderr.splitlines() if "free" in l]
        self.record("nearly_full_unconfigured", cached_entries=len(entries),
                    entries_removed=len(removed), freed_bytes=freed,
                    cached_hit_rc={"before": hit_b.returncode, "candidate": hit_c.returncode},
                    cached_hit_stderr={"before": free_lines(hit_b), "candidate": free_lines(hit_c)},
                    rebuild_rc={"before": miss_b.returncode, "candidate": miss_c.returncode},
                    rebuild_enospc="No space left" in miss_b.stdout + miss_b.stderr,
                    rebuild_stderr={"before": free_lines(miss_b), "candidate": free_lines(miss_c)})

        # Overhead of the probe on a fully cached build with room to spare.
        shutil.rmtree(self.vol.mount / "ballast")
        labels = (("unset", {}), ("min_free_1pct", {"ANNEAL_AUTO_GC_MIN_FREE": "1%"}))
        samples = {label: [] for label, _ in labels}
        for _ in range(a.repeats):  # interleaved so drift hits both equally
            for label, extra in labels:
                samples[label].append(self.anneal(a.candidate, "build", "//gen:t02", extra=extra)[1])
        timings = {label: {"median_s": round(statistics.median(v), 4), "min_s": round(min(v), 4),
                           "runs": len(v)} for label, v in samples.items()}
        self.record("probe_overhead", **timings)


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--before", type=Path, default=Path("target/outcomes/before/anneal"))
    p.add_argument("--candidate", type=Path, default=Path("target/debug/anneal"))
    p.add_argument("--scratch", type=Path, default=Path("target/outcomes/disk/run"))
    p.add_argument("--out", type=Path, default=Path("docs/benchmarks/outcome-disk.jsonl"))
    p.add_argument("--size-mib", type=int, default=160)
    p.add_argument("--floor-percent", type=int, default=25)
    p.add_argument("--repeats", type=int, default=15)
    a = p.parse_args()
    a.before, a.candidate = a.before.resolve(), a.candidate.resolve()
    if not 1 <= a.size_mib <= 256 or not 1 <= a.floor_percent <= 50 or a.repeats < 1:
        raise SystemExit("expected a 1–256 MiB image, 1–50% floor, and positive repeat count")
    scratch = a.scratch.resolve()
    scratch.mkdir(parents=True, exist_ok=True)
    scratch = Path(tempfile.mkdtemp(prefix="disk-", dir=scratch))
    started = time.time()
    with Volume(scratch, a.size_mib) as vol:
        h = Harness(a, vol, scratch)
        try:
            h.run()
        finally:
            image_bytes = vol.image.stat().st_size
    meta = {"phase": "meta", "image_mib": a.size_mib, "seconds": round(time.time() - started, 1),
            "sparse_image_bytes_at_end": image_bytes, "platform": sys.platform,
            "before": a.before.name, "candidate": a.candidate.name}
    print(json.dumps(meta))
    a.out.parent.mkdir(parents=True, exist_ok=True)
    with open(a.out, "w") as f:
        for row in [meta, *h.rows]:
            f.write(json.dumps(row, sort_keys=True).replace(str(scratch), "<scratch>") + "\n")


if __name__ == "__main__":
    main()
