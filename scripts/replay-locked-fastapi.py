"""Replay a real backend edit using locked Python and npm workspace rules.

Start from the FastAPI checkout created by replay-managed-checks.py. Only
tracked fixture sources are read. The temporary project has no host venv,
node_modules, generated client, or native-check declarations.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
INPUTS = {
    "backend": "9b9783812737572a0e625fa5f088f4b9b799007a",
    "frontend": "385496019348f1372eb796576455faacb36e783f",
    "spec": "e7fa1d2fc42a972108b92b3b37b85c8b32f69955",
    "macros.bzl": "769c3627c1b04e076c6ada49d6613d431c5f86a0",
    ".gitignore": "6aa70a8b82361b3642439c521a1c7814abcc959d",
}

BACKEND = """
python_workspace(
    name = "openapi",
    srcs = BACKEND_SOURCES + EMAIL_TEMPLATES,
    deps = {"//spec:py_constants": "app/core/generated_constants.py"},
    generate = ["-c", "import json, pathlib, app.main; pathlib.Path('openapi.json').write_text(json.dumps(app.main.app.openapi()))"],
    outs = ["openapi.json"],
    test = ["-m", "pytest", "-q", "app/tests/test_item_has_description.py"],
    env = SYNTHETIC_APP_ENV,
    deterministic = True,
)
"""

FRONTEND = """
npm_workspace(
    name = "client",
    data = {"//backend:openapi": "openapi.json"},
    scripts = {"generate-client": {"kind": "build", "output_dirs": ["src/client"], "deterministic": True}},
)

npm_workspace(
    name = "app",
    data = {"//frontend:client": "src/client", "//spec:ts_constants": "src/generatedConstants.ts"},
    scripts = {"typecheck": {"kind": "build"}, "test": {"kind": "test"}},
)
"""


def prepare(source, project, python_root, env):
    def git(cwd, *args):
        return subprocess.check_output(["git", *args], cwd=cwd, env=env)

    commit = git(source, "rev-parse", "HEAD").decode().strip()
    for path, expected in INPUTS.items():
        if git(source, "rev-parse", f"{commit}:{path}").decode().strip() != expected:
            raise ValueError(f"Unexpected FastAPI fixture version at {path}")
    project.mkdir()
    archive = git(source, "archive", commit, *INPUTS)
    subprocess.run(["tar", "-xf", "-"], input=archive, cwd=project, check=True)
    build = project / "backend/BUILD"
    prelude = build.read_text().split("filegroup(", 1)[0]
    build.write_text(prelude.replace('    "PYTHONDONTWRITEBYTECODE": "1",', '') + BACKEND)
    (project / "frontend/BUILD").write_text(FRONTEND)
    package = project / "frontend/package.json"
    manifest = json.loads(package.read_text())
    manifest["scripts"].update(typecheck="tsc -p tsconfig.build.json",
                               test="node --test scripts/test_items_table.mjs")
    package.write_text(json.dumps(manifest))
    (project / "anneal.toml").write_text(f'''
[toolchains.python]
root = {json.dumps(str(python_root))}
tools = {{ python3 = "bin/python3.12" }}

[[materialize]]
target = "//frontend:app"
[[materialize]]
target = "//backend:openapi"

[[verify.required]]
target = "//frontend:app"
kind = "test"
when = ["//backend:openapi"]
''')
    git(project, "init", "-q")
    git(project, "add", ".")
    git(project, "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
        "commit", "-qm", "Locked FastAPI fixture")


def verify(binary, project, env, phase):
    broken = phase == "removed_field"
    cmd = [binary, "verify", "--json"]
    if not broken:
        cmd.append("--full")
    proc = subprocess.run(cmd, cwd=project, env=env, capture_output=True, text=True, timeout=600)
    if proc.returncode != int(broken):
        raise RuntimeError(f"{phase}: {proc.stderr[-1200:]} {proc.stdout[-1800:]}")
    result = json.loads(proc.stdout)
    actions = {a["action"]: a for a in result["actions"]}
    python = actions["python_workspace test //backend:openapi"]
    node = actions["npm_workspace test //frontend:app test"]
    types = actions["npm_workspace build //frontend:app typecheck"]
    if (not result["complete"] or result["ok"] == broken or result.get("native_checks")
            or (project / "frontend/src/client").exists()
            or python["cases"]["total"] != 11 or node["cases"]["total"] != 3
            or (broken and ("TS2551" not in types.get("message", "")
                            or not python["cases"]["failed"] or not node["cases"]["failed"]))):
        raise RuntimeError(f"{phase}: unexpected verification outcome")
    print(json.dumps(dict(phase=phase, ok=result["ok"], summary=result["summary"],
                          pytest=python["cases"], node=node["cases"], types=types["code"])), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path, default=ROOT / "target/managed-study/checkouts/fastapi-managed")
    parser.add_argument("--anneal", type=Path, default=ROOT / "target/release/anneal")
    parser.add_argument("--python-root", type=Path, required=True, help="CPython 3.12 install root")
    args = parser.parse_args()
    manifest = json.loads(Path(os.environ["ANNEAL_TOOLCHAIN_MANIFEST"]).read_text())
    manifest["toolchains"].pop("python", None)
    with tempfile.TemporaryDirectory(dir=ROOT / "target") as tmp:
        project = Path(tmp) / "project"
        tools = Path(tmp) / "manifest.json"
        tools.write_text(json.dumps(manifest))
        env = {k: v for k, v in os.environ.items() if not k.startswith(("ANNEAL_", "GIT_"))}
        env.update(ANNEAL_STORE_DIR="local", ANNEAL_TOOLCHAIN_MANIFEST=str(tools),
                   GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
        binary = args.anneal.resolve()
        prepare(args.source, project, args.python_root.resolve(), env)
        verify(binary, project, env, "clean")
        models = project / "backend/app/models.py"
        text = models.read_text()
        start = text.index("    @computed_field", text.index("class ItemPublic("))
        models.write_text(text[:start] + text[text.index("\n\nclass ItemsPublic(", start):])
        verify(binary, project, env, "removed_field")
        models.write_text(text)
        verify(binary, project, env, "restored")


if __name__ == "__main__":
    main()
