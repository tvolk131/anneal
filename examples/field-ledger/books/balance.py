"""Consumer code: balances computed from wire entries."""
from ledger_client import decode_entry


def balances(rows):
    totals = {}
    for row in rows:
        entry = decode_entry(row)
        sign = 1 if entry.direction == "credit" else -1
        totals[entry.account] = totals.get(entry.account, 0) + sign * entry.amount_cents
    return totals
