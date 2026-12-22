"""Invoked with the toolchain Python in isolated mode. No shell or activation."""

import base64
import csv
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import sysconfig
import tomllib

uv, phase, *args = sys.argv[1:]
root = Path.cwd()
python = root / ".venv/bin/python"
reserved = {".venv", ".anneal-python", ".anneal-services", "dist"}
boundary = root / ".anneal-python/_uv_boundary"
project = boundary / "project"

URL_ASSIGN_RE = re.compile(r'url\s*=\s*(?:"(?:\\.|[^"\\])*"|\'[^\']*\')')


def link_or_copy(src, dst):
    try:
        os.link(src, dst)
    except OSError:
        shutil.copy2(src, dst)


def setup_uv_boundary():
    # uv 0.11 searches ancestors even with UV_NO_CONFIG. Keep discovery inside
    # the sandbox while leaving the project manifests and runtime cwd unchanged.
    boundary.mkdir(parents=True, exist_ok=True)
    (boundary / "pyproject.toml").write_text(
        '[tool.uv.workspace]\nexclude = ["project"]\n',
        encoding="utf-8",
    )
    shutil.copytree(
        root,
        project,
        symlinks=True,
        copy_function=link_or_copy,
        ignore=lambda directory, names: reserved if Path(directory) == root else (),
    )


def scan_string(text, i):
    quote = text[i]
    i += 1
    while i < len(text):
        ch = text[i]
        if ch == "\\" and quote == '"':
            i += 2
            continue
        if ch == quote:
            return i + 1
        i += 1
    return i


def split_inline_tables(body):
    items = []
    i = 0
    n = len(body)
    while i < n:
        ch = body[i]
        if ch == "#":
            nl = body.find("\n", i)
            i = n if nl == -1 else nl + 1
            continue
        if ch in ('"', "'"):
            i = scan_string(body, i)
            continue
        if ch == "{":
            start = i
            depth = 1
            i += 1
            while i < n and depth > 0:
                c = body[i]
                if c in ('"', "'"):
                    i = scan_string(body, i)
                    continue
                if c == "{":
                    depth += 1
                elif c == "}":
                    depth -= 1
                i += 1
            items.append(body[start:i])
            continue
        i += 1
    return items


def rewrite_uv_lock(lock_text, wheel_map):
    out = []
    pos = 0
    pattern = re.compile(r"(?m)^wheels\s*=\s*\[")
    for match in pattern.finditer(lock_text):
        out.append(lock_text[pos : match.start()])
        i = match.end()
        depth = 1
        n = len(lock_text)
        while i < n and depth > 0:
            ch = lock_text[i]
            if ch == "#":
                nl = lock_text.find("\n", i)
                i = n if nl == -1 else nl + 1
                continue
            if ch in ('"', "'"):
                i = scan_string(lock_text, i)
                continue
            if ch == "[":
                depth += 1
            elif ch == "]":
                depth -= 1
            i += 1
        body = lock_text[match.end() : i - 1]
        mapped_items = []
        for item in split_inline_tables(body):
            parsed = tomllib.loads(f"w = {item}")["w"]
            orig_url = parsed.get("url")
            if isinstance(orig_url, str) and orig_url in wheel_map:
                staged_uri = (root / wheel_map[orig_url]).resolve().as_uri()
                replaced = URL_ASSIGN_RE.sub(
                    lambda _m, u=staged_uri: f"url = {json.dumps(u)}",
                    item,
                    count=1,
                )
                mapped_items.append(replaced)
        if mapped_items:
            lines = ["wheels = ["]
            for entry in mapped_items:
                lines.append(f"    {entry},")
            lines.append("]")
            out.append("\n".join(lines))
        else:
            out.append(lock_text[match.start() : i])
        pos = i
    out.append(lock_text[pos:])
    rewritten = "".join(out)
    tomllib.loads(rewritten)
    return rewritten


RELOC_UV_HEADER = (
    b"#!/bin/sh\n"
    b"'''exec' \"$(dirname -- \"$(realpath -- \"$0\")\")\"/'python3' \"$0\" \"$@\"\n"
    b"' '''\n"
)
# Every uv launcher starts this way; a different remainder means uv changed it.
UV_TRAMPOLINE = b"#!/bin/sh\n'''exec' "
RELOC_BUILTIN_HEADER = (
    b"#!/bin/sh\n"
    b"'''exec' \"${0%/*}/python3\" \"$0\" \"$@\"\n"
    b"' '''\n"
)


def update_record(dist_info, changed):
    # uv's RECORD can retain the digest and size of the deleted uv_cache.json,
    # including the install path and local timestamp. Only rewrite paths that
    # we changed ourselves. Never open a path supplied by a wheel's RECORD.
    record = dist_info / "RECORD"
    if record.is_symlink() or not record.is_file():
        return
    updates = {os.path.relpath(path, dist_info.parent): data for path, data in changed.items()}
    rows = []
    modified = False
    with record.open(encoding="utf-8", newline="") as src:
        for row in csv.reader(src):
            if len(row) != 3 or row[0] not in updates:
                rows.append(row)
                continue
            modified = True
            data = updates[row[0]]
            if data is not None:
                digest = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=")
                rows.append([row[0], "sha256=" + digest.decode("ascii"), str(len(data))])
    if modified:
        with record.open("w", encoding="utf-8", newline="") as dest:
            csv.writer(dest, lineterminator="\n").writerows(rows)


def normalize_venv(venv_dir, project_dir):
    scripts = {}
    lock_file = venv_dir / ".lock"
    if lock_file.exists():
        lock_file.unlink()
    bin_dir = venv_dir / "bin"
    if bin_dir.is_dir():
        for entry in sorted(bin_dir.iterdir()):
            if entry.is_symlink() or not entry.is_file():
                continue
            raw = entry.read_bytes()
            if raw.startswith(UV_TRAMPOLINE) and not raw.startswith(RELOC_UV_HEADER):
                sys.exit(
                    f"python_workspace: uv wrote an unrecognized launcher in bin/{entry.name}; "
                    "this uv version is unsupported"
                )
            if raw.startswith(RELOC_UV_HEADER):
                # Bubblewrap runs every consumer at the same guest path.
                # Nix-only Python sandboxes have no /bin/sh for uv's trampoline.
                header = RELOC_BUILTIN_HEADER
                if sys.platform == "linux" and root == Path("/work"):
                    header = b"#!" + os.fsencode(python) + b"\n"
                scripts[entry] = header + raw[len(RELOC_UV_HEADER) :]
                entry.write_bytes(scripts[entry])
    project_uri = project_dir.resolve().as_uri()
    root_uri = root.resolve().as_uri()
    for dist_info in sorted(venv_dir.rglob("*.dist-info")):
        if dist_info.is_symlink() or not dist_info.is_dir():
            continue
        uv_cache = dist_info / "uv_cache.json"
        if uv_cache.exists() or uv_cache.is_symlink():
            uv_cache.unlink()
        direct_url = dist_info / "direct_url.json"
        changed = {**scripts, uv_cache: None}
        if direct_url.is_file() and not direct_url.is_symlink():
            raw = direct_url.read_text(encoding="utf-8")
            updated = raw.replace(project_uri, "file:///anneal-sandbox").replace(
                root_uri, "file:///anneal-sandbox"
            )
            if updated != raw:
                changed[direct_url] = updated.encode("utf-8")
                direct_url.write_bytes(changed[direct_url])
        update_record(dist_info, changed)
    check_relocated(venv_dir)


def check_relocated(venv_dir):
    # Consumers restore this tree at another path. Fail if a launcher, the
    # interpreter config or install metadata still names the build directory.
    # Linux sandboxes run every action at /work, where launchers name
    # /work/.venv on purpose; elsewhere the sandbox root is unique.
    dirs = [venv_dir, boundary]
    if not (sys.platform == "linux" and root == Path("/work")):
        dirs.append(root)
    needles = {os.fsencode(str(p)) for p in dirs}
    needles |= {os.fsencode(os.path.realpath(p)) for p in dirs}
    files = [venv_dir / "pyvenv.cfg"]
    for pattern in (
        "bin/*",
        "lib/*/site-packages/*.pth",
        "lib/*/site-packages/*.dist-info/*.json",
        "lib/*/site-packages/*.dist-info/RECORD",
    ):
        files.extend(venv_dir.glob(pattern))
    for path in sorted(files):
        if path.is_symlink() or not path.is_file():
            continue
        data = path.read_bytes()
        for needle in sorted(needles):
            if needle in data:
                sys.exit(
                    f"python_workspace: {path.relative_to(venv_dir)} records the build "
                    f"directory {os.fsdecode(needle)}; this environment cannot be relocated"
                )


def required_version_flags():
    # UV_NO_CONFIG also drops `required-version`, so uv would run under any
    # version. Pass just that setting back through an explicit config file,
    # where uv enforces it itself. uv.toml takes precedence, as it does in uv.
    required = None
    for path, table in ((project / "uv.toml", ()), (project / "pyproject.toml", ("tool", "uv"))):
        if not path.is_file():
            continue
        with path.open("rb") as stream:
            config = tomllib.load(stream)
        for key in table:
            config = config.get(key, {})
        if "required-version" in config:
            required = config["required-version"]
            break
    if required is None:
        return []
    config_file = boundary / "required-version.toml"
    config_file.write_text(f"required-version = {json.dumps(str(required))}\n", encoding="utf-8")
    return ["--config-file", str(config_file)]


def check_python_request():
    # Native `uv sync` follows .python-version, while Anneal passes the
    # toolchain interpreter explicitly. Refuse to build for another version.
    path = root / ".python-version"
    if not path.is_file():
        return
    lines = [line.strip() for line in path.read_text(encoding="utf-8").splitlines()]
    request = next((line for line in lines if line and not line.startswith("#")), None)
    if request is None:
        return
    match = re.fullmatch(r"(?:(?:cpython|python)[@-]?)?(\d+)(?:\.(\d+))?(?:\.(\d+))?(t)?", request, re.I)
    if not match:
        sys.exit(
            f"python_workspace: .python-version requests {request!r}; only CPython "
            "versions such as 3.12 or 3.12.4 are supported"
        )
    wanted = [int(part) for part in match.groups()[:3] if part is not None]
    actual = list(sys.version_info[: len(wanted)])
    free_threaded = bool(sysconfig.get_config_var("Py_GIL_DISABLED"))
    if wanted != actual or bool(match.group(4)) != free_threaded:
        have = ".".join(map(str, sys.version_info[:3])) + ("t" if free_threaded else "")
        sys.exit(
            f"python_workspace: .python-version requests {request} but the python "
            f"toolchain is {have}; native uv would use a different interpreter. "
            "Align the toolchain or .python-version"
        )


def locked_cutoffs():
    # UV_NO_CONFIG keeps ambient providers, indexes and credentials out.
    # uv still checks these two project settings for lock freshness. Preserve
    # the declared policy in both dry-run planning and the actual sync.
    with (project / "pyproject.toml").open("rb") as stream:
        config = tomllib.load(stream).get("tool", {}).get("uv", {})
    flags = []
    if "exclude-newer" in config:
        flags.append(f"--exclude-newer={config['exclude-newer']}")
    for name, cutoff in config.get("exclude-newer-package", {}).items():
        value = "false" if cutoff is False else cutoff
        flags.append(f"--exclude-newer-package={name}={value}")
    return flags


def run_uv(cmd, cwd, env):
    res = subprocess.run(cmd, cwd=cwd, env=env)
    if res.returncode != 0:
        sys.exit(res.returncode)


if phase == "plan":
    uv_env = dict(os.environ)
    uv_env["UV_PROJECT_ENVIRONMENT"] = str(boundary / ".venv")
    try:
        setup_uv_boundary()
        run_uv(
            [
                uv,
                "sync",
                "--locked",
                *locked_cutoffs(),
                *required_version_flags(),
                "--dry-run",
                "--output-format",
                "json",
                "--python",
                sys.executable,
                "--no-build",
                "--all-packages",
                "--no-install-workspace",
            ],
            cwd=project,
            env=uv_env,
        )
    finally:
        shutil.rmtree(boundary, ignore_errors=True)
elif phase == "env":
    venv_out = root / args[0]
    wheel_map_arg = args[1] if len(args) > 1 else None
    uv_env = dict(os.environ)
    uv_env["UV_PROJECT_ENVIRONMENT"] = str(venv_out)
    uv_env["UV_VENV_RELOCATABLE"] = "1"
    try:
        check_python_request()
        setup_uv_boundary()
        if wheel_map_arg:
            wheel_map = json.loads(Path(wheel_map_arg).read_text(encoding="utf-8"))
            if wheel_map:
                lock_path = project / "uv.lock"
                lock_text = lock_path.read_text(encoding="utf-8")
                rewritten = rewrite_uv_lock(lock_text, wheel_map)
                lock_path.unlink()
                lock_path.write_text(rewritten, encoding="utf-8")
        venv_out.parent.mkdir(parents=True, exist_ok=True)
        run_uv(
            [
                uv,
                "venv",
                "--relocatable",
                "--no-project",
                "--python",
                sys.executable,
                str(venv_out),
            ],
            cwd=project,
            env=uv_env,
        )
        run_uv(
            [
                uv,
                "sync",
                "--locked",
                *locked_cutoffs(),
                *required_version_flags(),
                "--python",
                sys.executable,
                "--no-build",
                "--all-packages",
                "--no-install-workspace",
            ],
            cwd=project,
            env=uv_env,
        )
        if not (venv_out / "bin/python").is_file():
            sys.exit(f"python_workspace: uv did not create {args[0]}/bin/python")
        normalize_venv(venv_out, project)
    finally:
        shutil.rmtree(boundary, ignore_errors=True)
elif phase == "check":
    if not python.is_file():
        sys.exit("python_workspace: missing .venv/bin/python")
    for walk_root, dirs, names in os.walk("."):
        dirs[:] = sorted(d for d in dirs if d not in reserved)
        for name in sorted(names):
            if name.endswith(".py"):
                source = Path(walk_root, name)
                compile(source.read_bytes(), str(source), "exec")
    stamp = Path(args[0])
    stamp.parent.mkdir(parents=True, exist_ok=True)
    stamp.write_bytes(b"ok\n")
elif phase == "build":
    if not python.is_file():
        sys.exit("python_workspace: missing .venv/bin/python")
    uv_env = dict(os.environ)
    uv_env["UV_PROJECT_ENVIRONMENT"] = str(root / ".venv")
    try:
        setup_uv_boundary()
        run_uv(
            [
                uv,
                "build",
                *required_version_flags(),
                "--wheel",
                "--python",
                str(python),
                "--no-build-isolation",
                "--no-create-gitignore",
                "--out-dir",
                str(root / "dist"),
            ],
            cwd=project,
            env=uv_env,
        )
    finally:
        shutil.rmtree(boundary, ignore_errors=True)
elif phase in ("generate", "test"):
    if not python.is_file():
        sys.exit("python_workspace: missing .venv/bin/python")
    os.environ["VIRTUAL_ENV"] = str(python.parent.parent)
    os.environ["PATH"] = str(python.parent) + os.pathsep + os.environ.get("PATH", "")
    py_paths = []
    if Path("src").is_dir():
        py_paths.append(str(Path("src").absolute()))
    py_paths.append(os.getcwd())
    os.environ["PYTHONPATH"] = os.pathsep.join(py_paths)
    os.execv(python, [str(python), *args])
else:
    sys.exit(f"python_workspace: unknown phase {phase}")
