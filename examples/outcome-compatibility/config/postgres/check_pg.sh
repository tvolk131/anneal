#!/bin/sh
# Ask the real PostgreSQL server whether it starts with a config file:
# initdb a scratch cluster, then `postgres -C` loads and validates the whole
# file and prints one setting without serving. Unknown or invalid settings
# exit 1 with FATAL "configuration file ... contains errors".
set -eu
conf=$1
initdb -D cluster -A trust --no-sync -U compat -E UTF8 --locale=C >initdb.log 2>&1 || {
    echo "ERROR: initdb failed: $(tail -n 1 initdb.log)" >&2
    exit 3
}
exec postgres -D cluster -C server_version -c config_file="$conf"
