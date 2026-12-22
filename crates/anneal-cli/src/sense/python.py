"""In-process advisory observation. Never print environment values or shell strings."""
import json
import os
import runpy
import sys

root = os.getcwd()
seen = set()
stream = sys.stderr


def emit(kind, value):
    if not isinstance(value, str):
        return
    if kind in ("read", "write"):
        value = os.path.relpath(os.path.abspath(value), root)
        if value == ".." or value.startswith("../"):
            return
    if len(value) > 256 or (kind, value) in seen or len(seen) > 2048:
        return
    if len(seen) == 2048:
        kind, value = "truncated", "yes"
    seen.add((kind, value))
    print("\nANNEAL_OBSERVE " + json.dumps([kind, value]), file=stream, flush=True)


def audit(event, args):
    if event == "open":
        path, _, flags = args
        if not isinstance(path, (str, bytes)):
            return
        if flags & (os.O_WRONLY | os.O_RDWR | os.O_CREAT | os.O_TRUNC):
            emit("write", os.fsdecode(path))
        if not flags & os.O_WRONLY:
            emit("read", os.fsdecode(path))
    elif event in ("os.remove", "os.mkdir", "os.rmdir", "os.rename"):
        for path in args[:2]:
            if isinstance(path, (str, bytes)):
                emit("write", os.fsdecode(path))
    elif event in ("subprocess.Popen", "os.exec", "os.posix_spawn"):
        if isinstance(args[0], (str, bytes)):
            emit("tool", os.path.basename(os.fsdecode(args[0])))
    elif event == "os.system":
        emit("tool", "sh")


environ = type(os.environ)
get_item = environ.__getitem__


def observed_get(self, key):
    emit("env", key)
    return get_item(self, key)


environ.__getitem__ = observed_get
sys.addaudithook(audit)
sys.argv = sys.argv[1:]
if not sys.flags.isolated and not getattr(sys.flags, "safe_path", False):
    sys.path[0] = os.path.dirname(os.path.abspath(sys.argv[0]))
emit("started", "python")
runpy.run_path(sys.argv[0], run_name="__main__")
