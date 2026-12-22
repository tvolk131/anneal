#!/usr/bin/env python3
"""Outcome run for external Starlark rule libraries (`anneal libraries`).

Copies `examples/outcome-libraries/` into a scratch directory and drives the
real `anneal` binary through the library lifecycle:

  lock      committed lock is honoured: `sync --locked`, `check`, `list`
  load      cold and warm `describe` of a BUILD file loading `@web//...`
  build     the macro's genrule builds and repeats from cache (needs the
            `posix-runtime` toolchain, i.e. run inside `nix develop`)
  upgrade   `libraries update web_rules` moves web_rules 2.0.0 -> 2.1.0 and
            shell_kit transitively; the load cache and the action rerun
  revert    restoring the previous lock restores the previous cached result
  offline   deleting the store makes loads fail closed without reading
            the index; `sync` re-materializes from the recorded origin
  tamper    editing a store file is reported by loads and by `check`;
            `sync` repairs it from the source
  publish   a source edit to a released version is refused until `update`
  stdlib    the in-repo stdlib macros (compat kit and contract macros) are
            packed with `anneal libraries pack --index` and loaded as
            libraries

Each step is a JSONL row with timings and the assertions it checked. Paths in
the evidence are workspace-relative. Scratch lives under
`target/outcomes/libraries` (asserted <= 300 MiB) and is purged on exit
unless `--keep` is given.
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
EXAMPLE = ROOT / "examples" / "outcome-libraries"
DEFAULT_BIN = ROOT / "target" / "debug" / "anneal"
DEFAULT_SCRATCH = ROOT / "target" / "outcomes" / "libraries" / "run"
DEFAULT_OUT = ROOT / "docs" / "benchmarks" / "outcome-libraries.jsonl"
SCRATCH_LIMIT = 300 * 1024 * 1024
REPEATS = 5


class Failure(Exception):
    pass


class Runner:
    def __init__(self, binary: Path, scratch: Path):
        self.binary = binary
        self.scratch = scratch
        self.rows: list[dict] = []
        self.env = {
            k: v
            for k, v in os.environ.items()
            if not k.startswith("ANNEAL_") and k.lower() not in {"http_proxy", "https_proxy", "all_proxy", "ci"}
        }
        # Keep toolchain resolution from the dev shell, isolate the cache.
        if "ANNEAL_TOOLCHAIN_MANIFEST" in os.environ:
            self.env["ANNEAL_TOOLCHAIN_MANIFEST"] = os.environ["ANNEAL_TOOLCHAIN_MANIFEST"]
        self.env["ANNEAL_STORE_DIR"] = "local"
        self.env["NO_COLOR"] = "1"

    # -- helpers ---------------------------------------------------------
    def anneal(self, cwd: Path, *args: str, ok: bool = True) -> tuple[int, str, float]:
        start = time.perf_counter()
        proc = subprocess.run(
            [str(self.binary), *args],
            cwd=cwd,
            env=self.env,
            capture_output=True,
            text=True,
            timeout=600,
        )
        ms = (time.perf_counter() - start) * 1000
        out = (proc.stdout + proc.stderr).replace(str(self.scratch), "<scratch>")
        if ok and proc.returncode != 0:
            raise Failure(f"anneal {' '.join(args)} failed ({proc.returncode}):\n{out}")
        if not ok and proc.returncode == 0:
            raise Failure(f"anneal {' '.join(args)} unexpectedly succeeded:\n{out}")
        return proc.returncode, out, ms

    def json(self, cwd: Path, *args: str) -> tuple[dict, float]:
        _, out, ms = self.anneal(cwd, *args)
        return json.loads(out[out.index("{"):]), ms

    def median(self, cwd: Path, *args: str) -> float:
        return statistics.median(self.anneal(cwd, *args)[2] for _ in range(REPEATS))

    def row(self, step: str, checks: list[str], **fields) -> None:
        self.rows.append({"step": step, "ok": True, "checks": checks, **fields})
        print(f"  ok  {step:<8} " + ", ".join(f"{k}={v}" for k, v in fields.items() if k.endswith("_ms")))

    @staticmethod
    def expect(cond: bool, what: str, detail: str = "") -> str:
        if not cond:
            raise Failure(f"assertion failed: {what}\n{detail}")
        return what

    # -- scenarios -------------------------------------------------------
    def run(self, build: bool) -> None:
        shutil.copytree(EXAMPLE / "index", self.scratch / "index")
        shutil.copytree(EXAMPLE / "workspace", self.scratch / "workspace")
        ws = self.scratch / "workspace"
        lock = ws / "anneal.libraries.lock"
        committed = lock.read_text()
        e = self.expect

        # lock: the committed lock is honoured and nothing is re-resolved.
        data, sync_ms = self.json(ws, "libraries", "sync", "--locked", "--json")
        checks = [
            e(data["lock"] == "unchanged", "committed lock unchanged", str(data)),
            e(len(data["materialized"]) == 2, "two libraries materialized", str(data)),
            e(data["network_fetches"] == 0, "no network fetches"),
        ]
        _, warm_sync_ms = self.json(ws, "libraries", "sync", "--locked", "--json")
        data, check_ms = self.json(ws, "libraries", "check", "--json")
        checks.append(e(data["ok"], "check passes", str(data)))
        _, listing, _ = self.anneal(ws, "libraries", "list")
        checks.append(e("web_rules 2.0.0" in listing and "shell_kit 1.1.0" in listing, "lock pins web_rules 2.0.0", listing))
        self.row("lock", checks, sync_ms=round(sync_ms, 1), warm_sync_ms=round(warm_sync_ms, 1), check_ms=round(check_ms, 1))

        # load: cold (no package cache) and warm describe.
        cold = []
        for _ in range(REPEATS):
            shutil.rmtree(ws / ".anneal" / "local" / "load-cache", ignore_errors=True)
            cold.append(self.anneal(ws, "describe", "//site:index")[2])
        warm = self.median(ws, "describe", "//site:index")
        _, described, _ = self.anneal(ws, "describe", "//site:index")
        self.row(
            "load",
            [e("genrule" in described, "macro from @web expands to a genrule", described)],
            cold_describe_ms=round(statistics.median(cold), 1),
            warm_describe_ms=round(warm, 1),
        )

        html_v1 = None
        if build:
            _, out, b1 = self.anneal(ws, "build", "//site:index")
            _, out2, b2 = self.anneal(ws, "build", "//site:index")
            _, html_v1, _ = self.anneal(ws, "inspect", "--text", "//site:index")
            self.row(
                "build",
                [
                    e("1 executed" in out, "first build executes the genrule", out),
                    e("0 executed" in out2 and "1 cached" in out2, "repeat build is cached", out2),
                    e("<h1>Hello" in html_v1 and "lang=" not in html_v1, "2.0.0 page has no lang", html_v1),
                ],
                build_ms=round(b1, 1),
                cached_build_ms=round(b2, 1),
            )

        # upgrade: update moves both libraries; the load cache invalidates.
        data, update_ms = self.json(ws, "libraries", "update", "web_rules", "--json")
        upgraded = lock.read_text()
        _, listing, _ = self.anneal(ws, "libraries", "list")
        checks = [
            e(data["lock"] == "written", "update writes the lock", str(data)),
            e("web_rules 2.1.0" in listing and "shell_kit 1.1.0" in listing, "web_rules 2.1.0 locked", listing),
        ]
        _, described, after_upgrade_ms = self.anneal(ws, "describe", "//site:index")
        fields = {"update_ms": round(update_ms, 1), "describe_after_upgrade_ms": round(after_upgrade_ms, 1)}
        if build:
            _, out, b3 = self.anneal(ws, "build", "//site:index")
            _, html_v2, _ = self.anneal(ws, "inspect", "--text", "//site:index")
            checks += [
                e("1 executed" in out, "upgraded macro reruns the action", out),
                e('lang="en"' in html_v2, "2.1.0 page has lang from the library's own //:lang.bzl", html_v2),
            ]
            fields["build_after_upgrade_ms"] = round(b3, 1)
        self.row("upgrade", checks, **fields)

        # revert: restoring the old lock restores old results from cache.
        lock.write_text(committed)
        self.anneal(ws, "libraries", "sync", "--locked")
        checks = []
        if build:
            _, out, b4 = self.anneal(ws, "build", "//site:index")
            _, html, _ = self.anneal(ws, "inspect", "--text", "//site:index")
            checks += [
                e("0 executed" in out, "reverted lock is a cache hit", out),
                e(html == html_v1, "reverted output identical", html),
            ]
            fields = {"build_after_revert_ms": round(b4, 1)}
        else:
            _, described, ms = self.anneal(ws, "describe", "//site:index")
            checks.append(e("genrule" in described, "reverted lock loads"))
            fields = {"describe_after_revert_ms": round(ms, 1)}
        self.row("revert", checks, **fields)

        # offline: loads never fetch; a deleted store fails closed.
        store = ws / ".anneal" / "libraries"
        shutil.rmtree(store)
        hidden = self.scratch / "index-hidden"
        (self.scratch / "index").rename(hidden)
        _, out, _ = self.anneal(ws, "describe", "//site:index", ok=False)
        checks = [e("libraries sync" in out and "never fetch" in out, "missing store fails closed with a sync hint", out)]
        self.anneal(ws, "libraries", "sync", "--locked", ok=False)
        hidden.rename(self.scratch / "index")
        data, resync_ms = self.json(ws, "libraries", "sync", "--locked", "--json")
        checks.append(e(len(data["materialized"]) == 2 and data["lock"] == "unchanged", "sync restores the store from the lock", str(data)))
        self.row("offline", checks, resync_ms=round(resync_ms, 1))

        # tamper: an edited store file is detected by loads and check.
        tree = next(p for p in store.iterdir() if (p / "defs.bzl").exists())
        target = tree / "defs.bzl"
        os.chmod(target, 0o644)
        target.write_text(target.read_text().replace("<h1>", "<h1>pwned "))
        _, out, _ = self.anneal(ws, "describe", "//site:index", ok=False)
        checks = [e("does not match" in out, "load refuses the tampered tree", out)]
        code, out, _ = self.anneal(ws, "libraries", "check", ok=False)
        checks.append(e("tampered" in out, "check reports tampering", out))
        self.anneal(ws, "libraries", "sync", "--locked")
        self.anneal(ws, "libraries", "check")
        _, described, _ = self.anneal(ws, "describe", "//site:index")
        checks.append(e("pwned" not in described, "sync repairs the tree"))
        self.row("tamper", checks)

        # publish: editing a released version in the index is refused.
        released = self.scratch / "index" / "web_rules" / "2.0.0" / "defs.bzl"
        released.write_text(released.read_text() + "\n# silently changed\n")
        shutil.rmtree(store)
        _, out, _ = self.anneal(ws, "libraries", "sync", ok=False)
        checks = [e("changed since it was locked" in out, "changed release refused", out)]
        self.row("publish", checks)

        self.stdlib()

        # Final size check before purge.
        used = dir_bytes(self.scratch)
        if used > SCRATCH_LIMIT:
            raise Failure(f"scratch used {used} bytes > {SCRATCH_LIMIT}")
        self.rows.append({"step": "scratch", "ok": True, "checks": ["scratch <= 300 MiB"], "scratch_bytes": used})

    def stdlib(self) -> None:
        e = self.expect
        base = self.scratch / "stdlib"
        index = base / "index"
        stdlib = ROOT / "stdlib"
        version = next(
            line.split('"')[1]
            for line in (stdlib / "contracts" / "core.bzl").read_text().splitlines()
            if line.startswith("VERSION = ")
        )
        staged = {"anneal_compat": ("0.1.0", stdlib / "compatibility", ["compat.bzl", "README.md"])}
        contracts = sorted(p.name for p in (stdlib / "contracts").iterdir() if p.suffix == ".bzl")
        staged["anneal_contracts"] = (version, stdlib / "contracts", contracts + ["README.md"])
        checks = []
        for name, (ver, src, files) in staged.items():
            lib = base / "src" / name
            lib.mkdir(parents=True)
            for f in files:
                shutil.copy(src / f, lib / f)
            (lib / "anneal-library.toml").write_text(f'[library]\nname = "{name}"\nversion = "{ver}"\n')
            data, _ = self.json(base, "libraries", "pack", str(lib), "--index", str(index), "--json")
            checks.append(e(data["sha256"].startswith("sha256:"), f"packed {name} {ver}"))
        ws = base / "ws"
        (ws / "api").mkdir(parents=True)
        (ws / "anneal.toml").write_text("")
        (ws / "anneal.libraries.toml").write_text(
            f'[sources]\nstdlib = {{ path = "../index" }}\n\n[libraries]\n'
            f'compat = {{ library = "anneal_compat", version = "0.1" }}\n'
            f'contracts = {{ library = "anneal_contracts", version = "={version}" }}\n'
        )
        # Helper scripts stay consumer-owned packages where the macros route them.
        (ws / "compat").mkdir()
        shutil.copy(stdlib / "compatibility" / "compat.py", ws / "compat" / "compat.py")
        (ws / "compat" / "BUILD").write_text('filegroup(name = "engine", srcs = ["compat.py"])\n')
        tools = ws / "third_party" / "anneal_contracts" / "tools"
        tools.mkdir(parents=True)
        shutil.copy(stdlib / "contracts" / "tools" / "json_contract.py", tools / "json_contract.py")
        (tools.parent / "BUILD").write_text('filegroup(name = "json_contract", srcs = ["tools/json_contract.py"])\n')
        (ws / "api" / "released.json").write_text("{}\n")
        (ws / "api" / "current.json").write_text("{}\n")
        (ws / "api" / "BUILD").write_text(
            'load("@compat//:compat.bzl", "openapi_compat_test")\n'
            'load("@contracts//:core.bzl", "json_contract")\n\n'
            'filegroup(name = "released", srcs = ["released.json"])\n'
            'filegroup(name = "current", srcs = ["current.json"])\n'
            'json_contract(name = "orders", src = "//api:current", path = "orders.json")\n'
            'openapi_compat_test(name = "compat", previous = "//api:released", current = "//api:current")\n'
        )
        data, sync_ms = self.json(ws, "libraries", "sync", "--json")
        checks.append(e(len(data["materialized"]) == 2, "stdlib libraries materialized", str(data)))
        _, out, describe_ms = self.anneal(ws, "describe", "//api:compat")
        checks.append(e("openapi" in out.lower() or "command_test" in out, "compat macro expands", out))
        _, deps, _ = self.anneal(ws, "deps", "//api:compat")
        checks.append(e("//compat:engine" in deps, "macro routes the consumer-owned engine", deps))
        _, deps, _ = self.anneal(ws, "deps", "//api:orders")
        checks.append(e("//third_party/anneal_contracts:json_contract" in deps, "contract macro routes the consumer-owned helper", deps))
        self.row("stdlib", checks, sync_ms=round(sync_ms, 1), describe_ms=round(describe_ms, 1), libraries=len(staged), files=len(contracts) + 3)


def dir_bytes(path: Path) -> int:
    total = 0
    for root, _, files in os.walk(path):
        for f in files:
            try:
                total += os.lstat(os.path.join(root, f)).st_size
            except OSError:
                pass
    return total


def toolchain_available(runner: Runner) -> bool:
    return "ANNEAL_TOOLCHAIN_MANIFEST" in runner.env


def render_md(rows: list[dict], meta: dict) -> str:
    lines = [
        "# Outcome: external Starlark rule libraries",
        "",
        "Generated by `scripts/outcome-libraries/run.py` from `examples/outcome-libraries/`",
        f"on {meta['platform']} with a debug `anneal` build. Times are wall-clock milliseconds",
        f"of the CLI process (median of {REPEATS} for load timings). Every row's checks passed.",
        "",
        "| step | timings (ms) | checks |",
        "| --- | --- | --- |",
    ]
    for row in rows:
        timings = ", ".join(f"{k[:-3]} {v}" for k, v in row.items() if k.endswith("_ms")) or "-"
        if row["step"] == "scratch":
            timings = f"{row['scratch_bytes'] / 1024 / 1024:.1f} MiB scratch"
        lines.append(f"| {row['step']} | {timings} | {'; '.join(row['checks'])} |")
    lines += [
        "",
        "Raw rows: [`outcome-libraries.jsonl`](outcome-libraries.jsonl). Reproduce with",
        "",
        "```sh",
        "nix develop --command cargo build -p anneal-cli",
        "nix develop --command python3 scripts/outcome-libraries/run.py",
        "```",
        "",
    ]
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--anneal", type=Path, default=DEFAULT_BIN)
    parser.add_argument("--scratch", type=Path, default=DEFAULT_SCRATCH)
    parser.add_argument("--out", type=Path, default=DEFAULT_OUT, help="JSONL evidence (a .md summary is written next to it)")
    parser.add_argument("--no-build", action="store_true", help="skip build steps (no posix-runtime toolchain)")
    parser.add_argument("--keep", action="store_true", help="keep scratch for inspection")
    args = parser.parse_args()

    if not args.anneal.exists():
        print(f"missing {args.anneal}; build it with `cargo build -p anneal-cli`", file=sys.stderr)
        return 2
    scratch = args.scratch.resolve()
    scratch.mkdir(parents=True, exist_ok=True)
    scratch = Path(tempfile.mkdtemp(prefix="libraries-", dir=scratch))
    runner = Runner(args.anneal.resolve(), scratch)
    build = not args.no_build and toolchain_available(runner)
    if not build and not args.no_build:
        print("note: no ANNEAL_TOOLCHAIN_MANIFEST (run inside `nix develop`); skipping build steps")
    try:
        runner.run(build)
    except Failure as err:
        print(f"FAILED: {err}", file=sys.stderr)
        return 1
    finally:
        if not args.keep:
            shutil.rmtree(scratch, ignore_errors=True)
    meta = {
        "step": "meta",
        "platform": f"{platform.system().lower()}-{platform.machine()}",
        "builds": build,
        "repeats": REPEATS,
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    with args.out.open("w") as fh:
        for row in [meta, *runner.rows]:
            fh.write(json.dumps(row, sort_keys=True) + "\n")
    args.out.with_suffix(".md").write_text(render_md(runner.rows, meta))
    print(f"wrote {args.out.relative_to(ROOT) if args.out.is_relative_to(ROOT) else args.out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
