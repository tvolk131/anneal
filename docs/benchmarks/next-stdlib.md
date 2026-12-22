# Standard contracts library: scenario and glue measurements

These are the results for the three running examples in
`examples/standard-contracts/`, which use the vendored library from
`stdlib/contracts/` (guide: [../standard-contracts.md](../standard-contracts.md)).

- **Date:** 2026-12-16, macOS arm64.
- **Binary:** integrated `target/debug/anneal`. Toolchains came from
  `nix develop .#services`.
- **Isolation:** each example ran in a scratch copy with an empty
  `ANNEAL_STORE_DIR`.
- **Steps and checks:** `scripts/next-stdlib/run.py` defines the steps. For
  every step it checks named actions as **ran** (executed), **hit** (cache
  hit), **fail** or **blocked**, and checks the report's `ok`. All 17 steps
  met their expectations.

Rows: [next-stdlib.jsonl](next-stdlib.jsonl).

The runner wrote all 17 records in one invocation. Timing includes cold
fetches and concurrent work on this host. Use the action results to check
which consumers ran and which were reused.

## Scenarios

| Example | Step | Edit | Wall (s) | Executed | Hits | Result |
| --- | --- | --- | ---: | ---: | ---: | --- |
| openapi-npm | cold | (none) | 22.89 | 43 | 0 | ok |
| | warm | (none) | 0.33 | 0 | 43 | ok |
| | cutoff | handler body rewritten; `API_VERSION` bumped (dropped from the contract) | 0.33 | 2 | 41 | ok: spec and backend unit test reran; `//api:ts`, compat, web, admin, pyclient hit |
| | break | response field `total_cents` → `amount_cents` | 8.52 | 7 | 36 | fails `//web:typecheck`, `//pyclient:contract_test`, `//api:compat`; `//admin:typecheck` reran and passed |
| | recovery | rename reverted; optional `currency` added | 8.30 | 7 | 36 | ok: additive change passes the compat gate |
| rust-ts | cold | (none) | 14.69 | 45 | 0 | ok |
| | warm | (none) | 0.19 | 0 | 45 | ok |
| | cutoff | `TaskBoard` internals edited | 6.87 | 7 | 38 | ok: cargo build/tests and `//core:ts` reran; both TS consumers hit |
| | break | `Task.due_date` → `deadline` | 7.63 | 9 | 36 | fails `//web:typecheck` (`Property 'dueDate' does not exist`); `//desktop:typecheck` passed |
| | recovery | web updated to `deadline` | 1.51 | 1 | 44 | ok: only `//web:typecheck` ran |
| postgres | cold | (none) | 5.40 | 11 | 0 | ok |
| | warm | (none) | 2.69 | 2 | 9 | ok: only the two service-backed tests ran (never cached) |
| | cutoff | comment and whitespace edit in a migration | 3.70 | 3 | 8 | ok: `//db:schema` reran, bytes unchanged; bindings, unit test, typecheck hit |
| | break | new migration renames `invoices.amount_cents` | 1.20 | 1 | 4 | fails `//db:schema`: `ERROR: column i.amount_cents does not exist`; 6 dependents blocked |
| | recovery | queries read `total_cents AS amount_cents` | 4.26 | 7 | 4 | ok |
| | break-enum | new migration adds `invoice_status` value `refunded` | 3.54 | 7 | 4 | fails `//billing:unit` (labels miss a status) and `//dashboard:typecheck` (TS2366, switch not exhaustive); live DB tests passed |
| | recovery-enum | both consumers handle `refunded` | 2.75 | 4 | 7 | ok |

**Notes:**

- **Per-run fixed cost:** each run also includes the vendored library's
  self-test (`//third_party/anneal_contracts:vendored`, 19 cases), which is
  a cache hit after the first run.

## Hand-written glue

Output of `scripts/next-stdlib/glue.py`:

- **What counts:** non-blank, non-comment lines of BUILD/.bzl files and
  bespoke generator or orchestration scripts.
- **Not counted:** application code, consumer assertions, and
  one-string-per-line source lists (on either side). That rule also skips a
  few string-literal lines inside `gen_bindings.py`, so the original's count
  is slightly low.

| Pattern | Original example glue | With the library | Notes |
| --- | ---: | ---: | --- |
| PostgreSQL → typed bindings + fresh/upgrade databases | 234 (`contracts-database`: BUILD 54, `tools/gen_bindings.py` 160, `db/migrate.sh` 20) | 46 | Running. Also emits TypeScript bindings and adds a second consumer. |
| OpenAPI → npm TypeScript consumers | 58 (`contracts-openapi` BUILD files) | 36 | Running. Adds a compatibility gate and two more consumers; the original's npm `package.json` scripts are not counted. |
| Rust (ts-rs) → TypeScript consumers | 35 (`contracts-tauri` `macros.bzl` + BUILD) | 21 | Running. Two consumers. |
| Helm → deployment contract | 68 (`checks/summarize.py`) | 0 (`k8s_contract`) | Loader- and unit-tested only. |
| Rust cdylib → Python extension | 81 (`stage_extension.py`) | 0 (`python_extension`) | Loader- and unit-tested only. |
| Protobuf → generated code | 15 (`protobuf.bzl`) | 0 (`protoc`) | Loader-tested only. |

The library itself is 1,040 code lines. It is written once and vendored;
adopters do not write or maintain it.

Per-consumer cost is what grows as a codebase grows. One more TypeScript
consumer of an existing producer is 7 BUILD lines in the consumer's package
(`ts_typecheck` with its own `inputs`), with no edit to the producer. One
more Python consumer of the PostgreSQL bindings is 6 lines.

## Reproduce

```sh
python3 -B -m unittest scripts/next-stdlib/test_stdlib.py scripts/next-stdlib/test_loader.py
nix develop .#services --command python3 -B scripts/next-stdlib/run.py   # rewrites next-stdlib.jsonl
python3 -B scripts/next-stdlib/glue.py
```
