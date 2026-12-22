"""Reproducible loopback CI demo for Anneal.

Exercises the existing Anneal CLI (`--json`, `affected --base`, `test --base`,
`doctor --json`, and loopback `anneal cache serve`) against a disposable
multi-package Git fixture with isolated stores and zero external network access.

See docs/benchmarks/ci.md for workload details, trust-tier behavior across
macOS and Linux, and reproduction commands.
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import secrets
import signal
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from collections.abc import Sequence
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[1]
CACHE_NAMESPACE = "ci-demo"
ALL_ACTION_NAMES = (
    "command_test //alpha:test",
    "command_test //beta:test",
    "command_test //core:test",
    "genrule //alpha:artifact",
    "genrule //beta:artifact",
    "genrule //core:artifact",
    "oci_image //dist:bundle",
)
SHELL_ACTION_NAMES = tuple(
    n for n in ALL_ACTION_NAMES if not n.startswith("oci_image ")
)


def _clean_env(manifest: Path | None, host_toolchains: bool) -> dict[str, str]:
    """Return a sanitized environment that never reads global Git/Anneal/proxy state."""
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("ANNEAL_", "GIT_", "CARGO_", "RUSTC_"))
        and k
        not in (
            "RUSTFLAGS",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "NO_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "no_proxy",
        )
    }
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    if manifest is not None:
        env["ANNEAL_TOOLCHAIN_MANIFEST"] = str(manifest)
    elif host_toolchains:
        env["ANNEAL_HOST_TOOLCHAINS"] = "1"
    return env


def _detect_toolchain_manifest(
    explicit: Path | None, force_host: bool
) -> tuple[Path | None, str]:
    """Resolve toolchain source without touching external networks."""
    if force_host:
        return None, "host"
    candidates: list[tuple[Path, str]] = []
    if explicit is not None:
        candidates.append((explicit.resolve(), "nix-manifest"))
    elif os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST"):
        candidates.append(
            (Path(os.environ["ANNEAL_TOOLCHAIN_MANIFEST"]).resolve(), "nix-manifest")
        )
    else:
        repo_manifest = ROOT / "result"
        if repo_manifest.is_file():
            candidates.append((repo_manifest.resolve(), "nix-manifest"))

    for path, mode in candidates:
        try:
            data = json.loads(path.read_text())
            sh_path = (
                data.get("toolchains", {})
                .get("posix-runtime", {})
                .get("tools", {})
                .get("sh")
            )
            if isinstance(sh_path, str) and Path(sh_path).is_file():
                return path, mode
        except (OSError, ValueError):
            if explicit is not None:
                raise RuntimeError(f"invalid toolchain manifest: {path}")
    if explicit is not None:
        raise RuntimeError(
            f"toolchain manifest {explicit} does not provide an executable posix-runtime/sh"
        )
    return None, "host"


def _run(
    cwd: Path,
    args: Sequence[str],
    env: dict[str, str],
    *,
    allowed_rcs: Sequence[int] = (0,),
    timeout: int = 120,
) -> tuple[subprocess.CompletedProcess[str], float]:
    started = time.perf_counter()
    proc = subprocess.run(
        list(args),
        cwd=cwd,
        env=env,
        text=True,
        capture_output=True,
        timeout=timeout,
        check=False,
    )
    elapsed = time.perf_counter() - started
    if proc.returncode not in allowed_rcs:
        raise RuntimeError(
            f"command {list(args)!r} in {cwd} exited {proc.returncode} "
            f"(expected {list(allowed_rcs)})\nstdout:\n{proc.stdout[-2500:]}\n"
            f"stderr:\n{proc.stderr[-2500:]}"
        )
    return proc, elapsed


def _parse_json_output(
    proc: subprocess.CompletedProcess[str], label: str
) -> dict[str, Any]:
    try:
        data = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        raise RuntimeError(
            f"{label}: invalid JSON on stdout: {exc}\nstdout:\n{proc.stdout[-2500:]}\n"
            f"stderr:\n{proc.stderr[-2500:]}"
        ) from exc
    if not isinstance(data, dict):
        raise TypeError(f"{label}: expected JSON object, got {type(data).__name__}")
    return data


def _git_commit(repo: Path, env: dict[str, str], message: str) -> None:
    _run(repo, ["git", "add", "."], env)
    _run(
        repo,
        [
            "git",
            "-c",
            "user.name=anneal-ci-demo",
            "-c",
            "user.email=ci-demo@example.invalid",
            "commit",
            "-q",
            "-m",
            message,
        ],
        env,
    )


def _create_fixture_repo(repo: Path, env: dict[str, str]) -> None:
    """Create a disposable multi-package Git fixture with genrule, command_test, and oci_image."""
    repo.mkdir(parents=True, exist_ok=True)
    _run(repo, ["git", "init", "-b", "main", "-q"], env)

    packages = {
        "core": (
            "genrule(\n"
            '    name = "artifact",\n'
            '    srcs = ["core.txt"],\n'
            '    outs = ["core.out"],\n'
            '    cmd = "cat $(SRCS) > $(OUTS)",\n'
            "    deterministic = True,\n"
            ")\n"
            "command_test(\n"
            '    name = "test",\n'
            '    deps = ["//core:artifact"],\n'
            "    cmd = \"grep -q 'CORE=' $(SRCS)\",\n"
            "    deterministic = True,\n"
            ")\n"
        ),
        "alpha": (
            "genrule(\n"
            '    name = "artifact",\n'
            '    srcs = ["alpha.txt"],\n'
            '    deps = ["//core:artifact"],\n'
            '    outs = ["alpha.out"],\n'
            '    cmd = "cat $(SRCS) > $(OUTS)",\n'
            "    deterministic = True,\n"
            ")\n"
            "command_test(\n"
            '    name = "test",\n'
            '    deps = ["//alpha:artifact"],\n'
            "    cmd = \"grep -q 'CORE=' $(SRCS) && grep -q 'ALPHA=' $(SRCS)\",\n"
            "    deterministic = True,\n"
            ")\n"
        ),
        "beta": (
            "genrule(\n"
            '    name = "artifact",\n'
            '    srcs = ["beta.txt"],\n'
            '    deps = ["//core:artifact"],\n'
            '    outs = ["beta.out"],\n'
            '    cmd = "cat $(SRCS) > $(OUTS)",\n'
            "    deterministic = True,\n"
            ")\n"
            "command_test(\n"
            '    name = "test",\n'
            '    deps = ["//beta:artifact"],\n'
            "    cmd = \"grep -q 'CORE=' $(SRCS) && grep -q 'BETA=' $(SRCS)\",\n"
            "    deterministic = True,\n"
            ")\n"
        ),
        "dist": (
            "oci_image(\n"
            '    name = "bundle",\n'
            '    srcs = ["manifest.txt"],\n'
            '    entrypoint = ["/bin/sh"],\n'
            '    tag = "ci-demo:v1",\n'
            ")\n"
        ),
    }
    for pkg, build_text in packages.items():
        (repo / pkg).mkdir(parents=True, exist_ok=True)
        (repo / pkg / "BUILD").write_text(build_text)

    (repo / "core/core.txt").write_text("CORE=v1\n")
    (repo / "alpha/alpha.txt").write_text("ALPHA=v1\n")
    (repo / "beta/beta.txt").write_text("BETA=v1\n")
    (repo / "dist/manifest.txt").write_text("RELEASE=v1\n")
    _git_commit(repo, env, "initial fixture")


def _clone_checkout(origin: Path, dest: Path, env: dict[str, str]) -> Path:
    _run(origin.parent, ["git", "clone", "-q", str(origin), str(dest)], env)
    return dest


def _count_server_objects(cache_dir: Path) -> tuple[int, int]:
    """Return (action_files, blob_files) stored by `anneal cache serve`."""
    if not cache_dir.exists():
        return 0, 0
    actions = 0
    blobs = 0
    for path in cache_dir.rglob("*"):
        if not path.is_file() or path.name.startswith(".tmp."):
            continue
        parts = path.relative_to(cache_dir).parts
        if "locks" in parts:
            continue
        if "actions" in parts:
            actions += 1
        elif "blobs" in parts:
            blobs += 1
    return actions, blobs


def _http_status(
    url: str,
    *,
    method: str = "GET",
    headers: dict[str, str] | None = None,
    data: bytes | None = None,
    timeout: float = 5.0,
) -> int:
    req = urllib.request.Request(url, data=data, headers=headers or {}, method=method)
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(req, timeout=timeout) as resp:
            return int(resp.status)
    except urllib.error.HTTPError as exc:
        return int(exc.code)


class LoopbackCacheServer:
    """Managed `anneal cache serve` subprocess on 127.0.0.1:0 with guaranteed cleanup."""

    def __init__(
        self,
        cli: Path,
        cache_dir: Path,
        env: dict[str, str],
        *,
        read_only: bool,
        bearer_token: str | None = None,
    ) -> None:
        self.cli = cli
        self.cache_dir = cache_dir
        self.env = env
        self.read_only = read_only
        self.bearer_token = bearer_token
        self.proc: subprocess.Popen[str] | None = None
        self.url: str | None = None
        self.stdout_lines: list[str] = []
        self.stderr_lines: list[str] = []
        self._threads: list[threading.Thread] = []
        self._ready = threading.Event()
        self.exit_code: int | None = None

    def _drain(self, stream: Any, target: list[str], watch_url: bool) -> None:
        try:
            for line in iter(stream.readline, ""):
                text = line.rstrip("\r\n")
                target.append(text)
                if watch_url and self.url is None:
                    for token in text.split():
                        if token.startswith("http://127.0.0.1:"):
                            self.url = token
                            self._ready.set()
                            break
        finally:
            try:
                stream.close()
            except OSError:
                pass
            if watch_url:
                self._ready.set()

    def __enter__(self):
        cmd = [
            str(self.cli),
            "cache",
            "serve",
            "--bind",
            "127.0.0.1:0",
            "--dir",
            str(self.cache_dir),
        ]
        if self.read_only:
            cmd.append("--read-only")
        if self.bearer_token:
            cmd.extend(["--bearer-token", self.bearer_token])

        self.proc = subprocess.Popen(
            cmd,
            env=self.env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
        )
        assert self.proc.stdout is not None and self.proc.stderr is not None
        t_out = threading.Thread(
            target=self._drain,
            args=(self.proc.stdout, self.stdout_lines, True),
            daemon=True,
        )
        t_err = threading.Thread(
            target=self._drain,
            args=(self.proc.stderr, self.stderr_lines, False),
            daemon=True,
        )
        t_out.start()
        t_err.start()
        self._threads = [t_out, t_err]

        if not self._ready.wait(timeout=10.0) or self.url is None:
            self.stop()
            raise RuntimeError(
                "anneal cache serve failed to report listening URL\n"
                f"stdout: {self.stdout_lines}\nstderr: {self.stderr_lines}"
            )

        status = _http_status(f"{self.url}/healthz")
        if status != 200:
            self.stop()
            raise RuntimeError(f"cache server /healthz returned {status}")
        return self

    def stop(self) -> None:
        proc = self.proc
        if proc is None:
            return
        try:
            if proc.poll() is None:
                proc.send_signal(signal.SIGTERM)
                try:
                    proc.wait(timeout=5.0)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=5.0)
            self.exit_code = proc.returncode
        finally:
            for t in self._threads:
                t.join(timeout=2.0)
            self.proc = None

    def __exit__(self, exc_type: object, exc: object, tb: object) -> None:
        self.stop()
        if exc_type is None and self.exit_code != 0:
            raise RuntimeError(
                f"anneal cache serve exited {self.exit_code} on shutdown\n"
                f"stderr: {self.stderr_lines}"
            )


def _summarize_actions(
    actions: Sequence[dict[str, Any]],
) -> tuple[dict[str, int], dict[str, int], dict[str, dict[str, Any]]]:
    cache_counts = {"none": 0, "local": 0, "remote": 0}
    tests = {"passed": 0, "failed": 0}
    by_name: dict[str, dict[str, Any]] = {}
    for row in actions:
        name = row["action"]
        cache = row["cache"]
        if cache not in cache_counts:
            raise RuntimeError(f"unexpected cache value {cache!r} for {name}")
        cache_counts[cache] += 1
        test_exit = row.get("test_exit")
        if test_exit is not None:
            if row["code"] == "ok" and test_exit == 0:
                tests["passed"] += 1
            else:
                tests["failed"] += 1
        by_name[name] = row
    return cache_counts, tests, by_name


def _assert(condition: bool, message: str) -> None:
    if not condition:
        raise RuntimeError(f"CI demo invariant failed: {message}")


def _run_test_phase(
    *,
    phase: str,
    cli: Path,
    checkout: Path,
    store_dir: Path,
    store_label: str,
    remote_url: str,
    remote_dir: Path,
    read_only: bool,
    require_enforced: bool,
    host_toolchains: bool,
    env: dict[str, str],
    base_ref: str | None = None,
    expected_rc: int = 0,
) -> tuple[dict[str, Any], dict[str, Any]]:
    actions_before, blobs_before = _count_server_objects(remote_dir)
    cmd = [
        str(cli),
        "--exec-mode",
        "hermetic",
        "--store-dir",
        str(store_dir),
        "--remote-cache",
        remote_url,
        "--remote-cache-namespace",
        CACHE_NAMESPACE,
    ]
    if read_only:
        cmd.append("--remote-cache-read-only")
    if require_enforced:
        cmd.append("--require-enforced")
    if host_toolchains:
        cmd.append("--host-toolchains")
    cmd.append("test")
    if base_ref is not None:
        cmd.extend(["--base", base_ref])
    else:
        cmd.append("//...")
    cmd.append("--json")

    proc, elapsed = _run(checkout, cmd, env, allowed_rcs=(expected_rc,))
    payload = _parse_json_output(proc, phase)
    actions_after, blobs_after = _count_server_objects(remote_dir)

    _assert(
        payload.get("version") == 1, f"{phase}: expected JSON version 1, got {payload}"
    )
    _assert(
        payload.get("ok") is (expected_rc == 0),
        f"{phase}: expected ok={expected_rc == 0}, got {payload.get('ok')}",
    )

    actions = payload.get("actions", [])
    cache_counts, tests, _ = _summarize_actions(actions)
    remote_stats = payload.get(
        "remote",
        {
            "uploads": 0,
            "downloads": 0,
            "misses": 0,
            "blob_uploads": 0,
            "bytes_uploaded": 0,
            "bytes_downloaded": 0,
        },
    )

    record = {
        "phase": phase,
        "checkout": checkout.name,
        "store": store_label,
        "remote_mode": "read-only" if read_only else "read-write",
        "selector": f"--base {base_ref}" if base_ref else "//...",
        "exit_code": proc.returncode,
        "ok": payload["ok"],
        "wall_s": round(elapsed, 4),
        "demanded": len(actions),
        "cache": cache_counts,
        "tests": tests,
        "remote": remote_stats,
        "server_objects": {
            "actions_before": actions_before,
            "blobs_before": blobs_before,
            "actions_after": actions_after,
            "blobs_after": blobs_after,
        },
    }
    return record, payload


def _run_affected(
    cli: Path, checkout: Path, base_ref: str, env: dict[str, str], phase: str
) -> tuple[dict[str, Any], float]:
    proc, elapsed = _run(
        checkout,
        [str(cli), "affected", "--base", base_ref, "--explain", "--format", "json"],
        env,
    )
    return _parse_json_output(proc, f"{phase}/affected"), round(elapsed, 4)


def run_demo(cli: Path, manifest: Path | None, toolchain_mode: str) -> dict[str, Any]:
    host_toolchains = toolchain_mode == "host"
    base_env = _clean_env(manifest, host_toolchains)

    with tempfile.TemporaryDirectory(prefix="anneal-ci-demo-") as scratch:
        tmp = Path(scratch).resolve()
        origin = tmp / "origin"
        _create_fixture_repo(origin, base_env)

        remote_dir = tmp / "remote-cache"
        store_seed = tmp / "store-seed"

        # Pre-flight `anneal doctor --json` inside the disposable workspace & store.
        doc_proc, doc_wall = _run(
            origin,
            [str(cli), "--store-dir", str(store_seed), "doctor", "--json"],
            base_env,
        )
        doctor = _parse_json_output(doc_proc, "doctor")
        _assert(doctor.get("version") == 1, f"doctor version mismatch: {doctor}")
        _assert(doctor.get("ok") is True, f"doctor not ok: {doctor}")
        _assert(
            Path(doctor["store"]).resolve() == store_seed.resolve(),
            f"doctor used unexpected store {doctor.get('store')!r} != {store_seed}",
        )

        sandbox = str(doctor["sandbox"])
        promotes_shell = sandbox == "enforced" and not host_toolchains
        require_enforced = promotes_shell
        expected_remote_full = len(ALL_ACTION_NAMES) if promotes_shell else 1
        expected_local_only = len(ALL_ACTION_NAMES) - expected_remote_full

        phases: list[dict[str, Any]] = []
        server_checks: dict[str, Any] = {}

        # --- Stage 1: Trusted main-branch CI seeding (read-write server + bearer token) ---
        write_token = secrets.token_hex(16)
        seed_env = dict(base_env, ANNEAL_REMOTE_CACHE_TOKEN=write_token)
        seed_checkout = _clone_checkout(origin, tmp / "seed", base_env)

        with LoopbackCacheServer(
            cli, remote_dir, base_env, read_only=False, bearer_token=write_token
        ) as rw_srv:
            assert rw_srv.url is not None
            probe_hex = "0" * 64
            unauth_status = _http_status(
                f"{rw_srv.url}/{CACHE_NAMESPACE}/blobs/{probe_hex}"
            )
            _assert(
                unauth_status == 401,
                f"expected 401 for unauthenticated cache GET, got {unauth_status}",
            )
            server_checks["rw_healthz"] = 200
            server_checks["rw_unauth_get"] = unauth_status

            rec, payload = _run_test_phase(
                phase="seed_main",
                cli=cli,
                checkout=seed_checkout,
                store_dir=store_seed,
                store_label="store-seed (fresh)",
                remote_url=rw_srv.url,
                remote_dir=remote_dir,
                read_only=False,
                require_enforced=require_enforced,
                host_toolchains=host_toolchains,
                env=seed_env,
            )
            _assert(
                rec["demanded"] == len(ALL_ACTION_NAMES),
                f"seed_main demanded {rec['demanded']}",
            )
            _assert(
                rec["cache"]
                == {"none": len(ALL_ACTION_NAMES), "local": 0, "remote": 0},
                f"seed_main cache counts: {rec['cache']}",
            )
            _assert(
                rec["tests"] == {"passed": 3, "failed": 0},
                f"seed_main tests: {rec['tests']}",
            )
            _assert(
                rec["remote"]["uploads"] == expected_remote_full,
                f"seed_main remote uploads {rec['remote']['uploads']} != {expected_remote_full}",
            )
            _assert(
                rec["server_objects"]["actions_after"] == expected_remote_full,
                f"server stored {rec['server_objects']['actions_after']} actions != {expected_remote_full}",
            )
            expected_min_blobs = 5 if promotes_shell else 1
            _assert(
                rec["server_objects"]["blobs_after"] >= expected_min_blobs,
                f"server stored too few blobs ({rec['server_objects']['blobs_after']} < {expected_min_blobs}): {rec['server_objects']}",
            )
            _assert(
                rec["remote"]["bytes_uploaded"] > 0,
                f"seed_main reported zero bytes_uploaded: {rec['remote']}",
            )
            seeded_actions = rec["server_objects"]["actions_after"]
            seeded_blobs = rec["server_objects"]["blobs_after"]
            phases.append(rec)

        # --- Stage 2: Untrusted / consumer CI (read-only server, NO write token) ---
        with LoopbackCacheServer(
            cli, remote_dir, base_env, read_only=True, bearer_token=None
        ) as ro_srv:
            assert ro_srv.url is not None
            probe_hex = "0" * 64
            put_status = _http_status(
                f"{ro_srv.url}/{CACHE_NAMESPACE}/actions/{probe_hex}",
                method="PUT",
                headers={"Content-Length": "2"},
                data=b"{}",
            )
            _assert(
                put_status == 403,
                f"expected 403 for PUT on read-only server, got {put_status}",
            )
            server_checks["ro_healthz"] = 200
            server_checks["ro_put_rejected"] = put_status

            def assert_server_unchanged(record: dict[str, Any]) -> None:
                so = record["server_objects"]
                _assert(
                    record["remote"]["uploads"] == 0,
                    f"{record['phase']}: read-only consumer reported remote uploads={record['remote']['uploads']}",
                )
                _assert(
                    so["actions_after"] == seeded_actions
                    and so["blobs_after"] == seeded_blobs,
                    f"{record['phase']}: read-only server object count mutated: {so}",
                )

            # 2a. Fresh checkout + brand-new empty local store + read-only remote cache.
            consumer_remote = _clone_checkout(origin, tmp / "consumer-remote", base_env)
            store_consumer_remote = tmp / "store-consumer-remote"
            rec, payload = _run_test_phase(
                phase="fresh_ro_remote",
                cli=cli,
                checkout=consumer_remote,
                store_dir=store_consumer_remote,
                store_label="store-consumer-remote (empty)",
                remote_url=ro_srv.url,
                remote_dir=remote_dir,
                read_only=True,
                require_enforced=require_enforced,
                host_toolchains=host_toolchains,
                env=base_env,
            )
            _, _, by_name = _summarize_actions(payload["actions"])
            _assert(
                rec["demanded"] == len(ALL_ACTION_NAMES),
                f"fresh_ro_remote demanded {rec['demanded']}",
            )
            _assert(
                rec["cache"]
                == {
                    "remote": expected_remote_full,
                    "local": 0,
                    "none": expected_local_only,
                },
                f"fresh_ro_remote cache counts: {rec['cache']}",
            )
            _assert(
                by_name["oci_image //dist:bundle"]["cache"] == "remote",
                "oci_image //dist:bundle must hit loopback remote cache",
            )
            if promotes_shell:
                for name in SHELL_ACTION_NAMES:
                    _assert(
                        by_name[name]["cache"] == "remote",
                        f"enforced host expected remote hit for {name}",
                    )
            _assert(
                rec["remote"]["downloads"] == expected_remote_full,
                f"fresh_ro_remote downloads {rec['remote']['downloads']} != {expected_remote_full}",
            )
            _assert(
                rec["tests"] == {"passed": 3, "failed": 0},
                f"fresh_ro_remote tests: {rec['tests']}",
            )
            assert_server_unchanged(rec)
            phases.append(rec)

            # 2b. Unchanged repeat in the now-warm consumer store.
            rec, _ = _run_test_phase(
                phase="noop_main",
                cli=cli,
                checkout=consumer_remote,
                store_dir=store_consumer_remote,
                store_label="store-consumer-remote (warm)",
                remote_url=ro_srv.url,
                remote_dir=remote_dir,
                read_only=True,
                require_enforced=require_enforced,
                host_toolchains=host_toolchains,
                env=base_env,
            )
            _assert(
                rec["cache"]
                == {"none": 0, "local": len(ALL_ACTION_NAMES), "remote": 0},
                f"noop_main expected 100% local hits: {rec['cache']}",
            )
            assert_server_unchanged(rec)
            phases.append(rec)

            # 2c. Fresh checkout reusing the seeded disposable store (covers Local-tier reuse on macOS).
            consumer_seeded = _clone_checkout(origin, tmp / "consumer-seeded", base_env)
            rec, _ = _run_test_phase(
                phase="fresh_seeded_store",
                cli=cli,
                checkout=consumer_seeded,
                store_dir=store_seed,
                store_label="store-seed (reused)",
                remote_url=ro_srv.url,
                remote_dir=remote_dir,
                read_only=True,
                require_enforced=require_enforced,
                host_toolchains=host_toolchains,
                env=base_env,
            )
            _assert(
                rec["cache"]
                == {"none": 0, "local": len(ALL_ACTION_NAMES), "remote": 0},
                f"fresh_seeded_store expected 100% local hits: {rec['cache']}",
            )
            _assert(
                rec["tests"] == {"passed": 3, "failed": 0},
                f"fresh_seeded_store tests: {rec['tests']}",
            )
            assert_server_unchanged(rec)
            phases.append(rec)

            # 2d. Unchanged PR check (`--base origin/main` with zero edits).
            aff, aff_s = _run_affected(
                cli, consumer_seeded, "origin/main", base_env, "pr_unchanged"
            )
            _assert(
                aff["targets"] == [] and aff["changed_files"] == [],
                f"pr_unchanged affected: {aff}",
            )
            _assert(
                aff["workspace_wide"] is False, f"pr_unchanged workspace_wide: {aff}"
            )
            rec, _ = _run_test_phase(
                phase="pr_unchanged",
                cli=cli,
                checkout=consumer_seeded,
                store_dir=store_seed,
                store_label="store-seed (reused)",
                remote_url=ro_srv.url,
                remote_dir=remote_dir,
                read_only=True,
                require_enforced=require_enforced,
                host_toolchains=host_toolchains,
                env=base_env,
                base_ref="origin/main",
            )
            _assert(
                rec["demanded"] == 0, f"pr_unchanged demanded {rec['demanded']} != 0"
            )
            rec["affected"] = {
                "targets": aff["targets"],
                "changed_files": aff["changed_files"],
                "workspace_wide": aff["workspace_wide"],
                "wall_s": aff_s,
            }
            assert_server_unchanged(rec)
            phases.append(rec)

            # 2e. Narrow leaf edit (`alpha/alpha.txt` -> passing PR).
            pr_alpha = _clone_checkout(origin, tmp / "pr-alpha", base_env)
            _run(pr_alpha, ["git", "checkout", "-q", "-b", "pr-alpha"], base_env)
            (pr_alpha / "alpha/alpha.txt").write_text("ALPHA=v2\n")
            _git_commit(pr_alpha, base_env, "update alpha")
            aff, aff_s = _run_affected(
                cli, pr_alpha, "origin/main", base_env, "pr_alpha_pass"
            )
            _assert(
                aff["workspace_wide"] is False, f"pr_alpha_pass workspace_wide: {aff}"
            )
            _assert(
                aff["changed_files"] == ["alpha/alpha.txt"],
                f"pr_alpha_pass changed: {aff}",
            )
            _assert(
                aff["targets"] == ["//alpha:artifact", "//alpha:test"],
                f"pr_alpha_pass targets: {aff['targets']}",
            )
            pr_alpha_store = tmp / "store-pr-alpha" if promotes_shell else store_seed
            pr_alpha_store_label = (
                "store-pr-alpha (empty)" if promotes_shell else "store-seed (reused)"
            )
            expected_dep_cache = "remote" if promotes_shell else "local"
            rec, payload = _run_test_phase(
                phase="pr_alpha_pass",
                cli=cli,
                checkout=pr_alpha,
                store_dir=pr_alpha_store,
                store_label=pr_alpha_store_label,
                remote_url=ro_srv.url,
                remote_dir=remote_dir,
                read_only=True,
                require_enforced=require_enforced,
                host_toolchains=host_toolchains,
                env=base_env,
                base_ref="origin/main",
            )
            _, _, by_name = _summarize_actions(payload["actions"])
            _assert(
                set(by_name)
                == {
                    "genrule //core:artifact",
                    "genrule //alpha:artifact",
                    "command_test //alpha:test",
                },
                f"pr_alpha_pass actions: {sorted(by_name)}",
            )
            _assert(
                by_name["genrule //core:artifact"]["cache"] == expected_dep_cache,
                f"pr_alpha_pass core dep cache {by_name['genrule //core:artifact']['cache']!r} != {expected_dep_cache!r}",
            )
            _assert(
                by_name["genrule //alpha:artifact"]["cache"] == "none"
                and by_name["command_test //alpha:test"]["cache"] == "none",
                f"pr_alpha_pass alpha actions should execute: {by_name}",
            )
            _assert(
                rec["tests"] == {"passed": 1, "failed": 0},
                f"pr_alpha_pass tests: {rec['tests']}",
            )
            rec["affected"] = {
                "targets": aff["targets"],
                "changed_files": aff["changed_files"],
                "workspace_wide": aff["workspace_wide"],
                "wall_s": aff_s,
            }
            assert_server_unchanged(rec)
            phases.append(rec)

            # 2f. Shared upstream edit (`core/core.txt` -> transitive alpha + beta, excludes dist).
            pr_core = _clone_checkout(origin, tmp / "pr-core", base_env)
            _run(pr_core, ["git", "checkout", "-q", "-b", "pr-core"], base_env)
            (pr_core / "core/core.txt").write_text("CORE=v2\n")
            _git_commit(pr_core, base_env, "update core")
            aff, aff_s = _run_affected(
                cli, pr_core, "origin/main", base_env, "pr_core_pass"
            )
            expected_core_targets = [
                "//alpha:artifact",
                "//alpha:test",
                "//beta:artifact",
                "//beta:test",
                "//core:artifact",
                "//core:test",
            ]
            _assert(
                aff["workspace_wide"] is False, f"pr_core_pass workspace_wide: {aff}"
            )
            _assert(
                aff["targets"] == expected_core_targets,
                f"pr_core_pass targets: {aff['targets']}",
            )
            pr_core_store = tmp / "store-pr-core" if promotes_shell else store_seed
            pr_core_store_label = (
                "store-pr-core (empty)" if promotes_shell else "store-seed (reused)"
            )
            rec, payload = _run_test_phase(
                phase="pr_core_pass",
                cli=cli,
                checkout=pr_core,
                store_dir=pr_core_store,
                store_label=pr_core_store_label,
                remote_url=ro_srv.url,
                remote_dir=remote_dir,
                read_only=True,
                require_enforced=require_enforced,
                host_toolchains=host_toolchains,
                env=base_env,
                base_ref="origin/main",
            )
            _, _, by_name = _summarize_actions(payload["actions"])
            _assert(
                set(by_name) == set(SHELL_ACTION_NAMES),
                f"pr_core_pass actions: {sorted(by_name)}",
            )
            _assert(
                rec["cache"] == {"none": 6, "local": 0, "remote": 0},
                f"pr_core_pass cache counts: {rec['cache']}",
            )
            _assert(
                rec["tests"] == {"passed": 3, "failed": 0},
                f"pr_core_pass tests: {rec['tests']}",
            )
            rec["affected"] = {
                "targets": aff["targets"],
                "changed_files": aff["changed_files"],
                "workspace_wide": aff["workspace_wide"],
                "wall_s": aff_s,
            }
            assert_server_unchanged(rec)
            phases.append(rec)

            # 2g. Narrow failing PR (`alpha/alpha.txt` broken -> exit 1, ok=false, test_failed).
            pr_fail = _clone_checkout(origin, tmp / "pr-alpha-fail", base_env)
            _run(pr_fail, ["git", "checkout", "-q", "-b", "pr-alpha-fail"], base_env)
            (pr_fail / "alpha/alpha.txt").write_text("BROKEN=v1\n")
            _git_commit(pr_fail, base_env, "break alpha")
            aff, aff_s = _run_affected(
                cli, pr_fail, "origin/main", base_env, "pr_alpha_fail"
            )
            _assert(
                aff["targets"] == ["//alpha:artifact", "//alpha:test"],
                f"pr_alpha_fail targets: {aff['targets']}",
            )
            pr_fail_store = tmp / "store-pr-fail" if promotes_shell else store_seed
            pr_fail_store_label = (
                "store-pr-fail (empty)" if promotes_shell else "store-seed (reused)"
            )
            rec, payload = _run_test_phase(
                phase="pr_alpha_fail",
                cli=cli,
                checkout=pr_fail,
                store_dir=pr_fail_store,
                store_label=pr_fail_store_label,
                remote_url=ro_srv.url,
                remote_dir=remote_dir,
                read_only=True,
                require_enforced=require_enforced,
                host_toolchains=host_toolchains,
                env=base_env,
                base_ref="origin/main",
                expected_rc=1,
            )
            _, _, by_name = _summarize_actions(payload["actions"])
            _assert(
                set(by_name)
                == {
                    "genrule //core:artifact",
                    "genrule //alpha:artifact",
                    "command_test //alpha:test",
                },
                f"pr_alpha_fail actions: {sorted(by_name)}",
            )
            _assert(
                by_name["genrule //core:artifact"]["cache"] == expected_dep_cache
                and by_name["genrule //core:artifact"]["code"] == "ok",
                f"pr_alpha_fail core dep unexpected: {by_name['genrule //core:artifact']}",
            )
            _assert(
                by_name["genrule //alpha:artifact"]["code"] == "ok",
                f"pr_alpha_fail alpha artifact unexpected: {by_name['genrule //alpha:artifact']}",
            )
            _assert(
                by_name["command_test //alpha:test"]["code"] == "test_failed"
                and by_name["command_test //alpha:test"]["test_exit"] == 1
                and by_name["command_test //alpha:test"]["cache"] == "none",
                f"pr_alpha_fail alpha test unexpected: {by_name['command_test //alpha:test']}",
            )
            _assert(
                rec["tests"] == {"passed": 0, "failed": 1},
                f"pr_alpha_fail tests: {rec['tests']}",
            )
            rec["affected"] = {
                "targets": aff["targets"],
                "changed_files": aff["changed_files"],
                "workspace_wide": aff["workspace_wide"],
                "wall_s": aff_s,
            }
            assert_server_unchanged(rec)
            phases.append(rec)

            # 2h. Promotable edit (`dist/manifest.txt`) under read-only consumer -> proves
            # `--remote-cache-read-only` + `--read-only` server block uploads even on macOS.
            pr_dist = _clone_checkout(origin, tmp / "pr-dist", base_env)
            _run(pr_dist, ["git", "checkout", "-q", "-b", "pr-dist"], base_env)
            (pr_dist / "dist/manifest.txt").write_text("RELEASE=v2\n")
            _git_commit(pr_dist, base_env, "update dist manifest")
            aff, aff_s = _run_affected(
                cli, pr_dist, "origin/main", base_env, "pr_dist_ro"
            )
            _assert(
                aff["targets"] == ["//dist:bundle"],
                f"pr_dist_ro targets: {aff['targets']}",
            )
            rec, payload = _run_test_phase(
                phase="pr_dist_ro",
                cli=cli,
                checkout=pr_dist,
                store_dir=tmp / "store-pr-dist",
                store_label="store-pr-dist (empty)",
                remote_url=ro_srv.url,
                remote_dir=remote_dir,
                read_only=True,
                require_enforced=require_enforced,
                host_toolchains=host_toolchains,
                env=base_env,
                base_ref="origin/main",
            )
            _, _, by_name = _summarize_actions(payload["actions"])
            _assert(
                set(by_name) == {"oci_image //dist:bundle"}
                and by_name["oci_image //dist:bundle"]["cache"] == "none",
                f"pr_dist_ro actions: {by_name}",
            )
            rec["affected"] = {
                "targets": aff["targets"],
                "changed_files": aff["changed_files"],
                "workspace_wide": aff["workspace_wide"],
                "wall_s": aff_s,
            }
            assert_server_unchanged(rec)
            phases.append(rec)

    by_phase = {p["phase"]: p for p in phases}
    seed = by_phase["seed_main"]
    fresh_ro = by_phase["fresh_ro_remote"]
    fresh_seeded = by_phase["fresh_seeded_store"]
    noop = by_phase["noop_main"]
    pr_alpha_rec = by_phase["pr_alpha_pass"]

    def _ratio(num: float, den: float) -> float | None:
        return round(num / den, 2) if den > 0 else None

    comparisons = {
        "seed_vs_fresh_ro_remote": {
            "seed_wall_s": seed["wall_s"],
            "fresh_ro_remote_wall_s": fresh_ro["wall_s"],
            "speedup_x": _ratio(seed["wall_s"], fresh_ro["wall_s"]),
            "seed_executed": seed["cache"]["none"],
            "fresh_ro_remote_hits": fresh_ro["cache"]["remote"],
            "fresh_ro_executed": fresh_ro["cache"]["none"],
        },
        "seed_vs_fresh_seeded_store": {
            "seed_wall_s": seed["wall_s"],
            "fresh_seeded_store_wall_s": fresh_seeded["wall_s"],
            "speedup_x": _ratio(seed["wall_s"], fresh_seeded["wall_s"]),
            "seed_executed": seed["cache"]["none"],
            "fresh_seeded_local_hits": fresh_seeded["cache"]["local"],
            "fresh_seeded_executed": fresh_seeded["cache"]["none"],
        },
        "seed_vs_noop": {
            "seed_wall_s": seed["wall_s"],
            "noop_wall_s": noop["wall_s"],
            "speedup_x": _ratio(seed["wall_s"], noop["wall_s"]),
        },
        "full_vs_narrow_alpha_pr": {
            "full_demanded": seed["demanded"],
            "narrow_demanded": pr_alpha_rec["demanded"],
            "actions_skipped": seed["demanded"] - pr_alpha_rec["demanded"],
            "full_executed": seed["cache"]["none"],
            "narrow_executed": pr_alpha_rec["cache"]["none"],
            "narrow_cached": pr_alpha_rec["cache"]["local"]
            + pr_alpha_rec["cache"]["remote"],
            "full_wall_s": seed["wall_s"],
            "narrow_wall_s": pr_alpha_rec["wall_s"],
            "narrow_affected_wall_s": pr_alpha_rec["affected"]["wall_s"],
            "speedup_x": _ratio(seed["wall_s"], pr_alpha_rec["wall_s"]),
        },
    }

    return {
        "ok": True,
        "meta": {
            "anneal": str(cli),
            "platform": f"{platform.system().lower()}-{platform.machine().lower()}",
            "sandbox": sandbox,
            "filesystem": doctor.get("filesystem"),
            "toolchain_mode": toolchain_mode,
            "promotes_shell_actions": promotes_shell,
            "require_enforced": require_enforced,
            "doctor_wall_s": round(doc_wall, 4),
            "server_checks": server_checks,
        },
        "phases": phases,
        "comparisons": comparisons,
    }


def _print_table(report: dict[str, Any]) -> None:
    meta = report["meta"]
    print("Anneal reproducible CI demo")
    print(
        f"  platform={meta['platform']}  sandbox={meta['sandbox']}  "
        f"fs={meta['filesystem']}  toolchains={meta['toolchain_mode']}  "
        f"promotes_shell={meta['promotes_shell_actions']}  "
        f"require_enforced={meta['require_enforced']}"
    )
    print(
        f"  server_checks={meta['server_checks']}  doctor_wall_s={meta['doctor_wall_s']:.4f}"
    )
    print()

    header = (
        f"{'Phase':<20} {'Selector':<20} {'OK':<5} {'Act':>3} "
        f"{'None':>4} {'Loc':>4} {'Rem':>4} {'Up':>3} {'Dn':>3} {'Wall(s)':>8}"
    )
    print(header)
    print("-" * len(header))
    for p in report["phases"]:
        c = p["cache"]
        r = p["remote"]
        verdict = "pass" if p["ok"] else f"rc={p['exit_code']}"
        print(
            f"{p['phase']:<20} {p['selector']:<20} {verdict:<5} {p['demanded']:>3} "
            f"{c['none']:>4} {c['local']:>4} {c['remote']:>4} "
            f"{r['uploads']:>3} {r['downloads']:>3} {p['wall_s']:>8.4f}"
        )

    cmp = report["comparisons"]
    print()
    print("Comparisons (observational wall times; no timing gates):")
    s_ro = cmp["seed_vs_fresh_ro_remote"]
    print(
        f"  seed -> fresh_ro_remote:    {s_ro['seed_wall_s']:.4f}s -> "
        f"{s_ro['fresh_ro_remote_wall_s']:.4f}s ({s_ro['speedup_x']}x), "
        f"remote hits={s_ro['fresh_ro_remote_hits']}, executed={s_ro['fresh_ro_executed']}"
    )
    s_sd = cmp["seed_vs_fresh_seeded_store"]
    print(
        f"  seed -> fresh_seeded_store: {s_sd['seed_wall_s']:.4f}s -> "
        f"{s_sd['fresh_seeded_store_wall_s']:.4f}s ({s_sd['speedup_x']}x), "
        f"local hits={s_sd['fresh_seeded_local_hits']}, executed={s_sd['fresh_seeded_executed']}"
    )
    f_na = cmp["full_vs_narrow_alpha_pr"]
    print(
        f"  full //... -> narrow alpha: demanded {f_na['full_demanded']} -> {f_na['narrow_demanded']} "
        f"(skipped {f_na['actions_skipped']}), executed {f_na['full_executed']} -> {f_na['narrow_executed']} "
        f"(cached {f_na['narrow_cached']}), wall {f_na['full_wall_s']:.4f}s -> {f_na['narrow_wall_s']:.4f}s "
        f"({f_na['speedup_x']}x)"
    )
    print()
    print(
        "PASS: all CI demo verdicts, narrowing, cache counts, and read-only invariants verified."
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target"))
    parser.add_argument(
        "--anneal",
        type=Path,
        default=target / "debug/anneal",
        help="Path to the anneal binary (default: target/debug/anneal)",
    )
    parser.add_argument(
        "--toolchain-manifest",
        type=Path,
        default=None,
        help="Optional Nix toolchain manifest JSON (defaults to ANNEAL_TOOLCHAIN_MANIFEST or repo ./result)",
    )
    parser.add_argument(
        "--host-toolchains",
        action="store_true",
        help="Force host PATH toolchain probing instead of a Nix toolchain manifest",
    )
    parser.add_argument(
        "--format",
        choices=("table", "json"),
        default="table",
        help="Output format (default: table)",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Shorthand for --format json",
    )
    args = parser.parse_args()

    cli = args.anneal.resolve()
    if not cli.is_file():
        parser.error(f"anneal binary not found at {cli}")

    manifest, toolchain_mode = _detect_toolchain_manifest(
        args.toolchain_manifest, args.host_toolchains
    )
    report = run_demo(cli, manifest, toolchain_mode)
    if args.json or args.format == "json":
        print(json.dumps(report, indent=2))
    else:
        _print_table(report)
    return 0


def _handle_sigterm(_signum: int, _frame: Any) -> None:
    raise SystemExit(143)


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, _handle_sigterm)
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit(130)
