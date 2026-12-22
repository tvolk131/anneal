#!/usr/bin/env python3
"""Toolchain correctness and non-Nix portability checks for Anneal.

Each check is differential where it can be: Anneal's result is compared with a
clean native Cargo run that uses the same compiler, on the fixture from
``scripts/architecture-compat``. Everything is written under ``--scratch``.
Nothing touches rustup, Cargo or Anneal state outside it, and local roots are
APFS/reflink clones, so the originals are never modified.

Checks (``run --check NAME``, repeatable; default: all offline checks)
  wrapper         The sibling ``anneal-rustc-wrapper`` (no ``--wrapper``
                  override) under a non-Nix ``local:`` Rust root. A Nix-built
                  wrapper fails with ``wrapper-closure-outside-sandbox`` unless
                  its loader closure is exposed or it was built portable.
  library-swap    Same-path, library-only replacement inside a local root:
                  a rename-over of ``librustc_driver`` with identical bytes
                  must execute, a corrupted ``libstd`` rlib must fail exactly
                  like native Cargo, and restoring it must pass again.
  abi-identity    ``toolchain provision --json`` reports the macOS SDK and
                  linker builds (``abi_sdk``, ``abi_ld``, ``abi_clang``) or the
                  Linux ``cc``/``ld`` digests in the identity, and they are stable.
  path-stability  The same compiler at two different root paths: are the
                  outputs (probe binary bytes, test results) path-independent?
                  This informs whether pinned archives may share results across
                  machines whose cache directories differ.
  fresh-setup     (network) A fresh non-Nix machine: doctor, sync, sync --apply,
                  provision --apply into the scratch cache, then ``anneal test``.

Subcommands
  run     Run checks and append JSONL rows.
  report  Render JSONL rows as Markdown.

Stdlib only; Python 3.11+.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "architecture-compat"))
import compat  # noqa: E402
import fixture  # noqa: E402

SCHEMA = "confidence-toolchains/v1"
OFFLINE_CHECKS = ("wrapper", "library-swap", "abi-identity", "path-stability")
ALL_CHECKS = OFFLINE_CHECKS + ("fresh-setup",)


def default_root() -> str | None:
    if sys.platform != "darwin":
        return None
    root = Path.home() / ".rustup/toolchains/1.99.1-aarch64-apple-darwin"
    return str(root) if root.is_dir() else None


def host_triple() -> str:
    return compat.PLATFORM_TRIPLES[compat.host_platform()]


def make_ctx(args, wrapper: str | None):
    anneal = Path(args.anneal).resolve(strict=True)
    scratch = Path(args.scratch).resolve()
    scratch.mkdir(parents=True, exist_ok=True)
    return argparse.Namespace(
        anneal=str(anneal), scratch=str(scratch), platform=compat.host_platform(), keep=args.keep,
        hermetic=False, steps=set(), anneal_sha256=hashlib.sha256(anneal.read_bytes()).hexdigest(),
        wrapper=wrapper, wrapper_label="explicit" if wrapper else "sibling",
    )


def discard(ctx, *paths: Path) -> None:
    """Remove per-check scratch unless ``--keep`` asked to inspect it."""
    if not ctx.keep:
        for path in paths:
            shutil.rmtree(path, ignore_errors=True)


def local_toolchain(ctx, ident: str, root: Path) -> compat.Toolchain:
    tc = compat.parse_toolchain_arg(f"{ident}=local:{root}", set())
    compat.resolve_toolchain(tc, ctx)
    if tc.setup_error:
        raise SystemExit(f"{ident}: {tc.setup_error}")
    return tc


def fresh_ws(ctx, name: str, tc: compat.Toolchain | None) -> Path:
    ws_root = Path(ctx.scratch) / "ws" / name
    shutil.rmtree(ws_root, ignore_errors=True)
    ws = ws_root / "repo"
    ws.mkdir(parents=True)
    fixture.sync(ws, fixture.State())
    if tc is not None:
        compat.write_toolchain_config(ws, tc)
    return ws


def clone_root(ctx, source: str, name: str) -> Path:
    dest = Path(ctx.scratch) / "roots" / name
    shutil.rmtree(dest, ignore_errors=True)
    dest.parent.mkdir(parents=True, exist_ok=True)
    compat.clone_tree(Path(source).expanduser().resolve(), dest)
    return dest


def step_row(ctx, tc, check: str, step: str, anneal: dict, native: dict | None, expect: dict) -> dict:
    executed = (anneal.get("summary") or {}).get("executed")
    problems = []
    if anneal.get("setup_failure") and expect.get("ok", True):
        problems.append(f"anneal-setup:{anneal['setup_failure']}")
    if native is not None:
        if anneal.get("ok") != native.get("ok"):
            problems.append(f"divergence:ok anneal={anneal.get('ok')} native={native.get('ok')}")
        elif native.get("ok"):
            for key in ("total", "failed", "skipped"):
                if anneal.get(key) != native.get(key):
                    problems.append(f"divergence:{key} anneal={anneal.get(key)} native={native.get(key)}")
            if anneal.get("probe") != native.get("probe"):
                problems.append("divergence:probe")
    if "ok" in expect and bool(anneal.get("ok")) != expect["ok"]:
        problems.append(f"expected ok={expect['ok']} got {anneal.get('ok')}")
    if expect.get("executes") and not executed:
        problems.append(f"reuse:stale hit, expected execution (executed={executed})")
    if expect.get("all_hits") and executed != 0:
        problems.append(f"reuse:expected all hits, executed={executed}")
    return compat.row(ctx, tc, "step", check=check, step=step, ok=not problems, problems=problems,
                      anneal_ok=anneal.get("ok"), native_ok=None if native is None else native.get("ok"),
                      executed=executed, setup_failure=anneal.get("setup_failure"),
                      error=(anneal.get("error") or "")[:300] or None)


# --------------------------------------------------------------------------- checks


def check_wrapper(args, emit) -> None:
    ctx = make_ctx(args, None)
    tc = local_toolchain(ctx, "wrapper-local", Path(args.root))
    ws = fresh_ws(ctx, "wrapper", tc)
    anneal = compat.observe_anneal(ctx, tc, ws, "incremental")
    native = compat.observe_native(ctx, tc, ws, "wrapper")
    sibling = Path(ctx.anneal).parent / "anneal-rustc-wrapper"
    emit(step_row(ctx, tc, "wrapper", "sibling-wrapper", anneal, native, {"ok": True})
         | {"wrapper_nix_linked": nix_linked(sibling)})


def nix_linked(binary: Path) -> bool | None:
    if not binary.exists():
        return None
    data = binary.read_bytes()
    return b"/nix/store/" in data[: 1 << 20] and (
        b"libiconv" in data[: 1 << 20] or b"ld-linux" in data[: 1 << 20])


def library_files(root: Path) -> tuple[Path, Path]:
    lib = root / "lib"
    driver = next(p for p in sorted(lib.iterdir()) if p.name.startswith("librustc_driver-"))
    std_dir = root / "lib/rustlib" / host_triple() / "lib"
    std = next(p for p in sorted(std_dir.iterdir())
               if p.name.startswith("libstd-") and p.suffix == ".rlib")
    return driver, std


def rename_over(path: Path, data: bytes) -> None:
    staged = path.with_name(path.name + ".anneal-confidence")
    staged.write_bytes(data)
    os.chmod(staged, path.stat().st_mode & 0o777)
    os.replace(staged, path)


def check_library_swap(args, emit) -> None:
    ctx = make_ctx(args, args.wrapper)
    root = clone_root(ctx, args.root, "library-swap")
    try:
        tc = local_toolchain(ctx, "library-swap", root)
        ws = fresh_ws(ctx, "library-swap", tc)
        driver, std = library_files(root)
        original_std = std.read_bytes()

        def step(name: str, expect: dict, native: bool = True) -> None:
            anneal = compat.observe_anneal(ctx, tc, ws, "incremental")
            observed = compat.observe_native(ctx, tc, ws, name) if native else None
            emit(step_row(ctx, tc, "library-swap", name, anneal, observed, expect))

        step("cold", {"ok": True, "executes": True})
        step("noop", {"ok": True, "all_hits": True}, native=False)
        # Same bytes, new inode: `rustup` and package managers replace this way.
        rename_over(driver, driver.read_bytes())
        step("driver-replaced-same-path", {"ok": True, "executes": True}, native=False)
        # A broken standard library must not be hidden by a cached success.
        rename_over(std, b"not an rlib\n")
        step("std-corrupted", {"ok": False, "executes": True})
        rename_over(std, original_std)
        step("std-restored", {"ok": True, "executes": True})
    finally:
        discard(ctx, Path(ctx.scratch) / "ws" / "library-swap", root)


def provision_identity(ctx, ws: Path, env_extra: dict | None = None) -> tuple[int, str, str]:
    env = compat.anneal_env(ctx, None)
    env.update(env_extra or {})
    proc = compat.run([ctx.anneal, "--workspace-root", str(ws), "toolchain", "provision", "--apply", "rust",
                       "--json"], env=env, cwd=ws, timeout=300)
    try:
        doc = json.loads(proc.stdout)
        return proc.returncode, doc["provisioned"][0]["identity"], ""
    except (json.JSONDecodeError, KeyError, IndexError):
        return proc.returncode, "", compat.tail(proc, 400)


def abi_parts(identity: str) -> dict:
    return dict(part.split("=", 1) for part in identity.split(";")
                if part.startswith(("abi_", "tree=", "host_abi=")) and "=" in part)


def check_abi_identity(args, emit) -> None:
    ctx = make_ctx(args, args.wrapper)
    tc = local_toolchain(ctx, "abi", Path(args.root))
    ws = fresh_ws(ctx, "abi", tc)
    code, first, error = provision_identity(ctx, ws)
    _, second, _ = provision_identity(ctx, ws)
    parts = abi_parts(first)
    want = ("abi_sdk", "abi_ld", "abi_clang") if sys.platform == "darwin" else ("abi_cc", "abi_ld")
    problems = [f"missing {key}" for key in want if key not in parts]
    problems += [f"{key}=missing" for key in want if parts.get(key) == "missing"]
    if "tree" not in parts:
        problems.append("missing local tree fingerprint")
    if first != second:
        problems.append("identity is not stable across resolutions")
    if code != 0:
        problems.append(f"provision exit {code}: {error}")
    extra = {}
    if sys.platform == "darwin":
        # Another developer directory is another linker and SDK.
        _, other, _ = provision_identity(ctx, ws, {"DEVELOPER_DIR": str(Path(ctx.scratch) / "no-developer-dir")})
        extra["other_developer_dir_differs"] = other != first and bool(other)
        if not extra["other_developer_dir_differs"]:
            problems.append("DEVELOPER_DIR does not enter the identity")
    emit(compat.row(ctx, tc, "identity", check="abi-identity", ok=not problems, problems=problems,
                    abi=parts, **extra))
    discard(ctx, ws.parent)


def file_sha(path: Path) -> str | None:
    return hashlib.sha256(path.read_bytes()).hexdigest() if path.exists() else None


def check_path_stability(args, emit) -> None:
    ctx = make_ctx(args, args.wrapper)
    first = clone_root(ctx, args.root, "path-a")
    second = clone_root(ctx, args.root, "path-b-longer-name")
    try:
        results = []
        ws = fresh_ws(ctx, "path-stability", None)
        for label, root in (("a", first), ("b", second)):
            tc = local_toolchain(ctx, f"path-{label}", root)
            compat.write_toolchain_config(ws, tc)
            shutil.rmtree(ws / ".anneal", ignore_errors=True)
            anneal = compat.observe_anneal(ctx, tc, ws, "incremental")
            env = compat.anneal_env(ctx, tc)
            out = ws.parent / f"probe-{label}"
            build = compat.run([ctx.anneal, "--workspace-root", str(ws), "build", fixture.PROBE_LABEL,
                                "--out", str(out)], env=env, cwd=ws)
            results.append({"ok": anneal.get("ok"), "total": anneal.get("total"),
                            "probe_sha256": file_sha(out) if build.returncode == 0 else None,
                            "probe_mentions_root": root.as_posix().encode() in out.read_bytes()
                            if out.exists() else None})
        a, b = results
        problems = []
        if not (a["ok"] and b["ok"]):
            problems.append("a build failed")
        same = a["probe_sha256"] == b["probe_sha256"] and a["probe_sha256"] is not None
        emit(compat.row(ctx, tc, "finding", check="path-stability", ok=not problems, problems=problems,
                        probe_identical=same, runs=results))
    finally:
        discard(ctx, Path(ctx.scratch) / "ws" / "path-stability", first, second)


def check_fresh_setup(args, emit) -> None:
    """No Nix manifest, an empty HOME and cache: what a new non-Nix user runs."""

    ctx = make_ctx(args, args.wrapper)
    tc = compat.Toolchain(id="fresh", spec=f"pinned:{args.fresh_version}", provider="pinned")
    ws = fresh_ws(ctx, "fresh", None)
    (ws / "rust-toolchain.toml").write_text(f'[toolchain]\nchannel = "{args.fresh_version}"\n')
    env = compat.anneal_env(ctx, None)
    base = [ctx.anneal, "--workspace-root", str(ws)]
    steps = {}

    def run_step(name: str, argv: list[str], timeout=600) -> subprocess.CompletedProcess:
        started = time.monotonic()
        proc = compat.run(base + argv, env=env, cwd=ws, timeout=timeout)
        steps[name] = {"exit": proc.returncode, "seconds": round(time.monotonic() - started, 2)}
        try:
            doc = json.loads(proc.stdout)
            if isinstance(doc, dict):
                diagnostics = doc.get("diagnostics", [])
                steps[name]["codes"] = sorted({d.get("code") for d in diagnostics if d.get("code")})
                errors = [d.get("message", "")[:200] for d in diagnostics if d.get("severity") == "error"]
                if errors:
                    steps[name]["errors"] = errors
        except json.JSONDecodeError:
            if proc.returncode:
                steps[name]["error"] = compat.tail(proc, 300)
        return proc

    run_step("doctor-before", ["toolchain", "doctor", "--json"])
    run_step("sync-dry-run", ["toolchain", "sync", "--json"])
    run_step("sync-apply", ["toolchain", "sync", "--apply", "--only", "rust", "--json"], timeout=300)
    run_step("provision-apply", ["toolchain", "provision", "--apply", "rust", "--json"], timeout=1800)
    run_step("doctor-after", ["toolchain", "doctor", "--json"])
    anneal = compat.observe_anneal(ctx, tc, ws, "incremental")
    steps["test"] = {"ok": anneal.get("ok"), "total": anneal.get("total"),
                     "setup_failure": anneal.get("setup_failure"),
                     "error": (anneal.get("error") or "")[:300] or None}
    problems = [f"{k} exit {s['exit']}: {'; '.join(s.get('errors', [])) or s.get('error', '')}".rstrip(": ")
                for k, s in steps.items() if k not in ("doctor-before", "test") and s.get("exit", 0) != 0]
    if not anneal.get("ok"):
        problems.append(f"anneal test failed: {steps['test']['setup_failure'] or steps['test']['error']}")
    emit(compat.row(ctx, tc, "finding", check="fresh-setup", ok=not problems, problems=problems, steps=steps))
    discard(ctx, ws.parent, Path(ctx.scratch) / "toolchains")


CHECKS = {
    "wrapper": check_wrapper,
    "library-swap": check_library_swap,
    "abi-identity": check_abi_identity,
    "path-stability": check_path_stability,
    "fresh-setup": check_fresh_setup,
}


# --------------------------------------------------------------------------- CLI


def cmd_run(args) -> int:
    if not args.root and set(args.check or OFFLINE_CHECKS) - {"fresh-setup"}:
        raise SystemExit("--root is required (a non-Nix Rust sysroot such as a rustup toolchain directory)")
    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    scratch = Path(args.scratch).resolve()
    anneal = Path(args.anneal).resolve()
    rows = []

    def emit(record: dict) -> None:
        record["schema"] = SCHEMA
        encoded = json.dumps(record, sort_keys=True)
        for path, label in ((scratch, "<scratch>"), (anneal.parent, "<bin>"), (Path.home(), "<home>")):
            encoded = encoded.replace(str(path), label)
        rows.append(json.loads(encoded))
        with out.open("a") as fh:
            fh.write(encoded + "\n")
        name = record.get("step") or record.get("check")
        print(f"[{record['toolchain']}] {record['kind']} {name} {'ok' if record.get('ok') else 'NOT-OK'} "
              f"{'; '.join(record.get('problems', []))}", flush=True)

    for name in args.check or OFFLINE_CHECKS:
        CHECKS[name](args, emit)
    if not args.keep:
        for sub in ("ws", "roots", "native", "home", "toolchains", "pins"):
            shutil.rmtree(scratch / sub, ignore_errors=True)
    return 0 if all(r.get("ok") for r in rows) else 1


def cmd_report(args) -> int:
    rows = [json.loads(line) for line in Path(args.jsonl).read_text().splitlines() if line.strip()]
    print("| Platform | Check | Step | Wrapper | Result | Executed | Detail |")
    print("| --- | --- | --- | --- | --- | --- | --- |")
    for r in rows:
        detail = "; ".join(r.get("problems", [])) or ""
        if r.get("check") == "abi-identity":
            detail = detail or ", ".join(f"{k}={v[:24]}" for k, v in sorted(r.get("abi", {}).items()))
        if r.get("check") == "path-stability":
            detail = detail or f"probe identical: {r.get('probe_identical')}"
        if r.get("check") == "fresh-setup":
            detail = detail or ", ".join(f"{k}:{v.get('exit', v.get('ok'))}" for k, v in r["steps"].items())
        if r.get("setup_failure"):
            detail = f"{detail} ({r['setup_failure']})".strip()
        print(f"| {r['platform']} | {r.get('check')} | {r.get('step', '')} | {r.get('wrapper')} | "
              f"{'pass' if r.get('ok') else 'FAIL'} | {r.get('executed', '')} | {detail} |")
    return 0


def main(argv=None) -> int:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)
    run = sub.add_parser("run")
    run.add_argument("--anneal", required=True, help="anneal binary; its sibling wrapper is the 'sibling' wrapper")
    run.add_argument("--wrapper", help="explicit wrapper for checks other than 'wrapper'")
    run.add_argument("--root", default=default_root(), help="non-Nix Rust sysroot (default: rustup 1.99.1 on macOS)")
    run.add_argument("--check", action="append", choices=ALL_CHECKS)
    run.add_argument("--fresh-version", default="1.99.1")
    run.add_argument("--scratch", required=True)
    run.add_argument("--out", required=True)
    run.add_argument("--keep", action="store_true")
    run.set_defaults(func=cmd_run)
    report = sub.add_parser("report")
    report.add_argument("jsonl")
    report.set_defaults(func=cmd_report)
    args = p.parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
