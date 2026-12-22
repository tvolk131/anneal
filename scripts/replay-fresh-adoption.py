"""Replay two pinned upstream adoptions and require real test failures on edits.

Use Python 3.12+ inside nix develop. --fetch permits downloading missing
source archives. Anneal may fetch hash-pinned dependencies on the first run.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
import time
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
FIXTURES = ROOT / "scripts/fixtures/fresh-adoption"
PINS = {
    "aho": ("BurntSushi/aho-corasick", "1.1.3",
            "2399a9c361761c59d00cc6e361ec708546d77cbd7a9a5cc723a22cccecc2704b"),
    "click": ("pallets/click", "8.1.8",
              "33b16b4899d3deda7be154c0be415d898511abf928c988972cd97c4d90444a18"),
}
# The errors preserve types and syntax. A compile-only check cannot catch them.
EDITS = {
    "aho": ("src/ahocorasick.rs", "self.aut\n            .try_find(&input.into().earliest(true))",
            "!self.aut\n            .try_find(&input.into().earliest(true))"),
    "click": ("src/click/utils.py", "help = help[:paragraph_end]", "help = help[paragraph_end:]"),
}


def prepare(key, tmp, args, env):
    repo, version, digest = PINS[key]
    name = repo.split("/")[1]
    archive = args.cache / key / f"{name}-{version}.tar.gz"
    if not archive.exists() and args.fetch:
        url = f"https://github.com/{repo}/archive/refs/tags/{version}.tar.gz"
        with urllib.request.urlopen(url, timeout=90) as response:
            data = response.read(16 << 20)
        if hashlib.sha256(data).hexdigest() != digest:
            raise ValueError(f"{key} unexpected archive bytes")
        archive.parent.mkdir(parents=True, exist_ok=True)
        archive.write_bytes(data)
    if hashlib.sha256(archive.read_bytes()).hexdigest() != digest:
        raise ValueError(f"{key} source archive digest mismatch")
    with tarfile.open(archive) as tar:
        tar.extractall(tmp, filter="data")
    project = tmp / f"{name}-{version}"

    def git(*cmd):
        subprocess.run(["git", *cmd], cwd=project, env=env, check=True)

    git("init", "-q")
    git("apply", str(FIXTURES / f"{key}.patch"))
    if key == "aho":
        # Extend the original adoption with the three partial configurations
        # that cannot use doctests requiring the default features.
        with (project / "BUILD.anneal").open("a") as build:
            for label, features in [("minimal", []), ("std", ["std"]), ("perf", ["perf-literal"])]:
                build.write(f'\ncargo_workspace(name="{label}", no_default_features=True, '
                            f'features={features!r}, doctests=False, exclude=["benchmarks"])\n')
    git("add", "-A")
    git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
        "commit", "-qm", "Adopt pinned upstream fixture")
    return project


def verify(key, phase, binary, project, env):
    cmd = [binary, "verify", "--json", "--explain"]
    if phase == "clean":
        cmd.append("--full")
    start = time.monotonic()
    proc = subprocess.run(cmd, cwd=project, env=env, capture_output=True, text=True, timeout=600)
    elapsed = round((time.monotonic() - start) * 1000)
    result = json.loads(proc.stdout)
    broken = phase == "fault"
    if (proc.returncode != int(broken) or result.get("ok") != (not broken)
            or not result.get("complete") or result.get("native_checks")
            or result["mode"] != ("full" if phase == "clean" else "affected")):
        raise RuntimeError(f"{key} {phase} unexpected verdict: {proc.stderr[-400:]} {proc.stdout[-1200:]}")
    cases = {r["action"]: r["cases"] for r in result["actions"] if r["cases"]}
    failures = [r for r in result["actions"] if r["code"] != "ok"]
    if any(r["code"] != "test_failed" or not r["cases"]["failed"] for r in failures):
        raise RuntimeError(f"{key} {phase} unrelated failure")
    if key == "aho":
        units = [c for a, c in cases.items() if a.endswith(" unit")]
        docs = [c for a, c in cases.items() if a.endswith(" doc")]
        if (sorted(c["total"] for c in units) != [130, 130, 150, 150, 150]
                or [c["total"] for c in docs] != [107, 107]
                or (broken and not all(c["failed"] for c in docs + units))):
            raise RuntimeError(f"{key} {phase} unexpected Rust cases: {cases}")
    else:
        pytest = cases["command_test //:pytest"]
        if pytest["total"] != 650 or bool(pytest["failed"]) != broken:
            raise RuntimeError(f"{key} {phase} unexpected pytest cases: {cases}")
    print(json.dumps(dict(project=key, phase=phase, mode=result["mode"], ok=result["ok"],
                          wall_ms=elapsed, cases=cases, summary=result["summary"])), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--anneal", type=Path, default=ROOT / "target/release/anneal")
    parser.add_argument("--cache", type=Path, default=ROOT / "target/fresh-adoption")
    parser.add_argument("--fetch", action="store_true")
    parser.add_argument("--project", choices=PINS)
    args = parser.parse_args()
    env = {k: v for k, v in os.environ.items() if not k.startswith(("ANNEAL_", "GIT_"))}
    env.update(ANNEAL_TOOLCHAIN_MANIFEST=os.environ["ANNEAL_TOOLCHAIN_MANIFEST"],
               ANNEAL_STORE_DIR="local", GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
    for key in [args.project] if args.project else PINS:
        with tempfile.TemporaryDirectory() as tmp:
            project = prepare(key, Path(tmp), args, env)
            path, before, after = EDITS[key]
            source = project / path
            text = source.read_text()
            if text.count(before) != 1:
                raise ValueError(f"expected one edit site in {path}")
            for phase, content in [("clean", text), ("fault", text.replace(before, after)),
                                   ("recovered", text + "\n")]:
                if phase != "clean":
                    source.write_text(content)
                verify(key, phase, args.anneal.resolve(), project, env)


if __name__ == "__main__":
    main()
