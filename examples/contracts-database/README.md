# PostgreSQL migration → bindings → application

```sh
nix develop .#services --command anneal --workspace-root examples/contracts-database verify --full
nix develop .#services --command anneal --workspace-root examples/contracts-database setup  # native copies
```

- `db/migrations/` — ordered migrations; add each new file to `MIGRATIONS` in `BUILD.anneal`.
- `db/queries.sql` — named queries (`-- name: ...`); each is PREPAREd against the migrated schema.
- `//:bindings` — cached, sealed generator (`tools/gen_bindings.py`, `postgres --single`) that
  writes `generated/bindings.py`. A query that no longer matches the schema fails here.
- `//:db_fresh` / `//:db_upgrade` — new database vs. legacy 0001 data upgraded in place.
- `//:app_fresh`, `//:app_upgrade` — the application (`app/billing.py`) against each database.
- `//:upgrade_contract` — upgraded schema equals the generated one and legacy rows survive.

Evidence and limitations: [docs/benchmarks/contracts-database.md](../../docs/benchmarks/contracts-database.md).
