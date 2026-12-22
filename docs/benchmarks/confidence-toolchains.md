# Toolchain correctness and non-Nix portability (2026-12-17)

Evidence for [Identity and portability](../toolchains.md#identity-and-portability)
and Cargo compatibility known gaps [1 and 4](../cargo-compatibility.md#known-gaps).
Runner:
[`scripts/confidence-toolchains/confidence.py`](../../scripts/confidence-toolchains/confidence.py),
which reuses the fixture and native-Cargo differential from
[`scripts/architecture-compat`](../../scripts/architecture-compat/).
Evidence: [`confidence-toolchains.jsonl`](history.zip) (9 rows,
macOS 27.2.1 arm64). The [separate Cargo matrix](history.zip "ZIP member confidence-compat.jsonl") also
exercised the Nix-built wrapper with five pinned non-Nix Rust toolchains
on Linux arm64. It did not repeat the library swap on Linux.

Binary under test: a debug `anneal` built in `nix develop` from the working
tree (`anneal_sha256` in each row). Its sibling `anneal-rustc-wrapper` is the
Nix-linked dev build: it loads `/nix/store/…/libiconv.2.dylib`, which
re-exports `libcharset.1.dylib`. No check passes `--wrapper`, so every
Cargo action ran under that wrapper. Compiler: rustup's
`1.99.1-aarch64-apple-darwin`, a non-Nix local root, cloned with APFS
`clonefile` for the checks that modify it.

## Summary

| Check | Result | What it shows |
| --- | --- | --- |
| `wrapper` | pass, 7 actions, matches native Cargo | The Nix-linked wrapper now starts in the sandbox under a non-Nix toolchain. Before the fix, every action failed with `wrapper-closure-outside-sandbox` (gap 1). |
| `library-swap` | 5/5 steps pass | Same-path, library-only replacement invalidates results. Rename-over of `librustc_driver` with identical bytes re-ran 7 actions. A corrupted `libstd` rlib failed exactly as native Cargo does; restoring it re-ran and passed. A no-op ran 0 actions. |
| `abi-identity` | pass | Identity has `abi_sdk=macosx26.5@25F70`, `abi_ld=uuid:e310e66b…`, `abi_clang=uuid:777bdc46…` and `tree=407:…`, is stable across resolutions, and changes with `DEVELOPER_DIR`. |
| `path-stability` | pass (finding: not byte-identical) | Same compiler at two root paths: 6/6 tests pass for both, but the probe binaries differ. See below. |
| `fresh-setup` | pass | Empty `HOME`, no Nix manifest: `doctor` → `sync --apply` → `provision --apply` (13.4 s, network) → `doctor` exit 0 → `anneal test`, 6 cases. |

### Library swap, step by step

| Step | Change to the local root | Actions executed | Anneal | Native Cargo |
| --- | --- | --- | --- | --- |
| cold | none | 7 | ok | ok |
| noop | none | 0 | ok | — |
| driver-replaced-same-path | `lib/librustc_driver-*.dylib` renamed over with the same bytes (new inode and ctime) | 7 | ok | — |
| std-corrupted | `lib/rustlib/aarch64-apple-darwin/lib/libstd-*.rlib` renamed over with junk | 4 | fails, E0463 | fails |
| std-restored | original `libstd` bytes renamed back | 7 | ok | ok |

Before this change the identity stat'ed only tool executables (`bin/cargo`,
`bin/rustc`). The last three steps would have reused cached results: the
corrupted step would have *passed* from cache. This follows from the identity
code; no binary from before the change was run. The `std-corrupted` row's
`setup_failure=dynamic-library-unreachable` is the compat classifier's label
for the failing proc-macro load message, the same failure native Cargo
reports.

### Path stability finding

The two probe binaries differ (`probe_sha256` in the row), and both contain
their own root path. `nm -a` shows `N_OSO` debug-map entries such as
`…/roots/path-a/lib/rustlib/aarch64-apple-darwin/lib/libstd-*.rlib`; after
`strip -S` they still differ in size, `LC_UUID` and code signature. So:

- Test results do not depend on the root path; cache keys for pinned
  toolchains rightly exclude it.
- On macOS, debug binaries restored from a cache populated under another
  toolchain-cache path carry the other path in their debug map. Debuggers then
  look for the rlibs at the other path. Workspace paths behave the same way
  today. Candidate fix: `-Wl,-oso_prefix`.
- Linux: expected identical, unverified. Run the check on Linux to confirm.

### Fresh setup, step by step

| Step | Exit | Notes |
| --- | --- | --- |
| `toolchain doctor --json` | 1 | `toolchain_missing`, as expected before pinning |
| `toolchain sync --json` | 0 | dry run |
| `toolchain sync --apply --only rust --json` | 0 | writes the 1.99.1 preset |
| `toolchain provision --apply rust --json` | 0 | 13.4 s, downloads and verifies the components |
| `toolchain doctor --json` | 0 | no diagnostics |
| `anneal test` | ok | 6 cases |

The first run of this check found a doctor bug. After provisioning, doctor
exited 1 with ``error[pinned_tools_missing]: pinned in anneal.toml, but `tools`
does not declare: xcrun`` and suggested re-running `sync`, which writes the
same preset again. The resolver already supplies `cc` and `xcrun` from the
`rust-linker` ABI, so `anneal test` passed regardless. Doctor now agrees
(`crates/anneal-cli/src/toolchain_cmd/provider.rs`), and
`crates/anneal-cli/tests/confidence_toolchains.rs` pins the behaviour.

## Packaged wrapper

A separate integration check built the flake's `anneal-rustc-wrapper`
package for macOS arm64 and Linux arm64. Both binaries started and invoked
a test command. On macOS, `otool -L` listed only libSystem. On Linux,
`readelf -lW` found no interpreter and `readelf -dW` found no shared-library
dependencies. Initially the Linux build placed static libc on the host
link path, and a proc-macro2 build script crashed. Passing the library
search path only to target crates fixed that build.

## Not measured

- **Linux host changes.** The matrix exercises the ELF loader under
  non-Nix toolchains. It does not measure an in-place Linux linker swap,
  SDK or compiler path stability, or the x86_64 package.
- **A real SDK or Command Line Tools swap.** `xcrun` refuses a synthetic
  `DEVELOPER_DIR`, and changing the installed SDK needs root. Unit tests cover
  a synthetic CLT layout (SDK symlink retarget, `ld` replacement, `SDKROOT`
  override). This check covers the real identity and its response to
  `DEVELOPER_DIR`.

## Reproduce

```sh
# Build (shared target) and clone the binaries into scratch.
nix develop "$PWD/target/virtualization/dev-profile" --command \
  cargo build --locked --offline -j2 -p anneal-cli -p anneal-rustc-wrapper
T=target/confidence/toolchains; mkdir -p $T/bin
cp -c target/debug/anneal target/debug/anneal-rustc-wrapper $T/bin/   # cp --reflink=auto on Linux

# Offline checks. --root is any non-Nix Rust sysroot (a rustup toolchain dir).
# macOS default: ~/.rustup/toolchains/1.99.1-aarch64-apple-darwin
nix develop "$PWD/target/virtualization/dev-profile" --command \
  python3 -B scripts/confidence-toolchains/confidence.py run \
    --anneal $T/bin/anneal --root "$RUST_ROOT" \
    --scratch $T/run --out $T/results.jsonl
# Plus the network check:
#   ... run --check fresh-setup --anneal $T/bin/anneal --scratch $T/run --out $T/results.jsonl
nix develop "$PWD/target/virtualization/dev-profile" --command \
  python3 -B scripts/confidence-toolchains/confidence.py report $T/results.jsonl
rm -rf $T

# Focused tests.
nix develop "$PWD/target/virtualization/dev-profile" --command \
  cargo test --locked --offline -j2 -p anneal-rules --lib toolchain::
nix develop "$PWD/target/virtualization/dev-profile" --command \
  cargo test --locked --offline -j2 -p anneal-exec --lib rustc_cache::tests::wrapper_closure
nix develop "$PWD/target/virtualization/dev-profile" --command \
  cargo test --locked --offline -j2 -p anneal-cli --test confidence_toolchains --test toolchain
```

On Linux, `RUST_ROOT` must be a non-Nix toolchain, e.g.
`~/.rustup/toolchains/1.99.1-x86_64-unknown-linux-gnu`. If the check is
working, the `wrapper` row shows `wrapper_nix_linked: true` with `ok: true`.
To build the flake's portable wrapper:
`nix build .#anneal-rustc-wrapper && readelf -l result/bin/anneal-rustc-wrapper | grep -c interpreter`
(expect 0).
