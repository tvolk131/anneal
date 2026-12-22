#!/usr/bin/env python3
"""Offline end-to-end distributed cache benchmark and correctness gate.

Drives the real `anneal cache serve` on loopback (127.0.0.1, ephemeral port)
with independent producer, consumer and clean-oracle workspaces, each owning
its own `--store-dir local` store.  Scenarios:

  oracle     clean local build of each source state (no remote)
  ci_to_dev  CI producer publishes, fresh developer consumer reads (read-only)
  dev_to_dev developer edits and publishes, second developer reuses the edit
  auth       wrong bearer token must degrade to correct local execution
  validation signed evidence import: positive control plus unsigned,
             wrong-key and import-disabled negative controls

Every consumer output is compared byte-for-byte against the clean oracle and
against bytes computed independently here.  Exact executed/hit counts are
asserted.  Telemetry (bytes, derived request counts, hits, wall time) is
written as sanitized JSON: no tokens, keys, absolute scratch paths or URLs
with ports.  This measures LOOPBACK transfer only; it is not a real-network
benchmark.

Exit codes: 0 gate passed, 1 correctness/expectation regression,
2 usage or environment error (e.g. scratch budget exceeded).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import secrets
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

SCRATCH_LIMIT = 512 * 1024 * 1024
SERVER_MAX = "128M"
PROFILES = {
    # targets, shared payload bytes, unique bytes per target
    "smoke": (4, 64 * 1024, 2 * 1024),
    "full": (16, 512 * 1024, 16 * 1024),
}
SECRET_KEYS = re.compile(r"token|key|secret|authorization", re.I)


class EnvError(Exception):
    pass


# ---------------------------------------------------------------- workspace


def payload(seed: str, size: int) -> bytes:
    """Deterministic pseudo-random bytes (hex text, so shells handle it)."""
    out = bytearray()
    counter = 0
    while len(out) < size:
        out += hashlib.sha256(f"{seed}:{counter}".encode()).hexdigest().encode()
        counter += 1
        if counter % 32 == 0:
            out += b"\n"
    return bytes(out[:size])


def workspace_files(n: int, shared: int, unique: int, edit: int = 0) -> dict[str, bytes]:
    """Source tree. `edit` bumps the content of target 0 (dev-to-dev edits)."""
    files: dict[str, bytes] = {"common.txt": payload("common", shared)}
    rules = []
    for i in range(n):
        seed = f"data-{i}-edit-{edit}" if i == 0 else f"data-{i}"
        files[f"d/data_{i}.txt"] = payload(seed, unique)
        rules.append(
            f'genrule(name="gen_{i}", srcs=["common.txt","d/data_{i}.txt"], '
            f'outs=["art_{i}.bin"], out_dirs=["tree_{i}"], '
            f'cmd="mkdir -p tree_{i}/sub && cat common.txt d/data_{i}.txt > art_{i}.bin '
            f"&& cp common.txt tree_{i}/a.txt && cp common.txt tree_{i}/sub/c.txt "
            f'&& cp d/data_{i}.txt tree_{i}/sub/b.txt", deterministic=True)'
        )
    deps = ",".join(f'"//:gen_{i}"' for i in range(n))
    # Unrolled: genrule `$$` is not an escape, so avoid shell variables.
    parts = [
        f"echo == {f} && cat {f}"
        for i in range(n)
        for f in (f"tree_{i}/a.txt", f"tree_{i}/sub/b.txt", f"tree_{i}/sub/c.txt")
    ]
    rules.append(
        f'genrule(name="bundle", deps=[{deps}], outs=["bundle.txt"], '
        f'cmd="({" && ".join(parts)}) > bundle.txt", deterministic=True)'
    )
    files["BUILD"] = ("\n".join(rules) + "\n").encode()
    return files


def expected_bytes(files: dict[str, bytes], n: int) -> dict[str, bytes]:
    """Independently computed expected output bytes."""
    common = files["common.txt"]
    out = {f"art_{i}.bin": common + files[f"d/data_{i}.txt"] for i in range(n)}
    bundle = bytearray()
    for i in range(n):
        for rel, src in (("a.txt", common), ("sub/b.txt", files[f"d/data_{i}.txt"]), ("sub/c.txt", common)):
            bundle += f"== tree_{i}/{rel}\n".encode() + src
    out["bundle.txt"] = bytes(bundle)
    return out


def write_workspace(root: Path, files: dict[str, bytes]) -> None:
    for rel, data in files.items():
        p = root / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        if not p.exists() or p.read_bytes() != data:
            p.write_bytes(data)


def dir_bytes(root: Path) -> int:
    total = 0
    for dirpath, _, names in os.walk(root):
        for name in names:
            try:
                total += os.lstat(os.path.join(dirpath, name)).st_size
            except OSError:
                pass
    return total


# ---------------------------------------------------------------- sanitizing


def sanitize(value, scratch: str = "", url: str = ""):
    """Strip secrets, scratch paths and loopback ports from evidence."""
    if isinstance(value, dict):
        return {
            k: ("<redacted>" if SECRET_KEYS.search(k) and isinstance(v, str) else sanitize(v, scratch, url))
            for k, v in value.items()
        }
    if isinstance(value, list):
        return [sanitize(v, scratch, url) for v in value]
    if isinstance(value, str):
        if url:
            value = value.replace(url, "http://127.0.0.1:<port>")
        if scratch:
            value = value.replace(scratch, "<scratch>")
        value = re.sub(r"http://127\.0\.0\.1:\d+", "http://127.0.0.1:<port>", value)
        return value
    return value


def derived_requests(remote: dict | None) -> int:
    """Client-side request count: action lookups (hit/miss/error), blob GET/PUT, action/evidence PUT."""
    if not remote:
        return 0
    return sum(
        int(remote.get(k) or 0)
        for k in ("downloads", "misses", "errors", "blob_downloads", "blob_uploads", "uploads", "evidence_uploads")
    )


# ---------------------------------------------------------------- gate


def check(failures: list[str], label: str, actual, expected) -> None:
    if actual != expected:
        failures.append(f"{label}: expected {expected!r}, got {actual!r}")


# ---------------------------------------------------------------- runner


class Bench:
    def __init__(self, anneal: Path, scratch: Path, profile: str, expect_promotion: bool):
        self.anneal = anneal
        self.scratch = scratch
        self.n, self.shared, self.unique = PROFILES[profile]
        self.expect_promotion = expect_promotion
        self.token = secrets.token_hex(16)
        self.url = ""
        self.server: subprocess.Popen | None = None
        self.steps: list[dict] = []
        self.failures: list[str] = []
        self.peak_scratch = 0
        self.home = scratch / "home"
        self.home.mkdir(parents=True, exist_ok=True)

    # environment: no ANNEAL_* leakage except the toolchain manifest
    def env(self, extra: dict[str, str] | None = None) -> dict[str, str]:
        env = {k: v for k, v in os.environ.items() if not k.startswith("ANNEAL_") and k != "CI"}
        for keep in ("ANNEAL_TOOLCHAIN_MANIFEST", "ANNEAL_RUSTC_WRAPPER"):
            if keep in os.environ:
                env[keep] = os.environ[keep]
        env.update(HOME=str(self.home), XDG_CONFIG_HOME=str(self.home / "cfg"), XDG_CACHE_HOME=str(self.home / "cache"))
        env.update(extra or {})
        return env

    def budget(self) -> None:
        used = dir_bytes(self.scratch)
        self.peak_scratch = max(self.peak_scratch, used)
        if used > SCRATCH_LIMIT:
            raise EnvError(f"scratch budget exceeded: {used} > {SCRATCH_LIMIT} bytes")

    def start_server(self) -> None:
        sdir = self.scratch / "server"
        sdir.mkdir()
        self.server = subprocess.Popen(
            [str(self.anneal), "cache", "serve", "--bind", "127.0.0.1:0", "--dir", str(sdir),
             "--bearer-token", self.token, "--max-bytes", SERVER_MAX],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=self.env(), cwd=self.scratch, text=True,
        )
        line = self.server.stdout.readline() if self.server.stdout else ""
        m = re.search(r"http://127\.0\.0\.1:\d+", line)
        if not m:
            raise EnvError(f"cache serve did not report a loopback URL: {line.strip()!r}")
        self.url = m.group(0)

    def stop_server(self) -> None:
        if self.server and self.server.poll() is None:
            self.server.send_signal(signal.SIGTERM)
            try:
                self.server.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.server.kill()
                self.server.wait(timeout=5)
        if self.server and self.server.stdout:
            self.server.stdout.close()

    def ws(self, name: str, edit: int) -> Path:
        root = self.scratch / "ws" / name
        root.mkdir(parents=True, exist_ok=True)
        write_workspace(root, workspace_files(self.n, self.shared, self.unique, edit))
        return root

    def build(self, scenario: str, role: str, root: Path, *, remote: str = "off",
              token: str | None = None, extra_env: dict | None = None, extra_args: list[str] | None = None,
              cmd: list[str] | None = None) -> dict:
        args = [str(self.anneal), *(cmd or ["build", "//:bundle"]), "--store-dir", "local", "--json"]
        env_extra = dict(extra_env or {})
        if remote != "off":
            args += ["--remote-cache", self.url]
            env_extra["ANNEAL_REMOTE_CACHE_TOKEN"] = token if token is not None else self.token
            if remote == "ro":
                args.append("--remote-cache-read-only")
        args += extra_args or []
        start = time.monotonic()
        proc = subprocess.run(args, cwd=root, env=self.env(env_extra), capture_output=True, timeout=600)
        elapsed = time.monotonic() - start
        try:
            report = json.loads(proc.stdout or b"{}")
        except json.JSONDecodeError:
            report = {}
        remote_stats = report.get("remote")
        step = {
            "scenario": scenario, "role": role, "workspace": root.name, "remote": remote,
            "exit": proc.returncode, "ok": report.get("ok"), "wall_seconds": round(elapsed, 3),
            "summary": report.get("summary"), "remote_stats": remote_stats,
            "derived_requests": derived_requests(remote_stats),
            "error": (report.get("error") or {}).get("message") if isinstance(report.get("error"), dict) else None,
            "action_failures": [
                {"action": a.get("action"), "code": a.get("code"), "message": (a.get("message") or "")[:300]}
                for a in report.get("actions", []) if a.get("code") != "ok"
            ][:5],
        }
        if cmd is None and proc.returncode == 0:
            step["outputs"] = self.verify_outputs(root, scenario, role)
        self.steps.append(step)
        self.budget()
        return step

    def outputs(self, root: Path) -> dict[str, dict]:
        found = {}
        for target in [f"//:gen_{i}" for i in range(self.n)] + ["//:bundle"]:
            proc = subprocess.run([str(self.anneal), "outputs", target, "--json", "--store-dir", "local"],
                                  cwd=root, env=self.env(), capture_output=True, timeout=120)
            data = json.loads(proc.stdout or b"{}")
            for o in data.get("outputs", []):
                found[o["path"]] = {"kind": o["kind"], "digest": o["digest"], "bytes": o.get("bytes")}
        return found

    def export(self, root: Path, target: str, dest: Path) -> bytes | None:
        dest.parent.mkdir(parents=True, exist_ok=True)
        if dest.exists():
            dest.unlink()
        proc = subprocess.run([str(self.anneal), "build", target, "--store-dir", "local", "--out", str(dest)],
                              cwd=root, env=self.env(), capture_output=True, timeout=300)
        return dest.read_bytes() if proc.returncode == 0 and dest.exists() else None

    def verify_outputs(self, root: Path, scenario: str, role: str) -> dict:
        """Export file artifacts (local cache only) and record digests of all artifacts."""
        exp_dir = self.scratch / "exports" / f"{scenario}-{role}"
        # Check stored file bytes before the export command can repair a bad hit.
        # The bundle also embeds all tree member bytes in deterministic order.
        digests = self.outputs(root)
        sha = {}
        for name in [f"art_{i}.bin" for i in range(self.n)] + ["bundle.txt"]:
            digest = digests.get(name, {}).get("digest") or ""
            if not re.fullmatch(r"[0-9a-f]{64}", digest):
                self.failures.append(f"{role} missing or invalid digest for {name}")
                continue
            blob = root / ".anneal/store/objects" / digest[:2] / digest[2:]
            if blob.is_symlink() or not blob.is_file():
                self.failures.append(f"{role} missing local CAS blob for {name}")
                continue
            sha[name] = hashlib.sha256(blob.read_bytes()).hexdigest()
            check(self.failures, f"{role} CAS bytes for {name}", sha[name], digest)
        exported = self.export(root, "//:bundle", exp_dir / "bundle.txt")
        check(self.failures, f"{role} exported bundle", hashlib.sha256(exported).hexdigest()
              if exported is not None else None, sha.get("bundle.txt"))
        result = {
            "file_sha256": sha,
            "artifact_digests": digests,
            "file_count": len(sha), "tree_count": sum(1 for d in digests.values() if d["kind"] == "tree"),
            "exported_bytes": len(exported or b""),
        }
        shutil.rmtree(exp_dir, ignore_errors=True)
        return result

    # ---------------------------------------------------------- comparisons

    def compare(self, step: dict, oracle: dict, edit: int, label: str) -> None:
        if step["exit"] != 0 or "outputs" not in step:
            self.failures.append(f"{label}: build failed (exit {step['exit']}): {step.get('error')}")
            return
        expect = expected_bytes(workspace_files(self.n, self.shared, self.unique, edit), self.n)
        exp_sha = {k: hashlib.sha256(v).hexdigest() for k, v in expect.items()}
        check(self.failures, f"{label} bytes vs independent expectation", step["outputs"]["file_sha256"], exp_sha)
        check(self.failures, f"{label} bytes vs clean oracle", step["outputs"]["file_sha256"], oracle["file_sha256"])
        check(self.failures, f"{label} artifact digests vs clean oracle",
              step["outputs"]["artifact_digests"], oracle["artifact_digests"])
        check(self.failures, f"{label} tree artifacts", step["outputs"]["tree_count"], self.n)

    def counts(self, step: dict, label: str, executed: int, remote_hits: int, local_hits: int = 0) -> None:
        s = step.get("summary") or {}
        check(self.failures, f"{label} executed", s.get("executed"), executed)
        check(self.failures, f"{label} remote_hits", s.get("remote_hits"), remote_hits)
        check(self.failures, f"{label} local_hits", s.get("local_hits"), local_hits)

    # ---------------------------------------------------------- scenarios

    def run(self, validation: str) -> dict:
        total = self.n + 1
        promo = self.expect_promotion
        self.start_server()
        oracle0 = self.build("oracle", "clean-v0", self.ws("oracle-v0", 0))
        self.counts(oracle0, "oracle v0", total, 0)
        oracle1 = self.build("oracle", "clean-v1", self.ws("oracle-v1", 1))
        self.counts(oracle1, "oracle v1", total, 0)
        if "outputs" not in oracle0 or "outputs" not in oracle1:
            self.failures.append("oracle builds failed; cannot compare")
            return self.report(validation)
        o0, o1 = oracle0["outputs"], oracle1["outputs"]
        self.compare(oracle0, o0, 0, "oracle v0")
        self.compare(oracle1, o1, 1, "oracle v1")

        # CI -> developer
        ci = self.build("ci_to_dev", "ci-producer", self.ws("ci", 0), remote="rw")
        self.counts(ci, "ci producer", total, 0)
        check(self.failures, "ci producer uploads", (ci["remote_stats"] or {}).get("uploads"), total if promo else 0)
        dev1 = self.ws("dev1", 0)
        c1 = self.build("ci_to_dev", "dev1-consumer", dev1, remote="ro")
        self.counts(c1, "dev1 consumer", 0 if promo else total, total if promo else 0)
        check(self.failures, "dev1 consumer uploads", (c1["remote_stats"] or {}).get("uploads"), 0)
        self.compare(c1, o0, 0, "dev1 consumer")
        warm = self.build("ci_to_dev", "dev1-local-rerun", dev1)
        self.counts(warm, "dev1 local rerun", 0, 0, total)

        # developer -> developer (one edited target + dependent bundle)
        write_workspace(dev1, workspace_files(self.n, self.shared, self.unique, 1))
        p2 = self.build("dev_to_dev", "dev1-edit-publish", dev1, remote="rw")
        self.counts(p2, "dev1 edit publish", 2, 0, total - 2)
        check(self.failures, "dev1 edit uploads", (p2["remote_stats"] or {}).get("uploads"), 2 if promo else 0)
        self.compare(p2, o1, 1, "dev1 edit publish")
        c2 = self.build("dev_to_dev", "dev2-consumer", self.ws("dev2", 1), remote="rw")
        self.counts(c2, "dev2 consumer", 0 if promo else total, total if promo else 0)
        check(self.failures, "dev2 consumer uploads", (c2["remote_stats"] or {}).get("uploads"), 0)
        self.compare(c2, o1, 1, "dev2 consumer")

        # authentication negative control: wrong bearer token
        bad = self.build("auth", "wrong-token-consumer", self.ws("intruder", 0), remote="ro", token="wrong-" + "0" * 26)
        self.counts(bad, "wrong token consumer", total, 0)
        check(self.failures, "wrong token rejected lookups", (bad["remote_stats"] or {}).get("errors"), total)
        check(self.failures, "wrong token downloaded bytes", (bad["remote_stats"] or {}).get("bytes_downloaded"), 0)
        self.compare(bad, o0, 0, "wrong token consumer")

        if validation != "skip":
            self.validation(promo, validation == "require")
        return self.report(validation)

    def validation(self, promo: bool, required: bool) -> None:
        keys = self.scratch / "keys"
        keys.mkdir(mode=0o700)
        good, wrong = keys / "signer", keys / "other"
        good.write_text(f"bench-ci:{secrets.token_hex(32)}\n")
        wrong.write_text(f"bench-ci:{secrets.token_hex(32)}\n")
        for k in (good, wrong):
            k.chmod(0o600)
        policy = ["--exec-mode", "hermetic", "--remote-assurance", "validated", "--local-assurance", "validated"]
        ns = ["--remote-cache-namespace", "validation"]
        signed = {"ANNEAL_REMOTE_SIGNING_KEY_FILE": str(good)}
        prod = self.ws("val-producer", 0)
        rc = self.build("validation", "producer-reproducibility", prod, remote="rw", extra_env=signed,
                        extra_args=policy + ns, cmd=["reproducibility", "check", "//:gen_0"])
        if rc["exit"] != 0:
            msg = f"validation producer reproducibility check exit {rc['exit']}: {rc.get('error')}"
            if required or promo:
                self.failures.append(msg)
            else:
                self.steps[-1]["note"] = "platform cannot run hermetic replay; validation controls recorded only"
            return
        pub = self.build("validation", "signed-publish", prod, remote="rw", extra_env=signed,
                         extra_args=policy + ns, cmd=["build", "//:gen_0"])
        check(self.failures, "signed publish evidence_uploads",
              (pub["remote_stats"] or {}).get("evidence_uploads"), 1 if promo else 0)
        cases = [
            ("positive-trusted-key", good, "1", 1 if promo else 0),
            ("negative-wrong-key", wrong, "1", 0),
            ("negative-import-disabled", good, "0", 0),
        ]
        for role, key, trust, expected in cases:
            ws = self.ws(f"val-{role}", 0)
            step = self.build("validation", role, ws, remote="ro",
                              extra_env={"ANNEAL_REMOTE_VERIFY_KEY_FILE": str(key), "ANNEAL_REMOTE_TRUST_VALIDATION": trust},
                              extra_args=policy + ns, cmd=["build", "//:gen_0"])
            rs = step["remote_stats"] or {}
            check(self.failures, f"validation {role} exit", step["exit"], 0)
            check(self.failures, f"validation {role} validations_imported", rs.get("validations_imported"), expected)
            check(self.failures, f"validation {role} remote_hits", (step["summary"] or {}).get("remote_hits"), expected)
            local = self.build("validation", f"{role}-local-rerun", ws, extra_args=policy, cmd=["build", "//:gen_0"])
            check(self.failures, f"validation {role} local validated hits",
                  (local["summary"] or {}).get("local_hits"), expected)
        # untrusted: unsigned publication into a separate namespace
        uns = self.ws("val-unsigned-producer", 0)
        # Same replay as the signed producer, so only the missing signature differs.
        replay = self.build("validation", "unsigned-reproducibility", uns, remote="rw",
                   extra_args=policy + ["--remote-cache-namespace", "unsigned"],
                   cmd=["reproducibility", "check", "//:gen_0"])
        check(self.failures, "unsigned replay exit", replay["exit"], 0)
        unsigned = self.build("validation", "unsigned-publish", uns, remote="rw",
                   extra_args=policy + ["--remote-cache-namespace", "unsigned"], cmd=["build", "//:gen_0"])
        check(self.failures, "unsigned publish exit", unsigned["exit"], 0)
        check(self.failures, "unsigned publish evidence_uploads",
              (unsigned["remote_stats"] or {}).get("evidence_uploads"), int(promo))
        ws = self.ws("val-negative-unsigned", 0)
        step = self.build("validation", "negative-unsigned", ws, remote="ro",
                          extra_env={"ANNEAL_REMOTE_VERIFY_KEY_FILE": str(good), "ANNEAL_REMOTE_TRUST_VALIDATION": "1"},
                          extra_args=policy + ["--remote-cache-namespace", "unsigned"], cmd=["build", "//:gen_0"])
        check(self.failures, "negative-unsigned exit", step["exit"], 0)
        if promo:
            check(self.failures, "unsigned record actually retrieved",
                  (step["remote_stats"] or {}).get("bytes_downloaded", 0) > 0, True)
        check(self.failures, "validation negative-unsigned validations_imported",
              (step["remote_stats"] or {}).get("validations_imported"), 0)
        check(self.failures, "validation negative-unsigned remote_hits", (step["summary"] or {}).get("remote_hits"), 0)

    def report(self, validation: str) -> dict:
        totals = {"bytes_downloaded": 0, "bytes_uploaded": 0, "derived_requests": 0, "remote_hits": 0}
        for s in self.steps:
            rs = s.get("remote_stats") or {}
            totals["bytes_downloaded"] += int(rs.get("bytes_downloaded") or 0)
            totals["bytes_uploaded"] += int(rs.get("bytes_uploaded") or 0)
            totals["derived_requests"] += s["derived_requests"]
            totals["remote_hits"] += int((s.get("summary") or {}).get("remote_hits") or 0)
        exp = expected_bytes(workspace_files(self.n, self.shared, self.unique), self.n)
        logical = sum(len(v) for v in exp.values()) + self.n * (2 * self.shared + self.unique)
        rep = {
            "schema": "anneal-bench-remote-v1",
            "transport": "loopback-127.0.0.1 (plain HTTP, no network emulation)",
            "platform": {"system": platform.system(), "machine": platform.machine()},
            "anneal_sha256": hashlib.sha256(self.anneal.read_bytes()).hexdigest(),
            "workspace": {"targets": self.n, "shared_payload_bytes": self.shared, "unique_bytes": self.unique,
                          "logical_output_bytes_per_build": logical,
                          "artifacts": {"files": self.n + 1, "trees": self.n}},
            "expect_promotion": self.expect_promotion, "validation": validation,
            "scratch_limit_bytes": SCRATCH_LIMIT, "peak_scratch_bytes": self.peak_scratch,
            "totals": totals, "steps": self.steps,
            "failures": self.failures, "passed": not self.failures,
        }
        return sanitize(rep, str(self.scratch), self.url)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--anneal", required=True, type=Path, help="anneal binary under test")
    ap.add_argument("--profile", choices=sorted(PROFILES), default="full")
    ap.add_argument("--smoke", action="store_true", help="bounded smoke mode (same as --profile smoke)")
    ap.add_argument("--json-out", type=Path, help="write sanitized evidence JSON here")
    ap.add_argument("--scratch", type=Path, help="scratch parent (default: system temp)")
    ap.add_argument("--keep", action="store_true", help="keep scratch directory")
    ap.add_argument("--expect-promotion", choices=["auto", "yes", "no"], default="auto",
                    help="auto: yes on Linux (enforced sandbox promotes), no elsewhere")
    ap.add_argument("--validation", choices=["auto", "require", "skip"], default="auto")
    args = ap.parse_args(argv)
    anneal = args.anneal.resolve()
    if not anneal.is_file() or not os.access(anneal, os.X_OK):
        print(f"error: --anneal {args.anneal} is not an executable file", file=sys.stderr)
        return 2
    profile = "smoke" if args.smoke else args.profile
    promo = {"yes": True, "no": False}.get(args.expect_promotion, platform.system() == "Linux")
    validation = args.validation
    if validation == "auto":
        validation = "require" if promo else "auto"
    if args.scratch:
        args.scratch.mkdir(parents=True, exist_ok=True)
    scratch = Path(tempfile.mkdtemp(prefix="anneal-bench-remote-", dir=args.scratch)).resolve()
    bench = Bench(anneal, scratch, profile, promo)
    code = 0
    try:
        report = bench.run(validation)
        report["profile"] = profile
        code = 0 if report["passed"] else 1
    except EnvError as e:
        report = sanitize({"schema": "anneal-bench-remote-v1", "passed": False, "environment_error": str(e),
                           "steps": bench.steps}, str(scratch), bench.url)
        code = 2
    finally:
        bench.stop_server()
        if not args.keep:
            shutil.rmtree(scratch, ignore_errors=True)
    text = json.dumps(report, indent=2, sort_keys=True)
    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(text + "\n")
    for s in report.get("steps", []):
        summ = s.get("summary") or {}
        rs = s.get("remote_stats") or {}
        print(f"{s['scenario']:>10} {s['role']:<34} exit={s['exit']} exec={summ.get('executed')} "
              f"remote={summ.get('remote_hits')} local={summ.get('local_hits')} "
              f"down={rs.get('bytes_downloaded', '-')} up={rs.get('bytes_uploaded', '-')} "
              f"req={s['derived_requests']} t={s['wall_seconds']}s", file=sys.stderr)
    for f in report.get("failures", []):
        print(f"FAIL {f}", file=sys.stderr)
    if report.get("environment_error"):
        print(f"ERROR {report['environment_error']}", file=sys.stderr)
    print(f"bench-remote: {'PASS' if code == 0 else 'FAIL'} (exit {code})", file=sys.stderr)
    return code


if __name__ == "__main__":
    sys.exit(main())
