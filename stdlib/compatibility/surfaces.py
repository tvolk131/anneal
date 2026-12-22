#!/usr/bin/env python3
"""Consumer-owned compatibility probes for released artifacts: databases,
native ABI, generated SDKs and configuration formats.

This is the second engine of the compatibility kit. It shares the report,
`expect_break`/`accept` rules, exit codes and TAP output with `compat.py`
(loaded from the same directory), and adds four kits:

  migration  PostgreSQL migrations applied to a database that already holds
             data: released migrations, then consumer seed rows, then only the
             new migrations. Catalog diff, data preservation, edited or
             reordered released migrations, fresh-install drift, and recorded
             old-client queries replayed before and after the upgrade.
  abi        A C shared library: exported symbols the old client imports,
             SONAME / install name, struct layout and constants compiled
             against both header sets, old client sources recompiled against
             the new headers, and the old client binary (built against the
             previous library) run against the current library.
  sdk        Two Python import environments (generated SDK plus runtime):
             public API surface (functions, classes, enums, protobuf messages)
             and recorded old-client programs run in both environments.
  config     Configuration files (json, toml, ini, postgresql.conf): key and
             value schema diff, deployed configs validated against both
             schemas, an optional real-binary check command, and configs
             migrated for the new release.

Exit codes: 0 compatible (or broken for exactly the expected causes),
1 incompatible, 2 unsupported input or invalid probe (fail closed).
"""
import argparse
import atexit
import csv
import fnmatch
import hashlib
import importlib.util
import io
import json
import os
import re
import shlex
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import time

SURFACES_VERSION = "1"
_HERE = os.path.dirname(os.path.abspath(__file__))


def _load_compat():
    mod = sys.modules.get("compat")
    if mod is not None and hasattr(mod, "finish"):
        return mod
    spec = importlib.util.spec_from_file_location("compat", os.path.join(_HERE, "compat.py"))
    mod = importlib.util.module_from_spec(spec)
    sys.modules["compat"] = mod
    spec.loader.exec_module(mod)
    return mod


compat = _load_compat()
Unsupported = compat.Unsupported
Report = compat.Report
preview = compat.preview


class Prefixed:
    """Report proxy that prefixes codes (`runtime.`), for helpers shared with compat.py."""

    def __init__(self, report, prefix):
        self.report, self.prefix = report, prefix

    def brk(self, code, where, message, *witness):
        self.report.brk(self.prefix + code, where, message, *witness)

    def warn(self, code, where, message):
        self.report.warn(self.prefix + code, where, message)


def run_tool(argv, what, cwd=None, env=None, timeout=300, stdin=None):
    try:
        return subprocess.run(argv, cwd=cwd, env=env, input=stdin, capture_output=True, timeout=timeout)
    except FileNotFoundError:
        raise Unsupported("toolchain_missing", what, "{} is not on PATH (add its toolchain)".format(argv[0]))
    except subprocess.TimeoutExpired:
        raise Unsupported("toolchain_timeout", what, "{} did not finish in {}s".format(argv[0], timeout))


def text(raw):
    return raw.decode("utf-8", "replace") if isinstance(raw, bytes) else raw


def tail(raw, n=300):
    return " ".join(text(raw).strip().split())[-n:]


ABS_PATH = re.compile(r"(?<![\w.~])/(?:[^\s/:'\"()\[\],]+/)+([^\s/:'\"()\[\],]+)")


def scrub(msg):
    """Reduce absolute paths (sandbox, store and temp dirs differ per run) to
    their last component so messages and TAP output stay deterministic."""
    return ABS_PATH.sub(r".../\1", text(msg))


def sha256_text(value):
    return hashlib.sha256(value.encode("utf-8")).hexdigest()


# --------------------------------------------------------------------------
# Recorded invocations shared by the abi and sdk kits (same semantics as the
# cli kit in compat.py: exit codes plus exact / json_superset / lines_superset
# / ignore stdout).
# --------------------------------------------------------------------------

CASE_KEYS = {"name", "argv", "stdin", "env", "stdout", "expect_exit", "exit"}
LOAD_ERRORS = re.compile(r"Library not loaded|Symbol not found|symbol lookup error|"
                         r"error while loading shared libraries|undefined symbol|image not found")


def load_cases(path, kit):
    doc = compat.load_json(path, kit, "cases")
    cases = doc.get("cases") if isinstance(doc, dict) else None
    if not isinstance(cases, list) or not cases:
        raise Unsupported("probe_invalid", "cases", "cases file needs a non-empty 'cases' list")
    names = set()
    for n, case in enumerate(cases):
        if not isinstance(case, dict):
            raise Unsupported("probe_invalid", "case {}".format(n), "each case must be an object")
        case.setdefault("name", "case {}".format(n))
        if case["name"] in names:
            raise Unsupported("probe_invalid", case["name"], "duplicate case name")
        names.add(case["name"])
        unknown = set(case) - CASE_KEYS
        if unknown:
            raise Unsupported("probe_invalid", case["name"], "unknown case keys: {}".format(", ".join(sorted(unknown))))
        if case.get("stdout", "exact") not in compat.STDOUT_MODES:
            raise Unsupported("probe_invalid", case["name"], "unknown stdout mode {!r}".format(case.get("stdout")))
    return doc, cases


def last_error_line(stderr):
    lines = [l.strip() for l in text(stderr).strip().splitlines() if l.strip()]
    return scrub(lines[-1])[:300] if lines else ""


def compare_case(report, case, old, new, prefix="runtime."):
    """Validate the previous run against the recording, then compare the current run."""
    name = case["name"]
    if "exit" not in old:
        raise Unsupported("probe_invalid", name, "previous run did not complete: {}".format(
            "timeout" if old.get("timeout") else old.get("oserror")))
    if old["exit"] < 0:
        raise Unsupported("probe_invalid", name, "previous run died with signal {}: {}".format(
            -old["exit"], last_error_line(old["stderr"])))
    if "expect_exit" in case and old["exit"] != case["expect_exit"]:
        raise Unsupported("probe_invalid", name, "previous exited {} but the case records {}: {}".format(
            old["exit"], case["expect_exit"], last_error_line(old["stderr"])))
    report.count("cases")
    p = Prefixed(report, prefix)
    if "exit" not in new:
        p.brk("timeout" if new.get("timeout") else "not_executable", name,
              "current run did not complete: {}".format(new.get("oserror", "timeout")))
        return
    if LOAD_ERRORS.search(new.get("stderr", "")) and new["exit"] != old["exit"]:
        line = next(l for l in new["stderr"].splitlines() if LOAD_ERRORS.search(l))
        line = re.sub(r"^dyld(\[\d+\])?:\s*", "", line.strip())
        line = re.sub(r"\s*\(?/\S+/(\S+)\)?", r" \1", line)
        p.brk("load_failed", name, "the loader rejected the current version: " + line[:200])
        return
    if new["exit"] < 0:
        p.brk("crashed", name, "current run died with signal {}: {}".format(-new["exit"], last_error_line(new["stderr"])))
        return
    if case.get("exit", "equal") == "equal" and new["exit"] != old["exit"]:
        code = "exception" if "Traceback (most recent call last)" in new["stderr"] else "exit_changed"
        p.brk(code, name, "exit {} became {}: {}".format(old["exit"], new["exit"], last_error_line(new["stderr"])))
        return
    mode = case.get("stdout", "exact")
    if mode == "exact" and old["stdout"] != new["stdout"]:
        o, c = old["stdout"].splitlines(), new["stdout"].splitlines()
        line = next((i for i, (a, b) in enumerate(zip(o, c)) if a != b), min(len(o), len(c)))
        p.brk("stdout_changed", "{} line {}".format(name, line + 1), "{} became {}".format(
            preview(o[line] if line < len(o) else "<eof>"), preview(c[line] if line < len(c) else "<eof>")))
    elif mode == "lines_superset":
        have = set(new["stdout"].splitlines())
        for line in [l for l in old["stdout"].splitlines() if l not in have][:5]:
            p.brk("stdout_line_missing", name, "line {} disappeared".format(preview(line)))
    elif mode == "json_superset":
        try:
            o = json.loads(old["stdout"])
        except ValueError:
            raise Unsupported("probe_invalid", name, "previous stdout is not JSON")
        try:
            c = json.loads(new["stdout"])
        except ValueError:
            p.brk("json_invalid", name, "current stdout is not JSON: {}".format(preview(new["stdout"][:80])))
            return
        compat.json_superset(p, name, o, c)


def run_argv(argv, case, cwd, timeout, extra_env=None):
    env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "LC_ALL": "C", "TZ": "UTC", "HOME": cwd}
    env.update(extra_env or {})
    env.update({str(k): str(v) for k, v in (case.get("env") or {}).items()})
    try:
        proc = subprocess.run(argv, input=(case.get("stdin") or "").encode(), capture_output=True,
                              cwd=cwd, env=env, timeout=timeout)
    except subprocess.TimeoutExpired:
        return {"timeout": True}
    except OSError as exc:
        return {"oserror": str(exc)}
    return {"exit": proc.returncode, "stdout": text(proc.stdout), "stderr": text(proc.stderr)}


# --------------------------------------------------------------------------
# Kit: migration (PostgreSQL)
# --------------------------------------------------------------------------

CODE_MIGRATIONS = (".py", ".js", ".ts", ".go", ".rb", ".java", ".kt", ".rs", ".ex", ".exs")


def migration_units(root, side):
    """Ordered [(name, path)] for flat, golang-migrate, Diesel and Prisma layouts."""
    if not root or not os.path.exists(root):
        raise Unsupported("input_missing", side, "{} migrations are missing".format(side))
    if os.path.isfile(root):
        return [(os.path.basename(root)[:-4] if root.endswith(".sql") else os.path.basename(root), root)]
    units, layouts = {}, set()
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames.sort()
        for f in sorted(filenames):
            path = os.path.join(dirpath, f)
            rel = os.path.relpath(path, root)
            if f.endswith(CODE_MIGRATIONS):
                raise Unsupported("unsupported_migration", "{} {}".format(side, rel),
                                  "code migrations are not supported; render them to SQL first")
            if not f.endswith(".sql"):
                continue
            if f in ("migration.sql", "up.sql"):
                name, layout = os.path.basename(dirpath), "dirs"
            elif f.endswith(".down.sql") or f == "down.sql":
                continue
            elif f.endswith(".up.sql"):
                name, layout = f[:-7], "updown"
            else:
                name, layout = f[:-4], "flat"
            layouts.add(layout)
            if name in units:
                raise Unsupported("unsupported_migration", "{} {}".format(side, rel),
                                  "two migrations share the name '{}'".format(name))
            units[name] = path
    if len(layouts) > 1:
        raise Unsupported("unsupported_migration", side, "mixed migration layouts: {}".format(", ".join(sorted(layouts))))
    if not units:
        raise Unsupported("input_missing", side, "no .sql migrations under {} input".format(side))
    return sorted(units.items())


def read_sql(path, label):
    with open(path, "rb") as fh:
        raw = fh.read()
    try:
        body = raw.decode("utf-8")
    except UnicodeDecodeError:
        raise Unsupported("unsupported_format", label, "migration is not UTF-8")
    if re.search(r"\{\{.*?\}\}|\$\{[A-Za-z_]+\}", body):
        raise Unsupported("template_unrendered", label, "migration holds template placeholders; render it first")
    return body


def normalized(body):
    return "\n".join(l.rstrip() for l in body.replace("\r\n", "\n").strip().split("\n"))


class PgServer:
    """A PostgreSQL server reached with psql: an Anneal service, PG* env, or a private cluster."""

    def __init__(self, env, owned=None):
        self.env = env
        self.owned = owned

    @classmethod
    def connect(cls, service):
        env = {k: v for k, v in os.environ.items() if not k.startswith("PG")}
        if service:
            slug = re.sub(r"[^A-Za-z0-9]", "_", service).upper()
            for key in ("PGHOST", "PGPORT", "PGUSER", "PGDATABASE"):
                value = os.environ.get("ANNEAL_SERVICE_{}_{}".format(slug, key))
                if value is None:
                    raise Unsupported("server_missing", service, "service {} exports no {}".format(service, key))
                env[key] = value
        elif os.environ.get("PGHOST"):
            for key in ("PGHOST", "PGPORT", "PGUSER", "PGDATABASE"):
                if os.environ.get(key):
                    env[key] = os.environ[key]
        else:
            return cls.private(env)
        env.update({"PGTZ": "UTC", "PGDATESTYLE": "ISO", "PGCLIENTENCODING": "UTF8", "LC_ALL": "C"})
        return cls(env)

    @classmethod
    def private(cls, env):
        # Unix socket paths are limited to ~104 bytes: prefer a short /tmp dir.
        tmp = None
        for base in ("/tmp", None):
            try:
                cand = tempfile.mkdtemp(prefix="cpg", dir=base)
            except OSError:
                continue
            if len(os.path.join(cand, ".s.PGSQL.5432")) < 100:
                tmp = cand
                break
            shutil.rmtree(cand, ignore_errors=True)
        if tmp is None:
            raise Unsupported("server_missing", "postgres", "no short writable directory for a private server socket; "
                              "use a service(preset = \"postgres\") or PGHOST")
        data = os.path.join(tmp, "d")
        proc = run_tool(["initdb", "-D", data, "-U", "compat", "-A", "trust", "--no-sync", "-E", "UTF8",
                         "--locale=C"], "initdb", env=env, timeout=120)
        if proc.returncode:
            shutil.rmtree(tmp, ignore_errors=True)
            raise Unsupported("server_missing", "initdb", "initdb failed: " + tail(proc.stderr))
        log = open(os.path.join(tmp, "log"), "wb")
        try:
            server = subprocess.Popen(["postgres", "-D", data, "-k", tmp, "-c", "listen_addresses=", "-c", "fsync=off",
                                       "-c", "TimeZone=UTC"], stdout=log, stderr=log, env=env)
        except FileNotFoundError:
            shutil.rmtree(tmp, ignore_errors=True)
            raise Unsupported("toolchain_missing", "postgres", "postgres is not on PATH")
        env = dict(env, PGHOST=tmp, PGPORT="5432", PGUSER="compat", PGDATABASE="postgres", PGTZ="UTC",
                   PGDATESTYLE="ISO", PGCLIENTENCODING="UTF8", LC_ALL="C")
        self = cls(env, owned=(server, tmp, log))
        for _ in range(200):
            if os.path.exists(os.path.join(tmp, ".s.PGSQL.5432")) and self.psql("postgres", "SELECT 1")[0]:
                return self
            if server.poll() is not None:
                break
            time.sleep(0.05)
        self.close()
        raise Unsupported("server_missing", "postgres", "private postgres did not start")

    def close(self):
        if self.owned:
            server, tmp, log = self.owned
            server.send_signal(signal.SIGINT)
            try:
                server.wait(timeout=20)
            except subprocess.TimeoutExpired:
                server.kill()
            log.close()
            shutil.rmtree(tmp, ignore_errors=True)
            self.owned = None

    def psql(self, db, sql, csv_out=False, single=False):
        argv = ["psql", "-X", "-q", "-v", "ON_ERROR_STOP=1", "-d", db, "-f", "-"]
        if csv_out:
            argv.append("--csv")
        else:
            argv += ["-A", "-t"]
        if single:
            argv.append("--single-transaction")
        proc = run_tool(argv, "psql", env=self.env, stdin=sql.encode("utf-8"), timeout=600)
        return proc.returncode == 0, text(proc.stdout), pg_error(proc.stderr)


def pg_error(stderr):
    lines = text(stderr).splitlines()
    for n, line in enumerate(lines):
        m = re.search(r"\b(ERROR|FATAL):\s+(.*)", line)
        if m:
            msg = m.group(2).strip()
            detail = next((l.split("DETAIL:", 1)[1].strip() for l in lines[n + 1:n + 3] if "DETAIL:" in l), "")
            if detail.startswith("Failing row contains"):
                detail = ""  # row images carry now() and generated ids: nondeterministic
            return (msg + (" (" + detail + ")" if detail else ""))[:300]
    return tail(stderr)


CATALOG_SQL = r"""
WITH s AS (SELECT unnest(ARRAY[{schemas}]::text[]) AS nspname)
SELECT json_build_object(
 'relations', (SELECT coalesce(json_object_agg(n.nspname || '.' || c.relname, json_build_object(
     'kind', c.relkind,
     'columns', (SELECT coalesce(json_object_agg(a.attname, json_build_object(
          'type', format_type(a.atttypid, a.atttypmod), 'not_null', a.attnotnull,
          'default', pg_get_expr(d.adbin, d.adrelid), 'identity', a.attidentity,
          'generated', a.attgenerated, 'position', a.attnum)), '{{}}')
        FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
        WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped))), '{{}}')
   FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
   WHERE n.nspname IN (SELECT nspname FROM s) AND c.relkind IN ('r', 'p', 'v', 'm', 'f')),
 'enums', (SELECT coalesce(json_object_agg(n.nspname || '.' || t.typname,
     (SELECT json_agg(e.enumlabel ORDER BY e.enumsortorder) FROM pg_enum e WHERE e.enumtypid = t.oid)), '{{}}')
   FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace
   WHERE t.typtype = 'e' AND n.nspname IN (SELECT nspname FROM s)),
 'constraints', (SELECT coalesce(json_object_agg(n.nspname || '.' || cl.relname || '.' || co.conname,
     json_build_object('type', co.contype, 'def', pg_get_constraintdef(co.oid))), '{{}}')
   FROM pg_constraint co JOIN pg_class cl ON cl.oid = co.conrelid JOIN pg_namespace n ON n.oid = cl.relnamespace
   WHERE n.nspname IN (SELECT nspname FROM s)),
 'indexes', (SELECT coalesce(json_object_agg(schemaname || '.' || indexname,
     json_build_object('table', schemaname || '.' || tablename, 'def', indexdef)), '{{}}')
   FROM pg_indexes WHERE schemaname IN (SELECT nspname FROM s)),
 'functions', (SELECT coalesce(json_object_agg(n.nspname || '.' || p.proname || '(' ||
     pg_get_function_identity_arguments(p.oid) || ')', pg_get_function_result(p.oid)), '{{}}')
   FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
   WHERE n.nspname IN (SELECT nspname FROM s)
     AND NOT EXISTS (SELECT 1 FROM pg_depend dp WHERE dp.objid = p.oid AND dp.deptype = 'e'))
);
"""

SAFE_WIDENING = [
    (r"smallint", r"integer|bigint|numeric"),
    (r"integer", r"bigint|numeric"),
    (r"bigint", r"numeric"),
    (r"real", r"double precision"),
    (r"character varying\(\d+\)", r"text|character varying"),
    (r"character\(\d+\)", r"text"),
    (r"timestamp(\(\d\))? without time zone", r"timestamp without time zone"),
    (r"timestamp(\(\d\))? with time zone", r"timestamp with time zone"),
]


def type_widened(old, new):
    m_old = re.fullmatch(r"character varying\((\d+)\)", old)
    m_new = re.fullmatch(r"character varying\((\d+)\)", new)
    if m_old and m_new:
        return int(m_new.group(1)) >= int(m_old.group(1))
    m_old = re.fullmatch(r"numeric\((\d+),(\d+)\)", old)
    m_new = re.fullmatch(r"numeric\((\d+),(\d+)\)", new)
    if m_old and m_new:
        return int(m_new.group(2)) == int(m_old.group(2)) and int(m_new.group(1)) >= int(m_old.group(1))
    if m_old and new == "numeric":
        return True
    return any(re.fullmatch(a, old) and re.fullmatch(b, new) for a, b in SAFE_WIDENING)


def sql_literal(value):
    if value is None:
        return "NULL"
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (int, float)):
        return repr(value)
    if isinstance(value, (dict, list)):
        value = json.dumps(value, sort_keys=True)
    return "'" + str(value).replace("'", "''") + "'"


def ident(name):
    return '"' + name.replace('"', '""') + '"'


PROBE_KEYS = {"name", "sql", "params", "rows", "ordered"}
ROW_MODES = ("exact", "superset", "count", "ignore")


def load_probes(path):
    if not path:
        return []
    doc = compat.load_json(path, "migration", "probes")
    probes = doc.get("probes") if isinstance(doc, dict) else None
    if not isinstance(probes, list) or not probes:
        raise Unsupported("probe_invalid", "probes", "probes file needs a non-empty 'probes' list")
    names = set()
    for n, p in enumerate(probes):
        if not isinstance(p, dict) or not isinstance(p.get("sql"), str):
            raise Unsupported("probe_invalid", "probe {}".format(n), "each probe needs 'sql'")
        p.setdefault("name", "probe {}".format(n))
        if p["name"] in names:
            raise Unsupported("probe_invalid", p["name"], "duplicate probe name")
        names.add(p["name"])
        unknown = set(p) - PROBE_KEYS
        if unknown:
            raise Unsupported("probe_invalid", p["name"], "unknown probe keys: {}".format(", ".join(sorted(unknown))))
        if p.get("rows", "exact") not in ROW_MODES:
            raise Unsupported("probe_invalid", p["name"], "rows must be one of {}".format(", ".join(ROW_MODES)))
    return probes


def probe_sql(probe):
    sql = probe["sql"].strip().rstrip(";")
    if probe.get("params"):
        args = ", ".join(sql_literal(v) for v in probe["params"])
        body = "PREPARE compat_probe AS {};\nEXECUTE compat_probe({});\n".format(sql, args)
    else:
        body = sql + ";\n"
    # Every probe runs in a transaction that is rolled back: writes never leak.
    return "BEGIN;\n" + body + "ROLLBACK;\n"


def run_probe(server, db, probe):
    ok, out, err = server.psql(db, probe_sql(probe), csv_out=True)
    if not ok:
        return {"error": err}
    rows = list(csv.reader(io.StringIO(out)))
    return {"header": rows[0] if rows else [], "rows": rows[1:]}


def compare_probe(report, probe, old, new):
    name = probe["name"]
    if "error" in new:
        report.brk("probe_failed", name, "query recorded against the previous release now fails: " + new["error"])
        return
    mode = probe.get("rows", "exact")
    if mode == "ignore":
        return
    if len(old["rows"]) != len(new["rows"]):
        report.brk("rowcount_changed", name, "{} rows became {}".format(len(old["rows"]), len(new["rows"])))
        return
    if mode == "count":
        return
    if mode == "exact" and old["header"] != new["header"]:
        report.brk("columns_changed", name, "result columns {} became {}".format(old["header"], new["header"]))
        return
    missing = [c for c in old["header"] if c not in new["header"]]
    if missing:
        report.brk("columns_removed", name, "result columns {} disappeared".format(missing))
        return
    idx = [new["header"].index(c) for c in old["header"]]
    o_rows = old["rows"]
    n_rows = [[r[i] for i in idx] for r in new["rows"]]
    if not probe.get("ordered", True):
        o_rows, n_rows = sorted(o_rows), sorted(n_rows)
    for n, (a, b) in enumerate(zip(o_rows, n_rows)):
        if a != b:
            col = next(old["header"][i] for i, (x, y) in enumerate(zip(a, b)) if x != y)
            report.brk("rows_changed", "{} row {} {}".format(name, n + 1, col),
                       "{} became {}".format(preview(a[old["header"].index(col)]), preview(b[old["header"].index(col)])))
            return


def catalog(server, db, schemas, ignore):
    ok, out, err = server.psql(db, CATALOG_SQL.format(schemas=", ".join(sql_literal(s) for s in schemas)))
    if not ok:
        raise Unsupported("catalog_failed", db, "catalog query failed: " + err)
    cat = json.loads(out.strip())

    def keep(key):
        return not any(fnmatch.fnmatchcase(key, g) for g in ignore)

    return {k: {n: v for n, v in (cat[k] or {}).items() if keep(n)} for k in cat}


def fingerprints(server, db, cat):
    out = {}
    for rel, info in sorted(cat["relations"].items()):
        if info["kind"] not in ("r", "p"):
            continue
        cols = sorted(info["columns"])
        schema, table = rel.split(".", 1)
        exprs = ["count(*)::text"] + [
            "coalesce(md5(string_agg(coalesce({c}::text, '\\N'), chr(31) ORDER BY coalesce({c}::text, '\\N'))), '-')".format(c=ident(c))
            for c in cols]
        sql = "SELECT json_build_array({}) FROM {}.{};".format(", ".join(exprs), ident(schema), ident(table))
        ok, res, err = server.psql(db, sql)
        if not ok:
            raise Unsupported("catalog_failed", rel, "fingerprint query failed: " + err)
        values = json.loads(res.strip())
        out[rel] = {"rows": int(values[0]), "columns": dict(zip(cols, values[1:]))}
    return out


def diff_catalog(report, old, new):
    orel, nrel = old["relations"], new["relations"]
    for rel in sorted(orel):
        kind = "view" if orel[rel]["kind"] in ("v", "m") else "table"
        if rel not in nrel:
            report.brk("{}_removed".format(kind), rel, "{} {} no longer exists; clients that read or write it break".format(kind, rel))
            continue
        ocols, ncols = orel[rel]["columns"], nrel[rel]["columns"]
        added = {c: v for c, v in ncols.items() if c not in ocols}
        # RENAME COLUMN keeps the attribute number; DROP + ADD never reuses it.
        renamed = {}
        for col in sorted(set(ocols) - set(ncols)):
            twin = [c for c, v in added.items() if v["position"] == ocols[col]["position"]]
            if twin:
                renamed[col] = twin[0]
                added.pop(twin[0])
        for col in sorted(ocols):
            where = "{}.{}".format(rel, col)
            if col in renamed:
                report.brk("column_renamed", where, "column renamed to {}; old queries that name {} fail".format(renamed[col], col))
                continue
            if col not in ncols:
                hint = [c for c, v in sorted(added.items()) if v["type"] == ocols[col]["type"]]
                report.brk("column_removed", where, "column dropped{}".format(
                    " (added in the same release with the same type: " + ", ".join(hint) + ")" if hint else ""))
                continue
            o, n = ocols[col], ncols[col]
            if o["type"] != n["type"]:
                if type_widened(o["type"], n["type"]):
                    report.warn("column_type_widened", where, "{} widened to {}".format(o["type"], n["type"]))
                else:
                    report.brk("column_type_changed", where, "{} became {}".format(o["type"], n["type"]))
            if kind == "table" and n["not_null"] and not o["not_null"]:
                if n["default"] is None and not n["identity"] and not n["generated"]:
                    report.brk("column_became_not_null", where, "nullable column became NOT NULL without a default; old writers that omit it or send NULL fail")
                else:
                    report.warn("column_became_not_null", where, "column became NOT NULL (it has a default)")
            if kind == "table" and o["default"] is not None and n["default"] is None and n["not_null"]:
                report.brk("default_removed", where, "NOT NULL column lost its default {}; old writers that omit it fail".format(o["default"]))
        for col, v in sorted(added.items()):
            if kind == "table" and v["not_null"] and v["default"] is None and not v["identity"] and not v["generated"]:
                report.brk("column_added_not_null", "{}.{}".format(rel, col),
                           "new NOT NULL column without a default; old INSERTs that do not name it fail")
    for enum in sorted(old["enums"]):
        if enum not in new["enums"]:
            report.brk("enum_removed", enum, "enum type dropped")
            continue
        for label in old["enums"][enum]:
            if label not in new["enums"][enum]:
                report.brk("enum_value_removed", "{}.{}".format(enum, label), "enum label removed; stored rows and old writers break")
        for label in new["enums"][enum]:
            if label not in old["enums"][enum]:
                report.warn("enum_value_added", "{}.{}".format(enum, label), "new enum label; old readers with closed enums may reject it")
    for fn in sorted(old["functions"]):
        if fn not in new["functions"]:
            report.brk("function_removed", fn, "function signature no longer exists")
        elif old["functions"][fn] != new["functions"][fn]:
            report.brk("function_result_changed", fn, "{} became {}".format(old["functions"][fn], new["functions"][fn]))
    for con in sorted(new["constraints"]):
        rel = con.rsplit(".", 1)[0]
        if con not in old["constraints"] and rel in orel and new["constraints"][con]["type"] in ("c", "u", "f", "x"):
            report.warn("constraint_added", con, "new constraint on an existing table: {}".format(new["constraints"][con]["def"]))
    for idx in sorted(old["indexes"]):
        if idx not in new["indexes"] and old["indexes"][idx]["table"] in nrel:
            report.warn("index_removed", idx, "index dropped; old query plans may regress")


def diff_data(report, old_cat, new_cat, before, after):
    for rel, fp in sorted(before.items()):
        if rel not in after:
            if fp["rows"]:
                report.count("rows_dropped_with_tables", fp["rows"])
            continue
        if after[rel]["rows"] < fp["rows"]:
            report.brk("rows_lost", rel, "{} rows became {}".format(fp["rows"], after[rel]["rows"]))
            continue
        if after[rel]["rows"] > fp["rows"]:
            report.warn("rows_added", rel, "{} rows became {}".format(fp["rows"], after[rel]["rows"]))
        for col, digest in sorted(fp["columns"].items()):
            if col not in after[rel]["columns"]:
                continue
            otype = old_cat["relations"][rel]["columns"][col]["type"]
            ntype = new_cat["relations"][rel]["columns"][col]["type"]
            if after[rel]["columns"][col] != digest:
                report.brk("data_changed", "{}.{}".format(rel, col),
                           "existing values changed during the upgrade ({} -> {})".format(otype, ntype)
                           if otype != ntype else "existing values were rewritten by the upgrade")


def diff_drift(report, upgraded, fresh):
    for section in ("relations", "enums", "constraints", "indexes", "functions"):
        a, b = upgraded[section], fresh[section]
        for key in sorted(set(a) | set(b)):
            if section == "relations" and key in a and key in b:
                ca, cb = a[key]["columns"], b[key]["columns"]
                for col in sorted(set(ca) | set(cb)):
                    va = {k: v for k, v in (ca.get(col) or {}).items() if k != "position"}
                    vb = {k: v for k, v in (cb.get(col) or {}).items() if k != "position"}
                    if va != vb:
                        report.brk("schema_drift", "{}.{}".format(key, col), "upgraded database differs from a fresh install: {} vs {}".format(
                            preview(va or "<absent>", 90), preview(vb or "<absent>", 90)))
            elif a.get(key) != b.get(key):
                report.brk("schema_drift", "{} {}".format(section, key), "upgraded database differs from a fresh install ({})".format(
                    "only upgraded" if key not in b else "only fresh" if key not in a else "definition differs"))


def run_migration(args, report):
    prev_units = migration_units(args.previous, "previous")
    cur_units = migration_units(args.current, "current")
    prev_names = [n for n, _ in prev_units]
    cur_map = dict(cur_units)
    bodies = {}
    for side, units in (("previous", prev_units), ("current", cur_units)):
        for name, path in units:
            bodies[(side, name)] = read_sql(path, "{} {}".format(side, name))
    for name in prev_names:
        if name not in cur_map:
            report.brk("migration_removed", name, "released migration is gone; deployed databases already applied it")
        elif normalized(bodies[("previous", name)]) != normalized(bodies[("current", name)]):
            report.brk("migration_edited", name, "released migration was edited; deployed databases keep the old version")
    new_units = [(n, p) for n, p in cur_units if n not in set(prev_names)]
    last = max(prev_names) if prev_names else ""
    for name, _ in new_units:
        if name < last:
            report.brk("migration_out_of_order", name, "new migration sorts before released migration {}".format(last))
    report.count("previous_migrations", len(prev_units))
    report.count("new_migrations", len(new_units))
    probes = load_probes(args.probes)
    seed_after = args.seed_after
    if seed_after and seed_after not in prev_names:
        raise Unsupported("probe_invalid", seed_after, "--seed-after names no previous migration")
    schemas = [s.strip() for s in (args.schemas or "public").split(",") if s.strip()]
    ignore = [g for g in (args.ignore or "").split(",") if g]
    server = PgServer.connect(args.service)
    tag = "compat_{}".format(os.getpid())
    up, fresh = tag + "_up", tag + "_fresh"
    try:
        for db in (up, fresh):
            ok, _, err = server.psql("postgres", "DROP DATABASE IF EXISTS {0}; CREATE DATABASE {0} TEMPLATE template0;".format(db))
            if not ok:
                raise Unsupported("server_missing", db, "cannot create a scratch database: " + err)
        # 1. Released history with existing data.
        seeded = False
        for name, _ in prev_units:
            ok, _, err = server.psql(up, bodies[("previous", name)], single=True)
            if not ok:
                raise Unsupported("baseline_failed", name, "a released migration does not apply: " + err)
            if seed_after == name or (not seed_after and name == prev_names[-1]):
                seeded = apply_seed(server, up, args.seed) or seeded
        before_cat = catalog(server, up, schemas, ignore)
        before_fp = fingerprints(server, up, before_cat)
        report.count("seed_rows", sum(v["rows"] for v in before_fp.values()))
        baseline = {}
        for probe in probes:
            res = run_probe(server, up, probe)
            if "error" in res:
                raise Unsupported("probe_invalid", probe["name"], "probe fails against the previous release: " + res["error"])
            baseline[probe["name"]] = res
            report.count("probes")
        # 2. Upgrade in place with only the new migrations.
        for name, _ in new_units:
            ok, _, err = server.psql(up, bodies[("current", name)], single=True)
            if not ok:
                report.brk("migration_failed", name, "new migration fails on a database with existing data: " + err)
                return
        after_cat = catalog(server, up, schemas, ignore)
        diff_catalog(report, before_cat, after_cat)
        diff_data(report, before_cat, after_cat, before_fp, fingerprints(server, up, after_cat))
        for probe in probes:
            compare_probe(report, probe, baseline[probe["name"]], run_probe(server, up, probe))
        # 3. A fresh install of the current release must equal the upgraded schema.
        if not args.no_fresh:
            for name, _ in cur_units:
                ok, _, err = server.psql(fresh, bodies[("current", name)], single=True)
                if not ok:
                    report.brk("fresh_install_failed", name, "current migrations do not apply to an empty database: " + err)
                    return
            diff_drift(report, after_cat, catalog(server, fresh, schemas, ignore))
    finally:
        for db in (up, fresh):
            server.psql("postgres", "DROP DATABASE IF EXISTS {};".format(db))
        server.close()


def apply_seed(server, db, seed):
    if not seed:
        return False
    files = [seed] if os.path.isfile(seed) else [os.path.join(d, f) for d, _, fs in sorted(os.walk(seed)) for f in sorted(fs) if f.endswith(".sql")]
    for path in files:
        ok, _, err = server.psql(db, read_sql(path, os.path.basename(path)), single=True)
        if not ok:
            raise Unsupported("seed_failed", os.path.basename(path), "seed data does not load into the previous schema: " + err)
    return True


# --------------------------------------------------------------------------
# Kit: abi (C shared libraries)
# --------------------------------------------------------------------------

SPEC_KEYS = {"headers", "types", "constants", "cflags", "ldflags", "cases", "timeout_seconds", "symbols", "language"}
SOURCE_ERRORS = ["-Werror=implicit-function-declaration", "-Werror=incompatible-pointer-types",
                 "-Werror=int-conversion", "-Werror=implicit-int"]


def binary_format(path, side):
    try:
        with open(path, "rb") as fh:
            magic = fh.read(8)
    except OSError:
        raise Unsupported("input_missing", side, "{} library is missing".format(side))
    if magic.startswith(b"\x7fELF"):
        return "elf"
    if magic[:4] in (b"\xcf\xfa\xed\xfe", b"\xce\xfa\xed\xfe", b"\xca\xfe\xba\xbe"):
        return "macho"
    if magic.startswith(b"!<arch>"):
        raise Unsupported("unsupported_binary", side, "static archives have no dynamic ABI; pass a shared library")
    raise Unsupported("unsupported_binary", side, "only ELF and Mach-O shared libraries are supported")


def tool_path(cc, name):
    env_name = name.upper()
    if os.environ.get(env_name):
        return os.environ[env_name]
    try:
        proc = subprocess.run([cc, "-print-prog-name=" + name], capture_output=True, timeout=30)
        cand = text(proc.stdout).strip()
        if cand and os.path.isabs(cand) and os.access(cand, os.X_OK):
            return cand
    except (OSError, subprocess.TimeoutExpired):
        pass
    return shutil.which(name) or name


def symbols(nm, path, fmt, undefined=False):
    if fmt == "elf":
        argv = [nm, "-D", "--undefined-only" if undefined else "--defined-only", path]
    else:
        argv = [nm, "-u" if undefined else "-gU", path]
    proc = run_tool(argv, "nm")
    if proc.returncode:
        raise Unsupported("unsupported_binary", os.path.basename(path), "nm failed: " + tail(proc.stderr))
    out = set()
    for line in text(proc.stdout).splitlines():
        parts = line.split()
        if not parts:
            continue
        name = parts[-1]
        if not undefined and len(parts) >= 2 and parts[-2] in ("U", "w", "v"):
            continue
        if not undefined and len(parts) >= 2 and parts[-2].islower() and parts[-2] not in ("i",):
            continue  # local symbol
        name = name.split("@")[0]
        if fmt == "macho" and name.startswith("_"):
            name = name[1:]
        out.add(name)
    return out


def library_id(objdump, path, fmt):
    proc = run_tool([objdump, "-p", path], "objdump")
    out = text(proc.stdout)
    if fmt == "elf":
        m = re.search(r"SONAME\s+(\S+)", out)
    else:
        m = re.search(r"cmd LC_ID_DYLIB.*?name (\S+)", out, re.S)
    return m.group(1) if m else os.path.basename(path)


def abi_spec(path):
    spec = compat.load_json(path, "abi", "spec") if path else {}
    if not isinstance(spec, dict):
        raise Unsupported("probe_invalid", "spec", "spec must be an object")
    unknown = set(spec) - SPEC_KEYS
    if unknown:
        raise Unsupported("probe_invalid", "spec", "unknown spec keys: {}".format(", ".join(sorted(unknown))))
    if spec.get("language", "c") != "c":
        raise Unsupported("unsupported_language", "spec", "only the C ABI is supported (C++ mangling, vtables and templates are not)")
    if not isinstance(spec.get("headers", []), list) or not isinstance(spec.get("types", {}), dict):
        raise Unsupported("probe_invalid", "spec", "headers must be a list and types an object")
    return spec


def layout_program(spec, items):
    lines = ["#include <stddef.h>", "#include <stdio.h>"]
    lines += ['#include "{}"'.format(h) for h in spec.get("headers", [])]
    lines.append("int main(void) {")
    for kind, key, expr in items:
        fmt = '%lld' if kind == "const" else '%llu'
        cast = "(long long)" if kind == "const" else "(unsigned long long)"
        lines.append('  printf("%s\\t{}\\n", "{}", {}({}));'.format(fmt, key.replace('"', '\\"'), cast, expr))
    lines.append("  return 0;\n}")
    return "\n".join(lines) + "\n"


def layout_items(spec):
    items = []
    for typ, fields in sorted(spec.get("types", {}).items()):
        items.append(("size", "sizeof({})".format(typ), "sizeof({})".format(typ)))
        items.append(("align", "alignof({})".format(typ), "_Alignof({})".format(typ)))
        for f in fields or []:
            items.append(("offset", "offsetof({}, {})".format(typ, f), "offsetof({}, {})".format(typ, f)))
            items.append(("fsize", "sizeof({}.{})".format(typ, f), "sizeof((({} *)0)->{})".format(typ, f)))
    for c in spec.get("constants", []):
        items.append(("const", c, "({})".format(c)))
    return items


def compile_run(cc, src, headers, cflags, tmp, tag):
    c_file = os.path.join(tmp, tag + ".c")
    exe = os.path.join(tmp, tag)
    with open(c_file, "w") as fh:
        fh.write(src)
    proc = run_tool([cc, "-std=c11", "-w", "-I", headers] + cflags + ["-o", exe, c_file], "cc")
    if proc.returncode:
        return None, first_compile_error(proc.stderr)
    run = run_tool([exe], tag, timeout=60)
    if run.returncode:
        return None, "layout probe exited {}".format(run.returncode)
    values = {}
    for line in text(run.stdout).splitlines():
        key, _, value = line.rpartition("\t")
        values[key] = int(value)
    return values, None


def first_compile_error(stderr):
    lines = text(stderr).splitlines()
    linker = [l.strip() for l in lines if re.match(r"\s*(ld|ld\.lld|/\S*ld):|.*undefined (reference|symbol)|\s*Undefined symbols|.*cannot find -l", l)]
    if linker:
        return scrub(" ".join(linker[:2]))[:300]
    for line in lines:
        if "error:" in line:
            return scrub(re.sub(r"^.*?([^/\s]+:\d+:\d+: )", r"\1", line.strip()))[:300]
    return scrub(tail(stderr))


def measure(cc, spec, headers, cflags, tmp, side):
    items = layout_items(spec)
    if not items:
        return {}, {}
    values, err = compile_run(cc, layout_program(spec, items), headers, cflags, tmp, "layout_" + side)
    if values is not None:
        return values, {}
    # Isolate what fails to compile, one item at a time.
    values, missing = {}, {}
    for item in items:
        v, err = compile_run(cc, layout_program(spec, [item]), headers, cflags, tmp, "layout_" + side + "_1")
        if v is None:
            missing[item[1]] = err
        else:
            values.update(v)
    return values, missing


LAYOUT_CODES = {"size": "layout_size_changed", "align": "layout_align_changed", "offset": "layout_offset_changed",
                "fsize": "layout_field_size_changed", "const": "constant_changed"}


def c_sources(path, staging):
    if not path:
        return []
    if os.path.isfile(path):
        if path.endswith(".c"):
            return [path]
        # A single routed source arrives under the route name; give it a C suffix.
        staged = os.path.join(staging, "client-src", "client.c")
        os.makedirs(os.path.dirname(staged), exist_ok=True)
        shutil.copy(path, staged)
        return [staged]
    return sorted(os.path.join(d, f) for d, _, fs in os.walk(path) for f in fs if f.endswith(".c"))


def header_root(path, spec, side, staging):
    """Include root of a release tree. Source archives nest (zlib-1.3.1/zlib.h),
    so search up to three levels for the directory holding the spec headers."""
    if not path:
        return None
    wanted = [h for h in spec.get("headers", []) if isinstance(h, str)]
    if os.path.isfile(path):
        # A single routed header arrives under the route name; restore its own.
        if len(wanted) != 1:
            raise Unsupported("input_missing", side, "{} headers are one file; route a tree holding {}".format(
                side, ", ".join(wanted) or "the spec headers"))
        inc = os.path.join(staging, "include-" + side)
        os.makedirs(os.path.join(inc, os.path.dirname(wanted[0])), exist_ok=True)
        shutil.copy(path, os.path.join(inc, wanted[0]))
        return inc
    if not wanted:
        return path
    frontier = [path]
    for _ in range(4):
        nxt = []
        for d in frontier:
            if all(os.path.isfile(os.path.join(d, h)) for h in wanted):
                return d
            nxt += sorted(os.path.join(d, e) for e in (os.listdir(d) if os.path.isdir(d) else [])
                          if not e.startswith(".") and os.path.isdir(os.path.join(d, e)))
        frontier = nxt
    raise Unsupported("input_missing", side, "{} headers do not contain {}".format(side, ", ".join(wanted)))


def run_abi(args, report):
    spec = abi_spec(args.spec)
    cc = os.environ.get("CC", "cc")
    if not shutil.which(cc) and not os.path.isabs(cc):
        raise Unsupported("toolchain_missing", "cc", "a C compiler is required (add the rust toolchain)")
    nm, objdump = tool_path(cc, "nm"), tool_path(cc, "objdump")
    fmt = {s: binary_format(p, s) for s, p in (("previous", args.previous), ("current", args.current))}
    if fmt["previous"] != fmt["current"]:
        raise Unsupported("unsupported_binary", "current", "previous and current libraries differ in format")
    staging = tempfile.mkdtemp(prefix="compat-inc-")
    atexit.register(shutil.rmtree, staging, True)
    headers = {side: header_root(path, spec, side, staging)
               for side, path in (("previous", args.previous_headers), ("current", args.current_headers))}
    cflags = [str(f) for f in spec.get("cflags", [])]
    ids = {s: library_id(objdump, p, fmt[s]) for s, p in (("previous", args.previous), ("current", args.current))}
    if os.path.basename(ids["previous"]) != os.path.basename(ids["current"]):
        report.brk("soname_changed", ids["previous"],
                   "the loader name became {}; binaries linked against the previous release will not load it".format(ids["current"]))
    exports = {s: symbols(nm, p, fmt[s]) for s, p in (("previous", args.previous), ("current", args.current))}
    report.count("previous_exports", len(exports["previous"]))
    with tempfile.TemporaryDirectory(prefix="compat-abi-") as tmp:
        sources = c_sources(args.client, staging)
        client = None
        if sources:
            if not headers["previous"]:
                raise Unsupported("probe_invalid", "client", "client sources need --previous-headers")
            client = os.path.join(tmp, "build", "bin", "client")
            os.makedirs(os.path.dirname(client))
            link_dir = os.path.join(tmp, "build", "lib")
            os.makedirs(link_dir)
            linked = os.path.join(link_dir, os.path.basename(ids["previous"]))
            shutil.copy2(args.previous, linked)
            origin = "$ORIGIN/../lib" if fmt["previous"] == "elf" else "@executable_path/../lib"
            proc = run_tool([cc, "-I", headers["previous"]] + cflags + ["-o", client] + sources +
                            [linked, "-Wl,-rpath," + origin] + [str(f) for f in spec.get("ldflags", [])], "cc")
            if proc.returncode:
                raise Unsupported("probe_invalid", "client", "old client does not build against the previous release: " +
                                  first_compile_error(proc.stderr))
            needed = symbols(nm, client, fmt["previous"], undefined=True) & exports["previous"]
            report.count("client_imports", len(needed))
        else:
            needed = set(exports["previous"])
        scope = "client" if sources else "library"
        for sym in sorted(needed - exports["current"]):
            report.brk("symbol_removed", sym, "{} imports {} but the current library no longer exports it".format(
                "the old client" if sources else "the previous release exported it;", sym))
        for sym in sorted(exports["previous"] - exports["current"] - needed):
            report.warn("export_removed", sym, "export removed (not used by the {})".format(scope))
        if headers["previous"] and headers["current"]:
            prev_vals, prev_missing = measure(cc, spec, headers["previous"], cflags, tmp, "previous")
            if prev_missing:
                key = sorted(prev_missing)[0]
                raise Unsupported("probe_invalid", key, "spec item does not compile against the previous headers: " + prev_missing[key])
            cur_vals, cur_missing = measure(cc, spec, headers["current"], cflags, tmp, "current")
            kinds = {key: kind for kind, key, _ in layout_items(spec)}
            for key in sorted(prev_vals):
                report.count("layout_items")
                if key in cur_missing:
                    report.brk("declaration_missing", key, "no longer compiles against the current headers: " + cur_missing[key])
                elif cur_vals.get(key) != prev_vals[key]:
                    report.brk(LAYOUT_CODES[kinds[key]], key, "{} became {}".format(prev_vals[key], cur_vals.get(key)))
            if sources:
                proc = run_tool([cc, "-fsyntax-only", "-I", headers["current"]] + cflags + SOURCE_ERRORS + sources, "cc")
                if proc.returncode:
                    err = first_compile_error(proc.stderr)
                    report.brk("source_incompatible", err.split(":")[0] if re.match(r"[^\s:]+:\d+", err) else "client",
                               "old client sources no longer compile against the current headers: " + err)
                elif "deprecated" in text(proc.stderr):
                    report.warn("source_deprecated", "client", "old client uses deprecated declarations")
        if spec.get("cases"):
            if not client:
                raise Unsupported("probe_invalid", "cases", "runtime cases need old client sources (--client)")
            cases_doc = {"cases": spec["cases"]}
            path = os.path.join(tmp, "cases.json")
            with open(path, "w") as fh:
                json.dump(cases_doc, fh)
            _, cases = load_cases(path, "abi")
            timeout = float(spec.get("timeout_seconds", 20))
            stages = {}
            for side, lib in (("previous", args.previous), ("current", args.current)):
                stage = os.path.join(tmp, "run-" + side)
                os.makedirs(os.path.join(stage, "lib"))
                os.makedirs(os.path.join(stage, "bin"))
                shutil.copy2(client, os.path.join(stage, "bin", "client"))
                shutil.copy2(lib, os.path.join(stage, "lib", os.path.basename(ids[side])))
                stages[side] = stage
            for n, case in enumerate(cases):
                res = {}
                for side, stage in stages.items():
                    work = os.path.join(tmp, "work-{}-{}".format(side, n))
                    os.makedirs(work)
                    libdir = os.path.join(stage, "lib")
                    res[side] = run_argv([os.path.join(stage, "bin", "client")] + [str(a) for a in case.get("argv") or []],
                                         case, work, timeout, {"DYLD_LIBRARY_PATH": libdir, "LD_LIBRARY_PATH": libdir})
                compare_case(report, case, res["previous"], res["current"])


# --------------------------------------------------------------------------
# Kit: sdk (Python import environments)
# --------------------------------------------------------------------------

INTROSPECT = r"""
import enum, importlib, inspect, json, os, sys
roots, modules = json.loads(sys.argv[1]), json.loads(sys.argv[2])
sys.path[:0] = roots

def params(obj):
    try:
        sig = inspect.signature(obj)
    except (TypeError, ValueError):
        return None
    return [[p.name, p.kind.name, p.default is not inspect.Parameter.empty] for p in sig.parameters.values()]

def message(cls):
    d = cls.DESCRIPTOR
    out = {"kind": "message", "fields": {}, "nested": {}}
    for f in d.fields:
        label = "repeated" if getattr(f, "is_repeated", None) is True or getattr(f, "label", 1) == 3 else "single"
        tname = f.message_type.full_name if f.message_type else f.enum_type.full_name if f.enum_type else f.type
        out["fields"][f.name] = [f.number, tname, label]
    for e in d.enum_types:
        out["nested"][e.name] = {"kind": "enum", "members": {v.name: v.number for v in e.values}}
    for m in d.nested_types:
        if m.GetOptions().map_entry:
            continue
        sub = getattr(cls, m.name, None)
        if sub is not None and hasattr(sub, "DESCRIPTOR"):
            out["nested"][m.name] = message(sub)
    return out

def describe(name, obj, modname):
    if inspect.ismodule(obj):
        return None
    if inspect.isclass(obj) and hasattr(obj, "DESCRIPTOR") and hasattr(obj.DESCRIPTOR, "fields_by_name"):
        return message(obj)
    if hasattr(obj, "DESCRIPTOR") and hasattr(obj.DESCRIPTOR, "values_by_name") and hasattr(obj, "items"):
        return {"kind": "enum", "members": {k: v for k, v in obj.items()}}
    if inspect.isclass(obj) and issubclass(obj, enum.Enum):
        return {"kind": "enum", "members": {m.name: m.value if isinstance(m.value, (int, str, float, bool)) else repr(m.value) for m in obj}}
    if getattr(obj, "__module__", modname) not in (modname, None) and not inspect.isclass(obj) and callable(obj):
        return None
    if inspect.isclass(obj):
        out = {"kind": "class", "init": params(obj), "methods": {}, "fields": {}}
        for k, v in sorted(vars(obj).items()):
            if k.startswith("_"):
                continue
            fn = v.__func__ if isinstance(v, (staticmethod, classmethod)) else v
            if inspect.isfunction(fn):
                out["methods"][k] = params(fn)
        for k, f in sorted(getattr(obj, "__dataclass_fields__", {}).items()):
            out["fields"][k] = True
        return out
    if callable(obj):
        return {"kind": "function", "params": params(obj)}
    if isinstance(obj, (int, float, str, bool)) or obj is None:
        return {"kind": "value", "value": obj}
    return {"kind": "object", "type": type(obj).__name__}

out = {}
for modname in modules:
    try:
        mod = importlib.import_module(modname)
    except BaseException as exc:
        out[modname] = {"error": "{}: {}".format(type(exc).__name__, str(exc).splitlines()[0] if str(exc) else "")[:300]}
        continue
    names = getattr(mod, "__all__", None) or [n for n in vars(mod) if not n.startswith("_")]
    surface = {}
    for n in sorted(names):
        if n == "DESCRIPTOR" or not hasattr(mod, n):
            continue
        d = describe(n, getattr(mod, n), modname)
        if d is not None:
            surface[n] = d
    out[modname] = {"names": surface}
print(json.dumps(out, sort_keys=True))
"""

BOOTSTRAP = ("import os, runpy, sys\n"
             "roots = sys.argv[1].split(os.pathsep) if sys.argv[1] else []\n"
             "entry = sys.argv[2]\n"
             "sys.path[:0] = [os.path.dirname(os.path.abspath(entry))] + roots\n"
             "sys.argv = sys.argv[2:]\n"
             "runpy.run_path(entry, run_name='__main__')\n")


def import_roots(spec, side):
    """sys.path roots of one environment. An archive that wraps a wheel in one
    directory (`out_dir`) is unwrapped when only the inner directory holds a
    `.dist-info`; generated trees are used as given."""
    roots = []
    for raw in [p for p in (spec or "").split(os.pathsep) if p]:
        path = os.path.abspath(raw)
        if not os.path.isdir(path):
            raise Unsupported("input_missing", side, "{} root {} is missing".format(side, raw))
        for _ in range(3):
            entries = [e for e in os.listdir(path) if not e.startswith(".")]
            if any(e.endswith(".dist-info") for e in entries) or len(entries) != 1:
                break
            inner = os.path.join(path, entries[0])
            if not os.path.isdir(inner) or not any(e.endswith(".dist-info") for e in os.listdir(inner)):
                break
            path = inner
        roots.append(path)
    if not roots:
        raise Unsupported("input_missing", side, "{} environment has no roots".format(side))
    return roots


def interp_env(extra):
    env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "LC_ALL": "C", "TZ": "UTC",
           "PYTHONDONTWRITEBYTECODE": "1", "PYTHONHASHSEED": "0"}
    env.update(extra)
    return env


def introspect(python, roots, modules, extra_env, tmp):
    proc = run_tool([python, "-I", "-c", INTROSPECT, json.dumps(roots), json.dumps(modules)], "introspect",
                    cwd=tmp, env=interp_env(extra_env), timeout=300)
    if proc.returncode:
        raise Unsupported("introspection_failed", "sdk", "introspection crashed: " + scrub(tail(proc.stderr)))
    result = json.loads(text(proc.stdout))
    for desc in result.values():
        if isinstance(desc, dict) and "error" in desc:
            desc["error"] = scrub(desc["error"])
    return result


def diff_params(report, where, old, new):
    if old is None or new is None:
        return
    new_by_name = {p[0]: p for p in new}
    positional = [p for p in old if p[1] in ("POSITIONAL_ONLY", "POSITIONAL_OR_KEYWORD")]
    new_positional = [p for p in new if p[1] in ("POSITIONAL_ONLY", "POSITIONAL_OR_KEYWORD")]
    has_var_kw = any(p[1] == "VAR_KEYWORD" for p in new)
    for i, p in enumerate(positional):
        if i < len(new_positional) and new_positional[i][0] != p[0] and p[1] == "POSITIONAL_OR_KEYWORD":
            report.brk("parameter_renamed", "{}({})".format(where, p[0]), "positional parameter {} is now {}".format(p[0], new_positional[i][0]))
    for p in old:
        if p[1] in ("VAR_POSITIONAL", "VAR_KEYWORD"):
            continue
        n = new_by_name.get(p[0])
        if n is None:
            if not (has_var_kw and p[1] != "POSITIONAL_ONLY"):
                report.brk("parameter_removed", "{}({})".format(where, p[0]), "parameter removed")
            continue
        if p[1] == "POSITIONAL_OR_KEYWORD" and n[1] == "KEYWORD_ONLY":
            report.brk("parameter_kind_changed", "{}({})".format(where, p[0]), "positional parameter became keyword-only")
        if p[2] and not n[2]:
            report.brk("parameter_default_removed", "{}({})".format(where, p[0]), "parameter lost its default")
    old_names = {p[0] for p in old}
    for p in new:
        if p[0] not in old_names and not p[2] and p[1] not in ("VAR_POSITIONAL", "VAR_KEYWORD"):
            report.brk("parameter_added_required", "{}({})".format(where, p[0]), "new required parameter")


def diff_surface(report, where, old, new):
    if old["kind"] != new["kind"]:
        report.brk("kind_changed", where, "{} became {}".format(old["kind"], new["kind"]))
        return
    kind = old["kind"]
    if kind == "message":
        for f, (num, typ, label) in sorted(old["fields"].items()):
            if f not in new["fields"]:
                moved = [k for k, v in new["fields"].items() if v[0] == num]
                report.brk("field_removed", "{}.{}".format(where, f), "message field removed{}".format(
                    "; field {} now uses number {}".format(moved[0], num) if moved else ""))
                continue
            nnum, ntyp, nlabel = new["fields"][f]
            if nnum != num:
                report.brk("field_renumbered", "{}.{}".format(where, f), "field number {} became {}".format(num, nnum))
            if ntyp != typ:
                report.brk("field_type_changed", "{}.{}".format(where, f), "{} became {}".format(typ, ntyp))
            if nlabel != label:
                report.brk("field_cardinality_changed", "{}.{}".format(where, f), "{} became {}".format(label, nlabel))
        for name, sub in sorted(old["nested"].items()):
            if name not in new["nested"]:
                report.brk("symbol_removed", "{}.{}".format(where, name), "nested type removed")
            else:
                diff_surface(report, "{}.{}".format(where, name), sub, new["nested"][name])
    elif kind == "enum":
        for m, v in sorted(old["members"].items()):
            if m not in new["members"]:
                report.brk("enum_member_removed", "{}.{}".format(where, m), "enum member removed")
            elif new["members"][m] != v:
                report.brk("enum_value_changed", "{}.{}".format(where, m), "{} became {}".format(v, new["members"][m]))
    elif kind == "function":
        diff_params(report, where, old["params"], new["params"])
    elif kind == "class":
        diff_params(report, where, old["init"], new["init"])
        for m, ps in sorted(old["methods"].items()):
            if m not in new["methods"]:
                report.brk("method_removed", "{}.{}".format(where, m), "public method removed")
            else:
                diff_params(report, "{}.{}".format(where, m), ps, new["methods"][m])
        for f in sorted(old["fields"]):
            if f not in new["fields"]:
                report.brk("field_removed", "{}.{}".format(where, f), "dataclass field removed")
    elif kind == "value" and old.get("value") != new.get("value"):
        report.brk("constant_changed", where, "{} became {}".format(preview(old.get("value")), preview(new.get("value"))))


# Minimal PEP 440 ordering for declared requirement checks.
def version_key(v):
    m = re.match(r"^\s*v?(\d+(?:\.\d+)*)(?:[-_.]?(a|b|rc|alpha|beta|c|pre|preview|dev)[-_.]?(\d*))?(?:[-_.]?(dev)[-_.]?(\d*))?", v.lower())
    if not m:
        return None
    rel = [int(x) for x in m.group(1).split(".")]
    while len(rel) > 1 and rel[-1] == 0:
        rel.pop()
    tag = m.group(2)
    if tag == "dev" or m.group(4):
        phase = -2 if tag in (None, "dev") else -1
    elif tag:
        phase = -1
    else:
        phase = 0
    return (tuple(rel), phase, int(m.group(3) or 0) if tag and tag != "dev" else 0)


def satisfies(version, spec):
    vk = version_key(version)
    if vk is None:
        return True
    for clause in [c.strip() for c in spec.split(",") if c.strip()]:
        m = re.match(r"(~=|==|!=|<=|>=|<|>|===)\s*(\S+)", clause)
        if not m:
            return True
        op, target = m.groups()
        if target.endswith(".*"):
            prefix = [int(x) for x in target[:-2].split(".") if x.isdigit()]
            hit = list(vk[0][:len(prefix)]) + [0] * max(0, len(prefix) - len(vk[0])) == prefix
            if (op == "==" and not hit) or (op == "!=" and hit):
                return False
            continue
        tk = version_key(target)
        if tk is None:
            return True
        cmp = (vk > tk) - (vk < tk)
        ok = {"==": cmp == 0, "===": cmp == 0, "!=": cmp != 0, "<": cmp < 0, "<=": cmp <= 0, ">": cmp > 0,
              ">=": cmp >= 0, "~=": cmp >= 0 and vk[0][:max(1, len(tk[0]) - 1)] == tk[0][:max(1, len(tk[0]) - 1)]}[op]
        if not ok:
            return False
    return True


def distributions(roots):
    dists = {}
    for root in roots:
        for entry in sorted(os.listdir(root)):
            if not entry.endswith(".dist-info"):
                continue
            meta = os.path.join(root, entry, "METADATA")
            if not os.path.isfile(meta):
                continue
            name, version, reqs = None, None, []
            with open(meta, encoding="utf-8", errors="replace") as fh:
                for line in fh:
                    if not line.strip():
                        break
                    key, _, value = line.partition(":")
                    value = value.strip()
                    if key == "Name":
                        name = value
                    elif key == "Version":
                        version = value
                    elif key == "Requires-Dist" and "extra ==" not in value:
                        reqs.append(value.split(";")[0].strip())
            if name:
                dists[re.sub(r"[-_.]+", "-", name).lower()] = (name, version, reqs)
    return dists


def check_requirements(report, side, roots):
    dists = distributions(roots)
    report.count(side + "_distributions", len(dists))
    for key, (name, version, reqs) in sorted(dists.items()):
        for req in reqs:
            m = re.match(r"([A-Za-z0-9][A-Za-z0-9._-]*)\s*(?:\[[^\]]*\])?\s*\(?([^)]*)\)?", req)
            if not m:
                continue
            dep = re.sub(r"[-_.]+", "-", m.group(1)).lower()
            spec = m.group(2).strip()
            if dep in dists and spec and not satisfies(dists[dep][1], spec):
                report.warn("requirement_unsatisfied", "{} {}".format(side, name),
                            "{} {} declares {} {}, but the environment has {}".format(name, version, dists[dep][0], spec, dists[dep][1]))


def run_sdk(args, report):
    roots = {"previous": import_roots(args.previous, "previous"), "current": import_roots(args.current, "current")}
    modules = [m.strip() for m in (args.modules or "").split(",") if m.strip()]
    extra_env = {}
    for item in args.env or []:
        key, sep, value = item.partition("=")
        if not sep:
            raise SystemExit("compat sdk: --env expects KEY=VALUE")
        extra_env[key] = value
    python = args.interpreter_path or sys.executable
    for side in ("previous", "current"):
        check_requirements(report, side, roots[side])
    with tempfile.TemporaryDirectory(prefix="compat-sdk-") as tmp:
        if modules:
            surf = {side: introspect(python, roots[side], modules, extra_env, tmp) for side in ("previous", "current")}
            for mod in modules:
                old, new = surf["previous"][mod], surf["current"][mod]
                if "error" in old:
                    raise Unsupported("probe_invalid", mod, "module does not import in the previous environment: " + old["error"])
                if "error" in new:
                    report.brk("import_failed", mod, "module no longer imports: " + new["error"])
                    continue
                report.count("symbols", len(old["names"]))
                for name, desc in sorted(old["names"].items()):
                    where = "{}.{}".format(mod, name)
                    if name not in new["names"]:
                        report.brk("symbol_removed", where, "public name removed")
                    else:
                        diff_surface(report, where, desc, new["names"][name])
        if args.cases:
            if not args.client:
                raise Unsupported("probe_invalid", "cases", "cases need the old client (--client)")
            doc, cases = load_cases(args.cases, "sdk")
            entry_name = doc.get("entry", "client.py") if isinstance(doc, dict) else "client.py"
            src = args.client
            client_dir = os.path.join(tmp, "client")
            if os.path.isdir(src):
                shutil.copytree(src, client_dir)
                found = [os.path.join(d, f) for d, _, fs in os.walk(client_dir) for f in fs if f == entry_name]
                if len(found) != 1:
                    raise Unsupported("probe_invalid", "client", "client tree must hold exactly one {}".format(entry_name))
                entry = found[0]
            else:
                os.makedirs(client_dir)
                entry = os.path.join(client_dir, os.path.basename(src))
                shutil.copy(src, entry)
            boot = os.path.join(tmp, "bootstrap.py")
            with open(boot, "w") as fh:
                fh.write(BOOTSTRAP)
            timeout = float(doc.get("timeout_seconds", 60)) if isinstance(doc, dict) else 60
            for n, case in enumerate(cases):
                res = {}
                for side in ("previous", "current"):
                    work = os.path.join(tmp, "work-{}-{}".format(side, n))
                    os.makedirs(work)
                    argv = [python, "-I", boot, os.pathsep.join(roots[side]), entry] + [str(a) for a in case.get("argv") or []]
                    res[side] = run_argv(argv, case, work, timeout, dict(extra_env, PYTHONDONTWRITEBYTECODE="1", PYTHONHASHSEED="0"))
                compare_case(report, case, res["previous"], res["current"])


# --------------------------------------------------------------------------
# Kit: config
# --------------------------------------------------------------------------

FORMATS = ("json", "toml", "ini", "pgconf")
PG_LINE = re.compile(r"""^\s*([A-Za-z_][A-Za-z0-9_.$-]*)\s*=?\s*('(?:[^']|'')*'|[^#\s]*)\s*(?:#.*)?$""")


def parse_config(path, fmt):
    label = os.path.basename(path)
    try:
        with open(path, "rb") as fh:
            raw = fh.read().decode("utf-8")
    except (OSError, UnicodeDecodeError) as exc:
        raise Unsupported("unsupported_format", label, "cannot read config: {}".format(exc))
    if fmt == "json":
        try:
            return json.loads(raw)
        except ValueError as exc:
            raise Unsupported("unsupported_format", label, "not JSON: {}".format(exc))
    if fmt == "toml":
        try:
            import tomllib
        except ImportError:
            raise Unsupported("unsupported_format", label, "TOML needs Python >= 3.11 (tomllib)")
        try:
            return tomllib.loads(raw)
        except tomllib.TOMLDecodeError as exc:
            raise Unsupported("unsupported_format", label, "not TOML: {}".format(exc))
    if fmt == "ini":
        import configparser
        parser = configparser.ConfigParser(interpolation=None)
        try:
            parser.read_string(raw, label)
        except configparser.Error as exc:
            raise Unsupported("unsupported_format", label, "not INI: {}".format(str(exc).splitlines()[0]))
        return {s: dict(parser.items(s)) for s in parser.sections()}
    out = {}
    for n, line in enumerate(raw.splitlines(), 1):
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        m = PG_LINE.match(line)
        if not m:
            raise Unsupported("unsupported_format", "{} line {}".format(label, n), "not a postgresql.conf line")
        key, value = m.group(1).lower(), m.group(2)
        if key in ("include", "include_if_exists", "include_dir"):
            raise Unsupported("unsupported_directive", "{} line {}".format(label, n),
                              "{} directives are not followed; inline the included settings".format(key))
        if value.startswith("'"):
            value = value[1:-1].replace("''", "'")
        out[key] = value
    return out


def config_files(path, fmt):
    if not path:
        return []
    if os.path.isfile(path):
        return [path]
    ext = {"json": (".json",), "toml": (".toml",), "ini": (".ini", ".cfg"), "pgconf": (".conf",)}[fmt]
    return sorted(os.path.join(d, f) for d, _, fs in os.walk(path) for f in fs if f.endswith(ext))


def schema_props(doc, schema):
    schema = doc.resolve(schema)
    if not isinstance(schema, dict):
        return {}, True, []
    if "allOf" in schema:
        schema = compat.merge_all_of(doc, schema)
    return schema.get("properties") or {}, schema.get("additionalProperties", True), schema.get("required") or []


def diff_keys(report, mode, prev, pnode, cur, cnode, path=""):
    pprops, _, preq = schema_props(prev, pnode)
    cprops, cextra, creq = schema_props(cur, cnode)
    for key in sorted(cprops):
        if key in creq and key not in preq:
            report.brk("key_required", (path + "." + key).lstrip("."), "current release requires a key older configs may omit")
    for key in sorted(pprops):
        where = (path + "." + key).lstrip(".")
        if key not in cprops:
            if cextra is False:
                report.brk("key_removed", where, "key is rejected by the current release")
            else:
                report.warn("key_ignored", where, "key is no longer declared; the current release ignores it")
            continue
        csub = cur.resolve(cprops[key])
        if isinstance(csub, dict) and csub.get("deprecated") and not (prev.resolve(pprops[key]) or {}).get("deprecated"):
            report.warn("key_deprecated", where, "key is deprecated in the current release")
        if schema_props(prev, pprops[key])[0] or schema_props(cur, cprops[key])[0]:
            diff_keys(report, mode, prev, pprops[key], cur, cprops[key], where)
        elif mode == "full":
            compat.check_flow(report, "value", where, prev, pprops[key], cur, cprops[key])


def clean_message(msg, paths):
    for p, tag in paths:
        msg = msg.replace(p, tag)
    msg = re.sub(r"^\d{4}-\d\d-\d\d [\d:.]+ \w+ \[\d+\] ", "", msg)
    return msg


def run_check(cmd, path, tmp, tag):
    work = tempfile.mkdtemp(prefix=tag + "-", dir=tmp)
    # {config}: the config under test. {tools}: compat_in/tools of the test
    # (check scripts routed with `tools`). {root}: the test's working directory.
    root = os.getcwd()
    argv = ["sh", "-c", cmd.replace("{config}", shlex.quote(path))
            .replace("{tools}", shlex.quote(os.path.join(root, "compat_in", "tools")))
            .replace("{root}", shlex.quote(root))]
    proc = run_tool(argv, tag, cwd=work, env=dict(os.environ, LC_ALL="C", TZ="UTC"), timeout=300)
    lines = [clean_message(l.strip(), [(os.path.dirname(path), "<dir>"), (work, "<work>")])
             for l in text(proc.stderr).splitlines() + text(proc.stdout).splitlines() if l.strip()]
    errs = [l for l in lines if re.search(r"\b(ERROR|FATAL|error|Error)\b|unrecognized|invalid", l)] or lines
    return proc.returncode, scrub("; ".join(errs[:2]))[:300]


def run_config(args, report):
    fmt = args.format
    prev = compat.SchemaDoc(compat.load_json(args.previous, "config", "previous"), "previous")
    cur = compat.SchemaDoc(compat.load_json(args.current, "config", "current"), "current")
    proot = prev.lookup("#" + args.pointer) if args.pointer else prev.root
    croot = cur.lookup("#" + args.pointer) if args.pointer else cur.root
    prev.audit(proot, "previous")
    cur.audit(croot, "current")
    if args.static != "none":
        diff_keys(report, args.static, prev, proot, cur, croot)
    with tempfile.TemporaryDirectory(prefix="compat-config-") as tmp:
        deployed = {}
        for path in config_files(args.configs, fmt):
            name = os.path.basename(path)
            value = parse_config(path, fmt)
            deployed[name] = value
            report.count("configs")
            errs = compat.validate(prev, proot, value)
            if errs:
                kind, ipath, msg = errs[0]
                raise Unsupported("probe_invalid", "{} {}".format(name, ipath), "deployed config is invalid for the previous release: " + msg)
            for kind, ipath, msg in compat.validate(cur, croot, value):
                report.brk("recorded." + kind, "{} {}".format(name, ipath), "deployed config is rejected by the current schema: " + msg)
            if args.previous_check_cmd:
                code, msg = run_check(args.previous_check_cmd, os.path.abspath(path), tmp, "previous")
                if code:
                    raise Unsupported("probe_invalid", name, "the previous release rejects this config: " + msg)
            if args.check_cmd:
                code, msg = run_check(args.check_cmd, os.path.abspath(path), tmp, "current")
                if code:
                    report.brk("runtime_rejected", name, "the current release refuses to start with this config: " + msg)
        for path in config_files(args.migrated, fmt):
            name = os.path.basename(path)
            value = parse_config(path, fmt)
            report.count("migrated")
            for kind, ipath, msg in compat.validate(cur, croot, value):
                report.brk("migrated." + kind, "{} {}".format(name, ipath), "migrated config is invalid for the current release: " + msg)
            if args.check_cmd:
                code, msg = run_check(args.check_cmd, os.path.abspath(path), tmp, "current")
                if code:
                    report.brk("migrated.runtime_rejected", name, "the current release rejects the migrated config: " + msg)
            old = deployed.get(name)
            if old is None:
                report.warn("migrated.unmatched", name, "no deployed config with this name; settings are not compared")
                continue
            cprops = schema_props(cur, croot)[0]
            for key in sorted(old):
                if key in cprops and key not in value:
                    report.brk("migrated.setting_dropped", "{} {}".format(name, key), "a setting the current release still accepts was dropped")
                elif key in cprops and value.get(key) != old[key]:
                    report.warn("migrated.setting_changed", "{} {}".format(name, key), "{} became {}".format(preview(old[key]), preview(value[key])))


# --------------------------------------------------------------------------
# Entry point
# --------------------------------------------------------------------------

RUNNERS = {"migration": run_migration, "abi": run_abi, "sdk": run_sdk, "config": run_config}


def build_parser():
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("kit", choices=sorted(RUNNERS))
    p.add_argument("--previous", required=True, help="previous release input")
    p.add_argument("--current", required=True, help="current release input")
    p.add_argument("--expect", action="append", default=[], metavar="CODE[@WHERE]")
    p.add_argument("--accept", action="append", default=[], metavar="CODE[@WHERE]")
    p.add_argument("--report", help="write the JSON report here")
    # migration
    p.add_argument("--seed", help="migration: SQL file or directory loaded after --seed-after")
    p.add_argument("--seed-after", help="migration: previous migration after which the seed loads (default: last)")
    p.add_argument("--probes", help="migration: recorded old-client queries")
    p.add_argument("--service", help="migration: Anneal service name whose PG* exports to use")
    p.add_argument("--schemas", help="migration: comma-separated schemas to compare (default public)")
    p.add_argument("--ignore", help="migration: comma-separated object globs to ignore")
    p.add_argument("--no-fresh", action="store_true", help="migration: skip the fresh-install drift check")
    # abi
    p.add_argument("--previous-headers", help="abi: include root of the previous release")
    p.add_argument("--current-headers", help="abi: include root of the current release")
    p.add_argument("--client", help="abi: old client C sources; sdk: old client program or directory")
    p.add_argument("--spec", help="abi: spec JSON (headers, types, constants, cases)")
    # sdk
    p.add_argument("--modules", help="sdk: comma-separated modules whose public API is compared")
    p.add_argument("--cases", help="sdk: recorded client invocations")
    p.add_argument("--env", action="append", help="sdk: KEY=VALUE for every interpreter run")
    p.add_argument("--interpreter-path", help="sdk: Python interpreter (default: this one)")
    # config
    p.add_argument("--format", choices=FORMATS, default="json", help="config: file format")
    p.add_argument("--configs", help="config: deployed configs (file or directory)")
    p.add_argument("--migrated", help="config: configs rewritten for the current release")
    p.add_argument("--static", choices=("full", "keys", "none"), default="full", help="config: schema diff depth")
    p.add_argument("--pointer", help="config: JSON pointer of the config schema in both documents")
    p.add_argument("--check-cmd", help="config: shell command run with the current release; {config} is the file")
    p.add_argument("--previous-check-cmd", help="config: same, with the previous release")
    return p


# Inputs that are one file. A routed target may arrive as a directory that
# holds it (a filegroup keeps its package-relative path); unwrap that.
SINGLE_FILE = {"abi": ("previous", "current", "spec"), "config": ("previous", "current"),
               "sdk": ("cases",), "migration": ("probes",)}


def one_file(path, label):
    if not path or not os.path.isdir(path):
        return path
    files = sorted(os.path.join(d, f) for d, _, fs in os.walk(path) for f in fs if not f.startswith("."))
    if len(files) != 1:
        raise Unsupported("input_ambiguous", label, "{} must be one file; its directory holds {}".format(label, len(files)))
    return files[0]


def main(argv=None, out=None):
    args = build_parser().parse_args(argv)
    report = Report(args.kit)
    try:
        for attr in SINGLE_FILE.get(args.kit, ()):
            setattr(args, attr, one_file(getattr(args, attr), attr))
        RUNNERS[args.kit](args, report)
    except Unsupported as exc:
        report.unsupported(exc.code, exc.where, exc.message)
    except RecursionError:
        report.unsupported("schema_too_deep", "", "input nests too deeply for the supported subset")
    return compat.finish(report, args.expect, args.accept, args.report, out)


if __name__ == "__main__":
    sys.exit(main())
