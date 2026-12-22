# Restricted WebAssembly Generator Research Track

> **Status:** Offline research prototype (`examples/wasm-generator`, `scripts/wasm-research`).
> Targets in [`examples/wasm-generator/BUILD.anneal`](../examples/wasm-generator/BUILD.anneal)
> leave `deterministic` at its default (`False`, uncached). This track evaluates
> capability-restricted WebAssembly as a deterministic build-generator substrate
> and makes **no new cache-trust, automatic cache-promotion, or universal
> determinism proof claims**.

## Motivation

Anneal's [deterministic execution contract](deterministic-execution.md) separates
sandbox isolation, execution policy, and cache eligibility. Running arbitrary
native binaries deterministically (as explored in the Linux `x86_64`
[Hermit prototype](hermit.md)) must intercept or neutralize every OS syscall,
scheduler race, and unprivileged CPU instruction after the fact.

An alternative model for **build-time generators** (schema compilers, code
generators, manifest renderers, route tables) is **by-construction capability
restriction**: run the generator inside a stripped-down WebAssembly subset that
has zero ambient host imports, explicit byte-in/byte-out framing, statically
rejected nondeterministic Wasm proposals, and deterministic work/depth bounds.

This prototype implements that model offline using the existing Nix `node`
toolchain (`Node.js v22.22.3` / V8 `12.4.254.21-node.56`), with zero external
dependencies and zero changes to root manifests or Anneal core crates.

## Prototype layout

- [`examples/wasm-generator/runtime/wasm_codec.mjs`](../examples/wasm-generator/runtime/wasm_codec.mjs) —
  Zero-dependency Wasm 1.0 LEB128 codec and deterministic binary builder.
- [`examples/wasm-generator/runtime/validator.mjs`](../examples/wasm-generator/runtime/validator.mjs) —
  Fail-closed binary validator (explicit integer-only opcode allowlist) and
  deterministic bytecode instrumentor for fuel and call-depth metering.
- [`examples/wasm-generator/runtime/runner.mjs`](../examples/wasm-generator/runtime/runner.mjs) —
  Canonical input framer (`ANNEAL_WASM_IN\0\x01`), isolated V8 `vm.Context`
  executor (zero host imports, defense-in-depth wall-clock timeout), and
  deterministic JSON receipt emitter.
- [`scripts/wasm-research/build_schema_generator.mjs`](../scripts/wasm-research/build_schema_generator.mjs) —
  Deterministically emits
  [`examples/wasm-generator/generators/schema_codegen.wasm`](../examples/wasm-generator/generators/schema_codegen.wasm)
  (1,955 bytes, SHA-256 `98f5e4a460fcc2c3bdc267cd5ca1fc799b48435b433a56c9ec147e0b77e71a35`).
- [`examples/wasm-generator/BUILD.anneal`](../examples/wasm-generator/BUILD.anneal) —
  Runnable standalone Anneal workspace with three targets (`//:generated_schema`,
  `//:generated_schema_receipt`, `//:verify_generated`).
- [`scripts/wasm-research/test_wasm_research.mjs`](../scripts/wasm-research/test_wasm_research.mjs) —
  29 offline unit and adversarial negative tests (`node:test`).
- [`scripts/wasm-research/verify_determinism.mjs`](../scripts/wasm-research/verify_determinism.mjs) —
  Multi-replicate host-perturbation harness driving `target/determinism/anneal`
  across `standard` and `normalized` policies.

## Restricted profile & ABI

### Explicit byte I/O ABI (`v1`)

A generator module exposes **zero imports** and must export:

| Export | Kind / Signature | Purpose |
| --- | --- | --- |
| `memory` | `memory` (1 non-shared memory, explicit `max <= policy.maxMemoryPages`) | Linear byte memory for input staging and output extraction |
| `anneal_abi_version` | `() -> i32` | Must return `1` |
| `anneal_input_ptr` | `() -> i32` | Linear memory offset where runner copies input bytes |
| `anneal_input_cap` | `() -> i32` | Maximum input buffer capacity in bytes |
| `anneal_generate` | `(input_len: i32) -> i32` | Transforms staged input bytes into output bytes; returns `output_len >= 0` or negative guest error code |
| `anneal_output_ptr` | `() -> i32` | Linear memory offset of `[output_ptr .. output_ptr + output_len)` |

The runner encodes declared input files in **UTF-8 byte-sorted logical path
order** into a canonical little-endian byte frame (`ANNEAL_WASM_IN\0\x01`).
Host paths, `mtime`/`ctime`, inodes, permissions, directory traversal order,
and environment variables are never exposed to the guest.

### Static validation & bytecode instrumentation

Before compilation or instantiation, `validateAndInstrumentWasm` enforces:

1. **Zero imports** (`DISALLOWED_IMPORT`): rejects any entry in the Wasm import
   section (WASI time, RNG, filesystem, network, env/process, or custom host
   functions, memories, tables, or globals).
2. **No `start` section** (`DISALLOWED_START_SECTION`): prevents guest code from
   running during instantiation before budgets and inputs are initialized.
3. **Single bounded non-shared memory** (`SHARED_MEMORY_DISALLOWED`,
   `MULTIPLE_MEMORIES_DISALLOWED`, `MEMORY_MAX_REQUIRED`, `MEMORY_LIMIT_EXCEEDED`):
   rejects threads shared memory (`flags & 0x02`), memory64 (`flags & 0x04`),
   missing `max`, and `max > policy.maxMemoryPages` (default 16 pages = 1 MiB).
4. **No allocator-probing growth** (`DISALLOWED_MEMORY_GROW`,
   `DISALLOWED_TABLE_GROW`): rejects `memory.grow` (`0x40`) and `table.grow`
   (`0xfc 0x0f`), which the Wasm specification permits to fail nondeterministically
   under host memory pressure.
5. **Strict integer-only opcode & type allowlist**:
   - Rejects `f32`/`f64` value types and all floating-point opcodes
     (`DISALLOWED_FLOAT_TYPE`, `DISALLOWED_FLOAT_OPCODE`), eliminating IEEE-754
     NaN sign/payload bit-pattern nondeterminism across architectures.
   - Rejects SIMD / relaxed SIMD (`0xfd` / `v128`, `DISALLOWED_SIMD_OPCODE`).
   - Rejects threads / atomics (`0xfe`, `DISALLOWED_ATOMIC_OPCODE`).
   - Rejects `externref`, GC, exceptions, and any opcode outside the explicit
     `i32`/`i64`/control/integer-memory/bulk-memory(`memory.copy`/`memory.fill`)
     allowlist.
6. **Deterministic work & call-depth instrumentation**:
   - Injects private mutable globals (`__anneal_fuel`, `__anneal_depth`,
     `__anneal_peak_depth`, `__anneal_trap_code`) and verifies the guest never
     indexes them or collides with `__anneal_*` export names.
   - Charges 1 fuel per function entry and loop header, and `bulkMemoryFuelCost`
     (default 256) per `memory.copy`/`memory.fill`, trapping deterministically
     with `FUEL_EXHAUSTED` when exhausted.
   - Tracks call-stack depth across entries, early `return`s, and function exits,
     trapping deterministically with `CALL_DEPTH_EXCEEDED` before host-dependent
     native stack overflow (`RangeError: Maximum call stack size exceeded`) can
     be observed.
   - Validates both original and instrumented binaries with `WebAssembly.validate`.
7. **Defense-in-depth wall-clock cap**:
   - Executes inside a fresh `vm.createContext(Object.create(null))` with
     `codeGeneration: { strings: false, wasm: true }`, an empty null-prototype
     import object, and `timeout: timeoutMs` (`EXECUTION_TIMEOUT`).
   - **Honest distinction:** Fuel and call-depth traps are deterministic
     boundaries; wall-clock timeout is strictly a host DoS safety guard and is
     **not** a deterministic outcome boundary if a real workload approaches it.

## Observed results

Measured offline on `darwin/arm64` inside `nix develop` (`Node.js v22.22.3`,
V8 `12.4.254.21-node.56`, frozen `target/determinism/anneal`). Linux `x86_64`
and Linux `arm64` cross-host runs of this Wasm prototype are **untested** in
this local capture.

### 1. Offline unit & adversarial negative tests

`nix develop --command node --test scripts/wasm-research/test_wasm_research.mjs`:
**29/29 passed** (`0` failed, `0` skipped, ~144–229 ms total).

| Test group | Cases | Enforced result |
| --- | ---: | --- |
| Reproducible `schema_codegen.wasm`, reference FNV-1a64 match, input-order invariance, malformed/injection input rejection | 4 | Byte-identical outputs & receipts; negative guest error codes `-1..-5`; invalid input paths rejected |
| Disallowed ambient imports (WASI `clock_time_get`, `clock_res_get`, `random_get`, `path_open`, `fd_readdir`, `sock_recv`, `environ_get`, `proc_exit`; custom `env.date_now`, `env.math_random`, `env.fetch`; imported memory/global/table) | 12 | Rejected statically with `DISALLOWED_IMPORT` before compilation |
| Floating-point NaN bit-pattern channel (`f32.div(0.0, 0.0)` + `i32.reinterpret_f32`, `f64.store`, float signatures/locals/globals, `trunc_sat`) | 2 | Raw V8 on `darwin/arm64` executed zero-import `0.0/0.0` and returned NaN bits `0x7fc00000` (x86-64 `DIVSS` returns `0xffc00000`); strict validator rejected all FP channels with `DISALLOWED_FLOAT_OPCODE` / `DISALLOWED_FLOAT_TYPE` |
| Threads / shared memory (`flags=0x03`) & `0xfe` atomics (`i32.atomic.load`, `memory.atomic.wait32`) | 1 | Rejected statically with `SHARED_MEMORY_DISALLOWED` / `DISALLOWED_ATOMIC_OPCODE` |
| SIMD / relaxed SIMD (`v128` local, `0xfd 0x100` `i8x16.relaxed_swizzle`) | 1 | Rejected statically with `DISALLOWED_VALUE_TYPE` / `DISALLOWED_SIMD_OPCODE` |
| Allocator-dependent growth (`memory.grow` `0x40`, `table.grow` `0xfc 0x0f`) | 1 | Rejected statically with `DISALLOWED_MEMORY_GROW` / `DISALLOWED_TABLE_GROW` |
| Structural/memory policy (`start` section spin loop, `externref`, unbounded/oversized/multi memory, reserved `__anneal_*` export) | 1 | Rejected statically before instantiation |
| Work, recursion, bulk memory, wall-clock & I/O bounds (infinite loop, exact loop fuel boundary `205` fail vs `206` pass, direct & mutual recursion, early `return` depth tracking, `memory.fill` fuel cost `256`, `60 ms` wall-clock timeout with huge fuel, input/output/ABI/size/framing/div-by-zero checks) | 7 | Deterministic `FUEL_EXHAUSTED`, `CALL_DEPTH_EXCEEDED`, `GUEST_TRAP`, `INPUT_LIMIT_EXCEEDED`, `OUTPUT_BOUNDS_EXCEEDED`, `ABI_VIOLATION`, `MODULE_SIZE_EXCEEDED`, `INVALID_WASM_BINARY`, and safety `EXECUTION_TIMEOUT` |

### 2. Anneal example perturbation replay (`target/determinism/anneal`)

`nix develop --command node scripts/wasm-research/verify_determinism.mjs --anneal target/determinism/anneal --replicates 3`
staged 3 fresh workspaces and 3 fresh Anneal stores per policy (`standard` and
`normalized`), varying workspace path, file copy order (`asc`, `desc`,
`rotated`), file `mtime` offsets (`0s`, `+137s`, `+509s`), ambient host env
(`TZ`, `LANG`, `LC_ALL`, `SOURCE_DATE_EPOCH`, `ANNEAL_DET_PERTURB`), and
60 ms inter-replicate delays. Every build executed cold (`cached == 0`).

| Target | Policy | Cold replicates | Unique hashes | Output bytes | Output SHA-256 | Median wall time |
| --- | --- | ---: | ---: | ---: | --- | ---: |
| `//:generated_schema` | `standard` | 3 (`executed=1`) | 1 | 918 | `9e9f9636a27944b1…` | 136.70 ms |
| `//:generated_schema` | `normalized` | 3 (`executed=1`) | 1 | 918 | `9e9f9636a27944b1…` | 104.70 ms |
| `//:generated_schema_receipt` | `standard` | 3 (`executed=1`) | 1 | 853 | `24dd4f0cd92704b2…` | 120.24 ms |
| `//:generated_schema_receipt` | `normalized` | 3 (`executed=1`) | 1 | 853 | `24dd4f0cd92704b2…` | 101.16 ms |
| `//:verify_generated` | `standard` | 3 (`executed=2`) | 1 | 211 | `786b84915edc1f7d…` | 183.19 ms |
| `//:verify_generated` | `normalized` | 3 (`executed=2`) | 1 | 211 | `786b84915edc1f7d…` | 225.72 ms |

Cross-policy match: all three targets produced identical SHA-256 digests under
`standard` and `normalized`. In-process restricted Wasm execution
(validate + instrument + instantiate + generate across 20 runs of
`schema_codegen.wasm`, 707 validated instructions, 13 instrumented loops,
4,360 fuel used, peak call depth 3, 4 memory pages) measured **0.981 ms median**
(`min 0.609 ms`, `max 3.287 ms`); the remaining ~100–135 ms per Anneal action
is sandbox staging and Node.js process startup.

## Honest contrast with Hermit evidence

Real Linux `x86_64` Hermit measurements are recorded in
[`docs/benchmarks/hermit-x86_64.json`](benchmarks/history.zip) (Intel
Core i7-8700K, 4-vCPU KVM guest running Linux `7.0.0-48-generic`, `hermit-run`
`0.5.0`, `--require-enforced`, 2 cold replicates per policy, 20 probes + 3
controls) and the supplemental direct `RDRAND` experiment
([`scripts/hermit/rdrand.sh`](../scripts/hermit/rdrand.sh)):

- **Hermit corpus results (`docs/benchmarks/hermit-x86_64.json`)**:
  - `standard`: 5 probes converged, 13 diverged, 2 unsupported (ARM64), 3/3 controls converged.
  - `normalized`: 6 probes converged, 12 diverged, 2 unsupported (ARM64), 3/3 controls converged.
  - `hermit` `0.5.0`: **17 probes converged, 0 diverged, 3 unsupported** (`hw_x86_rdrand` skipped via CPUID leaf 1 ECX bit 30 masking + 2 ARM64), 3/3 controls converged, strict smoke passed. CPUID faulting was present, `/dev/kvm` was absent inside the guest, and perf hardware branch counters were unavailable (`exact_branch_counter.present=true` with no armed branch counter).
- **Direct `RDRAND` escape (`direct_rdrand_sha256` in `hermit-x86_64.json`)**:
  - Executing `rdrand` directly without checking CPUID produced **3 distinct SHA-256 digests across 3 cold `hermit` runs** (`d5876832…`, `765b5275…`, `14d3c871…`), matching the 3 distinct digests under `normalized` (`9a4066fc…`, `63ad9503…`, `3aa1fd3b…`). CPUID masking hides advertisement of `RDRAND` from cooperative code, but does not trap direct execution on that CPU.

| Dimension | Hermit (`0.5.0` prototype) | Restricted Wasm generator (this prototype) |
| --- | --- | --- |
| **Workload scope** | Runs **existing native Linux `x86_64` binaries** (compilers, C/Python/Rust tools, threads, subprocesses) without rewriting them. | Runs **only purpose-built or Wasm-compiled pure byte generators**. Cannot execute native `rustc`, `clang`, `python3`, `pnpm`, or OS-syscall tools. |
| **Platform & host prerequisites** | Strictly **Linux `x86_64`**; requires nested user/mount/PID/network namespaces, no inherited seccomp, `ptrace`, CPUID faulting, and ideally PMU branch counters. | Cross-platform (**macOS `arm64`**, Linux `x86_64`/`arm64`, Windows) on any conforming Wasm engine; runs inside Anneal's existing Nix `node` toolchain without privileged tracing or nested namespaces. |
| **Ambient clocks, RNG, FS, network** | Virtualized/intercepted via `ptrace` + namespaces (`17/20` probes converged on x86-64 Linux). | Absent by construction (**zero imports**); guest has no API to observe clocks, OS RNG, host FS metadata, env vars, PIDs, or sockets. |
| **Direct hardware RNG (`RDRAND`) & cycle counters (`RDTSC`)** | `RDTSC` converged under Hermit, but direct unguarded `RDRAND` still returned fresh hardware entropy across all 3 runs (`direct_rdrand_sha256`). | **Structurally unreachable from guest bytecode**: Wasm has no `RDRAND`, `RDSEED`, `RDTSC`, or `CNTVCT_EL0` instructions. |
| **Threads & scheduling** | Serialized by Hermit's scheduler (less preemption granularity when PMU branch counters are unavailable in VMs). | Single-threaded by construction; shared memory (`flags & 0x02`) and `0xfe` atomics are statically rejected. |
| **Floating-point / SIMD** | Native host CPU instructions; cross-CPU/architecture FP or ISA differences are outside syscall virtualization. | Statically forbidden (`f32`/`f64`/`v128` rejected), eliminating NaN payload & relaxed-SIMD divergence at the cost of no FP math in generators. |
| **Execution overhead** | High `ptrace` syscall interception overhead; opt-in auditing only (baseline timings in `hermit-x86_64.json` also overlapped host compilation). | ~`1 ms` in-process Wasm runtime; ~`100–137 ms` end-to-end per Anneal `genrule` (dominated by sandbox + Node startup). |
| **Cache trust status** | `CachePolicy::NonCacheable` — no shared cache promotion. | Research prototype (`deterministic` unset/uncached) — **no new cache trust or proof claims**. |

**Takeaway:** Hermit and restricted Wasm are **complementary, not interchangeable**.
Hermit attempts best-effort deterministic execution of general native Linux
`x86_64` binaries but remains platform-bound, ptrace-heavy, and exposed to
untrapped native instructions like direct `RDRAND`. Restricted Wasm eliminates
ambient OS/hardware channels by construction across macOS and Linux, but applies
only to self-contained pure byte-transform generators.

## Practical limits & residual trust boundary

1. **Narrow applicability:** Only pure byte-in/byte-out generators fit this ABI.
   Compilers, linkers, package managers, and test suites that rely on POSIX
   filesystems, subprocesses, native libraries, or floating-point math cannot
   run in this restricted profile without major architectural changes.
2. **No floating-point or SIMD:** Rejecting `f32`/`f64`/`v128` avoids IEEE-754
   NaN bit-pattern and relaxed-SIMD nondeterminism cleanly, but excludes
   generators that need floating-point arithmetic (e.g., layout/graphics/ML).
   Supporting FP deterministically in the future would require bytecode-level
   NaN canonicalization on every FP op or an engine with verified canonical-NaN
   mode.
3. **Authoring toolchain gap in default Nix shell:** Although Nix `rustc 1.95.0`
   ships the `wasm32-unknown-unknown` stdlib in its sysroot, `lld` is not in
   `PATH` in the default `flake.nix` dev shell (`error: linker 'lld' not found`).
   Authoring larger Rust/C generators targeting this ABI would require adding a
   pinned `lld` / Wasm toolchain without breaking Anneal's sealed manifest.
4. **Runtime & validator TCB:** Determinism and safety depend on the correctness
   of Node.js/V8's WebAssembly compiler/runtime, our binary validator/rewriter,
   and the host input framer. A V8 JIT bug, validator bug, or host OOM killing
   the Node process still sits inside the trusted computing base.
5. **Wall-clock timeout is non-deterministic:** If a legitimate generator runs
   close to `--timeout-ms`, a slow machine may fail with `EXECUTION_TIMEOUT`
   while a fast machine succeeds. Production rules should rely on `--fuel-limit`
   and `--max-call-depth` as the primary bounds and keep `--timeout-ms` generous.
6. **Single-host measurement so far:** Local runs verified `darwin/arm64` only;
   cross-architecture digest identity (`darwin/arm64` vs `linux/x86_64` vs
   `linux/arm64`) should be re-verified on Linux runners before drawing
   cross-platform empirical conclusions.

## Reproducible offline commands

All commands run completely offline inside `nix develop --command` using the
frozen `target/determinism/anneal` binary:

```sh
# 1. Verify schema_codegen.wasm matches build_schema_generator.mjs reproducibly
nix develop --command node scripts/wasm-research/build_schema_generator.mjs --check

# 2. Run all 29 offline unit & adversarial negative tests
nix develop --command node --test scripts/wasm-research/test_wasm_research.mjs

# 3. Build the runnable Anneal example targets directly
nix develop --command ./target/determinism/anneal \
  --workspace-root examples/wasm-generator \
  --store-dir /tmp/anneal-wasm-example-store \
  --exec-mode hermetic \
  build //:verify_generated

# 4. Run 3-replicate host-perturbation verification across standard & normalized policies
nix develop --command node scripts/wasm-research/verify_determinism.mjs \
  --anneal target/determinism/anneal \
  --replicates 3
```
