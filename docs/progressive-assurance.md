# Progressive Empirical Action-Family Assurance

Exact-key validation ([`cache-assurance.md`](cache-assurance.md)) attests that at least
two independent cold executions of **one specific action key** agreed on exact statuses
and output digests. Because changing any input file produces a new action key, exact-key
validation alone does not summarize how an **action family** behaves across repeated
replays, input edits, elapsed time, and distinct machines—nor whether the family has
ever regressed.

Progressive empirical assurance fills that gap by tracking durable, versioned,
family-level evidence across four positive dimensions plus automatic demotion on
conflict:

1. **Successful replays** (`validations`, `replicates`)
2. **Input key changes** (`distinct_keys`)
3. **Elapsed time** (`first_seen`, `last_seen`)
4. **Distinct machines** (`machines`, via privacy-safe hashed host identities)
5. **Automatic demotion on conflict** (`regressions`, plus verified family quarantine)

---

## Scope and strict non-goals

Progressive family evidence is strictly **observational telemetry** for reporting,
auditing, and prioritization:

- **No changes to exact validation:** family progress never marks an unvalidated key as
  validated (`ActionCache::is_validated` still requires exact local
  `anneal-assurance-v1` evidence for that specific key and result).
- **No changes to cache admission:** family stage (`observed`, `repeated`, `sustained`,
  `corroborated`) never elevates a key's `Assurance` level, never overrides
  `Minimum` admission floors, and never grants cache reuse or remote promotion.
- **No cache hits created:** progress files never act as action-cache entries and never
  serve cached outputs.
- **No quarantine forgery on import:** importing a multi-machine `ProgressSummary`
  updates observational family progress only; it never writes local exact-validation
  records (`actions/assurance/`) or local quarantine records (`actions/quarantine/`).
- **No universal determinism proof:** even a `corroborated` family reflects past
  empirical observations, not a formal proof for unobserved inputs, toolchain upgrades,
  or adversarial native code.

---

## Progression stages (`Progress::stage()`)

Every action family is classified into one of six lowercase stages based on its
[`Progress`](../crates/anneal-store/src/progress.rs) counters:

| Stage | Requirements | Meaning |
| --- | --- | --- |
| `regressed` | `regressions > 0` | At least one verified output conflict was observed in this family. **Always overrides every positive stage.** |
| `unverified` | `validations == 0` or `distinct_keys == 0` or `replicates < 2` | No verified cold-replicated validation evidence recorded yet. |
| `observed` | `distinct_keys >= 1`, `validations >= 1`, `replicates >= 2` | Empirical cold-replication evidence exists, not yet repeated across input changes. |
| `repeated` | `distinct_keys >= 3`, `validations >= 3`, `replicates >= 6` | Stayed deterministic across multiple distinct input keys and cold-replicated validations. |
| `sustained` | `distinct_keys >= 5`, `validations >= 5`, `replicates >= 10`, `last_seen - first_seen >= 86_400` (24h) | Stayed deterministic across input edits and at least 24 hours of wall-clock time. |
| `corroborated` | All `sustained` criteria plus `machines >= 2` | Sustained determinism independently corroborated across multiple distinct machines. |

### Monotonicity and automatic demotion

- Positive stage thresholds strictly subsume earlier stages: adding validated replays,
  new input keys, later timestamps, or additional machines moves a non-regressed family
  monotonically upward (or leaves it unchanged).
- `time_span_secs()` returns `0` if `first_seen == 0` or `last_seen < first_seen`, so
  missing or inverted timestamps cannot inflate the elapsed time span.
- **Automatic demotion on conflict:** recording a verified regression
  (`ActionCache::record_regression`)—or having an active verified family quarantine
  marker (`ActionCache::quarantine_family`)—immediately and permanently demotes that
  family digest to `regressed`. Subsequent successful replays on the same family digest
  continue to update counters truthfully but never clear `regressed`.
- **Recovery:** fixing the underlying non-determinism (command, environment, toolchain,
  or execution policy) changes the action's effective family identity
  (`anneal_action::action_family_digest`) and produces a new family digest with a clean
  `unverified` slate.

---

## Evidence requirements

All local mutations to family progress are strictly evidence-backed:

1. **`ActionCache::record_progress(family, key, replicates)`** (called after successful
   exact validation):
   - Requires `replicates >= 2` (`InvalidInput` otherwise).
   - Rejects quarantined keys (`InvalidInput`).
   - Requires an intact local `anneal-assurance-v1` validation file for `key` whose
     attested replicate count is `>= replicates` (`InvalidInput` if missing, corrupt,
     or claiming more replicates than attested).
2. **`ActionCache::record_regression(family, key)`**:
   - Requires an intact local `QuarantineRecord` for `key` whose `existing` and
     `conflicting` results actually diverge under `detect_conflict` (`InvalidInput` if
     absent; `InvalidData` if corrupt or lacking conflict evidence).
   - Idempotent on repeated calls for the same `(family, key)` pair.
3. **`ActionCache::progress(family)`**:
   - Lock-free and read-only (never creates directories on disk).
   - Double-checks `ActionCache::family_quarantined(family)` before and after reading so
     a verified family quarantine marker always guarantees `regressions >= 1` and
     `stage() == "regressed"`.

---

## Privacy-safe hashed host identity

Distinct machine tracking uses an opaque, stable 256-bit digest computed by
`anneal_store::progress::local_host_id()`:

- **Inputs:** platform OS and architecture, a stable OS machine identifier when
  available (`/etc/machine-id` or `/var/lib/dbus/machine-id` on Linux; `gethostuuid`
  hardware UUID on macOS), and the OS hostname (plus root filesystem device/inode
  fallback if neither machine ID nor hostname is available).
- **Hashing:** length-prefixed components hashed with domain-separated SHA-256
  (`anneal-progress-host-v1\0`), cached once per process.
- **Privacy:** raw hostnames, usernames, IP addresses, filesystem paths, and OS machine
  IDs are never written to disk or included in exported summaries.

---

## On-disk layout, bounds, and versioned format (`anneal-progress-v1`)

Family evidence is stored inside the action cache directory alongside assurance and
quarantine metadata:

```text
store/actions/
  <2-hex>/<62-hex>                      # active committed action cache entries
  assurance/<2-hex>/<62-hex>            # anneal-assurance-v1 exact validation evidence
  progress/<2-hex>/<62-hex>             # anneal-progress-v1 family progress evidence
  quarantine/<2-hex>/<62-hex>           # anneal-quarantine-v1 exact conflict records
  quarantine/families/<2-hex>/<62-hex>  # anneal-family-quarantine-v1 markers
  locks/<2-hex>                         # 256 permanent per-shard flock files
```

Because `progress` is not a two-character hex shard directory,
`ActionCache::list_entries`, `ActionCache::lookup`, `Store::stats`, local GC
(`WorkspaceGuard::gc`), automatic maintenance (`Store::try_maintain`), and
`ActionCache::remove_entry` preserve family progress across cache eviction.

### Canonical wire format (`anneal-progress-v1`)

```text
anneal-progress-v1
family <64-hex>
summary_digest <64-hex>
first_seen <u64>
last_seen <u64>
key <64-hex>
machine <64-hex> <validations:u64> <replicates:u64> <first_seen:u64> <last_seen:u64>
regression <64-hex> <detected_at:u64>
```

- All digests are canonical 64-character lowercase hex (`[0-9a-f]`) emitted in sorted
  order.
- `summary_digest` is a domain-separated SHA-256 checksum
  (`anneal-progress-digest-v1\0`) over `family`, `first_seen`, `last_seen`, and every
  length-prefixed `key`, `machine`, and `regression` entry.
- Parsers reject non-LF line endings (`\r`), wrong versions, duplicates, impossible
  counts (`validations == 0`, `replicates < 2 * validations` checked in `u128`), zero
  or inverted timestamps, timestamp bounds mismatches when unsaturated, keys without
  machines (or vice versa), empty records, and checksum mismatches.

### Hard bounds

| Constant | Value | Purpose |
| --- | ---: | --- |
| `MAX_TRACKED_KEYS` | `256` | Upper bound on retained distinct validated key digests per family |
| `MAX_TRACKED_MACHINES` | `64` | Upper bound on retained distinct hashed machine entries per family |
| `MAX_TRACKED_REGRESSIONS` | `64` | Upper bound on retained distinct regressed key digests per family |
| `MAX_RECORD_BYTES` | `128 KiB` | Maximum serialized file or imported summary size |

When a set or map reaches its bound, deterministic lexicographical truncation
(`pop_last`) preserves bounded disk usage while keeping merges commutative, associative,
and idempotent. Top-level `first_seen` / `last_seen` preserve observed time bounds even
after saturation.

---

## Multi-machine summaries (export, merge, import)

`ProgressSummary` enables safe multi-machine aggregation across CI workers and
developer hosts without sharing raw hostnames or weakening local admission checks:

- **`ActionCache::export_progress(family)`** exports a portable `ProgressSummary` (or
  `None` if unobserved), automatically including any verified local family-quarantine
  trigger so exports never hide local demotion.
- **`ProgressSummary::encode()` / `ProgressSummary::decode(&str)`** serialize and
  validate the `anneal-progress-v1` wire format.
- **`ProgressSummary::merge(&other)`** combines two summaries for the same family in
  memory (rejecting mismatched families with `InvalidInput`).
- **`ActionCache::import_progress(&summary)`** merges a summary into local on-disk
  family progress under the family shard lock and returns the resulting `Progress`.

### CRDT merge semantics

Merging is a join-semilattice (commutative, associative, and idempotent):

- **Validated keys:** bounded set union (`distinct_keys` deduplicates keys validated on
  multiple machines).
- **Per-machine stats:** G-Counter `max` on `validations` and `replicates`, `min`
  (non-zero) on `first_seen`, and `max` on `last_seen` per hashed `machine_id`.
  Re-importing the same summary or syncing peers in a cycle never double-counts.
- **Regressions:** bounded map union keeping earliest `detected_at`. Merging a clean
  summary never erases a regression.

### Trust boundary for imported summaries

`summary_digest` detects accidental corruption and truncation; summaries are **not
cryptographically signed** and rely on host wall clocks for `first_seen` / `last_seen`.
Because progressive family evidence is strictly observational and never affects exact
validation, cache admission, or quarantine enforcement, importing summaries cannot
poison cache hits. Operators should still merge summaries only from trusted peer hosts
or CI jobs so telemetry remains accurate.

---

## Concurrency, crash safety, and hardening

1. **Deadlock-free per-family shard locking:** `record_progress`, `record_regression`,
   and `import_progress` verify key evidence lock-free before acquiring
   `lock_shard(family)` (the shared 256-stripe in-process mutex + cross-process `flock`
   on `actions/locks/<2-hex>`), never nesting two shard locks.
2. **Atomic publication:** writes create a unique temp file via `create_new`
   (`O_CREAT | O_EXCL`), flush, pass through `anneal_core::crash_point`, and atomically
   `rename` into place.
3. **Corruption resilience:** missing, truncated, non-UTF-8, wrong-version,
   wrong-family, or tampered progress files degrade safely to `Progress::default()`
   (`unverified`, unless family-quarantined) on read and are atomically healed on the
   next valid write.
4. **Symlink and non-regular file defense:** directory components (`progress`,
   `progress/<2-hex>`) and record files are checked via `symlink_metadata`; reads open
   with `O_NOFOLLOW | O_NONBLOCK` and bounded byte limits; writes fail with
   `InvalidData` without following or overwriting symlinks or directories.

---

## Store API summary

Exposed at `anneal_store::progress`:

- `Progress` with public fields `distinct_keys: u64`, `validations: u64`,
  `replicates: u64`, `machines: u64`, `regressions: u64`, `first_seen: u64`,
  `last_seen: u64`, and methods `stage(&self) -> &'static str` and
  `time_span_secs(&self) -> u64`
- `ProgressSummary` with `family(&self) -> Digest`, `progress(&self) -> Progress`,
  `encode(&self) -> String`, `decode(text: &str) -> io::Result<ProgressSummary>`, and
  `merge(&self, other: &ProgressSummary) -> io::Result<ProgressSummary>`
- `local_host_id() -> Digest`
- Format, threshold, and bound constants (`PROGRESS_FORMAT`, `MIN_REPLICATES`,
  `REPEATED_MIN_*`, `SUSTAINED_MIN_*`, `CORROBORATED_MIN_MACHINES`,
  `MAX_TRACKED_KEYS`, `MAX_TRACKED_MACHINES`, `MAX_TRACKED_REGRESSIONS`,
  `MAX_RECORD_BYTES`)

Methods on `ActionCache`:

- `ActionCache::record_progress(&self, family: &Digest, key: &Digest, replicates: u32) -> io::Result<()>`
- `ActionCache::record_regression(&self, family: &Digest, key: &Digest) -> io::Result<()>`
- `ActionCache::progress(&self, family: &Digest) -> io::Result<Progress>`
- `ActionCache::export_progress(&self, family: &Digest) -> io::Result<Option<ProgressSummary>>`
- `ActionCache::import_progress(&self, summary: &ProgressSummary) -> io::Result<Progress>`
- `ActionCache::list_progress(&self) -> io::Result<Vec<(Digest, Progress)>>`
