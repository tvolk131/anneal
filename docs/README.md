# Anneal documentation

Anneal's documentation is organized by authority. A document's category determines how its
claims should be read.

## Workflow guide

The binary embeds the same Markdown you can read here. Run `anneal guide`
to list topics and `anneal guide --search "generated files"` to search offline.

- [Adoption](guide/adoption.md), [audit](audit.md) and [language recipes](guide/language-recipes.md)
- [Development](guide/development.md), [verification](guide/verification.md), [generated files](guide/generated-files.md) and [native code generation](generation.md)
- [Worktrees](guide/worktrees.md), [performance](guide/performance.md) and [troubleshooting](guide/troubleshooting.md)
- [Common mistakes](guide/anti-patterns.md) and [agent skill](../skills/anneal/SKILL.md)

- [Manifest inference](manifest-inference.md) and [sandbox diagnostics](sandbox-diagnostics.md)
- [Strict audit and coverage](audit.md#declared-verification-paths), [toolchains](toolchains.md) and [self-hosting](self-hosting.md)
- [Migration reports](onboarding.md), [watch and input probes](local-development.md) and [service tests](services.md)
- [Pinned repositories](repositories.md), [source transformations](source-trees.md) and [acceptance scenarios](scenarios.md)
- [Historical impact](historical-impact.md), [incremental analysis](benchmarks/incremental-analysis.md) and [build tool comparison](benchmarks/comparison.md)
- [Verification studies](benchmarks/next.md), [locked rule libraries](libraries.md), [contract macros](standard-contracts.md), [compatibility checks](compatibility.md) and [historical Anneal workspaces](benchmarks/next-history.md)
- [Repository corpus](corpus.md), [upstream regression replays](benchmarks/corpus.md) and [independent adoption checks](benchmarks/fresh-adoption.md)
- [Developer workflow checks](outcomes.md), [measured results](benchmarks/outcomes.md) and [cache retention](retention.md)

- [Benchmark evidence and offline replay](benchmarks/README.md)
- [Scoped verification, Cargo qualification and integration results](benchmarks/confidence.md)
- [Sandbox staging, cleanup and native tool reuse](benchmarks/virtualization.md)
- [Native tool integration review](benchmarks/architecture.md) and [Cargo compatibility](cargo-compatibility.md)
- [Reproducibility checks](reproducibility.md) and [stock and custom rule examples](rule-assurance.md)
- [Rust archive reproducibility](benchmarks/cargo-path-replay.md) and [cross-platform certification results](benchmarks/cargo-path-replay.md#linux-checks)
- [Cache assurance](cache-assurance.md), [sampled challenges](cache-challenges.md) and [operational benchmarks](benchmarks/assurance-candidate.md)
- [CAS verification and repair](cas-integrity.md), [differential testing](differential-integrity.md) and [measured costs](benchmarks/verification-cost.md)
- [Rule history](progressive-assurance.md) and [authenticated remote evidence](cache-assurance.md#authenticated-remote-evidence)
- [Restricted WebAssembly generator research](wasm-research.md) and [cross-platform results](benchmarks/controlled-platforms.md)
- [Execution policies](deterministic-execution.md), [normalization](normalization.md), [Hermit](hermit.md) and [cache quarantine](cache-quarantine.md)
- [Nondeterminism probes](nondeterminism-probes.md) and [execution policy benchmarks](benchmarks/determinism.md)

## Sources of truth

1. [`../README.md`](../README.md) is the authoritative current feature and CLI summary.
2. Normative contract documents describe guarantees current code is expected to enforce:
   [`sandbox-contract.md`](sandbox-contract.md), [`rules.md`](rules.md) and [`deterministic-execution.md`](deterministic-execution.md).
3. [`../DESIGN.md`](../DESIGN.md) explains the current as-built architecture.
4. [`roadmap.md`](roadmap.md) describes intended sequencing, not commitments.
5. Proposal documents describe possible future mechanisms and are not implemented unless the
   README says otherwise.
6. Archive documents preserve rationale and history but are never implementation-status
   references.

When prose conflicts with current code or tests, treat that as a documentation or
implementation defect. Do not resolve it by silently treating a proposal as shipped behavior.

## Document classes

### Product

- [`why-anneal.md`](why-anneal.md) — the product thesis using current capabilities.
- [`roadmap.md`](roadmap.md) — Now / Next / Later sequencing and prerequisites.

### Current architecture and contracts

- [`../DESIGN.md`](../DESIGN.md) — as-built architecture overview.
- [`sandbox-contract.md`](sandbox-contract.md) — normative platform execution boundary.
- [`rules.md`](rules.md) — normative rule/engine responsibilities.
- [`sandboxing.md`](sandboxing.md) — sandbox, snapshot, and warm-state mechanics.
- [npm packages](npm-workspace.md) and [Python workspaces](python.md) — locked dependencies, scripts and generators.
- [`pnpm-workspace.md`](pnpm-workspace.md) — current pnpm rule behavior plus labeled deferrals.

### Decisions

- [`decisions/`](decisions/) — accepted architectural decisions, including their rationale and
  consequences.

### Proposals

- [`proposals/`](proposals/README.md) — proposed mechanisms that are not current product
  commitments.
- [`simplex-rules.md`](simplex-rules.md) — an actively drafted Simplex integration proposal,
  retained at its working path.

### Engineering records

- [Build performance and reliability across eight workstreams](benchmarks/wave.md)

- [Workspace acceptance checks](benchmarks/accept-workspaces.md) — cmark and concurrent Rust worktrees.
- [Managed verification replays](benchmarks/managed-checks.md) — FastAPI and ipywidgets with generated files removed from Git.

- [`../TODO.md`](../TODO.md) — active open engineering work.
- [`benchmarks/current.md`](benchmarks/current.md) — benchmark method, observations, and the
  performance promise they support.
- [`archive/`](archive/README.md) — superseded plans, design conversations, and investigation
  logs.

## Writing rules

- Only current product, architecture, and contract documents use unqualified present tense.
- Command examples in current documents must work with the CLI listed in the README.
- A proposal begins with `Status: proposed, not implemented` and names its prerequisites.
- A roadmap item is directional unless it names a release commitment explicitly.
- Historical documents carry an archive banner and are not linked as current reference.
- Normative guarantees should link to the tests that establish them.
- Platform guarantees are graded explicitly; `LoudBestEffort` is not described as
  `Enforced`.
- “Available” means implemented, exposed, and tested. Important correctness or operational
  limitations make a capability `Partial` even when its happy path works.
- Future CLI transcripts do not appear in current product documentation. Show future workflows
  as prose or in a clearly labeled proposal.

Suggested header for non-current documents:

```markdown
> **Status:** Proposed, not implemented.
> **Prerequisites:** ...
> **Current behavior:** See the README feature matrix.
```
