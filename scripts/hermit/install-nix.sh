#!/usr/bin/env bash
set -euo pipefail

# Build and install the pinned upstream Hermit release (hermit-run 0.5.0) into
# /nix/store on a Linux x86_64 host, with all dynamic libraries patched to
# /nix/store paths so bubblewrap can execute it with read-only Nix store roots
# alone.
#
# Usage:
#   scripts/hermit/install-nix.sh [--out-link PATH]
#
# Optional environment overrides:
#   ANNEAL_HERMIT_CRATE_ARCHIVE   Use a local hermit-run-0.5.0.crate file instead
#                                 of downloading from crates.io (SHA-256 is still
#                                 verified against scripts/hermit/pin.env).
#
# Fails closed immediately on non-Linux or non-x86_64 hosts.

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=scripts/hermit/pin.env
source "$script_dir/pin.env"

os="$(uname -s)"
arch="$(uname -m)"
if [[ "$os" != "Linux" || "$arch" != "x86_64" ]]; then
  echo "error: Hermit installation requires Linux x86_64 (current host: ${os}/${arch}); refusing to build or emulate" >&2
  exit 1
fi

out_link=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --out-link)
      if [[ $# -lt 2 ]]; then
        echo "error: --out-link requires a path argument" >&2
        exit 2
      fi
      out_link="$2"
      shift 2
      ;;
    -h|--help)
      echo "usage: $0 [--out-link PATH]"
      exit 0
      ;;
    *)
      echo "error: unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

for tool in nix-shell nix-build nix-store sha256sum tar python3; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "error: required tool not found on PATH: $tool" >&2
    exit 1
  fi
done

work_dir="$(mktemp -d "${TMPDIR:-/tmp}/anneal-hermit-install.XXXXXX")"
trap 'rm -rf "$work_dir"' EXIT

crate_file="$work_dir/${HERMIT_CRATE}-${HERMIT_VERSION}.crate"
if [[ -n "${ANNEAL_HERMIT_CRATE_ARCHIVE:-}" ]]; then
  cp "$ANNEAL_HERMIT_CRATE_ARCHIVE" "$crate_file"
else
  if ! command -v curl >/dev/null 2>&1; then
    echo "error: curl is required to download ${HERMIT_CRATE_URL}" >&2
    exit 1
  fi
  echo "Downloading ${HERMIT_CRATE} ${HERMIT_VERSION} from crates.io..." >&2
  curl -fsSL --proto '=https' --tlsv1.2 "$HERMIT_CRATE_URL" -o "$crate_file"
fi

actual_crate_sha="$(sha256sum "$crate_file" | awk '{print $1}')"
if [[ "$actual_crate_sha" != "$HERMIT_CRATE_SHA256" ]]; then
  echo "error: ${HERMIT_CRATE}-${HERMIT_VERSION}.crate SHA-256 mismatch:" >&2
  echo "  expected: $HERMIT_CRATE_SHA256" >&2
  echo "  actual:   $actual_crate_sha" >&2
  exit 1
fi

src_dir="$work_dir/src"
mkdir -p "$src_dir"
tar -xzf "$crate_file" -C "$src_dir"
crate_root="$src_dir/${HERMIT_CRATE}-${HERMIT_VERSION}"
if [[ ! -f "$crate_root/Cargo.toml" ]]; then
  echo "error: extracted archive missing Cargo.toml at $crate_root" >&2
  exit 1
fi

# The enclosing sandbox has no sysfs. Preserve that boundary without asking
# operators to grant the guest access to the host's writable /sys tree.
reverie="$work_dir/reverie-process.crate"
if [[ -n "${ANNEAL_REVERIE_CRATE_ARCHIVE:-}" ]]; then
  cp "$ANNEAL_REVERIE_CRATE_ARCHIVE" "$reverie"
else
  curl -fsSL --proto '=https' --tlsv1.2 \
    https://static.crates.io/crates/reverie-process/reverie-process-0.5.0.crate -o "$reverie"
fi
python3 "$script_dir/prepare-source.py" "$crate_root" "$reverie"

# Build hermit inside a Nix shell providing Rust (edition 2024), pkg-config,
# libunwind, and xz/liblzma so compiled binary links against nixpkgs libraries.
echo "Building ${HERMIT_CRATE} ${HERMIT_VERSION} (locked) inside Nix shell..." >&2
install_stage="$work_dir/stage"
mkdir -p "$install_stage"

nix-shell -p rustc cargo pkg-config libunwind xz gcc --run "
  set -euo pipefail
  cargo install --locked --path '$crate_root' --root '$install_stage' --bin hermit >&2
"

staged_bin="$install_stage/bin/hermit"
if [[ ! -x "$staged_bin" ]]; then
  echo "error: expected built binary at $staged_bin" >&2
  exit 1
fi

# Package the built binary into /nix/store with autoPatchelfHook so its ELF
# interpreter and RPATH reference only immutable /nix/store paths and Nix
# records its complete runtime closure for nix-store -qR.
pkg_nix="$work_dir/hermit-pkg.nix"
cat > "$pkg_nix" <<EOF
{ pkgs ? import <nixpkgs> {} }:
pkgs.stdenv.mkDerivation {
  pname = "anneal-hermit";
  version = "${HERMIT_VERSION}";
  dontUnpack = true;
  src = ${staged_bin};
  nativeBuildInputs = [ pkgs.autoPatchelfHook ];
  buildInputs = [
    pkgs.libunwind
    pkgs.xz
    pkgs.stdenv.cc.cc.lib
  ];
  installPhase = ''
    mkdir -p \$out/bin
    cp \$src \$out/bin/hermit
    chmod 0755 \$out/bin/hermit
  '';
}
EOF

nix_build_args=("$pkg_nix")
if [[ -n "$out_link" ]]; then
  nix_build_args=(-o "$out_link" "$pkg_nix")
else
  nix_build_args=(--no-out-link "$pkg_nix")
fi

store_out="$(nix-build "${nix_build_args[@]}")"
store_bin="${store_out}/bin/hermit"

echo "Installed pinned Hermit ${HERMIT_VERSION} into Nix store: ${store_bin}" >&2
"$script_dir/print-env.sh" "$store_bin"
