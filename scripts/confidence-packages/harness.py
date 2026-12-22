"""Compare Anneal's pnpm, npm and uv rules with the native package managers.

Each case is a small project generated under the work directory. The harness
locks it with the native tool, installs and tests it natively, and records a
fingerprint of the resolved dependencies. It then copies the project without
`node_modules` or `.venv`, and runs `anneal test` on it. In the anneal sandbox
the test recomputes the fingerprint and fails if it differs from native.
Cases for unsupported input expect Anneal to refuse with a given message.

Run through run.sh, which supplies the dev profile toolchains and isolates
every package manager cache under the work directory.
"""

import argparse
import hashlib
import json
import os
import platform
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
TIMEOUT = 900

PNPM_BUILD = 'pnpm_workspace(\n    name = "app",\n    scripts = {"test": {"kind": "test"}},{extra}\n)\n'
NPM_BUILD = 'npm_workspace(\n    name = "app",\n    scripts = {"test": {"kind": "test"}},\n)\n'
UV_BUILD = (
    'python_workspace(\n    name = "app",\n    srcs = ["fingerprint.py", "expected.json"],\n'
    '    test = ["fingerprint.py", "check"{scripts}],\n)\n'
)

IS_NUMBER = {"is-number": "7.0.0"}
IS_NUMBER_PATCH = """\
diff --git a/index.js b/index.js
--- a/index.js
+++ b/index.js
@@ -16,3 +16,4 @@ module.exports = function(num) {
   }
   return false;
 };
+module.exports.patched = true;
"""
BUILDER_PKG = {
    "name": "builder",
    "version": "1.0.0",
    "main": "index.js",
    "scripts": {"install": "node -e \"require('fs').writeFileSync('built.txt','x')\""},
}


def package_json(name, deps=None, test="node fingerprint.cjs check", **extra):
    doc = {"name": name, "version": "1.0.0", "private": True}
    if deps:
        doc["dependencies"] = deps
    doc["scripts"] = {"test": test}
    doc.update(extra)
    return json.dumps(doc, indent=1) + "\n"


def pyproject(name, deps):
    listed = ", ".join(f'"{d}"' for d in deps)
    return (
        f'[project]\nname = "{name}"\nversion = "0.1.0"\nrequires-python = ">=3.11"\n'
        f"dependencies = [{listed}]\n"
    )


def builder_tarball(work, install_script=True):
    """`npm pack` a local package, with or without an install script."""
    kind = "build" if install_script else "plain"
    out = work / f"_builder-{kind}" / "builder-1.0.0.tgz"
    if not out.exists():
        src = out.parent / "src"
        src.mkdir(parents=True, exist_ok=True)
        manifest = dict(BUILDER_PKG)
        if not install_script:
            del manifest["scripts"]
        (src / "package.json").write_text(json.dumps(manifest) + "\n")
        (src / "index.js").write_text("module.exports = 'builder';\n")
        run(["npm", "pack", "--pack-destination", str(out.parent)], src, check=True)
    return out


# Each case: manager, files, and expectations. `native` is "test" (install,
# fingerprint and test natively), "install" (install only) or "skip".
# `anneal` is "pass" or ("fail", substring). `both` edits apply after locking
# to both copies; `anneal_only` edits apply to the anneal copy only.
def cases(work):
    return [
        dict(name="pnpm-basic", pm="pnpm", files={"package.json": package_json("basic", IS_NUMBER)}),
        dict(
            name="pnpm-patch",
            pm="pnpm",
            files={
                "package.json": package_json("patch", IS_NUMBER),
                "pnpm-workspace.yaml": "patchedDependencies:\n  is-number@7.0.0: patches/is-number@7.0.0.patch\n",
                "patches/is-number@7.0.0.patch": IS_NUMBER_PATCH,
            },
        ),
        dict(
            name="pnpm-pnpmfile",
            pm="pnpm",
            files={
                # The hook adds kind-of to is-number; the test requires it to resolve.
                "package.json": package_json(
                    "pnpmfile",
                    IS_NUMBER,
                    test="node fingerprint.cjs check && node -e \"require(require.resolve('kind-of', "
                    "{paths: [require('fs').realpathSync('node_modules/is-number')]}))\"",
                ),
                ".pnpmfile.cjs": "module.exports = { hooks: { readPackage(pkg) {\n"
                "  if (pkg.name === 'is-number') pkg.dependencies = { ...pkg.dependencies, 'kind-of': '6.0.3' };\n"
                "  return pkg;\n} } };\n",
            },
        ),
        dict(
            name="pnpm-local-tarball",
            pm="pnpm",
            prepare=lambda d: shutil.copy(builder_tarball(work, False), d / "vendor" / "builder-1.0.0.tgz"),
            files={
                "package.json": package_json(
                    "tarball", {"builder": "file:vendor/builder-1.0.0.tgz", **IS_NUMBER}
                ),
                "vendor/.keep": "",
            },
        ),
        dict(
            name="pnpm-build-denied",
            pm="pnpm",
            prepare=lambda d: shutil.copy(builder_tarball(work), d / "vendor" / "builder-1.0.0.tgz"),
            files={
                "package.json": package_json("denied", {"builder": "file:vendor/builder-1.0.0.tgz"}),
                "pnpm-workspace.yaml": "allowBuilds:\n  builder: false\n",
                "vendor/.keep": "",
            },
        ),
        dict(
            name="pnpm-build-unreviewed",
            pm="pnpm",
            prepare=lambda d: shutil.copy(builder_tarball(work), d / "vendor" / "builder-1.0.0.tgz"),
            files={
                "package.json": package_json(
                    "unreviewed", {"builder": "file:vendor/builder-1.0.0.tgz"}, test="true"
                ),
                "vendor/.keep": "",
            },
            native_expect="fail",
            note="native pnpm 11 fails with ERR_PNPM_IGNORED_BUILDS; Anneal installs "
            "without the build, as for allowBuilds false (the lockfile does not record "
            "which packages have install scripts)",
        ),
        dict(
            name="pnpm-build-approved",
            pm="pnpm",
            prepare=lambda d: shutil.copy(builder_tarball(work), d / "vendor" / "builder-1.0.0.tgz"),
            files={
                "package.json": package_json("approved", {"builder": "file:vendor/builder-1.0.0.tgz"}),
                "pnpm-workspace.yaml": "allowBuilds:\n  builder: true\n",
                "vendor/.keep": "",
            },
            anneal=("fail", "skip_dependency_builds"),
        ),
        dict(
            name="pnpm-hoisted",
            pm="pnpm",
            files={
                "package.json": package_json("hoisted", IS_NUMBER),
                "pnpm-workspace.yaml": "nodeLinker: hoisted\n",
            },
        ),
        dict(
            name="pnpm-workspace",
            pm="pnpm",
            members=["packages/lib"],
            files={
                "package.json": package_json(
                    "root", {"lib": "workspace:*"}, test="node fingerprint.cjs check packages/lib"
                ),
                "pnpm-workspace.yaml": "packages:\n  - packages/*\n",
                "packages/lib/package.json": package_json("lib", IS_NUMBER, test="true"),
                "packages/lib/index.js": "module.exports = require('is-number');\n",
            },
        ),
        dict(
            name="pnpm-pnp",
            pm="pnpm",
            native="install",
            files={
                "package.json": package_json("pnp", IS_NUMBER),
                "pnpm-workspace.yaml": "nodeLinker: pnp\n",
            },
            anneal=("fail", "nodeLinker"),
        ),
        dict(
            name="pnpm-lockfile-v6",
            pm="pnpm",
            files={"package.json": package_json("lockv6", IS_NUMBER)},
            anneal_only={"pnpm-lock.yaml": lambda t: t.replace("lockfileVersion: '9.0'", "lockfileVersion: '6.0'")},
            anneal=("fail", "only version 9.0"),
        ),
        dict(
            name="pnpm-pin-mismatch",
            pm="pnpm",
            files={"package.json": package_json("pin", IS_NUMBER)},
            anneal_only={"package.json": lambda t: pin_package_manager(t, "pnpm@10.0.0")},
            anneal=("fail", "pins pnpm@10.0.0"),
        ),
        dict(
            name="pnpm-yarn-pin",
            pm="pnpm",
            native="test",
            native_expect="fail",
            files={"package.json": package_json("yarnpin", IS_NUMBER)},
            both={"package.json": lambda t: pin_package_manager(t, "yarn@4.5.0")},
            anneal=("fail", "packageManager yarn@4.5.0"),
        ),
        dict(name="npm-basic", pm="npm", files={"package.json": package_json("basic", IS_NUMBER)}),
        dict(
            name="npm-npmrc",
            pm="npm",
            files={
                "package.json": package_json("npmrc", IS_NUMBER),
                ".npmrc": "registry=https://registry.npmjs.org/\nlegacy-peer-deps=true\nfund=false\n",
            },
        ),
        dict(
            name="npm-literal-token",
            pm="npm",
            files={"package.json": package_json("token", IS_NUMBER)},
            anneal_only={".npmrc": lambda _: "//registry.npmjs.org/:_authToken=npm_FAKE_SECRET_123\n"},
            anneal=("fail", "literal `//registry.npmjs.org/:_authToken`"),
            forbid="npm_FAKE_SECRET_123",
        ),
        dict(
            name="npm-workspaces",
            pm="npm",
            native="install",
            files={
                "package.json": package_json("ws", None, workspaces=["packages/a"]),
                "packages/a/package.json": package_json("a", IS_NUMBER, test="true"),
            },
            anneal=("fail", "npm workspaces are unsupported"),
        ),
        dict(
            name="uv-basic",
            pm="uv",
            scripts=["pyflakes"],
            files={"pyproject.toml": pyproject("basic", ["six==1.17.0", "pyflakes==3.2.0"])},
        ),
        dict(
            name="uv-python-version",
            pm="uv",
            files={
                "pyproject.toml": pyproject("pyver", ["six==1.17.0"]),
                ".python-version": "{python_minor}\n",
            },
        ),
        dict(
            name="uv-python-version-mismatch",
            pm="uv",
            native_expect="fail",
            files={"pyproject.toml": pyproject("pymismatch", ["six==1.17.0"])},
            both={".python-version": lambda _: "3.10\n"},
            anneal=("fail", ".python-version requests 3.10"),
        ),
        dict(
            name="uv-required-version",
            pm="uv",
            native_expect="fail",
            files={"pyproject.toml": pyproject("reqver", ["six==1.17.0"])},
            both={"uv.toml": lambda _: 'required-version = ">=99"\n'},
            anneal=("fail", "Required uv version"),
        ),
    ]


def pin_package_manager(text, pin):
    doc = json.loads(text)
    doc["packageManager"] = pin
    return json.dumps(doc, indent=1) + "\n"


def run(argv, cwd, env=None, check=False, timeout=TIMEOUT):
    start = time.monotonic()
    try:
        proc = subprocess.run(
            argv, cwd=cwd, env=env, capture_output=True, text=True, timeout=timeout
        )
        code, output = proc.returncode, proc.stdout + proc.stderr
    except subprocess.TimeoutExpired as err:
        code, output = 124, f"timed out after {timeout}s\n{err.stdout or ''}{err.stderr or ''}"
    if check and code != 0:
        raise RuntimeError(f"{' '.join(argv)} failed in {cwd}:\n{output[-4000:]}")
    return code, output, round(time.monotonic() - start, 2)


def native_steps(case):
    pm, members = case["pm"], case.get("members", [])
    if pm == "pnpm":
        install = ["pnpm", "install", "--frozen-lockfile"]
        test = [["node", str(HERE / "fingerprint.cjs"), "write", *members], ["pnpm", "test"]]
    elif pm == "npm":
        install = ["npm", "ci", "--no-audit", "--no-fund"]
        test = [["node", str(HERE / "fingerprint.cjs"), "write", *members], ["npm", "test"]]
    else:
        scripts = case.get("scripts", [])
        install = ["uv", "sync", "--frozen"]
        run_py = ["uv", "run", "--frozen", "python"]
        test = [run_py + ["fingerprint.py", "write", *scripts], run_py + ["fingerprint.py", "check", *scripts]]
    return [install] + (test if case.get("native", "test") == "test" else [])


def lock_command(case):
    if "lock" in case:
        return case["lock"]
    return {
        "pnpm": ["pnpm", "install", "--lockfile-only"],
        "npm": ["npm", "install", "--package-lock-only", "--ignore-scripts", "--no-audit", "--no-fund"],
        "uv": ["uv", "lock"],
    }[case["pm"]]


def apply(edits, directory):
    for rel, edit in (edits or {}).items():
        path = directory / rel
        old = path.read_text() if path.exists() else ""
        path.write_text(edit(old))


def copy_project(src, dst):
    shutil.copytree(
        src, dst, ignore=shutil.ignore_patterns("node_modules", ".venv", ".anneal", ".pnp.*")
    )


def run_case(case, work, anneal, env, python_minor):
    base = work / case["name"]
    src = base / "src"
    for rel, text in case["files"].items():
        path = src / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text.replace("{python_minor}", python_minor))
    if case["pm"] != "uv":
        shutil.copy(HERE / "fingerprint.cjs", src / "fingerprint.cjs")
    else:
        shutil.copy(HERE / "fingerprint.py", src / "fingerprint.py")
    if "prepare" in case:
        case["prepare"](src)
    record = {"case": case["name"], "manager": case["pm"]}

    code, output, _ = run(lock_command(case), src, env)
    if code != 0:
        record.update(verdict="harness-error", detail=f"lock failed: {output[-600:]}")
        return record
    apply(case.get("both"), src)

    native_mode = case.get("native", "test")
    native_dir = base / "native"
    copy_project(src, native_dir)
    native = {"mode": native_mode, "seconds": 0.0}
    status = "skip"
    if native_mode != "skip":
        status = "pass"
        for argv in native_steps(case):
            code, output, secs = run(argv, native_dir, env)
            if code != 0 and case.get("native_expect", "pass") == "pass":
                # Retry once so a registry or pnpm hiccup is not blamed on Anneal.
                native.setdefault("retried", []).append(" ".join(argv))
                code, output, more = run(argv, native_dir, env)
                secs += more
            native["seconds"] = round(native["seconds"] + secs, 2)
            if code != 0:
                status = "fail"
                native.update(step=" ".join(argv), code=code, output=output[-1500:])
                break
    native["status"] = status
    record["native"] = native

    anneal_dir = base / "anneal"
    copy_project(native_dir, anneal_dir)
    # A refused case may never reach the native fingerprint step.
    if not (anneal_dir / "expected.json").exists():
        (anneal_dir / "expected.json").write_text("{}\n")
    apply(case.get("anneal_only"), anneal_dir)
    (anneal_dir / "anneal.toml").write_text("[toolchains]\n")
    if case["pm"] == "pnpm":
        extra = case.get("build_extra", "")
        build = PNPM_BUILD.replace("{extra}", extra)
    elif case["pm"] == "npm":
        build = NPM_BUILD
    else:
        scripts = "".join(f', "{s}"' for s in case.get("scripts", []))
        build = UV_BUILD.replace("{scripts}", scripts)
    (anneal_dir / "BUILD").write_text(build)
    code, output, secs = run([str(anneal), "test", "//:app"], anneal_dir, env)
    record["anneal"] = {"status": "pass" if code == 0 else "fail", "seconds": secs}
    record["anneal"]["output"] = output[-600:] if code != 0 else ""

    record["verdict"], record["detail"] = judge(case, record, output)
    return record


def judge(case, record, anneal_output):
    """Classify one case. Only `match` and `refused` count as success."""
    native = record["native"]["status"]
    want_native = case.get("native_expect", "pass")
    if native not in ("skip", want_native):
        return "native-unexpected", f"native {native}, expected {want_native}"
    forbid = case.get("forbid")
    if forbid and forbid in anneal_output:
        return "leak", f"anneal output contains {forbid!r}"
    expected = case.get("anneal", "pass")
    got = record["anneal"]["status"]
    if expected == "pass":
        if got == "pass" and "note" in case:
            return "documented", case["note"]
        if got == "pass":
            return "match", "same resolved packages as native"
        if "fingerprint mismatch" in anneal_output:
            return "divergence", "installed packages differ from native"
        return "regression", "anneal failed where native passed"
    _, needle = expected
    if got == "pass":
        return "silent-accept", f"anneal accepted input it should refuse ({needle!r})"
    if needle not in anneal_output:
        return "unclear-refusal", f"anneal failed without {needle!r}"
    return "refused", f"refused with {needle!r}"


def tool_versions(env):
    versions = {}
    for name, argv in {
        "node": ["node", "--version"],
        "npm": ["npm", "--version"],
        "pnpm": ["pnpm", "--version"],
        "uv": ["uv", "--version"],
        "python": ["python3", "--version"],
    }.items():
        code, output, _ = run(argv, Path.cwd(), env, timeout=60)
        words = output.split()
        # `uv 0.11.16 (triple)`, `Python 3.13.13`, `v22.22.3`, `11.1.2`
        versions[name] = (words[1] if len(words) > 1 else words[0]) if code == 0 and words else "unavailable"
    return versions


def isolated_env(work):
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("npm_", "NPM_", "PNPM", "pnpm_", "UV_", "COREPACK"))
    }
    cache = work / "_cache"
    env.update(
        npm_config_cache=str(cache / "npm"),
        npm_config_store_dir=str(cache / "pnpm-store"),
        npm_config_update_notifier="false",
        PNPM_HOME=str(cache / "pnpm-home"),
        XDG_CACHE_HOME=str(cache / "xdg"),
        XDG_DATA_HOME=str(cache / "xdg-data"),
        XDG_CONFIG_HOME=str(cache / "xdg-config"),
        XDG_STATE_HOME=str(cache / "xdg-state"),
        UV_CACHE_DIR=str(cache / "uv"),
        UV_PYTHON_DOWNLOADS="never",
        UV_PYTHON_PREFERENCE="only-system",
        ANNEAL_STORE_DIR=str(work / "_store"),
    )
    return env


START, END = "<!-- results:start -->", "<!-- results:end -->"


def redact(text, work):
    """Keep machine paths (home directory, checkout) out of recorded results."""
    for path, name in ((str(work), "$WORK"), (str(HERE.parent.parent), "$REPO"), (str(Path.home()), "~")):
        text = text.replace(path, name)
    return text


def write_report(records, meta, jsonl, markdown, work):
    with open(jsonl, "w") as f:
        f.write(json.dumps({"meta": meta}) + "\n")
        for record in records:
            f.write(redact(json.dumps(record, sort_keys=True), work) + "\n")
    rows = []
    for r in records:
        native = r.get("native", {})
        anneal = r.get("anneal", {})
        rows.append(
            f"| `{r['case']}` | {r['manager']} | {native.get('status', '-')} "
            f"({native.get('seconds', 0)} s) | {anneal.get('status', '-')} "
            f"({anneal.get('seconds', 0)} s) | **{r['verdict']}** | {redact(r['detail'], work)} |"
        )
    versions = ", ".join(f"{k} {v}" for k, v in meta["versions"].items())
    table = (
        f"- Platform: {meta['platform']}\n- Tools: {versions}\n"
        f"- Anneal binary sha256: `{meta['anneal_sha256'][:16]}`\n\n"
        "| Case | Manager | Native | Anneal | Verdict | Detail |\n|---|---|---|---|---|---|\n"
        + "\n".join(rows)
        + "\n"
    )
    # Replace only the generated section of a hand-written report.
    text = markdown.read_text() if markdown.exists() else f"# Package manager results\n\n{START}\n{END}\n"
    if START not in text or END not in text:
        sys.exit(f"{markdown} lacks the {START} / {END} markers")
    head, rest = text.split(START, 1)
    markdown.write_text(f"{head}{START}\n{table}{END}{rest.split(END, 1)[1]}")


def self_test():
    """Check the fingerprints and the verdicts without network or Anneal."""
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        # The same packages in an isolated (symlinked) and a flat layout.
        for layout in ("flat", "isolated"):
            proj = tmp / layout
            proj.mkdir()
            (proj / "package.json").write_text(json.dumps({"dependencies": {"a": "1"}}))
            if layout == "flat":
                a, b = proj / "node_modules/a", proj / "node_modules/b"
            else:
                store = proj / "node_modules/.pnpm"
                a, b = store / "a@1/node_modules/a", store / "b@1/node_modules/b"
            for d, name, deps in ((a, "a", {"b": "1"}), (b, "b", {})):
                d.mkdir(parents=True)
                (d / "package.json").write_text(json.dumps({"name": name, "version": "1", "dependencies": deps}))
                (d / "index.js").write_text(f"// {name}\n")
            if layout == "isolated":
                (proj / "node_modules/a").symlink_to(a)
                (a.parent / "b").symlink_to(b)
        prints = {}
        for layout in ("flat", "isolated"):
            code, out, _ = run(["node", str(HERE / "fingerprint.cjs"), "print"], tmp / layout, timeout=60)
            assert code == 0, out
            prints[layout] = json.loads(out)
        assert prints["flat"] == prints["isolated"] and set(prints["flat"]) == {"a@1", "b@1"}, prints
        (tmp / "flat/node_modules/b/index.js").write_text("// patched\n")
        code, out, _ = run(["node", str(HERE / "fingerprint.cjs"), "print"], tmp / "flat", timeout=60)
        assert json.loads(out)["b@1"] != prints["flat"]["b@1"], "a file change must change the fingerprint"

        (tmp / "py").mkdir()
        (tmp / "py/pyproject.toml").write_text('[project]\nname = "x"\n')
        code, out, _ = run([sys.executable, str(HERE / "fingerprint.py"), "print"], tmp / "py", timeout=60)
        assert code == 0 and isinstance(json.loads(out), dict), out

    sys.path.insert(0, str(HERE))
    import fingerprint as fp  # noqa: E402

    assert fp.kept("six.py") and not fp.kept("six-1.17.0.dist-info/RECORD")
    assert not fp.kept("../../../bin/pyflakes") and not fp.kept("x/__pycache__/y.pyc")

    def verdict(case, native, anneal, output=""):
        record = {"native": {"status": native}, "anneal": {"status": anneal}}
        return judge(case, record, output)[0]

    ok = {"name": "x"}
    refuse = {"name": "x", "anneal": ("fail", "nodeLinker")}
    assert verdict(ok, "pass", "pass") == "match"
    assert verdict({"name": "x", "native_expect": "fail", "note": "n"}, "fail", "pass") == "documented"
    assert verdict(ok, "pass", "fail", "fingerprint mismatch a@1") == "divergence"
    assert verdict(ok, "pass", "fail") == "regression"
    assert verdict(ok, "fail", "pass") == "native-unexpected"
    assert verdict(refuse, "pass", "fail", "nodeLinker: pnp") == "refused"
    assert verdict(refuse, "pass", "fail", "boom") == "unclear-refusal"
    assert verdict(refuse, "pass", "pass") == "silent-accept"
    leak = {"name": "x", "anneal": ("fail", "t"), "forbid": "SECRET"}
    assert verdict(leak, "pass", "fail", "t SECRET") == "leak"
    names = [c["name"] for c in cases(Path(tmp))]
    assert len(names) == len(set(names)), "case names must be unique"
    print(f"self-test ok: fingerprints, verdicts and {len(names)} case definitions")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--work", type=Path, required=True)
    parser.add_argument("--anneal", type=Path, required=True)
    parser.add_argument("--only", action="append", default=[], help="run cases whose name contains this")
    parser.add_argument(
        "--record", type=Path, nargs="?",
        const=Path(__file__).resolve().parents[2] / "docs/benchmarks/confidence-packages",
        help="write <path>.jsonl and the results section of <path>.md"
    )
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        self_test()
        return 0

    results = args.work.resolve()
    results.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="trial-", dir=results) as tmp:
        return compare(args, Path(tmp), args.record or results / "results")


def compare(args, work, out):
    anneal = args.anneal.resolve()
    if not anneal.is_file():
        sys.exit(f"anneal binary not found: {anneal} (build it with `cargo build -p anneal-cli`)")
    env = isolated_env(work)
    versions = tool_versions(env)
    python_minor = ".".join(versions["python"].split(".")[:2])
    selected = [c for c in cases(work) if not args.only or any(o in c["name"] for o in args.only)]
    records = []
    for case in selected:
        try:
            record = run_case(case, work, anneal, env, python_minor)
        except Exception as err:  # keep going: one broken case is one row
            record = {"case": case["name"], "manager": case["pm"], "verdict": "harness-error", "detail": str(err)[-600:]}
        records.append(record)
        print(f"{record['verdict']:>18}  {record['case']}: {record.get('detail', '')}", flush=True)

    meta = {
        "platform": f"{platform.system()} {platform.machine()}",
        "versions": versions,
        "anneal_sha256": hashlib.sha256(anneal.read_bytes()).hexdigest(),
        "cases": len(records),
    }
    out.parent.mkdir(parents=True, exist_ok=True)
    write_report(records, meta, out.with_suffix(".jsonl"), out.with_suffix(".md"), work)
    bad = [r for r in records if r["verdict"] not in ("match", "refused", "documented")]
    print(f"{len(records) - len(bad)}/{len(records)} cases as expected; results in {out.with_suffix('.jsonl')}")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
