"""Billing logic written against the generated PostgreSQL bindings (`db_types`)."""

import db_types

STATUS_LABELS: dict[str, str] = {
    "draft": "Draft",
    "issued": "Awaiting payment",
    "paid": "Paid",
    "void": "Void",
}


def open_total_cents(rows: list[db_types.OpenInvoicesResult]) -> int:
    return sum(row.amount_cents or 0 for row in rows)


def describe(row: db_types.OpenInvoicesResult) -> str:
    dollars = (row.amount_cents or 0) / 100
    return f"#{row.id} {row.email}: ${dollars:.2f} ({STATUS_LABELS[row.status]})"
