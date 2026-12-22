# Protobuf contract checks

Recorded with [`scripts/contracts-protobuf/run.py`](../../scripts/contracts-protobuf/run.py)
against [the example](../../examples/contracts-protobuf/README.md) using the
integrated debug CLI on [macOS arm64](contracts-protobuf.jsonl) and
[Linux arm64](contracts-protobuf-linux.jsonl) in Docker on the same machine.
Both the compiler and the Python wheel are now fetched in one BUILD package.
The runner selects a SHA-256 pin for the host from the protoc 34.1 release.

Each scenario edits the current schema in a scratch copy and runs
`anneal test //python:wire_compat` and `anneal test //rust/consumer:consumer`.
A native Python run uses the same compiler and runtime. Both platforms
matched all six expected verdicts and the native Python verdict.

| Scenario | Python wire check | Rust v1 consumer | New clients agree |
| --- | --- | --- | --- |
| Clean | pass | pass | yes |
| Additive | pass | pass | yes |
| Comment only | cached pass | cached pass | yes |
| Change a field type | reject | reject | yes |
| Renumber a field | reject | reject | yes |
| Repair | pass | pass | yes |

## Findings

- **Additive change.** The new `currency` field, `STATUS_REFUNDED` value and
  `RefundOrder` RPC were reported as additions. The v1 Python consumer kept
  the new field as unknown data and re-serialized it unchanged.
- **Cutoff.** A comment-only edit re-ran protoc, but the descriptor set
  (`568b4129e198…`) and generated module were byte-identical to the additive
  run. The wire check, the sample genrule and the Rust test were all cached.
- **Type change** (`int64 amount_cents = 2` → `string`). The descriptor diff
  flagged a wire-encoding change. The Python v1 consumer silently read
  `amount_cents` as 0, and the Rust v1 consumer test failed. New producers and
  new consumers still agreed.
- **Renumber** (`skus = 3` → `skus = 6`). The diff flagged both the
  unreserved deletion of #3 and the renumbering. The v1 consumers read an
  empty `skus` list. New clients agreed.
- **Repair.** Restoring the additive schema returned every action to a cache
  hit.

The macOS Rust test reused previously cached results for the clean and additive
cases. Linux executed both from scratch. Every run appends a
random comment to both schemas and the wire script, so protoc and the wire
check always get fresh keys, while the produced bytes stay the same.

## Limits

- Both measurements use one physical host. The x86_64 pins have not been run.
- Rust parity is checked only through Anneal; the native comparison covers
  protoc and the Python wire check.
- Buf and Go are absent from the Nix shell and were not used.
- The descriptor rules are a subset of Buf's `WIRE` rules.
