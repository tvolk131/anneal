#!/usr/bin/env python3
"""Check the union of scheduled corpus shards against the reviewed inventory."""

import argparse
import hashlib
import json
from pathlib import Path
import tomllib

ROOT = Path(__file__).resolve().parents[2]
INVENTORY = ROOT / "docs/benchmarks/next-corpus-inventory.json"
OVERLAYS = ROOT / "scripts/next-verification/fixtures/manifest.toml"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def check_group(rows, entries, name):
    expected = {entry["id"]: entry for entry in entries}
    seen = set()
    for row in rows:
        label = row["id"]
        require(label in expected, f"{name}: unexpected {label}")
        require(label not in seen, f"{name}: duplicate {label}")
        seen.add(label)
        require(row["ok"] is True, f"{name}: {label} failed")
        if name == "examples":
            continue
        pins = expected[label]["pins"]
        if name == "survey":
            require((row["rev"], row["sha256"]) == (pins[0]["rev"], pins[0]["sha256"]),
                    f"{label}: wrong source")
            require(row["checkout_unchanged"] and row["fidelity"]["matches_archive"]
                    and row["checkout"]["sha256"] == row["fidelity"]["archive_tree_sha256"],
                    f"{label}: tree mismatch")
            for command in ("describe", "init-dry-run", "audit"):
                require(row["discovery"][command]["ok"] is True, f"{label}: {command} failed")
        else:
            def sources(items):
                return sorted((p["rev"], p["sha256"]) for p in items)
            require(sources(row["source_pins"]) == sources(pins), f"{label}: wrong sources")
            base = row["baseline"]
            require(base["complete"] and base["ok"] and base["cases_total"] > base["cases_skipped"],
                    f"{label}: baseline missing")
            require(not row["fault"]["ok"] and row["fault"]["cases_failed"] > 0,
                    f"{label}: no failed test for injected fault")
            require(row["parity"]["parity_ok"], f"{label}: missed recovery")
    require(seen == expected.keys(), f"{name}: missing {sorted(expected.keys() - seen)}")


def read_rows(path):
    header, *rows = map(json.loads, path.read_text().splitlines())
    return header, rows


def graduate_fixtures(catalog):
    paths = {catalog["catalog"], catalog["sources_build"]}
    for entry in catalog["entries"]:
        paths.add(entry["scenario"])
        paths.update(entry["patches"])
    return {name: hashlib.sha256((ROOT / name).read_bytes()).hexdigest() for name in paths}


def check_graduates(rows, inventory, mode):
    expected = {e["id"]: e["pins"][0] for e in inventory}
    require(expected and sorted(r["id"] for r in rows) == sorted(expected),
            "duplicate, missing or unexpected graduate")
    for row in rows:
        label = row["id"]
        source = row["source_pin"]
        require(all(source[k] == expected[label][k] for k in ("repo", "rev", "sha256")),
                f"{label}: wrong graduate source")
        require(row["ok"] and row["scratch_ok"] and row["anneal"]["ok"],
                f"{label}: failed graduate")
        # Reuse the checks applied to all managed executable scenarios.
        check_group([dict(row["anneal"], source_pins=[source], id=label)],
                    [{"id": label, "pins": [expected[label]]}], "scenarios")
        comparison = row["parity_comparison"]
        require(comparison["ok"] and comparison["native_skipped"] is (mode == "managed"),
                f"{label}: incorrect native comparison mode")
        if mode == "parity":
            require(row["native"]["isolation"] == "seatbelt" and row["native"]["ok"]
                    and comparison["clean_cases_match"] and comparison["clean_verdict_match"]
                    and comparison["fault_verdict_match"] and comparison["recovery_match"]
                    and comparison["native_fault_failed_cases"] > 0,
                    f"{label}: native agreement missing")
            native = row["native"]
            for stage in ("clean", "fault", "recovery"):
                phase = native[stage]
                cases = phase["cases"]
                broken = stage == "fault"
                require(cases["parsed"] and not phase["timed_out"] and not phase["over_budget"]
                        and phase["ok"] is (not broken) and (phase["exit_code"] != 0) == broken,
                        f"{label}: invalid native {stage} run")
                if broken:
                    require(cases["failed"] == comparison["native_fault_failed_cases"],
                            f"{label}: fault case count disagrees with native output")
                else:
                    base = row["anneal"]["baseline"]
                    require(cases["failed"] == 0 and cases["total"] > cases["skipped"]
                            and cases["total"] == comparison["native_clean_cases"]
                            and base["cases_total"] - base["cases_skipped"] == cases["total"] - cases["skipped"]
                            and base["cases_total"] - cases["total"]
                            == comparison["expected_case_delta"],
                            f"{label}: native {stage} count disagrees with comparison")


def summarize(shards, graduates=None):
    inventory = json.loads(INVENTORY.read_text())["entries"]
    if graduates:
        catalog = json.loads((INVENTORY.parent / "outcome-adoption-inventory.json").read_text())
        fixtures = graduate_fixtures(catalog)
    graduated = []
    scenarios = []
    survey = []
    examples = []
    overlays = []
    for number, folder in enumerate(shards, 1):
        report = json.loads((folder / "summary.json").read_text())
        require(report["profile"] == "scheduled" and report["shard"] == [number, len(shards)]
                and report["ok"], f"invalid shard {number}")
        steps = {s["step"]: s for s in report["steps"]}
        require(all(steps[key]["ok"] for key in ("validate", "unit", "analyze", "examples", "survey", "scenarios")),
                f"failed step in shard {number}")
        examples.extend(steps["examples"]["cases"])
        discovery, discovered = read_rows(folder / "survey.jsonl")
        executions, executed = read_rows(folder / "scenarios.jsonl")
        require(discovery["anneal_sha256"] == executions["anneal_sha256"], f"mixed binaries on shard {number}")
        survey.extend(discovered)
        scenarios.extend(executed)
        if graduates:
            header, cohort = read_rows(folder / "graduates.jsonl")
            require(header["anneal_sha256"] == executions["anneal_sha256"]
                    and header["skip_native"] is (graduates == "managed")
                    and header["fixtures_sha256"] == fixtures,
                    f"incorrect graduate run on shard {number}")
            graduated.extend(cohort)
        checks = folder / "regressions.json"
        if checks.exists():
            replay = json.loads(checks.read_text())
            require(replay["anneal_sha256"] == executions["anneal_sha256"], "wrong replay binary")
            overlays.extend(replay["trials"])
    if graduates:
        check_graduates(graduated, catalog["entries"], graduates)
        if graduates == "parity":
            declarations = tomllib.loads((ROOT / catalog["catalog"]).read_text())["integrations"]
            deltas = {r["id"]: r["native_parity"].get("expected_case_delta", 0) for r in declarations}
            for row in graduated:
                require(row["parity_comparison"]["expected_case_delta"] == deltas[row["id"]],
                        f"{row['id']}: undeclared native case count adjustment")
    check_group(examples, [e for e in inventory if e["tier"] == "examples"], "examples")
    check_group(survey, [e for e in inventory if e["tier"] == "survey"], "survey")
    check_group(scenarios, [e for e in inventory if e["tier"] in ("core", "wave")], "scenarios")
    expected = tomllib.loads(OVERLAYS.read_text())["trials"]
    require(sorted(t["id"] for t in overlays) == sorted(t["id"] for t in expected),
            "incomplete regression replay")
    for trial in overlays:
        for phase, code in (("overlay_baseline", 0), ("overlay_injected_failure", 1), ("overlay_repair", 0)):
            result = trial[phase]
            require(result["exit"] == code and result["assertions_passed"] and result["blockers_count"] == 0,
                    f"{trial['id']}: unexpected {phase} result")
    return {
        "version": 1,
        "exact_archive_copies": len(survey),
        "links": sum(r["checkout"]["symlinks"] for r in survey),
        "example_graphs": len(examples),
        "executable_scenarios": len(scenarios),
        "non_skipped_cases": sum(r["baseline"]["cases_total"] - r["baseline"]["cases_skipped"]
                                 for r in scenarios),
        "graduated_scenarios": len(graduated),
        "graduate_native_comparisons": len(graduated) if graduates == "parity" else 0,
        "scenario_faults_caught": len(scenarios),
        "additional_regressions_caught": len(overlays),
        "max_scenario_mib": max(r["scratch_mib"] for r in scenarios),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("shards", nargs="+", type=Path, help="Directories in shard order")
    parser.add_argument("--graduates", choices=("managed", "parity"))
    parser.add_argument("--out", type=Path)
    args = parser.parse_args()
    report = json.dumps(summarize(args.shards, args.graduates), indent=2)
    print(report)
    if args.out:
        args.out.write_text(report + "\n")


if __name__ == "__main__":
    main()
