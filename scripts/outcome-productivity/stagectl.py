"""Participant-facing stage controller, installed as `.harness/bin/stage`.

    stage            show the current stage (the first call starts the clock)
    stage submit     record a checkpoint, snapshot the sources, reveal the next stage
    stage status     show progress

Stage briefs live in the participant's state directory outside the
workspace and are revealed one at a time. Each event is appended to
<state>/stages.jsonl with a wall-clock timestamp. Stage 3 applies the
teammate-merge injection before its brief is shown.
"""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import common  # noqa: E402


def _current(state: Path) -> int:
    try:
        return int((state / "current_stage").read_text().strip() or 0)
    except FileNotFoundError:
        return 0


def _set_current(state: Path, stage: int) -> None:
    (state / "current_stage").write_text(f"{stage}\n")


def _brief(state: Path, stage: int) -> str:
    return (state / "briefs" / f"stage{stage}.md").read_text(encoding="utf-8")


def _reveal(state: Path, ws: Path, stage: int) -> None:
    rec = {"event": "reveal", "stage": stage, "ts": common.now()}
    if stage == 3:
        rec["injection"] = common.apply_stage3(ws)
        common.write_json(state / "injection.json", rec["injection"])
    _set_current(state, stage)
    common.append_jsonl(state / "stages.jsonl", rec)


def show(state: Path, ws: Path) -> int:
    cur = _current(state)
    if cur == 0:
        _reveal(state, ws, 1)
        cur = 1
    if cur > common.STAGES:
        print("All stages are complete. Write your final report.")
        return 0
    print(_brief(state, cur))
    print(f"\nWhen stage {cur} is complete, run `stage submit`. Submitting is final for this stage.")
    return 0


def submit(state: Path, ws: Path) -> int:
    cur = _current(state)
    if cur == 0:
        print("No stage has started yet. Run `stage` first.")
        return 1
    if cur > common.STAGES:
        print("All stages are already complete.")
        return 0
    ts = common.now()
    submits = [r for r in common.read_jsonl(state / "stages.jsonl") if r.get("event") == "submit"]
    seq = len(submits) + 1
    snap = state / "snapshots" / f"stage{cur}"
    manifest = common.snapshot(ws, snap)
    home = state.parent / "home"
    common.append_jsonl(state / "stages.jsonl", {
        "event": "submit", "stage": cur, "seq": seq, "ts": ts, "snapshot_ms": round((common.now() - ts) * 1000),
        "files": len(manifest), "disk": common.disk_breakdown(ws, home),
    })
    nxt = cur + 1
    if nxt > common.STAGES:
        _set_current(state, nxt)
        common.append_jsonl(state / "stages.jsonl", {"event": "complete", "ts": common.now()})
        print(f"Stage {cur} submitted. All {common.STAGES} stages are complete. Write your final report.")
        return 0
    _reveal(state, ws, nxt)
    print(f"Stage {cur} submitted.\n")
    print(_brief(state, nxt))
    print(f"\nWhen stage {nxt} is complete, run `stage submit`. Submitting is final for this stage.")
    return 0


def status(state: Path) -> int:
    cur = _current(state)
    done = min(cur - 1, common.STAGES) if cur else 0
    print(f"current stage: {cur if cur <= common.STAGES else 'complete'}; submitted: {max(done, 0)}/{common.STAGES}")
    return 0


def main(argv: list[str]) -> int:
    state, ws = Path(argv[1]), Path(argv[2])
    cmd = argv[3] if len(argv) > 3 else "show"
    if cmd in ("show", "current"):
        return show(state, ws)
    if cmd == "submit":
        return submit(state, ws)
    if cmd == "status":
        return status(state)
    print("usage: stage [show|submit|status]", file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv))
