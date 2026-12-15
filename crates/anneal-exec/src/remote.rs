//! Content-addressed remote cache client (`docs/proposals/remote-cache.md`).
//!
//! Supports two backends behind one trust-enforcing client:
//! - [`RemoteCacheBackend::Http`]: Anneal's content-addressed HTTP cache server
//!   (`anneal cache serve`, `GET/PUT/HEAD /blobs/<hex>`, `/actions/<hex>`).
//! - [`RemoteCacheBackend::GitHubActions`]: GitHub Actions Cache v2 Twirp API
//!   (`ACTIONS_RESULTS_URL` + `ACTIONS_RUNTIME_TOKEN` + Azure Block Blob signed URLs).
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
use std::io::{self, Read};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anneal_action::{Action, ArtifactKind};
use anneal_cas::Cas;
use anneal_core::Digest;
use anneal_snapshot::tree::TreeEntryKind;
use anneal_store::{parse_entry, serialize_entry, CacheTier, EnforcementGrade, StoredResult};
use serde_json::{json, Value};

/// Default per-request timeout so an unreachable cache fails open quickly.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Hard ceiling on a single downloaded blob (matches `fetch.rs`).
const MAX_BLOB_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Hard ceiling on an action cache entry text document.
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
    /// Content-addressed HTTP (`GET/PUT/HEAD /blobs/<hex>`, `/actions/<hex>`).
    #[default]
    Http,
    /// GitHub Actions Cache v2 Twirp API (`ACTIONS_RESULTS_URL` + `ACTIONS_RUNTIME_TOKEN`).
    GitHubActions,
}

/// Configuration for the remote cache client.
#[derive(Debug, Clone)]
pub struct RemoteCacheConfig {
    /// Wire protocol backend (`Http` or `GitHubActions`).
    pub backend: RemoteCacheBackend,
    /// Base URL of the cache server (e.g. `https://cache.example.com` or
    /// GitHub Actions `ACTIONS_RESULTS_URL`).
    pub base_url: String,
    /// Optional namespace prefix (e.g. repository or tenant slug).
    pub namespace: Option<String>,
    /// Optional bearer token sent via `Authorization: Bearer <token>` (for GHA,
    /// this is `ACTIONS_RUNTIME_TOKEN`).
    pub bearer_token: Option<String>,
    /// Download-only mode: never issue write/upload requests.
    pub read_only: bool,
    /// Per-request HTTP timeout.
    pub timeout: Duration,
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
        }
    }

    pub fn github_actions(
        results_url: impl Into<String>,
        runtime_token: impl Into<String>,
    ) -> Self {
        RemoteCacheConfig {
            backend: RemoteCacheBackend::GitHubActions,
            base_url: results_url.into(),
            namespace: None,
            bearer_token: Some(runtime_token.into()),
            read_only: false,
            timeout: DEFAULT_TIMEOUT,
        }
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
}

/// Snapshot of per-run remote cache transfer & hit telemetry.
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

/// Content-addressed remote cache client (HTTP or GitHub Actions Cache v2).
#[derive(Clone)]
pub struct RemoteCache {
    config: RemoteCacheConfig,
    agent: ureq::Agent,
    stats: Arc<RemoteCacheStatsInner>,
    gha_version: String,
}

impl RemoteCache {
    pub fn new(config: RemoteCacheConfig) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(config.timeout))
            .build()
            .into();
        RemoteCache {
            config,
            agent,
            stats: Arc::new(RemoteCacheStatsInner::default()),
            gha_version: Digest::of(b"anneal-gha-cache-v1").to_hex(),
        }
    }

    pub fn config(&self) -> &RemoteCacheConfig {
        &self.config
    }

    /// Per-run remote cache transfer & hit/miss telemetry.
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
        let mut resp = req
            .send(&payload[..])
            .map_err(|e| format!("POST {url}: {e}"))?;
        let bytes = resp
            .body_mut()
            .with_config()
            .limit(MAX_ENTRY_BYTES)
            .read_to_vec()
            .map_err(|e| format!("reading GHA {method} response: {e}"))?;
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

    fn gha_upload_bytes(&self, key: &str, data: &[u8]) -> Result<bool, String> {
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

        if data.len() <= GHA_SINGLE_PUT_LIMIT {
            self.agent
                .put(upload_url)
                .header("x-ms-blob-type", "BlockBlob")
                .header("Content-Type", "application/octet-stream")
                .header("Content-Length", &data.len().to_string())
                .send(data)
                .map_err(|e| format!("GHA blob PUT {key}: {e}"))?;
        } else {
            // Large blob (>64 MiB): Azure Block Blob staged blocks + commit.
            let sep = if upload_url.contains('?') { '&' } else { '?' };
            let mut block_ids = Vec::new();
            for (idx, chunk) in data.chunks(GHA_BLOCK_SIZE).enumerate() {
                let raw_id = format!("anneal{idx:06}");
                let b64 = base64_encode(raw_id.as_bytes());
                let block_url = format!(
                    "{upload_url}{sep}comp=block&blockid={}",
                    percent_encode_b64(&b64)
                );
                self.agent
                    .put(&block_url)
                    .header("Content-Type", "application/octet-stream")
                    .header("Content-Length", &chunk.len().to_string())
                    .send(chunk)
                    .map_err(|e| format!("GHA blob PUT block {idx} for {key}: {e}"))?;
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
                .map_err(|e| format!("GHA blob blocklist commit for {key}: {e}"))?;
        }

        let finalize = self.gha_twirp_post(
            "FinalizeCacheEntryUpload",
            &json!({
                "key": key,
                "size_bytes": data.len().to_string(),
                "version": self.gha_version,
            }),
        )?;
        if !finalize.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            return Err(format!("GHA FinalizeCacheEntryUpload rejected key {key}"));
        }
        self.stats
            .bytes_uploaded
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        Ok(true)
    }

    // --- Public CAS / action operations ----------------------------------------

    /// Fetch a single CAS blob from the remote cache and admit it to `cas`
    /// **only after verifying its SHA-256 digest**.
    ///
    /// Returns `Ok(true)` if the blob is now present locally (either already
    /// cached or freshly downloaded & verified), `Ok(false)` on miss, and
    /// `Err(...)` on transport/status failure or digest mismatch.
    pub fn fetch_blob(&self, cas: &Cas, expected: &Digest) -> Result<bool, String> {
        if cas.has(expected) {
            return Ok(true);
        }
        let resp = match self.config.backend {
            RemoteCacheBackend::Http => {
                let url = self.blob_url(expected);
                let mut req = self.agent.get(&url);
                if let Some(tok) = &self.config.bearer_token {
                    req = req.header("Authorization", &format!("Bearer {tok}"));
                }
                match req.call() {
                    Ok(r) => r,
                    Err(ureq::Error::StatusCode(404)) => return Ok(false),
                    Err(e) => {
                        self.stats.errors.fetch_add(1, Ordering::Relaxed);
                        return Err(format!("GET {url}: {e}"));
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
                        return Err(format!("GET GHA signed blob {key}: {e}"));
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
                format!("admitting remote blob {expected}: {e}")
            })?;
        self.stats.blob_downloads.fetch_add(1, Ordering::Relaxed);
        Ok(true)
    }

    /// Upload a single CAS blob to the remote cache (skipped in `read_only`
    /// mode or if the remote reports the blob is already present).
    pub fn upload_blob(&self, cas: &Cas, digest: &Digest) -> Result<bool, String> {
        if self.config.read_only {
            return Ok(false);
        }
        match self.config.backend {
            RemoteCacheBackend::Http => {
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
                    .map_err(|e| {
                        self.stats.errors.fetch_add(1, Ordering::Relaxed);
                        format!("PUT {url}: {e}")
                    })?;
                self.stats.blob_uploads.fetch_add(1, Ordering::Relaxed);
                self.stats.bytes_uploaded.fetch_add(len, Ordering::Relaxed);
                Ok(true)
            }
            RemoteCacheBackend::GitHubActions => {
                let bytes = cas
                    .get(digest)
                    .map_err(|e| format!("reading local CAS blob {digest}: {e}"))?
                    .ok_or_else(|| format!("local CAS blob {digest} missing during upload"))?;
                let key = self.gha_key("blob", &digest.to_hex());
                let uploaded = self.gha_upload_bytes(&key, &bytes).inspect_err(|_| {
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
        if action.is_local_extraction() {
            return Ok(None);
        }
        let mut resp = match self.config.backend {
            RemoteCacheBackend::Http => {
                let url = self.action_url(key);
                let mut req = self.agent.get(&url);
                if let Some(tok) = &self.config.bearer_token {
                    req = req.header("Authorization", &format!("Bearer {tok}"));
                }
                match req.call() {
                    Ok(r) => r,
                    Err(ureq::Error::StatusCode(404)) => {
                        self.stats.action_misses.fetch_add(1, Ordering::Relaxed);
                        return Ok(None);
                    }
                    Err(e) => {
                        self.stats.errors.fetch_add(1, Ordering::Relaxed);
                        return Err(format!("GET {url}: {e}"));
                    }
                }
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
                match self.agent.get(&signed_url).call() {
                    Ok(r) => r,
                    Err(ureq::Error::StatusCode(404)) => {
                        self.stats.action_misses.fetch_add(1, Ordering::Relaxed);
                        return Ok(None);
                    }
                    Err(e) => {
                        self.stats.errors.fetch_add(1, Ordering::Relaxed);
                        return Err(format!("GET GHA signed action {gha_key}: {e}"));
                    }
                }
            }
        };

        let bytes = resp
            .body_mut()
            .with_config()
            .limit(MAX_ENTRY_BYTES)
            .read_to_vec()
            .map_err(|e| {
                self.stats.errors.fetch_add(1, Ordering::Relaxed);
                format!("reading action entry {key}: {e}")
            })?;
        self.stats
            .bytes_downloaded
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);

        let text = String::from_utf8(bytes)
            .map_err(|e| format!("non-UTF-8 remote action entry {key}: {e}"))?;
        let stored =
            parse_entry(&text).map_err(|e| format!("malformed remote action entry {key}: {e}"))?;

        if stored.exit_code != 0 {
            self.stats.action_misses.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }

        if require_enforced {
            let enforced = stored
                .provenance
                .as_ref()
                .is_some_and(|p| p.grade >= EnforcementGrade::Enforced);
            if !enforced {
                self.stats.action_misses.fetch_add(1, Ordering::Relaxed);
                return Ok(None);
            }
        }

        // Every declared output of `action` must be present in the remote entry.
        for name in action.outputs().keys() {
            if !stored.outputs.contains_key(name) {
                self.stats.action_misses.fetch_add(1, Ordering::Relaxed);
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
            self.stats.action_misses.fetch_add(1, Ordering::Relaxed);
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
            self.stats.action_misses.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }

        self.stats.action_hits.fetch_add(1, Ordering::Relaxed);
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
        if action.is_local_extraction() || self.config.read_only || result.exit_code != 0 {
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
        let body = serialize_entry(result);
        let uploaded = match self.config.backend {
            RemoteCacheBackend::Http => {
                let url = self.action_url(key);
                let mut put = self
                    .agent
                    .put(&url)
                    .header("Content-Type", "text/plain; charset=utf-8");
                if let Some(tok) = &self.config.bearer_token {
                    put = put.header("Authorization", &format!("Bearer {tok}"));
                }
                put.send(body.as_bytes()).map_err(|e| {
                    self.stats.errors.fetch_add(1, Ordering::Relaxed);
                    format!("PUT {url}: {e}")
                })?;
                self.stats
                    .bytes_uploaded
                    .fetch_add(body.len() as u64, Ordering::Relaxed);
                true
            }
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
        }
        Ok(uploaded)
    }

    /// Fetch a generic [`StoredResult`] entry (used by the per-crate `rustc`
    /// compiler cache) and every blob referenced in `stored.outputs`, verifying
    /// every blob's SHA-256 before admitting it to `cas`.
    pub(crate) fn fetch_stored_result(
        &self,
        key: &Digest,
        cas: &Cas,
        require_enforced: bool,
    ) -> Result<Option<StoredResult>, String> {
        let mut resp = match self.config.backend {
            RemoteCacheBackend::Http => {
                let url = self.action_url(key);
                let mut req = self.agent.get(&url);
                if let Some(tok) = &self.config.bearer_token {
                    req = req.header("Authorization", &format!("Bearer {tok}"));
                }
                match req.call() {
                    Ok(r) => r,
                    Err(ureq::Error::StatusCode(404)) => return Ok(None),
                    Err(e) => {
                        self.stats.errors.fetch_add(1, Ordering::Relaxed);
                        return Err(format!("GET {url}: {e}"));
                    }
                }
            }
            RemoteCacheBackend::GitHubActions => {
                let gha_key = self.gha_key("action", &key.to_hex());
                let Some(signed_url) = self.gha_get_download_url(&gha_key).inspect_err(|_| {
                    self.stats.errors.fetch_add(1, Ordering::Relaxed);
                })?
                else {
                    return Ok(None);
                };
                match self.agent.get(&signed_url).call() {
                    Ok(r) => r,
                    Err(ureq::Error::StatusCode(404)) => return Ok(None),
                    Err(e) => {
                        self.stats.errors.fetch_add(1, Ordering::Relaxed);
                        return Err(format!("GET GHA signed entry {gha_key}: {e}"));
                    }
                }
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

        let text =
            String::from_utf8(bytes).map_err(|e| format!("non-UTF-8 remote entry {key}: {e}"))?;
        let stored =
            parse_entry(&text).map_err(|e| format!("malformed remote entry {key}: {e}"))?;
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

    /// Upload a generic `CacheTier::Promotable` [`StoredResult`] (blobs first,
    /// entry pointer last), used by the per-crate `rustc` compiler cache.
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
            .is_some_and(|p| p.tier == CacheTier::Promotable);
        if !promotable {
            return Ok(false);
        }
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
            RemoteCacheBackend::Http => {
                let url = self.action_url(key);
                let mut put = self
                    .agent
                    .put(&url)
                    .header("Content-Type", "text/plain; charset=utf-8");
                if let Some(tok) = &self.config.bearer_token {
                    put = put.header("Authorization", &format!("Bearer {tok}"));
                }
                put.send(body.as_bytes()).map_err(|e| {
                    self.stats.errors.fetch_add(1, Ordering::Relaxed);
                    format!("PUT {url}: {e}")
                })?;
                self.stats
                    .bytes_uploaded
                    .fetch_add(body.len() as u64, Ordering::Relaxed);
                Ok(true)
            }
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
