"""PostgreSQL schema contract: extract from real migrations, render typed bindings.

  pg_contract.py extract --out schema.json [--queries queries.sql] MIGRATION.sql...
  pg_contract.py render --lang python|typescript schema.json OUT

`extract` runs `initdb` and `postgres --single` in a temporary directory (no
socket, no network), applies each migration in order, PREPAREs every
`-- name: x` query and reads tables, enums, parameter and result types back
from the catalog. Any SQL error fails extraction with PostgreSQL's message.
The contract keeps types and shapes, not migration text, so comment or
formatting edits to migrations produce identical bytes.

Query result nullability is not reported by PostgreSQL for prepared
statements, so result columns are typed nullable.
"""

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile

SHAPE_PREFIX = "__anneal_q_"

CONTRACT_SQL = r"""
SELECT jsonb_build_object(
  'tables', COALESCE((
    SELECT jsonb_object_agg(t.relname, (
      SELECT jsonb_agg(jsonb_build_array(a.attname, format_type(a.atttypid, a.atttypmod),
                                         NOT a.attnotnull, a.atthasdef) ORDER BY a.attnum)
      FROM pg_attribute a WHERE a.attrelid = t.oid AND a.attnum > 0 AND NOT a.attisdropped))
    FROM pg_class t JOIN pg_namespace n ON n.oid = t.relnamespace
    WHERE n.nspname = 'public' AND t.relkind IN ('r', 'p', 'v', 'm')
      AND t.relname <> 'schema_migrations' AND t.relname NOT LIKE '\_\_anneal\_q\_%'), '{}'::jsonb),
  'enums', COALESCE((
    SELECT jsonb_object_agg(t.typname, (
      SELECT jsonb_agg(e.enumlabel ORDER BY e.enumsortorder) FROM pg_enum e WHERE e.enumtypid = t.oid))
    FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace
    WHERE n.nspname = 'public' AND t.typtype = 'e'), '{}'::jsonb),
  'prepared', COALESCE((
    SELECT jsonb_object_agg(name, jsonb_build_object(
      'params', to_jsonb(parameter_types::text[]), 'results', to_jsonb(result_types::text[])))
    FROM pg_prepared_statements), '{}'::jsonb),
  'shapes', COALESCE((
    SELECT jsonb_object_agg(substr(t.relname, 12), (
      SELECT jsonb_agg(jsonb_build_array(a.attname, format_type(a.atttypid, a.atttypmod)) ORDER BY a.attnum)
      FROM pg_attribute a WHERE a.attrelid = t.oid AND a.attnum > 0 AND NOT a.attisdropped))
    FROM pg_class t JOIN pg_namespace n ON n.oid = t.relnamespace
    WHERE n.nspname = 'public' AND t.relname LIKE '\_\_anneal\_q\_%'), '{}'::jsonb)
)::text AS anneal_contract
"""

NAME_LINE = re.compile(r"^--\s*name:\s*([a-z_][a-z0-9_]*)\s*$")


def parse_queries(text):
    out, name, body = [], None, []
    for line in text.splitlines():
        m = NAME_LINE.match(line.strip())
        if m:
            if name:
                out.append((name, body))
            name, body = m.group(1), []
        elif name and not line.strip().startswith("--"):
            body.append(line)
    if name:
        out.append((name, body))
    queries = []
    for name, lines in out:
        sql = re.sub(r"\s*\n\s*", " ", "\n".join(lines).strip()).rstrip(";").strip()
        if not sql:
            raise SystemExit(f"pg_contract: query {name} has no SQL")
        if len(SHAPE_PREFIX + name) > 63:
            raise SystemExit(f"pg_contract: query name {name} is longer than 52 characters")
        queries.append((name, sql))
    names = [n for n, _ in queries]
    dupes = sorted({n for n in names if names.count(n) > 1})
    if dupes:
        raise SystemExit(f"pg_contract: duplicate query names {dupes}")
    return queries


def returns_rows(sql):
    head = sql.lstrip("( ").split(None, 1)[0].upper() if sql.strip() else ""
    return head in ("SELECT", "WITH", "VALUES", "TABLE")


def returning_names(sql, count):
    m = list(re.finditer(r"\bRETURNING\b", sql, re.IGNORECASE))
    names = []
    if m:
        clause, depth, part = sql[m[-1].end():], 0, ""
        parts = []
        for ch in clause:
            if ch == "(":
                depth += 1
            elif ch == ")":
                depth -= 1
            if ch == "," and depth == 0:
                parts.append(part)
                part = ""
            else:
                part += ch
        parts.append(part)
        for p in parts:
            p = p.strip()
            alias = re.search(r"\bAS\s+\"?([A-Za-z_][A-Za-z0-9_]*)\"?\s*$", p, re.IGNORECASE)
            ident = re.fullmatch(r"(?:[A-Za-z_][A-Za-z0-9_]*\.)?\"?([A-Za-z_][A-Za-z0-9_]*)\"?", p)
            names.append(alias.group(1) if alias else ident.group(1) if ident else None)
    if len(names) != count or None in names:
        return [f"column_{i + 1}" for i in range(count)]
    return names


def build_script(migrations, queries):
    chunks = []
    for path in migrations:
        with open(path, encoding="utf-8") as f:
            text = f.read().strip()
        if text:
            chunks.append(text)
    for name, sql in queries:
        chunks.append(f"PREPARE {name} AS {sql}")
    for name, sql in queries:
        if returns_rows(sql):
            nparams = len(set(re.findall(r"\$(\d+)", sql)))
            args = "(" + ", ".join(["NULL"] * nparams) + ")" if nparams else ""
            chunks.append(f'CREATE TABLE "{SHAPE_PREFIX}{name}" AS EXECUTE {name}{args} WITH NO DATA')
    chunks.append(CONTRACT_SQL.strip())
    return "".join(c.rstrip().rstrip(";") + ";\n\n" for c in chunks)


def run_single(script):
    with tempfile.TemporaryDirectory(prefix="pgc") as tmp:
        data = os.path.join(tmp, "data")
        init = subprocess.run(
            ["initdb", "-D", data, "-U", "anneal", "-A", "trust", "--no-sync", "-E", "UTF8", "--locale=C"],
            capture_output=True, text=True,
        )
        if init.returncode != 0:
            raise SystemExit("pg_contract: initdb failed:\n" + init.stderr[-2000:])
        proc = subprocess.run(
            ["postgres", "--single", "-D", data, "-j", "-F", "-c", "TimeZone=UTC", "-c", "log_min_messages=error", "postgres"],
            input=script, capture_output=True, text=True,
        )
    lines = proc.stderr.splitlines()
    errors = []
    for i, line in enumerate(lines):
        if re.search(r"\b(ERROR|FATAL|PANIC):", line):
            errors.append(re.sub(r"^\S+ \S+ \S+ \[\d+\] ", "", line).strip())
            for follow in lines[i + 1:i + 3]:
                if re.search(r"\b(STATEMENT|DETAIL|HINT):", follow):
                    errors.append("  " + re.sub(r"^\S+ \S+ \S+ \[\d+\] ", "", follow).strip()[:400])
    if proc.returncode != 0 or errors:
        raise SystemExit("pg_contract: SQL failed against the migrated schema:\n  " + "\n  ".join(errors or lines[-10:]))
    m = re.search(r'anneal_contract = "(.*)"\t\(typeid', proc.stdout)
    if not m:
        raise SystemExit("pg_contract: no contract row in postgres output:\n" + proc.stdout[-2000:])
    return json.loads(m.group(1))


def extract(migrations, queries_path):
    queries = []
    if queries_path:
        with open(queries_path, encoding="utf-8") as f:
            queries = parse_queries(f.read())
    raw = run_single(build_script(migrations, queries))
    tables = {
        t: {"columns": [{"name": n, "type": ty, "nullable": nl, "has_default": d} for n, ty, nl, d in cols]}
        for t, cols in raw["tables"].items()
    }
    contract_queries = {}
    for name, sql in queries:
        prepared = raw["prepared"][name]
        results = prepared["results"] or []
        if name in raw["shapes"]:
            columns = [{"name": n, "type": ty} for n, ty in raw["shapes"][name]]
        else:
            columns = [{"name": n, "type": ty} for n, ty in zip(returning_names(sql, len(results)), results)]
        contract_queries[name] = {
            "sql": sql,
            "params": prepared["params"],
            "columns": columns,
            "returns": "rows" if columns else "none",
        }
    return {"version": 1, "enums": raw["enums"], "tables": tables, "queries": contract_queries}


# --- rendering -----------------------------------------------------------------

PY_KEYWORDS = {"False", "None", "True", "and", "as", "assert", "async", "await", "break", "class",
               "continue", "def", "del", "elif", "else", "except", "finally", "for", "from", "global",
               "if", "import", "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise",
               "return", "try", "while", "with", "yield"}

PY_TYPES = {
    "smallint": "int", "integer": "int", "bigint": "int",
    "numeric": "decimal.Decimal", "real": "float", "double precision": "float",
    "text": "str", "character varying": "str", "character": "str", "citext": "str", "name": "str",
    "boolean": "bool", "date": "datetime.date", "timestamp without time zone": "datetime.datetime",
    "timestamp with time zone": "datetime.datetime", "time without time zone": "datetime.time",
    "interval": "datetime.timedelta", "uuid": "uuid.UUID", "json": "typing.Any", "jsonb": "typing.Any",
    "bytea": "bytes", "inet": "str",
}

# node-postgres defaults: int8 and numeric arrive as strings, dates as Date.
TS_TYPES = {
    "smallint": "number", "integer": "number", "bigint": "string",
    "numeric": "string", "real": "number", "double precision": "number",
    "text": "string", "character varying": "string", "character": "string", "citext": "string", "name": "string",
    "boolean": "boolean", "date": "Date", "timestamp without time zone": "Date",
    "timestamp with time zone": "Date", "time without time zone": "string",
    "interval": "unknown", "uuid": "string", "json": "unknown", "jsonb": "unknown",
    "bytea": "Uint8Array", "inet": "string",
}


def camel(name):
    return "".join(p[:1].upper() + p[1:] for p in re.split(r"[^A-Za-z0-9]+", name) if p)


def base_type(pg):
    pg = re.sub(r"\(.*?\)", "", pg).strip()
    arrays = 0
    while pg.endswith("[]"):
        pg, arrays = pg[:-2].strip(), arrays + 1
    return pg, arrays


def lang_type(pg, enums, table, lang):
    base, arrays = base_type(pg)
    if base in enums:
        t = camel(base)
    elif base in table:
        t = table[base]
    else:
        raise SystemExit(f"pg_contract: no {lang} mapping for PostgreSQL type {pg!r}")
    for _ in range(arrays):
        t = f"list[{t}]" if lang == "python" else f"{t}[]"
    return t


def py_ident(name):
    ident = re.sub(r"[^A-Za-z0-9_]", "_", name)
    if ident[:1].isdigit():
        ident = "_" + ident
    return ident + "_" if ident in PY_KEYWORDS else ident


def render_python(contract):
    enums = contract["enums"]
    out = [
        "# Generated by anneal contracts (pg_contract.py) from a PostgreSQL schema contract.",
        "# Do not edit: change the migrations or queries and regenerate.",
        "from __future__ import annotations",
        "",
        "import dataclasses",
        "import datetime",
        "import decimal",
        "import typing",
        "import uuid",
        "",
    ]
    for name in sorted(enums):
        out.append(f"{camel(name)} = typing.Literal[{', '.join(json.dumps(v) for v in enums[name])}]")
    out += ["", f"ENUMS: dict[str, tuple[str, ...]] = {json.dumps({k: enums[k] for k in sorted(enums)}, indent=4)}", ""]

    def dataclass(cls, fields):
        lines = ["", "@dataclasses.dataclass(frozen=True)", f"class {cls}:"]
        for fname, ftype, nullable in fields:
            t = lang_type(ftype, enums, PY_TYPES, "python")
            lines.append(f"    {py_ident(fname)}: {t + ' | None' if nullable else t}")
        if not fields:
            lines.append("    pass")
        return lines + [""]

    tables = contract["tables"]
    for t in sorted(tables):
        out += dataclass(camel(t) + "Row", [(c["name"], c["type"], c["nullable"]) for c in tables[t]["columns"]])
    out += ["", "TABLES: dict[str, type] = {"] + [f"    {json.dumps(t)}: {camel(t)}Row," for t in sorted(tables)] + ["}", ""]
    out += [
        "",
        "@dataclasses.dataclass(frozen=True)",
        "class Query:",
        "    name: str",
        "    sql: str",
        "    param_types: tuple[str, ...]",
        "    columns: tuple[tuple[str, str], ...]",
        "    row: type | None",
        "",
    ]
    queries = contract["queries"]
    for q in sorted(queries):
        if queries[q]["columns"]:
            out += dataclass(camel(q) + "Result", [(c["name"], c["type"], True) for c in queries[q]["columns"]])
    out += ["", "QUERIES: dict[str, Query] = {"]
    for q in sorted(queries):
        spec = queries[q]
        for p in spec["params"]:
            lang_type(p, enums, PY_TYPES, "python")
        cols = tuple((c["name"], c["type"]) for c in spec["columns"])
        row = camel(q) + "Result" if spec["columns"] else "None"
        out.append(
            f"    {json.dumps(q)}: Query(name={json.dumps(q)}, sql={json.dumps(spec['sql'])}, "
            f"param_types={tuple(spec['params'])!r}, columns={cols!r}, row={row}),"
        )
    out += ["}", ""]
    return "\n".join(out)


def render_typescript(contract):
    enums = contract["enums"]
    out = [
        "// Generated by anneal contracts (pg_contract.py) from a PostgreSQL schema contract.",
        "// Do not edit: change the migrations or queries and regenerate.",
        "// Types follow node-postgres defaults: bigint and numeric are strings, dates are Date.",
        "",
    ]
    for name in sorted(enums):
        out.append(f"export type {camel(name)} = {' | '.join(json.dumps(v) for v in enums[name]) or 'never'};")
    out.append(f"export const ENUMS = {json.dumps({k: enums[k] for k in sorted(enums)})} as const;")
    tables = contract["tables"]
    for t in sorted(tables):
        out += ["", f"export interface {camel(t)}Row {{"]
        for c in tables[t]["columns"]:
            ty = lang_type(c["type"], enums, TS_TYPES, "typescript")
            out.append(f"  {json.dumps(c['name'])}: {ty + ' | null' if c['nullable'] else ty};")
        out.append("}")
    out += ["", "export interface Tables {"] + [f"  {json.dumps(t)}: {camel(t)}Row;" for t in sorted(tables)] + ["}"]
    queries = contract["queries"]
    for q in sorted(queries):
        spec = queries[q]
        params = ", ".join(lang_type(p, enums, TS_TYPES, "typescript") + " | null" for p in spec["params"])
        out += ["", f"export type {camel(q)}Params = [{params}];"]
        if spec["columns"]:
            out.append(f"export interface {camel(q)}Result {{")
            for c in spec["columns"]:
                out.append(f"  {json.dumps(c['name'])}: {lang_type(c['type'], enums, TS_TYPES, 'typescript')} | null;")
            out.append("}")
    out += ["", "export interface Queries {"]
    for q in sorted(queries):
        row = camel(q) + "Result" if queries[q]["columns"] else "never"
        out.append(f"  {json.dumps(q)}: {{ params: {camel(q)}Params; row: {row} }};")
    out += ["}", "", "export const QUERIES = {"]
    for q in sorted(queries):
        out.append(f"  {json.dumps(q)}: {json.dumps(queries[q]['sql'])},")
    out += ["} as const satisfies Record<keyof Queries, string>;", ""]
    return "\n".join(out)


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    ex = sub.add_parser("extract")
    ex.add_argument("--out", required=True)
    ex.add_argument("--queries")
    ex.add_argument("migrations", nargs="+")
    rd = sub.add_parser("render")
    rd.add_argument("--lang", choices=["python", "typescript"], required=True)
    rd.add_argument("contract")
    rd.add_argument("out")
    args = ap.parse_args(argv)
    if args.cmd == "extract":
        text = json.dumps(extract(args.migrations, args.queries), sort_keys=True, indent=2) + "\n"
    else:
        with open(args.contract, encoding="utf-8") as f:
            contract = json.load(f)
        text = render_python(contract) if args.lang == "python" else render_typescript(contract)
    with open(args.out, "w", encoding="utf-8") as f:
        f.write(text)


if __name__ == "__main__":
    sys.exit(main())
