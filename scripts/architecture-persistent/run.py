#!/usr/bin/env python3
"""Persistent private Cargo state + disposable test execution vs oracle, native and Anneal.

Every variant gets its own copy of the generated workspace; each step's edit is applied to all
copies, then the variants run in an order that rotates per step and round. Outcomes are compared
with the clean oracle (fresh target dir, CARGO_INCREMENTAL=0). See
docs/benchmarks/architecture-persistent.md.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import resource
import shutil
import subprocess
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import workload  # noqa: E402

REPO = Path(__file__).resolve().parents[2]
SCRATCH = REPO / "target/architecture/persistent"
CAP_BYTES = 2 << 30
TEST_LINE = re.compile(r"^test (\S+) \.\.\. (ok|FAILED|ignored)\s*$", re.M)
ANNEAL_FLAGS = ["test", "//:ws", "--json", "-v", "--exec-mode", "incremental",
                "--incremental-tests", "true", "--reuse-vendor", "true", "--machine-jobs", "2"]
BUILD_FILE = 'cargo_workspace(name="ws", vendor_proc_macro_inputs=[], reuse_test_dependencies=True)\n'


def sh(cmd, cwd, env, timeout=900):
    p = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True, timeout=timeout)
    return p.stdout, p.stderr, p.returncode


def disk_bytes(*paths: Path) -> int:
    seen, total = set(), 0
    for root in paths:
        if not root.exists():
            continue
        for dp, dns, fns in os.walk(root):
            for n in fns + dns:
                try:
                    st = os.lstat(os.path.join(dp, n))
                except FileNotFoundError:
                    continue
                if (st.st_dev, st.st_ino) not in seen:
                    seen.add((st.st_dev, st.st_ino))
                    total += st.st_blocks * 512
    return total


def cargo_signature(stdout: str, rc: int) -> tuple[dict, int]:
    """Signature from `cargo test --message-format=json` stdout (JSON lines + libtest text)."""
    tests, rebuilt = TEST_LINE.findall(stdout), 0
    for line in stdout.splitlines():
        if line.startswith("{"):
            j = json.loads(line)
            if j.get("reason") == "compiler-artifact" and not j.get("fresh"):
                rebuilt += 1
    built = rc == 0 or bool(tests)
    return {"build": "ok" if built else "error", "total": len(tests),
            "failed": sorted(n for n, s in tests if s == "FAILED")}, rebuilt


# ---------------------------------------------------------------- variants


class Variant:
    name = ""

    def __init__(self, vdir: Path, env: dict):
        self.vdir, self.ws, self.env = vdir, vdir / "ws", dict(env)

    def disk(self) -> int:
        return 0


class Oracle(Variant):
    name = "oracle"

    def run(self):
        tgt = self.vdir / "target"
        shutil.rmtree(tgt, ignore_errors=True)
        env = dict(self.env, CARGO_TARGET_DIR=str(tgt), CARGO_INCREMENTAL="0")
        out, err, rc = sh(["cargo", "test", "--offline", "--no-fail-fast", "--message-format=json"], self.ws, env)
        sig, rebuilt = cargo_signature(out, rc)
        self._disk = disk_bytes(tgt)
        return sig, {"units_rebuilt": rebuilt}

    def disk(self):
        return self._disk

    def after(self):
        shutil.rmtree(self.vdir / "target", ignore_errors=True)


class Native(Variant):
    name = "native"

    def run(self):
        env = dict(self.env, CARGO_TARGET_DIR=str(self.vdir / "target"), CARGO_INCREMENTAL="1")
        out, err, rc = sh(["cargo", "test", "--offline", "--no-fail-fast", "--message-format=json"], self.ws, env)
        sig, rebuilt = cargo_signature(out, rc)
        return sig, {"units_rebuilt": rebuilt}

    def disk(self):
        return disk_bytes(self.vdir / "target")


class Persistent(Variant):
    """Stable private target dir owned by Cargo; tests run against a disposable APFS clone."""

    name = "persistent"
    guard = False
    clone_exes = True  # False: run executables from the state (read-only) and clone only OUT_DIRs + tmp/

    def __init__(self, vdir, env):
        super().__init__(vdir, env)
        self.real, self.link, self.runs = vdir / "state", vdir / "tgt", 0
        self.real.mkdir(parents=True, exist_ok=True)
        self._point(self.real)
        self.manifest = vdir / "guard-manifest.json"

    def _point(self, dest: Path):
        tmp = self.vdir / "tgt.swap"
        if tmp.is_symlink():
            tmp.unlink()
        os.symlink(dest, tmp)
        os.replace(tmp, self.link)

    def disk(self):
        return disk_bytes(self.real, self.manifest)

    # -- content guard (only in PersistentGuarded) ----------------------------------------
    def _inventory(self) -> dict:
        inv = {}
        for dp, dns, fns in os.walk(self.ws):
            dns[:] = [d for d in dns if d not in ("target", ".git", ".anneal")]
            for n in fns:
                p = Path(dp, n)
                inv[str(p.relative_to(self.ws))] = [hashlib.sha256(p.read_bytes()).hexdigest(), p.stat().st_mtime_ns]
        return inv

    def _package_of(self, rel: str) -> str | None:
        p = (self.ws / rel).parent
        while p != self.ws and self.ws in p.parents:
            toml = p / "Cargo.toml"
            if toml.exists():
                m = re.search(r'^name\s*=\s*"([^"]+)"', toml.read_text(), re.M)
                if m:
                    return m.group(1)
            p = p.parent
        return None

    def _strip(self, pred) -> int:
        fp = self.real / "debug/.fingerprint"
        n = 0
        for d in (fp.iterdir() if fp.exists() else []):
            if pred(d):
                shutil.rmtree(d)
                n += 1
        return n

    def guard_pre(self) -> tuple[dict, dict]:
        cur = self._inventory()
        if not self.manifest.exists():
            return cur, {"changed": 0}
        prev = json.loads(self.manifest.read_text())
        built_at, old = prev["built_at_ns"], prev["files"]
        changed = sorted(k for k in set(cur) | set(old) if cur.get(k, [None])[0] != old.get(k, [None])[0])
        blind = [k for k in changed if k in cur and cur[k][1] <= built_at]
        undeclared = [k for k in changed if not k.endswith(".rs") and Path(k).name not in ("Cargo.toml", "Cargo.lock")]
        stripped = 0
        for k in blind:
            pkg = self._package_of(k)
            # A root-level mtime-blind change has no single owner: drop every fingerprint.
            stripped += self._strip(lambda d, pkg=pkg: pkg is None or re.fullmatch(re.escape(pkg) + r"-[0-9a-f]+", d.name))
        if undeclared:  # any build script may read non-Rust files without declaring them
            # Dropping only the run-build-script fingerprint reruns the script, but Cargo keeps the
            # package's lib Fresh (its rerun-if-changed list is unchanged), so dependents keep a
            # stale rlib. Invalidate every unit of each package that has a build script.
            fp = self.real / "debug/.fingerprint"
            pkgs = {d.name.rsplit("-", 1)[0] for d in (fp.iterdir() if fp.exists() else [])
                    if any(f.name.startswith("run-build-script") for f in d.iterdir())}
            stripped += self._strip(lambda d: d.name.rsplit("-", 1)[0] in pkgs)
        return cur, {"changed": len(changed), "mtime_blind": blind, "undeclared": undeclared, "fingerprints_stripped": stripped}

    # -- build + disposable execution --------------------------------------------------------
    def run(self):
        extra, cur = {}, None
        started = time.time_ns()
        if self.guard:
            t = time.perf_counter()
            cur, extra["guard"] = self.guard_pre()
            extra["guard_s"] = time.perf_counter() - t
        env = dict(self.env, CARGO_TARGET_DIR=str(self.link), CARGO_INCREMENTAL="1")
        t = time.perf_counter()
        out, err, rc = sh(["cargo", "test", "--offline", "--no-run", "--message-format=json"], self.ws, env)
        extra["cargo_s"] = time.perf_counter() - t
        if self.guard:
            self.manifest.write_text(json.dumps({"built_at_ns": started, "files": cur}))
        exes, rebuilt = [], 0
        for line in out.splitlines():
            j = json.loads(line) if line.startswith("{") else {}
            if j.get("reason") == "compiler-artifact":
                rebuilt += not j.get("fresh")
                if j.get("executable") and j["profile"]["test"]:
                    exes.append((j["executable"], Path(j["manifest_path"]).parent, j["package_id"]))
        extra["units_rebuilt"] = rebuilt
        if rc != 0:
            return {"build": "error", "total": 0, "failed": []}, extra
        t = time.perf_counter()
        self.runs += 1
        clone = self.vdir / f"exec-{self.runs}"
        # Only what tests reach through the target path: their executables, OUT_DIRs and tmp/.
        # Writes anywhere else under the target fail (missing in the clone, denied in the state).
        # A fresh clone of an executable pays macOS's first-exec assessment (~70 ms per binary here).
        (clone / "debug/deps").mkdir(parents=True)
        dbg = self.real / "debug"
        if self.clone_exes:
            sh(["/bin/cp", "-c", *[str(dbg / "deps" / Path(e).name) for e, _, _ in exes], str(clone / "debug/deps")],
               self.vdir, self.env)
        else:
            exes = [(str(self.real / Path(e).relative_to(self.link)), d, i) for e, d, i in exes]
        for sub in (dbg / "build", self.real / "tmp"):
            if sub.exists():
                sh(["/bin/cp", "-c", "-R", str(sub), str(clone / sub.relative_to(self.real).parent)], self.vdir, self.env)
        self._point(clone)
        extra["clone_s"] = time.perf_counter() - t
        profile = (f'(version 1)(allow default)(deny file-write* (subpath "{self.real.resolve()}") '
                   f'(subpath "{self.ws.resolve()}"))')
        text, t = "", time.perf_counter()
        try:
            for exe, pkg_dir, _ in exes:
                o, e, _ = sh(["/usr/bin/sandbox-exec", "-p", profile, exe], pkg_dir,
                             dict(self.env, CARGO_MANIFEST_DIR=str(pkg_dir)))
                text += o
        finally:
            self._point(self.real)
        extra["tests_s"] = time.perf_counter() - t
        t = time.perf_counter()
        extra["absorbed_writes"] = self._diff(clone)
        shutil.rmtree(clone)
        extra["discard_s"] = time.perf_counter() - t
        tests = TEST_LINE.findall(text)
        return {"build": "ok", "total": len(tests), "failed": sorted(n for n, s in tests if s == "FAILED")}, extra

    def _diff(self, clone: Path) -> list[str]:
        """Files the tests wrote: they landed in the clone and are discarded with it."""
        changed = []
        for dp, _, fns in os.walk(clone):
            for n in fns:
                p = Path(dp, n)
                orig = self.real / p.relative_to(clone)
                a = p.stat()
                b = orig.stat() if orig.exists() else None
                if b is None or (a.st_size, a.st_mtime_ns) != (b.st_size, b.st_mtime_ns):
                    changed.append(str(p.relative_to(clone)))
        return changed


class PersistentGuarded(Persistent):
    name = "persistent-guarded"
    guard = True


class PersistentInPlace(Persistent):
    name = "persistent-inplace"
    clone_exes = False


class PersistentGuardedInPlace(PersistentGuarded):
    name = "persistent-guarded-inplace"
    clone_exes = False


class Anneal(Variant):
    def __init__(self, vdir, env, name, binary):
        super().__init__(vdir, env)
        self.name, self.binary = name, binary
        (self.ws / "BUILD").write_text(BUILD_FILE)
        self.env.update(ANNEAL_STORE_DIR=str(vdir / "store"), XDG_CACHE_HOME=str(vdir / "xdg-cache"),
                        XDG_CONFIG_HOME=str(vdir / "xdg-config"))

    def run(self):
        out, err, rc = sh([str(self.binary), *ANNEAL_FLAGS], self.ws, self.env)
        try:
            doc = json.loads(out)
        except json.JSONDecodeError:
            return {"build": "error", "total": 0, "failed": [], "stderr": err[-800:]}, {"rc": rc}
        failed, total, build = [], 0, "ok"
        for a in doc["actions"]:
            total += (a.get("cases") or {}).get("total", 0)
            failed += [c["name"] for c in a.get("failed_cases") or []]
            if a["code"] not in ("ok", "test_failed"):
                build = a["code"]
        return {"build": build, "total": total, "failed": sorted(failed)}, {"summary": doc.get("summary"), "rc": rc}

    def disk(self):
        return disk_bytes(self.vdir / "store", self.vdir / "xdg-cache", self.ws / ".anneal")


# ---------------------------------------------------------------- driver


def cpu() -> float:
    """User+system CPU of this harness and every reaped descendant (cargo, rustc, tests, anneal)."""
    c, s = resource.getrusage(resource.RUSAGE_CHILDREN), resource.getrusage(resource.RUSAGE_SELF)
    return c.ru_utime + c.ru_stime + s.ru_utime + s.ru_stime


def sha(p: Path) -> str:
    return hashlib.sha256(p.read_bytes()).hexdigest()


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--rounds", type=int, default=3)
    ap.add_argument("--output", type=Path, default=REPO / "docs/benchmarks/architecture-persistent.jsonl")
    ap.add_argument("--anneal-release", type=Path, default=REPO / "target/architecture/before/anneal")
    ap.add_argument("--anneal-debug", type=Path, default=REPO / "target/architecture/anneal")
    ap.add_argument("--steps", default="", help="comma-separated subset of step names")
    ap.add_argument("--first-round", type=int, default=0, help="resume: round index to start at")
    ap.add_argument("--append", action="store_true", help="append to --output (no new meta record)")
    ap.add_argument("--variants", default="oracle,native,persistent,persistent-guarded,anneal-release,anneal-debug")
    ap.add_argument("--series", default="clone-exes", help="label stored on every record")
    args = ap.parse_args()
    steps = [s for s in workload.STEPS if not args.steps or s[0] in args.steps.split(",")]
    env = dict(os.environ, CARGO_BUILD_JOBS="2", CARGO_NET_OFFLINE="true", CARGO_TERM_COLOR="never")
    env.pop("CARGO_TARGET_DIR", None)
    selected = set(args.variants.split(","))
    if "oracle" not in selected:
        ap.error("--variants must include oracle for the clean Cargo comparison")
    binaries = {"anneal-release": args.anneal_release.resolve(), "anneal-debug": args.anneal_debug.resolve()}
    meta = {"kind": "meta", "date": time.strftime("%Y-%m-%dT%H:%M:%S%z"), "host": platform.platform(),
            "cpus": os.cpu_count(), "rustc": sh(["rustc", "-V"], REPO, env)[0].strip(),
            "cargo": sh(["cargo", "-V"], REPO, env)[0].strip(), "jobs": 2, "rounds": args.rounds,
            "crates": len(workload.CRATES), "modules_per_crate": workload.MODULES,
            "binaries": {k: {"path": str(v.relative_to(REPO)) if v.is_relative_to(REPO) else v.name, "sha256": sha(v),
                             "wrapper_sha256": sha(v.parent / "anneal-rustc-wrapper")} for k, v in binaries.items() if k in selected}}
    args.output.parent.mkdir(parents=True, exist_ok=True)
    out = args.output.open("a" if args.append else "w")
    if not args.append:
        out.write(json.dumps(meta) + "\n")
    print(json.dumps(meta), flush=True)
    for rnd in range(args.first_round, args.first_round + args.rounds):
        root = SCRATCH / f"round-{rnd}"
        shutil.rmtree(root, ignore_errors=True)
        template = root / "template"
        workload.generate(template)
        sh(["cargo", "generate-lockfile", "--offline", "-q"], template, env)
        variants = []
        for cls, extra in [(Oracle, ()), (Native, ()), (Persistent, ()), (PersistentGuarded, ()),
                           (PersistentInPlace, ()), (PersistentGuardedInPlace, ()),
                           (Anneal, ("anneal-release", binaries["anneal-release"])),
                           (Anneal, ("anneal-debug", binaries["anneal-debug"]))]:
            if (extra[0] if extra else cls.name) not in selected:
                continue
            vdir = root / (extra[0] if extra else cls.name)
            shutil.copytree(template, vdir / "ws")
            variants.append(cls(vdir, env, *extra))
        for si, (step, challenge, desc, edit) in enumerate([("cold", "cold", "empty state", None), *steps]):
            if edit:
                for v in variants:
                    edit(v.ws)
            k = (si + rnd) % len(variants)
            order = variants[k:] + variants[:k]
            results = {}
            for v in order:
                load = os.getloadavg()[0]
                c0 = cpu()
                t0 = time.perf_counter()
                sig, extra = v.run()
                wall = time.perf_counter() - t0
                c1 = cpu()
                results[v.name] = rec = {
                    "kind": "step", "series": args.series, "round": rnd, "step": step, "challenge": challenge, "description": desc,
                    "variant": v.name, "position": order.index(v), "wall_s": round(wall, 3),
                    "cpu_s": round(c1 - c0, 3),
                    "disk_bytes": v.disk(), "loadavg_1m": round(load, 1), "signature": sig, **extra}
                if hasattr(v, "after"):
                    v.after()
            oracle = results["oracle"]["signature"]
            for v in variants:
                r = results[v.name]
                r["matches_oracle"] = r["signature"] == oracle
                out.write(json.dumps(r) + "\n")
            out.flush()
            used = disk_bytes(SCRATCH)
            print(f"round {rnd} {step:18s} " + " ".join(
                f"{n}={r['wall_s']:.1f}s{'' if r['matches_oracle'] else '!'}" for n, r in results.items())
                + f" scratch={used >> 20}MiB", flush=True)
            if used > CAP_BYTES:
                raise SystemExit(f"scratch {used} exceeds cap")
        shutil.rmtree(root)
    out.close()


if __name__ == "__main__":
    main()
