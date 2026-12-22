# Action Cache Divergent-Output Detection & Durable Quarantine

## Why quarantine exists

Anneal keys deterministic actions by the cryptographic hash of their complete contract
(command, inputs, environment, toolchains, platform, and execution policy). If two
executions with the **exact same action key** produce **different outputs or exit/test
status**, the action is non-deterministic, missed an undeclared input, or suffered
corrupted warm/tool state.

Silent last-writer-wins overwrites hide these soundness bugs and risk serving poisoned
artifacts across builds and machines. Instead, Anneal detects the divergence on
publication, **rejects the conflicting write**, and writes a **durable quarantine
record** that denies all subsequent cache lookups and publications for that key—locally
and in the HTTP remote cache—across process restarts and garbage collection.

---

## Conflict detection rules

`anneal_store::detect_conflict(existing, incoming)` compares two `StoredResult` records
for the same action key:

- **Checked strictly:**
  - `exit_code`
  - `test_exit_code` (including `Some(_)` vs `None` and differing inner exit codes)
  - The exact set of output names (missing or unexpected output names conflict)
  - Output SHA-256 digests for every declared output
- **Ignored by design:**
  - **`Provenance`** (`platform`, `grade`, `tier`, `warm_state`): two runs that produce
    compatible outputs under different provenance do **not** conflict. When the incoming
    result carries strictly stronger provenance (for example, cold `warm_state: false`
    verifying an earlier `warm_state: true` run, or `Promotable`/`Enforced` verifying
    `Local`/`LoudBestEffort`), `ActionCache::insert` atomically upgrades the stored
    entry's provenance while keeping the entry live.
  - **Volatile test logs (`results.txt`)**: for first-class test actions
    (`test_exit_code.is_some()` on both records) whose `test_exit_code` matches,
    `results.txt` contains raw combined stdout/stderr (wall-clock durations such as
    `finished in 0.02s`, thread scheduling order). Its presence is still required, but
    differing `results.txt` digests do not trigger quarantine so test retries
    (`anneal test --failed`, `anneal retry`) and concurrent test runs continue to work.
    If `test_exit_code` diverges (for example `Some(0)` vs `Some(1)`), or if any other
    declared output diverges, or if `test_exit_code` is `None` (a non-test action with a
    declared `results.txt` output), the conflict **is** detected and quarantined.
  - **Volatile compiler diagnostic metadata (`__meta__`)**: for `rustc_cache` entries
    (identified by having compiled artifact outputs under `file:*` alongside `__meta__`),
    `__meta__` stores compiler stdout/stderr diagnostics which may include timing or
    ordering variance. Every compiled `file:*` output digest is compared strictly;
    `__meta__` digest variance alone does not quarantine a crate whose compiled artifacts
    are byte-identical.

---

## On-disk layout, concurrency, and crash safety

Quarantine state lives inside the action cache directory (`store/actions/` locally, and
`<server-dir>/<default|ns/<ns>>/actions/` on `anneal cache serve`):

```text
actions/
  <2-hex>/<62-hex>               # active committed action cache entries
  quarantine/<2-hex>/<62-hex>    # durable anneal-quarantine-v1 records
  locks/<2-hex>                  # 256 permanent per-shard flock files
```

### Quarantine record format (`anneal-quarantine-v1`)

Each quarantine file is written via temp-file + atomic rename and stores both the
existing and conflicting result sets (exit codes, test exit codes, provenance, and all
output digests):

```text
anneal-quarantine-v1
key <64-hex>
detected_at <unix-epoch-seconds>
reason <single-line conflict summary>
--- existing ---
exit 0
...
out <name> <64-hex>
--- conflicting ---
exit 0
...
out <name> <64-hex>
```

### Concurrency and crash invariants

1. **Per-shard serialization:** `ActionCache::insert`, `remove_entry`, `quarantine`,
   and `record_quarantine` serialize on both an in-process shard `Mutex` (256 stripes)
   and a cross-process `flock(LOCK_EX)` on `actions/locks/<2-hex>`. Shard lock files
   are bounded to 256 files and are never unlinked, eliminating inode-unlink races.
2. **Quarantine-before-unlink ordering:** On conflict, the quarantine record is
   atomically renamed into `actions/quarantine/<shard>/<rest>` *before* unlinking the
   active entry `actions/<shard>/<rest>`.
3. **Lock-free double-checked lookup:** `ActionCache::lookup` checks
   `is_quarantined(key)` both before and after reading the active entry file. Any
   quarantine published concurrently with a read—or left with a stray active entry
   after a crash—always resolves to `Ok(None)`.
4. **Durability across restarts and GC:**
   - `ActionCache::list_entries` skips `quarantine/`, `locks/`, and any quarantined key.
   - `ActionCache::remove_entry` never deletes quarantine records.
   - Local GC (`WorkspaceGuard::gc`, `Store::try_maintain`) and remote server LRU
     eviction (`anneal cache serve --max-bytes`) never evict `quarantine/` or `locks/`.

---

## Remote cache protocol and client behavior

### HTTP server (`anneal cache serve`)

Each server namespace backs `/[<namespace>/]actions/<64-hex>` with an `ActionCache`:

- **`PUT /[<ns>/]actions/<hex>`:**
  - Parses and validates the action entry (`400 Bad Request` on malformed payloads).
  - Inserts via `ActionCache::insert`.
  - Compatible/identical writes return `200 OK`.
  - Conflicting writes (or writes to an already-quarantined key) atomically quarantine
    the key on disk and return **`409 Conflict`** with header
    `X-Anneal-Quarantined: true` and the serialized `anneal-quarantine-v1` record in
    the response body.
- **`GET /[<ns>/]actions/<hex>`:**
  - Returns **`409 Conflict`** with `X-Anneal-Quarantined: true` and the serialized
    `anneal-quarantine-v1` record when the key is quarantined.
- **`HEAD /[<ns>/]actions/<hex>`:**
  - Returns **`409 Conflict`** with `X-Anneal-Quarantined: true` and an empty body when
    the key is quarantined.
- **Namespace isolation:** Quarantine records are scoped per namespace (`default` vs
  `ns/<name>`), matching normal cache isolation.

### Remote client (`anneal_exec::RemoteCache`)

- Callers bind the local action cache via `RemoteCache::with_local_actions(actions)` (or
  use `fetch_action_checked` / `upload_action_checked`).
- Before issuing any network request or uploading/downloading any blobs, `RemoteCache`
  checks both the bound local `ActionCache::is_quarantined(key)` and an in-session set
  of keys seen quarantined on the remote server. Locally or remotely quarantined keys
  are immediately rejected with a diagnostic containing the key—zero blobs or entries
  are transferred.
- When the remote HTTP server responds with `409 Conflict`, `RemoteCache` marks the key
  quarantined for the session and rejects the operation. If `X-Anneal-Quarantined: true`
  is set and the response body parses as a valid `anneal-quarantine-v1` record whose
  `key` matches and whose `existing` / `conflicting` results pass `detect_conflict`,
  `RemoteCache` also persists the quarantine record into the bound local `ActionCache`
  via `ActionCache::record_quarantine`.

---

## Store API summary and executor integration

Key interfaces exposed by `anneal-store`:

- `ActionCache::insert(&self, key: &Digest, result: &StoredResult) -> io::Result<()>`
  — returns `Err(io::Error)` wrapping `CacheConflictError` (inspectable with
  `is_quarantine_error` / `quarantine_error`) on conflict or prior quarantine.
- `ActionCache::is_quarantined(&self, key: &Digest) -> io::Result<bool>`
- `ActionCache::quarantine_record(&self, key: &Digest) -> io::Result<Option<QuarantineRecord>>`
- `ActionCache::list_quarantined(&self) -> io::Result<Vec<QuarantineRecord>>`
- `ActionCache::quarantine(&self, key, existing, conflicting, reason) -> io::Result<QuarantineRecord>`
- `ActionCache::record_quarantine(&self, record: &QuarantineRecord) -> io::Result<QuarantineRecord>`
- `detect_conflict`, `serialize_quarantine`, `parse_quarantine`

## Inspecting and challenging a cached build

```sh
anneal build //:bundle
anneal build //:bundle --recheck-cache
anneal cache quarantine --json
```

The first build supplies a local baseline. The second rebuilds cacheable
products and tool queries without optional warm state. A conflicting
publication fails and records the key. Later executions of a quarantined
product run cold without serving or publishing the result. The listing
shows keys, detection times and reasons in the selected local store.

The recheck skips tests, conventional `results.txt` targets and digest-pinned
downloads. It compares publications, so a process failure that never publishes
a result cannot challenge a cached success. Incomplete legacy records which
cannot satisfy the declared output contract are discarded under the shard lock
before repairing them. A missing CAS blob alone does not erase a prior mapping.

Each server or client learns of conflicts through its own observations.
The built-in HTTP server returns a conflict record and Anneal mirrors verified
records locally. A previously cached hit elsewhere can still be served until
that store learns of the conflict. GitHub Actions and generic HTTP caches
without this protocol cannot propagate a server-side quarantine record.

## Recovery

Once the underlying non-determinism or missing input declaration is fixed, the action's
inputs/command/rule change produces a **new action key**, which is unaffected by the
old key's quarantine. Existing quarantine records under `store/actions/quarantine/` can
be inspected directly (plain UTF-8 text) or via `ActionCache::list_quarantined` to
audit historical divergence incidents.
