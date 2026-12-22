# Controlled Execution Research: Practical Pure Generators, Hardened Restricted Wasm, and Native/Hermit Comparison

> **Research status & honest trust boundary:** All targets in
> [`examples/wasm-generator/BUILD.anneal`](../examples/wasm-generator/BUILD.anneal)
> leave `deterministic` at its default (`False`, `non_cacheable` /
> `assurance: "unclassified"`). Per Anneal's
> [cache assurance contract](cache-assurance.md) and
> [deterministic execution contract](deterministic-execution.md), only
> executor-owned in-process transforms (`oci_image` assembly, `zip_extract`)
> receive the `controlled` assurance grade. **Neither the Node/V8 restricted
> Wasm runner, nor the independent C99 native reference, nor strict Hermit
> claims `controlled` status or introduces any blanket cache-trust grant.**

See the [cross-platform follow-up](benchmarks/controlled-platforms.md) for enforced Linux arm64 builds and strict Hermit runs on Linux x86-64.

## 1. Motivation & Research Advance

Prior work ([`docs/wasm-research.md`](wasm-research.md)) demonstrated a small
line-oriented schema generator (`schema_codegen.wasm`, 1,955 bytes) in a
zero-import integer-only WebAssembly subset, and contrasted it conceptually
against Linux `x86_64` [Hermit](hermit.md) evidence.

To evaluate whether capability-restricted Wasm is viable for **practical
build-time workloads**—and where its determinism, performance, and authoring
boundaries actually lie—this research advance adds:

1. **A realistic pure build-time compiler workload (`api_contract_codegen`):**
   parses multi-file `.api` service contracts (`service`, `enum`, `type`,
   `field`, `route`), validates identifiers/URLs/HTTP methods/auth/rate limits,
   computes FIPS 180-4 **SHA-256** digests in pure integer Wasm, resolves local
   and cross-service type references via $O(\log N)$ binary search over
   $O(N \log N)$ heapsorted symbol tables, detects duplicate symbols and
   structural route collisions (normalizing `:param` slots to `:*`), and emits
   a deterministic executable ES module with frozen contract tables plus live
   `matchRoute(method, pathname)` and `validateValue(typeName, value)` helpers.
2. **An independent portable C99 native reference
   ([`examples/wasm-generator/native/api_contract_codegen.c`](../examples/wasm-generator/native/api_contract_codegen.c)):**
   zero external libraries beyond ISO C99 libc, compiled with
   `cc -O2 -std=c99 -Wall -Wextra -Werror`. It implements the exact same formal
   specification and error codes (`-1..-10`), enabling differential correctness
   testing, direct latency comparison, and Linux `x86_64` optional strict
   Hermit comparison.
3. **Hardened validator & runtime determinism
   ([`validator.mjs`](../examples/wasm-generator/runtime/validator.mjs),
   [`runner.mjs`](../examples/wasm-generator/runtime/runner.mjs)):** closes
   concrete instrumentation and metering loopholes discovered during audit and
   verifies every boundary with adversarial tests.
4. **A reproducible multi-scale correctness, performance, and cross-platform
   comparison harness
   ([`scripts/wasm-research/compare_controlled_execution.mjs`](../scripts/wasm-research/compare_controlled_execution.mjs),
   [`scripts/hermit/compare.sh`](../scripts/hermit/compare.sh)):** supports
   cross-host JSON diffing (`--compare`) against the checked-in `darwin/arm64`
   baseline
   ([`docs/controlled-execution-darwin-arm64.json`](controlled-execution-darwin-arm64.json))
   and optional strict Hermit replay with honest fail-closed `unsupported`
   reporting.

---

## 2. Validator & Runtime Determinism Hardening

Auditing the initial restricted-Wasm prototype surfaced several subtle
determinism, metering, and DoS boundary gaps. All were hardened fail-closed and
covered by dedicated unit/adversarial tests in
[`scripts/wasm-research/test_wasm_research.mjs`](../scripts/wasm-research/test_wasm_research.mjs):

| Hardening area | Vulnerability / gap closed | Enforcement mechanism |
| --- | --- | --- |
| **`br` / `br_if` / `br_table` function-exit call-depth leak** | Previously, `depthExitSnippet` was inserted immediately before a function's closing `END`; a `br` / `br_if` / `br_table` targeting the function body label jumped straight to `END`, skipping the decrement and leaking `__anneal_depth` across sequential calls. | Every function body is now wrapped in an inner `block <funcResultType> ... end` (preserving exact relative branch depths, including multi-value results), so all branch exits fall through to `depthExitSnippet` before returning. Static branch-label bounds (`lbl < nesting`) are also enforced. |
| **Length-proportional bulk memory fuel** | Previously, `memory.copy` (`0xfc 0x0a`) and `memory.fill` (`0xfc 0x0b`) charged a flat constant (`256`) regardless of byte length, allowing 1 MiB copies per 256 fuel. | Spills the top-of-stack `len: i32` into a private global, charges `bulkMemoryFuelCost + (u64(len) / bulkMemoryBytesPerFuel)` (default `64` bytes/fuel), traps deterministically with `FUEL_EXHAUSTED` before execution (including unsigned `0xFFFFFFFF`), and restores `len`. |
| **Straight-line instruction quantum fuel** | Previously, fuel was charged only on function entry, loop headers, and bulk memory ops; a giant loop-free unrolled instruction block bypassed fuel metering. | Inserts a deterministic 1-fuel checkpoint every `straightLineInstructionQuantum` (default `64`) straight-line instructions, recorded in `straight_line_checkpoints`. |
| **Custom section canonicalization** | Debug/producer custom sections (`id == 0`) containing host paths or timestamps passed into `instrumentedBytes` and perturbed `instrumented_sha256`. | Validates custom-section UTF-8 framing, strips custom sections by default (`stripCustomSections: true`), and records `custom_sections_stripped` in the deterministic receipt while keeping `module_sha256` honest over raw input bytes. |
| **Structural & segment bounds** | Unbounded block nesting, huge `br_table` fanouts, passive data segments (`flags = 0x01`), or out-of-bounds active data/element segments could stress compilation or trap inconsistently. | Enforces `maxControlDepth` (64), `maxInstructionsPerModule` (200,000), `maxBrTableTargets` (1,024), `maxDataSegments` (256), `maxTotalDataBytes` (512 KiB), rejects passive data segments (`DISALLOWED_PASSIVE_DATA_SEGMENT`), and statically bounds-checks active data/element offsets against `minPages * 65536` / `table.min`. |
| **Extension rejection & `call_indirect` metering** | Tail calls (`0x12 return_call`), exceptions (`0x06`/`0x08`), and reference opcodes (`0xd0`) could bypass depth accounting or introduce unsupported semantics. | Explicitly rejected by the opcode allowlist (`DISALLOWED_OPCODE`); `call_indirect` is verified to meter callee fuel/depth and trap deterministically on null or out-of-bounds table slots. |
| **Strict policy, path & warm-instance isolation** | `parseInt` prefix parsing accepted malformed flags; control chars (`\0`, `\n`) could appear in logical input paths; warm benchmarking needed proof of zero cross-call state leakage. | Rejects non-integer/out-of-range policy & CLI flags (`INVALID_POLICY`), forbids ASCII control chars in logical input paths (`INVALID_INPUT_PATH`), and executes prepared modules inside a fresh `vm.Context` and fresh `WebAssembly.Instance` per invocation. |

---

## 3. Observed Offline Findings (`darwin/arm64`)

Measured completely offline inside `nix develop --command` on `darwin/arm64`
(`Node.js v22.22.3`, V8 `12.4.254.21-node.56`, `clang version 21.1.8`, frozen
`target/assurance/anneal`). Full machine-readable output is checked in at
[`docs/controlled-execution-darwin-arm64.json`](controlled-execution-darwin-arm64.json).

### 3.1 Reproducible binaries & offline test suite

- `build_schema_generator.mjs --check`: `1,955` bytes, SHA-256
  `98f5e4a460fcc2c3bdc267cd5ca1fc799b48435b433a56c9ec147e0b77e71a35` (exact match).
- `build_api_generator.mjs --check`: `13,171` bytes, SHA-256
  `8b4c3f9948f987e70c2c19e8c4955bb3b0eb286538d195b6bc49e0f9dd37624c`
  (`4,818` validated instructions, `64` instrumented loops, `35` straight-line
  checkpoints; exact match).
- `node --test scripts/wasm-research/test_wasm_research.mjs`:
  **39/39 passed** (`0` failed, `0` skipped, ~`0.92–1.04 s` total), covering:
  - All 29 prior schema/import/FP-NaN/SIMD/threads/growth/fuel/depth/timeout tests.
  - 7 new hardened validator/runtime boundary tests (`br`/`br_if`/`br_table`
    function-body exits, proportional bulk memory fuel, straight-line fuel bomb,
    custom-section canonicalization, `call_indirect` recursion & trap boundaries,
    tail-call/exception/ref/nesting/OOB-segment/policy rejections, warm-instance
    memory/global isolation).
  - 3 new `api_contract_codegen` tests (reproducible build, FIPS 180-4 SHA-256
    padding boundaries, and full Wasm-vs-C99 differential parity across checked-in
    corpus, declaration-order/CRLF invariance, medium 12-service corpus, and all
    10 negative error codes `-1..-10`).

### 3.2 Multi-scale correctness & direct latency (Restricted Wasm vs C99 Native)

Across all three workload scales (15 iterations each), restricted Wasm and the
independent C99 native binary produced **100% byte-identical outputs** and
constant deterministic fuel/depth counts:

| Scale | Files / Routes | Input B | Output B | Wasm == Native SHA-256 | Wasm fuel | Peak depth | Wasm warm median | Wasm cold median | Native direct subprocess median |
| --- | --- | ---: | ---: | --- | ---: | ---: | ---: | ---: | ---: |
| `small_checked_in` | 5 / 19 | 2,966 | 13,224 | `9f320b19d766d5fa…` | `59,975` | 5 | `1.74 ms` | `5.93 ms` | `6.09 ms` |
| `medium_18svc_108rte` | 18 / 108 | 14,904 | 59,993 | `3c51e79c9bc47233…` | `329,322` | 5 | `1.70 ms` | `3.29 ms` | `6.58 ms` |
| `large_48svc_384rte` | 48 / 384 | 45,880 | 186,279 | `e563cae85e520eb2…` | `1,111,627` | 5 | `3.08 ms` | `6.57 ms` | `7.37 ms` |

**Observations:**

- **Near-linear $O(N \log N)$ work scaling:** growing output `14.1×` (13.2 KiB ->
  186.3 KiB) increases deterministic fuel `18.5×` (`59,975` -> `1,111,627`), with
  constant peak call depth (`5`) inside a fixed 16-page (1 MiB) memory budget.
- **In-process Wasm vs subprocess native:** With fresh VM context + instance
  isolation per call, restricted Wasm executes in **1.7–3.1 ms warm** (or
  **3.3–6.6 ms cold** including validation, bytecode instrumentation, and V8
  compilation), outperforming spawning a separate native C99 OS subprocess
  (**6.1–7.4 ms**) across all three scales because OS process spawn dominates
  sub-millisecond native compute.
- **Honest caveat on Node.js action startup:** In Anneal's current `genrule`
  prototype, each Wasm action still launches a fresh `node` process (~125 ms
  startup + sandbox staging). Realizing the ~2–7 ms warm/cold latency end-to-end
  in Anneal would require an executor-embedded Wasm runtime (not implemented
  here).

### 3.3 Anneal cold perturbation replay (`target/assurance/anneal`)

3 independent cold replicates per policy (`standard` and `normalized`), varying
workspace path, copy order (`asc`, `desc`, `rotated`), file `mtime` offsets
(`0s`, `+137s`, `+509s`), host environment (`TZ`, `LANG`, `LC_ALL`,
`SOURCE_DATE_EPOCH`, `ANNEAL_DET_PERTURB`), and 60 ms delays (`cached == 0` on
every run):

| Target | Policy | Cold reps | Unique hashes | Output B | Output SHA-256 | Median wall |
| --- | --- | ---: | ---: | ---: | --- | ---: |
| `//:generated_api_wasm` | `standard` | 3 (`executed=1`) | 1 | 13,224 | `9f320b19d766d5fa…` | `166.52 ms` |
| `//:generated_api_wasm` | `normalized` | 3 (`executed=1`) | 1 | 13,224 | `9f320b19d766d5fa…` | `128.13 ms` |
| `//:generated_api_wasm_receipt` | `standard` | 3 (`executed=1`) | 1 | 967 | `996948b9f4bbc8f9…` | `130.90 ms` |
| `//:generated_api_wasm_receipt` | `normalized` | 3 (`executed=1`) | 1 | 967 | `996948b9f4bbc8f9…` | `136.36 ms` |
| `//:generated_api_native` | `standard` | 3 (`executed=2`) | 1 | 13,224 | `9f320b19d766d5fa…` | `583.15 ms` |
| `//:generated_api_native` | `normalized` | 3 (`executed=2`) | 1 | 13,224 | `9f320b19d766d5fa…` | `594.02 ms` |
| `//:verify_api_contract` | `standard` | 3 (`executed=4`) | 1 | 518 | `1e68d8f1a34aadce…` | `695.19 ms` |
| `//:verify_api_contract` | `normalized` | 3 (`executed=4`) | 1 | 518 | `1e68d8f1a34aadce…` | `674.10 ms` |

- **Cross-implementation & cross-policy match:** `//:generated_api_wasm` and
  `//:generated_api_native` converged to the exact same SHA-256
  (`9f320b19d766d5faf1acc44c1062d607d327278d539f25067aeab34b7888d58b`) under both
  `standard` and `normalized`.
- **Cold native cost breakdown:** Cold `//:generated_api_native` executes two
  actions (`cc -O2` compile `api_contract_codegen.c` ~`489 ms`, plus native
  execution ~`95 ms`). A single portable `.wasm` module avoids per-platform C
  compilation (~`128–167 ms` cold), at the cost of restricting the generator to
  our pure byte-transform ABI.
- **Verified honest cache-assurance status:** `target/assurance/anneal explain //:verify_api_contract --trust --json`
  reported `policy: "non_cacheable"`, `assurance: "unclassified"`,
  `isolation: "sealed"`, `sandbox_grade: "loud-best-effort"` for all 4 actions
  (`any_action_claimed_controlled: false`).
- **Baseline `schema_codegen` replay (`verify_determinism.mjs`):** also passed
  3/3 cold replicates across `standard` and `normalized` (`//:generated_schema`
  `9e9f9636a27944b1…`, `//:verify_generated` `786b84915edc1f7d…`).

### 3.4 Honest Hermit status on `darwin/arm64`

On `darwin/arm64`, `scripts/hermit/compare.sh` empirically probed
`target/assurance/anneal --execution-policy hermit build //:generated_api_native`
and recorded honest fail-closed refusal:

- `status`: `"unsupported"`
- `fail_closed_probe.exit_code`: `2`
- `stderr_excerpt`:
  `error: hermit execution backend requires Linux x86_64, but this host is macos/aarch64 (refusing to emulate or fall back; see docs/hermit.md)`

No emulation, silent downgrade, or synthetic Hermit numbers are fabricated.

---

## 4. Architecture Comparison & Honest Limits

| Dimension | Anneal executor-owned (`oci_image`, `zip_extract`) | Restricted Wasm (`api_contract_codegen.wasm`, Node/V8) | Independent C99 Native (`standard` / `normalized`) | Strict Hermit Native (`--execution-policy hermit`) |
| --- | --- | --- | --- | --- |
| **Anneal cache assurance** | **`controlled`** (executor-owned Rust code, no guest) | **`unclassified`** (research `genrule`; external Node/V8 tool — **not** `controlled`) | **`unclassified`** (or `declared`/`validated` if opted in — **not** `controlled`) | **`unclassified`** (`CachePolicy::NonCacheable` — **not** `controlled`) |
| **Ambient OS/hardware channels** | None (in-process Rust) | Zero host imports; no clocks/RNG/FS/net/env; `RDRAND`/`RDTSC` unreachable; FP/SIMD/threads rejected | Full OS/CPU surface within Seatbelt / `bubblewrap`; relies on cooperative code | Virtualizes syscalls/clocks/PRNG/scheduler via `ptrace`; direct `RDRAND` still escaped on tested x86-64 CPU (`docs/wasm-research.md`) |
| **Platform portability** | macOS + Linux (`x86_64`/`arm64`) | Cross-platform (macOS + Linux `x86_64`/`arm64`) with identical `.wasm` artifact | Portable C99 source, requires native C compiler per target architecture | **Strictly Linux `x86_64`** with namespaces, `ptrace`, no outer seccomp, pinned `/nix/store` Hermit |
| **Workload applicability** | Fixed built-in transforms | Pure byte-in/byte-out integer generators only (no FP, no POSIX FS, no subprocesses) | General native code & existing compilers/tools | Existing Linux `x86_64` binaries within supported syscall subset |
| **Measured latency (`darwin/arm64`)** | In-process ms | `1.7–3.1 ms` warm / `3.3–6.6 ms` cold in-process; `~128–167 ms` Anneal `genrule` | `~6.1–7.4 ms` direct subprocess; `~583–594 ms` cold Anneal (incl. `cc -O2`) | Unsupported on `darwin/arm64` (run Linux command below for `x86_64` measurement) |

### Residual TCB & What Remains Before Any Future `Controlled` Wasm Grade

1. **External runtime is outside Anneal's executor:** Running Wasm through
   `node runtime/runner.mjs` puts Node.js, V8's JIT/liftoff/turbofan compiler,
   and JS host code inside a `genrule` subprocess. Earning an executor-owned
   assurance grade in the future would require a pinned, audited, in-process
   Rust Wasm engine (e.g., deterministic interpreter or verified AOT/Cranelift
   configuration with canonical NaN or integer-only profile) owned directly by
   `anneal-exec`, not a `genrule` calling Node.
2. **Authoring ergonomics:** Writing complex generators via JS bytecode
   assemblers (`build_api_generator.mjs`) works for research proofs, but real
   adoption requires a pinned `wasm32-unknown-unknown` compiler/linker (`lld`)
   emitting integer-only zero-import modules deterministically.
3. **Wall-clock timeout remains non-deterministic:** `--timeout-ms` is strictly
   a DoS safety guard; deterministic termination depends on `--fuel-limit` and
   `--max-call-depth`.
4. **Cross-platform empirical verification:** This capture verified
   `darwin/arm64` (`raw_v8_f32_nan_bits_observed: 0x7fc00000`). Run the Linux
   command below to verify cross-architecture digest, fuel, and call-depth
   identity on `linux/x86_64` (where raw V8 `f32.div(0,0)` typically yields
   `0xffc00000`) and to measure real strict Hermit overhead on native C99.

---

## 5. Reproducible Commands (Offline + Linux Cross-Platform / Hermit)

### Local offline reproduction (macOS or Linux, no Hermit required)

```sh
nix develop --command bash scripts/hermit/compare.sh \
  --anneal target/assurance/anneal \
  --replicates 3 \
  --bench-iters 15 \
  --json-out /tmp/controlled-execution-local.json
```

### Linux `x86_64` command (with enforced `bubblewrap`, optional strict Hermit, and cross-platform diff against `darwin/arm64`)

1. **Without Hermit** (Linux `x86_64` or `arm64`, enforced `bubblewrap`, honest
   `unsupported` Hermit status + cross-platform digest/fuel diff against
   `docs/controlled-execution-darwin-arm64.json`):

```sh
nix develop --command bash scripts/hermit/compare.sh \
  --anneal target/assurance/anneal \
  --require-enforced \
  --replicates 3 \
  --bench-iters 15 \
  --json-out /tmp/controlled-execution-linux.json \
  --compare-against docs/controlled-execution-darwin-arm64.json
```

2. **With pinned strict Hermit on Linux `x86_64`** (first export
   `ANNEAL_HERMIT_BIN`, `ANNEAL_HERMIT_SHA256`, and `ANNEAL_HERMIT_ROOTS` via
   `eval "$(scripts/hermit/install-nix.sh)"` or `scripts/hermit/print-env.sh`,
   then require both enforced `bubblewrap` and strict Hermit):

```sh
nix develop --command bash scripts/hermit/compare.sh \
  --anneal target/assurance/anneal \
  --require-enforced \
  --require-hermit \
  --replicates 3 \
  --bench-iters 15 \
  --json-out /tmp/controlled-execution-linux-x86_64-hermit.json \
  --compare-against docs/controlled-execution-darwin-arm64.json
```

This verifies:
- All 39 unit, adversarial boundary, and Wasm-vs-C99 differential tests pass on
  Linux.
- `api_contract_codegen.wasm`, `generated_api_wasm`, `generated_api_native`, and
  (when configured) Hermit-wrapped `generated_api_native` produce **identical
  SHA-256 digests and identical Wasm fuel/depth counts** to `darwin/arm64`.
- Honest `raw_v8_f32_nan_bits` comparison across CPU architectures and real
  strict Hermit latency overhead relative to `normalized` native and restricted
  Wasm.
