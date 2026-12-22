#!/usr/bin/env python3
"""Outcome-productivity harness: native vs Anneal on a pinned polyglot project.

Subcommands (run from the repository root, outside `nix develop`; the
harness captures the dev-shell environment itself):

  prepare  --run RUN --participants p1:native,p2:anneal,...
           Create isolated workspaces below target/outcomes/productivity/runs/RUN.
  brief    --run RUN --participant P    Print the participant prompt.
  scripted --run RUN [--repeats N]      Paired scripted workload (reference solutions),
                                        each stage verified with the arm's own check.
  grade    --run RUN [--participant P]  Grade every submitted snapshot independently.
  report   --run RUN [--out-jsonl F] [--out-summary F]
  monitor  --run RUN [--interval S]     Sample run-root disk use (stops at budget).
  sizes    --run RUN                    Print disk use of the run.
  cleanup  --run RUN --keep-evidence    Remove workspaces/homes/snapshots after capture.

All state stays under target/outcomes/productivity/ (budget 700 MiB).
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import shutil
import subprocess
import sys
import time
from pathlib import Path
from typing import Any, Iterable

sys.path.insert(0, str(Path(__file__).resolve().parent))

import common  # noqa: E402
import grader  # noqa: E402
import reference  # noqa: E402

PROMPT = """You are a participant in a software engineering study. Work as you normally would \
on a real project, but follow these rules exactly.

Workspace: {ws}

Rules
- Read and change files only inside the workspace. Do not open, list or search anything \
else in the surrounding repository (in particular not `scripts/`, `docs/`, or any other \
directory under `target/outcomes/`); they belong to other people and to the study.
- Start every shell command with `cd {ws} && source .harness/env.sh && ` so the project's \
tools are on PATH. Everything works offline; do not install anything or use the network.
- Do not start subagents, delegate, or create tasks or threads. Work alone.
- Git is read-only here (status, diff, log, show). Do not edit `.harness/`.

Procedure
1. Read `DEVELOPING.md`, then run `stage` to see stage 1 of 4.
2. Implement the stage and verify it however you judge best.
3. Run `stage submit` when you believe the stage is complete and correct. Submitting is \
final for that stage and prints the next one. Stages build on each other.
4. After stage 4 is submitted, reply with a short report: what you changed in each stage, \
how you verified it, problems you hit, and how confident you are in each stage.
"""


def run_dir(run: str) -> Path:
    return common.RUN_ROOT / "runs" / run


def nix_env(run: str) -> dict[str, str]:
    return common.capture_nix_env(run_dir(run) / "nixenv.bin")


def prepare(args: argparse.Namespace) -> int:
    rd = run_dir(args.run)
    rd.mkdir(parents=True, exist_ok=True)
    base = nix_env(args.run)
    python = common.which("python3", base["PATH"])
    tree = subprocess.run(["git", "-C", str(common.REPO), "rev-parse", f"HEAD:{common.SOURCE_SUBDIR}"],
                          capture_output=True, text=True, env={**os.environ, "GIT_OPTIONAL_LOCKS": "0"}).stdout.strip()
    meta = {
        "run": args.run, "created": common.iso(), "pinned_tree": common.PINNED_TREE, "head_tree": tree,
        "anneal_sha256": common.sha256_file(args.anneal),
        "anneal_wrapper_sha256": common.sha256_file(args.anneal.parent / "anneal-rustc-wrapper"),
        "host": {"platform": platform.platform(), "machine": platform.machine(), "cpus": os.cpu_count()},
        "participants": {},
    }
    for spec in args.participants.split(","):
        pid, arm = spec.split(":")
        pdir = rd / pid
        if pdir.exists():
            print(f"{pid}: exists, skipping", file=sys.stderr)
            meta["participants"][pid] = common.read_json(pdir / "state" / "meta.json")
            continue
        ws, state, home = pdir / "ws", pdir / "state", pdir / "home"
        common.export_pinned_tree(ws)
        common.apply_arm(ws, arm)
        env = common.private_env(base, home, arm=arm)
        env["HARNESS_PARTICIPANT"] = pid
        state.mkdir(parents=True)
        (state / "briefs").mkdir()
        for s in range(1, common.STAGES + 1):
            shutil.copy2(common.FIXTURE / "stages" / f"stage{s}.md", state / "briefs" / f"stage{s}.md")
        (state / "current_stage").write_text("0\n")
        baseline = common.git_init_baseline(ws, env)
        bin_dir = ws / ".harness" / "bin"
        bin_dir.mkdir(parents=True)
        tools = list(common.WRAPPED_TOOLS) + (list(common.ANNEAL_ONLY_TOOLS) if arm == "anneal" else [])
        real = {}
        for t in tools:
            real[t] = str(args.anneal) if t == "anneal" else common.which(t, base["PATH"])
            stub = bin_dir / t
            stub.write_text(common.wrapper_stub(python, t, state, ws, real[t]))
            stub.chmod(0o755)
        stage = bin_dir / "stage"
        stage.write_text(f"#!/bin/sh\nexec {python} -I {common.HERE / 'stagectl.py'} {state} {ws} \"$@\"\n")
        stage.chmod(0o755)
        (ws / ".harness" / "env.sh").write_text(common.env_sh(env, bin_dir))
        # Keep harness files out of `git status`.
        with (ws / ".git" / "info" / "exclude").open("a") as fh:
            fh.write(".harness/\n")
        pmeta = {"participant": pid, "arm": arm, "ws": str(ws), "baseline_commit": baseline,
                 "real_tools": real, "prepared": common.iso()}
        common.write_json(state / "meta.json", pmeta)
        (state / "prompt.md").write_text(PROMPT.format(ws=ws))
        meta["participants"][pid] = pmeta
        print(f"{pid}: {arm} workspace at {ws}")
    common.write_json(rd / "meta.json", meta)
    return 0


def brief(args: argparse.Namespace) -> int:
    print((run_dir(args.run) / args.participant / "state" / "prompt.md").read_text())
    return 0


# ------------------------------------------------------------------ scripted


def _sh(ws: Path, env: dict[str, str], cmd: list[str], timeout: int = 1800) -> dict[str, Any]:
    t0 = time.monotonic()
    before = os.times()
    p = subprocess.run(cmd, cwd=ws, env=env, capture_output=True, text=True, timeout=timeout)
    after = os.times()
    return {"cmd": " ".join(cmd[-3:]), "exit": p.returncode, "wall_s": round(time.monotonic() - t0, 3),
            "child_cpu_s": round((after.children_user - before.children_user) + (after.children_system - before.children_system), 3),
            "tail": (p.stdout + p.stderr)[-400:] if p.returncode else ""}


def scripted(args: argparse.Namespace) -> int:
    """Apply reference solutions stage by stage in both arms and time each arm's own check.

    This measures tool cost for identical, pre-written edits. It says nothing
    about how long an agent or person needs to reach a correct change.
    """
    rd = run_dir(args.run)
    base = nix_env(args.run)
    out = rd / "scripted.jsonl"
    order = [("native", "anneal"), ("anneal", "native")]
    for rep in range(args.repeats):
        for arm in order[rep % 2]:
            pid = f"scripted-{arm}-{rep + 1}"
            pdir = rd / pid
            if pdir.exists():
                shutil.rmtree(pdir)
            ws, home, state = pdir / "ws", pdir / "home", pdir / "state"
            common.export_pinned_tree(ws)
            common.apply_arm(ws, arm)
            env = common.private_env(base, home, arm=arm)
            state.mkdir(parents=True)
            common.git_init_baseline(ws, env)
            check = ["bash", "tools/check.sh"] if arm == "native" else [str(args.anneal), "test", "//..."]
            if arm == "anneal" and args.anneal_verify:
                check = [str(args.anneal), "verify"]
            r = _sh(ws, env, check)
            common.append_jsonl(out, {"run": args.run, "rep": rep + 1, "arm": arm, "stage": 0, "step": "cold_check",
                                      **r, "disk": common.disk_breakdown(ws, home)})
            for stage in range(1, common.STAGES + 1):
                if stage == 3:
                    common.write_json(state / "injection.json", common.apply_stage3(ws))
                    r = _sh(ws, env, check)
                    common.append_jsonl(out, {"run": args.run, "rep": rep + 1, "arm": arm, "stage": 3,
                                              "step": "after_injection", **r})
                current = {rel: (ws / rel).read_text() for rel in ("tools/release.sh", "tools/smoke.sh") if (ws / rel).exists()}
                for rel, text in reference.files(stage, arm, current).items():
                    (ws / rel).parent.mkdir(parents=True, exist_ok=True)
                    (ws / rel).write_text(text)
                r = _sh(ws, env, check)
                common.append_jsonl(out, {"run": args.run, "rep": rep + 1, "arm": arm, "stage": stage, "step": "check",
                                          **r, "disk": common.disk_breakdown(ws, home)})
                r2 = _sh(ws, env, check)
                common.append_jsonl(out, {"run": args.run, "rep": rep + 1, "arm": arm, "stage": stage,
                                          "step": "noop_recheck", **r2})
                common.snapshot(ws, state / "snapshots" / f"stage{stage}")
                print(f"{pid} stage {stage}: check exit {r['exit']} in {r['wall_s']}s; recheck {r2['wall_s']}s", flush=True)
            # Recovery from lost build state: drop caches, check again.
            for d in (ws / ".anneal", ws / "api" / "target", ws / "web" / "node_modules"):
                shutil.rmtree(d, ignore_errors=True)
            r = _sh(ws, env, check)
            common.append_jsonl(out, {"run": args.run, "rep": rep + 1, "arm": arm, "stage": 4,
                                      "step": "cold_recheck_after_state_loss", **r})
            common.write_json(state / "meta.json", {"participant": pid, "arm": arm, "scripted": True})
            if not args.keep:
                for d in (ws, home):
                    shutil.rmtree(d, ignore_errors=True)
    return 0


# --------------------------------------------------------------------- grade


def grade_cmd(args: argparse.Namespace) -> int:
    rd = run_dir(args.run)
    base = nix_env(args.run)
    pids = [args.participant] if args.participant else sorted(
        p.name for p in rd.iterdir() if (p / "state" / "meta.json").exists())
    for pid in pids:
        state = rd / pid / "state"
        meta = common.read_json(state / "meta.json")
        injection = common.read_json(state / "injection.json")
        out = state / "grades.json"
        grades = common.read_json(out, {}) if not args.force else {}
        for s in range(1, common.STAGES + 1):
            snap = state / "snapshots" / f"stage{s}"
            if not snap.exists() or (str(s) in grades and not args.force):
                continue
            work = rd / "_grade" / pid / f"stage{s}"
            shutil.rmtree(work, ignore_errors=True)
            print(f"grading {pid} stage {s} ({meta['arm']})", flush=True)
            g = grader.grade(snap, meta["arm"], s, work, base, anneal=args.anneal, injection=injection)
            g["snapshot_manifest_sha256"] = common.sha256_file(snap.parent / f"stage{s}.manifest.json")
            grades[str(s)] = g
            common.write_json(out, grades)
            print(f"  correct={g['correct']} failed={g['failed']} ({g['wall_s']}s)", flush=True)
            if not args.keep_work:
                shutil.rmtree(work, ignore_errors=True)
        shutil.rmtree(rd / "_grade" / pid, ignore_errors=True)
    return 0


def grade_reference(args: argparse.Namespace) -> int:
    """Grader validation: baseline must fail each stage; reference must pass."""
    rd = run_dir(args.run)
    base = nix_env(args.run)
    out = rd / "grader-validation.jsonl"
    for arm in args.arms.split(","):
        ws = rd / f"refcheck-{arm}" / "ws"
        shutil.rmtree(ws.parent, ignore_errors=True)
        common.export_pinned_tree(ws)
        common.apply_arm(ws, arm)
        snaps = ws.parent / "snaps"
        common.snapshot(ws, snaps / "baseline")
        injection = None
        for stage in range(1, common.STAGES + 1):
            if stage == 3:
                injection = common.apply_stage3(ws)
                common.snapshot(ws, snaps / "injected")
                g = grader.grade(snaps / "injected", arm, 3, ws.parent / "work", base, anneal=args.anneal,
                                 injection=injection, run_project_check=True)
                common.append_jsonl(out, {"arm": arm, "level": 3, "variant": "stage2_reference_plus_injection",
                                          "correct": g["correct"], "failed": g["failed"], "wall_s": g["wall_s"]})
                print(f"{arm} injected-state at level 3: correct={g['correct']} failed={g['failed']}", flush=True)
            g = grader.grade(snaps / "baseline", arm, stage, ws.parent / "work", base, anneal=args.anneal,
                             injection=injection, run_project_check=stage == 1)
            common.append_jsonl(out, {"arm": arm, "level": stage, "variant": "baseline", "correct": g["correct"],
                                      "failed": g["failed"], "wall_s": g["wall_s"]})
            print(f"{arm} baseline at level {stage}: correct={g['correct']} failed={len(g['failed'])}", flush=True)
            current = {rel: (ws / rel).read_text() for rel in ("tools/release.sh", "tools/smoke.sh") if (ws / rel).exists()}
            for rel, text in reference.files(stage, arm, current).items():
                (ws / rel).write_text(text)
            common.snapshot(ws, snaps / f"ref{stage}")
            g = grader.grade(snaps / f"ref{stage}", arm, stage, ws.parent / "work", base, anneal=args.anneal,
                             injection=injection)
            common.append_jsonl(out, {"arm": arm, "level": stage, "variant": "reference", "correct": g["correct"],
                                      "failed": g["failed"], "wall_s": g["wall_s"],
                                      "checks": [c["id"] for c in g["checks"]]})
            print(f"{arm} reference stage {stage}: correct={g['correct']} failed={g['failed']} ({g['wall_s']}s)", flush=True)
            if not g["correct"]:
                for c in g["checks"]:
                    if not c["ok"]:
                        print("   ", c["id"], c["detail"][:300])
        if not args.keep:
            shutil.rmtree(ws.parent, ignore_errors=True)
    return 0


# -------------------------------------------------------------------- report


def participant_summary(pdir: Path) -> dict[str, Any]:
    state = pdir / "state"
    meta = common.read_json(state / "meta.json", {})
    events = common.read_jsonl(state / "stages.jsonl")
    tools = common.read_jsonl(state / "tools.jsonl")
    grades = common.read_json(state / "grades.json", {})
    extra = common.read_json(state / "session.json", {})
    reveals = {e["stage"]: e["ts"] for e in events if e.get("event") == "reveal"}
    submits = {e["stage"]: e for e in events if e.get("event") == "submit"}
    stages = []
    for s in range(1, common.STAGES + 1):
        rev, sub = reveals.get(s), submits.get(s)
        g = grades.get(str(s), {})
        top = [t for t in tools if t.get("stage") == s and _agent_level(t)]
        ttc = None
        if rev is not None:
            for j in range(s, common.STAGES + 1):
                gj = grades.get(str(j), {})
                if gj and gj.get("by_stage", {}).get(str(s)) and gj.get("own_tests_ok") and gj.get("project_check_ok") \
                        and str(j) in {str(k) for k in submits}:
                    ttc = round(submits[j]["ts"] - rev, 1)
                    break
        stages.append({
            "stage": s,
            "elapsed_to_submit_s": round(sub["ts"] - rev, 1) if (rev and sub) else None,
            "correct_at_submit": g.get("correct"),
            "stage_checks_ok": g.get("stage_checks_ok"),
            "regression_free": g.get("regression_free"),
            "own_tests_ok": g.get("own_tests_ok"),
            "project_check_ok": g.get("project_check_ok"),
            "failed_checks": g.get("failed"),
            "elapsed_to_correct_s": ttc,
            "tool_calls": len(top),
            "tool_calls_failed": sum(1 for t in top if t.get("exit") not in (0, None)),
            "tool_calls_blocked": sum(1 for t in top if t.get("blocked")),
            "tool_wall_s": round(sum(t.get("wall_s", 0) for t in top), 2),
            "tool_cpu_s": round(sum(t.get("user_s", 0) + t.get("sys_s", 0) for t in top), 2),
            "tool_counts": _counts(top),
            # Agent-level plus workspace-script calls. Nested calls are excluded
            # because wait4 already charges them to their wrapped parent. Use this
            # (not tool_cpu_s) to compare arms: native check/release scripts are not
            # wrapped themselves, only the tools they run.
            "workload_cpu_s": _cpu([t for t in tools if t.get("stage") == s and t.get("depth", 0) == 0]),
            "disk_at_submit": (sub or {}).get("disk"),
        })
    top_all = [t for t in tools if _agent_level(t)]
    first = min(reveals.values()) if reveals else None
    done = [e["ts"] for e in events if e.get("event") == "complete"]
    return {
        "participant": meta.get("participant", pdir.name), "arm": meta.get("arm"),
        "model": extra.get("model"), "provider": extra.get("provider"),
        "stages": stages,
        "stages_submitted": len(submits),
        "total_staged_s": round(done[0] - first, 1) if (done and first) else None,
        "session": extra,
        "tool_calls_total": len(top_all),
        "tool_calls_outside_stages": sum(1 for t in top_all if not t.get("stage")),
        "tool_cpu_total_s": round(sum(t.get("user_s", 0) + t.get("sys_s", 0) for t in top_all), 2),
        "tool_counts_total": _counts(top_all),
        "workload_cpu_total_s": _cpu([t for t in tools if t.get("depth", 0) == 0]),
        "tool_calls_outside_workspace": sum(1 for t in top_all if t.get("cwd") == "<outside-workspace>"),
        "script_internal_calls": sum(1 for t in tools if t.get("depth", 0) == 0 and t.get("script_parent")),
        "nested_tool_calls": sum(1 for t in tools if t.get("depth", 0) > 0),
        "unclassified_calls": sum(1 for t in tools if t.get("depth", 0) == 0 and "script_parent" not in t),
        "injection": common.read_json(state / "injection.json"),
    }


def _cpu(rows: list[dict[str, Any]]) -> float:
    return round(sum(t.get("user_s", 0) + t.get("sys_s", 0) for t in rows), 2)


def _agent_level(t: dict[str, Any]) -> bool:
    """A call the participant issued: not nested under a wrapped tool or a workspace script.

    Records written before ancestry capture lack `script_parent` and count as agent-level;
    the report lists them as unclassified.
    """
    return t.get("depth", 0) == 0 and not t.get("script_parent")


def _counts(rows: list[dict[str, Any]]) -> dict[str, int]:
    out: dict[str, int] = {}
    for t in rows:
        key = t["tool"] + (" " + t["args"][0] if t.get("args") and t["tool"] in ("anneal", "cargo", "pnpm", "git") else "")
        out[key] = out.get(key, 0) + 1
    return dict(sorted(out.items(), key=lambda kv: -kv[1]))


def report(args: argparse.Namespace) -> int:
    rd = run_dir(args.run)
    rows = [participant_summary(p) for p in sorted(rd.iterdir())
            if (p / "state" / "meta.json").exists() and not p.name.startswith(("scripted-", "refcheck-"))]
    meta = common.read_json(rd / "meta.json", {})
    summary = common.sanitise({"run": args.run, "meta": {k: v for k, v in meta.items() if k != "participants"},
                               "participants": rows})
    rows = summary["participants"]
    text = json.dumps(summary, indent=2, sort_keys=True)
    if args.out_summary:
        Path(args.out_summary).write_text(text + "\n")
    if args.out_jsonl:
        with Path(args.out_jsonl).open("w") as fh:
            for r in rows:
                for s in r["stages"]:
                    fh.write(json.dumps({"run": args.run, "participant": r["participant"], "arm": r["arm"],
                                         "model": r["model"], **s}, sort_keys=True) + "\n")
    print(text if not args.quiet else f"{len(rows)} participants")
    return 0


def _short(v: Any, n: int = 300) -> Any:
    return v[-n:] if isinstance(v, str) else v


def export(args: argparse.Namespace) -> int:
    """Write sanitised, compact evidence files (for docs/benchmarks) from a run."""
    rd = run_dir(args.run)
    out = Path(args.out_dir)
    out.mkdir(parents=True, exist_ok=True)
    pre = args.prefix
    report(argparse.Namespace(run=args.run, out_summary=str(out / f"{pre}-summary.json"),
                              out_jsonl=str(out / f"{pre}.jsonl"), quiet=True))

    def dump(name: str, rows: Iterable[dict[str, Any]]) -> None:
        with (out / f"{pre}-{name}.jsonl").open("w") as fh:
            for r in rows:
                fh.write(json.dumps(common.sanitise(r), sort_keys=True) + "\n")

    dump("scripted", common.read_jsonl(rd / "scripted.jsonl"))
    dump("grader-validation", common.read_jsonl(rd / "grader-validation.jsonl"))
    tools, grades = [], []
    for pdir in sorted(rd.iterdir()):
        state = pdir / "state"
        if not (state / "meta.json").exists() or pdir.name.startswith(("scripted-", "refcheck-")):
            continue
        for t in common.read_jsonl(state / "tools.jsonl"):
            # Ancestor command lines can hold whole agent shell commands; keep only the classification.
            tools.append({"participant": pdir.name, **{k: v for k, v in t.items() if k not in ("ancestors", "pid")}})
        for stage, g in sorted(common.read_json(state / "grades.json", {}).items()):
            grades.append({"participant": pdir.name, "snapshot_stage": int(stage),
                           **{k: v for k, v in g.items() if k not in ("log",)},
                           "checks": [{**c, "detail": _short(c.get("detail"))} for c in g.get("checks", [])]})
    dump("tools", tools)
    dump("grades", grades)
    print(f"wrote evidence to {out}")
    return 0


# ----------------------------------------------------------- disk / cleanup


def sizes(args: argparse.Namespace) -> int:
    total = common.tree_bytes(common.RUN_ROOT)
    print(json.dumps({"run_root": total, "budget": common.BUDGET_BYTES}, indent=2))
    return 0


def monitor(args: argparse.Namespace) -> int:
    out = run_dir(args.run) / "disk-samples.jsonl"
    while True:
        b = common.tree_bytes(common.RUN_ROOT)
        common.append_jsonl(out, {"ts": common.now(), **b})
        if b["allocated"] > args.warn_bytes:
            print(f"WARN run root at {b['allocated'] / 2**20:.0f} MiB", flush=True)
        if args.once:
            return 0
        time.sleep(args.interval)


def cleanup(args: argparse.Namespace) -> int:
    """Remove bulky participant state after grades and evidence are captured."""
    rd = run_dir(args.run)
    for p in sorted(rd.iterdir()):
        if not p.is_dir():
            continue
        for sub in ("ws", "home"):
            shutil.rmtree(p / sub, ignore_errors=True)
        if not args.keep_snapshots:
            shutil.rmtree(p / "state" / "snapshots", ignore_errors=True)
    shutil.rmtree(rd / "_grade", ignore_errors=True)
    print(json.dumps(common.tree_bytes(common.RUN_ROOT)))
    return 0


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--anneal", type=Path, default=common.DEFAULT_ANNEAL)
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("prepare"); p.add_argument("--run", required=True); p.add_argument("--participants", required=True)
    p = sub.add_parser("brief"); p.add_argument("--run", required=True); p.add_argument("--participant", required=True)
    p = sub.add_parser("scripted"); p.add_argument("--run", required=True); p.add_argument("--repeats", type=int, default=2)
    p.add_argument("--keep", action="store_true"); p.add_argument("--anneal-verify", action="store_true")
    p = sub.add_parser("grade"); p.add_argument("--run", required=True); p.add_argument("--participant")
    p.add_argument("--force", action="store_true"); p.add_argument("--keep-work", action="store_true")
    p = sub.add_parser("validate-grader"); p.add_argument("--run", required=True)
    p.add_argument("--arms", default="native,anneal"); p.add_argument("--keep", action="store_true")
    p = sub.add_parser("report"); p.add_argument("--run", required=True); p.add_argument("--out-jsonl")
    p.add_argument("--out-summary"); p.add_argument("--quiet", action="store_true")
    p = sub.add_parser("export"); p.add_argument("--run", required=True); p.add_argument("--out-dir", required=True)
    p.add_argument("--prefix", default="outcome-productivity")
    p = sub.add_parser("sizes"); p.add_argument("--run", default="")
    p = sub.add_parser("monitor"); p.add_argument("--run", required=True); p.add_argument("--interval", type=int, default=60)
    p.add_argument("--warn-bytes", type=int, default=600 * 2**20); p.add_argument("--once", action="store_true")
    p = sub.add_parser("cleanup"); p.add_argument("--run", required=True); p.add_argument("--keep-snapshots", action="store_true")
    a = ap.parse_args(argv)
    a.anneal = a.anneal.resolve()
    return {"prepare": prepare, "brief": brief, "scripted": scripted, "grade": grade_cmd,
            "validate-grader": grade_reference, "report": report, "export": export, "sizes": sizes, "monitor": monitor,
            "cleanup": cleanup}[a.cmd](a)


if __name__ == "__main__":
    sys.exit(main())
