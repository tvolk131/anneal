#!/usr/bin/env python3
"""Offline replay of the compatibility evidence: no network, Anneal or toolchain.

    python3 -I scripts/outcome-compatibility/replay.py [EVIDENCE.jsonl] [--summary OUT.json]

Re-derives, from the recorded JSON lines alone and the committed example:
  * every scenario verdict (`ok`) and oracle agreement (`native_agrees`) with
    the same check()/agrees() run.py used live;
  * full coverage: every listed scenario has one record per target;
  * REAL / FIXTURE labels match run.py, so fixtures never pass as releases;
  * recorded pins equal the sha256 pins in examples/outcome-compatibility;
  * summary counts (checks, mismatches, real/fixture targets, scratch cap);
  * sanitization: no home, repository, temporary or unhashed store paths.
Exits 1 and lists every problem found.
"""
import json
import os
import re
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import run  # noqa: E402

HOST_PATH = re.compile(r"/Users/|/home/|/private/var/|/var/folders/|/tmp/|/nix/store/(?!<hash>)[a-z0-9]{32}-")


def verify(records):
    problems = []
    by_kind = {}
    for r in records:
        by_kind.setdefault(r.get("kind"), []).append(r)
        text = json.dumps(r, sort_keys=True)
        if HOST_PATH.search(text) or run.ROOT in text:
            problems.append("unsanitized host path in {} record: {}".format(r.get("kind"), HOST_PATH.search(text)))

    pins = by_kind.get("pins", [])
    if len(pins) != 1:
        problems.append("expected one pins record, found {}".format(len(pins)))
    else:
        want = {k: {"url": v["url"], "sha256": v["sha256"]} for k, v in run.build_pins(run.EXAMPLE).items()}
        if pins[0].get("pins") != want:
            problems.append("recorded pins differ from examples/outcome-compatibility/tools/BUILD")
        umami = sum(len(f) for f in run.umami_pins(run.EXAMPLE).values())
        if pins[0].get("umami_files") != umami:
            problems.append("umami_files {} != {} pinned in umami.bzl".format(pins[0].get("umami_files"), umami))

    offline = by_kind.get("offline_tests", [])
    if (len(offline) != 1 or offline[0].get("exit") != 0 or
            offline[0].get("tests", 0) != 26 or offline[0].get("skipped") != 0):
        problems.append("offline engine tests missing or failed")

    scenarios = by_kind.get("scenario", [])
    expected = {name: checks for name, _, _, checks in run.SCENARIOS}
    if not scenarios:
        problems.append("empty scenario set")
    mismatches = 0
    seen = set()
    for r in scenarios:
        key = (r["scenario"], r["target"])
        if key in seen:
            problems.append("duplicate record {}".format(key))
        seen.add(key)
        if r["target"] not in run.TARGETS:
            problems.append("unknown target {}".format(r["target"]))
            continue
        label = "real" if r["target"] in run.REAL else "fixture"
        if r.get("release") != label:
            problems.append("{} {}: release label {!r}, run.py says {!r}".format(*key, r.get("release"), label))
        if r["scenario"] not in expected:
            problems.append("unknown scenario {}".format(r["scenario"]))
            continue
        exp = expected[r["scenario"]][r["target"]]
        if r.get("expected") != json.loads(json.dumps(exp, default=sorted)):
            problems.append("{} {}: expectation differs from the reviewed scenario".format(*key))
        good = run.check(exp, r, r.get("native") or {})
        same = run.agrees(exp, r, r.get("native") or {})
        if good != r.get("ok") or same != r.get("native_agrees"):
            problems.append("{} {}: recomputed ok={} agrees={}, recorded ok={} agrees={}".format(
                *key, good, same, r.get("ok"), r.get("native_agrees")))
        mismatches += 0 if good and same else 1

    summaries = by_kind.get("summary", [])
    if len(summaries) != 1:
        problems.append("expected one summary record, found {}".format(len(summaries)))
        return problems
    s = summaries[0]
    if mismatches:
        problems.append("{} failed comparisons".format(mismatches))
    for name in s.get("scenarios", []):
        missing = [t for t in run.TARGETS if (name, t) not in seen]
        if missing:
            problems.append("scenario {} lacks {}".format(name, ", ".join(missing)))
    if {k for k, _ in seen} - set(s.get("scenarios", [])):
        problems.append("records for scenarios the summary does not list")
    for field, value in (("checks", len(scenarios)), ("mismatches", mismatches),
                         ("real_targets", len(run.REAL)), ("fixture_targets", len(run.FIXTURE))):
        if s.get(field) != value:
            problems.append("summary {} = {}, records give {}".format(field, s.get(field), value))
    if s.get("peak_scratch_mib", 0) > s.get("scratch_cap_mib", run.CAP_MIB):
        problems.append("peak scratch exceeds the cap")
    return problems


def summarize(records):
    """Compact, deterministic digest of the evidence (no timings)."""
    s = next(r for r in records if r.get("kind") == "summary")
    targets = {}
    for r in records:
        if r.get("kind") != "scenario":
            continue
        t = targets.setdefault(r["target"], {"release": r["release"], "subject": r["subject"], "scenarios": {}})
        t["scenarios"][r["scenario"]] = {
            "ok": r["ok"] and r["native_agrees"],
            "exit": r.get("exit"),
            "test_exit": r.get("test_exit"),
            "status": r.get("status") or (r.get("native") or {}).get("status") if r.get("test_exit") is not None else None,
            "cache": r.get("test_cache"),
            "codes": r.get("codes") or ([r["error_code"]] if r.get("error_code") else []),
        }
    pins = next(r for r in records if r.get("kind") == "pins")
    offline = next(r for r in records if r.get("kind") == "offline_tests")
    return {"host": s.get("host"), "python": s.get("python"), "scenarios": s["scenarios"], "checks": s["checks"],
            "mismatches": s["mismatches"], "real_targets": s["real_targets"], "fixture_targets": s["fixture_targets"],
            "peak_scratch_mib": s["peak_scratch_mib"], "scratch_cap_mib": s["scratch_cap_mib"],
            "offline_tests": {"tests": offline["tests"], "skipped": offline["skipped"], "exit": offline["exit"]},
            "pins": {k: v["sha256"] for k, v in sorted(pins["pins"].items())}, "umami_files": pins["umami_files"],
            "targets": targets}


def main(argv):
    args = list(argv[1:])
    out = None
    if "--summary" in args:
        i = args.index("--summary")
        out = args[i + 1]
        del args[i:i + 2]
    path = args[0] if args else os.path.join(run.ROOT, "docs", "benchmarks", "outcome-compatibility.jsonl")
    with open(path) as fh:
        records = [json.loads(line) for line in fh if line.strip()]
    problems = verify(records)
    if out and not problems:
        with open(out, "w") as fh:
            json.dump(summarize(records), fh, indent=1, sort_keys=True)
            fh.write("\n")
    s = next((r for r in records if r.get("kind") == "summary"), {})
    for p in problems:
        print("PROBLEM: " + p)
    print("replayed {} checks over {} scenarios ({} real, {} fixture targets): {} mismatches, {} problems".format(
        s.get("checks"), len(s.get("scenarios", [])), s.get("real_targets"), s.get("fixture_targets"),
        s.get("mismatches"), len(problems)))
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
