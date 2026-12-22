# Restricted WebAssembly Generator Example (Research Prototype)

Standalone Anneal workspace exercising zero-import, integer-only, fuel- and
call-depth-bounded WebAssembly generators executed offline with the Nix `node`
toolchain (`Node.js` / V8), alongside an independent C99 native reference
implementation for controlled-execution correctness, performance, and
cross-platform comparison.

> **Research status:** All targets in `BUILD.anneal` leave `deterministic` at
> its default (`False`, `non_cacheable` / `assurance: "unclassified"`). Neither
> the restricted Wasm runner nor the native C99 reference claims Anneal's
> executor-owned `controlled` cache-assurance grade.

## Targets

### 1. Schema codegen (baseline prototype)

- `//:generated_schema` — runs `generators/schema_codegen.wasm` over canonical
  sorted input bytes (`schemas/orders.schema`, `schemas/users.schema`) and emits
  `generated_schema.mjs`.
- `//:generated_schema_receipt` — emits a deterministic JSON receipt.
- `//:verify_generated` — imports and checks `generated_schema.mjs`.

### 2. API service contract & route compiler (practical workload + native reference)

- `//:generated_api_wasm` — runs `generators/api_contract_codegen.wasm` (16-page
  fixed linear memory, FIPS 180-4 SHA-256, $O(N \log N)$ heapsort, $O(\log N)$
  binary-search cross-service type resolution, structural route-collision
  detection) over `api/*.api` and emits `generated_api_contract.wasm.mjs`.
- `//:generated_api_wasm_receipt` — deterministic JSON receipt (no wall-clock fields).
- `//:api_codegen_native_bin` — compiles independent C99 reference
  `native/api_contract_codegen.c` with `cc -O2 -std=c99 -Wall -Wextra -Werror`.
- `//:generated_api_native` — runs the native C99 binary over the same `api/*.api`
  inputs and emits `generated_api_contract.native.mjs`.
- `//:generated_api_native_receipt` — deterministic native reference receipt.
- `//:verify_api_contract` — asserts byte-for-byte equivalence between Wasm and
  native outputs and exercises the generated `matchRoute` and `validateValue`
  runtime functions.

## Quick start (offline, via Nix dev shell)

```sh
nix develop --command ./target/assurance/anneal \
  --workspace-root examples/wasm-generator \
  --store-dir /tmp/anneal-wasm-example-store \
  --exec-mode hermetic \
  build //:verify_api_contract
```

See [docs/controlled-execution.md](../../docs/controlled-execution.md) for full
findings, validator/runtime hardening, differential tests, and the Linux
cross-platform / optional strict Hermit comparison command.
