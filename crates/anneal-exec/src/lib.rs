//! `anneal-exec` — the execution kernel (§7).
//!
//! A deep module. Its public surface is essentially one method —
//! [`Executor::execute`] — which turns an [`anneal_action::Action`] into an [`ActionResult`].
//! Everything about *how* an action runs is hidden behind that interface. The
//! *what* — the action spec and its cache identity — lives in `anneal-action`;
//! the *have we already run this* — persisted results — lives in
//! `anneal-store`. This crate is the how, split into private concerns:
//!
//! | module        | concern                | answers                         |
//! |---------------|------------------------|---------------------------------|
//! | `executor`    | orchestration + cache  | *what runs, and is it cached?*  |
//! | `scheduler`   | parallel DAG runner    | *in what order do actions run?* |
//! | `staging`     | CAS ↔ sandbox (§3.4)   | *where do the bytes go?*        |
//! | `sandbox`     | OS isolation (§7.3)    | *what is the action allowed to do?* |
//! | `process`     | subprocess + signals   | *how are child trees run/killed?* |
//! | `warm`        | warm-tree reuse (§5)   | *how does native tool state survive?* |
//! | `remote`      | HTTP remote cache      | *how are promotable blobs shared?* |
//!
//! A caller of `execute` never names the sandbox or staging; the only
//! knob that reaches them is the action's `execution_mode` — data on the
//! action, not an API.
//!
//! ## Scope
//!
//! Local execution only ([`LocalExecutor`]); `Executor` is a trait so a future
//! `RemoteExecutor` slots in without changing callers (§7.1). Linux `sealed` mode
//! uses `bubblewrap` for strict filesystem visibility and default network denial.
//! macOS `sealed` mode uses `sandbox-exec` for a Seatbelt filesystem/network
//! policy, but strict Linux-style namespace hermeticity still requires running on
//! Linux.
//! The precise sealed-mode contract lives in `docs/sandbox-contract.md`.

mod admission;
pub use admission::Admission;
mod budget;
/// Structured collection of Cargo unit-test executables from JSON messages.
mod cargo_artifacts;
/// Demand-driven pruning: which actions an operation may run (backward
/// reachability from demanded outputs over the scheduler's edge set).
mod demand;
mod error;
mod executor;
pub mod hermit;
pub mod normalize;
mod policy;
pub use policy::ExecutionPolicy;
/// Native fixed-output downloads (§FOD): the executor fetches pinned blobs
/// in-process (rustls + embedded Mozilla roots) — no curl, no sandbox, no
/// host trust configuration. See the module docs for the trust argument.
mod fetch;
/// Materializing routed files into the working tree (`anneal materialize`):
/// the manifest-tracked bridge from CAS outputs to what native tools (cargo
/// run, rust-analyzer) can see. Not part of the [`Executor`] deep module — a
/// user-facing surface of its own, so it stays a public module rather than
/// flat re-exports. (Distinct from the private `staging`, which stages
/// action *inputs* into sandboxes and captures outputs back into the CAS.)
pub mod materialize;
/// Built-in daemonless deterministic OCI image packager.
mod oci;
mod process;
pub use process::diagnosis as failure_diagnosis;
/// Tool queries (DESIGN.md §3.6, spiked): sealed, network-denied, stdout-captured
/// actions whose output feeds analysis. See the module docs for the sandbox-root
/// stability contract.
mod query;
mod reclaim;
/// Content-addressed remote cache client (`docs/proposals/remote-cache.md`).
mod remote;
/// Read-only machine-wide resource observability, host pressure, and recovery hints.
pub mod resources;
/// Parent-side Unix-socket RPC server for `anneal-rustc-wrapper` (`RUSTC_WRAPPER`).
mod rustc_cache;
mod sandbox;
mod sandbox_files;
mod scheduler;
mod staging;
mod test_artifacts;
mod test_compile;
mod test_dependencies;
mod test_launch;
mod test_sources;
mod test_vendor;
/// Trust plumbing (DESIGN.md §2.4, §2.8): enforcement grades, computed cache
/// tiers, and cache-entry provenance.
mod trust;
mod verify;
/// The warm-sandbox sync engine (docs/sandboxing.md §5), wired into the executor's
/// snapshot-owner path via `LocalExecutor::warm_reuse`.
mod warm;
/// Built-in deterministic pure-Rust `.zip` extractor and inspector.
mod zip_extract;

pub use cargo_artifacts::MARKER as CARGO_UNIT_ARTIFACTS_MARKER;
pub use demand::{demanded, Terminal, TEST_RESULT_OUTPUT};
pub use error::{ExecError, SandboxError};
pub use executor::{ActionResult, Executor, LocalExecutor, PhaseTimings};
pub use fetch::FetchError;
pub use process::{install_signal_handlers, is_cancelled, run_host_check};
pub use remote::{RemoteCache, RemoteCacheBackend, RemoteCacheConfig, RemoteCacheStats};
pub use rustc_cache::{is_eligible as uses_rustc_wrapper, resolve_wrapper_binary, RustcCacheStats};
pub use sandbox::probe_sandbox;
pub use trust::compute_tier;
pub use verify::{
    prime_snapshot, verify_correctness_neutral, verify_warm_neutral, NeutralityReport,
};
pub use zip_extract::inspect_zip;

// The stored trust vocabulary lives in `anneal-store` (it is what cache entries
// persist); re-exported here so downstream crates see one vocabulary.
pub use anneal_snapshot::tree;
pub use anneal_store::{CacheTier, EnforcementGrade, Provenance};
