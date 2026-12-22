//! Content-addressed remote cache client (`docs/proposals/remote-cache.md`,
//! `docs/remote-integrity.md`).
//!
//! Supports two backends behind one trust-enforcing client:
//! - [`RemoteCacheBackend::Http`]: Anneal's content-addressed HTTP cache server
//!   (`anneal cache serve`, `GET/PUT/HEAD /blobs/<hex>`, `/actions/<hex>`, and
//!   optional additive `/evidence/<hex>`).
//! - [`RemoteCacheBackend::GitHubActions`]: GitHub Actions Cache v2 Twirp API
//!   (`ACTIONS_RESULTS_URL` + `ACTIONS_RUNTIME_TOKEN` + Azure Block Blob signed URLs).
//!
//! Transports strictly the `store/` side (CAS blobs + action cache entries +
//! optional cross-machine provenance/assurance evidence) — never machine-local
//! state (`local/`, warm trees, digest memos).
//!
//! ## Trust & Safety Invariants
//!
//! 1. **Upload admission gate:** Only entries whose recorded provenance has
//!    `CacheTier::Promotable`, `!warm_state`, and `exit_code == 0` are ever
//!    uploaded. `Local` entries (state-mutating actions, weakly-enforced macOS
//!    builds, networked non-FOD actions) and `None` entries never leave the
//!    machine.
//! 2. **Crash-safe upload order:** Output blobs (including all file blobs
//!    referenced by `ArtifactKind::Tree` manifests, then the tree manifest blob
//!    itself) are verified locally and uploaded **before** the action entry
//!    that points to them. No unverified local blob is ever uploaded, and no
//!    remote blob upload is skipped unless the server proved SHA-256
//!    verification and matching byte length on `HEAD`.
//! 3. **Verify-before-admit and repair on download (no unverified skips):**
//!    Every blob used on download — including already-present local blobs and
//!    every `ArtifactKind::Tree` manifest and child file blob — is SHA-256
//!    verified. Corrupt local copies are purged and repaired from the remote
//!    cache after verifying the downloaded bytes; corrupt remote payloads are
//!    rejected before admitting to `Cas`.
//! 4. **Explicit cross-machine trust boundaries:** Remote provenance headers,
//!    unsigned evidence records, and records signed by unknown keys are
//!    strictly untrusted and **never** upgrade local `ActionCache` validation
//!    (`Assurance::Validated`). Local validation may only be imported when
//!    explicitly opted in (`trust_remote_validation`), authenticated via
//!    constant-time HMAC-SHA256 against an explicitly configured trusted key
//!    (separate from transport bearer tokens), strictly bound to the action key
//!    and exact `StoredResult`, eligible under local action policy, and backed
//!    by verified output blobs.
//! 5. **Quarantine always wins:** Locally or remotely quarantined keys are
//!    refused on fetch, upload, and evidence endpoints; verified `409 Conflict`
//!    quarantine records mirror locally without bypassing conflict checks.
//! 6. **Secret hygiene:** Transport bearer tokens, attestation signing/trusted
//!    secrets, and signed download URL query tokens are never serialized into
//!    wire evidence, redacted in `Debug` output, and scrubbed from error
//!    messages.
//! 7. **Fail-open resilience:** Transport errors, timeouts, 5xx responses, and
//!    corrupt payloads never break a build; callers log a warning and fall back
//!    to local execution.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::io::{self, Read};
use std::path::{Component, Path};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anneal_action::{Action, ArtifactKind, CachePolicy, ExecutionMode, StateAccess};
use anneal_cas::Cas;
use anneal_core::{Digest, DigestHasher, ExecMode};
use anneal_snapshot::tree::TreeEntryKind;
use anneal_store::assurance::{compute_result_digest, Assurance};
use anneal_store::{
    detect_conflict, is_quarantine_error, parse_entry, parse_quarantine, serialize_entry,
    ActionCache, CacheTier, EnforcementGrade, Provenance, StoredResult,
};
use serde_json::{json, Value};

/// HTTP header emitted by `anneal cache serve` on `409 Conflict` responses
/// for quarantined action keys.
const QUARANTINED_HEADER: &str = "x-anneal-quarantined";

/// HTTP header emitted by `anneal cache serve` on `HEAD`/`GET`/`PUT /blobs/<hex>`
/// when the server verified the blob's SHA-256 digest on disk.
const BLOB_VERIFIED_HEADER: &str = "x-anneal-blob-verified";

/// HTTP header emitted by `anneal cache serve` when on-disk corruption was
/// detected on `HEAD`/`GET` (e.g. `corrupt-purged` in rw mode or `corrupt` in
/// read-only mode).
const INTEGRITY_HEADER: &str = "x-anneal-integrity";

/// Versioned canonical format header for cross-machine provenance & assurance
/// evidence documents transported via `/[<ns>/]evidence/<64-hex>`.
const REMOTE_EVIDENCE_FORMAT: &str = "anneal-remote-evidence-v1";

/// Domain separator for HMAC-SHA256 authentication of remote evidence records.
const EVIDENCE_MAC_DOMAIN: &[u8] = b"anneal-remote-evidence-mac-v1\0";

/// Minimum cold replicates required for validated assurance evidence.
const MIN_REPLICATES: u32 = 2;

/// Maximum length for sanitized metadata tokens (`platform`, `producer`, `key_id`, etc.).
const MAX_TOKEN_LEN: usize = 128;

/// Default per-request timeout so an unreachable cache fails open quickly.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Hard ceiling on a single downloaded or uploaded blob (matches `fetch.rs`).
const MAX_BLOB_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Hard ceiling on an action cache entry or evidence text document.
const MAX_ENTRY_BYTES: u64 = 1024 * 1024;

/// Maximum concurrent blob transfers for multi-file `ArtifactKind::Tree` outputs.
const BLOB_CONCURRENCY: usize = 8;

/// GitHub Actions Cache v2 Twirp service path prefix.
const GHA_TWIRP_PREFIX: &str = "twirp/github.actions.results.api.v1.CacheService";

/// Single-PUT threshold for Azure Block Blobs (64 MiB); larger blobs stream in
/// 32 MiB staged blocks + `comp=blocklist`.
const GHA_SINGLE_PUT_LIMIT: usize = 64 * 1024 * 1024;
const GHA_BLOCK_SIZE: usize = 32 * 1024 * 1024;

/// Which wire protocol the remote cache speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RemoteCacheBackend {
    /// Content-addressed HTTP (`GET/PUT/HEAD /blobs/<hex>`, `/actions/<hex>`, `/evidence/<hex>`).
    #[default]
    Http,
    /// GitHub Actions Cache v2 Twirp API (`ACTIONS_RESULTS_URL` + `ACTIONS_RUNTIME_TOKEN`).
    GitHubActions,
}

#[derive(Clone)]
struct AttestationKey {
    key_id: String,
    secret: Vec<u8>,
}

/// Configuration for the remote cache client.
#[derive(Clone)]
pub struct RemoteCacheConfig {
    /// Wire protocol backend (`Http` or `GitHubActions`).
    pub backend: RemoteCacheBackend,
    /// Base URL of the cache server (e.g. `https://cache.example.com` or
    /// GitHub Actions `ACTIONS_RESULTS_URL`).
    pub base_url: String,
    /// Optional namespace prefix (e.g. repository or tenant slug).
    pub namespace: Option<String>,
    /// Optional bearer token sent via `Authorization: Bearer <token>` (for GHA,
    /// this is `ACTIONS_RUNTIME_TOKEN`). Strictly transport auth — never used
    /// as an attestation signing key and never logged.
    pub bearer_token: Option<String>,
    /// Download-only mode: never issue write/upload requests.
    pub read_only: bool,
    /// Per-request HTTP timeout.
    pub timeout: Duration,
    /// Optional sanitized producer identifier included in published remote
    /// evidence records (e.g. `ci-linux-x86_64`).
    producer_id: Option<String>,
    /// Optional execution policy label recorded in published remote evidence
    /// (e.g. `standard`, `normalized`).
    execution_policy: Option<String>,
    /// Publish cross-machine provenance/assurance evidence on `upload_action`
    /// even when unsigned and without local replication evidence.
    publish_evidence: bool,
    /// Optional HMAC-SHA256 signing key for authenticating outbound evidence.
    signing_key: Option<AttestationKey>,
    /// Explicitly configured trusted signers `(key_id -> secret)` for verifying
    /// inbound cross-machine evidence. Empty by default.
    trusted_keys: BTreeMap<String, Vec<u8>>,
    /// Explicit opt-in allowing ONLY cryptographically authenticated remote
    /// evidence (matching a configured `trusted_key`, exact `StoredResult`,
    /// local eligibility, and verified output blobs) to import local validation
    /// via `ActionCache::record_validation`. Defaults to `false`.
    trust_remote_validation: bool,
    /// When `true`, reject remote action hits unless accompanied by valid,
    /// cryptographically authenticated evidence signed by a configured
    /// `trusted_key`. Defaults to `false`.
    require_signed_evidence: bool,
    /// Optional allowlist of producing platforms (`provenance.platform`). When
    /// non-empty, remote entries outside this set are rejected.
    allowed_platforms: Vec<String>,
}

impl fmt::Debug for RemoteCacheConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let trusted_ids: Vec<&str> = self.trusted_keys.keys().map(String::as_str).collect();
        f.debug_struct("RemoteCacheConfig")
            .field("backend", &self.backend)
            .field("base_url", &sanitize_url_for_log(&self.base_url))
            .field("namespace", &self.namespace)
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("read_only", &self.read_only)
            .field("timeout", &self.timeout)
            .field("producer_id", &self.producer_id)
            .field("execution_policy", &self.execution_policy)
            .field("publish_evidence", &self.publish_evidence)
            .field(
                "signing_key_id",
                &self.signing_key.as_ref().map(|k| k.key_id.as_str()),
            )
            .field("trusted_key_ids", &trusted_ids)
            .field("trust_remote_validation", &self.trust_remote_validation)
            .field("require_signed_evidence", &self.require_signed_evidence)
            .field("allowed_platforms", &self.allowed_platforms)
            .finish()
    }
}

impl RemoteCacheConfig {
    pub fn new(base_url: impl Into<String>) -> Self {
        RemoteCacheConfig {
            backend: RemoteCacheBackend::Http,
            base_url: base_url.into(),
            namespace: None,
            bearer_token: None,
            read_only: false,
            timeout: DEFAULT_TIMEOUT,
            producer_id: None,
            execution_policy: None,
            publish_evidence: false,
            signing_key: None,
            trusted_keys: BTreeMap::new(),
            trust_remote_validation: false,
            require_signed_evidence: false,
            allowed_platforms: Vec::new(),
        }
    }

    pub fn github_actions(
        results_url: impl Into<String>,
        runtime_token: impl Into<String>,
    ) -> Self {
        let mut cfg = Self::new(results_url);
        cfg.backend = RemoteCacheBackend::GitHubActions;
        cfg.bearer_token = Some(runtime_token.into());
        cfg
    }

    /// Construct a GitHub Actions Cache v2 configuration from the runner's
    /// standard environment (`ACTIONS_RESULTS_URL` + `ACTIONS_RUNTIME_TOKEN`).
    pub fn from_github_actions_env() -> Result<Self, String> {
        let url = std::env::var("ACTIONS_RESULTS_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("ACTIONS_CACHE_URL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .ok_or_else(|| {
                "GitHub Actions cache backend requires `ACTIONS_RESULTS_URL` (or `gha+<url>`)"
                    .to_owned()
            })?;
        let token = std::env::var("ACTIONS_RUNTIME_TOKEN")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("ANNEAL_REMOTE_CACHE_TOKEN")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .ok_or_else(|| {
                "GitHub Actions cache backend requires `ACTIONS_RUNTIME_TOKEN` (or `ANNEAL_REMOTE_CACHE_TOKEN`)"
                    .to_owned()
            })?;
        Ok(Self::github_actions(url, token))
    }

    /// Set an optional non-secret producer identifier recorded in outbound
    /// remote evidence documents. Values containing unsafe characters (URLs,
    /// paths, whitespace, query tokens) are ignored so secrets cannot leak.
    pub fn with_producer_id(mut self, producer_id: impl Into<String>) -> Self {
        let id = producer_id.into();
        self.producer_id = is_safe_token(&id).then_some(id);
        self
    }

    /// Set an optional execution policy label recorded in outbound remote
    /// evidence documents (e.g. `"standard"`, `"normalized"`).
    pub fn with_execution_policy(mut self, policy: impl Into<String>) -> Self {
        let policy = policy.into();
        self.execution_policy = is_safe_token(&policy).then_some(policy);
        self
    }

    /// Opt in to publishing cross-machine provenance/assurance evidence on
    /// `upload_action` even when unsigned and without local replication.
    pub fn with_publish_evidence(mut self, enabled: bool) -> Self {
        self.publish_evidence = enabled;
        self
    }

    /// Configure an HMAC-SHA256 signing key `(key_id, secret)` for outbound
    /// remote evidence attestations. Distinct from `bearer_token`. Invalid
    /// `key_id` or empty `secret` is ignored.
    pub fn with_signing_key(
        mut self,
        key_id: impl Into<String>,
        secret: impl Into<String>,
    ) -> Self {
        let key_id = key_id.into();
        let secret = secret.into().into_bytes();
        if is_safe_token(&key_id) && !secret.is_empty() {
            self.signing_key = Some(AttestationKey { key_id, secret });
        }
        self
    }

    /// Register an explicitly trusted attestation signer `(key_id, secret)` for
    /// authenticating inbound remote evidence. Distinct from `bearer_token`.
    pub fn with_trusted_key(
        mut self,
        key_id: impl Into<String>,
        secret: impl Into<String>,
    ) -> Self {
        let key_id = key_id.into();
        let secret = secret.into().into_bytes();
        if is_safe_token(&key_id) && !secret.is_empty() {
            self.trusted_keys.insert(key_id, secret);
        }
        self
    }

    /// Explicitly opt in to importing local validation (`Assurance::Validated`)
    /// from cryptographically authenticated remote evidence signed by a
    /// configured trusted key. Defaults to `false`.
    pub fn with_trust_remote_validation(mut self, enabled: bool) -> Self {
        self.trust_remote_validation = enabled;
        self
    }

    /// Require every remote action hit to carry valid, cryptographically
    /// authenticated evidence signed by a configured trusted key. Defaults to
    /// `false`.
    pub fn with_require_signed_evidence(mut self, enabled: bool) -> Self {
        self.require_signed_evidence = enabled;
        self
    }

    /// Restrict accepted remote action entries to producing platforms in
    /// `platforms` (e.g. `vec!["linux-x86_64".into()]`). Empty means allow any
    /// platform consistent with enforcement/tier policy.
    pub fn with_allowed_platforms(mut self, platforms: Vec<String>) -> Self {
        self.allowed_platforms = platforms.into_iter().filter(|p| is_safe_token(p)).collect();
        self
    }

    pub fn producer_id(&self) -> Option<&str> {
        self.producer_id.as_deref()
    }

    pub fn trust_remote_validation(&self) -> bool {
        self.trust_remote_validation
    }

    pub fn require_signed_evidence(&self) -> bool {
        self.require_signed_evidence
    }

    pub fn has_signing_key(&self) -> bool {
        self.signing_key.is_some()
    }

    pub fn trusted_key_ids(&self) -> Vec<&str> {
        self.trusted_keys.keys().map(String::as_str).collect()
    }
}

/// Snapshot of per-run remote cache transfer, integrity, and evidence telemetry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RemoteCacheStats {
    pub action_hits: u64,
    pub action_misses: u64,
    pub action_uploads: u64,
    pub blob_downloads: u64,
    pub blob_uploads: u64,
    pub bytes_downloaded: u64,
    pub bytes_uploaded: u64,
    pub errors: u64,
    /// Existing local CAS blobs SHA-256 verified on use instead of unverified skips.
    pub local_blobs_verified: u64,
    /// Corrupt local CAS blobs detected and repaired from the remote cache.
    pub local_blobs_repaired: u64,
    /// Corrupt or unverified remote blobs repaired via verified upload.
    pub remote_blobs_repaired: u64,
    /// Corrupt local CAS blobs detected during remote fetch or upload.
    pub corrupt_local_blobs: u64,
    /// Corrupt remote blobs detected during fetch or `HEAD` probe.
    pub corrupt_remote_blobs: u64,
    /// Cross-machine evidence records uploaded.
    pub evidence_uploads: u64,
    /// Cryptographically authenticated remote evidence records verified.
    pub evidence_verified: u64,
    /// Invalid, tampered, mismatched, or untrusted remote evidence records rejected.
    pub evidence_rejected: u64,
    /// Local validations imported from explicitly trusted & authenticated remote evidence.
    pub validations_imported: u64,
}

#[derive(Default)]
struct RemoteCacheStatsInner {
    action_hits: AtomicU64,
    action_misses: AtomicU64,
    action_uploads: AtomicU64,
    blob_downloads: AtomicU64,
    blob_uploads: AtomicU64,
    bytes_downloaded: AtomicU64,
    bytes_uploaded: AtomicU64,
    errors: AtomicU64,
    local_blobs_verified: AtomicU64,
    local_blobs_repaired: AtomicU64,
    remote_blobs_repaired: AtomicU64,
    corrupt_local_blobs: AtomicU64,
    corrupt_remote_blobs: AtomicU64,
    evidence_uploads: AtomicU64,
    evidence_verified: AtomicU64,
    evidence_rejected: AtomicU64,
    validations_imported: AtomicU64,
}

impl RemoteCacheStatsInner {
    fn snapshot(&self) -> RemoteCacheStats {
        RemoteCacheStats {
            action_hits: self.action_hits.load(Ordering::Relaxed),
            action_misses: self.action_misses.load(Ordering::Relaxed),
            action_uploads: self.action_uploads.load(Ordering::Relaxed),
            blob_downloads: self.blob_downloads.load(Ordering::Relaxed),
            blob_uploads: self.blob_uploads.load(Ordering::Relaxed),
            bytes_downloaded: self.bytes_downloaded.load(Ordering::Relaxed),
            bytes_uploaded: self.bytes_uploaded.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
            local_blobs_verified: self.local_blobs_verified.load(Ordering::Relaxed),
            local_blobs_repaired: self.local_blobs_repaired.load(Ordering::Relaxed),
            remote_blobs_repaired: self.remote_blobs_repaired.load(Ordering::Relaxed),
            corrupt_local_blobs: self.corrupt_local_blobs.load(Ordering::Relaxed),
            corrupt_remote_blobs: self.corrupt_remote_blobs.load(Ordering::Relaxed),
            evidence_uploads: self.evidence_uploads.load(Ordering::Relaxed),
            evidence_verified: self.evidence_verified.load(Ordering::Relaxed),
            evidence_rejected: self.evidence_rejected.load(Ordering::Relaxed),
            validations_imported: self.validations_imported.load(Ordering::Relaxed),
        }
    }
}

struct CountingReader<R> {
    inner: R,
    counter: Arc<RemoteCacheStatsInner>,
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.counter
                .bytes_downloaded
                .fetch_add(n as u64, Ordering::Relaxed);
        }
        Ok(n)
    }
}

/// Streaming reader that re-verifies exact byte count and SHA-256 digest while
/// uploading from an open CAS file descriptor, preventing TOCTOU corruption
/// mid-transfer.
struct VerifyingReader<R> {
    inner: R,
    expected: Digest,
    expected_len: u64,
    read_len: u64,
    changed: bool,
    hasher: Option<DigestHasher>,
}

impl<R: Read> VerifyingReader<R> {
    fn new(inner: R, expected: Digest, expected_len: u64) -> Self {
        Self {
            inner,
            expected,
            expected_len,
            read_len: 0,
            changed: false,
            hasher: Some(DigestHasher::new()),
        }
    }
}

impl<R: Read> Read for VerifyingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.hasher.is_none() {
            return Ok(0);
        }
        let n = self.inner.read(buf)?;
        self.read_len = self.read_len.saturating_add(n as u64);
        let hasher = self.hasher.as_mut().unwrap();
        hasher.update(&buf[..n]);
        // A Content-Length sender may never ask for EOF. Withhold the final
        // chunk until both the digest and the exact file length are known.
        if n == 0 || self.read_len >= self.expected_len {
            let actual = self.hasher.take().unwrap().finalize();
            if self.read_len != self.expected_len
                || actual != self.expected
                || self.inner.read(&mut [0])? != 0
            {
                self.changed = true;
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("local CAS blob {} changed during upload (expected {} bytes, read {}, got digest {})",
                        self.expected, self.expected_len, self.read_len, actual),
                ));
            }
        }
        Ok(n)
    }
}

enum LocalBlobState {
    Verified,
    Missing,
    Corrupt(String),
}

fn check_local_blob(cas: &Cas, digest: &Digest) -> Result<LocalBlobState, String> {
    match cas.verify_blob(digest) {
        Ok(()) => Ok(LocalBlobState::Verified),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(LocalBlobState::Missing),
        Err(e) if anneal_cas::is_corruption(&e) => Ok(LocalBlobState::Corrupt(e.to_string())),
        Err(e) => Err(format!("verifying local CAS blob {digest}: {e}")),
    }
}

/// Open a local CAS blob verified on the open descriptor (`Cas::open_blob`
/// stream-verifies SHA-256 and rewinds to offset 0), enforcing `MAX_BLOB_BYTES`.
fn open_verified_local_blob(
    cas: &Cas,
    expected: &Digest,
) -> Result<(std::fs::File, u64), LocalUploadError> {
    let file = match cas.open_blob(expected) {
        Ok(Some(file)) => file,
        Ok(None) => {
            return Err(LocalUploadError::Missing(format!(
                "local CAS blob {expected} missing during upload"
            )));
        }
        Err(e) if anneal_cas::is_corruption(&e) => {
            return Err(LocalUploadError::Corrupt(e.to_string()));
        }
        Err(e) => {
            return Err(LocalUploadError::Io(format!(
                "opening local CAS blob {expected}: {e}"
            )));
        }
    };
    let len = file
        .metadata()
        .map_err(|e| LocalUploadError::Io(format!("stat local CAS blob {expected}: {e}")))?
        .len();
    if len > MAX_BLOB_BYTES {
        return Err(LocalUploadError::Corrupt(format!(
            "local CAS blob {expected} exceeds max size limit ({MAX_BLOB_BYTES} bytes)"
        )));
    }
    Ok((file, len))
}

enum LocalUploadError {
    Missing(String),
    Corrupt(String),
    Io(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EvidenceSignature {
    key_id: String,
    hmac_sha256: Digest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RemoteEvidence {
    key: Digest,
    result_digest: Digest,
    attested_at_unix_secs: u64,
    platform: String,
    grade: EnforcementGrade,
    tier: CacheTier,
    warm_state: bool,
    replicates: u32,
    producer_id: Option<String>,
    execution_policy: Option<String>,
    claimed_assurance: Option<Assurance>,
    result: StoredResult,
    signature: Option<EvidenceSignature>,
}

impl RemoteEvidence {
    fn from_action_result(
        key: &Digest,
        action: &Action,
        result: &StoredResult,
        replicates: u32,
        producer_id: Option<&str>,
        execution_policy: Option<&str>,
        signing_key: Option<&AttestationKey>,
    ) -> Result<Self, String> {
        let prov = result
            .provenance
            .as_ref()
            .ok_or_else(|| "cannot build remote evidence without provenance".to_owned())?;
        if !is_safe_token(&prov.platform) {
            return Err(format!("unsafe platform token {:?}", prov.platform));
        }
        if result.exit_code != 0 || result.test_exit_code.is_some_and(|c| c != 0) {
            return Err("cannot build remote evidence for non-zero exit status".to_owned());
        }
        if prov.warm_state {
            return Err("cannot build remote evidence for warm_state result".to_owned());
        }
        if prov.tier != CacheTier::Promotable {
            return Err("cannot build remote evidence for non-promotable result".to_owned());
        }
        for name in result.outputs.keys() {
            if !is_safe_output_name(name) {
                return Err(format!("unsafe output name {name:?} in remote evidence"));
            }
        }
        let claimed_assurance = Some(
            if matches!(action.cache_policy(), CachePolicy::FixedOutput { .. }) {
                Assurance::Pinned
            } else if action.oci_spec().is_some() || action.zip_extract_spec().is_some() {
                Assurance::Controlled
            } else if replicates >= MIN_REPLICATES {
                Assurance::Validated
            } else {
                Assurance::Declared
            },
        );

        let clean_result = StoredResult {
            exit_code: result.exit_code,
            test_exit_code: result.test_exit_code,
            outputs: result.outputs.clone(),
            provenance: Some(prov.clone()),
        };
        let mut evidence = RemoteEvidence {
            key: *key,
            result_digest: compute_result_digest(key, &clean_result),
            attested_at_unix_secs: unix_now_secs(),
            platform: prov.platform.clone(),
            grade: prov.grade,
            tier: prov.tier,
            warm_state: prov.warm_state,
            replicates,
            producer_id: producer_id.filter(|s| is_safe_token(s)).map(str::to_owned),
            execution_policy: execution_policy
                .filter(|s| is_safe_token(s))
                .map(str::to_owned),
            claimed_assurance,
            result: clean_result,
            signature: None,
        };
        if let Some(sk) = signing_key {
            let mac = hmac_sha256(&sk.secret, &evidence.mac_message(&sk.key_id));
            evidence.signature = Some(EvidenceSignature {
                key_id: sk.key_id.clone(),
                hmac_sha256: mac,
            });
        }
        Ok(evidence)
    }

    fn canonical_body(&self) -> String {
        let mut out = format!(
            "{REMOTE_EVIDENCE_FORMAT}\nkey {}\nresult_digest {}\nattested_at {}\nplatform {}\ngrade {}\ntier {}\nwarm_state {}\nreplicates {}\n",
            self.key.to_hex(),
            self.result_digest.to_hex(),
            self.attested_at_unix_secs,
            self.platform,
            self.grade.as_str(),
            self.tier.as_str(),
            self.warm_state,
            self.replicates,
        );
        if let Some(producer) = &self.producer_id {
            out.push_str(&format!("producer {producer}\n"));
        }
        if let Some(policy) = &self.execution_policy {
            out.push_str(&format!("execution_policy {policy}\n"));
        }
        if let Some(claimed) = self.claimed_assurance {
            out.push_str(&format!("claimed_assurance {}\n", claimed.as_str()));
        }
        out.push_str(&format!("exit {}\n", self.result.exit_code));
        if let Some(code) = self.result.test_exit_code {
            out.push_str(&format!("test_exit {code}\n"));
        }
        for (name, digest) in &self.result.outputs {
            out.push_str(&format!("out {} {}\n", name, digest.to_hex()));
        }
        out
    }

    fn mac_message(&self, key_id: &str) -> Vec<u8> {
        let body = self.canonical_body();
        let mut msg = Vec::with_capacity(
            EVIDENCE_MAC_DOMAIN.len() + body.len() + "sig_key_id ".len() + key_id.len() + 1,
        );
        msg.extend_from_slice(EVIDENCE_MAC_DOMAIN);
        msg.extend_from_slice(body.as_bytes());
        msg.extend_from_slice(b"sig_key_id ");
        msg.extend_from_slice(key_id.as_bytes());
        msg.push(b'\n');
        msg
    }

    fn serialize(&self) -> String {
        let mut out = self.canonical_body();
        if let Some(sig) = &self.signature {
            out.push_str(&format!("sig_key_id {}\n", sig.key_id));
            out.push_str(&format!("sig_hmac_sha256 {}\n", sig.hmac_sha256.to_hex()));
        }
        out
    }

    fn parse(text: &str) -> Result<Self, String> {
        let mut lines = text.lines();
        let header = lines
            .next()
            .ok_or_else(|| "empty remote evidence document".to_owned())?;
        if header != REMOTE_EVIDENCE_FORMAT {
            return Err(format!("unsupported remote evidence header {header:?}"));
        }

        let mut key: Option<Digest> = None;
        let mut result_digest: Option<Digest> = None;
        let mut attested_at: Option<u64> = None;
        let mut platform: Option<String> = None;
        let mut grade: Option<EnforcementGrade> = None;
        let mut tier: Option<CacheTier> = None;
        let mut warm_state: Option<bool> = None;
        let mut replicates: Option<u32> = None;
        let mut producer_id: Option<String> = None;
        let mut execution_policy: Option<String> = None;
        let mut claimed_assurance: Option<Assurance> = None;
        let mut exit_code: Option<i32> = None;
        let mut test_exit_code: Option<i32> = None;
        let mut outputs = BTreeMap::new();
        let mut sig_key_id: Option<String> = None;
        let mut sig_hmac_sha256: Option<Digest> = None;

        for line in lines {
            if let Some(hex) = line.strip_prefix("key ") {
                if key.is_some() || !is_canonical_hex(hex) {
                    return Err("invalid or duplicate `key` line".to_owned());
                }
                key = Some(Digest::from_hex(hex).map_err(|_| "bad `key` hex".to_owned())?);
            } else if let Some(hex) = line.strip_prefix("result_digest ") {
                if result_digest.is_some() || !is_canonical_hex(hex) {
                    return Err("invalid or duplicate `result_digest` line".to_owned());
                }
                result_digest =
                    Some(Digest::from_hex(hex).map_err(|_| "bad `result_digest` hex".to_owned())?);
            } else if let Some(val) = line.strip_prefix("attested_at ") {
                if attested_at.is_some() {
                    return Err("duplicate `attested_at` line".to_owned());
                }
                attested_at = Some(
                    val.parse::<u64>()
                        .map_err(|_| "bad `attested_at` timestamp".to_owned())?,
                );
            } else if let Some(val) = line.strip_prefix("platform ") {
                if platform.is_some() || !is_safe_token(val) {
                    return Err("invalid or duplicate `platform` line".to_owned());
                }
                platform = Some(val.to_owned());
            } else if let Some(val) = line.strip_prefix("grade ") {
                if grade.is_some() {
                    return Err("duplicate `grade` line".to_owned());
                }
                grade = Some(
                    EnforcementGrade::parse(val)
                        .ok_or_else(|| format!("bad `grade` value {val:?}"))?,
                );
            } else if let Some(val) = line.strip_prefix("tier ") {
                if tier.is_some() {
                    return Err("duplicate `tier` line".to_owned());
                }
                tier =
                    Some(CacheTier::parse(val).ok_or_else(|| format!("bad `tier` value {val:?}"))?);
            } else if let Some(val) = line.strip_prefix("warm_state ") {
                if warm_state.is_some() {
                    return Err("duplicate `warm_state` line".to_owned());
                }
                warm_state = Some(match val {
                    "true" => true,
                    "false" => false,
                    _ => return Err(format!("bad `warm_state` value {val:?}")),
                });
            } else if let Some(val) = line.strip_prefix("replicates ") {
                if replicates.is_some() {
                    return Err("duplicate `replicates` line".to_owned());
                }
                replicates = Some(
                    val.parse::<u32>()
                        .map_err(|_| "bad `replicates` count".to_owned())?,
                );
            } else if let Some(val) = line.strip_prefix("producer ") {
                if producer_id.is_some() || !is_safe_token(val) {
                    return Err("invalid or duplicate `producer` line".to_owned());
                }
                producer_id = Some(val.to_owned());
            } else if let Some(val) = line.strip_prefix("execution_policy ") {
                if execution_policy.is_some() || !is_safe_token(val) {
                    return Err("invalid or duplicate `execution_policy` line".to_owned());
                }
                execution_policy = Some(val.to_owned());
            } else if let Some(val) = line.strip_prefix("claimed_assurance ") {
                if claimed_assurance.is_some() {
                    return Err("duplicate `claimed_assurance` line".to_owned());
                }
                claimed_assurance = Some(parse_claimed_assurance(val)?);
            } else if let Some(val) = line.strip_prefix("exit ") {
                if exit_code.is_some() {
                    return Err("duplicate `exit` line".to_owned());
                }
                exit_code = Some(
                    val.parse::<i32>()
                        .map_err(|_| "bad `exit` status".to_owned())?,
                );
            } else if let Some(val) = line.strip_prefix("test_exit ") {
                if test_exit_code.is_some() {
                    return Err("duplicate `test_exit` line".to_owned());
                }
                test_exit_code = Some(
                    val.parse::<i32>()
                        .map_err(|_| "bad `test_exit` status".to_owned())?,
                );
            } else if let Some(rest) = line.strip_prefix("out ") {
                let (name, hex) = rest
                    .split_once(' ')
                    .ok_or_else(|| "malformed `out` line".to_owned())?;
                if !is_safe_output_name(name) || !is_canonical_hex(hex) {
                    return Err("invalid `out` name or digest".to_owned());
                }
                let digest = Digest::from_hex(hex).map_err(|_| "bad `out` digest".to_owned())?;
                if outputs.insert(name.to_owned(), digest).is_some() {
                    return Err(format!("duplicate `out` entry {name:?}"));
                }
            } else if let Some(val) = line.strip_prefix("sig_key_id ") {
                if sig_key_id.is_some() || !is_safe_token(val) {
                    return Err("invalid or duplicate `sig_key_id` line".to_owned());
                }
                sig_key_id = Some(val.to_owned());
            } else if let Some(hex) = line.strip_prefix("sig_hmac_sha256 ") {
                if sig_hmac_sha256.is_some() || !is_canonical_hex(hex) {
                    return Err("invalid or duplicate `sig_hmac_sha256` line".to_owned());
                }
                sig_hmac_sha256 = Some(
                    Digest::from_hex(hex).map_err(|_| "bad `sig_hmac_sha256` hex".to_owned())?,
                );
            } else {
                return Err(format!("unexpected remote evidence line: {line:?}"));
            }
        }

        let key = key.ok_or_else(|| "missing `key`".to_owned())?;
        let result_digest = result_digest.ok_or_else(|| "missing `result_digest`".to_owned())?;
        let attested_at_unix_secs =
            attested_at.ok_or_else(|| "missing `attested_at`".to_owned())?;
        let platform = platform.ok_or_else(|| "missing `platform`".to_owned())?;
        let grade = grade.ok_or_else(|| "missing `grade`".to_owned())?;
        let tier = tier.ok_or_else(|| "missing `tier`".to_owned())?;
        let warm_state = warm_state.ok_or_else(|| "missing `warm_state`".to_owned())?;
        let replicates = replicates.ok_or_else(|| "missing `replicates`".to_owned())?;
        let exit_code = exit_code.ok_or_else(|| "missing `exit`".to_owned())?;

        let signature =
            match (sig_key_id, sig_hmac_sha256) {
                (None, None) => None,
                (Some(key_id), Some(hmac_sha256)) => Some(EvidenceSignature {
                    key_id,
                    hmac_sha256,
                }),
                _ => return Err(
                    "incomplete signature: `sig_key_id` and `sig_hmac_sha256` must appear together"
                        .to_owned(),
                ),
            };

        let result = StoredResult {
            exit_code,
            test_exit_code,
            outputs,
            provenance: Some(Provenance {
                platform: platform.clone(),
                grade,
                tier,
                warm_state,
            }),
        };
        if compute_result_digest(&key, &result) != result_digest {
            return Err("remote evidence `result_digest` mismatch".to_owned());
        }

        Ok(RemoteEvidence {
            key,
            result_digest,
            attested_at_unix_secs,
            platform,
            grade,
            tier,
            warm_state,
            replicates,
            producer_id,
            execution_policy,
            claimed_assurance,
            result,
            signature,
        })
    }

    fn matches_result(&self, key: &Digest, expected: &StoredResult) -> bool {
        if self.key != *key {
            return false;
        }
        if self.result.exit_code != expected.exit_code
            || self.result.test_exit_code != expected.test_exit_code
            || self.result.outputs != expected.outputs
        {
            return false;
        }
        if let Some(prov) = &expected.provenance {
            if prov.platform != self.platform
                || prov.grade != self.grade
                || prov.tier != self.tier
                || prov.warm_state != self.warm_state
            {
                return false;
            }
        }
        compute_result_digest(key, expected) == self.result_digest
    }

    fn verify_signature(&self, trusted_keys: &BTreeMap<String, Vec<u8>>) -> Option<&str> {
        let sig = self.signature.as_ref()?;
        let secret = trusted_keys.get(&sig.key_id)?;
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret);
        ring::hmac::verify(
            &key,
            &self.mac_message(&sig.key_id),
            sig.hmac_sha256.as_bytes(),
        )
        .ok()?;
        Some(sig.key_id.as_str())
    }
}

/// Content-addressed remote cache client (HTTP or GitHub Actions Cache v2).
#[derive(Clone)]
pub struct RemoteCache {
    config: RemoteCacheConfig,
    agent: ureq::Agent,
    /// Agent with `http_status_as_error(false)` used so `409 Conflict`
    /// quarantine records, `HEAD` verification headers, and integrity headers
    /// can be inspected cleanly.
    action_agent: ureq::Agent,
    stats: Arc<RemoteCacheStatsInner>,
    gha_version: String,
    local_actions: Option<ActionCache>,
    quarantined: Arc<Mutex<HashSet<Digest>>>,
}

impl RemoteCache {
    pub fn new(config: RemoteCacheConfig) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(config.timeout))
            .build()
            .into();
        let action_agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(config.timeout))
            .http_status_as_error(false)
            .build()
            .into();
        RemoteCache {
            config,
            agent,
            action_agent,
            stats: Arc::new(RemoteCacheStatsInner::default()),
            gha_version: Digest::of(b"anneal-gha-cache-v1").to_hex(),
            local_actions: None,
            quarantined: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Parse and validate an `anneal-remote-evidence-v1` wire document for
    /// `expected_key` without trusting any signature or HTTP headers.
    ///
    /// Returns `(result, replicates, has_signature)` where `result` carries the
    /// exact statuses, outputs, and provenance bound by `result_digest`.
    /// Rejects malformed syntax, key mismatch, `result_digest` mismatch,
    /// non-zero exit status, warm state, non-promotable tier, or unsafe tokens.
    pub fn validate_evidence_document(
        text: &str,
        expected_key: &Digest,
    ) -> Result<(StoredResult, u32, bool), String> {
        let ev = RemoteEvidence::parse(text)?;
        if ev.key != *expected_key {
            return Err(format!(
                "remote evidence key mismatch (expected {expected_key}, got {})",
                ev.key
            ));
        }
        if ev.result.exit_code != 0 {
            return Err(format!(
                "remote evidence requires exit_code == 0 (got {})",
                ev.result.exit_code
            ));
        }
        if let Some(code) = ev.result.test_exit_code {
            if code != 0 {
                return Err(format!(
                    "remote evidence requires test_exit_code == 0 (got {code})"
                ));
            }
        }
        if ev.warm_state {
            return Err("remote evidence forbids warm_state == true".to_owned());
        }
        if ev.tier != CacheTier::Promotable {
            return Err(format!(
                "remote evidence requires promotable tier (got {})",
                ev.tier.as_str()
            ));
        }
        let has_signature = ev.signature.is_some();
        Ok((ev.result, ev.replicates, has_signature))
    }

    /// Bind a local [`ActionCache`] so every remote action fetch/upload refuses
    /// locally quarantined keys before contacting the remote cache and mirrors
    /// server-verified `409 Conflict` quarantine records locally.
    pub fn with_local_actions(mut self, actions: ActionCache) -> Self {
        self.local_actions = Some(actions);
        self
    }

    /// Returns `true` if `key` is known quarantined either in the bound local
    /// [`ActionCache`] or from an earlier remote `409 Conflict` in this session.
    pub fn is_key_quarantined(&self, key: &Digest) -> bool {
        if let Some(actions) = &self.local_actions {
            if actions.is_quarantined(key).unwrap_or(true) {
                return true;
            }
        }
        self.quarantined
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(key)
    }

    fn redact_secrets(&self, mut msg: String) -> String {
        if let Some(tok) = &self.config.bearer_token {
            if !tok.is_empty() && msg.contains(tok.as_str()) {
                msg = msg.replace(tok.as_str(), "[REDACTED]");
            }
        }
        if let Some(sk) = &self.config.signing_key {
            if let Ok(sec) = std::str::from_utf8(&sk.secret) {
                if !sec.is_empty() && msg.contains(sec) {
                    msg = msg.replace(sec, "[REDACTED]");
                }
            }
        }
        for secret in self.config.trusted_keys.values() {
            if let Ok(sec) = std::str::from_utf8(secret) {
                if !sec.is_empty() && msg.contains(sec) {
                    msg = msg.replace(sec, "[REDACTED]");
                }
            }
        }
        strip_query_secrets(&msg)
    }

    fn check_not_quarantined(
        &self,
        key: &Digest,
        extra_actions: Option<&ActionCache>,
        op: &str,
    ) -> Result<(), String> {
        for actions in [extra_actions, self.local_actions.as_ref()]
            .into_iter()
            .flatten()
        {
            match actions.is_quarantined(key) {
                Ok(true) => {
                    return Err(format!(
                        "refusing remote {op} for locally quarantined action key {key}"
                    ));
                }
                Ok(false) => {}
                Err(e) => {
                    return Err(format!(
                        "checking local quarantine before remote {op} for key {key}: {e}"
                    ));
                }
            }
        }
        if self
            .quarantined
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(key)
        {
            return Err(format!(
                "refusing remote {op} for quarantined action key {key}"
            ));
        }
        Ok(())
    }

    /// Read a bounded (`MAX_ENTRY_BYTES`) response body, counting downloaded
    /// bytes on success and an error (described by `what`) on failure.
    fn read_entry_body(
        &self,
        resp: &mut ureq::http::Response<ureq::Body>,
        what: impl FnOnce() -> String,
    ) -> Result<Vec<u8>, String> {
        let bytes = resp
            .body_mut()
            .with_config()
            .limit(MAX_ENTRY_BYTES)
            .read_to_vec()
            .map_err(|e| {
                self.stats.errors.fetch_add(1, Ordering::Relaxed);
                format!("reading {}: {e}", what())
            })?;
        self.stats
            .bytes_downloaded
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        Ok(bytes)
    }

    fn handle_http_conflict(
        &self,
        key: &Digest,
        op: &str,
        mut resp: ureq::http::Response<ureq::Body>,
        extra_actions: Option<&ActionCache>,
    ) -> String {
        self.stats.errors.fetch_add(1, Ordering::Relaxed);
        self.quarantined
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(*key);
        let quarantined_header = resp
            .headers()
            .get(QUARANTINED_HEADER)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
        let body = resp
            .body_mut()
            .with_config()
            .limit(MAX_ENTRY_BYTES)
            .read_to_vec()
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap_or_default();

        if let Ok(record) = parse_quarantine(&body) {
            if record.key == *key
                && detect_conflict(&record.existing, &record.conflicting).is_some()
            {
                if quarantined_header {
                    for actions in [extra_actions, self.local_actions.as_ref()]
                        .into_iter()
                        .flatten()
                    {
                        let _ = actions.record_quarantine(&record);
                    }
                }
                return format!(
                    "remote cache quarantined action key {key} during {op} ({})",
                    record.reason
                );
            }
        }

        let detail = body.trim();
        if detail.is_empty() {
            format!("remote cache rejected action key {key} during {op} (HTTP 409 Conflict)")
        } else {
            self.redact_secrets(format!(
                "remote cache rejected action key {key} during {op} (HTTP 409 Conflict): {detail}"
            ))
        }
    }

    pub fn config(&self) -> &RemoteCacheConfig {
        &self.config
    }

    /// Per-run remote cache transfer, integrity, and evidence telemetry.
    pub fn stats(&self) -> RemoteCacheStats {
        self.stats.snapshot()
    }

    fn clean_namespace(&self) -> Option<&str> {
        self.config
            .namespace
            .as_deref()
            .map(|ns| ns.trim_matches('/'))
            .filter(|ns| !ns.is_empty())
    }

    fn endpoint(&self, kind: &str, hex: &str) -> String {
        let base = self.config.base_url.trim_end_matches('/');
        match self.clean_namespace() {
            Some(ns) => format!("{base}/{ns}/{kind}/{hex}"),
            None => format!("{base}/{kind}/{hex}"),
        }
    }

    fn gha_key(&self, kind: &str, hex: &str) -> String {
        match self.clean_namespace() {
            Some(ns) => format!("anneal-{kind}-{ns}-{hex}"),
            None => format!("anneal-{kind}-{hex}"),
        }
    }

    fn blob_url(&self, digest: &Digest) -> String {
        self.endpoint("blobs", &digest.to_hex())
    }

    fn action_url(&self, key: &Digest) -> String {
        self.endpoint("actions", &key.to_hex())
    }

    fn evidence_url(&self, key: &Digest) -> String {
        self.endpoint("evidence", &key.to_hex())
    }

    // --- GitHub Actions Cache v2 Twirp helpers ---------------------------------

    fn gha_twirp_post(&self, method: &str, body: &Value) -> Result<Value, String> {
        let base = self.config.base_url.trim_end_matches('/');
        let url = format!("{base}/{GHA_TWIRP_PREFIX}/{method}");
        let mut req = self
            .agent
            .post(&url)
            .header("Content-Type", "application/json");
        if let Some(tok) = &self.config.bearer_token {
            req = req.header("Authorization", &format!("Bearer {tok}"));
        }
        let payload = serde_json::to_vec(body)
            .map_err(|e| format!("serializing GHA {method} request: {e}"))?;
        let mut resp = req.send(&payload[..]).map_err(|e| {
            self.redact_secrets(format!("POST {}: {e}", sanitize_url_for_log(&url)))
        })?;
        let bytes = resp
            .body_mut()
            .with_config()
            .limit(MAX_ENTRY_BYTES)
            .read_to_vec()
            .map_err(|e| self.redact_secrets(format!("reading GHA {method} response: {e}")))?;
        serde_json::from_slice(&bytes)
            .map_err(|e| format!("parsing GHA {method} JSON response: {e}"))
    }

    fn gha_get_download_url(&self, key: &str) -> Result<Option<String>, String> {
        let resp = self.gha_twirp_post(
            "GetCacheEntryDownloadURL",
            &json!({
                "key": key,
                "restore_keys": [],
                "version": self.gha_version,
            }),
        )?;
        let ok = resp.get("ok").and_then(Value::as_bool).unwrap_or(false);
        if !ok {
            return Ok(None);
        }
        let signed = resp
            .get("signed_download_url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "GHA GetCacheEntryDownloadURL returned ok=true without signed_download_url"
                    .to_owned()
            })?;
        Ok(Some(signed.to_owned()))
    }

    fn gha_upload_bytes(&self, key: &str, mut data: &[u8]) -> Result<bool, String> {
        let len = data.len() as u64;
        self.gha_upload_reader(key, &mut data, len)
    }

    // Reserve first, then stream directly from the open descriptor. Azure
    // block boundaries limit the request length, not the buffer allocation.
    fn gha_upload_reader(&self, key: &str, data: &mut impl Read, len: u64) -> Result<bool, String> {
        let create = self.gha_twirp_post(
            "CreateCacheEntry",
            &json!({
                "key": key,
                "version": self.gha_version,
            }),
        )?;
        let ok = create.get("ok").and_then(Value::as_bool).unwrap_or(false);
        if !ok {
            // Entry already exists / reserved by a concurrent job.
            return Ok(false);
        }
        let upload_url = create
            .get("signed_upload_url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "GHA CreateCacheEntry returned ok=true without signed_upload_url".to_owned()
            })?;

        if len <= GHA_SINGLE_PUT_LIMIT as u64 {
            let mut body = data.by_ref().take(len);
            self.agent
                .put(upload_url)
                .header("x-ms-blob-type", "BlockBlob")
                .header("Content-Type", "application/octet-stream")
                .header("Content-Length", &len.to_string())
                .send(ureq::SendBody::from_reader(&mut body))
                .map_err(|e| self.redact_secrets(format!("GHA blob PUT {key}: {e}")))?;
            if body.limit() != 0 {
                return Err(format!("short GHA upload for {key}"));
            }
        } else {
            // Large blob (>64 MiB): Azure Block Blob staged blocks + commit.
            let sep = if upload_url.contains('?') { '&' } else { '?' };
            let mut block_ids = Vec::new();
            let mut remaining = len;
            while remaining > 0 {
                let idx = block_ids.len();
                let size = remaining.min(GHA_BLOCK_SIZE as u64);
                let mut chunk = data.by_ref().take(size);
                let raw_id = format!("anneal{idx:06}");
                let b64 = base64_encode(raw_id.as_bytes());
                let block_url = format!(
                    "{upload_url}{sep}comp=block&blockid={}",
                    percent_encode_b64(&b64)
                );
                self.agent
                    .put(&block_url)
                    .header("Content-Type", "application/octet-stream")
                    .header("Content-Length", &size.to_string())
                    .send(ureq::SendBody::from_reader(&mut chunk))
                    .map_err(|e| {
                        self.redact_secrets(format!("GHA blob PUT block {idx} for {key}: {e}"))
                    })?;
                if chunk.limit() != 0 {
                    return Err(format!("short GHA block {idx} for {key}"));
                }
                remaining -= size;
                block_ids.push(b64);
            }
            let mut xml = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?><BlockList>");
            for id in &block_ids {
                xml.push_str("<Latest>");
                xml.push_str(id);
                xml.push_str("</Latest>");
            }
            xml.push_str("</BlockList>");
            let commit_url = format!("{upload_url}{sep}comp=blocklist");
            self.agent
                .put(&commit_url)
                .header("Content-Type", "application/xml")
                .header("Content-Length", &xml.len().to_string())
                .send(xml.as_bytes())
                .map_err(|e| {
                    self.redact_secrets(format!("GHA blob blocklist commit for {key}: {e}"))
                })?;
        }

        let finalize = self.gha_twirp_post(
            "FinalizeCacheEntryUpload",
            &json!({
                "key": key,
                "size_bytes": len.to_string(),
                "version": self.gha_version,
            }),
        )?;
        if !finalize.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            return Err(format!("GHA FinalizeCacheEntryUpload rejected key {key}"));
        }
        self.stats.bytes_uploaded.fetch_add(len, Ordering::Relaxed);
        Ok(true)
    }

    // --- Public CAS / action / evidence operations -----------------------------

    /// Probe whether the remote HTTP cache holds a **server-verified** copy of
    /// `digest` (`HEAD /blobs/<hex>` returning `200 OK` with
    /// `X-Anneal-Blob-Verified: sha256`).
    ///
    /// Returns `Ok(true)` only when the server explicitly confirmed SHA-256
    /// verification on disk, `Ok(false)` on miss or unverified `200 OK`, and
    /// `Err(...)` on transport/auth/server failure.
    pub fn verify_remote_blob(&self, digest: &Digest) -> Result<bool, String> {
        match self.config.backend {
            RemoteCacheBackend::Http => {
                let url = self.blob_url(digest);
                let mut head = self.action_agent.head(&url);
                if let Some(tok) = &self.config.bearer_token {
                    head = head.header("Authorization", &format!("Bearer {tok}"));
                }
                let resp = head.call().map_err(|e| {
                    self.stats.errors.fetch_add(1, Ordering::Relaxed);
                    self.redact_secrets(format!("HEAD {}: {e}", sanitize_url_for_log(&url)))
                })?;
                if resp
                    .headers()
                    .get(INTEGRITY_HEADER)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v.starts_with("corrupt"))
                {
                    self.stats
                        .corrupt_remote_blobs
                        .fetch_add(1, Ordering::Relaxed);
                }
                match resp.status().as_u16() {
                    200 => Ok(resp
                        .headers()
                        .get(BLOB_VERIFIED_HEADER)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|v| v.eq_ignore_ascii_case("sha256"))),
                    404 => Ok(false),
                    other => {
                        self.stats.errors.fetch_add(1, Ordering::Relaxed);
                        Err(format!("HEAD {}: HTTP {other}", sanitize_url_for_log(&url)))
                    }
                }
            }
            RemoteCacheBackend::GitHubActions => {
                let key = self.gha_key("blob", &digest.to_hex());
                self.gha_get_download_url(&key).map(|opt| opt.is_some())
            }
        }
    }

    /// Fetch a single CAS blob from the remote cache and admit it to `cas`
    /// **only after verifying its SHA-256 digest**.
    ///
    /// Never performs an unverified local skip: if `expected` already exists in
    /// `cas`, its bytes are SHA-256 verified first. If the local copy is
    /// corrupt, it is purged and repaired from the remote cache after verifying
    /// the downloaded bytes.
    ///
    /// Returns `Ok(true)` if a verified copy is now present locally, `Ok(false)`
    /// on miss, and `Err(...)` on transport/status failure or digest mismatch.
    pub fn fetch_blob(&self, cas: &Cas, expected: &Digest) -> Result<bool, String> {
        let mut repairing_local = false;
        match check_local_blob(cas, expected)? {
            LocalBlobState::Verified => {
                self.stats
                    .local_blobs_verified
                    .fetch_add(1, Ordering::Relaxed);
                return Ok(true);
            }
            LocalBlobState::Missing => {}
            LocalBlobState::Corrupt(_reason) => {
                self.stats
                    .corrupt_local_blobs
                    .fetch_add(1, Ordering::Relaxed);
                // `Cas::put_verified_reader` atomically replaces a corrupt
                // regular blob once the downloaded stream verifies to
                // `expected`, without mutating the store if the remote misses
                // or serves bad bytes.
                repairing_local = true;
            }
        }

        let resp = match self.config.backend {
            RemoteCacheBackend::Http => {
                let url = self.blob_url(expected);
                let mut req = self.action_agent.get(&url);
                if let Some(tok) = &self.config.bearer_token {
                    req = req.header("Authorization", &format!("Bearer {tok}"));
                }
                let resp = req.call().map_err(|e| {
                    self.stats.errors.fetch_add(1, Ordering::Relaxed);
                    self.redact_secrets(format!("GET {}: {e}", sanitize_url_for_log(&url)))
                })?;
                let remote_corrupt = resp
                    .headers()
                    .get(INTEGRITY_HEADER)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v.starts_with("corrupt"));
                if remote_corrupt {
                    self.stats
                        .corrupt_remote_blobs
                        .fetch_add(1, Ordering::Relaxed);
                }
                match resp.status().as_u16() {
                    200..=299 => resp,
                    404 => return Ok(false),
                    other => {
                        self.stats.errors.fetch_add(1, Ordering::Relaxed);
                        return Err(format!(
                            "GET {}: HTTP {other}{}",
                            sanitize_url_for_log(&url),
                            if remote_corrupt {
                                " (remote blob failed SHA-256 verification)"
                            } else {
                                ""
                            }
                        ));
                    }
                }
            }
            RemoteCacheBackend::GitHubActions => {
                let key = self.gha_key("blob", &expected.to_hex());
                let Some(signed_url) = self.gha_get_download_url(&key).inspect_err(|_| {
                    self.stats.errors.fetch_add(1, Ordering::Relaxed);
                })?
                else {
                    return Ok(false);
                };
                match self.agent.get(&signed_url).call() {
                    Ok(r) => r,
                    Err(ureq::Error::StatusCode(404)) => return Ok(false),
                    Err(e) => {
                        self.stats.errors.fetch_add(1, Ordering::Relaxed);
                        return Err(self.redact_secrets(format!("GET GHA signed blob {key}: {e}")));
                    }
                }
            }
        };
        let reader = CountingReader {
            inner: resp.into_body().into_reader(),
            counter: Arc::clone(&self.stats),
        };
        cas.put_verified_reader(expected, reader, MAX_BLOB_BYTES)
            .map_err(|e| {
                self.stats.errors.fetch_add(1, Ordering::Relaxed);
                if anneal_cas::is_corruption(&e) {
                    self.stats
                        .corrupt_remote_blobs
                        .fetch_add(1, Ordering::Relaxed);
                    format!("admitting remote blob {expected} (digest mismatch): {e}")
                } else {
                    format!("admitting remote blob {expected}: {e}")
                }
            })?;
        self.stats.blob_downloads.fetch_add(1, Ordering::Relaxed);
        if repairing_local {
            self.stats
                .local_blobs_repaired
                .fetch_add(1, Ordering::Relaxed);
        }
        Ok(true)
    }

    /// Upload a single locally-verified CAS blob to the remote cache (skipped
    /// in `read_only` mode or when the remote HTTP server confirms a verified
    /// copy with matching byte length on `HEAD`).
    ///
    /// Never uploads a corrupt local blob and never skips uploading on an
    /// unverified `HEAD 200 OK` (so corrupt copies on servers that do not
    /// verify on `HEAD` are repaired on transfer).
    pub fn upload_blob(&self, cas: &Cas, digest: &Digest) -> Result<bool, String> {
        if self.config.read_only {
            return Ok(false);
        }
        let (file, len) = match open_verified_local_blob(cas, digest) {
            Ok(pair) => pair,
            Err(LocalUploadError::Corrupt(msg)) => {
                self.stats
                    .corrupt_local_blobs
                    .fetch_add(1, Ordering::Relaxed);
                self.stats.errors.fetch_add(1, Ordering::Relaxed);
                return Err(format!("refusing to upload {msg}"));
            }
            Err(LocalUploadError::Missing(msg)) | Err(LocalUploadError::Io(msg)) => {
                self.stats.errors.fetch_add(1, Ordering::Relaxed);
                return Err(msg);
            }
        };
        self.stats
            .local_blobs_verified
            .fetch_add(1, Ordering::Relaxed);

        match self.config.backend {
            RemoteCacheBackend::Http => {
                let url = self.blob_url(digest);
                let mut repairing_remote = false;
                let mut head = self.action_agent.head(&url);
                if let Some(tok) = &self.config.bearer_token {
                    head = head.header("Authorization", &format!("Bearer {tok}"));
                }
                match head.call() {
                    Ok(resp) => {
                        let status = resp.status().as_u16();
                        let remote_corrupt = resp
                            .headers()
                            .get(INTEGRITY_HEADER)
                            .and_then(|v| v.to_str().ok())
                            .is_some_and(|v| v.starts_with("corrupt"));
                        if remote_corrupt {
                            self.stats
                                .corrupt_remote_blobs
                                .fetch_add(1, Ordering::Relaxed);
                            repairing_remote = true;
                        }
                        match status {
                            200 => {
                                let verified = resp
                                    .headers()
                                    .get(BLOB_VERIFIED_HEADER)
                                    .and_then(|v| v.to_str().ok())
                                    .is_some_and(|v| v.eq_ignore_ascii_case("sha256"));
                                let same_len = resp
                                    .headers()
                                    .get("content-length")
                                    .and_then(|v| v.to_str().ok())
                                    .and_then(|v| v.parse::<u64>().ok())
                                    == Some(len);
                                if verified && same_len {
                                    return Ok(false);
                                }
                                // Server did not prove SHA-256 verification (or length
                                // differed): never perform an unverified skip; PUT our
                                // verified copy to ensure integrity / repair.
                            }
                            404 | 405 => {
                                // Absent (or corrupt-purged) or HEAD unsupported: proceed to PUT.
                            }
                            401 | 403 => {
                                self.stats.errors.fetch_add(1, Ordering::Relaxed);
                                return Err(format!(
                                    "HEAD {}: HTTP {status}",
                                    sanitize_url_for_log(&url)
                                ));
                            }
                            other => {
                                self.stats.errors.fetch_add(1, Ordering::Relaxed);
                                return Err(format!(
                                    "HEAD {}: HTTP {other}",
                                    sanitize_url_for_log(&url)
                                ));
                            }
                        }
                    }
                    Err(e) => {
                        self.stats.errors.fetch_add(1, Ordering::Relaxed);
                        return Err(self
                            .redact_secrets(format!("HEAD {}: {e}", sanitize_url_for_log(&url))));
                    }
                }

                let mut put = self
                    .action_agent
                    .put(&url)
                    .header("Content-Type", "application/octet-stream")
                    .header("Content-Length", &len.to_string());
                if let Some(tok) = &self.config.bearer_token {
                    put = put.header("Authorization", &format!("Bearer {tok}"));
                }
                let verifying = VerifyingReader::new(file, *digest, len);
                let resp = put
                    .send(ureq::SendBody::from_owned_reader(verifying))
                    .map_err(|e| {
                        self.stats.errors.fetch_add(1, Ordering::Relaxed);
                        self.redact_secrets(format!("PUT {}: {e}", sanitize_url_for_log(&url)))
                    })?;
                let status = resp.status().as_u16();
                if !(200..=299).contains(&status) {
                    self.stats.errors.fetch_add(1, Ordering::Relaxed);
                    return Err(format!("PUT {}: HTTP {status}", sanitize_url_for_log(&url)));
                }
                self.stats.blob_uploads.fetch_add(1, Ordering::Relaxed);
                self.stats.bytes_uploaded.fetch_add(len, Ordering::Relaxed);
                if repairing_remote {
                    self.stats
                        .remote_blobs_repaired
                        .fetch_add(1, Ordering::Relaxed);
                }
                Ok(true)
            }
            RemoteCacheBackend::GitHubActions => {
                let key = self.gha_key("blob", &digest.to_hex());
                let mut body = VerifyingReader::new(file, *digest, len);
                let uploaded = self
                    .gha_upload_reader(&key, &mut body, len)
                    .inspect_err(|_| {
                        if body.changed {
                            self.stats
                                .corrupt_local_blobs
                                .fetch_add(1, Ordering::Relaxed);
                        }
                        self.stats.errors.fetch_add(1, Ordering::Relaxed);
                    })?;
                if uploaded {
                    self.stats.blob_uploads.fetch_add(1, Ordering::Relaxed);
                }
                Ok(uploaded)
            }
        }
    }

    /// Run a blob-level operation across a deduplicated list of digests with
    /// bounded concurrency (`BLOB_CONCURRENCY`). Returns early on the first
    /// error or `Ok(false)` miss (when `stop_on_false` is true).
    fn transfer_blobs<F>(
        &self,
        digests: &[Digest],
        stop_on_false: bool,
        op: F,
    ) -> Result<bool, String>
    where
        F: Fn(&Digest) -> Result<bool, String> + Sync,
    {
        if digests.is_empty() {
            return Ok(true);
        }
        if digests.len() == 1 {
            return op(&digests[0]);
        }

        let workers = digests.len().min(BLOB_CONCURRENCY);
        let next = AtomicUsize::new(0);
        let abort = std::sync::atomic::AtomicBool::new(false);
        let first_err: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
        let missed = std::sync::atomic::AtomicBool::new(false);

        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    while !abort.load(Ordering::Relaxed) {
                        let idx = next.fetch_add(1, Ordering::Relaxed);
                        if idx >= digests.len() {
                            break;
                        }
                        match op(&digests[idx]) {
                            Ok(true) => {}
                            Ok(false) => {
                                if stop_on_false {
                                    missed.store(true, Ordering::Relaxed);
                                    abort.store(true, Ordering::Relaxed);
                                    break;
                                }
                            }
                            Err(e) => {
                                let mut slot = first_err.lock().unwrap();
                                if slot.is_none() {
                                    *slot = Some(e);
                                }
                                abort.store(true, Ordering::Relaxed);
                                break;
                            }
                        }
                    }
                });
            }
        });

        if let Some(err) = first_err.into_inner().unwrap() {
            return Err(err);
        }
        Ok(!missed.load(Ordering::Relaxed))
    }

    fn http_get_action_entry(
        &self,
        key: &Digest,
        extra_actions: Option<&ActionCache>,
    ) -> Result<Option<Vec<u8>>, String> {
        let url = self.action_url(key);
        let mut req = self.action_agent.get(&url);
        if let Some(tok) = &self.config.bearer_token {
            req = req.header("Authorization", &format!("Bearer {tok}"));
        }
        let mut resp = req.call().map_err(|e| {
            self.stats.errors.fetch_add(1, Ordering::Relaxed);
            self.redact_secrets(format!("GET {}: {e}", sanitize_url_for_log(&url)))
        })?;
        let status = resp.status().as_u16();
        match status {
            200..=299 => {
                let bytes = self.read_entry_body(&mut resp, || format!("action entry {key}"))?;
                Ok(Some(bytes))
            }
            404 => Ok(None),
            409 => Err(self.handle_http_conflict(key, "fetch", resp, extra_actions)),
            other => {
                self.stats.errors.fetch_add(1, Ordering::Relaxed);
                Err(format!("GET {}: HTTP {other}", sanitize_url_for_log(&url)))
            }
        }
    }

    fn http_put_action_entry(
        &self,
        key: &Digest,
        body: &str,
        extra_actions: Option<&ActionCache>,
    ) -> Result<bool, String> {
        let url = self.action_url(key);
        let mut put = self
            .action_agent
            .put(&url)
            .header("Content-Type", "text/plain; charset=utf-8");
        if let Some(tok) = &self.config.bearer_token {
            put = put.header("Authorization", &format!("Bearer {tok}"));
        }
        let resp = put.send(body.as_bytes()).map_err(|e| {
            self.stats.errors.fetch_add(1, Ordering::Relaxed);
            self.redact_secrets(format!("PUT {}: {e}", sanitize_url_for_log(&url)))
        })?;
        let status = resp.status().as_u16();
        match status {
            200..=299 => {
                self.stats
                    .bytes_uploaded
                    .fetch_add(body.len() as u64, Ordering::Relaxed);
                Ok(true)
            }
            409 => Err(self.handle_http_conflict(key, "upload", resp, extra_actions)),
            other => {
                self.stats.errors.fetch_add(1, Ordering::Relaxed);
                Err(format!("PUT {}: HTTP {other}", sanitize_url_for_log(&url)))
            }
        }
    }

    fn http_get_evidence_raw(
        &self,
        key: &Digest,
        extra_actions: Option<&ActionCache>,
    ) -> Result<Option<String>, String> {
        match self.config.backend {
            RemoteCacheBackend::Http => {
                let url = self.evidence_url(key);
                let mut req = self.action_agent.get(&url);
                if let Some(tok) = &self.config.bearer_token {
                    req = req.header("Authorization", &format!("Bearer {tok}"));
                }
                let mut resp = req.call().map_err(|e| {
                    self.stats.errors.fetch_add(1, Ordering::Relaxed);
                    self.redact_secrets(format!("GET {}: {e}", sanitize_url_for_log(&url)))
                })?;
                match resp.status().as_u16() {
                    200..=299 => {
                        let bytes =
                            self.read_entry_body(&mut resp, || format!("remote evidence {key}"))?;
                        String::from_utf8(bytes)
                            .map(Some)
                            .map_err(|e| format!("non-UTF-8 remote evidence {key}: {e}"))
                    }
                    404 | 405 | 501 => Ok(None),
                    409 => {
                        Err(self.handle_http_conflict(key, "evidence-fetch", resp, extra_actions))
                    }
                    other => {
                        self.stats.errors.fetch_add(1, Ordering::Relaxed);
                        Err(format!("GET {}: HTTP {other}", sanitize_url_for_log(&url)))
                    }
                }
            }
            RemoteCacheBackend::GitHubActions => {
                let gha_key = self.gha_key("evidence", &key.to_hex());
                let Some(signed_url) = self.gha_get_download_url(&gha_key).inspect_err(|_| {
                    self.stats.errors.fetch_add(1, Ordering::Relaxed);
                })?
                else {
                    return Ok(None);
                };
                let mut resp = match self.agent.get(&signed_url).call() {
                    Ok(r) => r,
                    Err(ureq::Error::StatusCode(404)) => return Ok(None),
                    Err(e) => {
                        self.stats.errors.fetch_add(1, Ordering::Relaxed);
                        return Err(
                            self.redact_secrets(format!("GET GHA signed evidence {gha_key}: {e}"))
                        );
                    }
                };
                let bytes = resp
                    .body_mut()
                    .with_config()
                    .limit(MAX_ENTRY_BYTES)
                    .read_to_vec()
                    .map_err(|e| format!("reading GHA evidence {key}: {e}"))?;
                self.stats
                    .bytes_downloaded
                    .fetch_add(bytes.len() as u64, Ordering::Relaxed);
                String::from_utf8(bytes)
                    .map(Some)
                    .map_err(|e| format!("non-UTF-8 remote evidence {key}: {e}"))
            }
        }
    }

    fn http_put_evidence_raw(
        &self,
        key: &Digest,
        body: &str,
        extra_actions: Option<&ActionCache>,
    ) -> Result<bool, String> {
        match self.config.backend {
            RemoteCacheBackend::Http => {
                let url = self.evidence_url(key);
                let mut put = self
                    .action_agent
                    .put(&url)
                    .header("Content-Type", "text/plain; charset=utf-8");
                if let Some(tok) = &self.config.bearer_token {
                    put = put.header("Authorization", &format!("Bearer {tok}"));
                }
                let resp = put.send(body.as_bytes()).map_err(|e| {
                    self.stats.errors.fetch_add(1, Ordering::Relaxed);
                    self.redact_secrets(format!("PUT {}: {e}", sanitize_url_for_log(&url)))
                })?;
                match resp.status().as_u16() {
                    200..=299 => {
                        self.stats
                            .bytes_uploaded
                            .fetch_add(body.len() as u64, Ordering::Relaxed);
                        self.stats.evidence_uploads.fetch_add(1, Ordering::Relaxed);
                        Ok(true)
                    }
                    // Backward compatibility: older servers that don't implement
                    // `/evidence/<hex>` degrade cleanly.
                    404 | 405 | 501 => Ok(false),
                    409 => {
                        Err(self.handle_http_conflict(key, "evidence-upload", resp, extra_actions))
                    }
                    other => {
                        self.stats.errors.fetch_add(1, Ordering::Relaxed);
                        Err(format!("PUT {}: HTTP {other}", sanitize_url_for_log(&url)))
                    }
                }
            }
            RemoteCacheBackend::GitHubActions => {
                let gha_key = self.gha_key("evidence", &key.to_hex());
                let uploaded = self
                    .gha_upload_bytes(&gha_key, body.as_bytes())
                    .inspect_err(|_| {
                        self.stats.errors.fetch_add(1, Ordering::Relaxed);
                    })?;
                if uploaded {
                    self.stats.evidence_uploads.fetch_add(1, Ordering::Relaxed);
                }
                Ok(uploaded)
            }
        }
    }

    /// Publish cross-machine provenance & assurance evidence for `key` to the
    /// remote cache (`/evidence/<hex>`). Signed with HMAC-SHA256 when a
    /// `signing_key` is configured in [`RemoteCacheConfig`], unsigned otherwise.
    ///
    /// Enforces quarantine, `read_only`, `Promotable`, cold (`!warm_state`),
    /// and `exit_code == 0` gates. Never includes secrets.
    pub fn upload_evidence(
        &self,
        key: &Digest,
        action: &Action,
        result: &StoredResult,
        replicates: u32,
    ) -> Result<bool, String> {
        if action.is_local_extraction() || self.config.read_only || result.exit_code != 0 {
            return Ok(false);
        }
        let promotable = result
            .provenance
            .as_ref()
            .is_some_and(|p| p.tier == CacheTier::Promotable && !p.warm_state);
        if !promotable {
            return Ok(false);
        }
        self.check_not_quarantined(key, None, "evidence-upload")?;
        let evidence = RemoteEvidence::from_action_result(
            key,
            action,
            result,
            replicates,
            self.config.producer_id.as_deref(),
            self.config.execution_policy.as_deref(),
            self.config.signing_key.as_ref(),
        )?;
        let body = evidence.serialize();
        self.http_put_evidence_raw(key, &body, None)
    }

    /// Fetch and inspect cross-machine provenance & assurance evidence for
    /// `key` against `expected`, returning a structured JSON summary with
    /// explicit trust status (`"trust": "authenticated"` vs `"untrusted"`).
    ///
    /// Read-only inspection: never mutates local `ActionCache` validation and
    /// never exposes secrets.
    pub fn fetch_evidence_json(
        &self,
        key: &Digest,
        expected: &StoredResult,
    ) -> Result<Option<Value>, String> {
        self.check_not_quarantined(key, None, "evidence-fetch")?;
        let Some(text) = self.http_get_evidence_raw(key, None)? else {
            return Ok(None);
        };
        let evidence = match RemoteEvidence::parse(&text) {
            Ok(ev) => ev,
            Err(e) => {
                self.stats.evidence_rejected.fetch_add(1, Ordering::Relaxed);
                return Err(format!("malformed remote evidence {key}: {e}"));
            }
        };
        let matches_result = evidence.matches_result(key, expected);
        let verified_key_id = evidence
            .verify_signature(&self.config.trusted_keys)
            .map(str::to_owned);
        let authenticated = matches_result && verified_key_id.is_some();
        if authenticated {
            self.stats.evidence_verified.fetch_add(1, Ordering::Relaxed);
        } else {
            self.stats.evidence_rejected.fetch_add(1, Ordering::Relaxed);
        }
        Ok(Some(json!({
            "version": REMOTE_EVIDENCE_FORMAT,
            "key": evidence.key.to_hex(),
            "result_digest": evidence.result_digest.to_hex(),
            "trust": if authenticated { "authenticated" } else { "untrusted" },
            "matches_result": matches_result,
            "signature_present": evidence.signature.is_some(),
            "signature_valid": verified_key_id.is_some(),
            "key_id": evidence.signature.as_ref().map(|s| s.key_id.as_str()),
            "verified_key_id": verified_key_id,
            "replicates": evidence.replicates,
            "platform": evidence.platform,
            "grade": evidence.grade.as_str(),
            "tier": evidence.tier.as_str(),
            "warm_state": evidence.warm_state,
            "producer_id": evidence.producer_id,
            "execution_policy": evidence.execution_policy,
            "claimed_assurance": evidence.claimed_assurance.map(Assurance::as_str),
            "attested_at_unix_secs": evidence.attested_at_unix_secs,
        })))
    }

    fn fetch_all_action_blobs(
        &self,
        action: &Action,
        stored: &StoredResult,
        cas: &Cas,
    ) -> Result<bool, String> {
        let top_digests: Vec<Digest> = stored
            .outputs
            .values()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if !self.transfer_blobs(&top_digests, true, |d| self.fetch_blob(cas, d))? {
            return Ok(false);
        }

        let mut tree_children = BTreeSet::new();
        let mut manifests = BTreeSet::new();
        for (name, digest) in &stored.outputs {
            if action.output_kind(name) == ArtifactKind::Tree && manifests.insert(*digest) {
                let entries = anneal_snapshot::tree::decode_manifest(cas, digest)
                    .map_err(|e| format!("invalid remote tree manifest {digest}: {e}"))?;
                for entry in entries {
                    validate_tree_entry_path(&entry.path).map_err(|e| {
                        format!("invalid remote tree entry path in manifest {digest}: {e}")
                    })?;
                    if let TreeEntryKind::File { digest: child, .. } = entry.kind {
                        // Top-level outputs have already been transferred and
                        // verified, including any also exported in this tree.
                        if top_digests.binary_search(&child).is_err() {
                            tree_children.insert(child);
                        }
                    }
                }
            }
        }
        let child_digests: Vec<Digest> = tree_children.into_iter().collect();
        if !self.transfer_blobs(&child_digests, true, |d| self.fetch_blob(cas, d))? {
            return Ok(false);
        }
        Ok(true)
    }

    /// Evaluate inbound remote evidence under explicit trust boundaries.
    /// Returns `Ok(Some(evidence))` ONLY if the evidence exists, parses
    /// cleanly, strictly binds to `(key, stored)`, satisfies provenance
    /// requirements, and verifies in constant time against an explicitly
    /// configured trusted signing key.
    fn verify_authenticated_evidence(
        &self,
        key: &Digest,
        stored: &StoredResult,
        extra_actions: Option<&ActionCache>,
        require_enforced: bool,
    ) -> Result<Option<RemoteEvidence>, String> {
        let text = match self.http_get_evidence_raw(key, extra_actions) {
            Ok(Some(t)) => t,
            Ok(None) => {
                if self.config.require_signed_evidence {
                    self.stats.evidence_rejected.fetch_add(1, Ordering::Relaxed);
                }
                return Ok(None);
            }
            Err(e) => {
                // Quarantine 409 must always abort the fetch; other evidence
                // transport errors reject signed-evidence requirements cleanly.
                if self.is_key_quarantined(key) {
                    return Err(e);
                }
                self.stats.evidence_rejected.fetch_add(1, Ordering::Relaxed);
                return Ok(None);
            }
        };
        let Ok(evidence) = RemoteEvidence::parse(&text) else {
            self.stats.evidence_rejected.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        };
        if !evidence.matches_result(key, stored)
            || stored.provenance.is_none()
            || self
                .config
                .execution_policy
                .as_ref()
                .is_some_and(|policy| evidence.execution_policy.as_ref() != Some(policy))
            || evidence.result.exit_code != 0
            || evidence.result.test_exit_code.is_some_and(|c| c != 0)
            || evidence.warm_state
            || evidence.tier != CacheTier::Promotable
            || (require_enforced && evidence.grade < EnforcementGrade::Enforced)
        {
            self.stats.evidence_rejected.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }
        if evidence
            .verify_signature(&self.config.trusted_keys)
            .is_none()
        {
            self.stats.evidence_rejected.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }
        self.stats.evidence_verified.fetch_add(1, Ordering::Relaxed);
        Ok(Some(evidence))
    }

    /// Fetch a cached action result and every output blob (including child
    /// blobs of `ArtifactKind::Tree` outputs), verifying every blob's SHA-256
    /// (including already-present local copies, repairing corrupt local copies
    /// from the remote cache).
    ///
    /// Refuses to fetch keys known to be quarantined (either via
    /// [`with_local_actions`](Self::with_local_actions) or a prior remote
    /// `409 Conflict`).
    pub fn fetch_action(
        &self,
        key: &Digest,
        action: &Action,
        cas: &Cas,
        require_enforced: bool,
    ) -> Result<Option<StoredResult>, String> {
        self.fetch_action_inner(key, action, cas, None, require_enforced, |_| Ok(true))
    }

    /// Like [`fetch_action`](Self::fetch_action), also checking `actions` for
    /// local quarantine before issuing any network request and mirroring
    /// verified server-side `409 Conflict` quarantine records into `actions`.
    pub fn fetch_action_checked(
        &self,
        key: &Digest,
        action: &Action,
        cas: &Cas,
        actions: &ActionCache,
        require_enforced: bool,
    ) -> Result<Option<StoredResult>, String> {
        self.fetch_action_inner(key, action, cas, Some(actions), require_enforced, |_| {
            Ok(true)
        })
    }

    pub(crate) fn fetch_action_inner(
        &self,
        key: &Digest,
        action: &Action,
        cas: &Cas,
        extra_actions: Option<&ActionCache>,
        require_enforced: bool,
        admit: impl FnOnce(&StoredResult) -> io::Result<bool>,
    ) -> Result<Option<StoredResult>, String> {
        if action.is_local_extraction() {
            return Ok(None);
        }
        self.check_not_quarantined(key, extra_actions, "fetch")?;
        let bytes = match self.config.backend {
            RemoteCacheBackend::Http => {
                let Some(bytes) = self.http_get_action_entry(key, extra_actions)? else {
                    self.stats.action_misses.fetch_add(1, Ordering::Relaxed);
                    return Ok(None);
                };
                bytes
            }
            RemoteCacheBackend::GitHubActions => {
                let gha_key = self.gha_key("action", &key.to_hex());
                let Some(signed_url) = self.gha_get_download_url(&gha_key).inspect_err(|_| {
                    self.stats.errors.fetch_add(1, Ordering::Relaxed);
                })?
                else {
                    self.stats.action_misses.fetch_add(1, Ordering::Relaxed);
                    return Ok(None);
                };
                let mut resp = match self.agent.get(&signed_url).call() {
                    Ok(r) => r,
                    Err(ureq::Error::StatusCode(404)) => {
                        self.stats.action_misses.fetch_add(1, Ordering::Relaxed);
                        return Ok(None);
                    }
                    Err(e) => {
                        self.stats.errors.fetch_add(1, Ordering::Relaxed);
                        return Err(
                            self.redact_secrets(format!("GET GHA signed action {gha_key}: {e}"))
                        );
                    }
                };
                self.read_entry_body(&mut resp, || format!("action entry {key}"))?
            }
        };

        let text = String::from_utf8(bytes)
            .map_err(|e| format!("non-UTF-8 remote action entry {key}: {e}"))?;
        let stored =
            parse_entry(&text).map_err(|e| format!("malformed remote action entry {key}: {e}"))?;

        if !crate::executor::complete_result(action, &stored) {
            self.stats.action_misses.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }

        // Enforce provenance, enforcement-grade, hermeticity, and platform allowlist.
        if !self.remote_provenance_allowed(action, &stored, require_enforced) {
            self.stats.action_misses.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }

        // Evaluate optional authenticated cross-machine evidence ONLY when
        // explicitly configured (require_signed_evidence or trust_remote_validation).
        // Untrusted headers or unsigned records NEVER upgrade local validation.
        let need_evidence = self.config.require_signed_evidence
            || (self.config.trust_remote_validation && !self.config.trusted_keys.is_empty());
        let authenticated_evidence = if need_evidence {
            self.verify_authenticated_evidence(key, &stored, extra_actions, require_enforced)?
        } else {
            None
        };

        if self.config.require_signed_evidence && authenticated_evidence.is_none() {
            self.stats.action_misses.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }

        let importable_replicates = authenticated_evidence
            .as_ref()
            .filter(|ev| {
                self.config.trust_remote_validation
                    && ev.replicates >= MIN_REPLICATES
                    && ev.execution_policy.as_deref() != Some("hermit")
                    && action_eligible_for_validation(action)
                    && (extra_actions.is_some() || self.local_actions.is_some())
            })
            .map(|ev| ev.replicates);

        if let Some(replicates) = importable_replicates {
            // Verify every output blob (including trees) BEFORE importing
            // authenticated validation evidence into local ActionCache.
            if !self.fetch_all_action_blobs(action, &stored, cas)? {
                self.stats.action_misses.fetch_add(1, Ordering::Relaxed);
                return Ok(None);
            }
            for actions in [extra_actions, self.local_actions.as_ref()]
                .into_iter()
                .flatten()
            {
                if let Err(e) = actions.record_validation(key, &stored, replicates) {
                    if is_quarantine_error(&e) {
                        self.quarantined
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(*key);
                    }
                    self.stats.errors.fetch_add(1, Ordering::Relaxed);
                    return Err(format!(
                        "recording authenticated remote validation for key {key}: {e}"
                    ));
                }
            }
            self.stats
                .validations_imported
                .fetch_add(1, Ordering::Relaxed);
            if !admit(&stored).map_err(|e| e.to_string())? {
                self.stats.action_misses.fetch_add(1, Ordering::Relaxed);
                return Ok(None);
            }
        } else {
            if !admit(&stored).map_err(|e| e.to_string())? {
                self.stats.action_misses.fetch_add(1, Ordering::Relaxed);
                return Ok(None);
            }
            if !self.fetch_all_action_blobs(action, &stored, cas)? {
                self.stats.action_misses.fetch_add(1, Ordering::Relaxed);
                return Ok(None);
            }
        }

        self.stats.action_hits.fetch_add(1, Ordering::Relaxed);
        Ok(Some(stored))
    }

    fn remote_provenance_allowed(
        &self,
        action: &Action,
        stored: &StoredResult,
        require_enforced: bool,
    ) -> bool {
        let wants_hermetic = action.config().axes().exec_mode == ExecMode::Hermetic;
        match &stored.provenance {
            Some(p) => {
                if p.tier == CacheTier::None {
                    return false;
                }
                if wants_hermetic && p.warm_state {
                    return false;
                }
                if require_enforced
                    && (p.grade < EnforcementGrade::Enforced
                        || p.tier != CacheTier::Promotable
                        || p.warm_state)
                {
                    return false;
                }
                if !self.config.allowed_platforms.is_empty()
                    && !self
                        .config
                        .allowed_platforms
                        .iter()
                        .any(|allowed| allowed == &p.platform)
                {
                    return false;
                }
                true
            }
            None => {
                !require_enforced && !wants_hermetic && self.config.allowed_platforms.is_empty()
            }
        }
    }

    /// Upload a successful, `CacheTier::Promotable` action result to the remote
    /// cache. Blobs (including tree manifest children) are locally verified and
    /// uploaded before the action entry.
    ///
    /// Returns `Ok(true)` if uploaded, `Ok(false)` if skipped (read-only mode,
    /// non-zero exit, warm state, or non-promotable provenance tier), and
    /// `Err(...)` on corruption, transport error, or quarantine/conflict
    /// rejection.
    pub fn upload_action(
        &self,
        key: &Digest,
        action: &Action,
        result: &StoredResult,
        cas: &Cas,
    ) -> Result<bool, String> {
        self.upload_action_inner(key, action, result, cas, None)
    }

    /// Like [`upload_action`](Self::upload_action), also checking `actions`
    /// for local quarantine before uploading any blobs or action entry and
    /// mirroring verified server-side `409 Conflict` quarantine records into
    /// `actions`.
    pub fn upload_action_checked(
        &self,
        key: &Digest,
        action: &Action,
        result: &StoredResult,
        cas: &Cas,
        actions: &ActionCache,
    ) -> Result<bool, String> {
        self.upload_action_inner(key, action, result, cas, Some(actions))
    }

    fn upload_action_inner(
        &self,
        key: &Digest,
        action: &Action,
        result: &StoredResult,
        cas: &Cas,
        extra_actions: Option<&ActionCache>,
    ) -> Result<bool, String> {
        if action.is_local_extraction() || self.config.read_only || result.exit_code != 0 {
            return Ok(false);
        }
        let promotable = result
            .provenance
            .as_ref()
            .is_some_and(|p| p.tier == CacheTier::Promotable && !p.warm_state);
        if !promotable {
            return Ok(false);
        }
        self.check_not_quarantined(key, extra_actions, "upload")?;

        // Pointees first: verify tree manifests locally, upload all deduplicated
        // tree file blobs concurrently, then upload top-level output blobs / manifests.
        let mut tree_children = BTreeSet::new();
        let mut top_outputs = BTreeSet::new();
        let mut manifests = BTreeSet::new();
        for (name, digest) in &result.outputs {
            if action.output_kind(name) == ArtifactKind::Tree && manifests.insert(*digest) {
                // decode_manifest hashes the exact bytes it parses. The later
                // upload still verifies its own descriptor and outgoing stream.
                let entries = anneal_snapshot::tree::decode_manifest(cas, digest).map_err(|e| {
                    self.stats.errors.fetch_add(1, Ordering::Relaxed);
                    if anneal_cas::is_corruption(&e) {
                        self.stats
                            .corrupt_local_blobs
                            .fetch_add(1, Ordering::Relaxed);
                        format!("refusing to upload corrupt tree manifest: {e}")
                    } else {
                        format!("reading local tree manifest {digest}: {e}")
                    }
                })?;
                for entry in entries {
                    validate_tree_entry_path(&entry.path).map_err(|e| {
                        format!("invalid local tree entry path in manifest {digest}: {e}")
                    })?;
                    if let TreeEntryKind::File { digest: child, .. } = entry.kind {
                        tree_children.insert(child);
                    }
                }
            }
            top_outputs.insert(*digest);
        }
        let child_digests: Vec<Digest> = tree_children.into_iter().collect();
        self.transfer_blobs(&child_digests, false, |d| self.upload_blob(cas, d))?;
        // Preserve child-before-manifest order without a second HEAD or
        // local SHA-256 scan for a file also declared as a direct output.
        for child in &child_digests {
            top_outputs.remove(child);
        }
        let top_digests: Vec<Digest> = top_outputs.into_iter().collect();
        self.transfer_blobs(&top_digests, false, |d| self.upload_blob(cas, d))?;

        // Pointer last: publish the action entry.
        let body = serialize_entry(result);
        let uploaded = match self.config.backend {
            RemoteCacheBackend::Http => self.http_put_action_entry(key, &body, extra_actions)?,
            RemoteCacheBackend::GitHubActions => {
                let gha_key = self.gha_key("action", &key.to_hex());
                self.gha_upload_bytes(&gha_key, body.as_bytes())
                    .inspect_err(|_| {
                        self.stats.errors.fetch_add(1, Ordering::Relaxed);
                    })?
            }
        };
        if uploaded {
            self.stats.action_uploads.fetch_add(1, Ordering::Relaxed);

            // Publish cross-machine provenance/assurance evidence when the
            // action has verified local validation evidence, a signing key is
            // configured, or explicit evidence publication is enabled.
            let locally_validated = [extra_actions, self.local_actions.as_ref()]
                .into_iter()
                .flatten()
                .any(|actions| actions.is_validated(key, result).unwrap_or(false));
            if locally_validated
                || self.config.signing_key.is_some()
                || self.config.publish_evidence
            {
                let replicates = if locally_validated { MIN_REPLICATES } else { 0 };
                if let Ok(evidence) = RemoteEvidence::from_action_result(
                    key,
                    action,
                    result,
                    replicates,
                    self.config.producer_id.as_deref(),
                    self.config.execution_policy.as_deref(),
                    self.config.signing_key.as_ref(),
                ) {
                    let ev_body = evidence.serialize();
                    self.http_put_evidence_raw(key, &ev_body, extra_actions)?;
                }
            }
        }
        Ok(uploaded)
    }

    /// Fetch a generic [`StoredResult`] entry (used by the per-crate `rustc`
    /// compiler cache) and every blob referenced in `stored.outputs`, verifying
    /// every blob's SHA-256 (and repairing corrupt local copies from remote).
    pub(crate) fn fetch_stored_result(
        &self,
        key: &Digest,
        cas: &Cas,
        require_enforced: bool,
    ) -> Result<Option<StoredResult>, String> {
        self.check_not_quarantined(key, None, "fetch")?;
        let bytes = match self.config.backend {
            RemoteCacheBackend::Http => {
                let Some(bytes) = self.http_get_action_entry(key, None)? else {
                    return Ok(None);
                };
                bytes
            }
            RemoteCacheBackend::GitHubActions => {
                let gha_key = self.gha_key("action", &key.to_hex());
                let Some(signed_url) = self.gha_get_download_url(&gha_key).inspect_err(|_| {
                    self.stats.errors.fetch_add(1, Ordering::Relaxed);
                })?
                else {
                    return Ok(None);
                };
                let mut resp = match self.agent.get(&signed_url).call() {
                    Ok(r) => r,
                    Err(ureq::Error::StatusCode(404)) => return Ok(None),
                    Err(e) => {
                        self.stats.errors.fetch_add(1, Ordering::Relaxed);
                        return Err(
                            self.redact_secrets(format!("GET GHA signed entry {gha_key}: {e}"))
                        );
                    }
                };
                let bytes = resp
                    .body_mut()
                    .with_config()
                    .limit(MAX_ENTRY_BYTES)
                    .read_to_vec()
                    .map_err(|e| format!("reading remote entry {key}: {e}"))?;
                self.stats
                    .bytes_downloaded
                    .fetch_add(bytes.len() as u64, Ordering::Relaxed);
                bytes
            }
        };

        let text =
            String::from_utf8(bytes).map_err(|e| format!("non-UTF-8 remote entry {key}: {e}"))?;
        let stored =
            parse_entry(&text).map_err(|e| format!("malformed remote entry {key}: {e}"))?;
        if stored.exit_code != 0 {
            return Ok(None);
        }
        if let Some(p) = &stored.provenance {
            if p.tier == CacheTier::None {
                return Ok(None);
            }
            if !self.config.allowed_platforms.is_empty()
                && !self
                    .config
                    .allowed_platforms
                    .iter()
                    .any(|allowed| allowed == &p.platform)
            {
                return Ok(None);
            }
        } else if !self.config.allowed_platforms.is_empty() {
            return Ok(None);
        }
        if require_enforced {
            let enforced = stored.provenance.as_ref().is_some_and(|p| {
                p.grade >= EnforcementGrade::Enforced
                    && p.tier == CacheTier::Promotable
                    && !p.warm_state
            });
            if !enforced {
                return Ok(None);
            }
        }
        let digests: Vec<Digest> = stored
            .outputs
            .values()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if !self.transfer_blobs(&digests, true, |d| self.fetch_blob(cas, d))? {
            return Ok(None);
        }
        Ok(Some(stored))
    }

    /// Upload a generic `CacheTier::Promotable` [`StoredResult`] (verified
    /// blobs first, entry pointer last), used by the per-crate `rustc` compiler
    /// cache.
    pub(crate) fn upload_stored_result(
        &self,
        key: &Digest,
        result: &StoredResult,
        cas: &Cas,
    ) -> Result<bool, String> {
        if self.config.read_only || result.exit_code != 0 {
            return Ok(false);
        }
        let promotable = result
            .provenance
            .as_ref()
            .is_some_and(|p| p.tier == CacheTier::Promotable && !p.warm_state);
        if !promotable {
            return Ok(false);
        }
        self.check_not_quarantined(key, None, "upload")?;
        let digests: Vec<Digest> = result
            .outputs
            .values()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        self.transfer_blobs(&digests, false, |d| self.upload_blob(cas, d))?;

        let body = serialize_entry(result);
        match self.config.backend {
            RemoteCacheBackend::Http => self.http_put_action_entry(key, &body, None),
            RemoteCacheBackend::GitHubActions => {
                let gha_key = self.gha_key("action", &key.to_hex());
                self.gha_upload_bytes(&gha_key, body.as_bytes())
                    .inspect_err(|_| {
                        self.stats.errors.fetch_add(1, Ordering::Relaxed);
                    })
            }
        }
    }
}

fn action_eligible_for_validation(action: &Action) -> bool {
    matches!(action.execution_mode(), ExecutionMode::Sealed)
        && action.cache_policy() == CachePolicy::Deterministic
        && !action.is_test()
        && !action.is_local_extraction()
        && !action.allows_network()
        && action.oci_spec().is_none()
        && action.zip_extract_spec().is_none()
        && !action
            .states()
            .iter()
            .any(|s| matches!(s.access, StateAccess::Mutate | StateAccess::Produce))
}

fn validate_tree_entry_path(path: &Path) -> io::Result<()> {
    if path.as_os_str().is_empty() || path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid tree entry path `{}`", path.display()),
        ));
    }
    for comp in path.components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "non-normal component in tree entry path `{}`",
                    path.display()
                ),
            ));
        }
    }
    Ok(())
}

fn hmac_sha256(secret: &[u8], message: &[u8]) -> Digest {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret);
    let tag = ring::hmac::sign(&key, message);
    Digest::from_sha256_bytes(
        tag.as_ref()
            .try_into()
            .expect("HMAC-SHA256 yields a 32-byte tag"),
    )
}

fn is_canonical_hex(hex: &str) -> bool {
    hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_safe_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_TOKEN_LEN
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

fn is_safe_output_name(name: &str) -> bool {
    !name.is_empty() && !name.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn parse_claimed_assurance(val: &str) -> Result<Assurance, String> {
    match val {
        "declared" => Ok(Assurance::Declared),
        "validated" => Ok(Assurance::Validated),
        "controlled" => Ok(Assurance::Controlled),
        "pinned" => Ok(Assurance::Pinned),
        _ => Err(format!("invalid `claimed_assurance` value {val:?}")),
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

fn sanitize_url_for_log(url: &str) -> String {
    let no_frag = url.split('#').next().unwrap_or(url);
    let no_query = no_frag.split('?').next().unwrap_or(no_frag);
    if let Some((scheme, rest)) = no_query.split_once("://") {
        let authority_end = rest.find('/').unwrap_or(rest.len());
        let (authority, path) = rest.split_at(authority_end);
        if let Some((_, host)) = authority.rsplit_once('@') {
            return format!("{scheme}://[REDACTED]@{host}{path}");
        }
    }
    no_query.to_owned()
}

fn strip_query_secrets(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(idx) = rest.find('?') {
        out.push_str(&rest[..idx]);
        let after = &rest[idx + 1..];
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']'))
            .unwrap_or(after.len());
        if after[..end].contains('=') {
            out.push_str("?[REDACTED]");
        } else {
            out.push('?');
            out.push_str(&after[..end]);
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn percent_encode_b64(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '+' => out.push_str("%2B"),
            '/' => out.push_str("%2F"),
            '=' => out.push_str("%3D"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    use anneal_action::action_digest;
    use anneal_store::{is_quarantine_error, serialize_quarantine, Provenance, QuarantineRecord};

    use super::*;

    #[test]
    fn upload_checks_last_chunk_even_without_an_eof_read() {
        let input = b"abcd";
        let reader = |bytes| VerifyingReader::new(bytes, Digest::of(input), 4);
        let mut good = reader(&input[..]);
        assert_eq!(good.read(&mut []).unwrap(), 0);
        let mut bytes = [0; 4];
        good.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, input);
        assert_eq!(good.read(&mut bytes).unwrap(), 0);
        for changed in [&b"abce"[..], b"abc", b"abcde"] {
            let mut bad = reader(changed);
            bad.read_exact(&mut bytes[..2]).unwrap();
            assert_eq!(
                bad.read_exact(&mut bytes[2..]).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert!(bad.changed);
        }
    }

    struct ConflictServerState {
        blobs: Mutex<HashMap<String, Vec<u8>>>,
        evidence: Mutex<HashMap<String, Vec<u8>>>,
        actions: ActionCache,
        requests: AtomicUsize,
        spurious_409: AtomicBool,
        inject_untrusted_headers: AtomicBool,
    }

    struct TestConflictServer {
        base_url: String,
        state: Arc<ConflictServerState>,
        shutdown: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl TestConflictServer {
        fn start(dir: &std::path::Path) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            listener.set_nonblocking(true).unwrap();

            let state = Arc::new(ConflictServerState {
                blobs: Mutex::new(HashMap::new()),
                evidence: Mutex::new(HashMap::new()),
                actions: ActionCache::open(dir.join("actions")).unwrap(),
                requests: AtomicUsize::new(0),
                spurious_409: AtomicBool::new(false),
                inject_untrusted_headers: AtomicBool::new(false),
            });
            let shutdown = Arc::new(AtomicBool::new(false));
            let st = Arc::clone(&state);
            let sd = Arc::clone(&shutdown);

            let handle = thread::spawn(move || {
                while !sd.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            handle_test_http(&mut stream, &st);
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            TestConflictServer {
                base_url: format!("http://{addr}"),
                state,
                shutdown,
                handle: Some(handle),
            }
        }

        fn request_count(&self) -> usize {
            self.state.requests.load(Ordering::SeqCst)
        }
    }

    impl Drop for TestConflictServer {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::SeqCst);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn handle_test_http(stream: &mut std::net::TcpStream, state: &ConflictServerState) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut req_line = String::new();
        if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
            return;
        }
        state.requests.fetch_add(1, Ordering::SeqCst);
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let path = parts.next().unwrap_or("/");

        let mut content_length: usize = 0;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    content_length = v.trim().parse().unwrap_or(0);
                }
            }
        }
        let mut body = vec![0u8; content_length];
        if content_length > 0 && reader.read_exact(&mut body).is_err() {
            return;
        }

        let send =
            |stream: &mut std::net::TcpStream, status: &str, extra_hdr: &str, data: &[u8]| {
                let hdr = format!(
                "HTTP/1.1 {status}\r\n{extra_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n",
                data.len()
            );
                let _ = stream.write_all(hdr.as_bytes());
                let _ = stream.write_all(data);
                let _ = stream.flush();
            };

        if let Some(hex) = path.strip_prefix("/blobs/") {
            match method {
                "HEAD" => {
                    if let Some(data) = state.blobs.lock().unwrap().get(hex).cloned() {
                        if Digest::from_hex(hex).is_ok_and(|d| Digest::of(&data) == d) {
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nX-Anneal-Blob-Verified: sha256\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                data.len()
                            );
                            let _ = stream.write_all(hdr.as_bytes());
                            let _ = stream.flush();
                        } else {
                            send(
                                stream,
                                "404 Not Found",
                                "X-Anneal-Integrity: corrupt-purged\r\n",
                                b"",
                            );
                        }
                    } else {
                        send(stream, "404 Not Found", "", b"");
                    }
                }
                "GET" => {
                    if let Some(data) = state.blobs.lock().unwrap().get(hex).cloned() {
                        send(stream, "200 OK", "", &data);
                    } else {
                        send(stream, "404 Not Found", "", b"");
                    }
                }
                "PUT" => {
                    state.blobs.lock().unwrap().insert(hex.to_owned(), body);
                    send(stream, "200 OK", "", b"");
                }
                _ => send(stream, "405 Method Not Allowed", "", b""),
            }
            return;
        }

        if let Some(hex) = path.strip_prefix("/evidence/") {
            let Ok(key) = Digest::from_hex(hex) else {
                send(stream, "404 Not Found", "", b"");
                return;
            };
            if state.actions.is_quarantined(&key).unwrap() {
                let rec = state.actions.quarantine_record(&key).unwrap().unwrap();
                let text = serialize_quarantine(&rec);
                send(
                    stream,
                    "409 Conflict",
                    "X-Anneal-Quarantined: true\r\n",
                    text.as_bytes(),
                );
                return;
            }
            match method {
                "GET" => {
                    if let Some(data) = state.evidence.lock().unwrap().get(hex).cloned() {
                        let extra = if state.inject_untrusted_headers.load(Ordering::SeqCst) {
                            "X-Anneal-Validated: true\r\nX-Anneal-Assurance: validated\r\n"
                        } else {
                            ""
                        };
                        send(stream, "200 OK", extra, &data);
                    } else {
                        send(stream, "404 Not Found", "", b"");
                    }
                }
                "PUT" => {
                    state.evidence.lock().unwrap().insert(hex.to_owned(), body);
                    send(stream, "200 OK", "", b"");
                }
                _ => send(stream, "405 Method Not Allowed", "", b""),
            }
            return;
        }

        if let Some(hex) = path.strip_prefix("/actions/") {
            let Ok(key) = Digest::from_hex(hex) else {
                send(stream, "404 Not Found", "", b"");
                return;
            };
            if state.spurious_409.load(Ordering::SeqCst) {
                send(stream, "409 Conflict", "", b"proxy conflict");
                return;
            }
            match method {
                "GET" => {
                    if state.actions.is_quarantined(&key).unwrap() {
                        let rec = state.actions.quarantine_record(&key).unwrap().unwrap();
                        let text = serialize_quarantine(&rec);
                        send(
                            stream,
                            "409 Conflict",
                            "X-Anneal-Quarantined: true\r\n",
                            text.as_bytes(),
                        );
                    } else if let Some(stored) = state.actions.lookup(&key).unwrap() {
                        let text = serialize_entry(&stored);
                        let extra = if state.inject_untrusted_headers.load(Ordering::SeqCst) {
                            "X-Anneal-Validated: true\r\nX-Anneal-Assurance: validated\r\nX-Anneal-Trusted: true\r\n"
                        } else {
                            ""
                        };
                        send(stream, "200 OK", extra, text.as_bytes());
                    } else {
                        send(stream, "404 Not Found", "", b"");
                    }
                }
                "PUT" => {
                    let text = String::from_utf8(body).unwrap();
                    let stored = parse_entry(&text).unwrap();
                    match state.actions.insert(&key, &stored) {
                        Ok(()) => send(stream, "200 OK", "", b""),
                        Err(e) if is_quarantine_error(&e) => {
                            let rec = state.actions.quarantine_record(&key).unwrap().unwrap();
                            let body = serialize_quarantine(&rec);
                            send(
                                stream,
                                "409 Conflict",
                                "X-Anneal-Quarantined: true\r\n",
                                body.as_bytes(),
                            );
                        }
                        Err(_) => send(stream, "500 Internal Server Error", "", b""),
                    }
                }
                _ => send(stream, "405 Method Not Allowed", "", b""),
            }
            return;
        }

        send(stream, "404 Not Found", "", b"");
    }

    fn promotable_result(output_name: &str, digest: Digest) -> StoredResult {
        StoredResult {
            exit_code: 0,
            test_exit_code: None,
            outputs: BTreeMap::from([(output_name.to_owned(), digest)]),
            provenance: Some(Provenance {
                platform: "linux-x86_64".to_owned(),
                grade: EnforcementGrade::Enforced,
                tier: CacheTier::Promotable,
                warm_state: false,
            }),
        }
    }

    #[test]
    fn hmac_sha256_matches_rfc_4231_test_vectors() {
        // RFC 4231 Test Case 2: key = "Jefe", data = "what do ya want for nothing?"
        let mac2 = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            mac2.to_hex(),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // RFC 4231 Test Case 6: key > block size (131 bytes of 0xaa)
        let long_key = [0xaau8; 131];
        let mac6 = hmac_sha256(
            &long_key,
            b"Test Using Larger Than Block-Size Key - Hash Key First",
        );
        assert_eq!(
            mac6.to_hex(),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn config_debug_and_url_redaction_never_leak_secrets() {
        let mut cfg = RemoteCacheConfig::new(
            "https://user:superpass@cache.example.com/v1?sig=sas_secret_123",
        )
        .with_signing_key("ci-key-1", "signing-secret-xyz")
        .with_trusted_key("ci-key-2", "trusted-secret-abc")
        .with_producer_id("https://leak?token=evil");
        cfg.bearer_token = Some("bearer-secret-999".to_owned());

        let dbg = format!("{cfg:?}");
        assert!(
            !dbg.contains("superpass"),
            "leaked password in Debug: {dbg}"
        );
        assert!(
            !dbg.contains("sas_secret_123"),
            "leaked query in Debug: {dbg}"
        );
        assert!(
            !dbg.contains("bearer-secret-999"),
            "leaked bearer in Debug: {dbg}"
        );
        assert!(
            !dbg.contains("signing-secret-xyz"),
            "leaked signing key in Debug: {dbg}"
        );
        assert!(
            !dbg.contains("trusted-secret-abc"),
            "leaked trusted key in Debug: {dbg}"
        );
        assert!(
            dbg.contains("ci-key-1"),
            "key_id should remain observable: {dbg}"
        );
        assert!(
            dbg.contains("ci-key-2"),
            "trusted key_id should remain observable: {dbg}"
        );
        assert_eq!(
            cfg.producer_id(),
            None,
            "unsafe URL producer_id must be rejected"
        );
    }

    #[test]
    fn remote_evidence_roundtrip_mac_verification_and_tamper_detection() {
        let action = Action::builder("compile", ["./tool"])
            .output("out", "out.txt")
            .build();
        let key = action_digest(&action);
        let stored = promotable_result("out", Digest::of(b"artifact"));
        let sk = AttestationKey {
            key_id: "ci-prod-1".to_owned(),
            secret: b"very-secret-attestation-key".to_vec(),
        };
        let ev = RemoteEvidence::from_action_result(
            &key,
            &action,
            &stored,
            3,
            Some("ci-runner-42"),
            Some("normalized"),
            Some(&sk),
        )
        .unwrap();
        let wire = ev.serialize();
        assert!(!wire.contains("very-secret-attestation-key"));

        let parsed = RemoteEvidence::parse(&wire).unwrap();
        assert_eq!(parsed, ev);
        assert!(parsed.matches_result(&key, &stored));

        let trusted = BTreeMap::from([("ci-prod-1".to_owned(), sk.secret.clone())]);
        assert_eq!(parsed.verify_signature(&trusted), Some("ci-prod-1"));

        // Tampering with replicates invalidates the HMAC even though result_digest stays intact.
        let tampered_rep = wire.replace("replicates 3", "replicates 9");
        let parsed_tampered = RemoteEvidence::parse(&tampered_rep).unwrap();
        assert_eq!(parsed_tampered.verify_signature(&trusted), None);

        // Tampering with key_id invalidates the HMAC (key_id is MAC-bound).
        let tampered_kid = wire.replace("sig_key_id ci-prod-1", "sig_key_id ci-prod-2");
        let trusted2 = BTreeMap::from([("ci-prod-2".to_owned(), sk.secret.clone())]);
        let parsed_kid = RemoteEvidence::parse(&tampered_kid).unwrap();
        assert_eq!(parsed_kid.verify_signature(&trusted2), None);

        // Tampering with output digest fails result_digest check on parse.
        let bad_out = wire.replace(
            &Digest::of(b"artifact").to_hex(),
            &Digest::of(b"evil").to_hex(),
        );
        assert!(RemoteEvidence::parse(&bad_out).is_err());
    }

    #[test]
    #[cfg_attr(
        all(target_os = "macos", not(feature = "loopback-tests")),
        ignore = "Seatbelt denies TCP listeners. Native CI runs this test."
    )]
    fn untrusted_headers_and_unsigned_evidence_never_upgrade_local_validation() {
        let tmp = tempfile::tempdir().unwrap();
        let server = TestConflictServer::start(tmp.path().join("server").as_path());
        server
            .state
            .inject_untrusted_headers
            .store(true, Ordering::SeqCst);

        let producer_cas = Cas::open(tmp.path().join("p-cas")).unwrap();
        let producer_actions = ActionCache::open(tmp.path().join("p-actions")).unwrap();
        let action = Action::builder("gen", ["./tool"])
            .output("out", "out.txt")
            .build();
        let key = action_digest(&action);
        let d = producer_cas.put(b"good-bytes").unwrap();
        let r = promotable_result("out", d);

        // Producer has local validation and uploads unsigned evidence.
        producer_actions.record_validation(&key, &r, 3).unwrap();
        let producer = RemoteCache::new(RemoteCacheConfig::new(&server.base_url))
            .with_local_actions(producer_actions);
        assert!(producer
            .upload_action(&key, &action, &r, &producer_cas)
            .unwrap());
        assert_eq!(producer.stats().evidence_uploads, 1);

        // Consumer enables trust_remote_validation + trusted_key, but remote evidence is UNSIGNED
        // and server injects spoofed X-Anneal-Validated/X-Anneal-Assurance headers!
        let consumer_cas = Cas::open(tmp.path().join("c-cas")).unwrap();
        let consumer_actions = ActionCache::open(tmp.path().join("c-actions")).unwrap();
        let consumer = RemoteCache::new(
            RemoteCacheConfig::new(&server.base_url)
                .with_trusted_key("ci-key", "shared-secret")
                .with_trust_remote_validation(true),
        )
        .with_local_actions(consumer_actions.clone());

        let fetched = consumer
            .fetch_action(&key, &action, &consumer_cas, true)
            .unwrap()
            .unwrap();
        assert_eq!(fetched.outputs["out"], d);
        assert!(
            !consumer_actions.is_validated(&key, &fetched).unwrap(),
            "unsigned evidence and untrusted HTTP headers must NEVER upgrade local validation"
        );
        assert_eq!(consumer.stats().validations_imported, 0);
        assert!(consumer.stats().evidence_rejected >= 1);

        // Inspecting evidence explicitly marks it untrusted.
        let report = consumer
            .fetch_evidence_json(&key, &fetched)
            .unwrap()
            .unwrap();
        assert_eq!(report["trust"], "untrusted");
        assert_eq!(report["signature_present"], false);
        assert_eq!(report["signature_valid"], false);
    }

    #[test]
    #[cfg_attr(
        all(target_os = "macos", not(feature = "loopback-tests")),
        ignore = "Seatbelt denies TCP listeners. Native CI runs this test."
    )]
    fn locally_quarantined_key_blocks_remote_upload_and_fetch_with_zero_requests() {
        let tmp = tempfile::tempdir().unwrap();
        let server = TestConflictServer::start(tmp.path().join("server").as_path());
        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let local_actions = ActionCache::open(tmp.path().join("local-actions")).unwrap();

        let action = Action::builder("build", ["./tool"])
            .output("out", "out.txt")
            .build();
        let key = action_digest(&action);

        let d1 = cas.put(b"one").unwrap();
        let d2 = cas.put(b"two").unwrap();
        let r1 = promotable_result("out", d1);
        let r2 = promotable_result("out", d2);

        // Trigger local quarantine on `key`.
        local_actions.insert(&key, &r1).unwrap();
        assert!(is_quarantine_error(
            &local_actions.insert(&key, &r2).unwrap_err()
        ));
        assert!(local_actions.is_quarantined(&key).unwrap());

        let client = RemoteCache::new(RemoteCacheConfig::new(&server.base_url))
            .with_local_actions(local_actions.clone());
        assert!(client.is_key_quarantined(&key));

        let err_up = client.upload_action(&key, &action, &r1, &cas).unwrap_err();
        assert!(err_up.contains(&key.to_hex()), "got: {err_up}");
        let err_fetch = client.fetch_action(&key, &action, &cas, false).unwrap_err();
        assert!(err_fetch.contains(&key.to_hex()), "got: {err_fetch}");
        let err_ev_up = client.upload_evidence(&key, &action, &r1, 2).unwrap_err();
        assert!(err_ev_up.contains(&key.to_hex()), "got: {err_ev_up}");
        let err_ev_fetch = client.fetch_evidence_json(&key, &r1).unwrap_err();
        assert!(err_ev_fetch.contains(&key.to_hex()), "got: {err_ev_fetch}");

        // Compiler-cache generic helpers must also refuse locally quarantined keys.
        let err_up_stored = client.upload_stored_result(&key, &r1, &cas).unwrap_err();
        assert!(
            err_up_stored.contains(&key.to_hex()),
            "got: {err_up_stored}"
        );
        let err_fetch_stored = client.fetch_stored_result(&key, &cas, false).unwrap_err();
        assert!(
            err_fetch_stored.contains(&key.to_hex()),
            "got: {err_fetch_stored}"
        );

        // Checked methods on an unbound client must also refuse with zero requests.
        let unbound = RemoteCache::new(RemoteCacheConfig::new(&server.base_url));
        assert!(unbound
            .upload_action_checked(&key, &action, &r1, &cas, &local_actions)
            .is_err());
        assert!(unbound
            .fetch_action_checked(&key, &action, &cas, &local_actions, false)
            .is_err());

        assert_eq!(
            server.request_count(),
            0,
            "locally quarantined key must never issue remote HTTP requests"
        );
    }

    #[test]
    #[cfg_attr(
        all(target_os = "macos", not(feature = "loopback-tests")),
        ignore = "Seatbelt denies TCP listeners. Native CI runs this test."
    )]
    fn server_409_conflict_quarantines_and_mirrors_locally_without_further_traffic() {
        let tmp = tempfile::tempdir().unwrap();
        let server = TestConflictServer::start(tmp.path().join("server").as_path());
        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let action = Action::builder("compile", ["./tool"])
            .output("out", "out.txt")
            .build();
        let key = action_digest(&action);

        let d1 = cas.put(b"artifact-v1").unwrap();
        let d2 = cas.put(b"artifact-v2").unwrap();
        let r1 = promotable_result("out", d1);
        let r2 = promotable_result("out", d2);

        // Producer 1 publishes v1 cleanly.
        let p1 = RemoteCache::new(RemoteCacheConfig::new(&server.base_url));
        assert!(p1.upload_action(&key, &action, &r1, &cas).unwrap());

        // Producer 2 uploads conflicting v2 -> server returns 409 + QuarantineRecord, mirrored locally.
        let p2_actions = ActionCache::open(tmp.path().join("p2-actions")).unwrap();
        let p2 = RemoteCache::new(RemoteCacheConfig::new(&server.base_url))
            .with_local_actions(p2_actions.clone());
        let err = p2.upload_action(&key, &action, &r2, &cas).unwrap_err();
        assert!(err.contains(&key.to_hex()), "got: {err}");
        assert!(p2_actions.is_quarantined(&key).unwrap());
        let mirrored = p2_actions.quarantine_record(&key).unwrap().unwrap();
        assert_eq!(mirrored.existing.outputs["out"], d1);
        assert_eq!(mirrored.conflicting.outputs["out"], d2);

        // Consumer 3 (fresh local store) tries to fetch -> gets 409, downloads 0 blobs, mirrors locally.
        let c3_cas = Cas::open(tmp.path().join("c3-cas")).unwrap();
        let c3_actions = ActionCache::open(tmp.path().join("c3-actions")).unwrap();
        let c3 = RemoteCache::new(RemoteCacheConfig::new(&server.base_url))
            .with_local_actions(c3_actions.clone());
        let fetch_err = c3.fetch_action(&key, &action, &c3_cas, false).unwrap_err();
        assert!(fetch_err.contains(&key.to_hex()), "got: {fetch_err}");
        assert!(!c3_cas.has(&d1) && !c3_cas.has(&d2));
        assert!(c3_actions.is_quarantined(&key).unwrap());

        // Subsequent fetch/upload from Consumer 3 makes ZERO additional requests.
        let before = server.request_count();
        assert!(c3.fetch_action(&key, &action, &c3_cas, false).is_err());
        assert!(c3.upload_action(&key, &action, &r1, &cas).is_err());
        assert_eq!(server.request_count(), before);
    }

    #[test]
    #[cfg_attr(
        all(target_os = "macos", not(feature = "loopback-tests")),
        ignore = "Seatbelt denies TCP listeners. Native CI runs this test."
    )]
    fn unverified_409_blocks_session_without_poisoning_local_disk_quarantine() {
        let tmp = tempfile::tempdir().unwrap();
        let server = TestConflictServer::start(tmp.path().join("server").as_path());
        server.state.spurious_409.store(true, Ordering::SeqCst);

        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let local_actions = ActionCache::open(tmp.path().join("local-actions")).unwrap();
        let action = Action::builder("check", ["./tool"])
            .output("out", "out.txt")
            .build();
        let key = action_digest(&action);

        let client = RemoteCache::new(RemoteCacheConfig::new(&server.base_url))
            .with_local_actions(local_actions.clone());
        let err = client.fetch_action(&key, &action, &cas, false).unwrap_err();
        assert!(err.contains("409"), "got: {err}");
        assert!(client.is_key_quarantined(&key));
        assert!(
            !local_actions.is_quarantined(&key).unwrap(),
            "spurious 409 without verified QuarantineRecord must not persist to local disk"
        );
        // Valid record verification check:
        let _ = QuarantineRecord {
            key,
            detected_at_unix_secs: 0,
            reason: String::new(),
            existing: promotable_result("out", Digest::of(b"a")),
            conflicting: promotable_result("out", Digest::of(b"b")),
        };
    }
}
