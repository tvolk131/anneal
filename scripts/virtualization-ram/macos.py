"""macOS side of the RAM-sandbox study: read-only RAM-disk feasibility probes
plus an APFS control that runs the same fixture and guest task as Linux.

It never mounts, attaches a disk image, uses sudo or changes system settings.
Writable state: a scratch directory (default
target/virtualization/ram-macos-scratch, removed at the end) and OUT
(default target/virtualization/macos-ram).

Usage: python3 scripts/virtualization-ram/macos.py   (REPS=3 CONC_REPS=1 WORKERS="1 5 15 30")
"""
import ctypes
import json
import os
import platform
import shutil
import subprocess
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import fixture  # noqa: E402

REPO = os.path.abspath(os.path.join(HERE, "..", ".."))
OUT = os.environ.get("OUT", os.path.join(REPO, "target/virtualization/macos-ram"))
SCRATCH = os.environ.get("SCRATCH", os.path.join(REPO, "target/virtualization/ram-macos-scratch"))
REPS = int(os.environ.get("REPS", "3"))
CONC_REPS = int(os.environ.get("CONC_REPS", "1"))
WORKERS = [int(x) for x in os.environ.get("WORKERS", "1 5 15 30").split()]
mono = time.monotonic
libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True)


def emit(rec):
    rec.setdefault("t", round(time.time(), 3))
    with open(os.path.join(OUT, "results.jsonl"), "a") as f:
        f.write(json.dumps(rec, sort_keys=True) + "\n")


def sysctl(name):
    r = subprocess.run(["sysctl", "-n", name], capture_output=True, text=True)
    return r.stdout.strip() if r.returncode == 0 else None


def host_state():
    return {"pressure_level": sysctl("kern.memorystatus_vm_pressure_level"),
            "swap": " ".join((sysctl("vm.swapusage") or "").split()),
            "load": sysctl("vm.loadavg")}


def clonefile(src, dst):
    if libc.clonefile(src.encode(), dst.encode(), 0) != 0:
        e = ctypes.get_errno()
        raise OSError(e, os.strerror(e), dst)


def probes():
    mounts = subprocess.run(["mount"], capture_output=True, text=True).stdout.splitlines()
    usage = subprocess.run(["/sbin/mount_tmpfs"], capture_output=True, text=True)
    emit({"kind": "probe", "os": "macOS " + platform.mac_ver()[0], "cpu": sysctl("machdep.cpu.brand_string"),
          "ncpu": sysctl("hw.ncpu"), "memsize": int(sysctl("hw.memsize") or 0), "euid_is_root": os.geteuid() == 0,
          "mount_tmpfs_present": os.path.exists("/sbin/mount_tmpfs"),
          "mount_tmpfs_usage": (usage.stdout + usage.stderr).strip().splitlines()[:1],
          "hdiutil_present": shutil.which("hdiutil") is not None,
          "dev_shm_present": os.path.exists("/dev/shm"),
          "existing_tmpfs_mounts": sum(1 for m in mounts if "tmpfs" in m),
          "scratch_fs": next((m.split("(")[1].split(",")[0] for m in mounts
                              if m.split(" on ")[1].split(" (")[0] == "/System/Volumes/Data"), None),
          "not_attempted": ["mount_tmpfs (needs mount(2) privileges; a mount is a host change)",
                            "hdiutil attach ram:// (attaches a host-global device)"],
          "host": host_state()})


class Stage:
    def __init__(self, strategy, base, slot, opts):
        self.strategy, self.base, self.opts = strategy, base, dict(opts)
        self.path = os.path.join(SCRATCH, "stages", slot)
        self.rec = {"strategy": strategy, "slot": slot}

    def run(self):
        r = self.rec
        t0 = mono()
        try:
            if self.strategy == "apfs-clone":
                clonefile(self.base, self.path)
            else:
                subprocess.run(["cp", "-R", self.base, self.path], check=True)
            t1 = mono()
            self.opts["tmpdir"] = os.path.join(self.path, ".anneal-tmp")
            p = subprocess.run([sys.executable, "-I", os.path.join(HERE, "guest.py"), "task", self.path,
                                json.dumps(self.opts)], capture_output=True, text=True, timeout=1800)
            t2 = mono()
            g = json.loads((p.stdout.strip().splitlines() or ["{}"])[-1] or "{}")
            subprocess.run(["chmod", "-R", "u+w", self.path], check=True)
            shutil.rmtree(self.path)
            t3 = mono()
            ph = dict(g.get("phases", {}))
            ph.update(prepare=t1 - t0, drop=t3 - t2, total=t3 - t0)
            r["phases"] = {k: round(v * 1000, 2) for k, v in ph.items()}
            r["guest"] = {k: g.get(k) for k in ("ok", "error", "app_output", "c_build_bytes",
                                                "rust_target_bytes", "guest_logical_written")}
            r["ok"] = bool(g.get("ok"))
        except Exception as e:
            r["ok"] = False
            r["error"] = f"{type(e).__name__}: {e}"[:400]
            shutil.rmtree(self.path, ignore_errors=True)
        return r


def group(kind, strategy, base, n, rep, opts):
    stages = [Stage(strategy, base, f"{kind}-{strategy}-{n}-{rep}-w{i}", opts) for i in range(n)]
    h0 = host_state()
    res = [None] * n
    ths = [threading.Thread(target=lambda i=i: res.__setitem__(i, stages[i].run())) for i in range(n)]
    t0 = mono()
    for t in ths:
        t.start()
    for t in ths:
        t.join()
    rec = {"kind": kind, "strategy": strategy, "workers": n, "rep": rep,
           "wall_ms": round((mono() - t0) * 1000, 1), "ok": sum(1 for r in res if r.get("ok")),
           "failed": [r.get("error") or (r.get("guest") or {}).get("error") for r in res if not r.get("ok")][:3],
           "host_before": h0, "host_after": host_state()}
    if n == 1:
        rec["workers_detail"] = res
    else:
        stats = {}
        for k in ("prepare", "read", "write_small", "copyup_blob", "tmp_churn", "compile_c", "drop", "total"):
            v = sorted(r["phases"][k] for r in res if r.get("ok") and k in r["phases"])
            if v:
                stats[k] = {"median": v[len(v) // 2], "max": v[-1]}
        rec["phase_stats"] = stats
    emit(rec)


def main():
    os.makedirs(OUT, exist_ok=True)
    open(os.path.join(OUT, "results.jsonl"), "w").close()
    if os.path.exists(SCRATCH):
        raise SystemExit(f"scratch exists; remove it first: {SCRATCH}")
    os.makedirs(os.path.join(SCRATCH, "stages"))
    try:
        probes()
        bases = {}
        for prof in ("single", "conc"):
            b = os.path.join(SCRATCH, f"base-{prof}")
            fixture.generate(b, prof)
            fixture.seal(b)
            bases[prof] = b
        for rep in range(REPS):
            for s in (["apfs-clone", "apfs-copy"] if rep % 2 == 0 else ["apfs-copy", "apfs-clone"]):
                group("single", s, bases["single"], 1, rep, {"jobs": 2, "cargo": shutil.which("cargo") is not None})
        for rep in range(CONC_REPS):
            for n in WORKERS:
                for s in ("apfs-clone", "apfs-copy"):
                    group("conc", s, bases["conc"], n, rep, {"jobs": 1, "churn_mib": 8})
    finally:
        subprocess.run(["chmod", "-R", "u+w", SCRATCH])
        shutil.rmtree(SCRATCH, ignore_errors=True)
        emit({"kind": "end", "scratch_removed": not os.path.exists(SCRATCH), "host": host_state()})


if __name__ == "__main__":
    main()
