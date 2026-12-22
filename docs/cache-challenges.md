# Probabilistic Cache Challenges & Family Quarantine

Exact-key quarantine ([`docs/cache-quarantine.md`](cache-quarantine.md)) catches
divergent publications for a single action digest once two runs produce
different outputs. Two opt-in mechanisms extend that foundation:

1. **Probabilistic cache challenges (`--cache-sample-percent`)** continuously
   audit cached products and tool queries by bypassing a configurable percentage
   of eligible hits, rebuilding them cold without optional warm state, and
   publishing through the conflict-checking action cache.
2. **Wider family quarantine (`--quarantine-family`)** optionally broadens a
   verified key-level conflict to the action's **family** (same effective
   command, outputs, environment, toolchains, platform, and execution policy
   with blob input content digests stripped), so subsequent edits to a known
   non-deterministic action also bypass cache reuse.

---

## Probabilistic cache challenges

```sh
# Continuously challenge 5% of eligible cached products and tool queries
anneal build //app:bundle --cache-sample-percent 5

# Challenge every eligible cached hit in a CI audit job
anneal build //app:bundle --cache-sample-percent 100
```

Can also be configured in settings under `[cache]`:

```toml
[cache]
sample_percent = 5
```

### Sampling semantics

- `anneal_store::challenge::sample(key: &Digest, percent: u8) -> bool` draws a
  **fresh, unbiased Bernoulli sample per lookup** (`0` never samples, `100`
  always samples). Calling `sample` repeatedly with the same action key draws
  independent samples rather than hashing the key deterministically.
- On an eligible cached product (non-test, non-`results.txt`, non-fixed-output)
  a sampled local or remote hit triggers a cold execution without optional
  warm state. A sampled remote mapping stays out of the local cache until
  the comparison succeeds. Sampling also bypasses eligible tool query hits.
- If the cold rebuild matches the cached entry, the entry remains live (and may
  upgrade provenance if the cold run carries stronger provenance).
- If the cold rebuild diverges, Anneal rejects the publication,
  writes a durable `anneal-quarantine-v1` record with both output hash sets,
  removes the active entry, and fails the build with a conflict diagnostic.
- Unlike `--recheck-cache`, which unconditionally rebuilds every eligible
  action cold even on a first run, `--cache-sample-percent N` is designed for
  continuous probabilistic auditing across CI and developer fleets.

---

## Wider family quarantine (opt-in)

```sh
# Opt in to both recording and respecting family-level quarantine markers
anneal build //app:bundle --cache-sample-percent 100 --quarantine-family
```

Can also be enabled in settings under `[cache]`:

```toml
[cache]
quarantine_family = true
```

### Opt-in contract

Family quarantine is **strictly opt-in** in both directions:

- **Recording:** A key conflict only records a family marker when
  `--quarantine-family` (or `cache.quarantine_family = true`) is active.
- **Enforcement:** Existing family markers only block cache lookup and
  publication when `--quarantine-family` is active. Default builds continue to
  enforce exact-key quarantine only.

### Action family identity

An action's family digest (`anneal_action::action_family_digest`) is computed
over the **effective, policy-prepared action** with blob input content digests
stripped:

- **Shared across the same family:** Editing input file contents changes the
  exact action digest (`action_digest`), while keeping the same family digest.
  Under `--quarantine-family`, all later edits to that action bypass cache reuse
  and run cold without publishing hits.
- **Isolated across distinct families:** Changing the command, declared
  outputs, environment variables, toolchains, target platform, or execution
  policy (`standard` vs `normalized` vs `hermit`) produces a different family
  digest. Sibling targets, different commands, and other execution policies are
  unaffected.

---

## Evidence-backed persistence & crash/GC safety

Family markers live inside the action cache's quarantine directory:

```text
store/actions/
  <2-hex>/<62-hex>                            # active committed action cache entries
  quarantine/
    <2-hex>/<62-hex>                          # exact-key anneal-quarantine-v1 records
    families/
      <2-hex>/<62-hex>                        # family anneal-family-quarantine-v1 markers
  locks/<2-hex>                               # 256 permanent per-shard flock files
```

### Marker format (`anneal-family-quarantine-v1`)

```text
anneal-family-quarantine-v1
family <64-hex>
key <64-hex>
detected_at <unix-epoch-seconds>
reason <single-line conflict summary>
```

### Invariants

1. **Evidence requirement:** `ActionCache::quarantine_family(family, key)` only
   persists a marker when `key` has a verified local `QuarantineRecord` whose
   `existing` and `conflicting` results diverge under `detect_conflict`. An
   unverified claim (such as a session-only remote `409` without a valid
   conflict body) cannot poison local disk.
2. **Atomic publication & idempotency:** Writers serialize per family shard
   (in-process mutex + cross-process `flock` on `actions/locks/<2-hex>`) and
   publish via temp-file + atomic rename (`anneal_core::crash_point("action-family-quarantine")`).
   Existing valid markers preserve the original triggering key; corrupt or
   dangling markers are atomically healed on the next valid write.
3. **Read-time validation & corruption resilience:** `family_quarantined` and
   `list_quarantined_families` verify the format version, internal `family`
   digest match against the path, and the presence/validity of the triggering
   key's `QuarantineRecord`. Truncated, non-UTF-8, wrong-version, mismatched, or
   dangling markers degrade safely to ignored/not-quarantined instead of
   crashing builds or listings. Symlink substitution at managed paths is
   rejected with `InvalidData`.
4. **Durability across GC and restarts:** Because family markers live under
   `actions/quarantine/families/`, they are skipped by
   `ActionCache::list_entries`, `ActionCache::list_quarantined`,
   `ActionCache::remove_entry`, local GC (`WorkspaceGuard::gc` and
   `Store::try_maintain`), and `anneal cache serve --max-bytes` LRU eviction.

---

## Inspecting quarantined keys and families

```sh
anneal cache quarantine --json
```

```json
{
  "version": 1,
  "ok": true,
  "quarantined": [
    {
      "key": "<64-hex>",
      "detected_at_unix_secs": 1765900000,
      "reason": "output `out` diverged (...)"
    }
  ],
  "families": [
    {
      "family": "<64-hex>",
      "key": "<64-hex>"
    }
  ]
}
```

Plain-text `anneal cache quarantine` prints each quarantined family alongside
its triggering key (`family <family-hex> triggered by <key-hex>`) before the
exact-key quarantine list.

---

## Store API summary

Exposed by `anneal-store`:

- `anneal_store::challenge::sample(key: &Digest, percent: u8) -> bool`
- `ActionCache::quarantine_family(&self, family: &Digest, key: &Digest) -> io::Result<()>`
- `ActionCache::family_quarantined(&self, family: &Digest) -> io::Result<bool>`
- `ActionCache::list_quarantined_families(&self) -> io::Result<Vec<(Digest, Digest)>>`

---

## Recovery

Fixing the underlying non-determinism (for example updating the rule command,
environment, toolchain, or switching to a deterministic execution policy)
changes the action's effective identity and therefore produces a **new family
digest**. Caching resumes immediately for the fixed action—even while
`--quarantine-family` remains enabled—without clearing historical quarantine
records.
