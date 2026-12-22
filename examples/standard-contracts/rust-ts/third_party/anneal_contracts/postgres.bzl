"""PostgreSQL contracts: migrations -> schema contract -> typed bindings, plus test databases.

    load("//third_party/anneal_contracts:postgres.bzl", "pg_schema", "pg_bindings")

    pg_schema(name = "schema", migrations = MIGRATIONS, queries = "queries.sql")
    pg_bindings(name = "py", schema = "//db:schema", lang = "python")
    pg_bindings(name = "ts", schema = "//db:schema", lang = "typescript")

`pg_schema` applies every migration to a throwaway cluster with
`postgres --single` (no socket, no network), PREPAREs every named query and
writes the catalog as canonical JSON. A comment-only or formatting edit to a
migration yields identical JSON, so bindings and their consumers stay cached.
A migration that fails, or a query that no longer matches the schema, fails
the producer with PostgreSQL's own error.

Requires the `postgres` toolchain (`nix develop .#services` in this repository).
"""

load(":core.bzl", "check", "generator", "quote", "shell", "tool", "tool_path")

_EXT = {"python": ".py", "typescript": ".ts"}

def pg_schema(name, migrations, queries = None, out = None, deterministic = True):
    """Producer: `<name>.json` describing tables, enums and named queries.

    `migrations` are applied in list order (BUILD files have no glob). Name
    queries in `queries` with `-- name: snake_case` lines, sqlc style.
    """
    check(migrations, "{}: migrations must not be empty".format(name))
    out = out or name + ".json"
    srcs = list(migrations)
    args = ["python3 -I", tool_path("pg_contract"), "extract", "--out", quote(out)]
    if queries:
        srcs.append(queries)
        args += ["--queries", quote(queries)]
    generator(
        name = name,
        srcs = srcs,
        tools = ["pg_contract"],
        toolchains = ["postgres", "python"],
        outs = [out],
        cmd = shell(" ".join(args + [quote(m) for m in migrations])),
        deterministic = deterministic,
    )

def pg_bindings(name, schema, lang, out = None, deterministic = True):
    """Producer: typed bindings (`python` dataclasses or `typescript` types) from a `pg_schema`."""
    check(lang in _EXT, "{}: lang must be one of {}".format(name, sorted(_EXT.keys())))
    out = out or name + _EXT[lang]
    generator(
        name = name,
        deps = {schema: "_schema.json"},
        tools = ["pg_contract"],
        toolchains = ["python"],
        outs = [out],
        cmd = shell("python3 -I {} render --lang {} _schema.json {}".format(tool_path("pg_contract"), lang, quote(out))),
        deterministic = deterministic,
    )

def pg_database(name, migrations, seed = None, seed_after = None):
    """A private PostgreSQL service with migrations applied (and recorded in `schema_migrations`).

    With `seed` and `seed_after = N`, the first N migrations run, then the
    seed SQL, then the rest: an upgrade test of production-shaped data.
    Without `seed_after`, the seed runs after every migration.
    """
    check(migrations, "{}: migrations must not be empty".format(name))
    migrate = "sh " + tool_path("pg_migrate")
    if seed and seed_after != None:
        check(seed_after >= 0 and seed_after <= len(migrations), "{}: seed_after out of range".format(name))
        steps = [
            migrate + " " + " ".join([quote(m) for m in migrations[:seed_after]]) if seed_after else None,
            "psql -X -q -v ON_ERROR_STOP=1 -f " + quote(seed),
            migrate + " " + " ".join([quote(m) for m in migrations[seed_after:]]) if seed_after < len(migrations) else None,
        ]
    else:
        steps = [migrate + " " + " ".join([quote(m) for m in migrations])]
        if seed:
            steps.append("psql -X -q -v ON_ERROR_STOP=1 -f " + quote(seed))
    service(
        name = name,
        preset = "postgres",
        srcs = list(migrations) + ([seed] if seed else []),
        deps = {tool("pg_migrate"): tool_path("pg_migrate")},
        toolchains = ["postgres"],
        init_cmd = shell(*steps),
    )

def _slug(service_label):
    target = service_label.split(":")[-1] if ":" in service_label else service_label.split("/")[-1]
    out = ""
    for i in range(len(target)):
        c = target[i]
        out += c.upper() if c.isalnum() else "_"
    if not out or out[0].isdigit():
        out = "_" + out
    return out

def pg_env(service_label):
    """Shell exporting PGHOST/PGPORT/PGUSER/PGDATABASE for a `pg_database` in a test.

    `py_unittest(..., services = [db], prelude = pg_env(db))`
    """
    slug = _slug(service_label)
    return "\n".join([
        'export PGHOST="$ANNEAL_SERVICE_{s}_PGHOST" PGPORT="$ANNEAL_SERVICE_{s}_PGPORT"'.format(s = slug),
        'export PGUSER="$ANNEAL_SERVICE_{s}_PGUSER" PGDATABASE="$ANNEAL_SERVICE_{s}_PGDATABASE"'.format(s = slug),
    ])
