#!/usr/bin/env bash
set -euo pipefail

# Emit pinned ANNEAL_HERMIT_* environment exports for a Nix-installed Hermit
# binary on Linux x86_64. Fails closed on unsupported OS/arch, non-/nix/store
# binaries, or dynamic dependencies outside /nix/store.

os="$(uname -s)"
arch="$(uname -m)"
if [[ "$os" != "Linux" || "$arch" != "x86_64" ]]; then
  echo "error: Hermit requires Linux x86_64 (current host: ${os}/${arch}); refusing to emulate or fall back" >&2
  exit 1
fi

if [[ $# -ne 1 ]]; then
  echo "usage: $0 /nix/store/<hash>-hermit-.../bin/hermit" >&2
  exit 2
fi

raw_bin="$1"
if [[ "$raw_bin" != /nix/store/* ]]; then
  echo "error: Hermit binary must live under /nix/store/ (got: $raw_bin)" >&2
  exit 1
fi

canonical_bin="$(readlink -f "$raw_bin")"
if [[ "$canonical_bin" != /nix/store/* ]]; then
  echo "error: Hermit binary resolves outside /nix/store/ ($raw_bin -> $canonical_bin)" >&2
  exit 1
fi

if [[ ! -f "$canonical_bin" || ! -x "$canonical_bin" ]]; then
  echo "error: Hermit binary is not an executable regular file: $canonical_bin" >&2
  exit 1
fi

# The host's ldd can run its own loader and report host libc even when
# the binary uses a Nix interpreter. Ask the actual ELF interpreter instead.
if command -v readelf >/dev/null; then
  headers="$(LC_ALL=C readelf -lW "$canonical_bin")"
else
  export ANNEAL_ELF_PATH="$canonical_bin"
  headers="$(nix-shell -p binutils --run 'LC_ALL=C readelf -lW "$ANNEAL_ELF_PATH"')"
fi
if grep -q '^[[:space:]]*INTERP[[:space:]]' <<<"$headers"; then
  loader="$(sed -n 's/.*Requesting program interpreter: \(.*\)\]/\1/p' <<<"$headers")"
  if [[ "$loader" != /nix/store/* || "$(readlink -f "$loader")" != /nix/store/* || ! -x "$loader" ]]; then
    echo "error: expected executable Nix ELF interpreter for $canonical_bin (got: $loader)" >&2
    exit 1
  fi
  deps="$(env -i "$loader" --list "$canonical_bin")"
  while read -r first arrow target _; do
    case "$first" in
      linux-vdso.so.*) continue ;;
    esac
    dep="$first"
    if [[ "$arrow" == "=>" ]]; then dep="$target"; fi
    if [[ "$dep" != /nix/store/* || "$(readlink -f "$dep")" != /nix/store/* || ! -f "$dep" ]]; then
      echo "error: Hermit dependency is missing or outside /nix/store ($dep)" >&2
      exit 1
    fi
  done <<<"$deps"
fi

sha256="$(sha256sum "$canonical_bin" | awk '{print $1}')"

if ! command -v nix-store >/dev/null 2>&1; then
  echo "error: nix-store is required to compute the read-only /nix/store closure" >&2
  exit 1
fi

# Compute sorted, deduplicated /nix/store/<entry> roots covering both raw and canonical paths.
roots_list="$(
  {
    nix-store -qR "$canonical_bin"
    if [[ "$raw_bin" != "$canonical_bin" ]]; then
      nix-store -qR "$raw_bin"
    fi
  } | awk -F/ 'NF >= 4 && $2 == "nix" && $3 == "store" && $4 != "" { print "/nix/store/" $4 }' \
    | LC_ALL=C sort -u
)"

if [[ -z "$roots_list" ]]; then
  echo "error: failed to compute /nix/store closure roots for $canonical_bin" >&2
  exit 1
fi

roots_joined="$(printf '%s\n' "$roots_list" | paste -sd: -)"

printf "export ANNEAL_HERMIT_BIN=%q\n" "$canonical_bin"
printf "export ANNEAL_HERMIT_SHA256=%q\n" "$sha256"
printf "export ANNEAL_HERMIT_ROOTS=%q\n" "$roots_joined"
