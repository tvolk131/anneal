"""Guest side of the staging benchmark. Runs inside bubblewrap at /w.

manifest           print the digest of the visible tree and the read time
poison SPEC_JSON   attempt mutations of inputs; print which succeeded
exit3 | sigkill    fail on purpose
sleep              block until killed (failure/teardown checks)
"""

import hashlib
import json
import os
import signal
import stat
import sys
import time

ROOT = "/w"


def entries(root):
    out = []
    for dirpath, dirnames, filenames in os.walk(root):
        rel_dir = os.path.relpath(dirpath, root)
        for name in sorted(dirnames + filenames):
            path = os.path.join(dirpath, name)
            rel = name if rel_dir == "." else rel_dir + "/" + name
            st = os.lstat(path)
            if os.path.islink(path):
                out.append(f"{rel}\0l\0{os.readlink(path)}")
            elif os.path.isdir(path):
                out.append(f"{rel}\0d")
            else:
                with open(path, "rb") as f:
                    digest = hashlib.sha256(f.read()).hexdigest()
                out.append(f"{rel}\0f\0{digest}\0{int(bool(st.st_mode & 0o111))}")
        # os.walk lists symlinks to directories in dirnames; do not descend.
        dirnames[:] = [d for d in dirnames if not os.path.islink(os.path.join(dirpath, d))]
    return out


def digest(lines):
    h = hashlib.sha256()
    for line in sorted(lines):
        h.update(line.encode("utf-8", "surrogateescape"))
        h.update(b"\n")
    return h.hexdigest()


def attempt(fn):
    try:
        fn()
        return "ok"
    except OSError as e:
        return __import__("errno").errorcode.get(e.errno, str(e.errno))


def overwrite(path, mode="r+b"):
    with open(path, mode) as f:
        f.write(b"POISON")


def poison(spec):
    w = lambda p: os.path.join(ROOT, p)
    t = spec["targets"]

    def stealth():
        # Same size, restored mode and mtime: only ctime/inode can reveal it.
        st = os.lstat(w(t[4]))
        os.chmod(w(t[4]), 0o644)
        with open(w(t[4]), "r+b") as f:
            f.write(b"\0" * min(st.st_size, 6))
        os.chmod(w(t[4]), stat.S_IMODE(st.st_mode))
        os.utime(w(t[4]), ns=(st.st_atime_ns, st.st_mtime_ns))

    def chmod_write():
        os.chmod(w(t[2]), 0o644)
        overwrite(w(t[2]))

    def link_write():
        os.link(w(t[3]), w(".poison-link"))
        overwrite(w(".poison-link"))

    def recreate():
        os.unlink(w(t[5]))
        overwrite(w(t[5]), "wb")

    ops = {
        "write_in_place": lambda: overwrite(w(t[0])),
        "append": lambda: overwrite(w(t[1]), "ab"),
        "chmod_then_write": chmod_write,
        "hardlink_then_write": link_write,
        "write_via_symlink": lambda: overwrite(w(spec["symlink"])),
        "stealth_same_size_mtime": stealth,
        "unlink_recreate": recreate,
        "rename_dir": lambda: os.rename(w(spec["dir"]), w(spec["dir"] + ".moved")),
        "create_file": lambda: overwrite(w(".poison-new"), "wb"),
        "forge_overlay_xattr": lambda: os.setxattr(w(spec["dir2"]), "user.overlay.opaque", b"y"),
        "write_outside_tree": lambda: overwrite("/usr/.poison", "wb"),
    }
    return {name: attempt(fn) for name, fn in ops.items()}


def main():
    mode = sys.argv[1]
    if mode == "manifest":
        start = time.perf_counter()
        lines = entries(ROOT)
        ms = (time.perf_counter() - start) * 1000
        print(json.dumps({"digest": digest(lines), "entries": len(lines), "read_ms": round(ms, 2)}))
    elif mode == "poison":
        print(json.dumps(poison(json.loads(sys.argv[2]))))
    elif mode == "exit3":
        sys.exit(3)
    elif mode == "sigkill":
        os.kill(os.getpid(), signal.SIGKILL)
    elif mode == "sleep":
        os.execv("/bin/sleep", ["sleep", "31.5"])


main()
