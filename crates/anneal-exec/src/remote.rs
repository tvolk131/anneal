//! Content-addressed HTTP remote cache client (`docs/proposals/remote-cache.md`).
//!
//! Transports strictly the `store/` side (CAS blobs + action cache entries) —
//! never machine-local state (`local/`, warm trees, digest memos).
//!
//! ## Trust & Safety Invariants
//!
//! 1. **Upload admission gate:** Only entries whose recorded provenance has
//!    `CacheTier::Promotable` (and `exit_code == 0`) are ever uploaded. `Local`
//!    entries (state-mutating actions, weakly-enforced macOS builds, networked
//!    non-FOD actions) and `None` entries never leave the machine.
//! 2. **Crash-safe upload order:** Output blobs (including all file blobs
//!    referenced by `ArtifactKind::Tree` manifests, then the tree manifest blob
//!    itself) are uploaded **before** the action entry that points to them.
//! 3. **Verify-before-admit on download:** Every downloaded blob is SHA-256
//!    hashed against its requested digest **before** calling `Cas::put`. A
//!    lying or corrupt remote server can never poison the local CAS.
//! 4. **Enforcement floor on download:** When `require_enforced` is enabled,
//!    remote action entries whose provenance grade is below
//!    [`EnforcementGrade::Enforced`] (or absent) are rejected.
//! 5. **Fail-open resilience:** Transport errors, timeouts, 5xx responses, and
//!    corrupt payloads never break a build; callers log a warning and fall back
//!    to local execution.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anneal_action::{Action, ArtifactKind};
use anneal_cas::Cas;
use anneal_core::Digest;
use anneal_snapshot::tree::TreeEntryKind;
use anneal_store::{parse_entry, serialize_entry, CacheTier, EnforcementGrade, StoredResult};

/// Default per-request timeout so an unreachable cache fails open quickly.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Hard ceiling on a single downloaded blob (matches `fetch.rs`).
const MAX_BLOB_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Hard ceiling on an action cache entry text document.
const MAX_ENTRY_BYTES: u64 = 1024 * 1024;

/// Maximum concurrent blob transfers for multi-file `ArtifactKind::Tree` outputs.
const BLOB_CONCURRENCY: usize = 8;

/// Configuration for the HTTP remote cache client.
#[derive(Debug, Clone)]
pub struct RemoteCacheConfig {
    /// Base URL of the cache server (e.g. `https://cache.example.com`).
    pub base_url: String,
    /// Optional namespace prefix (e.g. repository or tenant slug).
    pub namespace: Option<String>,
    /// Optional bearer token sent via `Authorization: Bearer <token>`.
    pub bearer_token: Option<String>,
    /// Download-only mode: never issue `PUT` requests.
    pub read_only: bool,
    /// Per-request HTTP timeout.
    pub timeout: Duration,
}

impl RemoteCacheConfig {
    pub fn new(base_url: impl Into<String>) -> Self {
        RemoteCacheConfig {
            base_url: base_url.into(),
            namespace: None,
            bearer_token: None,
            read_only: false,
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

/// Content-addressed HTTP remote cache client.
#[derive(Clone)]
pub struct RemoteCache {
    config: RemoteCacheConfig,
    agent: ureq::Agent,
}

impl RemoteCache {
    pub fn new(config: RemoteCacheConfig) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(config.timeout))
            .build()
            .into();
        RemoteCache { config, agent }
    }

    pub fn config(&self) -> &RemoteCacheConfig {
        &self.config
    }

    fn endpoint(&self, kind: &str, hex: &str) -> String {
        let base = self.config.base_url.trim_end_matches('/');
        match self
            .config
            .namespace
            .as_deref()
            .map(|ns| ns.trim_matches('/'))
            .filter(|ns| !ns.is_empty())
        {
            Some(ns) => format!("{base}/{ns}/{kind}/{hex}"),
            None => format!("{base}/{kind}/{hex}"),
        }
    }

    fn blob_url(&self, digest: &Digest) -> String {
        self.endpoint("blobs", &digest.to_hex())
    }

    fn action_url(&self, key: &Digest) -> String {
        self.endpoint("actions", &key.to_hex())
    }

    /// Fetch a single CAS blob from the remote cache and admit it to `cas`
    /// **only after verifying its SHA-256 digest**.
    ///
    /// Returns `Ok(true)` if the blob is now present locally (either already
    /// cached or freshly downloaded & verified), `Ok(false)` on 404 miss, and
    /// `Err(...)` on transport/status failure or digest mismatch.
    pub fn fetch_blob(&self, cas: &Cas, expected: &Digest) -> Result<bool, String> {
        if cas.has(expected) {
            return Ok(true);
        }
        let url = self.blob_url(expected);
        let mut req = self.agent.get(&url);
        if let Some(tok) = &self.config.bearer_token {
            req = req.header("Authorization", &format!("Bearer {tok}"));
        }
        let resp = match req.call() {
            Ok(r) => r,
            Err(ureq::Error::StatusCode(404)) => return Ok(false),
            Err(e) => return Err(format!("GET {url}: {e}")),
        };
        let reader = resp.into_body().into_reader();
        cas.put_verified_reader(expected, reader, MAX_BLOB_BYTES)
            .map_err(|e| format!("admitting remote blob {expected}: {e}"))?;
        Ok(true)
    }

    /// Upload a single CAS blob to the remote cache (skipped in `read_only`
    /// mode or if `HEAD` reports the blob is already present).
    pub fn upload_blob(&self, cas: &Cas, digest: &Digest) -> Result<bool, String> {
        if self.config.read_only {
            return Ok(false);
        }
        let url = self.blob_url(digest);
        let mut head = self.agent.head(&url);
        if let Some(tok) = &self.config.bearer_token {
            head = head.header("Authorization", &format!("Bearer {tok}"));
        }
        if head.call().is_ok() {
            return Ok(false);
        }
        let file = cas
            .open_blob(digest)
            .map_err(|e| format!("opening local CAS blob {digest}: {e}"))?
            .ok_or_else(|| format!("local CAS blob {digest} missing during upload"))?;
        let len = file
            .metadata()
            .map_err(|e| format!("stat local CAS blob {digest}: {e}"))?
            .len();

        let mut put = self
            .agent
            .put(&url)
            .header("Content-Type", "application/octet-stream")
            .header("Content-Length", &len.to_string());
        if let Some(tok) = &self.config.bearer_token {
            put = put.header("Authorization", &format!("Bearer {tok}"));
        }
        put.send(ureq::SendBody::from_owned_reader(file))
            .map_err(|e| format!("PUT {url}: {e}"))?;
        Ok(true)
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

    /// Fetch a cached action result and every output blob (including child
    /// blobs of `ArtifactKind::Tree` outputs), verifying every blob's SHA-256
    /// before admitting it into `cas`.
    pub fn fetch_action(
        &self,
        key: &Digest,
        action: &Action,
        cas: &Cas,
        require_enforced: bool,
    ) -> Result<Option<StoredResult>, String> {
        let url = self.action_url(key);
        let mut req = self.agent.get(&url);
        if let Some(tok) = &self.config.bearer_token {
            req = req.header("Authorization", &format!("Bearer {tok}"));
        }
        let mut resp = match req.call() {
            Ok(r) => r,
            Err(ureq::Error::StatusCode(404)) => return Ok(None),
            Err(e) => return Err(format!("GET {url}: {e}")),
        };
        let bytes = resp
            .body_mut()
            .with_config()
            .limit(MAX_ENTRY_BYTES)
            .read_to_vec()
            .map_err(|e| format!("reading action entry {key}: {e}"))?;
        let text = String::from_utf8(bytes)
            .map_err(|e| format!("non-UTF-8 remote action entry {key}: {e}"))?;
        let stored =
            parse_entry(&text).map_err(|e| format!("malformed remote action entry {key}: {e}"))?;

        if stored.exit_code != 0 {
            return Ok(None);
        }

        if require_enforced {
            let enforced = stored
                .provenance
                .as_ref()
                .is_some_and(|p| p.grade >= EnforcementGrade::Enforced);
            if !enforced {
                return Ok(None);
            }
        }

        // Every declared output of `action` must be present in the remote entry.
        for name in action.outputs().keys() {
            if !stored.outputs.contains_key(name) {
                return Ok(None);
            }
        }

        // Pull and SHA-256 verify top-level output blobs (manifests + files),
        // then fetch deduplicated tree child blobs concurrently.
        let top_digests: Vec<Digest> = stored
            .outputs
            .values()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if !self.transfer_blobs(&top_digests, true, |d| self.fetch_blob(cas, d))? {
            return Ok(None);
        }

        let mut tree_children = BTreeSet::new();
        for (name, digest) in &stored.outputs {
            if action.output_kind(name) == ArtifactKind::Tree {
                let entries = anneal_snapshot::tree::decode_manifest(cas, digest)
                    .map_err(|e| format!("invalid remote tree manifest {digest}: {e}"))?;
                for entry in entries {
                    if let TreeEntryKind::File { digest: child, .. } = entry.kind {
                        tree_children.insert(child);
                    }
                }
            }
        }
        let child_digests: Vec<Digest> = tree_children.into_iter().collect();
        if !self.transfer_blobs(&child_digests, true, |d| self.fetch_blob(cas, d))? {
            return Ok(None);
        }

        Ok(Some(stored))
    }

    /// Upload a successful, `CacheTier::Promotable` action result to the remote
    /// cache. Blobs (including tree manifest children) are uploaded before the
    /// action entry.
    ///
    /// Returns `Ok(true)` if uploaded, `Ok(false)` if skipped (read-only mode,
    /// non-zero exit, or non-promotable provenance tier).
    pub fn upload_action(
        &self,
        key: &Digest,
        action: &Action,
        result: &StoredResult,
        cas: &Cas,
    ) -> Result<bool, String> {
        if self.config.read_only || result.exit_code != 0 {
            return Ok(false);
        }
        let promotable = result
            .provenance
            .as_ref()
            .is_some_and(|p| p.tier == CacheTier::Promotable);
        if !promotable {
            return Ok(false);
        }

        // Pointees first: upload all deduplicated tree file blobs concurrently,
        // then upload top-level output blobs / manifests.
        let mut tree_children = BTreeSet::new();
        let mut top_outputs = BTreeSet::new();
        for (name, digest) in &result.outputs {
            if action.output_kind(name) == ArtifactKind::Tree {
                let entries = anneal_snapshot::tree::decode_manifest(cas, digest)
                    .map_err(|e| format!("reading local tree manifest {digest}: {e}"))?;
                for entry in entries {
                    if let TreeEntryKind::File { digest: child, .. } = entry.kind {
                        tree_children.insert(child);
                    }
                }
            }
            top_outputs.insert(*digest);
        }
        let child_digests: Vec<Digest> = tree_children.into_iter().collect();
        self.transfer_blobs(&child_digests, false, |d| self.upload_blob(cas, d))?;
        let top_digests: Vec<Digest> = top_outputs.into_iter().collect();
        self.transfer_blobs(&top_digests, false, |d| self.upload_blob(cas, d))?;

        // Pointer last: publish the action entry.
        let url = self.action_url(key);
        let body = serialize_entry(result);
        let mut put = self
            .agent
            .put(&url)
            .header("Content-Type", "text/plain; charset=utf-8");
        if let Some(tok) = &self.config.bearer_token {
            put = put.header("Authorization", &format!("Bearer {tok}"));
        }
        put.send(body.as_bytes())
            .map_err(|e| format!("PUT {url}: {e}"))?;
        Ok(true)
    }
}
