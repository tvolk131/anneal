# Distribution packaging and non-Nix installation

Anneal distributes each platform build as a deterministic `.tar.gz` archive containing the matching `anneal` binary, its companion `anneal-rustc-wrapper`, the portable agent skill (`skills/anneal/`), a machine-readable `manifest.json`, and a POSIX-verifiable `MANIFEST.sha256`.

No Nix installation is required to install or run a packaged release. Toolchains for built repositories come from hash-pinned [`anneal.toml`](toolchains.md) declarations (recommended) or explicit `--host-toolchains` opt-in.

## Archive layout and checksums

Each archive uses Anneal's canonical platform keys (`macos-aarch64`, `macos-x86_64`, `linux-x86_64`, `linux-aarch64`):

```text
anneal-<version>-<platform>.tar.gz
anneal-<version>-<platform>.tar.gz.sha256
SHA256SUMS
```

Inside `anneal-<version>-<platform>.tar.gz`, every entry lives under a single top-level directory:

```text
anneal-<version>-<platform>/
  bin/
    anneal                                    # 0755
    anneal-rustc-wrapper                      # 0755 (built from the exact same revision)
  share/
    anneal/
      skills/
        anneal/
          SKILL.md                            # 0644
          agents/
            openai.yaml                       # 0644
  MANIFEST.sha256                             # 0644 (SHA-256 of every payload file)
  manifest.json                               # 0644 (metadata, file digests, portability audit)
```

### Determinism guarantees

`scripts/dist/package.py` produces bit-for-bit identical archives across repeated runs over identical inputs by normalizing:

- **Member order**: sorted lexicographically by archive path.
- **Tar headers (`USTAR_FORMAT`)**: `uid=0`, `gid=0`, `uname=""`, `gname=""`, fixed `mtime` (`--source-date-epoch` or `$SOURCE_DATE_EPOCH`, defaulting to `0`), `0755` for directories and executables, `0644` for regular files.
- **Gzip framing**: empty internal filename (`filename=""`), fixed `mtime`, `compresslevel=9`.
- **Metadata**: `manifest.json` uses sorted keys and omits wall-clock timestamps; `SHA256SUMS` is sorted by archive filename.

## Binary portability requirements

Packaging matching binaries is necessary but not sufficient for non-Nix distribution: the compiled executables themselves must only link against baseline OS libraries present on clean target hosts.

### macOS (`macos-aarch64`, `macos-x86_64`)

- **Required dynamic linkage**: baseline Apple system libraries only (`/usr/lib/libSystem.B.dylib`, `/usr/lib/libiconv.2.dylib`, `/usr/lib/libc++.1.dylib`, `/usr/lib/libz.1.dylib`, or `/System/Library/Frameworks/*`).
- **Nix dev shell pitfall**: binaries built inside `nix develop` link against Nix's store `libiconv` (for example `/nix/store/<hash>-libiconv-113/lib/libiconv.2.dylib`). Those binaries execute on the developer machine because `/nix/store` exists locally, **but fail with a dyld load error on any clean non-Nix macOS host**.
- **How to build portable macOS binaries**: build outside `nix develop` using standard Rustup + Apple Command Line Tools (`cargo build --locked --release -p anneal-cli -p anneal-rustc-wrapper`) and verify with `scripts/dist/portability.py --strict`.
- **Deployment target**: set `MACOSX_DEPLOYMENT_TARGET` to the oldest macOS release you intend to support when building release artifacts.

### Linux (`linux-x86_64`, `linux-aarch64`)

- **Required dynamic linkage**: baseline system libraries (`libc.so.6`, `libm.so.6`, `libdl.so.2`, `librt.so.1`, `libpthread.so.0`, `libgcc_s.so.1`, standard ELF interpreter `/lib64/ld-linux-x86-64.so.2` or `/lib/ld-linux-aarch64.so.1`), or a static `musl` build.
- **Forbidden paths**: `/nix/store/*`, `/usr/local/*`, build-directory `RPATH`/`RUNPATH`, or non-standard third-party shared libraries.
- **glibc floor**: dynamically linked `gnu` binaries require a host glibc at least as new as the build host's maximum `GLIBC_*` symbol version (reported as `max_glibc` by `scripts/dist/portability.py`). For broad Linux distro compatibility, build on an older baseline (e.g., Ubuntu 22.04 / manylinux) or build with a `*-unknown-linux-musl` target.
- **Runtime sandbox note**: running sealed Linux actions still requires `bwrap` (Bubblewrap) and unprivileged user namespaces on the host (see [sandboxing.md](sandboxing.md)).

### Auditing binaries

```sh
python3 scripts/dist/portability.py --strict \
  target/release/anneal target/release/anneal-rustc-wrapper
```

`package.py` runs this audit in `strict` mode by default and refuses to package binaries with `/nix/store`, Homebrew, or architecture mismatches. For local testing against Nix-built development binaries (which only run on hosts with the same `/nix/store`), pass `--portability-check warn`.

## Packaging locally

Build matching release binaries outside Nix, then package them:

```sh
RUSTC_WRAPPER='' cargo build --locked --release -p anneal-cli -p anneal-rustc-wrapper

python3 scripts/dist/package.py \
  --bin-dir target/release \
  --version 0.1.0-local \
  --out-dir target/dist
```

To package a frozen local binary snapshot (such as `target/next-final` built in `nix develop`) for local installer testing:

```sh
python3 scripts/dist/package.py \
  --bin-dir target/next-final \
  --version 0.0.0-local \
  --portability-check warn \
  --out-dir target/dist-test/out
```

To aggregate multiple platform directories into a single verified `SHA256SUMS`:

```sh
python3 scripts/dist/package.py \
  --merge-checksums dist-linux dist-macos \
  --checksums-out dist-all/SHA256SUMS
```

## Installing and upgrading without Nix

`scripts/dist/install.sh` is a POSIX `sh` script with zero Nix or Python dependencies. It requires only standard POSIX utilities (`sh`, `tar`, `awk`, `sed`, `uname`) and one SHA-256 tool (`sha256sum`, `shasum`, or `openssl`).

### Integrity and safety checks

1. **Fail-closed checksum verification**: refuses to install unless a 64-hex SHA-256 is provided via `--sha256`, `--checksums`, adjacent `<archive>.sha256`, or `<dir>/SHA256SUMS`. Verifies the archive digest *before* opening or extracting it.
2. **Archive safety preflight**: inspects `tar -tzf` and `tar -tvzf` before extraction and rejects absolute paths, `..` traversal, multiple root directories, symlinks, hardlinks, devices, or FIFOs.
3. **Internal manifest verification**: verifies every payload file against `MANIFEST.sha256` and requires `bin/anneal`, `bin/anneal-rustc-wrapper`, `share/anneal/skills/anneal/SKILL.md`, and `share/anneal/skills/anneal/agents/openai.yaml`.
4. **Atomic matching install and upgrade**: stages each verified archive under `<prefix>/lib/anneal/releases/<archive-root>-<sha12>/` and flips `<prefix>/lib/anneal/current` atomically before pruning superseded releases (unless `--keep-old` is passed). `<prefix>/bin/anneal`, `<prefix>/bin/anneal-rustc-wrapper`, and `<prefix>/share/anneal/skills/anneal` point through `current`, so `anneal` and `anneal-rustc-wrapper` never drift out of sync.

### Command examples

Install from a local archive directory with `SHA256SUMS`:

```sh
sh scripts/dist/install.sh \
  --from-dir target/dist \
  --version 0.1.0-local \
  --prefix "$HOME/.local"
```

Install from an explicit local archive and pinned SHA-256, and also copy the portable skill into an agent skills directory:

```sh
sh scripts/dist/install.sh \
  --archive target/dist/anneal-0.1.0-local-macos-aarch64.tar.gz \
  --sha256 <64-hex-sha256> \
  --prefix "$HOME/.local" \
  --skill-dir "$HOME/.codex/skills"
```

Upgrade an existing installation in place (pass `--force-skill` if you also want to overwrite previously copied files in `--skill-dir`):

```sh
sh scripts/dist/install.sh \
  --from-dir target/dist-v2 \
  --version 0.2.0-local \
  --prefix "$HOME/.local"
```

Verify in a clean environment without Nix:

```sh
env -i HOME="$HOME" PATH="$HOME/.local/bin:/usr/bin:/bin" anneal --version
env -i HOME="$HOME" PATH="$HOME/.local/bin:/usr/bin:/bin" anneal doctor --json
```

## GitHub Actions integration

### Reusable composite action (`.github/actions/setup-anneal`)

Install Anneal from a pre-staged workflow artifact or internal HTTPS mirror without Nix:

```yaml
steps:
  - uses: actions/checkout@v4

  - name: Setup Anneal from local archive directory
    id: anneal
    uses: ./.github/actions/setup-anneal
    with:
      from-dir: dist
      version: 0.1.0-local
      sha256: ${{ env.ANNEAL_ARCHIVE_SHA256 }}
      skill-dir: ${{ runner.temp }}/skills

  - name: Check installation
    run: |
      anneal --version
      anneal doctor --json
```

For an internal HTTPS mirror, pass `base-url`, `version`, and a pinned `sha256` (recommended) or `checksums-file` / `checksums-url`. All inputs are passed via environment variables rather than shell interpolation, and the action fails closed if no checksum is available.

Outputs exposed by `.github/actions/setup-anneal`: `anneal-path`, `wrapper-path`, `bin-dir`, `skill-dir`, `version`, `platform`, and `sha256`.

### Manual build & test workflow (`.github/workflows/dist.yml`)

`.github/workflows/dist.yml` is triggered strictly via `workflow_dispatch` with `contents: read` permissions:

- Runs the distribution unit tests (`scripts/dist/test_dist.py`) on `ubuntu-24.04` and `macos-15`.
- Builds `anneal` and `anneal-rustc-wrapper` outside Nix on `linux-x86_64` and `macos-aarch64`.
- Audits dynamic linkage with `scripts/dist/portability.py`.
- Packages twice with the commit timestamp as `SOURCE_DATE_EPOCH` and asserts byte-for-byte equality.
- Exercises `./.github/actions/setup-anneal`, clean non-Nix execution (`env -i`), local upgrades, and tamper rejection.
- Uploads archives and unified `SHA256SUMS` as temporary workflow run artifacts only.

## Current limitations and non-goals

- **No publishing or release automation**: neither the scripts nor `.github/workflows/dist.yml` publish to GitHub Releases, Homebrew, Cargo, apt, or Nixpkgs.
- **No cryptographic signing or notarization**: integrity relies on SHA-256 checksums (`SHA256SUMS` / `.sha256` / `--sha256`). Cosign/Sigstore, GPG, and macOS code signing + Apple notarization (Gatekeeper quarantine handling for downloaded macOS binaries) are not yet configured.
- **Platform coverage**: the manual workflow builds `linux-x86_64` and `macos-aarch64`. `linux-aarch64` and `macos-x86_64` are supported by `package.py`, `portability.py`, and `install.sh` when built on matching hosts or cross-compiled, but are not yet in the workflow matrix. Windows is unsupported.
- **Linux glibc baseline**: `ubuntu-24.04` builds target Ubuntu 24.04's glibc unless built on an older distro image or a `musl` target.
- **Nix-built local binaries**: binaries built inside `nix develop` (including local `target/next-final` snapshots on macOS) link against `/nix/store/.../libiconv.2.dylib` and are not portable to machines without that Nix store path.
