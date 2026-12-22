"""Check saved regression results against the reviewed edits without executing upstream code."""

import argparse
from collections import Counter
import json
from pathlib import Path
import re
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
import cli

REPORTS = cli.REVIEWED_REPROS.parent


def check(rows, summary, *, binary=None):
    expected = cli.reviewed_regressions(cli.load_corpus_specs())
    if sorted(row["id"] for row in rows) != sorted(expected):
        raise ValueError("Missing, duplicate or unreviewed edit")
    if summary["config"]["mode"] != "overlay" or summary["shortcut_audit"]["violations"]:
        raise ValueError("Expected the reviewed additional checks")
    for key in ("anneal_sha256", "rustc_wrapper_sha256"):
        if not re.fullmatch("[a-f0-9]{64}", summary.get(key) or ""):
            raise ValueError(f"Missing or invalid {key}")
    if binary is not None and summary["anneal_sha256"] != binary:
        raise ValueError("Mutation and corpus binaries differ")
    totals = summary["totals"]
    if (totals["mutants_total"] != len(rows) or totals["mutants_executed"] != len(rows)
            or Counter(totals["verdicts"]) != Counter(killed=len(rows))
            or Counter(totals["repairs"]) != Counter(passed=len(rows))):
        raise ValueError("Incorrect mutation or repair counts")
    counts = Counter(row["repo"] for row in rows)
    if summary["by_repo"].keys() != counts.keys() or totals["repositories"] != len(counts):
        raise ValueError("Unexpected repository set")
    for repo, count in counts.items():
        meta = summary["by_repo"][repo]
        if (meta["native_oracle_baseline_ok"] is not True or meta["native_oracle_kind"] != "native_command"
                or any(meta[key] != count for key in ("total", "executed", "killed", "repair_passed"))):
            raise ValueError(f"{repo} has an invalid baseline or inconsistent counts")
    for row in rows:
        original = expected[row["id"]]
        if row["applied"] is not True or not cli.check_regression(row, original):
            raise ValueError(f"{row['id']} lacks the expected action failure, native failure or repair")
        for key in ("path", "line", "operator", "old_snippet", "new_snippet"):
            if row[key] != original[key]:
                raise ValueError(f"{row['id']} differs from the reviewed {key}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rows", type=Path, default=REPORTS / "outcomes-mutations-replay.jsonl")
    parser.add_argument("--summary", type=Path, default=REPORTS / "outcomes-mutations-replay-summary.json")
    parser.add_argument("--scenarios", type=Path, help="Require the binary used by this corpus shard.")
    args = parser.parse_args()
    binary = None
    if args.scenarios:
        with args.scenarios.open() as stream:
            binary = json.loads(next(stream))["anneal_sha256"]
        if not binary:
            parser.error("Missing corpus binary digest")
    rows = [json.loads(line) for line in args.rows.read_text().splitlines()]
    check(rows, json.loads(args.summary.read_text()), binary=binary)
    print(f"Verified {len(rows)} reviewed regressions and repairs across {len({r['repo'] for r in rows})} repositories")


if __name__ == "__main__":
    main()
