"""Service-backed test: the generated queries run against a migrated database.

DB_MODE=fresh uses an empty database; DB_MODE=upgrade one that held rows
from the first migration before the rest were applied.
"""

import os
import subprocess
import unittest

import db_types


def literal(value):
    if value is None:
        return "NULL"
    if isinstance(value, int):
        return str(value)
    return "'" + str(value).replace("'", "''") + "'"


def run(name, *params):
    query = db_types.QUERIES[name]
    args = ", ".join(literal(p) for p in params)
    script = f"PREPARE q AS {query.sql.rstrip(';')};\nEXECUTE q({args});\n" if params else query.sql
    out = subprocess.run(
        ["psql", "-XAtq", "-v", "ON_ERROR_STOP=1", "-F", "\t"],
        input=script, capture_output=True, text=True, check=True,
    ).stdout
    return [line.split("\t") for line in out.splitlines() if line]


class LiveQueries(unittest.TestCase):
    mode = os.environ.get("DB_MODE", "fresh")

    def test_invoice_lifecycle(self):
        subprocess.run(
            ["psql", "-Xq", "-v", "ON_ERROR_STOP=1", "-c",
             "INSERT INTO customers (email, display_name) VALUES ('live@example.com', 'Live')"],
            check=True,
        )
        (customer,), = run_sql("SELECT id FROM customers WHERE email = 'live@example.com'")
        (invoice_id, status), = run("create_invoice", int(customer), 990, "2026-03-01", None)
        self.assertEqual(status, "issued")
        self.assertIn(invoice_id, [r[0] for r in run("open_invoices", int(customer))])
        run("mark_paid", int(invoice_id))
        self.assertEqual(run("open_invoices", int(customer)), [])

    def test_upgraded_rows_are_issued(self):
        if self.mode != "upgrade":
            self.skipTest("fresh database has no legacy rows")
        balances = {name: int(cents) for _, name, cents in run("customer_balance")}
        self.assertEqual(balances["Ada"], 2000)
        self.assertEqual(balances["Grace"], 4500)


def run_sql(sql):
    out = subprocess.run(
        ["psql", "-XAtq", "-v", "ON_ERROR_STOP=1", "-F", "\t", "-c", sql],
        capture_output=True, text=True, check=True,
    ).stdout
    return [line.split("\t") for line in out.splitlines() if line]


if __name__ == "__main__":
    unittest.main()
