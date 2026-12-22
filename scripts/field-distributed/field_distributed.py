#!/usr/bin/env python3
"""Field-distributed remote cache deployment across separate Linux containers.

Deploys the real `anneal cache serve` and real `anneal build` clients into
separate disposable containers on a Docker *internal* bridge network:

  cache      unprivileged, read-only rootfs, cap-drop ALL, tmpfs store, bearer auth
  oracle     --network none, clean local builds (output oracle)
  ci         CI producer; holds the bearer token and the HMAC signing key
  dev1/dev2  developer consumers/publishers; hold token + verify key
  fanout-*   concurrent read-only developer consumers
  intruder   on the cache network with a wrong token only
  rogue      authenticated but unsigned producer (negative validation control)
  offnet     correct token, but on a second internal network with no cache

Every container has its own net/mnt/pid/uts/ipc namespaces and its own
`--store-dir local` store on a private tmpfs. No ports are published, no
external network is reachable (internal bridges have no default route) and
secrets reach containers only through `docker exec -i` stdin into 0600 files.

All containers run on ONE physical host (Docker Desktop VM); see
docs/benchmarks/field-distributed.md for the true multi-host procedure.

Subcommands:
  run      deploy, exercise, gate, write sanitized evidence, tear down
  replay   re-gate recorded evidence offline (no Docker)
  cleanup  remove leftover containers/networks labelled by this harness
"""

from __future__ import annotations

import argparse
import concurrent.futures as cf
import json
import os
import re
import secrets
import shutil
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
sys.path.insert(0, str(HERE))
from gate import evaluate, expected_sha  # noqa: E402

LABEL = "anneal.field-distributed"
IMAGE = "anneal-linux-sandbox-test"
TARGET_VOLUME = "anneal-linux-sandbox-target"
NIX_VOLUME = "anneal-linux-sandbox-nix"
BINARY_DIRS = ("release", "debug", "wave/final", "field/after")
PORT = 8080
URL = f"http://cache:{PORT}"
SCRATCH_LIMIT = 1024 * 1024 * 1024
WORK_TMPFS = "256m"
SERVER_TMPFS = "256m"
SERVER_MAX = "192M"
SCHEMA = "anneal-field-distributed-v1"


class EnvError(Exception):
    pass


# ------------------------------------------------------------------ docker


class Docker:
    """Thin docker CLI wrapper. Never passes secrets on argv."""

    def __init__(self, runner=subprocess.run, log=None):
        self.runner = runner
        self.calls: list[list[str]] = []
        self.log = log

    def __call__(self, *args: str, stdin: bytes | None = None, check: bool = True, timeout: int = 900) -> str:
        argv = ["docker", *args]
        self.calls.append(argv)
        proc = self.runner(argv, input=stdin, capture_output=True, timeout=timeout)
        out = proc.stdout.decode() if isinstance(proc.stdout, bytes) else (proc.stdout or "")
        err = proc.stderr.decode() if isinstance(proc.stderr, bytes) else (proc.stderr or "")
        if check and proc.returncode != 0:
            raise EnvError(f"docker {args[0]} failed ({proc.returncode}): {err.strip()[:400]}")
        return out


def run_args(name: str, run_id: str, role: str, *, network: str | None, privileged: bool,
             server: bool = False, manifest: str | None = None) -> list[str]:
    args = ["run", "-d", "--name", name, "--hostname", role,
            "--label", f"{LABEL}={run_id}", "--label", f"{LABEL}.role={role}",
            "--network", network or "none",
            "--tmpfs", "/run/fd:rw,noexec,nosuid,size=1m,mode=0700",
            "-v", f"{TARGET_VOLUME}:/target:ro", "-v", f"{NIX_VOLUME}:/nix:ro",
            "-v", f"{HERE}:/fd:ro", "-v", f"{REPO / 'scripts' / 'bench-remote'}:/bench:ro",
            "-e", "PYTHONDONTWRITEBYTECODE=1"]
    if server:
        args += ["--network-alias", "cache", "--read-only", "--cap-drop", "ALL",
                 "--security-opt", "no-new-privileges",
                 "--tmpfs", f"/srv/cache:rw,noexec,nosuid,size={SERVER_TMPFS}", "--tmpfs", "/tmp:rw,size=8m"]
    else:
        args += ["--tmpfs", f"/work:rw,exec,size={WORK_TMPFS}"]
    if privileged:
        args.append("--privileged")
    if manifest:
        args += ["-e", f"ANNEAL_TOOLCHAIN_MANIFEST={manifest}"]
    args += [IMAGE, "sleep", "infinity"]
    assert not any(a in ("-p", "--publish", "-P", "--publish-all") for a in args)
    return args


# ------------------------------------------------------------------ harness


class Field:
    def __init__(self, docker: Docker, profile: str, fanout: int, probe_count: int, scratch: Path, binary_dir: str = "release"):
        self.d = docker
        if binary_dir not in BINARY_DIRS:
            raise ValueError("unknown Linux target directory")
        self.binary = f"/target/{binary_dir}/anneal"
        self.profile = profile
        self.fanout = fanout
        self.probe_count = probe_count
        self.run_id = f"{int(time.time())}-{secrets.token_hex(3)}"
        self.prefix = f"anneal-fd-{self.run_id}"
        self.net = self.prefix
        self.offnet = f"{self.prefix}-off"
        self.scratch = scratch
        self.containers: dict[str, str] = {}
        self.networks: list[str] = []
        self.secret_values: list[str] = []
        self.ev: dict = {"schema": SCHEMA, "profile": profile, "deployment": "docker-single-host",
                         "steps": [], "probes": [],
                         "identities": {}, "networks": {}, "containers": {}, "server_stats": {},
                         "budget": {"limit_bytes": SCRATCH_LIMIT, "peak_bytes": 0, "samples": []}}
        self.manifest: str | None = None

    # -------- lifecycle

    def preflight(self) -> None:
        self.d("image", "inspect", IMAGE)
        for v in (TARGET_VOLUME, NIX_VOLUME):
            self.d("volume", "inspect", v)
        out = self.d("run", "--rm", "--network", "none", "--label", f"{LABEL}={self.run_id}",
                     "-v", f"{TARGET_VOLUME}:/target:ro", "-v", f"{NIX_VOLUME}:/nix:ro",
                     "-v", f"{HERE}:/fd:ro", IMAGE, "sh", "-c",
                     f'sha256sum {self.binary} {self.binary}-rustc-wrapper && python3 -I -B /fd/agent.py manifest "$@"',
                     "sh", *([os.environ["FD_MANIFEST"]] if os.environ.get("FD_MANIFEST") else []))
        lines = out.strip().splitlines()
        sums = {Path(l.split()[1]).name: l.split()[0] for l in lines[:2]}
        info = json.loads(lines[-1])
        if not info.get("manifest"):
            raise EnvError("no Nix toolchain manifest with a POSIX runtime in the nix volume")
        self.manifest = info["manifest"]
        self.ev["binary"] = {"path": self.binary, "sha256": sums.get("anneal"),
                             "wrapper_sha256": sums.get("anneal-rustc-wrapper")}
        self.ev["toolchain_manifest"] = {"name": Path(self.manifest).name, "sha256": info["sha256"]}
        self.ev["image"] = {"name": IMAGE, "id": self.d("image", "inspect", "-f", "{{.Id}}", IMAGE).strip()}

    def network(self, name: str) -> None:
        self.d("network", "create", "--internal", "--driver", "bridge", "--label", f"{LABEL}={self.run_id}", name)
        self.networks.append(name)
        info = json.loads(self.d("network", "inspect", name))[0]
        self.ev["networks"][name.replace(self.prefix, "net")] = {
            "internal": info.get("Internal"), "driver": info.get("Driver"),
            "subnet": ((info.get("IPAM") or {}).get("Config") or [{}])[0].get("Subnet")}

    def start(self, role: str, *, network: str | None, privileged: bool = True, server: bool = False) -> None:
        name = f"{self.prefix}-{role}"
        self.d(*run_args(name, self.run_id, role, network=network, privileged=privileged, server=server,
                         manifest=self.manifest))
        self.containers[role] = name
        info = json.loads(self.d("container", "inspect", name))[0]
        hc = info["HostConfig"]
        ports = [p for p, b in ((info.get("NetworkSettings") or {}).get("Ports") or {}).items() if b]
        self.ev["containers"][role] = {
            "network": "none" if not network else network.replace(self.prefix, "net"),
            "privileged": hc.get("Privileged"), "read_only_rootfs": hc.get("ReadonlyRootfs"),
            "cap_drop": hc.get("CapDrop"), "published_ports": ports + list((hc.get("PortBindings") or {}).keys())}

    def agent(self, role: str, *args: str, stdin: bytes | None = None, timeout: int = 900) -> dict:
        out = self.d("exec", *(["-i"] if stdin is not None else []), self.containers[role],
                     "python3", "-I", "-B", "/fd/agent.py", *args, stdin=stdin, timeout=timeout)
        return json.loads(out.strip().splitlines()[-1])

    def put_secret(self, role: str, name: str, value: str) -> None:
        self.agent(role, "put-secret", name, stdin=value.encode() + b"\n")

    def teardown(self) -> None:
        for name in self.containers.values():
            self.d("rm", "-f", "-v", name, check=False)
        for net in self.networks:
            self.d("network", "rm", net, check=False)

    # -------- steps

    def build(self, container: str, role: str, scenario: str, workspace: str, **spec) -> dict:
        full = {"scenario": scenario, "role": role, "workspace": workspace, "profile": self.profile,
                "anneal": self.binary, "url": URL, **spec}
        step = self.agent(container, "build", json.dumps(full))
        step["container"] = container
        step.pop("workspace", None)
        self.ev["steps"].append(step)
        summ = step.get("summary") or {}
        rs = step.get("remote_stats") or {}
        print(f"{scenario:>11} {role:<36} [{container:<9}] exit={step.get('exit')} exec={summ.get('executed')} "
              f"remote={summ.get('remote_hits')} local={summ.get('local_hits')} "
              f"down={rs.get('bytes_downloaded', '-')} up={rs.get('bytes_uploaded', '-')} "
              f"req={step.get('derived_requests')} t={step.get('wall_seconds')}s", file=sys.stderr)
        return step

    def sample_budget(self, label: str) -> None:
        total = 0
        for role in self.containers:
            path = "/srv/cache" if role == "cache" else "/work"
            total += self.agent(role, "usage", path)["total"]
        total += sum(f.stat().st_size for f in self.scratch.rglob("*") if f.is_file())
        self.ev["budget"]["samples"].append({"after": label, "bytes": total})
        self.ev["budget"]["peak_bytes"] = max(self.ev["budget"]["peak_bytes"], total)
        if total > SCRATCH_LIMIT:
            raise EnvError(f"scratch budget exceeded after {label}: {total} > {SCRATCH_LIMIT}")

    def server_stats(self, key: str) -> None:
        self.ev["server_stats"][key] = self.agent("cache", "server-stats", "/srv/cache/data")

    # -------- scenario

    def deploy(self) -> None:
        self.network(self.net)
        self.network(self.offnet)
        fans = [f"fan{i}" for i in range(1, self.fanout + 1)]
        self.start("cache", network=self.net, privileged=False, server=True)
        self.start("oracle", network=None)
        for role in ["ci", "dev1", "dev2", "intruder", "rogue", *fans]:
            self.start(role, network=self.net)
        self.start("offnet", network=self.offnet)
        for role in self.containers:
            self.ev["identities"][role] = self.agent(role, "identity")

        token = secrets.token_hex(24)
        wrong = "wrong-" + secrets.token_hex(12)
        sign = f"field-ci:{secrets.token_hex(32)}"
        other = f"field-ci:{secrets.token_hex(32)}"
        self.secret_values = [token, wrong, sign, other, sign.split(":", 1)[1], other.split(":", 1)[1]]
        self.put_secret("cache", "token", token)
        for role in ["ci", "dev1", "dev2", "rogue", "offnet", *fans]:
            self.put_secret(role, "token", token)
        self.put_secret("intruder", "token", wrong)
        self.put_secret("ci", "sign", sign)
        for role in ["dev2", *fans]:
            self.put_secret(role, "verify", sign)
            self.put_secret(role, "verify-wrong", other)
        self.d("exec", "-d", self.containers["cache"], "sh", "-c",
               'ANNEAL_CACHE_SERVER_TOKEN="$(cat /run/fd/token)" HOME=/tmp exec '
               f"{self.binary} cache serve --bind 0.0.0.0:{PORT} --dir /srv/cache/data --max-bytes {SERVER_MAX} "
               ">/srv/cache/server.log 2>&1")
        health = self.agent("dev1", "wait-healthy", URL)
        if not health.get("healthy"):
            raise EnvError(f"cache server not healthy over the bridge: {health}")
        self.ev["health_ms"] = health["ms"]

    def scenarios(self) -> None:
        t = PROFILE_TOTAL(self.profile)
        val = ["--exec-mode", "hermetic", "--remote-assurance", "validated", "--local-assurance", "validated"]
        # oracle (no network at all)
        self.build("oracle", "oracle-v0", "oracle", "oracle-v0", edit=0)
        self.build("oracle", "oracle-v1", "oracle", "oracle-v1", edit=1)
        self.sample_budget("oracle")
        # CI -> developer
        self.build("ci", "ci-producer", "ci_to_dev", "ci", remote="rw", token_secret="token")
        self.server_stats("before_ro_consumer")
        self.build("dev1", "dev1-consumer", "ci_to_dev", "dev1", remote="ro", token_secret="token")
        self.server_stats("after_ro_consumer")
        self.build("dev1", "dev1-local-rerun", "ci_to_dev", "dev1")
        # concurrent fan-out over the bridge
        fans = [r for r in self.containers if r.startswith("fan")]
        with cf.ThreadPoolExecutor(len(fans)) as pool:
            start = time.monotonic()
            list(pool.map(lambda r: self.build(r, f"fanout-{r}", "fanout", "fanout", remote="ro",
                                               token_secret="token"), fans))
            self.ev["fanout_wall_seconds"] = round(time.monotonic() - start, 3)
        self.sample_budget("fanout")
        # developer -> developer
        self.build("dev1", "dev1-edit-publish", "dev_to_dev", "dev1", edit=1, remote="rw", token_secret="token")
        self.build("dev2", "dev2-consumer", "dev_to_dev", "dev2", edit=1, remote="rw", token_secret="token")
        # authentication / reachability / namespace negative controls
        self.build("intruder", "intruder-wrong-token", "auth", "intruder", remote="ro", token_secret="token")
        self.build("dev2", "dev2-empty-token", "auth", "notoken", remote="ro", token_secret="")
        self.build("offnet", "offnet-unreachable", "isolation", "offnet", remote="ro", token_secret="token")
        self.build("dev2", "dev2-other-namespace", "namespace", "otherns", remote="ro", token_secret="token",
                   namespace="other-team")
        self.sample_budget("controls")
        # signed validation imports
        self.build("ci", "val-ci-reproducibility", "validation", "val-ci", remote="rw", token_secret="token",
                   sign_secret="sign", extra_args=val, namespace="validation",
                   cmd=["reproducibility", "check", "//:gen_0"])
        self.build("ci", "val-ci-signed-publish", "validation", "val-ci", remote="rw", token_secret="token",
                   sign_secret="sign", extra_args=val, namespace="validation", cmd=["build", "//:gen_0"])
        fans3 = (fans * 3)[:3]
        for (role, key, trust), c in zip((("val-positive-trusted-key", "verify", 1),
                                          ("val-negative-wrong-key", "verify-wrong", 1),
                                          ("val-negative-import-disabled", "verify", 0)), fans3):
            self.build(c, role, "validation", role, remote="ro", token_secret="token", verify_secret=key,
                       trust=trust, extra_args=val, namespace="validation", cmd=["build", "//:gen_0"])
            self.build(c, f"{role}-local-rerun", "validation", role, extra_args=val, cmd=["build", "//:gen_0"])
        self.build("rogue", "val-rogue-reproducibility", "validation", "val-rogue", remote="rw",
                   token_secret="token", extra_args=val, namespace="unsigned",
                   cmd=["reproducibility", "check", "//:gen_0"])
        self.build("rogue", "val-rogue-unsigned-publish", "validation", "val-rogue", remote="rw",
                   token_secret="token", extra_args=val, namespace="unsigned", cmd=["build", "//:gen_0"])
        self.build("dev2", "val-negative-unsigned", "validation", "val-negative-unsigned", remote="ro",
                   token_secret="token", verify_secret="verify", trust=1, extra_args=val, namespace="unsigned",
                   cmd=["build", "//:gen_0"])
        self.build("dev2", "val-negative-unsigned-local-rerun", "validation", "val-negative-unsigned",
                   extra_args=val, cmd=["build", "//:gen_0"])
        self.sample_budget("validation")
        # latency: bridge (dev1 -> cache) vs loopback (inside cache container)
        probe = {"token_secret": "token", "count": self.probe_count, "payload_bytes": 64 * 1024}
        self.ev["probes"].append(self.agent("dev1", "probe", json.dumps({**probe, "url": URL, "label": "bridge"})))
        self.ev["probes"].append(self.agent("cache", "probe", json.dumps(
            {**probe, "url": f"http://127.0.0.1:{PORT}", "label": "loopback"})))
        # tamper control (last: mutates the server store)
        digest = expected_sha(self.profile, 0)["art_0.bin"]
        self.ev["tamper"] = {"artifact": "art_0.bin", **self.agent("cache", "tamper", "/srv/cache/data", digest)}
        self.build(fans[0], "tamper-consumer", "tamper", "tamper", remote="ro", token_secret="token")
        self.server_stats("final")
        self.sample_budget("final")
        log = self.d("exec", self.containers["cache"], "cat", "/srv/cache/server.log", check=False)
        (self.scratch / "server.log").write_text(self.scrub(log))
        assert t == len(expected_sha(self.profile, 0))

    # -------- sanitizing

    def scrub(self, text: str) -> str:
        for s in sorted(self.secret_values, key=len, reverse=True):
            if s:
                text = text.replace(s, "<redacted>")
        return text.replace(str(REPO), "<repo>").replace(self.run_id, "<run>")

    def finish(self) -> dict:
        text = self.scrub(json.dumps(self.ev, sort_keys=True))
        ev = json.loads(text)
        for s in self.secret_values:
            assert s not in json.dumps(ev)
        return ev


def PROFILE_TOTAL(profile: str) -> int:
    from bench_remote import PROFILES
    return PROFILES[profile][0] + 1


def summarize(ev: dict) -> dict:
    steps = {s["role"]: s for s in ev.get("steps", [])}
    pick = ["oracle-v0", "ci-producer", "dev1-consumer", "dev1-local-rerun", "dev1-edit-publish", "dev2-consumer",
            "intruder-wrong-token", "offnet-unreachable", "dev2-other-namespace", "val-positive-trusted-key",
            "tamper-consumer"] + sorted(r for r in steps if r.startswith("fanout-"))
    rows = []
    for r in pick:
        s = steps.get(r)
        if not s:
            continue
        summ, rs = s.get("summary") or {}, s.get("remote_stats") or {}
        rows.append({"role": r, "container": s.get("container"), "wall_ms": round(1000 * s["wall_seconds"]),
                     "executed": summ.get("executed"), "remote_hits": summ.get("remote_hits"),
                     "local_hits": summ.get("local_hits"), "down": rs.get("bytes_downloaded"),
                     "up": rs.get("bytes_uploaded"), "requests": s.get("derived_requests")})
    return {"rows": rows, "probes": {p["target"]: p["latency"] for p in ev.get("probes", [])}}


# ------------------------------------------------------------------ CLI


def cmd_run(args) -> int:
    scratch = Path(args.scratch).resolve()
    scratch.mkdir(parents=True, exist_ok=True)
    field = Field(Docker(), args.profile, args.fanout, args.probe_count, scratch, args.binary_dir)
    code = 0
    started = time.monotonic()
    try:
        field.preflight()
        field.deploy()
        field.scenarios()
    except (EnvError, subprocess.TimeoutExpired, json.JSONDecodeError) as e:
        field.ev["environment_error"] = str(e)[:600]
        code = 2
    finally:
        field.teardown()
        leftovers = field.d("ps", "-aq", "--filter", f"label={LABEL}={field.run_id}", check=False).split()
        field.ev["cleanup"] = {"containers_left": len(leftovers),
                               "networks_left": len(field.d("network", "ls", "-q", "--filter",
                                                            f"label={LABEL}={field.run_id}", check=False).split())}
    field.ev["total_wall_seconds"] = round(time.monotonic() - started, 1)
    ev = field.finish()
    if code == 0:
        ev["failures"] = evaluate(ev)
        if ev["cleanup"]["containers_left"] or ev["cleanup"]["networks_left"]:
            ev["failures"].append(f"cleanup incomplete: {ev['cleanup']}")
        code = 0 if not ev["failures"] else 1
    ev["passed"] = code == 0
    ev["summary"] = summarize(ev)
    text = json.dumps(ev, indent=2, sort_keys=True) + "\n"
    (scratch / "evidence.json").write_text(text)
    if args.json_out:
        Path(args.json_out).write_text(text)
    for f in ev.get("failures", []):
        print(f"FAIL {f}", file=sys.stderr)
    if ev.get("environment_error"):
        print(f"ERROR {ev['environment_error']}", file=sys.stderr)
    print(f"field-distributed: {'PASS' if code == 0 else 'FAIL'} (exit {code})", file=sys.stderr)
    if not args.keep:
        shutil.rmtree(scratch, ignore_errors=True)
    return code


def cmd_replay(args) -> int:
    ev = json.loads(Path(args.evidence).read_text())
    if ev.get("schema") != SCHEMA:
        print(f"unexpected schema {ev.get('schema')!r}", file=sys.stderr)
        return 2
    failures = evaluate(ev)
    recorded = ev.get("failures", [])
    for f in failures:
        print(f"FAIL {f}", file=sys.stderr)
    if failures != recorded:
        print("replay verdict differs from recorded verdict", file=sys.stderr)
        return 1
    print(f"field-distributed replay: {'PASS' if not failures else 'FAIL'} "
          f"({len(ev.get('steps', []))} steps, {len(ev.get('identities', {}))} containers)", file=sys.stderr)
    return 0 if not failures else 1


def digest_line(ev: dict, label: str) -> dict:
    """One compact JSONL record per run (for docs/benchmarks/field-distributed.jsonl)."""
    return {"run": label, "schema": ev.get("schema"), "profile": ev.get("profile"), "passed": ev.get("passed"),
            "binary_sha256": (ev.get("binary") or {}).get("sha256"), "containers": len(ev.get("identities") or {}),
            "total_wall_seconds": ev.get("total_wall_seconds"), "fanout_wall_seconds": ev.get("fanout_wall_seconds"),
            "peak_scratch_bytes": (ev.get("budget") or {}).get("peak_bytes"),
            "failures": len(ev.get("failures") or []), **(ev.get("summary") or summarize(ev))}


def cmd_digest(args) -> int:
    for path in args.evidence:
        ev = json.loads(Path(path).read_text())
        print(json.dumps(digest_line(ev, Path(path).stem), sort_keys=True))
    return 0


def cmd_cleanup(_args) -> int:
    d = Docker()
    names = d("ps", "-a", "--filter", f"label={LABEL}", "--format", "{{.Names}}", check=False).split()
    nets = d("network", "ls", "--filter", f"label={LABEL}", "--format", "{{.Name}}", check=False).split()
    for n in names:
        if re.fullmatch(r"anneal-fd-[0-9a-f-]+-[a-z0-9]+", n):
            d("rm", "-f", "-v", n, check=False)
    for n in nets:
        if n.startswith("anneal-fd-"):
            d("network", "rm", n, check=False)
    print(f"removed {len(names)} containers, {len(nets)} networks", file=sys.stderr)
    return 0


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("--profile", choices=["smoke", "full"], default="full")
    r.add_argument("--binary-dir", choices=BINARY_DIRS, default="release",
                   help="directory under /target holding anneal and its sibling rustc wrapper")
    r.add_argument("--fanout", type=int, default=3)
    r.add_argument("--probe-count", type=int, default=40)
    r.add_argument("--scratch", default=str(REPO / "target" / "field" / "distributed"))
    r.add_argument("--json-out")
    r.add_argument("--keep", action="store_true", help="keep scratch (sanitized evidence + server log)")
    p = sub.add_parser("replay")
    p.add_argument("evidence")
    g = sub.add_parser("digest", help="print one JSONL summary line per evidence file")
    g.add_argument("evidence", nargs="+")
    sub.add_parser("cleanup")
    args = ap.parse_args(argv)
    if args.cmd == "run":
        if not 2 <= args.fanout <= 6 or not 1 <= args.probe_count <= 500:
            ap.error("--fanout must be 2..6 and --probe-count 1..500")
        return cmd_run(args)
    if args.cmd == "replay":
        return cmd_replay(args)
    if args.cmd == "digest":
        return cmd_digest(args)
    return cmd_cleanup(args)


if __name__ == "__main__":
    sys.exit(main())
