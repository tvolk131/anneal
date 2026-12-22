# Change-scoped selection against full verification

`anneal verify --since REF` and `--base REF` run only the targets affected by
a change. This study asks whether that selection can pass where a clean
`anneal verify --full` fails, and whether it skips targets whose action keys
changed. It ran on December 17, 2026 on Apple Silicon macOS inside
`nix develop target/virtualization/dev-profile`. Linux was not run.

Two binaries were compared. The baseline is the frozen
`target/virtualization/guarded/anneal` (`a56869fc3ba5ea65`, the first 16 hex
digits of its SHA-256). The work-in-progress build is a snapshot of
`target/debug/anneal` from the shared checkout (`c279941afb8231ec`), taken while
the selection fixes were still being made. The [records](history.zip "ZIP member confidence-selection.jsonl")
name the binary on every row.

## Method

The [runner](../../scripts/confidence-selection/run.py) creates each workspace
in a scratch directory with its own Git repository. The checkout under test is
never touched: every Git call uses `-C <workspace>`, `GIT_CEILING_DIRECTORIES`,
no global or system config and no hooks, and the top level is asserted before
the first commit. Each case also gets a fresh store and user config.

1. Commit the comparison-ref state and run `verify --full` twice. The first run
   must pass, or the case is invalid. Actions that execute again on the second
   run cannot be cached, so the key oracle ignores them.
2. Apply the case's steps: edits, deletes, `git mv` renames, new or removed
   `BUILD` files, commits, branch moves, intervening Anneal runs, or deleting
   the journal and store to simulate a fresh CI checkout.
3. Run `affected`, `plan`, `verify --since/--base` and then `verify --full`.

Fixture actions are POSIX-only and `deterministic = True`. A source file fails
its consumers when it contains a line `BAD`. Generators drop `#` comment lines,
so a comment-only edit changes a generator's key but leaves its output alone.
In the final full run, an action with `"cache": "none"` was executed, which
means its key changed after the warm run at the ref.

| Oracle | Violation when |
| --- | --- |
| `unsafe_pass` | scoped verify exits 0 and full verify does not |
| `missed_failure` | a target failing under full verify was not selected |
| `missed_key_change` | a cacheable action of an unselected target was executed |
| `scope_mismatch` | `affected`, `plan` and `verify` select different targets |
| `fixture` | the full verdict differs from the case's stated expectation |
| `false_alarm`, `refused_no_targets` | reported, not counted: scoped fails while full passes |

A workspace-wide selection skips the `missed_failure` and `missed_key_change`
checks.

The [catalog](../../scripts/confidence-selection/cases.py) has 50 named cases:

| Family (tag) | What it covers |
| --- | --- |
| nested-build | Sources below a nested `BUILD` that an enclosing target reads, through `srcs`, a generator, a `filegroup` or a root `cargo_workspace` (the reported repro) |
| added, deleted, renamed | Untracked sources, deleted declared sources, renames within and across packages and into a nested package, committed renames |
| boundary | `BUILD` files added or removed over a parent's sources, in the work tree and inside the `--since` range |
| generator, cutoff | Producer chains, comment-only cutoffs, dependency edges added or removed, removed producers and packages |
| config, toolchain, macro | `anneal.toml` policy, `env`, `.gitignore`, `Cargo.lock`, member `Cargo.toml`, `.bzl` macros including a transitive load from a nested package |
| history | `--since HEAD~2` with a revert, `--base main` after main moved, staged plus unstaged edits, delete-then-re-add |
| symlink, ignored, state | A symlinked source into another package; gitignored declared inputs, also after unrelated runs, repeated runs and with no journal or store |
| repo-shape, quoting, mode, unowned | Workspace in a Git subdirectory, non-ASCII and space paths, mode-only edits, unowned root files |

The random suite builds a seeded graph of three to seven directories, mostly
packages, with generators and tests whose sources may cross nested `BUILD`
files. About a third of the graphs have a gitignored declared source. Each
trial applies one to three edits. Edits poison, comment, extend, rename, delete
or add sources. They also add or drop dependency edges, split or merge
packages and add targets. The edits stay dirty, are staged, or are committed
and compared with `HEAD~1`. A seed reproduces only with the same generator
version, which the records include.

## Results

| Binary | Suite | Cases | Clean | Unsound | Violations (rows with each kind) |
| --- | --- | ---: | ---: | ---: | --- |
| baseline | catalog | 50 | 36 | 14 | unsafe pass 12, missed failure 12, missed key change 14 |
| work in progress | catalog | 50 | 50 | 0 | none |
| baseline | random, seeds 1-150 | 150 | 142 | 8 | unsafe pass 1, missed failure 2, missed key change 8; refused 16 |
| work in progress | random, seeds 1-150 | 150 | 150 | 0 | refused 12 |

Every baseline violation in the catalog involved one of three things. The
first is a source below a nested `BUILD`, read by a target in an enclosing
package or by that target's consumers. The second is a symlinked source. The
third is a gitignored declared input. The 14 cases are the four Cargo cases
with a nested `BUILD` (including cold CI), the four cross-package POSIX cases
plus one cold-CI variant, the symlink case and four gitignored-input cases.
The random violations had the same causes. In seven trials, each missed
target read a changed file below a nested package or consumed such a target.
In seed 141, the edited file was a gitignored declared source, so Git never
reported it. Four of the 16 baseline refusals also involved files below a
nested package. The work-in-progress build selected the enclosing possible
readers for them. For the remaining 12, neither binary found a
target that declares the changed file.

All other families passed on both binaries. These include deletions, renames,
boundary moves, generator cutoffs, macro edits, policy edits, merge-base and
multi-commit ranges. `affected`, `plan` and `verify` never disagreed on a
selection. Each suite took 67 to 79 seconds of Anneal time on a heavily loaded
machine, and no workspace exceeded 5 MB.

The Rust regression test
[`confidence_selection.rs`](../../crates/anneal-cli/tests/confidence_selection.rs)
runs 12 tests derived from these cases with the same three oracles in about
five seconds. It
passed 12 of 12 against the work-in-progress build. With
`ANNEAL_SELECTION_BIN` pointing at the baseline, it failed six. These are the
Cargo repro, three cross-package cases, the symlink case and the gitignored
input case.

## Findings

**Sources below a nested BUILD (fixed in the work-in-progress build).** The
baseline mapped a changed file only to its nearest enclosing package, then
followed reverse dependencies. A root `cargo_workspace` whose member crate has
its own `BUILD`, or a target whose `srcs` reach below a nested `BUILD`, was not
selected. In the reported repro, `crates/foo/src/lib.rs` broke a unit test.
`verify --since HEAD` exited 0 after running only `//crates/foo:docs`, with the
warning that no selected action takes the file as an input. `verify --full`
failed in `//:ws`. The same gap hid generators and their consumers through
`deps`, `filegroup` exports, new module files and member manifests. Random
graphs hit it whenever a target read a file below a nested package.

**Symlinked sources (fixed).** A source declared as `p/link.txt ->
../q/real.txt` changed when `q/real.txt` was edited. Only `//q` was selected,
and the scoped run passed while the full run failed.

**Gitignored declared inputs (fixed).** Edits to an ignored file named in
`srcs` never reach the Git change set. On the baseline, `verify --since HEAD`
selected nothing and exited 0. The work-in-progress build selects targets that
declare ignored inputs on every run. That needs no recorded state, so it also
held after unrelated runs and on a cold checkout.

**Empty selections are refused.** When every changed file belongs to a
package without targets, scoped verify exits 2 and reports that the changed
files have no verification targets. Full verification passes. This fails
closed by design (see [confidence](confidence.md)). The sweeps record these
refusals as `refused_no_targets` and do not count them as violations.

## Limits

- Fixtures use POSIX actions plus a small Cargo workspace. The pnpm, npm and
  Python workspace rules also consume whole directories but were not exercised
  because they need locked offline dependencies.
- The key oracle sees only cacheable actions. It cannot detect undeclared
  runtime reads, and it says nothing about uncacheable actions.
- Over-selection is allowed and was measured. On average, 43% of the targets
  selected in random runs had a changed key, and 75% did in the
  work-in-progress catalog. The rest were cache hits.
- The work-in-progress build was a moving target. Later builds of the shared
  checkout were not rerun here.

## Reproduce

```sh
nix develop "$PWD/target/virtualization/dev-profile" --command \
  python3 -B scripts/confidence-selection/run.py --anneal target/debug/anneal \
  --random 150 --seed 1 --budget 1200 --jsonl target/confidence/selection.jsonl
nix develop "$PWD/target/virtualization/dev-profile" --command \
  python3 -B scripts/confidence-selection/run.py --summarize target/confidence/selection.jsonl
nix develop "$PWD/target/virtualization/dev-profile" --command \
  cargo test -p anneal-cli --test confidence_selection --locked --offline -j2
python3 -B scripts/confidence-selection/test_run.py
```

The runner exits nonzero on any counted violation or invalid case. Use
`--tag <family>` or `--case <name>` to narrow it. Use
`--no-catalog --only-seed N --keep` to replay and keep a random trial.
