//! Repeat a fixed verification scope on Git-visible content changes. The
//! snapshot is taken before verification so edits during a run are not lost.
use super::{Request, Selection};
use crate::{config, freshness, settings};
use anneal_core::Configuration;
use std::{io::Write, path::Path, time::Duration};

#[derive(clap::Args)]
pub(crate) struct Args {
    /// Target or pattern to verify on every change, including reversions.
    #[arg(required_unless_present = "full", conflicts_with = "full")]
    target: Option<String>,
    /// Verify all targets on every change.
    #[arg(long)]
    full: bool,
    /// Include verification explanations.
    #[arg(long)]
    explain: bool,
    /// Emit one verification JSON object per run.
    #[arg(long)]
    pub json: bool,
    /// Milliseconds between content scans.
    #[arg(long, default_value_t = 1000, value_parser = clap::value_parser!(u64).range(100..=60000))]
    interval_ms: u64,
    /// Stop after this many runs and return the last verdict.
    #[arg(long)]
    max_runs: Option<std::num::NonZeroUsize>,
}

pub(crate) fn run(
    root: &Path,
    cfg: &Configuration,
    flags: &config::ConfigArgs,
    args: &Args,
) -> Result<i32, String> {
    let mut remaining = args.max_runs.map(|n| n.get());
    let mut previous = None;
    loop {
        if anneal_exec::is_cancelled() {
            return Ok(130);
        }
        let current = freshness::capture(root).ok_or(
            "watch requires a readable Git workspace within snapshot bounds (25,000 files, 256 MiB). Run anneal verify directly for other workspaces")?;
        if previous.as_ref() != Some(&current) {
            previous = Some(current);
            // Resolve settings again after an edit. No workspace or store lock
            // survives this invocation, including while waiting between runs.
            let result = (|| {
                let resolved = settings::resolve(root, flags, cfg)?;
                let mut opts = config::build_exec_options(flags, &resolved)?;
                opts.json = args.json;
                if args.json {
                    opts.verbose = false;
                }
                super::run(
                    root,
                    cfg,
                    &opts,
                    Request::Verify(Selection {
                        full: args.full,
                        target: args.target.clone(),
                        explain: args.explain,
                        ..Default::default()
                    }),
                )
            })();
            if anneal_exec::is_cancelled() {
                return Ok(130);
            }
            let code = match result {
                Ok(code) => code,
                Err(message) => {
                    if args.json {
                        println!(
                            "{}",
                            serde_json::json!({"version":1,"ok":false,"error":{"code":"command_failed","message":message}})
                        );
                    } else {
                        eprintln!("error: {message}");
                    }
                    2
                }
            };
            std::io::stdout().flush().map_err(|e| e.to_string())?;
            if let Some(n) = &mut remaining {
                *n -= 1;
                if *n == 0 {
                    return Ok(code);
                }
            }
            if !args.json {
                eprintln!("watching for edits (Ctrl-C to stop)");
            }
        }
        let mut delay = args.interval_ms;
        while delay > 0 {
            if anneal_exec::is_cancelled() {
                return Ok(130);
            }
            let ms = delay.min(100);
            std::thread::sleep(Duration::from_millis(ms));
            delay -= ms;
        }
    }
}
