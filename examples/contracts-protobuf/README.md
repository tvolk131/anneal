# Protobuf contract checks

This workspace checks that the [current schema](schema/orders.proto) stays wire
compatible with the [released v1 schema](schema/released/v1/orders.proto) that
deployed consumers were generated from.

| Target | What it runs |
| --- | --- |
| `//tools:protoc`, `//tools:pyprotobuf` | Hash-pinned upstream protoc 34.1 (GitHub release digest) and the pure-Python protobuf 7.34.1 wheel (PyPI digest) |
| `//schema:current`, `//schema:released` | protoc descriptor sets and generated Python messages ([macro](protobuf.bzl)) |
| `//schema:released_rust` | Prost messages and Tonic client/server bindings for v1, compiled by Protox, not protoc |
| `//python:sample` | Order bytes written by the current Python producer |
| `//python:wire_compat` | [Wire check](python/wire.py): descriptor diff against v1, then a runtime matrix of new producer → old consumer, old producer → new consumer and new → new, each in its own interpreter |
| `//rust/consumer:consumer` | A deployed [Rust v1 consumer](rust/consumer/src/lib.rs) decodes the current producer's bytes and calls its generated service in process |

## Run it

From the repository root, inside `nix develop`:

```sh
root="$PWD/examples/contracts-protobuf"
target/debug/anneal --workspace-root "$root" test //python:wire_compat
target/debug/anneal --workspace-root "$root" test //rust/consumer:consumer
```

The first run downloads the two pinned archives and the Cargo crates locked
in `rust/*/Cargo.lock`. To replay all scenarios (clean, additive, comment-only
cutoff, two breaking changes, repair) against a scratch copy, run
`python3 scripts/contracts-protobuf/run.py`. Results are in
[the benchmark report](../../docs/benchmarks/contracts-protobuf.md).

## What the wire check rejects

- A field number whose type moves to a different wire encoding class
  (for example `int64` to `string`).
- A released field number that disappears without `reserved`, including a
  field renumbered under the same name.
- Changed cardinality, removed messages, enum values or RPCs, and changed RPC
  request or response types.
- Any runtime case where an old consumer reads different values from new
  bytes, or a new consumer from old bytes.

The check fails even when new producers and new consumers agree with each
other, because that agreement says nothing about deployed clients.

## Limits

- The checked-in BUILD uses macOS arm64. The runner selects the matching
  pinned protoc 34.1 archive for Linux or macOS on arm64 or x86_64 in a
  scratch copy. Both archives can share the same tools package.
- Buf and Go are not used. Neither is in the Nix shell, and this example adds
  no unpinned tools. The descriptor rules are a small subset of Buf's `WIRE`
  category, not a replacement for it; JSON-name and default-value changes are
  not checked.
- Python uses `protoc`'s message bindings only. Service stubs come from the
  Rust Tonic bindings, which are exercised in process without a socket,
  HTTP/2 or TLS.
- Python's pure runtime reads a wire-type mismatch as an unknown field and
  returns the default value. The runtime matrix catches this by comparing
  values, not by relying on decode errors.
