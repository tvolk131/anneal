"""Compile a Kotlin consumer against UniFFI and run the actual host calls.

In the repo's Nix development shell run
nix shell --inputs-from . nixpkgs#kotlin -c python3 -B scripts/contracts/kotlin.py
"""
import argparse
import hashlib
import json
from pathlib import Path
import platform
import runpy
import shutil
import subprocess
import tempfile
from urllib.request import urlopen

ROOT = Path(__file__).resolve().parents[2]
EXAMPLE = ROOT / "examples/contracts-mobile"
MOBILE = runpy.run_path(str(ROOT / "scripts/contracts-mobile/run.py"))
JNA = "https://repo.maven.apache.org/maven2/net/java/dev/jna/jna/5.14.0/jna-5.14.0.jar"
PIN = "34ed1e1f27fa896bca50dbc4e99cf3732967cec387a7a0d5e3486c09673fe8c6"


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def exercise(binary, tmp):
    ws = tmp / "wallet"
    shutil.copytree(EXAMPLE, ws, ignore=shutil.ignore_patterns(
        ".git", ".anneal", "target", "generated", "core_lib", "__pycache__"))
    jar = tmp / "jna.jar"
    with urlopen(JNA, timeout=45) as response:
        jar.write_bytes(response.read(3 * 1024 * 1024))
    if digest(jar) != PIN:
        raise ValueError("JNA 5.14.0 digest mismatch")
    client = ws / "android/src/main/kotlin/com/example/wallet/WalletClient.kt"
    src = ws / "core/src/lib.rs"
    original = src.read_text()
    edit = MOBILE["EDITS"]["breaking"]
    broken = MOBILE["apply_edit"](original, edit)
    rows = []
    for phase, source in [("clean", original), ("breaking", broken), ("recovery", original)]:
        src.write_text(source)
        subprocess.run([binary, "materialize", "//abi:abi"], cwd=ws, check=True, timeout=900)
        binding = ws / "abi/kotlin/uniffi/wallet_core/wallet_core.kt"
        lib = ws / "abi/core_lib"
        compiled = tmp / (phase + ".jar")
        result = subprocess.run(["kotlinc", "-cp", jar, client, binding,
                                 Path(__file__).with_name("WalletSmoke.kt"), "-d", compiled],
                                capture_output=True, text=True, timeout=240)
        if phase == "breaking":
            errors = [line for line in result.stderr.splitlines() if "error:" in line]
            if (result.returncode != 1 or not errors or
                    any("WalletClient.kt" not in e or "urgent" not in e for e in errors)):
                raise RuntimeError(f"expected only a missing urgent argument: {result.stderr}")
        else:
            if result.returncode:
                raise RuntimeError(result.stderr)
            result_jvm = subprocess.run(["kotlin", f"-J-Djna.library.path={lib}",
                                         "-cp", f"{compiled}:{jar}", "WalletSmokeKt"],
                                        capture_output=True, text=True, timeout=60)
            if result_jvm.returncode or result_jvm.stdout.strip() != "wallet-jvm-ok":
                raise RuntimeError(result_jvm.stdout + result_jvm.stderr)
        rows.append(dict(phase=phase, kotlin_sha256=digest(binding),
                         compile_exit=result.returncode,
                         jvm="passed" if result.returncode == 0 else "blocked_missing_urgent"))
        print(phase, rows[-1]["jvm"], flush=True)
    hashes = [r["kotlin_sha256"] for r in rows]
    if hashes[0] != hashes[2] or hashes[0] == hashes[1]:
        raise ValueError("Kotlin output did not change and recover")
    return dict(host=f"{platform.system()}-{platform.machine()}", jna_sha256=PIN, phases=rows)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--anneal", type=Path, default=ROOT / "target/debug/anneal")
    parser.add_argument("--out", type=Path)
    args = parser.parse_args()
    if not all(shutil.which(t) for t in ("kotlinc", "kotlin")):
        parser.error("Kotlin compiler and runtime required. See --help.")
    base = ROOT / "target/contracts/kotlin"
    base.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=base) as tmp:
        report = exercise(args.anneal.resolve(), Path(tmp))
    text = json.dumps(report, sort_keys=True, indent=2)
    if args.out:
        args.out.write_text(text + "\n")
    else:
        print(text)


if __name__ == "__main__":
    main()
