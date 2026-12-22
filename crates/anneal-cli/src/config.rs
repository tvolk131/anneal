//! Universal configuration axis flags and runtime execution options.

use std::path::PathBuf;

use anneal_core::{
    AxisValues, Configuration, Coverage, DebugInfo, ExecMode, Lto, OptLevel, Platform, Sanitizer,
};
use anneal_exec::RemoteCacheConfig;
use clap::Args;

/// The universal configuration axes and runtime options, selectable per
/// invocation. Each is global so it can appear before or after the subcommand.
#[derive(Args)]
pub struct ConfigArgs {
    /// Execution policy for sealed actions (default standard, or ANNEAL_EXECUTION_POLICY).
    #[arg(long, global = true, value_parser = ["standard", "normalized", "hermit"])]
    pub execution_policy: Option<String>,
    /// Rebuild cacheable products and queries cold to check for result conflicts.
    #[arg(long, global = true)]
    pub recheck_cache: bool,
    /// Workspace root (defaults to the current directory).
    #[arg(long, global = true, value_name = "DIR")]
    pub workspace_root: Option<PathBuf>,
    /// Target platform triple. Defaults to a host placeholder.
    #[arg(long, global = true, value_name = "TRIPLE")]
    pub platform: Option<String>,
    /// `debug` | `release` | `release-with-debuginfo`.
    #[arg(long, global = true, value_name = "LEVEL")]
    pub opt_level: Option<String>,
    /// `off` | `thin` | `full`.
    #[arg(long, global = true, value_name = "MODE")]
    pub lto: Option<String>,
    /// `none` | `line-tables-only` | `full`.
    #[arg(long, global = true, value_name = "LEVEL")]
    pub debug_info: Option<String>,
    /// `none` | `address` | `thread` | `memory` | `undefined`.
    #[arg(long, global = true, value_name = "KIND")]
    pub sanitizer: Option<String>,
    /// `on` | `off`.
    #[arg(long, global = true, value_name = "STATE")]
    pub coverage: Option<String>,
    /// `incremental` | `hermetic`. Incremental actions may use
    /// warm interleaved tool state (fast, machine-local results); hermetic
    /// actions may not (cold and state-isolated, with promotable provenance).
    /// Default: incremental — the dev loop.
    /// CI passes `--exec-mode hermetic` (with `--require-enforced`).
    #[arg(long, global = true, value_name = "MODE")]
    pub exec_mode: Option<String>,
    #[arg(
        long,
        global = true,
        help = "Check incremental builds with explicit macro inputs against clean outputs (ANNEAL_VERIFY_MACRO_INPUTS=1, automatic with CI=true)"
    )]
    pub verify_macro_inputs: bool,
    /// Keep TARGET (and its transitive dependents) in incremental mode with warm
    /// state even when the working tree is clean. Repeatable.
    #[arg(
        long = "incremental",
        global = true,
        value_name = "TARGET",
        conflicts_with = "exec_mode"
    )]
    pub incremental_targets: Vec<String>,
    #[command(flatten)]
    pub preferences: crate::settings::Flags,
    /// Max actions to run concurrently. Defaults to the machine's parallelism.
    /// Scheduling-only — it never affects cache keys or results.
    #[arg(long, global = true, value_name = "N")]
    pub jobs: Option<usize>,
    /// Shared action and rustc budgets across workspaces using this store.
    /// Use the same limit in each process (ANNEAL_MACHINE_JOBS).
    #[arg(long, global = true, value_name = "N")]
    pub machine_jobs: Option<std::num::NonZeroUsize>,
    /// Fail sealed execution on any platform whose sandbox enforcement is below
    /// `enforced` (Linux namespaces), instead of silently degrading — the
    /// mandatory CI posture. macOS Seatbelt is `loud-best-effort`,
    /// so this flag fails sealed actions on macOS by design.
    #[arg(long, global = true)]
    pub require_enforced: bool,
    /// Remote cache endpoint (or set `ANNEAL_REMOTE_CACHE`): an HTTP cache URL
    /// (`https://...`), `gha` (auto-reads GitHub Actions `ACTIONS_RESULTS_URL` +
    /// `ACTIONS_RUNTIME_TOKEN`), or `gha+<url>` for a custom GHA Cache v2 URL.
    /// Only `Promotable` entries are uploaded; all downloaded blobs are SHA-256
    /// verified before entering the local CAS.
    #[arg(long, global = true, value_name = "URL|gha")]
    pub remote_cache: Option<String>,
    /// Optional namespace prefix for the remote cache (or set `ANNEAL_REMOTE_CACHE_NAMESPACE`).
    #[arg(long, global = true, value_name = "NAME")]
    pub remote_cache_namespace: Option<String>,
    /// Download hits from the remote cache without uploading new results.
    #[arg(long, global = true)]
    pub remote_cache_read_only: bool,
    /// Explicitly opt in to discovering toolchains from the host `PATH`
    /// (or set `ANNEAL_HOST_TOOLCHAINS=1`). Host-probed actions are capped at
    /// `Local` cache tier and rejected under `--require-enforced`.
    #[arg(long, global = true)]
    pub host_toolchains: bool,
    /// Shared content-addressed store directory (or set `ANNEAL_STORE_DIR`).
    /// Defaults to `~/Library/Caches/anneal/store` (macOS) or
    /// `$XDG_CACHE_HOME/anneal/store` (Linux) paired with per-repo
    /// `<workspace>/.anneal/local/`. Pass `local` to keep `store/` inside
    /// `<workspace>/.anneal/`.
    #[arg(long, global = true, value_name = "DIR|local")]
    pub store_dir: Option<PathBuf>,
    /// Show individual cached fetches, build phase timings, and full test failure logs.
    #[arg(short, long, global = true)]
    pub verbose: bool,
}

/// Execution-level runtime options (scheduling, trust floor, toolchains, remote cache).
#[derive(Clone)]
pub struct ExecOptions {
    pub admission: anneal_exec::Admission,
    pub execution_policy: anneal_exec::ExecutionPolicy,
    pub recheck_cache: bool,
    pub test: crate::test_options::TestOptions,
    pub auto_maintenance: bool,
    pub maintenance: Result<anneal_store::MaintenancePolicy, String>,
    pub cargo_tests: anneal_rules::CargoTestOptions,
    pub machine_jobs: Option<std::num::NonZeroUsize>,
    pub json: bool,
    pub explain: bool,
    pub verify_macro_inputs: bool,
    pub jobs: Option<usize>,
    pub require_enforced: bool,
    pub auto_cone: bool,
    pub incremental_targets: Vec<String>,
    pub host_toolchains: bool,
    pub verbose: bool,
    pub store_dir: Option<PathBuf>,
    pub remote_cache: Option<RemoteCacheConfig>,
}

impl ConfigArgs {
    fn policy_name(&self) -> Result<String, String> {
        if let Some(name) = &self.execution_policy {
            return Ok(name.clone());
        }
        match std::env::var("ANNEAL_EXECUTION_POLICY") {
            Ok(name) => Ok(name),
            Err(std::env::VarError::NotPresent) => Ok("standard".into()),
            Err(_) => Err("ANNEAL_EXECUTION_POLICY must be valid UTF-8".into()),
        }
    }

    pub fn resolve_policy(&self) -> Result<anneal_exec::ExecutionPolicy, String> {
        let policy = anneal_exec::ExecutionPolicy::resolve(&self.policy_name()?)?;
        if policy.is_hermit()
            && (self.host_toolchains
                || self.verify_macro_inputs
                || !self.incremental_targets.is_empty()
                || self.exec_mode.as_deref().map(parse_exec_mode).transpose()?
                    == Some(ExecMode::Incremental))
        {
            return Err("hermit requires pinned toolchains and hermetic execution without incremental state".into());
        }
        Ok(policy)
    }
}

// Key material stays outside the checkout, command line and configuration
// reports. Reject malformed explicit settings instead of silently weakening
// the transport policy. The file holds a public key ID and 32 random bytes
// encoded as lowercase hex. The hex string is the HMAC key.
fn evidence_key(var: &str) -> Result<Option<(String, String)>, String> {
    use std::io::Read;
    let Some(path) = std::env::var_os(var) else {
        return Ok(None);
    };
    let path = std::path::Path::new(&path);
    if !path.is_absolute() || !path.is_file() {
        return Err(format!("{var} requires an absolute path to a key file"));
    }
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(256).read_to_string(&mut text))
        .map_err(|_| format!("cannot read {var} key file"))?;
    let invalid = || format!("{var} requires id:64-lowercase-hex-digits");
    let (id, key) = text
        .trim_end_matches(['\r', '\n'])
        .split_once(':')
        .ok_or_else(invalid)?;
    if text.len() >= 256
        || id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        || key.len() != 64
        || !key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(invalid());
    }
    Ok(Some((id.to_owned(), key.to_owned())))
}

fn remote_evidence(mut cfg: RemoteCacheConfig, policy: &str) -> Result<RemoteCacheConfig, String> {
    cfg = cfg.with_execution_policy(policy);
    if let Some((id, key)) = evidence_key("ANNEAL_REMOTE_SIGNING_KEY_FILE")? {
        cfg = cfg.with_signing_key(id, key);
    }
    if let Some((id, key)) = evidence_key("ANNEAL_REMOTE_VERIFY_KEY_FILE")? {
        cfg = cfg
            .with_trusted_key(id, key)
            .with_require_signed_evidence(true);
    }
    match std::env::var("ANNEAL_REMOTE_TRUST_VALIDATION").as_deref() {
        Ok("1") if cfg.require_signed_evidence() => cfg = cfg.with_trust_remote_validation(true),
        Ok("1") => {
            return Err(
                "ANNEAL_REMOTE_TRUST_VALIDATION=1 requires ANNEAL_REMOTE_VERIFY_KEY_FILE".into(),
            )
        }
        Ok("0") | Err(std::env::VarError::NotPresent) => {}
        _ => return Err("ANNEAL_REMOTE_TRUST_VALIDATION must be 0 or 1".into()),
    }
    Ok(cfg)
}

pub fn build_exec_options(
    args: &ConfigArgs,
    settings: &crate::settings::Resolved,
) -> Result<ExecOptions, String> {
    if args.verify_macro_inputs
        && args.exec_mode.as_deref().map(parse_exec_mode).transpose()? == Some(ExecMode::Hermetic)
    {
        return Err("--verify-macro-inputs requires incremental Cargo state".to_owned());
    }
    let verify_macro_inputs = args.verify_macro_inputs
        || match std::env::var("ANNEAL_VERIFY_MACRO_INPUTS").as_deref() {
            Ok("1") => true,
            Ok("0") => false,
            Err(std::env::VarError::NotPresent) => std::env::var("CI")
                .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true")),
            _ => return Err("ANNEAL_VERIFY_MACRO_INPUTS must be 0 or 1".to_owned()),
        };
    let url = args
        .remote_cache
        .clone()
        .or_else(|| std::env::var("ANNEAL_REMOTE_CACHE").ok())
        .filter(|s| !s.trim().is_empty());
    let remote_cache = match url {
        Some(spec) => {
            let trimmed = spec.trim();
            let mut cfg = if trimmed.eq_ignore_ascii_case("gha") {
                RemoteCacheConfig::from_github_actions_env()?
            } else if let Some(custom_url) = trimmed
                .strip_prefix("gha+")
                .or_else(|| trimmed.strip_prefix("GHA+"))
            {
                let token = std::env::var("ANNEAL_REMOTE_CACHE_TOKEN")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        std::env::var("ACTIONS_RUNTIME_TOKEN")
                            .ok()
                            .filter(|s| !s.trim().is_empty())
                    })
                    .unwrap_or_default();
                RemoteCacheConfig::github_actions(custom_url, token)
            } else {
                let mut c = RemoteCacheConfig::new(trimmed);
                c.bearer_token = std::env::var("ANNEAL_REMOTE_CACHE_TOKEN")
                    .ok()
                    .filter(|s| !s.trim().is_empty());
                c
            };
            cfg.namespace = args
                .remote_cache_namespace
                .clone()
                .or_else(|| std::env::var("ANNEAL_REMOTE_CACHE_NAMESPACE").ok())
                .filter(|s| !s.trim().is_empty());
            cfg.read_only = args.remote_cache_read_only;
            Some(remote_evidence(cfg, &args.policy_name()?)?)
        }
        None => None,
    };
    let execution_policy = args.resolve_policy()?;
    let hermit = execution_policy.is_hermit();
    Ok(ExecOptions {
        admission: settings.admission()?,
        execution_policy,
        recheck_cache: args.recheck_cache,
        test: Default::default(),
        auto_maintenance: true,
        machine_jobs: settings.machine_jobs(),
        cargo_tests: settings.cargo_tests(),
        maintenance: settings.maintenance(),
        json: false,
        explain: false,
        verify_macro_inputs,
        jobs: settings.jobs(),
        require_enforced: args.require_enforced || hermit,
        auto_cone: !hermit
            && args.exec_mode.is_none()
            && (!args.verify_macro_inputs || !args.incremental_targets.is_empty()),
        incremental_targets: args.incremental_targets.clone(),
        host_toolchains: args.host_toolchains,
        verbose: args.verbose,
        store_dir: args.store_dir.clone(),
        remote_cache,
    })
}

/// Open the workspace's [`anneal_store::Store`]:
///
/// 1. Explicit `--store-dir` flag or `ANNEAL_STORE_DIR` env var:
///    - `"local"` → single-root `<workspace>/.anneal/`
///    - any other path → split `<path>` + `<workspace>/.anneal/local/`
/// 2. Default: machine-wide shared store (`~/Library/Caches/anneal/store` on
///    macOS, `$XDG_CACHE_HOME/anneal/store` or `~/.cache/anneal/store` on
///    Linux) paired with `<workspace>/.anneal/local/`, falling back to
///    `<workspace>/.anneal/` if `HOME` is unset or the user cache dir is
///    unwritable.
pub fn open_workspace_store(
    root: &std::path::Path,
    store_dir_override: Option<&std::path::Path>,
) -> Result<anneal_store::Store, String> {
    let explicit = store_dir_override
        .map(std::path::Path::to_path_buf)
        .or_else(|| {
            std::env::var_os("ANNEAL_STORE_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        });

    if let Some(dir) = explicit {
        if dir
            .to_str()
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("local"))
        {
            return anneal_store::Store::open(root.join(".anneal"))
                .map_err(|e| format!("opening .anneal store: {e}"));
        }
        return anneal_store::Store::open_split(dir, root.join(".anneal/local"))
            .map_err(|e| format!("opening split .anneal store: {e}"));
    }

    if let Some(shared) = default_shared_store_dir() {
        match anneal_store::Store::open_split(&shared, root.join(".anneal/local")) {
            Ok(store) => return Ok(store),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
                ) =>
            {
                // Sandboxed or read-only HOME (e.g. minimal CI container): fall back
                // cleanly to a repo-local `.anneal/` store.
            }
            Err(e) => {
                return Err(format!("opening shared store `{}`: {e}", shared.display()));
            }
        }
    }

    anneal_store::Store::open(root.join(".anneal"))
        .map_err(|e| format!("opening .anneal store: {e}"))
}

pub(crate) fn default_shared_store_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
        Some(PathBuf::from(home).join("Library/Caches/anneal/store"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(xdg).join("anneal/store"));
        }
        let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
        Some(PathBuf::from(home).join(".cache/anneal/store"))
    }
}

/// Build a [`Configuration`] from the axis selectors, defaulting to the host config.
pub fn build_config(args: &ConfigArgs) -> Result<Configuration, String> {
    let mut axes = AxisValues::default();
    if let Some(s) = &args.opt_level {
        axes.opt_level = parse_opt_level(s)?;
    }
    if let Some(s) = &args.lto {
        axes.lto = parse_lto(s)?;
    }
    if let Some(s) = &args.debug_info {
        axes.debug_info = parse_debug_info(s)?;
    }
    if let Some(s) = &args.sanitizer {
        axes.sanitizer = parse_sanitizer(s)?;
    }
    if let Some(s) = &args.coverage {
        axes.coverage = parse_coverage(s)?;
    }
    if let Some(s) = &args.exec_mode {
        axes.exec_mode = parse_exec_mode(s)?;
    }
    if args.policy_name()? == "hermit" {
        axes.exec_mode = ExecMode::Hermetic;
    }
    let platform = match &args.platform {
        Some(triple) => Platform::new(triple.clone(), triple.clone()),
        None => Platform::new("host", "host"),
    };
    Ok(Configuration::new(platform, axes))
}

fn norm(s: &str) -> String {
    s.trim().replace('-', "_")
}

fn parse_exec_mode(s: &str) -> Result<ExecMode, String> {
    match norm(s).as_str() {
        "incremental" => Ok(ExecMode::Incremental),
        "hermetic" => Ok(ExecMode::Hermetic),
        other => Err(format!("invalid --exec-mode {other:?}")),
    }
}

fn parse_opt_level(s: &str) -> Result<OptLevel, String> {
    match norm(s).as_str() {
        "debug" => Ok(OptLevel::Debug),
        "release" => Ok(OptLevel::Release),
        "release_with_debuginfo" => Ok(OptLevel::ReleaseWithDebugInfo),
        other => Err(format!("invalid --opt-level {other:?}")),
    }
}

fn parse_lto(s: &str) -> Result<Lto, String> {
    match norm(s).as_str() {
        "off" => Ok(Lto::Off),
        "thin" => Ok(Lto::Thin),
        "full" => Ok(Lto::Full),
        other => Err(format!("invalid --lto {other:?}")),
    }
}

fn parse_debug_info(s: &str) -> Result<DebugInfo, String> {
    match norm(s).as_str() {
        "none" => Ok(DebugInfo::None),
        "line_tables_only" => Ok(DebugInfo::LineTablesOnly),
        "full" => Ok(DebugInfo::Full),
        other => Err(format!("invalid --debug-info {other:?}")),
    }
}

fn parse_sanitizer(s: &str) -> Result<Sanitizer, String> {
    match norm(s).as_str() {
        "none" => Ok(Sanitizer::None),
        "address" => Ok(Sanitizer::Address),
        "thread" => Ok(Sanitizer::Thread),
        "memory" => Ok(Sanitizer::Memory),
        "undefined" => Ok(Sanitizer::Undefined),
        other => Err(format!("invalid --sanitizer {other:?}")),
    }
}

fn parse_coverage(s: &str) -> Result<Coverage, String> {
    match norm(s).as_str() {
        "on" => Ok(Coverage::On),
        "off" => Ok(Coverage::Off),
        other => Err(format!("invalid --coverage {other:?}")),
    }
}
