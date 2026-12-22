"""Isolated driver for Anneal source-tree transform rules.

Invoked with the declared Nix Python toolchain in isolated mode (`-I -S -B`):
no shell, no site hooks, no host project code, and no ambient git config.
"""

import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys

SRC_REL = Path(".anneal-source-tree/src")
WORK_BASE_REL = Path(".anneal-source-tree/work")
WORK_TREE_REL = WORK_BASE_REL / "tree"
EMPTY_HOME_REL = Path(".anneal-source-tree/home")

MAX_SYMLINK_HOPS = 40
HUNK_HEADER_RE = re.compile(rb"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")


def fail(message: str) -> None:
    sys.stderr.write(f"{message}\n")
    sys.exit(1)


def is_dot_git(segment: str) -> bool:
    return segment.lower() == ".git"


def validate_rel_path(
    raw: str,
    context: str,
    *,
    allow_trailing_slash: bool = False,
) -> list[str]:
    if not isinstance(raw, str) or not raw:
        fail(f"{context}: path must not be empty")
    if "\0" in raw or "\\" in raw:
        fail(f"{context}: path `{raw}` contains forbidden characters")
    if raw.startswith("/"):
        fail(f"{context}: path `{raw}` must be relative")
    trimmed = raw
    if allow_trailing_slash and trimmed.endswith("/"):
        trimmed = trimmed[:-1]
        if not trimmed or trimmed.endswith("/"):
            fail(f"{context}: path `{raw}` must be a clean relative path")
    elif trimmed.endswith("/"):
        fail(f"{context}: path `{raw}` must not end with `/`")
    parts = trimmed.split("/")
    for part in parts:
        if part in ("", ".", ".."):
            fail(f"{context}: path `{raw}` must be a clean relative path")
        if is_dot_git(part):
            fail(f"{context}: path `{raw}` must not reference `.git`")
    return parts


def validate_symlink_target_in_tree(
    tree_root: Path,
    link_rel_parts: tuple[str, ...],
    raw_target: str,
    rule_name: str,
) -> None:
    link_disp = "/".join(link_rel_parts)
    if not raw_target or "\0" in raw_target:
        fail(f"{rule_name}: symlink `{link_disp}` has an invalid target")
    if raw_target.startswith("/"):
        fail(
            f"{rule_name}: absolute symlink `{link_disp}` -> `{raw_target}` is not allowed"
        )

    stack = list(link_rel_parts[:-1])
    remaining = raw_target.split("/")
    hops = 0

    while remaining:
        part = remaining.pop(0)
        if part in ("", "."):
            continue
        if part == "..":
            if not stack:
                fail(
                    f"{rule_name}: symlink `{link_disp}` -> `{raw_target}` escapes tree root"
                )
            stack.pop()
            continue
        if is_dot_git(part):
            fail(
                f"{rule_name}: symlink `{link_disp}` -> `{raw_target}` references `.git`"
            )
        stack.append(part)
        candidate = tree_root.joinpath(*stack)
        if os.path.islink(candidate):
            hops += 1
            if hops > MAX_SYMLINK_HOPS:
                fail(
                    f"{rule_name}: symlink `{link_disp}` exceeds symlink resolution limit (possible loop)"
                )
            next_target = os.readlink(candidate)
            if not next_target or "\0" in next_target or next_target.startswith("/"):
                fail(
                    f"{rule_name}: symlink `{'/'.join(stack)}` -> `{next_target}` is absolute or invalid"
                )
            stack.pop()
            remaining = next_target.split("/") + remaining


def validate_tree(tree_root: Path, rule_name: str) -> None:
    def walk(cur: Path, rel_prefix: tuple[str, ...]) -> None:
        with os.scandir(cur) as it:
            entries = sorted(it, key=lambda e: e.name)
        for entry in entries:
            name = entry.name
            rel_parts = rel_prefix + (name,)
            if is_dot_git(name):
                fail(
                    f"{rule_name}: `.git` entry is not allowed in output tree: `{'/'.join(rel_parts)}`"
                )
            st = entry.stat(follow_symlinks=False)
            mode = st.st_mode
            if stat.S_ISDIR(mode):
                walk(Path(entry.path), rel_parts)
            elif stat.S_ISLNK(mode):
                target = os.readlink(entry.path)
                validate_symlink_target_in_tree(tree_root, rel_parts, target, rule_name)
            elif stat.S_ISREG(mode):
                pass
            else:
                fail(
                    f"{rule_name}: unsupported special file in output tree: `{'/'.join(rel_parts)}`"
                )

    walk(tree_root, ())


def copy_file_private(src_path: Path, dst_path: Path, mode: int) -> None:
    fd = os.open(
        dst_path,
        os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
        mode,
    )
    try:
        with os.fdopen(fd, "wb") as dst_f, open(src_path, "rb") as src_f:
            shutil.copyfileobj(src_f, dst_f)
    except Exception:
        try:
            os.unlink(dst_path)
        except OSError:
            pass
        raise
    os.chmod(dst_path, mode)


def copy_tree_sanitized(src_dir: Path, dst_dir: Path, rule_name: str) -> None:
    dst_dir.mkdir(parents=True, exist_ok=True)
    os.chmod(dst_dir, 0o755)

    def copy_rec(cur_src: Path, cur_dst: Path, rel_prefix: tuple[str, ...]) -> None:
        with os.scandir(cur_src) as it:
            entries = sorted(it, key=lambda e: e.name)
        for entry in entries:
            name = entry.name
            if is_dot_git(name):
                # Strip any upstream `.git` metadata (file, dir, or symlink) at any depth
                # so it can never leak into outputs or be read as git config.
                continue
            rel_parts = rel_prefix + (name,)
            st = entry.stat(follow_symlinks=False)
            mode = st.st_mode
            src_child = Path(entry.path)
            dst_child = cur_dst / name
            if stat.S_ISDIR(mode):
                os.mkdir(dst_child, 0o755)
                os.chmod(dst_child, 0o755)
                copy_rec(src_child, dst_child, rel_parts)
            elif stat.S_ISLNK(mode):
                target = os.readlink(src_child)
                if not target or "\0" in target:
                    fail(
                        f"{rule_name}: symlink `{'/'.join(rel_parts)}` has an invalid target"
                    )
                if target.startswith("/"):
                    fail(
                        f"{rule_name}: absolute symlink `{'/'.join(rel_parts)}` -> `{target}` is not allowed"
                    )
                os.symlink(target, dst_child)
            elif stat.S_ISREG(mode):
                out_mode = 0o755 if (mode & 0o111) else 0o644
                copy_file_private(src_child, dst_child, out_mode)
            else:
                fail(
                    f"{rule_name}: unsupported special file in source tree: `{'/'.join(rel_parts)}`"
                )

    copy_rec(src_dir, dst_dir, ())
    validate_tree(dst_dir, rule_name)


def assert_no_symlink_in_path(
    tree_root: Path,
    rel_parts: list[str],
    rule_name: str,
    action_desc: str,
) -> None:
    cur = tree_root
    for i, part in enumerate(rel_parts[:-1]):
        cur = cur / part
        try:
            st = os.lstat(cur)
        except FileNotFoundError:
            return
        if stat.S_ISLNK(st.st_mode):
            fail(
                f"{rule_name}: refusing to {action_desc} through source symlink `{'/'.join(rel_parts[: i + 1])}`"
            )
        if not stat.S_ISDIR(st.st_mode):
            fail(
                f"{rule_name}: parent path `{'/'.join(rel_parts[: i + 1])}` is not a directory"
            )

    leaf = tree_root.joinpath(*rel_parts)
    try:
        st = os.lstat(leaf)
    except FileNotFoundError:
        return
    if stat.S_ISLNK(st.st_mode):
        fail(
            f"{rule_name}: refusing to {action_desc} through source symlink `{'/'.join(rel_parts)}`"
        )
    if stat.S_ISDIR(st.st_mode):
        fail(
            f"{rule_name}: target path `{'/'.join(rel_parts)}` is a directory, not a regular file"
        )


def unquote_git_bytes(raw: bytes, context: str) -> str:
    if raw.startswith(b'"'):
        out = bytearray()
        i = 1
        n = len(raw)
        while i < n:
            b = raw[i]
            if b == ord('"'):
                try:
                    return out.decode("utf-8")
                except UnicodeDecodeError as exc:
                    fail(f"{context}: non-UTF-8 path in patch header: {exc}")
            if b == ord("\\"):
                i += 1
                if i >= n:
                    fail(f"{context}: truncated escape sequence in quoted patch path")
                esc = raw[i]
                simple = {
                    ord("a"): 0x07,
                    ord("b"): 0x08,
                    ord("f"): 0x0C,
                    ord("n"): 0x0A,
                    ord("r"): 0x0D,
                    ord("t"): 0x09,
                    ord("v"): 0x0B,
                    ord("\\"): ord("\\"),
                    ord('"'): ord('"'),
                }
                if esc in simple:
                    out.append(simple[esc])
                    i += 1
                elif ord("0") <= esc <= ord("7"):
                    oct_digits = bytes([esc])
                    i += 1
                    for _ in range(2):
                        if i < n and ord("0") <= raw[i] <= ord("7"):
                            oct_digits += bytes([raw[i]])
                            i += 1
                        else:
                            break
                    out.append(int(oct_digits, 8) & 0xFF)
                else:
                    fail(f"{context}: unsupported escape in quoted patch path")
            else:
                out.append(b)
                i += 1
        fail(f"{context}: unterminated quoted path in patch header")

    # Unquoted unified diff header may have a trailing `\t<timestamp>`.
    path_bytes = raw.split(b"\t", 1)[0]
    try:
        return path_bytes.decode("utf-8")
    except UnicodeDecodeError as exc:
        fail(f"{context}: non-UTF-8 path in patch header: {exc}")


def check_patch_header_path(
    raw_str: str,
    *,
    has_p1_prefix: bool,
    display_name: str,
) -> list[str] | None:
    context = f"patch_tree: patch `{display_name}`"
    if raw_str == "/dev/null":
        return None
    if not raw_str:
        fail(f"{context}: empty path in patch header")
    if "\0" in raw_str or "\\" in raw_str:
        fail(f"{context}: invalid path `{raw_str}`")
    if raw_str.startswith("/"):
        fail(f"{context}: absolute path `{raw_str}` is not allowed")

    # Validate raw segments before stripping the `-p1` prefix so `a/../x` or
    # `.git/config` cannot slip through prefix stripping.
    raw_parts = raw_str.split("/")
    for seg in raw_parts:
        if seg in ("", ".", ".."):
            fail(f"{context}: path `{raw_str}` contains invalid traversal component")
        if is_dot_git(seg):
            fail(f"{context}: path `{raw_str}` must not touch `.git`")

    eff = raw_str.split("/", 1)[1] if (has_p1_prefix and "/" in raw_str) else raw_str
    return validate_rel_path(eff, f"{context} target path")


def parse_diff_git_paths(rest: bytes, display_name: str) -> list[str]:
    context = f"patch_tree: patch `{display_name}`"
    if rest.startswith(b'"'):
        # Extract first quoted path, then a space, then second path.
        end_q = 1
        while end_q < len(rest):
            if rest[end_q] == ord("\\"):
                end_q += 2
                continue
            if rest[end_q] == ord('"'):
                end_q += 1
                break
            end_q += 1
        first = unquote_git_bytes(rest[:end_q], context)
        tail = rest[end_q:].lstrip(b" ")
        second = unquote_git_bytes(tail, context) if tail else ""
        return [p for p in (first, second) if p]

    # Fast symmetric case: `a/<path> b/<path>` (handles spaces in <path>).
    if rest.startswith(b"a/") and len(rest) >= 5 and (len(rest) - 1) % 2 == 0:
        half = (len(rest) - 1) // 2
        if rest[half : half + 3] == b" b/" and rest[2:half] == rest[half + 3 :]:
            try:
                p1 = rest[:half].decode("utf-8")
                p2 = rest[half + 1 :].decode("utf-8")
                return [p1, p2]
            except UnicodeDecodeError as exc:
                fail(f"{context}: non-UTF-8 path in diff header: {exc}")

    parts = rest.split(b" ")
    if len(parts) == 2:
        return [unquote_git_bytes(parts[0], context), unquote_git_bytes(parts[1], context)]

    # Fallback: split on ` b/` if present.
    if rest.startswith(b"a/") and b" b/" in rest:
        left, right = rest.split(b" b/", 1)
        return [
            unquote_git_bytes(left, context),
            unquote_git_bytes(b"b/" + right, context),
        ]
    fail(f"{context}: malformed `diff --git` header")


def validate_patch_file(patch_path: Path, display_name: str, work_tree: Path) -> None:
    raw_bytes = patch_path.read_bytes()
    lines = raw_bytes.splitlines()

    old_rem = 0
    new_rem = 0
    in_binary = False
    touched: list[list[str]] = []
    context = f"patch_tree: patch `{display_name}`"

    for line in lines:
        if in_binary:
            if line == b"":
                in_binary = False
            continue

        if old_rem > 0 or new_rem > 0:
            if line.startswith(b" "):
                old_rem -= 1
                new_rem -= 1
                continue
            if line.startswith(b"-"):
                old_rem -= 1
                continue
            if line.startswith(b"+"):
                new_rem -= 1
                continue
            if line.startswith(b"\\"):
                continue
            if line == b"":
                # Some diffs omit the leading space on blank context lines.
                old_rem -= 1
                new_rem -= 1
                continue
            # Malformed hunk boundary; reset and let git apply reject it too.
            old_rem = 0
            new_rem = 0

        hunk_match = HUNK_HEADER_RE.match(line)
        if hunk_match:
            old_rem = int(hunk_match.group(2)) if hunk_match.group(2) is not None else 1
            new_rem = int(hunk_match.group(4)) if hunk_match.group(4) is not None else 1
            continue

        if line == b"GIT binary patch":
            in_binary = True
            continue

        if line.startswith(b"diff --git "):
            for raw_p in parse_diff_git_paths(line[len(b"diff --git ") :], display_name):
                parts = check_patch_header_path(
                    raw_p, has_p1_prefix=True, display_name=display_name
                )
                if parts is not None:
                    touched.append(parts)
            continue

        if line.startswith(b"--- "):
            raw_p = unquote_git_bytes(line[4:], context)
            parts = check_patch_header_path(
                raw_p, has_p1_prefix=True, display_name=display_name
            )
            if parts is not None:
                touched.append(parts)
            continue

        if line.startswith(b"+++ "):
            raw_p = unquote_git_bytes(line[4:], context)
            parts = check_patch_header_path(
                raw_p, has_p1_prefix=True, display_name=display_name
            )
            if parts is not None:
                touched.append(parts)
            continue

        for prefix in (b"rename from ", b"rename to ", b"copy from ", b"copy to "):
            if line.startswith(prefix):
                raw_p = unquote_git_bytes(line[len(prefix) :], context)
                parts = check_patch_header_path(
                    raw_p, has_p1_prefix=False, display_name=display_name
                )
                if parts is not None:
                    touched.append(parts)
                break

    for parts in touched:
        assert_no_symlink_in_path(
            work_tree,
            parts,
            "patch_tree",
            f"apply patch `{display_name}` to",
        )


def finalize_output(work_tree: Path, out_dir: str, rule_name: str) -> None:
    out_parts = validate_rel_path(out_dir, f"{rule_name}: `out_dir`")
    out_path = Path.cwd().joinpath(*out_parts)
    if os.path.lexists(out_path):
        fail(f"{rule_name}: output directory `{out_dir}` already exists")
    out_path.parent.mkdir(parents=True, exist_ok=True)
    os.rename(work_tree, out_path)


def prepare_workspace(root: Path) -> tuple[Path, Path, Path]:
    src_root = root / SRC_REL
    if not src_root.is_dir() or os.path.islink(src_root):
        fail("source_tree: upstream source tree input is missing or not a directory")
    work_base = root / WORK_BASE_REL
    if work_base.exists():
        shutil.rmtree(work_base)
    work_tree = root / WORK_TREE_REL
    work_tree.mkdir(parents=True, exist_ok=True)
    empty_home = root / EMPTY_HOME_REL
    empty_home.mkdir(parents=True, exist_ok=True)
    return src_root, work_tree, empty_home


def run_patch_tree(spec: dict) -> None:
    root = Path.cwd()
    src_root, work_tree, empty_home = prepare_workspace(root)
    copy_tree_sanitized(src_root, work_tree, "patch_tree")

    git_bin = spec["git_bin"]
    ceiling_dir = os.path.realpath(str(work_tree.parent))
    git_env = {
        "PATH": os.environ.get("PATH", ""),
        "HOME": os.path.realpath(str(empty_home)),
        "TMPDIR": os.environ.get("TMPDIR", os.path.realpath(str(empty_home))),
        "LC_ALL": "C",
        "LANG": "C",
        "TZ": "UTC",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "GIT_CONFIG_SYSTEM": "/dev/null",
        "GIT_ATTR_NOSYSTEM": "1",
        "GIT_CEILING_DIRECTORIES": ceiling_dir,
        "GIT_TERMINAL_PROMPT": "0",
    }

    for entry in spec["patches"]:
        patch_path = root / entry["staged"]
        display = entry["display"]
        validate_patch_file(patch_path, display, work_tree)

        cmd = [
            git_bin,
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.safecrlf=false",
            "-c",
            "core.eol=lf",
            "-c",
            "core.symlinks=true",
            "-c",
            "core.quotepath=false",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.attributesFile=/dev/null",
            "-c",
            "apply.ignoreWhitespace=no",
            "apply",
            "--no-index",
            "--no-cached",
            "--no-unsafe-paths",
            "--no-3way",
            "--no-reject",
            "--no-allow-empty",
            "--whitespace=nowarn",
            os.path.realpath(str(patch_path)),
        ]
        proc = subprocess.run(
            cmd,
            cwd=work_tree,
            env=git_env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
        )
        if proc.returncode != 0:
            detail = (proc.stderr or proc.stdout).strip()
            fail(f"patch_tree: failed to apply patch `{display}`: {detail}")

        # Re-validate after every patch so a patch cannot introduce escaping
        # symlinks, symlink loops, or `.git` entries for later patches or outputs.
        validate_tree(work_tree, "patch_tree")

    finalize_output(work_tree, spec["out_dir"], "patch_tree")


def run_overlay_tree(spec: dict) -> None:
    root = Path.cwd()
    src_root, work_tree, _ = prepare_workspace(root)
    copy_tree_sanitized(src_root, work_tree, "overlay_tree")

    for entry in spec["files"]:
        dest = entry["dest"]
        staged = root / entry["staged"]
        dest_parts = validate_rel_path(dest, "overlay_tree: `files` destination")
        assert_no_symlink_in_path(
            work_tree,
            dest_parts,
            "overlay_tree",
            f"write overlay file `{dest}`",
        )

        # Create missing parent directories component-by-component without following symlinks.
        cur = work_tree
        for i, part in enumerate(dest_parts[:-1]):
            cur = cur / part
            if not os.path.lexists(cur):
                os.mkdir(cur, 0o755)
                os.chmod(cur, 0o755)
            else:
                st = os.lstat(cur)
                if stat.S_ISLNK(st.st_mode):
                    fail(
                        f"overlay_tree: refusing to traverse source symlink `{'/'.join(dest_parts[: i + 1])}`"
                    )
                if not stat.S_ISDIR(st.st_mode):
                    fail(
                        f"overlay_tree: parent path `{'/'.join(dest_parts[: i + 1])}` is not a directory"
                    )

        target = work_tree.joinpath(*dest_parts)
        if os.path.lexists(target):
            st = os.lstat(target)
            if stat.S_ISLNK(st.st_mode):
                fail(
                    f"overlay_tree: refusing to write through source symlink `{dest}`"
                )
            if not stat.S_ISREG(st.st_mode):
                fail(
                    f"overlay_tree: cannot overwrite non-regular entry `{dest}`"
                )
            os.unlink(target)

        copy_file_private(staged, target, 0o644)

    validate_tree(work_tree, "overlay_tree")
    finalize_output(work_tree, spec["out_dir"], "overlay_tree")


def run_subtree(spec: dict) -> None:
    root = Path.cwd()
    src_root, work_tree, _ = prepare_workspace(root)
    subdir = spec["subdir"]
    subdir_parts = validate_rel_path(
        subdir, "subtree: `subdir`", allow_trailing_slash=True
    )

    cur = src_root
    for i, part in enumerate(subdir_parts):
        cur = cur / part
        try:
            st = os.lstat(cur)
        except FileNotFoundError:
            fail(f"subtree: `subdir` `{subdir}` does not exist in upstream tree")
        if stat.S_ISLNK(st.st_mode):
            fail(
                f"subtree: refusing to traverse symlink `{'/'.join(subdir_parts[: i + 1])}` in `subdir` `{subdir}`"
            )
        if not stat.S_ISDIR(st.st_mode):
            fail(
                f"subtree: `{'/'.join(subdir_parts[: i + 1])}` in `subdir` `{subdir}` is not a directory"
            )

    copy_tree_sanitized(cur, work_tree, "subtree")
    finalize_output(work_tree, spec["out_dir"], "subtree")


def main() -> None:
    if len(sys.argv) != 3:
        fail("source_tree driver: expected <mode> <json_spec>")
    mode = sys.argv[1]
    spec = json.loads(sys.argv[2])
    if mode == "patch_tree":
        run_patch_tree(spec)
    elif mode == "overlay_tree":
        run_overlay_tree(spec)
    elif mode == "subtree":
        run_subtree(spec)
    else:
        fail(f"source_tree driver: unknown mode `{mode}`")


if __name__ == "__main__":
    main()
