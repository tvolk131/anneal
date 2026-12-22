#!/usr/bin/env python3
"""Continuous differential integrity runner for Anneal.

Exercises reproducible seeded sequences of realistic workspace edits, timestamp
tricks, concurrent shared-store builds, corrupt/missing CAS blobs (leaf,
upstream, tree child, tree manifest, source input), corrupt action-cache
entries, corrupt digest-cache / orphan temp debris, interrupted writes
(`ANNEAL_CRASH_AFTER` and `SIGKILL`), garbage collection, and misdeclared
determinism against independent fresh cold hermetic oracles.

Exit codes:
    0  All differential integrity checks passed
    1  One or more integrity failures (oracle divergence, unhealed corruption,
       false quarantine, crash recovery failure, or missed nondeterminism)
    2  Usage error, missing binary, or infrastructure failure
"""

from __future__ import annotations

import argparse
import concurrent.futures
import hashlib
import json
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from dataclasses import asdict, dataclass, field
from pathlib import Path
from typing import Any

THIS_DIR = Path(__file__).resolve().parent
REPO_ROOT = THIS_DIR.parents[1]
if str(THIS_DIR.parent) not in sys.path:
    sys.path.insert(0, str(THIS_DIR.parent))

from differential.model import (  # noqa: E402
    ALL_OP_KINDS,
    CI_REQUIRED_OPS,
    PlannedStep,
    ReproBundle,
    SplitMix64,
    WorkspaceState,
    plan_sequence,
)

EXIT_OK = 0
EXIT_FAIL = 1
EXIT_INFRA = 2

DEFAULT_CI_SEEDS: tuple[int, ...] = (101, 202, 303)
DEFAULT_CI_STEPS = 14
DEFAULT_STRESS_SEED_START = 1000
DEFAULT_STRESS_SEEDS = 15
DEFAULT_STRESS_STEPS = 25
TREE_MAGIC = b"anneal-tree-v1\n"


@dataclass(frozen=True)
class Observation:
    """Observable outcome of building bundle + tar_pkg and testing check."""

    bundle_exit: int
    bundle_ok: bool
    bundle_sha256: str | None
    bundle_len: int | None
    bundle_preview: str | None
    pkg_exit: int
    pkg_ok: bool
    pkg_sha256: str | None
    pkg_len: int | None
    test_exit: int
    test_ok: bool
    test_action_exits: list[list[Any]]


@dataclass
class StepFailure:
    seed: int
    step: int
    op_kind: str
    regime: str
    failure_kind: str
    message: str
    expected: dict[str, Any] = field(default_factory=dict)
    actual: dict[str, Any] = field(default_factory=dict)
    repro_path: str | None = None
    replay_command: str = ""


def resolve_anneal_binary(explicit: str | None) -> Path | None:
    """Resolve `anneal` binary path (`--anneal` > `ANNEAL_BIN` > target/debug/anneal)."""
    candidate = explicit or os.environ.get("ANNEAL_BIN")
    if candidate:
        p = Path(candidate)
        if p.is_file() and os.access(p, os.X_OK):
            return p.resolve()
        found = shutil.which(candidate)
        return Path(found).resolve() if found else None
    default = REPO_ROOT / "target" / "debug" / "anneal"
    if default.is_file() and os.access(default, os.X_OK):
        return default.resolve()
    found = shutil.which("anneal")
    return Path(found).resolve() if found else None


def find_rustc_wrapper(anneal_bin: Path) -> Path | None:
    env_p = os.environ.get("ANNEAL_RUSTC_WRAPPER")
    if env_p and Path(env_p).is_file():
        return Path(env_p).resolve()
    sibling = anneal_bin.parent / "anneal-rustc-wrapper"
    if sibling.is_file():
        return sibling
    return None


def sanitized_env(
    anneal_bin: Path,
    xdg_dir: Path,
    store_dir: str,
    *,
    remote_token: str | None = None,
    crash_after: str | None = None,
) -> dict[str, str]:
    """Build a deterministic, isolated environment for an `anneal` subprocess."""
    env: dict[str, str] = {}
    for k, v in os.environ.items():
        if k == "CI":
            continue
        if k.startswith("ANNEAL_") and k not in (
            "ANNEAL_TOOLCHAIN_MANIFEST",
            "ANNEAL_RUSTC_WRAPPER",
        ):
            continue
        env[k] = v
    if "ANNEAL_TOOLCHAIN_MANIFEST" not in env:
        env["ANNEAL_HOST_TOOLCHAINS"] = "1"
    wrapper = find_rustc_wrapper(anneal_bin)
    if wrapper is not None:
        env["ANNEAL_RUSTC_WRAPPER"] = str(wrapper)
    env["XDG_CONFIG_HOME"] = str(xdg_dir)
    env["ANNEAL_STORE_DIR"] = store_dir
    if remote_token is not None:
        env["ANNEAL_REMOTE_CACHE_TOKEN"] = remote_token
    if crash_after is not None:
        env["ANNEAL_CRASH_AFTER"] = crash_after
    return env


def run_anneal(
    anneal_bin: Path,
    ws: Path,
    xdg_dir: Path,
    store_dir: str,
    args: list[str],
    *,
    exec_mode: str | None = None,
    remote: tuple[str, str, str, bool] | None = None,
    crash_after: str | None = None,
    timeout: float = 120.0,
) -> tuple[subprocess.CompletedProcess[bytes], dict[str, Any] | None]:
    """Execute `anneal` and parse JSON stdout when present."""
    cmd = [str(anneal_bin), *args]
    if exec_mode is not None:
        cmd.extend(["--exec-mode", exec_mode])
    remote_token = None
    if remote is not None:
        url, token, ns, read_only = remote
        cmd.extend(["--remote-cache", url, "--remote-cache-namespace", ns])
        if read_only:
            cmd.append("--remote-cache-read-only")
        remote_token = token
    env = sanitized_env(
        anneal_bin,
        xdg_dir,
        store_dir,
        remote_token=remote_token,
        crash_after=crash_after,
    )
    proc = subprocess.run(
        cmd,
        cwd=ws,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=timeout,
        check=False,
    )
    parsed: dict[str, Any] | None = None
    if "--json" in args:
        try:
            text = proc.stdout.decode("utf-8", errors="replace").strip()
            if text:
                parsed = json.loads(text)
        except json.JSONDecodeError:
            parsed = None
    return proc, parsed


def apply_state(root: Path, state: WorkspaceState) -> None:
    """Sync declarative `WorkspaceState` onto `root` without touching `.anneal/`."""
    desired = state.render_files()

    def prune(cur: Path) -> None:
        if not cur.exists():
            return
        for entry in list(cur.iterdir()):
            if cur == root and entry.name == ".anneal":
                continue
            if entry.is_dir():
                prune(entry)
                try:
                    entry.rmdir()
                except OSError:
                    pass
            else:
                rel = entry.relative_to(root).as_posix()
                if rel not in desired:
                    entry.unlink()

    prune(root)

    for rel, content in desired.items():
        path = root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        existing = path.read_bytes() if path.is_file() else None
        if existing != content:
            path.write_bytes(content)
        ts = state.mtimes.get(rel)
        if ts is not None:
            os.utime(path, (ts, ts))


def _sha256_file(path: Path) -> tuple[str | None, int | None, str | None]:
    if not path.is_file():
        return None, None, None
    data = path.read_bytes()
    preview = data[:120].decode("utf-8", errors="replace")
    return hashlib.sha256(data).hexdigest(), len(data), preview


def observe_workspace(
    anneal_bin: Path,
    ws: Path,
    xdg_dir: Path,
    store_dir: str,
    exec_mode: str,
    *,
    remote: tuple[str, str, str, bool] | None = None,
) -> tuple[Observation, dict[str, Any] | None, dict[str, Any] | None, dict[str, Any] | None]:
    """Run build(bundle), build(pkg), test(check) and capture canonical Observation."""
    with tempfile.TemporaryDirectory(prefix="anneal-diff-out-") as out_td:
        out_root = Path(out_td)
        bundle_out = out_root / "bundle.out"
        pkg_out = out_root / "pkg.tar"

        b_proc, b_json = run_anneal(
            anneal_bin,
            ws,
            xdg_dir,
            store_dir,
            ["build", "//app:bundle", "--out", str(bundle_out), "--json"],
            exec_mode=exec_mode,
            remote=remote,
        )
        if b_proc.returncode == 0:
            b_sha, b_len, b_prev = _sha256_file(bundle_out)
        else:
            b_sha, b_len, b_prev = None, None, None

        p_proc, p_json = run_anneal(
            anneal_bin,
            ws,
            xdg_dir,
            store_dir,
            ["build", "//app:pkg", "--out", str(pkg_out), "--json"],
            exec_mode=exec_mode,
            remote=remote,
        )
        if p_proc.returncode == 0:
            p_sha, p_len, _ = _sha256_file(pkg_out)
        else:
            p_sha, p_len = None, None

        t_proc, t_json = run_anneal(
            anneal_bin,
            ws,
            xdg_dir,
            store_dir,
            ["test", "//app:check", "--json"],
            exec_mode=exec_mode,
            remote=remote,
        )
        test_exits: list[list[Any]] = []
        if isinstance(t_json, dict) and isinstance(t_json.get("actions"), list):
            for act in t_json["actions"]:
                if isinstance(act, dict) and act.get("test_exit") is not None:
                    test_exits.append([str(act.get("action", "")), act.get("test_exit")])
            test_exits.sort(key=lambda pair: pair[0])

        obs = Observation(
            bundle_exit=b_proc.returncode,
            bundle_ok=bool(b_json.get("ok")) if isinstance(b_json, dict) else False,
            bundle_sha256=b_sha,
            bundle_len=b_len,
            bundle_preview=b_prev,
            pkg_exit=p_proc.returncode,
            pkg_ok=bool(p_json.get("ok")) if isinstance(p_json, dict) else False,
            pkg_sha256=p_sha,
            pkg_len=p_len,
            test_exit=t_proc.returncode,
            test_ok=bool(t_json.get("ok")) if isinstance(t_json, dict) else False,
            test_action_exits=test_exits,
        )
        return obs, b_json, p_json, t_json


def query_quarantine(
    anneal_bin: Path,
    ws: Path,
    xdg_dir: Path,
    store_dir: str,
) -> tuple[int, list[dict[str, Any]], list[dict[str, Any]]]:
    """Return (returncode, quarantined_keys, quarantined_families)."""
    proc, doc = run_anneal(
        anneal_bin,
        ws,
        xdg_dir,
        store_dir,
        ["cache", "quarantine", "--json"],
    )
    if proc.returncode != 0 or not isinstance(doc, dict):
        return proc.returncode, [], []
    return (
        0,
        list(doc.get("quarantined", [])),
        list(doc.get("families", [])),
    )


# ---------------------------------------------------------------------------
# Store layout helpers & fault injectors
# ---------------------------------------------------------------------------


def resolve_store_root(ws: Path, store_dir: str) -> Path:
    if store_dir == "local":
        return ws / ".anneal" / "store"
    return Path(store_dir)


def blob_path(store_root: Path, hex_digest: str) -> Path:
    return store_root / "objects" / hex_digest[:2] / hex_digest[2:]


def corrupt_blob_file(path: Path, mode: str) -> bool:
    """Corrupt a CAS blob on disk in-place. Returns True if the blob existed."""
    if not path.is_file():
        return False
    orig = path.read_bytes()
    if mode == "flip_byte" and orig:
        mutated = bytearray(orig)
        mutated[0] ^= 0xFF
        path.write_bytes(bytes(mutated))
    elif mode == "truncate":
        cut = len(orig) // 2 if len(orig) > 1 else 0
        path.write_bytes(orig[:cut])
    else:
        payload = b"CORRUPTED-CAS-BLOB-BY-DIFF-HARNESS\n"
        if payload == orig:
            payload = b"CORRUPTED-ALT-BLOB-BY-DIFF-HARNESS\n"
        path.write_bytes(payload)
    return True


def find_tree_manifest_blobs(store_root: Path) -> list[Path]:
    """Locate canonical `anneal-tree-v1` manifest blobs in `store_root/objects`."""
    objects = store_root / "objects"
    found: list[Path] = []
    if not objects.is_dir():
        return found
    for shard in sorted(objects.iterdir()):
        if not shard.is_dir() or len(shard.name) != 2:
            continue
        for entry in sorted(shard.iterdir()):
            if entry.name.startswith(".") or len(entry.name) != 62 or not entry.is_file():
                continue
            try:
                with entry.open("rb") as fh:
                    head = fh.read(len(TREE_MAGIC))
                if head == TREE_MAGIC:
                    found.append(entry)
            except OSError:
                continue
    return found


def active_action_entries(store_root: Path) -> list[Path]:
    """List active committed action-cache entries (excluding locks & quarantine)."""
    actions = store_root / "actions"
    found: list[Path] = []
    if not actions.is_dir():
        return found
    for shard in sorted(actions.iterdir()):
        if not shard.is_dir() or len(shard.name) != 2:
            continue
        for entry in sorted(shard.iterdir()):
            if entry.name.startswith(".") or len(entry.name) != 62 or not entry.is_file():
                continue
            found.append(entry)
    return found


def corrupt_action_entries(store_root: Path, kind: str) -> int:
    entries = active_action_entries(store_root)
    if not entries:
        return 0
    # Target the most recently written active entry so the current step actually reads it.
    entries.sort(key=lambda p: p.stat().st_mtime_ns, reverse=True)
    target = entries[0]
    if kind == "empty":
        target.write_bytes(b"")
    elif kind == "partial":
        target.write_bytes(b"exit 0\n")
    else:
        target.write_bytes(b"\xff\xfeCORRUPT-ACTION-ENTRY\x00\n")
    return 1


def clear_active_action_entries(store_root: Path) -> int:
    entries = active_action_entries(store_root)
    for p in entries:
        try:
            p.unlink()
        except OSError:
            pass
    return len(entries)


def inject_digest_cache_and_debris(ws: Path, store_root: Path, nonce: int) -> None:
    dc = ws / ".anneal" / "local" / "digest-cache"
    if dc.parent.is_dir():
        dc.write_bytes(b"\xff\x00CORRUPT-DIGEST-CACHE\xfe\n")
    for sub in ("objects", "actions"):
        shard = store_root / sub / "aa"
        shard.mkdir(parents=True, exist_ok=True)
        (shard / f".tmp.{nonce}.0").write_bytes(b"partial-orphaned-crash-debris")


def dir_size_bytes(root: Path) -> int:
    total = 0
    if not root.exists():
        return 0
    for dirpath, _, filenames in os.walk(root):
        for fn in filenames:
            try:
                total += (Path(dirpath) / fn).lstat().st_size
            except OSError:
                pass
    return total


# ---------------------------------------------------------------------------
# Live `anneal cache serve` manager
# ---------------------------------------------------------------------------


class RemoteCacheServer:
    """Managed `anneal cache serve` subprocess with guaranteed cleanup."""

    def __init__(self, anneal_bin: Path, token: str = "diff-token") -> None:
        self.anneal_bin = anneal_bin
        self.token = token
        self._tmp = tempfile.TemporaryDirectory(prefix="anneal-diff-remote-")
        self.dir = Path(self._tmp.name) / "cache"
        self.dir.mkdir(parents=True, exist_ok=True)
        self.proc: subprocess.Popen[str] | None = None
        self.url: str = ""

    def __enter__(self) -> RemoteCacheServer:
        self.proc = subprocess.Popen(
            [
                str(self.anneal_bin),
                "cache",
                "serve",
                "--bind",
                "127.0.0.1:0",
                "--dir",
                str(self.dir),
                "--bearer-token",
                self.token,
                "--max-bytes",
                "32M",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        assert self.proc.stdout is not None
        line = self.proc.stdout.readline()
        url = next((tok for tok in line.split() if tok.startswith("http://127.0.0.1:")), "")
        if not url:
            stderr = self.proc.stderr.read() if self.proc.stderr else ""
            self.close()
            raise RuntimeError(f"failed to start anneal cache serve: stdout={line!r} stderr={stderr!r}")
        self.url = url
        return self

    def close(self) -> None:
        if self.proc is not None:
            try:
                self.proc.terminate()
                self.proc.wait(timeout=5)
            except Exception:
                try:
                    self.proc.kill()
                    self.proc.wait(timeout=5)
                except Exception:
                    pass
            self.proc = None
        self._tmp.cleanup()

    def __exit__(self, *_: Any) -> None:
        self.close()


# ---------------------------------------------------------------------------
# Core differential execution engine
# ---------------------------------------------------------------------------


def format_replay_command(
    anneal_bin: Path,
    seed: int,
    steps: int,
    *,
    ensure_ci_coverage: bool,
    enable_remote: bool,
    repro_path: Path | None = None,
) -> str:
    script = "scripts/differential/runner.py"
    if repro_path is not None:
        return (
            f"python3 -B {script} --mode replay --anneal {shlex.quote(str(anneal_bin))} "
            f"--repro {shlex.quote(str(repro_path))}"
        )
    parts = [
        "python3",
        "-B",
        script,
        "--mode",
        "replay",
        "--anneal",
        shlex.quote(str(anneal_bin)),
        "--seed",
        str(seed),
        "--steps",
        str(steps),
    ]
    if ensure_ci_coverage:
        parts.append("--ci-coverage")
    if enable_remote:
        parts.append("--remote-cache")
    return " ".join(parts)


def run_seed(
    anneal_bin: Path,
    seed: int,
    steps: int,
    *,
    ensure_ci_coverage: bool = False,
    enable_remote: bool = False,
    concurrency: int = 3,
    max_temp_mb: int = 256,
    repro_dir: Path | None = None,
    continue_on_failure: bool = False,
    custom_plan: list[PlannedStep] | None = None,
) -> tuple[bool, list[StepFailure], dict[str, Any]]:
    """Run one complete seeded differential trace and clean up all temporary dirs."""
    plan = (
        custom_plan
        if custom_plan is not None
        else plan_sequence(seed, steps, ensure_ci_coverage=ensure_ci_coverage)
    )
    failures: list[StepFailure] = []
    op_counts: dict[str, int] = {}
    started = time.monotonic()
    peak_temp_bytes = 0

    def record_failure(
        step: PlannedStep,
        regime: str,
        failure_kind: str,
        message: str,
        expected: dict[str, Any],
        actual: dict[str, Any],
    ) -> None:
        repro_file: Path | None = None
        if repro_dir is not None:
            repro_file = repro_dir / f"repro-seed-{seed}-step-{step.index}-{failure_kind}.json"
        replay_cmd = format_replay_command(
            anneal_bin,
            seed,
            step.index + 1,
            ensure_ci_coverage=ensure_ci_coverage,
            enable_remote=enable_remote,
            repro_path=repro_file,
        )
        if repro_file is not None:
            bundle = ReproBundle(
                schema_version=1,
                seed=seed,
                steps_planned=len(plan),
                failed_step=step.index,
                op_kind=step.op_kind,
                regime=regime,
                failure_kind=failure_kind,
                message=message,
                replay_command=replay_cmd,
                steps=[s.to_dict() for s in plan[: step.index + 1]],
                expected=expected,
                actual=actual,
                ensure_ci_coverage=ensure_ci_coverage,
                enable_remote=enable_remote,
            )
            bundle.write(repro_file)
        failures.append(
            StepFailure(
                seed=seed,
                step=step.index,
                op_kind=step.op_kind,
                regime=regime,
                failure_kind=failure_kind,
                message=message,
                expected=expected,
                actual=actual,
                repro_path=str(repro_file) if repro_file else None,
                replay_command=replay_cmd,
            )
        )

    with tempfile.TemporaryDirectory(prefix=f"anneal-diff-seed-{seed}-") as td:
        root = Path(td)
        xdg = root / "xdg"
        ws_inc = root / "ws_inc"
        ws_shared_a = root / "ws_shared_a"
        ws_shared_b = root / "ws_shared_b"
        shared_store = root / "shared_store"
        ws_remote = root / "ws_remote"
        ws_flaky = root / "ws_flaky"
        for d in (xdg, ws_inc, ws_shared_a, ws_shared_b, shared_store, ws_remote, ws_flaky):
            d.mkdir(parents=True, exist_ok=True)

        remote_ctx = RemoteCacheServer(anneal_bin) if enable_remote else None
        remote_cfg: tuple[str, str, str, bool] | None = None
        if remote_ctx is not None:
            remote_ctx.__enter__()
            remote_cfg = (remote_ctx.url, remote_ctx.token, f"seed-{seed}", False)

        prev_state = plan[0].state
        try:
            for step in plan:
                op_counts[step.op_kind] = op_counts.get(step.op_kind, 0) + 1
                state = step.state
                inc_store = resolve_store_root(ws_inc, "local")
                expect_self_heal_hit = False
                expect_pure_hit = False

                # --- 1. Fresh independent cold hermetic oracle ---
                with tempfile.TemporaryDirectory(prefix="anneal-diff-oracle-") as oracle_td:
                    oracle_ws = Path(oracle_td)
                    apply_state(oracle_ws, state)
                    oracle_obs, _, _, _ = observe_workspace(
                        anneal_bin,
                        oracle_ws,
                        xdg,
                        "local",
                        "hermetic",
                    )

                if step.params.get("expect_test_fail") and oracle_obs.test_ok:
                    record_failure(
                        step,
                        "oracle",
                        "oracle_sanity",
                        "expected breaking test edit to fail in clean oracle",
                        {"test_ok": False},
                        asdict(oracle_obs),
                    )
                    if not continue_on_failure:
                        break
                if step.params.get("expect_build_fail"):
                    if oracle_obs.bundle_ok:
                        record_failure(
                            step,
                            "oracle",
                            "oracle_sanity",
                            "expected broken build edit to fail in clean oracle",
                            {"bundle_ok": False},
                            asdict(oracle_obs),
                        )
                        if not continue_on_failure:
                            break
                else:
                    expected_sha = state.expected_bundle_digest()
                    if (
                        not oracle_obs.bundle_ok
                        or not oracle_obs.pkg_ok
                        or oracle_obs.bundle_sha256 != expected_sha
                    ):
                        record_failure(
                            step,
                            "oracle",
                            "oracle_sanity",
                            "clean oracle did not produce expected healthy bundle/pkg digest",
                            {"bundle_ok": True, "pkg_ok": True, "bundle_sha256": expected_sha},
                            asdict(oracle_obs),
                        )
                        if not continue_on_failure:
                            break

                # --- 2. Pre-build fault injection / special step setup ---
                if step.op_kind == "mtime_only_touch" and not prev_state.build_broken:
                    expect_pure_hit = True

                elif step.op_kind == "corrupt_leaf_blob":
                    mode = str(step.params.get("corruption_mode", "overwrite"))
                    digest = prev_state.expected_bundle_digest()
                    corrupt_blob_file(blob_path(inc_store, digest), mode)
                    corrupt_blob_file(blob_path(shared_store, digest), mode)
                    expect_self_heal_hit = True

                elif step.op_kind == "corrupt_upstream_blob_downstream_miss":
                    digest = str(step.params["target_core_digest"])
                    corrupt_blob_file(blob_path(inc_store, digest), "overwrite")
                    corrupt_blob_file(blob_path(shared_store, digest), "overwrite")
                    expect_self_heal_hit = True

                elif step.op_kind == "corrupt_tree_child_blob":
                    digest = str(step.params["target_child_digest"])
                    corrupt_blob_file(blob_path(inc_store, digest), "overwrite")
                    corrupt_blob_file(blob_path(shared_store, digest), "overwrite")
                    expect_self_heal_hit = True

                elif step.op_kind == "corrupt_tree_manifest_blob":
                    for st in (inc_store, shared_store):
                        for mf in find_tree_manifest_blobs(st):
                            corrupt_blob_file(mf, "overwrite")
                    expect_self_heal_hit = True

                elif step.op_kind == "corrupt_source_blob_warm_digest_cache":
                    digest = str(step.params["target_source_digest"])
                    # Corrupt source blob AND drop action entries so build must
                    # ingest/read the source blob while digest-cache is still warm!
                    corrupt_blob_file(blob_path(inc_store, digest), "overwrite")
                    clear_active_action_entries(inc_store)
                    corrupt_blob_file(blob_path(shared_store, digest), "overwrite")
                    clear_active_action_entries(shared_store)
                    expect_self_heal_hit = True

                elif step.op_kind == "delete_cas_blob":
                    which = str(step.params.get("target_which", "bundle"))
                    if which == "core":
                        digest = prev_state.expected_core_digest()
                    elif which == "tree_child":
                        digest = prev_state.expected_tree_const_digest()
                    else:
                        digest = prev_state.expected_bundle_digest()
                    for st in (inc_store, shared_store):
                        bp = blob_path(st, digest)
                        if bp.is_file():
                            bp.unlink()
                    expect_self_heal_hit = True

                elif step.op_kind == "corrupt_action_entry":
                    kind = str(step.params.get("entry_corruption", "non_utf8"))
                    corrupt_action_entries(inc_store, kind)
                    corrupt_action_entries(shared_store, kind)
                    expect_self_heal_hit = True

                elif step.op_kind == "corrupt_digest_cache_and_debris":
                    nonce = int(step.params.get("debris_nonce", 99999))
                    inject_digest_cache_and_debris(ws_inc, inc_store, nonce)
                    inject_digest_cache_and_debris(ws_shared_a, shared_store, nonce + 1)

                elif step.op_kind == "crash_inject_recover":
                    label = str(step.params.get("crash_label", "action-insert"))
                    apply_state(ws_inc, state)
                    apply_state(ws_shared_a, state)
                    c_inc, _ = run_anneal(
                        anneal_bin,
                        ws_inc,
                        xdg,
                        "local",
                        ["build", "//app:bundle", "--json"],
                        exec_mode="incremental",
                        crash_after=label,
                    )
                    c_sh, _ = run_anneal(
                        anneal_bin,
                        ws_shared_a,
                        xdg,
                        str(shared_store),
                        ["build", "//app:bundle", "--json"],
                        exec_mode="incremental",
                        crash_after=label,
                    )
                    if c_inc.returncode == 0 or c_sh.returncode == 0:
                        record_failure(
                            step,
                            "crash_inject",
                            "crash_did_not_abort",
                            f"ANNEAL_CRASH_AFTER={label} unexpectedly exited 0",
                            {"nonzero_exit": True},
                            {"inc_rc": c_inc.returncode, "shared_rc": c_sh.returncode},
                        )
                        if not continue_on_failure:
                            break
                    expect_self_heal_hit = True

                elif step.op_kind == "sigkill_midflight_recover":
                    apply_state(ws_inc, state)
                    env = sanitized_env(anneal_bin, xdg, "local")
                    proc = subprocess.Popen(
                        [str(anneal_bin), "build", "//app:slow", "--exec-mode", "incremental"],
                        cwd=ws_inc,
                        env=env,
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                    )
                    sandboxes = ws_inc / ".anneal" / "local" / "sandboxes"
                    deadline = time.monotonic() + 10.0
                    started_in_sandbox = False
                    while time.monotonic() < deadline:
                        if proc.poll() is not None:
                            break
                        if sandboxes.is_dir():
                            for entry in sandboxes.iterdir():
                                if (entry / "slow.ready").exists():
                                    started_in_sandbox = True
                                    break
                        if started_in_sandbox:
                            break
                        time.sleep(0.02)
                    try:
                        proc.kill()
                        proc.wait(timeout=5)
                    except Exception:
                        pass

                elif step.op_kind == "gc_sweep":
                    for ws_cur, st_str in ((ws_inc, "local"), (ws_shared_a, str(shared_store))):
                        gc_p, _ = run_anneal(anneal_bin, ws_cur, xdg, st_str, ["cache", "gc"])
                        st_p, _ = run_anneal(anneal_bin, ws_cur, xdg, st_str, ["cache", "stats"])
                        if gc_p.returncode != 0 or st_p.returncode != 0:
                            record_failure(
                                step,
                                "gc",
                                "gc_failed",
                                "cache gc or cache stats returned non-zero",
                                {"gc_rc": 0, "stats_rc": 0},
                                {"gc_rc": gc_p.returncode, "stats_rc": st_p.returncode},
                            )

                # --- 3. Apply state & observe persistent regimes ---
                apply_state(ws_inc, state)
                inc_obs, inc_b_json, _, _ = observe_workspace(
                    anneal_bin, ws_inc, xdg, "local", "incremental"
                )
                if inc_obs != oracle_obs:
                    record_failure(
                        step,
                        "local_incremental",
                        "oracle_divergence",
                        f"local incremental diverged from fresh cold oracle on {step.op_kind}",
                        asdict(oracle_obs),
                        asdict(inc_obs),
                    )
                    if not continue_on_failure:
                        break

                if expect_pure_hit and oracle_obs.bundle_ok:
                    summary = (inc_b_json or {}).get("summary", {})
                    if summary.get("executed", 1) != 0 or summary.get("local_hits", 0) < 1:
                        record_failure(
                            step,
                            "local_incremental",
                            "unexpected_rebuild_on_mtime_touch",
                            "mtime-only touch triggered rebuild instead of local hit",
                            {"executed": 0, "local_hits_gte": 1},
                            {"summary": summary},
                        )
                        if not continue_on_failure:
                            break

                # Shared store: workspace A then workspace B
                apply_state(ws_shared_a, state)
                sa_obs, _, _, _ = observe_workspace(
                    anneal_bin, ws_shared_a, xdg, str(shared_store), "incremental"
                )
                if sa_obs != oracle_obs:
                    record_failure(
                        step,
                        "shared_store_a",
                        "oracle_divergence",
                        f"shared_store_a diverged from fresh cold oracle on {step.op_kind}",
                        asdict(oracle_obs),
                        asdict(sa_obs),
                    )
                    if not continue_on_failure:
                        break

                apply_state(ws_shared_b, state)
                sb_obs, sb_b_json, _, _ = observe_workspace(
                    anneal_bin, ws_shared_b, xdg, str(shared_store), "incremental"
                )
                if sb_obs != oracle_obs:
                    record_failure(
                        step,
                        "shared_store_b",
                        "oracle_divergence",
                        f"shared_store_b diverged from fresh cold oracle on {step.op_kind}",
                        asdict(oracle_obs),
                        asdict(sb_obs),
                    )
                    if not continue_on_failure:
                        break

                # --- 4. Self-heal follow-up check (must hit cleanly after repair!) ---
                if expect_self_heal_hit and oracle_obs.bundle_ok:
                    with tempfile.TemporaryDirectory(prefix="anneal-diff-heal-") as htd:
                        heal_out = Path(htd) / "bundle.out"
                        h_proc, h_json = run_anneal(
                            anneal_bin,
                            ws_inc,
                            xdg,
                            "local",
                            ["build", "//app:bundle", "--out", str(heal_out), "--json"],
                            exec_mode="incremental",
                        )
                        h_sha, _, _ = _sha256_file(heal_out)
                        h_sum = (h_json or {}).get("summary", {})
                        if (
                            h_proc.returncode != 0
                            or h_sha != oracle_obs.bundle_sha256
                            or h_sum.get("executed", 1) != 0
                            or h_sum.get("local_hits", 0) < 1
                        ):
                            record_failure(
                                step,
                                "local_incremental",
                                "self_heal_not_durable",
                                f"follow-up build after {step.op_kind} did not cleanly hit healed local cache",
                                {
                                    "exit": 0,
                                    "bundle_sha256": oracle_obs.bundle_sha256,
                                    "executed": 0,
                                    "local_hits_gte": 1,
                                },
                                {
                                    "exit": h_proc.returncode,
                                    "bundle_sha256": h_sha,
                                    "summary": h_sum,
                                },
                            )
                            if not continue_on_failure:
                                break

                # --- 5. Zero false quarantine invariant on deterministic stores ---
                for reg_name, ws_cur, st_str in (
                    ("local_incremental", ws_inc, "local"),
                    ("shared_store", ws_shared_a, str(shared_store)),
                ):
                    q_rc, q_keys, q_fams = query_quarantine(anneal_bin, ws_cur, xdg, st_str)
                    if q_rc != 0 or q_keys or q_fams:
                        record_failure(
                            step,
                            reg_name,
                            "false_quarantine",
                            f"deterministic store recorded unexpected quarantine after {step.op_kind}",
                            {"rc": 0, "quarantined": [], "families": []},
                            {"rc": q_rc, "quarantined": q_keys, "families": q_fams},
                        )
                        if not continue_on_failure:
                            break
                if failures and not continue_on_failure:
                    break

                # --- 6. Concurrent shared-store wave ---
                if step.op_kind == "concurrent_shared_wave":
                    workers = max(2, min(int(step.params.get("workers", concurrency)), concurrency))
                    with tempfile.TemporaryDirectory(prefix="anneal-diff-conc-") as ctd:
                        croot = Path(ctd)
                        c_store = croot / "store"
                        c_store.mkdir()
                        worker_dirs = []
                        for i in range(workers):
                            wd = croot / f"w{i}"
                            wd.mkdir()
                            apply_state(wd, state)
                            worker_dirs.append(wd)

                        def run_worker(wd: Path) -> Observation:
                            obs, _, _, _ = observe_workspace(
                                anneal_bin, wd, xdg, str(c_store), "incremental"
                            )
                            return obs

                        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
                            worker_obs = list(pool.map(run_worker, worker_dirs))

                        for idx_w, w_obs in enumerate(worker_obs):
                            if w_obs != oracle_obs:
                                record_failure(
                                    step,
                                    f"concurrent_worker_{idx_w}",
                                    "concurrent_oracle_divergence",
                                    "concurrent shared-store worker diverged from fresh cold oracle",
                                    asdict(oracle_obs),
                                    asdict(w_obs),
                                )
                                if not continue_on_failure:
                                    break
                        q_rc, q_keys, q_fams = query_quarantine(
                            anneal_bin, worker_dirs[0], xdg, str(c_store)
                        )
                        if q_rc != 0 or q_keys or q_fams:
                            record_failure(
                                step,
                                "concurrent_shared_store",
                                "false_quarantine",
                                "concurrent deterministic builds caused false quarantine",
                                {"rc": 0, "quarantined": [], "families": []},
                                {"rc": q_rc, "quarantined": q_keys, "families": q_fams},
                            )
                    if failures and not continue_on_failure:
                        break

                # --- 7. Misdeclared determinism challenge & sibling isolation ---
                if step.op_kind == "misdeclared_determinism_check":
                    apply_state(ws_flaky, state)
                    mode = str(step.params.get("challenge_mode", "recheck"))
                    # First build deterministic sibling + misdeclared flaky target.
                    s1_p, s1_j = run_anneal(
                        anneal_bin, ws_flaky, xdg, "local", ["build", "//app:bundle", "--json"]
                    )
                    f1_p, _ = run_anneal(
                        anneal_bin, ws_flaky, xdg, "local", ["build", "//app:flaky", "--json"]
                    )
                    if s1_p.returncode != 0 or f1_p.returncode != 0:
                        record_failure(
                            step,
                            "misdeclared_determinism",
                            "setup_failed",
                            "initial build of //app:bundle or //app:flaky failed",
                            {"bundle_rc": 0, "flaky_rc": 0},
                            {"bundle_rc": s1_p.returncode, "flaky_rc": f1_p.returncode},
                        )
                    else:
                        if mode == "sample100_family":
                            chal_args = [
                                "build",
                                "//app:flaky",
                                "--cache-sample-percent",
                                "100",
                                "--quarantine-family",
                                "--json",
                            ]
                        else:
                            chal_args = ["build", "//app:flaky", "--recheck-cache", "--json"]
                        ch_p, ch_j = run_anneal(anneal_bin, ws_flaky, xdg, "local", chal_args)
                        q_rc, q_keys, q_fams = query_quarantine(anneal_bin, ws_flaky, xdg, "local")
                        # After quarantine, subsequent flaky build must bypass cache (executed >= 1, local_hits == 0).
                        f_after_p, f_after_j = run_anneal(
                            anneal_bin,
                            ws_flaky,
                            xdg,
                            "local",
                            ["build", "//app:flaky", "--json"],
                        )
                        # Sibling deterministic target must still hit cache cleanly!
                        with tempfile.TemporaryDirectory(prefix="anneal-diff-sib-") as sib_td:
                            sib_out = Path(sib_td) / "bundle.out"
                            sib_p, sib_j = run_anneal(
                                anneal_bin,
                                ws_flaky,
                                xdg,
                                "local",
                                ["build", "//app:bundle", "--out", str(sib_out), "--json"],
                            )
                            sib_sha, _, _ = _sha256_file(sib_out)

                        sib_sum = (sib_j or {}).get("summary", {})
                        f_after_sum = (f_after_j or {}).get("summary", {})
                        # Note: if flaky was already quarantined in an earlier step on this
                        # same exact key/family, ch_p may execute cold and succeed instead of
                        # failing with 2, as long as quarantine already exists and cache is bypassed.
                        already_q = len(q_keys) >= 1
                        detected = (ch_p.returncode != 0) or already_q
                        if (
                            not detected
                            or q_rc != 0
                            or len(q_keys) < 1
                            or (mode == "sample100_family" and len(q_fams) < 1)
                            or f_after_p.returncode != 0
                            or f_after_sum.get("local_hits", 1) != 0
                            or sib_p.returncode != 0
                            or sib_sha != oracle_obs.bundle_sha256
                            or sib_sum.get("local_hits", 0) < 1
                        ):
                            record_failure(
                                step,
                                "misdeclared_determinism",
                                "misdeclared_determinism_contract_failed",
                                f"misdeclared determinism check ({mode}) failed quarantine or sibling isolation",
                                {
                                    "quarantined_gte": 1,
                                    "flaky_after_local_hits": 0,
                                    "sibling_bundle_sha256": oracle_obs.bundle_sha256,
                                    "sibling_local_hits_gte": 1,
                                },
                                {
                                    "challenge_rc": ch_p.returncode,
                                    "challenge_json": ch_j,
                                    "q_keys_len": len(q_keys),
                                    "q_fams_len": len(q_fams),
                                    "flaky_after_rc": f_after_p.returncode,
                                    "flaky_after_summary": f_after_sum,
                                    "sibling_rc": sib_p.returncode,
                                    "sibling_sha": sib_sha,
                                    "sibling_summary": sib_sum,
                                    "s1_summary": (s1_j or {}).get("summary", {}),
                                },
                            )
                            if not continue_on_failure:
                                break

                # --- 8. Optional Remote HTTP cache regime ---
                if remote_cfg is not None:
                    shutil.rmtree(ws_remote / ".anneal", ignore_errors=True)
                    apply_state(ws_remote, state)
                    rem_obs, _, _, _ = observe_workspace(
                        anneal_bin,
                        ws_remote,
                        xdg,
                        "local",
                        "hermetic",
                        remote=remote_cfg,
                    )
                    if rem_obs != oracle_obs:
                        record_failure(
                            step,
                            "remote_cache",
                            "oracle_divergence",
                            f"remote cache regime diverged from fresh cold oracle on {step.op_kind}",
                            asdict(oracle_obs),
                            asdict(rem_obs),
                        )
                        if not continue_on_failure:
                            break

                # --- 9. Bounded temp disk check ---
                cur_bytes = dir_size_bytes(root)
                if cur_bytes > peak_temp_bytes:
                    peak_temp_bytes = cur_bytes
                if max_temp_mb > 0 and cur_bytes > max_temp_mb * 1024 * 1024:
                    record_failure(
                        step,
                        "resource_bound",
                        "temp_disk_exceeded",
                        f"temporary workspace exceeded --max-temp-mb ({max_temp_mb} MiB)",
                        {"max_bytes": max_temp_mb * 1024 * 1024},
                        {"actual_bytes": cur_bytes},
                    )
                    break

                prev_state = state
        finally:
            if remote_ctx is not None:
                remote_ctx.close()

    elapsed_ms = round((time.monotonic() - started) * 1000.0, 1)
    stats = {
        "seed": seed,
        "steps_planned": len(plan),
        "op_counts": op_counts,
        "duration_ms": elapsed_ms,
        "peak_temp_bytes": peak_temp_bytes,
        "failures": len(failures),
    }
    return len(failures) == 0, failures, stats


def validate_self() -> int:
    """Validate deterministic planning and schema without executing `anneal`."""
    p1 = plan_sequence(101, 16, ensure_ci_coverage=True)
    p2 = plan_sequence(101, 16, ensure_ci_coverage=True)
    if [s.to_dict() for s in p1] != [s.to_dict() for s in p2]:
        print("ERROR: plan_sequence is not deterministic", file=sys.stderr)
        return EXIT_FAIL
    seen_ops = {s.op_kind for s in p1}
    missing = set(CI_REQUIRED_OPS) - seen_ops
    if missing:
        print(f"ERROR: CI coverage missing required ops: {sorted(missing)}", file=sys.stderr)
        return EXIT_FAIL
    unknown = seen_ops - set(ALL_OP_KINDS)
    if unknown:
        print(f"ERROR: unknown ops generated: {sorted(unknown)}", file=sys.stderr)
        return EXIT_FAIL
    # Verify SplitMix64 golden vector (matches Rust implementation)
    rng = SplitMix64(101)
    first = rng.next_u64()
    if first != 0xD1024A5FAD64D717:
        print(f"ERROR: SplitMix64(101) vector mismatch: {first:#x}", file=sys.stderr)
        return EXIT_FAIL
    print(
        f"differential-integrity validation ok: {len(ALL_OP_KINDS)} ops, "
        f"{len(CI_REQUIRED_OPS)} CI-required ops, deterministic PRNG verified."
    )
    return EXIT_OK


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Continuous differential integrity testing harness for Anneal."
    )
    parser.add_argument(
        "--mode",
        choices=("ci", "stress", "replay"),
        default="ci",
        help="Execution profile: bounded CI regression, longer soak stress, or exact replay.",
    )
    parser.add_argument(
        "--anneal",
        default=None,
        help="Path to the `anneal` binary (defaults to ANNEAL_BIN or target/debug/anneal).",
    )
    parser.add_argument("--seed", type=int, default=None, help="Starting seed (or exact seed for replay).")
    parser.add_argument("--seeds", type=int, default=None, help="Number of seeds to execute.")
    parser.add_argument("--steps", type=int, default=None, help="Steps per seed.")
    parser.add_argument(
        "--duration-secs",
        type=float,
        default=0.0,
        help="Optional wall-clock budget in seconds for stress mode (runs seeds until budget expires).",
    )
    parser.add_argument("--concurrency", type=int, default=3, help="Max concurrent workers in wave steps.")
    parser.add_argument(
        "--remote-cache",
        action="store_true",
        help="Also exercise a live `anneal cache serve` remote cache regime.",
    )
    parser.add_argument(
        "--ci-coverage",
        action="store_true",
        help="Force all CI-required fault classes into the first seed's trace.",
    )
    parser.add_argument(
        "--repro",
        type=Path,
        default=None,
        help="Path to a saved repro JSON file to replay in `--mode replay`.",
    )
    parser.add_argument(
        "--repro-dir",
        type=Path,
        default=None,
        help="Directory where failing repro JSON bundles are written.",
    )
    parser.add_argument(
        "--json-out",
        type=Path,
        default=None,
        help="Write machine-readable JSON summary report to this path.",
    )
    parser.add_argument(
        "--max-temp-mb",
        type=int,
        default=256,
        help="Maximum temporary sandbox disk budget per seed in MiB (default: 256).",
    )
    parser.add_argument(
        "--continue-on-failure",
        action="store_true",
        help="Continue executing remaining steps/seeds after a failure to collect all failure modes.",
    )
    parser.add_argument(
        "--validate-only",
        action="store_true",
        help="Validate planner determinism and operation catalog without invoking `anneal`.",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)

    if args.validate_only:
        return validate_self()

    anneal_bin = resolve_anneal_binary(args.anneal)
    if anneal_bin is None:
        print(
            "ERROR: could not locate `anneal` binary. Pass --anneal <path> or set ANNEAL_BIN.",
            file=sys.stderr,
        )
        return EXIT_INFRA

    all_failures: list[StepFailure] = []
    seed_stats: list[dict[str, Any]] = []
    started = time.monotonic()

    if args.mode == "replay":
        if args.repro is not None:
            bundle = ReproBundle.load(args.repro)
            custom_plan = [PlannedStep.from_dict(d) for d in bundle.steps]
            ok, fails, st = run_seed(
                anneal_bin,
                bundle.seed,
                len(custom_plan),
                ensure_ci_coverage=args.ci_coverage or bundle.ensure_ci_coverage,
                enable_remote=args.remote_cache or bundle.enable_remote,
                concurrency=args.concurrency,
                max_temp_mb=args.max_temp_mb,
                repro_dir=args.repro_dir,
                continue_on_failure=args.continue_on_failure,
                custom_plan=custom_plan,
            )
            seed_stats.append(st)
            all_failures.extend(fails)
        else:
            if args.seed is None:
                print("ERROR: --mode replay requires --repro <file> or --seed <N>", file=sys.stderr)
                return EXIT_INFRA
            steps = args.steps or DEFAULT_CI_STEPS
            ok, fails, st = run_seed(
                anneal_bin,
                args.seed,
                steps,
                ensure_ci_coverage=args.ci_coverage,
                enable_remote=args.remote_cache,
                concurrency=args.concurrency,
                max_temp_mb=args.max_temp_mb,
                repro_dir=args.repro_dir,
                continue_on_failure=args.continue_on_failure,
            )
            seed_stats.append(st)
            all_failures.extend(fails)
    else:
        if args.mode == "ci":
            if args.seed is not None:
                count = args.seeds or 1
                seeds = [args.seed + i for i in range(count)]
            else:
                count = args.seeds or len(DEFAULT_CI_SEEDS)
                seeds = list(DEFAULT_CI_SEEDS[:count])
                while len(seeds) < count:
                    seeds.append(101 + len(seeds) * 101)
            steps = args.steps or DEFAULT_CI_STEPS
            enable_remote = args.remote_cache
        else:
            start_seed = args.seed if args.seed is not None else DEFAULT_STRESS_SEED_START
            count = args.seeds or DEFAULT_STRESS_SEEDS
            seeds = [start_seed + i for i in range(count)]
            steps = args.steps or DEFAULT_STRESS_STEPS
            enable_remote = True if not args.remote_cache else args.remote_cache

        deadline = (
            started + args.duration_secs if args.duration_secs and args.duration_secs > 0 else None
        )

        idx_seed = 0
        while True:
            if idx_seed < len(seeds):
                cur_seed = seeds[idx_seed]
            elif deadline is not None and time.monotonic() < deadline:
                cur_seed = seeds[-1] + (idx_seed - len(seeds) + 1)
            else:
                break
            idx_seed += 1

            force_cov = (idx_seed == 1) and (args.mode == "ci" or args.ci_coverage)
            ok, fails, st = run_seed(
                anneal_bin,
                cur_seed,
                steps,
                ensure_ci_coverage=force_cov,
                enable_remote=enable_remote,
                concurrency=args.concurrency,
                max_temp_mb=args.max_temp_mb,
                repro_dir=args.repro_dir,
                continue_on_failure=args.continue_on_failure,
            )
            seed_stats.append(st)
            all_failures.extend(fails)
            status_tag = "PASS" if ok else f"FAIL ({len(fails)})"
            print(
                f"[differential] seed={cur_seed} steps={steps} {status_tag} "
                f"({st['duration_ms']:.0f}ms, peak_tmp={st['peak_temp_bytes'] // 1024}KiB)"
            )
            if not ok and not args.continue_on_failure:
                break
            if deadline is not None and time.monotonic() >= deadline:
                break

    total_ms = round((time.monotonic() - started) * 1000.0, 1)
    report = {
        "schema_version": 1,
        "mode": args.mode,
        "anneal": str(anneal_bin),
        "ok": len(all_failures) == 0,
        "seeds_run": len(seed_stats),
        "total_failures": len(all_failures),
        "duration_ms": total_ms,
        "seed_stats": seed_stats,
        "failures": [asdict(f) for f in all_failures],
    }

    if args.json_out is not None:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")

    if all_failures:
        print(f"\nDIFFERENTIAL INTEGRITY FAILURES: {len(all_failures)}", file=sys.stderr)
        for f in all_failures:
            print(
                f"  - seed={f.seed} step={f.step} op={f.op_kind} regime={f.regime} "
                f"kind={f.failure_kind}: {f.message}",
                file=sys.stderr,
            )
            if f.replay_command:
                print(f"    replay: {f.replay_command}", file=sys.stderr)
        return EXIT_FAIL

    print(
        f"[differential] OK: {len(seed_stats)} seed(s) passed in {total_ms:.0f}ms "
        f"using {anneal_bin}"
    )
    return EXIT_OK


if __name__ == "__main__":
    raise SystemExit(main())
