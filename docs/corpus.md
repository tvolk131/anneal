# Repository corpus

Anneal is checked against four tiers of real repositories. One inventory
covers them all, with a single selector and named run profiles.

| Tier | Size | What runs | Defined in |
| --- | ---: | --- | --- |
| `core` | 10 | Reviewed `anneal scenario` integrations: verify, fault, revert, clean vs warm | [`catalog.toml`](../scripts/fixtures/corpus/catalog.toml) |
| `wave` | 22 | Same as core, for the expanded cohort | [`wave/catalog.toml`](../scripts/fixtures/corpus/wave/catalog.toml) |
| `survey` | 79 | Pinned source materialized in scratch, then static discovery only | [`survey/catalog.toml`](../scripts/fixtures/corpus/survey/catalog.toml) |
| `examples` | 9 | Offline `impact` and `plan` contract checks | [`scripts/contracts/check.py`](../scripts/contracts/check.py) |

Every upstream is pinned as an Anneal `github_repository` declaration: a
full 40-hex commit and the SHA-256 of the compressed GitHub archive. The
survey declarations are generated from the
[adoption survey manifest](../scripts/field-adoption/corpus.json) into
[`survey/sources/BUILD.anneal`](../scripts/fixtures/corpus/survey/sources/BUILD.anneal).
The existing core and wave pins, scenarios and saved histories
(`docs/benchmarks/corpus.jsonl`, `wave-corpus.jsonl`, `field-adoption.json`)
are unchanged.

Run everything below from the repository root inside `nix develop`. The
scripts need Python 3.12 or later, which `nix develop` provides.

## Check the corpus offline

```sh
python3 -B scripts/corpus/corpus.py validate
python3 -B -m unittest discover -s scripts/corpus -p 'test_*.py'
```

`validate` needs no network and no Anneal binary. It fails if:

- a core or wave catalog, scenario, patch or pin is invalid (the
  [`run.py`](../scripts/corpus/run.py) rules),
- the generated survey files are not a byte-for-byte regeneration of the
  manifest, or any survey pin differs from it,
- a survey target name shadows a reviewed pin, or the survey pins a
  revision that a reviewed executable integration already runs,
- two tiers give the same repository and commit different archive digests,
- a tier's size differs from `[tiers].expected` in
  [`profiles.toml`](../scripts/corpus/profiles.toml), or
- [`next-corpus-inventory.json`](benchmarks/next-corpus-inventory.json)
  is stale.

After a deliberate change, regenerate the files and review the diff.

```sh
python3 -B scripts/corpus/survey.py generate          # after repinning the survey manifest
python3 -B scripts/corpus/corpus.py inventory --write  # after any tier change
```

To have Anneal itself analyze all 79 survey declarations, without fetching,
add a binary to the check.

```sh
python3 -B scripts/corpus/survey.py check --anneal target/debug/anneal
```

## Overlapping upstreams

Some upstreams appear in more than one tier. These are deliberate and
recorded, not deduplicated. Each tier keeps its own pin.

```sh
python3 -B scripts/corpus/corpus.py inventory --overlaps
```

| Upstream | Tiers | Relation |
| --- | --- | --- |
| `BurntSushi/ripgrep` | core `14.1.1`, survey HEAD | distinct revisions |
| `pallets/jinja` | core `3.1.6`, survey HEAD | distinct revisions |
| `PyO3/maturin` | survey HEAD, examples `native` | distinct revisions |
| `fastapi/full-stack-fastapi-template` | core `0.8.0`, examples `openapi` | shared revision, identical digest |

The survey catalog lists each overlap with a reviewed pin under
`[[repositories.overlaps]]`. If a new overlap appears, generation records
it and the validator rejects any stale catalog.

## Select entries

All commands share one deterministic order: tier, then id. Selection
never depends on dates or randomness.

```sh
python3 -B scripts/corpus/corpus.py list --tier survey --tag rust
python3 -B scripts/corpus/corpus.py list --only ripgrep              # core and survey entries
python3 -B scripts/corpus/corpus.py list --only survey:ripgrep
python3 -B scripts/corpus/corpus.py list --tier survey --shard 2/4   # every 4th entry, from the 2nd
python3 -B scripts/corpus/corpus.py list --tier survey --sample 10 --seed 7
python3 -B scripts/corpus/corpus.py list --tier survey --survey-selection smoke
```

- `--tag` matches a survey category, a scenario language or rule, or
  `contracts` for examples.
- `--shard K/N` partitions the selected list. The N shards are disjoint
  and together cover it.
- `--sample` ranks entries by a SHA-256 of `seed:tier:id`.
- The `smoke` survey selection is the smallest archive in each of the
  seven categories, plus every repository that overlaps a reviewed pin.
  Today that is 9 repositories and 1.9 MiB of archives.

## Materialize a survey repository

```sh
python3 -B scripts/corpus/survey.py discover --only ripgrep \
  --anneal target/debug/anneal --scratch-dir target/next/corpus --max-scratch-mib 450
```

For each repository, the harness takes these steps:

1. It creates a private directory under the scratch root. This contains a
   wrapper workspace, an Anneal store and `TMPDIR`.
2. It copies the checked-in `github_repository` declaration byte for byte
   into the wrapper `BUILD.anneal`. A `command_test` routes the tree to
   `checkout/`. Its command only fails, and it is never run.
3. It initializes a Git repository in the wrapper with hooks disabled.
   `anneal materialize` requires one. No other repository is touched.
4. It runs `anneal materialize //:checkout`. Anneal downloads the archive,
   checks its digest, extracts it in its sandbox and writes read-only
   copies. Only the producer runs.
5. An independent Python reader verifies the compressed archive digest and
   streams its members without extracting them. It checks the checkout
   against every file's relative path, content hash and executable bit,
   and every symlink's relative path and target text. A mismatch fails
   the repository before discovery.
6. It runs `describe --json`, `init --dry-run --json` and `audit --json`
   in the copy. These are static. `GIT_CEILING_DIRECTORIES` hides the
   wrapper repository.
7. It fingerprints the copy before and after discovery. Any change fails
   the repository. `.anneal/` state is excluded.
8. It deletes the directory, unless you pass `--keep` to review the copy by
   hand.

The harness builds Anneal command lines only through an allowlist:
`materialize //:checkout` plus the three discovery commands. It never runs
`verify`, `test`, `build`, `run`, `setup` or `scenario` for a survey
repository, so survey code never executes. Child processes lose every
`ANNEAL_*` variable except `ANNEAL_TOOLCHAIN_MANIFEST` and every `GIT_*`
variable. They also get `GIT_CONFIG_GLOBAL=/dev/null`.

The scratch root is sampled while each child runs. If it exceeds
`--max-scratch-mib`, the child is stopped and the repository fails. Use
`--jsonl` to record a metadata header and one record per repository. Each
record holds pins, materialize time, file and byte counts, discovery
summaries and peak scratch. The `fidelity` field reports the canonical
archive index digest and up to ten missing, extra and changed paths per
category. Compare `checkout.sha256` with `fidelity.archive_tree_sha256`.
Older records without that field measured only aggregate sizes and counts.

## Profiles

```sh
python3 -B scripts/corpus/corpus.py profiles
python3 -B scripts/corpus/corpus.py run --profile ci --anneal target/debug/anneal --dry-run
```

| Profile | Steps | Needs |
| --- | --- | --- |
| `offline` | validate, unit | Python only |
| `ci` | validate, unit, analyze, examples, survey smoke (9) | Anneal binary, `nix develop`, about 2 MiB of downloads |
| `scheduled` | the `ci` steps with all 79 survey repositories, plus all 32 core and wave scenarios | Anneal binary and wrapper, `nix develop`, network, `--allow-reviewed-execution` |

- `--dry-run` prints the resolved plan: commands, selected ids, budgets.
- `--shard K/N` applies to the examples, survey and scenario lists.
  `validate`, `unit` and `analyze` run in every shard.
- The `scenarios` step calls `run.py` with the shard's ids. It runs
  reviewed upstream tests inside Anneal sandboxes. The profile refuses to
  start it without `--allow-reviewed-execution`.
- The survey step stays discovery only in every profile.
- Results go to `--out-dir` (default `target/corpus/results`):
  `summary.json`, `survey.jsonl` and `scenarios.jsonl`.

The survey and examples steps keep scratch under `--scratch-dir` (default
`target/next/corpus`) within `max_scratch_mib` (450). The scheduled profile
allows 4,096 MiB per executable scenario to accommodate Linux debug builds.
The [weekly workflow](../.github/workflows/corpus.yml) partitions each
platform into four shards and uploads each shard's summary and detailed
records, including partial results on failure. A final [acceptance check](../scripts/outcomes/acceptance.py)
validates the union of the shards on each platform. It rejects omissions,
duplicate entries, mismatched pins, empty test suites, missed faults and
failed recovery checks.

The third macOS shard replays [35 missed regressions](benchmarks/outcome-mutations.md#replay-the-35-regressions)
in eight disposable checkouts. Each edit must fail its reviewed Anneal
action and native suite. Full verification must pass after the edit is
reverted. The shard uploads the individual results in `mutations.jsonl`
and the run summary in `mutations-summary.json`.

The fourth macOS shard also compares the [release compatibility checks](benchmarks/outcomes.md#release-compatibility)
against direct execution using the services development shell. It uploads
`compatibility.jsonl` alongside the corpus results. These release comparisons
have their own checks and do not count toward the 32 core and wave scenarios.
The acceptance job rechecks both downloaded macOS reports and requires
the mutation and scenario binary hashes to agree on the third shard.

## Limits

- The archive comparison covers regular files and symbolic links. It
  excludes empty directories, timestamps, ownership, and permissions
  other than the executable bit. The content check does not follow links.
- The survey pins are moving-HEAD snapshots from the day of the survey.
  GitHub archives can in rare cases be repacked, which changes the digest.
  Anneal then fails closed with a digest mismatch, and the record shows the
  failing repository.
- Discovery treats each copy as a plain directory with no Git history, as
  the original survey did. Results that depend on Git state are absent.
- The examples tier checks impact and plan routing only. It does not build
  or run the examples.

See the [79-archive comparison](benchmarks/outcomes.md#archive-fidelity) and
the [earlier corpus study](benchmarks/next-corpus.md).

## From discovery to an executable suite

An upstream can also appear in the [reviewed graduate catalog](../scripts/fixtures/corpus/graduates/catalog.toml).
This links a separate executable scenario to the survey's existing revision
and SHA-256. The survey command remains read-only. The reviewed scenario
runs a baseline, injects a fault, checks that affected verification reports
a failed case, and compares the repair against a fresh run.

The [scheduled workflow](../.github/workflows/corpus.yml) runs these
scenarios on both platforms. On macOS it also requires the independent
native suite under Seatbelt, with a matching baseline, failed case and
recovery. The Linux job runs managed checks only. The acceptance step
verifies that each expected source appears exactly once per platform,
checks the hashes of the scenario files and patches, and reports the number
of native comparisons separately. A native comparison must confirm a
passing baseline, a failing test case and a passing repair. A runner crash
with no failed cases fails acceptance. Both runners must execute the same
number of non-skipped cases. Differences in totals require a declaration
in the catalog. For example, stable Rust counts ignored
nightly-only cases in the total for `anyhow`.

```sh
python3 -B scripts/outcome-adoption/run.py validate --check-inventory
python3 -B scripts/outcome-adoption/run.py list
```

See the [runner guide](../scripts/outcome-adoption/README.md) for
execution options and the scope of the reviewed commands.
