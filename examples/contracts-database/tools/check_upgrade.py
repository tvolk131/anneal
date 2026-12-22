"""Upgrade contract: a database migrated from legacy data must equal the
schema the bindings were generated from, and keep its rows.

Run against a database built with migration 0001, db/legacy_data.sql, then
`sh db/migrate.sh`. Prints TAP.
"""

from __future__ import annotations

import csv
import io
import sys

from app import db
from generated import bindings


def rows(sql: str) -> list[list[str]]:
    return list(csv.reader(io.StringIO(db.psql(sql))))[1:]


def main() -> int:
    checks = []
    live: dict[str, dict] = {}
    for table, column, data_type, udt, nullable in rows(
        "SELECT table_name, column_name, data_type, udt_name, is_nullable FROM information_schema.columns "
        "WHERE table_schema = 'public' AND table_name <> 'schema_migrations' ORDER BY table_name, ordinal_position"
    ):
        t = udt if data_type == "USER-DEFINED" else data_type
        live.setdefault(table, {})[column] = {"type": t, "nullable": nullable == "YES"}
    checks.append(("upgraded schema matches generated bindings", live == bindings.SCHEMA,
                   f"live={live} generated={bindings.SCHEMA}"))
    applied = [r[0] for r in rows("SELECT version FROM schema_migrations ORDER BY version")]
    files = sorted(sys.argv[1:])
    checks.append(("every migration recorded once", applied == files, f"{applied} != {files}"))
    counts = rows("SELECT (SELECT count(*) FROM accounts), (SELECT count(*) FROM invoices)")[0]
    checks.append(("legacy rows preserved", counts == ["2", "3"], f"counts={counts}"))
    statuses = rows("SELECT total_cents, status FROM invoices ORDER BY id")
    checks.append(("paid flag backfilled into status",
                   statuses == [["1200", "paid"], ["3400", "open"], ["560", "open"]], f"{statuses}"))
    print(f"1..{len(checks)}")
    ok = True
    for i, (name, passed, detail) in enumerate(checks, 1):
        print(f"{'ok' if passed else 'not ok'} {i} - {name}")
        if not passed:
            print(f"# {detail}")
            ok = False
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
