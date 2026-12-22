# Deterministic execution contract

A cache key names a computation. Reusing its result is sound when every successful
execution with that key produces the same declared outputs. A sandbox can limit
what an action observes. Many actions can still observe time, random bytes and
the order in which threads finish.

Anneal separates three decisions.

- **Isolation** determines which host resources a process can access. See the
  [sandbox contract](sandbox-contract.md) for the platform guarantees.
- **Execution policy** determines how Anneal prepares and runs the process.
- **Cache eligibility** determines whether the result may be reused. A rule
  author who sets `deterministic = True` makes a claim about the computation.
  Anneal can disprove the claim when two publications disagree.

## Choosing a policy

```sh
anneal build //:bundle
anneal build //:bundle --execution-policy normalized
anneal build //:bundle --execution-policy normalized --recheck-cache
ANNEAL_EXECUTION_POLICY=normalized anneal verify --full --json
```

The global flag overrides `ANNEAL_EXECUTION_POLICY`. Both default to
`standard` when absent. Unknown policies fail. Scenario verification and
approved source builds inherit the chosen policy through the sanitized child
environment and command line. The setting applies to managed actions and tool
queries. Host commands outside the action executor have no such guarantee.

| Policy | What changes | Cache behavior |
| --- | --- | --- |
| `standard` | Existing sandbox, canonical environment and toolchain rules | Existing action keys and trust checks |
| `normalized` | [Versioned defaults](normalization.md) for cooperative tools, including `SOURCE_DATE_EPOCH=946684800`, `ZERO_AR_DATE=1`, `TZ=UTC`, `LANG=C.UTF-8` and `LC_ALL=C.UTF-8`. Explicit declarations win. | Separate action, query, compiler and state keys. Ordinary cache eligibility still applies. |
| `hermit` | Experimental [Hermit backend](hermit.md) inside Linux x86-64 Bubblewrap. Uses normalization and a pinned execution wrapper with fixed time and scheduler settings. | Wrapped actions and queries execute fresh. Result lookup, publication, compiler caching and warm state are disabled. |

`--exec-mode hermetic` is a separate control for incremental state. It does
not virtualize clocks or random number generators. `--require-enforced`
imposes a minimum sandbox grade. Normalization cannot improve that grade.
The CLI reports the selected policy in build, test and verification JSON,
verification receipts, doctor and recorded build explanations with `--trust`.

## Inputs, outputs and state

Let `K` be the canonical digest of the effective action after resolving generated
inputs. For any two successful executions with the same `K`, the required
invariant for a cacheable product is equality of the complete map from output
names to content digests. This includes nested tree entries and executable
metadata encoded by the tree format. For a tool query the output is its stdout
blob. For first-class tests the exit verdict is significant. Diagnostic logs
can include durations or vary in line order. See the
[conflict comparison rules](cache-quarantine.md) for the exact exceptions.
The invariant does not require identical timing, resource use or stderr.

The [rule contract](rules.md) specifies the action identity fields. Before
lookup, the executor merges the declared environment with the policy defaults.
For a nonstandard subprocess it also adds a tagged digest of the policy and
normalization version. Hermit includes the binary hash, closure roots and
wrapper settings. Identical environment maps across policies still produce
different keys. Standard actions omit the tag, preserving their prior encoding.

Every attached state key is derived from its original key and the same profile
digest, including both ends of a producer/reader pair. This prevents a normalized
build from inheriting standard compiler state or snapshots. Neutral accelerators
still rely on the tool's invalidation logic. A cold run retains required read
states from upstream producers. Anneal's verification configuration fingerprint
also distinguishes policies so a baseline comparison cannot silently cross
policies.

## Action compatibility

- A `.bzl` macro runs in Anneal's restricted Starlark evaluator. It declares
  actions. An external tool launched by a rule can use facilities the evaluator
  does not expose. A custom `genrule` or `command_test` starts uncached unless
  its author opts in.
- The two opt-in policies require sealed subprocesses. Normalization also
  covers service-backed actions, which remain uncached. Hermit rejects network,
  service IPC, host-probed toolchains, explicit loader overrides and all state
  attachments. It rejects explicit incremental mode, host `run` and native
  verification. It cannot silently fall back to another backend.
- Native fixed-output downloads are admitted against a SHA-256 or SHA-512 pin.
  They use their existing pin-based path across policies. A command-based fetch
  is normalized under `normalized` and rejected under `hermit`.
- In-process OCI assembly and ZIP extraction do not spawn a guest. They retain
  their own content-based identities and require no wrapper.
- Hermit requires native Linux x86-64, a configured executable and digest, and
  compatible host facilities. Unsupported platforms or failed preflight checks
  return an error before action lookup. The supported-host smoke test remains
  necessary to validate the nested runtime on each deployment.

## Conflicts and evidence

[Independent replay](reproducibility.md) exercises a single target in fresh
workspaces and stores. Identical successful cold builds can validate a specific
action key and output map. The [admission floors](cache-assurance.md) apply
equally to stock and custom rules. Only in-process OCI assembly and ZIP
extraction receive the controlled grade. No native subprocess, Hermit run or
[experimental Wasm generator](wasm-research.md) receives that grade.

[Sampled challenges](cache-challenges.md) can re-execute a fraction of
eligible hits and optionally quarantine actions across input edits.
Ordinary hits skip execution. To challenge a local entry, repeat the same build
with `--recheck-cache`. This bypasses result lookup and optional warm reuse for
cacheable build products and tool queries, while retaining the previous local
mapping for comparison. Tests, conventional `results.txt` targets and pinned
downloads are outside this forced rebuild. A first run with an empty store
establishes a baseline. A failed process that publishes no result supplies no
second mapping to compare.

A conflicting local publication fails and quarantines the key. Later builds
can still supply fresh outputs for that action while bypassing both local and
remote result reuse. The marker is scoped to the store and key. Independent
stores cannot retroactively revoke each other's hits. See
[cache quarantine](cache-quarantine.md) for server and retention behavior.
Comparison catches observed divergence only. Even thousands of matching runs
cannot establish the invariant for all possible executions.

## Threat model and observable channels

The intended workload is cooperative build software with accidental sources of
variation. The host kernel, Anneal, the sandbox backend, mounted toolchains,
local store and trusted remote writers form the integrity boundary. Blob digest
checks protect bytes in transit. A writer authorized to publish action mappings
can still associate a key with the wrong valid blob. Restrict remote write
credentials accordingly. Host libraries supplied by system toolchains can also
differ between machines.

| Channel | Standard and normalized | Hermit prototype |
| --- | --- | --- |
| Files and paths | Linux uses a mount namespace. macOS Seatbelt permits some metadata observations and host paths can appear in outputs. File enumeration order and metadata can vary. | Same outer Linux sandbox. Interception adds no independent filesystem security boundary. |
| Network and IPC | Sealed actions deny network by default. Explicit local service capabilities have their own restrictions. | Guest actions requiring these capabilities are rejected. |
| Clocks | Real time is observable. Only tools honoring the epoch use it. | Virtual time for operations covered by the runtime |
| Entropy | System RNG, hardware RNG and process randomness can affect bytes. No global seeding of production randomness. | Seeded runtime entropy where intercepted. Hardware instructions require separate scrutiny. |
| Processes and scheduling | Kernel scheduling, CPU features, process layout and races can affect results. | Serialized scheduling within the supported runtime model. CPU, kernel and instruction-level exclusions apply. |

[Upstream Hermit](https://github.com/facebookexperimental/hermit) relies on
Linux tracing, namespaces and CPU features. Inherited seccomp filters, PMU
restrictions, unsupported executable types, nested tracers, asynchronous kernel
interfaces such as `io_uring`, and instructions such as `RDRAND` or `RDSEED`
limit coverage. Treat it as an experiment for compatible programs. Do not use
deterministic entropy to generate secrets. No policy establishes universal
reproducibility for adversarial native code.

See the [review checklist](determinism/review-checklist.md),
[nondeterminism probes](nondeterminism-probes.md) and
[benchmark methodology](benchmarks/determinism.md).
