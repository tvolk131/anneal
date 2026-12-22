"""Fingerprint the distributions installed in the running Python environment.

    python fingerprint.py write|check|print [console-script ...]

Each distribution except the project itself is keyed `name==version` and
hashed over its installed files. Launchers, bytecode and install metadata
(RECORD, INSTALLER, REQUESTED, direct_url.json) are left out: they name the
environment's location, which is expected to differ. Each console script
given is also run with `--version` to show the launchers work where the
environment was restored.
"""

import hashlib
import importlib.metadata as md
import json
import os
import re
import subprocess
import sys
from pathlib import Path

SKIP_NAMES = {"RECORD", "INSTALLER", "REQUESTED", "direct_url.json", "uv_cache.json"}


def normalize(name):
    return re.sub(r"[-_.]+", "-", name).lower()


def kept(rel):
    parts = rel.split("/")
    return not (
        ".." in parts
        or "__pycache__" in parts
        or rel.endswith(".pyc")
        or parts[-1] in SKIP_NAMES
        or rel.endswith(".pth")
    )


def fingerprint(project):
    out = {}
    for dist in md.distributions():
        name = normalize(dist.metadata["Name"])
        if name == project:
            continue
        digest = hashlib.sha256()
        for rel in sorted(str(f).replace(os.sep, "/") for f in dist.files or []):
            if not kept(rel):
                continue
            path = Path(dist.locate_file(rel))
            digest.update(rel.encode() + b"\0")
            digest.update(path.read_bytes() if path.is_file() else b"<missing>")
            digest.update(b"\0")
        out[f"{name}=={dist.version}"] = digest.hexdigest()[:16]
    return dict(sorted(out.items()))


def main(argv):
    if not argv or argv[0] not in {"write", "check", "print"}:
        sys.exit("usage: python fingerprint.py write|check|print [console-script ...]")
    mode, scripts = argv[0], argv[1:]
    text = Path("pyproject.toml").read_text()
    project = normalize(re.search(r'(?m)^name\s*=\s*"([^"]+)"', text).group(1))
    actual = fingerprint(project)
    for script in scripts:
        launcher = Path(sys.prefix) / "bin" / script
        result = subprocess.run([str(launcher), "--version"], capture_output=True, text=True)
        if result.returncode != 0:
            sys.exit(f"console script {script} failed: {result.stderr.strip()}")
    if mode == "write":
        Path("expected.json").write_text(json.dumps(actual, indent=1) + "\n")
    elif mode == "print":
        print(json.dumps(actual, indent=1))
    else:
        expected = json.loads(Path("expected.json").read_text())
        diff = sorted(k for k in expected.keys() | actual.keys() if expected.get(k) != actual.get(k))
        for key in diff:
            print(
                f"fingerprint mismatch {key}: native {expected.get(key)} anneal {actual.get(key)}",
                file=sys.stderr,
            )
        if diff:
            sys.exit(1)
        print(f"fingerprint ok: {len(actual)} distributions")


if __name__ == "__main__":
    main(sys.argv[1:])
