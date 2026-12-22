#!/usr/bin/env python3
"""Bounded sustained real-Cargo multi-workspace reliability study for Anneal.

Exercises up to 3 concurrent small offline 3-crate Cargo workspaces sharing one
isolated disposable store under a hard 750 MiB scratch cap. Covers:

1. Sustained multi-workspace real-Cargo interruption (SIGKILL/SIGTERM) and
   immediate restart with incremental edits, selected test checkpoints,
   automatic GC contention, and periodic explicit/auto GC.
2. Independent cold oracle comparison (native `cargo run`/`cargo test` with
   `--offline --locked` plus fresh-store hermetic `anneal`).
3. Cross-workspace GC evicting shared CAS blobs while another workspace holds
   live local warm baselines.
4. Cache integrity probes: corrupt CAS output blob rebuild healing, corrupt
   CAS blob + GC wedge regression (manual and automatic), corrupt snapshot
   manifest blob + GC regression, corrupt action cache entry, torn warm
   commit record + warm tree tampering, and quarantine durability across GC.
5. Stale records & debris recovery: corrupt/quarantined leftover active action
   entries, aged vs fresh action/CAS staging files with symlink sentinels,
   empty abandoned tree staging dirs, dormant claims, and read-only (0555)
   orphaned sandbox directories.

Safety:
- All writes and removals stay inside one fresh mkdtemp root under --parent
  (default: target/next/reliability).
- Hard caps: scratch_cap <= 750 MiB, concurrency <= 3 workspaces.
- Signals target only child process groups spawned by this harness.
- Inherited ANNEAL_* store/budget/retention/remote/test env vars are stripped.
- Local-only test; produces sanitized JSON with no physical-host claims.
"""

from __future__ import annotations

import argparse
import fcntl
import hashlib
import json
import os
import platform
import random
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from dataclasses import asdict, dataclass, field
from pathlib import Path

MIB = 1 << 20
KIB = 1 << 10
HARD_SCRATCH_CAP = 750 * MIB
MAX_CONCURRENT_WORKSPACES = 3
CMD_TIMEOUT = 120
DAY = 86_400
SCHEMA = "anneal-next-reliability-v1"

PROFILES = {
    "quick": dict(
        rounds=2,
        concurrency=3,
        gc_every=1,
        gc_budget=2 * MIB,
        scratch_cap=512 * MIB,
    ),
    "standard": dict(
        rounds=6,
        concurrency=3,
        gc_every=2,
        gc_budget=2 * MIB,
        scratch_cap=750 * MIB,
    ),
}

STRIP_ENV = {
    "ANNEAL_AUTO_GC_MAX_AGE_DAYS",
    "ANNEAL_AUTO_GC_MAX_BYTES",
    "ANNEAL_AUTO_GC_TEST_MAX_BYTES",
    "ANNEAL_AUTO_GC_WARM_MAX_AGE_DAYS",
    "ANNEAL_CRASH_AFTER",
    "ANNEAL_EXECUTION_POLICY",
    "ANNEAL_INCREMENTAL_TESTS",
    "ANNEAL_JOBS",
    "ANNEAL_MACHINE_JOBS",
    "ANNEAL_PERFORMANCE_PROFILE",
    "ANNEAL_REMOTE_CACHE",
    "ANNEAL_REMOTE_CACHE_NAMESPACE",
    "ANNEAL_REMOTE_CACHE_READ_ONLY",
    "ANNEAL_REUSE_VENDOR",
    "ANNEAL_RUSTC_CACHE",
    "ANNEAL_RUSTC_WRAPPER",
    "ANNEAL_SEED_TEST_TARGET",
    "ANNEAL_SHARED_TEST_ARTIFACTS",
    "ANNEAL_STORE_DIR",
    "ANNEAL_VERIFY_MACRO_INPUTS",
    "ANNEAL_WARM_TESTS",
}

GC_RE = re.compile(
    r"removed (\d+) action\(s\), (\d+) snapshot\(s\), (\d+) warm tree\(s\), (\d+) blob\(s\)"
)
DRY_GC_RE = re.compile(
    r"would remove (\d+) action\(s\), (\d+) snapshot\(s\), (\d+) warm tree\(s\), (\d+) blob\(s\)"
)
STAGING_RE = re.compile(r"(?:would remove|removed) (\d+) abandoned staging file\(s\)")
TEMP_NAME = re.compile(r"(^\.?tmp|\.tmp$|\.partial$|\.part$|^\.anneal-tmp)", re.IGNORECASE)


class StudyError(Exception):
    pass


# ---------------------------------------------------------------- pure helpers


def resolve_config(mode: str, overrides: dict) -> dict:
    if mode not in PROFILES:
        raise ValueError(f"unknown mode {mode!r}")
    cfg = dict(PROFILES[mode])
    cfg.update({k: v for k, v in overrides.items() if v is not None})
    if not 0 < cfg["scratch_cap"] <= HARD_SCRATCH_CAP:
        raise ValueError(
            f"scratch_cap must be in (0, {HARD_SCRATCH_CAP}], got {cfg['scratch_cap']}"
        )
    if not 1 <= cfg["concurrency"] <= MAX_CONCURRENT_WORKSPACES:
        raise ValueError(
            f"concurrency must be in [1, {MAX_CONCURRENT_WORKSPACES}], got {cfg['concurrency']}"
        )
    if cfg["rounds"] < 1:
        raise ValueError("rounds must be >= 1")
    if cfg["gc_budget"] < 1:
        raise ValueError("gc_budget must be positive")
    return cfg


def parse_size(text: str) -> int:
    m = re.fullmatch(r"\s*(\d+)\s*([KMG]i?B?)?\s*", text, re.IGNORECASE)
    if not m:
        raise argparse.ArgumentTypeError(f"bad size {text!r}")
    unit = (m.group(2) or "").upper()[:1]
    return int(m.group(1)) * {"": 1, "K": KIB, "M": MIB, "G": 1 << 30}[unit]


def round_plan(seed: int, rnd: int) -> dict:
    rng = random.Random(f"anneal-next-reliability:{seed}:{rnd}")
    sig = "SIGKILL" if rnd % 2 == 0 else "SIGTERM"
    kill_scope = "group" if (rnd // 2) % 2 == 0 else "cli"
    return {
        "round": rnd,
        "seed_a": rng.randrange(10, 50_000),
        "seed_b": rng.randrange(50_001, 100_000),
        "seed_c": rng.randrange(100_001, 150_000),
        "tag_a": f"r{rnd}a_{rng.randrange(1000, 9999)}",
        "tag_b": f"r{rnd}b_{rng.randrange(1000, 9999)}",
        "tag_c": f"r{rnd}c_{rng.randrange(1000, 9999)}",
        "edit_target": "corelib" if rnd % 2 == 0 else "appbin",
        "signal": sig,
        "kill_scope": kill_scope if sig == "SIGKILL" else "cli",
        "kill_delay_s": round(rng.uniform(0.08, 0.25), 2),
    }


def expected_oracle_output(seed_val: int, tag: str, multiplier: int = 31) -> str:
    """Pure-Python independent arithmetic reference matching crates/appbin."""
    mask = (1 << 64) - 1
    acc = 0
    for i in range(1, 9):
        val = ((i * multiplier) + seed_val) & mask
        acc = ((acc * 131) ^ val) & mask
    return f"TAG={tag}\nSEED={seed_val}\nACC={acc}\n"


def parse_gc_counts(text: str, dry_run: bool = False) -> dict | None:
    pat = DRY_GC_RE if dry_run else GC_RE
    m = pat.search(text)
    if not m:
        return None
    out = dict(zip(("actions", "snapshots", "warm_trees", "blobs"), map(int, m.groups())))
    sm = STAGING_RE.search(text)
    out["staging"] = int(sm.group(1)) if sm else 0
    return out


def expected_signal_codes(sig: str) -> set[int]:
    return {-9} if sig == "SIGKILL" else {130, 143, -15}


def sanitize(obj, root: str, extra: dict[str, str] | None = None):
    subs = [(root, "<root>")]
    home = os.path.expanduser("~")
    for k, v in (extra or {}).items():
        subs.append((k, v))
    if home and home != "/":
        subs.append((home, "~"))
    user = os.environ.get("USER") or ""
    if isinstance(obj, dict):
        return {k: sanitize(v, root, extra) for k, v in obj.items()}
    if isinstance(obj, list):
        return [sanitize(v, root, extra) for v in obj]
    if isinstance(obj, str):
        for a, b in subs:
            if a:
                obj = obj.replace(a, b)
        if len(user) >= 3:
            obj = obj.replace(user, "<user>")
        return obj
    return obj


def logical_bytes(path: Path, subdirs=("objects", "actions", "snapshots")) -> int:
    """Logical bytes of evictable cache state (excluding durable quarantine/evidence/locks)."""
    total = 0
    for sub in subdirs:
        base = path / sub
        if not base.is_dir():
            continue
        for dirpath, dirs, files in os.walk(base):
            if Path(dirpath) == path / "actions":
                dirs[:] = [d for d in dirs if len(d) == 2]
            for f in files:
                try:
                    total += os.lstat(os.path.join(dirpath, f)).st_size
                except OSError:
                    pass
    return total


def disk_bytes(path: Path) -> int:
    total = 0
    for dirpath, dirs, files in os.walk(path):
        for name in files + dirs:
            try:
                total += os.lstat(os.path.join(dirpath, name)).st_blocks * 512
            except OSError:
                pass
    return total


def is_locked(path: Path) -> bool:
    try:
        fd = os.open(path, os.O_RDONLY)
    except OSError:
        return False
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        return True
    except OSError:
        return False
    else:
        fcntl.flock(fd, fcntl.LOCK_UN)
        return False
    finally:
        os.close(fd)


def group_alive(pgid: int) -> bool:
    try:
        os.killpg(pgid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def scan_debris(store: Path, workspaces: list[Path]) -> dict:
    claims_dir = store / "claims"
    claims = [p for p in claims_dir.iterdir() if p.is_file()] if claims_dir.is_dir() else []
    temps = []
    for dirpath, dirs, files in os.walk(store):
        for name in files + dirs:
            if TEMP_NAME.search(name):
                temps.append(os.path.relpath(os.path.join(dirpath, name), store))
    sandboxes = 0
    cargo_writers_locked = 0
    for ws in workspaces:
        sb = ws / ".anneal" / "local" / "sandboxes"
        if sb.is_dir():
            sandboxes += sum(1 for _ in sb.iterdir())
        cw = ws / ".anneal" / "local" / "cargo-writers"
        if cw.is_file() and is_locked(cw):
            cargo_writers_locked += 1
    return {
        "claim_files": len(claims),
        "locked_claims": sum(1 for p in claims if is_locked(p)),
        "temp_entries": len(temps),
        "temp_examples": sorted(temps)[:8],
        "sandboxes": sandboxes,
        "cargo_writers_locked": cargo_writers_locked,
    }


def binary_info(path: Path) -> dict:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return {"sha256_prefix": h.hexdigest()[:16], "size": path.stat().st_size}


def chmod_tree_writable(path: Path) -> None:
    if not path.exists():
        return
    for dirpath, dirs, _ in os.walk(path):
        try:
            st = os.lstat(dirpath)
            if not os.path.islink(dirpath):
                os.chmod(dirpath, st.st_mode | 0o700)
        except OSError:
            pass
        for d in dirs:
            full = os.path.join(dirpath, d)
            try:
                if not os.path.islink(full):
                    st = os.lstat(full)
                    os.chmod(full, st.st_mode | 0o700)
            except OSError:
                pass


# ---------------------------------------------------------------- Cargo fixture


def write_cargo_workspace(
    ws: Path,
    seed_val: int,
    tag: str,
    lockfile_text: str | None = None,
    multiplier: int = 31,
) -> None:
    """Write an offline 3-crate Cargo workspace (corelib -> fmtlib -> appbin)."""
    (ws / "crates" / "corelib" / "src").mkdir(parents=True, exist_ok=True)
    (ws / "crates" / "fmtlib" / "src").mkdir(parents=True, exist_ok=True)
    (ws / "crates" / "appbin" / "src").mkdir(parents=True, exist_ok=True)

    (ws / "Cargo.toml").write_text(
        '[workspace]\nmembers = ["crates/corelib", "crates/fmtlib", "crates/appbin"]\nresolver = "2"\n'
    )
    (ws / "BUILD").write_text('cargo_workspace(name = "ws")\n')

    (ws / "crates" / "corelib" / "Cargo.toml").write_text(
        '[package]\nname = "corelib"\nversion = "0.1.0"\nedition = "2021"\n'
    )
    (ws / "crates" / "corelib" / "src" / "lib.rs").write_text(
        f"pub const SEED: u64 = {seed_val};\n"
        f"pub const MULT: u64 = {multiplier};\n"
        "pub fn step(i: u64) -> u64 {\n"
        "    i.wrapping_mul(MULT).wrapping_add(SEED)\n"
        "}\n"
        "pub fn fold_eight() -> u64 {\n"
        "    let mut acc: u64 = 0;\n"
        "    for i in 1..=8 {\n"
        "        acc = acc.wrapping_mul(131) ^ step(i);\n"
        "    }\n"
        "    acc\n"
        "}\n"
        "#[cfg(test)]\n"
        "mod tests {\n"
        "    use super::*;\n"
        "    #[test]\n"
        "    fn ok_step() {\n"
        "        assert_eq!(step(1), MULT.wrapping_add(SEED));\n"
        "    }\n"
        "    #[test]\n"
        "    fn ok_fold() {\n"
        "        let mut acc: u64 = 0;\n"
        "        for i in 1..=8 { acc = acc.wrapping_mul(131) ^ step(i); }\n"
        "        assert_eq!(fold_eight(), acc);\n"
        "    }\n"
        "}\n"
    )

    (ws / "crates" / "fmtlib" / "Cargo.toml").write_text(
        '[package]\nname = "fmtlib"\nversion = "0.1.0"\nedition = "2021"\n'
        '[dependencies]\ncorelib = { path = "../corelib" }\n'
    )
    (ws / "crates" / "fmtlib" / "src" / "lib.rs").write_text(
        "pub fn render(tag: &str) -> String {\n"
        "    format!(\"TAG={}\\nSEED={}\\nACC={}\\n\", tag, corelib::SEED, corelib::fold_eight())\n"
        "}\n"
        "#[cfg(test)]\n"
        "mod tests {\n"
        "    #[test]\n"
        "    fn ok_render() {\n"
        "        let s = super::render(\"chk\");\n"
        "        assert!(s.starts_with(\"TAG=chk\\n\"));\n"
        "        assert!(s.contains(\"ACC=\"));\n"
        "    }\n"
        "}\n"
    )

    (ws / "crates" / "appbin" / "Cargo.toml").write_text(
        '[package]\nname = "appbin"\nversion = "0.1.0"\nedition = "2021"\n'
        '[dependencies]\ncorelib = { path = "../corelib" }\nfmtlib = { path = "../fmtlib" }\n'
    )
    (ws / "crates" / "appbin" / "src" / "main.rs").write_text(
        f'const TAG: &str = "{tag}";\n'
        "fn main() {\n"
        "    print!(\"{}\", fmtlib::render(TAG));\n"
        "}\n"
        "#[cfg(test)]\n"
        "mod tests {\n"
        "    #[test]\n"
        "    fn app_roundtrip() {\n"
        "        let out = fmtlib::render(super::TAG);\n"
        "        assert!(out.contains(&format!(\"SEED={}\", corelib::SEED)));\n"
        "    }\n"
        "}\n"
    )

    if lockfile_text is not None:
        (ws / "Cargo.lock").write_text(lockfile_text)
    elif not (ws / "Cargo.lock").is_file():
        subprocess.run(
            ["cargo", "generate-lockfile", "--offline"],
            cwd=ws,
            check=True,
            capture_output=True,
            text=True,
            timeout=60,
        )


def extract_appbin_stdout(raw: str) -> str:
    """Extract appbin's TAG/SEED/ACC payload from `anneal run` stdout."""
    lines = [
        ln
        for ln in raw.splitlines()
        if ln.startswith(("TAG=", "SEED=", "ACC="))
    ]
    return "\n".join(lines) + ("\n" if lines else "")


# ---------------------------------------------------------------- harness


@dataclass
class StudyReport:
    schema: str = SCHEMA
    ok: bool = False
    scope: str = "local-only disposable isolated stores under target/next/reliability; no physical-host claims"
    config: dict = field(default_factory=dict)
    environment: dict = field(default_factory=dict)
    sustained_rounds: list = field(default_factory=list)
    gc_passes: list = field(default_factory=list)
    growth: list = field(default_factory=list)
    scenarios: dict = field(default_factory=dict)
    final: dict = field(default_factory=dict)
    failures: list = field(default_factory=list)
    totals: dict = field(default_factory=dict)
    wall_s: float = 0.0


class ReliabilityStudy:
    def __init__(self, binary: Path, cfg: dict, seed: int, root: Path):
        self.binary = binary
        self.cfg = cfg
        self.seed = seed
        self.root = root
        self.store = root / "store"
        self.oracle_store = root / "oracle-store"
        self.ws_root = root / "ws"
        self.ws_root.mkdir(parents=True)
        self.live_ws: list[Path] = []
        self.processes: list[subprocess.Popen] = []
        self._proc_lock = threading.Lock()
        self._fail_lock = threading.Lock()
        self.report = StudyReport()
        self.peak_root = 0
        self.oracle_cache: dict[tuple[int, str], dict] = {}
        self._lockfile_text: str | None = None

        env = {k: v for k, v in os.environ.items() if k not in STRIP_ENV}
        tmp = root / "tmp"
        tmp.mkdir()
        env["TMPDIR"] = str(tmp)
        self.env = env

    # -- safety
    def _inside(self, path: Path) -> Path:
        rp = path.resolve()
        rr = self.root.resolve()
        if rp == rr or rr not in rp.parents:
            raise StudyError(f"refusing to touch path outside study root: {path}")
        return rp

    def remove(self, path: Path) -> None:
        self._inside(path)
        if path.exists():
            chmod_tree_writable(path)
            shutil.rmtree(path)
        if path in self.live_ws:
            self.live_ws.remove(path)

    def check_cap(self, where: str) -> int:
        used = disk_bytes(self.root)
        self.peak_root = max(self.peak_root, used)
        if used > self.cfg["scratch_cap"]:
            raise StudyError(
                f"scratch cap exceeded at {where}: {used} > {self.cfg['scratch_cap']}"
            )
        return used

    def fail(self, where: str, msg: str) -> None:
        with self._fail_lock:
            self.report.failures.append({"where": where, "message": msg})

    def ensure_lockfile(self) -> str:
        if self._lockfile_text is None:
            tpl = self.root / "lock-template"
            write_cargo_workspace(tpl, 1, "tpl")
            self._lockfile_text = (tpl / "Cargo.lock").read_text()
            self.remove(tpl)
        return self._lockfile_text

    def new_ws(self, name: str) -> Path:
        ws = self.ws_root / name
        self._inside(ws)
        ws.mkdir(parents=True)
        self.live_ws.append(ws)
        return ws

    # -- CLI execution
    def cmd(self, ws: Path, *args: str, store: Path | None = None) -> list[str]:
        return [
            str(self.binary),
            *args,
            "--workspace-root",
            str(ws),
            "--store-dir",
            str(store or self.store),
        ]

    def run(
        self,
        ws: Path,
        *args: str,
        store: Path | None = None,
        env: dict | None = None,
        check: bool = True,
    ) -> subprocess.CompletedProcess:
        proc = subprocess.run(
            self.cmd(ws, *args, store=store),
            env=env or self.env,
            text=True,
            capture_output=True,
            timeout=CMD_TIMEOUT,
            check=False,
        )
        if check and proc.returncode != 0:
            raise StudyError(
                f"{' '.join(args)} failed ({proc.returncode}): "
                f"{proc.stdout[-600:]}{proc.stderr[-600:]}"
            )
        return proc

    def build_json(
        self,
        ws: Path,
        target: str,
        *extra: str,
        store: Path | None = None,
        env: dict | None = None,
    ) -> dict:
        proc = self.run(ws, "build", target, "--json", *extra, store=store, env=env, check=False)
        try:
            rep = json.loads(proc.stdout)
        except json.JSONDecodeError:
            raise StudyError(
                f"build {target} gave no JSON ({proc.returncode}): {proc.stderr[-800:]}"
            )
        if not rep.get("ok"):
            raise StudyError(
                f"build {target} failed ({proc.returncode}): {json.dumps(rep)[:1600]}"
            )
        return rep

    def run_appbin(
        self,
        ws: Path,
        *extra: str,
        store: Path | None = None,
        env: dict | None = None,
    ) -> str:
        proc = self.run(
            ws, "run", "//:ws", "--bin", "appbin", *extra, store=store, env=env, check=True
        )
        return extract_appbin_stdout(proc.stdout)

    def spawn(
        self, ws: Path, *args: str, store: Path | None = None, env: dict | None = None
    ) -> subprocess.Popen:
        proc = subprocess.Popen(
            self.cmd(ws, *args, store=store),
            env=env or self.env,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            start_new_session=True,
        )
        with self._proc_lock:
            self.processes.append(proc)
        return proc

    def interrupt(self, proc: subprocess.Popen, sig: str, scope: str = "group") -> dict:
        t0 = time.monotonic()
        if sig == "SIGKILL":
            if scope == "group":
                os.killpg(proc.pid, signal.SIGKILL)
            else:
                os.kill(proc.pid, signal.SIGKILL)
        else:
            os.kill(proc.pid, signal.SIGTERM)
        try:
            proc.communicate(timeout=20)
            forced = False
        except subprocess.TimeoutExpired:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            proc.communicate(timeout=10)
            forced = True
        deadline = time.monotonic() + 8.0
        while group_alive(proc.pid) and time.monotonic() < deadline:
            time.sleep(0.05)
        survivors = group_alive(proc.pid)
        if survivors:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        return {
            "signal": sig,
            "scope": scope,
            "exit": proc.returncode,
            "exit_s": round(time.monotonic() - t0, 3),
            "expected_exit": proc.returncode in expected_signal_codes(sig),
            "forced": forced,
            "group_survivors": survivors,
        }

    # -- independent cold oracle
    def cold_oracle(self, seed_val: int, tag: str, also_hermetic_anneal: bool = False) -> dict:
        key = (seed_val, tag)
        if key in self.oracle_cache and (
            not also_hermetic_anneal or "hermetic_stdout" in self.oracle_cache[key]
        ):
            return self.oracle_cache[key]

        ws = self.root / f"oracle_{seed_val}_{tag}"
        if ws.exists():
            self.remove(ws)
        ws.mkdir(parents=True)
        try:
            write_cargo_workspace(ws, seed_val, tag, self.ensure_lockfile())
            target_dir = ws / "native-target"
            cenv = dict(self.env)
            cenv["CARGO_TARGET_DIR"] = str(target_dir)
            r_run = subprocess.run(
                ["cargo", "run", "--offline", "--locked", "--quiet", "--bin", "appbin"],
                cwd=ws,
                env=cenv,
                text=True,
                capture_output=True,
                timeout=CMD_TIMEOUT,
                check=False,
            )
            r_test = subprocess.run(
                ["cargo", "test", "--offline", "--locked", "--quiet"],
                cwd=ws,
                env=cenv,
                text=True,
                capture_output=True,
                timeout=CMD_TIMEOUT,
                check=False,
            )
            py_ref = expected_oracle_output(seed_val, tag)
            rec = {
                "native_run_ok": r_run.returncode == 0,
                "native_stdout": r_run.stdout,
                "native_test_ok": r_test.returncode == 0,
                "matches_py_ref": r_run.stdout == py_ref,
            }
            if not (rec["native_run_ok"] and rec["native_test_ok"] and rec["matches_py_ref"]):
                raise StudyError(
                    f"cold native cargo oracle mismatch for {key}: {rec} stderr={r_run.stderr[-300:]}"
                )
            if also_hermetic_anneal:
                ostore = self.root / f"ostore_{seed_val}_{tag}"
                try:
                    hout = self.run_appbin(ws, "--exec-mode", "hermetic", store=ostore)
                    rec["hermetic_stdout"] = hout
                    rec["hermetic_matches_native"] = hout == r_run.stdout
                    if not rec["hermetic_matches_native"]:
                        raise StudyError(
                            f"cold hermetic anneal disagreed with native cargo: {hout!r} vs {r_run.stdout!r}"
                        )
                finally:
                    if ostore.exists():
                        self.remove(ostore)
            self.oracle_cache[key] = rec
            return rec
        finally:
            if ws.exists():
                self.remove(ws)

    def age_store(self, store: Path, seconds: int) -> int:
        when = time.time() - seconds
        n = 0
        for sub in ("actions", "snapshots", "objects"):
            base = store / sub
            if not base.is_dir():
                continue
            for dirpath, _, files in os.walk(base):
                for f in files:
                    p = Path(dirpath) / f
                    self._inside(p)
                    if not p.is_symlink():
                        os.utime(p, (when, when), follow_symlinks=False)
                        n += 1
        stamp = store / ".last-auto-gc"
        if stamp.exists():
            os.utime(stamp, (when, when))
        return n

    # ---------------------------------------------------------------- Phase 1: sustained multi-workspace
    def run_sustained_round(self, rnd: int) -> dict:
        plan = round_plan(self.seed, rnd)
        oracle_a = self.cold_oracle(plan["seed_a"], plan["tag_a"], also_hermetic_anneal=(rnd == 0))
        oracle_b = self.cold_oracle(plan["seed_b"], plan["tag_b"])
        oracle_c = self.cold_oracle(plan["seed_c"], plan["tag_c"])
        lockfile = self.ensure_lockfile()

        ws_a = self.new_ws(f"r{rnd:02d}_a")
        ws_b = self.new_ws(f"r{rnd:02d}_b")
        ws_c = self.new_ws(f"r{rnd:02d}_c")
        write_cargo_workspace(ws_a, plan["seed_a"], plan["tag_a"], lockfile)
        write_cargo_workspace(ws_b, plan["seed_b"], plan["tag_b"], lockfile)
        write_cargo_workspace(ws_c, plan["seed_c"], plan["tag_c"], lockfile)

        budget = ("--machine-jobs", "2", "--jobs", "1")
        started_b = threading.Event()
        results: dict[str, dict] = {}
        errors: list[tuple[str, str]] = []

        def worker_a() -> None:
            """Warm incremental build -> oracle check -> edit -> incremental rebuild -> test checkpoint."""
            try:
                t0 = time.monotonic()
                b1 = self.build_json(ws_a, "//:ws", "--incremental", "//:ws", *budget)
                out1 = self.run_appbin(ws_a, "--incremental", "//:ws", *budget)
                ok1 = out1 == oracle_a["native_stdout"]
                # Edit to revision B (either corelib or appbin)
                if plan["edit_target"] == "corelib":
                    write_cargo_workspace(ws_a, plan["seed_b"], plan["tag_a"], lockfile)
                    oracle_edit = self.cold_oracle(plan["seed_b"], plan["tag_a"])
                else:
                    write_cargo_workspace(ws_a, plan["seed_a"], plan["tag_b"], lockfile)
                    oracle_edit = self.cold_oracle(plan["seed_a"], plan["tag_b"])
                b2 = self.build_json(ws_a, "//:ws", "--incremental", "//:ws", *budget)
                out2 = self.run_appbin(ws_a, "--incremental", "//:ws", *budget)
                ok2 = out2 == oracle_edit["native_stdout"]
                tr = self.run(
                    ws_a,
                    "test",
                    "//:ws[test:unit:corelib]",
                    "--incremental-tests",
                    "true",
                    "--json",
                    *budget,
                    check=False,
                )
                test_ok = False
                if tr.returncode == 0:
                    try:
                        test_ok = bool(json.loads(tr.stdout).get("ok"))
                    except json.JSONDecodeError:
                        test_ok = False
                warm_dirs = len(list((ws_a / ".anneal" / "local" / "warm").iterdir()))
                results["ws_a"] = {
                    "wall_s": round(time.monotonic() - t0, 3),
                    "initial_summary": b1["summary"],
                    "edit_target": plan["edit_target"],
                    "edit_summary": b2["summary"],
                    "oracle_initial_ok": ok1,
                    "oracle_edit_ok": ok2,
                    "selected_test_ok": test_ok,
                    "warm_dirs": warm_dirs,
                }
                if not (ok1 and ok2 and test_ok):
                    errors.append((f"round {rnd} ws_a", json.dumps(results["ws_a"])))
            except Exception as e:
                errors.append((f"round {rnd} ws_a", str(e)))

        def worker_b() -> None:
            """Mid-Cargo SIGKILL/SIGTERM interruption + immediate restart & oracle verification."""
            try:
                t0 = time.monotonic()
                proc = self.spawn(ws_b, "build", "//:ws", "--incremental", "//:ws", "--json", *budget)
                started_b.set()
                # Wait until Cargo/sandbox actually starts (up to 6s) then add seeded mid-compile offset
                sb = ws_b / ".anneal" / "local" / "sandboxes"
                cw = ws_b / ".anneal" / "local" / "cargo-writers"
                deadline = time.monotonic() + 6.0
                saw_active = False
                while time.monotonic() < deadline and proc.poll() is None:
                    if (cw.is_file() and is_locked(cw)) or (sb.is_dir() and any(sb.iterdir())):
                        saw_active = True
                        time.sleep(plan["kill_delay_s"])
                        break
                    time.sleep(0.015)
                if proc.poll() is None:
                    intr = self.interrupt(proc, plan["signal"], scope=plan["kill_scope"])
                    intr["saw_active_cargo"] = saw_active
                    intr["missed"] = False
                else:
                    proc.communicate(timeout=CMD_TIMEOUT)
                    intr = {
                        "signal": plan["signal"],
                        "scope": plan["kill_scope"],
                        "missed": True,
                        "exit": proc.returncode,
                    }
                writer_after = is_locked(cw)
                debris_after_kill = scan_debris(self.store, [ws_b])
                # Immediate first-attempt recovery on the same workspace!
                t_rcv = time.monotonic()
                rcv = self.build_json(ws_b, "//:ws", "--incremental", "//:ws", *budget)
                rcv_s = round(time.monotonic() - t_rcv, 3)
                out_rcv = self.run_appbin(ws_b, "--incremental", "//:ws", *budget)
                oracle_ok = out_rcv == oracle_b["native_stdout"]
                # Verify same-workspace warm hit after recovery
                warm2 = self.build_json(ws_b, "//:ws", "--incremental", "//:ws", *budget)
                out_warm2 = self.run_appbin(ws_b, "--incremental", "//:ws", *budget)
                warm2_ok = out_warm2 == oracle_b["native_stdout"]
                debris_after_rcv = scan_debris(self.store, [ws_b])
                results["ws_b"] = {
                    "wall_s": round(time.monotonic() - t0, 3),
                    "interrupt": intr,
                    "writer_locked_after_kill": writer_after,
                    "debris_after_kill": debris_after_kill,
                    "recovery_s": rcv_s,
                    "recovery_summary": rcv["summary"],
                    "recovery_oracle_ok": oracle_ok,
                    "warm_after_recovery_summary": warm2["summary"],
                    "warm_after_recovery_ok": warm2_ok,
                    "debris_after_recovery": debris_after_rcv,
                }
                if not intr.get("missed"):
                    if not intr["expected_exit"] or intr["forced"] or intr["group_survivors"]:
                        errors.append((f"round {rnd} ws_b interrupt", json.dumps(intr)))
                if not (oracle_ok and warm2_ok):
                    errors.append((f"round {rnd} ws_b recovery", json.dumps(results["ws_b"])))
            except Exception as e:
                errors.append((f"round {rnd} ws_b", str(e)))

        def worker_c() -> None:
            """Concurrent peer workspace test + auto-GC contention probe while peers run."""
            try:
                started_b.wait(timeout=10.0)
                t0 = time.monotonic()
                cenv = dict(self.env)
                # Request auto-GC while ws_a/ws_b hold shared store lock: must never block/fail.
                cenv["ANNEAL_AUTO_GC_MAX_BYTES"] = str(self.cfg["gc_budget"])
                cenv["ANNEAL_AUTO_GC_WARM_MAX_AGE_DAYS"] = "7"
                cenv["ANNEAL_AUTO_GC_TEST_MAX_BYTES"] = str(16 * MIB)
                tr = self.run(ws_c, "test", "//:ws", "--json", *budget, env=cenv, check=False)
                test_json = json.loads(tr.stdout) if tr.stdout.strip().startswith("{") else {}
                out_c = self.run_appbin(ws_c, *budget)
                ok_c = bool(test_json.get("ok")) and out_c == oracle_c["native_stdout"]
                results["ws_c"] = {
                    "wall_s": round(time.monotonic() - t0, 3),
                    "test_ok": bool(test_json.get("ok")),
                    "test_summary": test_json.get("summary"),
                    "oracle_ok": out_c == oracle_c["native_stdout"],
                }
                if not ok_c:
                    errors.append(
                        (f"round {rnd} ws_c", f"rc={tr.returncode} res={results['ws_c']} err={tr.stderr[-300:]}")
                    )
            except Exception as e:
                errors.append((f"round {rnd} ws_c", str(e)))

        workers = [worker_a, worker_b, worker_c][: self.cfg["concurrency"]]
        with ThreadPoolExecutor(max_workers=len(workers)) as pool:
            futs = [pool.submit(fn) for fn in workers]
            for f in futs:
                f.result()

        for where, msg in errors:
            self.fail(where, msg)

        debris_idle = scan_debris(self.store, [ws_a, ws_b, ws_c])
        if debris_idle["locked_claims"] or debris_idle["cargo_writers_locked"]:
            self.fail(f"round {rnd} idle debris", json.dumps(debris_idle))

        # Test-checkpoint budget + warm age retention on ws_a before teardown
        if rnd % 2 == 0 and (ws_a / ".anneal" / "local" / "warm-meta").is_dir():
            warm_before = len(list((ws_a / ".anneal" / "local" / "warm").iterdir()))
            # Age warm-meta commit records by 3 days to exercise local warm retention
            for p in (ws_a / ".anneal" / "local" / "warm-meta").rglob("inputs"):
                os.utime(p, (time.time() - 3 * DAY, time.time() - 3 * DAY))
            wenv = dict(self.env)
            wenv["ANNEAL_AUTO_GC_WARM_MAX_AGE_DAYS"] = "1"
            wenv["ANNEAL_AUTO_GC_TEST_MAX_BYTES"] = "1"
            self.build_json(ws_a, "//:ws", "--incremental", "//:ws", *budget, env=wenv)
            warm_after = len(list((ws_a / ".anneal" / "local" / "warm").iterdir()))
            warm_stamp = (ws_a / ".anneal" / "local" / ".last-auto-warm-gc").is_file()
            results["local_warm_gc"] = {
                "warm_before": warm_before,
                "warm_after": warm_after,
                "warm_stamp_written": warm_stamp,
            }
            if not warm_stamp:
                self.fail(f"round {rnd} local warm gc", "missing .last-auto-warm-gc stamp")

        for ws in (ws_a, ws_b, ws_c):
            self.remove(ws)

        return {"round": rnd, "plan": plan, "results": results, "debris_idle": debris_idle}

    def run_periodic_gc(self, rnd: int) -> dict:
        budget = self.cfg["gc_budget"]
        ws = self.new_ws(f"gc_{rnd:02d}")
        write_cargo_workspace(ws, 9000 + rnd, f"gc{rnd}", self.ensure_lockfile())
        before = logical_bytes(self.store)
        try:
            if (rnd // self.cfg["gc_every"]) % 2 == 0:
                aged = self.age_store(self.store, 2 * DAY)
                env = dict(self.env)
                env["ANNEAL_AUTO_GC_MAX_BYTES"] = str(budget)
                t0 = time.monotonic()
                self.build_json(ws, "//:ws", env=env)
                out = self.run_appbin(ws)
                oracle = self.cold_oracle(9000 + rnd, f"gc{rnd}")
                after = logical_bytes(self.store)
                stamp = self.store / ".last-auto-gc"
                fresh_stamp = stamp.exists() and (time.time() - stamp.stat().st_mtime) < 600
                rec = {
                    "round": rnd,
                    "kind": "automatic",
                    "budget": budget,
                    "aged_files": aged,
                    "store_before": before,
                    "store_after": after,
                    "stamp_written": fresh_stamp,
                    "oracle_ok": out == oracle["native_stdout"],
                    "s": round(time.monotonic() - t0, 3),
                }
                if not (fresh_stamp and rec["oracle_ok"]):
                    self.fail(f"round {rnd} auto gc", json.dumps(rec))
                return rec
            else:
                dry = self.run(ws, "cache", "gc", "--dry-run", "--max-bytes", str(budget), check=False)
                t0 = time.monotonic()
                real = self.run(ws, "cache", "gc", "--max-bytes", str(budget), check=False)
                after = logical_bytes(self.store)
                dry_counts = parse_gc_counts(dry.stdout + dry.stderr, dry_run=True)
                real_counts = parse_gc_counts(real.stdout + real.stderr, dry_run=False)
                rec = {
                    "round": rnd,
                    "kind": "explicit",
                    "budget": budget,
                    "store_before": before,
                    "store_after": after,
                    "dry_rc": dry.returncode,
                    "real_rc": real.returncode,
                    "dry_counts": dry_counts,
                    "real_counts": real_counts,
                    "dry_matches_real": dry_counts == real_counts,
                    "within_budget": after <= budget + 16 * KIB,
                    "s": round(time.monotonic() - t0, 3),
                }
                if real.returncode != 0 or dry.returncode != 0 or not rec["within_budget"]:
                    self.fail(f"round {rnd} explicit gc", json.dumps(rec))
                return rec
        finally:
            self.remove(ws)

    # ---------------------------------------------------------------- Phase 2: cross-workspace GC vs warm baselines
    def scenario_cross_workspace_gc_warm(self) -> dict:
        store = self.root / "xws-store"
        ws_a = self.new_ws("xws_a")
        ws_b = self.new_ws("xws_b")
        lockfile = self.ensure_lockfile()
        try:
            write_cargo_workspace(ws_a, 1111, "xws1", lockfile)
            write_cargo_workspace(ws_b, 2222, "xws2", lockfile)
            self.build_json(ws_a, "//:ws", "--incremental", "//:ws", store=store)
            warm_before = len(list((ws_a / ".anneal" / "local" / "warm").iterdir()))
            # Workspace B wipes the shared store while Workspace A retains local warm state.
            gc = self.run(ws_b, "cache", "gc", "--max-bytes", "0", store=store, check=False)
            store_after_gc = logical_bytes(store)
            # Workspace A now edits appbin and rebuilds incrementally.
            write_cargo_workspace(ws_a, 1111, "xws1_edited", lockfile)
            oracle = self.cold_oracle(1111, "xws1_edited")
            b2 = self.build_json(ws_a, "//:ws", "--incremental", "//:ws", store=store)
            out2 = self.run_appbin(ws_a, "--incremental", "//:ws", store=store)
            ok = gc.returncode == 0 and store_after_gc == 0 and out2 == oracle["native_stdout"]
            rec = {
                "ok": ok,
                "ws_a_warm_dirs_before": warm_before,
                "ws_b_gc_rc": gc.returncode,
                "store_logical_after_ws_b_gc": store_after_gc,
                "ws_a_post_gc_summary": b2["summary"],
                "oracle_ok": out2 == oracle["native_stdout"],
            }
            if not ok:
                self.fail("scenario cross_workspace_gc_warm", json.dumps(rec))
            return rec
        finally:
            self.remove(ws_a)
            self.remove(ws_b)
            if store.exists():
                self.remove(store)

    # ---------------------------------------------------------------- Phase 3: integrity & corrupt-blob GC regression
    def _first_action_output_blob(self, store: Path) -> tuple[Path, Path, str] | None:
        actions_dir = store / "actions"
        if not actions_dir.is_dir():
            return None
        for shard in sorted(actions_dir.iterdir()):
            if not (shard.is_dir() and len(shard.name) == 2):
                continue
            for entry in sorted(shard.iterdir()):
                if not (entry.is_file() and len(entry.name) == 62):
                    continue
                txt = entry.read_text(errors="ignore")
                for line in txt.splitlines():
                    if line.startswith("out "):
                        parts = line.split()
                        if len(parts) == 3:
                            dig = parts[2]
                            bp = store / "objects" / dig[:2] / dig[2:]
                            if bp.is_file() and bp.stat().st_size > 0:
                                return entry, bp, dig
        return None

    def _target_output_blob(self, ws: Path, store: Path, suffix: str) -> tuple[Path, str] | None:
        proc = self.run(ws, "outputs", "//:ws", "--json", store=store)
        outs = json.loads(proc.stdout).get("outputs") or []
        for row in outs:
            if row.get("path", "").endswith(suffix):
                dig = row["digest"]
                bp = store / "objects" / dig[:2] / dig[2:]
                if bp.is_file():
                    return bp, dig
        return None

    def _corrupt_blob(self, path: Path, expected_hex: str) -> None:
        data = bytearray(path.read_bytes())
        if not data:
            data.append(0xFF)
        else:
            data[0] ^= 0xFF
        path.write_bytes(bytes(data))
        if hashlib.sha256(path.read_bytes()).hexdigest() == expected_hex:
            raise StudyError(f"failed to corrupt blob {path}")

    def scenario_integrity_and_corrupt_gc(self) -> dict:
        store = self.root / "int-store"
        ws = self.new_ws("int_ws")
        lockfile = self.ensure_lockfile()
        rec: dict = {}
        try:
            # 3a-det. Deterministic genrule CAS blob corruption -> first rebuild must miss, heal in-place & match
            det_store = self.root / "int-det-store"
            det_ws = self.new_ws("int_det_ws")
            (det_ws / "pkg").mkdir(parents=True, exist_ok=True)
            (det_ws / "pkg" / "BUILD").write_text(
                'genrule(\n'
                '    name = "gen",\n'
                '    srcs = ["in.txt"],\n'
                '    outs = ["out.txt"],\n'
                '    cmd = "tr a-z A-Z < $(SRCS) > $(OUTS)",\n'
                '    deterministic = True,\n'
                ')\n'
            )
            (det_ws / "pkg" / "in.txt").write_text("integrity-probe-payload\n")
            self.build_json(det_ws, "//pkg:gen", store=det_store)
            det_outs = json.loads(
                self.run(det_ws, "outputs", "//pkg:gen", "--json", store=det_store).stdout
            )["outputs"]
            det_dig = det_outs[0]["digest"]
            det_blob = det_store / "objects" / det_dig[:2] / det_dig[2:]
            self._corrupt_blob(det_blob, det_dig)
            b_det = self.build_json(det_ws, "//pkg:gen", store=det_store)
            healed_det = hashlib.sha256(det_blob.read_bytes()).hexdigest()
            det_hit = self.build_json(det_ws, "//pkg:gen", store=det_store)
            rec["corrupt_det_blob_rebuild"] = {
                "ok": (
                    b_det["summary"]["executed"] == 1
                    and healed_det == det_dig
                    and det_hit["summary"]["local_hits"] == 1
                ),
                "executed": b_det["summary"]["executed"],
                "blob_repaired": healed_det == det_dig,
                "post_heal_local_hit": det_hit["summary"]["local_hits"] == 1,
            }
            self.remove(det_ws)
            if det_store.exists():
                self.remove(det_store)
            if not rec["corrupt_det_blob_rebuild"]["ok"]:
                self.fail("integrity corrupt_det_blob_rebuild", json.dumps(rec["corrupt_det_blob_rebuild"]))

            # 3a-cargo. Real Cargo binary CAS blob corruption -> must NEVER serve corrupt bytes;
            # on byte-reproducible platforms heals in-place, on macOS Mach-O path divergence quarantines
            # and succeeds on immediate retry matching cold oracle.
            write_cargo_workspace(ws, 3001, "int1", lockfile)
            oracle1 = self.cold_oracle(3001, "int1")
            self.build_json(ws, "//:ws", store=store)
            found_bin = self._target_output_blob(ws, store, "appbin")
            if not found_bin:
                raise StudyError("no appbin output blob found after Cargo build")
            blob_path, blob_dig = found_bin
            self._corrupt_blob(blob_path, blob_dig)
            p_heal = self.run(ws, "build", "//:ws", "--json", store=store, check=False)
            quarantined_on_rebuild = "quarantined" in (p_heal.stdout + p_heal.stderr)
            if p_heal.returncode == 0:
                b_heal = json.loads(p_heal.stdout)
                executed = b_heal["summary"]["executed"]
            else:
                # If macOS Cargo rebuild diverged and quarantined, immediate retry must succeed cleanly.
                b_retry = self.build_json(ws, "//:ws", store=store)
                executed = b_retry["summary"]["executed"]
            out_heal = self.run_appbin(ws, store=store)
            rec["corrupt_cargo_blob_rebuild"] = {
                "ok": executed == 1 and out_heal == oracle1["native_stdout"],
                "first_rc": p_heal.returncode,
                "quarantined_on_macos_divergence": quarantined_on_rebuild,
                "executed": executed,
                "oracle_ok": out_heal == oracle1["native_stdout"],
            }
            if not rec["corrupt_cargo_blob_rebuild"]["ok"]:
                self.fail("integrity corrupt_cargo_blob_rebuild", json.dumps(rec["corrupt_cargo_blob_rebuild"]))

            # 3b. Corrupt CAS blob on an unrebuilt entry -> manual GC (--dry-run & --max-bytes 0) must NOT wedge
            mgc_store = self.root / "int-manual-gc-store"
            self.build_json(ws, "//:ws", store=mgc_store)
            found_mgc = self._target_output_blob(ws, mgc_store, "appbin")
            if not found_mgc:
                raise StudyError("no appbin output blob found for manual-gc probe")
            mgc_blob, mgc_dig = found_mgc
            self._corrupt_blob(mgc_blob, mgc_dig)
            dry_gc = self.run(ws, "cache", "gc", "--dry-run", store=mgc_store, check=False)
            zero_gc = self.run(ws, "cache", "gc", "--max-bytes", "0", store=mgc_store, check=False)
            rec["corrupt_blob_manual_gc"] = {
                "ok": dry_gc.returncode == 0 and zero_gc.returncode == 0 and not mgc_blob.exists(),
                "dry_rc": dry_gc.returncode,
                "dry_err": dry_gc.stderr.strip()[:240],
                "zero_rc": zero_gc.returncode,
                "zero_err": zero_gc.stderr.strip()[:240],
                "corrupt_blob_reclaimed": not mgc_blob.exists(),
            }
            if mgc_store.exists():
                self.remove(mgc_store)
            if not rec["corrupt_blob_manual_gc"]["ok"]:
                self.fail("integrity corrupt_blob_manual_gc", json.dumps(rec["corrupt_blob_manual_gc"]))

            # 3b2. Automatic GC with an aged corrupt blob on an old unrebuilt entry (fresh sub-store)
            auto_store = self.root / "int-auto-gc-store"
            self.build_json(ws, "//:ws", store=auto_store)
            found2 = self._target_output_blob(ws, auto_store, "appbin")
            if not found2:
                raise StudyError("no appbin output blob found for auto-gc probe")
            blob2, dig2 = found2
            self._corrupt_blob(blob2, dig2)
            self.age_store(auto_store, 2 * DAY)
            write_cargo_workspace(ws, 3002, "int2", lockfile)
            oracle2 = self.cold_oracle(3002, "int2")
            aenv = dict(self.env)
            aenv["ANNEAL_AUTO_GC_MAX_BYTES"] = "1"
            p_auto = self.run(ws, "build", "//:ws", "--json", store=auto_store, env=aenv, check=False)
            out2 = self.run_appbin(ws, store=auto_store)
            auto_warn = "maintenance failed" in p_auto.stderr or "corrupt CAS blob" in p_auto.stderr
            rec["corrupt_blob_auto_gc"] = {
                "ok": p_auto.returncode == 0 and not auto_warn and not blob2.exists() and out2 == oracle2["native_stdout"],
                "build_rc": p_auto.returncode,
                "auto_gc_warning": auto_warn,
                "stderr_snippet": p_auto.stderr.strip()[:240],
                "old_corrupt_blob_evicted": not blob2.exists(),
                "oracle_ok": out2 == oracle2["native_stdout"],
            }
            if auto_store.exists():
                self.remove(auto_store)
            if not rec["corrupt_blob_auto_gc"]["ok"]:
                self.fail("integrity corrupt_blob_auto_gc", json.dumps(rec["corrupt_blob_auto_gc"]))

            # 3c. Corrupt snapshot manifest blob -> GC must NOT wedge (fresh sub-store)
            snap_store = self.root / "int-snap-store"
            self.build_json(ws, "//:ws", store=snap_store)
            snap_manifest_bytes = b"ANNEAL_SNAP_ABSENT_V1"
            snap_dig = hashlib.sha256(snap_manifest_bytes).hexdigest()
            snap_blob = snap_store / "objects" / snap_dig[:2] / snap_dig[2:]
            snap_blob.parent.mkdir(parents=True, exist_ok=True)
            snap_blob.write_bytes(b"CORRUPT_SNAP_MANIFEST")
            snap_key = hashlib.sha256(b"next-reliability-corrupt-snap").hexdigest()
            snap_idx = snap_store / "snapshots" / "index" / snap_key
            snap_idx.parent.mkdir(parents=True, exist_ok=True)
            snap_idx.write_text(snap_dig + "\n")
            s_dry = self.run(ws, "cache", "gc", "--dry-run", store=snap_store, check=False)
            s_zero = self.run(ws, "cache", "gc", "--max-bytes", "0", store=snap_store, check=False)
            rec["corrupt_snapshot_manifest_gc"] = {
                "ok": s_dry.returncode == 0 and s_zero.returncode == 0 and not snap_idx.exists() and not snap_blob.exists(),
                "dry_rc": s_dry.returncode,
                "dry_err": s_dry.stderr.strip()[:240],
                "zero_rc": s_zero.returncode,
                "zero_err": s_zero.stderr.strip()[:240],
                "slot_reclaimed": not snap_idx.exists(),
                "manifest_blob_reclaimed": not snap_blob.exists(),
            }
            if snap_store.exists():
                self.remove(snap_store)
            if not rec["corrupt_snapshot_manifest_gc"]["ok"]:
                self.fail(
                    "integrity corrupt_snapshot_manifest_gc",
                    json.dumps(rec["corrupt_snapshot_manifest_gc"]),
                )

            # 3d. Corrupt action entry + torn warm commit record -> clean rebuild matching oracle
            warm_store = self.root / "int-warm-store"
            self.build_json(ws, "//:ws", "--incremental", "//:ws", store=warm_store)
            found3 = self._first_action_output_blob(warm_store)
            if found3:
                found3[0].write_bytes(b"exit bad\xff\xfe")
            for inputs_file in (ws / ".anneal" / "local" / "warm-meta").rglob("inputs"):
                inputs_file.write_text("torn-header\n")
            for lib_rs in (ws / ".anneal" / "local" / "warm").rglob("lib.rs"):
                os.chmod(lib_rs, 0o644)
                lib_rs.write_text("CORRUPT_RUST_SYNTAX{{{")
            b_rec = self.build_json(ws, "//:ws", "--incremental", "//:ws", store=warm_store)
            out_rec = self.run_appbin(ws, "--incremental", "//:ws", store=warm_store)
            rec["corrupt_action_and_warm"] = {
                "ok": out_rec == oracle2["native_stdout"],
                "summary": b_rec["summary"],
                "oracle_ok": out_rec == oracle2["native_stdout"],
            }
            if warm_store.exists():
                self.remove(warm_store)
            if not rec["corrupt_action_and_warm"]["ok"]:
                self.fail("integrity corrupt_action_and_warm", json.dumps(rec["corrupt_action_and_warm"]))

            # 3e. Quarantine record durability + stale active entry cleanup under zero-budget GC
            # Use a fresh isolated store so earlier corrupt-blob GC failures do not mask 3e.
            q_store = self.root / "int-quarantine-store"
            q_key = hashlib.sha256(b"next-reliability-quarantine-key").hexdigest()
            out_a = hashlib.sha256(b"result-a").hexdigest()
            out_b = hashlib.sha256(b"result-b").hexdigest()
            self.build_json(ws, "//:ws", store=q_store)
            q_path = q_store / "actions" / "quarantine" / q_key[:2] / q_key[2:]
            q_path.parent.mkdir(parents=True, exist_ok=True)
            q_path.write_text(
                "anneal-quarantine-v1\n"
                f"key {q_key}\n"
                "detected_at 1700000000\n"
                "reason output `out` diverged\n"
                "--- existing ---\n"
                f"exit 0\nout out {out_a}\n"
                "--- conflicting ---\n"
                f"exit 0\nout out {out_b}\n"
            )
            stale_active = q_store / "actions" / q_key[:2] / q_key[2:]
            stale_active.parent.mkdir(parents=True, exist_ok=True)
            stale_active.write_text(f"exit 0\nout out {out_a}\n")
            q_gc = self.run(ws, "cache", "gc", "--max-bytes", "0", "--prune-warm", store=q_store, check=False)
            q_list = self.run(ws, "cache", "quarantine", "--json", store=q_store, check=False)
            q_keys = []
            if q_list.returncode == 0:
                q_keys = [row["key"] for row in json.loads(q_list.stdout).get("quarantined", [])]
            rec["quarantine_durability_and_stale_active"] = {
                "ok": q_gc.returncode == 0 and q_key in q_keys and not stale_active.exists(),
                "gc_rc": q_gc.returncode,
                "quarantine_survived_gc": q_key in q_keys,
                "stale_active_cleaned": not stale_active.exists(),
            }
            if q_store.exists():
                self.remove(q_store)
            if not rec["quarantine_durability_and_stale_active"]["ok"]:
                self.fail(
                    "integrity quarantine_durability_and_stale_active",
                    json.dumps(rec["quarantine_durability_and_stale_active"]),
                )

            return rec
        finally:
            self.remove(ws)
            if store.exists():
                self.remove(store)

    # ---------------------------------------------------------------- Phase 4: stale records, staging & read-only sandbox
    def scenario_stale_records_and_debris(self) -> dict:
        store = self.root / "stale-store"
        ws = self.new_ws("stale_ws")
        sentinel = self.root / "outside-sentinel.txt"
        sentinel.write_text("KEEP_SENTINEL\n")
        lockfile = self.ensure_lockfile()
        try:
            write_cargo_workspace(ws, 4001, "stale1", lockfile)
            oracle = self.cold_oracle(4001, "stale1")
            self.build_json(ws, "//:ws", store=store)

            past = time.time() - 2 * DAY

            # 1. Corrupt active action entry
            ab = store / "actions" / "ab"
            ab.mkdir(parents=True, exist_ok=True)
            corrupt_action = ab / ("c" * 62)
            corrupt_action.write_bytes(b"corrupt\xff\xfe")

            # 2. Action staging files (aged vs fresh vs user vs symlink)
            aged_action_tmp = ab / ".tmp.99999.0"
            aged_action_tmp.write_text("exit 0\n")
            os.utime(aged_action_tmp, (past, past))
            fresh_action_tmp = ab / ".tmp.99999.1"
            fresh_action_tmp.write_text("exit 0\n")
            user_action_tmp = ab / ".tmp.user"
            user_action_tmp.write_text("user\n")
            os.utime(user_action_tmp, (past, past))
            sym_action_tmp = ab / ".tmp.99999.2"
            os.symlink(sentinel, sym_action_tmp)

            # 3. CAS staging files (aged vs fresh vs symlink)
            obj_shard = store / "objects" / "0a"
            obj_shard.mkdir(parents=True, exist_ok=True)
            aged_cas_tmp = obj_shard / ".tmp.88888.0"
            aged_cas_tmp.write_bytes(b"cas-debris")
            os.utime(aged_cas_tmp, (past, past))
            fresh_cas_tmp = obj_shard / ".tmp.88888.1"
            fresh_cas_tmp.write_bytes(b"cas-fresh")
            sym_cas_tmp = obj_shard / ".tmp.88888.2"
            os.symlink(sentinel, sym_cas_tmp)

            # 4. Empty abandoned tree staging dir vs foreign dir
            trees = store / "trees"
            trees.mkdir(parents=True, exist_ok=True)
            empty_tree_stage = trees / ".tmp-abc123"
            empty_tree_stage.mkdir()
            foreign_tree_dir = trees / ".tmp-backup"
            foreign_tree_dir.mkdir()
            (foreign_tree_dir / "keep").write_text("foreign\n")

            # 5. Dormant producer claim
            claims = store / "claims"
            claims.mkdir(parents=True, exist_ok=True)
            dormant_claim = claims / hashlib.sha256(b"dormant").hexdigest()
            dormant_claim.write_bytes(b"")

            # 6. Orphaned read-only (0555) subdirectory in local/sandboxes/
            ro_parent = ws / ".anneal" / "local" / "sandboxes" / "orphan-ro"
            ro_sub = ro_parent / "readonly_dir"
            ro_sub.mkdir(parents=True, exist_ok=True)
            (ro_sub / "artifact.txt").write_text("orphan\n")
            os.chmod(ro_sub, 0o555)

            dry = self.run(ws, "cache", "gc", "--dry-run", "--max-bytes", "0", store=store, check=False)
            real = self.run(ws, "cache", "gc", "--max-bytes", "0", "--prune-warm", store=store, check=False)

            # Trigger boot recovery + verify post-cleanup progress against cold oracle
            b_after = self.build_json(ws, "//:ws", store=store)
            out_after = self.run_appbin(ws, store=store)

            checks = {
                "gc_dry_rc_0": dry.returncode == 0,
                "gc_real_rc_0": real.returncode == 0,
                "corrupt_action_cleaned": not corrupt_action.exists(),
                "aged_action_tmp_cleaned": not aged_action_tmp.exists(),
                "fresh_action_tmp_kept": fresh_action_tmp.is_file(),
                "user_action_tmp_kept": user_action_tmp.is_file(),
                "sym_action_tmp_kept": sym_action_tmp.is_symlink(),
                "aged_cas_tmp_cleaned": not aged_cas_tmp.exists(),
                "fresh_cas_tmp_kept": fresh_cas_tmp.is_file(),
                "sym_cas_tmp_kept": sym_cas_tmp.is_symlink(),
                "empty_tree_stage_cleaned": not empty_tree_stage.exists(),
                "foreign_tree_dir_kept": (foreign_tree_dir / "keep").read_text() == "foreign\n",
                "dormant_claim_cleaned": not dormant_claim.exists(),
                "ro_sandbox_recovered": not ro_parent.exists(),
                "outside_sentinel_intact": sentinel.read_text() == "KEEP_SENTINEL\n",
                "post_cleanup_oracle_ok": out_after == oracle["native_stdout"],
            }
            rec = {
                "ok": all(checks.values()),
                "checks": checks,
                "dry_counts": parse_gc_counts(dry.stdout + dry.stderr, dry_run=True),
                "real_counts": parse_gc_counts(real.stdout + real.stderr, dry_run=False),
                "post_cleanup_summary": b_after["summary"],
            }
            if not rec["ok"]:
                self.fail("scenario stale_records_and_debris", json.dumps(rec))
            return rec
        finally:
            self.remove(ws)
            if sentinel.exists():
                sentinel.unlink()
            if store.exists():
                self.remove(store)

    # ---------------------------------------------------------------- driver
    def execute(self) -> StudyReport:
        rep = self.report
        t0 = time.monotonic()
        try:
            for rnd in range(self.cfg["rounds"]):
                try:
                    rep.sustained_rounds.append(self.run_sustained_round(rnd))
                    if self.cfg["gc_every"] and rnd % self.cfg["gc_every"] == self.cfg["gc_every"] - 1:
                        rep.gc_passes.append(self.run_periodic_gc(rnd))
                except StudyError as e:
                    self.fail(f"round {rnd}", str(e))
                used = self.check_cap(f"round {rnd}")
                rep.growth.append(
                    {
                        "round": rnd,
                        "store_logical": logical_bytes(self.store),
                        "store_disk": disk_bytes(self.store),
                        "root_disk": used,
                        "claim_files": scan_debris(self.store, [])["claim_files"],
                    }
                )

            rep.scenarios["cross_workspace_gc_warm"] = self.scenario_cross_workspace_gc_warm()
            self.check_cap("cross_workspace_gc_warm")
            rep.scenarios["integrity_and_corrupt_gc"] = self.scenario_integrity_and_corrupt_gc()
            self.check_cap("integrity_and_corrupt_gc")
            rep.scenarios["stale_records_and_debris"] = self.scenario_stale_records_and_debris()
            self.check_cap("stale_records_and_debris")

            # Final zero-budget cleanup + post-cleanup progress on main store
            ws_final = self.new_ws("final_cleanup")
            write_cargo_workspace(ws_final, 7777, "final", self.ensure_lockfile())
            oracle_final = self.cold_oracle(7777, "final")
            pre = scan_debris(self.store, [])
            fgc = self.run(ws_final, "cache", "gc", "--max-bytes", "0", "--prune-warm", check=False)
            post = scan_debris(self.store, [])
            logical_after = logical_bytes(self.store)
            b_final = self.build_json(ws_final, "//:ws")
            out_final = self.run_appbin(ws_final)
            self.remove(ws_final)
            leftovers = [p for p in self.processes if p.poll() is None]
            rep.final = {
                "debris_before_cleanup": pre,
                "debris_after_cleanup": post,
                "final_gc_rc": fgc.returncode,
                "store_logical_after_cleanup": logical_after,
                "post_cleanup_executed": b_final["summary"]["executed"],
                "post_cleanup_oracle_ok": out_final == oracle_final["native_stdout"],
                "harness_process_groups_alive": len(leftovers),
                "peak_root_disk": self.peak_root,
                "scratch_cap": self.cfg["scratch_cap"],
            }
            if (
                fgc.returncode != 0
                or logical_after != 0
                or post["locked_claims"]
                or post["temp_entries"]
                or leftovers
                or not rep.final["post_cleanup_oracle_ok"]
            ):
                self.fail("final", json.dumps(rep.final))
        except StudyError as e:
            self.fail("fatal", str(e))
        finally:
            for proc in self.processes:
                if proc.poll() is None:
                    try:
                        os.killpg(proc.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    try:
                        proc.communicate(timeout=10)
                    except subprocess.TimeoutExpired:
                        pass

        intrs = [
            r["results"]["ws_b"]["interrupt"]
            for r in rep.sustained_rounds
            if "ws_b" in r.get("results", {}) and isinstance(r["results"]["ws_b"].get("interrupt"), dict)
        ]
        rep.totals = {
            "rounds": len(rep.sustained_rounds),
            "concurrency": self.cfg["concurrency"],
            "interrupts_landed": {
                s: sum(1 for x in intrs if x.get("signal") == s and not x.get("missed"))
                for s in ("SIGTERM", "SIGKILL")
            },
            "interrupts_missed": sum(1 for x in intrs if x.get("missed")),
            "interrupt_exit_s_max": max((x.get("exit_s", 0.0) for x in intrs), default=0.0),
            "gc_passes": len(rep.gc_passes),
            "oracle_revisions_checked": len(self.oracle_cache),
            "store_logical_peak": max((g["store_logical"] for g in rep.growth), default=0),
            "root_disk_peak": self.peak_root,
            "failures": len(rep.failures),
        }
        rep.wall_s = round(time.monotonic() - t0, 2)
        rep.ok = not rep.failures
        return rep


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    ap.add_argument("--anneal", required=True, type=Path, help="anneal CLI binary")
    ap.add_argument("--mode", choices=sorted(PROFILES), default="standard")
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--rounds", type=int)
    ap.add_argument("--concurrency", type=int, help="1..3 concurrent workspaces")
    ap.add_argument("--gc-every", type=int)
    ap.add_argument("--gc-budget", type=parse_size)
    ap.add_argument("--scratch-cap", type=parse_size, help="<= 750MiB")
    ap.add_argument(
        "--parent",
        type=Path,
        default=Path("target/next/reliability"),
        help="parent directory for disposable root (default: target/next/reliability)",
    )
    ap.add_argument("--json-out", type=Path)
    ap.add_argument("--keep", action="store_true", help="keep disposable root for inspection")
    a = ap.parse_args(argv)
    try:
        cfg = resolve_config(
            a.mode,
            {
                "rounds": a.rounds,
                "concurrency": a.concurrency,
                "gc_every": a.gc_every,
                "gc_budget": a.gc_budget,
                "scratch_cap": a.scratch_cap,
            },
        )
    except ValueError as e:
        ap.error(str(e))
    binary = a.anneal.resolve()
    if not os.access(binary, os.X_OK):
        ap.error(f"not executable: {a.anneal}")
    a.parent.mkdir(parents=True, exist_ok=True)
    root = Path(tempfile.mkdtemp(prefix="next-rel-", dir=a.parent)).resolve()
    try:
        study = ReliabilityStudy(binary, cfg, a.seed, root)
        rep = study.execute()
        rep.config = {"mode": a.mode, "seed": a.seed, **cfg}
        rep.environment = {
            "os": platform.system(),
            "arch": platform.machine(),
            "python": platform.python_version(),
            "anneal": binary_info(binary),
        }
    finally:
        if not a.keep:
            chmod_tree_writable(root)
            shutil.rmtree(root, ignore_errors=True)
    if not a.keep:
        rep.final["root_removed"] = not root.exists()
    data = sanitize(asdict(rep), str(root), {str(binary): "<anneal>"})
    text = json.dumps(data, indent=2, sort_keys=True)
    if a.json_out:
        a.json_out.parent.mkdir(parents=True, exist_ok=True)
        a.json_out.write_text(text + "\n")
    print(
        json.dumps(
            {
                "ok": rep.ok,
                "wall_s": rep.wall_s,
                "totals": rep.totals,
                "failures": data["failures"][:10],
            },
            indent=2,
            sort_keys=True,
        )
    )
    return 0 if rep.ok else 1


if __name__ == "__main__":
    sys.exit(main())
