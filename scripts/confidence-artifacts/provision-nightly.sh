#!/bin/sh
# Provision a dated Rust nightly with Anneal's own provisioner into SCRATCH,
# as scripts/architecture-compat does, and print its bin directory.
#   provision-nightly.sh SCRATCH [DATE] [ANNEAL]
set -eu
scratch=$(mkdir -p "$1" && cd "$1" && pwd)
date=${2:-2026-12-17}
anneal=${3:-target/virtualization/guarded/anneal}
stage=$scratch/pins/nightly-$date
rm -rf "$stage"; mkdir -p "$stage" "$scratch/home"
sealed() {
  (cd "$stage" && env -i PATH=/usr/bin:/bin HOME="$scratch/home" \
    XDG_CACHE_HOME="$scratch/home/cache" ANNEAL_TOOLCHAIN_CACHE="$scratch/toolchains" \
    ANNEAL_STORE_DIR=local LANG=C.UTF-8 \
    ANNEAL_RUST_DIST_BASE="https://static.rust-lang.org/dist/$date" "$@")
}
case $(uname -s)-$(uname -m) in
  Darwin-arm64) platform=macos-aarch64 ;;
  Linux-aarch64) platform=linux-aarch64 ;;
  Linux-x86_64) platform=linux-x86_64 ;;
  *) echo "unsupported host" >&2; exit 2 ;;
esac
anneal=$(cd "$(dirname "$anneal")" && pwd)/$(basename "$anneal")
sealed "$anneal" --workspace-root "$stage" toolchain add rust nightly --platforms "$platform" --json >"$stage/add.json"
sealed "$anneal" --workspace-root "$stage" toolchain provision --apply rust --json >"$stage/provision.json"
python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["items"][0]["cache_dir"] + "/bin")' "$stage/provision.json"
