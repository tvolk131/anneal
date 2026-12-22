"""Run an Anneal CLI against two immutable pre-1.0 workspaces from local Git history."""
import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import platform
import subprocess
import tarfile
import tempfile

ROOT = Path(__file__).resolve().parents[2]
# Original polyglot example, then the revision adding checkout setup and an OCI target.
PINS = {
    "66bf12246d69d90cb8103ddd9221a2b640f6865c": "8f177726e09aa02f263181e80765c74759a15c41",
    "776ccc4dcbb3871937dc01f2ef7fbee5315ac75d": "bb34bbc9fe8f7b2598d2f502037526fec74d8949",
}
CLIENT = "web/packages/client/generated/api-types.ts"
CONFIG = "web/packages/app/generated/app-config.json"
WEB_TEST = "pnpm_workspace test //web:web test"
WEB_BUILD = "pnpm_workspace build //web:web build"
SMOKE = "command_test //release:smoke"
GENERATOR = "genrule //api:ts_types"
EVIDENCE = ROOT / "docs/benchmarks/next-history.json"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def checkout(commit, workspace):
    def git(*args):
        return subprocess.check_output(["git", "-c", f"safe.directory={ROOT}", *args], cwd=ROOT)

    tree = git("rev-parse", "--verify", f"{commit}:examples/polyglot").decode().strip()
    require(tree == PINS[commit], "Unexpected example tree")
    with tarfile.open(fileobj=io.BytesIO(git("archive", "--format=tar", tree))) as archive:
        require(all(member.isfile() or member.isdir() for member in archive), "Unexpected link")
        archive.extractall(workspace, filter="data")


def graph(description, with_setup):
    require(description["version"] == 1 and description["ok"], "describe v1 failed")
    targets = sorted(description["targets"])
    expected = ["//api:api", "//api:ts_types", "//config:app_config",
                "//config:config_check", "//release:bundle", "//release:smoke", "//web:web"]
    if with_setup:
        expected.append("//release:image")
    require(targets == sorted(expected), f"Changed target discovery: {targets}")
    web, = [d for d in description["descriptions"] if d["target"] == "//web:web"]
    routes = {d["path"]: d["source"] for d in web["generated_inputs"]}
    require(routes == {CLIENT: "//api:ts_types", CONFIG: "//config:app_config"},
            f"Changed web input mappings: {routes}")
    return targets


def verdict(report, code, broken):
    require(report["version"] == 1 and report["mode"] == "full", "Expected full verification")
    require(code == int(broken) and report["ok"] is (not broken)
            and report["complete"] is (not broken), "Unexpected verification verdict")
    actions = {a["action"]: a for a in report["actions"]}
    require(actions[GENERATOR]["code"] == "ok", "Rust generation failed")
    failures = {name: a["code"] for name, a in actions.items()
                if a["code"] not in ("ok", "dependency_failed")}
    expected = {WEB_BUILD: "action_failed", WEB_TEST: "test_failed"} if broken else {}
    require(failures == expected, f"Unexpected failed actions: {failures}")
    require(actions[SMOKE]["code"] == ("dependency_failed" if broken else "ok"),
            "Release smoke test did not follow the build")
    require(actions[WEB_TEST]["cases"] == {"total": 3, "failed": 3 if broken else 0, "skipped": 0},
            "Web test coverage changed")
    return dict(exit=code, complete=report["complete"], web=actions[WEB_TEST]["cases"],
                release=actions[SMOKE]["code"], failures=failures)


def run(binary, commit):
    with tempfile.TemporaryDirectory(prefix="anneal-history-") as scratch:
        workspace = Path(scratch)
        checkout(commit, workspace)
        env = {k: v for k, v in os.environ.items()
               if not k.startswith("ANNEAL_") or k == "ANNEAL_TOOLCHAIN_MANIFEST"}
        env.update(ANNEAL_STORE_DIR="local", GIT_CEILING_DIRECTORIES=str(workspace.parent))

        def call(*args, expected=0):
            result = subprocess.run([binary, *args], cwd=workspace, env=env, text=True,
                                    capture_output=True, timeout=300)
            if result.returncode != expected:
                raise RuntimeError(f"{commit[:7]} {args}: exit {result.returncode}\n"
                                   f"{result.stderr[-1000:]}\n{result.stdout[-1800:]}")
            return result

        with_setup = commit.startswith("776ccc4")
        targets = graph(json.loads(call("describe", "--json").stdout), with_setup)
        refresh = ["setup"] if with_setup else ["materialize", "//web:web"]
        source = workspace / "api/crates/core/src/lib.rs"
        original = source.read_text()
        needle = '"port", "features"'
        require(original.count(needle) == 1, "Expected one Rust contract edit")
        rows = {}
        for phase in ("clean", "breaking", "repaired"):
            broken = phase == "breaking"
            if broken:
                source.write_text(original.replace(needle, '"port", "extra_required", "features"'))
            elif phase == "repaired":
                source.write_text(original)
            result = call("verify", "--full", "--json", expected=int(broken))
            rows[phase] = verdict(json.loads(result.stdout), result.returncode, broken)
            if phase != "clean":
                call(*refresh, "--check", expected=1)
            # Refresh even after a test failure to exercise drift in *both* directions.
            # Only the private historical checkout receives this incompatible client.
            call(*refresh)
            call(*refresh, "--check")
            client = (workspace / CLIENT).read_bytes()
            require((b"extra_required" in client) == broken, "Stale generated client")
            require(json.loads((workspace / CONFIG).read_text())["port"] == 8080, "Wrong config")
            rows[phase]["client_sha256"] = hashlib.sha256(client).hexdigest()
        require(rows["clean"] == rows["repaired"], "Repair changed observable results")
        return dict(commit=commit, tree=PINS[commit], targets=targets, phases=rows)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--anneal", type=Path, default=ROOT / "target/debug/anneal")
    parser.add_argument("--reference", type=Path, help="Also compare with this historical CLI")
    parser.add_argument("--record", type=Path, help="Write reviewed evidence using --reference")
    args = parser.parse_args()
    if args.record and not args.reference:
        parser.error("--record requires an independent --reference CLI")
    baseline = ([run(args.reference.resolve(), pin) for pin in PINS] if args.reference
                else json.loads(EVIDENCE.read_text())["workspaces"])
    actual = [run(args.anneal.resolve(), pin) for pin in PINS]
    require(baseline == actual, f"Historical results changed: {actual}")
    if args.record:
        data = dict(host=f"{platform.system()}-{platform.machine()}",
                    reference_sha256=hashlib.sha256(args.reference.read_bytes()).hexdigest(),
                    candidate_sha256=hashlib.sha256(args.anneal.read_bytes()).hexdigest(),
                    workspaces=actual)
        args.record.write_text(json.dumps(data, indent=2, sort_keys=True) + "\n")
    for row in actual:
        print(row["commit"][:7], "discovery, clean, breaking, repaired and client bytes matched")


if __name__ == "__main__":
    main()
