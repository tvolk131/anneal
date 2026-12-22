#!/usr/bin/env python3
"""In-container role agent for the field-distributed cache deployment.

Runs inside one disposable Linux container per role (CI producer, developer,
oracle, intruder, cache server). The host orchestrator invokes it with
`docker exec` and reads one JSON document from stdout. Secrets never travel
on argv: they arrive on stdin (`put-secret`) and are referenced by file path.

Commands:
  put-secret NAME          stdin -> /run/fd/NAME (mode 0600)
  identity                 namespace ids, hostname, addresses, default route
  manifest                 pick a Nix toolchain manifest with a POSIX runtime
  build SPEC_JSON          one anneal build/reproducibility step (reuses bench_remote.Bench)
  probe SPEC_JSON          authenticated HTTP latency + auth negative controls
  wait-healthy URL         poll /healthz until the server answers
  server-stats DIR         object counts and bytes under a cache server dir
  tamper DIR DIGEST        corrupt every stored copy of DIGEST (same length)
  usage PATH...            bytes used under each path
"""

from __future__ import annotations

import hashlib
import http.client
import json
import os
import socket
import statistics
import sys
import time
from pathlib import Path
from urllib.parse import urlparse

SECRETS = Path("/run/fd")
WORK = Path("/work")
BENCH_DIR = Path(os.environ.get("FD_BENCH_DIR", "/bench"))


def emit(obj) -> None:
    sys.stdout.write(json.dumps(obj, sort_keys=True) + "\n")
    sys.stdout.flush()


def read_secret(name: str | None) -> str | None:
    if name is None:
        return None
    if name == "":
        return ""
    return (SECRETS / name).read_text().strip()


def cmd_put_secret(name: str) -> dict:
    if "/" in name or name.startswith("."):
        raise SystemExit("bad secret name")
    SECRETS.mkdir(mode=0o700, exist_ok=True)
    path = SECRETS / name
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "wb") as f:
        f.write(sys.stdin.buffer.read())
    return {"stored": name, "mode": oct(path.stat().st_mode & 0o777)}


def default_route() -> bool:
    try:
        lines = Path("/proc/net/route").read_text().splitlines()[1:]
    except OSError:
        return False
    return any(line.split()[1] == "00000000" for line in lines if len(line.split()) > 1)


def addresses() -> list[str]:
    out = []
    try:
        host = socket.gethostname()
        for info in socket.getaddrinfo(host, None, socket.AF_INET):
            ip = info[4][0]
            if ip not in out:
                out.append(ip)
    except OSError:
        pass
    return out


def cmd_identity() -> dict:
    ns = {}
    for kind in ("net", "mnt", "pid", "uts", "ipc"):
        try:
            ns[kind] = os.readlink(f"/proc/1/ns/{kind}")
        except OSError as e:
            ns[kind] = f"error:{e.errno}"
    ifaces = sorted(p.name for p in Path("/sys/class/net").iterdir()) if Path("/sys/class/net").exists() else []
    return {"hostname": socket.gethostname(), "namespaces": ns, "addresses": addresses(),
            "interfaces": ifaces, "default_route": default_route(),
            "kernel": os.uname().release, "machine": os.uname().machine}


def cmd_manifest(preferred: str | None) -> dict:
    need = {"sh", "cat", "cp", "mkdir"}
    candidates = sorted(Path("/nix/store").glob("*-anneal-toolchains.json"))
    if preferred:
        candidates = [Path(preferred)]
    for path in candidates:
        try:
            data = json.loads(path.read_text())
            tools = data["toolchains"]["posix-runtime"]["tools"]
        except (OSError, KeyError, ValueError):
            continue
        if need <= set(tools) and all(Path(tools[t]).exists() for t in need):
            return {"manifest": str(path), "sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
                    "candidates": len(candidates)}
    return {"manifest": None, "candidates": len(candidates)}


def bench_module():
    sys.path.insert(0, str(BENCH_DIR))
    import bench_remote  # noqa: E402  (read-only mount of scripts/bench-remote)
    return bench_remote


def cmd_build(spec: dict) -> dict:
    br = bench_module()
    anneal = Path(spec.get("anneal", "/target/wave/final/anneal"))
    bench = br.Bench(anneal, WORK, spec.get("profile", "full"), True)
    bench.url = spec.get("url", "")
    token = read_secret(spec.get("token_secret"))
    bench.token = token if token is not None else ""
    root = bench.ws(spec["workspace"], int(spec.get("edit", 0)))
    extra_env = {}
    if spec.get("sign_secret"):
        extra_env["ANNEAL_REMOTE_SIGNING_KEY_FILE"] = str(SECRETS / spec["sign_secret"])
    if spec.get("verify_secret"):
        extra_env["ANNEAL_REMOTE_VERIFY_KEY_FILE"] = str(SECRETS / spec["verify_secret"])
    if "trust" in spec:
        extra_env["ANNEAL_REMOTE_TRUST_VALIDATION"] = str(spec["trust"])
    extra_args = list(spec.get("extra_args") or [])
    if spec.get("namespace"):
        extra_args += ["--remote-cache-namespace", spec["namespace"]]
    step = bench.build(spec["scenario"], spec["role"], root, remote=spec.get("remote", "off"),
                       token=bench.token, extra_env=extra_env, extra_args=extra_args, cmd=spec.get("cmd"))
    step["edit"] = int(spec.get("edit", 0))
    step["namespace"] = spec.get("namespace")
    step["local_failures"] = list(bench.failures)
    step["work_bytes"] = br.dir_bytes(WORK)
    return step


def http_once(host: str, port: int, method: str, path: str, token: str | None, body: bytes | None = None):
    headers = {"Authorization": f"Bearer {token}"} if token is not None else {}
    start = time.perf_counter_ns()
    conn = http.client.HTTPConnection(host, port, timeout=5)
    try:
        conn.request(method, path, body, headers)
        resp = conn.getresponse()
        data = resp.read()
        return resp.status, data, resp.getheader("Content-Length"), (time.perf_counter_ns() - start) / 1e6
    finally:
        conn.close()


def cmd_probe(spec: dict) -> dict:
    u = urlparse(spec["url"])
    host, port = u.hostname, u.port or 80
    token = read_secret(spec["token_secret"])
    count = int(spec.get("count", 40))
    size = int(spec.get("payload_bytes", 4096))
    payload = (b"anneal-field-distributed-probe" * (size // 30 + 1))[:size]
    path = "/blobs/" + hashlib.sha256(payload).hexdigest()
    errors = []
    status, _, _, _ = http_once(host, port, "PUT", path, token, payload)
    if not 200 <= status < 300:
        errors.append(f"PUT status {status}")
    samples = {"GET": [], "HEAD": []}
    for _ in range(count):
        for method in ("GET", "HEAD"):
            status, data, length, ms = http_once(host, port, method, path, token)
            if status != 200:
                errors.append(f"{method} status {status}")
            elif method == "GET" and data != payload:
                errors.append("GET returned wrong bytes")
            elif method == "HEAD" and (data or length != str(len(payload))):
                errors.append("HEAD returned wrong length")
            samples[method].append(round(ms, 4))
    negatives = {}
    for label, tok in (("no_token", None), ("wrong_token", "wrong-" + "0" * 26)):
        status, data, _, _ = http_once(host, port, "GET", path, tok)
        negatives[label] = {"status": status, "leaked_payload": data == payload}
    status, _, _, _ = http_once(host, port, "PUT", "/blobs/" + "0" * 64, None, b"x")
    negatives["unauthenticated_put"] = {"status": status}

    def stats(v):
        s = sorted(v)
        return {"n": len(s), "median_ms": round(statistics.median(s), 4),
                "p90_ms": round(s[min(len(s) - 1, int(len(s) * 0.9))], 4),
                "min_ms": s[0], "max_ms": s[-1]}

    return {"target": spec.get("label"), "payload_bytes": size, "count": count,
            "latency": {k: stats(v) for k, v in samples.items()},
            "negatives": negatives, "errors": errors[:10]}


def cmd_wait_healthy(url: str, timeout: float = 20.0) -> dict:
    u = urlparse(url)
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        try:
            status, _, _, ms = http_once(u.hostname, u.port or 80, "GET", "/healthz", None)
            if status == 200:
                return {"healthy": True, "ms": round(ms, 3)}
            last = f"status {status}"
        except OSError as e:
            last = type(e).__name__
        time.sleep(0.2)
    return {"healthy": False, "last": last}


def cmd_server_stats(root: str) -> dict:
    counts: dict[str, int] = {}
    total = 0
    for dirpath, _, names in os.walk(root):
        parts = Path(dirpath).relative_to(root).parts
        kind = next((p for p in parts if p in ("blobs", "actions", "evidence")), "other")
        for n in names:
            counts[kind] = counts.get(kind, 0) + 1
            try:
                total += os.lstat(os.path.join(dirpath, n)).st_size
            except OSError:
                pass
    return {"objects": counts, "bytes": total}


def cmd_tamper(root: str, digest: str) -> dict:
    hits = []
    for dirpath, _, names in os.walk(root):
        if digest in names:
            p = Path(dirpath) / digest
            n = p.stat().st_size
            p.write_bytes(b"X" * n)
            hits.append({"kind": next((q for q in p.parts if q in ("blobs", "actions", "evidence")), "?"),
                         "bytes": n})
    return {"tampered": hits}


def cmd_usage(paths: list[str]) -> dict:
    out = {}
    for p in paths:
        total = 0
        for dirpath, _, names in os.walk(p):
            for n in names:
                try:
                    total += os.lstat(os.path.join(dirpath, n)).st_size
                except OSError:
                    pass
        out[p] = total
    return {"bytes": out, "total": sum(out.values())}


def main(argv: list[str]) -> int:
    if not argv:
        print(__doc__, file=sys.stderr)
        return 2
    cmd, rest = argv[0], argv[1:]
    if cmd == "put-secret":
        emit(cmd_put_secret(rest[0]))
    elif cmd == "identity":
        emit(cmd_identity())
    elif cmd == "manifest":
        emit(cmd_manifest(rest[0] if rest else None))
    elif cmd == "build":
        emit(cmd_build(json.loads(rest[0])))
    elif cmd == "probe":
        emit(cmd_probe(json.loads(rest[0])))
    elif cmd == "wait-healthy":
        emit(cmd_wait_healthy(rest[0]))
    elif cmd == "server-stats":
        emit(cmd_server_stats(rest[0]))
    elif cmd == "tamper":
        emit(cmd_tamper(rest[0], rest[1]))
    elif cmd == "usage":
        emit(cmd_usage(rest))
    else:
        print(f"unknown command {cmd}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
