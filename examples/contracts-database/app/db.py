"""Minimal psql-backed executor for generated `bindings.Query` objects.

Uses only the standard library and the pinned `psql` client, with connection
settings from PGHOST/PGPORT/PGUSER/PGDATABASE. Every call checks that the live
result columns match the generated binding before building typed rows.
"""

from __future__ import annotations

import csv
import datetime
import decimal
import io
import subprocess

from generated import bindings

NULL = "\\N"
COERCE = {
    "bigint": int,
    "integer": int,
    "smallint": int,
    "text": str,
    "character varying": str,
    "boolean": lambda v: v == "t",
    "date": datetime.date.fromisoformat,
    "numeric": decimal.Decimal,
}


class ContractError(AssertionError):
    pass


def literal(value: object) -> str:
    if value is None:
        return "NULL"
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (int, decimal.Decimal)):
        return str(value)
    return "'" + str(value).replace("'", "''") + "'"


def psql(sql: str) -> str:
    proc = subprocess.run(
        ["psql", "-X", "-q", "--csv", "-P", f"null={NULL}", "-v", "ON_ERROR_STOP=1", "-c", sql],
        capture_output=True, text=True,
    )
    if proc.returncode != 0:
        raise RuntimeError(proc.stderr.strip())
    return proc.stdout


def execute(query: bindings.Query, *params: object) -> list:
    if len(params) != len(query.param_types):
        raise TypeError(f"{query.name} takes {len(query.param_types)} parameters")
    types = ", ".join(query.param_types)
    prep = f"PREPARE {query.name}({types}) AS {query.sql}" if types else f"PREPARE {query.name} AS {query.sql}"
    args = "(" + ", ".join(literal(p) for p in params) + ")" if params else ""
    out = psql(f"{prep}; EXECUTE {query.name}{args}")
    rows = list(csv.reader(io.StringIO(out)))
    header = rows[0] if rows else []
    expected = [c for c, _ in query.columns]
    if header != expected:
        raise ContractError(f"{query.name}: live columns {header} != generated {expected}")
    result = []
    for raw in rows[1:]:
        values = [None if v == NULL else COERCE.get(t, str)(v) for v, (_, t) in zip(raw, query.columns)]
        result.append(query.row(*values))
    return result


def live_result_types(query: bindings.Query) -> list[str]:
    """Ask the live server for the PREPAREd parameter and result types."""
    types = ", ".join(query.param_types)
    prep = f"PREPARE {query.name}({types}) AS {query.sql}" if types else f"PREPARE {query.name} AS {query.sql}"
    out = psql(
        f"{prep}; SELECT result_types::text[] FROM pg_prepared_statements WHERE name = '{query.name}'"
    )
    value = list(csv.reader(io.StringIO(out)))[1][0]
    return next(csv.reader([value.strip("{}")])) if value != "{}" else []
