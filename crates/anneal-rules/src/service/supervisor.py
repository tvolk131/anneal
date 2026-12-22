"""In-sandbox service graph supervisor for Anneal service-backed tests.

Runs inside the single sealed sandbox invocation (`bwrap --unshare-net` on
Linux, `sandbox-exec` on macOS) with the toolchain Python in isolated mode
(`python3 -I -S -B`). Starts services in topological order, waits for declared
readiness checks, monitors liveness while the test executes, surfaces bounded
service logs on any failure or crash, and tears down every service in reverse
order on exit, timeout, or signal cancellation.
"""

import errno
import http.client
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import subprocess
import sys
import time

VAR_RE = re.compile(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}")
LOG_TAIL_LINES = 120
LOG_TAIL_BYTES = 16 * 1024

_cancelled_signal = None


class _Cancelled(Exception):
    pass


def _handle_signal(signum, _frame):
    global _cancelled_signal
    _cancelled_signal = signum
    raise _Cancelled(f"received signal {signum}")


def _expand_vars(text, env_map):
    def repl(match):
        key = match.group(1)
        return env_map.get(key, match.group(0))

    return VAR_RE.sub(repl, text)


def _read_log_tail(log_path):
    try:
        raw = Path(log_path).read_bytes()
    except OSError:
        return "(no log output)"
    if not raw:
        return "(empty)"
    text = raw.decode("utf-8", errors="replace")
    lines = text.splitlines()
    if len(lines) > LOG_TAIL_LINES:
        lines = ["[... truncated ...]"] + lines[-LOG_TAIL_LINES:]
    joined = "\n".join(lines)
    if len(joined.encode("utf-8")) > LOG_TAIL_BYTES:
        encoded = joined.encode("utf-8")[-LOG_TAIL_BYTES:]
        joined = "[... truncated ...]\n" + encoded.decode("utf-8", errors="replace")
    return joined


def _dump_service_logs(started, header):
    sys.stderr.write(f"\n=== {header} ===\n")
    for entry in started:
        if entry["log_fh"] is not None:
            try:
                entry["log_fh"].flush()
            except OSError:
                pass
        rc = entry["proc"].poll()
        status = "running" if rc is None else f"exited({rc})"
        sys.stderr.write(
            f"\n--- anneal service log: {entry['label']} ({status}) ---\n"
            f"{_read_log_tail(entry['log_path'])}\n"
        )
    sys.stderr.flush()


class _UnixHTTPConnection(http.client.HTTPConnection):
    def __init__(self, sock_path, timeout=1.0):
        super().__init__("localhost", timeout=timeout)
        self._sock_path = sock_path

    def connect(self):
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(self.timeout)
        sock.connect(self._sock_path)
        self.sock = sock


def _probe_unix_socket(sock_path, timeout_s):
    if not os.path.exists(sock_path):
        return False, f"unix socket {sock_path!r} does not exist yet"
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(timeout_s)
    try:
        sock.connect(sock_path)
        return True, None
    except OSError as exc:
        return False, f"unix socket connect {sock_path!r}: {exc}"
    finally:
        sock.close()


def _probe_tcp(host, port, timeout_s):
    try:
        with socket.create_connection((host, port), timeout=timeout_s):
            return True, None
    except OSError as exc:
        return False, f"tcp connect {host}:{port}: {exc}"


def _probe_http(conn, path, method, expected_status, expect_body, headers):
    try:
        conn.request(method, path, headers=headers)
        resp = conn.getresponse()
        body = resp.read().decode("utf-8", errors="replace")
        status = resp.status
        if expected_status is not None:
            if status != expected_status:
                return False, f"http {method} {path} returned {status}, expected {expected_status}"
        elif not (200 <= status < 300):
            return False, f"http {method} {path} returned {status}, expected 2xx"
        if expect_body is not None and expect_body not in body:
            return False, f"http {method} {path} body did not contain {expect_body!r}"
        return True, None
    except Exception as exc:
        return False, f"http {method} {path}: {exc}"
    finally:
        try:
            conn.close()
        except Exception:
            pass


def _probe_redis_ping_unix(sock_path, timeout_s):
    if not os.path.exists(sock_path):
        return False, f"redis unix socket {sock_path!r} does not exist yet"
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(timeout_s)
    try:
        sock.connect(sock_path)
        sock.sendall(b"*1\r\n$4\r\nPING\r\n")
        resp = sock.recv(64)
        if resp.startswith(b"+PONG"):
            return True, None
        return False, f"redis ping unexpected reply: {resp!r}"
    except OSError as exc:
        return False, f"redis unix ping {sock_path!r}: {exc}"
    finally:
        sock.close()


def _probe_redis_ping_tcp(host, port, timeout_s):
    try:
        with socket.create_connection((host, port), timeout=timeout_s) as sock:
            sock.settimeout(timeout_s)
            sock.sendall(b"*1\r\n$4\r\nPING\r\n")
            resp = sock.recv(64)
            if resp.startswith(b"+PONG"):
                return True, None
            return False, f"redis ping unexpected reply: {resp!r}"
    except OSError as exc:
        return False, f"redis tcp ping {host}:{port}: {exc}"


def _run_readiness_probe(readiness, svc_env, cwd, sh_bin, timeout_s):
    kind = readiness["kind"]
    if kind == "none":
        return True, None
    if kind == "unix_socket":
        sock_path = _expand_vars(readiness.get("socket") or "${ANNEAL_SERVICE_SOCK}", svc_env)
        return _probe_unix_socket(sock_path, timeout_s)
    if kind == "tcp":
        return _probe_tcp(readiness["host"], int(readiness["port"]), timeout_s)
    if kind == "http_unix":
        sock_path = _expand_vars(readiness.get("socket") or "${ANNEAL_SERVICE_SOCK}", svc_env)
        if not os.path.exists(sock_path):
            return False, f"http unix socket {sock_path!r} does not exist yet"
        conn = _UnixHTTPConnection(sock_path, timeout=timeout_s)
        headers = {k: _expand_vars(v, svc_env) for k, v in readiness.get("headers", {}).items()}
        return _probe_http(
            conn,
            _expand_vars(readiness["path"], svc_env),
            readiness["method"],
            readiness.get("status"),
            readiness.get("expect_body"),
            headers,
        )
    if kind == "http_tcp":
        conn = http.client.HTTPConnection(readiness["host"], int(readiness["port"]), timeout=timeout_s)
        headers = {k: _expand_vars(v, svc_env) for k, v in readiness.get("headers", {}).items()}
        return _probe_http(
            conn,
            _expand_vars(readiness["path"], svc_env),
            readiness["method"],
            readiness.get("status"),
            readiness.get("expect_body"),
            headers,
        )
    if kind == "redis_ping_unix":
        sock_path = _expand_vars(readiness.get("socket") or "${ANNEAL_SERVICE_SOCK}", svc_env)
        return _probe_redis_ping_unix(sock_path, timeout_s)
    if kind == "redis_ping_tcp":
        return _probe_redis_ping_tcp(readiness["host"], int(readiness["port"]), timeout_s)
    if kind == "file":
        path = Path(_expand_vars(readiness["path"], svc_env))
        if not path.is_absolute():
            path = Path(cwd) / path
        if not path.is_file():
            return False, f"readiness file {str(path)!r} does not exist yet"
        contains = readiness.get("contains")
        if contains is not None:
            try:
                content = path.read_text(encoding="utf-8", errors="replace")
            except OSError as exc:
                return False, f"reading {str(path)!r}: {exc}"
            if contains not in content:
                return False, f"readiness file {str(path)!r} does not contain {contains!r}"
        return True, None
    if kind == "command":
        if readiness.get("shell"):
            argv = [sh_bin, "-c", _expand_vars(readiness["argv"][0], svc_env)]
        else:
            argv = [_expand_vars(a, svc_env) for a in readiness["argv"]]
        try:
            res = subprocess.run(
                argv,
                cwd=str(cwd),
                env=svc_env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                timeout=timeout_s,
            )
            if res.returncode == 0:
                return True, None
            err = (res.stderr or res.stdout).decode("utf-8", errors="replace").strip()
            return False, f"probe exited {res.returncode}" + (f": {err[:240]}" if err else "")
        except subprocess.TimeoutExpired:
            return False, f"probe command timed out after {timeout_s:.2f}s"
        except OSError as exc:
            return False, f"probe command spawn failed: {exc}"
    return False, f"unknown readiness kind {kind!r}"


def _terminate_proc(proc, shutdown_timeout_s):
    if proc is None or proc.poll() is not None:
        return
    try:
        proc.terminate()
    except OSError:
        return
    deadline = time.monotonic() + shutdown_timeout_s
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            return
        time.sleep(0.01)
    try:
        proc.kill()
    except OSError:
        pass
    try:
        proc.wait(timeout=1.0)
    except Exception:
        pass


def _build_service_argv(svc, work_root, state_dir, sock_path, svc_env, sh_bin):
    launch = svc["launch"]
    kind = launch["kind"]
    if kind == "executable":
        exe = (work_root / svc["stage_dir"] / launch["rel_path"]).resolve()
        return [str(exe)] + [_expand_vars(a, svc_env) for a in launch["args"]]
    if kind == "command":
        return [sh_bin, "-c", _expand_vars(launch["cmd"], svc_env)]
    if kind == "preset_redis":
        argv = [
            "redis-server",
            "--daemonize",
            "no",
            "--save",
            "",
            "--appendonly",
            "no",
            "--dir",
            str(state_dir),
        ]
        if svc["network"] == "unix":
            argv.extend(["--port", "0", "--unixsocket", str(sock_path), "--unixsocketperm", "700"])
        else:
            port = int(launch.get("port") or 6379)
            argv.extend(["--bind", "127.0.0.1", "--port", str(port)])
        argv.extend(_expand_vars(a, svc_env) for a in launch["args"])
        return argv
    if kind == "preset_postgres":
        port = int(launch.get("port") or 5432)
        extra_args = [_expand_vars(a, svc_env) for a in launch["args"]]
        listen_flag = '-h ""' if svc["network"] == "unix" else f"-h 127.0.0.1 -p {port}"
        script = (
            'set -eu\n'
            'pgdata="$ANNEAL_SERVICE_STATE_DIR/pgdata"\n'
            'if [ ! -f "$pgdata/PG_VERSION" ]; then\n'
            '  initdb -D "$pgdata" --auth=trust --no-sync --username=postgres >/dev/null\n'
            'fi\n'
            f'exec postgres -D "$pgdata" -k "$ANNEAL_SERVICE_SOCK_DIR" {listen_flag} '
            '-c fsync=off -c synchronous_commit=off -c full_page_writes=off "$@"\n'
        )
        return [sh_bin, "-c", script, "anneal-postgres-preset", *extra_args]
    raise RuntimeError(f"unknown service launch kind: {kind!r}")


def _merge_path(extra_dirs, base_path):
    seen = []
    for d in list(extra_dirs) + (base_path.split(os.pathsep) if base_path else []):
        if d and d not in seen:
            seen.append(d)
    return os.pathsep.join(seen)


def _run_init_step(step_desc, argv, cwd, env, log_path, started, svc_label, timeout_s):
    init_proc = None
    log_fh = open(log_path, "wb")
    try:
        try:
            init_proc = subprocess.Popen(
                argv,
                cwd=str(cwd),
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=log_fh,
                stderr=subprocess.STDOUT,
            )
        except OSError as exc:
            sys.stderr.write(
                f"anneal service {svc_label}: failed to spawn {step_desc} ({argv[0]!r}): {exc}\n"
            )
            _dump_service_logs(started, f"service init spawn failure ({svc_label})")
            return False

        deadline = time.monotonic() + max(0.1, timeout_s)
        while True:
            if _cancelled_signal is not None:
                raise _Cancelled(f"signal {_cancelled_signal}")
            irc = init_proc.poll()
            if irc is not None:
                log_fh.flush()
                if irc == 0:
                    return True
                sys.stderr.write(
                    f"anneal service {svc_label}: {step_desc} failed with status {irc}\n"
                    f"--- anneal service init log: {svc_label} ({step_desc}) ---\n"
                    f"{_read_log_tail(log_path)}\n"
                )
                _dump_service_logs(started, f"service init failure ({svc_label})")
                return False

            for entry in started:
                erc = entry["proc"].poll()
                if erc is not None:
                    _terminate_proc(init_proc, 0.5)
                    log_fh.flush()
                    sys.stderr.write(
                        f"anneal service {entry['label']} exited with status {erc} "
                        f"while running {step_desc} for {svc_label}\n"
                        f"--- anneal service init log: {svc_label} ({step_desc}) ---\n"
                        f"{_read_log_tail(log_path)}\n"
                    )
                    _dump_service_logs(started, f"service crashed during init ({entry['label']})")
                    return False

            remaining = deadline - time.monotonic()
            if remaining <= 0:
                _terminate_proc(init_proc, 0.5)
                log_fh.flush()
                sys.stderr.write(
                    f"anneal service {svc_label}: {step_desc} timed out after {int(timeout_s * 1000)}ms\n"
                    f"--- anneal service init log: {svc_label} ({step_desc}) ---\n"
                    f"{_read_log_tail(log_path)}\n"
                )
                _dump_service_logs(started, f"service init timeout ({svc_label})")
                return False
            time.sleep(min(0.025, remaining))
    finally:
        _terminate_proc(init_proc, 0.5)
        try:
            log_fh.close()
        except OSError:
            pass


def main():
    signal.signal(signal.SIGTERM, _handle_signal)
    signal.signal(signal.SIGINT, _handle_signal)
    if hasattr(signal, "SIGHUP"):
        signal.signal(signal.SIGHUP, _handle_signal)

    manifest_path = Path(sys.argv[1])
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    sh_bin = manifest.get("sh_bin") or "sh"

    work_root = Path.cwd()
    tmp_root = Path(os.environ.get("TMPDIR", "/tmp"))
    run_root = tmp_root / f".anneal-svc-{os.getpid()}"
    run_root.mkdir(parents=True, exist_ok=True)
    logs_root = run_root / "logs"
    logs_root.mkdir(parents=True, exist_ok=True)

    sock_base_env = os.environ.get("ANNEAL_SERVICE_SOCK_DIR")
    sock_root = Path(sock_base_env) if sock_base_env else (run_root / "s")
    sock_root.mkdir(parents=True, exist_ok=True)

    started = []
    created_sock_dirs = []
    test_proc = None

    try:
        shared_exports = {}

        for idx, svc in enumerate(manifest["services"]):
            svc_label = svc["label"]
            svc_name = svc["name"]
            slug = svc["slug"]

            svc_run_dir = run_root / f"{idx:02d}-{svc_name}"
            state_dir = svc_run_dir / "state"
            state_dir.mkdir(parents=True, exist_ok=True)

            sock_dir = sock_root / f"s{idx}"
            sock_dir.mkdir(parents=True, exist_ok=True)
            created_sock_dirs.append(sock_dir)
            sock_path = sock_dir / "s.sock"
            log_path = logs_root / f"{idx:02d}-{svc_name}.log"

            stage_root = work_root / svc["stage_dir"]
            stage_root.mkdir(parents=True, exist_ok=True)
            svc_cwd = stage_root / svc["workdir"] if svc.get("workdir") else stage_root

            svc_env = os.environ.copy()
            if svc.get("bin_dirs"):
                svc_env["PATH"] = _merge_path(svc["bin_dirs"], svc_env.get("PATH", ""))
            for k, v in svc.get("toolchain_env", {}).items():
                svc_env[k] = v
            for k, v in shared_exports.items():
                svc_env[k] = v

            svc_env["ANNEAL_SERVICE_NAME"] = svc_name
            svc_env["ANNEAL_SERVICE_LABEL"] = svc_label
            svc_env["ANNEAL_SERVICE_STATE_DIR"] = str(state_dir)
            svc_env["ANNEAL_SERVICE_SOCK_DIR"] = str(sock_dir)
            svc_env["ANNEAL_SERVICE_SOCK"] = str(sock_path)
            svc_env["ANNEAL_SERVICE_LOG"] = str(log_path)
            svc_env["ANNEAL_SERVICE_DIR"] = str(stage_root)

            for k, v in svc.get("env", {}).items():
                svc_env[k] = _expand_vars(v, svc_env)

            argv = _build_service_argv(svc, work_root, state_dir, sock_path, svc_env, sh_bin)
            log_fh = open(log_path, "wb")
            try:
                proc = subprocess.Popen(
                    argv,
                    cwd=str(svc_cwd),
                    env=svc_env,
                    stdin=subprocess.DEVNULL,
                    stdout=log_fh,
                    stderr=subprocess.STDOUT,
                )
            except OSError as exc:
                log_fh.close()
                sys.stderr.write(
                    f"anneal service {svc_label}: failed to spawn {argv[0]!r}: {exc}\n"
                )
                _dump_service_logs(started, f"service spawn failure ({svc_label})")
                return 1

            entry = {
                "label": svc_label,
                "name": svc_name,
                "slug": slug,
                "proc": proc,
                "log_path": log_path,
                "log_fh": log_fh,
                "shutdown_timeout_s": max(0.05, float(svc.get("shutdown_timeout_ms", 3000)) / 1000.0),
                "readiness": svc["readiness"],
                "svc_env": svc_env,
                "cwd": svc_cwd,
                "active_health_check": bool(svc.get("active_health_check", False)),
                "health_interval_s": max(0.02, float(svc.get("health_interval_ms", 250)) / 1000.0),
                "last_health_at": time.monotonic(),
            }
            started.append(entry)

            # Wait for readiness.
            timing = svc["readiness_timing"]
            timeout_s = max(0.01, float(timing["timeout_ms"]) / 1000.0)
            interval_s = max(0.005, float(timing["interval_ms"]) / 1000.0)
            probe_timeout_s = max(0.05, float(timing["probe_timeout_ms"]) / 1000.0)
            deadline = time.monotonic() + timeout_s
            last_err = None

            while True:
                if _cancelled_signal is not None:
                    raise _Cancelled(f"signal {_cancelled_signal}")
                rc = proc.poll()
                if rc is not None:
                    sys.stderr.write(
                        f"anneal service {svc_label} exited prematurely with status {rc} "
                        f"before becoming ready\n"
                    )
                    _dump_service_logs(started, f"service crashed during startup ({svc_label})")
                    return 1
                for upstream in started[:-1]:
                    urc = upstream["proc"].poll()
                    if urc is not None:
                        sys.stderr.write(
                            f"anneal upstream service {upstream['label']} exited with status {urc} "
                            f"while waiting for {svc_label}\n"
                        )
                        _dump_service_logs(started, f"upstream service crashed ({upstream['label']})")
                        return 1

                ok, err = _run_readiness_probe(
                    svc["readiness"], svc_env, svc_cwd, sh_bin, min(probe_timeout_s, max(0.05, deadline - time.monotonic()))
                )
                if ok:
                    break
                last_err = err
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    sys.stderr.write(
                        f"anneal service {svc_label} failed readiness check after "
                        f"{timing['timeout_ms']}ms"
                        + (f" (last error: {last_err})" if last_err else "")
                        + "\n"
                    )
                    _dump_service_logs(started, f"service readiness timeout ({svc_label})")
                    return 1
                time.sleep(min(interval_s, remaining))

            # Build exports for downstream services and the test process.
            prefix = f"ANNEAL_SERVICE_{slug}"
            svc_exports = {
                f"{prefix}_SOCK": str(sock_path),
                f"{prefix}_SOCK_DIR": str(sock_dir),
                f"{prefix}_STATE_DIR": str(state_dir),
                f"{prefix}_LOG": str(log_path),
                f"{prefix}_PID": str(proc.pid),
            }
            readiness = svc["readiness"]
            launch = svc["launch"]
            tcp_host = readiness.get("host")
            tcp_port = readiness.get("port") or launch.get("port")
            if svc["network"] == "loopback" and tcp_port is not None:
                host = tcp_host or "127.0.0.1"
                svc_exports[f"{prefix}_HOST"] = host
                svc_exports[f"{prefix}_PORT"] = str(tcp_port)
                svc_exports[f"{prefix}_ADDR"] = f"{host}:{tcp_port}"
                if readiness["kind"] == "http_tcp":
                    svc_exports[f"{prefix}_URL"] = f"http://{host}:{tcp_port}"
            if launch["kind"] == "preset_postgres":
                port = int(launch.get("port") or 5432)
                svc_exports[f"{prefix}_PGPORT"] = str(port)
                svc_exports[f"{prefix}_PGUSER"] = "postgres"
                svc_exports[f"{prefix}_PGDATABASE"] = "postgres"
                if svc["network"] == "unix":
                    svc_exports[f"{prefix}_PGHOST"] = str(sock_dir)
                    svc_exports[f"{prefix}_URL"] = f"postgresql://postgres@localhost:{port}/postgres?host={sock_dir}"
                else:
                    svc_exports[f"{prefix}_PGHOST"] = "127.0.0.1"
                    svc_exports[f"{prefix}_URL"] = f"postgresql://postgres@127.0.0.1:{port}/postgres"
            elif launch["kind"] == "preset_redis":
                if svc["network"] == "unix":
                    svc_exports[f"{prefix}_URL"] = f"unix://{sock_path}"
                else:
                    port = int(launch.get("port") or 6379)
                    svc_exports[f"{prefix}_URL"] = f"redis://127.0.0.1:{port}/0"

            expand_ctx = dict(svc_env)
            expand_ctx.update(svc_exports)
            for k, v in svc.get("export_env", {}).items():
                svc_exports[k] = _expand_vars(v, expand_ctx)

            # Run declarative database SQL fixtures and/or custom init command
            # once the service is ready, before exposing it to downstream
            # services or the test process.
            init_sql_list = svc.get("init_sql") or []
            init_cmd = svc.get("init_cmd")
            if init_sql_list or init_cmd:
                init_env = dict(svc_env)
                init_env.update(svc_exports)
                if launch["kind"] == "preset_postgres":
                    init_env.setdefault("PGHOST", svc_exports[f"{prefix}_PGHOST"])
                    init_env.setdefault("PGPORT", svc_exports[f"{prefix}_PGPORT"])
                    init_env.setdefault("PGUSER", svc_exports[f"{prefix}_PGUSER"])
                    init_env.setdefault("PGDATABASE", svc_exports[f"{prefix}_PGDATABASE"])

                for sql_idx, rel_sql in enumerate(init_sql_list):
                    sql_file = (stage_root / rel_sql).resolve()
                    init_log = logs_root / f"{idx:02d}-{svc_name}-init-sql-{sql_idx:02d}.log"
                    ok = _run_init_step(
                        f"init_sql `{rel_sql}`",
                        ["psql", "-X", "-v", "ON_ERROR_STOP=1", "-f", str(sql_file)],
                        svc_cwd,
                        init_env,
                        init_log,
                        started,
                        svc_label,
                        timeout_s,
                    )
                    if not ok:
                        return 1

                if init_cmd:
                    init_log = logs_root / f"{idx:02d}-{svc_name}-init-cmd.log"
                    ok = _run_init_step(
                        "init_cmd",
                        [sh_bin, "-ec", init_cmd],
                        svc_cwd,
                        init_env,
                        init_log,
                        started,
                        svc_label,
                        timeout_s,
                    )
                    if not ok:
                        return 1

            shared_exports.update(svc_exports)

        # Launch the inner test command.
        test_env = os.environ.copy()
        test_env.update(shared_exports)
        test_env["ANNEAL_SERVICES"] = ",".join(s["name"] for s in manifest["services"])
        test_env["ANNEAL_SERVICE_LOGS_DIR"] = str(logs_root)
        for k, v in manifest.get("test_env", {}).items():
            test_env[k] = _expand_vars(v, test_env)

        # Exact Rust case selection is appended to the action argv after
        # analysis. Forward only to the test process, never to its services.
        command = manifest["test_command"]
        if sys.argv[2:]:
            if command[:2] != ["cargo", "test"]:
                raise ValueError("unexpected arguments for a supervised test")
            command = command + sys.argv[2:]
        test_proc = subprocess.Popen(
            command,
            cwd=str(work_root),
            env=test_env,
        )

        crashed = []
        crashed_labels = set()
        unhealthy = []
        while True:
            if _cancelled_signal is not None:
                raise _Cancelled(f"signal {_cancelled_signal}")
            test_rc = test_proc.poll()
            now = time.monotonic()
            for entry in started:
                if entry["label"] not in crashed_labels:
                    erc = entry["proc"].poll()
                    if erc is not None:
                        crashed_labels.add(entry["label"])
                        crashed.append((entry["label"], erc))
                    elif (
                        entry["active_health_check"]
                        and now - entry["last_health_at"] >= entry["health_interval_s"]
                    ):
                        entry["last_health_at"] = now
                        ok, err = _run_readiness_probe(
                            entry["readiness"], entry["svc_env"], entry["cwd"], sh_bin, 0.5
                        )
                        if not ok:
                            unhealthy.append((entry["label"], err))
            if test_rc is not None:
                break
            time.sleep(0.025)

        if test_rc != 0 or crashed or unhealthy:
            for lbl, erc in crashed:
                sys.stderr.write(
                    f"anneal service {lbl} exited unexpectedly during test with status {erc}\n"
                )
            for lbl, err in unhealthy:
                sys.stderr.write(
                    f"anneal service {lbl} failed runtime health check: {err}\n"
                )
            _dump_service_logs(started, f"service logs (test exit {test_rc})")
            if test_rc == 0:
                return 1
        return test_rc
    except _Cancelled as exc:
        sys.stderr.write(f"anneal service supervisor cancelled ({exc}); tearing down services\n")
        return 128 + (_cancelled_signal or signal.SIGTERM)
    finally:
        _terminate_proc(test_proc, 0.5)
        for entry in reversed(started):
            _terminate_proc(entry["proc"], entry["shutdown_timeout_s"])
            if entry["log_fh"] is not None:
                try:
                    entry["log_fh"].close()
                except OSError:
                    pass
        for sock_dir in created_sock_dirs:
            shutil.rmtree(sock_dir, ignore_errors=True)
        shutil.rmtree(run_root, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
