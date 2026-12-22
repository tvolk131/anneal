{
  description = "Anneal — native-tool-preserving polyglot build system (dev environment)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, flake-utils }:
    let
      # A native-library toolchain (the `cargo_workspace` `native_libs` target):
      # a library a workspace links, exposed by manifest key. Bundles the lib's
      # closure (mounted read-only into the build) + `pkg-config` (so a `-sys`
      # crate's build script can discover it) + `PKG_CONFIG_PATH` env pointing at
      # the lib's `.pc` files. Consumers call this to add libpq / openssl / etc.
      # to their own manifest; `zlib` below is the worked example. Exposed as a
      # system-independent `lib` output (it takes `pkgs`).
      mkNativeLibToolchain = pkgs: libPkg:
        let dev = libPkg.dev or libPkg;
        in rec {
          packages = [ pkgs.pkg-config libPkg dev ];
          toolNames = [ "pkg-config" ];
          closure = pkgs.closureInfo { rootPaths = packages; };
          # Both conventions: nixpkgs packages ship `<dev>/lib/pkgconfig`
          # (most) or `<dev>/share/pkgconfig` (zlib, …). pkg-config skips a
          # nonexistent dir, so listing both is safe and portable.
          env = {
            PKG_CONFIG_PATH = "${dev}/lib/pkgconfig:${dev}/share/pkgconfig";
          };
        };
    in
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs { inherit system; };
        lib = pkgs.lib;

        rustToolPackages = with pkgs; [
          rustc
          cargo
          stdenv.cc
        ] ++ lib.optionals pkgs.stdenv.isDarwin (with pkgs; [
          xcbuild.xcrun
          # The macOS SDK as a pinned /nix/store input. rustc/cc resolve it via
          # DEVELOPER_DIR (set per cargo action from the manifest below); listing
          # it here makes its store path a declared rust-toolchain closure root,
          # so the sandbox mounts it read-only — no host SDK, fully hermetic.
          apple-sdk
        ]);
        rustToolNames = [ "cargo" "rustc" "cc" ]
          ++ lib.optionals pkgs.stdenv.isDarwin [ "xcrun" ];

        # The rust toolchain's per-action environment the manifest carries for the
        # `cargo_workspace` rule to apply (NOT general sandbox env). On macOS the
        # Nix clang-wrapper is *passive* until its salted `NIX_CC_WRAPPER_TARGET_HOST`
        # flag + `NIX_LDFLAGS` are present, and the scrubbed sandbox strips them —
        # so a crate linking a system/nixpkgs lib (libiconv, …) fails with
        # `library not found`. We re-supply exactly the wrapper's link/compile
        # environment, captured in a real CC-stdenv build context (a plain
        # `runCommand` sees empty/build-suffixed vars — this must be `runCommandCC`),
        # filtered to a curated allowlist. Every value is a `/nix/store` path already
        # covered by the rust roots above (closure-complete), so it stays hermetic and
        # enters the action+snapshot key honestly. Linux's gcc-wrapper *bakes* these
        # paths into itself, so Linux needs nothing — its rust.env is empty (probe-
        # confirmed). Bisection showed `NIX_LDFLAGS` + the two salted `*_TARGET_HOST`
        # flags are the minimal link set; we capture the full set so the sandbox `cc`
        # matches a normal Nix build. Excludes build-instance noise (`NIX_BUILD_TOP`,
        # `NIX_SSL_CERT_FILE=/no-cert-file.crt` which would break TLS, the `_FOR_BUILD`
        # twins, `PATH`) that would poison the cache key or misbehave at run time.
        rustLinkEnvAllow = [
          "DEVELOPER_DIR"
          "SDKROOT"
          "NIX_APPLE_SDK_VERSION"
          "NIX_CFLAGS_COMPILE"
          "NIX_LDFLAGS"
          "NIX_HARDENING_ENABLE"
          "NIX_DONT_SET_RPATH"
          "NIX_IGNORE_LD_THROUGH_GCC"
          "NIX_NO_SELF_RPATH"
        ];
        # Capture is split in two so the capture tool can't contaminate the capture:
        #
        #   1. `rustLinkRawEnv` — a CC-stdenv build with **no extra inputs** dumps its
        #      raw environment. Any package added here (even just to run a tool) would
        #      have the cc-wrapper setup hook fold *its* dev/lib paths into
        #      NIX_CFLAGS_COMPILE/NIX_LDFLAGS — so it stays bare. The dumped vars we
        #      keep are all single-line, so a newline-delimited `env` dump is safe.
        #   2. `rustLinkEnv` — a plain build (jq here is fine; it only reads the file,
        #      its own env is irrelevant) filters that dump to the allowlist and emits
        #      JSON, which the manifest folds into `rust.env`.
        #
        # On Linux the gcc-wrapper bakes its paths in, so rust.env is empty — no capture.
        rustLinkRawEnv = pkgs.runCommandCC "anneal-rust-link-rawenv" { } ''env > "$out"'';
        rustLinkEnv =
          if pkgs.stdenv.isDarwin then
            pkgs.runCommand "anneal-rust-link-env.json"
              { nativeBuildInputs = [ pkgs.jq ]; }
              ''
                jq -Rn --argjson allow ${
                  lib.escapeShellArg (builtins.toJSON rustLinkEnvAllow)
                } '
                  reduce inputs as $line ({};
                    ($line | index("=")) as $i
                    | if $i == null then . else
                        ($line[0:$i]) as $k | ($line[$i + 1:]) as $v
                        | if ($allow | index($k))
                             or ($k | startswith("NIX_CC_WRAPPER_TARGET_HOST_"))
                             or ($k | startswith("NIX_BINTOOLS_WRAPPER_TARGET_HOST_"))
                          then . + { ($k): $v } else . end
                      end)
                ' < ${rustLinkRawEnv} > "$out"
              ''
          else
            pkgs.runCommand "anneal-rust-link-env.json" { } ''printf '{}' > "$out"'';

        runtimeToolPackages = with pkgs; [
          bash
          coreutils
          curl
          gnugrep
          gnused
          gnutar
          # GNU tar's `z` shells out to an external gzip — without it in the
          # closure, `tar xzf` of a fetched .crate dies inside the sandbox.
          gzip
        ];
        runtimeToolNames = [
          "sh"
          "cat"
          "chmod"
          "cp"
          "curl"
          "grep"
          "gzip"
          "head"
          "mkdir"
          "sed"
          "tar"
        ];

        nodeToolPackages = with pkgs; [
          nodejs_22
          pnpm
        ];
        nodeToolNames = [ "pnpm" "node" "npm" ];

        nickelToolPackages = with pkgs; [
          nickel
        ];
        nickelToolNames = [ "nickel" ];

        clippyToolPackages = with pkgs; [
          clippy
        ];
        clippyToolNames = [ "cargo-clippy" "clippy-driver" ];

        rustfmtToolPackages = with pkgs; [
          rustfmt
        ];
        rustfmtToolNames = [ "cargo-fmt" "rustfmt" ];

        gitToolPackages = with pkgs; [
          git
        ];
        gitToolNames = [ "git" ];

        # zlib: a real, broadly-useful native lib (libz-sys / flate2's zlib backend)
        # and the worked example exercised by the cargo_workspace native_libs tests.
        # Uses the `mkNativeLibToolchain` helper from the outer `let` (also exported).
        zlibLib = mkNativeLibToolchain pkgs pkgs.zlib;

        rustClosure = pkgs.closureInfo { rootPaths = rustToolPackages; };
        runtimeClosure = pkgs.closureInfo { rootPaths = runtimeToolPackages; };
        nodeClosure = pkgs.closureInfo { rootPaths = nodeToolPackages; };
        # Linux wheels such as pyzmq expect libstdc++.so.6 at load time.
        # Sealed actions have no system library search path.
        pythonRuntime = lib.optionals pkgs.stdenv.isLinux [ pkgs.stdenv.cc.cc.lib ];
        pythonEnv = lib.optionalAttrs pkgs.stdenv.isLinux {
          LD_LIBRARY_PATH = lib.makeLibraryPath pythonRuntime;
          # Standalone executables in manylinux wheels use a fixed ELF interpreter path.
          ANNEAL_PYTHON_ELF_INTERPRETER = pkgs.stdenv.cc.bintools.dynamicLinker;
        };
        pythonClosure = pkgs.closureInfo { rootPaths = [ pkgs.python3 ] ++ pythonRuntime; };
        uvClosure = pkgs.closureInfo { rootPaths = [ pkgs.uv ]; };
        nickelClosure = pkgs.closureInfo { rootPaths = nickelToolPackages; };
        clippyClosure = pkgs.closureInfo { rootPaths = clippyToolPackages; };
        rustfmtClosure = pkgs.closureInfo { rootPaths = rustfmtToolPackages; };
        gitClosure = pkgs.closureInfo { rootPaths = gitToolPackages; };

        shellWordList = names: lib.concatStringsSep " " names;

        toolchainManifest = pkgs.runCommand "anneal-toolchains.json"
          {
            nativeBuildInputs =
              rustToolPackages
              ++ runtimeToolPackages
              ++ nodeToolPackages
              ++ nickelToolPackages
              ++ clippyToolPackages
              ++ rustfmtToolPackages
              ++ gitToolPackages
              ++ zlibLib.packages
              ++ [ pkgs.jq pkgs.python3 pkgs.uv ];
          }
          ''
            set -eu

            store_root() {
              case "$1" in
                /nix/store/*)
                  entry="''${1#/nix/store/}"
                  printf '/nix/store/%s\n' "''${entry%%/*}"
                  ;;
                *)
                  echo "expected a /nix/store path, got $1" >&2
                  exit 1
                  ;;
              esac
            }

            json_tools() {
              first=1
              printf '{'
              for tool in "$@"; do
                path="$(command -v "$tool")"
                store_root "$path" >/dev/null
                if [ "$first" -eq 0 ]; then
                  printf ','
                fi
                first=0
                printf '"%s":"%s"' "$tool" "$path"
              done
              printf '}'
            }

            json_roots() {
              closure_file="$1"
              shift
              {
                cat "$closure_file"
                for tool in "$@"; do
                  store_root "$(command -v "$tool")"
                done
              } | sort -u | jq -R . | jq -s .
            }

            rust_tools="$(json_tools ${shellWordList rustToolNames})"
            rust_roots="$(json_roots ${rustClosure}/store-paths ${shellWordList rustToolNames})"
            runtime_tools="$(json_tools ${shellWordList runtimeToolNames})"
            runtime_roots="$(json_roots ${runtimeClosure}/store-paths ${shellWordList runtimeToolNames})"
            node_tools="$(json_tools ${shellWordList nodeToolNames})"
            node_roots="$(json_roots ${nodeClosure}/store-paths ${shellWordList nodeToolNames})"
            nickel_tools="$(json_tools ${shellWordList nickelToolNames})"
            nickel_roots="$(json_roots ${nickelClosure}/store-paths ${shellWordList nickelToolNames})"
            clippy_tools="$(json_tools ${shellWordList clippyToolNames})"
            clippy_roots="$(json_roots ${clippyClosure}/store-paths ${shellWordList clippyToolNames})"
            rustfmt_tools="$(json_tools ${shellWordList rustfmtToolNames})"
            rustfmt_roots="$(json_roots ${rustfmtClosure}/store-paths ${shellWordList rustfmtToolNames})"
            git_tools="$(json_tools ${shellWordList gitToolNames})"
            git_roots="$(json_roots ${gitClosure}/store-paths ${shellWordList gitToolNames})"
            rust_env="$(cat ${rustLinkEnv})"
            zlib_tools="$(json_tools ${shellWordList zlibLib.toolNames})"
            zlib_roots="$(json_roots ${zlibLib.closure}/store-paths ${shellWordList zlibLib.toolNames})"
            zlib_env='${builtins.toJSON zlibLib.env}'

            jq -n \
              --argjson rust_tools "$rust_tools" \
              --argjson rust_roots "$rust_roots" \
              --argjson rust_env "$rust_env" \
              --argjson runtime_tools "$runtime_tools" \
              --argjson runtime_roots "$runtime_roots" \
              --argjson node_tools "$node_tools" \
              --argjson node_roots "$node_roots" \
              --argjson python_tools "$(json_tools python3)" \
              --argjson python_roots "$(json_roots ${pythonClosure}/store-paths python3)" \
              --argjson python_env '${builtins.toJSON pythonEnv}' \
              --argjson uv_tools "$(json_tools uv)" \
              --argjson uv_roots "$(json_roots ${uvClosure}/store-paths uv)" \
              --argjson nickel_tools "$nickel_tools" \
              --argjson nickel_roots "$nickel_roots" \
              --argjson clippy_tools "$clippy_tools" \
              --argjson clippy_roots "$clippy_roots" \
              --argjson rustfmt_tools "$rustfmt_tools" \
              --argjson rustfmt_roots "$rustfmt_roots" \
              --argjson git_tools "$git_tools" \
              --argjson git_roots "$git_roots" \
              --argjson zlib_tools "$zlib_tools" \
              --argjson zlib_roots "$zlib_roots" \
              --argjson zlib_env "$zlib_env" \
              '{
                version: 1,
                toolchains: {
                  rust: {
                    tools: $rust_tools,
                    read_only_roots: $rust_roots,
                    env: $rust_env
                  },
                  "posix-runtime": {
                    tools: $runtime_tools,
                    read_only_roots: $runtime_roots,
                    env: {}
                  },
                  node: {
                    tools: $node_tools,
                    read_only_roots: $node_roots,
                    env: {}
                  },
                  python: {tools: $python_tools, read_only_roots: $python_roots, env: $python_env},
                  uv: {tools: $uv_tools, read_only_roots: $uv_roots, env: {}},
                  nickel: {
                    tools: $nickel_tools,
                    read_only_roots: $nickel_roots,
                    env: {}
                  },
                  clippy: {
                    tools: $clippy_tools,
                    read_only_roots: $clippy_roots,
                    env: {}
                  },
                  rustfmt: {
                    tools: $rustfmt_tools,
                    read_only_roots: $rustfmt_roots,
                    env: {}
                  },
                  git: {
                    tools: $git_tools,
                    read_only_roots: $git_roots,
                    env: {}
                  },
                  zlib: {
                    tools: $zlib_tools,
                    read_only_roots: $zlib_roots,
                    env: $zlib_env
                  }
                }
              }' > "$out"
          '';

        # The `anneal` CLI as an installable package, so another repo can take
        # this flake as an input and get the binary plus the toolchain manifest
        # (the two things a consumer needs — see packages below). Tests are
        # skipped: they exercise real cargo/pnpm against the network and the
        # sandbox, which the Nix build sandbox forbids.
        #
        # `anneal-rustc-wrapper` runs inside the sandbox of every Cargo action,
        # whatever the project toolchain is. It must not need `/nix/store`
        # files at load time: a non-Nix project toolchain (pinned archive or
        # local root) does not mount them.
        #   * macOS: rustc passes `-liconv` for every Apple target and Nix
        #     resolves it to a store libiconv. The wrapper uses no iconv
        #     symbol, so `-dead_strip_dylibs` drops the load command; only
        #     `/usr/lib/libSystem.B.dylib` remains (in the dyld shared cache).
        #   * Linux: a static glibc build has no `PT_INTERP` and no `NEEDED`.
        #     The wrapper uses no NSS or `dlopen`.
        # `postInstall` fails the build if any `/nix/store` load dependency is left.
        portableRustcWrapper = pkgs.rustPlatform.buildRustPackage ({
          pname = "anneal-rustc-wrapper";
          version = "0.0.0";
          src = self;
          cargoLock.lockFile = ./Cargo.lock;
          cargoBuildFlags = [ "-p" "anneal-rustc-wrapper" ];
          doCheck = false;
          postInstall = if pkgs.stdenv.isDarwin then ''
            if otool -L "$out/bin/anneal-rustc-wrapper" | tail -n +2 | grep -q /nix/store; then
              otool -L "$out/bin/anneal-rustc-wrapper"
              echo "anneal-rustc-wrapper still loads /nix/store libraries" >&2
              exit 1
            fi
          '' else ''
            if readelf -lW "$out/bin/anneal-rustc-wrapper" | grep -q 'Requesting program interpreter'; then
              readelf -lW "$out/bin/anneal-rustc-wrapper"
              echo "anneal-rustc-wrapper is not static" >&2
              exit 1
            fi
          '';
        } // (if pkgs.stdenv.isDarwin then {
          RUSTFLAGS = "-C link-arg=-Wl,-dead_strip_dylibs";
        } else {
          # Cargo passes these flags only to target crates. Adding static
          # libc to buildInputs also links it into dynamic host build scripts.
          RUSTFLAGS = "-C target-feature=+crt-static -L native=${pkgs.glibc.static}/lib";
          nativeBuildInputs = [ pkgs.binutils ];
        }));

        # `anneal` finds the wrapper beside its own executable.
        annealPackage = pkgs.rustPlatform.buildRustPackage {
          pname = "anneal";
          version = "0.0.0";
          src = self;
          cargoLock.lockFile = ./Cargo.lock;
          cargoBuildFlags = [ "-p" "anneal-cli" ];
          doCheck = false;
          postInstall = ''
            install -m 0755 ${portableRustcWrapper}/bin/anneal-rustc-wrapper "$out/bin/"
          '';
        };

        # Keep databases out of the default contributor closure. The service
        # example opts into both executables and their read-only runtime roots.
        serviceManifest = let
          postgres = pkgs.postgresql_16;
          redis = pkgs.redis;
          pgRoots = pkgs.closureInfo { rootPaths = [ postgres ]; };
          redisRoots = pkgs.closureInfo { rootPaths = [ redis ]; };
        in pkgs.runCommand "anneal-service-toolchains.json" { nativeBuildInputs = [ pkgs.jq ]; } ''
          jq --rawfile pgRoots ${pgRoots}/store-paths --rawfile redisRoots ${redisRoots}/store-paths '
            .toolchains.postgres = {
              tools: {
                initdb: "${postgres}/bin/initdb",
                postgres: "${postgres}/bin/postgres",
                pg_isready: "${postgres}/bin/pg_isready",
                psql: "${postgres}/bin/psql"
              },
              read_only_roots: ($pgRoots | split("\n") | map(select(length > 0)))
            } |
            .toolchains.redis = {
              tools: {
                "redis-server": "${redis}/bin/redis-server",
                "redis-cli": "${redis}/bin/redis-cli"
              },
              read_only_roots: ($redisRoots | split("\n") | map(select(length > 0)))
            }
          ' ${toolchainManifest} > "$out"
        '';

        # Pin both halves of Playwright through flake.lock. Chromium requires a
        # private network namespace, so this closure is opt-in on Linux only.
        browserManifest = let
          driver = pkgs.playwright-driver;
          browsers = driver.browsers-chromium;
          roots = pkgs.closureInfo { rootPaths = [ driver browsers pkgs.nodejs_22 ]; };
        in pkgs.runCommand "anneal-toolchains.json" { nativeBuildInputs = [ pkgs.jq ]; } ''
          chromium=$(find -L ${browsers}/chromium-* -type f -name chrome -print -quit)
          test -x "$chromium"
          jq --arg chromium "$chromium" --rawfile roots ${roots}/store-paths '
            .toolchains.playwright = {
              tools: {node: "${pkgs.nodejs_22}/bin/node"},
              env: {
                ANNEAL_PLAYWRIGHT_CORE: "${driver}",
                ANNEAL_CHROMIUM: $chromium,
                PLAYWRIGHT_BROWSERS_PATH: "${browsers}"
              },
              read_only_roots: ($roots | split("\n") | map(select(length > 0)))
            }
          ' ${toolchainManifest} > "$out"
        '';

        devShellPackages =
          rustToolPackages
          ++ runtimeToolPackages
          ++ nodeToolPackages
          ++ nickelToolPackages
          ++ (with pkgs; [
            # Rust developer tools
          clippy
          rustfmt
          rust-analyzer

            # General build/dev utilities
            git
            jq
            python3
            uv
          ])
          ++ lib.optionals pkgs.stdenv.isLinux (with pkgs; [
            bubblewrap
          ]);
      in
      {
        packages = {
          toolchain-manifest = toolchainManifest;
          anneal = annealPackage;
          anneal-rustc-wrapper = portableRustcWrapper;
          default = annealPackage;
        };

        # `nix develop` / `nix develop --command <cmd>` gives a complete
        # contributor environment. The toolset is scoped to what the
        # Milestone 1 spikes and rules actually exercise:
        #   - Rust            : the build system itself + cargo_workspace
        #   - Nickel          : nickel_eval, the Nickel -> TS routing demo
        #   - Node + pnpm     : pnpm_workspace, the TS consumer side
        devShells = {
          # Keep reporting dependencies out of the build toolchain.
          size = pkgs.mkShellNoCC {
            packages = [
              pkgs.tokei
              (pkgs.python3.withPackages (ps: [ ps.tree-sitter ps.tree-sitter-rust ]))
            ];
          };
          services = pkgs.mkShell {
            packages = devShellPackages;
            ANNEAL_TOOLCHAIN_MANIFEST = "${serviceManifest}";
          };

          default = pkgs.mkShell {
            packages = devShellPackages;
            ANNEAL_TOOLCHAIN_MANIFEST = "${toolchainManifest}";

            shellHook = ''
              if [ -t 1 ]; then
                echo "anneal dev shell — rustc $(rustc --version | cut -d' ' -f2), nickel $(nickel --version 2>/dev/null | cut -d' ' -f2), node $(node --version), pnpm $(pnpm --version)" >&2
              fi
            '';
          };
        } // lib.optionalAttrs pkgs.stdenv.isLinux {
          browser = pkgs.mkShell {
            packages = devShellPackages;
            ANNEAL_TOOLCHAIN_MANIFEST = "${browserManifest}";
          };
        };
      }) // {
        # System-independent: the helper a consumer flake uses to add a native
        # library to its toolchain manifest (`mkNativeLibToolchain pkgs pkgs.postgresql`),
        # then references from a BUILD `cargo_workspace(native_libs = [...])`.
        lib.mkNativeLibToolchain = mkNativeLibToolchain;
      };
}
