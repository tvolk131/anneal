//! Parent-side Unix-socket RPC server for `anneal-rustc-wrapper` (`RUSTC_WRAPPER`).
//!
//! Serves per-crate `rustc` compiler cache lookups and stores directly against
//! Anneal's content-addressed [`Store`] (CAS + `ActionCache`, so `anneal cache gc`
//! automatically retains every cached `.rlib`/`.rmeta`/`.so`/`.d` blob) and
//! optional [`RemoteCache`] (HTTP or GitHub Actions Cache v2).
//!
//! Zero large `.rlib` bytes cross the Unix socket: the wrapper sends tiny JSON
//! metadata messages, and this parent server copies blobs directly between the
//! CAS and the sandbox's `--out-dir` on the host filesystem after strict path
//! containment checks.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anneal_action::{Action, ExecutionMode};
use anneal_cas::LinkKind;
use anneal_core::{Digest, DigestHasher};
use anneal_store::{
    CacheTier, EnforcementGrade, ProducerClaim, Provenance, Store, StoredResult, Verify,
    WorkspaceGuard,
};
use serde_json::{json, Value};

use crate::remote::RemoteCache;
use crate::sandbox;
use crate::test_artifacts::Artifacts;
use crate::trust;

const PLACEHOLDER_CWD: &str = "__ANNEAL_CWD__";
const PLACEHOLDER_OUT_DIR: &str = "__ANNEAL_OUT_DIR__";
const LRU_TOUCH_INTERVAL: Duration = Duration::from_secs(86_400);

static SOCKET_NONCE: AtomicU64 = AtomicU64::new(0);

/// Per-run statistics for the `anneal-rustc-wrapper` compiler cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RustcCacheStats {
    pub hits: u64,
    /// Subset of hits for declared vendor macro consumers during selected tests.
    pub vendor_test_hits: u64,
    pub remote_hits: u64,
    /// Cache lookups satisfied by a peer after an initial local miss.
    pub peer_reuses: u64,
    pub misses: u64,
    pub stores: u64,
    pub skipped: u64,
    pub cow_clones: u64,
    /// Logical bytes copied on compiler hits when CoW is unavailable.
    pub copied_bytes: u64,
    /// Logical bytes restored from verified private files on compiler hits.
    pub reused_bytes: u64,
    /// Logical bytes served from the shared read-only compiler view.
    pub shared_bytes: u64,
    /// Byte-identical macro consumer outputs replaced after compilation.
    pub shared_artifacts: u64,
}

#[derive(Default)]
pub(crate) struct RustcCacheStatsInner {
    pub hits: AtomicU64,
    pub vendor_test_hits: AtomicU64,
    pub remote_hits: AtomicU64,
    pub peer_reuses: AtomicU64,
    pub misses: AtomicU64,
    pub stores: AtomicU64,
    pub skipped: AtomicU64,
    pub cow_clones: AtomicU64,
    pub copied_bytes: AtomicU64,
    pub reused_bytes: AtomicU64,
    pub shared_bytes: AtomicU64,
    pub shared_artifacts: AtomicU64,
}

impl RustcCacheStatsInner {
    pub fn snapshot(&self) -> RustcCacheStats {
        RustcCacheStats {
            hits: self.hits.load(Ordering::Relaxed),
            vendor_test_hits: self.vendor_test_hits.load(Ordering::Relaxed),
            remote_hits: self.remote_hits.load(Ordering::Relaxed),
            peer_reuses: self.peer_reuses.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            stores: self.stores.load(Ordering::Relaxed),
            skipped: self.skipped.load(Ordering::Relaxed),
            cow_clones: self.cow_clones.load(Ordering::Relaxed),
            copied_bytes: self.copied_bytes.load(Ordering::Relaxed),
            reused_bytes: self.reused_bytes.load(Ordering::Relaxed),
            shared_bytes: self.shared_bytes.load(Ordering::Relaxed),
            shared_artifacts: self.shared_artifacts.load(Ordering::Relaxed),
        }
    }
}

/// Sandbox wiring for one active `RUSTC_WRAPPER` session.
#[derive(Debug, Clone)]
pub(crate) struct RustcCacheMount {
    /// Host path to the `anneal-rustc-wrapper` binary.
    pub wrapper_host_path: PathBuf,
    /// Path the wrapper sees inside the sandbox (`RUSTC_WRAPPER`).
    pub wrapper_guest_path: PathBuf,
    pub socket: Option<SocketPaths>,
    /// Guest sandbox workspace root (`ANNEAL_RUSTC_SANDBOX_ROOT`).
    pub sandbox_root_guest: PathBuf,
    /// Pinned Rust toolchain identity (`ANNEAL_RUSTC_IDENTITY`).
    pub rustc_identity: String,
    pub macro_context: String,
    pub vendor_macro_context: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct SocketPaths {
    pub allow_cache: bool,
    pub host: PathBuf,
    pub guest: PathBuf,
}

type Candidates = Arc<Mutex<BTreeSet<PathBuf>>>;

/// Accept only hashed library names under Cargo's standard target layouts.
/// Never resolve a guest-supplied path against the host filesystem here.
fn library_relative(guest: &str, cwd: &Path) -> Option<PathBuf> {
    let relative = Path::new(guest).strip_prefix(cwd).ok()?;
    let (name, ext) = relative.file_name()?.to_str()?.rsplit_once('.')?;
    let (krate, hash) = name.strip_prefix("lib")?.rsplit_once('-')?;
    if !matches!(ext, "rlib" | "rmeta")
        || krate.is_empty()
        || !krate.chars().all(|c| c.is_alphanumeric() || c == '_')
        || hash.len() != 16
        || !hash.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let parent = relative.parent()?.to_str()?;
    let parts: Vec<_> = parent.split('/').collect();
    match parts.as_slice() {
        ["target", "debug" | "release", "deps"] => {}
        ["target", "debug" | "release", "build", package, unit, "out"]
            if *unit == hash
                && !package.is_empty()
                && package
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-')) => {}
        _ => return None,
    }
    Some(relative.to_owned())
}

fn share_outputs(cas: &anneal_cas::Cas, cwd: &Path, paths: &BTreeSet<PathBuf>) -> u64 {
    if paths.is_empty() || !cas.supports_sharing(cwd) {
        return 0;
    }
    paths
        .iter()
        .filter(|path| {
            let file = cwd.join(path);
            let Some(parent) = file.parent() else {
                return false;
            };
            // The command has exited and the warm owner lock is still held.
            // Reject symlinks at every level, including the artifact itself.
            fs::canonicalize(parent).is_ok_and(|p| p == parent)
                && cas.dedup_artifact(&file).unwrap_or(false)
        })
        .count() as u64
}

/// Active per-action `RUSTC_WRAPPER` Unix socket server. Shuts down and unlinks
/// the socket automatically when dropped.
pub(crate) struct RustcCacheSession {
    mount: RustcCacheMount,
    host_cwd: PathBuf,
    candidates: Option<Candidates>,
    permit_failed: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl RustcCacheSession {
    pub fn permit_failed(&self) -> bool {
        self.permit_failed.load(Ordering::Acquire)
    }

    pub fn share_outputs(&self, cas: &anneal_cas::Cas, stats: &RustcCacheStatsInner) {
        let Some(candidates) = &self.candidates else {
            return;
        };
        if let Ok(paths) = candidates.lock() {
            if fs::canonicalize(&self.host_cwd).is_ok_and(|cwd| cwd == self.host_cwd) {
                stats.shared_artifacts.fetch_add(
                    share_outputs(cas, &self.host_cwd, &paths),
                    Ordering::Relaxed,
                );
            }
        }
    }

    pub fn mount(&self) -> &RustcCacheMount {
        &self.mount
    }
}

impl Drop for RustcCacheSession {
    fn drop(&mut self) {
        let Some(socket) = &self.mount.socket else {
            return;
        };
        self.shutdown.store(true, Ordering::SeqCst);
        // Poke listener to unblock `accept()` immediately.
        let _ = UnixStream::connect(&socket.host);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let _ = fs::remove_file(&socket.host);
    }
}

/// Whether `action` is eligible for `anneal-rustc-wrapper` compiler caching.
pub fn is_eligible(action: &Action) -> bool {
    matches!(action.execution_mode(), ExecutionMode::Sealed)
        && action.fetch_url().is_none()
        && action.oci_spec().is_none()
        && action.zip_extract_spec().is_none()
        && action.toolchains().contains_key("rust")
        && (action.env().get("CARGO_INCREMENTAL").map(String::as_str) == Some("0")
            || crate::test_compile::selected(action))
}

/// Locate the `anneal-rustc-wrapper` binary on disk.
///
/// Checks `ANNEAL_RUSTC_WRAPPER`, sibling of `current_exe()`, and parent-of-sibling
/// (`target/debug/deps/<test>` → `target/debug/anneal-rustc-wrapper`).
pub fn resolve_wrapper_binary() -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let executable = |p: &Path| {
        fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if let Ok(explicit) = std::env::var("ANNEAL_RUSTC_WRAPPER") {
        let p = PathBuf::from(explicit.trim());
        if executable(&p) {
            return Some(fs::canonicalize(&p).unwrap_or(p));
        }
    }
    let exe = std::env::current_exe().ok()?;
    let mut cur = exe.parent();
    // Walk up to 5 ancestor directories to handle installed bin dirs, classic
    // `target/<profile>/deps/<test>`, and Cargo's new `target/<profile>/build/<pkg>/<hash>/out/<test>`.
    for _ in 0..5 {
        let Some(dir) = cur else { break };
        let candidate = dir.join("anneal-rustc-wrapper");
        if executable(&candidate) {
            return Some(fs::canonicalize(&candidate).unwrap_or(candidate));
        }
        cur = dir.parent();
    }
    None
}

fn macro_context(action: &Action, guest_cwd: &Path, include: impl Fn(&Path) -> bool) -> String {
    let mut context = DigestHasher::new();
    if crate::test_compile::selected(action) {
        // Both Cargo invocations and all case filters share the same compiler
        // inputs. Keep full macro invalidation on each source edit.
        context.update(anneal_action::tool_input_digest(action, |_| true).as_bytes());
    } else if action.has_interleaved_mutation()
        && action.env().contains_key("ANNEAL_CARGO_BUILD_EPOCH")
    {
        context.update(b"anneal-cargo-inputs-v1\0");
        context.update(crate::executor::warm_dir_key(action).as_bytes());
        context.update(anneal_action::tool_input_digest(action, include).as_bytes());
    } else {
        context.update(anneal_action::action_digest(action).as_bytes());
    }
    context.update(guest_cwd.as_os_str().as_encoded_bytes());
    context.finalize().to_hex()
}

pub(crate) struct MacroInputs(BTreeSet<PathBuf>);

impl MacroInputs {
    pub(crate) fn from_action(action: &Action) -> Option<Self> {
        serde_json::from_str(
            action
                .env()
                .get("ANNEAL_VENDOR_MACRO_INPUTS")
                .or_else(|| action.env().get("ANNEAL_PROC_MACRO_INPUTS"))?,
        )
        .ok()
        .map(Self)
    }

    pub(crate) fn covers(&self, path: &Path) -> bool {
        self.0.contains(path)
            || path.starts_with("vendor")
            || path.starts_with(".cargo")
            || matches!(
                path.file_name().and_then(|name| name.to_str()),
                Some("Cargo.toml" | "Cargo.lock" | "build.rs" | "BUILD" | "BUILD.anneal")
            )
    }
}

fn workspace_macro_context(action: &Action, guest_cwd: &Path) -> String {
    if action.env().contains_key("ANNEAL_PROC_MACRO_INPUTS") {
        if let Some(inputs) = MacroInputs::from_action(action) {
            return macro_context(action, guest_cwd, |path| inputs.covers(path));
        }
    }
    macro_context(action, guest_cwd, |_| true)
}

fn vendor_macro_context(action: &Action, guest_cwd: &Path) -> Option<String> {
    // A single context applies to all consumers unless only vendors
    // opted in. Absence of a valid declaration keeps full tracking.
    action.env().get("ANNEAL_VENDOR_MACRO_INPUTS")?;
    let inputs = MacroInputs::from_action(action)?;
    if crate::test_compile::selected(action) && action.env().contains_key("ANNEAL_TEST_VENDOR_LIBS")
    {
        // A declaration only narrows the vendor consumer. Keep all
        // non-Rust inputs, even undeclared fixtures, in this local key.
        let digest = anneal_action::tool_input_digest(action, |path| {
            inputs.covers(path) || path.extension().is_none_or(|ext| ext != "rs")
        });
        let mut hash = DigestHasher::new();
        hash.update(b"anneal-test-vendor-libs-v1\0");
        hash.update(digest.as_bytes());
        hash.update(guest_cwd.as_os_str().as_encoded_bytes());
        return Some(hash.finalize().to_hex());
    }
    Some(macro_context(action, guest_cwd, |path| inputs.covers(path)))
}

pub(crate) fn wrapper_guest_path(host: &Path) -> PathBuf {
    if cfg!(target_os = "linux") {
        PathBuf::from("/tmp/.anneal-rustc-wrapper")
    } else {
        host.to_owned()
    }
}

/// Start a per-action Unix-socket compiler cache server if `action` is eligible
/// and `anneal-rustc-wrapper` is available.
#[allow(clippy::too_many_arguments)]
pub(crate) fn start_session(
    action: &Action,
    wrapper_host_path: PathBuf,
    host_cwd: &Path,
    guest_cwd: &Path,
    allow_cache: bool,
    machine_jobs: Option<std::num::NonZeroUsize>,
    store: Store,
    guard: WorkspaceGuard,
    remote: Option<RemoteCache>,
    require_enforced: bool,
    artifacts: Option<Artifacts>,
    stats: Arc<RustcCacheStatsInner>,
) -> Option<RustcCacheSession> {
    let rust_tc = action.toolchains().get("rust")?;
    let mut session = RustcCacheSession {
        host_cwd: host_cwd.to_owned(),
        mount: RustcCacheMount {
            wrapper_guest_path: wrapper_guest_path(&wrapper_host_path),
            wrapper_host_path,
            socket: None,
            sandbox_root_guest: guest_cwd.to_path_buf(),
            rustc_identity: rust_tc.identity().to_owned(),
            macro_context: workspace_macro_context(action, guest_cwd),
            vendor_macro_context: vendor_macro_context(action, guest_cwd),
        },
        permit_failed: Default::default(),
        shutdown: Arc::new(AtomicBool::new(false)),
        handle: None,
        candidates: None,
    };
    let allow_cache =
        allow_cache && std::env::var("ANNEAL_RUSTC_CACHE").ok().as_deref() != Some("0");
    let host_probed = action.toolchains().values().any(|t| t.is_host_probed());

    // Keep socket path short (< 40 bytes) to respect macOS's 104-byte `sun_path` limit.
    let nonce = SOCKET_NONCE.fetch_add(1, Ordering::Relaxed);
    let socket_host_path = PathBuf::from(format!("/tmp/an-rc-{}-{nonce}.sock", std::process::id()));
    let _ = fs::remove_file(&socket_host_path);
    let Ok(listener) = UnixListener::bind(&socket_host_path) else {
        return Some(session);
    };
    session.mount.socket = Some(SocketPaths {
        allow_cache,
        guest: if cfg!(target_os = "linux") {
            PathBuf::from("/tmp/.anneal-rustc.sock")
        } else {
            socket_host_path.clone()
        },
        host: socket_host_path,
    });

    let grade = sandbox::sealed_enforcement_grade();
    let tier = if !host_probed && grade == EnforcementGrade::Enforced {
        CacheTier::Promotable
    } else {
        CacheTier::Local
    };
    let entry_provenance = Provenance {
        platform: trust::host_platform(),
        grade,
        tier,
        warm_state: false,
    };

    if action.has_interleaved_mutation()
        && action
            .state_owner()
            .is_some_and(|state| state.paths.iter().any(|p| p == Path::new("target")))
        && std::env::var("ANNEAL_DEDUP_MACRO_OUTPUTS").as_deref() == Ok("1")
    {
        session.candidates = Some(Default::default());
    }
    let ctx = Arc::new(ServerCtx {
        allow_cache,
        machine_jobs,
        permit_failed: Arc::clone(&session.permit_failed),
        shutdown: Arc::clone(&session.shutdown),
        candidates: session.candidates.clone(),
        host_cwd: host_cwd.to_path_buf(),
        guest_cwd: guest_cwd.to_path_buf(),
        store,
        guard,
        remote,
        require_enforced,
        entry_provenance,
        artifacts,
        stats,
    });
    let sd = Arc::clone(&session.shutdown);
    let handle = thread::spawn(move || {
        for stream in listener.incoming() {
            if sd.load(Ordering::SeqCst) {
                break;
            }
            let Ok(stream) = stream else { continue };
            let c = Arc::clone(&ctx);
            thread::spawn(move || {
                let _ = handle_connection(stream, &c);
            });
        }
    });

    session.handle = Some(handle);
    Some(session)
}

struct ServerCtx {
    allow_cache: bool,
    machine_jobs: Option<std::num::NonZeroUsize>,
    permit_failed: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    candidates: Option<Candidates>,
    host_cwd: PathBuf,
    guest_cwd: PathBuf,
    store: Store,
    guard: WorkspaceGuard,
    remote: Option<RemoteCache>,
    require_enforced: bool,
    entry_provenance: Provenance,
    artifacts: Option<Artifacts>,
    stats: Arc<RustcCacheStatsInner>,
}

fn manifest_cache_key(k1: &str) -> Digest {
    Digest::of(format!("anneal-rustc-manifest-v1:{k1}").as_bytes())
}

fn entry_cache_key(k2: &str) -> Digest {
    Digest::of(format!("anneal-rustc-entry-v1:{k2}").as_bytes())
}

fn handle_connection(mut stream: UnixStream, ctx: &ServerCtx) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    let req: Value = match serde_json::from_str(&line) {
        Ok(v) => v,
        Err(_) => return Ok(()),
    };
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    if op == "compile" {
        // The wrapper keeps the socket open only while rustc is executing.
        // A disconnect, kill or session shutdown releases the slot.
        let stopped = || crate::is_cancelled() || ctx.shutdown.load(Ordering::Acquire);
        let slot = crate::budget::Pool::Rustc
            .acquire(&ctx.guard, ctx.machine_jobs, stopped)
            .inspect_err(|_| ctx.permit_failed.store(true, Ordering::Release))?;
        stream.write_all(b"{\"ok\":true}\n")?;
        if slot.is_none() {
            return Ok(());
        }
        stream.set_read_timeout(Some(Duration::from_millis(250)))?;
        while !stopped() {
            match reader.read(&mut [0]) {
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                _ => break,
            }
        }
        return Ok(());
    }
    // A cold verification session can grant permits, never access the cache.
    if !ctx.allow_cache {
        return Ok(());
    }
    let debug = std::env::var("ANNEAL_RUSTC_CACHE_DEBUG").ok().as_deref() == Some("1");
    let mut claim = None;
    let resp = match op {
        "skipped" => {
            ctx.stats.skipped.fetch_add(1, Ordering::Relaxed);
            if let (Some(queue), Some(files)) = (&ctx.candidates, req["artifacts"].as_array()) {
                if let Ok(mut paths) = queue.lock() {
                    for file in files.iter().take(2) {
                        if let Some(path) = file
                            .as_str()
                            .and_then(|s| library_relative(s, &ctx.guest_cwd))
                        {
                            paths.insert(path);
                        }
                    }
                }
            }
            json!({ "ok": true })
        }
        "manifest" => handle_manifest(&req, ctx, &mut claim),
        "fetch" => handle_fetch(&req, ctx, &mut claim),
        "store" => handle_store(&req, ctx),
        _ => json!({ "ok": false }),
    };
    if debug {
        eprintln!("[rustc-cache] op={op} req={req} resp={resp}");
    }
    let mut bytes = serde_json::to_vec(&resp).unwrap_or_else(|_| b"{\"ok\":false}".to_vec());
    bytes.push(b'\n');
    stream.write_all(&bytes)?;
    stream.flush()?;
    // On a miss, the wrapper keeps this connection open until its separate
    // Store RPC completes. EOF covers errors, early exits and SIGKILL alike.
    // A hit never holds a claim while Cargo or rustc is running.
    if claim.is_some() && resp["ok"] == false {
        stream.set_read_timeout(Some(Duration::from_secs(120)))?;
        let _ = reader.read(&mut [0]);
    }
    Ok(())
}

/// Fast path is lock-free. Only a miss competes to produce this key. Always
/// recheck under the claim, including when a peer finished just before we
/// tried to lock. A timeout or filesystem error permits redundant work.
fn lookup_or_claim<T>(
    ctx: &ServerCtx,
    key: &Digest,
    local_only: bool,
    claim: &mut Option<ProducerClaim>,
    decode: impl Fn(&StoredResult) -> Option<T>,
) -> Option<(StoredResult, T, bool)> {
    let local = || {
        ctx.store
            .actions()
            .lookup_verified(
                key,
                ctx.store.cas(),
                if local_only {
                    Verify::Hash
                } else {
                    Verify::Stats
                },
            )
            .ok()
            .flatten()
            .filter(|s| provenance_ok(s, ctx.require_enforced))
            .and_then(|s| decode(&s).map(|metadata| (s, metadata)))
    };
    if let Some((stored, metadata)) = local() {
        return Some((stored, metadata, false));
    }
    *claim = ctx.guard.claim_producer(key, Duration::from_secs(10)).ok();
    if let Some((stored, metadata)) = local() {
        // Let other waiters restore in parallel with this one.
        *claim = None;
        ctx.stats.peer_reuses.fetch_add(1, Ordering::Relaxed);
        return Some((stored, metadata, false));
    }
    if local_only {
        return None;
    }
    let stored = ctx
        .remote
        .as_ref()?
        .fetch_stored_result(key, ctx.store.cas(), ctx.require_enforced)
        .ok()??;
    let metadata = decode(&stored)?;
    let _ = ctx.guard.actions().insert(key, &stored);
    *claim = None;
    Some((stored, metadata, true))
}

fn handle_manifest(req: &Value, ctx: &ServerCtx, claim: &mut Option<ProducerClaim>) -> Value {
    let Some(k1) = req.get("k1").and_then(Value::as_str) else {
        return json!({ "ok": false });
    };
    let key = manifest_cache_key(k1);
    if let Some((_, paths, _)) =
        lookup_or_claim(ctx, &key, k1.starts_with("vendor-test:"), claim, |stored| {
            decode_manifest_paths(&ctx.store, stored)
        })
    {
        ctx.store.actions().touch_if_older(&key, LRU_TOUCH_INTERVAL);
        return json!({ "ok": true, "dep_paths": paths });
    }
    ctx.stats.misses.fetch_add(1, Ordering::Relaxed);
    json!({ "ok": false })
}

fn decode_manifest_paths(store: &Store, stored: &StoredResult) -> Option<Vec<String>> {
    let digest = stored.outputs.get("manifest")?;
    let bytes = store.cas().get(digest).ok()??;
    serde_json::from_slice(&bytes).ok()
}

fn handle_fetch(req: &Value, ctx: &ServerCtx, claim: &mut Option<ProducerClaim>) -> Value {
    let Some(k2) = req.get("k2").and_then(Value::as_str) else {
        return json!({ "ok": false });
    };
    let Some(guest_out_dir) = req.get("out_dir").and_then(Value::as_str) else {
        return json!({ "ok": false });
    };
    let Some(guest_cwd) = req.get("cwd").and_then(Value::as_str) else {
        return json!({ "ok": false });
    };
    let Some(host_out_dir) = translate_sandbox_path(guest_out_dir, &ctx.guest_cwd, &ctx.host_cwd)
    else {
        return json!({ "ok": false });
    };

    let key = entry_cache_key(k2);
    let Some((stored, meta, from_remote)) =
        lookup_or_claim(ctx, &key, k2.starts_with("vendor-test:"), claim, |stored| {
            let digest = stored.outputs.get("__meta__")?;
            let bytes = ctx.store.cas().get(digest).ok()??;
            serde_json::from_slice::<Value>(&bytes).ok()
        })
    else {
        ctx.stats.misses.fetch_add(1, Ordering::Relaxed);
        return json!({ "ok": false });
    };

    let dep_info_file = meta
        .get("dep_info_file")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let files: Vec<String> = meta
        .get("files")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if files.is_empty() {
        ctx.stats.misses.fetch_add(1, Ordering::Relaxed);
        return json!({ "ok": false });
    }

    if fs::create_dir_all(&host_out_dir).is_err() {
        return json!({ "ok": false });
    }

    // Materialize every cached output artifact directly from CAS into `<host_out_dir>`.
    for fname in &files {
        if !is_safe_basename(fname) {
            return json!({ "ok": false });
        }
        let Some(blob_digest) = stored.outputs.get(&format!("file:{fname}")) else {
            ctx.stats.misses.fetch_add(1, Ordering::Relaxed);
            return json!({ "ok": false });
        };
        let dest = host_out_dir.join(fname);
        if fname == dep_info_file {
            // Rewrite canonical placeholders in `.d` back to the caller's live paths.
            let Ok(Some(raw)) = ctx.store.cas().get(blob_digest) else {
                return json!({ "ok": false });
            };
            let text = String::from_utf8_lossy(&raw)
                .replace(PLACEHOLDER_OUT_DIR, guest_out_dir)
                .replace(PLACEHOLDER_CWD, guest_cwd);
            if fs::write(&dest, text.as_bytes()).is_err() {
                return json!({ "ok": false });
            }
        } else {
            // A shared test view exposes only read-only aliases to the CAS.
            // Writable files in the sandbox are always clones or copies.
            let is_exec = meta
                .get("executables")
                .and_then(Value::as_array)
                .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(fname.as_str())));
            if let Some(files) = &ctx.artifacts {
                if req
                    .get("shared")
                    .and_then(|s| s.get(fname))
                    .filter(|s| s[1].as_u64() == Some(if is_exec { 0o755 } else { 0o644 }))
                    .and_then(|s| s[0].as_str())
                    .is_some_and(|guest| files.repeat(&dest, *blob_digest, is_exec, guest))
                {
                    continue;
                }
                if let Some(bytes) = files.share(ctx.store.cas(), &dest, *blob_digest, is_exec) {
                    ctx.stats.shared_bytes.fetch_add(bytes, Ordering::Relaxed);
                    continue;
                }
                if let Some(bytes) = files.restore(&dest, *blob_digest, is_exec) {
                    ctx.stats.reused_bytes.fetch_add(bytes, Ordering::Relaxed);
                    files.remember(&dest, *blob_digest);
                    continue;
                }
            }
            match ctx
                .store
                .cas()
                .clone_writable_into(blob_digest, &dest, is_exec)
            {
                Ok(LinkKind::Cloned) => {
                    ctx.stats.cow_clones.fetch_add(1, Ordering::Relaxed);
                }
                Ok(LinkKind::Copied) => {
                    if let Some(files) = &ctx.artifacts {
                        files.remember(&dest, *blob_digest);
                    }
                    if let Ok(meta) = dest.symlink_metadata() {
                        ctx.stats
                            .copied_bytes
                            .fetch_add(meta.len(), Ordering::Relaxed);
                    }
                }
                Ok(LinkKind::Hardlinked) => unreachable!("writable outputs cannot alias CAS blobs"),
                Err(_) => return json!({ "ok": false }),
            }
        }
    }

    // Keep hot crate entries fresh for shared-store LRU GC.
    ctx.store.actions().touch_if_older(&key, LRU_TOUCH_INTERVAL);

    let stdout = meta
        .get("stdout")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .replace(PLACEHOLDER_OUT_DIR, guest_out_dir)
        .replace(PLACEHOLDER_CWD, guest_cwd);
    let stderr = meta
        .get("stderr")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .replace(PLACEHOLDER_OUT_DIR, guest_out_dir)
        .replace(PLACEHOLDER_CWD, guest_cwd);

    ctx.stats.hits.fetch_add(1, Ordering::Relaxed);
    if k2.starts_with("vendor-test:") {
        ctx.stats.vendor_test_hits.fetch_add(1, Ordering::Relaxed);
    }
    if from_remote {
        ctx.stats.remote_hits.fetch_add(1, Ordering::Relaxed);
    }

    json!({
        "ok": true,
        "stdout": stdout,
        "stderr": stderr,
    })
}

fn handle_store(req: &Value, ctx: &ServerCtx) -> Value {
    let Some(k1) = req.get("k1").and_then(Value::as_str) else {
        return json!({ "ok": false });
    };
    let Some(k2) = req.get("k2").and_then(Value::as_str) else {
        return json!({ "ok": false });
    };
    let Some(guest_out_dir) = req.get("out_dir").and_then(Value::as_str) else {
        return json!({ "ok": false });
    };
    let Some(guest_cwd) = req.get("cwd").and_then(Value::as_str) else {
        return json!({ "ok": false });
    };
    let Some(dep_info_file) = req.get("dep_info_file").and_then(Value::as_str) else {
        return json!({ "ok": false });
    };
    let Some(host_out_dir) = translate_sandbox_path(guest_out_dir, &ctx.guest_cwd, &ctx.host_cwd)
    else {
        return json!({ "ok": false });
    };

    let files: Vec<String> = req
        .get("files")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let dep_paths: Vec<String> = req
        .get("dep_paths")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if files.is_empty() || dep_paths.is_empty() {
        return json!({ "ok": false });
    }

    let mut outputs: BTreeMap<String, Digest> = BTreeMap::new();
    let mut executables: Vec<String> = Vec::new();

    for fname in &files {
        if !is_safe_basename(fname) {
            return json!({ "ok": false });
        }
        let full = host_out_dir.join(fname);
        let Ok(meta) = fs::metadata(&full) else {
            return json!({ "ok": false });
        };
        if !meta.is_file() {
            return json!({ "ok": false });
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o111 != 0 {
                executables.push(fname.clone());
            }
        }
        let digest = if fname == dep_info_file {
            let Ok(raw) = fs::read_to_string(&full) else {
                return json!({ "ok": false });
            };
            let norm = raw
                .replace(guest_out_dir, PLACEHOLDER_OUT_DIR)
                .replace(guest_cwd, PLACEHOLDER_CWD);
            match ctx.store.cas().put(norm.as_bytes()) {
                Ok(d) => d,
                Err(_) => return json!({ "ok": false }),
            }
        } else {
            match ctx.store.cas().put_file_cow(&full) {
                Ok((d, kind)) => {
                    if let Some(files) = &ctx.artifacts {
                        files.remember(&full, d);
                    }
                    if kind == LinkKind::Cloned {
                        ctx.stats.cow_clones.fetch_add(1, Ordering::Relaxed);
                    }
                    d
                }
                Err(_) => return json!({ "ok": false }),
            }
        };
        outputs.insert(format!("file:{fname}"), digest);
    }

    let meta_doc = json!({
        "files": files,
        "executables": executables,
        "dep_info_file": dep_info_file,
        "stdout": req.get("stdout").and_then(Value::as_str).unwrap_or_default(),
        "stderr": req.get("stderr").and_then(Value::as_str).unwrap_or_default(),
    });
    let Ok(meta_bytes) = serde_json::to_vec(&meta_doc) else {
        return json!({ "ok": false });
    };
    let Ok(meta_digest) = ctx.store.cas().put(&meta_bytes) else {
        return json!({ "ok": false });
    };
    outputs.insert("__meta__".to_owned(), meta_digest);

    // Declared-input macro results are private to the local store.
    // Keep ordinary crate entries eligible for remote reuse.
    let mut provenance = ctx.entry_provenance.clone();
    let local_only = k1.starts_with("vendor-test:") || k2.starts_with("vendor-test:");
    if local_only {
        provenance.tier = CacheTier::Local;
    }
    let entry_result = StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs,
        provenance: Some(provenance.clone()),
    };
    let entry_key = entry_cache_key(k2);
    if ctx
        .guard
        .actions()
        .insert(&entry_key, &entry_result)
        .is_err()
    {
        return json!({ "ok": false });
    }

    // Store K1 → dep_paths manifest so future runs (including cold CI runners) can compute K2.
    let Ok(manifest_bytes) = serde_json::to_vec(&dep_paths) else {
        return json!({ "ok": false });
    };
    let Ok(manifest_digest) = ctx.store.cas().put(&manifest_bytes) else {
        return json!({ "ok": false });
    };
    let manifest_result = StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([("manifest".to_owned(), manifest_digest)]),
        provenance: Some(provenance),
    };
    let manifest_key = manifest_cache_key(k1);
    let _ = ctx.guard.actions().insert(&manifest_key, &manifest_result);

    // Best-effort upload to remote cache (entry first, then manifest) if Promotable.
    if let Some(remote) = ctx.remote.as_ref().filter(|_| !local_only) {
        let _ = remote.upload_stored_result(&entry_key, &entry_result, ctx.store.cas());
        let _ = remote.upload_stored_result(&manifest_key, &manifest_result, ctx.store.cas());
    }

    ctx.stats.stores.fetch_add(1, Ordering::Relaxed);
    json!({ "ok": true })
}

fn provenance_ok(stored: &StoredResult, require_enforced: bool) -> bool {
    if !require_enforced {
        return true;
    }
    stored
        .provenance
        .as_ref()
        .is_some_and(|p| p.grade >= EnforcementGrade::Enforced)
}

fn is_safe_basename(name: &str) -> bool {
    let mut comps = Path::new(name).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

/// Translate a sandbox-internal path (`guest_path`) to its real host path under
/// `host_cwd`, enforcing strict containment so a sandboxed child can never read
/// or write outside its own sandbox directory.
fn translate_sandbox_path(guest_path: &str, guest_cwd: &Path, host_cwd: &Path) -> Option<PathBuf> {
    let p = Path::new(guest_path);
    let rel = if let Ok(r) = p.strip_prefix(guest_cwd) {
        r.to_path_buf()
    } else if let Ok(c) = fs::canonicalize(p) {
        c.strip_prefix(guest_cwd).ok()?.to_path_buf()
    } else {
        return None;
    };
    for comp in rel.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            _ => return None,
        }
    }
    Some(host_cwd.join(rel))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sharing_is_confined_to_private_cargo_libraries() {
        let guest = Path::new("/work");
        let lib = "liba-0123456789abcdef.rlib";
        let selected = library_relative(&format!("/work/target/debug/deps/{lib}"), guest).unwrap();
        assert!(library_relative(
            "/work/target/release/build/pkg/0123456789abcdef/out/liba-0123456789abcdef.rmeta",
            guest
        )
        .is_some());
        for bad in [
            format!("/work/target/debug/../{lib}"),
            format!("/tmp/target/debug/deps/{lib}"),
            format!("/work/target/debug/build/pkg/123456789abcdef0/out/{lib}"),
            format!("/work/src/{lib}"),
            format!("/work/target/debug/deps/{lib}.so"),
            "/work/target/debug/deps/liba.rlib".to_owned(),
        ] {
            assert!(library_relative(&bad, guest).is_none(), "{bad}");
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let cas = anneal_cas::Cas::open(root.join("store")).unwrap();
        let outside = root.join("outside");
        fs::create_dir_all(outside.join("debug/deps")).unwrap();
        fs::write(outside.join("debug/deps").join(lib), vec![42; 8192]).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("target")).unwrap();
        assert_eq!(share_outputs(&cas, &root, &BTreeSet::from([selected])), 0);
        assert!(cas.list_blobs().unwrap().is_empty());
    }

    fn test_server(tmp: &tempfile::TempDir) -> ServerCtx {
        let store = Store::open(tmp.path().join(".anneal")).unwrap();
        ServerCtx {
            allow_cache: true,
            machine_jobs: None,
            permit_failed: Default::default(),
            shutdown: Default::default(),
            candidates: None,
            artifacts: None,
            host_cwd: tmp.path().to_owned(),
            guest_cwd: "/work".into(),
            guard: store.lock().unwrap(),
            store,
            remote: None,
            require_enforced: false,
            entry_provenance: Provenance {
                platform: trust::host_platform(),
                grade: EnforcementGrade::Enforced,
                tier: CacheTier::Promotable,
                warm_state: false,
            },
            stats: Default::default(),
        }
    }

    #[test]
    fn declared_vendor_libraries_are_local_even_on_enforced_hosts() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_server(&tmp);
        fs::create_dir(tmp.path().join("target")).unwrap();
        fs::write(tmp.path().join("target/lib.rlib"), b"object").unwrap();
        let req = json!({"k1":"vendor-test:x","k2":"vendor-test:y","cwd":"/work","out_dir":"/work/target",
            "dep_info_file":"lib.d","files":["lib.rlib"],"dep_paths":["lib.rs"]});
        assert_eq!(handle_store(&req, &ctx)["ok"], true);
        for key in [
            manifest_cache_key("vendor-test:x"),
            entry_cache_key("vendor-test:y"),
        ] {
            let stored = ctx
                .store
                .actions()
                .lookup_verified(&key, ctx.store.cas(), Verify::Hash)
                .unwrap()
                .unwrap();
            assert_eq!(stored.provenance.unwrap().tier, CacheTier::Local);
        }
        fs::remove_file(tmp.path().join("target/lib.rlib")).unwrap();
        assert_eq!(handle_fetch(&req, &ctx, &mut None)["ok"], true);
        assert_eq!(ctx.stats.snapshot().vendor_test_hits, 1);
    }

    #[test]
    fn disconnect_without_publication_releases_manifest_and_entry_claims() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_server(&tmp);
        for (req, key) in [
            (json!({"op":"manifest","k1":"x"}), manifest_cache_key("x")),
            (
                json!({"op":"fetch","k2":"y","cwd":"/work","out_dir":"/work/target"}),
                entry_cache_key("y"),
            ),
        ] {
            thread::scope(|scope| {
                let (mut client, server) = UnixStream::pair().unwrap();
                let worker = scope.spawn(|| handle_connection(server, &ctx));
                writeln!(client, "{req}").unwrap();
                let mut response = String::new();
                BufReader::new(&client).read_line(&mut response).unwrap();
                assert_eq!(
                    serde_json::from_str::<Value>(&response).unwrap(),
                    json!({"ok":false})
                );
                assert!(matches!(
                    ctx.guard.claim_producer(&key, Duration::ZERO),
                    Err(e) if e.kind() == std::io::ErrorKind::TimedOut
                ));
                // A failed rustc exits without issuing a Store RPC.
                drop(client);
                worker.join().unwrap().unwrap();
                ctx.guard.claim_producer(&key, Duration::ZERO).unwrap();
            });
        }
    }

    #[test]
    fn warm_macro_context_shares_commands_but_tracks_inputs_and_state() {
        let make = |command: &str, source: &str, tag: &str, state: &str| {
            let builder = Action::builder(command, ["./cargo", command])
                .env("ANNEAL_CARGO_BUILD_EPOCH", "3")
                .env("TAG", tag)
                .source_input("source", "src/main.rs", Digest::of(source.as_bytes()))
                .state_read(Digest::of(state.as_bytes()), vec!["vendor".into()])
                .state_mutate(Digest::of(b"owner"), vec!["target".into()]);
            if command == "test" {
                builder.test_action().build()
            } else {
                builder.output("app", "target/app").build()
            }
        };
        let context = |action: &Action| macro_context(action, Path::new("/work"), |_| true);
        let base = make("build", "code", "one", "v1");
        let tests = make("test", "code", "one", "v1");
        assert_ne!(
            anneal_action::action_digest(&base),
            anneal_action::action_digest(&tests)
        );
        assert_eq!(context(&base), context(&tests));
        assert_ne!(context(&base), context(&make("build", "edit", "one", "v1")));
        assert_ne!(context(&base), context(&make("build", "code", "two", "v1")));
        assert_ne!(context(&base), context(&make("build", "code", "one", "v2")));
        assert_ne!(
            context(&base),
            macro_context(&base, Path::new("/other"), |_| true)
        );
        assert_eq!(vendor_macro_context(&base, Path::new("/work")), None);
    }

    #[test]
    fn restricted_vendor_macro_context_retains_declared_and_cargo_inputs() {
        let context = |path: &str, contents: &[u8]| {
            let action = Action::builder("build", ["./cargo", "build"])
                .env("ANNEAL_CARGO_BUILD_EPOCH", "3")
                .env("ANNEAL_VENDOR_MACRO_INPUTS", r#"["schema.txt"]"#)
                .source_input(path, path, Digest::of(contents))
                .state_mutate(Digest::of(b"owner"), vec!["target".into()])
                .build();
            vendor_macro_context(&action, Path::new("/work")).unwrap()
        };
        for path in [
            "schema.txt",
            "vendor/dep/src/lib.rs",
            ".cargo/config.toml",
            "member/Cargo.toml",
            "Cargo.lock",
            "build.rs",
            "BUILD",
            "BUILD.anneal",
        ] {
            assert_ne!(context(path, b"old"), context(path, b"new"), "{path}");
        }
        assert_eq!(context("notes.md", b"old"), context("notes.md", b"new"));
    }

    #[test]
    fn translate_sandbox_path_enforces_containment() {
        let guest = Path::new("/work");
        let host = Path::new("/tmp/sbx-1/work");
        assert_eq!(
            translate_sandbox_path("/work/target/debug/deps", guest, host),
            Some(PathBuf::from("/tmp/sbx-1/work/target/debug/deps"))
        );
        assert_eq!(translate_sandbox_path("/etc/passwd", guest, host), None);
        assert_eq!(
            translate_sandbox_path("/work/target/../../etc", guest, host),
            None
        );
    }

    #[test]
    fn basename_validator_rejects_traversal() {
        assert!(is_safe_basename("libserde-1234.rlib"));
        assert!(!is_safe_basename("../evil"));
        assert!(!is_safe_basename("sub/file"));
        assert!(!is_safe_basename(""));
    }
}
