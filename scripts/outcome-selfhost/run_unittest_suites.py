#!/usr/bin/env python3
"""Focused sealed-sandbox unittest aggregator for Anneal self-hosting targets.

Runs one or more Python `unittest` suites (by directory or explicit module path)
inside an Anneal `command_test` action with:

- Subprocess isolation per suite so identically named local modules such as
  `run.py` / `test_run.py` across different directories never collide in
  `sys.modules`.
- Suite-prefixed qualified case identities emitted in canonical `unittest -v`
  format so Anneal's case parser records both exact total case counts and
  unique per-case identities (supporting `min_cases` floors and case-identity
  tracking).
- Fail-closed empty-suite detection (exit 2 if any requested suite discovers 0
  tests or encounters a loader error).
- Optional writable staging (`--writable-copy`) in `$TMPDIR` for suites that
  copy read-only (0444) CAS fixtures and mutate the copy.
- Optional Linux bubblewrap compatibility shims (`--dist-sandbox-shims`) for
  `scripts/dist/test_dist.py`: when `/usr/bin/tar`, `awk`, or `cmp` is absent
  from `/usr/bin:/bin`, supplies minimal pure-Python `awk`/`cmp` shims and
  routes `test_dist._clean_env` through the sealed `posix-runtime` PATH while
  preserving scrubbed `HOME`/`TMPDIR` isolation.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

AWK_SHIM_BODY = """\
#!/usr/bin/env python3
import sys

def main() -> int:
    if len(sys.argv) < 2:
        return 2
    prog = sys.argv[1].strip()
    files = sys.argv[2:]
    if files:
        lines = []
        for path in files:
            with open(path, encoding="utf-8", errors="replace") as fh:
                lines.extend(fh.read().splitlines())
    else:
        lines = sys.stdin.read().splitlines()
    for line in lines:
        fields = line.split()
        if not fields:
            continue
        if prog == "{print tolower($1)}":
            print(fields[0].lower())
        elif prog == "{print $1}":
            print(fields[0])
        elif prog == "{print tolower($NF)}":
            print(fields[-1].lower())
        elif prog == "{print $NF}":
            print(fields[-1])
        else:
            sys.stderr.write(f"awk-shim: unsupported program: {prog!r}\\n")
            return 2
    return 0

if __name__ == "__main__":
    raise SystemExit(main())
"""

CMP_SHIM_BODY = """\
#!/usr/bin/env python3
import sys

def main() -> int:
    args = [a for a in sys.argv[1:] if a != "-s"]
    if len(args) != 2:
        return 2
    try:
        with open(args[0], "rb") as f1, open(args[1], "rb") as f2:
            while True:
                b1 = f1.read(65536)
                b2 = f2.read(65536)
                if b1 != b2:
                    return 1
                if not b1:
                    return 0
    except OSError:
        return 2

if __name__ == "__main__":
    raise SystemExit(main())
"""

MV_SHIM_BODY = """\
#!/usr/bin/env python3
import os
import sys

def main() -> int:
    # Translate BSD `mv -fh <src> <dst>` used by install.sh on Darwin into
    # atomic POSIX rename (GNU coreutils `mv` in posix-runtime rejects `-h`).
    real_mv = "__REAL_MV__"
    args = sys.argv[1:]
    if len(args) == 3 and args[0] == "-fh":
        os.replace(args[1], args[2])
        return 0
    os.execv(real_mv, [real_mv, *args])
    return 127

if __name__ == "__main__":
    raise SystemExit(main())
"""

PATCH_SHIM_BODY = """\
#!/usr/bin/env python3
import subprocess
import sys

def main() -> int:
    # Translate `patch -pN -i FILE` to `git apply -pN FILE` inside sealed
    # sandboxes where `git` is declared but GNU/BSD `patch` is absent.
    args = sys.argv[1:]
    strip = None
    patch_file = None
    i = 0
    while i < len(args):
        a = args[i]
        if a.startswith("-p") and len(a) > 2:
            strip = a
        elif a == "-p" and i + 1 < len(args):
            strip = "-p" + args[i + 1]
            i += 1
        elif a == "-i" and i + 1 < len(args):
            patch_file = args[i + 1]
            i += 1
        else:
            sys.stderr.write(f"patch-shim: unsupported arg: {a!r}\\n")
            return 2
        i += 1
    if patch_file is None:
        sys.stderr.write("patch-shim: missing -i FILE\\n")
        return 2
    cmd = ["git", "apply"]
    if strip:
        cmd.append(strip)
    cmd.append(patch_file)
    return subprocess.run(cmd, check=False).returncode

if __name__ == "__main__":
    raise SystemExit(main())
"""

CHILD_RUNNER = r"""
import io
import json
import os
import sys
import unittest
from pathlib import Path

mode = sys.argv[1]
target = sys.argv[2]
pattern = sys.argv[3]
dist_shims = sys.argv[4] == "1"
shim_bin_dir = sys.argv[5]
sandbox_path = sys.argv[6]

if dist_shims:
    target_path = Path(target).resolve()
    sys.path.insert(0, str(target_path))
    import test_dist  # type: ignore

    base_parts = [p for p in [shim_bin_dir, sandbox_path] if p]
    base_path = ":".join(base_parts)
    ld_lib_path = os.environ.get("LD_LIBRARY_PATH")

    def _patched_clean_env(home, extra_path=""):
        full_path = f"{extra_path}:{base_path}" if extra_path else base_path
        env = {
            "HOME": str(home),
            "PATH": full_path,
            "TMPDIR": str(home),
        }
        if ld_lib_path:
            env["LD_LIBRARY_PATH"] = ld_lib_path
        return env

    test_dist._clean_env = _patched_clean_env

loader = unittest.TestLoader()
if mode == "module":
    mod_path = Path(target).resolve()
    sys.path.insert(0, str(mod_path.parent))
    suite = loader.loadTestsFromName(mod_path.stem)
else:
    start_dir = Path(target).resolve()
    sys.path.insert(0, str(start_dir))
    suite = loader.discover(start_dir=str(start_dir), pattern=pattern)

class JsonResult(unittest.TestResult):
    def __init__(self):
        super().__init__()
        self.records = []

    def addSuccess(self, test):
        super().addSuccess(test)
        self.records.append({"id": test.id(), "status": "ok", "detail": ""})

    def addFailure(self, test, err):
        super().addFailure(test, err)
        self.records.append({
            "id": test.id(),
            "status": "FAIL",
            "detail": self._exc_info_to_string(err, test),
        })

    def addError(self, test, err):
        super().addError(test, err)
        self.records.append({
            "id": test.id(),
            "status": "ERROR",
            "detail": self._exc_info_to_string(err, test),
        })

    def addSkip(self, test, reason):
        super().addSkip(test, reason)
        self.records.append({"id": test.id(), "status": "skipped", "detail": str(reason)})

    def addExpectedFailure(self, test, err):
        super().addExpectedFailure(test, err)
        self.records.append({"id": test.id(), "status": "expected failure", "detail": ""})

    def addUnexpectedSuccess(self, test):
        super().addUnexpectedSuccess(test)
        self.records.append({"id": test.id(), "status": "unexpected success", "detail": ""})

captured = io.StringIO()
orig_out, orig_err = sys.stdout, sys.stderr
sys.stdout = captured
sys.stderr = captured
result = JsonResult()
try:
    suite.run(result)
finally:
    sys.stdout = orig_out
    sys.stderr = orig_err

payload = {
    "tests_run": result.testsRun,
    "records": result.records,
    "output": captured.getvalue(),
}
marker = "__ANNEAL_SELFHOST_RESULT_JSON__="
sys.stdout.write(marker + json.dumps(payload) + "\n")
"""


def suite_prefix(raw: str) -> str:
    cleaned = raw.strip().strip("/")
    if cleaned.endswith(".py"):
        cleaned = cleaned[:-3]
    out = cleaned.replace("/", ".").replace("-", "_")
    return out or "suite"


def copy_writable_tree(src: Path, dst: Path) -> None:
    if src.is_file():
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(src, dst)
        mode = stat.S_IMODE(src.stat().st_mode)
        dst.chmod(mode | stat.S_IWUSR)
        return
    for root, dirs, files in os.walk(src):
        dirs[:] = sorted(d for d in dirs if d != "__pycache__")
        rel = Path(root).relative_to(src)
        target_dir = dst / rel
        target_dir.mkdir(parents=True, exist_ok=True)
        for name in sorted(files):
            s = Path(root) / name
            d = target_dir / name
            shutil.copyfile(s, d)
            mode = stat.S_IMODE(s.stat().st_mode)
            d.chmod(mode | stat.S_IWUSR)


def needs_dist_sandbox_shims() -> bool:
    """Return True when /usr/bin:/bin lacks tar, awk, or cmp (e.g., Linux bwrap)."""
    usr_bin_path = "/usr/bin:/bin"
    for tool in ("tar", "awk", "cmp"):
        if shutil.which(tool, path=usr_bin_path) is None:
            return True
    return False


def create_dist_shims(shim_dir: Path) -> Path:
    shim_dir.mkdir(parents=True, exist_ok=True)
    real_mv = shutil.which("mv") or "/bin/mv"
    mv_body = MV_SHIM_BODY.replace("__REAL_MV__", real_mv)
    for name, body in (("awk", AWK_SHIM_BODY), ("cmp", CMP_SHIM_BODY), ("mv", mv_body)):
        script = shim_dir / name
        content = body.replace("#!/usr/bin/env python3", f"#!{sys.executable}", 1)
        script.write_text(content, encoding="utf-8")
        script.chmod(0o755)
    return shim_dir


def create_patch_shim(shim_dir: Path) -> Path:
    shim_dir.mkdir(parents=True, exist_ok=True)
    script = shim_dir / "patch"
    content = PATCH_SHIM_BODY.replace("#!/usr/bin/env python3", f"#!{sys.executable}", 1)
    script.write_text(content, encoding="utf-8")
    script.chmod(0o755)
    return shim_dir


def stage_declared_workdir(src_root: Path, dst_root: Path) -> None:
    """Copy declared sandbox inputs into a writable workdir, skipping runtime dirs."""
    skip_top = {".home", ".tmp", ".anneal", ".git", "__pycache__"}
    dst_root.mkdir(parents=True, exist_ok=True)
    for entry in sorted(src_root.iterdir()):
        if entry.name in skip_top:
            continue
        copy_writable_tree(entry, dst_root / entry.name)


def run_single_target(
    *,
    mode: str,
    rel_target: str,
    work_root: Path,
    pattern: str,
    use_dist_shims: bool,
    shim_dir: Path | None,
    child_home: Path | None = None,
    isolate_identity: bool = False,
) -> dict[str, Any]:
    target_path = (work_root / rel_target).resolve()
    if not target_path.exists():
        return {
            "target": rel_target,
            "error": f"missing test target: {rel_target}",
            "tests_run": 0,
            "records": [],
        }

    env = dict(os.environ)
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    if child_home is not None:
        child_home.mkdir(parents=True, exist_ok=True)
        env["HOME"] = str(child_home)
    if isolate_identity:
        env["USER"] = "sandboxuser"
        env["LOGNAME"] = "sandboxuser"
    sandbox_path = env.get("PATH", "")
    proc = subprocess.run(
        [
            sys.executable,
            "-B",
            "-c",
            CHILD_RUNNER,
            mode,
            str(target_path),
            pattern,
            "1" if use_dist_shims else "0",
            str(shim_dir) if shim_dir is not None else "",
            sandbox_path,
        ],
        cwd=work_root,
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    marker = "__ANNEAL_SELFHOST_RESULT_JSON__="
    payload = None
    for line in reversed(proc.stdout.splitlines()):
        if line.startswith(marker):
            payload = json.loads(line[len(marker) :])
            break
    if payload is None:
        return {
            "target": rel_target,
            "error": (
                f"child runner exited {proc.returncode} without result payload\n"
                f"stdout:\n{proc.stdout}\nstderr:\n{proc.stderr}"
            ),
            "tests_run": 0,
            "records": [],
        }
    payload["target"] = rel_target
    payload["error"] = None
    return payload


def format_unittest_output(
    suite_results: list[dict[str, Any]],
    elapsed_s: float,
) -> tuple[str, int]:
    """Emit canonical `unittest -v` output compatible with Anneal's cases.rs."""
    lines: list[str] = []
    failure_blocks: list[str] = []
    total = 0
    failures = 0
    errors = 0
    skipped = 0
    expected_failures = 0
    unexpected_successes = 0
    infra_error = False

    for res in suite_results:
        prefix = suite_prefix(res["target"])
        if res.get("error"):
            infra_error = True
            failure_blocks.append(f"ERROR: {prefix}\n{res['error']}\n")
            continue
        records = res["records"]
        if not records or res["tests_run"] == 0:
            infra_error = True
            failure_blocks.append(
                f"ERROR: {prefix}: discovered 0 tests (refusing silent empty suite)\n"
            )
            continue

        for rec in records:
            total += 1
            raw_id = rec["id"]
            qualified = f"{prefix}.{raw_id}"
            method = raw_id.rsplit(".", 1)[-1]
            status = rec["status"]
            detail = rec.get("detail", "")
            if status == "ok":
                lines.append(f"{method} ({qualified}) ... ok")
            elif status == "expected failure":
                expected_failures += 1
                lines.append(f"{method} ({qualified}) ... expected failure")
            elif status == "skipped":
                skipped += 1
                reason = detail.replace("\n", " ").strip()
                lines.append(
                    f"{method} ({qualified}) ... skipped {reason!r}"
                    if reason
                    else f"{method} ({qualified}) ... skipped"
                )
            elif status == "FAIL":
                failures += 1
                lines.append(f"{method} ({qualified}) ... FAIL")
                failure_blocks.append(f"FAIL: {method} ({qualified})\n{detail}\n")
            elif status == "ERROR":
                errors += 1
                lines.append(f"{method} ({qualified}) ... ERROR")
                failure_blocks.append(f"ERROR: {method} ({qualified})\n{detail}\n")
            elif status == "unexpected success":
                unexpected_successes += 1
                lines.append(f"{method} ({qualified}) ... unexpected success")
                failure_blocks.append(f"FAIL: {method} ({qualified})\nUnexpected success\n")
            else:
                infra_error = True
                failure_blocks.append(f"ERROR: {method} ({qualified})\nUnknown status {status!r}\n")

    out_parts: list[str] = []
    if lines:
        out_parts.append("\n".join(lines))
    if failure_blocks:
        out_parts.append("\n" + ("=" * 70) + "\n" + ("\n" + ("-" * 70) + "\n").join(failure_blocks))
    out_parts.append("-" * 70)
    unit = "test" if total == 1 else "tests"
    out_parts.append(f"Ran {total} {unit} in {elapsed_s:.3f}s\n")

    failed_any = failures or errors or unexpected_successes or infra_error
    infos: list[str] = []
    if failures:
        infos.append(f"failures={failures}")
    if errors:
        infos.append(f"errors={errors}")
    if skipped:
        infos.append(f"skipped={skipped}")
    if expected_failures:
        infos.append(f"expected failures={expected_failures}")
    if unexpected_successes:
        infos.append(f"unexpected successes={unexpected_successes}")

    if failed_any:
        suffix = f" ({', '.join(infos)})" if infos else ""
        out_parts.append(f"FAILED{suffix}")
        code = 2 if infra_error and not (failures or errors or unexpected_successes) else 1
    else:
        suffix = f" ({', '.join(infos)})" if infos else ""
        out_parts.append(f"OK{suffix}")
        code = 0 if total > 0 else 2
    return "\n".join(out_parts) + "\n", code


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument(
        "--suite",
        action="append",
        default=[],
        help="Directory to discover unittest suites in (repeatable).",
    )
    p.add_argument(
        "--module",
        action="append",
        default=[],
        help="Explicit Python test module path to run (repeatable).",
    )
    p.add_argument(
        "--pattern",
        default="test_*.py",
        help="Discovery filename pattern for --suite (default: test_*.py).",
    )
    p.add_argument(
        "--writable-copy",
        action="append",
        default=[],
        help="Relative directory or file to stage writable inside $TMPDIR before running.",
    )
    p.add_argument(
        "--stage-workdir",
        action="store_true",
        help=(
            "Stage all declared sandbox inputs writable into $TMPDIR/work with a "
            "disjoint sibling HOME and non-colliding USER/LOGNAME."
        ),
    )
    p.add_argument(
        "--dist-sandbox-shims",
        action="store_true",
        help=(
            "Route scripts/dist tests through the sealed posix-runtime PATH plus "
            "pure-Python awk/cmp/mv shims (avoids blocked /usr/bin/shasum on macOS "
            "Seatbelt and GNU-mv/missing-/usr/bin differences in sealed sandboxes)."
        ),
    )
    p.add_argument(
        "--git-patch-shim",
        action="store_true",
        help="Provide a `patch -pN -i FILE` shim backed by `git apply` when `patch` is absent.",
    )
    p.add_argument(
        "--root",
        type=Path,
        default=None,
        help="Override workspace root (defaults to current working directory).",
    )
    return p.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if not args.suite and not args.module:
        print("run_unittest_suites: at least one --suite or --module is required", file=sys.stderr)
        return 2

    repo_root = (args.root or Path.cwd()).resolve()
    start = time.monotonic()

    with tempfile.TemporaryDirectory(prefix="anneal-selfhost-suites-") as td:
        td_path = Path(td)
        child_home: Path | None = None
        isolate_identity = False
        if args.stage_workdir:
            work_root = td_path / "work"
            stage_declared_workdir(repo_root, work_root)
            child_home = td_path / "home"
            isolate_identity = True
        elif args.writable_copy:
            work_root = td_path / "work"
            work_root.mkdir(parents=True, exist_ok=True)
            for rel in args.writable_copy:
                src = repo_root / rel
                if not src.exists():
                    print(f"run_unittest_suites: missing --writable-copy path {rel}", file=sys.stderr)
                    return 2
                copy_writable_tree(src, work_root / rel)
            child_home = td_path / "home"
            isolate_identity = True
        else:
            work_root = repo_root

        use_dist_shims = False
        shim_dir: Path | None = None
        if args.dist_sandbox_shims:
            use_dist_shims = True
            shim_dir = create_dist_shims(td_path / "shims")
        if args.git_patch_shim and shutil.which("patch") is None:
            patch_dir = create_patch_shim(td_path / "patch-shims")
            os.environ["PATH"] = f"{patch_dir}:{os.environ.get('PATH', '')}"

        results: list[dict[str, Any]] = []
        for s in sorted(args.suite):
            results.append(
                run_single_target(
                    mode="suite",
                    rel_target=s,
                    work_root=work_root,
                    pattern=args.pattern,
                    use_dist_shims=use_dist_shims,
                    shim_dir=shim_dir,
                    child_home=child_home,
                    isolate_identity=isolate_identity,
                )
            )
        for m in sorted(args.module):
            results.append(
                run_single_target(
                    mode="module",
                    rel_target=m,
                    work_root=work_root,
                    pattern=args.pattern,
                    use_dist_shims=use_dist_shims,
                    shim_dir=shim_dir,
                    child_home=child_home,
                    isolate_identity=isolate_identity,
                )
            )

    elapsed = time.monotonic() - start
    report, code = format_unittest_output(results, elapsed)
    sys.stderr.write(report)
    return code


if __name__ == "__main__":
    raise SystemExit(main())
