# Rust → Wasm → TypeScript → Vite Web Consumer Contracts

This benchmark and integration study evaluates an end-to-end Anneal contract
workspace ([`examples/contracts-wasm/`](../../examples/contracts-wasm/)) that
compiles a real Rust crate to WebAssembly (`wasm32-unknown-unknown`), generates
JavaScript/TypeScript bindings with upstream `wasm-bindgen`, typechecks with
TypeScript, bundles with Vite, and executes the real bundled `.wasm` module in
Node.js.

## Workspace Architecture & Pinned Upstream Tooling

| Stage | Target | Anneal Rule | Pinned Upstream Tooling |
| --- | --- | --- | --- |
| Native Rust check & tests | `//rust:core` | `cargo_workspace` | `rustc 1.95.0`, `cargo` (root `flake.lock` nixpkgs rev `4100e830e085`) |
| Offline Cargo crates | `//rust:crate_*`, `//rust:vendor` | `http_file` (×12), `genrule` | 12 SHA-256-pinned crates matching `rust/Cargo.lock` (`wasm-bindgen 0.2.121`) |
| Rust → Wasm compile | `//rust:wasm` | `genrule` (`deterministic = True`) | `cargo build --offline --frozen --release --target wasm32-unknown-unknown` (`rustc 1.95.0` + `lld 21.1.8`) |
| Wasm → JS/TS bindings | `//bindings:pkg` | `genrule` (`deterministic = True`) | `wasm-bindgen-cli 0.2.121 --target web` (`invoice_wasm.{js,d.ts}`, `invoice_wasm_bg.wasm`) |
| Narrow ABI projection | `//bindings:dts` | `genrule` (`deterministic = True`) | Copies only `invoice_wasm.d.ts` so `tsc` depends solely on the TS ABI |
| TypeScript check + npm env | `//web:typecheck` | `npm_workspace` | `typescript 5.8.3` (`tsc --noEmit`), SHA-512-pinned `web/package-lock.json` |
| Web production bundle | `//web:bundle` | `npm_workspace` | `vite 6.3.5` (`vite build`), reusing `//web:typecheck[env]` |
| Bundled Wasm runtime test | `//web:runtime_test` | `command_test` | `node 22.22.3` (`node --test`) loading `dist/app.js` + `dist/assets/invoice_wasm_bg-*.wasm` |

No generated `.wasm`, `.js`, `.d.ts`, or `dist/` artifacts are committed to Git.
`examples/contracts-wasm/anneal.toml` declares `[[materialize]]` for
`//web:bundle` (so `anneal setup` populates `web/src/generated/` for editors)
and requires `//rust:core` (`test`), `//web:typecheck` (`check`), and
`//web:runtime_test` (`test`) whenever `//rust:wasm` is affected.

### Nix Toolchain Extension

Inspecting root `flake.nix` showed that `pkgs.rustc` (1.95.0) already ships
`rust-std-wasm32-unknown-unknown`, but the base `ANNEAL_TOOLCHAIN_MANIFEST`
omits `lld` (`wasm-ld`) and `wasm-bindgen-cli`. Without modifying root
`flake.nix`, [`examples/contracts-wasm/wasm-toolchains.nix`](../../examples/contracts-wasm/wasm-toolchains.nix)
builds a Tier-1 Nix manifest extending `ANNEAL_TOOLCHAIN_MANIFEST` with a
closure-complete `wasm-tools` toolchain (`lld 21.1.8` + `wasm-bindgen-cli
0.2.121`) from the exact same pinned nixpkgs revision in `flake.lock`.

## Method

[`scripts/contracts-wasm/run.py`](../../scripts/contracts-wasm/run.py) is an
opt-in runner (`--live`) that copies `examples/contracts-wasm` into a disposable
Git checkout under `target/contracts/wasm/` with a cold `ANNEAL_STORE_DIR=local`
store, runs the frozen `target/field/after/anneal` binary across six phases, and
then runs the exact same pinned native tools without Anneal across four matching
baseline scenarios:

1. **`clean`**: `anneal verify --full`, `setup --check` (expects `STALE`),
   `setup`, `setup --check` (expects `fresh`).
2. **`internal_change`**: refactors the private `apply_bps` helper in
   `rust/src/lib.rs` to use `u128` arithmetic with an explicit zero fast-path.
   This produces different `.wasm` bytecode while leaving the `#[wasm_bindgen]`
   TypeScript API byte-identical.
3. **`public_api_change`**: adds a new compatible `#[wasm_bindgen]` export
   `format_usd_cents(cents: u64) -> String`.
4. **`breaking_and_stale`**: leaves `web/src/generated/` holding the stale
   `public_api_change` copy on disk, renames `quote_line_total_cents` to
   `quote_line_total_v2` (updating Rust call sites and unit tests so Rust and
   `wasm-bindgen` both succeed), and runs `anneal verify`.
5. **`recovery`**: restores clean `rust/src/lib.rs` plus a trailing newline to
   trigger affected verification, then runs `setup` and verifies byte-for-byte
   restoration.
6. **`consumer_only_edit`**: edits `web/src/app.ts` only, verifying that all
   Rust, Wasm, and `wasm-bindgen` work is avoided.

All recorded JSONL evidence in [`contracts-wasm.jsonl`](contracts-wasm.jsonl) is
sanitized (no absolute paths, hostnames, `/nix/store` strings, or raw stderr
dumps) and independently verified by `--replay`.

## Results (Darwin arm64, rustc 1.95.0, lld 21.1.8, wasm-bindgen 0.2.121, TS 5.8.3, Vite 6.3.5, Node 22.22.3)

### Anneal Contract Phases

| Phase | Exit | Wall ms | Executed / Hits / Skipped | `//rust:wasm` | `//bindings:pkg` | `//web:typecheck` | `//web:bundle` | `//web:runtime_test` | `setup --check` before / after | `d.ts` sha | `wasm` sha |
| --- | ---: | ---: | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `clean` | 0 | 19,479 | 94 / 20 / 0 | exec | exec | exec | exec | 5/5 pass | 1 (`STALE`) / 0 | `d0d091b06d` | `4f031718a3` |
| `internal_change` | 0 | 15,761 | 10 / 104 / 0 | exec | exec | **local hit** | exec | 5/5 pass | 1 (`STALE`) / 0 | `d0d091b06d` | `2a815515d3` |
| `public_api_change` | 0 | 12,832 | 11 / 103 / 0 | exec | exec | exec | exec | 5/5 pass | 1 (`STALE`) / 0 | `326377cd67` | `819498ae35` |
| `breaking_and_stale` | 1 | 18,600 | 10 / 103 / 1 | exec (ok) | exec (ok) | **action_failed** | **action_failed** | skipped (`dependency_failed`) | 1 (`STALE`) / —† | `326377cd67`† | `819498ae35`† |
| `recovery` | 0 | 14,833 | 7 / 107 / 0 | exec | **local hit** | **local hit** | **local hit** | 5/5 pass | 1 (`STALE`) / 0 | `d0d091b06d` | `4f031718a3` |
| `consumer_only_edit` | 0 | 2,211 | 3 / 82 / 0 | local hit | local hit | exec | exec | 5/5 pass | 0 (`fresh`) / — | `d0d091b06d` | `4f031718a3` |

† During `breaking_and_stale`, `anneal setup` is intentionally not run. On disk,
`web/src/generated/` retains the stale `public_api_change` artifacts (still
exporting `quote_line_total_cents`), `anneal setup --check` reports `STALE`, and
Anneal still rejects the breaking graph in both `//web:typecheck` and
`//web:bundle` without being poisoned by the stale checkout copy.

### Key Behavioral Observations

- **Contract-level early cutoff on real Wasm bytecode change
  (`internal_change`):** Refactoring `apply_bps` genuinely changed
  `invoice_wasm_bg.wasm` (`4f031718a3` → `2a815515d3`), causing `//web:bundle`
  (Vite) and `//web:runtime_test` (Node) to re-run against the new Wasm binary.
  Because `//bindings:dts` emitted byte-identical `invoice_wasm.d.ts`
  (`d0d091b06d`), Anneal's content-addressed cutoff turned `//web:typecheck`
  (`tsc --noEmit`) into a `local` cache hit.
- **Public API evolution (`public_api_change`):** Adding `format_usd_cents`
  changed `invoice_wasm.d.ts` (`d0d091b06d` → `326377cd67`), invalidated
  `//web:typecheck` and `//web:bundle`, passed all 5 Node runtime tests, and
  reported `STALE` in `setup --check` until `anneal setup` wrote the new
  export to `web/src/generated/invoice_wasm.d.ts`.
- **Consumer-only failure containment (`breaking_and_stale`):** Renaming
  `quote_line_total_cents` passed all native Rust checks/tests (`//rust:core`:
  4/4 unit + 2/2 doc), Wasm compilation (`//rust:wasm`), and `wasm-bindgen`
  (`//bindings:pkg`), and failed strictly inside `//web:typecheck` and
  `//web:bundle` (`action_failed`), with `//web:runtime_test` skipped as
  `dependency_failed`.
- **Byte-for-byte deterministic recovery (`recovery`):** Recompiling clean
  `rust/src/lib.rs` (plus a trailing newline) with `--remap-path-prefix`
  reproduced the exact clean `invoice_wasm.wasm` bytes, making `//bindings:pkg`,
  `//bindings:dts`, `//web:typecheck`, and `//web:bundle` all `local` cache hits
  and restoring exact clean digests (`d0d091b06d`, `9cdc5428b7`, `4f031718a3`).

### Comparison Against Native Tool Work (Without Anneal)

| Scenario | Anneal wall ms | Native full pipeline wall ms | Native stage breakdown (ms) | Notes |
| --- | ---: | ---: | --- | --- |
| Clean cold build | **19,479** | 26,698 | `npm_ci` 3,112 + `cargo_test` 12,118 + `cargo_build_wasm` 8,383 + `wasm_bindgen` 48 + `tsc` 1,904 + `vite_build` 986 + `node_test` 147 | Anneal overlaps native Rust, Wasm compile, and npm fetch/install in parallel (**1.37× faster** cold). |
| Internal Rust change | 15,761 | **4,255** | `cargo_test` 1,148 + `cargo_build_wasm` 312 + `wasm_bindgen` 47 + `tsc` 1,820 + `vite_build` 795 + `node_test` 133 | Anneal saves `tsc` (1,820 ms) via `.d.ts` cutoff, but `genrule //rust:wasm` compiles all 12 crates cold into `$TMPDIR/target` (~10–12 s) because `cargo_workspace` lacks native `wasm32` cross-target caching. |
| Public API change | 12,832 | **3,917** | `cargo_test` 1,182 + `cargo_build_wasm` 329 + `wasm_bindgen` 27 + `tsc` 1,575 + `vite_build` 633 + `node_test` 171 | Same cold-`genrule` Cargo target overhead vs warm native `CARGO_TARGET_DIR`. |
| Consumer-only edit (`web/src/app.ts`) | **2,211** | 5,743 (full) / 4,479 (manual web-only) | Full: `cargo_test` 1,113 + `cargo_build_wasm` 296 + `wasm_bindgen` 35 + `tsc` 2,769 + `vite_build` 1,314 + `node_test` 216. Manual web-only: `tsc` 2,696 + `vite_build` 1,409 + `node_test` 374. | Anneal skips all Rust/Wasm/`wasm-bindgen` work automatically and overlaps `tsc` + `vite build` (**2.60× faster** than full native, **2.03× faster** than manual web-only). |

Peak scratch footprint across both the Anneal workspace (including its local
CAS store) and the native workspace was **468.1 MiB** (under the 1,434 MiB /
1.4 GiB budget) and was automatically removed after the run.

## Precise Limitations & Architectural Findings

1. **No first-class `wasm32-unknown-unknown` target in `cargo_workspace`:**
   Anneal's `cargo_workspace` rule currently builds only for the host platform
   (`dylib_filename` only models `.dylib`, `.so`, `.dll`, not `.wasm`).
   Integrating Rust → Wasm today requires pairing `cargo_workspace` (for native
   host tests) with a sealed `genrule` (`//rust:wasm`) and explicit `http_file`
   crate pins. Because `genrule` has no persistent warm Cargo target state,
   every Rust edit pays a full 12-crate cold Wasm compile (~10–12 s vs ~0.3 s
   in warm native Cargo). Adding first-class cross-target / `wasm32` support to
   `cargo_workspace` would eliminate both the manual `http_file` crate list and
   this incremental latency gap.
2. **Wasm linker and `wasm-bindgen-cli` absent from root `flake.nix`:**
   Root `flake.nix` includes `rust-std-wasm32-unknown-unknown` inside `rustc`,
   but omits `lld` (`wasm-ld`) and `wasm-bindgen-cli` from
   `ANNEAL_TOOLCHAIN_MANIFEST`. Until an optional Wasm devShell/manifest is
   added upstream, workspaces must extend the manifest externally (as done by
   `examples/contracts-wasm/wasm-toolchains.nix`).
3. **Node 22 execution rather than headless Chromium on macOS:**
   `//web:runtime_test` executes the real Vite-built `dist/app.js` and
   `dist/assets/invoice_wasm_bg-*.wasm` in Node 22 via `initSync`, rather than
   driving `dist/index.html` in a real browser, because Anneal's `browser_test`
   rule is Linux-only (requires private Linux network namespaces).
4. **Cold-store fixed-output network fetches:**
   A fresh store fetches 12 SHA-256-pinned `.crate` archives from
   `static.crates.io` and 65 SHA-512-pinned npm tarballs from
   `registry.npmjs.org` via Anneal's fixed-output fetchers. Re-runs against a
   warm store and all offline replay/unit tests require no network access.
5. **macOS Seatbelt enforcement posture:**
   Live runs on macOS execute under Anneal's `loud-best-effort` Seatbelt
   sandbox (enforced Linux namespace verification requires a Linux host).

## Reproduce & Verify

```sh
# Offline unit tests (no Anneal binary, Nix, or network required)
python3 -m unittest discover -s scripts/contracts-wasm -p 'test_*.py' -v

# Offline replay verification of sanitized evidence
python3 scripts/contracts-wasm/run.py --replay docs/benchmarks/contracts-wasm.jsonl

# Opt-in live run (inside nix develop; uses target/contracts/wasm scratch and cleans up)
nix develop --command python3 scripts/contracts-wasm/run.py \
  --live \
  --anneal target/debug/anneal \
  --out target/contracts/wasm/contracts-wasm.jsonl
```
