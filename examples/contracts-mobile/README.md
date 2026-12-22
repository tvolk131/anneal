# Mobile Native Core → Swift & Kotlin Contracts (`contracts-mobile`)

A [separate Kotlin/JVM run](../../docs/benchmarks/contracts.md#run-the-kotlin-consumer-on-a-host-jvm)
compiled the Android consumer and exercised the Rust library on macOS.
It reproduced the missing `urgent` argument and verified recovery. The
original Swift and managed run below records only its own tool availability.

A shared Rust native library (`wallet-core`) exported to Swift (iOS/macOS) and Kotlin (Android) via **UniFFI 0.32.1** proc-macro library mode, orchestrated by Anneal.

## Dependency Graph

- `//core:core` (`cargo_workspace`) — compiles `wallet-core` (`cdylib` + `rlib`) and runs Rust unit tests.
- `//bindgen:bindgen` (`cargo_workspace`) — builds `uniffi-bindgen` 0.32.1 once and caches it independently of `core/` edits.
- `//bindings:swift` (`genrule`, deterministic) — runs `uniffi-bindgen generate --library <cdylib> --crate wallet_core --language swift --no-format` to emit `wallet_core.swift`, `wallet_coreFFI.h`, and `wallet_coreFFI.modulemap`.
- `//bindings:kotlin` (`genrule`, deterministic) — runs `uniffi-bindgen generate --library <cdylib> --crate wallet_core --language kotlin --no-format` to emit `uniffi/wallet_core/wallet_core.kt`.
- `//abi:abi` (`command_test`) — checks `wallet_coreFFI.h` with `cc -x c -std=c11 -Wall -Wextra -Werror -fsyntax-only`, checks `nm` exported symbol parity across the Rust `cdylib`, Swift C header, and Kotlin JNA interface, and loads the compiled `cdylib` via `ctypes.CDLL` to assert live contract version and UniFFI API checksum parity.
- `//ios:ios` (`command_test`) — checks generated Swift bindings against `Sources/WalletApp/main.swift` and `Package.swift`. Depends only on `//bindings:swift` so byte-identical binding regeneration hits Anneal's early-cutoff cache.
- `//android:android` (`command_test`) — checks generated Kotlin bindings against `WalletClient.kt`, `build.gradle.kts`, and `AndroidManifest.xml`. Depends only on `//bindings:kotlin` for early cutoff.
- `//packaging:ios_bindings_bundle`, `//packaging:android_bindings_bundle` (`tar_pkg`), and `//packaging:host_xcframework_staging` (`genrule`) — deterministic packaging/staging archives.

## Managed vs. Host-Only vs. Device Execution

| Layer | Where it runs | What it proves |
| --- | --- | --- |
| Managed hermetic (`anneal verify --full`) | Anneal sandbox (`nix develop`, portable macOS/Linux) | Rust build & unit tests, real UniFFI 0.32.1 Swift & Kotlin codegen, C11 header compile check, `nm` symbol + live `ctypes` checksum parity, Swift & Kotlin consumer contract checks, deterministic packaging bundles |
| Host-only consumer compile & FFI runtime | macOS arm64 host (`swiftc` + `anneal setup`, opt-in runner) | Real `swiftc` compiles `ios/Sources/WalletApp/main.swift` + materialized `ios/generated/wallet_core.swift` + `wallet_coreFFI.modulemap`, links `libwallet_core.dylib`, and executes live Swift → Rust UniFFI calls (and rejects breaking changes with a real Swift compiler error) |
| Device / mobile platform execution | **Not executed on this host** | iOS device/simulator (`aarch64-apple-ios`, `aarch64-apple-ios-sim`, Xcode `xcodebuild -create-xcframework`) and Android/JVM (`kotlinc`, JDK/JNA, Android NDK/SDK/Gradle/emulator) require platform SDKs absent from this machine |

## Quickstart

Inside `nix develop`:

```sh
cd examples/contracts-mobile
anneal verify --full
anneal setup
anneal setup --check
```

For the full lifecycle verification (clean, cutoff, compatible edit, breaking edit, recovery, plus optional macOS host `swiftc` consumer compile & FFI execution), use the opt-in runner from the repository root:

```sh
nix develop --command python3 scripts/contracts-mobile/run.py --anneal target/debug/anneal
```
