"""Application code: the consumer of the generated database bindings."""

from __future__ import annotations

from app import db
from generated import bindings


def statement(email: str) -> dict:
    accounts = db.execute(bindings.ACCOUNT_BY_EMAIL, email)
    if not accounts:
        raise LookupError(email)
    account = accounts[0]
    invoices = db.execute(bindings.OPEN_INVOICES, account.id)
    return {
        "account": account.name,
        "open": [(inv.id, inv.total_cents, inv.issued_on.isoformat()) for inv in invoices],
        "due_cents": sum(inv.total_cents for inv in invoices),
    }


def outstanding() -> dict[int, int]:
    return {row.account_id: row.outstanding_cents for row in db.execute(bindings.OUTSTANDING_CENTS)}
