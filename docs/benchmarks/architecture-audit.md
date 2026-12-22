# Native tool internals audit

These findings describe the earlier implementation. The [selected-test follow-up](virtualization-cargo.md) covers the replacement and the remaining Cargo layout assumption.

> This is the frozen baseline. See the [integration results](architecture.md)
> for subsequent changes. F1 identified a missing compiler identity input.
> The probes did not demonstrate an end-to-end stale Anneal cache hit for F1.
> R1 understated the risk of retaining Cargo state. The [checkpoint
> experiment](architecture-checkpoints.md) reproduced stale results.

This audit maps where Anneal depends on behavior that Cargo, rustc, pnpm, npm
and uv do not document as a contract. For each dependency it records whether
the path runs by default or by opt-in, what protects it, and what to change.
It covers the frozen pre-change source in `target/architecture/baseline-src`,
audited December 17, 2026. The machine-readable copy, with every anchor and
the baseline metrics, is [architecture-audit.json](architecture-audit.json).
[`scripts/architecture-audit/measure.py`](../../scripts/architecture-audit/measure.py)
recomputes the metrics and anchors for any tree.

References use the form `file` › `symbol`. The script stores a literal search
string for each one and resolves line numbers per tree, so a reference stays
valid after unrelated edits.

## Verdict

Most native-internal dependencies fail in a safe direction. When an assumption
breaks, Anneal runs the native tool uncached, compiles cold, or the tool
itself fails loudly. Three items are not in that category:

1. **P0. The compiler cache ignores `RUSTC_WORKSPACE_WRAPPER` (F1).** If a
   user configures a workspace wrapper, changing that wrapper does not change
   the compiler-cache key, and stale entries can be promoted to the remote
   cache.
2. **P1. Opt-in Cargo fingerprint surgery (R1).** It holds 43 of the 57
   couplings to Cargo's `target/` layout, and Anneal's own large-edit
   benchmark shows it is slower than standard mode or break-even. Delete it.
3. **P1. pnpm 11 behavior has no version gate (R2).** The pnpm path patches
   pnpm 11 internals but never checks the pnpm or lockfile version.

## Activation map

Line and test counts come from the baseline. Production lines are non-blank
lines before a file's first `#[cfg(test)]`.

| Concern | Native surface | Runs when | Prod lines | Unit tests |
| --- | --- | --- | ---: | ---: |
| cargo-compiler-cache | rustc via `RUSTC_WRAPPER`, dep-info, output naming | **Default.** Sealed `rust` actions with `CARGO_INCREMENTAL=0` whenever the wrapper binary exists. `ANNEAL_RUSTC_CACHE=0` disables it. | 2,514 | 20 |
| cargo-target-state | `target/debug` layout, `.fingerprint`, mtimes, rustc incremental | **Default locally** for selected incremental tests (non-CI, ≥10 GiB free, ≥8 GiB RAM, wrapper present). Fingerprint reuse is **opt-in**. | 3,134 | 33 |
| cargo-rule | Cargo CLI, `Cargo.lock`, `.cargo/config` merge, `cargo metadata`, JSON messages | Always | 2,342 | 16 |
| pnpm | pnpm 11 store and `index.db`, v9 lock text, `.modules.yaml`, cmd-shim | Always. Seed runs with registry pins; sanitizer runs with deterministic scripts. | 1,188 | 2 |
| npm | `npm ci`, package-lock v2/v3 JSON | Always | 1,568 | 8 |
| python-uv | `uv sync`/`venv`, `uv.lock`, PEP 425 tags, wheel `RECORD` | Always | 2,002 | 3 |
| toolchain-identity | Nix manifest, host `--version` probing | Always. Host probing is opt-in and capped at the Local tier. | 1,105 | 11 |
| advisory-native | Node/Python observation shims, discovery | Explicit commands only. Never grants inputs. | 2,089 | 12 |
| hermit | `hermit-run` | Opt-in, Linux x86_64, pinned SHA-256 | 611 | 9 |

## Findings

"Confirmed" means a probe and the code reading together prove the defect,
or prove that the check does not do what it claims. "Risk" means the
dependency is real but no harm has been reproduced.

| ID | Class | Pri | Summary | Failure direction |
| --- | --- | --- | --- | --- |
| F1 | Confirmed | P0 | Compiler-cache key ignores `RUSTC_WORKSPACE_WRAPPER` | **Stale hit**, can be promoted to the remote cache |
| F2 | Confirmed | P1 | Stale `PWD` alias can hash the wrong file in dep-info | Usually no cache store. Stale hit only if a same-named file exists. |
| F3 | Confirmed (weak check) | P2 | `"test":true` grep does not select `profile.test` | Currently masked by another filter. A wrong binary is possible if Cargo's output changes. |
| R1 | Risk, delete | P1 | Fingerprint surgery relies on Cargo's private layout and costs time | Cold or standard compile (slower, still correct) |
| R2 | Risk | P1 | pnpm 11 behavior with no version or lockfile gate | Mostly loud failures; loses determinism and caching silently |
| R3 | Risk | P2 | Wrapper rebuilds rustc's output names and edits Cargo's dep-info | Runs rustc uncached; possible warm-target staleness |
| R4 | Risk | P2 | Incremental tests rely on Cargo's mtime-only freshness | Guarded by digest-checked mtimes |
| R5 | Risk | P2 | pnpm ignores `.npmrc`, `.pnpmfile.cjs` and patch files; npm rejects `.npmrc` | Usually loud; `.npmrc` layout settings dropped silently |
| R6 | Risk | P3 | venv cleanup matches uv's output byte for byte | Loud at runtime |
| R7 | Low | P3 | Vendoring writes `.cargo-checksum.json` with no per-file checksums | Protected by fixed-output SHA-256 |
| R8 | Low | P3 | Host tool identity is the version line, or file size | Local tier only |

### F1. Compiler-cache keys ignore `RUSTC_WORKSPACE_WRAPPER` (confirmed)

- **Proof.** Probe P2 (below) shows that for workspace members, Cargo puts the
  workspace wrapper first in the argument list. `anneal-rustc-wrapper`
  therefore runs the workspace wrapper as its "rustc". The cache key K1 never
  includes the program path, and the real rustc path becomes an ordinary
  argument.
  - `crates/anneal-rustc-wrapper/src/main.rs` › `is_ignored_env_var` drops
    `RUSTC_WORKSPACE_WRAPPER` from K1.
  - K2 only adds files listed in dep-info.
  - `crates/anneal-rules/src/rules.rs` › `validate_user_env` accepts
    `env = {"RUSTC_WORKSPACE_WRAPPER": ...}`.
  - The merged `.cargo/config` keeps `[build] rustc-workspace-wrapper`.

  A changed wrapper script could therefore reuse outputs compiled with the old
  script. With Nix toolchains on an Enforced Linux host, those entries are
  Promotable, so they can reach the remote cache.
- **Same class, inferred.** `-C linker=<script in checkout>` is keyed by its
  normalized path, not its content (`handle_codegen_arg`). Linked units (bins,
  proc-macros, dylibs) are cached by default.
- **Current safeguard.** Clippy is excluded only by an action-name prefix
  (`crates/anneal-exec/src/rustc_cache.rs` › `is_eligible`). That is a
  name-based check, not a structural one.
- **Fix (small).** In the wrapper, run rustc uncached when
  `RUSTC_WORKSPACE_WRAPPER` is set or the program's basename is not `rustc`.
  Do the same when `-C linker=` points inside the sandbox, or hash those
  files into K1. Then drop the name-prefix check. As of this audit, the live
  tree still has the gap.

### F2. Stale `PWD` alias (confirmed)

- **Proof.** Probe P1 shows that Cargo runs non-member packages (vendored or
  git) with the working directory set to the package and `PWD` left at the
  workspace. `CwdAliases::detect` keeps that `PWD` as an alias, and
  `strip_prefix` accepts paths under it. But `compute_k2` joins every `cwd:`
  path to the canonical working directory. A dependency file under the
  sandbox root, outside the crate and outside `OUT_DIR`, is therefore hashed
  at `<crate>/<rel>`.
- **Impact.** If nothing exists at `<crate>/<rel>`, hashing fails and the
  result is not stored. If a same-named file exists, the key binds the wrong
  content.
- **Status.** The live tree now keeps `PWD` only when it canonicalizes to the
  working directory. That change comes from another workstream, and anchor
  `F2#2` tracks it. Add a wrapper test with `cwd != PWD` and a dependency
  file outside the crate.

### F3. Grepping Cargo JSON for `"test":true` (confirmed weak check)

- **Proof.** Probe P3 shows that the non-test library artifact line also
  contains `"test":true`, because the target object carries `target.test`.
  Selection in `crates/anneal-rules/src/cargo_workspace/mod.rs` ›
  `workspace_unit_compile_body` is correct only because two other things
  hold:
  - the `"executable":"/` filter drops non-test libraries, and
  - `--lib/--bins --no-run` builds no normal-mode bins.

  The pipeline also depends on Cargo's compact key order. If that changes,
  `test -n "$bin"` fails loudly.
- **Fix.** Match `"profile":{[^}]*"test":true}`, or parse `artifacts.json`
  structurally. The wrapper binary already depends on `serde_json` and
  supports `--anneal-*` modes. The live tree has already rewritten this body
  (anchors `F3#*` are absent there), so recheck the replacement.

### R1. Fingerprint surgery: delete it

- **What it depends on** (`crates/anneal-exec/src/test_dependencies.rs` ›
  `classify_fp_dir`, `filter_target_audited`):
  - exactly four fingerprint files per unit (`lib-<n>`, `lib-<n>.json`,
    `dep-lib-<n>`, `invoked.timestamp`), or the build-script equivalents;
  - 16-hex-digit unit IDs;
  - a hard-coded `target/debug/{.fingerprint,build,deps}` layout;
  - `invoked.timestamp` mtime ordering.

  The file has 1,155 production lines and 43 of the 57 Cargo-layout
  couplings found anywhere in the audited code.
- **Safeguards that hold.**
  - Unknown shapes become `FpKind::Other` and are stripped, which forces a
    rebuild.
  - A restore error deletes `target/` and compiles cold
    (`test_compile.rs` › `restore` match arm).
  - Only the crates.io registry source is accepted.
  - The dep-info `NO_MACROS` tail is required.
  - Every prerequisite must be an unchanged declared input.
  - `OUT_DIR` is digested before and after the build
    (`verify_watched_build_scripts`).
  - The `Launch::plan` config allowlist applies.
  - Cargo still re-checks every fingerprint Anneal keeps.

  Layout drift, such as Cargo's build-dir layout v2 or checksum freshness,
  therefore makes builds slower, not wrong.
- **Why delete.** [Large edits](large-edits.md) measured median wall time
  for this mode against standard mode:

  | Workers | Scenario | Dependencies mode | Standard mode |
  | ---: | --- | ---: | ---: |
  | 1 | Leaf | 9.75 s | 8.06 s |
  | 1 | Fanout | 15.15 s | 11.17 s |
  | 3 | Leaf | 10.96 s | 9.94 s |
  | 3 | Fanout | 9.58 s | 9.73 s |

  Checkpoint time rose by 595 to 1,719 ms per job. The wrapper's
  `vendor-test` namespace already gives registry reuse without touching
  fingerprints.
- **Fallback.** Retire `reuse_test_dependencies`. Treat the attribute as a
  no-op with a deprecation diagnostic. Removing it also removes the
  `RestoredTarget` handling in `test_compile.rs`.

### R2. pnpm 11 behavior with no version gate

- **What it depends on.**
  - `pnpm_workspace.rs` › `seed_command` stubs `Date.now` in pnpm's fetch
    worker threads and runs `VACUUM INTO` on `<store>/v11/index.db`.
  - `SANITIZE_SHARED_MODULES` hard-codes `storeDir: .pnpm-store/v11`, deletes
    `.pnpm-workspace-state-v1.json` and rewrites cmd-shim lines.
  - `parse_pnpm_lock_packages` and the seed rewriter read YAML line by line
    and assume fixed indentation.
  - Only `anneal doctor` checks the pnpm version, by parsing a Nix store
    path name.

  [pnpm sharing](../pnpm-sharing.md) scopes the feature to pnpm 11 and v9
  lockfiles, but the rule does not enforce that scope.
- **Failure direction.**
  - Usually loud: the frozen offline install fails, or the SRI check fails.
  - Silent: on other pnpm versions the seed loses determinism, so the cache
    misses. Shared snapshots also carry a `storeDir` that does not match the
    real store.
- **Fix.**
  - Require `lockfileVersion: '9.0'` during analysis.
  - Require pnpm major version 11 at install. Otherwise either fail with the
    supported range, or fall back to a plain offline install without the
    determinism steps (losing only cross-checkout sharing).
  - Replace the line-based parser with a YAML parser.

  The live tree has already removed the sanitizer block (anchor `R2#1` is
  absent there).

### R3. Wrapper rebuilds rustc's naming and edits Cargo's dep-info

- **What it depends on.**
  - `parse_invocation` predicts output file names from the crate name,
    `-C extra-filename`, `--emit` kinds and crate types.
  - `record_macro_dependencies` appends `# env-dep:ANNEAL_MACRO_CONTEXT=…`,
    or a marker meaning "no proc-macro dependencies", to rustc's `.d` file.
  - `may_supply_macros` reads that marker back from upstream `.d` files.

  In a warm target, a macro-context change forces a rebuild only because
  Cargo treats `# env-dep:` lines as environment dependencies. That is
  internal Cargo behavior.
- **Safeguards that hold.** The wrapper runs rustc uncached for:
  - version or print probes, stdin input, `-o`, and `--emit` with unknown
    kinds or `kind=path`;
  - unknown crate types and `@argfiles` (no `--crate-name` is visible);
  - non-dependency `-L` paths inside the sandbox;
  - `--test` on macOS.

  It skips storing when an expected output is missing, a `.dSYM` appears, or
  dep-info names a file outside the working directory and `OUT_DIR`. Action
  keys still include the macro context.
- **Fix.** Add a canary on the pinned toolchain: compile a two-crate fixture
  through the wrapper, check the dep-info marker round trip, and check that
  Cargo rebuilds after `ANNEAL_MACRO_CONTEXT` changes.

### R4–R8

- **R4. Incremental tests trust Cargo mtimes.** `test_compile.rs` › `stamp`
  covers every input except `.rs` files. Edits to `.rs` files rely on
  Cargo's mtime check, which `warm.rs` documents as content-blind.
  Safeguards: `restore_linked` restores mtimes only for inputs whose digest
  matches; changed inputs get a new inode and a fresh mtime; a build epoch
  retires old targets; and the automatic setting is off in CI. Keep this
  path, and rerun the warm/cold differential suite on every toolchain bump.
- **R5. pnpm ignores some configuration files.** Install inputs are only the
  `package.json` files, `pnpm-workspace.yaml` and the lockfile
  (`install_manifests`). By contrast, `npm_workspace` rejects `.npmrc`. A
  missing pnpmfile or patch file makes the frozen install fail loudly, but
  layout keys in `.npmrc` are dropped silently on pnpm versions that still
  read them. Fix: apply npm's `.npmrc` policy, and add `.pnpmfile.cjs` and
  patch files as install inputs.
- **R6. venv cleanup matches uv's output exactly.**
  - `python_workspace.py` › `normalize_venv` byte-matches uv's relocatable
    launcher header, deletes `uv_cache.json`, and rewrites `RECORD` and
    `direct_url.json`.
  - `setup_uv_boundary` works around uv 0.11 searching parent directories.
  - `uv_lock.rs` › `select_best_wheel` reimplements PEP 425 wheel ranking.

  Safeguards: `uv sync --locked --dry-run --output-format json` decides which
  packages are installed, wheels are fetched as fixed-output SHA-256
  downloads, the rewritten lock is re-parsed, and an offline sync fails
  loudly. Fix: fail when the launcher header is not found, and add the uv
  version to the environment action's identity.
- **R7. Vendoring.** `lockfile.rs` › `unpack_action` writes
  `{"files":{},"package":<sha>}`, which skips Cargo's per-file checks, and
  `merge_vendor_config` replaces registry sources. The fixed-output SHA-256
  of the `.crate` file protects the contents. This matches the standard
  `cargo vendor` contract; keep it.
- **R8. Host tool identity.** `host.rs` › `tool_fingerprint` uses the
  `--version` line for rustc, cargo, node, npm, pnpm, nickel, go, python3
  and uv, and only file size for other tools. Host toolchains are capped at
  the Local tier and refused under `--require-enforced`. Hash small tools, or
  document the limit.

## Safeguards worth reusing

- **Config allowlist.** `crates/anneal-exec/src/test_launch.rs` ›
  `Launch::plan` refuses:
  - `CARGO_HOME`, `CARGO_TARGET_DIR`, `CARGO_BUILD_BUILD_DIR` and
    `*_RUNNER` variables;
  - `.cargo` directory trees;
  - config keys other than `source`, `registries`, `net` and `env`;
  - `[env]` keys starting with `ANNEAL_`, `CARGO_` or `RUSTC`.

  Factor this into one shared predicate and apply it to
  `rustc_cache::is_eligible` and `test_vendor::enabled`. That closes F1 and
  also covers `build-dir`, `rustc-wrapper` and linker configuration.
- **Run uncached when unsure.** The wrapper parser falls back to plain rustc
  for every input it does not understand (R3). New compiler integrations
  should follow the same pattern.
- **Let the tool make the decision.** Python wheel selection is checked
  against `uv sync --dry-run`, and npm uses its documented `resolved: file:`
  rewrite on parsed JSON with a version check. These are the templates for
  replacing pnpm's text rewriting.
- **Fixed-output fetches.** Cargo uses SHA-256, npm and pnpm use SHA-512 SRI,
  and wheels use SHA-256. These checks make every registry URL guess (for
  example, `default_npm_tarball_url`) fail loudly instead of resolving to the
  wrong package.
- **Structural tier cap.** The `host:` identity prefix limits host-probed
  toolchains to `CacheTier::Local`.

## Fallback and deletion opportunities

| Opportunity | Removes | Fallback | Evidence |
| --- | --- | --- | --- |
| Retire `reuse_test_dependencies` (R1) | 1,155 production lines; 43 of 57 Cargo-layout couplings; `RestoredTarget` handling | Standard incremental mode plus the wrapper `vendor-test` namespace | Large-edits table above |
| Shared Cargo config predicate (S1) | Name-prefix clippy exclusion; F1 class | Run uncached | `Launch::plan` already tested |
| Structured Cargo JSON parsing (F3) | `grep`/`sed` shell pipeline and ERE escaping | Loud failure (as today) | Probe P3 |
| pnpm version gate plus plain offline install (R2) | `Date.now` stub, `index.db` repack and `storeDir` rewrite on unsupported versions | Plain `pnpm install --offline --frozen-lockfile` from verified tarballs | pnpm-sharing scope |
| YAML parser for `pnpm-lock.yaml` (R2) | Two line-based YAML readers (Rust parser, JS rewriter) | Not applicable | 17 lockfile-text markers in pnpm |

## Baseline complexity metrics

The script recomputes these counts. They describe the code; they are not
pass/fail gates.

| Measure | Baseline |
| --- | ---: |
| Files in audited concerns | 36 |
| Production lines / test lines | 16,553 / 5,579 |
| Unit tests in those files | 114 |
| Embedded shell, JS and Python programs (heredocs, `include_str!`) | 10 (pnpm 7, Python 1, advisory 2) |
| Distinct `ANNEAL_*` environment gates, cargo-compiler-cache | 18 |
| Distinct `ANNEAL_*` environment gates, cargo-rule | 14 |
| Distinct `ANNEAL_*` environment gates, cargo-target-state | 8 |
| Cargo `target/` layout markers | 57 (43 in `test_dependencies.rs`) |
| rustc CLI and dep-info convention markers | 73 (61 in the compiler cache) |
| Cargo JSON read as text | 8 |
| pnpm/Node package-manager internals | 13 |
| Lockfile text parsing and rewriting markers | 26 (pnpm 17) |
| Python environment internals | 17 (uv 12) |

## Verification performed

- Read the audited functions in the baseline copy, including:
  - wrapper key derivation and the conditions where it runs rustc uncached;
  - the server-side `is_eligible`, session tier and identity logic;
  - fingerprint classification and restore;
  - the selected-test launch gate and host tuning advice;
  - the pnpm, npm and uv install paths;
  - host toolchain identity.
- Ran three probes with cargo 1.99.0 and rustc 1.99.0 on macOS in a scratch
  directory, outside the repository:
  - **P1.** A Python `RUSTC_WRAPPER` logged the working directory and `PWD`.
    For a non-member path dependency, the working directory was the
    dependency's directory and `PWD` was the workspace.
  - **P2.** With both `RUSTC_WRAPPER` and `RUSTC_WORKSPACE_WRAPPER` set,
    workspace members passed `[<workspace wrapper>, rustc, …]` to the outer
    wrapper; non-members passed `[rustc, --crate-name, …]`.
  - **P3.** `cargo test --lib --bins --no-run --message-format=json` showed
    a non-test library artifact whose line contains `"test":true`
    (`target.test`), with `profile.test=false` and `executable=null`.
- `python3 -I scripts/architecture-audit/measure.py --self-test` passes. All
  31 anchors resolve in the baseline, except `F2#2`, which tracks the
  post-fix text by design.
- Not done: no end-to-end Anneal run proved a stale F1 hit, and no pnpm or uv
  probe ran because neither tool was on this host's PATH.

## Comparing after changes

```sh
# Metrics and anchor status, baseline vs current checkout
python3 -I scripts/architecture-audit/measure.py \
  --root target/architecture/baseline-src --root .
# Same as JSON, e.g. to attach to a PR
python3 -I scripts/architecture-audit/measure.py \
  --root target/architecture/baseline-src --root . --json
```

Read the anchor columns as follows:

- **Absent in the current tree:** the referenced code moved or was removed.
  Re-read the finding before closing it.
- **F2#2 present:** the `PWD` fix landed.
- **F1 anchors present:** check the nested-wrapper bypass before judging the key.

Treat metric changes as descriptive. For example, retiring R1 should cut
`cargo_target_layout` from 57 to about 14 and `cargo-target-state`
production lines by about 1,150. Do not turn those numbers into gates.
`--write-baseline` rewrites `baseline_metrics` only, and only from
`spec.baseline.root`.

At the time of this audit, before integration:

- F2's fix is present.
- The F3 pipeline and the pnpm sanitizer are gone.
- `cargo_json_as_text` dropped from 8 to 4 and `js_pm_internals` from 13 to 8.
- F1 had yet to be addressed. The [integration results](architecture.md) describe the bypass and regression test.
