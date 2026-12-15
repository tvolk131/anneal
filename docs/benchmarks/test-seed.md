# Private Cargo target copies for tests

The experiment measures the time an agent waits for one selected Rust
library test immediately after a successful build of the same revision.
It uses the [34-package fixture](../../crates/anneal-analysis/tests/fixtures/cargo-external)
with a build script, Serde derives and a test that checks the current revision
and the expected report. Each arm changes the revision before the untimed
build. The order alternates each round. The test action must actually execute
and pass, even when dependency artifacts can be reused.

## Local Linux results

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

## Reproduce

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
