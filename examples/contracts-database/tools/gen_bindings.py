"""Generate typed Python bindings from a real PostgreSQL database.

Usage: python3 tools/gen_bindings.py OUT.py QUERIES.sql MIGRATION.sql...

The generator creates a throwaway cluster with `initdb`, applies every
migration in order through `postgres --single` (no socket or network, so it
runs inside a sealed, cached build action), PREPAREs each named query, then
reads column, enum, parameter and result types back from the catalog.
Any SQL error -- a migration that does not apply, or a query that references
a column the migrations removed -- fails generation.
"""

from __future__ import annotations

import json
import os
import pprint
import re
import subprocess
import sys
import tempfile

PY_TYPES = {
    "bigint": "int",
    "integer": "int",
    "smallint": "int",
    "text": "str",
    "character varying": "str",
    "boolean": "bool",
    "date": "datetime.date",
    "numeric": "decimal.Decimal",
}
UDT_TYPES = {"int8": "bigint", "int4": "integer", "int2": "smallint", "text": "text",
             "varchar": "character varying", "bool": "boolean", "date": "date",
             "numeric": "numeric"}

HEADER = re.compile(r"^\t ?\s*(\d+): (\S+)\t\(typeid = (\d+)")
VALUE = re.compile(r'^\t ?\s*(\d+): (\S+) = "(.*)"\t\(typeid = (\d+)')


def parse_queries(text: str) -> list[tuple[str, str]]:
    out: list[tuple[str, str]] = []
    name = None
    body: list[str] = []
    for line in text.splitlines():
        m = re.match(r"^--\s*name:\s*([a-z_][a-z0-9_]*)\s*$", line)
        if m:
            if name:
                out.append((name, "\n".join(body).strip().rstrip(";")))
            name, body = m.group(1), []
        elif name and not line.startswith("--"):
            body.append(line)
    if name:
        out.append((name, "\n".join(body).strip().rstrip(";")))
    if not out:
        sys.exit("no `-- name:` queries found")
    return out


def run_single(sql: str) -> list[list[dict]]:
    with tempfile.TemporaryDirectory(prefix="pgsingle") as tmp:
        data = os.path.join(tmp, "data")
        subprocess.run(
            ["initdb", "-D", data, "-U", "anneal", "-A", "trust", "--no-sync",
             "-E", "UTF8", "--locale=C"],
            check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
        )
        proc = subprocess.run(
            ["postgres", "--single", "-D", data, "-j", "-F", "-c", "TimeZone=UTC", "postgres"],
            input=sql, text=True, capture_output=True,
        )
    errors = [l.split(" ", 3)[-1] if re.match(r"^\d{4}-", l) else l
              for l in proc.stderr.splitlines() if re.search(r"\b(ERROR|FATAL|PANIC):", l)]
    if proc.returncode != 0 or errors:
        sys.exit("gen_bindings: SQL failed against the migrated schema:\n  " + "\n  ".join(errors))
    # Split stdout into result sets: header lines, `----`, then rows.
    results: list[list[dict]] = []
    headers: list[str] = []
    row: dict = {}
    in_header = False
    for line in proc.stdout.splitlines():
        line = re.sub(r"^(backend> )+", "", line)
        v = VALUE.match(line)
        h = None if v else HEADER.match(line)
        if h:
            if not in_header:
                results.append([])
                results[-1].append({"__columns__": []})
                in_header = True
            results[-1][0]["__columns__"].append((h.group(2), int(h.group(3))))
        elif v:
            in_header = False
            row[v.group(2)] = v.group(3)
        elif line.strip() == "----":
            in_header = False
            if row:
                results[-1].append(row)
                row = {}
    return results


def camel(name: str) -> str:
    return "".join(p.capitalize() for p in name.split("_"))


def main() -> None:
    if len(sys.argv) < 4:
        sys.exit(__doc__)
    out_path, queries_path, migrations = sys.argv[1], sys.argv[2], sys.argv[3:]
    queries = parse_queries(open(queries_path, encoding="utf-8").read())
    chunks = [open(m, encoding="utf-8").read().strip() for m in migrations]
    for name, body in queries:
        chunks.append(f"PREPARE {name} AS {body}")
    chunks.append(
        "SELECT json_agg(json_build_object('table', table_name, 'column', column_name, "
        "'udt', udt_name, 'data_type', data_type, 'nullable', is_nullable = 'YES') "
        "ORDER BY table_name, ordinal_position) AS j_schema "
        "FROM information_schema.columns WHERE table_schema = 'public'"
    )
    chunks.append(
        "SELECT COALESCE(json_object_agg(t.typname, (SELECT json_agg(e.enumlabel ORDER BY e.enumsortorder) "
        "FROM pg_enum e WHERE e.enumtypid = t.oid)), '{}') AS j_enums "
        "FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace "
        "WHERE t.typtype = 'e' AND n.nspname = 'public'"
    )
    chunks.append(
        "SELECT json_agg(json_build_object('name', name, 'params', parameter_types::text[], "
        "'results', result_types::text[]) ORDER BY name) AS j_queries FROM pg_prepared_statements"
    )
    # Result column names come from EXECUTE headers; NULL arguments return no
    # meaningful rows but expose the row shape.
    for name, body in queries:
        nparams = len(set(re.findall(r"\$(\d+)", body)))
        args = "(" + ", ".join(["NULL"] * nparams) + ")" if nparams else ""
        chunks.append(f"SELECT '{name}' AS j_marker")
        chunks.append(f"EXECUTE {name}{args}")
    sql = "".join(c.rstrip().rstrip(";") + ";\n\n" for c in chunks)
    results = run_single(sql)

    values: dict[str, str] = {}
    shapes: dict[str, list[str]] = {}
    marker = None
    for rs in results:
        cols = [c for c, _ in rs[0]["__columns__"]]
        if cols == ["j_marker"]:
            marker = rs[1]["j_marker"] if len(rs) > 1 else None
            continue
        if marker:
            shapes[marker] = cols
            marker = None
            continue
        for r in rs[1:]:
            for k, v in r.items():
                if k.startswith("j_"):
                    values[k] = v
    schema_rows = json.loads(values["j_schema"])
    enums = json.loads(values["j_enums"])
    prepared = {q["name"]: q for q in json.loads(values["j_queries"])}

    schema: dict[str, dict] = {}
    for c in schema_rows:
        if c["table"] == "schema_migrations":
            continue
        t = c["data_type"] if c["data_type"] != "USER-DEFINED" else c["udt"]
        schema.setdefault(c["table"], {})[c["column"]] = {"type": t, "nullable": c["nullable"]}

    def py_type(pg: str) -> str:
        if pg in enums:
            return "str"
        if pg not in PY_TYPES:
            sys.exit(f"gen_bindings: no Python mapping for PostgreSQL type {pg!r}")
        return PY_TYPES[pg]

    lines = [
        "# Generated by tools/gen_bindings.py from db/migrations and db/queries.sql.",
        "# Do not edit; regenerate with `anneal setup` for native tools.",
        "from __future__ import annotations",
        "",
        "import dataclasses",
        "import datetime",
        "import decimal",
        "",
        f"SCHEMA = {pprint.pformat(schema, sort_dicts=True)}",
        "",
        f"ENUMS = {pprint.pformat(enums, sort_dicts=True)}",
        "",
        "",
        "@dataclasses.dataclass(frozen=True)",
        "class Query:",
        "    name: str",
        "    sql: str",
        "    param_types: tuple[str, ...]",
        "    columns: tuple[tuple[str, str], ...]",
        "    row: type",
        "",
    ]
    for name, body in queries:
        q = prepared[name]
        cols = shapes.get(name)
        if not cols or len(cols) != len(q["results"]):
            sys.exit(f"gen_bindings: could not determine result columns for {name}")
        cls = camel(name) + "Row"
        lines += ["", "@dataclasses.dataclass(frozen=True)", f"class {cls}:"]
        for col, pg in zip(cols, q["results"]):
            lines.append(f"    {col}: {py_type(pg)}")
        columns = tuple(zip(cols, q["results"]))
        lines += [
            "",
            "",
            f"{name.upper()} = Query(",
            f"    name={name!r},",
            f"    sql={body!r},",
            f"    param_types={tuple(q['params'])!r},",
            f"    columns={columns!r},",
            f"    row={cls},",
            ")",
            "",
        ]
    lines += ["", "QUERIES = {" + ", ".join(f"{n!r}: {n.upper()}" for n, _ in queries) + "}", ""]
    with open(out_path, "w", encoding="utf-8") as fh:
        fh.write("\n".join(lines))


if __name__ == "__main__":
    main()
