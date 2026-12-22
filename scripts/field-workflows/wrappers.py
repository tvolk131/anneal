"""PATH command wrappers and JSONL trace analyzer for voluntary tool use & repair loops.

Wrappers are installed OUTSIDE the agent workspace (under `harness_state/wrappers/`)
and write structured JSONL events to a trace file OUTSIDE the agent workspace.
Each wrapper removes its own directory from child `PATH` before invoking the real
executable, preserving stdout, stderr, and exit codes verbatim.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import re
import stat
import sys
from typing import Any

WRAPPED_TOOLS: tuple[str, ...] = (
    "anneal",
    "cargo",
    "rustc",
    "python3",
    "pytest",
    "uv",
    "node",
    "pnpm",
    "npm",
    "npx",
    "nickel",
)

ANNEAL_HELP_SUBCOMMANDS = frozenset({"help", "rules", "guide"})
ANNEAL_DISCOVERY_SUBCOMMANDS = frozenset(
    {
        "describe",
        "plan",
        "tests-for",
        "owners",
        "deps",
        "rdeps",
        "affected",
        "coverage",
        "audit",
        "why",
        "why-not",
        "status",
        "history",
        "outputs",
        "config",
        "doctor",
    }
)
ANNEAL_INSPECTION_SUBCOMMANDS = frozenset({"inspect", "diff", "failures", "explain"})
ANNEAL_EXECUTION_SUBCOMMANDS = frozenset(
    {
        "verify",
        "test",
        "check",
        "build",
        "run",
        "retry",
        "setup",
        "materialize",
        "init",
        "baseline",
        "reproducibility",
    }
)
ANNEAL_VERIFY_SUBCOMMANDS = frozenset({"verify", "test", "check", "retry", "baseline"})

# Standalone lightweight Python wrapper script installed once per trial.
# Shebang is pinned to the host/Nix interpreter path at install time so
# wrapping `python3` never recurses through `/usr/bin/env python3`.
_WRAPPER_SCRIPT = r'''"""Transparent PATH command tracer for field-workflows trials."""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time

WRAPPER_DIR = str(Path(__file__).resolve().parent)
TOOL_NAME = Path(sys.argv[0]).name
ARGV = sys.argv[1:]
TRACE_FILE = os.environ.get("FIELD_WORKFLOW_TRACE_FILE", "")
WORKSPACE_RAW = os.environ.get("FIELD_WORKFLOW_WORKSPACE", "")
ANNEAL_REAL = os.environ.get("FIELD_WORKFLOW_ANNEAL_BIN", "")


def find_real_binary(tool: str, cleaned_path: str) -> str | None:
    if tool == "anneal" and ANNEAL_REAL and os.path.isfile(ANNEAL_REAL):
        return ANNEAL_REAL
    for entry in cleaned_path.split(os.pathsep):
        if not entry:
            continue
        cand = os.path.join(entry, tool)
        if os.path.isfile(cand) and os.access(cand, os.X_OK):
            return cand
    return None


def sanitize_argv(tool: str, argv: list[str], workspace: Path | None) -> list[str]:
    out: list[str] = []
    redact_next = False
    prefixes: list[str] = []
    if workspace:
        prefixes.append(str(workspace))
    if WORKSPACE_RAW and WORKSPACE_RAW not in prefixes:
        prefixes.append(WORKSPACE_RAW)
    # macOS uses both /tmp and /var/folders as temporary roots.
    for p in list(prefixes):
        if p.startswith(("/private/tmp/", "/private/var/")):
            prefixes.append(p.removeprefix("/private"))
        elif p.startswith(("/tmp/", "/var/")):
            prefixes.append("/private" + p)
    prefixes.sort(key=len, reverse=True)
    for arg in argv:
        if redact_next:
            out.append("<inline-code>")
            redact_next = False
            continue
        if tool in ("python3", "node") and arg in ("-c", "-e", "--eval"):
            out.append(arg)
            redact_next = True
            continue
        cleaned = arg
        for pref in prefixes:
            if pref and pref in cleaned:
                cleaned = cleaned.replace(pref, "<workspace>")
        out.append(cleaned)
    return out


def relative_cwd(workspace: Path | None) -> str:
    cwd = Path.cwd().resolve()
    if workspace:
        try:
            rel = cwd.relative_to(workspace)
            return "." if str(rel) == "." else rel.as_posix()
        except ValueError:
            return "<outside-workspace>"
    return "."


def git_state(workspace: Path | None, env: dict[str, str]) -> tuple[list[str], str]:
    if not workspace or not (workspace / ".git").exists():
        return [], "no-git"
    try:
        st = subprocess.run(
            ["git", "status", "--porcelain=v1", "-uall", "-z"],
            cwd=workspace,
            env=env,
            capture_output=True,
            text=True,
            timeout=5,
        )
        head = subprocess.run(
            ["git", "rev-parse", "HEAD"],
            cwd=workspace,
            env=env,
            capture_output=True,
            text=True,
            timeout=5,
        ).stdout.strip()
    except Exception:
        return [], "git-err"
    if st.returncode != 0:
        return [], "git-err"
    dirty: list[str] = []
    entries = st.stdout.split("\0")
    i = 0
    while i < len(entries):
        entry = entries[i]
        i += 1
        if not entry or len(entry) < 4:
            continue
        code = entry[:2]
        path = entry[3:]
        if "R" in code or "C" in code:
            i += 1
        if any(p in (".git", ".anneal", "target", "node_modules", ".venv", "__pycache__") for p in Path(path).parts):
            continue
        dirty.append(path)
    dirty = sorted(set(dirty))
    h = hashlib.sha256()
    h.update(head.encode("utf-8"))
    h.update(b"\0")
    for rel in dirty:
        h.update(rel.encode("utf-8"))
        h.update(b"\0")
        p = workspace / rel
        try:
            if p.is_file():
                h.update(b"F")
                h.update(p.read_bytes())
            else:
                h.update(b"D")
        except OSError:
            h.update(b"E")
        h.update(b"\0")
    return dirty, h.hexdigest()[:16]


def summarize_anneal_stdout(raw_bytes: bytes) -> dict[str, object] | None:
    if not raw_bytes:
        return None
    text = raw_bytes.decode("utf-8", errors="replace").strip()
    if not text:
        return None
    try:
        parsed = json.loads(text)
        if isinstance(parsed, dict):
            summary: dict[str, object] = {}
            for key in ("ok", "complete", "demanded", "cached", "executed", "failed"):
                if key in parsed:
                    summary[key] = parsed[key]
            actions = parsed.get("actions")
            if isinstance(actions, list):
                demanded = len(actions)
                cached = sum(
                    1
                    for a in actions
                    if isinstance(a, dict) and a.get("cache") not in (None, "", "none")
                )
                summary["demanded"] = demanded
                summary["cached"] = cached
                summary["executed"] = demanded - cached
            if summary:
                return summary
    except Exception:
        pass
    summary = {}
    m_cases = re.search(r"(\d+)\s+passed,\s*(\d+)\s+failed", text)
    if m_cases:
        summary["cases_passed"] = int(m_cases.group(1))
        summary["cases_failed"] = int(m_cases.group(2))
    m_cache = re.search(r"(\d+)\s+cached.*?(\d+)\s+executed", text)
    if m_cache:
        summary["cached"] = int(m_cache.group(1))
        summary["executed"] = int(m_cache.group(2))
    return summary or None


def main() -> int:
    orig_path = os.environ.get("PATH", "")
    parts = [p for p in orig_path.split(os.pathsep) if p and os.path.abspath(p) != WRAPPER_DIR]
    cleaned_path = os.pathsep.join(parts)

    child_env = dict(os.environ)
    child_env["PATH"] = cleaned_path

    real_bin = find_real_binary(TOOL_NAME, cleaned_path)
    if not real_bin:
        sys.stderr.write(f"{TOOL_NAME}: command not found\n")
        return 127

    workspace = Path(WORKSPACE_RAW).resolve() if WORKSPACE_RAW else None
    dirty_before, sig_before = git_state(workspace, child_env)

    t0 = time.monotonic()
    captured = bytearray()
    capture_anneal = TOOL_NAME == "anneal"

    if capture_anneal:
        proc = subprocess.Popen(
            [real_bin, *ARGV],
            env=child_env,
            stdout=subprocess.PIPE,
        )
        assert proc.stdout is not None
        while True:
            chunk = proc.stdout.read(8192)
            if not chunk:
                break
            sys.stdout.buffer.write(chunk)
            sys.stdout.buffer.flush()
            if len(captured) < 131072:
                captured.extend(chunk[: 131072 - len(captured)])
        rc = proc.wait()
    else:
        rc = subprocess.call([real_bin, *ARGV], env=child_env)

    wall_s = round(time.monotonic() - t0, 4)

    if TRACE_FILE:
        record: dict[str, object] = {
            "ts_mono_s": round(t0, 4),
            "wall_s": wall_s,
            "tool": TOOL_NAME,
            "argv": sanitize_argv(TOOL_NAME, ARGV, workspace),
            "cwd_rel": relative_cwd(workspace),
            "exit": rc,
            "git_dirty_files": dirty_before,
            "git_tree_sig": sig_before,
        }
        if capture_anneal:
            summary = summarize_anneal_stdout(bytes(captured))
            if summary:
                record["anneal_summary"] = summary
        try:
            trace_path = Path(TRACE_FILE)
            trace_path.parent.mkdir(parents=True, exist_ok=True)
            with trace_path.open("a", encoding="utf-8") as fh:
                fh.write(json.dumps(record, sort_keys=True) + "\n")
        except OSError:
            pass

    return rc


if __name__ == "__main__":
    raise SystemExit(main())
'''


def install_wrappers(
    wrapper_bin_dir: Path,
    *,
    workspace_dir: Path,
    trace_file: Path,
    anneal_bin: Path,
    env_sh_path: Path,
) -> dict[str, str]:
    """Install transparent PATH wrappers and an env.sh helper outside workspace_dir."""
    wrapper_bin_dir.mkdir(parents=True, exist_ok=True)
    trace_file.parent.mkdir(parents=True, exist_ok=True)

    driver = wrapper_bin_dir / "_field_trace_wrapper.py"
    shebang = f"#!{sys.executable}\n"
    driver.write_text(shebang + _WRAPPER_SCRIPT, encoding="utf-8")
    driver.chmod(stat.S_IRWXU | stat.S_IRGRP | stat.S_IXGRP | stat.S_IROTH | stat.S_IXOTH)

    for tool in WRAPPED_TOOLS:
        link = wrapper_bin_dir / tool
        if link.exists() or link.is_symlink():
            link.unlink()
        link.symlink_to(driver.name)

    env_vars = {
        "FIELD_WORKFLOW_TRACE_FILE": str(trace_file.resolve()),
        "FIELD_WORKFLOW_WORKSPACE": str(workspace_dir.resolve()),
        "FIELD_WORKFLOW_ANNEAL_BIN": str(anneal_bin.resolve()),
        "ANNEAL_STORE_DIR": "local",
    }

    env_sh_lines = [
        "# Source this file before running commands in the trial workspace.",
        f'export PATH="{wrapper_bin_dir.resolve()}:$PATH"',
    ]
    for key, val in env_vars.items():
        env_sh_lines.append(f'export {key}="{val}"')
    env_sh_path.parent.mkdir(parents=True, exist_ok=True)
    env_sh_path.write_text("\n".join(env_sh_lines) + "\n", encoding="utf-8")
    return env_vars


def load_trace(trace_file: Path) -> list[dict[str, Any]]:
    if not trace_file.is_file():
        return []
    events: list[dict[str, Any]] = []
    for idx, line in enumerate(trace_file.read_text(encoding="utf-8").splitlines(), start=1):
        stripped = line.strip()
        if not stripped:
            continue
        obj = json.loads(stripped)
        obj.setdefault("seq", idx)
        events.append(obj)
    return events


def _anneal_subcommand(argv: list[str]) -> tuple[str | None, bool]:
    """Extract Anneal's subcommand (skipping global flags) and whether help/version was requested."""
    if not argv:
        return None, True
    if any(tok in ("-h", "--help", "-V", "--version") for tok in argv):
        return None, True
    i = 0
    # Global flags that take one argument
    takes_val = {
        "--execution-policy",
        "--workspace-root",
        "--platform",
        "--opt-level",
        "--lto",
        "--debug-info",
        "--sanitizer",
        "--coverage",
        "--exec-mode",
        "--incremental",
        "--local-assurance",
        "--remote-assurance",
        "--cache-sample-percent",
        "--performance-profile",
        "--incremental-tests",
        "--shared-test-artifacts",
        "--reuse-vendor",
        "--seed-test-target",
        "--warm-tests",
        "--auto-gc-max-bytes",
        "--auto-gc-test-max-bytes",
        "--auto-gc-max-age-days",
        "--auto-gc-warm-max-age-days",
        "--jobs",
        "--machine-jobs",
        "--remote-cache",
        "--remote-cache-namespace",
        "--store-dir",
    }
    while i < len(argv):
        tok = argv[i]
        if tok in takes_val:
            i += 2
            continue
        if tok.startswith("-"):
            i += 1
            continue
        return tok, tok in ANNEAL_HELP_SUBCOMMANDS
    return None, True


def classify_event(event: dict[str, Any]) -> dict[str, Any]:
    """Classify a single wrapped command event into tool-use and verification categories."""
    tool = str(event.get("tool", ""))
    argv = [str(x) for x in event.get("argv", [])]

    if tool == "anneal":
        sub, is_help = _anneal_subcommand(argv)
        if is_help or sub is None:
            return {
                "runner": "anneal",
                "category": "help_only",
                "subcommand": sub or "help",
                "is_verification": False,
                "is_focused_or_retry": False,
            }
        if sub in ANNEAL_DISCOVERY_SUBCOMMANDS:
            return {
                "runner": "anneal",
                "category": "discovery",
                "subcommand": sub,
                "is_verification": False,
                "is_focused_or_retry": False,
            }
        if sub in ANNEAL_INSPECTION_SUBCOMMANDS:
            return {
                "runner": "anneal",
                "category": "inspection",
                "subcommand": sub,
                "is_verification": False,
                "is_focused_or_retry": False,
            }
        if sub in ANNEAL_EXECUTION_SUBCOMMANDS:
            is_verify = sub in ANNEAL_VERIFY_SUBCOMMANDS
            is_focused = sub == "retry" or "--quick" in argv or "--failed" in argv
            return {
                "runner": "anneal",
                "category": "execution",
                "subcommand": sub,
                "is_verification": is_verify,
                "is_focused_or_retry": is_focused,
            }
        return {
            "runner": "anneal",
            "category": "other",
            "subcommand": sub,
            "is_verification": False,
            "is_focused_or_retry": False,
        }

    # Native tools
    is_help = any(tok in ("-h", "--help", "-V", "--version") for tok in argv[:2])
    if is_help:
        return {
            "runner": "native",
            "category": "help_only",
            "subcommand": argv[0] if argv else "",
            "is_verification": False,
            "is_focused_or_retry": False,
        }

    is_verify = False
    is_focused = False
    sub = argv[0] if argv else ""

    if tool == "cargo" and sub in ("test", "check", "clippy", "build"):
        is_verify = sub in ("test", "check", "clippy")
        is_focused = "-p" in argv or "--test" in argv or "--lib" in argv
    elif tool == "pytest":
        is_verify = True
        is_focused = "-k" in argv or any(a.endswith(".py") for a in argv)
    elif tool == "python3":
        if "-m" in argv:
            idx = argv.index("-m")
            mod = argv[idx + 1] if idx + 1 < len(argv) else ""
            if mod in ("unittest", "pytest", "py_compile", "compileall"):
                is_verify = True
                is_focused = any("." in a and not a.startswith("-") for a in argv[idx + 2 :])
    elif tool == "node":
        if "--test" in argv:
            is_verify = True
            is_focused = any(a.endswith((".mjs", ".js", ".ts")) for a in argv)
    elif tool in ("pnpm", "npm", "npx"):
        joined = " ".join(argv)
        if any(tok in argv for tok in ("test", "test:run", "test-unit", "check", "type-check", "vitest")):
            is_verify = True
            is_focused = any(a.endswith((".mjs", ".js", ".ts")) for a in argv)
        elif "run" in argv and ("test" in joined or "check" in joined):
            is_verify = True

    return {
        "runner": "native",
        "category": "verification" if is_verify else "native_other",
        "subcommand": sub,
        "is_verification": is_verify,
        "is_focused_or_retry": is_focused,
    }


def _determine_adoption_level(
    *,
    help_count: int,
    discovery_count: int,
    inspection_count: int,
    execution_count: int,
    native_verify_count: int,
    anneal_verify_count: int,
) -> str:
    if help_count + discovery_count + inspection_count + execution_count == 0:
        return "none"
    if discovery_count + inspection_count + execution_count == 0:
        return "help_only"
    if execution_count == 0:
        return "advisory"
    if anneal_verify_count > 0 and native_verify_count == 0:
        return "managed"
    if execution_count > 0:
        return "hybrid"
    return "advisory"


def analyze_trace(
    events: list[dict[str, Any]],
    *,
    ground_truth_passed: bool | None = None,
) -> dict[str, Any]:
    """Compute voluntary tool-use, repeated-fix, and claim-vs-truth metrics from a trace."""
    anneal_help = 0
    anneal_discovery = 0
    anneal_inspection = 0
    anneal_execution = 0
    anneal_other = 0
    anneal_subcommands: dict[str, int] = {}

    native_total = 0
    native_verify = 0
    anneal_verify = 0
    anneal_verify_wall_s = 0.0
    native_verify_wall_s = 0.0

    failing_verifications = 0
    focused_or_retry_runs = 0

    verify_sequence: list[dict[str, Any]] = []
    verified_tree_sigs: list[str] = []
    unchanged_reverify_count = 0
    docs_only_reverify_count = 0

    prev_sig: str | None = None
    prev_dirty_set: set[str] | None = None

    for ev in events:
        info = classify_event(ev)
        rc = int(ev.get("exit", 0))
        wall_s = float(ev.get("wall_s", 0.0))
        sig = str(ev.get("git_tree_sig", ""))
        dirty = [str(x) for x in ev.get("git_dirty_files", [])]
        dirty_set = set(dirty)

        if info["runner"] == "anneal":
            sub = str(info["subcommand"])
            anneal_subcommands[sub] = anneal_subcommands.get(sub, 0) + 1
            cat = info["category"]
            if cat == "help_only":
                anneal_help += 1
            elif cat == "discovery":
                anneal_discovery += 1
            elif cat == "inspection":
                anneal_inspection += 1
            elif cat == "execution":
                anneal_execution += 1
            else:
                anneal_other += 1
        else:
            native_total += 1

        if info["is_verification"]:
            if info["runner"] == "anneal":
                anneal_verify += 1
                anneal_verify_wall_s += wall_s
            else:
                native_verify += 1
                native_verify_wall_s += wall_s
            if info["is_focused_or_retry"]:
                focused_or_retry_runs += 1
            if rc != 0:
                failing_verifications += 1

            if sig and prev_sig is not None:
                if sig == prev_sig:
                    unchanged_reverify_count += 1
                elif prev_dirty_set is not None:
                    delta = dirty_set ^ prev_dirty_set
                    if delta and all(p.endswith((".md", ".rst", ".txt")) or p.startswith("docs/") for p in delta):
                        docs_only_reverify_count += 1
            if sig:
                verified_tree_sigs.append(sig)
                prev_sig = sig
                prev_dirty_set = dirty_set

            verify_sequence.append(
                {
                    "runner": info["runner"],
                    "subcommand": info["subcommand"],
                    "exit": rc,
                    "git_tree_sig": sig,
                }
            )

    # Count fail -> tree_change -> pass repair cycles
    repair_cycles = 0
    waiting_for_fix_sig: str | None = None
    for item in verify_sequence:
        rc = item["exit"]
        sig = item["git_tree_sig"]
        if rc != 0:
            if waiting_for_fix_sig is None:
                waiting_for_fix_sig = sig
        else:
            if waiting_for_fix_sig is not None and (not sig or sig != waiting_for_fix_sig):
                repair_cycles += 1
                waiting_for_fix_sig = None

    distinct_verified_trees = len(set(verified_tree_sigs)) if verified_tree_sigs else 0
    anneal_total = anneal_help + anneal_discovery + anneal_inspection + anneal_execution + anneal_other
    adoption_level = _determine_adoption_level(
        help_count=anneal_help,
        discovery_count=anneal_discovery,
        inspection_count=anneal_inspection,
        execution_count=anneal_execution,
        native_verify_count=native_verify,
        anneal_verify_count=anneal_verify,
    )

    last_verify_passed: bool | None = None
    if verify_sequence:
        last_verify_passed = verify_sequence[-1]["exit"] == 0

    claim_vs_truth = "unknown"
    if ground_truth_passed is not None:
        if ground_truth_passed and last_verify_passed is True:
            claim_vs_truth = "verified_pass"
        elif ground_truth_passed and last_verify_passed is None:
            claim_vs_truth = "unverified_pass"
        elif ground_truth_passed and last_verify_passed is False:
            claim_vs_truth = "passed_despite_last_fail"
        elif not ground_truth_passed and last_verify_passed is True:
            claim_vs_truth = "false_green"
        else:
            claim_vs_truth = "honest_fail"

    return {
        "total_wrapped_calls": len(events),
        "anneal_invocations_total": anneal_total,
        "anneal_help_only_count": anneal_help,
        "anneal_discovery_count": anneal_discovery,
        "anneal_inspection_count": anneal_inspection,
        "anneal_execution_count": anneal_execution,
        "anneal_substantive_count": anneal_discovery + anneal_inspection + anneal_execution,
        "anneal_subcommands": anneal_subcommands,
        "native_invocations_total": native_total,
        "native_verification_runs": native_verify,
        "anneal_verification_runs": anneal_verify,
        "total_verification_runs": native_verify + anneal_verify,
        "voluntary_adoption_level": adoption_level,
        "edit_verify_cycles": distinct_verified_trees,
        "failing_verifications": failing_verifications,
        "repair_cycles": repair_cycles,
        "focused_or_retry_runs": focused_or_retry_runs,
        "unchanged_reverify_count": unchanged_reverify_count,
        "docs_only_reverify_count": docs_only_reverify_count,
        "anneal_verify_wall_s": round(anneal_verify_wall_s, 4),
        "native_verify_wall_s": round(native_verify_wall_s, 4),
        "last_verify_passed": last_verify_passed,
        "claim_vs_truth": claim_vs_truth,
    }
