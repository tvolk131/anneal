# Sharding tests

Split a test selection across `N` independent runners with `--shard I/N`, where
both `I` and `N` are 1-based positive integers (`1 <= I <= N`).

```sh
anneal test //... --shard 1/4
anneal test --base origin/main --shard 2/4 --timings timings.json
```

Each shard executes only the test actions assigned to it and their prerequisite
build actions. Shard one also keeps any independent compile-only targets
from the original selection. Running shards `1/N` through `N/N` over the same selection covers
every selected test action once. Shared build prerequisites may run on several shards.

## How tests are assigned

Sharding uses deterministic longest-processing-time-first (LPT) greedy
assignment:

1. Validate `I/N` bounds and reject duplicate test action names.
2. Assign each selected test action a positive integer weight:
   - Without `--timings`, every test has unit weight (`1`), distributing tests
     evenly across shards (sizes differ by at most one).
   - With `--timings FILE`, matched tests use their recorded duration in
     milliseconds. Tests absent from the file use the median duration of the
     matched tests in the current selection, or `1` if no selected test appears
     in the file.
3. Sort tests by weight descending, breaking ties by action name in ascending
   lexicographical order.
4. Assign each test in order to the shard with the smallest accumulated weight,
   breaking ties by the lowest shard index.

Because sorting defines a strict total order over unique action names, the
assignment is invariant to input order. If `N` exceeds the number of selected
tests, the first `M` shards each receive one test and shards `M + 1` through `N`
run no tests.

## Timings file format

A timings file is a flat JSON object mapping test action names to positive
integer durations in milliseconds.

```json
{
  "test //crates/foo:unit": 4200,
  "test //crates/bar:integration": 18500
}
```

Produce a timings snapshot on a full run (such as a main-branch CI job) with
`--write-timings FILE`, publish it as a build artifact, and pass that same file
to every shard via `--timings FILE`:

```sh
# Main-branch job: record observed test durations
anneal test //... --write-timings timings.json

# Sharded CI matrix job: distribute work using the shared snapshot
anneal test --base origin/main --shard "${SHARD_INDEX}/${SHARD_TOTAL}" --timings timings.json
```

The output file must be new. Only executed test actions contribute timings.
Keep the timing file outside the checkout or ignore it in Git to avoid
changing the affected selection. Use independent worktrees so each shard
has its own `test --failed` history. Empty shards succeed without erasing
previous failures.

Extra entries in the timings file for tests outside the current selection are
ignored for assignment. Zero, negative, fractional, non-numeric, overflowing,
and duplicate keys are rejected, and timings files are capped at 16 MiB.

## Consistency across shards

Sharding never reads per-workspace local history under `.anneal/local/`. Local
history differs from one runner to another and would cause shards to disagree on
which tests belong where.

To guarantee complete, disjoint coverage across a matrix:

- Run every shard against the same Git commit and target selection (the same
  target pattern or the same `--base` merge base).
- Pass the same shard count `N` and the same `--timings` file (or omit it on all
  shards).
- Pair sharded runs with `--remote-cache` when shared build prerequisites are
  expensive, so prerequisite actions compiled by one shard can be reused rather
  than rebuilt on every runner.
