"""Replay the eight known gaps with the candidate's normal and strict policies."""
import argparse
import json
from pathlib import Path
import tempfile

from run import (REGRESSION_TRIALS, load_study_specs, locate_or_fetch_tarball,
                 prepare_adopted_checkout, run_anneal_json, sha256_file)


def check(binary, root, args):
    rc, doc = run_anneal_json(binary, root, ["verify", "--json", *args])
    if rc not in (0, 1) or type(doc.get("complete")) is not bool:
        raise RuntimeError(f"verification unavailable in {root.name}, exit {rc}")
    return {"exit": rc, "ok": doc["ok"], "complete": doc["complete"],
            "blockers": sorted({b["code"] for b in doc.get("blockers", [])}),
            "summary": doc["summary"]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--anneal", required=True, type=Path)
    parser.add_argument("--out", required=True, type=Path)
    args = parser.parse_args()
    binary = args.anneal.resolve(strict=True)
    specs = {s["id"]: s for s in load_study_specs()}
    trials = []
    for t in REGRESSION_TRIALS:
        spec = specs[t["repo"]]
        archive = locate_or_fetch_tarball(spec, binary)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / spec["id"]
            prepare_adopted_checkout(spec, archive, root)
            clean = check(binary, root, ["--full"])
            target = root / t["path"]
            original = target.read_text()
            if t["old"] not in original:
                raise ValueError(f"missing edit for {t['id']}")
            target.write_text(original.replace(t["old"], t["new"], 1))
            default = check(binary, root, [])
            strict = check(binary, root, ["--strict"])
            trials.append({"id": t["id"], "archive_sha256": spec["pin"]["sha256"],
                           "clean": clean, "default": default, "strict": strict})
            print(t["id"], clean["exit"], default["exit"], strict["exit"], flush=True)
    args.out.write_text(json.dumps({"binary_sha256": sha256_file(binary), "trials": trials},
                                   indent=2) + "\n")


if __name__ == "__main__":
    main()
