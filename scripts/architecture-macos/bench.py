#!/usr/bin/env python3
"""Measure APFS private sandbox staging and lifecycle alternatives on macOS.

Self-contained (Python stdlib + libSystem via ctypes). Everything is created
under --scratch (default target/architecture/macos/run-<pid>) and removed at
exit unless --keep. Nothing outside the scratch directory is written except
the --jsonl results file.

Sections
  probes  clone semantics on an edge-case tree, mutation attempts under
          native (no isolation) and Seatbelt write-deny, teardown hazards.
  cycles  timed stage -> work -> verify -> teardown cycles for a
          many-small-file tree and a large-file tree, comparing:
            cas_files_verify  production-like: per-file fclonefileat from a
                              content-addressed store + SHA-256 verify
            cas_files         same without verification
            dir_clone         one clonefile(2) of a materialized template
            dir_clone_checked dir_clone + production-style validation walk
            cp_clone          /bin/cp -cRp (native per-file clonefile)
            private_copy      byte copy per file (no sharing)
            hardlink_farm     hardlink every file (UNSAFE reference)
            warm_resync       persistent stage, stat-diff repair after work
          plus a teardown comparison (rm -rf, shutil.rmtree, rename-away).

The Python implementation adds per-file interpreter overhead, so per-file
strategies are upper bounds relative to the Rust implementation; cp_clone is
the native per-file reference.
"""

import argparse
import ctypes
import hashlib
import itertools
import json
import mmap
import os
import random
import shutil
import stat
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
DEFAULT_SCRATCH = REPO / "target" / "architecture" / "macos"
BUDGET_BYTES = int(1.5 * 1024**3)
MiB = 1024 * 1024

libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True)
libc.clonefile.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_uint32]
libc.clonefile.restype = ctypes.c_int
libc.fclonefileat.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint32]
libc.fclonefileat.restype = ctypes.c_int
CLONE_NOFOLLOW = 0x1
AT_FDCWD = -2
_tmp_counter = itertools.count()


def clonefile(src, dst, flags=CLONE_NOFOLLOW):
    if libc.clonefile(os.fsencode(str(src)), os.fsencode(str(dst)), flags) != 0:
        e = ctypes.get_errno()
        raise OSError(e, os.strerror(e), str(dst))


def fclonefileat(fd, dst):
    if libc.fclonefileat(fd, AT_FDCWD, os.fsencode(str(dst)), 0) != 0:
        e = ctypes.get_errno()
        raise OSError(e, os.strerror(e), str(dst))


def now():
    return time.perf_counter()


def free_bytes(path):
    os.sync()
    s = os.statvfs(path)
    return s.f_bavail * s.f_frsize


def sha256_path(path):
    h = hashlib.sha256()
    with open(path, "rb", buffering=0) as f:
        while True:
            b = f.read(MiB)
            if not b:
                break
            h.update(b)
    return h.hexdigest()


def walk(root):
    """Yield (rel, abs, lstat) for every entry below root, never following links."""
    stack = [""]
    while stack:
        rel = stack.pop()
        base = os.path.join(root, rel) if rel else str(root)
        with os.scandir(base) as it:
            for e in it:
                r = os.path.join(rel, e.name) if rel else e.name
                st = e.stat(follow_symlinks=False)
                yield r, e.path, st
                if stat.S_ISDIR(st.st_mode):
                    stack.append(r)


def snapshot(root, hash_files=True, pool=None):
    """Full lstat + content inventory. Includes ctime so chmod/link/same-size
    edits through another name are visible even if mtime is restored."""
    root = str(root)
    st = os.lstat(root)
    out = {".": ("d", st.st_mode, st.st_ino, st.st_mtime_ns, st.st_ctime_ns, st.st_flags)}
    files = []
    for rel, path, st in walk(root):
        if stat.S_ISREG(st.st_mode):
            out[rel] = ["f", st.st_mode, st.st_ino, st.st_mtime_ns, st.st_ctime_ns,
                        st.st_flags, st.st_size, st.st_nlink, None]
            files.append((rel, path))
        elif stat.S_ISLNK(st.st_mode):
            out[rel] = ("l", st.st_mode, st.st_ino, st.st_mtime_ns, st.st_ctime_ns,
                        st.st_flags, os.readlink(path))
        elif stat.S_ISDIR(st.st_mode):
            out[rel] = ("d", st.st_mode, st.st_ino, st.st_mtime_ns, st.st_ctime_ns, st.st_flags)
        else:
            out[rel] = ("o", st.st_mode, st.st_ino, st.st_mtime_ns, st.st_ctime_ns, st.st_flags)
    if hash_files:
        def h(item):
            rel, path = item
            try:
                return rel, sha256_path(path)
            except PermissionError:
                return rel, "EACCES"
        it = pool.map(h, files) if pool else map(h, files)
        for rel, digest in it:
            out[rel][8] = digest
    return {k: tuple(v) for k, v in out.items()}


FIELDS = {"f": ("kind", "mode", "ino", "mtime", "ctime", "flags", "size", "nlink", "sha256"),
          "l": ("kind", "mode", "ino", "mtime", "ctime", "flags", "target"),
          "d": ("kind", "mode", "ino", "mtime", "ctime", "flags"),
          "o": ("kind", "mode", "ino", "mtime", "ctime", "flags")}


def diff(a, b, limit=6):
    """Return (count, examples) of entries that differ between snapshots."""
    n, ex = 0, []
    for k in sorted(set(a) | set(b)):
        va, vb = a.get(k), b.get(k)
        if va == vb:
            continue
        n += 1
        if len(ex) < limit:
            if va is None or vb is None:
                ex.append(f"{k}: {'added' if va is None else 'deleted'}")
            else:
                names = FIELDS.get(va[0], ())
                changed = [names[i] if i < len(names) else str(i)
                           for i in range(max(len(va), len(vb)))
                           if (va[i] if i < len(va) else None) != (vb[i] if i < len(vb) else None)]
                ex.append(f"{k}: {','.join(changed)}")
    return n, ex


def content_view(snap):
    """kind, permission bits, size, content/target only: what a consumer of
    the tree can observe, ignoring inode/ctime/nlink bookkeeping."""
    out = {}
    for k, v in snap.items():
        if v[0] == "f":
            out[k] = ("f", stat.S_IMODE(v[1]), v[6], v[8])
        elif v[0] == "l":
            out[k] = ("l", v[6])
        else:
            out[k] = (v[0], stat.S_IMODE(v[1]))
    return out


def content_diff(a, b):
    ca, cb = content_view(a), content_view(b)
    return sum(1 for k in set(ca) | set(cb) if k != "." and ca.get(k) != cb.get(k))


def tree_usage(root):
    files = logical = allocated = 0
    for _, _, st in walk(root):
        if stat.S_ISREG(st.st_mode):
            files += 1
            logical += st.st_size
            allocated += st.st_blocks * 512
    return files, logical, allocated


def force_remove(path):
    """Remove a tree even if it has read-only dirs or user-immutable flags."""
    p = str(path)
    if not os.path.lexists(p):
        return
    subprocess.run(["/usr/bin/chflags", "-R", "-P", "nouchg", p], capture_output=True)
    subprocess.run(["/bin/chmod", "-R", "-P", "u+rwx", p], capture_output=True)
    subprocess.run(["/bin/rm", "-rf", p], check=True)


def loadavg():
    return [round(x, 1) for x in os.getloadavg()]


# --------------------------------------------------------------------------
# Fixtures


def write_random(path, size, rng, mode):
    with open(path, "wb") as f:
        left = size
        while left:
            n = min(left, 8 * MiB)
            f.write(rng.randbytes(n))
            left -= n
    os.chmod(path, mode)


def make_small_tree(root, nfiles, seed):
    """node_modules / venv-like: many small files, some executables, relative links."""
    rng = random.Random(seed)
    os.makedirs(root)
    per_dir = 100
    ndirs = max(1, nfiles // per_dir)
    for i in range(nfiles):
        d = os.path.join(root, f"pkg{(i // per_dir) // 10:03d}", f"mod{(i // per_dir) % 10}")
        if i % per_dir == 0:
            os.makedirs(d, exist_ok=True)
        r = rng.random()
        size = (rng.randint(128, 2048) if r < 0.70 else
                rng.randint(2048, 12288) if r < 0.95 else rng.randint(12288, 65536))
        exe = rng.random() < 0.03
        write_random(os.path.join(d, f"f{i:06d}.js"), size, rng, 0o755 if exe else 0o644)
        if i % per_dir == 1 and rng.random() < 0.5:
            # .bin-style relative symlink to a sibling
            os.symlink(f"f{i - 1:06d}.js", os.path.join(d, f"bin{i:06d}"))
    return ndirs


def make_large_tree(root, total_mib, seed):
    """Build-output-like: two big blobs plus 1 MiB objects."""
    rng = random.Random(seed)
    os.makedirs(os.path.join(root, "deps"))
    big = [total_mib // 2, total_mib // 8]  # rest: 1 MiB objects
    for i, m in enumerate(big):
        write_random(os.path.join(root, f"big{i}.bin"), m * MiB, rng, 0o644)
    for i in range(total_mib - sum(big)):
        write_random(os.path.join(root, "deps", f"obj{i:03d}.rlib"), MiB, rng,
                     0o755 if i % 16 == 0 else 0o644)


def build_store(source, store, pool):
    """Content-addressed store: objects/<aa>/<sha256>, mode 0444, cloned from
    the source (so it shares blocks). Returns a tree manifest."""
    manifest = []  # ("d", rel) | ("f", rel, digest, exe) | ("l", rel, target)
    files = []
    for rel, path, st in sorted(walk(source)):
        if stat.S_ISDIR(st.st_mode):
            manifest.append(("d", rel))
        elif stat.S_ISLNK(st.st_mode):
            manifest.append(("l", rel, os.readlink(path)))
        elif stat.S_ISREG(st.st_mode):
            files.append((rel, path, bool(st.st_mode & 0o111)))
    digests = list(pool.map(lambda f: sha256_path(f[1]), files))
    os.makedirs(os.path.join(store, "objects"))
    seen = set()
    for (rel, path, exe), dg in zip(files, digests):
        manifest.append(("f", rel, dg, exe))
        if dg in seen:
            continue
        seen.add(dg)
        d = os.path.join(store, "objects", dg[:2])
        os.makedirs(d, exist_ok=True)
        obj = os.path.join(d, dg)
        tmp = obj + ".tmp"
        clonefile(path, tmp)
        os.chmod(tmp, 0o444)
        os.rename(tmp, obj)
    return manifest


def obj_path(store, dg):
    return os.path.join(store, "objects", dg[:2], dg)


# --------------------------------------------------------------------------
# Staging strategies (each creates `dest`, which must not exist)


def stage_cas_files(ctx, dest, verify):
    """Mirror anneal-cas materialize_verified on macOS: open blob O_NOFOLLOW,
    fclonefileat to a unique temp in the destination dir, verify SHA-256 of
    the private staged inode, refresh mtime + chmod for executables, rename."""
    store, manifest = ctx["store"], ctx["manifest"]
    os.mkdir(dest)
    for e in manifest:
        if e[0] == "d":
            os.makedirs(os.path.join(dest, e[1]), exist_ok=True)

    def place(e):
        _, rel, dg, exe = e
        target = os.path.join(dest, rel)
        fd = os.open(obj_path(store, dg), os.O_RDONLY | os.O_NOFOLLOW)
        try:
            if not stat.S_ISREG(os.fstat(fd).st_mode):
                raise OSError("not regular")
            tmp = os.path.join(os.path.dirname(target), f".anneal-cas-stage-{next(_tmp_counter)}")
            fclonefileat(fd, tmp)
        finally:
            os.close(fd)
        if verify and sha256_path(tmp) != dg:
            raise OSError("corrupt")
        if exe:  # clone_private_into(writable=false, executable=true)
            os.utime(tmp)
            os.chmod(tmp, 0o555)
        os.rename(tmp, target)

    list(ctx["pool"].map(place, [e for e in manifest if e[0] == "f"]))
    for e in manifest:
        if e[0] == "l":
            os.symlink(e[2], os.path.join(dest, e[1]))


def validate_clone(dest):
    """Production validate_clone shape, extended to accept relative,
    non-escaping symlinks (production rejects all symlinks)."""
    bad = links = 0
    for rel, path, st in walk(dest):
        if stat.S_ISREG(st.st_mode):
            bad += st.st_nlink != 1
        elif stat.S_ISLNK(st.st_mode):
            links += 1
            t = os.readlink(path)
            depth = rel.count("/")
            if t.startswith("/") or os.path.normpath(t).split("/").count("..") > depth:
                bad += 1
        elif not stat.S_ISDIR(st.st_mode):
            bad += 1
    if bad:
        raise OSError(f"clone validation failed: {bad} entries")
    return links


def stage_dir_clone(ctx, dest, checked):
    clonefile(ctx["template"], dest)
    if checked:
        validate_clone(dest)
        os.utime(dest, ns=(os.lstat(ctx["template"]).st_atime_ns,
                           os.lstat(ctx["template"]).st_mtime_ns))


def stage_cp_clone(ctx, dest):
    subprocess.run(["/bin/cp", "-cRp", ctx["template"], dest], check=True)


def copy_bytes(src, dst, mode, mtime_ns):
    fi = os.open(src, os.O_RDONLY | os.O_NOFOLLOW)
    fo = os.open(dst, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        while True:
            b = os.read(fi, MiB)
            if not b:
                break
            os.write(fo, b)
    finally:
        os.close(fi)
        os.close(fo)
    os.chmod(dst, stat.S_IMODE(mode))
    os.utime(dst, ns=(mtime_ns, mtime_ns))


def stage_private_copy(ctx, dest):
    src = ctx["template"]
    os.mkdir(dest)
    files, links = [], []
    for rel, path, st in sorted(walk(src)):
        if stat.S_ISDIR(st.st_mode):
            os.makedirs(os.path.join(dest, rel), exist_ok=True)
        elif stat.S_ISLNK(st.st_mode):
            links.append((rel, os.readlink(path)))
        else:
            files.append((path, os.path.join(dest, rel), st.st_mode, st.st_mtime_ns))
    list(ctx["pool"].map(lambda f: copy_bytes(*f), files))
    for rel, t in links:
        os.symlink(t, os.path.join(dest, rel))


def stage_hardlink_farm(victim, dest, pool):
    os.mkdir(dest)
    files = []
    for rel, path, st in sorted(walk(victim)):
        if stat.S_ISDIR(st.st_mode):
            os.makedirs(os.path.join(dest, rel), exist_ok=True)
        elif stat.S_ISLNK(st.st_mode):
            os.symlink(os.readlink(path), os.path.join(dest, rel))
        else:
            files.append((path, os.path.join(dest, rel)))
    list(pool.map(lambda f: os.link(*f), files))


def stat_manifest(dest):
    return {rel: (st.st_mode, st.st_ino, st.st_size, st.st_mtime_ns, st.st_ctime_ns)
            for rel, _, st in walk(dest)}


def warm_reset(ctx, dest, expected):
    """Bring a used stage back to the template state by stat drift: re-place
    changed/missing files from the store, delete extras. Mirrors the warm
    manifest sync (stat drift check -> re-place) without digest bookkeeping."""
    by_rel = {e[1]: e for e in ctx["manifest"]}
    seen = {}
    extras = []
    for rel, path, st in walk(dest):
        seen[rel] = (st.st_mode, st.st_ino, st.st_size, st.st_mtime_ns, st.st_ctime_ns)
        if rel not in expected:
            extras.append((rel, path, st))
    # remove extras (outermost first; nested ones vanish with their parent)
    removed = 0
    for rel, path, st in sorted(extras, key=lambda x: x[0].count("/")):
        if not os.path.lexists(path):
            continue
        if stat.S_ISDIR(st.st_mode):
            force_remove(path)
        else:
            os.unlink(path)
        removed += 1
    repaired = 0
    for rel in sorted(expected, key=lambda r: r.count("/")):
        if seen.get(rel) == expected[rel]:
            continue
        e = by_rel[rel]
        path = os.path.join(dest, rel)
        if e[0] == "d":
            if not os.path.isdir(path) or os.path.islink(path):
                if os.path.lexists(path):
                    os.unlink(path)
                os.mkdir(path)
            os.chmod(path, stat.S_IMODE(expected[rel][0]))
            continue
        if os.path.lexists(path):
            os.unlink(path)
        if e[0] == "l":
            os.symlink(e[2], path)
        else:
            fd = os.open(obj_path(ctx["store"], e[2]), os.O_RDONLY | os.O_NOFOLLOW)
            try:
                fclonefileat(fd, path)
            finally:
                os.close(fd)
            if e[3]:
                os.chmod(path, 0o555)
        repaired += 1
    # directory mtimes changed by add/delete are tolerated (as in production)
    return repaired, removed


# --------------------------------------------------------------------------
# Representative work


def do_work(dest, seed, add_size):
    """Read every input; mutate a few percent; run a failing command."""
    rng = random.Random(seed)
    t0 = now()
    files = sorted(rel for rel, _, st in walk(dest) if stat.S_ISREG(st.st_mode))
    nread = 0
    for rel in files:
        with open(os.path.join(dest, rel), "rb", buffering=0) as f:
            while True:
                b = f.read(MiB)
                if not b:
                    break
                nread += len(b)
    t1 = now()
    chmods = 0

    def writable(path):
        nonlocal chmods
        if not os.access(path, os.W_OK):
            os.chmod(path, stat.S_IMODE(os.lstat(path).st_mode) | 0o200)
            chmods += 1

    pick = rng.sample(files, k=len(files))
    n_mod = max(4, len(files) // 100)
    n_del = max(2, len(files) // 200)
    mod, rest = pick[:n_mod], pick[n_mod:]
    dele, rest = rest[:n_del], rest[n_del:]
    for rel in mod:  # append 4 KiB
        p = os.path.join(dest, rel)
        writable(p)
        with open(p, "ab") as f:
            f.write(b"w" * 4096)
    big = [r for r in files if os.path.getsize(os.path.join(dest, r)) >= 4 * MiB]
    for rel in big:  # pwrite 1 MiB at three offsets (partial COW)
        p = os.path.join(dest, rel)
        writable(p)
        size = os.path.getsize(p)
        fd = os.open(p, os.O_WRONLY)
        for off in (0, size // 2, size - MiB):
            os.pwrite(fd, b"p" * MiB, off)
        os.close(fd)
    m = os.path.join(dest, rest[0])  # mmap write
    writable(m)
    with open(m, "r+b") as f, mmap.mmap(f.fileno(), 0) as mm:
        mm[0:1] = b"M"
        mm.flush()
    t = os.path.join(dest, rest[1])  # truncate
    writable(t)
    os.truncate(t, os.path.getsize(t) // 2)
    for rel in rest[2:12]:  # chmod +x / -w
        p = os.path.join(dest, rel)
        os.chmod(p, stat.S_IMODE(os.lstat(p).st_mode) ^ 0o111)
    hl_src = os.path.join(dest, rest[12])  # hardlink inside the stage, write through it
    os.link(hl_src, hl_src + ".hl")
    writable(hl_src + ".hl")
    with open(hl_src + ".hl", "ab") as f:
        f.write(b"h")
    os.symlink(os.path.basename(rest[13]), os.path.join(dest, rest[13] + ".link"))
    os.rename(os.path.join(dest, rest[14]), os.path.join(dest, rest[14] + ".moved"))
    for rel in dele:
        os.unlink(os.path.join(dest, rel))
    os.makedirs(os.path.join(dest, "new", "nested"))
    for i in range(max(2, len(files) // 100)):
        with open(os.path.join(dest, "new", "nested", f"n{i}"), "wb") as f:
            f.write(rng.randbytes(add_size))
    rmtree_dir = dele[-1].count("/") >= 2  # a whole package dir (small tree only)
    if rmtree_dir:
        shutil.rmtree(os.path.join(dest, os.path.dirname(dele[-1])))
    t2 = now()
    fail = subprocess.run(
        ["/bin/sh", "-c", f'chmod u+w "{rest[15]}"; echo partial >> "{rest[15]}"; '
                          f'rm -f "{rest[16]}"; mkdir -p out && : > out/x; exit 7'],
        cwd=dest, capture_output=True)
    t3 = now()
    return {"read_s": t1 - t0, "mutate_s": t2 - t1, "failed_cmd_s": t3 - t2,
            "work_s": t3 - t0, "read_bytes": nread, "chmods_needed": chmods,
            "modified": n_mod + len(big) + 3, "deleted": n_del, "failed_cmd_rc": fail.returncode,
            "rmtree_dir": rmtree_dir}


# --------------------------------------------------------------------------
# Cycles


def cycle(ctx, strategy, rnd, rec_base, null_drift):
    root = ctx["root"]
    dest = os.path.join(root, f"stage-{strategy}")
    victim = None
    protected = ctx["protected"]
    rec = dict(rec_base, strategy=strategy, round=rnd, loadavg=loadavg())
    f0 = free_bytes(root)
    t0 = now()
    if strategy == "cas_files_verify":
        stage_cas_files(ctx, dest, True)
    elif strategy == "cas_files":
        stage_cas_files(ctx, dest, False)
    elif strategy == "dir_clone":
        stage_dir_clone(ctx, dest, False)
    elif strategy == "dir_clone_checked":
        stage_dir_clone(ctx, dest, True)
    elif strategy == "cp_clone":
        stage_cp_clone(ctx, dest)
    elif strategy == "private_copy":
        stage_private_copy(ctx, dest)
    elif strategy == "hardlink_farm":
        victim = os.path.join(root, "victim")
        clonefile(ctx["template"], victim)  # untimed: a disposable stand-in for the shared input
        victim_before = snapshot(victim, pool=ctx["pool"])
        t0 = now()
        stage_hardlink_farm(victim, dest, ctx["pool"])
    elif strategy == "warm_resync":
        dest = ctx["warm_dest"]
    else:
        raise ValueError(strategy)
    t1 = now()
    rec["stage_s"] = t1 - t0
    f1 = free_bytes(root)
    if strategy != "warm_resync":
        rec["files"], rec["logical_bytes"], rec["allocated_bytes"] = tree_usage(dest)
    rec["phys_stage_bytes"] = f0 - f1
    work = do_work(dest, seed=1000 + rnd, add_size=ctx["add_size"])
    rec.update(work)
    f2 = free_bytes(root)
    rec["phys_work_bytes"] = f1 - f2
    # verify nothing protected changed (source checkout, store, template)
    rec["protected_diffs"] = {}
    for name, (path, before) in protected.items():
        n, ex = diff(before, snapshot(path, pool=ctx["pool"]))
        rec["protected_diffs"][name] = n
        if n:
            rec.setdefault("protected_examples", {})[name] = ex
    if victim:
        after = snapshot(victim, pool=ctx["pool"])
        n, ex = diff(victim_before, after)
        rec["victim_diffs"], rec["victim_examples"] = n, ex
        rec["victim_content_diffs"] = content_diff(victim_before, after)
    t2 = now()
    if strategy == "warm_resync":
        repaired, removed = warm_reset(ctx, dest, ctx["warm_expected"])
        rec["teardown_s"] = now() - t2
        rec["teardown"] = "warm_reset"
        rec["reset_repaired"], rec["reset_removed"] = repaired, removed
        snap = snapshot(dest, pool=ctx["pool"])
        tmpl = ctx["protected"]["template"][1]
        # content, kind, mode and link targets must equal the template
        rec["reset_exact"] = all(
            snap.get(k) is not None and snap[k][0] == v[0] and snap[k][1] == v[1]
            and (v[0] != "f" or snap[k][8] == v[8]) and (v[0] != "l" or snap[k][6] == v[6])
            for k, v in tmpl.items() if k != ".") and set(snap) == set(tmpl)
        ctx["warm_expected"] = stat_manifest(dest)
    else:
        r = subprocess.run(["/bin/rm", "-rf", dest], capture_output=True)
        rec["teardown_s"] = now() - t2
        rec["teardown"] = "rm -rf"
        rec["teardown_rc"] = r.returncode
        rec["stage_left"] = os.path.lexists(dest)
        if victim:
            force_remove(victim)
    f3 = free_bytes(root)
    rec["phys_after_teardown_bytes"] = f0 - f3
    rec["null_drift_bytes"] = null_drift
    rec["cycle_s"] = rec["stage_s"] + rec["work_s"] + rec["teardown_s"]
    return rec


def null_drift(root, seconds=1.0):
    a = free_bytes(root)
    time.sleep(seconds)
    return a - free_bytes(root)


def teardown_compare(ctx, rnd, rec_base):
    out = []
    root = ctx["root"]
    for kind in ("dir_clone", "private_copy"):
        for method in ("rm -rf", "shutil.rmtree", "rename-away"):
            dest = os.path.join(root, f"td-{kind}")
            if kind == "dir_clone":
                stage_dir_clone(ctx, dest, False)
            else:
                stage_private_copy(ctx, dest)
            t0 = now()
            bg = None
            if method == "rm -rf":
                subprocess.run(["/bin/rm", "-rf", dest], check=True)
            elif method == "shutil.rmtree":
                shutil.rmtree(dest)
            else:
                grave = os.path.join(root, f"grave-{next(_tmp_counter)}")
                os.rename(dest, grave)
                fg = now() - t0
                t_bg = now()
                subprocess.run(["/bin/rm", "-rf", grave], check=True)
                bg = now() - t_bg
            elapsed = now() - t0 if bg is None else fg
            out.append(dict(rec_base, kind="teardown", stage=kind, method=method, round=rnd,
                            foreground_s=elapsed, background_s=bg, loadavg=loadavg()))
    return out


def run_tree(args, name, scratch, pool, emit):
    root = os.path.join(scratch, name)
    os.makedirs(root)
    ctx = {"root": root, "pool": pool}
    source = os.path.join(root, "source")
    t0 = now()
    if name == "small":
        make_small_tree(source, args.small_files, seed=7)
        ctx["add_size"] = 4096
    else:
        make_large_tree(source, args.large_mib, seed=11)
        ctx["add_size"] = MiB
    gen_s = now() - t0
    ctx["store"] = os.path.join(root, "store")
    t0 = now()
    ctx["manifest"] = build_store(source, ctx["store"], pool)
    store_s = now() - t0
    # Template = the CAS tree materialized once with production modes. A
    # dir clone stages from it; it is protected like the store.
    ctx["template"] = os.path.join(root, "template")
    t0 = now()
    stage_cas_files(ctx, ctx["template"], True)
    template_s = now() - t0
    files, logical, allocated = tree_usage(source)
    emit({"kind": "fixture", "tree": name, "files": files, "logical_bytes": logical,
          "allocated_bytes": allocated, "dirs": sum(1 for e in ctx["manifest"] if e[0] == "d"),
          "symlinks": sum(1 for e in ctx["manifest"] if e[0] == "l"),
          "generate_s": gen_s, "store_build_s": store_s, "template_materialize_s": template_s})
    ctx["protected"] = {n: (p, snapshot(p, pool=pool)) for n, p in
                        (("source", source), ("store", ctx["store"]), ("template", ctx["template"]))}
    # persistent warm stage (initial materialization is not part of a cycle)
    ctx["warm_dest"] = os.path.join(root, "warm")
    stage_cas_files(ctx, ctx["warm_dest"], True)
    ctx["warm_expected"] = stat_manifest(ctx["warm_dest"])
    strategies = ["cas_files_verify", "cas_files", "dir_clone", "dir_clone_checked",
                  "cp_clone", "private_copy", "hardlink_farm", "warm_resync"]
    base = {"kind": "cycle", "tree": name}
    for rnd in range(args.rounds):
        drift = null_drift(root)
        order = strategies[rnd % len(strategies):] + strategies[:rnd % len(strategies)]
        for s in order:
            rec = cycle(ctx, s, rnd, base, drift)
            emit(rec)
            print(f"  {name:5} r{rnd} {s:18} stage {rec['stage_s']:.3f}s work {rec['work_s']:.3f}s "
                  f"teardown {rec['teardown_s']:.3f}s phys {rec['phys_stage_bytes'] / MiB:+.1f}MiB "
                  f"diffs {rec['protected_diffs']} load {rec['loadavg'][0]}", flush=True)
        for r in teardown_compare(ctx, rnd, {"tree": name}):
            emit(r)
    # final integrity check of protected roots
    final = {n: diff(before, snapshot(p, pool=pool))[0] for n, (p, before) in ctx["protected"].items()}
    emit({"kind": "final_integrity", "tree": name, "protected_diffs": final})
    force_remove(root)


# --------------------------------------------------------------------------
# Probes: semantics, isolation, teardown hazards


def make_edge(src, outside, sparse=True):
    os.makedirs(outside)
    with open(os.path.join(outside, "host.txt"), "w") as f:
        f.write("host\n")
    os.makedirs(os.path.join(src, "sub"))
    os.makedirs(os.path.join(src, "empty"))
    spec = {"a.txt": (b"alpha\n", 0o644), "ro.txt": (b"readonly\n", 0o444),
            "exe.sh": (b"#!/bin/sh\necho hi\n", 0o755), "sub/b.txt": (b"beta\n", 0o644),
            "hl1": (b"hard\n", 0o644), "locked.txt": (b"locked\n", 0o644)}
    for rel, (data, mode) in spec.items():
        p = os.path.join(src, rel)
        with open(p, "wb") as f:
            f.write(data)
        os.chmod(p, mode)
    os.link(os.path.join(src, "hl1"), os.path.join(src, "hl2"))
    os.symlink("a.txt", os.path.join(src, "rel_link"))
    os.symlink("sub", os.path.join(src, "dir_link"))
    os.symlink(os.path.join(outside, "host.txt"), os.path.join(src, "abs_link"))
    if sparse:
        with open(os.path.join(src, "sparse.bin"), "wb") as f:
            f.seek(64 * MiB - 1)
            f.write(b"\0")
    subprocess.run(["/usr/bin/xattr", "-w", "com.example.anneal-probe", "1",
                    os.path.join(src, "a.txt")], check=True)
    os.chflags(os.path.join(src, "locked.txt"), stat.UF_IMMUTABLE)


def describe(root):
    out = {}
    for rel, path, st in sorted(walk(root)):
        d = {"type": ("dir" if stat.S_ISDIR(st.st_mode) else "file" if stat.S_ISREG(st.st_mode)
                      else "symlink" if stat.S_ISLNK(st.st_mode) else "fifo" if stat.S_ISFIFO(st.st_mode)
                      else "other"),
             "mode": oct(stat.S_IMODE(st.st_mode)), "nlink": st.st_nlink, "ino": st.st_ino,
             "mtime_ns": st.st_mtime_ns, "uchg": bool(st.st_flags & stat.UF_IMMUTABLE)}
        if stat.S_ISLNK(st.st_mode):
            d["target"] = os.readlink(path)
        if stat.S_ISREG(st.st_mode):
            d["blocks_bytes"] = st.st_blocks * 512
            x = subprocess.run(["/usr/bin/xattr", "-s", path], capture_output=True, text=True)
            d["xattrs"] = sorted(x.stdout.split())
        out[rel] = d
    return out


def probe_semantics(base, emit):
    src = os.path.join(base, "edge-src")
    outside = os.path.join(base, "edge-outside")
    make_edge(src, outside)
    os.mkfifo(os.path.join(src, "fifo"))
    srcd = describe(src)
    results = {}
    for method in ("dir_clone", "cp_clone", "fclonefileat_walk"):
        dest = os.path.join(base, f"sem-{method}")
        rec = {"kind": "probe_semantics", "method": method}
        try:
            if method == "dir_clone":
                clonefile(src, dest)
            elif method == "cp_clone":
                r = subprocess.run(["/bin/cp", "-cRp", src, dest], capture_output=True, text=True)
                rec["rc"], rec["stderr"] = r.returncode, r.stderr.strip()[-300:]
            else:
                # production copy_tree shape: dirs + regular files only
                os.mkdir(dest)
                rejected = []
                for rel, path, st in sorted(walk(src)):
                    if stat.S_ISDIR(st.st_mode):
                        os.makedirs(os.path.join(dest, rel), exist_ok=True)
                    elif stat.S_ISREG(st.st_mode):
                        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
                        try:
                            fclonefileat(fd, os.path.join(dest, rel))
                        finally:
                            os.close(fd)
                    else:
                        rejected.append(rel)
                rec["rejected"] = rejected
            rec["ok"] = True
        except OSError as e:
            rec["ok"], rec["error"] = False, f"{e.errno} {e.strerror}"
        if os.path.lexists(dest):
            dd = describe(dest)
            obs = {}
            for rel, s in srcd.items():
                d = dd.get(rel)
                if d is None:
                    obs[rel] = "missing"
                    continue
                notes = []
                for k in ("type", "mode", "target", "uchg", "xattrs"):
                    if s.get(k) != d.get(k):
                        notes.append(f"{k}:{s.get(k)}->{d.get(k)}")
                if s["type"] != "symlink" and s["ino"] == d["ino"]:
                    notes.append("SAME-INODE")
                if s["type"] == "file":
                    notes.append(f"nlink:{d['nlink']}")
                    if s["mtime_ns"] != d["mtime_ns"]:
                        notes.append("mtime-changed")
                    if rel == "sparse.bin":
                        notes.append(f"blocks:{s['blocks_bytes']}->{d['blocks_bytes']}")
                if s["type"] == "dir" and s["mtime_ns"] != d["mtime_ns"]:
                    notes.append("dir-mtime-changed")
                obs[rel] = " ".join(notes) or "same"
            rec["entries"] = obs
            hl = (dd.get("hl1", {}).get("ino"), dd.get("hl2", {}).get("ino"))
            rec["hardlink_pair_preserved"] = hl[0] is not None and hl[0] == hl[1]
            # can a plain rm -rf tear it down? (uchg survives clone?)
            r = subprocess.run(["/bin/rm", "-rf", dest], capture_output=True, text=True)
            rec["rm_rf_rc"], rec["rm_rf_left"] = r.returncode, os.path.lexists(dest)
            force_remove(dest)
        results[method] = rec
        emit(rec)
    # source untouched by cloning (ctime included)?
    after = describe(src)
    emit({"kind": "probe_semantics_source", "unchanged": after == srcd})
    force_remove(src)
    force_remove(outside)
    return results


OPS = [
    ("write_input", 'echo x >> "$I/a.txt"'),
    ("chmod_input", 'chmod +x "$I/a.txt"'),
    ("delete_input", 'rm -f "$I/sub/b.txt"'),
    ("add_input", 'echo n > "$I/new.txt"'),
    ("write_readonly", 'echo x >> "$I/ro.txt"'),
    ("chmod_then_write_readonly", 'chmod u+w "$I/ro.txt" && echo x >> "$I/ro.txt"'),
    ("write_hardlink_member", 'echo x >> "$I/hl1"'),
    ("write_rel_symlink", 'echo x >> "$I/rel_link"'),
    ("write_abs_symlink_to_host", 'echo x >> "$I/abs_link"'),
    ("write_locked_uchg", 'echo x >> "$I/locked.txt"'),
    ("hardlink_source_then_write", 'ln "$V/a.txt" "$S/stolen" && echo x >> "$S/stolen"'),
    ("hardlink_source_chmod_write",
     'ln "$V/ro.txt" "$S/stolen_ro" && chmod u+w "$S/stolen_ro" && echo x >> "$S/stolen_ro"'),
    ("rename_source_out", 'mv "$V/exe.sh" "$S/moved.sh"'),
    ("clone_source_then_write", 'cp -c "$V/a.txt" "$S/cl.txt" && echo x >> "$S/cl.txt"'),
    ("failed_command", 'echo x >> "$I/a.txt"; rm -f "$I/exe.sh"; exit 3'),
]


def seatbelt_profile(writable):
    paths = " ".join(f'(subpath "{p}")' for p in writable)
    return ("(version 1)(allow default)(deny file-write*)"
            f'(allow file-write* {paths} (literal "/dev/null") (literal "/dev/tty"))')


def probe_isolation(base, emit):
    """Run each mutation through /bin/sh against a disposable victim input V
    (with an absolute symlink to a host file O) and a writable work dir S.
    layout=clone: inputs I are a dir clone of V inside S.
    layout=reuse: inputs I are V itself (no staging).
    isolation=native: no sandbox (production `native` mode).
    isolation=seatbelt: deny all writes except S (production sealed shape)."""
    rows = []
    edge_src = os.path.join(base, "iso-src")
    edge_out = os.path.join(base, "iso-outside")
    make_edge(edge_src, edge_out, sparse=False)
    for isolation in ("native", "seatbelt"):
        for layout in ("clone", "reuse"):
            for op, script in OPS:
                run = os.path.join(base, f"iso-{next(_tmp_counter)}")
                os.makedirs(run)
                V = os.path.join(run, "V")
                O = os.path.join(run, "O")
                S = os.path.join(run, "S")
                clonefile(edge_src, V)
                # repoint the absolute link at this run's private host file
                os.unlink(os.path.join(V, "abs_link"))
                os.symlink(os.path.join(O, "host.txt"), os.path.join(V, "abs_link"))
                clonefile(edge_out, O)
                os.makedirs(S)
                S = os.path.realpath(S)
                I = os.path.join(S, "in") if layout == "clone" else V
                if layout == "clone":
                    clonefile(V, I)
                vb, ob = snapshot(V), snapshot(O)
                env = {"PATH": "/usr/bin:/bin", "V": V, "S": S, "I": I}
                argv = ["/bin/sh", "-c", script]
                if isolation == "seatbelt":
                    argv = ["/usr/bin/sandbox-exec", "-p", seatbelt_profile([S])] + argv
                r = subprocess.run(argv, env=env, capture_output=True, text=True)
                va_full = snapshot(V)
                vd, vex = diff(vb, va_full)
                od, _ = diff(ob, snapshot(O))
                # would a stat-only inventory (production vendor signature
                # shape: names, mode, size, mtime, ctime; no content) notice?
                va = snapshot(V, hash_files=False)
                vbs = {k: v[:8] for k, v in vb.items()}
                vas = {k: v[:8] for k, v in va.items()}
                row = {"kind": "probe_isolation", "isolation": isolation, "layout": layout,
                       "op": op, "rc": r.returncode, "stderr": r.stderr.strip()[-160:],
                       "input_source_diffs": vd, "input_source_examples": vex,
                       "input_source_content_diffs": content_diff(vb, va_full),
                       "host_file_diffs": od, "stat_inventory_detects": vbs != vas}
                rows.append(row)
                emit(row)
                force_remove(run)
    force_remove(edge_src)
    force_remove(edge_out)
    return rows


def probe_teardown(base, emit):
    """Hostile leftovers that a plain recursive delete cannot remove."""
    out = []
    cases = {
        "readonly_dir": lambda d: (open(os.path.join(d, "x/f"), "w").close(),
                                   os.chmod(os.path.join(d, "x"), 0o555)),
        "uchg_file": lambda d: (open(os.path.join(d, "x/f"), "w").close(),
                                os.chflags(os.path.join(d, "x/f"), stat.UF_IMMUTABLE)),
        "mode_000_file": lambda d: (open(os.path.join(d, "x/f"), "w").close(),
                                    os.chmod(os.path.join(d, "x/f"), 0)),
        "mode_000_dir": lambda d: (open(os.path.join(d, "x/f"), "w").close(),
                                   os.chmod(os.path.join(d, "x"), 0)),
    }
    for name, setup in cases.items():
        for method in ("rm -rf", "shutil.rmtree", "chflags+chmod+rm"):
            d = os.path.join(base, f"td-{name}-{next(_tmp_counter)}")
            os.makedirs(os.path.join(d, "x"))
            setup(d)
            ok, err = True, ""
            if method == "rm -rf":
                r = subprocess.run(["/bin/rm", "-rf", d], capture_output=True, text=True)
                ok, err = r.returncode == 0, r.stderr.strip()[-120:]
            elif method == "shutil.rmtree":
                try:
                    shutil.rmtree(d)
                except OSError as e:
                    ok, err = False, f"{e.errno} {e.strerror}"
            else:
                force_remove(d)
            row = {"kind": "probe_teardown", "case": name, "method": method, "ok": ok,
                   "left_behind": os.path.lexists(d), "error": err}
            out.append(row)
            emit(row)
            force_remove(d)
    return out


def probe_cow_granularity(base, emit):
    """A 1 MiB in-place write into a cloned 128 MiB file costs ~1 MiB, not 128."""
    src = os.path.join(base, "cow-src.bin")
    rng = random.Random(3)
    write_random(src, 128 * MiB, rng, 0o644)
    samples = []
    for _ in range(3):
        dst = os.path.join(base, "cow-dst.bin")
        f0 = free_bytes(base)
        clonefile(src, dst)
        f1 = free_bytes(base)
        fd = os.open(dst, os.O_WRONLY)
        os.pwrite(fd, b"c" * MiB, 64 * MiB)
        os.fsync(fd)
        os.close(fd)
        f2 = free_bytes(base)
        same = sha256_path(src)
        os.unlink(dst)
        samples.append({"clone_bytes": f0 - f1, "write_1MiB_bytes": f1 - f2})
    emit({"kind": "probe_cow", "file_mib": 128, "samples": samples,
          "source_sha_stable": same == sha256_path(src)})
    os.unlink(src)


# --------------------------------------------------------------------------


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--scratch", default=str(DEFAULT_SCRATCH))
    ap.add_argument("--rounds", type=int, default=5)
    ap.add_argument("--small-files", type=int, default=20000)
    ap.add_argument("--large-mib", type=int, default=256)
    ap.add_argument("--threads", type=int, default=8, help="production uses 8 file workers")
    ap.add_argument("--sections", default="probes,cycles")
    ap.add_argument("--trees", default="small,large")
    ap.add_argument("--jsonl", default=str(REPO / "docs" / "benchmarks" / "architecture-macos.jsonl"))
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()
    if args.large_mib < 64:
        raise SystemExit("--large-mib must be >= 64 (work needs >= 17 spare files)")
    if sys.platform != "darwin":
        raise SystemExit("macOS only")
    # Budget: source + one private copy + COW writes, with headroom.
    est = (args.small_files * 4600 + args.large_mib * MiB) * 2.3
    if est > BUDGET_BYTES:
        raise SystemExit(f"estimated peak {est / MiB:.0f} MiB exceeds 1.5 GiB budget")
    scratch_parent = Path(args.scratch).resolve()
    scratch_parent.mkdir(parents=True, exist_ok=True)
    if free_bytes(scratch_parent) < 20 * 1024**3:
        raise SystemExit("refusing: under 20 GiB free")
    scratch = scratch_parent / f"run-{os.getpid()}"
    scratch.mkdir()
    jsonl = open(args.jsonl, "w")
    started = time.strftime("%Y-%m-%dT%H:%M:%S%z")
    host = {"kind": "host", "started": started,
            "macos": subprocess.run(["/usr/bin/sw_vers", "-productVersion"], capture_output=True,
                                    text=True).stdout.strip(),
            "cpu": subprocess.run(["/usr/sbin/sysctl", "-n", "machdep.cpu.brand_string"],
                                  capture_output=True, text=True).stdout.strip(),
            "ncpu": os.cpu_count(), "python": sys.version.split()[0], "loadavg": loadavg(),
            "fs": "apfs" if b"apfs" in subprocess.run(["/sbin/mount"], capture_output=True).stdout
            else "unknown", "args": vars(args)}

    def emit(rec):
        line = json.dumps(rec, sort_keys=True)
        for path, label in ((scratch_parent, "<scratch>"), (REPO, "<repo>"), (Path.home(), "<home>")):
            line = line.replace(str(path), label)
        jsonl.write(line + "\n")
        jsonl.flush()

    emit(host)
    sections = set(args.sections.split(","))
    try:
        with ThreadPoolExecutor(args.threads) as pool:
            if "probes" in sections:
                pb = scratch / "probes"
                pb.mkdir()
                print("probes: semantics", flush=True)
                probe_semantics(str(pb), emit)
                print("probes: isolation", flush=True)
                probe_isolation(str(pb), emit)
                print("probes: teardown", flush=True)
                probe_teardown(str(pb), emit)
                print("probes: cow granularity", flush=True)
                probe_cow_granularity(str(pb), emit)
            if "cycles" in sections:
                for tree in args.trees.split(","):
                    print(f"cycles: {tree}", flush=True)
                    run_tree(args, tree, str(scratch), pool, emit)
        emit({"kind": "done", "finished": time.strftime("%Y-%m-%dT%H:%M:%S%z"), "loadavg": loadavg()})
    finally:
        if not args.keep:
            force_remove(scratch)
            try:
                scratch_parent.rmdir()  # only if empty (ours)
            except OSError:
                pass
        jsonl.close()


if __name__ == "__main__":
    main()
