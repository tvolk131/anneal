"""Workload that runs inside one sandbox (Linux bwrap or a macOS stage dir).

Usage: guest.py MODE ROOT JSON_OPTS
  MODE task    : prepare (optional copy), read, write, copy-up, temp churn,
                 real compile (make + optional cargo), measure. Prints one
                 JSON object on the last stdout line.
  MODE exhaust : write opts["mib"] MiB to opts["path"] in 1 MiB chunks,
                 printing "W <mib>" after each chunk, to find where a RAM
                 bound stops the sandbox.

Only the standard library; runs under `python3 -I`.
"""
import json
import os
import subprocess
import sys
import time

mono = time.monotonic


def walk_read(root):
    n = total = 0
    for dirpath, dirs, files in os.walk(root):
        dirs.sort()
        for name in sorted(files):
            path = os.path.join(dirpath, name)
            if os.path.islink(path):
                continue
            with open(path, "rb") as f:
                while True:
                    b = f.read(1 << 20)
                    if not b:
                        break
                    total += len(b)
            n += 1
    return n, total


def tree_bytes(path):
    total = 0
    for dirpath, _dirs, files in os.walk(path):
        for name in files:
            try:
                st = os.lstat(os.path.join(dirpath, name))
            except FileNotFoundError:
                continue
            total += st.st_blocks * 512
    return total


def cgroup_stat():
    """Memory charged to this sandbox's cgroup (Linux only)."""
    try:
        with open("/proc/self/cgroup") as f:
            rel = f.read().strip().split("::", 1)[1]
        base = "/sys/fs/cgroup" + rel
        stat = {}
        with open(base + "/memory.stat") as f:
            for line in f:
                k, v = line.split()
                if k in ("anon", "file", "shmem", "file_dirty"):
                    stat[k] = int(v)
        return stat
    except (OSError, IndexError):
        return None


def fs_used(path):
    st = os.statvfs(path)
    return (st.f_blocks - st.f_bfree) * st.f_frsize


def task(root, o):
    out = {"t_start": mono()}
    os.chdir(root)
    tmp = o["tmpdir"]
    os.makedirs(tmp, exist_ok=True)
    env = dict(os.environ, TMPDIR=tmp)
    written = 0
    ph = {}
    try:
        if o.get("copy_from"):
            t = mono()
            subprocess.run(["cp", "-a", o["copy_from"] + "/.", root], check=True)
            ph["prepare_copy"] = mono() - t
        out["cg_after_prepare"] = cgroup_stat()

        t = mono()
        out["read_files"], out["read_bytes"] = walk_read(root)
        ph["read"] = mono() - t

        files = []
        for dirpath, dirs, names in os.walk(os.path.join(root, "data")):
            dirs.sort()
            files += [os.path.join(dirpath, n) for n in sorted(names)
                      if not os.path.islink(os.path.join(dirpath, n))]
        t = mono()
        pad = b"x" * 4096
        for i, path in enumerate(files):
            if i % 100 == 0:          # 1 % edits: make writable, append 4 KiB
                os.chmod(path, 0o644)
                with open(path, "ab") as f:
                    f.write(pad)
                written += len(pad)
            if i % 100 == 1:          # 1 % new files
                with open(path + ".new", "wb") as f:
                    f.write(pad)
                written += len(pad)
            if i % 200 == 50:         # 0.5 % deletes
                os.unlink(path)
        ph["write_small"] = mono() - t

        # A 1-byte change to the big blob: overlayfs copies the whole file up.
        t = mono()
        os.chmod("blob.bin", 0o644)
        with open("blob.bin", "r+b") as f:
            f.write(b"!")
        written += 1
        ph["copyup_blob"] = mono() - t
        out["cg_after_writes"] = cgroup_stat()

        # Test-style temp churn: written then deleted.
        t = mono()
        churn = os.path.join(tmp, "churn.bin")
        churn_mib = o.get("churn_mib", 16)
        with open(churn, "wb") as f:
            for _ in range(churn_mib):
                f.write(os.urandom(1 << 20))
        written += churn_mib << 20
        out["cg_tmp_peak"] = cgroup_stat()
        os.unlink(churn)
        ph["tmp_churn"] = mono() - t

        t = mono()
        r = subprocess.run(["make", "-s", "-C", "src", f"-j{o.get('jobs', 1)}", "CC=cc", "app"],
                           env=env, capture_output=True, text=True)
        if r.returncode:
            raise RuntimeError("make failed: " + r.stderr[-400:])
        run = subprocess.run(["./src/app"], capture_output=True, text=True, check=True)
        out["app_output"] = run.stdout.strip()
        ph["compile_c"] = mono() - t
        out["c_build_bytes"] = tree_bytes("src/build") + os.lstat("src/app").st_blocks * 512

        if o.get("cargo") and os.path.isdir("rcrate"):
            cenv = dict(env, CARGO_HOME=os.path.join(root, ".cargo-home"),
                        CARGO_TARGET_DIR=os.path.join(root, "rcrate/target"),
                        CARGO_NET_OFFLINE="true", CARGO_INCREMENTAL="1")
            t = mono()
            r = subprocess.run(["cargo", "build", "-q", "--offline", f"-j{o.get('jobs', 1)}",
                                "--manifest-path", "rcrate/Cargo.toml"],
                               env=cenv, capture_output=True, text=True)
            if r.returncode:
                raise RuntimeError("cargo failed: " + r.stderr[-400:])
            ph["compile_rust"] = mono() - t
            out["rust_target_bytes"] = tree_bytes("rcrate/target")
        out["cg_after_exec"] = cgroup_stat()
        out["fs_used_root"] = fs_used(root)
        out["fs_used_tmp"] = fs_used(tmp)
        out["guest_logical_written"] = written
        out["ok"] = True
    except Exception as e:  # report, do not hide
        out["ok"] = False
        out["error"] = f"{type(e).__name__}: {e}"[:600]
    out["phases"] = ph
    out["t_end"] = mono()
    print(json.dumps(out), flush=True)
    return 0 if out["ok"] else 3


def exhaust(o):
    t = mono()
    chunk = os.urandom(1 << 20)
    done = 0
    try:
        os.makedirs(os.path.dirname(o["path"]), exist_ok=True)
        if o.get("chmod_blob"):
            os.chmod(o["chmod_blob"], 0o644)
        with open(o["path"], "wb") as f:
            for _ in range(o["mib"]):
                f.write(chunk)
                f.flush()
                done += 1
                if o.get("fsync_every") and done % o["fsync_every"] == 0:
                    os.fsync(f.fileno())
                print(f"W {done}", flush=True)
        print(json.dumps({"ok": True, "mib": done, "secs": mono() - t}), flush=True)
        return 0
    except OSError as e:
        print(json.dumps({"ok": False, "mib": done, "secs": mono() - t,
                          "errno": e.errno, "error": os.strerror(e.errno or 0)}), flush=True)
        return 4


if __name__ == "__main__":
    mode, root, opts = sys.argv[1], sys.argv[2], json.loads(sys.argv[3])
    if mode == "task":
        sys.exit(task(root, opts))
    sys.exit(exhaust(opts))
