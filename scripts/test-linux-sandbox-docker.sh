#!/usr/bin/env bash
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
image="${ANNEAL_LINUX_SANDBOX_IMAGE:-anneal-linux-sandbox-test}"
command="${ANNEAL_LINUX_SANDBOX_COMMAND:-cargo test -p anneal-exec --lib sandbox::tests -- --nocapture && cargo test -p anneal-exec --test linux_sandbox -- --nocapture && cargo test -p anneal-exec --test sandbox_fds -- --nocapture}"

docker build \
  -f "$repo/docker/linux-sandbox.Dockerfile" \
  -t "$image" \
  "$repo/docker"

docker_args=(
  --rm
  --privileged
  -v "$repo:/work:ro"
  -v anneal-linux-sandbox-target:/target
  -v anneal-linux-sandbox-cargo-registry:/usr/local/cargo/registry
  -v anneal-linux-sandbox-cargo-git:/usr/local/cargo/git
  -e CARGO_TARGET_DIR=/target
  -w /work
)

if [[ -n "${ANNEAL_LINUX_RESULTS_DIR:-}" ]]; then
  mkdir -p "$ANNEAL_LINUX_RESULTS_DIR"
  docker_args+=(-v "$ANNEAL_LINUX_RESULTS_DIR:/results")
fi

if [[ "${ANNEAL_LINUX_NIX:-0}" == 1 ]]; then
  # A Darwin Nix store cannot supply Linux executables. Resolve the locked
  # flake inside Docker and give the test container read-only access to it.
  nix_volume="${ANNEAL_LINUX_NIX_VOLUME:-anneal-linux-sandbox-nix}"
  nix_image="nixos/nix@sha256:c6d705b3a31501522d4492c4c136d785618a593ea0f30a6be1cbf3e5d8e0fc90"
  shell="${ANNEAL_LINUX_SHELL:-default}"
  resolved="$(docker run --rm -v "$nix_volume:/nix" \
    -v "$repo/flake.nix:/src/flake.nix:ro" -v "$repo/flake.lock:/src/flake.lock:ro" \
    -w /src "$nix_image" nix --extra-experimental-features 'nix-command flakes' \
    --option sandbox false develop ".#$shell" --command printenv ANNEAL_TOOLCHAIN_MANIFEST PATH)"
  # Read the final two lines even when a shell hook prints a greeting.
  ANNEAL_TOOLCHAIN_MANIFEST="$(printf '%s\n' "$resolved" | tail -2 | head -1)"
  ANNEAL_LINUX_TEST_PATH="${resolved##*$'\n'}:/usr/bin:/bin"
  manifest_name="anneal-toolchains.json"
  if [[ "$shell" == services ]]; then
    manifest_name="anneal-service-toolchains.json"
  fi
  if [[ "$ANNEAL_TOOLCHAIN_MANIFEST" != /nix/store/*-"$manifest_name" || \
        "$ANNEAL_LINUX_TEST_PATH" != /nix/store/* ]]; then
    echo "Could not resolve the Linux toolchain from nix develop" >&2
    exit 1
  fi
  # Cargo searches CARGO_HOME/bin for subcommands before PATH. Hide the
  # base image's rustup proxies so fmt and clippy use the pinned toolchain.
  docker_args+=(-v "$nix_volume:/nix:ro" --tmpfs /usr/local/cargo/bin)
elif [[ -n "${ANNEAL_TOOLCHAIN_MANIFEST:-}" || "${ANNEAL_LINUX_TEST_PATH:-}" == *"/nix/"* ]]; then
  docker_args+=(-v /nix:/nix:ro)
fi

if [[ -n "${ANNEAL_TOOLCHAIN_MANIFEST:-}" ]]; then
  docker_args+=(
    -e "ANNEAL_TOOLCHAIN_MANIFEST=$ANNEAL_TOOLCHAIN_MANIFEST"
  )
fi

if [[ -n "${ANNEAL_LINUX_TEST_PATH:-}" ]]; then
  docker_args+=(-e "PATH=$ANNEAL_LINUX_TEST_PATH")
fi

docker run "${docker_args[@]}" \
  "$image" \
  bash -c "$command"
