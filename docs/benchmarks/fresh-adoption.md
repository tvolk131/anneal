# Independent adoption and contributor trials

Two agents each adopted a pinned upstream release using the shipped Anneal
binary, offline guide and portable skill. Two fresh agents then received the
adopted checkouts and the same tools. Neither feature required changes to
the adopter's BUILD files. The projects stayed in scratch checkouts.

| Upstream | First adoption | Contributor regression and repair |
| --- | --- | --- |
| BurntSushi/aho-corasick 1.1.3 | Default and all-feature builds each ran 150 unit cases and 107 doctests, including five ignored examples | A stub that counted at most one match failed three new cases per target in quick verification. The fixed `count_matches` passed 155 unit cases and 103 of 108 doctests with five ignored per target in ordinary verification. |
| Pallets Click 8.1.8 | The upstream pytest suite reported 627 passes and 23 skipped or expected failures. A second target ran strict mypy. | Four tests for opt-in case-insensitive subcommands and the mypy check failed before implementation. Ordinary verification then passed with 631 pytest passes and the same 23 skips or expected failures. |

The Rust setup took about five minutes including 61 seconds of Nix setup.
It changed four files, with 23 lines of BUILD and Anneal configuration,
a Cargo lockfile and an ignore rule. Click took 5 minutes 25 seconds including
70 seconds of Nix setup. Its six files included 94 lines of BUILD and Anneal
configuration, a small helper project, a uv lockfile and ignore rules.
Both adopters kept the upstream sources and tests intact. Both contributors
found their targets and went from failing tests to passing verification
without a host test command or a build configuration change.

The contributors used the pre-change release. The final affected checks took
8.20 s for Rust and 6.24 s for Click on a busy Apple M4 Pro. These single
observations describe the workflow. Use paired trials for performance claims.

A fifth contributor used Anneal’s own graph to reject impossible compiler
cache statistics in the [agent benchmark checker](../../scripts/check-agents.py).
The new regression failed against the old checker. After the fix, managed
verification passed all 77 in-sandbox script tests on macOS, and both
saved ten-agent datasets passed. The contributor ran these targets in a
focused copy of the root graph to avoid contention with the full build.
This was a focused contribution and did not exercise the entire Rust graph.

## Repeatable fault checks

The [runner](../../scripts/replay-fresh-adoption.py) verifies both archive
digests, applies the [adoption patches](../../scripts/fixtures/fresh-adoption)
to temporary copies, and runs the original upstream tests. It extends the Rust
fixture with three partial feature configurations using `doctests = False`.
The default and all-feature targets retain their examples. Click uses a
shared locked environment and a shell test so its editor test has `sed`.
No contributor code, host test scripts or native checks are needed.

```sh
nix develop --command cargo build --release --locked -p anneal-cli -p anneal-rustc-wrapper
nix develop --command python3 scripts/replay-fresh-adoption.py --fetch
```

Omit `--fetch` to require cached source archives. The first verification
can still fetch pinned package dependencies. The [six runs](fresh-adoption.jsonl)
start with full verification and use affected verification for both the fault
and the repair. A trailing newline keeps the repaired source in the diff.
The runner rejects compilation errors or execution failures masquerading as
the expected test failures.

- Inverting `is_match` failed one unit case in each of five configurations and one doctest in each of the two documentation runs.
- Keeping the wrong paragraph in Click's short help failed three pytest cases. Type checking still passed.

These macOS trials use Seatbelt with `LoudBestEffort` isolation. They omit
upstream OS and interpreter matrices, minimum Rust versions, auxiliary Rust
crates, HTML documentation builds, Click packaging, pre-commit and pyright.
The [FastAPI and ipywidgets replays](managed-checks.md) cover generated
clients, type changes and additional runtime regressions.
