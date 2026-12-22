"""Consumer tests: run application code against a live migrated database.

Run with `python3 -m unittest app.test_billing` from the package root, with
generated/bindings.py present (Anneal routes it in; native tools use setup).
"""

from __future__ import annotations

import datetime
import os
import unittest

from app import billing, db
from generated import bindings


class Contract(unittest.TestCase):
    def test_live_query_types_match_bindings(self):
        for query in bindings.QUERIES.values():
            with self.subTest(query=query.name):
                self.assertEqual(db.live_result_types(query), [t for _, t in query.columns])

    def test_status_enum_is_known_to_bindings(self):
        self.assertEqual(bindings.ENUMS["invoice_status"], ["open", "paid", "void"])


class Billing(unittest.TestCase):
    def setUp(self):
        if os.environ.get("CONTRACTS_DB_MODE") == "fresh":
            db.psql(
                "INSERT INTO accounts (email, name) VALUES ('ada@example.test', 'Ada'), "
                "('grace@example.test', 'Grace');"
                "INSERT INTO invoices (account_id, total_cents, status, issued_on) VALUES "
                "(1, 1200, 'paid', DATE '2026-01-01'), (1, 3400, 'open', DATE '2026-01-01'), "
                "(2, 560, 'open', DATE '2026-01-01')"
            )

    def tearDown(self):
        if os.environ.get("CONTRACTS_DB_MODE") == "fresh":
            db.psql("TRUNCATE invoices, accounts RESTART IDENTITY")

    def test_statement_lists_open_invoices(self):
        s = billing.statement("ada@example.test")
        self.assertEqual(s["account"], "Ada")
        self.assertEqual(s["open"], [(2, 3400, datetime.date(2026, 1, 1).isoformat())])
        self.assertEqual(s["due_cents"], 3400)

    def test_outstanding_by_account(self):
        self.assertEqual(billing.outstanding(), {1: 3400, 2: 560})


if __name__ == "__main__":
    unittest.main()
