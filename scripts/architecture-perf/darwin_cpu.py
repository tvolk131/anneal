"""Cross-check wait4 with sampled per-process CPU on a cold Darwin unit suite.

Only processes descended from the CLI are sampled. Each PID contributes its
largest observed user + system time once, even across exec. Short-lived
processes and unsampled tails are missing, so this is a lower bound.
"""
import argparse
import ctypes as c
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
import fixture
import run


def profile(binary, root):
    ws = root / "ws"
    fixture.generate(ws, 10)
    tmp = root / "tmp"
    tmp.mkdir()
    env = run.arm_env(os.environ, binary, tmp, {})
    lib = c.CDLL("/usr/lib/libproc.dylib")
    ratio = (c.c_uint32 * 2)()
    if c.CDLL(None).mach_timebase_info(c.byref(ratio)) or not ratio[1]:
        raise RuntimeError("cannot resolve the Mach clock")
    ms_per_tick = ratio[0] / ratio[1] / 1_000_000
    samples = {}

    def sample(pid):
        # rusage_info_v2 starts with a UUID followed by two uint64 CPU counters.
        info = (c.c_uint64 * 256)()
        if lib.proc_pid_rusage(pid, 2, c.byref(info)) == 0:
            ticks = info[2] + info[3]
            samples[pid] = max(samples.get(pid, 0), ticks)
        children = (c.c_int * 256)()
        n = lib.proc_listchildpids(pid, children, c.sizeof(children))
        for child in children[:max(0, n)]:
            if child > 0:
                sample(child)

    cmd = [binary, "--exec-mode", "hermetic", "--jobs", "1", "test", "//:ws", "--json"]
    with tempfile.TemporaryFile() as out, subprocess.Popen(cmd, cwd=ws, env=env, stdout=out) as proc:
        while True:
            sample(proc.pid)
            done, rc, usage = os.wait4(proc.pid, os.WNOHANG)
            if done:
                proc.returncode = os.waitstatus_to_exitcode(rc)
                break
            time.sleep(0.007)
        out.seek(0)
        report = json.load(out)
        if proc.returncode or not report["ok"]:
            raise RuntimeError("unit suite failed")
    return {
        "wait4_cpu_ms": round(1000 * (usage.ru_utime + usage.ru_stime)),
        "sampled_cpu_ms": round(sum(samples.values()) * ms_per_tick),
        "cli_cpu_ms": round(samples[proc.pid] * ms_per_tick),
        "processes_seen": len(samples),
        "compiler_misses": report["rustc"]["misses"],
        "cases": sum((a.get("cases") or {}).get("total", 0) for a in report["actions"]),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=Path, required=True)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    if sys.platform != "darwin":
        parser.error("requires Darwin libproc")
    arms = {"baseline": args.baseline.resolve(), "candidate": args.candidate.resolve()}
    results = {"sha256": {name: {p.name: hashlib.sha256(p.read_bytes()).hexdigest()
                                 for p in (binary, binary.with_name("anneal-rustc-wrapper"))}
                          for name, binary in arms.items()}, "trials": []}
    for trial in range(4):
        row = {}
        for name in (list(arms) if trial % 2 == 0 else list(reversed(arms))):
            with tempfile.TemporaryDirectory() as d:
                row[name] = profile(arms[name], Path(d))
                print(name, row[name], flush=True)
        results["trials"].append(row)
    args.out.write_text(json.dumps(results, indent=2) + "\n")


if __name__ == "__main__":
    main()
