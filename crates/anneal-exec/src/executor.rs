//! The [`Executor`] interface and the local implementation.
//!
//! [`Executor::execute`] is the kernel's entire public surface. The orchestration
//! is: **check the cache → (miss) materialize inputs → run in the sandbox → capture
//! outputs → record the cache entry.** A caller never touches staging,
//! sandbox, or cache directly.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use anneal_action::{
    action_digest, action_family_digest, Action, ArtifactKind, CachePolicy, ExecutionMode,
    ExpectedHash, InputSource, QueryError, QueryResult, QueryRunner, QuerySpec, StateAccess,
};
use anneal_cas::Cas;
use anneal_core::{Digest, Sha512Digest};
use anneal_store::assurance::Minimum;
use anneal_store::{
    ProducerClaim, Provenance, Recovered, Store, StoredResult, WarmManifest, WorkspaceGuard,
};

use crate::error::ExecError;
use crate::fetch;
use crate::process::{
    drain, is_cancelled, isolate_process_group, run_command, tail, wait_with_timeout,
};
use crate::query::{query_identity, query_key, QUERY_STDOUT};
use crate::remote::{RemoteCache, RemoteCacheConfig};
use crate::sandbox::{self, SandboxSpec};
use crate::scheduler::{self, default_parallelism};
use crate::staging;
use crate::trust::{self, EnforcementGrade};
use crate::warm;

/// Disambiguates per-run sandbox directories for normal (non-snapshot) actions.
static SANDBOX_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Advisory upper bound for waiting behind an active peer producer. Normal
/// completions wake in parallel within milliseconds via action-cache publication,
/// crashes release kernel locks immediately, and cancellation interrupts promptly.
/// A generous window avoids thundering-herd timeouts on multi-second compiles
/// while still recovering from a `SIGSTOP`ped peer.
const CLAIM_WAIT_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reuse {
    Cold,
    CompilerOnly,
    IfAvailable,
    Required,
}

/// The outcome of executing an action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionResult {
    /// Process exit code (`-1` if terminated without one).
    pub exit_code: i32,
    /// For first-class test actions (`action.is_test()`): the inner test
    /// command's exit code (`Some(0)` = pass, `Some(non-zero)` = test failure),
    /// while `exit_code` stays `0` so failing tests are recorded data.
    pub test_exit_code: Option<i32>,
    /// Declared outputs, by logical name, content-addressed in the CAS.
    pub outputs: BTreeMap<String, Digest>,
    /// Whether this result was served from the action cache (no re-execution).
    pub cache_hit: bool,
    /// Whether this cache hit was hydrated from the remote cache rather than
    /// already present in the local `.anneal/store/`.
    pub remote_cache_hit: bool,
    /// Producing platform, enforcement grade, and computed tier (§2.8). Present
    /// on successful runs and on cache hits whose entry recorded it; `None` on
    /// failures and pre-provenance cache entries.
    pub provenance: Option<Provenance>,
    /// When this action **never ran** because a dependency failed: the *root*
    /// failed action's name (the original failure, not the nearest skipped
    /// link). The result then carries exit code -1, no outputs, and no
    /// provenance. `None` for actions that actually executed (or cache-hit).
    pub skipped_dependency: Option<String>,
    /// A bounded tail of the action's stderr (stdout when stderr was empty —
    /// some tools report errors there), captured **only on failure** so the
    /// report can show *why*. A diagnostic side channel: never an output,
    /// never part of any cache key, absent on success/cache hits/skips, and
    /// absent for `Native` actions (which keep inherited stdio, §7.2).
    pub failure_output: Option<String>,
}

enum LocalLookup {
    Hit(ActionResult),
    // Lock failures and timeouts permit duplicate work.
    Miss(Option<ProducerClaim>),
}

impl ActionResult {
    /// The semantic result, without scheduling and diagnostic details.
    pub fn stored(&self) -> StoredResult {
        StoredResult {
            exit_code: self.exit_code,
            test_exit_code: self.test_exit_code,
            outputs: self.outputs.clone(),
            provenance: self.provenance.clone(),
        }
    }

    fn cached(stored: StoredResult, remote_cache_hit: bool) -> Self {
        Self {
            exit_code: stored.exit_code,
            test_exit_code: stored.test_exit_code,
            outputs: stored.outputs,
            cache_hit: true,
            remote_cache_hit,
            provenance: stored.provenance,
            skipped_dependency: None,
            failure_output: None,
        }
    }

    /// Whether the action succeeded (exit code 0). A skipped action did not.
    pub fn success(&self) -> bool {
        self.exit_code == 0
    }

    /// A synthesized "never ran" result for an action whose dependency chain
    /// failed at `root`.
    pub(crate) fn skipped(root: String) -> Self {
        ActionResult {
            exit_code: -1,
            test_exit_code: None,
            outputs: BTreeMap::new(),
            cache_hit: false,
            remote_cache_hit: false,
            provenance: None,
            skipped_dependency: Some(root),
            failure_output: None,
        }
    }
}

/// Per-phase wall-clock for one *executed* action (a cache hit runs no phases and is
/// not recorded). Collected only when [`LocalExecutor::record_timings`] is set — a
/// diagnostic for profiling where a build spends its time (e.g. confirming the
/// `target/` snapshot save dominates a cold build's wrapping overhead, §20).
#[derive(Debug, Clone)]
pub struct PhaseTimings {
    pub action: String,
    /// Stage the declared inputs into a fresh sandbox (verified private clone or copy from the CAS).
    pub materialize: Duration,
    /// Restore the snapshot into the sandbox (a cold start with no snapshot is ~0).
    pub restore: Duration,
    /// Spawn the command and wait for it — the inner tool's own time.
    pub run: Duration,
    /// State supplied to Cargo before this selected test ran.
    pub test_compile: Option<&'static str>,
    /// Why a selected Cargo test could not use or publish its private state.
    pub test_fallback: Option<&'static str>,
    /// Whether the test ran directly from a captured Cargo launch.
    pub direct_test: bool,
    /// Inside run, time in the compilation and test invocations. The
    /// remainder is private checkpoint validation, restore and commit.
    pub cargo_compile: Duration,
    pub cargo_test: Duration,
    /// Read declared outputs back into the CAS.
    pub capture: Duration,
    /// Save the snapshot (e.g. `target/`) into the CAS — only the snapshot owner.
    pub save: Duration,
    /// Remove the sandbox directory (scales with what the build wrote into it).
    pub teardown: Duration,
    /// Whole-action wall-clock (the sum of all phases).
    pub total: Duration,
}

/// The callback [`LocalExecutor::execute_graph_observed`] invokes as each action
/// finishes. Shared across the worker threads (hence `Sync`); see that method.
/// The `'a` lets the observer borrow non-`'static` state (e.g. accumulate into
/// a local `Mutex<Vec<_>>`), which a bare `dyn Fn` (implicitly `'static`) would
/// forbid.
pub type ProgressFn<'a> = dyn Fn(&Action, &ActionResult) + Sync + 'a;

/// Runs actions. Local and (future) remote executors share this interface so callers
/// never branch on where work runs (§7.1).
pub trait Executor {
    fn execute(&self, action: &Action) -> Result<ActionResult, ExecError>;
}

/// Executes actions on the local machine.
pub struct LocalExecutor {
    // Fields drop in order. Finish all deletions before releasing the workspace lock.
    reclaimer: crate::reclaim::Reclaimer,
    /// The `.anneal` store (see `anneal-store`): layout, persistence, and the
    /// read view. Cloned-cheap; shared state lives behind `Arc`s.
    store: Store,
    /// The write capability — every mutation of the store goes through it.
    /// Constructed detached (no flock) by [`LocalExecutor::new`] for embedders
    /// and tests; the CLI passes the real [`Store::lock`] guard so mutating
    /// commands serialize across processes.
    guard: WorkspaceGuard,
    retain_sandboxes: bool,
    /// Max actions to run concurrently in [`execute_graph`]. Defaults to the machine's
    /// available parallelism.
    parallelism: usize,
    machine_jobs: Option<std::num::NonZeroUsize>,
    /// When set, every executed action appends its [`PhaseTimings`] here (diagnostic).
    timings: Option<Mutex<Vec<PhaseTimings>>>,
    /// Warm-sandbox reuse for snapshot owners (`docs/sandboxing.md` §5). **On by default**
    /// — without it a snapshot owner's incremental rebuild restores `target/` to a new
    /// sandbox path each run, which cargo treats as stale → full rebuild (the +3495%
    /// case). Disable with `warm_reuse(false)` for fresh-per-build isolation (verification,
    /// benchmarks). Cross-process safety comes from the CLI's workspace lock.
    warm_reuse: bool,
    /// The §2.8 enforcement floor: when set, sealed execution on a platform whose
    /// grade is below `Enforced` **fails rather than silently degrades** — the
    /// mandatory CI posture, since a weakly-enforced run quietly populating even
    /// the local cache undermines what its entries can later be promoted as.
    require_enforced: bool,
    /// Optional content-addressed HTTP remote cache (`docs/proposals/remote-cache.md`).
    /// Only `CacheTier::Promotable` entries are uploaded; every downloaded blob
    /// is SHA-256 verified before entering the local CAS; remote failures always
    /// fail open to local execution.
    remote: Option<RemoteCache>,
    /// Per-crate `RUSTC_WRAPPER` compiler cache backed by the local CAS and
    /// optional remote cache (enabled by default whenever `anneal-rustc-wrapper`
    /// is available and `ANNEAL_RUSTC_CACHE != "0"`).
    rustc_cache_enabled: bool,
    verify_macro_inputs: bool,
    rerun_tests: bool,
    policy: crate::ExecutionPolicy,
    recheck_cache: bool,
    admission: crate::Admission,
    rustc_wrapper: OnceLock<Option<PathBuf>>,
    rustc_cache_stats: std::sync::Arc<crate::rustc_cache::RustcCacheStatsInner>,
}

enum RunRoot {
    Unique(Digest),
    Named(PathBuf),
}

// Transient sandboxes own borrowed sources until capture finishes. Errors
// and cancellation must return them too. Persistent warm trees stay separate.
struct TransientSandbox<'a> {
    executor: &'a LocalExecutor,
    prepared: staging::PreparedSandbox,
}

impl Drop for TransientSandbox<'_> {
    fn drop(&mut self) {
        let prepared = &mut self.prepared;
        if let Some(sources) = prepared.sources.take() {
            let _ = sources.put_back(&self.executor.guard, &prepared.cwd);
        }
        if !self.executor.retain_sandboxes {
            self.executor.reclaimer.retire(&prepared.root);
        }
    }
}

impl LocalExecutor {
    pub(crate) fn mark_family(&self, action: &Action, key: &Digest) -> io::Result<()> {
        let cache = self.guard.actions();
        // A session-only remote refusal has no locally verified conflict.
        if !cache.is_quarantined(key)? {
            return Ok(());
        }
        let family = action_family_digest(action);
        if self.admission_policy().quarantine_family {
            cache.quarantine_family(&family, key)?;
        }
        cache.record_regression(&family, key)
    }

    pub(crate) fn publish_local(
        &self,
        action: &Action,
        key: &Digest,
        result: &StoredResult,
    ) -> io::Result<()> {
        if let Err(e) = self.guard.actions().insert(key, result) {
            if anneal_store::is_quarantine_error(&e) {
                self.mark_family(action, key)?;
            }
            return Err(e);
        }
        Ok(())
    }

    /// Quarantine is permanent for this key. Keep running the action for
    /// callers that need its output, without trusting or republishing a hit.
    fn quarantined(&self, key: &Digest, action: &Action) -> io::Result<bool> {
        let quarantined = self.blocked(action, key)?;
        if quarantined {
            eprintln!(
                "warning: cache key {} for {} is quarantined, executing without reuse",
                key.to_hex(),
                action.name()
            );
        }
        Ok(quarantined)
    }

    pub fn execution_policy(mut self, policy: crate::ExecutionPolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn policy(&self) -> &crate::ExecutionPolicy {
        &self.policy
    }

    pub fn admission(mut self, admission: crate::Admission) -> Self {
        self.admission = admission;
        self
    }

    pub fn admission_policy(&self) -> crate::Admission {
        self.admission
    }

    pub fn recheck_cache(mut self, enabled: bool) -> Self {
        self.recheck_cache = enabled;
        self
    }

    pub fn effective_action<'a>(
        &self,
        action: &'a Action,
    ) -> Result<std::borrow::Cow<'a, Action>, ExecError> {
        self.policy.prepare(action)
    }

    /// Open a local executor over the store rooted at `store_root` (e.g.
    /// `.anneal/`). The store is opened and a **detached** write guard is
    /// created (no workspace flock) — the embedder form. Mutating CLI commands
    /// construct via [`LocalExecutor::with_store_guard`] with the real
    /// [`Store::lock`] guard instead.
    pub fn new(store_root: impl Into<PathBuf>) -> io::Result<Self> {
        let store = Store::open(store_root)?;
        Ok(Self::with_store_guard(
            store.clone(),
            WorkspaceGuard::detached(&store),
        ))
    }

    /// Build an executor over an already-opened store and its write guard.
    /// The guard is the executor's write capability; clones of it (and the
    /// store) are cheap.
    pub fn with_store_guard(store: Store, guard: WorkspaceGuard) -> Self {
        LocalExecutor {
            reclaimer: Default::default(),
            store,
            guard,
            retain_sandboxes: false,
            parallelism: default_parallelism(),
            machine_jobs: None,
            timings: None,
            warm_reuse: true,
            require_enforced: false,
            remote: None,
            rustc_cache_enabled: true,
            verify_macro_inputs: false,
            rerun_tests: false,
            policy: Default::default(),
            recheck_cache: false,
            admission: Default::default(),
            rustc_wrapper: OnceLock::new(),
            rustc_cache_stats: std::sync::Arc::new(
                crate::rustc_cache::RustcCacheStatsInner::default(),
            ),
        }
    }

    /// Cooperate with other workspaces using the same store and budget.
    /// Limit concurrent action misses and wrapped Rust compilations separately.
    pub fn machine_jobs(mut self, jobs: std::num::NonZeroUsize) -> Self {
        self.machine_jobs = Some(jobs);
        self
    }

    fn action_permit(&self) -> Result<Option<crate::budget::BudgetPermit>, ExecError> {
        crate::budget::Pool::Action
            .acquire(&self.guard, self.machine_jobs, is_cancelled)
            .map_err(|e| {
                if is_cancelled() {
                    ExecError::Cancelled
                } else {
                    ExecError::Io(e)
                }
            })
    }

    /// Toggle per-crate `RUSTC_WRAPPER` compiler caching (on by default when
    /// `anneal-rustc-wrapper` is present).
    pub fn rustc_cache(mut self, enabled: bool) -> Self {
        self.rustc_cache_enabled = enabled;
        self
    }

    /// Re-execute selected tests even when a failing result was cached.
    pub fn rerun_tests(mut self) -> Self {
        self.rerun_tests = true;
        self
    }

    pub fn verify_macro_inputs(mut self, enabled: bool) -> Self {
        self.verify_macro_inputs = enabled;
        self
    }

    fn checks_macro_inputs(&self, action: &Action) -> bool {
        self.verify_macro_inputs
            && (action.has_interleaved_mutation() || crate::test_compile::selected(action))
            && crate::rustc_cache::is_eligible(action)
            && (action.env().contains_key("ANNEAL_VENDOR_MACRO_INPUTS")
                || action.env().contains_key("ANNEAL_PROC_MACRO_INPUTS"))
    }

    /// Snapshot of per-run `RUSTC_WRAPPER` compiler cache hits, misses, and stores.
    pub fn rustc_cache_stats(&self) -> crate::RustcCacheStats {
        self.rustc_cache_stats.snapshot()
    }

    /// Attach a content-addressed remote cache (HTTP or GitHub Actions).
    pub fn with_remote_cache(mut self, config: RemoteCacheConfig) -> Self {
        self.remote =
            Some(RemoteCache::new(config).with_local_actions(self.store.actions().clone()));
        self
    }

    /// Snapshot of remote cache transfer & hit/miss telemetry, if a remote cache
    /// is attached.
    pub fn remote_cache_stats(&self) -> Option<crate::RemoteCacheStats> {
        self.remote.as_ref().map(RemoteCache::stats)
    }

    /// Enable the §2.8 enforcement floor: sealed execution fails on any platform
    /// whose grade is below [`EnforcementGrade::Enforced`], instead of silently
    /// producing weakly-enforced results. Scoped to sealed actions — permeable
    /// and native modes are explicit non-hermetic escapes and are never cached,
    /// so they cannot poison what the floor protects.
    pub fn require_enforced(mut self, enabled: bool) -> Self {
        self.require_enforced = enabled;
        self
    }

    /// The provenance of a run executed here, now: host platform, the sealed
    /// enforcement grade this host delivers, and the action's computed tier.
    fn provenance_for(&self, action: &Action) -> Provenance {
        if action.oci_spec().is_some() || action.zip_extract_spec().is_some() {
            // Pure in-process CAS-to-CAS deterministic packager/extractor: zero
            // host filesystem reads, zero subprocesses, zero network — structurally
            // enforced and promotable on every platform.
            return Provenance {
                platform: trust::host_platform(),
                grade: EnforcementGrade::Enforced,
                tier: trust::CacheTier::Promotable,
                warm_state: false,
            };
        }
        let grade = sandbox::sealed_enforcement_grade();
        let warm_state = action
            .state_owner()
            .is_some_and(|s| s.access == StateAccess::Mutate);
        Provenance {
            platform: trust::host_platform(),
            grade,
            tier: trust::compute_tier(action, grade),
            warm_state,
        }
    }

    /// Fail sealed execution when the platform grade is below the configured floor
    /// or when a host-probed (unpinned) toolchain is attached under `--require-enforced`.
    fn check_enforcement_floor(&self, action: &Action) -> Result<(), ExecError> {
        if !(self.require_enforced || self.policy.is_hermit())
            || !matches!(action.execution_mode(), ExecutionMode::Sealed)
            || action.oci_spec().is_some()
            || action.zip_extract_spec().is_some()
        {
            return Ok(());
        }
        let grade = sandbox::sealed_enforcement_grade();
        if grade < EnforcementGrade::Enforced {
            return Err(ExecError::EnforcementBelowFloor { grade });
        }
        if let Some(tc) = action.toolchains().values().find(|t| t.is_host_probed()) {
            return Err(ExecError::HostToolchainUnderEnforcementFloor {
                toolchain: tc.name().to_owned(),
            });
        }
        Ok(())
    }

    /// The CAS, so callers can stage inputs and read outputs by digest.
    pub fn cas(&self) -> &Cas {
        self.store.cas()
    }

    /// The store this executor runs over (read view).
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Keep sandbox directories after execution (for debugging). Off by default.
    pub fn retain_sandboxes(mut self, retain: bool) -> Self {
        self.retain_sandboxes = retain;
        self
    }

    /// Cap the number of actions [`execute_graph`] runs concurrently. Clamped to at
    /// least 1. Defaults to the machine's available parallelism.
    pub fn jobs(mut self, jobs: usize) -> Self {
        self.parallelism = jobs.max(1);
        self
    }

    /// Record per-phase [`PhaseTimings`] for every executed action (off by default).
    /// A diagnostic for profiling; drain with [`LocalExecutor::take_timings`].
    pub fn record_timings(mut self) -> Self {
        self.timings = Some(Mutex::new(Vec::new()));
        self
    }

    /// Toggle warm-sandbox reuse for snapshot owners (`docs/sandboxing.md` §5; **on by
    /// default**). When on, a `SnapshotBased` action on a cache miss reuses a persistent
    /// per-key working tree — syncing only changed inputs and keeping `target/` in place —
    /// instead of a fresh sandbox + snapshot round-trip. Pass `false` for fresh-per-build
    /// isolation (verification, benchmark contrast).
    pub fn warm_reuse(mut self, enabled: bool) -> Self {
        self.warm_reuse = enabled;
        self
    }

    /// Drain the recorded phase timings (empty unless [`LocalExecutor::record_timings`]
    /// was set). Cache hits are not recorded — only actions that actually executed.
    pub fn take_timings(&self) -> Vec<PhaseTimings> {
        match &self.timings {
            Some(m) => std::mem::take(&mut m.lock().unwrap()),
            None => Vec::new(),
        }
    }

    /// Execute an action graph, running independent actions **concurrently** (up to
    /// [`LocalExecutor::jobs`]). The input order need not be topological: the
    /// dependency DAG is derived from each action's edges (see [`build_edges`]), and an
    /// action runs only once all its dependencies have completed. Each action's
    /// [`InputSource::Output`] references are resolved against the outputs produced by
    /// the run before it executes (and is cached) like any other. Returns the
    /// per-action results, **aligned with `actions`** regardless of scheduling order.
    ///
    /// On the first execution *error* (a dangling reference, spawn/IO failure — not a
    /// merely non-zero exit, which is a normal result) the scheduler stops dispatching
    /// new work, lets in-flight actions drain, and returns that error.
    pub fn execute_graph(&self, actions: &[Action]) -> Result<Vec<ActionResult>, ExecError> {
        let probe = |action: &Action| self.is_action_in_flight(action);
        scheduler::run_graph(self, self.parallelism, actions, None, Some(&probe))
    }

    /// Like [`execute_graph`](Self::execute_graph), but `observe` is called once
    /// as each action **finishes** — ran, failed, or was skipped — in completion
    /// order (nondeterministic under parallelism), so a caller can stream
    /// progress instead of waiting for the whole graph. A failure and the skips
    /// it cascades are reported back-to-back. The callback is `Sync` (shared
    /// across workers) and runs **outside** the scheduler lock, so a slow or
    /// blocked writer never stalls dispatch; it does its own output
    /// synchronization (a plain `println!` is line-atomic and sufficient).
    pub fn execute_graph_observed(
        &self,
        actions: &[Action],
        observe: &ProgressFn<'_>,
    ) -> Result<Vec<ActionResult>, ExecError> {
        let probe = |action: &Action| self.is_action_in_flight(action);
        scheduler::run_graph(self, self.parallelism, actions, Some(observe), Some(&probe))
    }
}

/// Derive the snapshot-store slot key for one `path` within a state `key`.
/// Multi-path states (e.g., `["node_modules", ".pnpm-store"]` or `["vendor", ".cargo"]`)
/// must never overwrite one another's snapshot index entry.
fn snapshot_slot_key(state_key: &Digest, path: &std::path::Path) -> Digest {
    let mut buf = Vec::new();
    buf.extend_from_slice(b"anneal-snap-slot-v1\n");
    buf.extend_from_slice(state_key.as_bytes());
    buf.push(0);
    buf.extend_from_slice(path.to_string_lossy().as_bytes());
    Digest::of(&buf)
}

/// Derive the warm-directory key for an action with a state owner (`Produce` or `Mutate`).
/// Read states and mounted trees bypass per-file sync. A change to either
/// must start a fresh warm directory, even if the new files have older mtimes.
pub(crate) fn warm_dir_key(action: &Action) -> Digest {
    let owner = action
        .state_owner()
        .expect("warm_dir_key requires a state owner (Produce or Mutate)");
    let mut read_keys: Vec<Digest> = action.read_states().map(|s| s.key).collect();
    for input in action
        .inputs()
        .values()
        .filter(|i| staging::mount_tree(action, i))
    {
        if let InputSource::Blob(digest) = &input.source {
            let mut key = b"anneal-tree-mount-v1\n".to_vec();
            key.extend_from_slice(digest.as_bytes());
            key.extend_from_slice(input.path.as_os_str().as_encoded_bytes());
            read_keys.push(Digest::of(&key));
        }
    }
    if read_keys.is_empty() {
        return owner.key;
    }
    read_keys.sort();
    let mut buf = Vec::new();
    buf.extend_from_slice(b"anneal-warm-key-v1\n");
    buf.extend_from_slice(owner.key.as_bytes());
    for rk in read_keys {
        buf.extend_from_slice(rk.as_bytes());
    }
    Digest::of(&buf)
}

/// Domain-separated producer claim key for `StateAccess::Produce` actions.
/// Incorporates `owner_key` (excluded from `action_digest`) so workspace-sharded
/// producers run concurrently without false serialization while shared-state
/// producers coalesce cleanly.
fn produce_claim_key(action_key: &Digest, owner_key: &Digest) -> Digest {
    let mut buf = Vec::with_capacity(96);
    buf.extend_from_slice(b"anneal-claim-produce-v1\0");
    buf.extend_from_slice(action_key.as_bytes());
    buf.extend_from_slice(owner_key.as_bytes());
    Digest::of(&buf)
}

/// Domain-separated producer claim key for `StateAccess::Mutate` actions.
/// Keeps incremental producers disjoint from concurrent hermetic runs (which
/// reject `warm_state` entries) while still letting incremental peers coalesce.
fn mutate_claim_key(action_key: &Digest) -> Digest {
    let mut buf = Vec::with_capacity(64);
    buf.extend_from_slice(b"anneal-claim-mutate-v1\0");
    buf.extend_from_slice(action_key.as_bytes());
    Digest::of(&buf)
}

impl LocalExecutor {
    fn provenance_acceptable(&self, action: &Action, provenance: Option<&Provenance>) -> bool {
        let wants_hermetic = action.config().axes().exec_mode == anneal_core::ExecMode::Hermetic;
        match provenance {
            Some(p) => {
                (!wants_hermetic || !p.warm_state)
                    && (!self.require_enforced || p.tier == trust::CacheTier::Promotable)
            }
            None => !wants_hermetic && !self.require_enforced,
        }
    }

    /// Derive the advisory producer-coalescing claim key for a cacheable
    /// deterministic action, or `None` when this executor cannot publish a
    /// locally reusable hit under its current admission/enforcement posture.
    fn action_claim_key(&self, action: &Action, key: &Digest) -> Option<Digest> {
        let controlled = action.oci_spec().is_some() || action.zip_extract_spec().is_some();
        let can_publish_local = self.admission.local == Minimum::Declared || controlled;
        if !can_publish_local {
            return None;
        }
        if self.require_enforced && self.provenance_for(action).tier != trust::CacheTier::Promotable
        {
            return None;
        }
        Some(match action.state_owner() {
            // Stateless deterministic actions (including `command_test`, split
            // Cargo `test-run`, and `Read`-only actions whose `Read` state key
            // is already part of `action_digest`) coalesce directly on `key`.
            None => *key,
            // Interleaved warm-state actions (`StateAccess::Mutate`) coalesce
            // across incremental worktrees without blocking concurrent hermetic
            // peers that require `warm_state == false`.
            Some(owner) if owner.access == StateAccess::Mutate => mutate_claim_key(key),
            // Phase-separated producers (`StateAccess::Produce`) key by both
            // `action_digest` and `owner.key` so per-checkout installs never
            // serialize while shared-state producers coalesce.
            Some(owner) => produce_claim_key(key, &owner.key),
        })
    }

    /// Non-destructive check used by the graph scheduler to defer dispatching a
    /// ready action when another producer is already executing it and unclaimed
    /// ready work is available.
    fn is_action_in_flight(&self, action: &Action) -> bool {
        let Ok(prepared) = self.effective_action(action) else {
            return false;
        };
        let action = prepared.as_ref();
        if let CachePolicy::FixedOutput { expected } = action.cache_policy() {
            return match expected {
                ExpectedHash::Sha256(pin) => {
                    let claim_key = Digest::of(format!("anneal-fetch-sha256-v1:{pin}").as_bytes());
                    !self.cas().has(&pin) && self.guard.is_producer_claimed(&claim_key)
                }
                ExpectedHash::Sha512(_) => {
                    let key = action_digest(action);
                    self.guard.is_producer_in_flight(&key, &key)
                }
            };
        }
        if !self.deterministic_cache_eligible(action) {
            return false;
        }
        let retry = self.rerun_tests
            && (action.is_test() || action.outputs().contains_key(crate::TEST_RESULT_OUTPUT));
        if retry || self.checks_macro_inputs(action) {
            return false;
        }
        let challengeable =
            !action.is_test() && !action.outputs().contains_key(crate::TEST_RESULT_OUTPUT);
        if challengeable && self.recheck_cache {
            return false;
        }
        let key = action_digest(action);
        let Some(claim_key) = self.action_claim_key(action, &key) else {
            return false;
        };
        if let Some(owner) = action
            .state_owner()
            .filter(|s| s.access == StateAccess::Produce)
        {
            let all_slots_present = owner.paths.iter().all(|p| {
                self.store
                    .snapshots()
                    .has(&snapshot_slot_key(&owner.key, p))
            });
            return !all_slots_present && self.guard.is_producer_claimed(&claim_key);
        }
        self.guard.is_producer_in_flight(&claim_key, &key)
    }

    /// A claim only schedules work. Both lookups use the caller's full cache
    /// policy, including tree completeness and provenance where applicable.
    /// Keep the claim until local publication, never through remote upload.
    fn lookup_or_claim(
        &self,
        claim_spec: Option<(Digest, Digest)>,
        ready: impl Fn() -> bool,
        lookup: impl Fn() -> io::Result<Option<StoredResult>>,
    ) -> Result<LocalLookup, ExecError> {
        if let Some(stored) = lookup()? {
            return Ok(LocalLookup::Hit(ActionResult::cached(stored, false)));
        }
        let Some((claim_key, action_key)) = claim_spec else {
            return Ok(LocalLookup::Miss(None));
        };
        let claim = self
            .guard
            .claim_producer_for_action(
                &claim_key,
                &action_key,
                CLAIM_WAIT_TIMEOUT,
                is_cancelled,
                ready,
            )
            .ok();
        if is_cancelled() {
            return Err(ExecError::Cancelled);
        }
        // A peer can publish even if we timed out or acquired immediately.
        Ok(match lookup()? {
            Some(stored) => LocalLookup::Hit(ActionResult::cached(stored, false)),
            None => LocalLookup::Miss(claim),
        })
    }

    // Only the absence of verified content is a miss. Permission and
    // filesystem errors must reach the caller instead of triggering writes.
    fn cached_bytes(&self, digest: &Digest) -> io::Result<Option<Vec<u8>>> {
        match self.cas().get(digest) {
            Err(e) if anneal_cas::is_corruption(&e) => Ok(None),
            result => result,
        }
    }

    // Bare SHA-256 hits skip the action cache, but GC still needs a root
    // with its own recency. Never change a CAS blob's mtime on a cache hit.
    fn retain_pin(&self, key: &Digest, pin: Digest) -> io::Result<()> {
        let entries = self.store.actions();
        // Recover a torn retention record from the pin and the blob we
        // already have. It is bookkeeping, never the authority on content.
        let existing = match entries.lookup(key) {
            Err(e) if e.kind() == io::ErrorKind::InvalidData => None,
            result => result?,
        };
        if existing.is_some_and(|r| r.outputs.get("pin") == Some(&pin)) {
            entries.touch_if_older(key, Duration::from_secs(86_400));
            return Ok(());
        }
        self.guard.actions().insert(
            key,
            &StoredResult {
                exit_code: 0,
                test_exit_code: None,
                outputs: BTreeMap::from([("pin".into(), pin)]),
                provenance: None,
            },
        )
    }

    /// Execute a fixed-output (FOD) fetch (§FOD): a network-permitted action whose single
    /// declared output is pinned to `expected`.
    ///
    /// Cached by **output**, not inputs: if `expected` is already a CAS blob — from any
    /// prior build, any project on this machine, or a future remote-cache pull — the
    /// fetch is skipped entirely (content-addressed dedup; the fetch command never runs).
    /// On a miss we fetch — **natively in-process** when the action carries a
    /// `fetch_url` (pure-Rust TLS, Mozilla roots compiled in: no curl, no sandbox,
    /// no host trust configuration), otherwise by running the command in a sandbox
    /// with the network capability — then verify the produced bytes against the
    /// pin: a mismatch (corrupt download, compromised mirror, moved artifact)
    /// fails *closed*. Verification makes the result trivially §1.4
    /// correctness-neutral — the hash is the sole arbiter, so a bad network can
    /// fail the build but never corrupt it.
    fn run_fixed_output(
        &self,
        action: &Action,
        expected: ExpectedHash,
    ) -> Result<ActionResult, ExecError> {
        // The pin is a single digest, so a FOD pins exactly one artifact.
        if action.outputs().len() != 1 {
            return Err(ExecError::FixedOutputArity {
                action: action.name().to_owned(),
                outputs: action.outputs().len(),
            });
        }
        let out_name = action.outputs().keys().next().unwrap().clone();
        let key = action_digest(action);

        // Match the local cache identity. SHA-256 pins can share a blob
        // across mirrors and output names. SHA-512 needs the action record
        // mapping its pin to a SHA-256 CAS digest.
        let claim_key = match expected {
            ExpectedHash::Sha256(pin) => {
                Digest::of(format!("anneal-fetch-sha256-v1:{pin}").as_bytes())
            }
            ExpectedHash::Sha512(_) => key,
        };
        let claim = match self.lookup_or_claim(
            Some((claim_key, claim_key)),
            || true,
            || match expected {
                ExpectedHash::Sha256(pin) => {
                    if !self.cas().has_verified(&pin)? {
                        return Ok(None);
                    }
                    self.retain_pin(&claim_key, pin)?;
                    Ok(Some(StoredResult {
                        exit_code: 0,
                        test_exit_code: None,
                        outputs: BTreeMap::from([(out_name.clone(), pin)]),
                        // We know the content, not which machine produced it.
                        provenance: None,
                    }))
                }
                ExpectedHash::Sha512(pin) => {
                    let cache = self.store.actions();
                    let Some(stored) = cache.lookup(&key)? else {
                        return Ok(None);
                    };
                    // The action record is just an index. A valid SHA-256 blob
                    // under the wrong mapping still has to pass the original pin.
                    if !complete_result(action, &stored) {
                        cache.discard_incomplete(&key, &stored)?;
                        return Ok(None);
                    }
                    let Some(bytes) = self.cached_bytes(&stored.outputs[&out_name])? else {
                        return Ok(None);
                    };
                    if Sha512Digest::of(&bytes) != pin {
                        cache.discard_incomplete(&key, &stored)?;
                        return Ok(None);
                    }
                    cache.touch_if_older(&key, Duration::from_secs(86_400));
                    Ok(Some(stored))
                }
            },
        )? {
            LocalLookup::Hit(hit) => return Ok(hit),
            LocalLookup::Miss(claim) => claim,
        };

        match expected {
            ExpectedHash::Sha256(expected_digest) => {
                if let Some(remote) = &self.remote {
                    match remote.fetch_blob(self.store.cas(), &expected_digest) {
                        Ok(true) => {
                            self.retain_pin(&claim_key, expected_digest)?;
                            return Ok(ActionResult {
                                exit_code: 0,
                                test_exit_code: None,
                                outputs: BTreeMap::from([(out_name, expected_digest)]),
                                cache_hit: true,
                                remote_cache_hit: true,
                                provenance: None,
                                skipped_dependency: None,
                                failure_output: None,
                            });
                        }
                        Ok(false) => {}
                        Err(msg) => {
                            eprintln!(
                                "warning: remote cache FOD fetch failed for {} ({msg}); falling back to upstream",
                                action.name()
                            );
                        }
                    }
                }
            }
            ExpectedHash::Sha512(expected_512) => {
                if let Some(remote) = &self.remote {
                    match remote.fetch_action(&key, action, self.store.cas(), false) {
                        Ok(Some(stored)) => {
                            if let Some(&cas_digest) = stored.outputs.get(&out_name) {
                                let verified = self
                                    .store
                                    .cas()
                                    .get(&cas_digest)?
                                    .is_some_and(|b| Sha512Digest::of(&b) == expected_512);
                                if verified {
                                    self.guard.actions().insert(&key, &stored)?;
                                    return Ok(ActionResult::cached(stored, true));
                                }
                                eprintln!(
                                    "warning: remote cache SHA-512 FOD mismatch for {}; falling back to upstream",
                                    action.name()
                                );
                            }
                        }
                        Ok(None) => {}
                        Err(msg) => {
                            eprintln!(
                                "warning: remote cache FOD fetch failed for {} ({msg}); falling back to upstream",
                                action.name()
                            );
                        }
                    }
                }
            }
        }

        let permit = self.action_permit()?;
        // Native fetches verify the pin before admitting any bytes. Command
        // fetches capture to the CAS first under their actual SHA-256 digest.
        // Keep imports under the same per-pin claim, admission budget, retention
        // and remote publication policy as an upstream download.
        let local_archive = match (action.fetch_url(), expected) {
            (Some(url), ExpectedHash::Sha256(pin))
                if fetch::import_crate(self.cas(), url, &pin) =>
            {
                Some(pin)
            }
            _ => None,
        };
        let result = if let Some(pin) = local_archive {
            ActionResult::cached(
                StoredResult {
                    exit_code: 0,
                    test_exit_code: None,
                    outputs: BTreeMap::from([(out_name.clone(), pin)]),
                    provenance: None,
                },
                false,
            )
        } else if let Some(url) = action.fetch_url() {
            let bytes = fetch::download(url).map_err(|error| ExecError::Fetch {
                action: action.name().to_owned(),
                error,
            })?;
            let actual = match expected {
                ExpectedHash::Sha256(_) => ExpectedHash::Sha256(Digest::of(&bytes)),
                ExpectedHash::Sha512(_) => ExpectedHash::Sha512(Sha512Digest::of(&bytes)),
            };
            if actual != expected {
                return Err(ExecError::FixedOutputMismatch { expected, actual });
            }
            let digest = self.cas().put(&bytes)?;
            ActionResult {
                exit_code: 0,
                test_exit_code: None,
                outputs: BTreeMap::from([(out_name.clone(), digest)]),
                cache_hit: false,
                remote_cache_hit: false,
                provenance: Some(self.provenance_for(action)),
                skipped_dependency: None,
                failure_output: None,
            }
        } else {
            let result = self.run_core(action, RunRoot::Unique(key), Reuse::Cold, false)?;
            if !result.success() {
                return Ok(result);
            }
            let digest = result.outputs[&out_name];
            let actual = match expected {
                ExpectedHash::Sha256(_) => ExpectedHash::Sha256(digest),
                ExpectedHash::Sha512(_) => {
                    let bytes = self
                        .cas()
                        .get(&digest)?
                        .ok_or_else(|| ExecError::MissingOutput(out_name.clone()))?;
                    ExpectedHash::Sha512(Sha512Digest::of(&bytes))
                }
            };
            if actual != expected {
                return Err(ExecError::FixedOutputMismatch { expected, actual });
            }
            result
        };

        let record = if let ExpectedHash::Sha256(pin) = expected {
            self.retain_pin(&claim_key, pin)?;
            None
        } else {
            let stored = StoredResult {
                exit_code: 0,
                test_exit_code: None,
                outputs: result.outputs.clone(),
                provenance: result.provenance.clone(),
            };
            self.guard.actions().insert(&key, &stored)?;
            Some(stored)
        };
        drop(permit);
        drop(claim);

        if let Some(remote) = &self.remote {
            let upload = match record {
                Some(stored) => remote.upload_action(&key, action, &stored, self.cas()),
                None => remote.upload_blob(self.cas(), &result.outputs[&out_name]),
            };
            if let Err(msg) = upload {
                eprintln!(
                    "warning: remote cache FOD upload failed for {} ({msg})",
                    action.name()
                );
            }
        }
        Ok(result)
    }

    /// Gate publication and replay attestation on the same effective
    /// execution contract. Without its remapping wrapper a Darwin Cargo
    /// build can still run, but may embed the unique sandbox path.
    pub fn deterministic_cache_eligible(&self, action: &Action) -> bool {
        !self.policy.is_hermit()
            && action.cache_policy() == CachePolicy::Deterministic
            && matches!(action.execution_mode(), ExecutionMode::Sealed)
            && (!action.env().contains_key("ANNEAL_CARGO_REMAP_BUILD_ROOT")
                || (crate::rustc_cache::is_eligible(action) && self.rustc_wrapper().is_some()))
    }

    fn rustc_wrapper(&self) -> Option<&PathBuf> {
        self.rustc_wrapper
            .get_or_init(crate::rustc_cache::resolve_wrapper_binary)
            .as_ref()
    }

    fn unguarded_cargo_state(&self, action: &Action) -> bool {
        action.has_interleaved_mutation()
            && crate::rustc_cache::is_eligible(action)
            && self.rustc_wrapper().is_none()
    }

    fn compiler_session(
        &self,
        action: &Action,
        prepared: &staging::PreparedSandbox,
        reuse: Reuse,
        artifacts: Option<crate::test_artifacts::Artifacts>,
    ) -> Option<crate::rustc_cache::RustcCacheSession> {
        if self.policy.is_hermit() || !crate::rustc_cache::is_eligible(action) {
            return None;
        }
        let host_cwd = fs::canonicalize(&prepared.cwd).unwrap_or_else(|_| prepared.cwd.clone());
        let guest_cwd = sandbox::guest_cwd_for(&prepared.root, &prepared.cwd);
        crate::rustc_cache::start_session(
            action,
            self.rustc_wrapper()?.clone(),
            &host_cwd,
            &guest_cwd,
            prepared.unique_root && guest_cwd == host_cwd,
            self.rustc_cache_enabled
                && reuse != Reuse::Cold
                && self.admission.local == Minimum::Declared,
            self.machine_jobs,
            self.store.clone(),
            self.guard.clone(),
            if self.admission.remote == Minimum::Declared
                && self.admission.local == Minimum::Declared
                && reuse != Reuse::Cold
            {
                // Compiler entries have no signed action evidence protocol.
                self.remote
                    .as_ref()
                    .filter(|r| !r.config().require_signed_evidence())
                    .cloned()
            } else {
                None
            },
            self.require_enforced,
            artifacts,
            std::sync::Arc::clone(&self.rustc_cache_stats),
        )
    }

    fn reuse_vendor(&self, action: &Action, reuse: Reuse) -> bool {
        self.warm_reuse
            && !self.retain_sandboxes
            && reuse == Reuse::IfAvailable
            && crate::test_vendor::enabled(action)
    }

    fn prepare_sandbox(
        &self,
        action: &Action,
        root: PathBuf,
        reuse: Reuse,
        reuse_sources: bool,
    ) -> Result<(staging::PreparedSandbox, Duration), ExecError> {
        let started = Instant::now();
        if root.exists() {
            anneal_store::remove_dir_all_resilient(&root)?;
        }
        let snapshots = self.store.snapshots();
        let owner = action.state_owner().filter(|owner| match reuse {
            Reuse::Cold | Reuse::CompilerOnly => false,
            Reuse::Required => true,
            Reuse::IfAvailable => owner
                .paths
                .iter()
                .any(|path| snapshots.has(&snapshot_slot_key(&owner.key, path))),
        });
        let fresh_inputs = Self::private_test(action)
            || crate::test_compile::selected(action)
            || owner.is_some_and(|state| state.access == StateAccess::Mutate);
        let prepared = staging::prepare_at(
            &self.guard,
            action,
            root,
            fresh_inputs,
            self.reuse_vendor(action, reuse),
            reuse_sources,
        )?;
        let t_materialize = started.elapsed();

        for state in action.read_states().chain(owner) {
            for path in &state.paths {
                let slot = snapshot_slot_key(&state.key, path);
                let restored =
                    snapshots.restore(self.store.cas(), &slot, &prepared.cwd.join(path))?;
                if !restored && (state.access == StateAccess::Read || reuse != Reuse::IfAvailable) {
                    return Err(ExecError::VerificationFailed {
                        action: action.name().to_owned(),
                        reason: format!("missing snapshot for {}", path.display()),
                    });
                }
            }
        }
        Ok((prepared, t_materialize))
    }

    fn run_prepared(
        &self,
        action: &Action,
        prepared: &staging::PreparedSandbox,
        reuse: Reuse,
        artifacts: Option<crate::test_artifacts::Artifacts>,
        command: &[String],
    ) -> Result<crate::process::CommandOutput, ExecError> {
        let session = self.compiler_session(action, prepared, reuse, artifacts.clone());
        if self.machine_jobs.is_some()
            && crate::rustc_cache::is_eligible(action)
            && session
                .as_ref()
                .and_then(|s| s.mount().socket.as_ref())
                .is_none()
        {
            return Err(std::io::Error::other(
                "--machine-jobs requires anneal-rustc-wrapper and a working local compiler socket for Cargo actions",
            ).into());
        }
        let mut output = run_command(
            action,
            &SandboxSpec {
                command,
                mode: action.execution_mode(),
                root: &prepared.root,
                cwd: &prepared.cwd,
                tree_mounts: &prepared.tree_mounts,
                home: &prepared.home,
                tmp: &prepared.tmp,
                env: action.env(),
                rustc_cache: session.as_ref().map(|session| session.mount()),
                artifact_mount: artifacts.as_ref().and_then(|a| a.mount()),
            },
            #[cfg(target_os = "macos")]
            crate::rustc_cache::is_eligible(action)
                .then(|| self.guard.cargo_writer_stdin())
                .transpose()?,
        )?;
        // Cargo test reports both compiler and test failures as nonzero.
        // A failed permit is an infrastructure error, never a test verdict.
        if session.as_ref().is_some_and(|s| s.permit_failed()) {
            return Err(io::Error::other("could not acquire a compiler permit").into());
        }
        crate::cargo_artifacts::collect(
            action,
            command,
            &prepared.root,
            &prepared.cwd,
            &mut output,
        );
        if output.exit_code == 0 {
            if let Some(session) = session {
                session.share_outputs(self.store.cas(), &self.rustc_cache_stats);
            }
        }
        Ok(output)
    }

    fn private_test(action: &Action) -> bool {
        action.is_test()
            && action.has_interleaved_mutation()
            && crate::rustc_cache::is_eligible(action)
    }

    // Only the managed target directory is eligible. Never expose warm
    // sources, scratch directories or the mutable tree itself to a test.
    fn seed_test(&self, action: &Action, prepared: &staging::PreparedSandbox) -> io::Result<bool> {
        let key = warm_dir_key(action);
        let warm = self.guard.warm(&key);
        let txn = warm.lock();
        let Recovered::Clean(manifest) = self.store.load_warm_manifest(&key)? else {
            return Ok(false);
        };
        let cwd = txn.warm_dir().join(action.working_directory());
        let mut inputs = Vec::new();
        for input in action
            .inputs()
            .values()
            .filter(|i| !staging::mount_tree(action, i))
        {
            let InputSource::Blob(d) = &input.source else {
                return Ok(false);
            };
            let Some(old) = manifest.entry(&input.path) else {
                return Ok(false);
            };
            let source = cwd.join(&input.path);
            if input.writable
                || input.kind == ArtifactKind::Tree
                || old.digest != *d
                || !old.matches_file(&source)
            {
                return Ok(false);
            }
            inputs.push((
                prepared.cwd.join(&input.path),
                fs::metadata(source)?.modified()?,
            ));
        }
        if manifest.iter().count() != inputs.len() {
            return Ok(false);
        }
        warm::copy_private(&cwd.join("target"), &prepared.cwd.join("target"))?;
        for (path, modified) in inputs {
            fs::File::open(path)?.set_modified(modified)?;
        }
        Ok(true)
    }

    fn run_core(
        &self,
        action: &Action,
        root: RunRoot,
        reuse: Reuse,
        save_owner: bool,
    ) -> Result<ActionResult, ExecError> {
        let started = Instant::now();
        let (reuse, save_owner) = if self.unguarded_cargo_state(action) {
            if matches!(reuse, Reuse::CompilerOnly | Reuse::Required) {
                return Err(ExecError::VerificationFailed {
                    action: action.name().to_owned(),
                    reason: "Cargo state reuse requires anneal-rustc-wrapper for procedural macro tracking".to_owned(),
                });
            }
            (Reuse::Cold, false)
        } else {
            (reuse, save_owner)
        };
        let compile = (reuse == Reuse::IfAvailable
            && self.warm_reuse
            && !self.retain_sandboxes
            && crate::test_compile::selected(action)
            && crate::rustc_cache::is_eligible(action)
            && self.rustc_wrapper().is_some()
            && !action
                .inputs()
                .values()
                .any(|i| i.path.starts_with("target") || i.writable))
        .then(|| action.without_run_arguments("--no-run"));
        let warm = compile
            .as_ref()
            .map(|c| self.guard.warm(&crate::test_compile::key(c)));
        let txn = warm.as_ref().map(|w| w.lock());
        let (root, unique) = match (&warm, root) {
            (Some(w), _) => (
                self.store
                    .sandboxes_root()
                    .join(format!("test-{}", w.key())),
                false,
            ),
            (None, RunRoot::Unique(key)) => (self.sandbox_root(&key), true),
            (None, RunRoot::Named(path)) => (path, false),
        };
        let private = Self::private_test(action);
        let save_owner = save_owner && !private;
        // Private tests never restore or save owner snapshots. As with
        // ordinary runs, clear abandoned sandboxes before staging inputs.
        let restore = if private { Reuse::Cold } else { reuse };
        let (prepared, t_materialize) =
            self.prepare_sandbox(action, root, restore, compile.is_some())?;
        let mut sandbox = TransientSandbox {
            executor: self,
            prepared,
        };
        if private
            && self.warm_reuse
            && cfg!(target_os = "linux")
            && matches!(reuse, Reuse::IfAvailable | Reuse::Required)
        {
            match self.seed_test(action, &sandbox.prepared) {
                Ok(true) => {}
                _ if reuse == Reuse::Required => {
                    return Err(ExecError::VerificationFailed {
                        action: action.name().to_owned(),
                        reason: "no matching private Cargo test seed".into(),
                    });
                }
                // A mismatched manifest leaves the new sandbox pristine.
                Ok(false) => {}
                // Discard partial copies or partially restored timestamps.
                Err(_) => {
                    let root = sandbox.prepared.root.clone();
                    drop(sandbox);
                    let (prepared, _) = self.prepare_sandbox(action, root, Reuse::Cold, false)?;
                    sandbox = TransientSandbox {
                        executor: self,
                        prepared,
                    };
                }
            }
        }
        sandbox.prepared.unique_root = unique;
        let prepared = &sandbox.prepared;
        let t_restore = started.elapsed() - t_materialize;

        let run_start = Instant::now();
        let mut cargo_compile = Duration::ZERO;
        let mut cargo_test = Duration::ZERO;
        let mut direct_test = false;
        let (cmd_out, test_compile) = if let (Some(compile), Some(txn)) = (&compile, &txn) {
            let launch = self.rustc_wrapper().and_then(|wrapper| {
                crate::test_launch::Launch::plan(self.store.cas(), action, wrapper)
            });
            let mut captured = false;
            let (output, status) = crate::test_compile::run(
                &self.guard,
                txn,
                compile,
                action,
                &prepared.cwd,
                launch.is_some(),
                |step, artifacts| {
                    let start = Instant::now();
                    let compiling = std::ptr::eq(step, compile);
                    let command = match &launch {
                        Some(plan) if compiling => &plan.compile,
                        Some(plan) if captured => &plan.run,
                        // Linked case switches already require just one Cargo call.
                        _ => step.command(),
                    };
                    let mut result =
                        self.run_prepared(step, prepared, reuse, artifacts, command)?;
                    if compiling {
                        cargo_compile += start.elapsed();
                        if launch.is_some() && result.exit_code == 0 {
                            crate::test_launch::Launch::verify_capture(&prepared.tmp)?;
                            captured = true;
                        }
                    } else {
                        cargo_test = start.elapsed();
                        direct_test = captured;
                        if direct_test && result.exit_code != 0 {
                            // Match Cargo's test failure exit code, including signals.
                            result.exit_code = 101;
                        }
                    }
                    Ok(result)
                },
            )?;
            (output, Some(status))
        } else {
            (
                self.run_prepared(action, prepared, reuse, None, action.command())?,
                None,
            )
        };
        let t_run = run_start.elapsed();

        let (exit_code, test_exit_code, failure_output) = if action.is_test() {
            (0, Some(cmd_out.exit_code), None)
        } else {
            (cmd_out.exit_code, None, cmd_out.failure_output)
        };

        let mut t_capture = Duration::ZERO;
        let mut t_save = Duration::ZERO;
        let outputs = if exit_code == 0 {
            let capture_start = Instant::now();
            let mut captured = if action.is_test() && cmd_out.exit_code != 0 {
                BTreeMap::new()
            } else {
                staging::capture(self.store.cas(), action, prepared, false)?
            };
            if action.is_test() {
                let combined = combine_test_stdio(&cmd_out.stdout, &cmd_out.stderr);
                let digest = self.store.cas().put(&combined)?;
                captured.insert(crate::TEST_RESULT_OUTPUT.to_owned(), digest);
            }
            t_capture = capture_start.elapsed();
            if save_owner {
                let save_start = Instant::now();
                if let Some(owner) = action.state_owner() {
                    let is_produce = owner.access == StateAccess::Produce;
                    for path in &owner.paths {
                        let slot = snapshot_slot_key(&owner.key, path);
                        let saved = self.store.snapshots().save(
                            self.store.cas(),
                            &slot,
                            &prepared.cwd.join(path),
                        )?;
                        if !saved && is_produce {
                            self.store
                                .snapshots()
                                .save_absent(self.store.cas(), &slot)?;
                        }
                    }
                }
                t_save = save_start.elapsed();
            }
            captured
        } else {
            // Failed actions: no captured outputs, no snapshot saved.
            BTreeMap::new()
        };

        let teardown_start = Instant::now();
        drop(sandbox);
        let t_teardown = teardown_start.elapsed();

        if let Some(sink) = &self.timings {
            sink.lock().unwrap().push(PhaseTimings {
                action: action.name().to_owned(),
                materialize: t_materialize,
                restore: t_restore,
                run: t_run,
                capture: t_capture,
                save: t_save,
                test_compile: test_compile.map(|s| s.state),
                test_fallback: test_compile.and_then(|s| s.fallback),
                direct_test,
                cargo_compile,
                cargo_test,
                teardown: t_teardown,
                total: started.elapsed(),
            });
        }

        let provenance = (exit_code == 0).then(|| self.provenance_for(action));
        Ok(ActionResult {
            exit_code,
            test_exit_code,
            outputs,
            cache_hit: false,
            remote_cache_hit: false,
            provenance,
            skipped_dependency: None,
            failure_output,
        })
    }

    /// The sandbox root for an action: a **unique** path per run, including for
    /// snapshot actions. A snapshot is restored from the immutable store into this
    /// private directory, so snapshot-*consuming* actions sharing one key never share a
    /// working directory and can run concurrently (the owner-ordering edge in
    /// [`build_edges`] guarantees the snapshot exists first). The cold-vs-warm
    /// reproducibility comparison uses a stable, caller-named path via
    /// [`LocalExecutor::run_uncached`] instead, so it is unaffected.
    ///
    /// The name includes the pid + a process-local nonce, so neither concurrent threads
    /// nor concurrent `anneal` processes collide on a sandbox path.
    fn sandbox_root(&self, key: &Digest) -> PathBuf {
        let nonce = SANDBOX_COUNTER.fetch_add(1, Ordering::Relaxed);
        // Include the pid so two `anneal` processes never collide on a sandbox path. (The
        // workspace lock already serializes mutating commands; this is cheap
        // defense-in-depth, and what makes relaxing that lock safe later.)
        self.store.sandboxes_root().join(format!(
            "{}-{}-{}",
            &key.to_hex()[..16],
            std::process::id(),
            nonce
        ))
    }

    /// Run a snapshot-owner action against a **persistent warm working tree** (§5).
    /// Reuse it in place when a committed manifest exists (sync only changed inputs, keep
    /// `target/` warm, no restore, no teardown); otherwise cold-populate it (wipe →
    /// materialize all inputs → restore the last good snapshot). The snapshot is still
    /// saved to the CAS (when `save` — i.e. the snapshot is *shared*, §5.8.1) so consumers
    /// and other machines can restore it; a *private* snapshot skips the per-build save and
    /// lives only in the warm dir. Same-key owners serialize on the store's per-key
    /// transaction handle (`anneal-store::WorkspaceGuard::warm`).
    fn run_warm(
        &self,
        action: &Action,
        save: bool,
        reuse: Reuse,
    ) -> Result<ActionResult, ExecError> {
        let started = Instant::now();
        let owner = action
            .state_owner()
            .expect("run_warm is only called for state owners (Produce/Mutate)");
        if Self::private_test(action) {
            return self.run_core(action, RunRoot::Unique(action_digest(action)), reuse, false);
        }
        let verify = self.checks_macro_inputs(action) && reuse == Reuse::IfAvailable;
        if self.unguarded_cargo_state(action) {
            if verify {
                return Err(ExecError::VerificationFailed {
                    action: action.name().to_owned(),
                    reason: "checking macro inputs requires anneal-rustc-wrapper".to_owned(),
                });
            }
            return self.run_core(action, RunRoot::Unique(action_digest(action)), reuse, false);
        }
        let wkey = warm_dir_key(action);

        // Same-warm-key owners share one warm dir; serialize on it (different keys run free).
        // The transaction handle holds the key's mutex for the whole BEGIN→COMMIT span.
        let warm = self.guard.warm(&wkey);
        let txn = warm.lock();
        let warm_dir = txn.warm_dir();

        // The desired declared inputs as path -> digest (the action is already resolved).
        // Tree inputs expand to their regular-file entries so warm sync reconciles them
        // with per-file mtime fidelity.
        let mut layout = warm::TreeLayout::default();
        let mut desired: BTreeMap<PathBuf, Digest> = BTreeMap::new();
        let mut writable_inputs: BTreeSet<PathBuf> = BTreeSet::new();
        let mut executable_inputs: BTreeSet<PathBuf> = BTreeSet::new();
        for input in action.inputs().values() {
            let InputSource::Blob(d) = &input.source else {
                continue;
            };
            match input.kind {
                ArtifactKind::File | ArtifactKind::Executable => {
                    desired.insert(input.path.clone(), *d);
                    if input.writable {
                        writable_inputs.insert(input.path.clone());
                    }
                    if input.kind == ArtifactKind::Executable {
                        executable_inputs.insert(input.path.clone());
                    }
                }
                ArtifactKind::Tree if staging::mount_tree(action, input) => continue,
                ArtifactKind::Tree => {
                    use anneal_snapshot::tree::{decode_manifest, TreeEntryKind};
                    layout.directory(&input.path);
                    for entry in decode_manifest(self.store.cas(), d)? {
                        let rel = input.path.join(entry.path);
                        match entry.kind {
                            TreeEntryKind::Dir => layout.directory(&rel),
                            TreeEntryKind::Symlink(target) => layout.link(rel, target),
                            TreeEntryKind::File { digest, executable } => {
                                if input.writable {
                                    writable_inputs.insert(rel.clone());
                                }
                                if executable {
                                    layout.executable(&rel);
                                    executable_inputs.insert(rel.clone());
                                }
                                desired.insert(rel, digest);
                            }
                        }
                    }
                }
            }
        }

        // Reuse iff a committed manifest exists AND the working tree is present.
        let baseline = match reuse {
            Reuse::Cold | Reuse::CompilerOnly => None,
            _ => match self.store.load_warm_manifest(&wkey)? {
                Recovered::Clean(old) if warm_dir.is_dir() => Some(old),
                Recovered::Degraded { value: old, note } if warm_dir.is_dir() => {
                    eprintln!("note: warm tree {wkey} recovered degraded: {note}");
                    Some(old)
                }
                _ if reuse == Reuse::Required => {
                    return Err(ExecError::VerificationFailed {
                        action: action.name().to_owned(),
                        reason: "no committed warm tree for this action".to_owned(),
                    })
                }
                _ => None,
            },
        };
        let tree_layout = layout.digest();
        let baseline = baseline.filter(|old| {
            old.tree_layout() == tree_layout
                && layout.intact(
                    &warm_dir,
                    action.working_directory(),
                    desired
                        .keys()
                        .chain(old.iter().map(|(path, _)| path))
                        .chain(action.outputs().values()),
                )
        });
        if reuse == Reuse::Required && baseline.is_none() {
            return Err(ExecError::VerificationFailed {
                action: action.name().to_owned(),
                reason: "staged tree layout changed or drifted".to_owned(),
            });
        }
        let reuse = if verify && baseline.is_none() {
            eprintln!(
                "macro inputs: establishing clean baseline for {}",
                action.name()
            );
            Reuse::Cold
        } else {
            reuse
        };
        // BEGIN the transaction: clear the commit record before mutating.
        txn.begin()?;

        // Input-only reuse has no mutable outputs. Never ask a guest
        // program to remember or enumerate what its predecessor wrote.
        let baseline = baseline.filter(|_| {
            !owner.paths.is_empty()
                || warm::retain_inputs(
                    &warm_dir,
                    action
                        .inputs()
                        .values()
                        .filter(|input| !staging::mount_tree(action, input))
                        .map(|input| input.path.as_path()),
                )
                .is_ok()
        });
        if reuse == Reuse::Required && baseline.is_none() {
            return Err(ExecError::VerificationFailed {
                action: action.name().to_owned(),
                reason: "could not reset warm inputs".to_owned(),
            });
        }
        let t_materialize;
        let mut t_restore = Duration::ZERO;
        let prepared = if let Some(old) = &baseline {
            // Reuse: keep state dirs and unchanged sources in place; refresh only scratch.
            let m = Instant::now();
            let _ = fs::remove_dir_all(warm_dir.join(".home"));
            let _ = fs::remove_dir_all(warm_dir.join(".tmp"));
            let prepared = staging::layout(&self.guard, action, warm_dir.clone())?;
            warm::sync_with_executables(
                self.store.cas(),
                &prepared.cwd,
                old,
                &desired,
                &writable_inputs,
                &executable_inputs,
            )?;
            t_materialize = m.elapsed();
            prepared
        } else {
            // Cold-populate: wipe, materialize all inputs, restore Read states + owner state.
            let m = Instant::now();
            let (prepared, materialize) = self.prepare_sandbox(action, warm_dir, reuse, false)?;
            t_materialize = materialize;
            t_restore = m.elapsed() - materialize;
            prepared
        };

        // Record the inputs as staged. Recording after the command would
        // associate a tool's edits with the original input digests.
        let record_start = Instant::now();
        let staged = WarmManifest::record(action.name(), &prepared.cwd, &desired)?
            .with_tree_layout(tree_layout);
        let record_time = record_start.elapsed();
        let run_start = Instant::now();
        let cmd_out = self.run_prepared(action, &prepared, reuse, None, action.command())?;
        let mut t_run = run_start.elapsed();

        let (exit_code, test_exit_code, failure_output) = if action.is_test() {
            (0, Some(cmd_out.exit_code), None)
        } else {
            (cmd_out.exit_code, None, cmd_out.failure_output)
        };

        let mut t_capture = Duration::ZERO;
        let mut t_save = Duration::ZERO;
        let outputs = if exit_code == 0 {
            let c = Instant::now();
            let mut captured = if action.is_test() && cmd_out.exit_code != 0 {
                BTreeMap::new()
            } else {
                staging::capture(
                    self.store.cas(),
                    action,
                    &prepared,
                    !verify && reuse == Reuse::IfAvailable,
                )?
            };
            if action.is_test() {
                let combined = combine_test_stdio(&cmd_out.stdout, &cmd_out.stderr);
                let digest = self.store.cas().put(&combined)?;
                captured.insert(crate::TEST_RESULT_OUTPUT.to_owned(), digest);
            }
            t_capture = c.elapsed();
            if let Some(old) = baseline.as_ref().filter(|_| verify && !action.is_test()) {
                let started_check = Instant::now();
                let (clean, _) =
                    self.prepare_sandbox(action, prepared.root.clone(), Reuse::Cold, false)?;
                let output =
                    self.run_prepared(action, &clean, Reuse::Cold, None, action.command())?;
                let cold = if output.exit_code == 0 {
                    Ok(staging::capture(self.store.cas(), action, &clean, false)?)
                } else {
                    Err(format!(
                        "clean build exited with {}: {}",
                        output.exit_code,
                        output.failure_output.unwrap_or_default()
                    ))
                };
                if let Err(error) =
                    crate::verify::check_macro_outputs(action, old, &desired, &captured, cold)
                {
                    self.guard.actions().remove_entry(&action_digest(action))?;
                    return Err(error);
                }
                eprintln!(
                    "macro inputs: warm and clean outputs match for {}",
                    action.name()
                );
                t_run += started_check.elapsed();
            }
            let s = Instant::now();
            if save {
                let is_produce = owner.access == StateAccess::Produce;
                for path in &owner.paths {
                    let slot = snapshot_slot_key(&owner.key, path);
                    let saved = self.store.snapshots().save(
                        self.store.cas(),
                        &slot,
                        &prepared.cwd.join(path),
                    )?;
                    if !saved && is_produce {
                        self.store
                            .snapshots()
                            .save_absent(self.store.cas(), &slot)?;
                    }
                }
            }
            t_save = s.elapsed();
            txn.commit(&staged)?;
            t_save += record_time;
            captured
        } else {
            // Failed build: leave the manifest absent → next run cold-populates. No teardown.
            BTreeMap::new()
        };

        if let Some(sink) = &self.timings {
            sink.lock().unwrap().push(PhaseTimings {
                action: action.name().to_owned(),
                materialize: t_materialize,
                restore: t_restore,
                run: t_run,
                capture: t_capture,
                save: t_save,
                test_compile: None,
                test_fallback: None,
                direct_test: false,
                cargo_compile: Duration::ZERO,
                cargo_test: Duration::ZERO,
                teardown: Duration::ZERO,
                total: started.elapsed(),
            });
        }

        let provenance = (exit_code == 0).then(|| self.provenance_for(action));
        Ok(ActionResult {
            exit_code,
            test_exit_code,
            outputs,
            cache_hit: false,
            remote_cache_hit: false,
            provenance,
            skipped_dependency: None,
            failure_output,
        })
    }

    /// The result of an in-process builtin (`oci_image`, `zip_extract`) that
    /// produces its single output directly into the CAS.
    fn builtin_result(
        &self,
        action: &Action,
        out_name: String,
        outcome: Result<Digest, String>,
    ) -> ActionResult {
        let (exit_code, outputs, failure_output) = match outcome {
            Ok(digest) => (0, BTreeMap::from([(out_name, digest)]), None),
            Err(msg) => (1, BTreeMap::new(), Some(msg)),
        };
        ActionResult {
            exit_code,
            test_exit_code: None,
            outputs,
            cache_hit: false,
            remote_cache_hit: false,
            provenance: Some(self.provenance_for(action)),
            skipped_dependency: None,
            failure_output,
        }
    }

    /// Run an action **outside the action cache**, in a caller-named sandbox, with
    /// explicit snapshot restore/save. With both off, bypass the compiler cache as
    /// well. A restore-only verification run requires its owner snapshot to exist.
    pub fn run_uncached(
        &self,
        action: &Action,
        sandbox_name: &str,
        restore: bool,
        save: bool,
    ) -> Result<ActionResult, ExecError> {
        guard_valid(action)?;
        guard_resolved(action)?;
        self.check_enforcement_floor(action)?;
        let prepared_action = self.effective_action(action)?;
        let action = prepared_action.as_ref();
        let root = self.store.sandboxes_root().join(sandbox_name);
        let reuse = match (restore, save) {
            (false, false) => Reuse::Cold,
            (false, true) => Reuse::CompilerOnly,
            (true, false) => Reuse::Required,
            (true, true) => Reuse::IfAvailable,
        };
        let _permit = self.action_permit()?;
        self.run_core(action, RunRoot::Named(root), reuse, save)
    }

    /// Run (or cache-hit) a tool query: a sealed, network-denied, output-less action
    /// whose **stdout is the result** (DESIGN.md §3.6, spiked here).
    ///
    /// Differences from [`Executor::execute`], each load-bearing:
    /// - **stdout/stderr are piped, not nulled.** stdout is the query's output and is
    ///   stored in the CAS under [`QUERY_STDOUT`]; stderr rides along into the error
    ///   on failure. Both pipes are drained on threads while waiting, so a query
    ///   emitting more than a pipe buffer (cargo metadata is megabytes) can't deadlock.
    /// - **The sandbox root is stable per query *identity*** (command/env/toolchains/
    ///   working dir — not inputs), because tools embed absolute paths in stdout and
    ///   byte-stable output across input edits is the early-cutoff keystone. Same-
    ///   identity runs serialize on a per-identity lock; the root is wiped and
    ///   re-materialized each run (queries have no warm state by construction).
    /// - **Cache entries are namespaced** (`anneal-query-v2`) and store the stdout
    ///   blob digest; a hit reads the blob back from the CAS.
    pub fn run_query(&self, spec: &QuerySpec) -> Result<QueryResult, ExecError> {
        let action = spec.action();
        guard_valid(action)?;
        guard_resolved(action)?;
        self.check_enforcement_floor(action)?;
        let prepared_action = self.effective_action(action)?;
        let action = prepared_action.as_ref();

        let queries_root = self.store.queries_root();
        let key = query_key(action, &queries_root);
        // Query stdout has no independent validation record yet. A stricter
        // local policy therefore always evaluates it from scratch.
        let query_cache = self.admission.local == Minimum::Declared
            && !self.policy.is_hermit()
            && !self.quarantined(&key, action)?;
        let mut query_claim = None;
        if query_cache
            && !self.recheck_cache
            && !anneal_store::challenge::sample(&key, self.admission.sample_percent)
        {
            let lookup_query = || -> io::Result<Option<Vec<u8>>> {
                if let Some(stored) = self.store.actions().lookup(&key)? {
                    if let Some(digest) = stored.outputs.get(QUERY_STDOUT) {
                        if let Some(stdout) = self.cached_bytes(digest)? {
                            return Ok(Some(stdout));
                        }
                        // Keep the mapping for conflict detection during repair.
                    }
                }
                Ok(None)
            };
            if let Some(stdout) = lookup_query()? {
                return Ok(QueryResult {
                    stdout,
                    cache_hit: true,
                });
            }
            // Acquire the cross-process producer claim before taking the
            // per-identity local lock so waiting peers never block local work.
            let claim = self
                .guard
                .claim_producer_for_action(&key, &key, CLAIM_WAIT_TIMEOUT, is_cancelled, || true)
                .ok();
            if is_cancelled() {
                return Err(ExecError::Cancelled);
            }
            if let Some(stdout) = lookup_query()? {
                return Ok(QueryResult {
                    stdout,
                    cache_hit: true,
                });
            }
            query_claim = claim;
        }
        let identity = query_identity(action);
        let lock = self.store.key_lock(&identity);
        let _guard = lock.lock().unwrap();

        let root = queries_root.join(&identity.to_hex()[..16]);
        if root.exists() {
            anneal_store::remove_dir_all_resilient(&root)?;
        }
        let prepared = staging::prepare_at(&self.guard, action, root, false, false, false)?;

        let sandbox = TransientSandbox {
            executor: self,
            prepared,
        };
        let prepared = &sandbox.prepared;
        let sandbox_spec = SandboxSpec {
            command: action.command(),
            mode: action.execution_mode(),
            root: &prepared.root,
            cwd: &prepared.cwd,
            tree_mounts: &prepared.tree_mounts,
            home: &prepared.home,
            tmp: &prepared.tmp,
            env: action.env(),
            rustc_cache: None,
            artifact_mount: None,
        };
        let sandbox::PreparedCommand {
            mut cmd,
            _accounts,
            _service_sock_dir,
            _tmp,
        } = sandbox::build_command(action, &sandbox_spec).map_err(ExecError::Sandbox)?;
        isolate_process_group(&mut cmd);
        cmd.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().map_err(ExecError::Spawn)?;

        let stdout_pipe = child.stdout.take().expect("stdout was piped above");
        let stderr_pipe = child.stderr.take().expect("stderr was piped above");
        let stdout_thread = thread::spawn(move || drain(stdout_pipe));
        let stderr_thread = thread::spawn(move || drain(stderr_pipe));

        let status = wait_with_timeout(&mut child, action.timeout_ms())?;
        let stdout = stdout_thread.join().unwrap_or_default();
        let stderr = stderr_thread.join().unwrap_or_default();
        let exit_code = status.code().unwrap_or(-1);

        drop(sandbox);

        if exit_code != 0 {
            return Err(ExecError::QueryFailed {
                name: action.name().to_owned(),
                exit_code,
                stderr_tail: tail(&stderr),
            });
        }

        if query_cache {
            let digest = self.store.cas().put(&stdout)?;
            self.publish_local(
                action,
                &key,
                &StoredResult {
                    exit_code: 0,
                    test_exit_code: None,
                    outputs: BTreeMap::from([(QUERY_STDOUT.to_owned(), digest)]),
                    provenance: Some(self.provenance_for(action)),
                },
            )?;
        }
        drop(query_claim);
        Ok(QueryResult {
            stdout,
            cache_hit: false,
        })
    }

    /// Run the **warm-reuse** path for `action` **outside the action cache**, for the
    /// correctness-neutral verifier. `fresh = true` rebuilds from scratch without the
    /// owner snapshot or compiler cache, retaining required read states; `fresh = false`
    /// reuses the existing warm dir (in-place sync of changed inputs). Both build at the
    /// *same* per-key warm path, so a cold-vs-warm output comparison isolates the sync —
    /// the backstop for the mtime-based under-rebuild hazard (`docs/sandboxing.md` §5.5).
    /// The snapshot is not saved (`save = false`); the commit manifest is still written, so
    /// a following reuse run sees the prior state.
    pub fn run_warm_uncached(
        &self,
        action: &Action,
        fresh: bool,
    ) -> Result<ActionResult, ExecError> {
        let reuse = if fresh {
            Reuse::Cold
        } else {
            Reuse::IfAvailable
        };
        self.run_warm_for_verification(action, reuse)
    }

    pub(crate) fn run_warm_for_verification(
        &self,
        action: &Action,
        reuse: Reuse,
    ) -> Result<ActionResult, ExecError> {
        guard_valid(action)?;
        guard_resolved(action)?;
        self.check_enforcement_floor(action)?;
        let prepared_action = self.effective_action(action)?;
        let action = prepared_action.as_ref();
        if action.state_owner().is_none() {
            return Err(ExecError::VerificationFailed {
                action: action.name().to_owned(),
                reason: "warm reuse requires a state owner".to_owned(),
            });
        }
        let _permit = self.action_permit()?;
        self.run_warm(action, false, reuse)
    }
}

/// The analysis-time query capability, as seen by `RuleContext`: the engine
/// is the one party that can run a query. The inherent [`LocalExecutor::run_query`]
/// keeps its rich `ExecError`; the contract surface renders it.
impl QueryRunner for LocalExecutor {
    fn prepare_source(
        &self,
        actions: &[Action],
        producer: &str,
        output: &str,
    ) -> Result<Digest, QueryError> {
        let results = self
            .execute_graph(actions)
            .map_err(|e| QueryError(e.to_string()))?;
        let mut tree = None;
        for (action, result) in actions.iter().zip(results) {
            if !result.success() {
                return Err(QueryError(format!(
                    "{} failed (exit {}): {}",
                    action.name(),
                    result.exit_code,
                    result.failure_output.unwrap_or_default()
                )));
            }
            if action.name() == producer {
                tree = result.outputs.get(output).copied();
            }
        }
        tree.ok_or_else(|| QueryError(format!("{producer} did not produce source tree {output}")))
    }

    fn run_query(&self, spec: &QuerySpec) -> Result<QueryResult, QueryError> {
        self.run_query(spec).map_err(|e| QueryError(e.to_string()))
    }
}

impl Executor for LocalExecutor {
    fn execute(&self, action: &Action) -> Result<ActionResult, ExecError> {
        if is_cancelled() {
            return Err(ExecError::Cancelled);
        }
        guard_valid(action)?;
        guard_resolved(action)?;
        self.check_enforcement_floor(action)?;

        let prepared_action = self.effective_action(action)?;
        let action = prepared_action.as_ref();
        // Fixed-output (FOD) fetches are cached by their *output* hash, not their inputs,
        // and verified against the pin — a different execution path entirely (§FOD).
        if let CachePolicy::FixedOutput { expected } = action.cache_policy() {
            return self.run_fixed_output(action, expected);
        }

        let key = action_digest(action);
        let owner = action.state_owner();
        let is_produce = matches!(owner.map(|s| s.access), Some(StateAccess::Produce));
        let eligible = self.deterministic_cache_eligible(action);
        let quarantined = eligible && self.quarantined(&key, action)?;
        let mut cacheable = eligible && !quarantined;
        let challengeable = cacheable
            && !action.is_test()
            && !action.outputs().contains_key(crate::TEST_RESULT_OUTPUT);
        let recheck = challengeable && self.recheck_cache;
        let sample =
            challengeable && anneal_store::challenge::sample(&key, self.admission.sample_percent);
        let mut challenge = None;
        let mut cold = quarantined || recheck || self.policy.is_hermit();
        let warm_eligible = self.warm_reuse && owner.is_some() && !cold;
        // A fresh Produce action still supplies its downstream Read consumers.
        let save_owner = owner.is_some() && (is_produce || !warm_eligible);

        let verify_macros = self.checks_macro_inputs(action);
        let mut producer_claim = None;
        let retry = self.rerun_tests
            && (action.is_test() || action.outputs().contains_key(crate::TEST_RESULT_OUTPUT));
        if cacheable && !verify_macros && !retry && !cold {
            // Coalesce cold deterministic work across checkouts — including
            // deterministic `command_test`, split Cargo `test-run`, `Read`,
            // `Mutate`, and shared `Produce` actions — while never waiting for
            // a peer while holding a machine permit or a warm-state lock.
            // Non-cacheable actions, quarantined keys, macro verification, and
            // explicit test retries (`--rerun`/`--failed`) bypass this block.
            let claim_spec = self.action_claim_key(action, &key).map(|ck| (ck, key));
            let wants_provenance_check = action.config().axes().exec_mode
                == anneal_core::ExecMode::Hermetic
                || self.require_enforced;
            let ready = || {
                if let Some(o) = owner.filter(|_| is_produce) {
                    for path in &o.paths {
                        let slot = snapshot_slot_key(&o.key, path);
                        if !self.store.snapshots().has(&slot) {
                            return false;
                        }
                    }
                }
                if wants_provenance_check {
                    let Ok(Some(stored)) = self.store.actions().lookup(&key) else {
                        return false;
                    };
                    if !self.provenance_acceptable(action, stored.provenance.as_ref()) {
                        return false;
                    }
                }
                true
            };
            match self.lookup_or_claim(claim_spec, ready, || {
                let Some(stored) = self.store.actions().lookup(&key)? else {
                    return Ok(None);
                };
                if !complete_result(action, &stored) {
                    // A torn or pre-verdict entry was never a valid result
                    // for this contract. Avoid comparing it to the repair.
                    self.guard.actions().discard_incomplete(&key, &stored)?;
                    return Ok(None);
                }
                let provenance_ok = self.provenance_acceptable(action, stored.provenance.as_ref());
                if provenance_ok
                    && self.admits(action, &key, &stored, false)?
                    && self.outputs_present(action, &stored.outputs)?
                {
                    if let Some(o) = owner.filter(|_| is_produce) {
                        for path in &o.paths {
                            let slot = snapshot_slot_key(&o.key, path);
                            if !self.store.snapshots().has_verified(self.cas(), &slot)? {
                                return Ok(None);
                            }
                        }
                    }
                    self.store
                        .actions()
                        .touch_if_older(&key, std::time::Duration::from_secs(86_400));
                    return Ok(Some(stored));
                }
                Ok(None)
            })? {
                LocalLookup::Hit(hit) if sample => {
                    challenge = Some(hit.stored());
                    cold = true;
                }
                LocalLookup::Hit(hit) => return Ok(hit),
                LocalLookup::Miss(claim) => producer_claim = claim,
            }

            // Local miss: consult remote cache for actions that do not need to
            // materialize a local `Produce` snapshot slot.
            if !cold && !is_produce {
                if let Some(remote) = &self.remote {
                    match remote.fetch_action_inner(
                        &key,
                        action,
                        self.store.cas(),
                        None,
                        self.require_enforced,
                        |entry| self.admits(action, &key, entry, true),
                    ) {
                        Ok(Some(stored)) => {
                            if self.admission.local != Minimum::Declared
                                || self.admission.remote != Minimum::Declared
                            {
                                self.verify_outputs(action, &stored.outputs)?;
                            }
                            if sample {
                                // A sampled remote mapping must never be visible
                                // locally until the independent build succeeds.
                                challenge = Some(stored);
                                cold = true;
                            } else {
                                self.publish_local(action, &key, &stored)?;
                                return Ok(ActionResult::cached(stored, true));
                            }
                        }
                        Ok(None) => {}
                        Err(msg) => {
                            // A conflict may have arrived after the local miss.
                            if remote.is_key_quarantined(&key) {
                                self.mark_family(action, &key)?;
                                cacheable = false;
                                cold = true;
                            }
                            eprintln!(
                                "warning: remote cache fetch failed for {} ({msg}); falling back to local execution",
                                action.name()
                            );
                        }
                    }
                }
            }
        }

        // A rejected hit must not return through a warm snapshot or a
        // nested compiler cache. Required upstream state is still mounted.
        cold |= self.admission.local != Minimum::Declared;
        let permit = self.action_permit()?;
        let verify_bytes =
            self.admission.local != Minimum::Declared || recheck || challenge.is_some();
        // Cold sandbox preparation verifies each private input while
        // materializing it, before any command can run. Only inputs that
        // bypass that path need a separate CAS preflight. In particular,
        // a Linux mount verifies a derived tree, not the backing CAS files.
        if verify_bytes {
            let internal = action.oci_spec().is_some() || action.zip_extract_spec().is_some();
            for input in action.inputs().values() {
                if !internal && cold && !staging::mount_tree(action, input) {
                    continue;
                }
                if let InputSource::Blob(digest) = &input.source {
                    self.verify_artifact(digest, input.kind)?;
                }
            }
        }
        let result = if let Some(spec) = action.oci_spec() {
            let out_name = action
                .outputs()
                .keys()
                .next()
                .cloned()
                .expect("validated oci_image has one output");
            self.builtin_result(
                action,
                out_name,
                crate::oci::build_oci_image(spec, action, self.store.cas()),
            )
        } else if let Some(spec) = action.zip_extract_spec() {
            let out_name = action
                .outputs()
                .keys()
                .next()
                .cloned()
                .expect("validated zip_extract has one output");
            self.builtin_result(
                action,
                out_name,
                crate::zip_extract::extract_zip_tree(spec, action, self.store.cas()),
            )
        } else if cold {
            self.run_core(action, RunRoot::Unique(key), Reuse::Cold, is_produce)?
        } else if verify_macros && (!warm_eligible || action.is_test()) {
            self.run_core(action, RunRoot::Unique(key), Reuse::Cold, false)?
        } else if warm_eligible {
            self.run_warm(action, save_owner, Reuse::IfAvailable)?
        } else {
            let root = RunRoot::Unique(key);
            self.run_core(action, root, Reuse::IfAvailable, save_owner)?
        };

        drop(permit);
        // A fresh capture can deduplicate against an existing CAS object.
        // Verify those bytes even when no result mapping will be admitted.
        if verify_bytes && result.success() {
            self.verify_outputs(action, &result.outputs)?;
        }
        // A broken wrapper connection can also fail before the server sees
        // the request. Do not publish failed compile-and-test invocations.
        let failed_compilation_or_test = result.test_exit_code.is_some_and(|c| c != 0)
            && crate::rustc_cache::is_eligible(action);
        if result.exit_code == 0 && cacheable && !failed_compilation_or_test {
            let stored = result.stored();
            if let Some(previous) = challenge {
                if let Some(reason) = anneal_store::detect_conflict(&previous, &stored) {
                    self.guard
                        .actions()
                        .quarantine(&key, &previous, &stored, reason.clone())?;
                    self.mark_family(action, &key)?;
                    return Err(ExecError::VerificationFailed {
                        action: action.name().into(),
                        reason: format!("cache conflict, quarantined {key}: {reason}"),
                    });
                }
            }
            if self.admits(action, &key, &stored, false)? {
                self.publish_local(action, &key, &stored)?;
            } else if let Err(e) = self.guard.actions().check_without_insert(&key, &stored) {
                if anneal_store::is_quarantine_error(&e) {
                    self.mark_family(action, &key)?;
                }
                return Err(e.into());
            }
            drop(producer_claim);
            if let Some(remote) = &self.remote {
                if !self.admits(action, &key, &stored, true)? {
                    return Ok(result);
                }
                if !verify_bytes && self.admission.remote != Minimum::Declared {
                    self.verify_outputs(action, &stored.outputs)?;
                }
                if let Err(msg) = remote.upload_action(&key, action, &stored, self.store.cas()) {
                    if remote.is_key_quarantined(&key) {
                        self.mark_family(action, &key)?;
                        return Err(ExecError::VerificationFailed {
                            action: action.name().to_owned(),
                            reason: msg,
                        });
                    }
                    eprintln!(
                        "warning: remote cache upload failed for {} ({msg})",
                        action.name()
                    );
                }
            }
        }
        Ok(result)
    }
}

/// Missing outputs and test verdicts must never turn a torn cache record
/// into a green check. A failed test captures only its diagnostic stream.
pub(crate) fn complete_result(action: &Action, stored: &StoredResult) -> bool {
    if stored.exit_code != 0 || stored.test_exit_code.is_some() != action.is_test() {
        return false;
    }
    let test = crate::TEST_RESULT_OUTPUT;
    if action.is_test() && !stored.outputs.contains_key(test) {
        return false;
    }
    if stored.test_exit_code.is_some_and(|c| c != 0) {
        return stored.outputs.len() == 1 && !crate::rustc_cache::is_eligible(action);
    }
    let extra = usize::from(action.is_test() && !action.outputs().contains_key(test));
    stored.outputs.len() == action.outputs().len() + extra
        && action
            .outputs()
            .keys()
            .all(|name| stored.outputs.contains_key(name))
}

fn combine_test_stdio(stdout: &[u8], stderr: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(stdout.len() + stderr.len() + 1);
    out.extend_from_slice(stdout);
    if !stdout.is_empty() && !stderr.is_empty() && !stdout.ends_with(b"\n") {
        out.push(b'\n');
    }
    out.extend_from_slice(stderr);
    out
}

fn guard_valid(action: &Action) -> Result<(), ExecError> {
    action.validate().map_err(ExecError::InvalidAction)
}

/// A single action must be fully resolved (every input a concrete blob); Output
/// references are resolved by `execute_graph` first.
fn guard_resolved(action: &Action) -> Result<(), ExecError> {
    for input in action.inputs().values() {
        if let InputSource::Output { action: a, name } = &input.source {
            return Err(ExecError::UnresolvedInput {
                action: a.clone(),
                output: name.clone(),
            });
        }
    }
    Ok(())
}
