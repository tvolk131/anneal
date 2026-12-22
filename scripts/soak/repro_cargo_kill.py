#!/usr/bin/env python3
"""Focused repro: SIGKILL a tiny offline Cargo build, then recover twice.

Usage: nix develop --command python3 scripts/soak/repro_cargo_kill.py \
           --anneal target/wave/before/anneal [--iterations 12] [--signal SIGKILL]
Prints one JSON line per iteration and exits 1 if any first recovery failed.
Everything lives under a fresh temporary root that is removed afterwards.
"""
import argparse, json, shutil, sys, tempfile, time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import soak  # noqa: E402

ap = argparse.ArgumentParser()
ap.add_argument("--anneal", required=True, type=Path)
ap.add_argument("--iterations", type=int, default=12)
ap.add_argument("--signal", choices=["SIGKILL", "SIGTERM"], default="SIGKILL")
ap.add_argument("--parent", type=Path)
a = ap.parse_args()
binary = a.anneal.resolve()
budget = ("--machine-jobs", "1", "--jobs", "1")
first_failures = 0
landed = 0
surviving_writers = 0


def attempt(s, ws):
    r = s.run(ws, "build", "//:tiny", "--json", *budget, check=False)
    try:
        rep = json.loads(r.stdout)
    except json.JSONDecodeError:
        return False, r.stderr[-300:]
    if rep.get("ok"):
        return True, ""
    text = json.dumps(rep)
    for marker in ("Current directory is invalid", "Directory not empty"):
        if marker in text:
            return False, marker
    return False, text[-300:]


for k in range(a.iterations):
    root = Path(tempfile.mkdtemp(prefix="anneal-repro-", dir=a.parent)).resolve()
    try:
        s = soak.Soak(binary, soak.resolve_config("smoke", {}), k, root)
        ws = s.new_ws("a")
        s.write_cargo(ws, 1000 + k)
        proc = s.spawn(ws, "build", "//:tiny", "--json", *budget)
        delay = 0.15 + 0.04 * (k % 8)
        time.sleep(delay)
        intr = s.interrupt(proc, a.signal) if proc.poll() is None else {"missed": True}
        busy = soak.is_locked(ws / ".anneal/local/cargo-writers")
        landed += int(not intr.get("missed"))
        surviving_writers += int(busy)
        ok1, why1 = attempt(s, ws)
        ok2, why2 = attempt(s, ws)
        first_failures += int(not ok1)
        print(json.dumps({"iteration": k, "delay_s": round(delay, 2), "interrupt_exit": intr.get("exit"),
                          "missed": bool(intr.get("missed")), "writer_alive_after_exit": busy, "first_recovery_ok": ok1,
                          "first_error": why1, "second_recovery_ok": ok2, "second_error": why2}))
    finally:
        shutil.rmtree(root, ignore_errors=True)
print(json.dumps({"first_recovery_failures": first_failures, "landed": landed, "surviving_writers": surviving_writers}))
sys.exit(1 if first_failures else 0 if landed else 2)
