"""Invoked with the toolchain Python in isolated mode. No shell or activation."""

import os
from pathlib import Path
import shutil
import subprocess
import sys

uv, phase, *args = sys.argv[1:]
root = Path.cwd()
python = root / ".venv/bin/python"
reserved = {".venv", ".anneal-python", "dist"}
boundary = root / ".anneal-python/_uv_boundary"
project = boundary / "project"


# uv 0.11 searches ancestors even with UV_NO_CONFIG. Keep discovery inside
# the sandbox while leaving the project manifests and runtime cwd unchanged.
def link_or_copy(src, dst):
    try:
        os.link(src, dst)
    except OSError:
        shutil.copy2(src, dst)


uv_env = dict(os.environ)
uv_env["UV_PROJECT_ENVIRONMENT"] = str(root / ".venv")

try:
    boundary.mkdir(parents=True)
    (boundary / "pyproject.toml").write_text(
        '[tool.uv.workspace]\nexclude = ["project"]\n',
        encoding="utf-8",
    )
    shutil.copytree(
        root, project, symlinks=True, copy_function=link_or_copy,
        ignore=lambda directory, names: reserved if Path(directory) == root else (),
    )

    subprocess.run(
        [uv, "sync", "--locked", "--python", sys.executable, "--no-build",
         "--all-packages", "--no-install-workspace"],
        cwd=project,
        env=uv_env,
        check=True,
    )
    if not python.is_file():
        sys.exit("python_workspace: uv did not create .venv/bin/python")

    if phase == "build":
        subprocess.run(
            [uv, "build", "--wheel", "--python", str(python),
             "--no-build-isolation", "--no-create-gitignore",
             "--out-dir", str(root / "dist")],
            cwd=project,
            env=uv_env,
            check=True,
        )
finally:
    shutil.rmtree(boundary, ignore_errors=True)

if phase == "check":
    for walk_root, dirs, names in os.walk("."):
        dirs[:] = sorted(d for d in dirs if d not in (".venv", ".anneal-python"))
        for name in sorted(names):
            if name.endswith(".py"):
                source = Path(walk_root, name)
                compile(source.read_bytes(), str(source), "exec")
    stamp = Path(args[0])
    stamp.parent.mkdir(parents=True, exist_ok=True)
    stamp.write_bytes(b"ok\n")
elif phase == "test":
    os.environ["VIRTUAL_ENV"] = str(python.parent.parent)
    os.environ["PATH"] = str(python.parent) + os.pathsep + os.environ["PATH"]
    os.environ["PYTHONPATH"] = os.pathsep.join([str(Path("src").absolute()), os.getcwd()])
    os.execv(python, [str(python), *args])
elif phase != "build":
    sys.exit(f"python_workspace: unknown phase {phase}")
