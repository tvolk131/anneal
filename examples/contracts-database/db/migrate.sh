#!/bin/sh
# Apply migrations in order against $PGHOST/$PGDATABASE, recording each one.
# Usage: sh db/migrate.sh [--from N] [--to N]   (inclusive numeric bounds)
set -eu
from=0; to=9999
while [ $# -gt 0 ]; do
    case "$1" in
        --from) from="$2"; shift 2 ;;
        --to) to="$2"; shift 2 ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done
dir="$(dirname "$0")/migrations"
psql -X -q -v ON_ERROR_STOP=1 -c "CREATE TABLE IF NOT EXISTS schema_migrations (version text PRIMARY KEY)"
for f in "$dir"/*.sql; do
    base="$(basename "$f" .sql)"
    n="$(echo "$base" | sed 's/_.*//' | sed 's/^0*//')"
    [ -n "$n" ] || n=0
    [ "$n" -ge "$from" ] && [ "$n" -le "$to" ] || continue
    if [ "$(psql -XAt -c "SELECT count(*) FROM schema_migrations WHERE version = '$base'")" = 1 ]; then
        continue
    fi
    psql -X -q -v ON_ERROR_STOP=1 --single-transaction \
        -f "$f" -c "INSERT INTO schema_migrations VALUES ('$base')"
    echo "migrated $base"
done
