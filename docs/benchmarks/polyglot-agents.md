# Sharing a polyglot release across concurrent checkouts

When a worker picked up a peer's previous edit, a shared store reduced
executed actions by **75%** and observed child CPU time by **56%**. For
unique edits both stores executed the same number of actions. All 380
archives passed the consumer checks. A separate 30-archive run exercised
a fix for macOS debug binaries.

## Results

Each row sums two trials, including cold builds, unchanged rebuilds,
unique edits, exchanged edits and reverts. Wall time is the sum of the
ten batch durations for each arm. The [records](polyglot-agents.jsonl)
include individual worker times. Filter on `debug_info == "none"` for
this table.

| Workers | Executions, private / shared | Child CPU seconds, private / shared | Batch wall seconds, private / shared |
| ---: | ---: | ---: | ---: |
| 3 | 84 / 54 | 29.2 / 24.9 | 18.0 / 13.8 |
| 6 | 168 / 102 | 57.5 / 42.9 | 30.0 / 18.7 |
| 10 | 280 / 166 | 87.1 / 73.9 | 26.8 / 30.9 |

| Phase, all worker counts | Executions, private / shared | Child CPU seconds, private / shared |
| --- | ---: | ---: |
| Identical cold builds | 228 / 132 | 76.5 / 71.4 |
| Unchanged | 0 / 0 | 0.9 / 0.9 |
| Unique edits | 152 / 152 | 47.8 / 47.6 |
| Exchange edits | 152 / 38 | 47.7 / 20.9 |
| Restore original inputs | 0 / 0 | 0.9 / 0.9 |

Sharing helped most when a completed result already existed. Concurrent
cold misses still did considerable duplicate work. Ten workers consumed
less aggregate CPU in the shared arm but finished later overall, particularly
on cold starts. Other builds, tests and studies ran on this machine during
measurement. With two trials per size, use these timings as observations
under contention. They cannot establish an optimal job budget or a general
speedup.

## What the benchmark checks

The [runner](../../scripts/bench-polyglot-agents.py) copies the
[polyglot example](../../examples/polyglot) into independent scratch
directories. It synchronizes one CLI process per copy at each batch start.
These are scripted build workers. The measurement excludes human and
model editing time. Each arm starts with fresh stores. The first trial
uses private stores first and the second reverses order. No shared machine
limit is set. A machine limit across one shared store would have different
semantics from the same limit applied independently to each private store.

Each worker builds `//release:bundle` with six actions. All start at API
version 1. Each checkout then gets a distinct version from 101 upward,
rotates to its neighbor's previous version, and reverts to 1. After each
timed batch the runner extracts each archive, runs the Rust binary with
`--health`, compares its response with the web manifest and expected version,
and checks the Nickel configuration, rendered HTML version and TypeScript
interface. Unchanged and restored inputs must execute zero actions and
recover the exact SHA-256 from that checkout's first archive.

Batch wall time runs from barrier release to the last CLI completion.
CPU time uses the difference in user and system time reported by
`getrusage(RUSAGE_CHILDREN)` for waited children. Archive validation
falls outside both timings.

## Debug binary regression

An initial three-worker macOS run produced three different Mach-O debug
maps containing absolute object paths. On an unchanged rebuild, two
workers received a peer's cached binary. Health checks still passed.
The archive digest check exposed the substitution.

Anneal now includes a digest of the canonical checkout path in the result
key for macOS Cargo builds with debug information. This conservatively
includes profiles that may enable debug information through Cargo settings.
Compiler input identity and the keys for checks and tests stay shareable.
Explicit `--debug-info none` allows portable build results to share.
The separate `full` run passed all 30 archive checks, including unchanged
and reverted releases. This checks within-checkout stability on hits.
It does not establish reproducibility across arbitrary clean builds.

## Repeat

Run inside `nix develop` with the matching wrapper beside the CLI.

```sh
cargo build --offline --locked --release -p anneal-cli -p anneal-rustc-wrapper
python3 scripts/bench-polyglot-agents.py target/release/anneal > target/polyglot.jsonl
python3 scripts/bench-polyglot-agents.py target/release/anneal \
  --debug-info full --workers 3 --trials 1 >> target/polyglot.jsonl
```

The recorded release build included the debug result fix on top of
`fbbc28d`. The macOS arm64 host had 14 logical CPUs and 48 GiB of RAM.
CLI SHA-256 was `632efa6e84130149b84a75d4aa38bfcfce504f2e63af7032c427cf57444fef6a`
and wrapper SHA-256 was `282354f0705a549f42c1e5292d76202f501a87c4937484e23df305bb01a318bc`.
