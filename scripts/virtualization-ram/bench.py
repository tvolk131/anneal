"""Linux RAM-sandbox study. Runs as root inside a disposable, memory-limited
Docker container; every sandbox runs as uid 1000 through unprivileged bwrap.

State it creates, all inside the container and gone with it:
  /vol/bench      anonymous Docker volume (ext4) for fixtures and disk sandboxes
  /mem/*          tmpfs mounts in the container's own mount namespace
  /sys/fs/cgroup/{orch,workers/...}  cgroups inside the container's cgroup ns
Writes results to OUT (default /results).

Knobs (env): REPS (single-worker reps, default 5), CONC_REPS (default 2),
WORKERS ("1 5 15 30"), WORKER_BUDGET_MIB (768), SCRATCH_CAP_MIB (1800).
"""
import glob
import hashlib
import json
import os
import shutil
import subprocess
import sys
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import fixture  # noqa: E402

HERE = os.path.dirname(os.path.abspath(__file__))
VOL = "/vol/bench"
OUT = os.environ.get("OUT", "/results")
CG = "/sys/fs/cgroup"
UID = 1000
REPS = int(os.environ.get("REPS", "5"))
CONC_REPS = int(os.environ.get("CONC_REPS", "2"))
WORKERS = [int(x) for x in os.environ.get("WORKERS", "1 5 15 30").split()]
BUDGET = int(os.environ.get("WORKER_BUDGET_MIB", "768")) << 20
SCRATCH_CAP = int(os.environ.get("SCRATCH_CAP_MIB", "1800")) << 20
MIB = 1 << 20
mono = time.monotonic
records = []


def emit(rec):
    rec.setdefault("t", round(time.time(), 3))
    records.append(rec)
    with open(os.path.join(OUT, "results.jsonl"), "a") as f:
        f.write(json.dumps(rec, sort_keys=True) + "\n")


def sh(*cmd, **kw):
    return subprocess.run(list(cmd), check=True, **kw)


def as_user(cmd):
    return ["setpriv", f"--reuid={UID}", f"--regid={UID}", "--clear-groups", *cmd]


def read(path, default=None):
    try:
        with open(path) as f:
            return f.read().strip()
    except OSError:
        return default


def kv(path):
    out = {}
    for line in (read(path, "") or "").splitlines():
        parts = line.split()
        if len(parts) == 2:
            out[parts[0]] = int(parts[1])
    return out


def psi_total(path):
    txt = read(path, "") or ""
    for line in txt.splitlines():
        if line.startswith("some"):
            return int(line.split("total=")[1])
    return None


def meminfo():
    m = {}
    for line in open("/proc/meminfo"):
        k, v = line.split(":")
        m[k] = int(v.split()[0]) * 1024
    return {k: m[k] for k in ("MemTotal", "MemAvailable", "Shmem", "SwapTotal", "SwapFree")}


# ---------------------------------------------------------------- cgroups
def setup_cgroups():
    """Move every container process into a leaf so the root can delegate."""
    os.makedirs(f"{CG}/orch", exist_ok=True)
    for pid in read(f"{CG}/cgroup.procs", "").split():
        try:
            with open(f"{CG}/orch/cgroup.procs", "w") as f:
                f.write(pid)
        except OSError:
            pass
    with open(f"{CG}/cgroup.subtree_control", "w") as f:
        f.write("+memory +pids +cpu")
    os.makedirs(f"{CG}/workers", exist_ok=True)
    with open(f"{CG}/workers/memory.max", "w") as f:
        f.write(str(BUDGET))
    with open(f"{CG}/workers/memory.swap.max", "w") as f:
        f.write("0")
    with open(f"{CG}/workers/cgroup.subtree_control", "w") as f:
        f.write("+memory +pids")


def new_cg(name, limits=None, parent=False):
    """Leaves hold processes; only parents delegate (no-internal-process rule)."""
    path = f"{CG}/workers/{name}"
    os.makedirs(path)
    if parent:
        with open(path + "/cgroup.subtree_control", "w") as f:
            f.write("+memory +pids")
    for k, v in (limits or {}).items():
        with open(f"{path}/{k}", "w") as f:
            f.write(str(v))
    return path


def drop_cg(path):
    for child in sorted(glob.glob(path + "/*/"), reverse=True):
        drop_cg(child.rstrip("/"))
    try:
        if read(path + "/cgroup.procs"):
            with open(path + "/cgroup.kill", "w") as f:
                f.write("1")
            time.sleep(0.2)
        os.rmdir(path)
    except OSError:
        pass


def in_cg(cg, cmd):
    """Start cmd as root inside cg; cmd itself drops privileges."""
    return ["sh", "-c", f'echo $$ > "{cg}/cgroup.procs" && exec "$@"', "sh", *cmd]


# ---------------------------------------------------------------- scratch guard
def scratch_used():
    # du, not statvfs: the anonymous volume shares the VM disk with others.
    r = subprocess.run(["du", "-sx", "-B1", VOL], capture_output=True, text=True)
    return int(r.stdout.split()[0]) if r.returncode == 0 else -1


def guard_scratch(label):
    used = scratch_used()
    if used > SCRATCH_CAP:
        emit({"kind": "abort", "reason": "scratch cap", "where": label, "used": used})
        raise SystemExit(f"scratch {used} > cap at {label}")
    return used


# ---------------------------------------------------------------- bwrap
def pick_bwrap():
    for path in sorted(glob.glob("/nix/store/*-bubblewrap-*/bin/bwrap")):
        r = subprocess.run([path, "--version"], capture_output=True, text=True)
        if r.returncode == 0:
            return path, r.stdout.strip()
    return "/usr/bin/bwrap", subprocess.run(["/usr/bin/bwrap", "--version"], capture_output=True, text=True).stdout.strip()


BWRAP, BWRAP_VERSION = pick_bwrap()
GUEST = ["python3", "-I", "/opt/ram/guest.py"]
COMMON = ["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc", "--die-with-parent",
          "--unshare-pid", "--setenv", "HOME", "/work"]


def strategy_args(strategy, base, slot, cap, cg):
    """Return (bwrap mount args, guest opts, host prepare fn, host drop fn)."""
    work = f"{VOL}/work/{slot}"

    def ush(*cmd):  # user command charged to the worker's cgroup
        sh(*in_cg(cg, as_user(list(cmd))))
    opts = {"tmpdir": "/work/.anneal-tmp"}
    prep = drop = None
    meas = None  # host path whose usage is the sandbox's private footprint
    if strategy in ("disk-private", "temp-only-ram"):
        def prep():
            os.makedirs(f"{VOL}/work", exist_ok=True)
            ush("cp", "-a", base, work)

        def drop():
            ush("chmod", "-R", "u+w", work)
            ush("rm", "-rf", work)
        args = ["--bind", work, "/work"]
        meas = work
        if strategy == "temp-only-ram":
            args += ["--size", str(cap), "--tmpfs", "/tmp"]
            opts["tmpdir"] = "/tmp"
    elif strategy == "tmpfs-whole":
        args = ["--ro-bind", base, "/srv"]  # an existing dir: / is read-only
        if cap:
            args += ["--size", str(cap)]
        args += ["--tmpfs", "/work"]
        opts["copy_from"] = "/srv"
    elif strategy == "overlay-ram":
        args = ["--overlay-src", base, "--tmp-overlay", "/work"]
    elif strategy == "overlay-ram-bounded":
        mnt = f"/mem/{slot}"

        def prep():
            os.makedirs(mnt, exist_ok=True)
            sh("mount", "-t", "tmpfs", "-o", f"size={cap},mode=0700,uid={UID},gid={UID}", "tmpfs", mnt)
            ush("mkdir", f"{mnt}/up", f"{mnt}/wk")

        def drop():
            sh("umount", mnt)
            os.rmdir(mnt)
        args = ["--overlay-src", base, "--overlay", f"{mnt}/up", f"{mnt}/wk", "/work"]
        meas = mnt
    elif strategy == "overlay-disk-upper":
        d = f"{VOL}/ovl/{slot}"

        def prep():
            os.makedirs(f"{VOL}/ovl", exist_ok=True)
            os.chown(f"{VOL}/ovl", UID, UID)
            os.makedirs(d)
            os.chown(d, UID, UID)
            ush("mkdir", f"{d}/up", f"{d}/wk")

        def drop():
            ush("chmod", "-R", "u+rwx", d)
            ush("rm", "-rf", d)
            os.rmdir(d) if os.path.exists(d) else None
        args = ["--overlay-src", base, "--overlay", f"{d}/up", f"{d}/wk", "/work"]
        meas = d
    else:
        raise ValueError(strategy)
    return args, opts, prep, drop, meas


STRATEGIES = ["disk-private", "tmpfs-whole", "overlay-ram", "temp-only-ram",
              "overlay-ram-bounded", "overlay-disk-upper"]
CONC_STRATEGIES = ["disk-private", "tmpfs-whole", "overlay-ram", "temp-only-ram"]


class Worker:
    def __init__(self, strategy, base, slot, cg, cap, extra_opts):
        self.strategy, self.slot, self.cg = strategy, slot, cg
        self.args, self.opts, self.prep, self.drop, self.meas = strategy_args(strategy, base, slot, cap, cg)
        self.opts.update(extra_opts)
        self.rec = {"strategy": strategy, "slot": slot}

    def run(self):
        r = self.rec
        t0 = mono()
        try:
            if self.prep:
                self.prep()
            t1 = mono()
            cmd = as_user([BWRAP, *COMMON, *self.args, "--chdir", "/work", "--",
                           *GUEST, "task", "/work", json.dumps(self.opts)])
            p = subprocess.run(in_cg(self.cg, cmd), capture_output=True, text=True, timeout=900)
            t2 = mono()
            r["exit"] = p.returncode
            last = (p.stdout.strip().splitlines() or ["{}"])[-1]
            try:
                g = json.loads(last)
            except json.JSONDecodeError:
                g = {"ok": False, "error": (p.stderr or p.stdout)[-600:]}
            r["guest"] = g
            r["cg_after_exit"] = kv(self.cg + "/memory.stat").get("shmem")
            if self.meas:
                du = subprocess.run(["du", "-sx", "-B1", self.meas], capture_output=True, text=True)
                r["host_footprint_bytes"] = int(du.stdout.split()[0]) if du.returncode == 0 else None
            if self.drop:
                self.drop()
            t3 = mono()
            ph = dict(g.get("phases", {}))
            ph["host_prepare"] = t1 - t0
            ph["launch"] = g.get("t_start", t1) - t1
            ph["exit"] = t2 - g.get("t_end", t2)
            ph["host_drop"] = t3 - t2
            ph["drop"] = ph["exit"] + ph["host_drop"]
            ph["prepare"] = ph["host_prepare"] + ph["launch"] + ph.get("prepare_copy", 0)
            ph["total"] = t3 - t0
            r["phases"] = {k: round(v * 1000, 2) for k, v in ph.items()}
            r["ok"] = bool(g.get("ok")) and p.returncode == 0
            if not r["ok"] and p.returncode and "error" not in g:
                r["stderr"] = p.stderr[-600:]
        except Exception as e:
            r["ok"] = False
            r["error"] = f"{type(e).__name__}: {e}"[:600]
            try:
                if self.drop:
                    self.drop()
            except Exception:
                pass
        return r


# ---------------------------------------------------------------- fixtures
def make_base(profile):
    base = f"{VOL}/base-{profile}"
    t = mono()
    fixture.generate(base, profile)
    fixture.seal(base)
    sh("chown", "-R", f"{UID}:{UID}", base)
    files = sum(len(f) for _, _, f in os.walk(base))
    size = sum(os.lstat(os.path.join(d, n)).st_size for d, _, fs in os.walk(base) for n in fs)
    emit({"kind": "fixture", "profile": profile, "files": files, "bytes": size,
          "gen_ms": round((mono() - t) * 1000)})
    return base


def tree_digest(base):
    h = hashlib.sha256()
    for d, dirs, files in os.walk(base):
        dirs.sort()
        for n in sorted(files):
            p = os.path.join(d, n)
            st = os.lstat(p)
            h.update(f"{os.path.relpath(p, base)}|{st.st_mode}|{st.st_size}|{st.st_mtime_ns}\n".encode())
            if os.path.isfile(p) and not os.path.islink(p):
                with open(p, "rb") as f:
                    h.update(hashlib.sha256(f.read()).digest())
    return h.hexdigest()


# ---------------------------------------------------------------- sampler
class Sampler(threading.Thread):
    def __init__(self, cg):
        super().__init__(daemon=True)
        self.cg, self.stop, self.peak_shmem, self.min_avail = cg, False, 0, None
        self.peak_current = 0

    def run(self):
        while not self.stop:
            s = kv(self.cg + "/memory.stat").get("shmem", 0)
            self.peak_shmem = max(self.peak_shmem, s)
            self.peak_current = max(self.peak_current, int(read(self.cg + "/memory.current", "0")))
            a = meminfo()["MemAvailable"]
            self.min_avail = a if self.min_avail is None else min(self.min_avail, a)
            time.sleep(0.1)


def run_group(kind, strategy, base, n, rep, cap, extra):
    name = f"{kind}-{strategy}-{n}-{rep}"
    cg = new_cg(name, parent=True)
    workers = []
    for i in range(n):
        wcg = new_cg(f"{name}/w{i}")
        workers.append(Worker(strategy, base, f"{name}-w{i}", wcg, cap, extra))
    ev0 = kv(f"{CG}/workers/memory.events")
    psi0 = psi_total(f"{CG}/workers/memory.pressure")
    vm0 = meminfo()
    samp = Sampler(cg)
    samp.start()
    t0 = mono()
    results = [None] * n
    threads = [threading.Thread(target=lambda i=i: results.__setitem__(i, workers[i].run())) for i in range(n)]
    for th in threads:
        th.start()
    for th in threads:
        th.join()
    wall = mono() - t0
    samp.stop = True
    samp.join()
    scratch = guard_scratch(name)
    rec = {
        "kind": kind, "strategy": strategy, "workers": n, "rep": rep, "cap": cap,
        "wall_ms": round(wall * 1000, 1),
        "ok": sum(1 for r in results if r and r.get("ok")),
        "failed": [{"slot": r["slot"], "error": r.get("error") or r.get("guest", {}).get("error") or r.get("stderr")}
                   for r in results if not (r and r.get("ok"))][:5],
        "memory_peak": int(read(cg + "/memory.peak", "0") or 0),
        "sampled_peak_current": samp.peak_current,
        "sampled_peak_shmem": samp.peak_shmem,
        "shmem_after_drop": kv(cg + "/memory.stat").get("shmem"),
        "oom_kill_delta": kv(f"{CG}/workers/memory.events").get("oom_kill", 0) - ev0.get("oom_kill", 0),
        "max_events_delta": kv(f"{CG}/workers/memory.events").get("max", 0) - ev0.get("max", 0),
        "psi_some_us_delta": (psi_total(f"{CG}/workers/memory.pressure") or 0) - (psi0 or 0),
        "vm_mem_available_before": vm0["MemAvailable"], "vm_mem_available_min": samp.min_avail,
        "scratch_used_after": scratch,
        "workers_detail": results if n <= 1 or kind == "single" else None,
    }
    if n > 1:
        keys = ["prepare", "read", "write_small", "copyup_blob", "tmp_churn", "compile_c", "drop", "total"]
        med = {}
        for k in keys:
            vals = sorted(r["phases"][k] for r in results if r and r.get("ok") and k in r.get("phases", {}))
            if vals:
                med[k] = {"median": vals[len(vals) // 2], "max": vals[-1]}
        rec["phase_stats"] = med
        rec["per_worker_shmem_after_writes_median"] = sorted(
            ((r.get("guest") or {}).get("cg_after_writes") or {}).get("shmem", 0) for r in results if r)[n // 2]
    drop_cg(cg)
    emit(rec)
    return rec


# ---------------------------------------------------------------- exhaustion
def exhaust_case(name, mounts, path, mib, limits, extra=None, timeout=120):
    cg = new_cg(f"ex-{name}", limits)
    pre_mounts = []
    try:
        for m in mounts.get("host_tmpfs", []):
            os.makedirs(m["dir"], exist_ok=True)
            sh("mount", "-t", "tmpfs", "-o", f"size={m['size']},mode=0700,uid={UID},gid={UID}", "tmpfs", m["dir"])
            for sub in m.get("mkdir", []):
                sh(*as_user(["mkdir", "-p", f"{m['dir']}/{sub}"]))
            pre_mounts.append(m["dir"])
        opts = {"path": path, "mib": mib}
        opts.update(extra or {})
        cmd = as_user([BWRAP, *COMMON, *mounts["args"], "--chdir", "/", "--",
                       *GUEST, "exhaust", "/", json.dumps(opts)])
        t = mono()
        timed_out = False
        try:
            p = subprocess.run(in_cg(cg, cmd), capture_output=True, text=True, timeout=timeout)
            out, code, err = p.stdout, p.returncode, p.stderr
        except subprocess.TimeoutExpired as e:
            timed_out = True
            out = (e.stdout or b"").decode() if isinstance(e.stdout, bytes) else (e.stdout or "")
            code, err = None, ""
            with open(cg + "/cgroup.kill", "w") as f:
                f.write("1")
        secs = mono() - t
        lines = out.strip().splitlines()
        reached = 0
        final = None
        for ln in lines:
            if ln.startswith("W "):
                reached = int(ln[2:])
            elif ln.startswith("{"):
                final = json.loads(ln)
        ev = kv(cg + "/memory.events")
        rec = {"kind": "exhaust", "case": name, "requested_mib": mib, "limits": limits,
               "exit": code, "timed_out": timed_out, "secs": round(secs, 3),
               "reached_mib": final["mib"] if final else reached,
               "guest": final, "oom_kill": ev.get("oom_kill", 0), "max_events": ev.get("max", 0),
               "high_events": ev.get("high", 0),
               "memory_peak": int(read(cg + "/memory.peak", "0") or 0),
               "shmem_after_exit": kv(cg + "/memory.stat").get("shmem"),
               "container_alive": True,
               "stderr": None if final else err[-400:]}
    finally:
        for m in pre_mounts:
            subprocess.run(["umount", m])
            os.rmdir(m)
        time.sleep(0.2)
        drop_cg(cg)
    emit(rec)
    return rec


def fallback_case(base, cap, rep):
    """RAM first with a hard cap; on ENOSPC rerun the same task on disk."""
    cg = new_cg(f"fb-{rep}")
    t = mono()
    extra = {"jobs": 2}
    # Workload: compile plus a 128 MiB test artifact, which cannot fit in cap.
    w = Worker("tmpfs-whole", base, f"fb-{rep}-ram", cg, cap, extra)
    big = as_user([BWRAP, *COMMON, *w.args, "--chdir", "/work", "--", "sh", "-c",
                   "cp -a /srv/. /work/ && python3 -I /opt/ram/guest.py exhaust / "
                   "'{\"path\": \"/work/out/artifact.bin\", \"mib\": 128}'"])
    p = subprocess.run(in_cg(cg, big), capture_output=True, text=True)
    ram_secs = mono() - t
    final = json.loads([ln for ln in p.stdout.splitlines() if ln.startswith("{")][-1]) if "{" in p.stdout else None
    t2 = mono()
    d = Worker("disk-private", base, f"fb-{rep}-disk", cg, cap, extra)  # same leaf cgroup
    d.prep()
    big = as_user([BWRAP, *COMMON, *d.args, "--chdir", "/work", "--",
                   *GUEST, "exhaust", "/", json.dumps({"path": "/work/out/artifact.bin", "mib": 128})])
    p2 = subprocess.run(in_cg(cg, big), capture_output=True, text=True)
    d.drop()
    disk_secs = mono() - t2
    ev = kv(cg + "/memory.events")
    drop_cg(cg)
    emit({"kind": "fallback", "rep": rep, "cap": cap, "ram_exit": p.returncode, "ram_result": final,
          "ram_attempt_secs": round(ram_secs, 3), "disk_exit": p2.returncode,
          "disk_secs": round(disk_secs, 3), "oom_kill": ev.get("oom_kill", 0)})


# ---------------------------------------------------------------- main
def main():
    os.makedirs(OUT, exist_ok=True)
    open(os.path.join(OUT, "results.jsonl"), "w").close()
    os.makedirs(VOL, exist_ok=True)
    os.makedirs("/opt/ram", exist_ok=True)
    shutil.copy(os.path.join(HERE, "guest.py"), "/opt/ram/guest.py")
    setup_cgroups()
    os.makedirs(f"{VOL}/work", exist_ok=True)
    os.chown(f"{VOL}/work", UID, UID)
    emit({"kind": "env", "kernel": os.uname().release, "machine": os.uname().machine,
          "cpus": os.cpu_count(), "bwrap": BWRAP_VERSION,
          "container_memory_max": read(f"{CG}/memory.max"),
          "container_swap_max": read(f"{CG}/memory.swap.max"),
          "workers_memory_max": BUDGET, "vm_meminfo": meminfo(),
          "gcc": subprocess.run(["gcc", "--version"], capture_output=True, text=True).stdout.splitlines()[0],
          "rustc": subprocess.run(["rustc", "--version"], capture_output=True, text=True).stdout.strip(),
          "vol_fs": subprocess.run(["stat", "-f", "-c", "%T", "/vol"], capture_output=True, text=True).stdout.strip(),
          "vm_psi_memory": read("/proc/pressure/memory")})

    only = os.environ.get("ONLY", "single conc exhaust fallback").split()
    base_s = make_base("single")
    base_c = make_base("conc")
    digests = {"single": tree_digest(base_s), "conc": tree_digest(base_c)}

    # Probes a scheduler could run before choosing RAM.
    emit({"kind": "probe", "probe": "tmp_overlay_unprivileged",
          "ok": subprocess.run(as_user([BWRAP, *COMMON, "--overlay-src", base_c, "--tmp-overlay", "/work", "--", "true"])).returncode == 0})
    emit({"kind": "probe", "probe": "tmpfs_size_unprivileged",
          "ok": subprocess.run(as_user([BWRAP, *COMMON, "--size", str(8 * MIB), "--tmpfs", "/work", "--",
                                        "sh", "-c", "df -k /work | tail -1"]), capture_output=True, text=True).stdout.split()[1:2] == ["8192"]})
    emit({"kind": "probe", "probe": "cgroup_budget",
          "memory_max": read(f"{CG}/workers/memory.max"), "memory_current": read(f"{CG}/workers/memory.current"),
          "psi": read(f"{CG}/workers/memory.pressure"), "vm_mem_available": meminfo()["MemAvailable"]})

    cap_single = 256 * MIB   # fits the 'single' tree (~66 MiB) + outputs
    cap_conc = 64 * MIB
    if "single" in only:
        for rep in range(REPS):
            order = STRATEGIES[rep % len(STRATEGIES):] + STRATEGIES[:rep % len(STRATEGIES)]
            for s in order:
                run_group("single", s, base_s, 1, rep, cap_single, {"jobs": 2, "cargo": True})
    if "conc" in only:
        for rep in range(CONC_REPS):
            for n in WORKERS:
                order = CONC_STRATEGIES[rep % 4:] + CONC_STRATEGIES[:rep % 4]
                for s in order:
                    run_group("conc", s, base_c, n, rep, cap_conc, {"jobs": 1, "churn_mib": 8})
    if "exhaust" in only:
        # Bounded by a size cap: ENOSPC, the process survives.
        exhaust_case("tmpfs-size-cap-96M", {"args": ["--size", str(96 * MIB), "--tmpfs", "/work"]},
                     "/work/big.bin", 160, {"memory.max": 192 * MIB, "memory.swap.max": 0})
        exhaust_case("overlay-upper-on-capped-tmpfs-96M",
                     {"host_tmpfs": [{"dir": "/mem/ex", "size": 96 * MIB, "mkdir": ["up", "wk"]}],
                      "args": ["--overlay-src", base_s, "--overlay", "/mem/ex/up", "/mem/ex/wk", "/work"]},
                     "/work/big.bin", 160, {"memory.max": 192 * MIB, "memory.swap.max": 0})
        # Copy-up of the 32 MiB blob counts against the cap before any write.
        exhaust_case("overlay-capped-24M-copyup-blob",
                     {"host_tmpfs": [{"dir": "/mem/ex", "size": 24 * MIB, "mkdir": ["up", "wk"]}],
                      "args": ["--overlay-src", base_s, "--overlay", "/mem/ex/up", "/mem/ex/wk", "/work"]},
                     "/work/small.bin", 1, {"memory.max": 192 * MIB, "memory.swap.max": 0},
                     extra={"chmod_blob": "/work/blob.bin"})
        # Bounded only by the cgroup: the kernel OOM-kills inside the sandbox.
        exhaust_case("tmp-overlay-cgroup-192M", {"args": ["--overlay-src", base_s, "--tmp-overlay", "/work"]},
                     "/work/big.bin", 320, {"memory.max": 192 * MIB, "memory.swap.max": 0})
        exhaust_case("tmpfs-nocap-cgroup-192M", {"args": ["--tmpfs", "/work"]},
                     "/work/big.bin", 320, {"memory.max": 192 * MIB, "memory.swap.max": 0})
        # memory.high below the need: throttling rather than a kill.
        exhaust_case("tmpfs-nocap-high-128M-max-192M", {"args": ["--tmpfs", "/work"]},
                     "/work/big.bin", 160, {"memory.high": 128 * MIB, "memory.max": 192 * MIB, "memory.swap.max": 0},
                     timeout=60)
        # Control: same write on disk under the same cgroup completes (page cache is reclaimable).
        os.makedirs(f"{VOL}/ex", exist_ok=True)
        os.chown(f"{VOL}/ex", UID, UID)
        exhaust_case("disk-cgroup-192M", {"args": ["--bind", f"{VOL}/ex", "/work"]},
                     "/work/big.bin", 320, {"memory.max": 192 * MIB, "memory.swap.max": 0})
        exhaust_case("disk-cgroup-192M-fsync-16M", {"args": ["--bind", f"{VOL}/ex", "/work"]},
                     "/work/big2.bin", 320, {"memory.max": 192 * MIB, "memory.swap.max": 0},
                     extra={"fsync_every": 16})
        shutil.rmtree(f"{VOL}/ex")
    if "fallback" in only:
        for rep in range(3):
            fallback_case(base_s, 96 * MIB, rep)

    after = {"single": tree_digest(base_s), "conc": tree_digest(base_c)}
    emit({"kind": "integrity", "base_unchanged": after == digests})
    emit({"kind": "end", "scratch_used": scratch_used(), "vm_meminfo": meminfo(),
          "vm_psi_memory": read("/proc/pressure/memory"),
          "leftover_mounts": [ln.split()[1] for ln in open("/proc/mounts") if ln.split()[1].startswith("/mem/")],
          "leftover_cgroups": [os.path.basename(p) for p in glob.glob(f"{CG}/workers/*/")]})


if __name__ == "__main__":
    main()
