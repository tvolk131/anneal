"""PATH wrapper that records each tool call made inside a participant workspace.

Invoked by a generated shell stub as:
    python3 -I toolwrap.py <tool> <state_dir> <workspace> <real_path> [args...]

Appends one JSON line to <state_dir>/tools.jsonl per call with wall time,
child user/system CPU (rusage of the waited child, including its waited
descendants), max RSS, exit status, nesting depth and a sanitised argument
summary. Git is limited to read-only subcommands inside the workspace.
Uses only the standard library so `-I` isolation is safe.
"""

from __future__ import annotations

import json
import os
import re
import signal
import subprocess
import sys
import time

MAX_ARGS = 8
MAX_ARG_LEN = 80
# Read-only porcelain plus the read-only plumbing that tools themselves use
# (run r1 blocked Anneal's `check-ignore`, `ls-tree` and `cat-file` calls;
# see the report's limitations).
READONLY_GIT = {"status", "diff", "log", "show", "ls-files", "rev-parse", "blame", "grep",
                "check-ignore", "ls-tree", "cat-file", "rev-list", "merge-base",
                "diff-tree", "diff-index", "diff-files", "for-each-ref", "show-ref",
                "var", "version", "help"}


def summarise_args(tool: str, args: list[str], ws: str) -> list[str]:
    out = []
    for a in args[:MAX_ARGS]:
        a = a.replace(ws, "$WS")
        home = os.path.expanduser("~")
        if home and home != "/":
            a = a.replace(home, "~")
        if len(a) > MAX_ARG_LEN:
            a = a[:MAX_ARG_LEN] + "…"
        out.append(a)
    if len(args) > MAX_ARGS:
        out.append(f"(+{len(args) - MAX_ARGS} more)")
    return out


def rel_cwd(ws: str) -> str:
    cwd = os.path.realpath(os.getcwd())
    ws = os.path.realpath(ws)
    if cwd == ws:
        return "."
    if cwd.startswith(ws + os.sep):
        return os.path.relpath(cwd, ws)
    return "<outside-workspace>"


SCRIPT_RUNNER = re.compile(r"^\S*\b(bash|sh|zsh|dash)\s+(-\w+\s+)*[^-\s]\S*\.(sh|bash)\b")


def ancestry(ws: str, limit: int = 6) -> dict:
    """Ancestor command lines, to separate agent-issued calls from calls made by scripts or tools."""
    try:
        out = subprocess.run(["/bin/ps", "-A", "-o", "pid=,ppid=,args="], capture_output=True, text=True,
                             timeout=5).stdout
    except (OSError, subprocess.SubprocessError):
        return {"ancestors": None, "script_parent": None, "under_tool": None}
    table = {}
    for line in out.splitlines():
        parts = line.strip().split(None, 2)
        if len(parts) >= 2 and parts[0].isdigit() and parts[1].isdigit():
            table[int(parts[0])] = (int(parts[1]), parts[2] if len(parts) > 2 else "")
    chain, pid = [], os.getppid()
    while pid in table and pid > 1 and len(chain) < limit:
        ppid, args = table[pid]
        chain.append(args)
        pid = ppid
    script_parent = under_tool = False
    for args in chain:
        if args.startswith(("/bin/zsh -c", "zsh -c", "/bin/bash -c", "bash -c", "/bin/sh -c", "sh -c")) and len(args) > 60:
            break  # the agent's own shell command line
        if "toolwrap.py" in args:
            under_tool = True
            break
        if SCRIPT_RUNNER.match(args):
            script_parent = True
            break
    home = os.path.expanduser("~")
    clean = [a.replace(ws, "$WS").replace(home, "~")[:120] for a in chain[:3]]
    return {"ancestors": clean, "script_parent": script_parent, "under_tool": under_tool}


def git_subcommand(args: list[str]) -> str | None:
    skip_next = False
    for a in args:
        if skip_next:
            skip_next = False
            continue
        if a in ("-C", "-c", "--git-dir", "--work-tree"):
            skip_next = True
            continue
        if a.startswith("-"):
            continue
        return a
    return None


def main() -> int:
    tool, state, ws, real = sys.argv[1:5]
    args = sys.argv[5:]
    depth = int(os.environ.get("HARNESS_TOOL_DEPTH", "0"))
    record = {
        "tool": tool,
        "args": summarise_args(tool, args, ws),
        "cwd": rel_cwd(ws),
        "depth": depth,
        "participant": os.environ.get("HARNESS_PARTICIPANT"),
        "stage": None,
        "pid": os.getpid(),
    }
    record.update(ancestry(ws))
    try:
        with open(os.path.join(state, "current_stage"), encoding="utf-8") as fh:
            record["stage"] = int(fh.read().strip() or 0)
    except (OSError, ValueError):
        pass

    blocked = None
    if not real:
        blocked = f"{tool} is not available in this experiment workspace"
    elif tool == "git":
        sub = git_subcommand(args)
        if record["cwd"] == "<outside-workspace>":
            blocked = "git is limited to this experiment workspace"
        elif sub not in READONLY_GIT:
            blocked = f"git {sub or ''} is disabled here; read-only git (status, diff, log, show) is allowed"
    start = time.time()
    if blocked:
        sys.stderr.write(f"[harness] {blocked}\n")
        record.update(start=start, end=time.time(), wall_s=0.0, exit=126, blocked=True,
                      user_s=0.0, sys_s=0.0, maxrss_kb=0)
        _log(state, record)
        return 126

    env = dict(os.environ, HARNESS_TOOL_DEPTH=str(depth + 1))
    t0 = time.monotonic()
    proc = subprocess.Popen([real] + args, env=env)
    forwarded = []

    def forward(signum, _frame):
        forwarded.append(signum)
        try:
            proc.send_signal(signum)
        except ProcessLookupError:
            pass

    for s in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(s, forward)
    while True:
        try:
            _, status, ru = os.wait4(proc.pid, 0)
            break
        except InterruptedError:
            continue
    proc.returncode = os.waitstatus_to_exitcode(status)
    wall = time.monotonic() - t0
    code = proc.returncode
    record.update(
        start=start, end=time.time(), wall_s=round(wall, 4), exit=code, blocked=False,
        user_s=round(ru.ru_utime, 4), sys_s=round(ru.ru_stime, 4),
        maxrss_kb=int(ru.ru_maxrss / 1024) if sys.platform == "darwin" else int(ru.ru_maxrss),
        signals=forwarded or None,
    )
    _log(state, record)
    if code < 0:
        return 128 - code
    return code


def _log(state: str, record: dict) -> None:
    line = (json.dumps(record, sort_keys=True) + "\n").encode("utf-8")
    try:
        fd = os.open(os.path.join(state, "tools.jsonl"), os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o644)
        try:
            os.write(fd, line)
        finally:
            os.close(fd)
    except OSError:
        pass


if __name__ == "__main__":
    sys.exit(main())
