# Toolchains

Anneal resolves toolchains explicitly so builds and cache keys stay reproducible across checkouts, developers, and CI runners. Toolchains are never discovered from your ambient `PATH` unless you explicitly opt in to local-only host mode.

## Resolution tiers

Anneal checks three tiers in strict precedence order:

1. **Nix manifest (`ANNEAL_TOOLCHAIN_MANIFEST`)** — closure-complete `/nix/store/...` roots and declared environment variables (the default inside `nix develop`). Takes precedence over same-named entries in `anneal.toml`.
2. **Workspace `anneal.toml` (`[toolchains.<name>]`)** — SHA-256 hash-pinned archives, multi-component sysroots (such as official Rust `rustc` + `cargo` + `rust-std` tarballs), or explicit local tool `root` directories. Pinned archives unpack atomically into the content-addressed toolchain cache (`ANNEAL_TOOLCHAIN_CACHE` → `$XDG_CACHE_HOME/anneal/toolchains` → `$HOME/.cache/anneal/toolchains` → `<workspace>/.anneal/local/toolchains`) and carry portable identities (`archive:<sha256>;platform=<os>-<arch>;...`) that do not include workspace paths.
3. **Explicit local-only host opt-in** — `--host-toolchains`, `ANNEAL_HOST_TOOLCHAINS=1`, or `[toolchains] provider = "host"` in `anneal.toml`. Host-probed toolchains always carry a `host:` identity prefix, are structurally capped at `CacheTier::Local`, are rejected under `--require-enforced`, and are never accepted by `anneal toolchain provision`.

When `anneal.toml` declares pinned toolchains without an explicit `[toolchains.posix-runtime]` entry (and without `provider = "host"`), Anneal resolves minimal base POSIX utilities strictly from `/bin` and `/usr/bin` (`sys-posix:` identity).

## Recommended adoption workflow

Every planning command defaults to read-only inspection with zero network calls, zero file writes, and zero project script execution.

### 1. Inspect required toolchains and active providers

Start with `anneal toolchain doctor` for a setup plan. The command works
even if Anneal cannot load the workspace configuration. It exits 1 for
errors such as a stale manifest, a missing provider or an unsupported host
platform. A mismatch inferred from a version hint alone is a warning.

For automation, inspect `anneal toolchain doctor --json`. Each diagnostic
has a stable `code`, a severity and proposed steps. Check each step's
`effect` before acting. The command itself installs nothing, and its
`plan` excludes host trust. Run `anneal toolchain status` for the full
inventory of providers and inferred requirements.

```sh
anneal toolchain status
anneal toolchain status --json
```

`status` discovers required toolchains from:

- **Declared targets** in `BUILD` / `BUILD.anneal` (`cargo_workspace` including `native_libs`, `npm_workspace`, `pnpm_workspace`, `python_workspace`, `nickel_eval`, and `toolchains = [...]` on `genrule` / `command_test`).
- **Native repository manifests** up to depth 2 (`Cargo.toml`, `package.json` with `pnpm-lock.yaml` or `package-lock.json`, `pyproject.toml` with `uv.lock` or `[tool.uv]`, `go.mod`, and `*.ncl`).
- **Repository version-pin files** (`rust-toolchain.toml`, `rust-toolchain`, `.node-version`, `.nvmrc`, `package.json` `packageManager`, `pyproject.toml` `[tool.uv].required-version` and `[project].requires-python`, `.python-version`, `go.mod` `toolchain`/`go`, `.tool-versions`, and `mise.toml` / `.mise.toml`).

Scanning is bounded (depth ≤ 2, capped directory count, 1 MiB file read cap), never follows symlinks, and skips nested Anneal workspaces (subdirectories with their own `anneal.toml`).

### 2. Plan non-destructive pins (dry-run default)

```sh
anneal toolchain sync
anneal toolchain sync --json
```

By default, `anneal toolchain sync` (or `anneal toolchain sync --dry-run`) makes **no network requests** and **writes no files**. It classifies every discovered toolchain into one of three groups:

- **Planned pins (`plan`)** — supported built-in presets with a single unambiguous exact `X.Y.Z` version hint that are not yet satisfied by Tier 1 (`ANNEAL_TOOLCHAIN_MANIFEST`) or already configured in `anneal.toml`.
- **Already satisfied / preserved (`skipped`)** — toolchains already provided by `ANNEAL_TOOLCHAIN_MANIFEST` or already declared in `anneal.toml` (preserved non-destructively unless `--update` is passed).
- **Manual action required (`manual`)** — floating version specs (such as `channel = "stable"`, `22`, `>=0.6`, or `go 1.24`), conflicting exact version pins across files, missing version hints, or toolchains without a built-in upstream preset (such as `python` or custom `BUILD` toolchains).

To plan `anneal.toml` pins even while working inside `nix develop`, pass `--ignore-nix`:

```sh
anneal toolchain sync --ignore-nix
```

To target specific toolchains or platforms:

```sh
anneal toolchain sync --only rust,node --platforms macos-aarch64,linux-x86_64
```

### 3. Explicitly apply pins to `anneal.toml`

```sh
anneal toolchain sync --apply
anneal toolchain sync --apply --platforms macos-aarch64,linux-x86_64
anneal toolchain sync --apply --update          # also refresh existing anneal.toml entries
anneal toolchain sync --apply --provision       # pin and pre-fetch into the local cache
anneal toolchain sync --apply --json
```

When `--apply` is passed:

- Anneal refuses to write through a symlinked or non-regular `anneal.toml` **before** making any network request.
- Official upstream release checksum manifests are resolved for all planned presets before writing; if any manifest fails or omits checksums, `anneal.toml` is left untouched.
- Existing unrelated sections (`[settings]`, `[[materialize]]`, `[[verify.native]]`, other `[toolchains.*]` entries) are preserved and updated atomically via temp-file rename.
- If no pins need updating, `anneal.toml` is not rewritten.

### 4. Pre-fetch and verify pinned toolchains for offline builds

```sh
anneal toolchain provision                 # dry-run cache inspection (default)
anneal toolchain provision --json
anneal toolchain provision --apply         # download, SHA-256-verify, and unpack all anneal.toml entries
anneal toolchain provision --apply node uv # provision specific toolchains only
```

`provision --apply` resolves and unpacks each declared toolchain using Anneal's existing trusted rule toolchain machinery (without creating or modifying `<workspace>/.anneal/`), verifies SHA-256 digests, enforces `!is_host_probed()`, and prints each resolved portable identity. Once provisioned, subsequent builds reuse the unpacked cache offline with identical cache keys.

## Manual pinning subcommands

### `anneal toolchain add`

Resolve an official upstream release checksum manifest directly for a single preset:

```sh
anneal toolchain add rust 1.85.0
anneal toolchain add node 22.14.0 --platforms macos-aarch64,linux-x86_64
anneal toolchain add uv 0.6.6 --dry-run --json
```

Supported built-in presets and their upstream checksum manifests:

| Preset | Upstream checksum source | Env override for mirrors/tests |
| --- | --- | --- |
| `rust` | `channel-rust-<version>.toml` (`rustc`, `cargo`, `rust-std` components) | `ANNEAL_RUST_DIST_BASE` |
| `node` | `v<version>/SHASUMS256.txt` | `ANNEAL_NODE_DIST_BASE` |
| `pnpm` | `SHASUMS256.txt` | `ANNEAL_PNPM_DIST_BASE` |
| `go` | Go download JSON (`?mode=json&include=all`) | `ANNEAL_GO_DIST_URL` |
| `uv` | `<archive>.sha256` sidecars | `ANNEAL_UV_DIST_BASE` |
| `nickel` | `<asset>.sha256` sidecars | `ANNEAL_NICKEL_DIST_BASE` |

Supported preset platforms: `macos-aarch64`, `macos-x86_64`, `linux-x86_64`, `linux-aarch64`.

All presets strictly require an official upstream checksum manifest or sidecar. If an upstream release omits a checksum file, Anneal refuses unverified binary downloads and directs you to verify the SHA-256 out-of-band and pin it with `anneal toolchain pin ... --sha256 <HEX>`.

### `anneal toolchain pin`

Pin a custom archive or single executable binary into `anneal.toml`:

```sh
anneal toolchain pin mytool https://example.invalid/mytool-1.0.tar.gz \
  --sha256 <64-hex-sha256> \
  --platform linux-x86_64 \
  --strip-prefix mytool-1.0 \
  --tool mytool=bin/mytool
```

Add `--dry-run` (and optionally `--json`) to download and verify the hash without modifying `anneal.toml`.

## Ecosystem notes

- **Python (`python_workspace`)**: Requires both `python` (`python3`) and `uv` (`uv`). `uv` is a supported built-in preset (`anneal toolchain add uv <version>`). `python` has no built-in archive preset to avoid speculative interpreter downloads; supply it via `ANNEAL_TOOLCHAIN_MANIFEST` (Nix) or configure `[toolchains.python]` with a local immutable `root` or `anneal toolchain pin python <url> --sha256 <HEX> --tool python3=bin/python3`. See [Python workspaces with uv](python.md#toolchains).
- **pnpm (`pnpm_workspace`)**: `pnpm_workspace` resolves both `node` and `pnpm` from the `node` toolchain (`ANNEAL_TOOLCHAIN_MANIFEST`, or `[toolchains.node]` declaring `pnpm`). Running `anneal toolchain add pnpm <version>` pins a standalone `[toolchains.pnpm]` entry useful for `genrule` / `command_test` targets. Run `anneal doctor <target>` to verify `pnpm_workspace` resolution and `packageManager` version alignment.
- **Rust (`cargo_workspace`)**: Pinned `[toolchains.rust]` sets `host_abi = "rust-linker"`, which mounts the platform linker (`/usr/bin/cc`) and SDK (`DEVELOPER_DIR` on macOS) into the sandbox while keeping the Rust compiler components hash-pinned. Note that on macOS, `cargo_workspace` also resolves `xcrun` from the `rust` toolchain; inside `nix develop`, `ANNEAL_TOOLCHAIN_MANIFEST` supplies the full `rust` closure automatically.

## Identity and portability

A toolchain's identity is part of every action key that uses it. If anything
that can change an action's output is left out of the identity, Anneal can
return a stale result.

### Local roots

A `[toolchains.<name>]` entry with a `root`, or with absolute tool paths, is
not content-addressed. Its identity records each tool's path and file
metadata (`stat=`), and a `tree=` fingerprint of the directories the compiler
loads from:

- `lib/` and `libexec/` under the root. For an absolute tool such as
  `/opt/rust/bin/rustc`, the prefix is `/opt/rust`. `/` and `/usr` are never
  used as prefixes.
- `lib/rustlib/<target>/lib`, `…/bin` and `…/bin/gcc-ld` for every target.

Each directory is read one level deep. Every entry contributes its name, its
type, and its device, inode, size, modification time, change time and mode.
A symlink also contributes its target and the target's metadata. No file is
read and no toolchain program runs. Every entry counts, so a multi-target
sysroot with thousands of rlibs is fully covered; rustup 1.99.1 on macOS has
407 entries (`tree=407:…`). In practice this means:

- A same-path upgrade that touches only libraries invalidates results. This
  covers `rustup` replacing `librustc_driver-*.so`/`.dylib`, a package manager
  renaming over `libstd-*.rlib`, or an in-place edit.
- Files elsewhere in the root, such as `share/doc`, do not change the identity.
- **Not covered:** a change made while an action runs, and a change that
  restores every metadata field, including the change time (`ctime`), which
  only root can reset. Use immutable, exact-version directories, pinned
  archives or Nix where this matters.

Pinned archives skip `tree=`: their identity is the archive digest, and the
unpacked cache directory is trusted after the digest check.

### Host linker and SDK (`host_abi = "rust-linker"`)

Pinned Rust links with the host's `cc`, so the host linker is part of the
identity. This applies to pinned, local and `host:` toolchains alike:

| Platform | Identity part | Source |
| --- | --- | --- |
| macOS | `abi_sdk=<CanonicalName>@<ProductBuildVersion>` | `SDKSettings.json` and `System/Library/CoreServices/SystemVersion.plist` in `SDKROOT`, else `<DEVELOPER_DIR>/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk` or `<DEVELOPER_DIR>/SDKs/MacOSX.sdk` |
| macOS | `abi_ld=uuid:…`, `abi_clang=uuid:…` | Mach-O `LC_UUID` of `ld` and `clang` in the developer directory's toolchain (SHA-256 if no UUID) |
| macOS | `abi_developer_dir=missing` | No `DEVELOPER_DIR` and `xcode-select -p` failed |
| Linux | `abi_cc=…`, `abi_ld=…` | SHA-256 of `/usr/bin/cc` and `/usr/bin/ld` |

`DEVELOPER_DIR` comes from the toolchain's `env`, then the environment, then
`xcode-select -p`. Example macOS identity suffix:
`host_abi=rust-linker;abi_sdk=macosx26.5@25F70;abi_ld=uuid:e310…;abi_clang=uuid:777b…`.

Consequences:

- A Command Line Tools or Xcode update, an `xcode-select --switch`, or a new
  `DEVELOPER_DIR` gives the pinned toolchain a new identity, and Rust actions
  run again. Previously these reused objects linked against the old SDK.
- Machines can share pinned Rust results only when their SDK and linker builds
  match. That is the correct boundary, because the linked binaries differ.
- **Not covered on Linux:** glibc, crt objects and `libgcc`. A distribution
  update that changes only those keeps the identity. Use the Nix tier or a
  container image to cover them.

`anneal toolchain doctor` knows that this ABI supplies `cc`, and `xcrun` on
macOS, so a preset written by `toolchain sync --apply` is not reported as
missing them.

### The compiler cache wrapper

Cargo actions run `anneal-rustc-wrapper` inside the sandbox. A wrapper built
in `nix develop` loads libraries from `/nix/store`: `libiconv` and
`libcharset` on macOS, and the Nix glibc loader and its libraries on Linux.
Under a non-Nix project toolchain those files used to be invisible, and every
Cargo action failed with `wrapper-closure-outside-sandbox`.

Anneal now reads the wrapper's loader records and exposes exactly the
non-system files it needs. Each is a single read-only file at its host path,
never a directory. The records it follows:

- **Mach-O:** `LC_LOAD_DYLIB` and its weak, re-export, lazy and upward forms,
  with `@rpath`, `@loader_path` and `@executable_path`.
- **ELF:** `PT_INTERP`, `DT_NEEDED`, `DT_RPATH` and `DT_RUNPATH`, with
  `$ORIGIN`.

The closure is capped at 256 files. It is empty for a release or portable
wrapper.

The flake's `anneal` package installs a portable wrapper
(`packages.anneal-rustc-wrapper`). The build fails if one remains dependent on
the store:

- **Darwin:** linked with `-Wl,-dead_strip_dylibs`, so it loads only
  `/usr/lib/libSystem.B.dylib`.
- **Linux:** a static glibc executable with no program interpreter.

### Stable toolchain paths

Pinned identities exclude the unpack directory, so two machines with
different `ANNEAL_TOOLCHAIN_CACHE` paths share keys. The `path-stability`
check builds the same compiler from two different root paths:

- Test results match.
- On macOS, debug binaries are **not** byte-identical. The linker writes each
  sysroot rlib's absolute path into the debug map (`N_OSO` entries in the
  symbol table) and derives `LC_UUID` from the output. Workspace paths are
  embedded the same way today.
- Linux is expected to be path-independent: the linker copies DWARF into the
  output instead of referencing the rlibs, and official `std` builds record
  sources as `/rustc/<commit>/…`. This is unverified; run the check on Linux
  to confirm.

If byte-identical macOS outputs across cache paths become a goal, the
candidate fix is `-Wl,-oso_prefix,<sysroot>` together with a stable
workspace prefix.

### Fresh non-Nix setup

On a machine with no Nix, an empty toolchain cache and a project that has only
`rust-toolchain.toml`:

```sh
anneal toolchain doctor                     # toolchain_missing: not pinned yet
anneal toolchain sync --apply --only rust   # pins official 1.99.1 components with SHA-256
anneal toolchain provision --apply rust     # downloads and verifies into the cache (~10 s)
anneal toolchain doctor                     # ready
anneal test //...
```

`scripts/confidence-toolchains/confidence.py run --check fresh-setup` runs
exactly this sequence against a scratch `HOME` and cache.

### OCI sysroot images (investigated, not implemented)

A digest-pinned image such as `rust@sha256:…` fits the pinned-archive model:
registry blobs are SHA-256 content-addressed, so the identity would be the
manifest digest plus platform. Anneal already has a deterministic OCI
*packager* (the `oci_image` rule, `anneal-rules/src/oci.rs` and
`anneal-exec/src/oci.rs`). It builds images; it does not consume them. A
toolchain source would need:

1. A registry pull with the anonymous bearer-token flow, then
   manifest-list → manifest → layer blobs, each digest-verified.
2. Layer application that honours order, `.wh.` whiteouts and opaque
   directories. The component merge used for Rust archives
   (`merge_dir_into` in `toml_archive.rs`) keeps the first copy of a file,
   which is wrong for layered images.
3. **The blocker:** image binaries carry absolute `PT_INTERP` and library
   paths (`/lib/ld-linux-*.so`, `/usr/lib/…`). The Linux sandbox would have
   to mount the image rootfs at `/usr` and `/lib` *instead of* the host's.
   That is a change to the sandbox and the action model, not to the
   toolchain resolver.

It is Linux only; macOS SDKs cannot be distributed this way. A smaller step
with most of the benefit: keep the host `cc`, pin a sysroot archive (glibc
headers, crt objects, `libc.so`) and pass `--sysroot` with `rust-lld`. That
covers the glibc residual above without replacing system mounts.

## Verification

Toolchain discovery, dry-run planning, non-destructive `sync --apply`, checksum manifest enforcement, symlink rejection, offline `provision --apply`, and pinned identity preservation are verified by:

- [`crates/anneal-cli/tests/toolchain.rs`](../crates/anneal-cli/tests/toolchain.rs)
- [`crates/anneal-cli/tests/step4_tooling.rs`](../crates/anneal-cli/tests/step4_tooling.rs)

Local-root and linker identity, the wrapper closure, and doctor's view of
the `rust-linker` ABI are covered by:

- [`crates/anneal-cli/tests/confidence_toolchains.rs`](../crates/anneal-cli/tests/confidence_toolchains.rs)
- `toolchain::fingerprint` and `toolchain::toml_archive` unit tests in `anneal-rules`
- `rustc_cache::tests::wrapper_closure_*` in `anneal-exec`

These are differential checks against native Cargo with a real non-Nix
compiler:
[`scripts/confidence-toolchains/confidence.py`](../scripts/confidence-toolchains/confidence.py).
Results are in [confidence-toolchains.md](benchmarks/confidence-toolchains.md).
