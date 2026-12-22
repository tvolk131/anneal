#!/bin/sh
# Apply migration files in the order given to $PGHOST/$PGDATABASE, once each.
# Usage: sh pg_migrate.sh MIGRATION.sql...
# Each file runs in one transaction and is recorded in schema_migrations by
# file name, so rerunning skips files already applied.
set -eu
psql -X -q -v ON_ERROR_STOP=1 -c "CREATE TABLE IF NOT EXISTS schema_migrations (version text PRIMARY KEY)"
for f in "$@"; do
    version="$(basename "$f" .sql)"
    case "$version" in
        *[!A-Za-z0-9_.-]*) echo "pg_migrate: unsupported migration file name $f" >&2; exit 2 ;;
    esac
    if [ "$(psql -XAt -v ON_ERROR_STOP=1 -c "SELECT count(*) FROM schema_migrations WHERE version = '$version'")" = 1 ]; then
        continue
    fi
    psql -X -q -v ON_ERROR_STOP=1 --single-transaction \
        -f "$f" -c "INSERT INTO schema_migrations VALUES ('$version')"
    echo "migrated $version"
done
