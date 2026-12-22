"""Linux sandbox staging alternatives: isolated read-only inputs plus a
disposable writable layer. Runs unprivileged inside the benchmark container.

Every trial stages an *edited* tree (modified, deleted and added files,
symlink changes, a removed directory, a mode change) relative to a base
tree that is already published, launches bubblewrap, and tears down.
Untimed checks confirm the guest sees exactly the edited tree. Separate
guard runs try to poison inputs and kill sandboxes mid-run.
"""

import errno
import glob
import hashlib
import json
import os
import random
import shutil
import signal
import statistics
import stat
import subprocess
import sys
import time

WORK = sys.argv[1]
OUT = os.path.join(WORK, "out")
GUEST = "/bench/guest.py"
SIZES = [int(s) for s in os.environ.get("SIZES", "2000 20000").split()]
REPS = int(os.environ.get("REPS", "5"))
GUARD_FILES = int(os.environ.get("GUARD_FILES", "600"))
# Anneal's host sandbox roots are long store paths. Pad argv probes to match.
HOST_PREFIX_PAD = 96
ROWS = []


def emit(kind, **row):
    row = {"kind": kind, **row}
    ROWS.append(row)
    print(json.dumps(row), flush=True)


def ms(start):
    return round((time.perf_counter() - start) * 1000, 2)


def sh(*cmd, check=True):
    return subprocess.run(cmd, check=check, capture_output=True, text=True)


# ---------------------------------------------------------------- bubblewrap


def bwrap_version(path):
    try:
        return sh(path, "--version").stdout.split()[-1]
    except (OSError, subprocess.CalledProcessError):
        return None


def pick_bwrap():
    found = [("/usr/bin/bwrap", bwrap_version("/usr/bin/bwrap"))]
    for path in glob.glob("/nix/store/*-bubblewrap-*/bin/bwrap"):
        found.append((path, bwrap_version(path)))
    found = [(p, v) for p, v in found if v]
    key = lambda pv: tuple(int(x) for x in pv[1].split("."))
    return found, max(found, key=key)


def system_args():
    args = [
        "--die-with-parent", "--unshare-user", "--unshare-pid", "--unshare-ipc",
        "--unshare-uts", "--unshare-net", "--new-session", "--cap-drop", "ALL",
        "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
        "--symlink", "usr/lib", "/lib",
    ]
    if os.path.isdir("/usr/lib64"):
        args += ["--symlink", "usr/lib64", "/lib64"]
    args += ["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp",
             "--ro-bind", GUEST, "/guest.py"]
    return args


def guest_cmd(mode, *extra):
    return ["--chdir", "/w", "--", "/usr/bin/python3", "-I", "/guest.py", mode, *extra]


def run_bwrap(bwrap, tree_args, cmd, via_fd=True, popen=False):
    """Pass arguments through `--args FD` so per-file binds never hit E2BIG."""
    args = system_args() + tree_args + cmd
    if not via_fd:
        return subprocess.run([bwrap, *args], capture_output=True, text=True)
    # bwrap only reads options from the fd; the command must stay on argv.
    split = args.index("--")
    fd = os.memfd_create("bwrap-args")
    os.write(fd, b"".join(a.encode() + b"\0" for a in args[:split]))
    os.lseek(fd, 0, os.SEEK_SET)
    try:
        argv = [bwrap, "--args", str(fd), *args[split:]]
        if popen:
            return subprocess.Popen(argv, pass_fds=(fd,), stdout=subprocess.PIPE,
                                    stderr=subprocess.PIPE, text=True)
        return subprocess.run(argv, pass_fds=(fd,), capture_output=True, text=True)
    finally:
        os.close(fd)


# -------------------------------------------------------------------- corpus


class Store:
    """A CAS of immutable blobs (0444, executables 0555) and published views."""

    def __init__(self, root):
        self.root = root
        self.blobs = os.path.join(root, "blobs")
        os.makedirs(self.blobs, exist_ok=True)

    def put(self, data, executable):
        h = hashlib.sha256(data).hexdigest()
        path = self.blob(h, executable)
        if not os.path.exists(path):
            with open(path + ".tmp", "wb") as f:
                f.write(data)
            os.chmod(path + ".tmp", 0o555 if executable else 0o444)
            os.rename(path + ".tmp", path)
        return h

    def blob(self, h, executable):
        return os.path.join(self.blobs, h + (".x" if executable else ""))

    def verify(self):
        bad = 0
        for name in os.listdir(self.blobs):
            with open(os.path.join(self.blobs, name), "rb") as f:
                bad += hashlib.sha256(f.read()).hexdigest() != name.split(".")[0]
        return bad


class Tree:
    """files: path -> ("f", sha, exec) | ("l", target); dirs: explicit set."""

    def __init__(self, files, dirs):
        self.files, self.dirs = files, dirs

    def manifest(self):
        lines = [f"{d}\0d" for d in self.dirs]
        for p, e in self.files.items():
            lines.append(f"{p}\0l\0{e[1]}" if e[0] == "l" else f"{p}\0f\0{e[1]}\0{int(e[2])}")
        h = hashlib.sha256()
        for line in sorted(lines):
            h.update(line.encode())
            h.update(b"\n")
        return h.hexdigest()


def parents(path):
    out, cur = [], os.path.dirname(path)
    while cur:
        out.append(cur)
        cur = os.path.dirname(cur)
    return out


def generate(store, n, seed):
    """A monorepo-like tree: packages with src/tests/fixtures, small files,
    ~1% executables, ~1% relative symlinks (a fifth to directories)."""
    rng = random.Random(seed)
    pkgs = max(4, n // 150)
    files, dirs = {}, set()
    exts = ["rs", "rs", "rs", "ts", "py", "json", "snap", "toml"]
    for i in range(n):
        pkg = f"crates/pkg_{rng.randrange(pkgs):03d}"
        sub = rng.choice(["src", f"src/mod_{rng.randrange(6):02d}", "tests",
                          f"tests/fixtures/case_{rng.randrange(8):02d}", "benches"])
        path = f"{pkg}/{sub}/file_{i:05d}.{rng.choice(exts)}"
        size = int(min(65536, max(32, rng.lognormvariate(7.3, 1.0))))
        exe = rng.random() < 0.01
        files[path] = ("f", store.put(path.encode() + b"\n" + rng.randbytes(size), exe), exe)
    regular = sorted(files)
    for i in range(max(4, n // 100)):
        target = rng.choice(regular)
        if rng.random() < 0.2:
            target = os.path.dirname(target)
        link = f"{os.path.dirname(rng.choice(regular))}/link_{i:04d}"
        if link in files:
            continue
        files[link] = ("l", os.path.relpath(target, os.path.dirname(link)))
    for p in files:
        dirs.update(parents(p))
    return Tree(files, dirs)


def publish(store, tree, dest):
    """Hardlink every blob into an immutable view (Anneal's tree_mount)."""
    for d in sorted(tree.dirs, key=len):
        os.makedirs(os.path.join(dest, d), exist_ok=True)
    for p, e in tree.files.items():
        target = os.path.join(dest, p)
        if e[0] == "l":
            os.symlink(e[1], target)
        else:
            os.link(store.blob(e[1], e[2]), target)


def make_edit(store, base, scale, seed):
    """Return (edited tree, ops). ops: write/symlink/delete, applied in order."""
    rng = random.Random(seed)
    files, dirs = dict(base.files), set(base.dirs)
    ops = []
    regular = sorted(p for p, e in files.items() if e[0] == "f")
    links = sorted(p for p, e in files.items() if e[0] == "l")
    k = {"small": dict(mod=5, dele=3, add=3, link=1, deldir=1, chmod=1),
         "medium": dict(mod=max(5, len(regular) // 100), dele=max(3, len(regular) // 400),
                        add=max(3, len(regular) // 400), link=5, deldir=3, chmod=5)}[scale]
    used = set()
    # Remove whole leaf directories first so no later op lands inside them.
    children = {}
    for p in files:
        children.setdefault(os.path.dirname(p), []).append(p)
    leaves = sorted(d for d in dirs if d in children and not any(x.startswith(d + "/") for x in dirs)
                    and len(children[d]) >= 3)
    for d in rng.sample(leaves, k["deldir"]):
        ops.append(("delete", d, None))
        for p in children[d]:
            del files[p]
            used.add(p)
        dirs.discard(d)
    pool = [p for p in regular if p not in used]
    lpool = [p for p in links if p not in used]
    k["link"] = min(k["link"], len(lpool) // 3)
    lpicks = rng.sample(lpool, 3 * k["link"])
    picks = rng.sample(pool, k["mod"] + k["dele"] + k["chmod"] + 2 * k["link"])

    def write(path, data, exe):
        h = store.put(data, exe)
        files[path] = ("f", h, exe)
        dirs.update(parents(path))
        ops.append(("write", path, (h, exe)))

    i = 0
    for _ in range(k["mod"]):
        p = picks[i]; i += 1
        write(p, b"modified " + p.encode() + rng.randbytes(rng.randrange(64, 4096)), files[p][2])
    for _ in range(k["dele"]):
        p = picks[i]; i += 1
        del files[p]
        ops.append(("delete", p, None))
    for _ in range(k["chmod"]):
        p = picks[i]; i += 1
        with open(store.blob(files[p][1], files[p][2]), "rb") as f:
            write(p, f.read(), not files[p][2])
    for _ in range(k["link"]):
        # file -> symlink, symlink -> file
        p = picks[i]; i += 1
        files[p] = ("l", "../" + os.path.basename(os.path.dirname(p)))
        ops.append(("symlink", p, files[p][1]))
        lp = lpicks.pop()
        write(lp, b"was a symlink " + rng.randbytes(100), False)
        # retarget, delete, add
        lp = lpicks.pop()
        files[lp] = ("l", os.path.relpath(picks[i], os.path.dirname(lp)))
        ops.append(("symlink", lp, files[lp][1]))
        lp = lpicks.pop()
        del files[lp]
        ops.append(("delete", lp, None))
        new = os.path.dirname(picks[i]) + f"/added_link_{seed}_{i}"
        files[new] = ("l", os.path.basename(picks[i]))
        ops.append(("symlink", new, files[new][1]))
        i += 1
    for j in range(k["add"]):
        anchor = rng.choice(pool)
        where = os.path.dirname(anchor) if j % 2 else os.path.dirname(anchor) + f"/new_{seed}"
        write(f"{where}/added_{seed}_{j}.rs", b"added " + rng.randbytes(rng.randrange(64, 4096)), False)
    return Tree(files, dirs), ops


def remove_any(path):
    if os.path.islink(path) or not os.path.isdir(path):
        os.unlink(path)
    else:
        shutil.rmtree(path)


def apply_ops(store, root, ops, link):
    """Apply an edit to a private directory. Never write through an existing
    inode: replace it, because the old inode may be a shared CAS blob."""
    for op, path, arg in ops:
        dest = os.path.join(root, path)
        if os.path.lexists(dest):
            remove_any(dest)
        if op == "delete":
            continue
        os.makedirs(os.path.dirname(dest), exist_ok=True)
        if op == "symlink":
            os.symlink(arg, dest)
        elif link:
            os.link(store.blob(*arg), dest)
        else:
            shutil.copyfile(store.blob(*arg), dest)
            os.chmod(dest, 0o755 if arg[1] else 0o644)


WHITEOUT = {}


def whiteout(path):
    """Prefer a 0/0 character device (unprivileged since Linux 5.8 on ext4,
    xfs, btrfs, tmpfs; refused on overlayfs). Fall back to an xattr whiteout
    (Linux >= 6.7 layout: user.overlay.whiteout + parent opaque=x)."""
    method = WHITEOUT.get("method")
    if method in (None, "chardev"):
        try:
            os.mknod(path, 0o600 | stat.S_IFCHR, os.makedev(0, 0))
            WHITEOUT["method"] = "chardev"
            return
        except PermissionError:
            WHITEOUT["method"] = "xattr"
    open(path, "wb").close()
    os.setxattr(path, "user.overlay.whiteout", b"y")
    os.setxattr(os.path.dirname(path), "user.overlay.opaque", b"x")


def build_delta(store, root, ops):
    """Only changed paths, hardlinked from the CAS, plus whiteouts."""
    os.makedirs(root)
    final = {}
    for op, path, arg in ops:
        final[path] = (op, arg)
    for path, (op, arg) in final.items():
        dest = os.path.join(root, path)
        os.makedirs(os.path.dirname(dest), exist_ok=True)
        if op == "delete":
            whiteout(dest)
        elif op == "symlink":
            os.symlink(arg, dest)
        else:
            os.link(store.blob(*arg), dest)


def teardown(path):
    """Plain removal first; overlay workdirs leave a mode-000 `work/work`."""
    plain = True
    try:
        shutil.rmtree(path)
    except PermissionError:
        plain = False
        for dirpath, dirnames, _ in os.walk(path):
            for d in dirnames:
                p = os.path.join(dirpath, d)
                if not os.path.islink(p):
                    os.chmod(p, 0o700)
        shutil.rmtree(path)
    return plain


# ---------------------------------------------------------------- strategies
#
# prepare(ctx, run_dir) -> (tree_args, cleanup paths). ctx holds the store,
# the base tree, the published base view and the edit.

def regular_binds(src, tree):
    args = []
    for p, e in tree.files.items():
        if e[0] == "f":
            args += ["--ro-bind", os.path.join(src, p), "/w/" + p]
    return args


def s_copy(ctx, run):
    d = os.path.join(run, "w")
    sh("cp", "-a", ctx["view"], d)
    apply_ops(ctx["store"], d, ctx["ops"], link=False)
    return ["--bind", d, "/w"], [d]


def s_hardlink_rw(ctx, run):
    d = os.path.join(run, "w")
    sh("cp", "-al", ctx["view"], d)
    apply_ops(ctx["store"], d, ctx["ops"], link=True)
    return ["--bind", d, "/w"], [d]


def s_hardlink_perfile_ro(ctx, run):
    """Today's sealed Linux shape: links in a writable root, one --ro-bind
    per read-only file input."""
    d = os.path.join(run, "w")
    sh("cp", "-al", ctx["view"], d)
    apply_ops(ctx["store"], d, ctx["ops"], link=True)
    return ["--bind", d, "/w"] + regular_binds(d, ctx["tree"]), [d]


def s_private_reuse(ctx, run):
    """Model of the checkout-local Cargo test-source directory: validate a
    persistent private copy by stat inventory, apply the delta in place,
    then per-file read-only binds."""
    d = ctx["private"]
    n = 0
    for dirpath, dirnames, filenames in os.walk(d):
        for name in dirnames + filenames:
            os.lstat(os.path.join(dirpath, name))
            n += 1
    apply_ops(ctx["store"], d, ctx["ops"], link=False)
    return ["--bind", d, "/w"] + regular_binds(d, ctx["tree"]), []


def republish(ctx, run):
    """A new immutable view per input tree digest (cp -al + delta is the same
    N link() calls as publishing from the CAS manifest)."""
    v = os.path.join(run, "view")
    sh("cp", "-al", ctx["view"], v)
    apply_ops(ctx["store"], v, ctx["ops"], link=True)
    return v


def s_ro_tree(ctx, run):
    v = republish(ctx, run)
    return ["--ro-bind", v, "/w"], [v]


def s_overlay_republish(ctx, run):
    v = republish(ctx, run)
    return ["--overlay-src", v, "--tmp-overlay", "/w"], [v]


def s_overlay_delta(ctx, run):
    delta = os.path.join(run, "delta")
    build_delta(ctx["store"], delta, ctx["ops"])
    return ["--overlay-src", ctx["view"], "--overlay-src", delta, "--tmp-overlay", "/w"], [delta]


def s_overlay_delta_disk(ctx, run):
    delta = os.path.join(run, "delta")
    build_delta(ctx["store"], delta, ctx["ops"])
    upper, work = os.path.join(run, "upper"), os.path.join(run, "work")
    os.makedirs(upper)
    os.makedirs(work)
    return (["--overlay-src", ctx["view"], "--overlay-src", delta,
             "--overlay", upper, work, "/w"], [delta, upper, work])


STRATEGIES = {
    "copy": (s_copy, False),
    "hardlink-rw": (s_hardlink_rw, False),
    "hardlink-perfile-ro": (s_hardlink_perfile_ro, False),
    "private-reuse-perfile-ro": (s_private_reuse, False),
    "ro-tree-republish": (s_ro_tree, False),
    "overlay-republish": (s_overlay_republish, True),
    "overlay-delta": (s_overlay_delta, True),
    "overlay-delta-disk-upper": (s_overlay_delta_disk, True),
}


# -------------------------------------------------------------------- probes


def probe(name, fn):
    try:
        ok, detail = fn()
    except Exception as e:  # noqa: BLE001 - record any capability failure
        ok, detail = False, f"{type(e).__name__}: {e}"
    emit("probe", name=name, ok=ok, detail=detail)
    return ok


def capability_probes(bwraps, bwrap):
    for path, version in bwraps:
        def overlay(path=path):
            d = os.path.join(WORK, "probe-ov")
            os.makedirs(d, exist_ok=True)
            r = run_bwrap(path, ["--overlay-src", d, "--tmp-overlay", "/w"], ["--", "/bin/true"])
            return r.returncode == 0, r.stderr.strip()[:160] or "supported"
        src = "nix" if path.startswith("/nix/") else "debian"
        probe(f"bwrap_{src}_{version}_overlay", overlay)

    probe("userns_unprivileged", lambda: (run_bwrap(bwrap, [], ["--", "/bin/true"]).returncode == 0, "uid 1000"))

    for label, base in [("ext4", WORK), ("tmpfs", "/mem"), ("overlayfs_rootfs", "/var/tmp")]:
        def mk(base=base):
            p = os.path.join(base, f"wh-{os.getpid()}")
            try:
                os.mknod(p, 0o600 | stat.S_IFCHR, os.makedev(0, 0))
                os.unlink(p)
                return True, "0/0 chardev created"
            except OSError as e:
                return False, errno.errorcode[e.errno]
        probe(f"whiteout_chardev_{label}", mk)

    def xattr_whiteout():
        d = os.path.join(WORK, "probe-xw")
        os.makedirs(f"{d}/lo/a", exist_ok=True)
        os.makedirs(f"{d}/top/a", exist_ok=True)
        open(f"{d}/lo/a/gone", "w").close()
        open(f"{d}/lo/a/kept", "w").close()
        open(f"{d}/top/a/gone", "w").close()
        os.setxattr(f"{d}/top/a/gone", "user.overlay.whiteout", b"y")
        os.setxattr(f"{d}/top/a", "user.overlay.opaque", b"x")
        r = run_bwrap(bwrap, ["--overlay-src", f"{d}/lo", "--overlay-src", f"{d}/top",
                              "--tmp-overlay", "/w"], ["--", "/bin/ls", "-A", "/w/a"])
        return r.stdout.split() == ["kept"], (r.stdout + r.stderr).strip()[:160]
    probe("whiteout_xattr_lower", xattr_whiteout)

    for label, base in [("ext4", WORK), ("tmpfs", "/mem"), ("overlayfs_rootfs", "/var/tmp")]:
        def upper(base=base):
            d = os.path.join(base, f"probe-up-{os.getpid()}")
            for s in ("lo", "up", "wk"):
                os.makedirs(f"{d}/{s}", exist_ok=True)
            r = run_bwrap(bwrap, ["--overlay-src", f"{d}/lo", "--overlay", f"{d}/up", f"{d}/wk", "/w"],
                          ["--", "/bin/true"])
            plain = teardown(d)
            return r.returncode == 0, (r.stderr.strip()[:120] or "mounted") + f"; plain rmtree {'ok' if plain else 'EACCES on work/work'}"
        probe(f"persistent_upper_{label}", upper)

    def reflink():
        a, b = os.path.join(WORK, "rf-a"), os.path.join(WORK, "rf-b")
        with open(a, "wb") as f:
            f.write(b"x" * 4096)
        r = sh("cp", "--reflink=always", a, b, check=False)
        return r.returncode == 0, r.stderr.strip()[:120] or "cloned"
    probe("reflink_ext4", reflink)

    probe("mount_max", lambda: (True, open("/proc/sys/fs/mount-max").read().strip()))


# --------------------------------------------------------------------- trials


def setup_size(n, root=None):
    root = root or os.path.join(WORK, f"n{n}")
    store = Store(os.path.join(root, "store"))
    base = generate(store, n, seed=n)
    view = os.path.join(root, "view-base")
    publish(store, base, view)
    return dict(root=root, store=store, base=base, view=view)


def reset_private(ctx):
    d = os.path.join(ctx["root"], "private")
    if os.path.exists(d):
        shutil.rmtree(d)
    sh("cp", "-a", ctx["view"], d)
    for dirpath, _, filenames in os.walk(d):  # private copies, nlink == 1
        for f in filenames:
            p = os.path.join(dirpath, f)
            if not os.path.islink(p):
                shutil.copy2(p, p + ".t")
                os.replace(p + ".t", p)
    ctx["private"] = d


def trial(bwrap, name, ctx, n, scale, rep):
    prepare, _ = STRATEGIES[name]
    run = os.path.join(ctx["root"], f"run-{name}-{scale}-{rep}")
    os.makedirs(run)
    if name.startswith("private"):
        reset_private(ctx)
    t = time.perf_counter()
    tree_args, cleanup = prepare(ctx, run)
    prepare_ms = ms(t)
    binds = tree_args.count("--ro-bind")
    t = time.perf_counter()
    r = run_bwrap(bwrap, tree_args, ["--", "/bin/true"])
    launch_ms = ms(t)
    # Untimed: the guest must see exactly the edited tree.
    v = run_bwrap(bwrap, tree_args, guest_cmd("manifest"))
    seen = json.loads(v.stdout) if v.returncode == 0 else {}
    t = time.perf_counter()
    plain = all([teardown(p) for p in cleanup if os.path.exists(p)])
    teardown_ms = ms(t)
    shutil.rmtree(run)
    emit("trial", strategy=name, files=n, edit=scale, rep=rep, ok=r.returncode == 0,
         view_ok=seen.get("digest") == ctx["expect"], guest_read_ms=seen.get("read_ms"),
         prepare_ms=prepare_ms, launch_ms=launch_ms, teardown_ms=teardown_ms,
         total_ms=round(prepare_ms + launch_ms + teardown_ms, 2), ro_binds=binds,
         plain_rmtree=plain, error=(r.stderr or v.stderr).strip()[:200] or None)


def perfile_scaling(bwrap, ctx):
    """Launch cost of one --ro-bind per file, against bwrap's argument cap."""
    d = os.path.join(ctx["root"], "scaling")
    sh("cp", "-al", ctx["view"], d)
    regular = sorted(p for p, e in ctx["base"].files.items() if e[0] == "f")
    for n in (0, 250, 500, 1000, 2000, 2900, 3100):
        args = ["--bind", d, "/w"]
        for p in regular[:n]:
            args += ["--ro-bind", os.path.join(d, p), "/w/" + p]
        times, err = [], None
        for _ in range(3):
            t = time.perf_counter()
            r = run_bwrap(bwrap, args, ["--", "/bin/true"])
            times.append(ms(t))
            err = r.stderr.strip()[:120] or None
        emit("scaling", binds=n, ok=r.returncode == 0, launch_ms=statistics.median(times),
             per_bind_us=round(statistics.median(times) * 1000 / n, 1) if n else None, error=err)
    shutil.rmtree(d)


def argv_probe(bwrap, ctx, n):
    """Per-file binds passed as ordinary argv, with realistic host paths."""
    pad = os.path.join(ctx["root"], "p" * HOST_PREFIX_PAD)
    d = os.path.join(pad, "w")
    os.makedirs(pad)
    sh("cp", "-al", ctx["view"], d)
    tree_args = ["--bind", d, "/w"] + regular_binds(d, ctx["base"])
    size = sum(len(a) + 1 for a in system_args() + tree_args)
    try:
        r = run_bwrap(bwrap, tree_args, ["--", "/bin/true"], via_fd=False)
        ok, detail = r.returncode == 0, r.stderr.strip()[:120] or "ok"
    except OSError as e:
        ok, detail = False, errno.errorcode[e.errno]
    shutil.rmtree(pad)
    emit("probe", name=f"perfile_argv_{n}", ok=ok, detail=f"{detail}; argv {size} bytes")


# ------------------------------------------------------- guards and failures


def guard(bwrap, name):
    ctx = setup_size_guard(name)
    prepare, _ = STRATEGIES[name]
    run = os.path.join(ctx["root"], "run")
    os.makedirs(run)
    if name.startswith("private"):
        reset_private(ctx)
    tree_args, cleanup = prepare(ctx, run)
    if name.startswith("private"):
        before = inventory(ctx["private"])
    changed = {p for _, p, _ in ctx["ops"]}
    regular = sorted(p for p, e in ctx["tree"].files.items()
                     if e[0] == "f" and p not in changed and not any(p.startswith(c + "/") for c in changed))
    links = sorted(p for p, e in ctx["tree"].files.items() if e[0] == "l" and p not in changed
                   and ctx["tree"].files.get(os.path.normpath(os.path.join(os.path.dirname(p), e[1])), ("x",))[0] == "f")
    dirs = sorted(d for d in ctx["tree"].dirs if d.count("/") == 2)
    spec = dict(targets=regular[:6], symlink=(links or regular)[0], dir=dirs[0], dir2=dirs[1])
    r = run_bwrap(bwrap, tree_args, guest_cmd("poison", json.dumps(spec)))
    attempts = json.loads(r.stdout) if r.returncode == 0 else {"error": r.stderr.strip()[:200]}
    base_intact = view_manifest(ctx["view"]) == ctx["base"].manifest()
    bad_blobs = ctx["store"].verify()
    row = dict(strategy=name, attempts=attempts, base_view_intact=base_intact, corrupt_blobs=bad_blobs)
    if name.startswith("private"):
        # The next reuse validates (dev, ino, mode, size, mtime, ctime) and
        # names; any drift forces a full private recopy (cost, not poison).
        row["private_dir_mutated"] = inventory(ctx["private"]) != before
    if name == "overlay-delta-disk-upper":
        upper = os.path.join(run, "upper")
        row["upper_entries"] = sum(len(f) + len(d) for _, d, f in os.walk(upper))
    for p in cleanup:
        if os.path.exists(p):
            teardown(p)
    shutil.rmtree(run)
    row["guard_ok"] = base_intact and bad_blobs == 0
    emit("guard", **row)
    failures(bwrap, name, ctx)
    shutil.rmtree(ctx["root"])


def setup_size_guard(name):
    """A fresh store per strategy: a failing guard may corrupt its CAS."""
    ctx = setup_size(GUARD_FILES, os.path.join(WORK, f"guard-{name}"))
    ctx["tree"], ctx["ops"] = make_edit(ctx["store"], ctx["base"], "small", seed=7)
    return ctx


def view_manifest(view):
    files, dirs = {}, set()
    for dirpath, dirnames, filenames in os.walk(view):
        rel = os.path.relpath(dirpath, view)
        for name in dirnames + filenames:
            p = name if rel == "." else f"{rel}/{name}"
            full = os.path.join(dirpath, name)
            if os.path.islink(full):
                files[p] = ("l", os.readlink(full))
            elif os.path.isdir(full):
                dirs.add(p)
            else:
                with open(full, "rb") as f:
                    files[p] = ("f", hashlib.sha256(f.read()).hexdigest(),
                                bool(os.lstat(full).st_mode & 0o111))
        dirnames[:] = [d for d in dirnames if not os.path.islink(os.path.join(dirpath, d))]
    return Tree(files, dirs).manifest()


def inventory(root):
    out = {}
    for dirpath, dirnames, filenames in os.walk(root):
        for name in dirnames + filenames:
            p = os.path.join(dirpath, name)
            s = os.lstat(p)
            out[os.path.relpath(p, root)] = (s.st_dev, s.st_ino, s.st_mode, s.st_size,
                                            s.st_mtime_ns, s.st_ctime_ns)
    return out


def mounts():
    with open("/proc/self/mountinfo") as f:
        return sum(1 for _ in f)


def strays():
    r = sh("pgrep", "-u", str(os.getuid()), "-f", "sleep 31.5", check=False)
    return [int(p) for p in r.stdout.split()]


def failures(bwrap, name, ctx):
    prepare, _ = STRATEGIES[name]
    m0 = mounts()
    view_before = view_manifest(ctx["view"])  # a failed guard may have poisoned it
    for mode in ("exit3", "sigkill", "kill_bwrap", "abandon"):
        run = os.path.join(ctx["root"], f"fail-{mode}")
        os.makedirs(run)
        if name.startswith("private"):
            reset_private(ctx)
        tree_args, cleanup = prepare(ctx, run)
        if mode in ("exit3", "sigkill"):
            r = run_bwrap(bwrap, tree_args, guest_cmd(mode))
            rc = r.returncode
        else:
            if mode == "kill_bwrap":
                p = run_bwrap(bwrap, tree_args, guest_cmd("sleep"), popen=True)
            else:  # SIGKILL the supervisor that spawned bwrap
                p = subprocess.Popen([sys.executable, "-I", "-c",
                                      "import subprocess,sys; subprocess.run(sys.argv[1:])",
                                      bwrap, *system_args(), *tree_args, *guest_cmd("sleep")])
            deadline = time.time() + 10
            while not strays() and time.time() < deadline:
                time.sleep(0.02)
            started = bool(strays())
            os.kill(p.pid, signal.SIGKILL)
            p.wait()
            time.sleep(0.5)
            rc = p.returncode if started else "guest-never-started"
        left = strays()
        for pid in left:
            os.kill(pid, signal.SIGKILL)
        # The supervisor (or its successor after "abandon") sweeps the run.
        t = time.perf_counter()
        plain = all([teardown(p) for p in cleanup if os.path.exists(p)])
        shutil.rmtree(run)
        emit("failure", strategy=name, mode=mode, rc=rc, stray_processes=len(left),
             leaked_host_mounts=mounts() - m0, residue=os.path.exists(run),
             plain_rmtree=plain, sweep_ms=ms(t),
             base_view_unchanged=view_manifest(ctx["view"]) == view_before)


# ----------------------------------------------------------------------- main


def summarize():
    lines = ["| files | edit | strategy | prepare | launch | teardown | total (median) | total (max) | guest read | ro binds | view ok |",
             "| ---: | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :---: |"]
    trials = [r for r in ROWS if r["kind"] == "trial"]
    keys = sorted({(r["files"], r["edit"], r["strategy"]) for r in trials},
                  key=lambda k: (k[0], k[1] != "small", list(STRATEGIES).index(k[2])))
    for k in keys:
        rs = [r for r in trials if (r["files"], r["edit"], r["strategy"]) == k]
        med = lambda f: statistics.median(r[f] for r in rs)
        reads = [r["guest_read_ms"] for r in rs if r["guest_read_ms"] is not None]
        lines.append(f"| {k[0]} | {k[1]} | {k[2]} | {med('prepare_ms'):.1f} | {med('launch_ms'):.1f} | "
                     f"{med('teardown_ms'):.1f} | **{med('total_ms'):.1f}** | {max(r['total_ms'] for r in rs):.1f} | "
                     f"{statistics.median(reads) if reads else float('nan'):.0f} | {rs[0]['ro_binds']} | "
                     f"{sum(r['view_ok'] for r in rs)}/{len(rs)}" + (f" ({rs[0]['error'][:48]})" if not rs[0]['ok'] else "") + " |")
    lines += ["", "| per-file ro binds | launch ms (median of 3) | per bind us | result |", "| ---: | ---: | ---: | --- |"]
    for r in (r for r in ROWS if r["kind"] == "scaling"):
        lines.append(f"| {r['binds']} | {r['launch_ms']:.1f} | {r['per_bind_us']} | {'ok' if r['ok'] else r['error']} |")
    lines += ["", "| strategy | guard ok | write | chmod+write | link+write | stealth | create | forge xattr |",
              "| --- | :---: | --- | --- | --- | --- | --- | --- |"]
    for r in (r for r in ROWS if r["kind"] == "guard"):
        a = r["attempts"]
        lines.append(f"| {r['strategy']} | {'yes' if r['guard_ok'] else '**NO**'} | {a.get('write_in_place')} | "
                     f"{a.get('chmod_then_write')} | {a.get('hardlink_then_write')} | {a.get('stealth_same_size_mtime')} | "
                     f"{a.get('create_file')} | {a.get('forge_overlay_xattr')} |")
    with open(os.path.join(OUT, "summary.md"), "w") as f:
        f.write("\n".join(lines) + "\n")


def main():
    os.makedirs(OUT, exist_ok=True)
    bwraps, (bwrap, version) = pick_bwrap()
    emit("env", kernel=os.uname().release, arch=os.uname().machine, cpus=os.cpu_count(),
         bwrap=version, bwraps=[v for _, v in bwraps], uid=os.getuid(),
         scratch_fs="ext4 (anonymous Docker volume)", page_cache="warm",
         loadavg=open("/proc/loadavg").read().split()[:3], sizes=SIZES, reps=REPS)
    capability_probes(bwraps, bwrap)
    overlay_ok = any(r["ok"] for r in ROWS if r["kind"] == "probe" and r["name"].startswith("bwrap_") and version in r["name"])
    names = [n for n, (_, needs_overlay) in STRATEGIES.items() if overlay_ok or not needs_overlay]
    for n in SIZES:
        ctx = setup_size(n)
        argv_probe(bwrap, ctx, n)
        if n == max(SIZES):
            perfile_scaling(bwrap, ctx)
        for scale in ("small", "medium"):
            ctx["tree"], ctx["ops"] = make_edit(ctx["store"], ctx["base"], scale, seed=n + len(scale))
            ctx["expect"] = ctx["tree"].manifest()
            for rep in range(REPS):
                # Round-robin so concurrent host load spreads across strategies.
                for name in names:
                    trial(bwrap, name, ctx, n, scale, rep)
        if view_manifest(ctx["view"]) != ctx["base"].manifest() or ctx["store"].verify():
            emit("probe", name=f"base_intact_after_trials_{n}", ok=False, detail="base view or CAS changed")
        shutil.rmtree(ctx["root"])
    for name in names:
        guard(bwrap, name)
    emit("env_end", loadavg=open("/proc/loadavg").read().split()[:3], whiteout=WHITEOUT.get("method"))
    with open(os.path.join(OUT, "results.jsonl"), "w") as f:
        for row in ROWS:
            f.write(json.dumps(row) + "\n")
    summarize()


main()
