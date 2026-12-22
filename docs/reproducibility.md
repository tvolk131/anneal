# Reproducibility Checks and Diagnostics

`anneal reproducibility` runs independent cold replicates of a single build
target—whether defined with a custom rule (`genrule`) or a stock rule
(`tar_pkg`, `oci_image`, `cargo_workspace`, `python_workspace`, etc.)—and
compares the complete demanded action DAG across replicates.

## Commands

```sh
# Check reproducibility across 2 independent cold replicates (default)
anneal reproducibility check //app:bundle

# Increase replicate count (2..=16) and emit machine-readable JSON
anneal reproducibility check //app:bundle --replicates 4 --json

# Diagnose divergence with bounded unified diffs for small text outputs
anneal reproducibility diagnose //app:bundle --replicates 3 --max-diff-lines 40

# Test under an explicit execution policy
anneal reproducibility check //app:bundle --execution-policy normalized
```

- **`check <TARGET>`** — executes `N` independent cold replicates (`--replicates
  2..=16`, default `2`), verifies the complete DAG, records evidence or
  quarantine, and reports per-action verdicts and changed output paths.
- **`diagnose <TARGET>`** — runs the same cold replicates while additionally
  capturing bounded previews of small UTF-8 text outputs (up to 4 KiB per file,
  16 outputs per action, excluding tree artifacts and binary blobs) and emitting
  bounded unified diffs (`--max-diff-lines 1..=200`, default `40`) with
  remediation hints.
- Global flags such as `--json`, `--execution-policy`, `--workspace-root`,
  `--store-dir`, `--opt-level`, and `--platform` apply to every replicate.

The `diagnose` report can include output contents. Review it before sharing
logs. Use `check` for a digest-only comparison. See [cache assurance](cache-assurance.md)
for admission settings and [the example suite](rule-assurance.md) for CI usage.

## How replicates are isolated and perturbed

Each replicate executes in a fresh subprocess with:

1. **Independent workspace root**: a fresh temporary copy of the workspace
   excluding VCS metadata and build/cache directories (`.git`, `.anneal`,
   `target`, `node_modules`), a configured store and the root Nix `result`
   link. Escaping symlinks and special files cause a staging error. Budget
   space for a workspace copy and a fresh build. Replicates run serially.
2. **Independent local store**: a private empty local store with remote cache,
   `rustc` compiler cache, and warm tree reuse disabled. Any unexpected reuse of
   a non-fixed-output action fails the replicate.
3. **Controlled host perturbations** across replicate index `0..N`:
   - distinct temporary workspace and store paths;
   - alternating source directory staging order (ascending on even replicates,
     descending on odd replicates);
   - shifted source file modification times (`2000-01-01 + index * 1 day`);
   - varied ambient host environment variables (`TZ`, `PYTHONHASHSEED`,
     `SOURCE_DATE_EPOCH`) in the child process to catch host environment leaks.

## DAG comparison rules

Anneal compares the **complete demanded action graph** across all completed
replicates, matching actions by unique name (independent of parallel execution
order):

- **Unique action names**: duplicate action names within a single replicate fail
  as an invalid DAG (`exit 2`).
- **Complete DAG membership (`dag_mismatch`)**: every action must appear in
  every replicate. Missing or newly appearing actions are never silently
  accepted (`exit 1`).
- **Same-key conflict (`conflict`)**: when two or more replicates observe the
  **same effective action key** and `anneal_store::detect_conflict` reports a
  disagreement in `exit_code`, `test_exit_code`, output set, or non-volatile
  output SHA-256 digests. Volatile exceptions match
  [cache quarantine rules](cache-quarantine.md) (`Provenance`, test
  `results.txt` when `test_exit_code` matches, and `rustc_cache` `__meta__`
  when all `file:*` outputs match).
- **Effective key or metadata drift (`key_drift`)**: when the same action name
  produces different effective action keys (or differing family digest /
  attestation eligibility) across replicates.
  - When an upstream action had a same-key `conflict`, downstream `key_drift`
    often cascades from the upstream action's diverging generated output digest.
  - Key drift without an upstream conflict points to analysis-time
    nondeterminism, unsorted inputs/environment, or leaked paths/mtimes/env in
    the action definition itself.

A command failure takes precedence over key drift. The report retains the
`key_drift` flag and identifies the failing replicate, and the check exits
with code 2. A same-key conflict still takes precedence so that verified
conflict evidence reaches quarantine. For an example of intentional drift,
see the [checkout-specific pnpm typecheck](benchmarks/pnpm-seed-replay.md).

## Evidence recording and quarantine

Only verified evidence and conflict records cross back into the invoking
workspace store:

- **Same-key conflicts are always recorded**: whenever two replicates share an
  effective action key and conflict, Anneal records a durable quarantine entry
  (and family quarantine when configured) in the invoking store—even if other
  actions had key drift or a later replicate failed. Inspect recorded conflicts
  with `anneal cache quarantine --json`.
- **Attestation requires a complete, clean suite**: eligible stable actions
  (deterministic, sealed, stateless, network-free, non-test, non-Hermit actions
  with outputs) receive validation evidence **only** when every requested
  replicate completes without error and the entire DAG matches cleanly. Partial
  runs, build errors, DAG mismatches, key drift, or any conflict in the graph
  never attest any action.
- **Historical cache checks**: if clean matching replicates still contradict an
  older cached entry for the same key in the invoking store, the store
  quarantines that key and rejects attestation.

## Empirical scope

Reproducibility checks provide **empirical evidence** across the executed
replicates and perturbations only. Matching across `N` independent cold builds
increases confidence and catches common accidental nondeterminism (clocks,
paths, mtimes, directory order, ambient env, unseeded RNG), but it **cannot
prove universal determinism** across all inputs, thread schedules, CPU
features, or hosts. See [deterministic execution](deterministic-execution.md)
and [nondeterminism probes](nondeterminism-probes.md) for the underlying
execution contract and probe corpus.

## Exit codes

| Exit code | Status | Meaning |
| --- | --- | --- |
| `0` | `matched` | All requested replicates completed and matched across the complete DAG. |
| `1` | `diverged` | One or more actions had a same-key conflict, key/metadata drift, or DAG membership mismatch. |
| `2` | `error` | Usage error (missing target, target pattern, invalid `--replicates`), build/execution failure, malformed DAG, or evidence/quarantine recording failure. |

## JSON output

Passing `--json` emits a version `1` JSON object on stdout for all exit codes:

```json
{
  "version": 1,
  "ok": true,
  "mode": "check",
  "status": "matched",
  "target": "//app:bundle",
  "replicates_requested": 2,
  "replicates_completed": 2,
  "scope": {
    "kind": "empirical_replicates",
    "perturbations": [
      "independent_roots",
      "independent_stores",
      "cold_no_reuse",
      "source_creation_order",
      "source_mtimes",
      "ambient_host_env"
    ],
    "note": "..."
  },
  "summary": {
    "total_actions": 1,
    "matched": 1,
    "conflicts": 0,
    "key_drift": 0,
    "missing_or_added": 0,
    "failed": 0,
    "eligible": 1,
    "attested": 1,
    "recorded_conflicts": 0
  },
  "actions": [
    {
      "name": "genrule //app:bundle",
      "status": "matched",
      "key": "<64-hex>",
      "distinct_keys": ["<64-hex>"],
      "key_drift": false,
      "family": "<64-hex>",
      "eligible": true,
      "attested": true,
      "conflict_recorded": false,
      "replicates_present": [0, 1],
      "replicates_missing": [],
      "exit_code": 0,
      "outputs": { "out.txt": "<64-hex>" },
      "changed_paths": [],
      "changes": []
    }
  ]
}
```

In `diagnose` mode, diverging actions also populate `diffs` (bounded per output
and per action, with control characters escaped) and `hint`. On exit `2`,
`error` contains `{ "code": "...", "message": "..." }`.
