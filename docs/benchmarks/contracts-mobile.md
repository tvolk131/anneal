# Mobile Native Core Contracts (`contracts-mobile`: Rust UniFFI → Swift & Kotlin)

A [separate Kotlin/JVM run](contracts.md#run-the-kotlin-consumer-on-a-host-jvm)
compiled the Android consumer and exercised the Rust library on macOS.
It reproduced the missing `urgent` argument and verified recovery. The
original Swift and managed run below records only its own tool availability.

Evidence and findings from integrating a shared Rust native core (`wallet-core`) with **UniFFI 0.32.1** Swift and Kotlin binding generation, ABI/packaging checks, and macOS host Swift compilation under Anneal.

- **Workspace:** [`examples/contracts-mobile/`](../../examples/contracts-mobile/README.md)
- **Opt-in runner:** [`scripts/contracts-mobile/run.py`](../../scripts/contracts-mobile/run.py)
- **Offline tests:** [`scripts/contracts-mobile/test_run.py`](../../scripts/contracts-mobile/test_run.py)
- **Recorded evidence:** [`docs/benchmarks/contracts-mobile.jsonl`](contracts-mobile.jsonl)

## Execution Boundary Separation

This integration strictly separates portable hermetic checks from macOS host-only compilation and unexecuted mobile device/platform targets:

| Layer | Status on Measured Host (`darwin/arm64`) | Scope & Tools Used |
| --- | --- | --- |
| **Managed hermetic (Anneal sandbox)** | **Executed & Passed** | `nix develop` + `target/field/after/anneal` (+ sibling `anneal-rustc-wrapper`). Compiles `//core:core` (`cdylib` + `rlib`, 4 Rust unit tests) and `//bindgen:bindgen` (`uniffi-bindgen` 0.32.1), generates Swift (`wallet_core.swift`, `wallet_coreFFI.h`, `wallet_coreFFI.modulemap`) and Kotlin (`uniffi/wallet_core/wallet_core.kt`) bindings via `genrule`, runs `//abi:abi` (5 tests: `cc -x c -std=c11 -Wall -Wextra -Werror -fsyntax-only`, `nm` exported symbol parity across `cdylib`/C header/Kotlin JNA, live `ctypes.CDLL` contract version & UniFFI API checksum verification, and Mach-O `LC_ID_DYLIB` `@rpath` relocatability check), runs `//ios:ios` (4 Swift contract/SwiftPM tests) and `//android:android` (4 Kotlin contract/Gradle/manifest tests), and builds deterministic `tar_pkg` and host XCFramework staging artifacts. |
| **Host-only consumer compilation & FFI runtime** | **Executed & Passed** (macOS `arm64` host only) | Apple `/usr/bin/swiftc` (`Apple Swift version 6.3.3`) invoked in a clean host environment (stripping Nix `DEVELOPER_DIR`/`SDKROOT`) compiles `ios/Sources/WalletApp/main.swift` + materialized `ios/generated/wallet_core.swift` + `wallet_coreFFI.modulemap`, links Anneal-built `libwallet_core.dylib`, and executes live Swift → Rust UniFFI calls (`api_version=1`, `display_total="USD 101.50"`, 3 typed `WalletError` round-trips). |
| **iOS device (`aarch64-apple-ios`)** | **Not executed** | Requires Xcode `iphoneos` SDK, `aarch64-apple-ios` rustup target, and physical iOS device (host has Command Line Tools only). |
| **iOS Simulator (`aarch64-apple-ios-sim`)** | **Not executed** | Requires Xcode `iphonesimulator` SDK, `xcodebuild -create-xcframework`, and CoreSimulator. |
| **Kotlin / JVM host runtime** | **Passed in a [separate run](contracts-kotlin.json)** | The original run skipped the JVM. With Kotlin 2.3.21, JDK 21 and JNA 5.14.0 the host consumer called Rust, rejected the breaking edit at compile time and passed again after recovery. |
| **Android device / emulator (`aarch64-linux-android`)** | **Not executed** | Requires Android NDK, Android SDK, Gradle, and emulator/ADB device. |

## Lifecycle Verification Results

Measured on macOS `arm64` using `target/field/after/anneal` (with sibling `anneal-rustc-wrapper`) via `nix develop --command python3 scripts/contracts-mobile/run.py --anneal target/debug/anneal --out docs/benchmarks/contracts-mobile.jsonl`. Peak disposable scratch usage under `target/contracts/mobile`: **591,140,666 bytes (~563.8 MiB)** (well below the 1.3 GiB cap, cleaned up automatically on exit).

| Phase | Edit to `core/src/lib.rs` | `anneal verify` | Mode | Wall (ms) | Executed / Local Hits | `setup --check` (before → after) | Early Cutoff / Drift | Swift / Kotlin SHA-256 (prefix) | Host `swiftc` Compile / Run |
| --- | --- | --- | --- | ---: | ---: | --- | --- | --- | --- |
| `clean` | None (initial checkout) | `0` (pass) | `full` | 147,516 | 91 / 162 | `1` (STALE) → `0` | Initial materialization | `254c90d93df8` / `89add860e8ba` | `0` (1,314 ms) / `0` (113 ms, `ok=true`) |
| `cutoff` | Crate doc comment edit | `0` (pass) | `affected` | 18,440 | 9 / 241 | `0` (fresh) | `//ios:ios`, `//android:android`, `//packaging:ios_bindings_bundle`, `//packaging:android_bindings_bundle`, `//bindgen:bindgen` all **local cache hits** | `254c90d93df8` / `89add860e8ba` (byte-identical) | `0` (1,444 ms) / `0` (177 ms, `ok=true`) |
| `positive` | Add exported `estimate_fee_bps` | `0` (pass) | `affected` | 11,949 | 13 / 237 | `1` (STALE) → `0` | Bindings regenerated with `estimateFeeBps`; all 17 test cases pass | `25dc1e154e94` / `ce43ec39d1ff` (both updated) | `0` (1,283 ms) / `0` (110 ms, `ok=true`) |
| `breaking` | Add required `urgent: bool` param to `quote_transfer` | `1` (fail) | `affected` | 10,473 | 13 / 237 | `1` (STALE) | `//core:core`, `//bindings:*`, `//abi:abi` pass; **only `//ios:ios` and `//android:android` fail** | `56a5f418c832` / `0fc2cf1d06ac` | `1` (376 ms): `error: missing argument for parameter 'urgent' in call` |
| `recovery` | Revert + trailing newline | `0` (pass) | `affected` | 9,357 | 8 / 242 | `1` (STALE) → `0` | Restored clean binding bytes; downstream consumers hit cache | `254c90d93df8` / `89add860e8ba` (matches `clean`) | `0` (1,506 ms) / `0` (143 ms, `ok=true`) |

## Key Engineering Findings

1. **Mach-O `LC_ID_DYLIB` sandbox path leakage breaks downstream Swift linking unless pinned to `@rpath`:**
   Compiling a Rust `cdylib` inside an ephemeral Anneal sandbox on macOS causes `rustc` to embed the sandbox path (`.../.anneal/local/sandboxes/<id>/target/debug/deps/libwallet_core.dylib`) as `LC_ID_DYLIB`. Downstream `swiftc` binaries link without error but crash at launch under `dyld`. Adding a 4-line `core/build.rs` emitting `cargo:rustc-cdylib-link-arg=-Wl,-install_name,@rpath/libwallet_core.dylib` on Apple targets eliminates the sandbox path completely and is verified hermetically in `//abi:abi`.
2. **Isolating `//bindgen:bindgen` from `//core:core` keeps UniFFI codegen fast across core edits:**
   Splitting `uniffi-bindgen` (74 locked crates) into its own `cargo_workspace` means `core/` edits never recompile `uniffi-bindgen` (`//bindgen:bindgen` stayed a `local` cache hit across `cutoff`, `positive`, `breaking`, and `recovery`), while Anneal's shared `rustc` cache reuses overlapping crates (`uniffi_core`, `uniffi_macros`, `syn`, `serde`, `toml`, etc.) during the initial cold build.
3. **True Anneal early cutoff across UniFFI binding generation:**
   Because `//ios:ios`, `//android:android`, `//packaging:ios_bindings_bundle`, and `//packaging:android_bindings_bundle` depend on `//bindings:swift` / `//bindings:kotlin` rather than `//core:core` directly, editing a doc comment in `core/src/lib.rs` rebuilds `libwallet_core.dylib` and re-runs `uniffi-bindgen`, emits byte-identical Swift and Kotlin bindings, and produces Anneal local cache hits on all 4 downstream binding consumers while `anneal setup --check` remains fresh (`0`).
4. **Native compiler parity (`swiftc`) vs. Nix `DEVELOPER_DIR`/`SDKROOT`:**
   Inside `nix develop`, Nix exports `DEVELOPER_DIR` and `SDKROOT` pointing to a minimal macOS SDK closure without Swift, causing `/usr/bin/swiftc` to fail with `tool 'swiftc' not found`. Running the opt-in host `swiftc` check with a clean macOS host environment (`PATH=/usr/bin:/bin:/usr/sbin:/sbin`, stripping Nix wrappers) cleanly isolates the host Swift toolchain from Anneal's hermetic Nix closure and confirmed exact compiler parity on the `breaking` edit (`missing argument for parameter 'urgent' in call`).

## Reproduction & Offline Verification

Run the offline unit and evidence-replay tests (requires only `python3`, no Anneal binary, Nix shell, or Swift/Kotlin toolchain):

```sh
python3 -m unittest discover -s scripts/contracts-mobile -p 'test_*.py' -v
python3 scripts/contracts-mobile/run.py --replay docs/benchmarks/contracts-mobile.jsonl
```

Re-run the full live opt-in lifecycle suite inside `nix develop` (add `--no-host-swift` on non-macOS hosts or to skip host `swiftc`):

```sh
nix develop --command python3 scripts/contracts-mobile/run.py \
  --anneal target/debug/anneal \
  --out docs/benchmarks/contracts-mobile.jsonl
```
