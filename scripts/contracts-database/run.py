#!/usr/bin/env python3
"""Opt-in live run of the PostgreSQL migration -> bindings -> app contract chain.

Run from the repository root inside the Nix services shell (pinned PostgreSQL 16):

    nix develop .#services --command python3 scripts/contracts-database/run.py \
        --anneal target/debug/anneal

It copies examples/contracts-database into target/contracts/database/run,
applies each scenario edit to that copy only, runs `anneal verify --full --json`
plus `anneal setup`, repeats the same checks natively (private initdb clusters,
`python3 -m unittest`) for parity, writes sanitized JSONL evidence and deletes
the scratch copy. It never touches Git, the network or the real example.
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
EXAMPLE = ROOT / "examples" / "contracts-database"
SCRATCH = ROOT / "target" / "contracts" / "database"
SCRATCH_LIMIT = 1 << 30
TESTS = ["//:app_fresh", "//:app_upgrade", "//:upgrade_contract"]
M3 = "db/migrations/0003_change.sql"

RENAME_TOTAL = (
    "-- 0003 (breaking): rename invoices.total_cents\n"
    "ALTER TABLE invoices RENAME COLUMN total_cents TO amount_cents;\n"
)
ADD_MEMO = (
    "-- 0003 (compatible): optional free-text memo on invoices\n"
    "ALTER TABLE invoices ADD COLUMN memo text;\n"
)


# --- scenario edits (pure file operations on the scratch copy) ---------------

def add_migration(ws: Path, body: str) -> None:
    (ws / M3).write_text(body)
    build = ws / "BUILD.anneal"
    text = build.read_text()
    anchor = '    "db/migrations/0002_invoice_status.sql",\n'
    if M3 not in text:
        assert anchor in text, "BUILD.anneal MIGRATIONS anchor missing"
        text = text.replace(anchor, anchor + f'    "{M3}",\n')
    build.write_text(text)


def remove_migration(ws: Path) -> None:
    (ws / M3).unlink(missing_ok=True)
    build = ws / "BUILD.anneal"
    build.write_text(build.read_text().replace(f'    "{M3}",\n', ""))


def rename_in_queries(ws: Path, old: str, new: str) -> None:
    q = ws / "db" / "queries.sql"
    q.write_text(re.sub(rf"\b{old}\b", new, q.read_text()))


def restore(ws: Path, rel: str) -> None:
    shutil.copy2(EXAMPLE / rel, ws / rel)


SCENARIOS = [
    # (name, description, edit, expected anneal verdicts)
    ("cold", "fresh copy, empty Anneal store", lambda ws: None,
     {"//:bindings": "ok", **{t: "ok" for t in TESTS}}),
    ("warm", "no edit", lambda ws: None,
     {"//:bindings": "ok", **{t: "ok" for t in TESTS}}),
    ("breaking_query", "0003 renames total_cents; queries.sql unchanged",
     lambda ws: add_migration(ws, RENAME_TOTAL),
     {"//:bindings": "fail", **{t: "blocked" for t in TESTS}}),
    ("breaking_consumer", "0003 renames total_cents; queries.sql follows, app code does not",
     lambda ws: rename_in_queries(ws, "total_cents", "amount_cents"),
     {"//:bindings": "ok", "//:app_fresh": "fail", "//:app_upgrade": "fail",
      "//:upgrade_contract": "fail"}),
    ("recovery", "revert 0003 and queries.sql",
     lambda ws: (remove_migration(ws), restore(ws, "db/queries.sql")),
     {"//:bindings": "ok", **{t: "ok" for t in TESTS}}),
    ("compatible", "0003 adds nullable invoices.memo",
     lambda ws: add_migration(ws, ADD_MEMO),
     {"//:bindings": "ok", **{t: "ok" for t in TESTS}}),
]


# --- result parsing ----------------------------------------------------------

def verdicts(report: dict) -> dict[str, dict]:
    out: dict[str, dict] = {}
    for a in report.get("actions", []):
        m = re.match(r"^\S+ (//\S+)$", a.get("action", ""))
        if not m:
            continue
        code = a.get("code")
        status = "ok" if code == "ok" else (
            "blocked" if code in ("dependency_failed", "blocked") or "block" in str(code) else "fail")
        out[m.group(1)] = {"status": status, "cache": a.get("cache"), "cases": a.get("cases"),
                           "code": code, "message": a.get("message")}
    return out


def blocked_from_text(text: str) -> set[str]:
    return set(re.findall(r"(?:BLOCKED|blocked)\s+\S+\s+(//\S+)", text))


def sanitize(text: str) -> str:
    # Match service directories before replacing the platform temp root.
    text = re.sub(r"(?:/private)?/tmp/asvc-[A-Za-z0-9]+", "<svc-tmp>", text)
    for p, r in ((str(ROOT), "<repo>"), (str(Path.home()), "~"), (tempfile.gettempdir(), "<tmp>")):
        text = text.replace(p, r)
    text = re.sub(r"\S*/\.anneal/local/sandboxes/[^/\s]+/", "<sandbox>/", text)
    return text


def excerpt(message) -> str:
    lines = [l for l in sanitize(str(message or "")).splitlines()
             if re.search(r"Error|error|FAIL|not ok|does not exist|gen_bindings", l)]
    return "\n".join(lines[-6:])[:800]


def tree_size(path: Path) -> int:
    total = 0
    for dirpath, _, files in os.walk(path):
        for f in files:
            try:
                total += os.lstat(os.path.join(dirpath, f)).st_size
            except OSError:
                pass
    return total


# --- native parity -------------------------------------------------------------

class Cluster:
    """A private PostgreSQL cluster on a short Unix socket path, no TCP."""

    def __init__(self, base: Path, name: str):
        self.data = base / name
        self.sock = Path(tempfile.mkdtemp(prefix="cdb", dir="/tmp" if len(str(base)) > 70 else base))

    def env(self) -> dict:
        return {**os.environ, "PGHOST": str(self.sock), "PGUSER": "anneal", "PGDATABASE": "postgres",
                "PGPORT": "5432"}

    def __enter__(self):
        subprocess.run(["initdb", "-D", str(self.data), "-U", "anneal", "-A", "trust", "--no-sync",
                        "-E", "UTF8", "--locale=C"], check=True, capture_output=True)
        subprocess.run(["pg_ctl", "-D", str(self.data), "-l", str(self.data / "log"), "-w", "-o",
                        f"-k {self.sock} -c listen_addresses= -F", "start"], check=True,
                       capture_output=True)
        return self

    def __exit__(self, *exc):
        subprocess.run(["pg_ctl", "-D", str(self.data), "-m", "immediate", "-w", "stop"],
                       capture_output=True)
        shutil.rmtree(self.data, ignore_errors=True)
        shutil.rmtree(self.sock, ignore_errors=True)


def sh(cmd: str, ws: Path, env: dict) -> subprocess.CompletedProcess:
    return subprocess.run(["sh", "-ec", cmd], cwd=ws, env=env, capture_output=True, text=True)


def native(ws: Path, anneal: list[str], base: Path) -> dict:
    """Same chain without Anneal's sandbox: setup writes bindings, then
    migrations and tests run against host-managed clusters."""
    out: dict[str, str] = {}
    setup = subprocess.run(anneal + ["setup"], cwd=ws, capture_output=True, text=True)
    out["//:bindings"] = "ok" if setup.returncode == 0 else "fail"
    if setup.returncode != 0:
        return {**out, **{t: "blocked" for t in TESTS}}
    migrations = " ".join(p.stem for p in sorted((ws / "db/migrations").glob("*.sql")))
    with Cluster(base, "fresh") as c:
        r = sh("sh db/migrate.sh >/dev/null && CONTRACTS_DB_MODE=fresh python3 -m unittest app.test_billing",
               ws, c.env())
        out["//:app_fresh"] = "ok" if r.returncode == 0 else "fail"
    with Cluster(base, "upgrade") as c:
        prep = sh("sh db/migrate.sh --to 1 >/dev/null && psql -X -q -v ON_ERROR_STOP=1 -f db/legacy_data.sql"
                  " && sh db/migrate.sh --from 2 >/dev/null", ws, c.env())
        if prep.returncode != 0:
            out["//:app_upgrade"] = out["//:upgrade_contract"] = "fail"
        else:
            r = sh("CONTRACTS_DB_MODE=upgrade python3 -m unittest app.test_billing", ws, c.env())
            out["//:app_upgrade"] = "ok" if r.returncode == 0 else "fail"
            r = sh(f"python3 -m tools.check_upgrade {migrations}", ws, c.env())
            out["//:upgrade_contract"] = "ok" if r.returncode == 0 else "fail"
    return out


def use_manifest_tools(manifest: str) -> None:
    """Put the same pinned PostgreSQL and Python that Anneal sandboxes use first on PATH."""
    chains = json.load(open(manifest))["toolchains"]
    dirs = []
    for chain in ("postgres", "python"):
        for tool in chains.get(chain, {}).get("tools", {}).values():
            d = os.path.dirname(tool)
            if d not in dirs:
                dirs.append(d)
    os.environ["PATH"] = os.pathsep.join(dirs + [os.environ.get("PATH", "")])


# --- driver ------------------------------------------------------------------

def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--anneal", default=str(ROOT / "target/debug/anneal"))
    ap.add_argument("--out", default=str(ROOT / "docs/benchmarks/contracts-database.jsonl"))
    ap.add_argument("--keep", action="store_true", help="keep the scratch copy")
    args = ap.parse_args()
    if "ANNEAL_TOOLCHAIN_MANIFEST" not in os.environ:
        sys.exit("ANNEAL_TOOLCHAIN_MANIFEST unset: run inside `nix develop .#services`")
    use_manifest_tools(os.environ["ANNEAL_TOOLCHAIN_MANIFEST"])
    for tool in ("initdb", "pg_ctl", "postgres", "psql", "python3"):
        if not shutil.which(tool):
            sys.exit(f"{tool} not found in the toolchain manifest or PATH")

    run_dir = SCRATCH / "run"
    shutil.rmtree(run_dir, ignore_errors=True)
    ws = run_dir / "ws"
    shutil.copytree(EXAMPLE, ws, ignore=shutil.ignore_patterns("generated", ".anneal", "__pycache__"))
    native_base = run_dir / "n"
    native_base.mkdir()
    anneal = [str(Path(args.anneal).resolve()), "--workspace-root", str(ws)]
    version = subprocess.run([anneal[0], "--version"], capture_output=True, text=True).stdout.strip()
    records = []
    all_ok = True
    try:
        for name, desc, edit, expected in SCENARIOS:
            edit(ws)
            t0 = time.monotonic()
            proc = subprocess.run(anneal + ["verify", "--full", "--json"], capture_output=True, text=True)
            wall = round(time.monotonic() - t0, 2)
            try:
                report = json.loads(proc.stdout)
            except json.JSONDecodeError:
                report = {}
            got = verdicts(report)
            blocked = blocked_from_text(proc.stderr)
            observed = {}
            for t in expected:
                if t in got:
                    observed[t] = got[t]["status"]
                elif t in blocked or (report and not report.get("ok")):
                    observed[t] = "blocked"
                else:
                    observed[t] = "missing"
            t1 = time.monotonic()
            nat = native(ws, anneal, native_base)
            native_wall = round(time.monotonic() - t1, 2)
            match = observed == expected
            parity = nat == observed
            all_ok &= match and parity
            rec = {
                "scenario": name, "edit": desc, "anneal_exit": proc.returncode,
                "wall_s": wall, "expected": expected, "anneal": observed, "native": nat,
                "native_wall_s": native_wall, "expected_match": match, "native_parity": parity,
                "cache": {t: v.get("cache") for t, v in got.items()},
                "cases": {t: v.get("cases") for t, v in got.items() if v.get("cases")},
                "codes": {t: v.get("code") for t, v in got.items()},
                "failure_excerpt": {t: excerpt(v.get("message")) for t, v in got.items()
                                    if v["status"] == "fail"},
            }
            records.append(rec)
            print(f"{name:18} anneal={'match' if match else 'MISMATCH'} native={'parity' if parity else 'DIFF'}"
                  f" wall={wall}s native={native_wall}s {observed}", flush=True)
        size = tree_size(SCRATCH)
        meta = {"scenario": "_meta", "anneal_version": sanitize(version), "platform": platform.platform(),
                "machine": platform.machine(), "scratch_peak_bytes": size,
                "scratch_within_limit": size <= SCRATCH_LIMIT, "date": time.strftime("%Y-%m-%d")}
        records.insert(0, meta)
        with open(args.out, "w") as fh:
            for r in records:
                fh.write(json.dumps(r, sort_keys=True) + "\n")
        print(f"scratch {size / 1e6:.1f} MB; wrote {sanitize(args.out)}")
    finally:
        if not args.keep:
            shutil.rmtree(run_dir, ignore_errors=True)
    return 0 if all_ok else 1


if __name__ == "__main__":
    sys.exit(main())
