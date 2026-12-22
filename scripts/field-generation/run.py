"""Field-test cross-language generated contracts with the real Anneal CLI.

Each examples/field-* workspace follows schema -> generated client -> consumer
across two or three languages. For every workspace this runner copies the
example into a disposable Git checkout under target/field/generation and runs:

  clean      verify --full, setup, setup --check
  cutoff     schema edit with byte-identical contract: codegen is a cache hit,
             the materialized client is still fresh and unchanged
  positive   compatible schema addition: codegen re-executes, consumer passes,
             setup --check reports drift, setup regenerates the new field
  breaking   incompatible schema edit: only consumer actions fail
  recovery   reverted schema (plus a newline): verify passes and setup restores
             the clean client bytes

Run inside `nix develop --command python3 scripts/field-generation/run.py`.
`--replay FILE` re-checks recorded evidence offline without running Anneal.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time
import tempfile

ROOT = Path(__file__).resolve().parents[2]
SCRATCH = ROOT / "target/field/generation"
SCRATCH_LIMIT = 1 << 30
PHASES = ["clean", "cutoff", "positive", "breaking", "recovery"]
HIT = {"local", "remote"}

# Every edit is (path, before, after). Before must occur exactly once.
CASES = {
    "field-orders": dict(
        languages=["python", "javascript", "javascript"],
        schema="//api:contract", codegen="//codegen:client", consumer="//web:app",
        client="web/client/orders.mjs", cases=4, marker="note",
        cutoff=("api/contract.py", '"""Order contract.', '"""Order contract, reviewed.'),
        positive=("api/contract.py", "    items: list[LineItem]\n",
                  "    items: list[LineItem]\n    note: typing.Optional[str] = None\n"),
        breaking=("api/contract.py", "    quantity: int\n", "    count: int\n"),
    ),
    "field-telemetry": dict(
        languages=["python", "javascript", "rust"],
        schema="//schema:readings", codegen="//rustgen:bindings", consumer="//monitor:monitor",
        client="monitor/generated/readings.rs", cases=4, marker="pub unit: Option<String>",
        cutoff=("schema/readings.py", '"""Sensor reading contract', '"""Sensor reading contract (v1)'),
        positive=("schema/readings.py", "    ok: bool\n",
                  "    ok: bool\n    unit: typing.Optional[str] = None\n"),
        breaking=("schema/readings.py", "    celsius_milli: int\n", "    celsius_milli: str\n"),
    ),
    "field-ledger": dict(
        languages=["javascript", "python", "python"],
        schema="//contract:ledger", codegen="//pygen:client", consumer="//books:books",
        client="books/ledger_client/__init__.py", cases=4, marker="reference: Optional[str]",
        cutoff=("contract/ledger.mjs", "// Ledger contract owned", "// Ledger contract (v1) owned"),
        positive=("contract/ledger.mjs",
                  '    direction: { type: "enum", values: ["debit", "credit"], required: true },\n',
                  '    direction: { type: "enum", values: ["debit", "credit"], required: true },\n'
                  '    reference: { type: "string", required: false },\n'),
        breaking=("contract/ledger.mjs", 'amount_cents: { type: "integer"', 'amount_cents: { type: "string"'),
    ),
}


def apply_edit(text, edit):
    _, before, after = edit
    if text.count(before) != 1:
        raise ValueError(f"expected one edit site for {before!r}")
    return text.replace(before, after)


def label_of(action):
    return next((w for w in action.split() if w.startswith("//")), None)


def is_codegen(action, label):
    kind = action.split()[1] if len(action.split()) > 1 else ""
    return label_of(action) == label and kind in {"build", "generate"}


def summarize_verify(result):
    return dict(ok=result["ok"], mode=result["mode"], complete=result["complete"],
                summary=result["summary"],
                actions=[dict(action=a["action"], cache=a["cache"], code=a["code"],
                              cases=a.get("cases")) for a in result["actions"]])


def check_phase(case, record):
    """Raise unless the recorded phase evidence matches the field contract."""
    spec, phase, v = CASES[record["example"]], record["phase"], record["verify"]
    acts = v["actions"]
    codegen = [a for a in acts if is_codegen(a["action"], spec["codegen"])]
    schema = [a for a in acts if is_codegen(a["action"], spec["schema"])]
    consumer = [a for a in acts if label_of(a["action"]) == spec["consumer"]]
    tests = [a for a in consumer if a["cases"]]
    problems = []
    # A consumer that no longer compiles leaves its test run unexecuted, so
    # only the breaking phase may be incomplete.
    if not v["complete"] and phase != "breaking":
        problems.append("incomplete verification")
    if v["mode"] != ("full" if phase == "clean" else "affected"):
        problems.append(f"mode {v['mode']}")
    if not codegen or not schema or not consumer:
        problems.append("schema, codegen or consumer action missing")
    if phase == "breaking":
        failed = [a for a in acts if a["code"] != "ok"]
        if v["ok"] or record["verify_exit"] != 1 or not failed:
            problems.append("breaking edit was not rejected")
        if not {"test_failed", "action_failed"} & {a["code"] for a in failed}:
            problems.append("no consumer test or compile failure")
        if any(label_of(a["action"]) != spec["consumer"] for a in failed):
            problems.append("failure outside the consumer")
        if any(a["code"] != "ok" for a in schema + codegen):
            problems.append("generator failed instead of consumer")
        if any(a["cache"] in HIT for a in codegen):
            problems.append("codegen reused a stale client")
    else:
        if not v["ok"] or record["verify_exit"] != 0 or any(a["code"] != "ok" for a in acts):
            problems.append("verification failed")
        totals = sorted((a["cases"]["total"], a["cases"]["failed"], a["cases"]["skipped"]) for a in tests)
        if totals != [(case, 0, 0)]:
            problems.append(f"consumer cases {totals}")
    if phase == "cutoff":
        if any(a["cache"] in HIT for a in schema):
            problems.append("schema generator did not re-run")
        if not all(a["cache"] in HIT for a in codegen):
            problems.append("codegen re-ran on byte-identical contract")
        if record["check_before"] != 0 or record["client_sha"] != record["clean_sha"]:
            problems.append("cutoff changed the materialized client")
    if phase == "positive":
        if any(a["cache"] in HIT for a in codegen):
            problems.append("codegen hit cache on changed contract")
        if record["check_before"] != 1 or not record["stale_reported"]:
            problems.append("drift not reported before setup")
        if record["setup_exit"] != 0 or record["check_after"] != 0:
            problems.append("setup did not regenerate")
        if not record["marker_present"] or record["client_sha"] == record["clean_sha"]:
            problems.append("regenerated client lacks the new field")
    if phase == "breaking" and record["check_before"] != 1:
        problems.append("stale client not reported")
    if phase == "recovery":
        if record["setup_exit"] != 0 or record["check_after"] != 0:
            problems.append("setup did not recover")
        if record["client_sha"] != record["clean_sha"]:
            problems.append("recovered client differs from clean bytes")
    if problems:
        raise AssertionError(f"{record['example']} {phase}: {'; '.join(problems)}")


class Runner:
    def __init__(self, binary, workdir, env):
        self.binary, self.workdir, self.env = binary, workdir, env

    def run(self, *args, timeout=900):
        start = time.monotonic()
        proc = subprocess.run([str(self.binary), *args], cwd=self.workdir, env=self.env,
                              capture_output=True, text=True, timeout=timeout)
        return proc, round((time.monotonic() - start) * 1000)

    def git(self, *args):
        subprocess.run(["git", *args], cwd=self.workdir, env=self.env, check=True,
                       capture_output=True)


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest() if path.exists() else None


def field_example(name, binary, env, out, scratch):
    spec = CASES[name]
    work = scratch / name
    shutil.copytree(ROOT / "examples" / name, work, ignore=shutil.ignore_patterns(
        ".anneal", ".git", "node_modules", "target", ".venv", "__pycache__"))
    # A developer may already have run setup in the source workspace.
    (work / spec["client"]).unlink(missing_ok=True)
    r = Runner(binary, work, env)
    r.git("init", "-q")
    r.git("add", "-A")
    r.git("-c", "user.name=Field", "-c", "user.email=field@example.invalid",
          "commit", "-qm", "Adopt field example")
    client = work / spec["client"]
    clean_sha = None
    for phase in PHASES:
        edit = spec.get(phase)
        if edit:
            source = work / edit[0]
            source.write_text(apply_edit(source.read_text(), edit))
        elif phase == "recovery":
            # Restore the committed schema plus a trailing newline so the
            # affected graph re-verifies from the schema down.
            source = work / spec["cutoff"][0]
            source.write_text(source.read_text() + "\n")
        args = ["verify", "--json", "--explain"] + (["--full"] if phase == "clean" else [])
        proc, wall = r.run(*args)
        try:
            result = json.loads(proc.stdout)
        except json.JSONDecodeError:
            raise RuntimeError(f"{name} {phase}: no JSON: {proc.stderr[-800:]}")
        check, _ = r.run("setup", "--check")
        record = dict(example=name, phase=phase, languages=spec["languages"],
                      edit=None if not edit else dict(path=edit[0], before=edit[1], after=edit[2]),
                      verify_exit=proc.returncode, wall_ms=wall,
                      verify=summarize_verify(result), check_before=check.returncode,
                      stale_reported="STALE" in check.stdout + check.stderr)
        if phase in {"clean", "positive", "recovery"}:
            setup, _ = r.run("setup")
            after, _ = r.run("setup", "--check")
            record.update(setup_exit=setup.returncode, check_after=after.returncode)
        if phase == "clean":
            clean_sha = sha(client)
            if record["check_after"] != 0 or clean_sha is None:
                raise AssertionError(f"{name}: clean setup did not materialize {spec['client']}")
        record.update(client=spec["client"], client_sha=sha(client), clean_sha=clean_sha,
                      marker_present=client.exists() and spec["marker"] in client.read_text())
        if phase in {"cutoff", "positive", "breaking"}:
            r.git("checkout", "--", ".")
        check_phase(spec["cases"], record)
        print(json.dumps(record), file=out, flush=True)
        print(f"{name:16} {phase:9} exit={proc.returncode} {wall:6}ms {result['summary']}",
              file=sys.stderr, flush=True)


def scratch_bytes(scratch):
    return sum(p.stat().st_size for p in scratch.rglob("*") if p.is_file() and not p.is_symlink())


def replay(path):
    records = [json.loads(line) for line in Path(path).read_text().splitlines() if line.strip()]
    seen = {}
    for record in records:
        check_phase(CASES[record["example"]]["cases"], record)
        seen.setdefault(record["example"], []).append(record["phase"])
    if sorted(seen) != sorted(CASES) or any(p != PHASES for p in seen.values()):
        raise AssertionError(f"incomplete evidence: {seen}")
    print(f"replayed {len(records)} records across {len(seen)} examples")


def main():
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--anneal", type=Path, default=ROOT / "target/debug/anneal")
    parser.add_argument("--example", choices=CASES, action="append")
    parser.add_argument("--out", type=Path, help="write JSONL evidence here instead of stdout")
    parser.add_argument("--replay", type=Path, help="re-check recorded JSONL without running")
    args = parser.parse_args()
    if args.replay:
        return replay(args.replay)
    if "ANNEAL_TOOLCHAIN_MANIFEST" not in os.environ:
        sys.exit("run inside `nix develop --command python3 ...`")
    env = {k: v for k, v in os.environ.items() if not k.startswith(("ANNEAL_", "GIT_"))}
    env.update(ANNEAL_TOOLCHAIN_MANIFEST=os.environ["ANNEAL_TOOLCHAIN_MANIFEST"],
               ANNEAL_STORE_DIR="local", GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
    SCRATCH.mkdir(parents=True, exist_ok=True)
    out = args.out.open("w") if args.out else sys.stdout
    try:
        with tempfile.TemporaryDirectory(dir=SCRATCH) as tmp:
            for name in dict.fromkeys(args.example or CASES):
                field_example(name, args.anneal.resolve(), env, out, Path(tmp))
                size = scratch_bytes(Path(tmp))
                print(f"scratch bytes {size}", file=sys.stderr)
                if size > SCRATCH_LIMIT:
                    sys.exit(f"scratch exceeded {SCRATCH_LIMIT} bytes")
    finally:
        if args.out:
            out.close()


if __name__ == "__main__":
    main()
