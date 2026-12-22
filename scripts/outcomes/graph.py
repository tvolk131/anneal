"""Require a complete root reachability audit without suppressing other findings."""

import argparse
import json
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[2]


def check(report):
    hygiene = report["hygiene"]
    if not (report["ok"] and hygiene["complete"] and hygiene["entrypoints"] == "closed"
            and hygiene["unused_intermediates"] == "deny" and hygiene["definite_unused"] == 0
            and hygiene["reachable"] == report["graph"]["targets"]):
        issues = [fact for fact in report["facts"] if fact["code"] == "unused_intermediate"]
        raise ValueError(f"root reachability audit failed: {hygiene}, {issues}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--anneal", type=Path, required=True)
    args = parser.parse_args()
    data = subprocess.check_output([args.anneal.resolve(), "--workspace-root", ROOT, "audit", "--json"])
    audit = json.loads(data)
    check(audit)
    print(json.dumps(audit["hygiene"], sort_keys=True))
