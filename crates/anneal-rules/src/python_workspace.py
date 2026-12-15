"""Invoked with the toolchain Python in isolated mode. No shell or activation."""

import os
from pathlib import Path
import subprocess
import sys

uv, phase, *args = sys.argv[1:]
python = Path(".venv/bin/python")
subprocess.run(
    [uv, "sync", "--locked", "--python", sys.executable, "--no-build",
     "--all-packages", "--no-install-workspace"],
    check=True,
)
if not python.is_file():
    sys.exit("python_workspace: uv did not create .venv/bin/python")

if phase == "check":
    for root, dirs, names in os.walk("."):
        dirs[:] = sorted(d for d in dirs if d != ".venv")
        for name in sorted(names):
            if name.endswith(".py"):
                source = Path(root, name)
                compile(source.read_bytes(), str(source), "exec")
    stamp = Path(args[0])
    stamp.parent.mkdir(parents=True, exist_ok=True)
    stamp.write_bytes(b"ok\n")
elif phase == "build":
    os.execv(uv, [uv, "build", "--wheel", "--python", str(python),
                  "--no-build-isolation", "--no-create-gitignore", "--out-dir", "dist"])
elif phase == "test":
    os.environ["VIRTUAL_ENV"] = str(python.absolute().parent.parent)
    os.environ["PATH"] = str(python.absolute().parent) + os.pathsep + os.environ["PATH"]
    os.environ["PYTHONPATH"] = os.pathsep.join([str(Path("src").absolute()), os.getcwd()])
    os.execv(python, [str(python), *args])
else:
    sys.exit(f"python_workspace: unknown phase {phase}")
