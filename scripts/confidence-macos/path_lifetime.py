"""Probe whether an existing macOS Seatbelt write rule follows a reused path."""
import json
from pathlib import Path
import subprocess
import tempfile

with tempfile.TemporaryDirectory() as scratch:
    root = Path(scratch).resolve()
    old = root / "sandbox"
    old.mkdir()
    profile = f'''(version 1)
(deny default)
(allow process*)
(allow sysctl-read)
(allow file-read*)
(allow file-write* (subpath {json.dumps(str(old))}))'''
    child = subprocess.Popen(
        ["/usr/bin/sandbox-exec", "-p", profile, "/bin/sh", "-c",
         'echo ready; read x; echo test > "$1/probe"', "sh", str(old)],
        cwd=old, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    assert child.stdout.readline().strip() == "ready"
    old.rename(root / "retired")
    old.mkdir()
    child.communicate("proceed\n", timeout=10)
    print("exit", child.returncode, "replacement", (old / "probe").exists(),
          "retired", (root / "retired/probe").exists())
