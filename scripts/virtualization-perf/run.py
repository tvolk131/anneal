#!/usr/bin/env python3
"""Paired end-to-end benchmark of read-only tree staging and sandbox reclamation.

A producer `genrule` emits an immutable tree of N files (2k and 20k by
default). Sealed consumer `genrule`s take that tree as a read-only input and
either read a few files (`few`) or traverse and read every file (`full`). The
consumers are not cacheable, so every `anneal build` stages the tree, runs the
consumer and reclaims the sandbox. Wall time is measured from spawn until the
CLI process has exited (wait4), so in-process reclamation is included.

Arms
  baseline / candidate  release CLIs, each with its own workspace, private
                        workspace-local store (ANNEAL_STORE_DIR=local), TMPDIR
                        and XDG dirs. Trials alternate arm order (AB, BA, ...).
  native_read           the same consumer shell command run directly on a
                        pre-staged plain copy of the tree (read floor).
  native_stage          clone-copy the tree (cp -c on macOS, --reflink=auto on
                        Linux), run the consumer, rm -rf (staging floor).

Checks (hard unless noted)
  - every CLI run exits 0 and executes the consumer (not a cache hit)
  - consumer output equals the expected bytes computed independently here
    (few: exact file bytes; full: file count, path-list and content SHA-256)
  - a probe consumer tries to mutate its inputs (append, chmod+append, create,
    remove, rename, hardlink+write); afterwards every store object still
    hashes to its name, a fresh full traversal still sees pristine content and
    the checkout outside .anneal is unchanged. The probe's own mutation
    outcomes are reported (informational) and differences between arms flagged
  - executable bit and relative symlink inside the tree survive staging
  - no transient sandbox, query, tmp or `.retired-*` entries remain after the
    settle window. Entries present at CLI exit are reported (soft) because
    their deletion cost is not in the wall time

Scratch stays under --scratch (capped by --cap-gib) and is deleted at exit
unless --keep. Results go to --out-dir as results.jsonl, summary.json and
summary.md. Run inside the dev shell, see docs/benchmarks/virtualization-perf.md.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import platform
import re
import shutil
import stat
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_SCRATCH = ROOT / "target" / "virtualization" / "perf-run"
SCHEMA = 1
SAMPLE_READS = 16
PAD = "abcdefghijklmnopqrstuvwxyz0123456789"
TRANSIENT = ("sandboxes", "queries", "tmp")

# --- deterministic tree --------------------------------------------------------


def rel_path(i: int) -> str:
    return f"p{i // 1000:02d}/d{(i // 100) % 10}/f{i:06d}.txt"


def file_bytes(i: int) -> bytes:
    lines = [f"file {i}\n"]
    lines += [f"{k:06d} {PAD}\n" for k in range((i * 7919) % 23)]
    return "".join(lines).encode()


TOOL = b"#!/bin/sh\necho tool-ok\n"
LINK_TARGET = rel_path(0)


def dir_list(n: int) -> list[str]:
    return sorted({rel_path(i).rsplit("/", 1)[0] for i in range(n)})


# Python snippets run inside the sealed consumer with the declared `python`
# toolchain. The pinned posix-runtime has no awk, find or xargs. They are
# passed in single quotes to sh, so they must not contain single quotes.
GEN_PY = """
import os, sys
n = int(sys.argv[1])
pad = "%s"
for i in range(n):
    d = "tree/p%%02d/d%%d" %% (i // 1000, (i // 100) %% 10)
    os.makedirs(d, exist_ok=True)
    body = "file %%d\\n" %% i + "".join("%%06d %%s\\n" %% (k, pad) for k in range((i * 7919) %% 23))
    with open("%%s/f%%06d.txt" %% (d, i), "w") as f:
        f.write(body)
os.makedirs("tree/bin", exist_ok=True)
with open("tree/bin/tool.sh", "w") as f:
    f.write("#!/bin/sh\\necho tool-ok\\n")
os.chmod("tree/bin/tool.sh", 0o755)
os.symlink("%s", "tree/link")
""" % (PAD, LINK_TARGET)

FULL_PY = """
import hashlib, os, stat
files = []
for root, dirs, names in os.walk("tree"):
    for name in names:
        p = os.path.join(root, name)
        if stat.S_ISREG(os.lstat(p).st_mode):
            files.append(p)
files.sort()
listing = hashlib.sha256("".join(p + "\\n" for p in files).encode()).hexdigest()
content = hashlib.sha256()
for p in files:
    with open(p, "rb") as f:
        content.update(f.read())
with open("result.txt", "w") as f:
    f.write("%d\\n%s\\n%s\\n" % (len(files), listing, content.hexdigest()))
"""

PROBES = [
    ("append_input", "open(A, \"a\").write(\"MUTATED\\n\")"),
    ("chmod_input", "os.chmod(B, 0o644)"),
    ("append_after_chmod", "open(B, \"a\").write(\"MUTATED\\n\")"),
    ("truncate_input", "open(F, \"r+b\").truncate(0)"),
    ("create_in_tree", "open(\"tree/p00/new.txt\", \"x\").close()"),
    ("remove_input", "os.remove(C)"),
    ("rename_input", "os.rename(D, \"tree/p00/moved.txt\")"),
    ("hardlink_write", "(os.link(E, \"hl\"), os.chmod(\"hl\", 0o644), open(\"hl\", \"a\").write(\"MUTATED\\n\"))"),
    ("chmod_dir", "os.chmod(\"tree/p00\", 0o755)"),
]


def probe_py() -> str:
    a, b, c, d, e, f = (f"tree/{rel_path(i)}" for i in range(1, 7))
    lines = ["import os, subprocess", f"A, B, C, D, E, F = {a!r}, {b!r}, {c!r}, {d!r}, {e!r}, {f!r}".replace("'", '"'),
             "out = []"]
    for name, expr in PROBES:
        lines += ["try:", f"    {expr}", f"    out.append(\"{name}=allowed\")", "except Exception:",
                  f"    out.append(\"{name}=denied\")"]
    lines += [
        "out.append(\"exec_bit=\" + (\"yes\" if os.stat(\"tree/bin/tool.sh\").st_mode & 0o111 else \"no\"))",
        "try:",
        "    r = subprocess.run([\"./tree/bin/tool.sh\"], capture_output=True, timeout=30)",
        "    out.append(\"tool=\" + r.stdout.decode().strip())",
        "except Exception as e:",
        "    out.append(\"tool=error \" + type(e).__name__)",
        "out.append(\"link=\" + os.readlink(\"tree/link\"))",
        "out.append(\"link_content=\" + open(\"tree/link\").readline().strip().replace(\" \", \"_\"))",
        "out.append(\"seen_a=\" + open(A).read().splitlines()[-1])",
        "open(\"result.txt\", \"w\").write(\"\\n\".join(out) + \"\\n\")",
    ]
    return "\n".join(lines) + "\n"


def py(code: str, *argv: str) -> str:
    assert "'" not in code
    return " ".join(["python3 -I -S -B -c", f"'{code}'", *argv])


def producer_cmd(n: int) -> str:
    return py(GEN_PY, str(n))


def sample_indices(n: int, k: int = SAMPLE_READS) -> list[int]:
    k = min(k, n)
    return sorted({j * (n - 1) // max(k - 1, 1) for j in range(k)})


def consumer_cmd(mode: str, n: int) -> str:
    if mode == "few":
        paths = " ".join(f"tree/{rel_path(i)}" for i in sample_indices(n))
        return f"cat {paths} > result.txt"
    if mode == "full":
        return py(FULL_PY)
    raise ValueError(mode)


def probe_cmd() -> str:
    return py(probe_py())


def build_file(n: int) -> str:
    def rule(name: str, cmd: str, extra: str) -> str:
        return f"genrule(\n    name = {json.dumps(name)},\n{extra}    cmd = {json.dumps(cmd)},\n)\n"

    python = '    toolchains = ["python"],\n'
    out = [rule("tree", producer_cmd(n), '    out_dirs = ["tree"],\n    deterministic = True,\n' + python)]
    deps = '    deps = ["//:tree"],\n    outs = ["result.txt"],\n'
    out.append(rule("few", consumer_cmd("few", n), deps))
    out.append(rule("full", consumer_cmd("full", n), deps + python))
    out.append(rule("probe", probe_cmd(), deps + python))
    return "\n".join(out)


def write_plain_tree(root: Path, n: int) -> None:
    for d in dir_list(n):
        (root / d).mkdir(parents=True, exist_ok=True)
    for i in range(n):
        (root / rel_path(i)).write_bytes(file_bytes(i))
    (root / "bin").mkdir(exist_ok=True)
    (root / "bin/tool.sh").write_bytes(TOOL)
    (root / "bin/tool.sh").chmod(0o755)
    os.symlink(LINK_TARGET, root / "link")


# --- expected consumer output ---------------------------------------------------


def expected_output(mode: str, n: int) -> bytes:
    if mode == "few":
        return b"".join(file_bytes(i) for i in sample_indices(n))
    by_path = {f"tree/{rel_path(i)}": i for i in range(n)}
    files = sorted([*by_path, "tree/bin/tool.sh"])
    listing = hashlib.sha256("".join(f + "\n" for f in files).encode()).hexdigest()
    content = hashlib.sha256()
    for f in files:
        content.update(TOOL if f.endswith("tool.sh") else file_bytes(by_path[f]))
    return f"{len(files)}\n{listing}\n{content.hexdigest()}\n".encode()


# --- process measurement -------------------------------------------------------


def measure(cmd: list[str], cwd: Path, env: dict[str, str], timeout: float) -> dict[str, Any]:
    with tempfile.TemporaryFile() as out:
        t0 = time.perf_counter()
        proc = subprocess.Popen(cmd, cwd=cwd, env=env, stdout=out, stderr=subprocess.STDOUT,
                                stdin=subprocess.DEVNULL)
        deadline = t0 + timeout
        while True:
            pid, status, ru = os.wait4(proc.pid, os.WNOHANG)
            if pid:
                break
            if time.perf_counter() > deadline:
                proc.kill()
                _, status, ru = os.wait4(proc.pid, 0)
                break
            time.sleep(0.0005)
        wall = (time.perf_counter() - t0) * 1000
        out.seek(0)
        rss_div = 1 << 20 if sys.platform == "darwin" else 1 << 10
        return {
            "exit": os.waitstatus_to_exitcode(status),
            "wall_ms": round(wall, 2),
            "cpu_ms": round((ru.ru_utime + ru.ru_stime) * 1000, 2),
            "cpu_sys_ms": round(ru.ru_stime * 1000, 2),
            "max_rss_mib": round(ru.ru_maxrss / rss_div, 2),
            "output": out.read().decode("utf-8", "replace"),
        }


UNITS = {"ns": 1e-6, "µs": 1e-3, "us": 1e-3, "ms": 1.0, "s": 1000.0}
PHASE = re.compile(r"([a-z_]+) ([\d.]+)(ns|µs|us|ms|s)\b")
SUMMARY = re.compile(r"\((\d+) executed, (\d+) cached")


def phases(output: str, label: str) -> dict[str, float]:
    for line in output.splitlines():
        if line.startswith("timing") and f"//:{label} " in line + " ":
            tail = line.split(f"//:{label}", 1)[1]
            return {k: round(float(v) * UNITS[u], 3) for k, v, u in PHASE.findall(tail)}
    return {}


def walk_usage(path: Path) -> dict[str, int]:
    entries = files = physical = 0
    seen: set[tuple[int, int]] = set()
    for root, dirs, names in os.walk(path):
        for name in dirs + names:
            entries += 1
            try:
                st = os.lstat(os.path.join(root, name))
            except OSError:
                continue
            if stat.S_ISREG(st.st_mode):
                files += 1
            if (st.st_dev, st.st_ino) not in seen:
                seen.add((st.st_dev, st.st_ino))
                physical += st.st_blocks * 512
    return {"entries": entries, "files": files, "physical_bytes": physical}


def force_rmtree(path: Path) -> None:
    def onerror(func, p, _exc):
        try:
            os.chmod(os.path.dirname(p), 0o700)
            if not os.path.islink(p):
                os.chmod(p, 0o700)
            func(p)
        except OSError:
            pass

    if sys.platform == "darwin":
        subprocess.run(["chflags", "-R", "nouchg", str(path)], capture_output=True)
    if os.path.lexists(path):
        shutil.rmtree(path, onerror=onerror)
    if os.path.lexists(path):
        subprocess.run(["chmod", "-R", "u+rwx", str(path)], capture_output=True)
        shutil.rmtree(path, ignore_errors=True)


# --- arms ----------------------------------------------------------------------


class Arm:
    def __init__(self, name: str, binary: Path, base: Path, n: int, env: dict[str, str]):
        self.name, self.binary, self.n = name, binary, n
        self.root = base / name
        self.ws = self.root / "ws"
        self.exports = self.root / "exports"
        tmp, xdg = self.root / "tmp", self.root / "xdg"
        for d in (self.ws, self.exports, tmp, xdg / "config", xdg / "cache"):
            d.mkdir(parents=True)
        (self.ws / "anneal.toml").touch()
        (self.ws / "BUILD").write_text(build_file(n))
        self.env = dict(env, TMPDIR=str(tmp), XDG_CONFIG_HOME=str(xdg / "config"),
                        XDG_CACHE_HOME=str(xdg / "cache"))
        self.counter = 0
        self.local = self.ws / ".anneal" / "local"
        self.objects = self.ws / ".anneal" / "store" / "objects"

    def build(self, target: str, timeout: float) -> tuple[dict[str, Any], bytes | None]:
        self.counter += 1
        export = self.exports / f"{target}-{self.counter}.txt"
        cmd = [str(self.binary), "-v", "build", f"//:{target}"]
        if target != "tree":  # --out exports one file, the producer emits a tree
            cmd += ["--out", str(export)]
        rec = measure(cmd, self.ws, self.env, timeout)
        data = export.read_bytes() if export.exists() else None
        export.unlink(missing_ok=True)
        m = SUMMARY.search(rec["output"])
        rec["executed"], rec["cached"] = (int(m[1]), int(m[2])) if m else (None, None)
        rec["phases"] = phases(rec["output"], target)
        return rec, data

    def transient(self) -> dict[str, Any]:
        out: dict[str, Any] = {"entries": 0, "files": 0, "physical_bytes": 0, "names": []}
        roots = [self.local / d for d in TRANSIENT]
        retired = [p for p in self.local.glob("*/.retired-*")] + list(self.local.glob(".retired-*"))
        for r in roots:
            if not r.is_dir():
                continue
            for child in r.iterdir():
                out["names"].append(f"{r.name}/{child.name}")
                u = walk_usage(child) if child.is_dir() and not child.is_symlink() else {
                    "entries": 0, "files": 1, "physical_bytes": 0}
                out["entries"] += 1 + u["entries"]
                out["files"] += u["files"]
                out["physical_bytes"] += u["physical_bytes"]
        out["names"] = sorted(set(out["names"]) | {str(p.relative_to(self.local)) for p in retired})[:8]
        return out

    def settle(self, window_s: float) -> dict[str, Any]:
        at_exit = self.transient()
        res = {"leftover_at_exit": at_exit, "settle_ms": 0.0, "leftover_after_settle": None}
        if not at_exit["entries"] and not at_exit["names"]:
            return res
        t0 = time.perf_counter()
        while time.perf_counter() - t0 < window_s:
            time.sleep(0.02)
            now = self.transient()
            if not now["entries"] and not now["names"]:
                res["settle_ms"] = round((time.perf_counter() - t0) * 1000, 1)
                return res
        res["settle_ms"] = round((time.perf_counter() - t0) * 1000, 1)
        res["leftover_after_settle"] = self.transient()
        return res

    def store_integrity(self) -> dict[str, Any]:
        bad, count, modes = [], 0, {}
        for p in self.objects.rglob("*"):
            if not p.is_file() or p.is_symlink():
                continue
            name = p.parent.name + p.name
            if not re.fullmatch(r"[0-9a-f]{64}", name):
                continue
            count += 1
            st = p.lstat()
            modes[oct(stat.S_IMODE(st.st_mode))] = modes.get(oct(stat.S_IMODE(st.st_mode)), 0) + 1
            if hashlib.sha256(p.read_bytes()).hexdigest() != name:
                bad.append(name[:16])
        return {"objects": count, "corrupt": bad[:8], "corrupt_count": len(bad), "modes": modes}

    def checkout_snapshot(self) -> str:
        """Paths, modes and bytes of the checkout outside .anneal."""
        h = hashlib.sha256()
        for root, dirs, files in os.walk(self.ws):
            dirs[:] = sorted(d for d in dirs if not (Path(root) == self.ws and d == ".anneal"))
            for name in sorted(dirs + files):
                p = Path(root, name)
                st = p.lstat()
                h.update(f"{p.relative_to(self.ws)}\0{stat.S_IMODE(st.st_mode)}\0".encode())
                if stat.S_ISREG(st.st_mode):
                    h.update(p.read_bytes())
        return h.hexdigest()


def native_env() -> dict[str, str]:
    """Host tools plus the harness interpreter as python3."""
    return {"PATH": f"{Path(sys.executable).parent}:/bin:/usr/bin", "LC_ALL": "C"}


def native_run(mode: str, n: int, plain: Path, work: Path, stage: bool, timeout: float) -> tuple[dict, bytes | None]:
    """Run the consumer command directly. `plain` is a directory named tree.
    Read runs beside it. Stage clones it into `work`, runs, then removes it."""
    body = consumer_cmd(mode, n)
    if stage:
        if work.exists():
            force_rmtree(work)
        work.mkdir(parents=True)
        clone = "cp -cR" if sys.platform == "darwin" else "cp -R --reflink=auto"
        script = f"{clone} {plain} tree && {body} && rm -rf tree"
        cwd = work
    else:
        script, cwd = body, plain.parent
    rec = measure(["/bin/sh", "-c", script], cwd, native_env(), timeout)
    out = cwd / "result.txt"
    data = out.read_bytes() if out.exists() else None
    for leftover in ("result.txt", "list.txt"):
        (cwd / leftover).unlink(missing_ok=True)
    if stage:
        force_rmtree(work)
    return rec, data


# --- statistics ----------------------------------------------------------------


def pct(xs: list[float], q: float) -> float | None:
    if not xs:
        return None
    s = sorted(xs)
    return s[max(0, math.ceil(q * len(s)) - 1)]


def sign_ci(diffs: list[float], target: float = 0.90) -> tuple[float, float, float] | None:
    """Distribution-free CI for the median paired difference (order statistics)."""
    n = len(diffs)
    if n == 0:
        return None
    d = sorted(diffs)
    best = (d[0], d[-1], 1 - 2 * 0.5 ** n)
    for k in range(1, n // 2 + 1):
        cov = 1 - 2 * sum(math.comb(n, i) for i in range(k)) / 2 ** n
        if cov < target:
            break
        best = (d[k - 1], d[n - k], cov)
    return best


def rnd(x: float | None, nd: int = 1) -> float | None:
    return None if x is None else round(x, nd)


# --- main ----------------------------------------------------------------------


def sha256_file(p: Path) -> str:
    return hashlib.sha256(p.read_bytes()).hexdigest()


def run_size(args, n: int, base_env: dict[str, str], scratch: Path, log) -> dict[str, Any]:
    sz = scratch / f"n{n}"
    sz.mkdir()
    plain = sz / "native" / "tree"
    write_plain_tree(plain, n)
    arms = {name: Arm(name, b, sz, n, base_env) for name, b in args.binaries.items()}
    names = list(arms)
    expected = {m: expected_output(m, n) for m in args.modes}
    failures: list[str] = []
    soft: list[str] = []
    info: dict[str, Any] = {"files": n, "arms": {}}

    def check_run(arm: str, target: str, rec: dict, data: bytes | None, mode: str | None) -> bool:
        ok = rec["exit"] == 0
        if not ok:
            failures.append(f"{arm}:{target}:exit={rec['exit']}")
        if arm in arms and rec.get("executed") is not None and target != "tree":
            if rec["executed"] < 1:
                failures.append(f"{arm}:{target}:consumer_not_executed")
                ok = False
        if mode is not None:
            good = data is not None and data == expected[mode]
            rec["content_ok"] = good
            if not good:
                failures.append(f"{arm}:{target}:content")
                ok = False
        return ok

    def leftovers(arm: Arm, rec: dict, where: str) -> None:
        s = arm.settle(args.settle_s)
        rec.update(s)
        if s["leftover_at_exit"]["entries"] or s["leftover_at_exit"]["names"]:
            soft.append(f"{arm.name}:{where}:leftover_at_exit")
        if s["leftover_after_settle"]:
            failures.append(f"{arm.name}:{where}:leftover_after_settle")

    # setup: cold producer (alternating), checkout snapshot, probe, warm-up
    snapshots = {}
    for name in names:
        arm = arms[name]
        rec, _ = arm.build("tree", args.timeout)
        check_run(name, "tree", rec, None, None)
        leftovers(arm, rec, "setup")
        snapshots[name] = arm.checkout_snapshot()
        info["arms"][name] = {"setup_cold_ms": rec["wall_ms"], "setup_phases": rec["phases"]}
        log({"kind": "setup", "files": n, "arm": name, **{k: v for k, v in rec.items() if k != "output"}})
        if rec["exit"]:
            log({"kind": "setup_output", "arm": name, "output": rec["output"][-4000:]})

    def probe_round(when: str) -> None:
        for name in names:
            arm = arms[name]
            rec, data = arm.build("probe", args.timeout)
            leftovers(arm, rec, f"probe_{when}")
            outcome = {}
            if data:
                for line in data.decode("utf-8", "replace").splitlines():
                    if "=" in line:
                        k, v = line.split("=", 1)
                        outcome[k] = v
            hard = {
                "tool": outcome.get("tool") == "tool-ok",
                "exec_bit": outcome.get("exec_bit") == "yes",
                "link": outcome.get("link") == LINK_TARGET,
                "link_content": outcome.get("link_content") == "file_0",
            }
            if rec["exit"] != 0:
                soft.append(f"{name}:probe_{when}:exit={rec['exit']}")
            else:
                for k, good in hard.items():
                    if not good:
                        failures.append(f"{name}:probe_{when}:{k}")
            integrity = arm.store_integrity()
            if integrity["corrupt_count"]:
                failures.append(f"{name}:probe_{when}:store_corrupt")
            # a fresh full traversal after attempted mutation must see pristine content
            frec, fdata = arm.build("full", args.timeout)
            fdata_ok = fdata == expected["full"] if "full" in expected else fdata == expected_output("full", n)
            if not fdata_ok:
                failures.append(f"{name}:probe_{when}:post_probe_content")
            leftovers(arm, frec, f"post_probe_{when}")
            if arm.checkout_snapshot() != snapshots[name]:
                failures.append(f"{name}:probe_{when}:checkout_changed")
            entry = {"exit": rec["exit"], "mutations": {k: outcome.get(k) for k, _ in PROBES},
                     "seen_a_after_append": outcome.get("seen_a"), "checks": hard,
                     "store": integrity, "post_probe_content_ok": fdata_ok,
                     "probe_wall_ms": rec["wall_ms"]}
            info["arms"][name][f"probe_{when}"] = entry
            log({"kind": "probe", "files": n, "arm": name, "when": when, **entry})
        if len(names) == 2:
            a, b = (info["arms"][x][f"probe_{when}"]["mutations"] for x in names)
            diff = sorted(k for k in a if a[k] != b[k])
            if diff:
                soft.append(f"probe_{when}:mutation_policy_differs:{','.join(diff)}")

    probe_round("before")
    for _ in range(args.warmup):
        for mode in args.modes:
            for name in names:
                rec, data = arms[name].build(mode, args.timeout)
                check_run(name, mode, rec, data, mode)
                leftovers(arms[name], rec, "warmup")

    samples: dict[tuple[str, str], list[dict]] = {}
    for t in range(args.trials):
        order = names if t % 2 == 0 else names[::-1]
        for mode in (args.modes if t % 2 == 0 else args.modes[::-1]):
            for pos, name in enumerate(order):
                arm = arms[name]
                rec, data = arm.build(mode, args.timeout)
                check_run(name, mode, rec, data, mode)
                leftovers(arm, rec, f"t{t}:{mode}")
                row = {"kind": "run", "files": n, "mode": mode, "arm": name, "trial": t, "position": pos,
                       "load1": rnd(os.getloadavg()[0], 2), **{k: v for k, v in rec.items() if k != "output"}}
                if rec["exit"]:
                    row["output_tail"] = rec["output"][-2000:]
                samples.setdefault((mode, name), []).append(row)
                log(row)
            if not args.no_native:
                for native in ("native_read", "native_stage"):
                    rec, data = native_run(mode, n, plain, sz / "native-work", native == "native_stage", args.timeout)
                    check_run(native, mode, rec, data, mode)
                    row = {"kind": "run", "files": n, "mode": mode, "arm": native, "trial": t,
                           **{k: v for k, v in rec.items() if k != "output"}}
                    samples.setdefault((mode, native), []).append(row)
                    log(row)
        used = walk_usage(scratch)["physical_bytes"]
        info["peak_scratch_bytes"] = max(info.get("peak_scratch_bytes", 0), used)
        if used > args.cap_gib * 1024 ** 3:
            failures.append(f"scratch_cap_exceeded:{used}")
            break

    probe_round("after")
    info["store_physical_mib"] = {name: round(walk_usage(arms[name].ws / ".anneal")["physical_bytes"] / 2**20, 1)
                                  for name in names}

    # summarize
    modes_out = {}
    for mode in args.modes:
        row: dict[str, Any] = {}
        for arm in names + ([] if args.no_native else ["native_read", "native_stage"]):
            xs = samples.get((mode, arm), [])
            walls = [r["wall_ms"] for r in xs]
            entry = {"n": len(walls), "p50": rnd(pct(walls, 0.5)), "p95": rnd(pct(walls, 0.95)),
                     "cpu_p50": rnd(pct([r["cpu_ms"] for r in xs], 0.5)),
                     "content_ok": all(r.get("content_ok") for r in xs) if xs else None}
            if arm in arms:
                for ph in ("total", "materialize", "run", "teardown"):
                    vals = [r["phases"][ph] for r in xs if ph in r.get("phases", {})]
                    entry[f"{ph}_p50"] = rnd(pct(vals, 0.5), 2)
                entry["leftover_at_exit_runs"] = sum(
                    1 for r in xs if r["leftover_at_exit"]["entries"] or r["leftover_at_exit"]["names"])
                entry["settle_ms_max"] = max((r["settle_ms"] for r in xs), default=0)
            row[arm] = entry
        if len(names) == 2:
            a, b = (samples.get((mode, x), []) for x in names)
            diffs = [y["wall_ms"] - x["wall_ms"] for x, y in zip(a, b)]
            ci = sign_ci(diffs)
            row["delta"] = {"median_ms": rnd(statistics.median(diffs)) if diffs else None,
                            "ci_ms": [rnd(ci[0]), rnd(ci[1])] if ci else None,
                            "ci_coverage": rnd(ci[2], 3) if ci else None,
                            "ratio_p50": rnd(row[names[1]]["p50"] / row[names[0]]["p50"], 3)
                            if row[names[0]]["p50"] else None}
        modes_out[mode] = row
    info["modes"] = modes_out
    info["failures"] = sorted(set(failures))
    info["soft"] = sorted(set(soft))
    return info


def render_markdown(summary: dict[str, Any]) -> str:
    names = list(summary["binaries"])
    lines = [f"# Virtualization tree staging benchmark ({summary['label']})", "",
             f"Host `{summary['host']}`, {summary['cpus']} CPUs, load {summary['load_start']} to {summary['load_end']}. "
             f"{summary['trials']} alternating trials, {summary['warmup']} warm-up, settle window {summary['settle_s']} s. "
             f"Verdict **{summary['verdict']}**.", ""]
    for name, b in summary["binaries"].items():
        lines.append(f"- {name} `{b['path']}` sha256 `{b['sha256'][:16]}`")
    if len({b["sha256"] for b in summary["binaries"].values()}) == 1:
        lines.append("- **Same binary in both arms (A/A run)**")
    lines += ["", "Wall ms is spawn to CLI exit. Delta is candidate minus baseline, median of paired differences with an order-statistic CI.", ""]
    head = "| Files | Mode | " + " | ".join(f"{a} p50 / p95" for a in names) + \
           " | Δ p50 (CI, cov) | Ratio | native read | native stage | " + \
           " | ".join(f"{a} materialize / teardown" for a in names) + " | Leftover at exit |"
    lines += [head, "|" + " --- |" * (head.count("|") - 1)]
    for size in summary["sizes"]:
        for mode, row in size["modes"].items():
            d = row.get("delta", {})
            ci = d.get("ci_ms")
            cells = [f"{size['files']:,}", mode]
            cells += [f"{row[a]['p50']} / {row[a]['p95']}" for a in names]
            cells += [f"{d.get('median_ms')} ({ci[0]}, {ci[1]}, {d.get('ci_coverage')})" if ci else "",
                      str(d.get("ratio_p50", "")),
                      str(row.get("native_read", {}).get("p50", "")), str(row.get("native_stage", {}).get("p50", ""))]
            cells += [f"{row[a]['materialize_p50']} / {row[a]['teardown_p50']}" for a in names]
            cells.append(", ".join(f"{a} {row[a]['leftover_at_exit_runs']}/{row[a]['n']}" for a in names))
            lines.append("| " + " | ".join(cells) + " |")
    lines += ["", "## Checks", ""]
    for size in summary["sizes"]:
        lines.append(f"- {size['files']:,} files. Hard failures {', '.join(size['failures']) or 'none'}. "
                     f"Soft {', '.join(size['soft']) or 'none'}. Peak scratch "
                     f"{round(size.get('peak_scratch_bytes', 0) / 2**20, 1)} MiB.")
        for a in names:
            p = size["arms"][a].get("probe_after", {})
            muts = ", ".join(f"{k} {v}" for k, v in p.get("mutations", {}).items())
            lines.append(f"  - {a} probe mutations ({muts}). Store objects {p.get('store', {}).get('objects')} "
                         f"corrupt {p.get('store', {}).get('corrupt_count')}. Post-probe content ok "
                         f"{p.get('post_probe_content_ok')}. Setup cold {size['arms'][a]['setup_cold_ms']} ms.")
    return "\n".join(lines) + "\n"


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--baseline", type=Path, required=True)
    ap.add_argument("--candidate", type=Path, required=True)
    ap.add_argument("--sizes", default="2000,20000", help="comma-separated file counts")
    ap.add_argument("--modes", default="few,full", help="comma-separated subset of few,full")
    ap.add_argument("--trials", type=int, default=9)
    ap.add_argument("--warmup", type=int, default=1)
    ap.add_argument("--settle-s", type=float, default=2.0, help="post-exit wait for transient cleanup")
    ap.add_argument("--timeout", type=float, default=600.0)
    ap.add_argument("--no-native", action="store_true")
    ap.add_argument("--scratch", type=Path, default=DEFAULT_SCRATCH)
    ap.add_argument("--cap-gib", type=float, default=2.0)
    ap.add_argument("--out-dir", type=Path, default=ROOT / "target" / "virtualization" / "perf-results")
    ap.add_argument("--label", default="run")
    ap.add_argument("--keep", action="store_true", help="keep scratch for inspection")
    args = ap.parse_args()

    args.modes = [m for m in args.modes.split(",") if m]
    if not set(args.modes) <= {"few", "full"} or not args.modes:
        ap.error("--modes must be a subset of few,full")
    sizes = [int(s) for s in args.sizes.split(",") if s]
    if not sizes or min(sizes) < SAMPLE_READS or max(sizes) > 100_000:
        ap.error(f"--sizes must be within {SAMPLE_READS}..100000")
    if args.trials < 1:
        ap.error("--trials must be positive")
    args.binaries = {}
    for name in ("baseline", "candidate"):
        b = getattr(args, name).resolve()
        if not (b.is_file() and os.access(b, os.X_OK)):
            ap.error(f"{name} binary not executable: {b}")
        args.binaries[name] = b

    scratch = args.scratch.resolve()
    if scratch.exists():
        ap.error(f"scratch {scratch} exists, remove it or pass another --scratch")
    scratch.mkdir(parents=True)
    args.out_dir.mkdir(parents=True, exist_ok=True)
    jsonl = args.out_dir / "results.jsonl"

    base_env = {k: v for k, v in os.environ.items()
                if not k.startswith("ANNEAL_") or k == "ANNEAL_TOOLCHAIN_MANIFEST"}
    for k in ("CARGO_TARGET_DIR", "RUSTC_WRAPPER", "CI"):
        base_env.pop(k, None)
    base_env.update(ANNEAL_STORE_DIR="local", NO_COLOR="1", LC_ALL="C")
    if "ANNEAL_TOOLCHAIN_MANIFEST" not in base_env:
        base_env["ANNEAL_HOST_TOOLCHAINS"] = "1"

    summary: dict[str, Any] = {
        "schema": SCHEMA, "label": args.label,
        "host": f"{platform.system().lower()}-{platform.machine()}", "cpus": os.cpu_count(),
        "load_start": rnd(os.getloadavg()[0], 2), "trials": args.trials, "warmup": args.warmup,
        "settle_s": args.settle_s, "modes": args.modes,
        "binaries": {k: {"path": str(v.relative_to(ROOT)) if v.is_relative_to(ROOT) else v.name,
                         "sha256": sha256_file(v)} for k, v in args.binaries.items()},
        "sizes": [],
    }
    with jsonl.open("w") as fh:
        def log(rec: dict) -> None:
            fh.write(json.dumps({"label": args.label, **rec}, sort_keys=True) + "\n")
            fh.flush()

        try:
            for n in sizes:
                t0 = time.perf_counter()
                info = run_size(args, n, base_env, scratch, log)
                info["elapsed_s"] = round(time.perf_counter() - t0, 1)
                summary["sizes"].append(info)
                print(f"{n} files done in {info['elapsed_s']} s, failures {info['failures'] or 'none'}",
                      file=sys.stderr)
                force_rmtree(scratch / f"n{n}")
        finally:
            if not args.keep:
                force_rmtree(scratch)
    summary["load_end"] = rnd(os.getloadavg()[0], 2)
    summary["scratch_removed"] = not scratch.exists()
    failed = any(s["failures"] for s in summary["sizes"])
    summary["verdict"] = "fail" if failed else "pass"
    (args.out_dir / "summary.json").write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n")
    md = render_markdown(summary)
    (args.out_dir / "summary.md").write_text(md)
    print(md)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
