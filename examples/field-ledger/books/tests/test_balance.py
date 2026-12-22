import unittest

from balance import balances
from ledger_client import ContractError, decode_entry

ROWS = [
    {"account": "cash", "amount_cents": 1000, "direction": "credit"},
    {"account": "cash", "amount_cents": 250, "direction": "debit"},
    {"account": "fees", "amount_cents": 25, "direction": "debit"},
]


class BalanceTest(unittest.TestCase):
    def test_balances_signed_entries(self):
        self.assertEqual(balances(ROWS), {"cash": 750, "fees": -25})

    def test_rejects_float_amounts(self):
        with self.assertRaisesRegex(ContractError, "amount_cents: expected integer"):
            decode_entry({**ROWS[0], "amount_cents": 10.5})

    def test_rejects_unknown_direction(self):
        with self.assertRaisesRegex(ContractError, "direction: 'refund' not allowed"):
            decode_entry({**ROWS[0], "direction": "refund"})

    def test_rejects_undeclared_fields(self):
        with self.assertRaisesRegex(ContractError, "memo: unknown field"):
            decode_entry({**ROWS[0], "memo": "x"})


if __name__ == "__main__":
    unittest.main()
