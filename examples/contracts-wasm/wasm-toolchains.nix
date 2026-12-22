# Builds an Anneal Tier-1 Nix toolchain manifest extending the repository's base
# `ANNEAL_TOOLCHAIN_MANIFEST` with `wasm-tools` (`lld`, `wasm-ld`, `wasm-bindgen`)
# from the exact nixpkgs revision pinned in the root `flake.lock`.
#
# Usage (inside `nix develop`):
#   manifest=$(nix build --no-link --print-out-paths --impure \
#     --file examples/contracts-wasm/wasm-toolchains.nix \
#     --argstr baseManifest "$ANNEAL_TOOLCHAIN_MANIFEST")
{
  baseManifest,
  system ? builtins.currentSystem,
}:
let
  lock = builtins.fromJSON (builtins.readFile ../../flake.lock);
  nixpkgs = builtins.fetchTree lock.nodes.nixpkgs.locked;
  pkgs = import nixpkgs.outPath { inherit system; };
  wasmPackages = [
    pkgs.lld
    pkgs.wasm-bindgen-cli
  ];
  wasmClosure = pkgs.closureInfo { rootPaths = wasmPackages; };
in
pkgs.runCommand "anneal-contracts-wasm-toolchains.json"
  {
    nativeBuildInputs = [ pkgs.jq ];
  }
  ''
    set -eu
    jq --rawfile wasmRoots ${wasmClosure}/store-paths '
      .toolchains["wasm-tools"] = {
        tools: {
          lld: "${pkgs.lld}/bin/lld",
          "wasm-ld": "${pkgs.lld}/bin/wasm-ld",
          "wasm-bindgen": "${pkgs.wasm-bindgen-cli}/bin/wasm-bindgen"
        },
        read_only_roots: ($wasmRoots | split("\n") | map(select(length > 0))),
        env: {}
      }
    ' ${baseManifest} > "$out"
  ''
