"""Offline tests for the contracts-database runner and generator (no PostgreSQL).

    python3 -m unittest scripts/contracts-database/test_run.py
"""

from __future__ import annotations

import importlib.util
import shutil
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
EXAMPLE = ROOT / "examples" / "contracts-database"


def load(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


run = load("contracts_db_run", HERE / "run.py")
gen = load("contracts_db_gen", EXAMPLE / "tools" / "gen_bindings.py")

SINGLE_OUTPUT = (
    "\nPostgreSQL stand-alone backend 16.14\n"
    "backend> backend> \t 1: j_marker\t(typeid = 25, len = -1, typmod = -1, byval = f)\n"
    "\t----\n"
    '\t 1: j_marker = "q"\t(typeid = 25, len = -1, typmod = -1, byval = f)\n'
    "\t----\n"
    "backend> \t 1: id\t(typeid = 20, len = 8, typmod = -1, byval = t)\n"
    "\t 2: email\t(typeid = 25, len = -1, typmod = -1, byval = f)\n"
    "\t----\n"
    "backend> "
)


class Generator(unittest.TestCase):
    def test_parse_named_queries(self):
        qs = gen.parse_queries((EXAMPLE / "db" / "queries.sql").read_text())
        self.assertEqual([n for n, _ in qs], ["account_by_email", "open_invoices", "outstanding_cents"])
        self.assertTrue(all(not body.endswith(";") for _, body in qs))

    def test_single_user_output_parsing(self):
        done = mock.Mock(returncode=0, stdout=SINGLE_OUTPUT, stderr="LOG: fine\n")
        with mock.patch.object(gen.subprocess, "run", return_value=done), \
             mock.patch.object(gen.tempfile, "TemporaryDirectory"):
            results = gen.run_single("select 1;\n\n")
        self.assertEqual(results[0][0]["__columns__"], [("j_marker", 25)])
        self.assertEqual(results[0][1], {"j_marker": "q"})
        self.assertEqual([c for c, _ in results[1][0]["__columns__"]], ["id", "email"])

    def test_sql_error_fails_generation(self):
        bad = mock.Mock(returncode=0, stdout="", stderr=(
            "2026-12-17 04:12:02.190 UTC [1] ERROR:  column i.total_cents does not exist\n"))
        with mock.patch.object(gen.subprocess, "run", return_value=bad), \
             mock.patch.object(gen.tempfile, "TemporaryDirectory"):
            with self.assertRaises(SystemExit) as cm:
                gen.run_single("select 1;\n\n")
        self.assertIn("total_cents does not exist", str(cm.exception))


class Runner(unittest.TestCase):
    def setUp(self):
        self.ws = Path(tempfile.mkdtemp())
        shutil.copytree(EXAMPLE, self.ws / "ws")
        self.ws = self.ws / "ws"

    def tearDown(self):
        shutil.rmtree(self.ws.parent, ignore_errors=True)

    def test_add_and_remove_migration_updates_build(self):
        run.add_migration(self.ws, run.ADD_MEMO)
        build = (self.ws / "BUILD.anneal").read_text()
        self.assertIn(run.M3, build)
        self.assertLess(build.index("0002_invoice_status"), build.index("0003_change"))
        run.add_migration(self.ws, run.ADD_MEMO)
        self.assertEqual((self.ws / "BUILD.anneal").read_text().count(run.M3), 1)
        run.remove_migration(self.ws)
        self.assertEqual((self.ws / "BUILD.anneal").read_text(), (EXAMPLE / "BUILD.anneal").read_text())
        self.assertFalse((self.ws / run.M3).exists())

    def test_rename_in_queries_is_word_bounded(self):
        run.rename_in_queries(self.ws, "total_cents", "amount_cents")
        text = (self.ws / "db" / "queries.sql").read_text()
        self.assertNotIn("total_cents", text)
        self.assertIn("outstanding_cents", text)

    def test_verdicts_map_dependency_failures_to_blocked(self):
        report = {"actions": [
            {"action": "genrule //:bindings", "code": "action_failed", "cache": "none"},
            {"action": "command_test //:app_fresh", "code": "dependency_failed", "cache": "none"},
            {"action": "command_test //:app_upgrade", "code": "ok", "cache": "none",
             "cases": {"total": 4, "failed": 0}},
        ]}
        v = run.verdicts(report)
        self.assertEqual({t: x["status"] for t, x in v.items()},
                         {"//:bindings": "fail", "//:app_fresh": "blocked", "//:app_upgrade": "ok"})

    def test_sanitize_strips_local_paths(self):
        text = f"{run.ROOT}/target/x/.anneal/local/sandboxes/abc-1/tools/g.py {Path.home()}/y /private/tmp/asvc-Ab12/s"
        out = run.sanitize(text)
        self.assertNotIn(str(Path.home()), out)
        self.assertIn("<sandbox>/tools/g.py", out)
        self.assertIn("<svc-tmp>", out)

    def test_scenarios_cover_contract(self):
        names = [s[0] for s in run.SCENARIOS]
        self.assertEqual(names, ["cold", "warm", "breaking_query", "breaking_consumer", "recovery", "compatible"])
        expected = dict((s[0], s[3]) for s in run.SCENARIOS)
        self.assertEqual(expected["breaking_consumer"]["//:app_fresh"], "fail")
        self.assertEqual(expected["breaking_query"]["//:bindings"], "fail")


if __name__ == "__main__":
    sys.exit(unittest.main())
