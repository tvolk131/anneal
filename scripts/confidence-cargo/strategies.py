#!/usr/bin/env python3
"""Compare ways to rerun workspace build scripts from a retained Cargo target.

See docs/benchmarks/confidence-cargo.md. The selected-test dependency
checkpoint (`reuse_test_dependencies = True`) clones a private Cargo `target/`
into each sandbox and must make workspace build scripts rerun on every edit,
because a script may read files its `rerun-if-changed` list omits. This
harness emulates that checkpoint with plain Cargo (no Anneal) and compares
strategies against a fresh oracle on an adversarial workspace.

Strategies (`--strategies`):

- `none`: rely on Cargo alone (control, expected to be stale).
- `fingerprint`: the current design. Delete each workspace build-script run
  unit's `.fingerprint/<pkg>-<16 hex>/` (Cargo-private layout), hash
  `build/<same>/{output,out}`, rerun Cargo if it changed, else restore the
  run state's mtimes. Falls back to a cold target on unknown layouts.
- `touch`: supported invalidation only. Give each workspace build script
  source (`build.rs`) a filesystem time newer than the checkpoint. Cargo
  recompiles and reruns the script and, by its documented rules, rebuilds
  the package and everything that depends on it.
- `envdep`: the wrapper variant of `touch`. A `RUSTC_WRAPPER` shim appends
  `# env-dep:PROBE_CONTEXT=<value>` to every build-script compile's dep-info,
  and the harness changes the value whenever any staged input changed.
- `prepass`: supported invalidation with a layout-free early cutoff. Clone
  the restored target aside, touch build scripts, run
  `cargo build -p <scripted> --lib`, and compare every file Cargo wrote with
  the pristine clone byte for byte. Identical: discard the pre-pass and build
  without forcing. Different (or the pre-pass failed): build with `touch`.

Every step applies one edit to a master tree. Each strategy then syncs its
own staged copy and restores its checkpoint like Anneal does: unchanged bytes
get their recorded mtime back, changed bytes a fresh time, and any added path
makes every source fresh. Only a successful compile is checkpointed, and
tests run after the checkpoint is saved, so test writes never reach it.

Prints JSON lines (one per strategy and step) and a summary. Exits 1 if any
sound strategy disagrees with the oracle.

    python3 -B scripts/confidence-cargo/strategies.py --out target/confidence/cargo/strategies.jsonl
    python3 -B scripts/confidence-cargo/strategies.py --toolchain 1.100.0 ...
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time
from pathlib import Path

SOUND = ("fingerprint", "touch", "envdep", "prepass")
UNIT = re.compile(r"^(.+)-([0-9a-f]{16})$")
SCRIPTED = ("info", "table")

WRAPPER = r"""#!/bin/sh
# RUSTC_WRAPPER shim: count invocations and give build-script compiles an
# env-dep on PROBE_CONTEXT (strategy `envdep`).
rustc="$1"; shift
script=0; prev=""
for a in "$@"; do
  if [ "$prev" = "--crate-name" ]; then
    echo "$a" >> "$PROBE_LOG"
    case "$a" in build_script_*) script=1;; esac
  fi
  prev="$a"
done
"$rustc" "$@" || exit $?
if [ "$script" = 1 ] && [ -n "$PROBE_ENVDEP" ]; then
  prev=""; out=""; name=""; extra=""
  for a in "$@"; do
    [ "$prev" = "--out-dir" ] && out="$a"
    [ "$prev" = "--crate-name" ] && name="$a"
    case "$prev$a" in -Cextra-filename=*) extra="${a#extra-filename=}";; esac
    case "$a" in -Cextra-filename=*) extra="${a#-Cextra-filename=}";; esac
    prev="$a"
  done
  dep="$out/$name$extra.d"
  [ -f "$dep" ] && printf '\n# env-dep:PROBE_CONTEXT=%s\n' "$PROBE_CONTEXT" >> "$dep"
fi
exit 0
"""


def write(path: Path, body: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(body)


def pkg(name: str, deps: list[str] = ()) -> str:
    lines = [
        "[package]",
        f'name = "{name}"',
        'version = "0.1.0"',
        'edition = "2021"',
        "",
        "[dependencies]",
    ]
    lines += [f'{d} = {{ path = "../{d}" }}' for d in deps]
    return "\n".join(lines) + "\n"


MIDS = [f"mid{i}" for i in range(6)]


def fixture(root: Path) -> None:
    """`info` (script with an omitted `.rs` read) <- `core` <- 6 mids <- `app`.

    `table` (script without directives, omitted read outside its package)
    <- `app`. `other` is unrelated. `app` is the selected package.
    """
    members = ["info", "table", "core", "other", "app", *MIDS]
    write(
        root / "Cargo.toml",
        "[workspace]\nresolver = \"2\"\nmembers = ["
        + ", ".join(f'"crates/{m}"' for m in members)
        + "]\n",
    )
    c = root / "crates"
    write(root / "shared/version.rs", "1")
    write(root / "shared/table.rs", "10")
    write(root / "poison.rs", "0")
    write(c / "info/Cargo.toml", pkg("info"))
    write(
        c / "info/build.rs",
        "use std::{env, fs, path::Path};\n"
        "fn main() {\n"
        '    println!("cargo:rerun-if-changed=build.rs");\n'
        '    let v = fs::read_to_string("../../shared/version.rs").unwrap();\n'
        '    let out = env::var("OUT_DIR").unwrap();\n'
        '    fs::write(Path::new(&out).join("gen.rs"), format!("pub const VERSION: u32 = {};", v.trim())).unwrap();\n'
        "}\n",
    )
    write(
        c / "info/src/lib.rs",
        'include!(concat!(env!("OUT_DIR"), "/gen.rs"));\n'
        'pub const OUT: &str = env!("OUT_DIR");\n',
    )
    write(c / "table/Cargo.toml", pkg("table"))
    write(
        c / "table/build.rs",
        "fn main() {\n"
        '    let v = std::fs::read_to_string("../../shared/table.rs").unwrap();\n'
        '    println!("cargo:rustc-env=TABLE={}", v.trim());\n'
        "}\n",
    )
    write(c / "table/src/lib.rs", 'pub const TABLE: &str = env!("TABLE");\n')
    write(c / "core/Cargo.toml", pkg("core", ["info"]))
    write(
        c / "core/src/lib.rs",
        "pub fn version() -> u32 { info::VERSION }\npub const BASE: u32 = 7;\n",
    )
    for i, m in enumerate(MIDS):
        write(c / m / "Cargo.toml", pkg(m, ["core"]))
        write(
            c / m / "src/lib.rs",
            f"pub fn value() -> u32 {{ core::version() * 100 + core::BASE + {i} }}\n",
        )
    write(c / "other/Cargo.toml", pkg("other"))
    write(c / "other/src/lib.rs", "pub const OTHER: u32 = 1;\n")
    write(c / "app/Cargo.toml", pkg("app", ["table", "info", *MIDS]))
    app(root, version=1, base=7, table="10", tag="cold")


def app(root: Path, version: int, base: int, table: str, tag: str) -> None:
    checks = "\n".join(
        f"    assert_eq!({m}::value(), {version} * 100 + {base} + {i}, \"{m}\");"
        for i, m in enumerate(MIDS)
    )
    write(
        root / "crates/app/src/lib.rs",
        "#[test]\nfn version() {\n"
        f"    assert_eq!(info::VERSION, {version}, \"info\");\n"
        f"{checks}\n"
        "}\n"
        "#[test]\nfn table() {\n"
        f'    assert_eq!(table::TABLE, "{table}", "table");\n'
        "}\n"
        "#[test]\nfn poison() {\n"
        f"    let _ = \"{tag}\";\n"
        '    if std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../poison.rs")).unwrap().trim() == "1" {\n'
        '        std::fs::write(format!("{}/gen.rs", info::OUT), "pub const VERSION: u32 = 999;").unwrap();\n'
        "    }\n"
        "}\n",
    )


def sources(root: Path) -> dict[str, bytes]:
    files = {}
    for path in root.rglob("*"):
        rel = path.relative_to(root)
        if rel.parts[0] in ("target", "Cargo.lock") or not path.is_file():
            continue
        files[str(rel)] = path.read_bytes()
    return files


def digest(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def clone_tree(src: Path, dst: Path) -> None:
    if dst.exists():
        shutil.rmtree(dst)
    if sys.platform == "darwin":
        subprocess.run(["/bin/cp", "-c", "-R", "-p", str(src), str(dst)], check=True)
    else:
        subprocess.run(["cp", "-a", "--reflink=auto", str(src), str(dst)], check=True)


def fs_now(directory: Path) -> int:
    with tempfile.NamedTemporaryFile(dir=directory) as f:
        return os.fstat(f.fileno()).st_mtime_ns


def set_mtime(path: Path, ns: int) -> None:
    os.utime(path, ns=(ns, ns))


class Variant:
    def __init__(self, name: str, base: Path, env: dict[str, str], master: Path):
        self.name = name
        self.dir = base / name
        self.ws = self.dir / "ws"
        self.ckpt = self.dir / "checkpoint"
        self.env = env
        self.manifest: dict[str, tuple[str, int]] | None = None
        self.bound = 0
        self.context = ""
        self.ws.mkdir(parents=True)
        shutil.copy2(master / "Cargo.lock", self.ws / "Cargo.lock")

    # -- staging -------------------------------------------------------
    def stage(self, master: Path) -> dict[str, bytes]:
        want = sources(master)
        have = sources(self.ws)
        for rel in have.keys() - want.keys():
            (self.ws / rel).unlink()
        for rel, body in want.items():
            if have.get(rel) != body:
                path = self.ws / rel
                path.parent.mkdir(parents=True, exist_ok=True)
                if path.exists():
                    path.unlink()
                path.write_bytes(body)
        return want

    def restore(self, files: dict[str, bytes]) -> bool:
        target = self.ws / "target"
        if target.exists():
            shutil.rmtree(target)
        if self.manifest is None:
            return False
        clone_tree(self.ckpt / "target", target)
        now = fs_now(self.ws)
        assert now > self.bound
        added = any(rel not in self.manifest for rel in files)
        for rel, body in files.items():
            old = self.manifest.get(rel)
            path = self.ws / rel
            if old and old[0] == digest(body) and not added:
                set_mtime(path, old[1])
            elif path.stat().st_mtime_ns <= self.bound:
                set_mtime(path, now)
        return True

    def save(self, files: dict[str, bytes]) -> None:
        if self.ckpt.exists():
            shutil.rmtree(self.ckpt)
        self.ckpt.mkdir()
        clone_tree(self.ws / "target", self.ckpt / "target")
        self.manifest = {
            rel: (digest(body), (self.ws / rel).stat().st_mtime_ns)
            for rel, body in files.items()
        }
        time.sleep(0.01)
        self.bound = fs_now(self.dir)

    # -- cargo ---------------------------------------------------------
    def cargo(self, args: list[str], log: Path) -> subprocess.CompletedProcess:
        env = dict(self.env, PROBE_LOG=str(log))
        if self.name == "envdep":
            env["PROBE_ENVDEP"] = "1"
            env["PROBE_CONTEXT"] = self.context
        flags, rest = (args[: args.index("--")], args[args.index("--"):]) if "--" in args else (args, [])
        return subprocess.run(
            [env["PROBE_CARGO"], *flags, "--offline", "-v", *rest],
            cwd=self.ws,
            env=env,
            capture_output=True,
            text=True,
        )


def scripts_run(stderr: str) -> list[str]:
    runs = []
    for line in stderr.splitlines():
        line = line.strip()
        if line.startswith("Running `") and "build-script-build`" in line:
            # Both `build/<pkg>-<hash>/` and Cargo 1.100's `build/<pkg>/<hash>/`.
            m = re.search(r"/debug/build/([^/`]+)/", line)
            runs.append(UNIT.sub(r"\1", m.group(1)) if m else "?")
    return sorted(runs)


def read_log(log: Path) -> list[str]:
    if not log.exists():
        return []
    names = log.read_text().split()
    log.unlink()
    return sorted(names)


# -- the current design (Cargo-private layout) ---------------------------
def run_units(target: Path) -> list[Path] | None:
    fps = target / "debug/.fingerprint"
    if not fps.is_dir():
        return None
    found = []
    for entry in fps.iterdir():
        m = UNIT.match(entry.name)
        if not m or not entry.is_dir():
            return None
        if m.group(1) in SCRIPTED and any(
            f.name.startswith("run-build-script-") for f in entry.iterdir()
        ):
            found.append(entry)
    return found


def state_hash(run: Path) -> str:
    h = hashlib.sha256()
    for path in sorted(run.rglob("*")):
        rel = path.relative_to(run)
        if rel.parts[0] not in ("output", "out") or not path.is_file():
            continue
        h.update(str(rel).encode() + b"\0" + path.read_bytes())
    return h.hexdigest()


def diff_trees(a: Path, b: Path) -> list[str]:
    """Relative paths whose type or bytes differ between two trees."""
    def walk(root: Path) -> dict[str, bytes | None]:
        out = {}
        for path in root.rglob("*"):
            rel = str(path.relative_to(root))
            if "incremental" in Path(rel).parts:
                continue
            out[rel] = None if path.is_dir() else path.read_bytes()
        return out

    left, right = walk(a), walk(b)
    return sorted(k for k in left.keys() | right.keys() if left.get(k, 0) != right.get(k, 0))


def step(variant: Variant, master: Path, logs: Path) -> dict:
    files = variant.stage(master)
    log = logs / f"{variant.name}.log"
    started = time.monotonic()
    warm = variant.restore(files)
    record: dict = {"warm": warm, "fallback": None, "prepass": None}
    watched: list[tuple[Path, str, dict[Path, int]]] = []
    target = variant.ws / "target"
    scripts = [variant.ws / f"crates/{p}/build.rs" for p in SCRIPTED]
    if warm and variant.name == "fingerprint":
        runs = run_units(target)
        if runs is None:
            record["fallback"] = "unsupported layout"
            shutil.rmtree(target)
        else:
            for fp in runs:
                build = target / "debug/build" / fp.name
                times = {p: p.stat().st_mtime_ns for p in build.rglob("*") if p.is_file()}
                watched.append((build, state_hash(build), times))
                shutil.rmtree(fp)
    elif warm and variant.name in ("touch", "prepass"):
        if variant.name == "prepass":
            pristine = variant.dir / "pristine"
            clone_tree(target, pristine)
            saved = {s: s.stat().st_mtime_ns for s in scripts}
            now = fs_now(variant.ws)
            for s in scripts:
                set_mtime(s, now)
            args = ["build", "--lib"] + [x for p in SCRIPTED for x in ("-p", p)]
            pre = variant.cargo(args, log)
            pre_units = read_log(log)
            changed = diff_trees(pristine, target) if pre.returncode == 0 else ["<failed>"]
            # Discard the pre-pass whatever it found.
            shutil.rmtree(target)
            pristine.rename(target)
            for s, ns in saved.items():
                set_mtime(s, ns)
            record["prepass"] = {
                "rustc": pre_units,
                "scripts": scripts_run(pre.stderr),
                "changed": changed[:8],
                "n_changed": len(changed),
            }
            force = bool(changed)
        else:
            force = True
        if force:
            now = fs_now(variant.ws)
            for s in scripts:
                set_mtime(s, now)
    elif variant.name == "envdep":
        h = hashlib.sha256()
        for rel in sorted(files):
            h.update(rel.encode() + b"\0" + digest(files[rel]).encode())
        variant.context = h.hexdigest()[:16]

    compile_ = variant.cargo(["test", "-p", "app", "--no-run"], log)
    reruns = 0
    if watched:
        rerun = False
        for build, before, times in watched:
            if not build.is_dir() or state_hash(build) != before:
                rerun = True
            else:
                for p, ns in times.items():
                    if p.is_file():
                        set_mtime(p, ns)
        if rerun:
            reruns = 1
            first = compile_.stderr
            compile_ = variant.cargo(["test", "-p", "app", "--no-run"], log)
            compile_.stderr = first + compile_.stderr
    compile_secs = time.monotonic() - started
    record.update(
        rustc=read_log(log),
        scripts=scripts_run(compile_.stderr),
        reruns=reruns,
        compile_ok=compile_.returncode == 0,
        compile_secs=round(compile_secs, 3),
    )
    if compile_.returncode == 0:
        variant.save(files)
        test = variant.cargo(["test", "-p", "app", "--", "--test-threads=1"], log)
        record["late_rustc"] = read_log(log)
        record["failed"] = failed_tests(test)
    else:
        record["failed"] = ["<compile error>"]
        record["error"] = error_code(compile_.stderr)
    return record


def failed_tests(proc: subprocess.CompletedProcess) -> list[str]:
    failed = sorted(set(re.findall(r"^test (\S+) \.\.\. FAILED$", proc.stdout, re.M)))
    if proc.returncode != 0 and not failed:
        return ["<test harness error>"]
    return failed


def error_code(stderr: str) -> str | None:
    m = re.search(r"error\[(E\d+)\]", stderr)
    return m.group(1) if m else ("error" if "error" in stderr else None)


def oracle(master: Path, base: Path, env: dict[str, str]) -> dict:
    ws = base / "oracle"
    if ws.exists():
        shutil.rmtree(ws)
    shutil.copytree(master, ws, ignore=shutil.ignore_patterns("target"))
    env = dict(env, CARGO_INCREMENTAL="0", PROBE_LOG=str(base / "oracle.log"))
    proc = subprocess.run(
        [env["PROBE_CARGO"], "test", "-p", "app", "--offline", "--", "--test-threads=1"],
        cwd=ws,
        env=env,
        capture_output=True,
        text=True,
    )
    (base / "oracle.log").unlink(missing_ok=True)
    shutil.rmtree(ws)
    if "error: could not compile" in proc.stderr or "error[" in proc.stderr:
        return {"failed": ["<compile error>"], "error": error_code(proc.stderr)}
    return {"failed": failed_tests(proc)}


def steps(master: Path):
    """Yield (name, edit) pairs. Each edit mutates the master tree."""
    c = master / "crates"

    def edit(path: Path, body: str, backdate: bool = False) -> None:
        old = path.stat().st_mtime_ns if path.exists() else None
        write(path, body)
        if backdate and old is not None:
            set_mtime(path, old - 3_600_000_000_000)

    yield "cold", lambda: None
    yield "leaf_edit", lambda: app(master, 1, 7, "10", "leaf")
    yield "noop_reorder", lambda: app(master, 1, 7, "10", "leaf2")
    # The `info` script reads shared/version.rs without declaring it.
    yield "omitted_read_stale_expectation", lambda: (
        edit(master / "shared/version.rs", "2"), app(master, 1, 7, "10", "v2-stale"))
    yield "omitted_read", lambda: app(master, 2, 7, "10", "v2")
    yield "omitted_read_revert", lambda: (
        edit(master / "shared/version.rs", "1"), app(master, 1, 7, "10", "v1"))
    # `table` has no directives; its read is outside its own package.
    yield "outside_read", lambda: (
        edit(master / "shared/table.rs", "20"), app(master, 1, 7, "20", "t20"))
    # Same length, mtime an hour older than the checkpoint.
    yield "backdated_dependency_edit", lambda: (
        edit(c / "core/src/lib.rs",
             "pub fn version() -> u32 { info::VERSION }\npub const BASE: u32 = 8;\n",
             backdate=True),
        app(master, 1, 8, "20", "backdated"))
    yield "failed_compile", lambda: edit(
        c / "core/src/lib.rs", "pub fn version() -> u32 { info::VERSION }\npub const BASE: u32 = ;\n")
    yield "repair", lambda: edit(
        c / "core/src/lib.rs", "pub fn version() -> u32 { info::VERSION }\npub const BASE: u32 = 8;\n")
    yield "unrelated_edit", lambda: edit(c / "other/src/lib.rs", "pub const OTHER: u32 = 2;\n")
    yield "poison_arm", lambda: (edit(master / "poison.rs", "1"), app(master, 1, 8, "20", "arm"))
    yield "poison_after", lambda: (edit(master / "poison.rs", "0"), app(master, 1, 8, "20", "after"))
    # A new module path next to an existing one (E0761), then removal.
    yield "added_conflict", lambda: (
        edit(c / "other/src/lib.rs", "mod inner;\npub const OTHER: u32 = inner::X;\n"),
        edit(c / "other/src/inner.rs", "pub const X: u32 = 3;\n"),
        edit(c / "app/Cargo.toml", pkg("app", ["table", "info", "other", *MIDS])),
    )
    yield "omitted_read_after_add", lambda: (
        edit(master / "shared/version.rs", "3"), app(master, 3, 8, "20", "v3"))


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--toolchain", help="rustup toolchain (default: PATH cargo/rustc)")
    parser.add_argument("--strategies", default="none,fingerprint,touch,envdep")
    parser.add_argument("--scratch", default="target/confidence/cargo/strategies")
    parser.add_argument("--out", help="append JSON lines here")
    parser.add_argument("--keep", action="store_true")
    args = parser.parse_args()

    scratch = Path(args.scratch).resolve()
    if scratch.exists():
        shutil.rmtree(scratch)
    scratch.mkdir(parents=True)
    env = {k: v for k, v in os.environ.items() if not k.startswith(("CARGO_", "RUST"))}
    if args.toolchain:
        bindir = Path.home() / f".rustup/toolchains/{args.toolchain}-aarch64-apple-darwin/bin"
        env["PROBE_CARGO"] = str(bindir / "cargo")
        env["RUSTC"] = str(bindir / "rustc")
    else:
        env["PROBE_CARGO"] = shutil.which("cargo")
        env["RUSTC"] = shutil.which("rustc")
    wrapper = scratch / "wrapper.sh"
    wrapper.write_text(WRAPPER)
    wrapper.chmod(wrapper.stat().st_mode | stat.S_IEXEC)
    env.update(
        RUSTC_WRAPPER=str(wrapper),
        CARGO_INCREMENTAL="1",
        CARGO_TERM_COLOR="never",
        CARGO_BUILD_JOBS="2",
        CARGO_HOME=str(scratch / "cargo-home"),
    )
    version = subprocess.run([env["PROBE_CARGO"], "--version"], capture_output=True,
                             text=True, env=env).stdout.strip()
    master = scratch / "master"
    fixture(master)
    subprocess.run([env["PROBE_CARGO"], "generate-lockfile", "--offline"], cwd=master,
                   env=env, check=True, capture_output=True)
    names = args.strategies.split(",")
    variants = [Variant(n, scratch, env, master) for n in names]
    logs = scratch / "logs"
    logs.mkdir()
    out = open(args.out, "a") if args.out else None
    disagreements: dict[str, list[str]] = {n: [] for n in names}
    totals: dict[str, dict[str, float]] = {n: {"rustc": 0, "scripts": 0, "secs": 0.0} for n in names}
    try:
        for i, (name, edit) in enumerate(steps(master)):
            edit()
            expect = oracle(master, scratch, env)
            # Rotate order so no strategy always runs first.
            order = variants[i % len(variants):] + variants[: i % len(variants)]
            for variant in order:
                rec = step(variant, master, logs)
                ok = rec["failed"] == expect["failed"]
                rec.update(cargo=version, strategy=variant.name, step=name,
                           oracle=expect["failed"], matches=ok)
                if not ok:
                    disagreements[variant.name].append(name)
                if name != "cold":
                    totals[variant.name]["rustc"] += len(rec["rustc"]) + len(
                        (rec.get("prepass") or {}).get("rustc", []))
                    totals[variant.name]["scripts"] += len(rec["scripts"]) + len(
                        (rec.get("prepass") or {}).get("scripts", []))
                    totals[variant.name]["secs"] += rec["compile_secs"]
                line = json.dumps(rec, sort_keys=True)
                print(line, flush=True)
                if out:
                    out.write(line + "\n")
    finally:
        if out:
            out.close()
        if not args.keep:
            shutil.rmtree(scratch, ignore_errors=True)
    summary = {
        "cargo": version,
        "disagreements": disagreements,
        "warm_totals": {k: {kk: round(vv, 2) for kk, vv in v.items()} for k, v in totals.items()},
    }
    summary["ok"] = all(not disagreements[n] for n in names if n in SOUND)
    print(json.dumps({"summary": summary}, sort_keys=True))
    return 0 if summary["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
