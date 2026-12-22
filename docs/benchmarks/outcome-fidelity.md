# Outcome fidelity: symlinks and executable bits in fetched trees

This report asks whether a pinned `github_repository` checkout written by
`anneal materialize` matches the upstream archive. It compares bytes,
executable bits and symlinks, and checks whether the upstream tests pass
against the copy. The raw rows are in
[outcome-fidelity.jsonl](outcome-fidelity.jsonl). Each row includes the
binary sha256 prefixes, and no host paths.

## Method

`scripts/outcome-fidelity/run.py` runs the same steps for each pin and
each binary (cohort):

1. The script fetches the pinned archive, checks its sha256 and indexes it
   in a stream without extracting anything. Its own Python port of
   physical symlink resolution classifies every link. This oracle shares no
   code with Anneal.
2. It creates a fresh Git workspace with a private Anneal store and a
   scrubbed environment. The workspace declares the pin with
   `github_repository` and a `command_test` that consumes it. `/vendor/`
   is ignored in Git.
3. It runs `anneal materialize //:checkout` and `--check`, then walks the
   copy with `lstat`.
4. For commander.js it also runs the upstream test
   `tests/command.executableSubcommand.lookup.test.js` with `node --test`
   in the copy. It also runs the same test through `anneal test` in the
   sandbox.
5. It records the scratch size, which is capped at 600 MiB, then runs
   `materialize --clean` and deletes the workspace.

The baseline is the prebuilt `target/outcomes/before/anneal`. The
candidate is `target/debug/anneal` with this change. Both ran on
darwin-arm64.

## Results

| Pin | Cohort | Files, bytes equal | Exec bits | Links exact | Native upstream test |
|---|---|---|---|---|---|
| tj/commander.js `6d7d1143f1a6` | baseline | 218/218 | 0/24 | 0/3 | 9 pass, 5 fail (exit 1) |
| | candidate | 218/218 | 24/24 | 3/3 | 14 pass, 0 fail (exit 0) |
| serde-rs/serde `0233d4172335` | baseline | 347/347 | n/a | 0/14 | — |
| | candidate | 347/347 | n/a | 14/14 | — |
| BurntSushi/ripgrep `3e85c6c148fd` | baseline | 230/230 | 0/5 | 0/1 | — |
| | candidate | 230/230 | 5/5 | 1/1 | — |
| clap-rs/clap `275db34ea9ac` | baseline | 633/633 | 0/1 | 0/12 | — |
| | candidate | 633/633 | 1/1 | 12/12 | — |

- The candidate's copy matched the archive exactly for all four pins. It
  had no extra paths and no mode mismatches.
- The baseline wrote every file with the right bytes. It dropped every
  symlink and every executable bit. Both cohorts got exit 0 from
  `--check`, so the baseline's own check did not notice the loss.
- commander.js's lookup test needs `fixtures/pm` to be executable. It also
  needs its three relative links: `pmlink -> pm`, `other-dir/pm -> ../pm`
  and `another-dir/pm -> ../other-dir/pm`. Against the baseline copy 5 of
  14 tests failed. Against the candidate copy all 14 passed.
- The sandbox run (`anneal test //:upstream_test`) passed for both cohorts,
  because sandbox staging already kept tree links. Only the copy that
  native tools read was wrong.
- None of the four archives contains an unsafe link, so no links were
  skipped. The rejection paths are covered by the offline tests below.
- Each cohort used a fresh store and fetched the archive over the network.
  The `wall_ms` values in the JSONL therefore measure the network fetch
  and cannot be compared. This report makes no speed claim.

## Offline tests

These tests use no network.

- `crates/anneal-cli/tests/outcome_fidelity.rs` serves a local archive.
  The archive contains the commander links, a two-hop chain, a directory
  link, `d/e/up -> ../..`, and three unsafe links: absolute, escaping, and
  `trick -> d/e/up/..`. The `..` in `trick` lexically stays inside but
  physically escapes. The tests check:
  - modes `0444` and `0555`;
  - the exact link text after materialize, `--check`, `--list` and a
    reapply;
  - the skip warnings;
  - that a retargeted link is `STALE`, refused and kept by `clean`;
  - that a symlinked `vendor/` parent is refused, even with `--force`;
  - that the sandbox view keeps the links;
  - that `http_archive` rejects a symlinked `strip_prefix`.
- `crates/anneal-exec/src/materialize.rs` has `outcome_fidelity_*` unit
  tests. They cover mode upgrades of old copies, round trips of links
  through check and clean, no write-through, and file↔link replacement.
- `crates/anneal-exec/src/staging.rs` has
  `outcome_fidelity_staging_keeps_tree_links_and_refuses_write_through`.
  Before this change, an overlapping input could be staged through a
  symlink from an earlier input. This test fails without the new guard.
- `crates/anneal-snapshot/src/tree.rs` checks physical link resolution and
  leaf classification.
- `scripts/outcome-fidelity/test_run.py` checks the oracle itself.

## Cache and compatibility

- Tree digests do not change. The tree manifest already recorded links and
  modes, and only the copy step dropped them.
- The `http_archive` `strip_prefix` script now uses `cp -R -P` and rejects
  a prefix that is a symlink. This changes the action key, so these
  archives are fetched again once.
- `.anneal/materialized` moves to format v2 only when a copy contains an
  executable file or a link. Older releases cannot read v2. Run
  `anneal materialize --clean` with the newer release before you
  downgrade.

## Limits and remaining gaps

- **Symlinks in your own checkout.** Source collection skips symlinks, so
  `verify` on commander.js's own repository still fails the same two
  lookup tests. A fix needs a symlink input kind across actions, rules,
  staging and remote execution. This change fixes only fetched and
  generated trees.
- **Warm reuse** was outside these four checkout comparisons. The
  [executor regression test](../../crates/anneal-exec/tests/warm_reuse.rs)
  separately covers content-only edits, executable-bit changes, link
  retargeting, link removal and local drift.
- **Sandbox staging of unsafe links.** `tree::materialize` still recreates
  absolute and escaping links verbatim in the sandbox, because toolchain
  and virtualenv trees legitimately point into `/nix/store`. The sandbox
  provides containment there. Only write-through between overlapping
  inputs is now refused.
- **Unsafe links are skipped with a warning.** The exit status does not
  change.
- Setup refuses to replace a directory with a link when the directory
  holds leftover empty directories or files that Anneal did not write.
- These pin runs used macOS only. Linux has not been run here.

## Replay

```sh
nix develop --command python3 -B scripts/outcome-fidelity/run.py \
  --baseline target/outcomes/before/anneal \
  --candidate target/debug/anneal \
  --scratch target/outcomes/fidelity \
  --out docs/benchmarks/outcome-fidelity.jsonl
python3 -B -m unittest scripts/outcome-fidelity/test_run.py
nix develop --command cargo test --locked --offline -j2 -p anneal-cli --test outcome_fidelity
```

Use `--only commander` to run one pin. The run needs network access for
the archives and `node` for commander.js. Scratch is removed afterwards.
