# Upstream acceptance corpus

All ten [pinned projects](../../scripts/fixtures/corpus/catalog.toml) passed
65 replay steps on macOS arm64. Their full baselines reported **4,200 cases,
including 40 skips**. Counts include repeated tests in different feature
configurations. Every injected fault failed in the expected checks. After
repair, every warm verification matched its clean counterpart and reused
at least one cached action.

## Results

| Project | Baseline cases | Skipped | Cases failing after edit | Warm hits | Warm time | Clean time |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| [aho-corasick](../../scripts/fixtures/corpus/scenarios/aho-corasick.toml) | 514 | 10 | 4 | 14 | 2.75 s | 10.64 s |
| [click](../../scripts/fixtures/corpus/scenarios/click.toml) | 650 | 23 | 3 | 11 | 3.90 s | 6.61 s |
| [ipywidgets](../../scripts/fixtures/corpus/scenarios/ipywidgets.toml) | 319 | 0 | 7 | 90 | 4.98 s | 13.63 s |
| [fastapi](../../scripts/fixtures/corpus/scenarios/fastapi.toml) | 14 | 0 | 12 | 405 | 8.24 s | 27.36 s |
| [ripgrep](../../scripts/fixtures/corpus/scenarios/ripgrep.toml) | 1,106 | 3 | 128 | 104 | 5.70 s | 11.93 s |
| [serde-json](../../scripts/fixtures/corpus/scenarios/serde-json.toml) | 471 | 4 | 8 | 184 | 5.68 s | 16.91 s |
| [jinja](../../scripts/fixtures/corpus/scenarios/jinja.toml) | 909 | 0 | 5 | 18 | 7.64 s | 11.98 s |
| [unified](../../scripts/fixtures/corpus/scenarios/unified.toml) | 195 | 0 | 2 | 17 | 1.18 s | 2.34 s |
| [remark](../../scripts/fixtures/corpus/scenarios/remark.toml) | 15 | 0 | 4 | 173 | 1.93 s | 6.53 s |
| [lz4](../../scripts/fixtures/corpus/scenarios/lz4.toml) | 7 | 0 | 4 | 2 | 3.87 s | 3.83 s |

Each project starts from a disposable checkout with a reviewed adoption patch.
The first verification establishes the baseline. Five projects also exercise
an upgrade. A source mutation must cause the expected failure during affected
verification. The scenario reverts the mutation and runs full verification
against retained state and again in a clean copy with a fresh store.
[Scenario assertions](../scenarios.md) compare verdicts, selected targets,
actions and test outcomes. LZ4 additionally requires identical output digests
for the CLI executable and compressed README.

The table counts failed **test cases**. It omits non-test actions such as
the failed FastAPI type check. Timings are individual observations on a
shared machine with other jobs running. Use them to inspect reuse in each
workflow. They are unsuitable for ranking tools or estimating a typical
speedup.

## What the projects exercise

- **Aho-Corasick** swaps upstream revisions from 1.1.2 to 1.1.3. Breaking
  `is_match` fails unit tests and doctests in two configurations.
- **Click** catches a short-help formatting error in pytest even though the
  code passes strict mypy.
- **ipywidgets** regenerates five version files from Nickel inputs before
  running Python protocol tests. An incompatible protocol version breaks
  seven cases.
- **FastAPI** removes a computed field in the backend. The Python contract
  tests, TypeScript type check and Node tests all fail through the generated
  client dependency.
- **ripgrep** upgrades `memchr` from 2.7.4 to 2.8.4. A change in `globset`
  reaches both its unit tests and downstream CLI integration tests.
- **serde-json** upgrades `itoa` from 1.0.14 to 1.0.19 and exercises
  default and `preserve_order` configurations with a broken Boolean serializer.
- **Jinja** upgrades the MarkupSafe binary wheel from 3.0.1 to 3.0.2. The
  filter regression passes mypy and fails pytest.
- **Unified** upgrades `vfile` from 6.0.1 to 6.0.3 using the npm lockfile.
  The parser fault passes TypeScript checking and fails Node tests.
- **Remark** runs four pnpm packages. A serialization error in
  `remark-stringify` fails downstream integration tests in `remark`.
- **LZ4** compiles C harnesses and the CLI with a pinned compiler. Returning
  one byte too few from the decoder breaks both harness and round-trip tests.

## Findings and coverage limits

The initial Remark trial had to copy the CLI and restore its executable bit.
Anneal now preserves that bit for local npm and pnpm script inputs. The saved
trial invokes the upstream CLI directly. During scouting, a separate
[Thiserror revision](https://github.com/dtolnay/thiserror/tree/95a512669395f30cf9ae10343149726c0563ed76)
exposed a macOS loader error in split procedural macro unit tests. The test
launcher now resolves the Rust standard library directory from the declared
compiler inside the sandbox. The same revision passed a separate check with
64 reported cases. Thiserror is outside the ten-project totals.

The corpus checks declared workflows after adoption. It does not measure how
much configuration `anneal init` can produce automatically. Each project's
`scope_notes` lists exclusions. FastAPI uses SQLite and omits PostgreSQL and
browser tests. ipywidgets omits browser UI tests. The JavaScript projects
trim lint and coverage dependencies. Ripgrep excludes nightly-only benches.
Serde JSON ignores a test that binds the fixed TCP port 20000 on localhost
because the sandbox denies that access. LZ4 omits long-running fuzzers.

The [recorded JSONL](corpus.jsonl) identifies the development-profile CLI,
compiler wrapper, Nix manifest, fixture hashes, upstream commits and archive
digests. The Remark entry was repeated after correcting its catalog description.
The first metadata record includes both catalog hashes. Measurements used the
macOS Seatbelt sandbox with the `LoudBestEffort` grade. The full corpus has
not been measured with Linux enforcement. Runs are serial to limit temporary
disk use. See [worktree tests](accept-workspaces.md) for concurrent coverage.

## Reproduce

Run from the Anneal repository root. The offline checks validate the pinned
catalog and saved evidence. Replaying a project requires network access for
digest-checked downloads from GitHub and the relevant package registries.
The build and test actions run with network access denied.

```sh
nix develop --command python3 -B -m unittest discover -s scripts/corpus -p 'test_*.py'
nix develop --command python3 -B scripts/corpus/run.py --validate-only
nix develop --command cargo build --locked -p anneal-cli -p anneal-rustc-wrapper
nix develop --command python3 -B scripts/corpus/run.py --list
nix develop --command python3 -B scripts/corpus/run.py --only unified,lz4
nix develop --command python3 -B scripts/corpus/run.py --jsonl target/replay.jsonl
```

The [runner](../../scripts/corpus/run.py) defaults to `target/debug/anneal`.
Use `--anneal PATH` to select another executable with a matching sibling
`anneal-rustc-wrapper`. Each scenario gets its own temporary directory under
`--scratch-dir`. The runner removes only that temporary directory.
