"""Cached contract test: billing code agrees with the generated bindings."""

import dataclasses
import datetime
import unittest

import db_types
import invoices


class BindingsContract(unittest.TestCase):
    def test_every_status_has_a_label(self):
        self.assertEqual(set(invoices.STATUS_LABELS), set(db_types.ENUMS["invoice_status"]))

    def test_queries_used_by_billing_exist(self):
        for name in ("open_invoices", "create_invoice", "mark_paid", "customer_balance"):
            self.assertIn(name, db_types.QUERIES)

    def test_open_invoice_rows(self):
        fields = {f.name for f in dataclasses.fields(db_types.OpenInvoicesResult)}
        self.assertLessEqual({"id", "email", "amount_cents", "status"}, fields)
        row = db_types.OpenInvoicesResult(
            id=7, email="ada@example.com", amount_cents=1250, status="issued",
            issued_on=datetime.date(2026, 1, 5),
        )
        self.assertEqual(invoices.open_total_cents([row, row]), 2500)
        self.assertEqual(invoices.describe(row), "#7 ada@example.com: $12.50 (Awaiting payment)")


if __name__ == "__main__":
    unittest.main()
