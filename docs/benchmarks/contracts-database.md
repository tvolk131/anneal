# PostgreSQL migration → generated bindings → application contract

Live evidence: [contracts-database.jsonl](contracts-database.jsonl) (sanitized:
repo, home, sandbox and service-socket paths replaced). Example:
[examples/contracts-database](../../examples/contracts-database). Runner:
[scripts/contracts-database/run.py](../../scripts/contracts-database/run.py).

## Chain

| Step | Target | Mechanism | Cache |
|---|---|---|---|
| Migrations `db/migrations/000N_*.sql` | inputs | ordered list in `BUILD.anneal` | — |
| Bindings `generated/bindings.py` | `genrule //:bindings` | sealed `initdb` + `postgres --single` (no socket, no network) applies every migration, `PREPARE`s every named query in `db/queries.sql`, reads column/enum/parameter/result types from the catalog | cached, `deterministic = True` |
| Fresh database | `service //:db_fresh` | pinned PostgreSQL 16.14 preset, `db/migrate.sh` | per test, private |
| Upgraded database | `service //:db_upgrade` | migration 0001 → `db/legacy_data.sql` → remaining migrations (backfill `paid` → `status`) | per test, private |
| Consumer | `command_test //:app_fresh`, `//:app_upgrade` | `app/billing.py` uses the bindings against live Postgres; also compares live `pg_prepared_statements.result_types` with the generated types | uncached (services) |
| Upgrade contract | `command_test //:upgrade_contract` | upgraded schema == schema the bindings were generated from; legacy rows kept and backfilled; every migration recorded once | uncached (services) |

Native tools get the generated file with `anneal setup` (`[[materialize]]`
on `//:app_fresh`; `generated/` is ignored).

## Results (macOS arm64, `target/field/after/anneal`, 2026-12-16)

Every scenario matched its expected verdicts, and native runs (`anneal setup`,
host-managed `initdb`/`pg_ctl` clusters on private Unix sockets with the same
pinned binaries, `python3 -m unittest`) agreed with Anneal on every target.

| Scenario | Edit | `bindings` | `app_fresh` | `app_upgrade` | `upgrade_contract` | Anneal wall | Native wall |
|---|---|---|---|---|---|---|---|
| cold | fresh copy | ok (built) | ok | ok | ok | 4.53 s | 4.66 s |
| warm | none | ok (**local hit**) | ok | ok | ok | 3.58 s | 3.70 s |
| breaking_query | 0003 renames `total_cents`, queries unchanged | **fail**: `column i.total_cents does not exist` at PREPARE | blocked | blocked | blocked | 1.15 s | 1.26 s |
| breaking_consumer | queries follow the rename, app code does not | ok (rebuilt) | **fail** | **fail**: `'OpenInvoicesRow' object has no attribute 'total_cents'` | **fail** | 3.23 s | 5.12 s |
| recovery | revert 0003 + queries | ok (**local hit**) | ok | ok | ok | 4.29 s | 5.69 s |
| compatible | 0003 adds nullable `invoices.memo` | ok (rebuilt, schema changed) | ok | ok | ok | 8.23 s | 5.04 s |

The breaking change is rejected twice and at the right layer: a query that no
longer matches the schema fails generation (dependants blocked, nothing runs
against stale bindings); once the queries are updated, the application's
consumer test rejects code still reading the old field. Recovery reuses the
cold bindings from cache because the inputs are byte-identical again.

## Limitations

- One machine, one run per scenario; wall times are single samples of
  `anneal verify --full --json` (Nix shell start-up excluded, since the runner
  itself runs inside the services shell) with no variance measured, on a
  shared machine running other tracks. The 8.23 s compatible run includes a
  generator rebuild.
- In `breaking_consumer`, `app_fresh` fails in the test's own fixture `INSERT`
  (it names `total_cents`) before reaching app code; `app_upgrade` is the
  clean consumer-code rejection. `upgrade_contract` fails because its
  backfill assertion names the old column.
- Service-backed tests are always uncached by design, so warm runs still
  start two Postgres clusters per test (~1 s each).
- Migrations are local, hand-written fixtures; no pinned upstream migration
  set was vendored (not feasible to review in this time box, and the track
  forbids external fetches at run time).
- Bindings are Python dataclasses plus runtime type checks; there is no static
  type checker (mypy/pyright) in the pinned toolchain manifest, so field
  errors surface when the consumer test executes them.
- Down-migrations, concurrent writers and lock duration of `ALTER TABLE` on
  large tables are not exercised.
- `scratch_peak_bytes` (60 KB) covers the copied workspace only; the Anneal
  store lives under the per-workspace `.anneal/` inside it and was deleted
  with it.
- Linux was not run.

## Reproduce

```sh
python3 -m unittest scripts/contracts-database/test_run.py      # offline, no Postgres
nix develop .#services --command python3 scripts/contracts-database/run.py \
    --anneal target/debug/anneal                          # live, opt-in
```

The runner works on a copy under `target/contracts/database/run`, never edits
the example or Git, and deletes the copy unless `--keep` is passed.
