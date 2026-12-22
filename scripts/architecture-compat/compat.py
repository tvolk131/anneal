#!/usr/bin/env python3
"""Continuous Cargo/rustc compatibility qualification for Anneal-managed Rust.

Anneal is built once with our usual toolchain. This runner drives that binary
against *other* project toolchains and checks each step of a fixed edit plan
against an isolated, clean, native Cargo run that uses the same compiler.

Subcommands
  identities  Resolve official channel manifests into pinned identity records.
  detect      Compare current identities with the recorded ones (new releases).
  run         Qualify toolchains: differential steps, reuse, cross-toolchain.
  report      Render JSONL evidence as Markdown.
  validate    Offline checks of the plan, the matrix, and recorded records.

Toolchain specs (``--toolchain ID=SPEC``):
  nix                     ANNEAL_TOOLCHAIN_MANIFEST (our usual dev toolchain)
  pinned:VERSION[@DATE]   Official archives via ``anneal toolchain add rust``.
                          VERSION is X.Y.Z, ``beta`` or ``nightly``; DATE pins a
                          dated dist directory so the identity never moves.
  local:ROOT              ``[toolchains.rust] root`` (an immutable sysroot)
  host:BIN_DIR            ``--host-toolchains`` with BIN_DIR first on PATH

Stdlib only; requires Python 3.11+ (``tomllib``). All writes stay inside
``--scratch``.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import time
import tomllib
import urllib.request
from dataclasses import dataclass, field
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import fixture  # noqa: E402

SCHEMA = "architecture-compat/v1"
REPO = Path(__file__).resolve().parents[2]
MATRIX = Path(__file__).resolve().parent / "matrix.json"
RECORD = REPO / "docs" / "benchmarks" / "architecture-compat.json"
DIST = "https://static.rust-lang.org/dist"
TIMEOUT = 1200
HERMETIC_STEPS = ("cold", "rename-build-input", "compile-repair", "feature-off")
QUICK_STEPS = ("cold", "noop", "build-input", "proc-macro", "feature-on", "test-fails",
               "compile-error", "compile-repair")
PLATFORM_TRIPLES = {
    "macos-aarch64": "aarch64-apple-darwin",
    "macos-x86_64": "x86_64-apple-darwin",
    "linux-x86_64": "x86_64-unknown-linux-gnu",
    "linux-aarch64": "aarch64-unknown-linux-gnu",
}
CHANNEL_RE = re.compile(r"^(?:\d+\.\d+\.\d+|beta|nightly)$")
DATE_RE = re.compile(r"^\d{4}-\d{2}-\d{2}$")


def host_platform() -> str:
    os_name = {"Darwin": "macos", "Linux": "linux"}.get(platform.system(), platform.system().lower())
    arch = {"arm64": "aarch64", "aarch64": "aarch64", "x86_64": "x86_64", "AMD64": "x86_64"}.get(
        platform.machine(), platform.machine())
    return f"{os_name}-{arch}"


# --------------------------------------------------------------------------- identities


def parse_channel_manifest(text: str, platforms: list[str], manifest_sha256: str | None = None) -> dict:
    """Reduce an official ``channel-rust-*.toml`` to a pinned identity record."""

    doc = tomllib.loads(text)
    pkg = doc["pkg"]
    version = pkg["rustc"]["version"]
    record = {
        "date": doc["date"],
        "rustc": version,
        "release": version.split(" ", 1)[0],
        "manifest_sha256": manifest_sha256 or hashlib.sha256(text.encode()).hexdigest(),
        "platforms": {},
    }
    for plat in platforms:
        triple = PLATFORM_TRIPLES[plat]
        comps = {}
        for name in ("rustc", "cargo", "rust-std"):
            target = pkg.get(name, {}).get("target", {}).get(triple, {})
            if not target.get("available"):
                comps = None
                break
            comps[name] = {"url": target.get("xz_url") or target["url"],
                           "sha256": target.get("xz_hash") or target["hash"]}
        record["platforms"][plat] = comps
    return record


def pinned_spec(channel: str, record: dict) -> str:
    """The spec that reproduces ``record`` exactly, independent of later releases."""

    if channel == "stable":
        return f"pinned:{record['release']}"
    return f"pinned:{channel}@{record['date']}"


def fetch(url: str, timeout: int = 60) -> str:
    request = urllib.request.Request(url, headers={"User-Agent": "anneal-compat-ci"})
    with urllib.request.urlopen(request, timeout=timeout) as response:  # noqa: S310 (fixed https base)
        return response.read().decode()


def cmd_identities(args) -> int:
    platforms = args.platforms.split(",")
    out = {"schema": SCHEMA, "resolved_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "channels": {}}
    for channel in args.channels.split(","):
        if args.from_dir:
            text = (Path(args.from_dir) / f"channel-rust-{channel}.toml").read_text()
        else:
            text = fetch(f"{args.dist_base}/channel-rust-{channel}.toml")
        record = parse_channel_manifest(text, platforms)
        record["spec"] = pinned_spec(channel, record)
        out["channels"][channel] = record
    Path(args.out).parent.mkdir(parents=True, exist_ok=True)
    Path(args.out).write_text(json.dumps(out, indent=2, sort_keys=True) + "\n")
    for channel, record in out["channels"].items():
        print(f"{channel}: {record['rustc']} -> {record['spec']}")
    return 0


def detect(recorded: dict, current: dict) -> dict:
    """Decide which channels need qualification.

    A new stable release is a *qualification* trigger. Beta and nightly move
    constantly, so their change only schedules an *advisory* early warning.
    """

    rec = recorded.get("identities", {})
    cur = current["channels"]
    changes = {}
    for channel, record in cur.items():
        old = rec.get(channel)
        if old is None:
            changes[channel] = "unrecorded"
        elif channel == "stable" and old.get("release") != record["release"]:
            changes[channel] = "new-release"
        elif old.get("manifest_sha256") != record["manifest_sha256"]:
            changes[channel] = "new-build"
    specs = {channel: record["spec"] for channel, record in cur.items()}
    return {
        "changes": changes,
        "new_stable": changes.get("stable") in ("new-release", "unrecorded"),
        "specs": specs,
    }


def cmd_detect(args) -> int:
    recorded = json.loads(Path(args.recorded).read_text())
    current = json.loads(Path(args.current).read_text())
    result = detect(recorded, current)
    print(json.dumps(result, indent=2, sort_keys=True))
    if args.github_output:
        with open(args.github_output, "a") as fh:
            fh.write(f"new_stable={'true' if result['new_stable'] else 'false'}\n")
            fh.write(f"changes={json.dumps(result['changes'], sort_keys=True)}\n")
            for channel, spec in result["specs"].items():
                fh.write(f"{channel}_spec={spec}\n")
    return 0


# --------------------------------------------------------------------------- toolchains


@dataclass
class Toolchain:
    id: str
    spec: str
    tier: str = "qualified"
    provider: str = ""
    anneal_toml: str | None = None  # None: keep ANNEAL_TOOLCHAIN_MANIFEST (nix)
    host_mode: bool = False
    host_path: str = ""
    cargo: str = ""
    rustc: str = ""
    native_path: list[str] = field(default_factory=list)
    native_env: dict = field(default_factory=dict)
    identity: dict = field(default_factory=dict)
    setup_error: str = ""
    generated_toml: str | None = None  # the config exactly as `anneal toolchain add` wrote it
    workarounds: list[str] = field(default_factory=list)
    # Compiler-cache hits the cold step took in a fresh store: same-compiler
    # peer reuse inside one invocation (Linux shares within a run). The cross
    # chain treats only hits above this baseline as reuse across compilers.
    cold_hits: int | None = None


def parse_toolchain_arg(raw: str, advisory: set[str]) -> Toolchain:
    if "=" not in raw:
        raise SystemExit(f"--toolchain expects ID=SPEC, got {raw!r}")
    ident, spec = raw.split("=", 1)
    kind = spec.split(":", 1)[0]
    if kind not in ("nix", "pinned", "local", "host"):
        raise SystemExit(f"unknown toolchain provider in {spec!r}")
    if kind == "pinned":
        version, _, date = spec.split(":", 1)[1].partition("@")
        if not CHANNEL_RE.match(version) or (date and not DATE_RE.match(date)):
            raise SystemExit(f"invalid pinned spec {spec!r}")
    tier = "advisory" if ident in advisory or kind == "host" else "qualified"
    return Toolchain(id=ident, spec=spec, tier=tier, provider=kind)


def rustc_identity(rustc: str, env: dict) -> dict:
    out = subprocess.run([rustc, "-vV"], env=env, capture_output=True, text=True, timeout=60)
    fields = dict(line.split(": ", 1) for line in out.stdout.splitlines() if ": " in line)
    return {"release": fields.get("release", ""), "commit": fields.get("commit-hash", ""),
            "host": fields.get("host", ""), "llvm": fields.get("LLVM version", ""),
            "version": out.stdout.splitlines()[0] if out.stdout else out.stderr.strip()[:200]}


def resolve_toolchain(tc: Toolchain, ctx) -> None:
    """Fill in how Anneal and native Cargo each reach the same compiler."""

    kind, _, arg = tc.spec.partition(":")
    if kind == "nix":
        manifest = os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST", "")
        if not manifest:
            tc.setup_error = "nix spec needs ANNEAL_TOOLCHAIN_MANIFEST (run inside nix develop)"
            return
        rust = json.loads(Path(manifest).read_text())["toolchains"]["rust"]
        tools = rust["tools"]
        tc.cargo, tc.rustc = tools["cargo"], tools["rustc"]
        tc.native_path = sorted({str(Path(p).parent) for p in tools.values()})
        tc.native_env = dict(rust.get("env", {}))
        tc.anneal_toml = None
    elif kind == "local":
        root = Path(arg).expanduser().resolve()
        tc.cargo, tc.rustc = str(root / "bin/cargo"), str(root / "bin/rustc")
        tc.native_path = [str(root / "bin")]
        tools = '{ cargo = "bin/cargo", rustc = "bin/rustc"' + (
            ', xcrun = "/usr/bin/xcrun" }' if sys.platform == "darwin" else " }")
        tc.anneal_toml = (f'[toolchains.rust]\nroot = "{root}"\nhost_abi = "rust-linker"\ntools = {tools}\n')
    elif kind == "host":
        bin_dir = Path(arg).expanduser().resolve()
        tc.cargo, tc.rustc = str(bin_dir / "cargo"), str(bin_dir / "rustc")
        tc.native_path = [str(bin_dir)]
        tc.host_mode, tc.host_path = True, str(bin_dir)
        tc.anneal_toml = ""
    else:
        provision_pinned(tc, arg, ctx)
        if tc.setup_error:
            return
    if not Path(tc.rustc).exists():
        tc.setup_error = f"rustc not found at {tc.rustc}"
        return
    tc.identity.update(rustc_identity(tc.rustc, native_env(tc, ctx, Path(ctx.scratch))))


def provision_pinned(tc: Toolchain, arg: str, ctx) -> None:
    version, _, date = arg.partition("@")
    stage = Path(ctx.scratch) / "pins" / tc.id
    shutil.rmtree(stage, ignore_errors=True)
    stage.mkdir(parents=True)
    env = anneal_env(ctx, None)
    if date:
        env["ANNEAL_RUST_DIST_BASE"] = f"{DIST}/{date}"
    add = run([ctx.anneal, "--workspace-root", str(stage), "toolchain", "add", "rust", version,
               "--platforms", ctx.platform, "--json"], env=env, cwd=stage, timeout=300)
    if add.returncode != 0:
        tc.setup_error = f"toolchain add failed: {tail(add)}"
        return
    prov = run([ctx.anneal, "--workspace-root", str(stage), "toolchain", "provision", "--apply", "rust",
                "--json"], env=env, cwd=stage, timeout=1800)
    if prov.returncode != 0:
        tc.setup_error = f"toolchain provision failed: {tail(prov)}"
        return
    doc = json.loads(prov.stdout)
    item = doc["provisioned"][0]
    sysroot = Path(doc["items"][0]["cache_dir"])
    tc.anneal_toml = tc.generated_toml = (stage / "anneal.toml").read_text()
    tc.cargo, tc.rustc = str(sysroot / "bin/cargo"), str(sysroot / "bin/rustc")
    tc.native_path = [str(sysroot / "bin")]
    pin = tomllib.loads(tc.anneal_toml)["toolchains"]["rust"]["platforms"][ctx.platform]["components"]
    tc.identity.update({"anneal_identity": item["identity"], "dist_date": date or None,
                        "components": {c["subdir"]: c["sha256"] for c in pin}})


# --------------------------------------------------------------------------- processes


def run(cmd, env, cwd, timeout=TIMEOUT) -> subprocess.CompletedProcess:
    try:
        return subprocess.run([str(c) for c in cmd], env=env, cwd=cwd, capture_output=True, text=True,
                              timeout=timeout)
    except subprocess.TimeoutExpired as exc:
        return subprocess.CompletedProcess(cmd, 124, exc.stdout or "", f"timeout after {timeout}s")


def tail(proc, limit=600) -> str:
    text = (proc.stderr or "") + (proc.stdout or "")
    return text.strip()[-limit:]


BASE_PATH = "/usr/bin:/bin"


def anneal_env(ctx, tc: Toolchain | None) -> dict:
    """A sealed environment: nothing from the caller's Cargo, rustup or Anneal setup."""

    scratch = Path(ctx.scratch)
    env = {
        "PATH": BASE_PATH,
        "HOME": str(scratch / "home"),
        "XDG_CACHE_HOME": str(scratch / "home/cache"),
        "ANNEAL_TOOLCHAIN_CACHE": str(scratch / "toolchains"),
        "ANNEAL_STORE_DIR": "local",
        "GIT_CEILING_DIRECTORIES": str(scratch),
        "LANG": "C.UTF-8",
    }
    if ctx.wrapper:
        env["ANNEAL_RUSTC_WRAPPER"] = ctx.wrapper
    if tc is not None and tc.provider == "nix":
        env["ANNEAL_TOOLCHAIN_MANIFEST"] = os.environ["ANNEAL_TOOLCHAIN_MANIFEST"]
    if tc is not None and tc.host_mode:
        env["PATH"] = f"{tc.host_path}:{BASE_PATH}"
    return env


def native_env(tc: Toolchain, ctx, target_dir: Path) -> dict:
    scratch = Path(ctx.scratch)
    env = dict(tc.native_env)
    env.update({
        "PATH": ":".join(tc.native_path + [BASE_PATH]),
        "HOME": str(scratch / "home"),
        "CARGO_HOME": str(scratch / "native-cargo-home"),
        "CARGO_TARGET_DIR": str(target_dir),
        "RUSTC": tc.rustc,
        "LANG": "C.UTF-8",
    })
    return env


# --------------------------------------------------------------------------- observations

RESULT_RE = re.compile(r"test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored")
FAILED_RE = re.compile(r"^test (\S.*?) \.\.\. FAILED$", re.M)


def parse_libtest(output: str) -> dict:
    passed = failed = ignored = 0
    for match in RESULT_RE.finditer(output):
        passed += int(match[1])
        failed += int(match[2])
        ignored += int(match[3])
    return {"total": passed + failed + ignored, "failed": failed, "skipped": ignored,
            "failed_cases": sorted(set(FAILED_RE.findall(output)))}


def summarize_anneal(doc: dict) -> dict:
    total = failed = skipped = 0
    failed_cases = set()
    for action in doc.get("actions", []):
        cases = action.get("cases") or {}
        total += cases.get("total", 0)
        failed += cases.get("failed", 0)
        skipped += cases.get("skipped", 0)
        for case in action.get("failed_cases") or []:
            failed_cases.add(case.get("name", "") if isinstance(case, dict) else str(case))
    return {"total": total, "failed": failed, "skipped": skipped, "failed_cases": sorted(failed_cases)}


def short_case(name: str) -> str:
    return name.rsplit("::", 1)[-1].split(" ")[0]


# Top-level Anneal errors that mean Anneal and this Cargo disagree, not that the
# harness or environment is wrong: a real failure (advisory-fail on nightly),
# never "blocked".
INCOMPATIBILITIES = {"declared-output-missing"}


def classify_setup_failure(message: str) -> str | None:
    if "did not produce declared output" in message:
        return "declared-output-missing"
    if "anneal-rustc-wrapper" in message and "could not execute process" in message \
            and "No such file or directory" in message:
        # Linux: the wrapper exists, but its ELF interpreter (a /nix/store
        # glibc) is not inside the sandbox, so exec reports ENOENT.
        return "wrapper-closure-outside-sandbox"
    if "Library not loaded" in message or "error while loading shared libraries" in message:
        if "/nix/store" in message:
            return "wrapper-closure-outside-sandbox"
        return "dynamic-library-unreachable"
    if "does not declare required tool `xcrun`" in message:
        return "pinned-config-missing-xcrun"
    if "toolchain" in message and ("not found" in message or "does not declare" in message):
        return "toolchain-resolution"
    return None


def observe_anneal(ctx, tc: Toolchain, ws: Path, mode: str, *, selected=False) -> dict:
    env = anneal_env(ctx, tc)
    base = [ctx.anneal, "--workspace-root", str(ws)]
    if tc.host_mode:
        base.append("--host-toolchains")
    if mode == "hermetic":
        base += ["--exec-mode", "hermetic"]
    started = time.monotonic()
    target = "//:ws[test:unit:compat-app]" if selected else fixture.TARGET
    detail = ["--exec-mode", "incremental", "-v"] if selected else []
    proc = run(base + ["test", "--json", *detail, target], env=env, cwd=ws)
    seconds = round(time.monotonic() - started, 2)
    try:
        doc = json.loads(proc.stdout)
    except json.JSONDecodeError:
        return {"exit": proc.returncode, "ok": False, "error": tail(proc), "seconds": seconds,
                "setup_failure": classify_setup_failure(tail(proc, 4000)) or "no-json"}
    messages = " ".join((a.get("message") or "") for a in doc.get("actions", []))
    top_error = (doc.get("error") or {}).get("message", "")
    if top_error:
        messages = f"{top_error} {messages}"
    obs = {"exit": proc.returncode, "ok": bool(doc.get("ok")), "seconds": seconds,
           "summary": doc.get("summary", {}), "rustc": doc.get("rustc", {}), **summarize_anneal(doc),
           "setup_failure": classify_setup_failure(messages) or ("command-error" if top_error else None)}
    if selected:
        obs["checkpoint"] = next((a["cargo_test"] for a in doc.get("actions", []) if a.get("cargo_test")), None)
        if not obs["ok"]:
            obs["error"] = messages[-600:]
        return obs
    probe_bin = ws.parent / f"probe-anneal-{tc.id}"
    probe_bin.unlink(missing_ok=True)
    build = run(base + ["build", fixture.PROBE_LABEL, "--out", str(probe_bin)], env=env, cwd=ws)
    obs["probe"] = run_probe(probe_bin) if build.returncode == 0 else None
    if obs["setup_failure"] or not obs["ok"]:
        obs["error"] = messages[:600]
    return obs


def run_probe(binary: Path):
    if not binary.exists():
        return None
    proc = subprocess.run([str(binary)], capture_output=True, text=True, timeout=60, env={"PATH": BASE_PATH})
    binary.unlink(missing_ok=True)
    try:
        return json.loads(proc.stdout)
    except json.JSONDecodeError:
        return {"unparsed": proc.stdout[:400], "exit": proc.returncode}


def observe_native(ctx, tc: Toolchain, ws: Path, label: str, *, selected=False) -> dict:
    """Clean Cargo on a private copy: fresh target dir, empty CARGO_HOME, offline, locked."""

    copy = Path(ctx.scratch) / "native" / f"{tc.id}-{label}"
    shutil.rmtree(copy, ignore_errors=True)
    shutil.copytree(ws, copy, ignore=shutil.ignore_patterns(".anneal", "target"))
    env = native_env(tc, ctx, copy / "target")
    started = time.monotonic()
    targets = ["-p", "compat-app", "--lib"] if selected else ["--workspace"]
    test = run([tc.cargo, "test", *targets, "--offline", "--locked", "--no-fail-fast"], env=env, cwd=copy)
    obs = {"exit": test.returncode, "ok": test.returncode == 0, **parse_libtest(test.stdout + test.stderr)}
    if not selected:
        build = run([tc.cargo, "build", "--offline", "--locked", "-p", fixture.PROBE_PACKAGE, "--bin", "probe"],
                    env=env, cwd=copy)
        probe = copy / "target" / "debug" / "probe"
        obs["probe"] = run_probe(probe) if build.returncode == 0 else None
    obs["seconds"] = round(time.monotonic() - started, 2)
    if not obs["ok"]:
        obs["error"] = tail(test, 400)
    shutil.rmtree(copy, ignore_errors=True)
    return obs


# --------------------------------------------------------------------------- checks


def compare(step: fixture.Step, anneal: dict, native: dict, tc: Toolchain, reuse: str) -> list[str]:
    """Problems that disqualify a step. Empty means the step passes."""

    problems = []
    if anneal.get("setup_failure"):
        return [f"anneal-setup:{anneal['setup_failure']}"]
    if native["ok"] != step.expect_ok:
        problems.append(f"native-unexpected:{'ok' if native['ok'] else 'failed'}")
    if anneal["ok"] != native["ok"]:
        problems.append(f"divergence:ok anneal={anneal['ok']} native={native['ok']}")
    for key in ("total", "failed", "skipped"):
        if anneal.get(key) != native.get(key):
            problems.append(f"divergence:{key} anneal={anneal.get(key)} native={native.get(key)}")
    a_failed = sorted(short_case(c) for c in anneal.get("failed_cases", []))
    n_failed = sorted(short_case(c) for c in native.get("failed_cases", []))
    if a_failed != n_failed:
        problems.append(f"divergence:failed_cases anneal={a_failed} native={n_failed}")
    if anneal.get("probe") != native.get("probe"):
        problems.append(f"divergence:probe anneal={anneal.get('probe')} native={native.get('probe')}")
    probe = anneal.get("probe") or {}
    if probe and (probe.get("rustc_release"), probe.get("rustc_commit")) != (
            tc.identity.get("release"), tc.identity.get("commit")):
        problems.append(f"identity:probe built by {probe.get('rustc_release')} "
                        f"expected {tc.identity.get('release')}")
    executed = anneal.get("summary", {}).get("executed")
    if reuse == "all_hits" and executed != 0:
        problems.append(f"reuse:expected all hits, executed={executed}")
    if reuse == "must_execute" and not executed:
        problems.append("reuse:stale hit, expected execution")
    return problems


def row(ctx, tc: Toolchain, kind: str, **fields) -> dict:
    base = {"schema": SCHEMA, "kind": kind, "platform": ctx.platform, "toolchain": tc.id, "spec": tc.spec,
            "provider": tc.provider, "tier": tc.tier, "rustc_release": tc.identity.get("release"),
            "rustc_commit": tc.identity.get("commit"), "anneal_sha256": ctx.anneal_sha256,
            "wrapper": ctx.wrapper_label}
    base.update(fields)
    return base


def write_toolchain_config(ws: Path, tc: Toolchain) -> None:
    config = ws / "anneal.toml"
    if tc.anneal_toml:
        config.write_text(tc.anneal_toml)
    elif config.exists():
        config.unlink()


def doctor(ctx, tc: Toolchain, ws: Path) -> dict:
    env = anneal_env(ctx, tc)
    extra = ["--host-toolchains"] if tc.host_mode else []
    proc = run([ctx.anneal, "--workspace-root", str(ws), *extra, "toolchain", "doctor", "--json"], env=env,
               cwd=ws, timeout=120)
    try:
        doc = json.loads(proc.stdout)
        return {"exit": proc.returncode, "codes": sorted({d.get("code") for d in doc.get("diagnostics", [])})}
    except json.JSONDecodeError:
        return {"exit": proc.returncode, "codes": [], "error": tail(proc, 300)}


def check_exported_library(ctx, tc: Toolchain, ws: Path) -> str | None:
    """An exported rlib must be consumable without Cargo's private metadata sidecar."""
    out = ws.parent / "consumer"
    out.mkdir(exist_ok=True)
    library = out / "libcompat_core.rlib"
    library.unlink(missing_ok=True)
    cmd = [ctx.anneal, "--workspace-root", str(ws)]
    if tc.host_mode:
        cmd.append("--host-toolchains")
    export = run(cmd + ["build", "//:ws[lib:compat-core]", "--out", str(library)],
                 env=anneal_env(ctx, tc), cwd=ws)
    if export.returncode:
        return "export:" + tail(export, 300)
    source = out / "consumer.rs"
    source.write_text('fn main() { assert_eq!(compat_core::table_sum(), 6); }\n')
    executable = out / "consumer"
    env = native_env(tc, ctx, out)
    link = run([tc.rustc, "--edition=2021", str(source), "--extern",
                f"compat_core={library}", "-o", str(executable)], env=env, cwd=out)
    if link.returncode:
        return "link:" + tail(link, 300)
    test = run([str(executable)], env=env, cwd=out)
    if test.returncode:
        return "run:" + tail(test, 300)
    return None


def qualify(ctx, tc: Toolchain, emit) -> bool:
    ws_root = Path(ctx.scratch) / "ws" / tc.id
    shutil.rmtree(ws_root, ignore_errors=True)
    ws = ws_root / "repo"
    ws.mkdir(parents=True)
    state_iter = fixture.states()
    fixture.sync(ws, fixture.State())
    write_toolchain_config(ws, tc)
    emit(row(ctx, tc, "toolchain", identity=tc.identity, doctor=doctor(ctx, tc, ws),
             workarounds=list(tc.workarounds)))
    healthy = True
    for step, state in state_iter:
        if ctx.steps and step.id not in ctx.steps:
            continue
        fixture.sync(ws, state)
        if step.touch:
            fixture.touch_all(ws)
        started = time.monotonic()
        anneal = observe_anneal(ctx, tc, ws, "incremental")
        native = observe_native(ctx, tc, ws, step.id)
        problems = compare(step, anneal, native, tc, step.reuse if not ctx.steps else
                           ("any" if step.reuse == "all_hits" else step.reuse))
        if step.id == "cold" and anneal["ok"]:
            error = check_exported_library(ctx, tc, ws)
            anneal["standalone_library"] = error is None
            if error:
                problems.append("standalone-library:" + error)
        emit(row(ctx, tc, "step", step=step.id, category=step.category, mode="incremental",
                 expect_ok=step.expect_ok, reuse=step.reuse, verdict="pass" if not problems else "fail",
                 problems=problems, anneal=anneal, native=native,
                 seconds=round(time.monotonic() - started, 2)))
        healthy &= not problems
        if step.id == "cold":
            tc.cold_hits = anneal.get("rustc", {}).get("hits")
        if anneal.get("setup_failure"):
            return False  # every later step would fail the same way
        if ctx.hermetic and step.id in HERMETIC_STEPS:
            # A private copy and store: CI runs hermetic only, and mixing modes
            # in one store is tracked separately (see mixed_mode_finding).
            sealed_ws = ws_root / f"hermetic-{step.id}"
            shutil.copytree(ws, sealed_ws, ignore=shutil.ignore_patterns(".anneal", "target"))
            sealed = observe_anneal(ctx, tc, sealed_ws, "hermetic")
            shutil.rmtree(sealed_ws, ignore_errors=True)
            h_problems = compare(step, sealed, native, tc, "must_execute")
            emit(row(ctx, tc, "step", step=step.id, category=step.category, mode="hermetic",
                     expect_ok=step.expect_ok, reuse="must_execute", verdict="pass" if not h_problems else "fail",
                     problems=h_problems, anneal=sealed, native=native))
            healthy &= not h_problems
    if not ctx.steps:
        healthy &= qualify_selected(ctx, tc, ws_root / "selected", emit)
    if not ctx.keep:
        shutil.rmtree(ws_root, ignore_errors=True)
    return healthy


def qualify_selected(ctx, tc: Toolchain, ws: Path, emit) -> bool:
    """Exercise opt-in target reuse separately from workspace test and probe builds."""
    ws.mkdir(parents=True, exist_ok=True)
    write_toolchain_config(ws, tc)
    healthy = True
    for step in fixture.selected_steps(ws):
        anneal = observe_anneal(ctx, tc, ws, "incremental", selected=True)
        native = observe_native(ctx, tc, ws, step.id, selected=True)
        problems = compare(step, anneal, native, tc, step.reuse)
        if not (anneal.get("checkpoint") or {}).get("state"):
            problems.append("reuse:no selected test compilation reported")
        if native["total"] != 1 or native["failed"] != int(not step.expect_ok):
            problems.append("native-unexpected:expected one selected assertion")
        emit(row(ctx, tc, "step", step=step.id, category=step.category, mode="incremental",
                 expect_ok=step.expect_ok, reuse=step.reuse, verdict="pass" if not problems else "fail",
                 problems=problems, anneal=anneal, native=native))
        healthy &= not problems
        if anneal.get("setup_failure"):
            return False
    return healthy


def cross_hit_problems(hits: int, baseline: int | None) -> list[str]:
    """Compiler-cache hits on a first visit beyond the toolchain's own cold run.

    The probe identity check is the correctness guard; this one catches a
    compiler reusing artifacts another compiler stored. Without a baseline
    (no cold step ran) any hit is suspicious.
    """

    allowed = baseline or 0
    if hits > allowed:
        return [f"reuse:compiler cache hits across compilers={hits} (own cold baseline {allowed})"]
    return []


def cold_baseline(ctx, tc: Toolchain) -> int | None:
    """Compiler-cache hits of a cold run in a fresh workspace and store."""

    ws_root = Path(ctx.scratch) / "ws" / f"baseline-{tc.id}"
    shutil.rmtree(ws_root, ignore_errors=True)
    ws = ws_root / "repo"
    ws.mkdir(parents=True)
    fixture.sync(ws, fixture.State())
    write_toolchain_config(ws, tc)
    hits = observe_anneal(ctx, tc, ws, "incremental").get("rustc", {}).get("hits")
    shutil.rmtree(ws_root, ignore_errors=True)
    return hits


def cross(ctx, chain: list[Toolchain], emit) -> bool:
    """One workspace and store, toolchains in sequence, then the first again.

    A first visit must execute, must produce a probe built by its own compiler
    and must take no more compiler-cache hits than its own cold run in a fresh
    store; the return visit must reuse its own earlier results.
    """

    ws_root = Path(ctx.scratch) / "ws" / "cross"
    shutil.rmtree(ws_root, ignore_errors=True)
    ws = ws_root / "repo"
    ws.mkdir(parents=True)
    fixture.sync(ws, fixture.State())
    healthy = True
    seen = set()
    for tc in chain:
        if tc.cold_hits is None:
            tc.cold_hits = cold_baseline(ctx, tc)
    for index, tc in enumerate(chain + chain[:1]):
        write_toolchain_config(ws, tc)
        anneal = observe_anneal(ctx, tc, ws, "incremental")
        revisit = tc.id in seen
        seen.add(tc.id)
        problems = []
        if anneal.get("setup_failure"):
            problems.append(f"anneal-setup:{anneal['setup_failure']}")
        elif not anneal.get("ok"):
            problems.append(f"failed:{anneal.get('error', '')[:200]}")
        probe = anneal.get("probe") or {}
        if (probe.get("rustc_release"), probe.get("rustc_commit")) != (tc.identity.get("release"),
                                                                       tc.identity.get("commit")):
            problems.append(f"identity:probe built by {probe.get('rustc_release')} expected "
                            f"{tc.identity.get('release')}")
        executed = anneal.get("summary", {}).get("executed")
        if revisit and executed != 0:
            problems.append(f"reuse:return visit executed={executed}")
        if not revisit and index > 0:
            if not executed:
                problems.append("reuse:stale cross-toolchain hit")
            problems += cross_hit_problems(anneal.get("rustc", {}).get("hits") or 0, tc.cold_hits)
        emit(row(ctx, tc, "cross", position=index, revisit=revisit, baseline_hits=tc.cold_hits,
                 verdict="pass" if not problems else "fail", problems=problems, anneal=anneal))
        healthy &= not problems
    if not ctx.keep:
        shutil.rmtree(ws_root, ignore_errors=True)
    return healthy


def mixed_mode_ok(first: dict, sealed: dict, again: dict) -> bool:
    """The hermetic run must preserve the incremental result and its cache hit."""
    return bool(first.get("probe") and all(obs.get("ok") and obs.get("probe") == first["probe"]
                                           for obs in (first, sealed, again))
                and again.get("summary", {}).get("executed") == 0)


def mixed_mode_finding(ctx, tc: Toolchain, emit) -> bool:
    """Run incremental, hermetic and incremental again with one store."""

    ws_root = Path(ctx.scratch) / "ws" / f"mixed-{tc.id}"
    shutil.rmtree(ws_root, ignore_errors=True)
    ws = ws_root / "repo"
    ws.mkdir(parents=True)
    fixture.sync(ws, fixture.State())
    write_toolchain_config(ws, tc)
    first = observe_anneal(ctx, tc, ws, "incremental")
    sealed = observe_anneal(ctx, tc, ws, "hermetic")
    again = observe_anneal(ctx, tc, ws, "incremental")
    ok = mixed_mode_ok(first, sealed, again)
    emit(row(ctx, tc, "finding", check="incremental-then-hermetic-same-store",
             ok=ok, required=tc.tier == "qualified",
             hermetic_ok=sealed.get("ok"), hermetic_error=(sealed.get("error") or "")[:300],
             incremental_rerun_executed=again.get("summary", {}).get("executed")))
    shutil.rmtree(ws_root, ignore_errors=True)
    return ok


def clone_tree(src: Path, dest: Path) -> None:
    """Copy a sysroot cheaply: APFS clonefile on macOS, reflinks where Linux allows."""

    # /bin/cp on macOS: GNU cp from a Nix shell has no -c (clonefile).
    cmd = ["/bin/cp", "-cR"] if sys.platform == "darwin" else ["cp", "-R", "--reflink=auto"]
    subprocess.run([*cmd, str(src), str(dest)], check=True)


def mutable_root_finding(ctx, first: str, second: str, emit) -> None:
    """Check that replacing a local toolchain invalidates cached builds.

    This models ``rustup update`` rewriting ``~/.rustup/toolchains/stable-*``. Recorded as
    an advisory finding: the supported configurations are immutable roots,
    pinned archives and the Nix manifest.
    """

    root = Path(ctx.scratch) / "mutable-root" / "toolchain"
    shutil.rmtree(root.parent, ignore_errors=True)
    root.parent.mkdir(parents=True)
    clone_tree(Path(first).expanduser().resolve(), root)
    tc = parse_toolchain_arg(f"mutable-root=local:{root}", {"mutable-root"})
    resolve_toolchain(tc, ctx)
    ws_root = Path(ctx.scratch) / "ws" / "mutable-root"
    shutil.rmtree(ws_root, ignore_errors=True)
    ws = ws_root / "repo"
    ws.mkdir(parents=True)
    fixture.sync(ws, fixture.State())
    write_toolchain_config(ws, tc)
    before = observe_anneal(ctx, tc, ws, "incremental")
    shutil.rmtree(root)
    clone_tree(Path(second).expanduser().resolve(), root)
    swapped = rustc_identity(tc.rustc, native_env(tc, ctx, Path(ctx.scratch)))
    after = observe_anneal(ctx, tc, ws, "incremental")
    probe = after.get("probe") or {}
    emit(row(ctx, tc, "finding", check="local-root-replaced-in-place",
             ok=probe.get("rustc_release") == swapped["release"],
             first_release=(before.get("probe") or {}).get("rustc_release"),
             replaced_with=swapped["release"], probe_after=probe.get("rustc_release"),
             executed_after=after.get("summary", {}).get("executed")))
    shutil.rmtree(ws_root, ignore_errors=True)
    shutil.rmtree(root.parent, ignore_errors=True)


def _preflight_once(ctx, tc: Toolchain, check: str, config: str | None, emit) -> dict:
    ws_root = Path(ctx.scratch) / "ws" / f"preflight-{tc.id}"
    shutil.rmtree(ws_root, ignore_errors=True)
    ws = ws_root / "repo"
    ws.mkdir(parents=True)
    fixture.sync(ws, fixture.State())
    if config:
        (ws / "anneal.toml").write_text(config)
    try:
        anneal = observe_anneal(ctx, tc, ws, "incremental")
    finally:
        shutil.rmtree(ws_root, ignore_errors=True)
    emit(row(ctx, tc, "preflight", check=check, ok=bool(anneal.get("ok")),
             setup_failure=anneal.get("setup_failure"), error=(anneal.get("error") or "")[:400]))
    return anneal


def preflight(ctx, tc: Toolchain, emit) -> None:
    """Try the configuration a user gets by default before any workaround.

    * ``sibling-wrapper``: the anneal-rustc-wrapper built next to ``--anneal``
      (our usual nix build) instead of the portable one passed with --wrapper.
    * ``generated-config``: the ``[toolchains.rust]`` exactly as
      ``anneal toolchain add rust`` wrote it.
    Each failure that the run then works around is listed on the toolchain row.
    """

    if ctx.wrapper and tc.provider != "nix":
        saved, label = ctx.wrapper, ctx.wrapper_label
        ctx.wrapper, ctx.wrapper_label = None, "sibling"
        try:
            result = _preflight_once(ctx, tc, "sibling-wrapper", tc.anneal_toml, emit)
        finally:
            ctx.wrapper, ctx.wrapper_label = saved, label
        if result.get("setup_failure") == "wrapper-closure-outside-sandbox":
            tc.workarounds.append("portable-rustc-wrapper")
    if tc.generated_toml is not None and sys.platform == "darwin":
        # Exercise the SDK locator supplied by rust-linker with the portable wrapper.
        _preflight_once(ctx, tc, "generated-config", tc.generated_toml, emit)


def cmd_run(args) -> int:
    anneal = Path(args.anneal).resolve(strict=True)
    scratch = Path(args.scratch).resolve()
    scratch.mkdir(parents=True, exist_ok=True)
    ctx = argparse.Namespace(
        anneal=str(anneal), scratch=str(scratch), platform=host_platform(), keep=args.keep,
        hermetic=not args.no_hermetic, steps=set(QUICK_STEPS) if args.quick else set(),
        anneal_sha256=hashlib.sha256(anneal.read_bytes()).hexdigest(),
        wrapper=str(Path(args.wrapper).resolve(strict=True)) if args.wrapper else None,
        wrapper_label="explicit" if args.wrapper else "sibling",
    )
    advisory = set(args.advisory or [])
    toolchains = [parse_toolchain_arg(raw, advisory) for raw in args.toolchain]
    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    rows = []

    def emit(record: dict) -> None:
        encoded = json.dumps(record, sort_keys=True)
        for path, label in ((scratch, "<scratch>"), (anneal.parent, "<bin>"), (Path.home(), "<home>")):
            encoded = encoded.replace(str(path), label)
        record = json.loads(encoded)
        rows.append(record)
        with out.open("a") as fh:
            fh.write(encoded + "\n")
        detail = record.get("step") or record.get("check") or record.get("position", "")
        if record["kind"] == "toolchain":
            detail = record.get("rustc_release") or ""
        status = record.get("verdict") or ("ok" if record.get("ok") or record["kind"] == "toolchain" else "NOT-OK")
        if record.get("mode") == "hermetic":
            detail += " (hermetic)"
        print(f"[{record['toolchain']}] {record['kind']} {detail} {status} "
              f"{'; '.join(record.get('problems', []))}", flush=True)

    if not args.append:
        out.write_text("")
    failed_qualified = []
    usable = []
    for tc in toolchains:
        resolve_toolchain(tc, ctx)
        if tc.setup_error:
            emit(row(ctx, tc, "toolchain", verdict="unavailable", problems=[tc.setup_error]))
            if tc.tier == "qualified":
                failed_qualified.append(tc.id)
            continue
        if args.preflight:
            preflight(ctx, tc, emit)
            if not mixed_mode_finding(ctx, tc, emit) and tc.tier == "qualified":
                failed_qualified.append(tc.id)
        if args.checks_only:
            # Cross chain and findings only; the toolchain rows record identity.
            emit(row(ctx, tc, "toolchain", identity=tc.identity, workarounds=list(tc.workarounds),
                     checks_only=True))
            usable.append(tc)
            continue
        ok = qualify(ctx, tc, emit)
        if ok:
            usable.append(tc)
        elif tc.tier == "qualified":
            failed_qualified.append(tc.id)
    if args.mutable_root:
        mutable_root_finding(ctx, *args.mutable_root, emit)
    chain = [tc for tc in usable if tc.tier == "qualified"]
    if args.cross and len(chain) > 1:
        if not cross(ctx, chain, emit):
            failed_qualified.append("cross")
    if not args.keep_toolchains:
        shutil.rmtree(scratch / "toolchains", ignore_errors=True)
        shutil.rmtree(scratch / "pins", ignore_errors=True)
    shutil.rmtree(scratch / "native", ignore_errors=True)
    verdicts = summarize(rows)
    for ident, verdict in verdicts.items():
        print(f"{ident}: {verdict}")
    return 1 if failed_qualified else 0


# --------------------------------------------------------------------------- report


def summarize(rows: list[dict]) -> dict:
    """Per toolchain: qualified, failed, blocked, unsupported-by-fixture or unavailable.

    Advisory toolchains get the same verdicts prefixed ``advisory-`` (with
    ``advisory-fail`` for a failure), so they never read as gating.
    """

    verdicts = {}
    by_tc = {}
    for record in rows:
        if record.get("checks_only"):
            continue  # identity only; no plan ran (compat.py run --checks-only)
        if record["kind"] == "finding" and record.get("required") and not record["ok"]:
            verdicts[f"{record['platform']}/{record['toolchain']}"] = "failed"
        if record["kind"] in ("step", "toolchain"):
            by_tc.setdefault((record["platform"], record["toolchain"]), []).append(record)
    for (plat, ident), records in by_tc.items():
        tier = records[0]["tier"]
        steps = [r for r in records if r["kind"] == "step"]
        setup = {p.split(":", 1)[1] for r in steps for p in r["problems"] if p.startswith("anneal-setup:")}
        if any(r.get("verdict") == "unavailable" for r in records):
            verdict = "unavailable"
        elif steps and all(r["verdict"] == "pass" for r in steps):
            verdict = "qualified" if tier == "qualified" else "advisory-pass"
            if any(r.get("workarounds") for r in records if r["kind"] == "toolchain"):
                verdict += "-with-workarounds"
        elif any(p.startswith("native-unexpected") for r in steps for p in r["problems"]):
            verdict = "unsupported-by-fixture"
        elif setup - INCOMPATIBILITIES:
            verdict = "blocked"
        else:
            verdict = "failed"
        if tier != "qualified" and not verdict.startswith("advisory-"):
            # Advisory results never read as gating ones.
            verdict = "advisory-fail" if verdict == "failed" else f"advisory-{verdict}"
        verdicts.setdefault(f"{plat}/{ident}", verdict)
    return verdicts


def cmd_report(args) -> int:
    rows = []
    for path in args.inputs:
        rows += [json.loads(line) for line in Path(path).read_text().splitlines() if line.strip()]
    verdicts = summarize(rows)
    lines = ["| Platform | Toolchain | Spec | rustc | Tier | Steps passed | Workarounds | Verdict |",
             "| --- | --- | --- | --- | --- | ---: | --- | --- |"]
    seen = set()
    for record in rows:
        key = (record["platform"], record["toolchain"])
        if record["kind"] != "toolchain" or key in seen or record.get("checks_only"):
            continue
        seen.add(key)
        steps = [r for r in rows if r["kind"] == "step" and (r["platform"], r["toolchain"]) == key]
        passed = sum(r["verdict"] == "pass" for r in steps)
        lines.append(f"| {key[0]} | {key[1]} | `{record['spec']}` | {record.get('rustc_release') or '-'} | "
                     f"{record['tier']} | {passed}/{len(steps)} | {', '.join(record.get('workarounds') or []) or '-'} | "
                     f"{verdicts.get('/'.join(key), '-')} |")
    selected = [r for r in rows if r["kind"] == "step" and r.get("step", "").startswith("selected-")]
    if selected:
        lines += ["", "| Platform | Toolchain | Selected test | Checkpoint | Fallback |",
                  "| --- | --- | --- | --- | --- |"]
        for r in selected:
            checkpoint = r.get("anneal", {}).get("checkpoint") or {}
            reason = (checkpoint.get("fallback") or "-").replace("|", "\\|")
            lines.append(f"| {r['platform']} | {r['toolchain']} | {r['step']} | "
                         f"{checkpoint.get('state', '-')} | {reason} |")
    problems = [r for r in rows if r.get("problems")]
    if problems:
        lines += ["", "| Platform | Toolchain | Kind | Step | Mode | Problems |", "| --- | --- | --- | --- | --- | --- |"]
        for r in problems:
            text = "; ".join(r["problems"]).replace("|", "\\|")[:300]
            lines.append(f"| {r['platform']} | {r['toolchain']} | {r['kind']} | {r.get('step', r.get('position', ''))}"
                         f" | {r.get('mode', '')} | {text} |")
    cross_rows = [r for r in rows if r["kind"] == "cross"]
    if cross_rows:
        lines += ["", "| Platform | Chain | Order | Toolchain | Revisit | Executed | Compiler hits | Verdict |",
                  "| --- | --- | ---: | --- | --- | ---: | ---: | --- |"]
        for r in cross_rows:
            summary = r["anneal"].get("summary", {})
            lines.append(f"| {r['platform']} | {r.get('chain', 'qualified')} | {r['position']} | {r['toolchain']} | {r['revisit']} | "
                         f"{summary.get('executed', '-')} | {r['anneal'].get('rustc', {}).get('hits', '-')} | "
                         f"{r['verdict']} |")
    pre = [r for r in rows if r["kind"] == "preflight"]
    if pre:
        lines += ["", "| Platform | Toolchain | Default configuration | Works | Failure |",
                  "| --- | --- | --- | --- | --- |"]
        for r in pre:
            lines.append(f"| {r['platform']} | {r['toolchain']} | {r['check']} | {r['ok']} | "
                         f"{r.get('setup_failure') or '-'} |")
    found = [r for r in rows if r["kind"] == "finding"]
    if found:
        lines += ["", "| Platform | Toolchain | Finding | Expected behaviour held | Evidence |",
                  "| --- | --- | --- | --- | --- |"]
        for r in found:
            evidence = ", ".join(f"{k}={r[k]}" for k in ("hermetic_ok", "incremental_rerun_executed", "first_release",
                                                          "replaced_with", "probe_after", "executed_after") if k in r)
            lines.append(f"| {r['platform']} | {r['toolchain']} | {r['check']} | {r['ok']} | {evidence} |")
    text = "\n".join(lines) + "\n"
    if args.annotate:
        for key, verdict in verdicts.items():
            if verdict in ("failed", "blocked", "unavailable"):
                print(f"::error title=Cargo compatibility::{key} {verdict}")
            elif (verdict.startswith("advisory-") and not verdict.startswith("advisory-pass")) \
                    or verdict == "unsupported-by-fixture":
                print(f"::warning title=Cargo compatibility (advisory)::{key} {verdict}")
            elif verdict.endswith("-with-workarounds"):
                print(f"::notice title=Cargo compatibility::{key} {verdict}")
    if args.out:
        Path(args.out).write_text(text)
    else:
        print(text)
    return 0


def build_record(identities: dict, rows: list[dict], previous: dict | None = None) -> dict:
    """The committed record: pinned identities plus the verdicts that justify them."""

    verdicts = summarize(rows)
    results = dict((previous or {}).get("results", {}))
    for record in (r for r in rows if r["kind"] == "toolchain" and not r.get("checks_only")):
        key = f"{record['platform']}/{record['toolchain']}"
        steps = [r for r in rows if r["kind"] == "step"
                 and (r["platform"], r["toolchain"]) == (record["platform"], record["toolchain"])]
        results[key] = {
            "spec": record["spec"], "provider": record["provider"], "tier": record["tier"],
            "rustc_release": record.get("rustc_release"), "rustc_commit": record.get("rustc_commit"),
            "verdict": verdicts.get(key, record.get("verdict", "-")),
            "steps_passed": sum(r["verdict"] == "pass" for r in steps), "steps": len(steps),
            "anneal_sha256": record.get("anneal_sha256"), "wrapper": record.get("wrapper"),
            "workarounds": record.get("workarounds") or [],
            "problems": sorted({p for r in steps for p in r["problems"]} | set(record.get("problems", [])))[:20],
        }
    finding_keys = ("platform", "toolchain", "kind", "check", "ok", "setup_failure", "hermetic_ok",
                    "incremental_rerun_executed", "first_release", "replaced_with", "probe_after", "executed_after")
    findings = [{k: r[k] for k in finding_keys if k in r}
                for r in rows if r["kind"] in ("preflight", "finding")]
    cross_rows = [{"platform": r["platform"], "chain": r.get("chain", "qualified"),
                   "toolchain": r["toolchain"], "position": r["position"],
                   "revisit": r["revisit"], "verdict": r["verdict"],
                   "executed": r["anneal"].get("summary", {}).get("executed"),
                   "compiler_hits": r["anneal"].get("rustc", {}).get("hits")}
                  for r in rows if r["kind"] == "cross"]
    out = {"schema": SCHEMA, "identities": identities, "results": dict(sorted(results.items()))}
    if findings:
        out["findings"] = findings
    if cross_rows:
        out["cross"] = cross_rows
    return out


def cmd_record(args) -> int:
    source = json.loads(Path(args.identities).read_text())
    identities = source.get("channels") or source.get("identities") or {}
    rows = []
    for path in args.inputs:
        rows += [json.loads(line) for line in Path(path).read_text().splitlines() if line.strip()]
    previous = json.loads(Path(args.previous).read_text()) if args.previous and Path(args.previous).exists() else None
    record = build_record(identities, rows, previous)
    Path(args.out).write_text(json.dumps(record, indent=2, sort_keys=True) + "\n")
    return 0


# --------------------------------------------------------------------------- matrix


def expand_matrix(matrix: dict, identities: dict, selected: str) -> list[tuple[str, str, str]]:
    """``(id, spec, tier)`` for one set, with ``channel:<c>`` pinned to a dated identity."""

    out = []
    for entry in matrix["toolchains"]:
        if selected not in entry["sets"]:
            continue
        spec = entry["spec"]
        if spec.startswith("channel:"):
            channel = spec.split(":", 1)[1]
            record = identities.get(channel)
            if record is None:
                raise SystemExit(f"no identity record for channel {channel}")
            spec = record["spec"]
        out.append((entry["id"], spec, entry["tier"]))
    return out


def cmd_matrix(args) -> int:
    matrix = json.loads(Path(args.matrix).read_text())
    source = json.loads(Path(args.identities).read_text())
    identities = source.get("channels") or source.get("identities") or {}
    for ident, spec, tier in expand_matrix(matrix, identities, args.set):
        print(f"--toolchain={ident}={spec}")
        if tier == "advisory":
            print(f"--advisory={ident}")
    return 0


# --------------------------------------------------------------------------- validate


def validate() -> list[str]:
    errors = []
    ids = [s.id for s in fixture.PLAN]
    if len(ids) != len(set(ids)):
        errors.append("duplicate step ids")
    cats = {s.category for s in fixture.PLAN}
    errors += [f"plan lacks category {c}" for c in fixture.REQUIRED_CATEGORIES if c not in cats]
    errors += [f"unknown quick step {s}" for s in QUICK_STEPS if s not in ids]
    errors += [f"unknown hermetic step {s}" for s in HERMETIC_STEPS if s not in ids]
    previous: dict[str, str] = {}
    for step, state in fixture.states():
        key = json.dumps(fixture.render(state), sort_keys=True)
        if step.reuse == "all_hits" and step.id not in ("noop", "touch") and key not in previous:
            errors.append(f"{step.id} expects all hits but its state never passed before")
        if step.reuse == "must_execute" and key in previous and step.id != "cold":
            errors.append(f"{step.id} expects execution but repeats state of {previous[key]}")
        if step.expect_ok:
            previous.setdefault(key, step.id)
    matrix = json.loads(MATRIX.read_text())
    for entry in matrix["toolchains"]:
        spec = entry["spec"]
        if spec.startswith("channel:"):
            if spec.split(":", 1)[1] not in ("stable", "beta", "nightly"):
                errors.append(f"matrix {entry['id']}: unknown channel in {spec}")
            continue
        try:
            parse_toolchain_arg(f"{entry['id']}={spec}", set())
        except SystemExit as exc:
            errors.append(f"matrix {entry['id']}: {exc}")
        if entry["tier"] not in ("qualified", "advisory"):
            errors.append(f"matrix {entry['id']}: bad tier {entry['tier']}")
    if RECORD.exists():
        record = json.loads(RECORD.read_text())
        for channel, ident in record.get("identities", {}).items():
            if pinned_spec(channel, ident) != ident.get("spec"):
                errors.append(f"recorded {channel} spec does not reproduce its identity")
    return errors


def cmd_validate(_args) -> int:
    errors = validate()
    for error in errors:
        print(f"error: {error}", file=sys.stderr)
    print("architecture-compat: plan, matrix and records valid" if not errors else "invalid")
    return 1 if errors else 0


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)

    p = sub.add_parser("identities")
    p.add_argument("--channels", default="stable,beta,nightly")
    p.add_argument("--platforms", default="linux-x86_64,macos-aarch64")
    p.add_argument("--dist-base", default=DIST)
    p.add_argument("--from-dir", help="read channel-rust-<c>.toml files offline")
    p.add_argument("--out", required=True)
    p.set_defaults(func=cmd_identities)

    p = sub.add_parser("detect")
    p.add_argument("--recorded", default=str(RECORD))
    p.add_argument("--current", required=True)
    p.add_argument("--github-output")
    p.set_defaults(func=cmd_detect)

    p = sub.add_parser("run")
    p.add_argument("--anneal", required=True)
    p.add_argument("--toolchain", action="append", required=True, metavar="ID=SPEC")
    p.add_argument("--advisory", action="append", metavar="ID", help="failures do not fail the run")
    p.add_argument("--wrapper", help="anneal-rustc-wrapper to use instead of the sibling binary")
    p.add_argument("--preflight", action="store_true", help="also record whether the sibling wrapper works")
    p.add_argument("--scratch", required=True)
    p.add_argument("--out", required=True)
    p.add_argument("--append", action="store_true")
    p.add_argument("--quick", action="store_true", help=f"only {', '.join(QUICK_STEPS)}")
    p.add_argument("--cross", action="store_true", help="also run the cross-toolchain reuse chain")
    p.add_argument("--no-hermetic", action="store_true")
    p.add_argument("--mutable-root", nargs=2, metavar=("FIRST_ROOT", "SECOND_ROOT"),
                   help="advisory probe: replace one local root's contents in place")
    p.add_argument("--keep", action="store_true", help="keep workspaces for debugging")
    p.add_argument("--keep-toolchains", action="store_true")
    p.add_argument("--checks-only", action="store_true",
                   help="skip the per-toolchain plan; run --preflight, --cross and --mutable-root only")
    p.set_defaults(func=cmd_run)

    p = sub.add_parser("report")
    p.add_argument("inputs", nargs="+")
    p.add_argument("--out")
    p.add_argument("--annotate", action="store_true", help="print GitHub workflow annotations")
    p.set_defaults(func=cmd_report)

    p = sub.add_parser("record", help="fold identities and evidence into the committed record format")
    p.add_argument("inputs", nargs="+")
    p.add_argument("--identities", required=True)
    p.add_argument("--previous", help="keep results for platforms this run did not cover")
    p.add_argument("--out", required=True)
    p.set_defaults(func=cmd_record)

    p = sub.add_parser("matrix", help="print --toolchain/--advisory arguments for one set")
    p.add_argument("--matrix", default=str(MATRIX))
    p.add_argument("--identities", default=str(RECORD))
    p.add_argument("--set", required=True, choices=("pr", "daily", "weekly", "release"))
    p.set_defaults(func=cmd_matrix)

    p = sub.add_parser("validate")
    p.set_defaults(func=cmd_validate)

    args = parser.parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
