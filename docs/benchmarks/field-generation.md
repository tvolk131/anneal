# Cross-language generated contracts in the field

Three new workspaces follow a contract from its schema, through a generated
client, to the consumer that uses it. Each step uses a different language
or toolchain:

| Workspace | Schema | Generator → client | Consumer and semantic tests |
| --- | --- | --- | --- |
| `examples/field-orders` | Python dataclasses + enum → `orders.json` | Node → JS decoders with nested lists, enums, unknown-field rejection | Node: order totals, shipping gate, 4 `node:test` cases |
| `examples/field-telemetry` | Python dataclass → `readings.json` | Node → Rust structs + strict record parser | Rust `cargo_workspace`: healthy-sensor mean, 4 unit tests |
| `examples/field-ledger` | Node module → `ledger.json` | Python → typed `ledger_client` package | Python `unittest`: signed balances, 4 cases |

The workspaces commit no generated files. Each one declares the consumer test
as `[[verify.required]]` when the schema changes, and has a
`[[materialize]]` entry so that `anneal setup` writes the generated client
into a Git-ignored path for editors.

## Method

`scripts/field-generation/run.py` copies each example into a disposable Git
checkout in a unique temporary directory under `target/field/generation`, with a cold
`ANNEAL_STORE_DIR=local` store. It runs the real CLI
(`target/field/before/anneal`) with the pinned toolchains from the Nix
development shell. No network, Docker or release build is involved. Each
example then goes through five phases:

1. **clean**: `verify --full`, followed by `setup` and `setup --check`.
2. **cutoff**: an edit to a schema comment or docstring that leaves the
   contract bytes unchanged. The schema generator must run again, the client
   generator must be a cache hit, and the materialized client must stay
   fresh with the same SHA-256.
3. **positive**: a compatible optional field is added. The client generator
   must run again and the consumer tests must still pass. `setup --check`
   must report `STALE` (drift), and `setup` must then write a client that
   contains the new field.
4. **breaking**: an incompatible edit (a renamed field, or a retyped
   field). Verification must fail, and every failing action must belong to
   the consumer target. The schema and client generators must still
   succeed.
5. **recovery**: the committed schema is restored, plus a trailing newline
   so that the affected graph runs again. Verification passes, and `setup`
   restores the exact bytes the clean client had.

`check_phase` in the runner encodes these assertions. The run aborts on the
first violation. `--replay` checks the recorded JSONL again without running
Anneal.

## Results (Darwin arm64, Node 22.22, Python 3.13, rustc 1.95)

Raw evidence is in [`field-generation.jsonl`](field-generation.jsonl).
Absolute paths and diagnostics are not recorded.

| Example | Phase | Exit | Wall ms | Executed / hits | Consumer cases | `setup --check` before | setup / check after | Client sha | Failure codes |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| field-orders | clean | 0 | 1906 | 7 / 0 | 4/4 | 1 | 0 / 0 | 7d9ba26eb3 | - |
| field-orders | cutoff | 0 | 755 | 3 / 4 | 4/4 | 0 | - / - | 7d9ba26eb3 | - |
| field-orders | positive | 0 | 1162 | 4 / 3 | 4/4 | 1 | 0 / 0 | f3789b9dba | - |
| field-orders | breaking | 1 | 1099 | 4 / 3 | 1/4 | 1 | - / - | f3789b9dba† | test_failed |
| field-orders | recovery | 0 | 873 | 3 / 4 | 4/4 | 1 | 0 / 0 | 7d9ba26eb3 | - |
| field-telemetry | clean | 0 | 2796 | 9 / 0 | 4/4 | 1 | 0 / 0 | abb9a84d6d | - |
| field-telemetry | cutoff | 0 | 531 | 2 / 7 | 4/4 | 0 | - / - | abb9a84d6d | - |
| field-telemetry | positive | 0 | 2052 | 7 / 2 | 4/4 | 1 | 0 / 0 | 15f80edd9e | - |
| field-telemetry | breaking | 1 | 1579 | 6 / 2 | not run | 1 | - / - | 15f80edd9e† | action_failed, dependency_failed |
| field-telemetry | recovery | 0 | 388 | 2 / 7 | 4/4 | 1 | 0 / 0 | abb9a84d6d | - |
| field-ledger | clean | 0 | 1643 | 8 / 0 | 4/4 | 1 | 0 / 0 | 93c173ddda | - |
| field-ledger | cutoff | 0 | 638 | 2 / 6 | 4/4 | 0 | - / - | 93c173ddda | - |
| field-ledger | positive | 0 | 953 | 5 / 3 | 4/4 | 1 | 0 / 0 | c50f5a85bf | - |
| field-ledger | breaking | 1 | 931 | 5 / 3 | 1/4 | 1 | - / - | c50f5a85bf† | test_failed |
| field-ledger | recovery | 0 | 704 | 2 / 6 | 4/4 | 1 | 0 / 0 | 93c173ddda | - |

† During the breaking phase, `setup` is deliberately not run. The client on
disk is still the positive-phase copy, and `setup --check` reports it as
stale.

In the clean phase, `setup --check` returns 1 before the first `setup`
because no client has been materialized yet.

### What the evidence shows

- **Unchanged-byte cutoff.** The only actions that run during the cutoff
  phase are the schema's own steps and, where applicable, the tests:
  - orders: Python check and generate, plus the Node test, which always runs.
  - telemetry: Python check and generate only. The Rust build, check, test
    compile and test run are all cache hits.
  - ledger: the Node contract build, plus the Python test, which always runs.

  Every client generator was a `local` cache hit. The materialized client
  kept the same SHA-256 and was not reported stale.
- **Positive edits** regenerate the client: the SHA changes and the new
  field appears in it. The consumer still passes all 4 cases, and `setup`
  repairs the drift that `setup --check` reported.
- **Breaking edits** are contained to the consumer:
  - orders and ledger: the generated decoders reject the fixtures, so 3 of
    the 4 cases fail (`test_failed`).
  - telemetry: retyping `celsius_milli` to `str` produces Rust that no
    longer compiles in the consumer (`action_failed` in build, check and
    test-compile). The test run is skipped as `dependency_failed`, and the
    verification is marked incomplete.
- **Recovery** returns each client to the exact clean bytes.

The total scratch footprint was about 3.6 MB, well under the 1 GiB cap.

## Reproduce

```sh
nix develop --command python3 scripts/field-generation/run.py \
  --anneal target/debug/anneal --out /tmp/field-generation.jsonl
nix develop --command python3 scripts/field-generation/run.py \
  --replay docs/benchmarks/field-generation.jsonl
nix develop --command python3 -m unittest discover \
  -s scripts/field-generation -p 'test_*.py'
```

The offline tests check the following without the Anneal binary:

- each edit applies exactly once;
- the Python-owned contracts are byte-identical under the cutoff edit and
  change under the other edits;
- the generated Python client is strict;
- the recorded evidence is sanitized;
- `check_phase` rejects tampered evidence: a codegen rerun on cutoff, a
  generator failure, an accepted breaking edit, a missing drift report, an
  unrecovered client, or lost cases.

## Cross-platform replay

The [macOS release](field-generation-macos.jsonl) and
[Linux debug](field-generation-linux.jsonl) candidate runs each passed
all 15 phase checks. For each matching phase, the verification exit and
SHA-256 of the generated client matched the original run across all three
builds. Timing comparisons between these builds would mix profiles and hosts.
