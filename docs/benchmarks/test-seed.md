# Cargo test reuse

## Source edits on macOS

Use the [macOS package tree option](../cargo-check.md#private-package-trees-on-macos)
to avoid staging and deleting every dependency on each edit. To try it on
the portable 34-package fixture, build both binaries from the same checkout.

```sh
nix develop --command cargo build --locked -p anneal-cli -p anneal-rustc-wrapper
nix develop --command python3 scripts/bench-test-seed.py target/debug/anneal --edits --rounds 3
```

The script primes both settings, changes the revision once per pair and
alternates which setting runs first. It skips the preparatory build. Each
JSON line reports elapsed seconds and compiler cache counters for a selected
test that had to execute and pass. `seeded` means `warm_tests` was enabled.
Both settings start each test with a fresh Cargo target.

### Large workspace measurements

In a separate macOS/APFS workspace, 728 packages expanded to 37,744 files
and roughly 1.2 GiB in the vendor directory. Reuse keeps one such directory
per checkout. Physical disk use depends on filesystem sharing. Each reuse
checks package digests and file metadata, including change times, without
rereading the contents of every file.

We ran three paired edits to one Rust unit test, alternating the order after
an excluded warm-up. Both settings compiled the same test binary within each
pair and ran one case via `--case`. The package used test profile
`opt-level = 0` and `debug = 0`. Anneal used debug binaries, four action jobs
and three machine jobs. Each run reused 1,456 dependency actions and ran the
test action. The setup and cleanup figure sums `materialize` and `teardown`
from `anneal test -v`. Total time includes compilation and test execution.

| Edit | Reuse | Setup + cleanup | Cargo | Total |
| --- | --- | ---: | ---: | ---: |
| 1 | Off | 16.33 s | 48.90 s | 66.10 s |
| 1 | On | 0.67 s | 54.24 s | 55.39 s |
| 2 | Off | 20.67 s | 76.17 s | 97.68 s |
| 2 | On | 1.05 s | 90.33 s | 91.82 s |
| 3 | Off | 23.73 s | 63.14 s | 87.56 s |
| 3 | On | 1.14 s | 117.39 s | 119.10 s |

Median setup and cleanup fell by 95%. The machine was heavily loaded
and Cargo time varied by more than a minute. The third edit took longer
overall with reuse, and the median total rose from 87.56 s to 91.82 s.
These runs establish a reduction in staging overhead. Measure total time
on an idle host before drawing conclusions about the full edit loop.

## Private target copies on Linux

The experiment measures the time an agent waits for one selected Rust
library test immediately after a successful build of the same revision.
It uses the [34-package fixture](../../crates/anneal-analysis/tests/fixtures/cargo-external)
with a build script, Serde derives and a test that checks the current revision
and the expected report. Each arm changes the revision before the untimed
build. The order alternates each round. The test action must actually execute
and pass, even when dependency artifacts can be reused.

### Local Linux results

Docker on Apple silicon, Bubblewrap, Nix Rust 1.95, optimized Anneal and wrapper,
debug Cargo profile, 14 December 2026. Other validation ran concurrently.
Times include CLI startup, analysis, staging, running Cargo and teardown.

| Test sandbox | Round 1 | Round 2 | Round 3 | Median |
| --- | ---: | ---: | ---: | ---: |
| Fresh target | 3.214 s | 3.588 s | 3.391 s | 3.391 s |
| Private target copy | 0.945 s | 0.742 s | 0.661 s | 0.742 s |

The median fell by 78%. Each fresh target had 40 compiler cache hits and
one miss. The private copies had zero compiler cache lookups. An earlier
release run on the same fixture measured medians of 2.908 s and 0.688 s.

This measures a single checkout and a matching build. It excludes the
initial build cost. Other target sizes, filesystems and concurrent worktrees
can make copying slower or more expensive. No physical space saving was
measured here. The [Linux option](../cargo-check.md#private-target-copies-on-linux)
defaults to disabled.

### Reproduce on Linux

Use the repository's Linux Nix shell or the following Docker invocation
from a trusted checkout. It uses the existing privileged sandbox test
container and needs access to the fixture's pinned crates.

```sh
ANNEAL_LINUX_NIX=1 ANNEAL_LINUX_SANDBOX_COMMAND='
  set -e
  cargo build --locked --release -p anneal-cli -p anneal-rustc-wrapper
  python3 scripts/bench-test-seed.py /target/release/anneal --rounds 3
' ./scripts/test-linux-sandbox-docker.sh
```

The [CLI regression](../../crates/anneal-cli/tests/agents.rs) separately
checks that the test can read a marker placed in the target, that writing
to it leaves the original intact, and that a source change forces an
empty target.
