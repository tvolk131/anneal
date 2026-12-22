# Rust → Wasm → TypeScript → Vite Web Consumer

End-to-end Anneal contract workspace demonstrating a real Rust crate compiled to
`wasm32-unknown-unknown`, bound to TypeScript/JavaScript with upstream
`wasm-bindgen`, typechecked by TypeScript, bundled by Vite, and executed in
Node.js against the real Vite bundle and compiled `.wasm` binary.

## Pipeline & Pinned Tooling

| Stage | Target | Rule | Pinned Upstream Tooling |
| --- | --- | --- | --- |
| Native Rust verification | `//rust:core` | `cargo_workspace` | `rustc 1.95.0`, `cargo` (Nix `flake.lock`) |
| Offline Cargo crate pins | `//rust:crate_*`, `//rust:vendor` | `http_file`, `genrule` | 12 SHA-256-pinned crates matching `rust/Cargo.lock` (`wasm-bindgen 0.2.121`) |
| Rust → Wasm compile | `//rust:wasm` | `genrule` | `cargo build --offline --frozen --release --target wasm32-unknown-unknown` (`rustc 1.95.0` + `lld 21.1.8`) |
| Wasm → JS/TS bindings | `//bindings:pkg` | `genrule` | `wasm-bindgen-cli 0.2.121 --target web` (`invoice_wasm.{js,d.ts}`, `invoice_wasm_bg.wasm`) |
| Narrow ABI projection | `//bindings:dts` | `genrule` | Projects only `invoice_wasm.d.ts` for early-cutoff typechecking |
| TypeScript check + npm env | `//web:typecheck` | `npm_workspace` | `typescript 5.8.3` (`tsc --noEmit`), SHA-512-pinned `web/package-lock.json` |
| Web production bundle | `//web:bundle` | `npm_workspace` | `vite 6.3.5` (`vite build`), reusing `//web:typecheck[env]` |
| Runtime execution test | `//web:runtime_test` | `command_test` | `node 22.22.3` (`node --test`) executing `dist/app.js` + `dist/assets/invoice_wasm_bg-*.wasm` |

No generated `.wasm`, `.js`, `.d.ts`, or `dist/` files are committed to Git.
`anneal.toml` declares `[[materialize]]` for `//web:bundle` so `anneal setup`
mirrors `web/src/generated/` for editors and native IDE tooling, while
`[[verify.required]]` requires `//rust:core`, `//web:typecheck`, and
`//web:runtime_test` whenever `//rust:wasm` is affected.

## Toolchain Setup (Nix)

The repository's default `nix develop` shell ships `rustc 1.95.0` (including the
`wasm32-unknown-unknown` standard library) and `node 22.22.3`, but does not
include `lld` (`wasm-ld`) or `wasm-bindgen-cli` in the base manifest.
`wasm-toolchains.nix` extends the base `ANNEAL_TOOLCHAIN_MANIFEST` with a
closure-complete `wasm-tools` toolchain from the same nixpkgs revision pinned in
the repository's `flake.lock`:

```sh
nix develop --command sh -c '
  manifest=$(nix build --no-link --print-out-paths --impure \
    --file examples/contracts-wasm/wasm-toolchains.nix \
    --argstr baseManifest "$ANNEAL_TOOLCHAIN_MANIFEST")
  export ANNEAL_TOOLCHAIN_MANIFEST="$manifest"
  anneal --workspace-root examples/contracts-wasm verify --full
  anneal --workspace-root examples/contracts-wasm setup
  anneal --workspace-root examples/contracts-wasm setup --check
'
```

## Contract Properties Exercised

- **Internal Rust change (`apply_bps` refactor):** Re-compiles `.wasm` and
  re-bundles with Vite + re-runs Node tests against the new Wasm bytes, while
  `//bindings:dts` emits byte-identical `invoice_wasm.d.ts` and
  `//web:typecheck` (`tsc --noEmit`) hits Anneal's content-addressed cache.
- **Public API change (new `#[wasm_bindgen]` export):** Changes
  `invoice_wasm.d.ts`, invalidates `//web:typecheck` and `//web:bundle`, passes
  verification, and triggers `STALE` in `anneal setup --check` until repaired by
  `anneal setup`.
- **Stale / breaking artifact rejection:** Renaming an exported Rust function
  succeeds in `//rust:core`, `//rust:wasm`, and `//bindings:pkg`, but fails in
  `//web:typecheck` and `//web:bundle` even while `web/src/generated/` on disk
  still holds the stale pre-breaking bindings.
- **Recovery:** Restoring the Rust API restores passing verification and exact
  clean SHA-256 bytes across `invoice_wasm.d.ts`, `invoice_wasm.js`, and
  `invoice_wasm_bg.wasm`.
- **Consumer-only edit (`web/src/app.ts`):** Skips all Rust, Wasm, and
  `wasm-bindgen` compilation and runs only TypeScript, Vite, and Node tests.

## Known Limitations

1. **`cargo_workspace` host-only target:** Anneal's `cargo_workspace` rule does
   not currently support cross-compiling to `wasm32-unknown-unknown` (its
   `cdylib` naming only recognizes `.dylib`/`.so`/`.dll`). Consequently,
   `//rust:core` verifies native host tests via `cargo_workspace`, while
   `//rust:wasm` compiles `wasm32-unknown-unknown` via a sealed `genrule` backed
   by SHA-256-pinned `http_file` crates.
2. **External `wasm-tools` manifest:** Because root `flake.nix` omits `lld` and
   `wasm-bindgen-cli`, this example supplies `wasm-toolchains.nix` to extend
   `ANNEAL_TOOLCHAIN_MANIFEST`.
3. **Node.js Wasm runtime vs browser:** `//web:runtime_test` loads and executes
   the real Vite-built `dist/app.js` and `dist/assets/invoice_wasm_bg-*.wasm`
   inside Node 22 via `initSync` (macOS does not support Anneal's Linux-only
   `browser_test` network-namespace Chromium sandbox). `web/index.html` and
   `web/src/main.ts` remain browser-compatible and are bundled by Vite.
4. **First-time network fetches:** A cold store downloads 12 SHA-256-pinned
   `.crate` tarballs from `static.crates.io` and 65 SHA-512-pinned npm tarballs
   from `registry.npmjs.org` via Anneal's fixed-output fetchers; subsequent runs
   against the populated store are offline.
