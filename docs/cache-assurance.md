# Cache Assurance & Admission Levels

## Why cache assurance exists

Setting `deterministic = True` on a rule is a *declaration*, not a proof. Different
actions carry different levels of evidence that their cached outputs are trustworthy:
a fixed-output download is checked against an explicit cryptographic pin, an
executor-owned transform (such as in-process OCI image assembly or ZIP extraction)
executes no guest code, a replicated cold build has empirical agreement across
independent runs, and an unchallenged declared rule rests solely on its author's
claim.

Cache assurance makes that distinction explicit and enforceable. It acts strictly as
an **additional admission filter**:

- It never grants a capability or makes a non-cacheable or non-sealed action
  cacheable.
- It never replaces sandbox isolation, provenance checks, or conflict quarantine.
- Validation evidence is optional and **never creates a cache hit on its own**—an
  active action-cache entry and verified CAS blobs are still required to serve a hit.

---

## Recommended rollout

Run the [same check](reproducibility.md) for a stock rule or a custom generator.
Try the [working example](rule-assurance.md) before changing a large workspace.

```sh
anneal reproducibility check //:bundle --replicates 3
anneal build //:bundle --local-assurance validated
anneal explain //:bundle --trust
```

For a workspace that prefers local speed and stricter remote sharing, put the
following in `anneal.toml`. Adjust the sampling rate to suit the cost of a cold build.

```toml
[cache]
local_assurance = "declared"
remote_assurance = "validated"
sample_percent = 5
quarantine_family = true
```

Use `anneal config show --explain` to inspect the effective settings. The same
options work in user settings and `.anneal/config.toml`. Sampling and family
quarantine default to off. The remote threshold applies **in addition to**
the local threshold and existing sandbox and promotion checks. Each receiver
needs matching evidence in its own store for the validated grade. By default a fresh CI worker must replay an action before consuming a
validated result. A trusted team can opt into [authenticated evidence transfer](#authenticated-remote-evidence). These settings govern the client. They
do not restrict other clients writing to the HTTP server.

The check compares the demanded build graph. Only eligible successful sealed
actions with declared deterministic outputs can earn validation. Tests,
actions owning mutable or produced state, networked actions and Hermit runs
cannot earn it. A strict local floor bypasses unvalidated query and nested
compiler reuse, so expect additional work on projects that rely on these
caches. Verified fixed-output pins keep their own admission path.

## Integrity and recovery

Every admission floor, including the default `declared`, checks cached
output bytes against their SHA-256 digest before reporting a local hit.
For a directory, this covers the manifest and every distinct regular file.
A cached state producer also needs an intact snapshot. Pinned downloads
are checked against their original SHA-256 or SHA-512 pin. This is separate
from replaying an action to evaluate determinism.

When a required object is missing or has the wrong hash, the executor tries
its configured remote or reruns the producer. A verified write replaces
a damaged regular object atomically. If a source object is also the damaged
output, ingesting the source can repair the object before the lookup.
A damaged derived Linux mount gets a fresh private view. If Anneal has no
valid source, or encounters unsafe filesystem entries or other I/O failures,
the operation can still fail. Recovery is on demand. Unused objects are
not scanned in the background.

The original action mapping stays available for comparison. A new output
with the expected hash repairs the artifact. A genuinely different result
for the same key still triggers [quarantine](cache-quarantine.md).
A digest check establishes agreement with the recorded hash. The producer,
mapping and underlying store permissions remain part of the trust boundary.
Only use shared caches administered by parties you trust.

## Authenticated remote evidence

The default client checks output hashes and provenance. Anyone with write
access to an ordinary remote cache can replace both a mapping and its blobs.
For a shared CI cache, authenticate the mapping as well. Use an absolute path
to a private file provisioned outside the checkout by a secret manager. Its
single line contains a public identifier, a colon and 32 random bytes encoded
as 64 lowercase hex digits. The HMAC key is the ASCII hex text. Choose an
identifier of 1–128 letters, digits, underscores, dots or hyphens.

| Environment setting | Effect on a client with a remote configured |
| --- | --- |
| `ANNEAL_REMOTE_SIGNING_KEY_FILE` | Attach HMAC-SHA256 evidence to eligible published results. |
| `ANNEAL_REMOTE_VERIFY_KEY_FILE` | Require authenticated evidence on incoming action hits. A missing or invalid tag causes local execution. |
| `ANNEAL_REMOTE_TRUST_VALIDATION=1` | With the verification key configured, accept matching signed cold replay evidence after verifying the remote bytes. |

For example, a trusted producer can run the following with its remote
endpoint and key file already provisioned.

```sh
export ANNEAL_REMOTE_SIGNING_KEY_FILE=/run/secrets/anneal-cache
anneal reproducibility check //:bundle --replicates 3
anneal build //:bundle --remote-assurance validated
```

A fresh consumer that trusts the same producer can use the following.

```sh
export ANNEAL_REMOTE_VERIFY_KEY_FILE=/run/secrets/anneal-cache
export ANNEAL_REMOTE_TRUST_VALIDATION=1
anneal build //:bundle --local-assurance validated --remote-assurance validated --remote-cache-read-only
```

Use HTTPS and separate access controls. **Every verifier holds a symmetric
secret and can also sign.** Keep these credentials away from untrusted jobs.
Use a dedicated local store per trust domain. A verification requirement
applies to incoming results. It does not retroactively authenticate local
entries. Imported exact validation persists in that store after the key is
removed or rotated. Switch to a clean store when withdrawing trust. Nested
compiler cache downloads are disabled when authentication is required.
For protocol details see [remote integrity](remote-integrity.md).

## Tracking a rule across edits

Use the same execution policy, action and store to observe a rule over time.
For example, in `examples/rule-assurance`, run the following before and
after editing a declared data input.

```sh
anneal reproducibility check //:custom_manifest --replicates 3
anneal build //:custom_manifest
anneal explain //:custom_manifest --trust
anneal cache evidence --json
```

The build explanation snapshots the family history at build time.
`anneal cache evidence` reads current history, including subsequent conflicts.
The family digest omits input content digests but keeps input paths, commands,
toolchain identities and execution policy. An edit to a declared generator
script can therefore share history with the earlier implementation. This
history never grants the validated grade. Only exact local evidence does.

To move observational history between machines, use a family digest from
the report and a new file. The importing command reads one bounded record
and merges it idempotently.

```sh
anneal cache evidence --family "$family" --export summary.txt
# On a peer with access to that file
anneal cache evidence --import summary.txt --json
```

These [summaries](progressive-assurance.md) are unsigned. Use trusted
sources only. They include pseudonymous host identifiers and key digests.
Importing a summary never adds an action mapping, validates an exact key,
or creates a quarantine. A local conflict demotes the observational stage
even when broad family quarantine is disabled.

Validation survives eviction of a cached result. Even when the next result
fails the admission threshold, a conflict with earlier evidence still
quarantines the key. Evidence and quarantine are store metadata outside
ordinary artifact GC. See [challenge semantics](cache-challenges.md).

## Assurance levels (`anneal_store::assurance::Assurance`)

Every candidate action result is classified into one of six levels:

| Level | `as_str()` | Meaning |
| --- | --- | --- |
| `Unclassified` | `unclassified` | Non-sealed, non-cacheable, Hermit-wrapped, or otherwise outside the cacheable contract. Never reusable. |
| `Declared` | `declared` | Sealed deterministic action whose trustworthiness rests on rule declaration without stronger validation evidence. |
| `Validated` | `validated` | Backed by durable local evidence of at least two independent successful cold executions agreeing on the exact key, statuses, and output digests. |
| `Controlled` | `controlled` | Produced by an executor-owned deterministic transform (in-process `oci_image` assembly or `zip_extract`). A rule name alone never grants `controlled`. |
| `Pinned` | `pinned` | Fixed-output action verified against an explicit cryptographic digest pin (SHA-256 or SHA-512). |
| `Quarantined` | `quarantined` | Blocked by key or action-family quarantine after observed output divergence. Never reusable. |

---

## Admission floors (`anneal_store::assurance::Minimum`)

Callers configure minimum floors independently for local reuse/publication
(`cache.local_assurance` / `--local-assurance`) and remote reads/writes
(`cache.remote_assurance` / `--remote-assurance`). Both default to `declared`.

`Minimum::allows(level)` enforces the following admission matrix:

| `Minimum` \ `Assurance` | `unclassified` | `declared` | `validated` | `controlled` | `pinned` | `quarantined` |
| --- | :---: | :---: | :---: | :---: | :---: | :---: |
| `declared` | deny | allow | allow | allow | allow | deny |
| `validated` | deny | deny | allow | allow | allow | deny |
| `controlled` | deny | deny | deny | allow | allow | deny |
| `pinned` | deny | deny | deny | deny | allow | deny |

`Unclassified` and `Quarantined` are never reusable under any floor.

---

## Validation evidence persistence

### Requirements

`ActionCache::record_validation(key, result, replicates)` records durable validation
evidence only when all of the following hold:

1. **At least two independent cold executions (`replicates >= 2`):** single-run
   attestations (`0` or `1`) are rejected with `InvalidInput`.
2. **Successful execution:** `result.exit_code == 0` and `result.test_exit_code` is
   either `None` or `Some(0)`. Failed actions and failing tests are rejected.
3. **Cold execution:** results carrying `Provenance { warm_state: true, .. }` are
   rejected; validation requires cold executions attested by a trusted caller.
4. **Not quarantined:** quarantine always wins. Quarantined keys reject
   `record_validation` with `CacheConflictError` and have any stray evidence removed.
5. **No divergence with existing records:** if an active cache entry or prior
   validation record for `key` conflicts with `result` under
   `anneal_store::detect_conflict`, `record_validation` atomically quarantines `key`,
   removes the active entry and any prior evidence, and returns `CacheConflictError`
   instead of overwriting silently.

### Exact result binding

Unlike conflict detection (which exempts volatile `results.txt` and `__meta__`
diagnostic streams), validation evidence binds **strictly** to:

- the action `key` digest,
- `exit_code` and `test_exit_code`, and
- the exact map of `(output_name, digest)` entries (no missing, extra, renamed, or
  volatile-exempted outputs).

Provenance metadata (`platform`, `grade`, `tier`) is not bound on lookup so that an
identical result validated locally can still be recognized regardless of the host
label attached to a candidate entry; sandbox and provenance checks remain enforced
separately by the executor.

### On-disk layout and versioned format (`anneal-assurance-v1`)

Validation evidence lives inside the action cache directory alongside active entries
and quarantine records:

```text
actions/
  <2-hex>/<62-hex>               # active committed action cache entries
  assurance/<2-hex>/<62-hex>     # durable anneal-assurance-v1 validation evidence
  quarantine/<2-hex>/<62-hex>    # durable anneal-quarantine-v1 conflict records
  locks/<2-hex>                  # 256 permanent per-shard flock files
```

Because `assurance` is not a two-character hex shard directory,
`ActionCache::list_entries`, `ActionCache::lookup`, `Store::stats`, and local GC
never treat evidence files as active cache entries.

Each evidence file uses a canonical, self-verifying UTF-8 text format:

```text
anneal-assurance-v1
key <64-hex>
replicates <u32>
result_digest <64-hex>
exit <i32>
test_exit <i32>       # omitted when test_exit_code is None
out <name> <64-hex>   # zero or more lines in sorted output-name order
```

`result_digest` is a domain-separated SHA-256 hash (`anneal-assurance-result-v1\0`)
over `key`, `exit_code`, `test_exit_code`, and every length-prefixed
`(output_name, digest)` pair.

### Concurrency, crash safety, and hardening

1. **Per-shard serialization:** `record_validation` acquires the same 256-stripe
   in-process mutex and cross-process `flock` (`actions/locks/<2-hex>`) used by
   `ActionCache::insert` and quarantine writes, then publishes via `create_new`
   temp file + atomic `rename`.
2. **Quarantine always wins:** `is_validated` runs lock-free and checks
   `is_quarantined(key)` both **before and after** reading the evidence file, closing
   any concurrent quarantine race or crash-stray window. Quarantining a key also
   removes its validation file under the shard lock.
3. **Corruption and version resilience:** missing, empty, truncated, non-UTF-8,
   unknown-version, `replicates < 2`, wrong-key, or tampered-digest evidence files
   degrade conservatively to `Ok(false)` on `is_validated`—never granting `Validated`
   and never failing builds due to optional evidence corruption. A subsequent valid
   `record_validation` atomically replaces a corrupt regular file.
4. **Symlink and file-type protection:** directory components (`assurance`,
   `assurance/<2-hex>`) and evidence files are verified via `symlink_metadata` and
   opened with `O_NOFOLLOW | O_NONBLOCK` (bounded read size). Symlinks and
   non-regular files are never followed (`is_validated` returns `Ok(false)`;
   `record_validation` fails with `InvalidData` without overwriting symlink targets).

---

## Store API summary

Exposed at `anneal_store::assurance`:

- `Assurance::{Unclassified, Declared, Validated, Controlled, Pinned, Quarantined}`
  with `Assurance::as_str(self) -> &'static str`
- `Minimum::{Declared, Validated, Controlled, Pinned}`
  with `Minimum::parse(&str) -> Result<Minimum, String>`,
  `Minimum::as_str(self) -> &'static str`, and
  `Minimum::allows(self, Assurance) -> bool`
- `ActionCache::record_validation(&self, key: &Digest, result: &StoredResult, replicates: u32) -> io::Result<()>`
- `ActionCache::is_validated(&self, key: &Digest, result: &StoredResult) -> io::Result<bool>`

---

## Scope and limits

Validation evidence attests that at least two independent cold executions produced
identical exact outputs for a specific action key and result. Like cache quarantine
([cache-quarantine.md](cache-quarantine.md)) and deterministic execution policies
([deterministic-execution.md](deterministic-execution.md)), empirical replication
raises confidence and catches accidental drift, but cannot prove universal
determinism for unobserved inputs, host changes, or adversarial native code.
