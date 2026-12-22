# Rustc cache: dead per-run stores on macOS

**Result: on macOS, Anneal's rustc cache no longer writes compiler entries
whose key holds this run's random sandbox path. No later run could read those
entries. In the measured fixture this removes 3 dead stores from every warm
run and 3 from the cold run. That saves 8.5 MiB of store on the first run
and 24 KiB on each later one. Hits, misses, compiled units and oracle
results are unchanged.** No path was normalised and no safeguard was disabled.
The wrapper still compiles every bound unit under the machine compile permit.
It only skips the lookup claim and the store.

## What was wasting work

There are two cache keys:

- **K1** covers the arguments, environment, sources and `OUT_DIR` contents.
- **K2** covers every file named in rustc's dep-info and every `env:` value
  the compiler observed, verbatim.

On macOS, each `anneal test` run compiles in a fresh sandbox,
`.anneal/local/sandboxes/<key>-<pid>-<nonce>`. The vendored crates
`cpufeatures`, `serde_core` and `serde_json` call `env!("OUT_DIR")`, so their K2
contains that unique path. The result:

1. Every run misses those 3 units, which is correct, and recompiles them.
2. Every run then stores 3 new entries (rlib, rmeta and dep-info) that no
   later run can match.
3. Every run takes a producer claim for each of those keys, although no other
   run can share them.

Normalising the `env:` value in K2 would be unsound, because `env!` embeds it
in the output. A mutant wrapper that did so served a library whose
`env!("OUT_DIR")` pointed into another worktree. The integration test below
catches this.

The architecture study (`architecture-compiler.md`, finding 5) also reported 4
dead *workspace-crate* stores per run with the frozen release build. The current
tree no longer produces them for this fixture: the workspace units use proc
macros, so they are already uncached (`MACRO_CONTEXT`). The before arm below
is the current tree without this change, so it counts only the 3 vendored
units.

## The change

- **Wrapper** (`crates/anneal-rustc-wrapper/src/main.rs`): a key is *bound*
  when one of these mentions the live sandbox root (canonical, `PWD` or
  sandbox alias):
  - its normalised arguments;
  - its environment;
  - the live value of one of its dep-info `env:` entries.

  `manifest`, `fetch` and `store` requests carry `bound`. A `bypass` reply
  makes the wrapper compile without storing, still under the compile permit.
  The protocol stays at v4, because K1 and K2 are unchanged.
- **Server** (`crates/anneal-exec/src/rustc_cache.rs`): `start_session`
  marks a session *transient* only when the guest root is a per-run sandbox
  created by this process. The integrated executor passes that fact directly
  when the guest sees the unique host path. For a bound key in a transient
  session:
  - **Lookups** take no producer claim. They reply `bypass` and count a miss.
  - **Stores** write the K1 manifest, which holds only relative dep paths and
    is shared, but not the K2 entry or its blobs. They do not count as a
    store.
  - **Remote uploads** send only what was written.

  Stable roots never count as transient, so their bound keys are stored and
  reused exactly as before. Stable roots are `test-<key>`, warm owner trees,
  `run_uncached` names and Linux `/work`.

## Results

These are debug builds of the current tree, with and without the change, run
on the `cargo-external` fixture from `scripts/architecture-compiler/compare.py`
(35 compiled units, oracle test). Each step's test action is new, so Cargo runs
every time. The steps are:

- `cold` in worktree alpha;
- `peer` in bravo, with new bytes;
- `clone` in charlie, the same bytes as bravo at a new path;
- `edit` in charlie, one workspace file changed.

Each step ran in 2 trials per build, alternating before and after. The
oracle passed in every row.

| Step | Build | Hits | Misses | Stores | Store RPCs | Bypassed lookups | Store size |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| cold | before | 0 | 40 | 39 | 39 | 0 | 138,856 KiB |
| cold | after | 0 | 40 | **36** | 39 (3 manifest-only) | 0 | **130,120 KiB** |
| peer | before | 36 | 4 | 3 | 3 | 0 | +60 KiB |
| peer | after | 36 | 4 | **0** | **0** | 3 | +36 KiB |
| clone, edit | before | 36 | 4 | 3 | 3 | 0 | +44 KiB each |
| clone, edit | after | 36 | 4 | **0** | **0** | 3 | +20 KiB each |

The counters were identical in every trial. On warm runs, the 4 misses are:

- **3 path-bound units**: compiled again, now without storing.
- **1 failing probe**: `proc-macro2`'s `src/probe/proc_macro_span.rs` probe,
  which needs a nightly feature, so its manifest is never stored. Failed
  compiles are not cached by design.

The store growth that remains after the change is not compiler entries,
because those steps store none.

CPU and wall times were measured, but the machine was shared with other agents
at a load average of 339–352 on 14 CPUs, so they do not separate the builds:

| Step | Before CPU (median) | After CPU (median) |
| --- | ---: | ---: |
| cold | 26.6 s (26.3–26.8) | 27.3 s (25.8–28.9) |
| peer, clone, edit | 7.76 s (7.54–8.33) | 7.74 s (7.45–9.38) |

Earlier single trials at lower load showed warm steps at 7.9–8.5 s CPU before
and 7.75–7.84 s after. The saving is at most the hashing and writing of 3
entries, which is small against the 3 recompiles that remain. See the
[release benchmarks](virtualization-release.md) for CLI timings.

## Correctness evidence

[`crates/anneal-cli/tests/virtualization_compiler.rs`](../../crates/anneal-cli/tests/virtualization_compiler.rs)
builds two worktrees with byte-identical inputs at different paths that share
one store. The workspace contains:

- a vendored plain crate;
- a vendored crate whose build script writes `OUT_DIR/value.rs`, and whose
  library exports `env!("OUT_DIR")` and `include!`s that file;
- a root build script that turns `tag.txt` into `cargo:rustc-env=TAG`;
- a workspace proc macro that reads an undeclared `macro-input.txt`.

The oracle checks each value against the file read at run time. It also
checks that the vendored crate's `OUT_DIR` lies inside the running worktree.
The steps run in this order:

1. **cold** in alpha.
2. **peer** in bravo: shareable units hit, no store, and the path-bound crate
   misses on macOS.
3. Edit `tag.txt` in bravo, then `macro-input.txt` in bravo.
4. Edit `macro-input.txt` in alpha and run alpha again: no store, and every
   oracle passes.

| Binary under test | Result |
| --- | --- |
| this change (debug) | passes: cold stores 2, every later step stores 0 |
| current tree without the change (debug) | fails: `peer` stores 2 dead entries |
| frozen release `target/architecture/updated` | fails: `peer` stores 2 dead entries |
| mutant: `env:` values normalised in K2, `env_bound` disabled | fails: the oracle reports a stale `OUT_DIR` from the other worktree |

The undeclared-macro-input probe from `architecture-compiler.md`
(`scripts/architecture-compiler/macro_probe.py --arms anneal`) also passes with
the new build. The result is correct after an in-place edit, in a fresh tree at
the same path (an action-cache hit) and in a fresh tree at a new path.

Unit tests:

- `rustc_cache::bound_keys_in_a_transient_root_skip_claims_and_entries_but_keep_manifests`
  checks that a bound key writes 1 blob against 3, counts 2 misses and keeps
  its manifest, and that an unbound key is still stored.
- `keys_hashing_the_live_sandbox_path_are_bound` (wrapper) checks three
  things:
  - Paths inside the live sandbox are bound.
  - Normalised `__ANNEAL_CWD__` arguments, a sibling sandbox and unrelated
    paths are not.
  - Only a set `env:` dependency that names the sandbox binds a key.

## What still costs time, and why it stays

- **Path-bound vendored units (3 per warm run on macOS).** Their output
  embeds the sandbox path, so the output is correct only at that path. Reuse
  needs a guest path that recurs, as `/work` does on Linux. The macOS
  executor still gives these runs distinct paths.
  `cargo --timings` under load put `serde_json` at 2.85 s and `serde_core` at
  1.72 s.
- **Macro consumers** (`serde`, `serde_spanned`, `toml_datetime`, `toml`,
  `toml_edit` and the workspace crate) are never cached by default. A proc
  macro may read undeclared files, as the macro probe in
  `architecture-compiler.md` shows. Projects that vendor their macro inputs
  can opt in with `vendor_proc_macro_inputs`. `toml_edit` alone took 7.4 s
  under load.
- **The `proc-macro2` probe** fails by design and costs one miss.

No narrower safe invalidation was found for these. Each one either embeds the
path or reads inputs that rustc does not report.

## Trust limits

- Darwin only. On Linux the guest root is `/work`, which is never transient,
  so behaviour there is unchanged by construction. It was not measured.
- Debug builds, 2 trials, one fixture, on a heavily loaded shared machine.
  Counters are deterministic, but times are not.

## Reproduce

Inside the project Nix shell:

```sh
python3 -B scripts/virtualization-compiler/trace.py --anneal target/debug/anneal \
    --label debug-after --scratch target/virtualization/compiler \
    --output target/virtualization/compiler/data.jsonl
cargo test --locked --offline -p anneal-cli --test virtualization_compiler
```

`--verbose` records every RPC per step, and `--raw DIR` keeps each step's
stderr. The [data](history.zip "ZIP member virtualization-compiler.jsonl") holds the trace rows
(`kind: "trace"`, with a `meta` row per build) and the integration-test
counters (`kind: "itest"`) and a macro-probe run of the new build
(`kind: "macro-probe"`).
