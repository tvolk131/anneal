# Rule and engine contract

> **Status:** Normative current contract, last reconciled December 16, 2026.
> The [README](../README.md) owns rule availability. For the OS isolation boundary see
> [`sandbox-contract.md`](sandbox-contract.md); for the formal deterministic execution
> contract (TCB, threat model, observable channels, cache-promotion rules, and
> `--execution-policy standard|normalized|hermit`), see
> [`deterministic-execution.md`](deterministic-execution.md).

## 1. Mechanical boundary

A rule translates one configured target into analysis data:

```text
analyze(context) -> Analysis { actions, providers }
```

Analysis declares work; it does not perform ordinary build execution. The result has two
directions:

- **Actions** are the work this target contributes to the action graph. Their inputs create
  producer/consumer edges.
- **Providers** are the typed interface exposed to dependent targets (`FileSet` of symbolic
  artifacts plus rule-specific metadata).

`QuerySpec` is a deliberately narrow exception: analysis may issue a sealed, network-denied,
content-addressed native-tool query through `RuleContext` (currently used by
`cargo_workspace` for `cargo metadata` and `python_workspace` for interpreter/environment
probing; `QueryRunner::prepare_source` also materializes pinned external repositories and
source trees). Queries cannot consume ordinary generated action artifacts from the same
analysis pass.

## 2. Phase boundary

Rules may inspect source/static declarations and the result of permitted analysis queries.
They cannot inspect an ordinary generated output during the same analysis pass.

Consequences:

- A generated file or tree may be routed directly into a downstream execution action.
- `anneal materialize` (and `anneal stage`) may export routed generated inputs for a native
  tool or IDE.
- A generated manifest that must reshape Anneal's own target graph requires an explicit
  stage/materialize-and-rerun workflow today.
- Automatically suspending analysis on generated content requires a future staged-graph design.

## 3. Artifacts, providers, and input roles

Rules and macros must declare artifact dependencies on the consuming target.
The producer exposes outputs through providers and must remain independent of
which targets use them. Put any destination mapping on the consumer. Two
consumers can place the same tree at different paths without changing the
producer or its action key. Derive reverse dependencies from these declarations.

An artifact carries a logical path, an `ArtifactKind` (`File`, `Executable`, or `Tree` stored
as a canonical `anneal-tree-v1` manifest), and one of two sources:

- a source digest known during analysis; or
- a named output of a producing action, resolved during execution.

Action inputs have role-specific builders:

| Role | Purpose | Worktree materialization |
|---|---|---|
| `source_input` | Source content already present in the repository | Never mirrored |
| `writable_source_input` | Private mutable copy of declared source content | Never mirrored |
| `dependency_input` / `dependency_tree_input` | Internal producer output such as a fetched blob, extracted tree, or test binary | Never mirrored |
| `data_input` | File or tree routed to a native-tool-relative path | Produced content is eligible for `anneal materialize`; source content is already present |

Rules must use the role matching the artifact's product meaning. `mirror_to_tree` is derived
by `data_input`; it is not a second user-maintained routing list.

Aliases forward providers but intentionally do not create new materialization ownership at the
alias label. Materialize the actual consuming target.

## 4. Action contract

A rule is responsible for declaring every property that can affect observable execution:

- command and arguments (or built-in in-process spec: `fetch_url`, `oci_spec`, `zip_extract_spec`);
- working directory;
- declared inputs and their sandbox paths, writability, and `ArtifactKind`;
- declared outputs and their logical names, destination paths, and `ArtifactKind`;
- environment;
- toolchain identities, `bin_dirs`, and readable roots;
- execution mode, `network` capability, and `local_ipc` capability;
- consumed configuration axes and platform sensitivity;
- persistent-state attachments (`Produce` / `Read` / `Mutate`);
- cache policy and fixed-output digest (`ExpectedHash`), where applicable;
- test capture mode (`is_test`) and optional `result_scope`.

Action identity (`ActionIdentity`, currently `anneal-action-v3` under
`EXECUTION_CONTRACT_VERSION = "anneal-sandbox-8"` in `crates/anneal-action/src/identity.rs`)
distinguishes any two action contracts that may produce or expose different results, including
the complete declared output map (names, destination paths, and artifact kinds), `network`,
and `local_ipc`. Every included field and every deliberate exclusion (`name`, `mirror_to_tree`,
`local_extraction`, `timeout_ms`, `StateAccess::Mutate`, and `StateAccess::Produce` state key)
is pinned by unit tests and a golden-digest test in `crates/anneal-action/src/identity.rs`.

Scheduling-only policy (such as `--jobs` or `--machine-jobs`) does not enter identity.
Enforcement grade is provenance: it controls whether a result satisfies the caller's trust
floor (`--require-enforced`) and computed `CacheTier`, not what the action computes.

For [execution policies](deterministic-execution.md), the executor partitions
subprocess identities by the active policy, normalization version and pinned
backend identity. The default policy preserves existing keys.

## 5. Execution mode, cache policy, and trust tier

Execution mode, cache policy, and persistent-state attachments are orthogonal:

| Execution mode | Current boundary | Cacheability |
|---|---|---|
| `Sealed` | Declared platform sandbox (or pure in-process CAS-to-CAS for `oci_image` / `zip_extract`) | May be cacheable, subject to `CachePolicy` |
| `Permeable` | Scrubbed environment and hardened fds without OS isolation | Always `CacheTier::None` |
| `Native` | Direct host execution | Always `CacheTier::None` |

Current `CachePolicy` variants (`crates/anneal-action/src/action/mod.rs`) are:

- `Deterministic` — exact action results may be reused (subject to provenance and `ExecMode`
  filters).
- `NonCacheable` — never cached (`CacheTier::None`); always executes.
- `FixedOutput { expected: ExpectedHash }` — network-capable acquisition whose single file
  output is pinned and verified against a SHA-256 or SHA-512 digest before CAS admission
  (`CacheTier::Promotable`).

`CacheTier` (`None`, `Local`, `Promotable`) is always **computed** by `anneal-exec::compute_tier`
from the action contract and delivered `EnforcementGrade`:

- `Promotable` requires either:
  - a pin-verified `FixedOutput` action;
  - a pure in-process CAS-to-CAS action (`oci_image` / `zip_extract`); or
  - `Sealed` + `Deterministic` + `EnforcementGrade::Enforced` with no owned state (`Mutate` or
    `Produce`), no `network`, no host-probed (`host:`) toolchain, and not a selected incremental
    Cargo test.
- Pure `Read` consumers of phase-separated state with `CachePolicy::Deterministic` can promote
  under `Enforced` because their `Read` state keys enter `ActionIdentity`.
- All other `Sealed` + `Deterministic` actions cap at `CacheTier::Local` and never upload to
  remote caches.

Sealing makes hidden reads fail at the platform's enforcement grade. It does not establish that
output bytes are reproducible: a sealed command may still read time, randomness, process state,
or another visible nondeterministic surface (see
[`deterministic-execution.md`](deterministic-execution.md)).

### Generic-action cacheability

An arbitrary shell command in `genrule` or `command_test` is `NonCacheable` by default: the
engine cannot assume a shell command's purity, and a wrong assumption would cache stale bytes
under a valid key. Caching is the explicit `deterministic = True` opt-in — the rule author's
claim that the command is a pure function of its declared inputs. A false claim poisons the
cache; the claim is the author's to make, not the engine's. `command_test` rejects
`deterministic = True` whenever `services` are declared (service-backed tests are always
uncached). No automatic reproducibility-graduation path exists today.

## 6. Persistent state

Persistent state is a local performance mechanism, not an undeclared artifact channel. An
action may attach **at most one owned state** (`Produce` or `Mutate`) and **any number of
`Read` phase-separated states** (`crates/anneal-rules/src/state.rs`).

### Phase-separated state (`StateKind::PhaseSeparated`)

One action produces the state (`Produce`); other actions consume it read-only (`Read`).
`pnpm` / `npm` installation state is a current example. `Read` state keys enter consumer
`ActionIdentity`. Two current implementation boundaries remain explicit:

- global single-producer uniqueness across arbitrary targets is not yet structurally enforced
  by analysis (identical producers deduplicate by action key);
- `Produce` owners are conservatively capped at `CacheTier::Local` in `compute_tier`.

### Interleaved state (`StateKind::Interleaved`)

The same native tool reads and mutates the state across invocations (`Mutate`). Cargo `target/`
is the current example. Declaring interleaved state requires an `Attestation { epoch, rationale }`
and `Concurrency` because Anneal must trust the native tool's incremental invalidation:

- Analysis rejects `Read` access to interleaved state (its contents are absent from any action
  key).
- `Action::validate()` rejects `StateAccess::Mutate` under `ExecMode::Hermetic`.
- `Mutate` attachments are excluded from `ActionIdentity` and instead recorded in
  `Provenance::warm_state`; `Hermetic` lookups reject `warm_state == true` entries, while
  `Incremental` lookups may consume both warm and cold hits.
- Mutating actions are capped at `CacheTier::Local`, and bumping `Attestation::epoch`
  invalidates all warm trees and snapshots created under the older epoch.
- The experimental `--execution-policy hermit` rejects all state attachments (see
  [`deterministic-execution.md`](deterministic-execution.md)).

### State identity

State keys (`anneal-state-v2` in `crates/anneal-rules/src/state.rs`) fold:

- the declaring rule kind;
- the declaring target `Label` (owner identity);
- the state namespace and rule-provided shard values;
- the state kind discriminant; and
- the attestation epoch (for interleaved state).

Warm directory keys (`anneal-warm-key-v1` in `crates/anneal-exec/src/executor.rs`) further fold
attached `Read` state keys and mounted read-only tree digests so changes to read-only state or
mounted trees start a fresh warm directory.

## 7. Snapshot correctness

A snapshot or warm directory may change cost, never declared results. The verification question
is:

> Does execution from managed warm state produce the same declared result as execution after
> discarding that state?

Warm/cold comparison (`verify_correctness_neutral`, `verify_warm_neutral`, and
`--verify-macro-inputs`) is a one-sided detector: a difference proves a problem (and rejects
the result / drops the cache entry), while agreement is evidence rather than mathematical proof.
Interleaved state therefore stays local and revocable.

Snapshots are not portable outputs. Cross-machine reuse belongs in ordinary content-addressed
outputs, `ArtifactKind::Tree` outputs, and ecosystem stores, not `target/` or `node_modules`
working trees.

## 8. Rule-author obligations

A first-party or future third-party rule must:

1. Declare every file, tree, generated artifact, environment value, and toolchain root the
   action may read.
2. Declare every output (and its `ArtifactKind`) the action is expected to expose.
3. Choose the narrowest input role (`source_input`, `writable_source_input`,
   `dependency_input`, `data_input`) that matches the product meaning.
4. Consume only configuration axes that affect the action.
5. Use `ExecutionMode::Sealed` for any reusable result.
6. Use `CachePolicy::FixedOutput` for network content and verify the expected digest before CAS
   admission.
7. Treat arbitrary scripts and service-backed tests as `NonCacheable` unless the rule has an
   explicit, safe determinism policy.
8. Declare persistent state by kind (`PhaseSeparated` vs `Interleaved`), emit `Mutate` grants
   only under `ExecMode::Incremental`, and include every non-source factor defining valid reuse
   in the state shard.
9. Avoid depending on unvirtualized nondeterministic channels (live clocks, entropy, `/proc`,
   host paths, thread races) in any `Deterministic` action; honor cooperative normalization
   variables (`SOURCE_DATE_EPOCH`, `TZ`, `LC_ALL`/`LANG`, `ZERO_AR_DATE`, `PYTHONHASHSEED`)
   where the wrapped tool supports them (see
   [`deterministic-execution.md`](deterministic-execution.md)).
10. Expose dependencies through providers and action inputs rather than ambient worktree paths.
11. Add cold/warm neutrality and cache-hit equivalence tests for every stateful or cacheable
    action shape.

## 9. Current first-party rules

Registered in `builtin_rules()` (`crates/anneal-rules/src/rules.rs`):

- **Language & workspace rules:** `cargo_workspace`, `npm_workspace`, `pnpm_workspace`,
  `python_workspace`, `nickel_eval`
- **Generic & test rules:** `filegroup`, `alias`, `genrule`, `command_test`, `service`,
  `browser_test`
- **Acquisition & source-tree rules:** `http_file`, `http_archive`, `github_repository`,
  `git_repository`, `patch_tree`, `overlay_tree`, `subtree`
- **Packaging rules:** `oci_image`, `tar_pkg`

Their current availability and limitations are summarized in the [README](../README.md). The
archived [long-form rule design](archive/rule-contract-design.md) preserves earlier rationale
and the proposed reproducibility-graduation model; it is not the current implementation
contract.
