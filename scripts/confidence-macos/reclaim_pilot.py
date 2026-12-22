#!/usr/bin/env python3
"""Pilot sandbox reclamation, interruption and concurrency on macOS.

Reuses the fixture of scripts/virtualization-perf/run.py: a cached genrule
`//:tree` produces N files and the uncacheable consumer `//:few` reads 16 of
them, so every `anneal build //:few` stages the tree (an APFS template clone
at N >= 256), runs `cat`, and retires the sandbox.

Sections (all on one binary; nothing is compared across binaries here):

  exit       K sequential consumer runs. Records CLI wall time from spawn
             to wait4, the -v phases (materialize, teardown), and whether
             any transient entry remains at exit.
  interrupt  Starts a consumer run and sends SIGKILL (or SIGTERM) as soon as a
             `.retired-*` sibling appears, that is while the background
             reclaimer is deleting. Then runs the consumer again and checks
             its output, that no transient entry remains, and records the
             next run's wall time (which includes boot recovery).
  concurrent Two workspaces share one store. Both consumers start at once on
             a tree no template exists for yet, so both race to build and
             publish it. Checks both outputs, then that the templates
             directory holds exactly one envelope and no stage or stale
             entries. Then two consumers in the same workspace start at once
             (they serialize on the workspace lock).

Every section checks consumer bytes against the expected output, and the
run ends with a store integrity check (every object hashes to its name).
Scratch is capped (default 1 GiB) and removed at exit unless --keep.

  python3 -I scripts/confidence-macos/reclaim_pilot.py \
      --anneal target/virtualization/guarded/anneal \
      --scratch target/confidence/macos/reclaim --out OUT.jsonl
"""

from __future__ import annotations

import argparse
import json
import os
import runpy
import shutil
import signal
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
PERF = runpy.run_path(str(ROOT / "scripts/virtualization-perf/run.py"))
Arm, expected_output, force_rmtree, walk_usage = (
    PERF["Arm"], PERF["expected_output"], PERF["force_rmtree"], PERF["walk_usage"])


def scratch_bytes(path: Path) -> int:
    return walk_usage(path)["physical_bytes"] if path.exists() else 0


def base_env() -> dict[str, str]:
    env = {k: v for k, v in os.environ.items()
           if not k.startswith("ANNEAL_") or k == "ANNEAL_TOOLCHAIN_MANIFEST"}
    env.update(ANNEAL_STORE_DIR="local", NO_COLOR="1", LC_ALL="C")
    if "ANNEAL_TOOLCHAIN_MANIFEST" not in env:
        env["ANNEAL_HOST_TOOLCHAINS"] = "1"
    return env


class Pilot:
    def __init__(self, args):
        self.args = args
        self.rows: list[dict] = []
        self.failures: list[str] = []

    def emit(self, row: dict) -> None:
        row = {"kind": "reclaim-pilot", "files": self.args.files,
               "loadavg_1m": round(os.getloadavg()[0], 1), **row}
        self.rows.append(row)
        print(json.dumps(row), flush=True)

    def check(self, ok: bool, what: str) -> None:
        if not ok:
            self.failures.append(what)
            print(f"FAIL: {what}", file=sys.stderr, flush=True)

    def cap(self) -> None:
        used = scratch_bytes(self.args.scratch)
        if used > self.args.cap_gib * (1 << 30):
            raise RuntimeError(f"scratch {used >> 20} MiB exceeds cap")

    def consume(self, arm, label: str) -> dict:
        rec, data = arm.build("few", self.args.timeout)
        ok = rec["exit"] == 0 and data == expected_output("few", self.args.files)
        self.check(ok, f"{label}: consumer exit {rec['exit']} or wrong bytes")
        left = arm.transient()
        return {"wall_ms": rec["wall_ms"], "cpu_ms": rec["cpu_ms"], "exit": rec["exit"],
                "executed": rec["executed"], "phases": rec["phases"], "output_ok": ok,
                "leftover_at_exit": left["entries"] + len(left["names"])}

    # -- sections -----------------------------------------------------------------

    def exit_section(self, arm) -> None:
        for i in range(self.args.trials):
            self.emit({"section": "exit", "trial": i, **self.consume(arm, f"exit {i}")})

    def interrupt_section(self, arm) -> None:
        for sig in (signal.SIGKILL, signal.SIGTERM):
            cmd = [str(arm.binary), "-v", "build", "//:few", "--out", str(arm.exports / "int.txt")]
            sandboxes = arm.local / "sandboxes"
            proc = subprocess.Popen(cmd, cwd=arm.ws, env=arm.env, stdout=subprocess.DEVNULL,
                                    stderr=subprocess.DEVNULL, stdin=subprocess.DEVNULL)
            t0 = time.perf_counter()
            killed_during = None
            while proc.poll() is None:
                if sandboxes.is_dir() and any(p.name.startswith(".retired-") for p in sandboxes.iterdir()):
                    proc.send_signal(sig)
                    killed_during = "reclaim"
                    break
                time.sleep(0.001)
            code = proc.wait()
            at_kill_ms = round((time.perf_counter() - t0) * 1000, 1)
            left = arm.transient()
            (arm.exports / "int.txt").unlink(missing_ok=True)
            after = self.consume(arm, f"after {sig.name}")
            self.check(after["leftover_at_exit"] == 0, f"after {sig.name}: transient entries remain")
            self.emit({"section": "interrupt", "signal": sig.name, "killed_during": killed_during,
                       "interrupted_exit": code, "interrupted_ms": at_kill_ms,
                       "leftover_after_interrupt": left["entries"] + len(left["names"]),
                       "leftover_names": left["names"][:4], "next_run": after})

    def concurrent_section(self, env: dict[str, str], scratch: Path) -> None:
        store = scratch / "shared-store"
        env = dict(env, ANNEAL_STORE_DIR=str(store))
        arms = [Arm(name, self.args.anneal, scratch / "concurrent", self.args.files, env)
                for name in ("a", "b")]
        produced, _ = arms[0].build("tree", self.args.timeout)
        self.check(produced["exit"] == 0, "concurrent: producer failed")
        templates = store / "templates"
        self.check(not templates.exists() or not any(templates.iterdir()),
                   "concurrent: a template existed before the race")

        def race(pair, label):
            procs = []
            for i, arm in enumerate(pair):
                out = arm.exports / f"race-{label}-{i}.txt"
                cmd = [str(arm.binary), "-v", "build", "//:few", "--out", str(out)]
                procs.append((subprocess.Popen(cmd, cwd=arm.ws, env=arm.env, stdout=subprocess.PIPE,
                                               stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL), out))
            t0 = time.perf_counter()
            results = []
            for proc, out in procs:
                text = proc.communicate(timeout=self.args.timeout)[0].decode("utf-8", "replace")
                data = out.read_bytes() if out.exists() else None
                ok = proc.returncode == 0 and data == expected_output("few", self.args.files)
                self.check(ok, f"concurrent {label}: exit {proc.returncode} or wrong bytes\n{text[-1500:]}")
                results.append({"exit": proc.returncode, "output_ok": ok})
            return round((time.perf_counter() - t0) * 1000, 1), results

        wall, results = race(arms, "two-workspaces")
        names = sorted(p.name for p in templates.iterdir()) if templates.is_dir() else []
        envelopes = [n for n in names if not n.startswith(".")]
        debris = [n for n in names if n.startswith(".")]
        self.check(len(envelopes) == 1, f"concurrent: {len(envelopes)} template envelopes")
        self.check(not debris, f"concurrent: template debris {debris}")
        left = [arm.transient() for arm in arms]
        self.check(all(not x["entries"] and not x["names"] for x in left),
                   "concurrent: transient entries remain")
        self.emit({"section": "concurrent", "case": "two-workspaces-one-store", "wall_ms": wall,
                   "results": results, "templates": len(envelopes), "template_debris": debris})

        wall, results = race([arms[0], arms[0]], "same-workspace")
        left = arms[0].transient()
        self.check(not left["entries"] and not left["names"], "same-workspace: transient entries remain")
        self.emit({"section": "concurrent", "case": "same-workspace", "wall_ms": wall,
                   "results": results})
        arms[0].objects = store / "objects"
        integrity = arms[0].store_integrity()
        self.check(integrity["objects"] > 0 and integrity["corrupt_count"] == 0,
                   "concurrent: shared store missing or corrupt")
        self.emit({"section": "concurrent", "case": "store-integrity",
                   "objects": integrity["objects"], "corrupt": integrity["corrupt_count"]})

    def run(self) -> int:
        args = self.args
        scratch = args.scratch
        env = base_env()
        try:
            arm = Arm("main", args.anneal, scratch, args.files, env)
            t0 = time.perf_counter()
            produced, _ = arm.build("tree", args.timeout)
            self.check(produced["exit"] == 0, "producer failed:\n" + produced["output"][-2000:])
            warm = self.consume(arm, "warm-up")
            self.emit({"section": "setup", "producer_ms": produced["wall_ms"], "first_consumer": warm,
                       "setup_ms": round((time.perf_counter() - t0) * 1000, 1)})
            self.cap()
            if "exit" in args.sections:
                self.exit_section(arm)
            if "interrupt" in args.sections:
                self.interrupt_section(arm)
            integrity = arm.store_integrity()
            self.check(integrity["corrupt_count"] == 0, "corrupt store objects")
            self.emit({"section": "integrity", "objects": integrity["objects"],
                       "corrupt": integrity["corrupt_count"],
                       "scratch_mib": scratch_bytes(scratch) >> 20})
            self.cap()
            if "concurrent" in args.sections:
                self.concurrent_section(env, scratch)
                self.emit({"section": "scratch", "scratch_mib": scratch_bytes(scratch) >> 20})
        finally:
            with args.out.open("a") as f:
                for row in self.rows:
                    f.write(json.dumps(row) + "\n")
            if not args.keep:
                force_rmtree(scratch)
        if self.failures:
            print(f"{len(self.failures)} failure(s)", file=sys.stderr)
            return 1
        return 0


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--anneal", type=Path, required=True)
    ap.add_argument("--scratch", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--files", type=int, default=20000)
    ap.add_argument("--trials", type=int, default=3)
    ap.add_argument("--sections", default="exit,interrupt,concurrent")
    ap.add_argument("--cap-gib", type=float, default=1.0)
    ap.add_argument("--timeout", type=float, default=900)
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()
    args.anneal = args.anneal.resolve()
    args.scratch = args.scratch.resolve()
    args.out = args.out.resolve()
    args.sections = set(args.sections.split(","))
    if args.scratch.exists():
        sys.exit(f"{args.scratch} exists; refusing to reuse scratch")
    return Pilot(args).run()


if __name__ == "__main__":
    sys.exit(main())
