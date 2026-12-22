"""Scenario runner for examples/standard-contracts.

Copies each example into scratch, runs `anneal verify --full --json` through a
fixed sequence of edits and checks the cache state of every named action:

  cold      empty store: everything runs and passes
  warm      no edit: nothing reruns (service-backed tests always run)
  cutoff    an internal edit: the producer reruns, its output bytes do not
            change, every consumer is a cache hit
  break     a contract change: the consumers that relied on it fail, the
            others still pass
  recovery  the fix: everything passes again

Run inside the services shell so the `postgres` toolchain exists:

  nix develop .#services --command python3 -B scripts/next-stdlib/run.py

Results go to docs/benchmarks/next-stdlib.jsonl (one row per step).
Exit status is 1 if any expectation does not hold.
"""

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
EXAMPLES = os.path.join(ROOT, "examples", "standard-contracts")

# Expected states: ran (ok, executed), hit (ok, cache hit), ok (either),
# fail (the action itself failed), blocked (a dependency failed).


def replace(path, old, new):
    return ("replace", path, old, new)


def write(path, text):
    return ("write", path, text)


OPENAPI_APP = "api/orders_api/app.py"
OPENAPI = {
    "name": "openapi-npm",
    "steps": [
        {"step": "cold", "edits": [], "expect": {
            "genrule //api:openapi": "ran", "genrule //api:ts": "ran", "command_test //api:compat": "ran",
            "command_test //web:typecheck": "ran", "command_test //admin:typecheck": "ran",
            "command_test //pyclient:contract_test": "ran", "command_test //api:unit": "ran"}},
        {"step": "warm", "edits": [], "max_executed": 0, "expect": {
            "genrule //api:openapi": "hit", "command_test //web:typecheck": "hit"}},
        {"step": "cutoff", "note": "handler body and API_VERSION edited (version is dropped from the contract)",
         "edits": [
             replace(OPENAPI_APP, "    return sum(i.quantity * i.unit_price_cents for i in items)",
                     "    total = 0\n    for item in items:\n        total += item.quantity * item.unit_price_cents\n    return total"),
             replace(OPENAPI_APP, 'API_VERSION = "1.4.0"', 'API_VERSION = "1.4.1"'),
         ],
         "expect": {
             "genrule //api:openapi": "ran", "command_test //api:unit": "ran",
             "genrule //api:ts": "hit", "command_test //api:compat": "hit",
             "command_test //web:typecheck": "hit", "command_test //admin:typecheck": "hit",
             "command_test //pyclient:contract_test": "hit"}},
        {"step": "break", "note": "response field total_cents renamed to amount_cents",
         "edits": [
             replace(OPENAPI_APP, "    total_cents: int\n", "    amount_cents: int\n"),
             replace(OPENAPI_APP, "total_cents=order_total", "amount_cents=order_total"),
             replace("api/test_app.py", "order.total_cents", "order.amount_cents"),
         ],
         "expect": {
             "genrule //api:openapi": "ran", "genrule //api:ts": "ran", "command_test //api:unit": "ran",
             "command_test //api:compat": "fail", "command_test //web:typecheck": "fail",
             "command_test //pyclient:contract_test": "fail", "command_test //admin:typecheck": "ran"}},
        {"step": "recovery", "note": "rename reverted; additive optional field currency instead",
         "edits": [
             replace(OPENAPI_APP, "    amount_cents: int\n    note: str | None = None\n",
                     "    total_cents: int\n    note: str | None = None\n    currency: str = \"USD\"\n"),
             replace(OPENAPI_APP, "amount_cents=order_total", "total_cents=order_total"),
             replace("api/test_app.py", "order.amount_cents", "order.total_cents"),
         ],
         "expect": {
             "genrule //api:openapi": "ran", "genrule //api:ts": "ran", "command_test //api:compat": "ran",
             "command_test //web:typecheck": "ran", "command_test //admin:typecheck": "ran",
             "command_test //pyclient:contract_test": "ran"}},
    ],
}

RUST_LIB = "core/src/lib.rs"
RUST = {
    "name": "rust-ts",
    "steps": [
        {"step": "cold", "edits": [], "expect": {
            "genrule //core:ts": "ran", "command_test //web:typecheck": "ran",
            "command_test //desktop:typecheck": "ran"}},
        {"step": "warm", "edits": [], "max_executed": 0, "expect": {
            "genrule //core:ts": "hit", "command_test //web:typecheck": "hit"}},
        {"step": "cutoff", "note": "TaskBoard internals edited; exported types unchanged",
         "edits": [replace(RUST_LIB, "let title = title.trim().to_owned();", "let title = title.trim().to_string();")],
         "expect": {
             "genrule //core:ts": "ran", "command_test //web:typecheck": "hit",
             "command_test //desktop:typecheck": "hit"}},
        {"step": "break", "note": "Task.due_date renamed to deadline (TS: dueDate -> deadline)",
         "edits": [
             replace(RUST_LIB, "pub due_date: Option<String>", "pub deadline: Option<String>"),
             replace(RUST_LIB, "due_date: None", "deadline: None"),
             replace(RUST_LIB, 'ts.contains("dueDate: string | null")', 'ts.contains("deadline: string | null")'),
         ],
         "expect": {
             "genrule //core:ts": "ran", "command_test //web:typecheck": "fail",
             "command_test //desktop:typecheck": "ran"}},
        {"step": "recovery", "note": "web consumer updated to the new field",
         "edits": [replace("web/src/board.ts", "task.dueDate ? ` (due ${task.dueDate})`",
                           "task.deadline ? ` (due ${task.deadline})`")],
         "expect": {
             "genrule //core:ts": "hit", "command_test //web:typecheck": "ran",
             "command_test //desktop:typecheck": "hit"}},
    ],
}

PG_QUERIES = "db/queries.sql"
POSTGRES = {
    "name": "postgres",
    "needs": "postgres",
    "steps": [
        {"step": "cold", "edits": [], "expect": {
            "genrule //db:schema": "ran", "genrule //db:py": "ran", "genrule //db:ts": "ran",
            "command_test //billing:unit": "ran", "command_test //dashboard:typecheck": "ran",
            "command_test //billing:live_fresh": "ran", "command_test //billing:live_upgrade": "ran"}},
        {"step": "warm", "edits": [], "max_executed": 2, "note": "the two service-backed tests always run",
         "expect": {
             "genrule //db:schema": "hit", "command_test //billing:unit": "hit",
             "command_test //billing:live_fresh": "ran"}},
        {"step": "cutoff", "note": "comment and formatting edit to a migration",
         "edits": [replace("db/migrations/0001_customers_invoices.sql", "    memo text\n",
                           "    -- Free text printed on the invoice.\n    memo   text\n")],
         "expect": {
             "genrule //db:schema": "ran", "genrule //db:py": "hit", "genrule //db:ts": "hit",
             "command_test //billing:unit": "hit", "command_test //dashboard:typecheck": "hit",
             "command_test //billing:live_upgrade": "ran"}},
        {"step": "break", "note": "new migration renames invoices.amount_cents; queries still use it",
         "edits": [
             write("db/migrations/0003_rename_amount.sql",
                   "ALTER TABLE invoices RENAME COLUMN amount_cents TO total_cents;\n"),
             replace("db/BUILD.anneal", '    "migrations/0002_invoice_status.sql",\n',
                     '    "migrations/0002_invoice_status.sql",\n    "migrations/0003_rename_amount.sql",\n'),
         ],
         "expect": {
             "genrule //db:schema": "fail", "command_test //billing:unit": "blocked",
             "command_test //dashboard:typecheck": "blocked"}},
        {"step": "recovery", "note": "queries read total_cents and keep the amount_cents result name",
         "edits": [
             replace(PG_QUERIES, "SELECT i.id, c.email, i.amount_cents,", "SELECT i.id, c.email, i.total_cents AS amount_cents,"),
             replace(PG_QUERIES, "INSERT INTO invoices (customer_id, amount_cents,", "INSERT INTO invoices (customer_id, total_cents,"),
             replace(PG_QUERIES, "sum(i.amount_cents)", "sum(i.total_cents)"),
         ],
         "expect": {
             "genrule //db:schema": "ran", "genrule //db:py": "ran", "genrule //db:ts": "ran",
             "command_test //billing:unit": "ran", "command_test //dashboard:typecheck": "ran",
             "command_test //billing:live_fresh": "ran", "command_test //billing:live_upgrade": "ran"}},
        {"step": "break-enum", "note": "new migration adds invoice_status 'refunded'; consumers lack a case",
         "edits": [
             write("db/migrations/0004_refunds.sql", "ALTER TYPE invoice_status ADD VALUE 'refunded';\n"),
             replace("db/BUILD.anneal", '    "migrations/0003_rename_amount.sql",\n',
                     '    "migrations/0003_rename_amount.sql",\n    "migrations/0004_refunds.sql",\n'),
         ],
         "expect": {
             "genrule //db:schema": "ran", "genrule //db:py": "ran", "genrule //db:ts": "ran",
             "command_test //billing:unit": "fail", "command_test //dashboard:typecheck": "fail",
             "command_test //billing:live_fresh": "ran", "command_test //billing:live_upgrade": "ran"}},
        {"step": "recovery-enum", "note": "both consumers handle 'refunded'",
         "edits": [
             replace("billing/invoices.py", '    "void": "Void",\n', '    "void": "Void",\n    "refunded": "Refunded",\n'),
             replace("dashboard/src/balances.ts", '      return "red";\n', '      return "red";\n    case "refunded":\n      return "blue";\n'),
         ],
         "expect": {
             "genrule //db:schema": "hit", "genrule //db:ts": "hit",
             "command_test //billing:unit": "ran", "command_test //dashboard:typecheck": "ran"}},
    ],
}

SCENARIOS = [OPENAPI, RUST, POSTGRES]
IGNORE = shutil.ignore_patterns(".anneal", "target", "node_modules", "__pycache__", "generated", "bindings")


def apply_edit(ws, edit):
    kind, rel = edit[0], edit[1]
    path = os.path.join(ws, rel)
    if kind == "write":
        with open(path, "w") as f:
            f.write(edit[2])
        return
    with open(path) as f:
        text = f.read()
    if text.count(edit[2]) != 1:
        raise SystemExit(f"run.py: edit target not found exactly once in {rel}: {edit[2]!r}")
    with open(path, "w") as f:
        f.write(text.replace(edit[2], edit[3]))


def state(action):
    if action["code"] == "ok":
        return "hit" if action.get("cache") not in (None, "none") else "ran"
    return "blocked" if action["code"] == "dependency_failed" else "fail"


def matches(expected, actual):
    return actual == expected or (expected == "ok" and actual in ("ran", "hit"))


def has_toolchain(name):
    manifest = os.environ.get("ANNEAL_TOOLCHAIN_MANIFEST")
    if not manifest or not os.path.exists(manifest):
        return False
    with open(manifest) as f:
        return name in json.load(f).get("toolchains", {})


def run_example(spec, anneal, scratch, rows):
    ws = os.path.join(scratch, "run", spec["name"])
    store = os.path.join(scratch, "run-store", spec["name"])
    shutil.copytree(os.path.join(EXAMPLES, spec["name"]), ws, ignore=IGNORE)
    env = dict(os.environ, ANNEAL_STORE_DIR=store, CARGO_HOME=os.path.join(scratch, "cargo-home"))
    failures = 0
    for step in spec["steps"]:
        for edit in step["edits"]:
            apply_edit(ws, edit)
        start = time.monotonic()
        proc = subprocess.run([anneal, "verify", "--full", "--json"], cwd=ws, env=env,
                              capture_output=True, text=True)
        wall = round(time.monotonic() - start, 2)
        try:
            report = json.loads(proc.stdout)
        except json.JSONDecodeError:
            report = {"error": {"code": "no_json_report", "message": proc.stderr[-2000:]}}
        if "actions" not in report:
            # Verification never reached the action graph; later steps would be meaningless.
            rows.append({"example": spec["name"], "step": step["step"], "wall_s": wall, "ok": False,
                         "expectations_met": False, "error": report.get("error"), "stderr": proc.stderr[-2000:]})
            print(f"ERROR {spec['name']:<12} {step['step']:<13} verify did not run: {json.dumps(report.get('error'))}")
            return failures + 1
        states = {a["action"]: state(a) for a in report["actions"]}
        problems = []
        for name, want in step["expect"].items():
            got = states.get(name, "absent")
            if not matches(want, got):
                problems.append(f"{name}: expected {want}, got {got}")
        executed = report["summary"]["executed"]
        if "max_executed" in step and executed > step["max_executed"]:
            ran = sorted(n for n, s in states.items() if s == "ran")
            problems.append(f"executed {executed} > {step['max_executed']}: {ran}")
        should_pass = all(v != "fail" for v in step["expect"].values())
        if report["ok"] != should_pass:
            problems.append(f"report ok={report['ok']}, expected {should_pass}")
        failed = sorted(n for n, s in states.items() if s in ("fail", "blocked"))
        messages = {a["action"]: (a.get("message") or "")[:400] for a in report["actions"]
                    if state(a) == "fail"}
        row = {
            "example": spec["name"], "step": step["step"], "note": step.get("note"),
            "wall_s": wall, "ok": report["ok"], "complete": report.get("complete"),
            "executed": executed, "local_hits": report["summary"]["local_hits"],
            "expected": step["expect"], "observed": {n: states.get(n, "absent") for n in step["expect"]},
            "failed_or_blocked": failed, "failure_messages": messages,
            "expectations_met": not problems, "problems": problems,
        }
        rows.append(row)
        flag = "PASS" if not problems else "MISMATCH"
        print(f"{flag}  {spec['name']:<12} {step['step']:<13} {wall:>7.2f}s  executed={executed:<3} "
              f"hits={row['local_hits']:<3} ok={report['ok']}" + "".join("\n      " + p for p in problems))
        failures += bool(problems)
    return failures


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--anneal", default=os.path.join(ROOT, "target", "debug", "anneal"))
    ap.add_argument("--scratch", default=os.path.join(ROOT, "target", "next", "stdlib"))
    ap.add_argument("--out", default=os.path.join(ROOT, "docs", "benchmarks", "next-stdlib.jsonl"))
    ap.add_argument("--only", action="append", choices=[s["name"] for s in SCENARIOS], help="run only these examples")
    ap.add_argument("--keep", action="store_true", help="keep scratch workspaces and stores")
    args = ap.parse_args(argv)
    if not os.path.exists(args.anneal):
        raise SystemExit(f"run.py: {args.anneal} not found (build it, or pass --anneal)")
    os.makedirs(args.scratch, exist_ok=True)
    # TemporaryDirectory also removes the store's read-only dependency templates.
    with tempfile.TemporaryDirectory(
        prefix="contracts-", dir=os.path.abspath(args.scratch), delete=not args.keep
    ) as scratch:
        rows, failures = [], 0
        for spec in SCENARIOS:
            if args.only and spec["name"] not in args.only:
                continue
            if spec.get("needs") and not has_toolchain(spec["needs"]):
                print(f"SKIP  {spec['name']}: no {spec['needs']} toolchain (run inside nix develop .#services)")
                rows.append({"example": spec["name"], "step": "skipped", "reason": f"no {spec['needs']} toolchain"})
                continue
            failures += run_example(spec, os.path.abspath(args.anneal), scratch, rows)
        if args.keep:
            print(f"Kept scratch in {scratch}")
    os.makedirs(os.path.dirname(os.path.abspath(args.out)), exist_ok=True)
    with open(args.out, "w") as f:
        for row in rows:
            f.write(json.dumps(row, sort_keys=True) + "\n")
    print(f"{len(rows)} steps, {failures} mismatch(es) -> {os.path.relpath(args.out, ROOT)}")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
