"""Opt-in lifecycle runner for examples/contracts-mobile (Rust UniFFI -> Swift/Kotlin).

Copies examples/contracts-mobile into a disposable Git checkout under
target/contracts/mobile (<= 1.3 GiB, cleaned up automatically on exit) and runs:

  clean      verify --full, setup, setup --check, plus host swiftc compile/run
  cutoff     doc-comment edit in core/src/lib.rs: core & uniffi-bindgen emit
             byte-identical Swift/Kotlin bindings; downstream //ios:ios,
             //android:android, and binding tar_pkg targets hit Anneal cache
  positive   compatible addition of estimate_fee_bps in core/src/lib.rs:
             bindings regenerate with new symbol, all managed tests pass,
             setup --check reports STALE, setup updates bindings, host swiftc passes
  breaking   incompatible required `urgent: bool` param on quote_transfer:
             core, bindings, and //abi:abi pass while //ios:ios, //android:android,
             and real host swiftc fail
  recovery   restored core/src/lib.rs (+ trailing newline): affected verify passes,
             setup restores clean binding bytes, host swiftc passes again

Run inside `nix develop`:
  nix develop --command python3 scripts/contracts-mobile/run.py \
      --anneal target/debug/anneal \
      --out docs/benchmarks/contracts-mobile.jsonl

Offline replay (no Anneal binary or Swift toolchain required):
  python3 scripts/contracts-mobile/run.py --replay docs/benchmarks/contracts-mobile.jsonl
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[2]
EXAMPLE_DIR = ROOT / "examples/contracts-mobile"
SCRATCH = ROOT / "target/contracts/mobile"
SCRATCH_LIMIT = int(1.3 * (1 << 30))  # 1.3 GiB hard cap
PHASES = ["clean", "cutoff", "positive", "breaking", "recovery"]
HIT = {"local", "remote"}

SWIFT_FILE = "ios/generated/wallet_core.swift"
HEADER_FILE = "ios/generated/wallet_coreFFI.h"
MODULEMAP_FILE = "ios/generated/wallet_coreFFI.modulemap"
KOTLIN_FILE = "android/generated/uniffi/wallet_core/wallet_core.kt"
MATERIALIZED_FILES = {
    "swift": SWIFT_FILE,
    "header": HEADER_FILE,
    "modulemap": MODULEMAP_FILE,
    "kotlin": KOTLIN_FILE,
}

SWIFT_POSITIVE_MARKER = "public func estimateFeeBps("
KOTLIN_POSITIVE_MARKER = "fun `estimateFeeBps`("

EDITS = {
    "cutoff": (
        "core/src/lib.rs",
        "//! Shared Rust mobile wallet core exported to Swift and Kotlin via UniFFI.\n",
        "//! Shared Rust mobile wallet core exported to Swift and Kotlin via UniFFI (reviewed).\n",
    ),
    "positive": (
        "core/src/lib.rs",
        "#[uniffi::export]\npub fn core_api_version() -> u32 {\n    1\n}\n",
        "#[uniffi::export]\npub fn core_api_version() -> u32 {\n    1\n}\n\n"
        "#[uniffi::export]\npub fn estimate_fee_bps(currency: String) -> Result<u32, WalletError> {\n"
        "    fee_bps_for_currency(&currency.to_ascii_uppercase())\n}\n",
    ),
    "breaking": (
        "core/src/lib.rs",
        "#[uniffi::export]\npub fn quote_transfer(\n    amount_cents: u64,\n"
        "    available_cents: u64,\n    currency: String,\n) -> Result<TransferQuote, WalletError> {\n"
        "    quote_transfer_impl(amount_cents, available_cents, currency, false)\n}\n",
        "#[uniffi::export]\npub fn quote_transfer(\n    amount_cents: u64,\n"
        "    available_cents: u64,\n    currency: String,\n    urgent: bool,\n"
        ") -> Result<TransferQuote, WalletError> {\n"
        "    quote_transfer_impl(amount_cents, available_cents, currency, urgent)\n}\n",
    ),
}

UNEXECUTED_DEVICE_TARGETS = [
    {
        "target": "ios-device-arm64",
        "rust_triple": "aarch64-apple-ios",
        "status": "not_executed",
        "reason": "Xcode iphoneos SDK, aarch64-apple-ios rustup target, and physical iOS device unavailable on host",
    },
    {
        "target": "ios-simulator-arm64",
        "rust_triple": "aarch64-apple-ios-sim",
        "status": "not_executed",
        "reason": "Xcode iphonesimulator SDK, CoreSimulator, and xcodebuild -create-xcframework unavailable on host",
    },
    {
        "target": "kotlin-jvm-host",
        "rust_triple": "aarch64-apple-darwin",
        "status": "not_executed",
        "reason": "kotlinc, JDK runtime, and JNA runtime JAR unavailable on host",
    },
    {
        "target": "android-device-arm64-v8a",
        "rust_triple": "aarch64-linux-android",
        "status": "not_executed",
        "reason": "Android NDK, Android SDK, Gradle, and emulator/ADB device unavailable on host",
    },
]


def apply_edit(text: str, edit: tuple[str, str, str]) -> str:
    _, before, after = edit
    if text.count(before) != 1:
        raise ValueError(f"expected exactly one edit site for {before!r}")
    return text.replace(before, after, 1)


def sanitize_text(text: str) -> str:
    """Redact local filesystem paths, Nix store hashes, and host usernames."""
    text = text.replace(str(ROOT), "<repo>")
    text = re.sub(r"/Users/[^/\s'\"]+", "<home>", text)
    text = re.sub(r"/home/[^/\s'\"]+", "<home>", text)
    text = re.sub(r"/nix/store/[a-z0-9]+-", "<nix>/", text)
    text = re.sub(r"/private/var/folders/[^\s'\"]+", "<tmp>", text)
    text = re.sub(r"target/contracts/mobile/[^\s'\"]+", "<scratch>", text)
    return text


def sha256_file(path: Path) -> str | None:
    return hashlib.sha256(path.read_bytes()).hexdigest() if path.is_file() else None


def label_of(action: str) -> str | None:
    return next((w for w in action.split() if w.startswith("//")), None)


def summarize_verify(result: dict) -> dict:
    # Omit noisy cargo_workspace fetch/unpack entries from recorded per-action list
    # while preserving exact aggregate summary counts and all build/check/genrule/test/pkg actions.
    kept = []
    for a in result["actions"]:
        if a["action"].startswith(("cargo_workspace fetch ", "cargo_workspace unpack ")):
            continue
        kept.append(
            dict(
                action=a["action"],
                cache=a["cache"],
                code=a["code"],
                cases=a.get("cases"),
            )
        )
    return dict(
        ok=result["ok"],
        mode=result["mode"],
        complete=result["complete"],
        summary=result["summary"],
        actions=kept,
    )


def action_by_label(actions: list[dict], label: str, prefix: str | None = None) -> list[dict]:
    out = []
    for a in actions:
        if label_of(a["action"]) != label:
            continue
        if prefix and not a["action"].startswith(prefix):
            continue
        out.append(a)
    return out


def check_phase(record: dict) -> None:
    """Validate every invariant for a recorded lifecycle phase."""
    phase = record["phase"]
    v = record["verify"]
    acts = v["actions"]
    problems: list[str] = []

    if phase not in PHASES:
        problems.append(f"unknown phase {phase!r}")
    if v["mode"] != ("full" if phase == "clean" else "affected"):
        problems.append(f"unexpected mode {v['mode']!r}")
    if not v["complete"]:
        problems.append("incomplete verification")

    core_build = action_by_label(acts, "//core:core", "cargo_workspace build ")
    core_tests = [a for a in action_by_label(acts, "//core:core") if a["cases"] and a["cases"]["total"] > 0]
    swift_gen = action_by_label(acts, "//bindings:swift", "genrule ")
    kotlin_gen = action_by_label(acts, "//bindings:kotlin", "genrule ")
    abi_test = action_by_label(acts, "//abi:abi", "command_test ")
    ios_test = action_by_label(acts, "//ios:ios", "command_test ")
    android_test = action_by_label(acts, "//android:android", "command_test ")
    ios_pkg = action_by_label(acts, "//packaging:ios_bindings_bundle", "tar_pkg ")
    android_pkg = action_by_label(acts, "//packaging:android_bindings_bundle", "tar_pkg ")

    for name, group in [
        ("core_build", core_build),
        ("swift_gen", swift_gen),
        ("kotlin_gen", kotlin_gen),
        ("abi_test", abi_test),
        ("ios_test", ios_test),
        ("android_test", android_test),
    ]:
        if not group:
            problems.append(f"missing {name} action")

    if phase == "breaking":
        failed = [a for a in acts if a["code"] != "ok"]
        if v["ok"] or record["verify_exit"] != 1 or not failed:
            problems.append("breaking edit was not rejected")
        failed_labels = {label_of(a["action"]) for a in failed}
        if failed_labels != {"//ios:ios", "//android:android"}:
            problems.append(f"expected only //ios:ios and //android:android to fail, got {sorted(failed_labels)}")
        for upstream in core_build + core_tests + swift_gen + kotlin_gen + abi_test:
            if upstream["code"] != "ok":
                problems.append(f"upstream {upstream['action']} failed on breaking edit")
        if any(a["cache"] in HIT for a in swift_gen + kotlin_gen):
            problems.append("binding generators reused stale cache on breaking edit")
        if record["check_before"] != 1 or not record["stale_reported"]:
            problems.append("setup --check did not report STALE on breaking edit")
    else:
        if not v["ok"] or record["verify_exit"] != 0 or any(a["code"] != "ok" for a in acts):
            problems.append("verification failed")
        if [(a["cases"]["total"], a["cases"]["failed"]) for a in core_tests] != [(4, 0)]:
            problems.append(f"core unit cases unexpected: {[a['cases'] for a in core_tests]}")
        if [(a["cases"]["total"], a["cases"]["failed"]) for a in abi_test] != [(5, 0)]:
            problems.append(f"abi cases unexpected: {[a['cases'] for a in abi_test]}")
        if [(a["cases"]["total"], a["cases"]["failed"]) for a in ios_test] != [(4, 0)]:
            problems.append(f"ios cases unexpected: {[a['cases'] for a in ios_test]}")
        if [(a["cases"]["total"], a["cases"]["failed"]) for a in android_test] != [(4, 0)]:
            problems.append(f"android cases unexpected: {[a['cases'] for a in android_test]}")

    if phase == "cutoff":
        if any(a["cache"] in HIT for a in core_build):
            problems.append("core build did not re-run on cutoff edit")
        # Downstream binding-only consumers must hit Anneal's early-cutoff cache!
        for name, group in [
            ("ios_test", ios_test),
            ("android_test", android_test),
            ("ios_pkg", ios_pkg),
            ("android_pkg", android_pkg),
        ]:
            if group and not all(a["cache"] in HIT for a in group):
                problems.append(f"{name} did not hit early-cutoff cache")
        if record["check_before"] != 0:
            problems.append("cutoff caused materialized bindings to report stale")
        if record["binding_shas"] != record["clean_binding_shas"]:
            problems.append("cutoff changed materialized binding bytes")

    if phase == "positive":
        if any(a["cache"] in HIT for a in swift_gen + kotlin_gen):
            problems.append("binding generators hit cache on compatible API addition")
        if record["check_before"] != 1 or not record["stale_reported"]:
            problems.append("setup --check did not report STALE before setup")
        if record.get("setup_exit") != 0 or record.get("check_after") != 0:
            problems.append("setup did not regenerate bindings cleanly")
        if not record.get("swift_marker_present") or not record.get("kotlin_marker_present"):
            problems.append("regenerated Swift or Kotlin bindings lack estimateFeeBps")
        if record["binding_shas"]["swift"] == record["clean_binding_shas"]["swift"]:
            problems.append("Swift binding bytes unchanged on positive edit")
        if record["binding_shas"]["kotlin"] == record["clean_binding_shas"]["kotlin"]:
            problems.append("Kotlin binding bytes unchanged on positive edit")

    if phase == "recovery":
        if record.get("setup_exit") != 0 or record.get("check_after") != 0:
            problems.append("setup did not recover cleanly")
        if record["binding_shas"] != record["clean_binding_shas"]:
            problems.append("recovered binding bytes differ from clean")

    host_swift = record.get("host_swift")
    if host_swift and host_swift.get("executed"):
        if phase == "breaking":
            if host_swift.get("compile_exit", 0) == 0:
                problems.append("host swiftc unexpectedly accepted breaking edit")
            if "urgent" not in (host_swift.get("compiler_error_snippet") or ""):
                problems.append("host swiftc error did not cite missing 'urgent' parameter")
        else:
            if host_swift.get("compile_exit") != 0 or host_swift.get("run_exit") != 0:
                problems.append(f"host swiftc compile/run failed in {phase}")
            rt = host_swift.get("runtime_output") or {}
            if not (rt.get("ok") is True and rt.get("api_version") == 1 and rt.get("errors_verified") == 3):
                problems.append(f"unexpected Swift host runtime output: {rt}")

    if problems:
        raise AssertionError(f"contracts-mobile {phase}: {'; '.join(problems)}")


def clean_host_env() -> dict[str, str]:
    """Minimal macOS/host env stripping Nix DEVELOPER_DIR/SDKROOT/NIX_* wrappers."""
    env = {"PATH": "/usr/bin:/bin:/usr/sbin:/sbin"}
    for key in ("HOME", "TMPDIR", "USER", "LANG"):
        if key in os.environ:
            env[key] = os.environ[key]
    return env


def probe_host_toolchains() -> dict:
    host_env = clean_host_env()

    def cmd_ver(argv: list[str]) -> str | None:
        if not Path(argv[0]).exists() and not shutil.which(argv[0], path=host_env["PATH"]):
            return None
        try:
            proc = subprocess.run(argv, env=host_env, capture_output=True, text=True, timeout=15)
            out = (proc.stdout + proc.stderr).strip().splitlines()
            return sanitize_text(out[0]) if proc.returncode == 0 and out else None
        except Exception:
            return None

    def sdk_present(sdk: str) -> bool:
        xcrun = "/usr/bin/xcrun" if Path("/usr/bin/xcrun").exists() else shutil.which("xcrun", path=host_env["PATH"])
        if not xcrun:
            return False
        proc = subprocess.run([xcrun, "--sdk", sdk, "--show-sdk-path"], env=host_env, capture_output=True, text=True)
        return proc.returncode == 0

    return {
        "os": platform.system().lower(),
        "arch": platform.machine(),
        "swiftc": cmd_ver(["/usr/bin/swiftc", "--version"]) if Path("/usr/bin/swiftc").exists() else cmd_ver(["swiftc", "--version"]),
        "macos_sdk_present": sdk_present("macosx"),
        "iphoneos_sdk_present": sdk_present("iphoneos"),
        "iphonesimulator_sdk_present": sdk_present("iphonesimulator"),
        "kotlinc_present": shutil.which("kotlinc") is not None,
        "java_runtime_present": cmd_ver(["java", "-version"]) is not None,
    }


def run_host_swift_check(work: Path, scratch_bin_dir: Path, phase: str) -> dict:
    """Compile and execute WalletApp/main.swift on the macOS host against libwallet_core.dylib."""
    host_env = clean_host_env()
    swiftc = "/usr/bin/swiftc" if Path("/usr/bin/swiftc").exists() else shutil.which("swiftc", path=host_env["PATH"])
    if platform.system() != "Darwin" or not swiftc:
        return {"executed": False, "reason": "macOS host swiftc unavailable"}

    lib_dir = work / "packaging/core_lib"
    gen_dir = work / "ios/generated"
    out_bin = scratch_bin_dir / f"wallet_swift_host_{phase}"

    compile_cmd = [
        swiftc,
        "-target",
        "arm64-apple-macosx14.0",
        str(work / "ios/Sources/WalletApp/main.swift"),
        str(gen_dir / "wallet_core.swift"),
        "-I",
        str(gen_dir),
        "-Xcc",
        f"-fmodule-map-file={gen_dir / 'wallet_coreFFI.modulemap'}",
        "-L",
        str(lib_dir),
        "-lwallet_core",
        "-Xlinker",
        "-rpath",
        "-Xlinker",
        str(lib_dir),
        "-o",
        str(out_bin),
    ]
    start = time.monotonic()
    cproc = subprocess.run(compile_cmd, env=host_env, capture_output=True, text=True, timeout=120)
    compile_ms = round((time.monotonic() - start) * 1000)

    result: dict = {
        "executed": True,
        "scope": "host_only_macos_arm64",
        "compile_exit": cproc.returncode,
        "compile_ms": compile_ms,
        "run_exit": None,
        "run_ms": None,
        "runtime_output": None,
        "compiler_error_snippet": None,
    }
    if cproc.returncode != 0:
        err_lines = [line for line in (cproc.stderr + cproc.stdout).splitlines() if "error:" in line]
        snippet = "\n".join(err_lines[:4]) if err_lines else (cproc.stderr + cproc.stdout)[-400:]
        result["compiler_error_snippet"] = sanitize_text(snippet)
        return result

    rstart = time.monotonic()
    rproc = subprocess.run([str(out_bin)], env=host_env, capture_output=True, text=True, timeout=30)
    result["run_ms"] = round((time.monotonic() - rstart) * 1000)
    result["run_exit"] = rproc.returncode
    if rproc.returncode == 0:
        try:
            result["runtime_output"] = json.loads(rproc.stdout.strip())
        except json.JSONDecodeError:
            result["runtime_output"] = {"raw": sanitize_text(rproc.stdout.strip()[:200])}
    else:
        result["compiler_error_snippet"] = sanitize_text((rproc.stderr + rproc.stdout)[-400:])
    out_bin.unlink(missing_ok=True)
    return result


class Runner:
    def __init__(self, binary: Path, workdir: Path, env: dict[str, str]):
        self.binary, self.workdir, self.env = binary, workdir, env

    def run(self, *args: str, timeout: int = 900) -> tuple[subprocess.CompletedProcess, int]:
        start = time.monotonic()
        proc = subprocess.run(
            [str(self.binary), *args],
            cwd=self.workdir,
            env=self.env,
            capture_output=True,
            text=True,
            timeout=timeout,
        )
        return proc, round((time.monotonic() - start) * 1000)

    def git(self, *args: str) -> None:
        subprocess.run(
            ["git", *args],
            cwd=self.workdir,
            env=self.env,
            check=True,
            capture_output=True,
        )


def scratch_bytes(path: Path) -> int:
    return sum(p.stat().st_size for p in path.rglob("*") if p.is_file() and not p.is_symlink())


def run_suite(binary: Path, env: dict[str, str], out, scratch: Path, enable_host_swift: bool) -> list[dict]:
    work = scratch / "contracts-mobile"
    bin_dir = scratch / "host-bins"
    bin_dir.mkdir(parents=True, exist_ok=True)
    shutil.copytree(
        EXAMPLE_DIR,
        work,
        ignore=shutil.ignore_patterns(".anneal", ".git", "target", "generated", "core_lib", "swift", "__pycache__"),
    )
    r = Runner(binary, work, env)
    r.git("init", "-q")
    r.git("add", "-A")
    r.git("-c", "user.name=Contracts", "-c", "user.email=contracts@example.invalid", "commit", "-qm", "Adopt contracts-mobile")

    host_env = probe_host_toolchains()
    clean_binding_shas: dict[str, str | None] = {}
    records: list[dict] = []

    for phase in PHASES:
        edit = EDITS.get(phase)
        if edit:
            src = work / edit[0]
            src.write_text(apply_edit(src.read_text(), edit))
        elif phase == "recovery":
            src = work / EDITS["cutoff"][0]
            src.write_text(src.read_text() + "\n")

        args = ["verify", "--json", "--explain"] + (["--full"] if phase == "clean" else [])
        proc, wall = r.run(*args)
        try:
            result = json.loads(proc.stdout)
        except json.JSONDecodeError as exc:
            raise RuntimeError(f"contracts-mobile {phase}: invalid JSON: {sanitize_text(proc.stderr[-800:])}") from exc

        check_before, _ = r.run("setup", "--check")
        record: dict = dict(
            schema_version=1,
            example="contracts-mobile",
            phase=phase,
            uniffi_version="0.32.1",
            languages=["rust", "swift", "kotlin"],
            execution_boundary=dict(
                managed_hermetic=[
                    "//core:core",
                    "//bindgen:bindgen",
                    "//bindings:swift",
                    "//bindings:kotlin",
                    "//abi:abi",
                    "//ios:ios",
                    "//android:android",
                    "//packaging:ios_bindings_bundle",
                    "//packaging:android_bindings_bundle",
                    "//packaging:host_xcframework_staging",
                ],
                host_only=["macos_arm64_swiftc_compile_and_ffi_run"] if enable_host_swift else [],
                unexecuted_device_targets=UNEXECUTED_DEVICE_TARGETS,
            ),
            host_probe=host_env,
            edit=None if not edit else dict(path=edit[0], summary=phase),
            verify_exit=proc.returncode,
            wall_ms=wall,
            verify=summarize_verify(result),
            check_before=check_before.returncode,
            stale_reported="STALE" in (check_before.stdout + check_before.stderr),
        )

        if phase in {"clean", "positive", "recovery"}:
            setup, _ = r.run("setup")
            after, _ = r.run("setup", "--check")
            record.update(setup_exit=setup.returncode, check_after=after.returncode)
        elif phase == "breaking" and enable_host_swift:
            # Materialize the breaking bindings strictly for native swiftc parity check
            # AFTER recording check_before (STALE).
            r.run("setup")

        if enable_host_swift:
            mat, _ = r.run("materialize", "//packaging:host_xcframework_staging")
            if mat.returncode != 0:
                raise RuntimeError(f"materialize failed in {phase}: {sanitize_text(mat.stderr[-400:])}")
            record["host_swift"] = run_host_swift_check(work, bin_dir, phase)
        else:
            record["host_swift"] = {"executed": False, "reason": "disabled by --no-host-swift"}

        binding_shas = {k: sha256_file(work / rel) for k, rel in MATERIALIZED_FILES.items()}
        if phase == "clean":
            clean_binding_shas = dict(binding_shas)
            if record.get("check_after") != 0 or any(v is None for v in clean_binding_shas.values()):
                raise AssertionError(f"clean setup missing materialized bindings: {clean_binding_shas}")

        swift_text = (work / SWIFT_FILE).read_text() if (work / SWIFT_FILE).is_file() else ""
        kotlin_text = (work / KOTLIN_FILE).read_text() if (work / KOTLIN_FILE).is_file() else ""
        record.update(
            binding_shas=binding_shas,
            clean_binding_shas=clean_binding_shas,
            swift_marker_present=SWIFT_POSITIVE_MARKER in swift_text,
            kotlin_marker_present=KOTLIN_POSITIVE_MARKER in kotlin_text,
        )

        if phase in {"cutoff", "positive", "breaking"}:
            r.git("checkout", "--", ".")

        check_phase(record)
        line = json.dumps(record, sort_keys=True)
        print(line, file=out, flush=True)
        records.append(record)
        swift_note = ""
        if record["host_swift"].get("executed"):
            hs = record["host_swift"]
            swift_note = f" swiftc={hs['compile_exit']}/run={hs['run_exit']}"
        print(
            f"contracts-mobile {phase:9} verify={proc.returncode} {wall:6}ms "
            f"exec={result['summary']['executed']} hits={result['summary']['local_hits']}{swift_note}",
            file=sys.stderr,
            flush=True,
        )

        size = scratch_bytes(scratch)
        if size > SCRATCH_LIMIT:
            raise RuntimeError(f"scratch exceeded 1.3 GiB cap: {size} > {SCRATCH_LIMIT}")

    print(f"peak scratch bytes: {scratch_bytes(scratch)}", file=sys.stderr, flush=True)
    return records


def replay(path: Path) -> None:
    records = [json.loads(line) for line in path.read_text().splitlines() if line.strip()]
    seen = [r["phase"] for r in records]
    for record in records:
        check_phase(record)
    if seen != PHASES:
        raise AssertionError(f"expected phases {PHASES}, got {seen}")
    print(f"replayed {len(records)} contracts-mobile phase records cleanly")


def main() -> None:
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("--anneal", type=Path, default=ROOT / "target/debug/anneal")
    parser.add_argument("--out", type=Path, help="write JSONL evidence here instead of stdout")
    parser.add_argument("--replay", type=Path, help="re-validate recorded JSONL offline without running Anneal")
    parser.add_argument("--no-host-swift", action="store_true", help="skip macOS host swiftc compile/run parity check")
    args = parser.parse_args()

    if args.replay:
        return replay(args.replay)

    if "ANNEAL_TOOLCHAIN_MANIFEST" not in os.environ:
        sys.exit("run inside `nix develop --command python3 scripts/contracts-mobile/run.py ...`")

    binary = args.anneal.resolve()
    if not binary.is_file():
        sys.exit(f"anneal binary not found: {binary}")

    env = {k: v for k, v in os.environ.items() if not k.startswith(("ANNEAL_", "GIT_"))}
    env.update(
        ANNEAL_TOOLCHAIN_MANIFEST=os.environ["ANNEAL_TOOLCHAIN_MANIFEST"],
        ANNEAL_STORE_DIR="local",
        GIT_CONFIG_GLOBAL=os.devnull,
        GIT_CONFIG_NOSYSTEM="1",
    )

    SCRATCH.mkdir(parents=True, exist_ok=True)
    out = args.out.open("w") if args.out else sys.stdout
    try:
        with tempfile.TemporaryDirectory(dir=SCRATCH) as tmp:
            run_suite(binary, env, out, Path(tmp), enable_host_swift=not args.no_host_swift)
    finally:
        if args.out:
            out.close()
        # Clean up empty scratch parent directory when no other scratch files remain.
        try:
            SCRATCH.rmdir()
        except OSError:
            pass


if __name__ == "__main__":
    main()
