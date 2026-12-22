#!/usr/bin/env python3
"""CI-usable runner for graduated survey repositories: Anneal adoption + native parity.

Reuses pinned `github_repository` declarations in
`scripts/fixtures/corpus/survey/sources/BUILD.anneal`, runs declarative
`anneal scenario` workflows (baseline, semantic fault, recovery, clean-vs-warm
parity), and cross-checks isolated native test executions on the exact same
locked upstream source and semantic fault.

Commands:
    python3 -B scripts/outcome-adoption/run.py validate
    python3 -B scripts/outcome-adoption/run.py list
    python3 -B scripts/outcome-adoption/run.py inventory --write
    python3 -B scripts/outcome-adoption/run.py inventory --check
    python3 -B scripts/outcome-adoption/run.py run --anneal target/outcomes/before/anneal \\
        --scratch-dir target/outcomes/adoption/work --max-scratch-mib 750 \\
        --jsonl docs/benchmarks/outcome-adoption.jsonl
    python3 -B scripts/outcome-adoption/run.py report docs/benchmarks/outcome-adoption.jsonl
"""

from __future__ import annotations

import argparse
import errno
import hashlib
import json
import os
import platform
import re
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parents[1]
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import inventory as grad_inv  # noqa: E402
import parsers as grad_parsers  # noqa: E402

DEFAULT_ANNEAL = REPO_ROOT / "target" / "outcomes" / "before" / "anneal"
DEFAULT_SCRATCH = REPO_ROOT / "target" / "outcomes" / "adoption" / "work"
DEFAULT_MAX_SCRATCH_MIB = 750
DEFAULT_TIMEOUT_S = 300


@dataclass
class BoundedResult:
    rc: int
    stdout: str
    stderr: str
    wall_ms: int
    peak_bytes: int
    over_budget: bool = False
    timed_out: bool = False


def force_rmtree(path: Path, *, retries: int = 8, delay_s: float = 0.05) -> None:
    """Remove `path` recursively, handling read-only entries and late teardown writes."""
    def onexc(func, p, exc):
        if isinstance(exc, FileNotFoundError) or getattr(exc, "errno", None) == errno.ENOENT:
            return
        try:
            parent = os.path.dirname(p)
            if parent:
                os.chmod(parent, 0o700)
            if not os.path.islink(p):
                os.chmod(p, 0o700)
        except OSError:
            pass
        try:
            func(p)
        except FileNotFoundError:
            pass

    for attempt in range(retries):
        if not path.exists() and not path.is_symlink():
            return
        try:
            shutil.rmtree(path, onexc=onexc)
            return
        except FileNotFoundError:
            return
        except OSError as exc:
            if exc.errno in (errno.ENOTEMPTY, errno.EEXIST, errno.EBUSY, errno.ENOENT):
                if attempt + 1 < retries:
                    time.sleep(delay_s * (attempt + 1))
                    continue
            raise


def make_tree_writable(path: Path) -> None:
    """Restore user write permission on materialized scratch checkouts (preserving +x)."""
    for root, _dirs, files in os.walk(path, followlinks=False):
        try:
            os.chmod(root, os.stat(root).st_mode | 0o700)
        except OSError:
            pass
        for name in files:
            fp = Path(root) / name
            if not fp.is_symlink():
                try:
                    os.chmod(fp, fp.lstat().st_mode | 0o200)
                except OSError:
                    pass


def dir_size_bytes(path: Path) -> int:
    total = 0
    if not path.exists():
        return 0
    for root, _dirs, files in os.walk(path, followlinks=False):
        for name in files:
            try:
                meta = (Path(root) / name).lstat()
            except OSError:
                continue
            if stat.S_ISREG(meta.st_mode):
                total += meta.st_size
    return total


def _terminate_process_group(pgid: int, proc: subprocess.Popen[str]) -> tuple[str, str]:
    """Terminate an entire process group and wait until descendants exit."""
    stdout = stderr = ""
    try:
        os.killpg(pgid, signal.SIGTERM)
    except (ProcessLookupError, PermissionError):
        pass
    try:
        stdout, stderr = proc.communicate(timeout=5)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(pgid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass
        try:
            stdout, stderr = proc.communicate(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            stdout, stderr = proc.communicate()
    # Ensure no orphaned grandchild in the session keeps writing to scratch
    # after the session leader has exited. On macOS, signaling an already-exited
    # or zombie process group can raise PermissionError (EPERM) as well as ESRCH.
    try:
        os.killpg(pgid, signal.SIGKILL)
    except (ProcessLookupError, PermissionError):
        pass
    deadline = time.monotonic() + 2.0
    while time.monotonic() < deadline:
        try:
            os.killpg(pgid, 0)
        except (ProcessLookupError, PermissionError):
            break
        time.sleep(0.05)
    return stdout or "", stderr or ""


def run_bounded(
    cmd: list[str],
    *,
    cwd: Path,
    env: dict[str, str],
    timeout_s: float,
    watch: Path,
    budget_bytes: int | None,
    interval_s: float = 0.5,
) -> BoundedResult:
    start = time.monotonic()
    peak = dir_size_bytes(watch)
    over = timed_out = False
    stdout = stderr = ""
    with subprocess.Popen(
        cmd,
        cwd=cwd,
        env=env,
        text=True,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        start_new_session=True,
    ) as proc:
        pgid = proc.pid
        try:
            while True:
                remaining = timeout_s - (time.monotonic() - start)
                if remaining <= 0:
                    timed_out = True
                    break
                try:
                    stdout, stderr = proc.communicate(timeout=min(remaining, interval_s))
                    break
                except subprocess.TimeoutExpired:
                    peak = max(peak, dir_size_bytes(watch))
                    if budget_bytes is not None and peak > budget_bytes:
                        over = True
                        break
            if over or timed_out:
                stdout, stderr = _terminate_process_group(pgid, proc)
        finally:
            if proc.poll() is None:
                _terminate_process_group(pgid, proc)
            else:
                try:
                    os.killpg(pgid, signal.SIGKILL)
                except (ProcessLookupError, PermissionError):
                    pass
    peak = max(peak, dir_size_bytes(watch))
    if budget_bytes is not None and peak > budget_bytes:
        over = True
    return BoundedResult(
        rc=124 if timed_out else (137 if over else proc.returncode),
        stdout=stdout or "",
        stderr=stderr or "",
        wall_ms=round((time.monotonic() - start) * 1000),
        peak_bytes=peak,
        over_budget=over,
        timed_out=timed_out,
    )


def parse_shard(value: str | None) -> tuple[int, int] | None:
    if value is None:
        return None
    m = re.fullmatch(r"(\d+)/(\d+)", value)
    if not m or not 1 <= int(m.group(1)) <= int(m.group(2)):
        raise argparse.ArgumentTypeError(f"shard must be K/N with 1 <= K <= N, got {value!r}")
    return int(m.group(1)), int(m.group(2))


def select_entries(
    entries: list[dict[str, Any]],
    *,
    only: str | None = None,
    ecosystem: str | None = None,
    rule: str | None = None,
    shard: tuple[int, int] | None = None,
) -> list[dict[str, Any]]:
    items = list(entries)
    if only:
        wanted = [x.strip() for x in only.split(",") if x.strip()]
        known = {e["id"] for e in entries}
        unknown = sorted(set(wanted) - known)
        if unknown:
            raise grad_inv.GraduateCatalogError(f"unknown graduate id(s): {unknown}")
        wanted_set = set(wanted)
        items = [e for e in items if e["id"] in wanted_set]
    if ecosystem:
        eco_set = {x.strip().lower() for x in ecosystem.split(",") if x.strip()}
        items = [e for e in items if e["native_parity"]["ecosystem"].lower() in eco_set]
    if rule:
        rule_set = {x.strip().lower() for x in rule.split(",") if x.strip()}
        items = [e for e in items if rule_set & {r.lower() for r in e["rules"]}]
    if shard is not None:
        k, n = shard
        items = [it for idx, it in enumerate(items) if idx % n == k - 1]
    return items


def _pin_block(build_text: str, target_name: str) -> str:
    for match in re.finditer(r"github_repository\s*\((.*?)\n\)", build_text, re.DOTALL):
        if re.search(rf'\bname\s*=\s*"{re.escape(target_name)}"', match.group(1)):
            return match.group(0)
    raise grad_inv.GraduateCatalogError(f"missing github_repository {target_name!r}")


def _scratch_git(ws: Path, env: dict[str, str], *args: str) -> None:
    cmd = [
        "git",
        "-c", "core.hooksPath=/dev/null",
        "-c", "core.fsmonitor=false",
        "-c", "commit.gpgsign=false",
        "-c", "init.defaultBranch=main",
        "-c", "user.name=anneal-adoption",
        "-c", "user.email=adoption@example.invalid",
        *args,
    ]
    git_env = dict(
        env,
        GIT_AUTHOR_DATE="2000-01-01T00:00:00Z",
        GIT_COMMITTER_DATE="2000-01-01T00:00:00Z",
    )
    subprocess.run(cmd, cwd=ws, env=git_env, check=True, capture_output=True, timeout=60)


def summarize_verify_obs(obs: dict[str, Any]) -> dict[str, Any]:
    actions = obs.get("actions") or []
    total_cases = sum((a.get("cases") or {}).get("total", 0) for a in actions)
    failed_cases = sum((a.get("cases") or {}).get("failed", 0) for a in actions)
    skipped_cases = sum((a.get("cases") or {}).get("skipped", 0) for a in actions)
    failed_actions = [a["action"] for a in actions if a.get("code") != "ok"]
    summary = obs.get("summary") or {}
    return {
        "ok": obs.get("ok"),
        "complete": obs.get("complete"),
        "mode": obs.get("mode"),
        "wall_ms": obs.get("wall_ms"),
        "targets_count": len(obs.get("targets") or []),
        "actions_count": len(actions),
        "executed": summary.get("executed", 0),
        "local_hits": summary.get("local_hits", 0),
        "remote_hits": summary.get("remote_hits", 0),
        "skipped": summary.get("skipped", 0),
        "cases_total": total_cases,
        "cases_failed": failed_cases,
        "cases_skipped": skipped_cases,
        "failed_actions": failed_actions,
        "native_checks_count": obs.get("native_checks_count", 0),
    }


def summarize_anneal_report(report: dict[str, Any], exit_code: int, wall_ms: int) -> dict[str, Any]:
    baseline_obs = fault_obs = parity_obs = None
    steps_out: list[dict[str, Any]] = []
    for step in report.get("steps") or []:
        det = step.get("details") or {}
        row: dict[str, Any] = {
            "index": step.get("index"),
            "name": step.get("name"),
            "kind": step.get("kind"),
            "status": step.get("status"),
            "ok": step.get("ok"),
            "wall_ms": step.get("wall_ms"),
        }
        if step.get("mismatches"):
            row["mismatches"] = step["mismatches"]
        if "verify" in det:
            vs = summarize_verify_obs(det["verify"])
            row["verify"] = vs
            if baseline_obs is None and vs.get("mode") == "full" and vs.get("ok"):
                baseline_obs = vs
            elif vs.get("ok") is False and fault_obs is None:
                fault_obs = vs
        elif "warm" in det and "clean" in det:
            p_row = {
                "parity_ok": det.get("parity_ok"),
                "warm": summarize_verify_obs(det["warm"]),
                "clean": summarize_verify_obs(det["clean"]),
            }
            row["parity"] = p_row
            parity_obs = p_row
        steps_out.append(row)

    complete = bool(
        baseline_obs
        and baseline_obs["complete"]
        and baseline_obs["cases_total"] > 0
        and baseline_obs["cases_failed"] == 0
        and fault_obs
        and fault_obs["complete"]
        and fault_obs["mode"] == "affected"
        and fault_obs["cases_failed"] > 0
        and fault_obs["failed_actions"]
        and parity_obs
        and parity_obs["parity_ok"]
        and parity_obs["warm"]["local_hits"] > 0
        and all(side["ok"] and side["complete"] for side in (parity_obs["warm"], parity_obs["clean"]))
        and all(step.get("ok") is True for step in steps_out)
    )
    out: dict[str, Any] = {
        "ok": report.get("ok") is True and exit_code == 0 and complete,
        "exit_code": exit_code,
        "wall_ms": report.get("wall_ms", wall_ms),
        "outer_wall_ms": wall_ms,
        "baseline": baseline_obs,
        "fault": fault_obs,
        "parity": parity_obs,
        "steps": steps_out,
    }
    if report.get("error"):
        out["error"] = report["error"]
    elif not complete and report.get("ok"):
        out["error"] = "Missing required baseline, fault, or clean-vs-warm evidence"
    return out


def _apply_edit(checkout: Path, edit: dict[str, Any]) -> tuple[Path, str]:
    target = checkout / edit["path"]
    original = target.read_text(encoding="utf-8")
    if "content" in edit:
        target.write_text(edit["content"], encoding="utf-8")
        return target, original
    old, new = edit["replace"], edit["with"]
    count = original.count(old)
    expected = int(edit.get("expected_matches", 1))
    if count != expected:
        raise RuntimeError(
            f"edit on {edit['path']} matched {count} time(s), expected {expected}"
        )
    target.write_text(original.replace(old, new, expected), encoding="utf-8")
    return target, original


def _resolve_native_test_argv(checkout: Path, raw_argv: list[str]) -> list[str]:
    argv = list(raw_argv)
    if argv and argv[0].startswith(".venv/"):
        # Do NOT .resolve() the .venv/bin/python symlink — Python relies on
        # argv[0] remaining inside `.venv/bin/` to discover `pyvenv.cfg`.
        argv[0] = str(checkout.resolve() / argv[0])
    return argv


def _wrap_native_test_cmd(
    argv: list[str],
    *,
    work_dir: Path,
    isolation: str,
    allow_loopback: bool,
) -> tuple[list[str], str, Path | None]:
    use_seatbelt = (
        isolation == "seatbelt"
        or (isolation == "auto" and sys.platform == "darwin" and shutil.which("sandbox-exec") is not None)
    )
    if use_seatbelt:
        sb = shutil.which("sandbox-exec")
        if not sb:
            raise RuntimeError("sandbox-exec requested but not found on host")
        profile_text = grad_parsers.build_seatbelt_profile(
            [work_dir], allow_loopback=allow_loopback
        )
        profile_path = work_dir / "native-test.sb"
        profile_path.write_text(profile_text, encoding="utf-8")
        return [sb, "-f", str(profile_path), *argv], "seatbelt", profile_path
    return list(argv), "env_only", None


def run_anneal_phase(
    entry: dict[str, Any],
    *,
    anneal_bin: Path,
    scratch_root: Path,
    budget_bytes: int,
    timeout_s: int,
    jobs: int,
    debug_info: str,
) -> tuple[dict[str, Any], int]:
    phase_dir = Path(
        tempfile.mkdtemp(prefix=f"anneal-{entry['id']}-", dir=scratch_root.resolve())
    )
    try:
        env = grad_parsers.isolated_env(phase_dir, include_anneal_manifest=True)
        cmd = [
            str(anneal_bin.resolve()),
            "--store-dir", env["ANNEAL_STORE_DIR"],
            "--debug-info", debug_info,
            "--jobs", str(jobs),
            "scenario",
            entry["scenario"],
            "--json",
        ]
        res = run_bounded(
            cmd,
            cwd=REPO_ROOT,
            env=env,
            timeout_s=timeout_s,
            watch=scratch_root,
            budget_bytes=budget_bytes,
        )
        if res.over_budget:
            return (
                {
                    "ok": False,
                    "exit_code": res.rc,
                    "wall_ms": res.wall_ms,
                    "error": f"Anneal scratch exceeded budget ({res.peak_bytes / 1048576:.1f} MiB)",
                    "steps": [],
                },
                res.peak_bytes,
            )
        if res.timed_out:
            return (
                {
                    "ok": False,
                    "exit_code": res.rc,
                    "wall_ms": res.wall_ms,
                    "error": f"Anneal scenario timed out after {timeout_s}s",
                    "steps": [],
                },
                res.peak_bytes,
            )
        raw = res.stdout.strip()
        if raw.startswith("{"):
            report = json.loads(raw)
        else:
            report = {"ok": False, "error": (res.stderr or raw)[-1000:], "steps": []}
        return summarize_anneal_report(report, res.rc, res.wall_ms), res.peak_bytes
    finally:
        force_rmtree(phase_dir)


def run_native_phase(
    entry: dict[str, Any],
    *,
    anneal_bin: Path,
    survey_build_text: str,
    scratch_root: Path,
    budget_bytes: int,
    timeout_s: int,
    isolation: str,
) -> tuple[dict[str, Any], int]:
    np = entry["native_parity"]
    tname = entry["source_targets"][0][3:]
    phase_dir = Path(
        tempfile.mkdtemp(prefix=f"native-{entry['id']}-", dir=scratch_root.resolve())
    )
    peak_bytes = 0
    try:
        env = grad_parsers.isolated_env(phase_dir, include_anneal_manifest=True)
        wrap = phase_dir / "wrap"
        wrap.mkdir()
        (wrap / "anneal.toml").write_text("# native materialization wrapper\n", encoding="utf-8")
        (wrap / ".gitignore").write_text("/checkout/\n/.anneal/\n", encoding="utf-8")
        (wrap / "BUILD.anneal").write_text(
            _pin_block(survey_build_text, tname)
            + '\n\ncommand_test(\n    name = "checkout",\n'
            + f'    deps = {{"//:{tname}": "checkout"}},\n'
            + '    cmd = "exit 1",\n)\n',
            encoding="utf-8",
        )
        _scratch_git(wrap, env, "init", "-q")
        _scratch_git(wrap, env, "add", "-A")
        _scratch_git(wrap, env, "commit", "-q", "-m", "materialize")

        mat = run_bounded(
            [
                str(anneal_bin.resolve()),
                "--store-dir", env["ANNEAL_STORE_DIR"],
                "--workspace-root", str(wrap),
                "materialize", "//:checkout",
            ],
            cwd=wrap,
            env=env,
            timeout_s=timeout_s,
            watch=scratch_root,
            budget_bytes=budget_bytes,
        )
        peak_bytes = max(peak_bytes, mat.peak_bytes)
        if mat.rc != 0 or mat.over_budget or mat.timed_out:
            return (
                {
                    "ok": False,
                    "error": f"materialize failed (rc={mat.rc}, over={mat.over_budget}): {(mat.stderr or mat.stdout)[-400:]}",
                },
                peak_bytes,
            )

        checkout = phase_dir / "checkout"
        shutil.move(str(wrap / "checkout"), str(checkout))
        make_tree_writable(checkout)
        # Free the Anneal materialization store/wrapper immediately before native setup!
        force_rmtree(wrap)
        force_rmtree(Path(env["ANNEAL_STORE_DIR"]))
        Path(env["ANNEAL_STORE_DIR"]).mkdir(parents=True, exist_ok=True)

        # Apply optional reviewed native setup patches and edits (never arbitrary scripts).
        for patch_rel in np.get("setup_patches") or []:
            patch_path = (REPO_ROOT / patch_rel).resolve()
            subprocess.run(
                ["git", "apply", "--whitespace=nowarn", str(patch_path)],
                cwd=checkout,
                env=env,
                check=True,
                capture_output=True,
                timeout=60,
            )
        for sedit in np.get("setup_edits") or []:
            _apply_edit(checkout, sedit)

        # Prevent native Cargo from walking up into an enclosing Cargo workspace
        # when scratch lives under `<repo>/target/...`.
        if np.get("ecosystem") == "rust":
            cargo_toml = checkout / "Cargo.toml"
            if cargo_toml.is_file():
                ctext = cargo_toml.read_text(encoding="utf-8")
                if "[workspace]" not in ctext:
                    cargo_toml.write_text(ctext + "\n[workspace]\n", encoding="utf-8")

        native_env = dict(env)
        native_env["UV_PROJECT_ENVIRONMENT"] = str(checkout / ".venv")
        for k, v in (np.get("env") or {}).items():
            native_env[k] = v

        setup_records: list[dict[str, Any]] = []
        for idx, argv in enumerate(np.get("setup_commands") or []):
            sres = run_bounded(
                list(argv),
                cwd=checkout,
                env=native_env,
                timeout_s=timeout_s,
                watch=scratch_root,
                budget_bytes=budget_bytes,
            )
            peak_bytes = max(peak_bytes, sres.peak_bytes)
            setup_records.append({"argv": list(argv), "rc": sres.rc, "wall_ms": sres.wall_ms})
            if sres.rc != 0 or sres.over_budget or sres.timed_out:
                return (
                    {
                        "ok": False,
                        "setup": setup_records,
                        "error": f"native setup[{idx}] failed (rc={sres.rc}, over={sres.over_budget}): {(sres.stderr or sres.stdout)[-500:]}",
                    },
                    peak_bytes,
                )

        test_argv = _resolve_native_test_argv(checkout, np["test_command"])
        wrapped_argv, iso_used, _ = _wrap_native_test_cmd(
            test_argv,
            work_dir=phase_dir,
            isolation=isolation,
            allow_loopback=bool(np.get("allow_loopback", False)),
        )
        parser_name = np["parser"]

        def _run_test_once() -> dict[str, Any]:
            nonlocal peak_bytes
            tres = run_bounded(
                wrapped_argv,
                cwd=checkout,
                env=native_env,
                timeout_s=timeout_s,
                watch=scratch_root,
                budget_bytes=budget_bytes,
            )
            peak_bytes = max(peak_bytes, tres.peak_bytes)
            combined = tres.stdout + "\n" + tres.stderr
            counts = grad_parsers.parse_native_output(parser_name, combined)
            row: dict[str, Any] = {
                "ok": tres.rc == 0 and not tres.over_budget and not tres.timed_out,
                "exit_code": tres.rc,
                "wall_ms": tres.wall_ms,
                "over_budget": tres.over_budget,
                "timed_out": tres.timed_out,
                "cases": counts.to_dict(),
            }
            if tres.over_budget or tres.timed_out or not counts.parsed:
                row["tail"] = combined[-600:]
            return row

        clean = _run_test_once()
        # Inject the exact same semantic bug, test, then revert byte-for-byte and retest.
        fault_path, original_text = _apply_edit(checkout, np["fault_edit"])
        try:
            fault = _run_test_once()
        finally:
            fault_path.write_text(original_text, encoding="utf-8")
        recovery = _run_test_once()

        native_ok = bool(
            clean["ok"]
            and clean["cases"]["parsed"]
            and clean["cases"]["total"] > 0
            and clean["cases"]["failed"] == 0
            and not fault["ok"]
            and fault["cases"]["parsed"]
            and fault["cases"]["failed"] > 0
            and recovery["ok"]
            and recovery["cases"]["parsed"]
            and recovery["cases"]["total"] == clean["cases"]["total"]
            and recovery["cases"]["failed"] == 0
        )
        return (
            {
                "ok": native_ok,
                "isolation": iso_used,
                "allow_loopback": bool(np.get("allow_loopback", False)),
                "setup": setup_records,
                "test_command": test_argv,
                "clean": clean,
                "fault": fault,
                "recovery": recovery,
            },
            peak_bytes,
        )
    finally:
        force_rmtree(phase_dir)


def compute_parity(
    anneal: dict[str, Any],
    native: dict[str, Any] | None,
    expected_case_delta: int = 0,
) -> dict[str, Any]:
    a_base = anneal.get("baseline") or {}
    a_fault = anneal.get("fault") or {}
    a_par = anneal.get("parity") or {}
    anneal_total = int(a_base.get("cases_total") or 0)
    anneal_skipped = int(a_base.get("cases_skipped") or 0)
    anneal_active = max(0, anneal_total - anneal_skipped)
    anneal_fault_failed = int(a_fault.get("cases_failed") or 0)
    if native is None:
        return {
            "native_skipped": True,
            "anneal_clean_cases": anneal_total,
            "anneal_active_cases": anneal_active,
            "anneal_skipped_cases": anneal_skipped,
            "anneal_fault_failed_cases": anneal_fault_failed,
            "ok": bool(anneal.get("ok")),
        }
    n_clean = native.get("clean") or {}
    n_fault = native.get("fault") or {}
    n_rec = native.get("recovery") or {}
    nc = n_clean.get("cases") or {}
    nf = n_fault.get("cases") or {}
    nr = n_rec.get("cases") or {}

    clean_verdict_match = bool(a_base.get("ok") is True and n_clean.get("ok") is True)
    native_total = int(nc.get("total") or 0)
    native_skipped = int(nc.get("skipped") or 0)
    native_active = max(0, native_total - native_skipped)
    case_delta = anneal_total - native_total
    active_case_delta = anneal_active - native_active
    skipped_case_delta = anneal_skipped - native_skipped
    # Active (non-skipped) case counts must match strictly; `expected_case_delta`
    # only permits declared differences in skipped counts (e.g. nightly-ignored tests).
    clean_active_cases_match = bool(
        anneal_active > 0 and native_active > 0 and anneal_active == native_active
    )
    clean_cases_match = bool(
        clean_active_cases_match
        and skipped_case_delta == expected_case_delta
        and case_delta == expected_case_delta
    )
    fault_verdict_match = bool(
        a_fault.get("ok") is False
        and n_fault.get("ok") is False
        and anneal_fault_failed > 0
        and int(nf.get("failed") or 0) > 0
    )
    recovery_match = bool(
        a_par.get("parity_ok") is True
        and n_rec.get("ok") is True
        and int(nr.get("failed") or 0) == 0
        and int(nr.get("total") or 0) == native_total
        and int(nr.get("skipped") or 0) == native_skipped
    )
    return {
        "native_skipped": False,
        "clean_verdict_match": clean_verdict_match,
        "clean_active_cases_match": clean_active_cases_match,
        "clean_cases_match": clean_cases_match,
        "anneal_clean_cases": anneal_total,
        "native_clean_cases": native_total,
        "anneal_active_cases": anneal_active,
        "native_active_cases": native_active,
        "anneal_skipped_cases": anneal_skipped,
        "native_skipped_cases": native_skipped,
        "active_case_delta": active_case_delta,
        "skipped_case_delta": skipped_case_delta,
        "case_delta": case_delta,
        "expected_case_delta": expected_case_delta,
        "fault_verdict_match": fault_verdict_match,
        "anneal_fault_failed_cases": anneal_fault_failed,
        "native_fault_failed_cases": int(nf.get("failed") or 0),
        "recovery_match": recovery_match,
        "ok": bool(
            anneal.get("ok")
            and native.get("ok")
            and clean_verdict_match
            and clean_active_cases_match
            and clean_cases_match
            and fault_verdict_match
            and recovery_match
        ),
    }


def build_metadata(
    catalog: dict[str, Any],
    anneal_bin: Path,
    *,
    max_scratch_mib: int,
    jobs: int,
    debug_info: str,
    native_isolation: str,
    skip_native: bool,
) -> dict[str, Any]:
    wrapper = anneal_bin.parent / "anneal-rustc-wrapper"
    manifest_env = os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST")
    manifest_sha = (
        grad_inv.sha256_file(Path(manifest_env))
        if manifest_env and Path(manifest_env).is_file()
        else None
    )
    return {
        "record_type": "outcome_adoption_metadata",
        "version": 1,
        "cohort": "graduates",
        "platform": platform.platform(),
        "machine": platform.machine(),
        "python": platform.python_version(),
        "cpu_count": os.cpu_count(),
        "anneal_binary_rel": (
            anneal_bin.resolve().relative_to(REPO_ROOT.resolve()).as_posix()
            if anneal_bin.resolve().is_relative_to(REPO_ROOT.resolve())
            else anneal_bin.name
        ),
        "anneal_sha256": grad_inv.sha256_file(anneal_bin),
        "wrapper_sha256": grad_inv.sha256_file(wrapper) if wrapper.is_file() else None,
        "toolchain_manifest_name": Path(manifest_env).name if manifest_env else None,
        "toolchain_manifest_sha256": manifest_sha,
        "integration_count": len(catalog["integrations"]),
        "max_scratch_mib": max_scratch_mib,
        "jobs": jobs,
        "debug_info": debug_info,
        "native_isolation": native_isolation,
        "skip_native": skip_native,
        "fixtures_sha256": grad_inv.collect_fixture_hashes(catalog=catalog),
    }


def render_report_md(lines: list[str]) -> str:
    rows = [json.loads(line) for line in lines if line.strip()]
    meta = next((r for r in rows if r.get("record_type") == "outcome_adoption_metadata"), {})
    trials = [r for r in rows if r.get("record_type") == "graduate_trial"]
    out = [
        f"Binary `sha256:{str(meta.get('anneal_sha256', '?'))[:12]}`, "
        f"wrapper `sha256:{str(meta.get('wrapper_sha256', '?'))[:12]}`, "
        f"scratch budget {meta.get('max_scratch_mib')} MiB, {meta.get('platform', '?')}.",
        "",
        "| # | Graduate | Ecosystem / Rule | Clean Cases (Native vs Anneal) | Fault Failed (Native vs Anneal) | Warm Hits | Peak Scratch | CI Gaps | Status |",
        "| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | --- |",
    ]
    for idx, t in enumerate(trials, 1):
        p = t.get("parity_comparison") or {}
        a_par = ((t.get("anneal") or {}).get("parity") or {}).get("warm") or {}
        n_clean = p.get("native_clean_cases", "—")
        a_clean = p.get("anneal_clean_cases", ((t.get("anneal") or {}).get("baseline") or {}).get("cases_total", "—"))
        n_fail = p.get("native_fault_failed_cases", "—")
        a_fail = p.get("anneal_fault_failed_cases", ((t.get("anneal") or {}).get("fault") or {}).get("cases_failed", "—"))
        hits = a_par.get("local_hits", 0)
        peak = t.get("peak_scratch_mib", 0.0)
        gaps = len(t.get("ci_gaps") or [])
        status = "PASS" if t.get("ok") else "FAIL"
        out.append(
            f"| {idx} | `{t['id']}` (`{t['upstream']}`) | {t['ecosystem']} / {', '.join(t['rules'])} | "
            f"{n_clean} vs {a_clean} | {n_fail} vs {a_fail} | {hits} | {peak:.1f} MiB | {gaps} | {status} |"
        )
    return "\n".join(out) + "\n"


def cmd_validate(args: argparse.Namespace) -> int:
    catalog, pins = grad_inv.validate_graduates()
    if args.check_inventory:
        inv = grad_inv.build_inventory()
        expected = grad_inv.render_inventory_json(inv)
        if not grad_inv.INVENTORY_PATH.is_file() or grad_inv.INVENTORY_PATH.read_text(encoding="utf-8") != expected:
            print(
                f"error: stale {grad_inv.INVENTORY_PATH.relative_to(REPO_ROOT)}; run `inventory --write`",
                file=sys.stderr,
            )
            return 1
    ecosystems = sorted({e["native_parity"]["ecosystem"] for e in catalog["integrations"]})
    print(
        f"OK: validated {len(catalog['integrations'])} graduated survey repo(s) "
        f"across {len(ecosystems)} ecosystem(s) ({', '.join(ecosystems)}) "
        f"reusing {len(pins)} pinned survey declarations."
    )
    return 0


def cmd_list(args: argparse.Namespace) -> int:
    catalog, pins = grad_inv.validate_graduates()
    items = select_entries(
        catalog["integrations"],
        only=args.only,
        ecosystem=args.ecosystem,
        rule=args.rule,
        shard=args.shard,
    )
    if args.json:
        print(json.dumps(items, indent=2, sort_keys=True))
        return 0
    for idx, e in enumerate(items, 1):
        pin = pins[e["source_targets"][0][3:]]
        print(
            f"{idx:2d}. {e['id']:16s} [{e['native_parity']['ecosystem']:10s}] "
            f"{e['upstream']:30s} rev={pin.rev[:12]} rules={','.join(e['rules'])}"
        )
    return 0


def cmd_inventory(args: argparse.Namespace) -> int:
    inv = grad_inv.build_inventory()
    rendered = grad_inv.render_inventory_json(inv)
    if args.write:
        grad_inv.INVENTORY_PATH.parent.mkdir(parents=True, exist_ok=True)
        grad_inv.INVENTORY_PATH.write_text(rendered, encoding="utf-8")
        print(f"Wrote {grad_inv.INVENTORY_PATH.relative_to(REPO_ROOT)} ({inv['count']} graduates)")
        return 0
    if args.check:
        if not grad_inv.INVENTORY_PATH.is_file() or grad_inv.INVENTORY_PATH.read_text(encoding="utf-8") != rendered:
            print(
                f"error: {grad_inv.INVENTORY_PATH.relative_to(REPO_ROOT)} is missing or stale",
                file=sys.stderr,
            )
            return 1
        print(f"OK: {grad_inv.INVENTORY_PATH.relative_to(REPO_ROOT)} matches catalog ({inv['count']} graduates)")
        return 0
    sys.stdout.write(rendered)
    return 0


def cmd_run(args: argparse.Namespace) -> int:
    if args.max_scratch_mib <= 0 or args.timeout <= 0 or args.jobs <= 0:
        print("error: --max-scratch-mib, --timeout, and --jobs must be positive", file=sys.stderr)
        return 2
    if args.resume_jsonl and not args.jsonl:
        print("error: --resume-jsonl requires --jsonl", file=sys.stderr)
        return 2

    catalog, pins = grad_inv.validate_graduates()
    entries = select_entries(
        catalog["integrations"],
        only=args.only,
        ecosystem=args.ecosystem,
        rule=args.rule,
        shard=args.shard,
    )
    if not entries:
        print("error: no graduated repositories matched filters", file=sys.stderr)
        return 2

    if args.dry_run:
        plan = [
            {
                "id": e["id"],
                "upstream": e["upstream"],
                "ecosystem": e["native_parity"]["ecosystem"],
                "scenario": e["scenario"],
                "native_test": e["native_parity"]["test_command"],
                "skip_native": args.skip_native,
            }
            for e in entries
        ]
        print(json.dumps({"dry_run": True, "count": len(plan), "plan": plan}, indent=2))
        return 0

    anneal_bin = args.anneal
    if not anneal_bin.is_file():
        print(f"error: anneal binary not found at {anneal_bin}", file=sys.stderr)
        return 2
    wrapper = anneal_bin.parent / "anneal-rustc-wrapper"
    if not wrapper.is_file():
        print(f"error: sibling anneal-rustc-wrapper missing beside {anneal_bin}", file=sys.stderr)
        return 2
    if not os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST"):
        print("error: ANNEAL_TOOLCHAIN_MANIFEST not set; run inside `nix develop`", file=sys.stderr)
        return 2

    scratch_root = args.scratch_dir.resolve()
    scratch_root.mkdir(parents=True, exist_ok=True)
    budget_bytes = args.max_scratch_mib * 1024 * 1024
    survey_build_text = grad_inv.SURVEY_SOURCES_BUILD.read_text(encoding="utf-8")

    meta = build_metadata(
        catalog,
        anneal_bin,
        max_scratch_mib=args.max_scratch_mib,
        jobs=args.jobs,
        debug_info=args.debug_info,
        native_isolation=args.native_isolation,
        skip_native=args.skip_native,
    )
    meta_sanitized = grad_parsers.sanitize_obj(meta, REPO_ROOT, scratch_root)

    completed_ids: set[str] = set()
    if args.jsonl:
        if args.resume_jsonl and args.jsonl.is_file():
            existing = [
                json.loads(line)
                for line in args.jsonl.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            if not existing or existing[0].get("record_type") != "outcome_adoption_metadata":
                print("error: cannot resume JSONL without metadata header", file=sys.stderr)
                return 2
            prev = existing[0]
            for key in (
                "platform", "machine", "anneal_sha256", "wrapper_sha256",
                "toolchain_manifest_sha256", "fixtures_sha256",
                "max_scratch_mib", "skip_native", "native_isolation", "jobs", "debug_info",
            ):
                if prev.get(key) != meta_sanitized.get(key):
                    print(f"error: resume metadata mismatch on `{key}`", file=sys.stderr)
                    return 2
            kept = [r for r in existing[1:] if r.get("record_type") == "graduate_trial" and r.get("ok") is True]
            completed_ids = {r["id"] for r in kept}
            with tempfile.NamedTemporaryFile(
                mode="w", dir=args.jsonl.parent, delete=False, encoding="utf-8"
            ) as fh:
                tmp_path = Path(fh.name)
                fh.write(json.dumps(prev, sort_keys=True) + "\n")
                for row in kept:
                    fh.write(json.dumps(row, sort_keys=True) + "\n")
            os.replace(tmp_path, args.jsonl)
        else:
            args.jsonl.parent.mkdir(parents=True, exist_ok=True)
            with args.jsonl.open("w", encoding="utf-8") as fh:
                fh.write(json.dumps(meta_sanitized, sort_keys=True) + "\n")

    any_failed = False
    for idx, entry in enumerate(entries, 1):
        cid = entry["id"]
        if cid in completed_ids:
            print(f"[{idx}/{len(entries)}] skipping {cid} (already passed)", flush=True)
            continue
        pin = pins[entry["source_targets"][0][3:]]
        eco = entry["native_parity"]["ecosystem"]
        print(
            f"[{idx}/{len(entries)}] graduate {cid} ({entry['upstream']} @ {pin.rev[:12]}, {eco})",
            flush=True,
        )
        anneal_res, anneal_peak = run_anneal_phase(
            entry,
            anneal_bin=anneal_bin,
            scratch_root=scratch_root,
            budget_bytes=budget_bytes,
            timeout_s=args.timeout,
            jobs=args.jobs,
            debug_info=args.debug_info,
        )
        native_res = None
        native_peak = 0
        if not args.skip_native:
            native_res, native_peak = run_native_phase(
                entry,
                anneal_bin=anneal_bin,
                survey_build_text=survey_build_text,
                scratch_root=scratch_root,
                budget_bytes=budget_bytes,
                timeout_s=args.timeout,
                isolation=args.native_isolation,
            )

        peak_bytes = max(anneal_peak, native_peak)
        peak_mib = round(peak_bytes / 1048576, 1)
        expected_delta = int(entry["native_parity"].get("expected_case_delta", 0))
        parity_cmp = compute_parity(anneal_res, native_res, expected_case_delta=expected_delta)
        scratch_ok = peak_bytes <= budget_bytes
        overall_ok = bool(parity_cmp["ok"] and scratch_ok)

        record = grad_parsers.sanitize_obj(
            {
                "record_type": "graduate_trial",
                "id": cid,
                "cohort": "graduates",
                "graduated_from": "survey",
                "upstream": entry["upstream"],
                "ref": entry["ref"],
                "ecosystem": eco,
                "languages": entry["languages"],
                "rules": entry["rules"],
                "capabilities": entry["capabilities"],
                "scenario": entry["scenario"],
                "source_pin": {
                    "target": "//:" + pin.name,
                    "repo": pin.repo,
                    "rev": pin.rev,
                    "sha256": pin.sha256,
                },
                "ok": overall_ok,
                "scratch_ok": scratch_ok,
                "peak_scratch_mib": peak_mib,
                "anneal_peak_scratch_mib": round(anneal_peak / 1048576, 1),
                "native_peak_scratch_mib": round(native_peak / 1048576, 1),
                "anneal": anneal_res,
                "native": native_res,
                "parity_comparison": parity_cmp,
                "ci_gaps": entry["ci_gaps"],
                "scope_notes": entry.get("scope_notes", ""),
            },
            REPO_ROOT,
            scratch_root,
        )
        if args.jsonl:
            with args.jsonl.open("a", encoding="utf-8") as fh:
                fh.write(json.dumps(record, sort_keys=True) + "\n")

        status = "PASS" if overall_ok else "FAIL"
        print(
            f"  -> {status} | anneal_ok={anneal_res.get('ok')} native_ok={None if native_res is None else native_res.get('ok')} "
            f"| cases native={parity_cmp.get('native_clean_cases', '-')} anneal={parity_cmp.get('anneal_clean_cases', '-')} "
            f"| fault native={parity_cmp.get('native_fault_failed_cases', '-')} anneal={parity_cmp.get('anneal_fault_failed_cases', '-')} "
            f"| peak={peak_mib:.1f} MiB",
            flush=True,
        )
        if not overall_ok:
            any_failed = True
            if not args.keep_going:
                return 1
    return 1 if any_failed else 0


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    sub = p.add_subparsers(dest="command", required=True)

    v = sub.add_parser("validate", help="Offline validation of graduate catalog, pins, scenarios, and allowlists.")
    v.add_argument("--check-inventory", action="store_true", help="Also verify checked-in inventory snapshot matches.")

    lst = sub.add_parser("list", help="List graduated survey repositories.")
    lst.add_argument("--only")
    lst.add_argument("--ecosystem")
    lst.add_argument("--rule")
    lst.add_argument("--shard", type=parse_shard)
    lst.add_argument("--json", action="store_true")

    inv = sub.add_parser("inventory", help="Print, write, or verify the reviewed inventory JSON.")
    inv_g = inv.add_mutually_exclusive_group()
    inv_g.add_argument("--write", action="store_true")
    inv_g.add_argument("--check", action="store_true")

    rn = sub.add_parser("run", help="Run serial Anneal + isolated native parity trials.")
    rn.add_argument("--anneal", type=Path, default=DEFAULT_ANNEAL)
    rn.add_argument("--scratch-dir", type=Path, default=DEFAULT_SCRATCH)
    rn.add_argument("--max-scratch-mib", type=int, default=DEFAULT_MAX_SCRATCH_MIB)
    rn.add_argument("--timeout", type=int, default=DEFAULT_TIMEOUT_S)
    rn.add_argument("--jobs", type=int, default=1)
    rn.add_argument("--debug-info", default="none", choices=("none", "line-tables-only", "full"))
    rn.add_argument("--native-isolation", default="auto", choices=("auto", "seatbelt", "env"))
    rn.add_argument("--skip-native", action="store_true")
    rn.add_argument("--only")
    rn.add_argument("--ecosystem")
    rn.add_argument("--rule")
    rn.add_argument("--shard", type=parse_shard)
    rn.add_argument("--jsonl", type=Path)
    rn.add_argument("--resume-jsonl", action="store_true")
    rn.add_argument("--keep-going", action="store_true")
    rn.add_argument("--dry-run", action="store_true")

    rep = sub.add_parser("report", help="Render a Markdown table from a graduate trial JSONL file.")
    rep.add_argument("jsonl", type=Path)
    return p


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        if args.command == "validate":
            return cmd_validate(args)
        if args.command == "list":
            return cmd_list(args)
        if args.command == "inventory":
            return cmd_inventory(args)
        if args.command == "run":
            return cmd_run(args)
        if args.command == "report":
            sys.stdout.write(render_report_md(args.jsonl.read_text(encoding="utf-8").splitlines()))
            return 0
    except grad_inv.GraduateCatalogError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
