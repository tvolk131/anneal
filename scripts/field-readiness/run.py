"""Check actual target analysis for the apparently ready adoption cohort on Linux."""
import argparse
import hashlib
import json
import zipfile
import os
from pathlib import Path
import re
import shlex
import sys
import tempfile

STUDY = Path(__file__).resolve().parents[1] / "field-adoption"
sys.path.insert(0, str(STUDY))
from run_field_study import clean_env, ensure_archive, run_anneal, safe_extract


SAMPLE = {"commander", "jinja"}


def verdict(result):
    if result["timed_out"]:
        return {"status": "timeout"}
    report = json.loads(result["stdout"])
    actions = report.get("actions", [])
    cases = [a["cases"] for a in actions if a.get("cases")]
    executed_cases = sum(c["total"] - c["skipped"] for c in cases)
    ok = (result["rc"] == 0 and report.get("complete") is True and report.get("ok") is True
          and executed_cases > 0 and not any(c["failed"] for c in cases))
    return {"status": "verified" if ok else "unconfirmed", "exit": result["rc"],
            "complete": report.get("complete"), "summary": report.get("summary"),
            "non_skipped_cases": executed_cases, "failed_cases": sum(c["failed"] for c in cases),
            "failures": [{"action": a["action"], "code": a["code"]} for a in actions
                         if a["code"] not in ("ok", "dependency_failed")][:5]}


def prepare_commander_links(repo):
    # Only recreate the three reviewed relative fixtures inside the test
    # sandbox. Keep the upstream test command and every assertion intact.
    expected = {"pmlink": "./pm", "other-dir/pm": "../pm",
                "another-dir/pm": "../other-dir/pm"}
    for name, link in expected.items():
        # tarfile's data filter normalizes "./pm" to "pm" on recent Python.
        actual = os.readlink(repo / "tests/fixtures" / name)
        if actual != link and not (name == "pmlink" and actual == "pm"):
            raise ValueError(f"unexpected link for {name}")
    # Inline setup avoids adding a new file to the project's lint scope.
    setup = "const fs=require('node:fs');" + "".join(
        f"fs.mkdirSync('tests/fixtures/{Path(name).parent}',{{recursive:true}});"
        f"fs.symlinkSync('{link}','tests/fixtures/{name}');"
        for name, link in expected.items()
    )
    manifest = repo / "package.json"
    content = manifest.read_text()
    test = json.loads(content)["scripts"]["test"]
    if content.count(json.dumps(test)) != 1:
        raise ValueError("expected a unique Commander test command")
    amended = "node -e " + shlex.quote(setup) + " && " + test
    manifest.write_text(content.replace(json.dumps(test), json.dumps(amended)))


def run(binary, entry, cache, verify=False):
    archive = ensure_archive(entry, cache, False)
    with tempfile.TemporaryDirectory() as tmp:
        scratch = Path(tmp)
        repo = safe_extract(archive, scratch / "project")
        env = clean_env(scratch, scratch / "store")
        env.update(HOME=tmp, XDG_CONFIG_HOME=tmp, CARGO_NET_OFFLINE="true")
        def cli(*args):
            result = run_anneal(binary, repo, ["--require-enforced", *args], env)
            if result["timed_out"] or result["rc"] < 0:
                raise RuntimeError(f"aborted {entry['id']} {args}")
            return result
        if cli("init")["rc"]:
            raise RuntimeError(f"failed to scaffold {entry['id']}")
        description = json.loads(cli("describe", "--json")["stdout"])
        targets = [d["target"] for d in description["descriptions"] if "test" in d["supports"]]
        results = []
        for target in targets:
            probe = cli("doctor", target, "--json")
            report = json.loads(probe["stdout"])
            issues = report.get("issues") or [report.get("error", {}).get("message", "")]
            message = " ".join(issues[0].splitlines())
            message = re.sub(r"/nix/store/[^/ ]+", "<tool>", message.replace(tmp, "<scratch>"))
            results.append({"target": target, "ok": probe["rc"] == 0 and report.get("ok") is True,
                            "issue": message[:700]})
        row = {"id": entry["id"], "sha256": entry["archive_sha256"], "tests": results,
               "all_analyzed": bool(results) and all(t["ok"] for t in results)}
        if verify and row["all_analyzed"]:
            def verify_pair():
                pair = {}
                for step in ("cold", "repeat"):
                    result = run_anneal(binary, repo, ["--require-enforced", "--jobs", "4",
                                        "verify", "--full", "--json"], env, timeout=240)
                    pair[step] = verdict(result)
                    if pair[step]["status"] != "verified":
                        break
                return pair
            row.update(verify_pair())
            if entry["id"] == "commander" and row["cold"].get("failed_cases") == 2:
                prepare_commander_links(repo)
                pair = verify_pair()
                row["explicit_link_repair"] = {"first": pair.pop("cold"), **pair}
        return row


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--anneal", type=Path, required=True)
    parser.add_argument("--archives", type=Path, required=True)
    parser.add_argument("--study", type=Path, help="override the archived field adoption study")
    parser.add_argument("--cohort", choices=("before", "after"), default="before")
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--verify-sample", action="store_true",
                        help="run full verification on the two reviewed pins with locked downloads")
    args = parser.parse_args()
    if sys.platform != "linux" or not os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST"):
        parser.error("run on Linux with an enforced sandbox and manifest")
    binary = args.anneal.resolve(strict=True)
    source = args.study or zipfile.Path(STUDY.parents[1] / "docs/benchmarks/field.zip") / "field-adoption.json"
    study = json.loads(source.read_text(encoding="utf-8"))
    repos = study.get(args.cohort, study)["repos"]
    cohort = {r["id"]: r["archive_sha256"] for r in repos
              if r["adoption_tier"] == "ready_for_verify_with_test"}
    entries = json.loads((STUDY / "corpus.json").read_text())["repos"]
    if not cohort or cohort != {e["id"]: e["archive_sha256"] for e in entries if e["id"] in cohort}:
        parser.error("missing or inconsistent static cohort")
    if args.verify_sample and not SAMPLE.issubset(cohort):
        parser.error("sample absent from this cohort")
    rows = []
    for entry in entries:
        if entry["id"] in cohort and (not args.verify_sample or entry["id"] in SAMPLE):
            result = run(binary, entry, args.archives, args.verify_sample)
            print(json.dumps(result), flush=True)
            rows.append(result)
    args.out.write_text(json.dumps({
        "platform": "linux", "stage": "verify" if args.verify_sample else "doctor", "anneal_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
        "toolchain_sha256": hashlib.sha256(Path(os.environ["ANNEAL_TOOLCHAIN_MANIFEST"]).read_bytes()).hexdigest(),
        "repos": rows,
    }, indent=2) + "\n")


if __name__ == "__main__":
    main()
