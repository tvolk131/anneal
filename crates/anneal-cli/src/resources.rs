//! Machine-wide execution observability (`anneal resources [--json]`).
//!
//! Reports active jobs, FIFO waiters, slot utilization across the `action` and
//! `rustc` pools, host CPU/RAM/disk headroom, lock/crash-recovery status, and
//! actionable hints without creating a store or mutating workspace state.

use std::env;
use std::path::{Path, PathBuf};

use crate::config::ConfigArgs;
use anneal_exec::resources::inspect;

/// CLI arguments for `anneal resources` (aliases: `jobs`, `agents`).
#[derive(Debug, Clone, Copy, Default, clap::Args)]
pub struct Args {
    /// Emit machine-readable version 1 JSON output.
    #[arg(long)]
    pub json: bool,
}

/// Resolve the same performance profile and slot limit as a real build.
pub fn run(root: &Path, config: &ConfigArgs, args: &Args) -> Result<i32, String> {
    if !root.is_dir() {
        return Err(format!("missing workspace directory {}", root.display()));
    }
    let settings = crate::settings::resolve(root, config, &crate::config::build_config(config)?)?;
    let configured = settings.machine_jobs().map(|jobs| jobs.get());
    let (store, local, shared) = resolve_store_paths(root, config.store_dir.as_deref());
    let snapshot = inspect(&store, &local, shared, configured);
    if args.json {
        println!("{}", snapshot.to_json());
    } else {
        print!("{}", snapshot.format_human());
    }
    Ok(0)
}

/// Resolve `(store_root, local_root, shared_store)` read-only using the same
/// precedence as `config::open_workspace_store` without creating directories.
fn resolve_store_paths(root: &Path, store_dir_override: Option<&Path>) -> (PathBuf, PathBuf, bool) {
    let explicit = store_dir_override.map(Path::to_path_buf).or_else(|| {
        env::var_os("ANNEAL_STORE_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    });

    if let Some(dir) = explicit {
        if dir
            .to_str()
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("local"))
        {
            return (
                root.join(".anneal/store"),
                root.join(".anneal/local"),
                false,
            );
        }
        return (dir, root.join(".anneal/local"), true);
    }

    if let Some(shared) = crate::config::default_shared_store_dir() {
        return (shared, root.join(".anneal/local"), true);
    }

    (
        root.join(".anneal/store"),
        root.join(".anneal/local"),
        false,
    )
}
