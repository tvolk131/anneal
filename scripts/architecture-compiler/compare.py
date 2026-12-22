"""Compare Cargo, sccache and Anneal compiler reuse across isolated worktrees.

See docs/benchmarks/architecture-compiler.md. Run inside the project Nix shell:

    python3 -B scripts/architecture-compiler/compare.py --anneal BIN \
        --sccache /nix/store/...-sccache-0.15.0/bin/sccache \
        --scratch target/architecture/compiler --trials 3 --output OUT.jsonl
    python3 -B scripts/architecture-compiler/compare.py summarize OUT.jsonl

Every step builds and runs one `oracle` test. The test compares compiled
behaviour (build script output, source token, profile, dependency feature)
with an `oracle.txt` read at run time, so stale compiler outputs fail.
"""

from __future__ import annotations

import argparse
import ctypes
import hashlib
import json
import os
import resource
import runpy
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
EDITS = runpy.run_path(str(ROOT / "scripts/bench-edit-agents.py"))
FIXTURE = ROOT / "crates/anneal-analysis/tests/fixtures/cargo-external"
ARMS = ("cargo", "sccache", "sccache-basedirs", "anneal", "anneal-off", "anneal-reuse")
DISK_LIMIT_KIB = 1_800 * 1024
TIMEOUT_S = 1200

# (step, worktree, source revision, profile without debug assertions, serde_json feature)
STEPS = (
    ("cold", "alpha", 1, False, False),
    ("peer", "bravo", 2, False, False),
    ("edit", "bravo", 3, False, False),
    ("config", "charlie", 4, True, False),
    ("config-peer", "delta", 5, True, False),
    ("dep", "echo", 6, False, True),
    ("clone", "foxtrot", 6, False, True),
    ("negative", "foxtrot", 6, False, True),
)
# Worktrees no later step uses, removed after the given step to bound disk use.
RELEASE_AFTER = {"peer": ["alpha"], "edit": ["bravo"], "config-peer": ["charlie", "delta"],
                 "clone": ["echo"], "negative": ["foxtrot"]}

ORACLE_TEST = """
fn edited() -> &'static str { "%s" }
#[test]
fn oracle() {
    let want = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/oracle.txt")).unwrap();
    let number: serde_json::Value = serde_json::from_str("0.10").unwrap();
    let got = format!("{}|{}|{}|{}", report(), edited(), cfg!(debug_assertions), number);
    assert_eq!(got, want.trim_end());
}
"""


def run(args, cwd, env, check=True):
    res = subprocess.run(args, cwd=cwd, env=env, text=True, capture_output=True,
                         timeout=TIMEOUT_S, check=False)
    if check and res.returncode:
        raise RuntimeError(f"{args} in {cwd}: {res.returncode}\n{res.stdout[-2000:]}\n{res.stderr[-2000:]}")
    return res


def du_kib(*paths: Path) -> int:
    present = [str(p) for p in paths if p.exists()]
    if not present:
        return 0
    out = run(["du", "-sk", *present], ROOT, os.environ).stdout.split("\n")
    return sum(int(line.split()[0]) for line in out if line.strip())


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


class _RusageInfo(ctypes.Structure):  # struct rusage_info_v2 from <sys/resource.h>
    _fields_ = [("uuid", ctypes.c_uint8 * 16)] + [(name, ctypes.c_uint64) for name in (
        "user", "system", "pkg_idle", "interrupt", "pageins", "wired", "resident", "footprint", "start",
        "exit", "child_user", "child_system", "c_idle", "c_interrupt", "c_pageins", "c_elapsed",
        "read", "written")]


def daemon_cpu_s(pid: int | None) -> float:
    """CPU of a detached process plus the children it reaped (macOS proc_pid_rusage)."""
    if pid is None:
        return 0.0
    if sys.platform.startswith("linux"):  # utime, stime, cutime, cstime in clock ticks
        fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
        return sum(int(v) for v in fields[11:15]) / os.sysconf("SC_CLK_TCK")
    lib = ctypes.CDLL("/usr/lib/libSystem.dylib")
    base = (ctypes.c_uint32 * 2)()
    lib.mach_timebase_info(base)
    info = _RusageInfo()
    if lib.proc_pid_rusage(pid, 2, ctypes.byref(info)):
        raise RuntimeError(f"proc_pid_rusage({pid}) failed")
    ticks = info.user + info.system + info.child_user + info.child_system
    return ticks * base[0] / base[1] / 1e9


class Sccache:
    """One private sccache server: dedicated port, cache, config and logs."""

    def __init__(self, binary: Path, home: Path, base_env: dict, extra: dict | None = None):
        home.mkdir(parents=True)
        (home / "config").write_text("")
        # The startup socket lives in TMPDIR and must fit macOS's 104-byte sun_path.
        self.tmp = Path(tempfile.mkdtemp(prefix="arch-sccache-", dir="/tmp"))
        self.binary = binary
        self.env = dict(base_env, TMPDIR=str(self.tmp), SCCACHE_DIR=str(home / "cache"), SCCACHE_CONF=str(home / "config"),
                        SCCACHE_CACHED_CONF=str(home / "cached-config"),
                        SCCACHE_ERROR_LOG=str(home / "error.log"), SCCACHE_SERVER_PORT=str(free_port()),
                        SCCACHE_IDLE_TIMEOUT="900", SCCACHE_CACHE_SIZE="1G", **(extra or {}))
        self.cache = home / "cache"
        self.pid = None

    def start(self):
        try:
            run([str(self.binary), "--start-server"], ROOT, self.env)
            port = self.env["SCCACHE_SERVER_PORT"]
            pids = run(["lsof", "-nP", f"-iTCP:{port}", "-sTCP:LISTEN", "-t"], ROOT, self.env,
                       check=False).stdout.split()
            if len(pids) != 1:
                raise RuntimeError(f"expected one private sccache listener on {port}, found {pids}")
            self.pid = int(pids[0])
        except BaseException:
            self.stop()
            raise

    def stats(self) -> dict:
        res = run([str(self.binary), "--show-stats", "--stats-format", "json"], ROOT, self.env)
        stats = json.loads(res.stdout)["stats"]
        counts = lambda key: sum((stats.get(key) or {}).get("counts", {}).values())  # noqa: E731
        return {"requests": stats.get("compile_requests", 0), "hits": counts("cache_hits"),
                "misses": counts("cache_misses"), "not_cacheable": stats.get("requests_not_cacheable", 0),
                "not_cached": (stats.get("not_cached") or {}), "errors": counts("cache_errors")}

    def zero(self):
        run([str(self.binary), "--zero-stats"], ROOT, self.env)

    def stop(self):
        try:
            self._stop()
        finally:
            shutil.rmtree(self.tmp, ignore_errors=True)

    def _stop(self):
        if self.pid is None:
            return
        run([str(self.binary), "--stop-server"], ROOT, self.env, check=False)
        for _ in range(50):
            if subprocess.run(["kill", "-0", str(self.pid)], capture_output=True).returncode:
                self.pid = None
                return
            time.sleep(0.1)
        os.kill(self.pid, 15)  # only the server this harness started
        self.pid = None


def write_tree(repo: Path, tree: Path, env: dict, *, name: str, revision: int, token: str,
               no_assert: bool, precise: bool, build: str, wrong: bool = False) -> None:
    if not tree.exists():
        run(["git", "worktree", "add", "--orphan", "--quiet", str(tree)], repo, env)
        shutil.copytree(FIXTURE, tree, dirs_exist_ok=True, ignore=shutil.ignore_patterns("target", ".anneal"))
    base = (FIXTURE / "src/lib.rs").read_text()
    manifest = (FIXTURE / "Cargo.toml").read_text()
    if precise:
        manifest = manifest.replace('serde_json = "1.0.150"',
                                    'serde_json = { version = "1.0.150", features = ["arbitrary_precision"] }')
    if no_assert:
        manifest += "\n[profile.dev]\ndebug-assertions = false\n"
    files = {
        "BUILD": build,
        "Cargo.toml": manifest,
        "revision.txt": f"{revision}\n",
        "entry.toml": f'name = "{name}"\n',
        "src/lib.rs": base + ORACLE_TEST % token,
    }
    digest = hashlib.sha256(name.encode()).hexdigest()
    expected = (f'{revision}:{{"name":"{name}"}}:{digest}|{token}|{str(not no_assert).lower()}|'
                f'{"0.10" if precise else "0.1"}')
    files["oracle.txt"] = (f"wrong-{token}" if wrong else expected) + "\n"
    for rel, text in files.items():
        path = tree / rel
        if path.exists() and path.read_text() == text:
            continue
        old = path.stat().st_mtime_ns if path.exists() else 0
        path.write_text(text)
        if path.stat().st_mtime_ns <= old:
            os.utime(path, ns=(old + 1_000_000, old + 1_000_000))


def verify(arm: str, res, *, fail: bool, token: str) -> dict:
    out = res.stdout + res.stderr
    # A failing oracle must show both the computed value and the wrong expectation.
    failed = lambda text: f"wrong-{token}" in text and f"|{token}|" in text  # noqa: E731
    if not arm.startswith("anneal"):
        ok = (res.returncode != 0 and "test oracle ... FAILED" in res.stdout and failed(res.stdout)) if fail \
            else (res.returncode == 0 and "test oracle ... ok" in res.stdout and "1 passed" in res.stdout)
        if not ok:
            raise RuntimeError(f"{arm} oracle mismatch (fail={fail}, rc={res.returncode}):\n{out[-3000:]}")
        return {"cargo_units": sum(1 for l in res.stderr.splitlines() if l.lstrip().startswith("Compiling "))}
    report = json.loads(res.stdout)
    tests = [a for a in report.get("actions") or [] if a.get("test_exit") is not None]
    if len(tests) != 1:
        raise RuntimeError(f"{arm}: expected one executed test action: {res.stdout[-3000:]}")
    message = tests[0].get("message") or ""
    ok = (report.get("ok") and tests[0]["test_exit"] == 0) if not fail else (
        not report.get("ok") and tests[0]["test_exit"] and failed(message))
    if not ok or (res.returncode == 0) == fail:
        raise RuntimeError(f"{arm} oracle mismatch (fail={fail}, rc={res.returncode}):\n{out[-3000:]}")
    rustc = report.get("rustc") or {}
    actions = report.get("actions") or []
    row = {k: rustc.get(k) for k in ("hits", "misses", "stores", "skipped", "vendor_test_hits",
                                    "workspace_test_hits", "cow_clones", "copied_bytes", "reused_bytes")}
    row["actions_executed"] = sum(a.get("cache") == "none" for a in actions)
    row["test_cache"] = tests[0].get("cache")
    if "cargo_test" in tests[0]:
        row["cargo_test"] = tests[0]["cargo_test"]
    return row


def arm_setup(arm: str, args, base_env: dict, home: Path, cargo_home: Path):
    env = dict(base_env, CARGO_HOME=str(cargo_home), TMPDIR=str(home / "tmp"),
               XDG_CONFIG_HOME=str(home / "xdg-config"), XDG_CACHE_HOME=str(home / "xdg-cache"))
    (home / "tmp").mkdir(parents=True)
    build = 'cargo_workspace(name="ws")\n'
    server = None
    if not arm.startswith("anneal"):
        cmd = ["cargo", "test", "--offline", "--locked", "-j", str(args.jobs), "--lib", "--", "oracle", "--exact"]
        if arm.startswith("sccache"):
            # basedirs asks sccache 0.15 to strip the directory holding every worktree from keys.
            extra = {"SCCACHE_BASEDIRS": str(home)} if arm == "sccache-basedirs" else None
            server = Sccache(args.sccache, home / "sccache", env, extra)
            server.start()
            env = dict(server.env, RUSTC_WRAPPER=str(args.sccache))
        cache = server.cache if server else None
    else:
        env["ANNEAL_STORE_DIR"] = str(home / "store")
        cache = home / "store"
        cmd = [str(args.anneal), "test", "//:ws[test:unit:report]", "--case", "oracle", "--json", "-v",
               "--exec-mode", "incremental", "--jobs", str(args.jobs), "--machine-jobs", str(args.jobs)]
        if arm == "anneal-off":
            env["ANNEAL_RUSTC_CACHE"] = "0"
        if arm == "anneal-reuse":
            build = 'cargo_workspace(name="ws", vendor_proc_macro_inputs=[], reuse_test_dependencies=True)\n'
            cmd += ["--incremental-tests", "true", "--reuse-vendor", "true"]
        if not env.get("ANNEAL_TOOLCHAIN_MANIFEST"):
            cmd.append("--host-toolchains")
    return env, cmd, build, cache, server


def run_trial(arm: str, trial: int, args, base_env: dict, scratch: Path, cargo_home: Path, emit):
    home = scratch / f"t{trial}-{arm}"
    repo = home / "repo.git"
    home.mkdir()
    run(["git", "init", "--bare", "--quiet", str(repo)], home, base_env)
    env, cmd, build, cache, server = arm_setup(arm, args, base_env, home, cargo_home)
    try:
        for step, tree_name, revision, no_assert, precise in STEPS:
            tree = home / tree_name
            token = f"tok{revision}{'n' if no_assert else ''}{'p' if precise else ''}t{trial}"
            name = "echo" if step in ("clone", "negative") else tree_name
            write_tree(repo, tree, base_env, name=name, revision=revision, token=token, no_assert=no_assert,
                       precise=precise, build=build, wrong=step == "negative")
            # Cargo defaults to <worktree>/target. Exporting CARGO_TARGET_DIR instead would
            # put a per-worktree CARGO_* variable into every sccache key.
            run_env = dict(env, CARGO_TARGET_DIR=str(tree / "target")) if args.export_target_dir else env
            if server:
                server.zero()
            cpu_server = daemon_cpu_s(server.pid if server else None)
            before = resource.getrusage(resource.RUSAGE_CHILDREN)
            started = time.monotonic()
            res = run(cmd, tree, run_env, check=False)
            wall = time.monotonic() - started
            after = resource.getrusage(resource.RUSAGE_CHILDREN)
            row = {"arm": arm, "trial": trial, "step": step, "worktree": tree_name, "wall_s": round(wall, 3),
                   "cpu_s": round(after.ru_utime - before.ru_utime + after.ru_stime - before.ru_stime, 3),
                   "loadavg_1m": round(os.getloadavg()[0], 1)}
            row.update(verify(arm, res, fail=step == "negative", token=token))
            if server:
                row["server_cpu_s"] = round(daemon_cpu_s(server.pid) - cpu_server, 3)
                row["cpu_s"] = round(row["cpu_s"] + row["server_cpu_s"], 3)
                row["sccache"] = server.stats()
            row["worktree_kib"] = du_kib(tree)
            row["cache_kib"] = du_kib(cache) if cache else 0
            row["scratch_kib"] = du_kib(scratch)
            emit(row)
            if row["scratch_kib"] > DISK_LIMIT_KIB:
                raise RuntimeError(f"scratch exceeds {DISK_LIMIT_KIB} KiB")
            for done in RELEASE_AFTER.get(step, []):
                run(["git", "worktree", "remove", "--force", str(home / done)], repo, base_env, check=False)
                shutil.rmtree(home / done, ignore_errors=True)
    finally:
        if server:
            server.stop()
        shutil.rmtree(home, ignore_errors=True)


def summarize(paths: list[Path]) -> None:
    """Print per-arm, per-step medians of CPU, wall and work counters."""
    order, groups = [s[0] for s in STEPS], {}
    for path in paths:
        for line in path.read_text().splitlines():
            row = json.loads(line)
            if not row.get("kind") and row.get("step") in order:  # skip meta and side-probe rows
                groups.setdefault((row["arm"], row["step"]), []).append(row)
    print("arm\tstep\tn\tcpu_s\twall_s\twork")
    for (arm, step), rows in sorted(groups.items(), key=lambda kv: (kv[0][0], order.index(kv[0][1]))):
        med = lambda k: round(sorted(r[k] for r in rows)[len(rows) // 2], 2)
        sc = rows[0].get("sccache")
        work = (f"anneal {rows[0]['hits']}/{rows[0]['misses']}/{rows[0]['stores']} hit/miss/store"
                if "hits" in rows[0] else f"cargo {rows[0]['cargo_units']} units"
                + (f", sccache {sc['hits']}/{sc['misses']}/{sc['not_cacheable']} hit/miss/ineligible" if sc else ""))
        print(f"{arm}\t{step}\t{len(rows)}\t{med('cpu_s')}\t{med('wall_s')}\t{work}")


def main(argv=None):
    argv = sys.argv[1:] if argv is None else argv
    if argv[:1] == ["summarize"]:
        return summarize([Path(p) for p in argv[1:]])
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--anneal", type=Path, required=True, help="anneal binary with sibling wrapper")
    parser.add_argument("--sccache", type=Path, help="pinned sccache binary")
    parser.add_argument("--scratch", type=Path, required=True)
    parser.add_argument("--arms", default=",".join(ARMS))
    parser.add_argument("--trials", type=int, default=3)
    parser.add_argument("--first-trial", type=int, default=1)
    parser.add_argument("--jobs", type=int, default=2)
    parser.add_argument("--export-target-dir", action="store_true", help="set CARGO_TARGET_DIR per worktree")
    parser.add_argument("--cargo-cache", type=Path, default=Path.home() / ".cargo")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args(argv)
    arms = [a for a in args.arms.split(",") if a]
    if any(a not in ARMS for a in arms) or (any(a.startswith("sccache") for a in arms) and not args.sccache):
        parser.error(f"arms must be a subset of {ARMS}; sccache needs --sccache")
    args.anneal = args.anneal.resolve()
    if not args.anneal.with_name("anneal-rustc-wrapper").is_file():
        parser.error("anneal needs a sibling anneal-rustc-wrapper")
    scratch = args.scratch.resolve() / "run"
    shutil.rmtree(scratch, ignore_errors=True)
    scratch.mkdir(parents=True)
    base_env = EDITS["clean_env"]()
    cargo_home = scratch / "cargo-home"
    seed = EDITS["seed_cargo_home"](FIXTURE / "Cargo.lock", args.cargo_cache.resolve(), cargo_home)
    if not seed["cargo_offline_ready"]:
        raise SystemExit(f"cannot seed an offline Cargo home: {seed}")
    run(["cargo", "fetch", "--offline", "--locked", "--manifest-path", str(FIXTURE / "Cargo.toml")],
        scratch, dict(base_env, CARGO_HOME=str(cargo_home), CARGO_TARGET_DIR=str(scratch / "fetch-target")))
    meta = {"kind": "meta", "anneal_sha256": hashlib.sha256(args.anneal.read_bytes()).hexdigest(),
            "wrapper_sha256": hashlib.sha256(args.anneal.with_name("anneal-rustc-wrapper").read_bytes()).hexdigest(),
            "sccache": run([str(args.sccache), "--version"], ROOT, base_env).stdout.strip() if args.sccache else None,
            "rustc": run(["rustc", "-V"], ROOT, base_env).stdout.strip(), "jobs": args.jobs,
            "export_target_dir": args.export_target_dir,
            "host": os.uname().machine, "platform": sys.platform, "cpus": os.cpu_count()}
    args.output.parent.mkdir(parents=True, exist_ok=True)
    with args.output.open("a") as out:
        def emit(row):
            out.write(json.dumps(row) + "\n")
            out.flush()
            print(json.dumps({k: row.get(k) for k in ("arm", "trial", "step", "wall_s", "cpu_s", "hits",
                                                      "misses", "cargo_units", "sccache")}), flush=True)
        emit(meta)
        try:
            for trial in range(args.first_trial, args.first_trial + args.trials):
                shift = trial % len(arms)
                for arm in arms[shift:] + arms[:shift]:  # rotate arm order between trials
                    run_trial(arm, trial, args, base_env, scratch, cargo_home, emit)
        finally:
            shutil.rmtree(scratch, ignore_errors=True)


if __name__ == "__main__":
    main()
