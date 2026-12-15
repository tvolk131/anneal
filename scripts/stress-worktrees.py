"""Concurrent multi-worktree shared-store stress harness for Anneal."""

import argparse
import json
import os
import re
import signal
import subprocess
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

BUILD_FILE = """\
genrule(
    name = "upper", srcs = ["in.txt"], outs = ["upper.txt"],
    cmd = "tr a-z A-Z < $(SRCS) > $(OUTS)", deterministic = True,
)
genrule(
    name = "emit", deps = ["//pkg:upper"], outs = ["emit.sh"],
    cmd = "printf '#!/bin/sh\\necho OUT=%s\\n' \\"$(cat $(SRCS))\\" > $(OUTS)",
    deterministic = True,
)
genrule(
    name = "nap", outs = ["nap.txt"],
    cmd = "sleep 30 && echo done > $(OUTS)", deterministic = True,
)
"""

CMD_TIMEOUT = 60
GC_RE = re.compile(r"removed (\d+) action\(s\).*?(\d+) blob\(s\)")
STRIP_ENV = {
    "ANNEAL_CRASH_AFTER",
    "ANNEAL_REMOTE_CACHE",
    "ANNEAL_REMOTE_CACHE_NAMESPACE",
    "ANNEAL_REMOTE_CACHE_READ_ONLY",
    "ANNEAL_STORE_DIR",
}


def init_ws(ws: Path, text: str | None = None) -> Path:
    pkg = ws / "pkg"
    pkg.mkdir(parents=True, exist_ok=True)
    (pkg / "BUILD").write_text(BUILD_FILE, encoding="utf-8")
    if text is not None:
        (pkg / "in.txt").write_text(f"{text}\n", encoding="utf-8")
    return ws


def run_anneal(
    binary: Path, ws: Path, store: Path, env: dict[str, str], *args: str
) -> str:
    cmd = [str(binary), *args, "--workspace-root", str(ws), "--store-dir", str(store)]
    proc = subprocess.run(
        cmd, env=env, text=True, capture_output=True, timeout=CMD_TIMEOUT, check=False
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"failed ({proc.returncode}): {cmd}\n{proc.stdout}\n{proc.stderr}"
        )
    return proc.stdout


def build_and_verify(
    binary: Path,
    ws: Path,
    store: Path,
    env: dict[str, str],
    expected: str,
    barrier: threading.Barrier | None = None,
) -> dict:
    if barrier is not None:
        barrier.wait(timeout=CMD_TIMEOUT)
    report = json.loads(
        run_anneal(binary, ws, store, env, "build", "//pkg:emit", "--json")
    )
    if not report.get("ok") or len(report.get("actions", [])) != 2:
        raise RuntimeError(f"unexpected build report in {ws.name}: {report}")
    out = run_anneal(binary, ws, store, env, "run", "//pkg:emit")
    want = f"OUT={expected.upper()}"
    if want not in out.splitlines():
        raise RuntimeError(f"{ws.name}: expected {want!r}, got:\n{out}")
    return report


def run_wave(
    binary: Path, store: Path, env: dict[str, str], jobs: list[tuple[Path, str]]
) -> int:
    barrier = threading.Barrier(len(jobs), timeout=30)
    with ThreadPoolExecutor(max_workers=len(jobs)) as pool:
        futs = [
            pool.submit(build_and_verify, binary, ws, store, env, t, barrier)
            for ws, t in jobs
        ]
        return sum(
            f.result(timeout=CMD_TIMEOUT * 2)["summary"]["executed"] for f in futs
        )


def check_cancel(
    binary: Path, ws: Path, store: Path, env: dict[str, str], tag: str
) -> int:
    init_ws(ws, tag)
    cmd = [
        str(binary),
        "build",
        "//pkg:nap",
        "--workspace-root",
        str(ws),
        "--store-dir",
        str(store),
    ]
    proc = subprocess.Popen(
        cmd, env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE
    )
    try:
        deadline = time.monotonic() + 5.0
        while not (ws / ".anneal" / "local").exists() and time.monotonic() < deadline:
            if proc.poll() is not None:
                out, err = proc.communicate(timeout=5)
                raise RuntimeError(
                    f"nap exited early ({proc.returncode}): {out}\n{err}"
                )
            time.sleep(0.02)
        time.sleep(0.25)
        t0 = time.monotonic()
        proc.terminate()
        out, err = proc.communicate(timeout=10)
        elapsed = time.monotonic() - t0
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
    if proc.returncode not in (130, -signal.SIGTERM) or elapsed >= 10.0:
        raise RuntimeError(
            f"bad cancel ({proc.returncode} in {elapsed:.2f}s):\n{out}\n{err}"
        )
    build_and_verify(binary, ws, store, env, tag)
    return proc.returncode


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="Path to the anneal binary")
    parser.add_argument("--rounds", type=int, default=3, help="Number of stress rounds")
    args = parser.parse_args()
    if args.rounds < 1:
        parser.error("--rounds must be >= 1")
    binary = args.binary.resolve()
    if not binary.is_file():
        parser.error(f"anneal binary not found: {binary}")

    with tempfile.TemporaryDirectory(prefix="anneal-stress-") as scratch:
        root = Path(scratch)
        store = root / "store"
        env = {k: v for k, v in os.environ.items() if k not in STRIP_ENV}
        env["ANNEAL_STORE_DIR"] = str(store)
        workspaces = [
            init_ws(root / n) for n in ("same-a", "same-b", "diff-a", "diff-b")
        ]
        peer = init_ws(root / "peer")

        for r in range(args.rounds):
            t0 = time.monotonic()
            inputs = [f"shared-r{r}", f"shared-r{r}", f"alpha-r{r}", f"beta-r{r}"]
            jobs = [(init_ws(ws, txt), txt) for ws, txt in zip(workspaces, inputs)]

            cold_exec = run_wave(binary, store, env, jobs)
            if not (6 <= cold_exec <= 8):
                raise RuntimeError(
                    f"round {r}: expected 6..8 cold executions, got {cold_exec}"
                )

            init_ws(peer, inputs[0])
            peer_rep = build_and_verify(binary, peer, store, env, inputs[0])
            if (
                peer_rep["summary"]["local_hits"] != 2
                or peer_rep["summary"]["executed"] != 0
            ):
                raise RuntimeError(
                    f"round {r}: expected shared-store cache hit: {peer_rep}"
                )

            cancel_code = check_cancel(
                binary, root / f"cancel-{r}", store, env, f"recovered-r{r}"
            )

            gc_out = run_anneal(
                binary, workspaces[0], store, env, "cache", "gc", "--max-bytes", "0"
            )
            m = GC_RE.search(gc_out)
            if not m or int(m.group(1)) == 0 or int(m.group(2)) == 0:
                raise RuntimeError(f"round {r}: GC did not evict entries:\n{gc_out}")

            post_exec = run_wave(binary, store, env, jobs)
            if not (6 <= post_exec <= 8):
                raise RuntimeError(
                    f"round {r}: expected 6..8 post-GC executions, got {post_exec}"
                )

            print(
                json.dumps(
                    {
                        "round": r,
                        "cold_executed": cold_exec,
                        "peer_hits": peer_rep["summary"]["local_hits"],
                        "cancel_code": cancel_code,
                        "gc_actions": int(m.group(1)),
                        "post_gc_executed": post_exec,
                        "seconds": round(time.monotonic() - t0, 3),
                    }
                ),
                flush=True,
            )


if __name__ == "__main__":
    main()
