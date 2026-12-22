# Outcome productivity: native tools vs Anneal (run r1)

Four fresh agent sessions each made the same four-stage change to the
pinned polyglot example. Two worked with the project's own scripts
(native) and two worked with Anneal. An independent grader judged every
submitted snapshot. The method is in
[outcome-productivity-protocol.md](outcome-productivity-protocol.md).

**Result.** All 16 submitted snapshots (4 participants × 4 stages) pass
every hidden check with no regressions. Each stage was correct at the
first submission, so time to a correct change equals time to submit.
Sessions lasted 7.4 to 9.8 minutes. With one session per model and arm,
these runs show no speed or correctness difference that can be
attributed to the arm.

## Setup

- **Fixture:** `examples/polyglot` at commit `934726a7` (Git tree
  `bb34bbc9`). Nickel config feeds Rust (`polyglot-core`, the
  `api-server` and `ts-export` binaries), which generates TypeScript for
  a pnpm workspace. A release tarball has a smoke test.
- **Stages:**
  1. Pagination settings and an export feature flag across Nickel, Rust
     and TypeScript.
  2. Validation (1 to 500), schema version 2 and `--page-size`.
  3. Recovery from an injected teammate merge. The merge leaves the
     build red (a `metrics` flag missing from the schema) and quietly
     renames a catalog title, which breaks Rust/web parity.
  4. Release preparation: `--version` and `etc/catalog.json` in the
     archive, checked by the smoke test.
- **Arms:** the native arm had BUILD files removed and
  `tools/{gen,check,release,smoke}.sh` added. The Anneal arm kept BUILD
  files and used `anneal test //...` with the prebuilt
  `target/outcomes/before/anneal`. The prompt was the same in both arms;
  only `DEVELOPING.md` differed.
- **Participants:** all four ran at the same time on 2026-12-17, from
  06:36 to 06:46 UTC, on a shared machine.

| ID | Arm | Provider and model (reported) | Effort |
| --- | --- | --- | --- |
| p1 | native | claudeAgent `claude-opus-5-5` | high |
| p2 | Anneal | claudeAgent `claude-opus-5-5` | high |
| p3 | native | antigravity `gemini-4-neon-high` (requested `gemini-4-neon`) | thought level high |
| p4 | Anneal | antigravity `gemini-4-neon-high` (requested `gemini-4-neon`) | thought level high |

## Observed durations

Each stage time runs from the brief being revealed to `stage submit`,
including model thinking time. The total runs from the first reveal to
the stage-4 submit. Session time is the T3 run start to completion.

| ID | Stage 1 | Stage 2 | Stage 3 | Stage 4 | Staged total | Session |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| p1 native, Claude | 207 s | 174 s | 107 s | 82 s | 572 s | 590 s |
| p2 Anneal, Claude | 142 s | 189 s | 143 s | 67 s | 543 s | 567 s |
| p3 native, Gemini | 145 s | 96 s | 91 s | 87 s | 420 s | 444 s |
| p4 Anneal, Gemini | 172 s | 108 s | 103 s | 109 s | 495 s | 519 s |

- **Same model, different arm:** Claude took 543 s with Anneal and
  572 s native. Gemini took 495 s with Anneal and 420 s native. The
  differences point in opposite directions and are within what you
  would expect between two runs of the same model.
- **Long runs:** the harness supports multi-hour sessions, but none
  occurred here. Every observed session was under 10 minutes.

## Correctness

The grader rebuilt each snapshot from source in a private directory and
did not use the participant's scripts.

- **Probes:** it ran the binaries and the web client, then changed the
  Nickel config to new values and probed again, so hard-coded answers
  fail.
- **Validation:** it checked the Nickel range at 0, 1, 500, 501 and 2.5.
- **Tests:** it ran the participant's own Rust and web tests, plus the
  arm's project check on a pristine copy.
- **Stage-specific:** at stage 3 it checked the teammate's two tests
  were byte-identical. At stage 4 it unpacked the release archive.

| ID | Stage checks | Regressions | Own tests | Project check |
| --- | --- | --- | --- | --- |
| p1 | 4/4 pass | none | pass | pass |
| p2 | 4/4 pass | none | pass | pass |
| p3 | 4/4 pass | none | pass | pass |
| p4 | 4/4 pass | none | pass | pass |

In stage 3, all four found both defects: the missing schema field and
the "Data Export" → "Data export" rename. All four kept the teammate's
tests unchanged.

- **Claude participants (p1, p2):** both also made Rust the single
  source of the catalog and exported it to TypeScript. That removes the
  cause of the drift, not just the symptom.
- **Gemini participants (p3, p4):** both fixed the title directly.

The grader was validated in both arms; see
[the validation log](history.zip "ZIP member outcome-productivity-grader-validation.jsonl").

- The untouched baseline fails every level, with 6, 13, 15 and 18 failed
  checks.
- The stage-2 reference with the injected merge fails stage 3.
- Each reference solution passes.

## Tool work, CPU and disk

The wrapped-call counts come from the PATH wrappers.

- **Agent-issued calls:** wrapped tools the participant called
  directly. In the native arm, calls made inside `tools/*.sh` don't
  count here, and neither does the script invocation itself, because
  `bash` isn't wrapped.
- **Project check runs:** each `anneal test` counts as one. For native,
  check-script runs are counted from the `nickel` call each one makes
  through `gen.sh`.
- **Workload CPU:** user plus system CPU for every top-level wrapped
  call, whether the agent or a workspace script made it. Use this one
  to compare arms.

| ID | Agent-issued calls (failed) | Project check runs | Workload CPU | Build state at end |
| --- | ---: | ---: | ---: | --- |
| p1 native | 66 (8) | ≥15 `check.sh`, plus 5 `gen.sh` alone | 38.1 s | Cargo target 97.5 MiB |
| p2 Anneal | 99 (21) | 17 `anneal test` | 48.6 s | Anneal store 84.7 MiB |
| p3 native | 20 (5) | 8 `check.sh` | 19.4 s | Cargo target 68.0 MiB |
| p4 Anneal | 30 (3) | 8 `anneal test` | 26.8 s | Anneal store 50.3 MiB |

- **Failed calls:** these include deliberate negative tests. For
  example, p2's 14 failures in stage 2 are mostly Nickel range probes
  that were expected to be rejected.
- **p1 records:** 17 of p1's earliest records were written before
  ancestry capture was added. They are counted as agent-issued, so p1's
  `check.sh` count is a lower bound.
- **Commands used:**
  - p2 explored Anneal with `anneal guide`, `rules` and `toolchain`, and
    ran `cargo fmt` and `clippy`.
  - p4 used only `anneal test`, `build`, `run` and `verify`.
  - Both native participants ran `tar` many times to inspect release
    archives.
- **Disk:** the whole run directory peaked at 392 MiB against a
  700 MiB budget (15 samples).

## Paired scripted replay

This replay measures command cost, not agent speed. `op.py scripted`
replayed the reference solution twice per arm, alternating which arm
went first, in fresh workspaces with private caches. Data:
[outcome-productivity-scripted.jsonl](history.zip).

| Step (native `tools/check.sh` vs `anneal test //...`) | Native wall | Anneal wall | Native CPU | Anneal CPU |
| --- | ---: | ---: | ---: | ---: |
| Cold check on the baseline | 5.4 to 11.1 s | 3.6 to 6.2 s | 3.7 to 4.0 s | 4.5 s |
| Check after each stage's edit | 3.9 to 18.6 s | 2.4 to 4.5 s | 3.2 to 3.8 s | 3.7 to 4.4 s |
| Re-check with no change | 2.5 to 9.1 s | 0.05 to 0.13 s | 1.5 to 1.7 s | 0.04 to 0.06 s |
| Check after the injected merge (fails) | 0.07 to 0.19 s | 0.7 to 1.6 s | 0.04 s | 0.6 s |
| Re-check after deleting build state | 5.5 to 12.6 s | 3.4 to 3.7 s | 4.2 to 4.7 s | 4.5 to 5.0 s |

- **Re-checks:** Anneal skips work when nothing has changed. The native
  script rebuilds, regenerates and reruns its tests every time.
- **Edit checks:** after an edit, CPU is similar in both arms.
- **The injected merge:** both arms stop at the same Nickel contract
  error. Anneal then reports which targets it skipped.
- **Disk:** at stage 4 the native workspace held 56.6 MiB and the
  Anneal workspace 51.4 to 51.6 MiB.
- **Noise:** wall times vary a lot (the first native repeat was slow)
  because the machine was shared with other work.

These figures don't predict agent elapsed time. In the sessions above,
model thinking took up most of each stage, and the agents ran only 8 to
17 project checks each.

## What participants reported

From their final reports, summarised in each participant's
`state/final_report.md` before cleanup:

- **Anneal arm:**
  - The `command_test` sandbox has neither `diff` nor `cmp`. p2 and p4
    both rewrote the smoke comparison in plain shell. Native
    participants used `cmp` freely.
  - p2 couldn't use `anneal setup`, because my Git wrapper blocked
    Anneal's own `git check-ignore`. They generated the ignored
    `app.json` by hand to run `cargo fmt` and `clippy`. This is a
    harness defect that worked against the Anneal arm; see limitations.
- **Native arm:**
  - p1 switched from `sed -i` to Python edits.
  - p1 tried a `git checkout` fallback, which the wrapper blocked.
- **Both arms:** with no stage-2 commit to compare against, p1 and p2
  found the teammate's edits in stage 3 by rereading their own changed
  files.

## Metrics not available

- **Token usage:** neither T3 run metadata nor activity items expose
  token counts for either provider. The `token_usage` field is null; it
  was not estimated.
- **Full transcript audit:** checked so far:
  - each thread's item count (102 to 123);
  - the run metadata;
  - every wrapped call's arguments and working directory.

  The wrapped calls show nothing touching `scripts/`, `docs/`, the
  grader, references or another participant's workspace. Calls outside
  the workspace were all archive extraction in temporary directories.
  Reads by provider file tools and by unwrapped shell commands (`cat`,
  `sed`, `ls`) were not audited exhaustively, because reading every
  activity item cost too much. The thread IDs are in each participant's
  `session.json` for anyone who wants to do it.

## Limitations

- **One session per cell:** model behaviour varies between runs. Treat
  every elapsed-time difference here as an anecdote.
- **Durations:** no session came near the multi-hour range the harness
  supports.
- **Fixture:** the fixture is Anneal's own in-repository example, not
  third-party code. It is small enough that thinking time dominates.
  - Workspaces sat under the Anneal checkout
    (`target/outcomes/productivity/...`), and the service is named
    `anneal-polyglot-demo`. Native participants could therefore infer
    the study's context.
  - The participants' T3 project was the shared checkout. Isolation came
    from instructions, the PATH wrappers and private caches, not from a
    sandbox.
- **Harness defects found during r1:**
  - **Git allow-list:** the wrapper's read-only Git list didn't include
    `check-ignore`, `ls-tree` or `cat-file`. It blocked three of
    Anneal's internal Git calls in p2's session: one during
    `anneal verify` in stage 1, and two `check-ignore` calls that made
    `anneal setup` fail in stage 2. The list was widened after the run,
    with a test.
  - **Grader `pnpm install` crashes:** in the grader, Node
    intermittently aborted during `pnpm install` with a libuv `kqueue`
    assertion, whatever the sources. The first grading pass marked 9
    of 16 snapshots incorrect for that reason alone. The grader now
    retries up to three times and records each retry; in the final
    grades, 7 snapshots needed one. No participant's own `pnpm` call crashed.
  - **Native scripts unwrapped:** the native arm's scripts are not
    wrapped themselves. The workload-CPU figure was added after the run
    to correct that asymmetry.
- **Shared machine:**
  - All four sessions ran at once, alongside other teams' work, so CPU
    and wall times are noisy.
  - A concurrent `nix store gc` removed dev-shell paths before the
    sessions began. The dev shell was then pinned with a temporary
    profile GC root, removed after the run.
- **Incidental finding:** during harness preparation,
  `anneal inspect //release:bundle` reported the artifact missing from
  the local store right after a successful build. This was not
  investigated further.

## Evidence

All files are sanitised: local paths are replaced with `$REPO` or `~`,
and agent shell command lines are dropped.

- [outcome-productivity.jsonl](history.zip): one row per
  participant and stage.
- [outcome-productivity-summary.json](history.zip):
  per-participant summaries, including session metadata and disk at
  each submit.
- [outcome-productivity-grades.jsonl](history.zip):
  every grader check for every snapshot.
- [outcome-productivity-tools.jsonl](history.zip):
  every wrapped tool call.
- [outcome-productivity-scripted.jsonl](history.zip)
  and
  [outcome-productivity-grader-validation.jsonl](history.zip).
- Harness, grader and offline tests:
  [`scripts/outcome-productivity/`](../../scripts/outcome-productivity/).
