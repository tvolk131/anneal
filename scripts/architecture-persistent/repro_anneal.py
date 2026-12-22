#!/usr/bin/env python3
"""Isolate how the Anneal control handles each challenge, per label and exec mode.

For each (binary, label, exec mode): warm the store on a fresh workspace, apply one challenge
edit, rerun, and report whether the probe tests match a cold oracle Cargo run.
"""

from __future__ import annotations

import json
import os
import shutil
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import workload  # noqa: E402
from run import BUILD_FILE, REPO, SCRATCH, cargo_signature, sh  # noqa: E402

CASES = {  # challenge -> (prepare edits, challenge edit, probe tests)
    "undeclared_edit": ([], "undeclared_edit", {"generated::schema_is_current", "downstream_schema_is_current"}),
    "undeclared_delete": ([], "undeclared_delete", {"generated::data_is_current", "downstream_data_is_current"}),
}  # same-mtime and test-write poisoning already match the oracle in run.py for //:ws
LABELS = {"//:ws": None, "//:ws[test:unit:ws-gen]": "ws-gen"}


def anneal(binary, label, mode, ws, env):
    out, err, rc = sh([str(binary), "test", label, "--json", "-v", "--exec-mode", mode,
                       "--incremental-tests", "true", "--reuse-vendor", "true", "--machine-jobs", "2"], ws, env)
    doc = json.loads(out)
    return {c["name"] for a in doc["actions"] for c in a.get("failed_cases") or []}, doc["summary"]


def main():
    steps = {s[0]: s[3] for s in workload.STEPS}
    env = dict(os.environ, CARGO_BUILD_JOBS="2", CARGO_NET_OFFLINE="true", CARGO_TERM_COLOR="never")
    binaries = {"anneal-release": REPO / "target/architecture/before/anneal",
                "anneal-debug": REPO / "target/architecture/anneal"}
    root = SCRATCH / "repro"
    shutil.rmtree(root, ignore_errors=True)
    out = []
    for case, (prep, edit, probes) in CASES.items():
        for (bname, binary), mode, (label, pkg) in [(b, m, l) for b in binaries.items() for m in ("incremental", "hermetic")
                                                    for l in LABELS.items()]:
            if pkg:  # a package label only runs that package's unit tests
                probes = {p for p in CASES[case][2] if not p.startswith("downstream")}
            else:
                probes = CASES[case][2]
            d = root / "w"
            shutil.rmtree(d, ignore_errors=True)
            workload.generate(d / "ws")
            ws = d / "ws"
            (ws / "BUILD").write_text(BUILD_FILE)
            sh(["cargo", "generate-lockfile", "--offline", "-q"], ws, env)
            e = dict(env, ANNEAL_STORE_DIR=str(d / "store"), XDG_CACHE_HOME=str(d / "xc"), XDG_CONFIG_HOME=str(d / "xg"))
            anneal(binary, label, mode, ws, e)
            for p in prep:
                steps[p](ws)
                anneal(binary, label, mode, ws, e)
            steps[edit](ws)
            failed, summary = anneal(binary, label, mode, ws, e)
            tgt = d / "oracle"
            o, _, rc = sh(["cargo", "test", "--offline", "--no-fail-fast", "--message-format=json"], ws,
                          dict(env, CARGO_TARGET_DIR=str(tgt), CARGO_INCREMENTAL="0"))
            truth = set(cargo_signature(o, rc)[0]["failed"])
            rec = {"case": case, "binary": bname, "mode": mode, "label": label,
                   "stale_probes": sorted((failed ^ truth) & probes), "anneal_failed": sorted(failed & probes),
                   "oracle_failed": sorted(truth & probes), "summary": summary}
            rec["matches_oracle"] = not rec["stale_probes"]
            print(json.dumps(rec), flush=True)
            out.append(rec)
    shutil.rmtree(root)
    dst = Path(sys.argv[1]) if len(sys.argv) > 1 else SCRATCH / "repro.jsonl"
    dst.write_text("".join(json.dumps(r) + "\n" for r in out))


if __name__ == "__main__":
    main()
