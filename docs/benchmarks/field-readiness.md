# From a loadable graph to an executed test

The [adoption survey](field-adoption.md) identified repositories with test
targets and no reported setup blockers. This follow-up used Linux arm64,
a pinned Nix manifest and an enforced bubblewrap sandbox. Each project was
extracted from its verified archive into a temporary directory with a
private store. No host tools were enabled.

## Analyze the actual targets

After `init` and `describe --json`, the runner calls `doctor LABEL --json`
on every target advertising test support. A project passes only when it has
at least one such target and all analyses succeed. Target analysis exercises
rule planning and can reject a graph that loaded successfully.

| Cohort | Passing projects | Passing test targets |
|---|---:|---:|
| [Original pins, baseline](field.zip "ZIP member field-readiness-before.json") | 22/28 | 23/29 |
| [Same pins, candidate](field.zip "ZIP member field-readiness-after.json") | 28/28 | 29/29 |
| [Expanded selection, candidate](field.zip "ZIP member field-readiness-expanded.json") | 29/29 | 30/30 |

- Bat and Zod contain spaces in source paths. A source blob may now use
  that exact path as its input key. Symbolic names retain their restrictions.
- Uvicorn, structlog and attrs use uv release cutoffs. Planning and sync
  both pass the declared cutoffs under `UV_NO_CONFIG`, preserving locked
  resolution without inheriting user settings.
- Topiary's Nickel fixtures previously caused a Cargo member to be excluded.
  Init now keeps that member in the Cargo graph.
- Pluggy joins the expanded selection through discovery of `testing/`.

## Execute two reviewed pins

We selected Jinja and Commander to exercise different package managers,
test runners and fixture conventions. They do not estimate a pass rate for
the remaining projects. [Baseline](field.zip "ZIP member field-sample-before.json") and
[candidate](field.zip "ZIP member field-sample-after.json") reports record binary and manifest hashes.
The two baseline passes through the harness used different builds. No elapsed
times are compared. Success requires exit zero, a complete successful report,
positive non-skipped case evidence and zero failed cases.

| Project | Baseline full verification | Candidate after init | Repeat |
|---|---|---|---|
| Jinja | 38 failures among 911 non-skipped cases | 911 passed | 911 passed, 36 local hits |
| Commander | 17 failing Node cases, with suite headings also counted by the old parser | 2 failures among 1,430 cases | Stopped on failure |
| Commander with explicit fixture setup | Separate experiment | All 1,430 passed, 215 local hits | All 1,430 passed, 216 local hits |

Jinja needs files under `tests/res` and changes a fixture's modification time.
The generated [Python rule](../python.md) now lists the fixtures and grants
private write access only to declared test inputs. The checkout stays unchanged.

Commander launches executable Node scripts via `/usr/bin/env`. The Linux
sandbox provides a link to the declared Nix POSIX runtime for those actions.
The original TAP parser counted 187 suite rows as additional cases, including
two failed suites. The revised parser counts individual cases.

The two outstanding default failures require relative links excluded from
source staging. The runner checks all three pinned link destinations and
adds an inline setup command in the disposable copy to recreate those
links inside the test sandbox. It preserves the upstream test command and
the independent check script. The assisted run reuses the first attempt's
store. Anneal still skips arbitrary source symlinks.

## Replay

First populate the archive cache using the [survey instructions](../../scripts/field-adoption/README.md)
with `--fetch`. Inside a Linux Nix shell with bubblewrap available, build
the CLI and wrapper, then run the following from the repository root.
The last invocation downloads locked dependencies and executes upstream
checks in enforced sandboxes. Omit it for analysis alone.

```sh
cargo build --locked -p anneal-cli -p anneal-rustc-wrapper
set -- --anneal "${CARGO_TARGET_DIR:-target}/debug/anneal" --archives target/field/adoption/archives
python3 -B scripts/field-readiness/run.py "$@" --cohort before --out /tmp/analysis-original.json
python3 -B scripts/field-readiness/run.py "$@" --cohort after --out /tmp/analysis-expanded.json
python3 -B scripts/field-readiness/run.py "$@" --verify-sample --out /tmp/verified-sample.json
```

Inspect the rows even if the runner exits successfully. A recorded application
failure is a valid observation. Each verification attempt has a 240-second limit.
