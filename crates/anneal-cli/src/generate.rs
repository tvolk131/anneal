//! `anneal gen [--check|--watch]`: refresh the generated copies that native
//! editors and tools read, only when asked. Ordinary builds keep reading
//! outputs from the store and never write the checkout.
//!
//! A watch reacts to Git-visible content edits, waits for them to settle,
//! and ignores every path gen itself may write, so its own updates never
//! schedule another run. No workspace or store lock is held between runs.
use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anneal_core::Configuration;

use crate::{config, freshness, materialize, settings};

#[derive(clap::Args)]
pub(crate) struct Args {
    /// A configured [[materialize]] consumer. Omit for every entry.
    target: Option<String>,
    /// Report fresh and stale copies without writing; exit 1 if any is stale.
    #[arg(long)]
    check: bool,
    /// Regenerate after Git-visible source edits settle (Ctrl-C to stop).
    #[arg(long)]
    watch: bool,
    /// Quiet period an edit must hold before a watch regenerates.
    #[arg(long, default_value_t = 300, requires = "watch", value_parser = clap::value_parser!(u64).range(0..=60000))]
    debounce_ms: u64,
    /// Milliseconds between content scans while watching.
    #[arg(long, default_value_t = 500, requires = "watch", value_parser = clap::value_parser!(u64).range(50..=60000))]
    interval_ms: u64,
    /// Stop a watch after this many runs and return the last status.
    #[arg(long, requires = "watch")]
    max_runs: Option<std::num::NonZeroUsize>,
}

pub(crate) fn run(
    root: &Path,
    cfg: &Configuration,
    flags: &config::ConfigArgs,
    args: &Args,
) -> Result<i32, String> {
    if !args.watch {
        let opts = options(root, cfg, flags)?;
        return materialize::generate(args.target.as_deref(), args.check, cfg, root, &opts);
    }
    watch(root, cfg, flags, args)
}

// Resolve settings for every run so a watch follows anneal.toml edits.
fn options(
    root: &Path,
    cfg: &Configuration,
    flags: &config::ConfigArgs,
) -> Result<config::ExecOptions, String> {
    let resolved = settings::resolve(root, flags, cfg)?;
    config::build_exec_options(flags, &resolved)
}

fn watch(
    root: &Path,
    cfg: &Configuration,
    flags: &config::ConfigArgs,
    args: &Args,
) -> Result<i32, String> {
    let mut remaining = args.max_runs.map(|n| n.get());
    let mut owned = options(root, cfg, flags)
        .and_then(|opts| materialize::owned_paths(root, &opts))
        .unwrap_or_default();
    let mut previous: Option<freshness::Snapshot> = None;
    loop {
        if anneal_exec::is_cancelled() {
            return Ok(130);
        }
        // A transient failure (a Git lock during a checkout) skips one scan.
        let Some(mut current) = scan(root, &owned, previous.is_none())? else {
            if sleep(args.interval_ms) {
                return Ok(130);
            }
            continue;
        };
        if previous.as_ref() != Some(&current) {
            // Debounce: an editor save, a formatter or a branch switch is
            // usually several writes. Run once they stop, or after a bounded
            // wait so a file that never settles cannot starve generation.
            if previous.is_some() {
                for _ in 0..MAX_SETTLE_SCANS {
                    if sleep(args.debounce_ms) {
                        return Ok(130);
                    }
                    match scan(root, &owned, false)? {
                        Some(next) if next == current => break,
                        Some(next) => current = next,
                        None => {}
                    }
                }
            }
            // The snapshot is taken before the run, so an edit made while
            // generating schedules another run instead of being absorbed.
            previous = Some(current);
            let result = options(root, cfg, flags).and_then(|opts| {
                let code =
                    materialize::generate(args.target.as_deref(), args.check, cfg, root, &opts);
                // Newly owned copies must not look like source edits.
                if let Ok(paths) = materialize::owned_paths(root, &opts) {
                    owned = paths;
                }
                code
            });
            if anneal_exec::is_cancelled() {
                return Ok(130);
            }
            let code = result.unwrap_or_else(|message| {
                eprintln!("error: {message}");
                2
            });
            std::io::stdout().flush().map_err(|e| e.to_string())?;
            if let Some(n) = &mut remaining {
                *n -= 1;
                if *n == 0 {
                    return Ok(code);
                }
            }
            // Compare later scans with the same exclusions as this one.
            previous = previous.map(|snapshot| without(snapshot, &owned));
            eprintln!("watching for source edits (Ctrl-C to stop)");
        }
        if sleep(args.interval_ms) {
            return Ok(130);
        }
    }
}

const MAX_SETTLE_SCANS: usize = 20;

fn scan(
    root: &Path,
    owned: &BTreeSet<PathBuf>,
    first: bool,
) -> Result<Option<freshness::Snapshot>, String> {
    match freshness::capture(root) {
        Some(snapshot) => Ok(Some(without(snapshot, owned))),
        None if first => Err("gen --watch requires a readable Git workspace within snapshot bounds (25,000 files, 256 MiB). Run anneal gen directly for other workspaces".into()),
        None => Ok(None),
    }
}

fn without(mut snapshot: freshness::Snapshot, owned: &BTreeSet<PathBuf>) -> freshness::Snapshot {
    snapshot.retain(|path, _| !owned.contains(Path::new(path)));
    snapshot
}

/// Sleep in short slices; true if interrupted.
fn sleep(ms: u64) -> bool {
    let mut left = ms;
    while left > 0 {
        if anneal_exec::is_cancelled() {
            return true;
        }
        let step = left.min(50);
        std::thread::sleep(Duration::from_millis(step));
        left -= step;
    }
    anneal_exec::is_cancelled()
}
