# Explain a build

Build one target, edit an input, then build it again with `--explain`.

```sh
anneal build //pkg:app
# Edit a declared source file.
anneal build //pkg:app --explain
anneal explain //pkg:app
anneal explain //pkg:app --trust --json
```

Run `anneal explain` without a target to list available records.

Every successful single-target `build` records the demanded actions, even without
`--explain`. The flag prints the comparison immediately. A standalone `explain`
reads the saved report without loading BUILD files, running tools, opening the
cache store, or comparing against unbuilt edits. Failed builds, target patterns,
`run`, and `test` leave the record alone.

## Reading the report

A line like this gives two independent facts about an action.

```text
  genrule //pkg:app — local cache hit, action key changed, deterministic
    changed file msg.txt
```

The executor found the result locally. The input differed from the previous
successful build of this target. This combination can occur after reverting
an edit. Conversely, an action can execute with an unchanged key. The report
doesn't infer whether an entry was evicted, rejected, or never stored.

Actions are matched by name. File and tree paths are relative to the action's
working directory. Generated inputs use the digest of the producer's actual
output, so rerunning a producer can leave its consumer's key unchanged.
The comparison also tracks the command, environment, toolchain identities,
consumed configuration axes, platform when relevant, and read-only state keys.
These details cover only part of the action key. For example, a change to an
output declaration alone can give `action key changed (detail unavailable)`.

`--trust` shows the requested execution mode, isolation, state ownership, host
toolchain use, and network permission alongside the recorded platform, grade, cache
tier, and warm-state flag. On a hit, provenance describes the stored result.
A promotable tier alone does not establish that an upload took place.
Missing provenance is reported as unavailable.

## JSON and storage

`--json` emits a versioned object with `ok`, the canonical `target`, `has_baseline`,
`actions`, and `removed_actions`. Each action includes its `name`, `action_key`,
`policy`, `outcome` (`executed`, `local_hit`, or `remote_hit`), `comparison`
(`no_baseline`, `added`, `changed`, or `unchanged`), and `changes`. Each change
names an `input` and a `change` of `added`, `changed`, or `removed`. With
`--trust`, `trust.provenance` is null if the result lacks provenance.

Anneal atomically replaces one file per canonical target in
`.anneal/local/explain/`. Changing build flags compares against the previous
build of that target in the same workspace. The first record establishes a
baseline even if every action was cached. A missing or unreadable report
can be recreated with a successful build.

Records contain action names, input paths and comparison fingerprints.
Commands and environment values are fingerprinted as groups. Fetch URLs,
cache credentials, logs and file contents are omitted. Keep the records
local, since project names and paths can themselves be sensitive. Removing
the directory resets comparisons without affecting build results or caches.
