#!/usr/bin/env python3
"""Probe how real Cargo reports duplicate workspace library units and rlib metadata.

    probe.py run --toolchain stable=~/.rustup/toolchains/1.100.0-aarch64-apple-darwin/bin \
                 --toolchain nightly=<cache>/bin --scratch DIR --out results.jsonl
    probe.py report results.jsonl

Each toolchain builds two three-member workspaces outside Anneal, in a sealed
environment, with `--message-format=json`, a logging RUSTC_WRAPPER and a
logging linker:

* `split`: member `shared` is a normal dependency with feature `extra` and a
  build-dependency without it, so Cargo builds it as two units;
* `same`: both dependency entries enable `extra`.

Each runs with Cargo's defaults, with `--config unstable.embed-metadata=true`
(what `cargo_workspace build` passes) and as `stable-channel` (Cargo's test
hook that makes a nightly Cargo apply its stable-channel defaults). A record per run says whether Cargo
uplifted an rlib, which units it built and with what features and profile,
whether anything in rustc's environment or argv identifies the root unit,
which unit each binary and build script linked, and whether each reported
rlib embeds the `.rmeta` Cargo reported beside it and links on its own.
Nothing here decides which duplicate is the root; the records show why
Anneal cannot either.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

FILES = {
    "Cargo.toml": '[workspace]\nresolver = "2"\nmembers = ["shared", "app", "other"]\n',
    "shared/Cargo.toml": '[package]\nname = "shared"\nversion = "0.1.0"\nedition = "2021"\n'
    "[features]\nextra = []\n",
    "shared/src/lib.rs": 'pub fn flavor() -> &\'static str { if cfg!(feature = "extra") '
    '{ "extra" } else { "plain" } }\n',
    "app/Cargo.toml": '[package]\nname = "app"\nversion = "0.1.0"\nedition = "2021"\n'
    '[dependencies]\nshared = { path = "../shared", features = ["extra"] }\n'
    "[build-dependencies]\n{build_dep}\n",
    "app/build.rs": 'fn main() { println!("cargo:rustc-env=BUILD_FLAVOR={}", shared::flavor()); }\n',
    "app/src/main.rs": 'fn main() { println!("{} {}", shared::flavor(), env!("BUILD_FLAVOR")); }\n',
    "other/Cargo.toml": '[package]\nname = "other"\nversion = "0.1.0"\nedition = "2021"\n'
    '[dependencies]\nshared = { path = "../shared", features = ["extra"] }\n',
    "other/src/lib.rs": "pub fn f() -> &'static str { shared::flavor() }\n",
}
BUILD_DEPS = {
    "split": 'shared = { path = "../shared" }',
    "same": 'shared = { path = "../shared", features = ["extra"] }',
}
# mode -> (cargo argv, extra env). `stable-channel` uses Cargo's own test hook
# to make a nightly Cargo behave as its stable release will (a probe only).
MODES = {
    "default": ([], {}),
    "embed": (["--config", "unstable.embed-metadata=true"], {}),
    "stable-channel": ([], {"__CARGO_TEST_CHANNEL_OVERRIDE_DO_NOT_USE_THIS": "stable"}),
}

WRAPPER = """#!/bin/sh
{ printf 'ARGS'; for a in "$@"; do printf '\\037%s' "$a"; done; printf '\\n';
  [ -n "${CARGO_PRIMARY_PACKAGE:-}" ] && echo PRIMARY; echo END; } >> "$PROBE_LOG.$$"
exec "$@"
"""
LINKER = """#!/bin/sh
out=; prev=; libs=
for a in "$@"; do [ "$prev" = "-o" ] && out=$a; case $a in *.rlib) libs="$libs ${a##*/}";; esac; prev=$a; done
echo "${out##*/}:$libs" >> "$PROBE_LINK.$$"
exec cc "$@"
"""


def run(cmd, env, cwd, timeout=600):
    return subprocess.run([str(c) for c in cmd], env=env, cwd=cwd, capture_output=True,
                          text=True, timeout=timeout)


def archive_member(path: Path, wanted: str = "lib.rmeta") -> bytes | None:
    """The named member of an `ar` archive (GNU or BSD names), or None."""
    data = path.read_bytes()
    if data[:8] != b"!<arch>\n":
        return None
    i = 8
    while i + 60 <= len(data):
        header = data[i:i + 60]
        name = header[:16].decode().rstrip()
        size = int(header[48:58])
        body = data[i + 60:i + 60 + size]
        if name.startswith("#1/"):
            n = int(name[3:])
            name, body = body[:n].rstrip(b"\0").decode(), body[n:]
        elif name.endswith("/"):
            name = name[:-1]
        if name == wanted:
            return body
        i += 60 + size + (size & 1)
    return None


def host_triple(rustc: Path, env) -> str:
    out = run([rustc, "-vV"], env, Path.cwd()).stdout
    return next(line.split()[1] for line in out.splitlines() if line.startswith("host:"))


def probe(name: str, bin_dir: Path, fixture: str, mode: str, scratch: Path) -> dict:
    ws = scratch / f"ws-{fixture}"
    if not ws.exists():
        for rel, body in FILES.items():
            path = ws / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(body.replace("{build_dep}", BUILD_DEPS[fixture]))
    tools = scratch / "tools"
    tools.mkdir(exist_ok=True)
    # rustc infers the linker flavor from the file name: a shim called
    # `link*` is driven as a bare ld64, so the name must end in `-clang`.
    for tool, body in (("wrap.sh", WRAPPER), ("probe-clang", LINKER)):
        (tools / tool).write_text(body)
        (tools / tool).chmod(0o755)
    cargo, rustc = bin_dir / "cargo", bin_dir / "rustc"
    home = scratch / "home"
    home.mkdir(exist_ok=True)
    base = {"PATH": f"{bin_dir}:/usr/bin:/bin", "HOME": str(home), "RUSTC": str(rustc),
            "LANG": "C.UTF-8"}
    triple = host_triple(rustc, base)
    target = scratch / f"t-{name}-{fixture}-{mode}"
    logs = scratch / f"log-{name}-{fixture}-{mode}"
    for p in (target, logs):
        shutil.rmtree(p, ignore_errors=True)
    logs.mkdir()
    if not (ws / "Cargo.lock").exists():
        run([cargo, "generate-lockfile", "--offline"], base, ws)
    env = dict(base, RUSTC_WRAPPER=str(tools / "wrap.sh"), PROBE_LOG=str(logs / "rustc"),
               PROBE_LINK=str(logs / "link"),
               **{f"CARGO_TARGET_{triple.upper().replace('-', '_')}_LINKER": str(tools / "probe-clang")})
    args, extra = MODES[mode]
    env.update(extra)
    build = run([cargo, "build", *args, "--workspace", "--offline", "--locked",
                 "--message-format=json", "--target-dir", target], env, ws)
    record = {
        "toolchain": name,
        "fixture": fixture,
        "mode": mode,
        "cargo": run([cargo, "-V"], base, ws).stdout.strip(),
        "rustc": run([rustc, "-V"], base, ws).stdout.strip(),
        "exit": build.returncode,
        "stderr_warnings": [l for l in build.stderr.splitlines() if l.startswith("warning")],
        "units": [],
    }
    if build.returncode != 0:
        record["stderr"] = build.stderr[-1500:]
        return record
    invocations = []
    for log in logs.glob("rustc.*"):
        for block in log.read_text().split("END\n"):
            lines = block.splitlines()
            if lines and lines[0].startswith("ARGS"):
                invocations.append((lines[0].split("\x1f")[1:], "PRIMARY" in lines))
    links = {}
    for log in logs.glob("link.*"):
        for line in log.read_text().splitlines():
            out, _, libs = line.partition(":")
            links.setdefault(out.split("-")[0], []).extend(
                lib for lib in libs.split() if lib.startswith("libshared-"))
    record["links"] = links
    for line in build.stdout.splitlines():
        msg = json.loads(line)
        if msg.get("reason") != "compiler-artifact" or msg["target"]["name"] != "shared":
            continue
        files = [Path(f) for f in msg["filenames"]]
        rlib = next(f for f in files if f.suffix == ".rlib")
        rmeta = next((f for f in files if f.suffix == ".rmeta"), None)
        member = archive_member(rlib)
        # An uplifted rlib has no hash in its name; the unit's other files do.
        suffix = next(f.stem.split("-")[-1] for f in files if "-" in f.stem)
        argv = next((a for a, _ in invocations if "--crate-name" in a
                     and a[a.index("--crate-name") + 1] == "shared"
                     and f"extra-filename=-{suffix}" in " ".join(a)), [])
        primary = next((p for a, p in invocations if a == argv), None)
        unit = {
            "features": msg["features"],
            "profile": {k: msg["profile"].get(k) for k in ("opt_level", "debuginfo")},
            "rlib": str(rlib.relative_to(target)),
            "uplifted": rlib.parent == target / "debug",
            "rmeta": str(rmeta.relative_to(target)) if rmeta else None,
            "embed_metadata_no": "embed-metadata=no" in " ".join(argv),
            "cargo_primary_package": primary,
            "embeds_reported_rmeta": bool(member and rmeta and rmeta.read_bytes() in member),
        }
        # The rlib copied alone, as the build's declared output would be.
        alone = scratch / f"alone-{name}-{fixture}-{mode}-{len(record['units'])}"
        shutil.rmtree(alone, ignore_errors=True)
        alone.mkdir()
        shutil.copy(rlib, alone / "libshared.rlib")
        (alone / "use.rs").write_text('fn main() { println!("{}", shared::flavor()); }\n')
        use = run([rustc, "--edition", "2021", "use.rs", "-o", "use", "--extern",
                   f"shared={alone / 'libshared.rlib'}"], base, alone)
        unit["rlib_alone_links"] = use.returncode == 0
        if use.returncode != 0:
            unit["rlib_alone_error"] = next((l for l in use.stderr.splitlines()
                                             if l.startswith("error")), use.stderr[:200])
        shutil.rmtree(alone)
        record["units"].append(unit)
    shutil.rmtree(target, ignore_errors=True)
    shutil.rmtree(logs, ignore_errors=True)
    return record


def cmd_run(args) -> int:
    scratch = Path(args.scratch).resolve()
    scratch.mkdir(parents=True, exist_ok=True)
    with open(args.out, "w") as out:
        for spec in args.toolchain:
            name, _, bin_dir = spec.partition("=")
            for fixture in BUILD_DEPS:
                for mode in MODES:
                    rec = probe(name, Path(bin_dir).expanduser().resolve(), fixture, mode, scratch)
                    out.write(json.dumps(rec, sort_keys=True) + "\n")
                    out.flush()
                    print(f"{name} {fixture} {mode}: exit {rec['exit']}, "
                          f"{len(rec['units'])} shared unit(s)", file=sys.stderr)
    return 0


def cmd_report(args) -> int:
    print("| Toolchain | Fixture | Mode | Units (features, debuginfo) | Uplifted rlib | "
          "`-Z embed-metadata=no` | Root identified by rustc env | Embeds `.rmeta` | "
          "Copied rlib links alone | Binary links |")
    print("| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |")
    for line in open(args.results):
        r = json.loads(line)
        units = r["units"]
        flag = lambda key: "/".join("yes" if u[key] else "no" for u in units) or "-"
        primary = {u["cargo_primary_package"] for u in units}
        print(f"| {r['cargo']} | {r['fixture']} | {r['mode']} | "
              + "; ".join(f"[{', '.join(u['features'])}] {u['profile']['debuginfo']}" for u in units)
              + f" | {flag('uplifted')} | {flag('embed_metadata_no')} | "
              f"{'no (same on every unit)' if len(primary) == 1 and len(units) > 1 else '-'} | "
              f"{flag('embeds_reported_rmeta')} | {flag('rlib_alone_links')} | "
              f"{'; '.join(f'{k}: {v}' for k, v in sorted(r.get('links', {}).items()))} |")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = parser.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("run")
    p.add_argument("--toolchain", action="append", required=True, help="NAME=BIN_DIR")
    p.add_argument("--scratch", required=True)
    p.add_argument("--out", required=True)
    p.set_defaults(func=cmd_run)
    p = sub.add_parser("report")
    p.add_argument("results")
    p.set_defaults(func=cmd_report)
    args = parser.parse_args()
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
