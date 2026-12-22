# Shared Remote Cache Integrity & Trust Boundaries

See [client setup and key rotation](cache-assurance.md#authenticated-remote-evidence) for the CLI settings. A configured execution policy must match the policy in the authenticated record.

## Overview

A shared remote cache sits outside the local machine's trust boundary. Disk bit
rot, incomplete writes, buggy proxies, compromised storage, or misconfigured
producers can corrupt blobs, tamper with action records, or inject false
provenance headers.

Anneal's remote cache client (`anneal_exec::RemoteCache`) and built-in HTTP
server (`anneal cache serve`) enforce end-to-end content verification,
detect-and-repair semantics on transfer, durable conflict quarantine, and
explicit cross-machine trust boundaries for provenance and assurance evidence.

---

## Core Integrity Invariants

### 1. Blob verification on use — no unverified skips (including trees)

Every blob touched during remote transfer is verified against its SHA-256
content address — including blobs already present on disk and every manifest
and child file referenced by `ArtifactKind::Tree` outputs:

- **Client downloads (`fetch_blob`, `fetch_action`, `fetch_stored_result`):**
  - Before trusting a locally present blob, `RemoteCache` stream-hashes the
    local CAS file against the expected digest rather than doing a stat-only
    `Cas::has` skip.
  - If a local blob is intact, `local_blobs_verified` increments and no network
    transfer occurs.
  - If a local blob is corrupt (typed SHA-256 mismatch via
    `anneal_cas::is_corruption`), `RemoteCache` increments
    `corrupt_local_blobs`, downloads the blob from the remote cache, verifies
    the downloaded stream's SHA-256 via `Cas::put_verified_reader` (which
    atomically replaces the corrupt regular blob only after verification
    succeeds), and records `local_blobs_repaired`. Symlink or non-regular store
    tampering fails closed rather than being treated as ordinary corruption.
  - For `ArtifactKind::Tree` outputs, the manifest blob is verified/repaired
    first, every entry path is validated (non-empty, relative, normal path
    components only), and every referenced child file blob goes through the same
    verified check-and-repair path.
  - Corrupt remote payloads are rejected before entering the local CAS and fail
    open to local execution.
- **Client uploads (`upload_blob`, `upload_action`, `upload_stored_result`):**
  - `RemoteCache` opens the local CAS blob, stream-verifies its SHA-256 digest
    and size ceiling on the open descriptor, rewinds it, and streams through a
    re-verifying reader (`VerifyingReader`). It checks the byte count and
    digest before returning the final chunk, including when the HTTP client
    stops reading at `Content-Length`.
  - Corrupt local blobs (including tree manifests or child blobs) are never
    uploaded; the upload aborts with a corruption error before publishing any
    action entry.
  - `upload_blob` only skips `PUT` after `HEAD /blobs/<hex>` when the server
    returns `200 OK`, `X-Anneal-Blob-Verified: sha256`, **and** an exact
    matching `Content-Length`. Unverified `HEAD 200` responses (for example from
    a generic HTTP server holding a corrupt copy) do not skip — the client
    uploads its verified bytes to repair the remote copy.
- **Server reads & probes (`anneal cache serve`):**
  - `GET /[<ns>/]blobs/<hex>` and `HEAD /[<ns>/]blobs/<hex>` open the stored
    blob with `O_NOFOLLOW` (refusing symlinks and non-regular files) and
    stream-verify its SHA-256 digest against `<hex>` **before** emitting
    `200 OK` (and `GET` re-verifies while streaming).
  - Verified blobs return `200 OK` with `ETag: "<hex>"` and
    `X-Anneal-Blob-Verified: sha256`.
  - Corrupt on-disk blobs are **never** served as `200 OK`:
    - In **read-write** mode, the server acquires a 256-stripe per-shard lock,
      re-checks that the path still refers to the exact `(dev, ino)` inode that
      failed verification (preventing races with a concurrent repairing `PUT`),
      unlinks the corrupt file, and returns `404 Not Found` with
      `X-Anneal-Integrity: corrupt-purged`. The next healthy `PUT` (including
      immediately after a `HEAD` probe) repairs the server copy.
    - In **`--read-only`** mode, the server cannot modify disk and fails closed
      with `500 Internal Server Error` and `X-Anneal-Integrity: corrupt`.
  - `PUT /[<ns>/]blobs/<hex>` streams into a `create_new` temp file while
    hashing SHA-256, rejects mismatches with `400 Bad Request`, and atomically
    renames over any existing regular file under the shard lock (repairing any
    pre-existing corrupt regular file without touching symlinks or directories).
  - Corrupt (unparseable) non-quarantined active action or evidence files on
    server disk follow the same `404` (`corrupt-purged` in read-write mode) /
    `500` (`corrupt` in read-only mode) recovery posture without ever disturbing
    durable quarantine records.

---

## Cross-Machine Provenance & Assurance Evidence

### Explicit trust boundaries

Remote cache metadata crosses an untrusted boundary. Anneal enforces strict
separation between **observational claims** and **authenticated validation
evidence**:

| Source | Treated as | May upgrade local `Assurance::Validated`? |
| --- | --- | --- |
| Arbitrary HTTP response headers (`X-Anneal-Validated`, `X-Anneal-Assurance`, etc.) | Ignored | **Never** |
| Action entry `prov` line (`platform`, `grade`, `tier`, `warm_state`) | Enforced against local policy (`require_enforced`, hermeticity, platform allowlist) | **Never** |
| Unsigned `anneal-remote-evidence-v1` record | Untrusted (`"trust": "untrusted"`) | **Never** |
| Signed `anneal-remote-evidence-v1` with unknown key, wrong key, or bad MAC | Untrusted / rejected | **Never** |
| Signed `anneal-remote-evidence-v1` with `trust_remote_validation = false` (default) | Authenticated for inspection / `require_signed_evidence`, no local mutation | **Never** |
| Signed `anneal-remote-evidence-v1` with `trust_remote_validation = true`, verified in constant time against an explicitly configured `trusted_key`, exact result binding, local eligibility, no quarantine, and verified output blobs | Authenticated (`"trust": "authenticated"`) | **Yes** — recorded via `ActionCache::record_validation` after all output blobs verify |

Key trust rules:

1. **Default deny on remote validation import:** `trust_remote_validation`
   defaults to `false`. Unless a consumer explicitly configures both a trusted
   signer key (`RemoteCacheConfig::with_trusted_key`) and
   `with_trust_remote_validation(true)`, remote evidence never upgrades local
   `ActionCache::is_validated` ([cache-assurance.md](cache-assurance.md)).
2. **Transport auth is never an attestation key:** The HTTP bearer token
   (`Authorization: Bearer <token>`) controls server access only. It is never
   reused as an HMAC signing or verification key.
3. **Blobs before validation import:** Even with `trust_remote_validation`
   enabled and a valid signature, `RemoteCache` downloads and SHA-256 verifies
   every declared output blob (including tree manifests and children) **before**
   calling `ActionCache::record_validation`. Missing or tampered blobs prevent
   validation import.
4. **Local action eligibility still governs:** Tests, local extractions,
   networked actions, state-owning (`Mutate`/`Produce`) actions, non-sealed or
   non-deterministic actions, Hermit runs, and executor-owned transforms
   (`oci_image`, `zip_extract`) never import `Validated` from remote evidence.
5. **Existing admission and provenance policies remain enforced:**
   - `require_enforced` requires `grade >= Enforced`, `tier == Promotable`, and
     `!warm_state`.
   - Hermetic actions reject `warm_state == true` and missing provenance.
   - `CacheTier::None` remote entries are always rejected.
   - Optional `with_allowed_platforms(...)` restricts accepted remote producing
     platforms.
   - Optional `with_require_signed_evidence(true)` rejects any remote hit
     without valid authenticated evidence from a configured `trusted_key`.
   - `LocalExecutor::admits` (`Admission::local` / `Admission::remote`,
     `quarantine_family`, Hermit policy) always runs after evidence checks.

### Wire format (`anneal-remote-evidence-v1`)

Cross-machine evidence uses a canonical, self-verifying, secret-free UTF-8 text
format transported on the additive endpoint `/[<namespace>/]evidence/<64-hex>`
(and `anneal-evidence-[<ns>-]<64-hex>` on GitHub Actions Cache v2):

```text
anneal-remote-evidence-v1
key <64-hex>
result_digest <64-hex>
attested_at <unix-epoch-seconds>
platform <safe-token>
grade <enforced|loud-best-effort|unenforced>
tier <promotable|local|none>
warm_state <true|false>
replicates <u32>
producer <safe-token>                  # optional
execution_policy <safe-token>          # optional
claimed_assurance <declared|validated|controlled|pinned>  # optional
exit <i32>
test_exit <i32>                        # optional
out <name> <64-hex>                    # sorted by output name
sig_key_id <safe-token>                # optional (paired with sig_hmac_sha256)
sig_hmac_sha256 <64-hex>               # optional (paired with sig_key_id)
```

- `result_digest` uses the same domain-separated SHA-256
  (`anneal-assurance-result-v1\0`) over `(key, exit_code, test_exit_code, outputs)`
  as local `anneal-assurance-v1` records.
- When signed, `sig_hmac_sha256` is standard RFC 2104 HMAC-SHA256 over
  `anneal-remote-evidence-mac-v1\0 || <canonical_body> || "sig_key_id " || <key_id> || "\n"`,
  verified in constant time. Binding `sig_key_id` and every metadata/output
  field into the MAC prevents key-ID substitution and field tampering.
- Metadata tokens (`platform`, `producer`, `execution_policy`, `sig_key_id`)
  are restricted to 1–128 ASCII characters in `[A-Za-z0-9._:-]`, preventing URL,
  path, query-token, or header injection leaks.

---

## Quarantine Preservation

Conflict quarantine ([cache-quarantine.md](cache-quarantine.md)) always takes
precedence across both `/actions/<hex>` and `/evidence/<hex>`:

- Quarantined keys return `409 Conflict` with `X-Anneal-Quarantined: true` and
  the serialized `anneal-quarantine-v1` record on `GET`/`HEAD`/`PUT` to both
  `/actions/<hex>` and `/evidence/<hex>`.
- Uploading an evidence record whose outputs or exit status diverge from the
  active action entry or prior evidence record (or vice versa) atomically
  quarantines the key on the server, deletes any stored evidence for that key,
  and returns `409 Conflict`.
- Compatible evidence uploads never downgrade signed evidence to unsigned
  evidence or reduce recorded replicate counts.
- Locally quarantined keys fail immediately on the client with zero network
  requests across action, blob-backed action, and evidence operations.
- On `anneal cache serve`, `--max-bytes` LRU eviction skips `quarantine/`,
  `locks/`, `assurance/`, and `.tmp.*`, and never follows symlinks.

---

## Secret Hygiene

- `RemoteCacheConfig`'s `Debug` implementation redacts `bearer_token`, URL
  credentials/query strings, and all signing/trusted attestation secrets while
  preserving non-secret `key_id` labels.
- Client error strings scrub configured bearer tokens, attestation secrets, and
  URL query strings (such as Azure SAS `?sig=...` tokens on GitHub Actions
  Cache v2).
- `anneal cache serve` verifies `Authorization: Bearer <token>` in constant
  time, rejects oversized/malformed/conflicting `Content-Length` and
  unsupported `Transfer-Encoding` headers, never logs or echoes credentials,
  and stores no secrets in evidence or action files.

---

## Backward Compatibility

All protocol extensions are strictly additive:

- `GET | HEAD | PUT /[<ns>/]blobs/<64-hex>` and
  `GET | HEAD | PUT /[<ns>/]actions/<64-hex>` preserve their existing paths,
  status codes for healthy objects, and `serialize_entry` wire format.
- Older clients ignore new response headers (`ETag`, `X-Anneal-Blob-Verified`,
  `X-Anneal-Integrity`, `X-Anneal-Evidence-Available`) and continue to operate
  unchanged against an upgraded `anneal cache serve`.
- New clients degrade cleanly when talking to older servers or generic HTTP
  caches that do not implement `/evidence/<64-hex>` (`404`/`405`/`501` treated
  as absent evidence) or `X-Anneal-Blob-Verified` on `HEAD` (falls back to
  verified `PUT`).
- GitHub Actions Cache v2 continues to use the existing Twirp + Azure Block
  Blob flow with optional `anneal-evidence-*` entries when evidence publication
  or verification is enabled. The client reserves the key first and streams
  from the verified descriptor. Uploads over 64 MiB use ordered 32 MiB blocks
  and a final block list. A short or changed stream aborts before commit and
  finalization. The client never needs a whole-blob upload buffer.

---

## Observability (`RemoteCacheStats`)

`RemoteCache::stats()` exposes integrity and evidence counters alongside
transfer counts:

- `local_blobs_verified` — existing local CAS blobs SHA-256 verified on use
- `corrupt_local_blobs` — corrupt local blobs detected during fetch or upload
- `local_blobs_repaired` — corrupt local blobs repaired from remote
- `corrupt_remote_blobs` — corrupt remote blobs detected during fetch or `HEAD`
- `remote_blobs_repaired` — corrupt remote blobs repaired via verified upload
- `evidence_uploads` — cross-machine evidence records uploaded
- `evidence_verified` — authenticated evidence records verified
- `evidence_rejected` — malformed, tampered, untrusted, or mismatched evidence rejected
- `validations_imported` — local `ActionCache::record_validation` imports from authenticated remote evidence
