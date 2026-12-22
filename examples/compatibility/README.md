# Compatibility Example

This consumer workspace has compatibility tests for four surfaces. Each test
compares a released `previous` version with the `current` version. Only the
consumer side declares anything.

| Package | Previous | Current | Probe |
| --- | --- | --- | --- |
| `openapi/` | `released/v1/openapi.json` and `service.py` (1.0.0 snapshot) | OpenAPI generated from `service.py` by `//openapi:spec` | `probes/exchanges.json`: old-client requests replayed against both WSGI apps |
| `openapi/` (`v0_retired`) | `released/v0/openapi.json` | same | `expect_break` on the retired history endpoint |
| `jsonschema/` | `released/v1.schema.json` | `order_created.schema.json` | `samples/v1/`: recorded 1.0 events |
| `cli/` | `released/v1/inv.py` | `inv.py` | `cases.json`: recorded invocations |
| `protobuf/` | `released/v1/orders.proto` | `orders.proto` | Wire round trips. Both protos are copied from [`contracts-protobuf`](../contracts-protobuf/) and compiled by pinned upstream protoc 34.1, with the pinned protobuf 7.34.1 runtime (`tools/BUILD`) |

## Run

The kit is a drop-in. Work on a copy, so the committed example stays free
of vendored files:

```sh
source target/field/nix-shell.sh            # or: nix develop
cp -R examples/compatibility /tmp/compat-example
mkdir /tmp/compat-example/compat
cp stdlib/compatibility/{BUILD,compat.bzl,compat.py} /tmp/compat-example/compat/
cd /tmp/compat-example
anneal test //openapi:compat
anneal test //openapi:v0_retired
anneal test //jsonschema:compat
anneal test //cli:compat
anneal test //protobuf:compat   # fetches the pinned protoc and runtime
```

`tools/BUILD` pins protoc for macOS arm64.
[`scripts/next-compatibility/run.py`](../../scripts/next-compatibility/run.py)
swaps in the published digests for other hosts and runs the full break and
repair study ([results](../../docs/benchmarks/next-compatibility.md)).

## Snapshots

Files under `released/` are frozen. Never edit them. To cut a release, copy
the current contract (and, for OpenAPI and the CLI, the implementation)
into a new `released/vN/`, then point `previous` at it.
