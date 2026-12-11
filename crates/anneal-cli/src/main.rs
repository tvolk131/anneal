//! `anneal` — the Anneal command-line interface.
//!
//! A thin dispatcher: parses CLI flags, constructs the universal configuration
//! and execution options, and delegates each subcommand to its focused module.

mod cache;
mod config;
mod materialize;
mod pipeline;
mod query;

use clap::{Parser, Subcommand};

use crate::config::{build_config, build_exec_options, ConfigArgs};

/// Anneal — a native-tool-preserving build system.
#[derive(Parser)]
#[command(name = "anneal", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
    #[command(flatten)]
    config: ConfigArgs,
}

#[derive(Subcommand)]
enum Command {
    /// Build a target: analyze it and run its action graph.
    Build {
        /// The target label, e.g. `//app:app`.
        target: String,
    },
    /// Build a target and execute its binary output directly.
    Run {
        /// The target label, e.g. `//app:app` or `//:anneal`.
        target: String,
        /// Select a specific binary when the target exports multiple executables.
        #[arg(long, value_name = "NAME")]
        bin: Option<String>,
        /// Arguments forwarded to the executed binary (after `--`).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Build a target and summarize its test results. With `--base`, build and
    /// test every target affected since HEAD diverged from the ref.
    Test {
        /// The target label, e.g. `//app:app`. Omit with `--base` to test
        /// every affected target.
        target: Option<String>,
        /// Test every target affected since HEAD diverged from this ref
        /// (merge-base).
        #[arg(long, conflicts_with = "target")]
        base: Option<String>,
    },
    /// List the targets affected by changes (the CI oracle).
    Affected {
        /// The git ref to diff against literally (e.g. `origin/main`, a SHA).
        #[arg(long, conflicts_with = "base")]
        since: Option<String>,
        /// Diff since where HEAD diverged from this ref (merge-base).
        #[arg(long, conflicts_with = "since")]
        base: Option<String>,
        /// `labels` (default, one per line) or `json`.
        #[arg(long, value_parser = ["labels", "json"])]
        format: Option<String>,
        /// Explain why each target is affected (changed files and dependency chain).
        #[arg(long)]
        explain: bool,
    },
    /// Mirror generated files consumed by a target into tree-shaped paths.
    Materialize {
        /// The consuming target label, e.g. `//:ws`. Optional with `--clean` / `--list`.
        target: Option<String>,
        /// Report fresh/stale instead of writing; exit 1 if anything is stale.
        #[arg(long, conflicts_with_all = ["clean", "list"])]
        check: bool,
        /// Remove materialized files (all of them, or only TARGET's).
        #[arg(long, conflicts_with = "list")]
        clean: bool,
        /// List materialized files and whether each is intact/edited/missing.
        #[arg(long)]
        list: bool,
        /// Overwrite or remove files even if edited since materialization.
        #[arg(long)]
        force: bool,
    },
    /// Explain a dependency relationship: `<from> <to>`, `--all <from> <to>`,
    /// or `<from> --since <ref>`.
    Why {
        /// The target to explain.
        from: String,
        /// Show the dependency path to this target.
        to: Option<String>,
        /// Instead, explain why `from` is affected by changes since this ref.
        #[arg(long, conflicts_with = "to")]
        since: Option<String>,
        /// Show all simple dependency paths from `from` to `to` (bounded).
        #[arg(long, conflicts_with = "since")]
        all: bool,
    },
    /// Inspect or garbage-collect the local `.anneal/` cache store.
    Cache {
        #[command(subcommand)]
        command: CacheCommand,
    },
}

#[derive(Subcommand)]
enum CacheCommand {
    /// Show counts and byte sizes of CAS blobs, action entries, snapshots, and warm trees.
    Stats,
    /// Garbage-collect unreferenced blobs and (optionally) age/size-bounded cache entries.
    Gc {
        /// Show what would be removed without deleting anything.
        #[arg(long)]
        dry_run: bool,
        /// Evict oldest cache roots until retained store size is at or below this budget
        /// (supports K, M, G, T suffixes, e.g. `500M` or `2G`).
        #[arg(long, value_name = "SIZE")]
        max_bytes: Option<String>,
        /// Evict action entries and snapshots older than this many days.
        #[arg(long, value_name = "DAYS")]
        max_age_days: Option<u64>,
        /// Also prune local warm working trees (`local/warm/`).
        #[arg(long)]
        prune_warm: bool,
    },
}

fn main() {
    anneal_exec::install_signal_handlers();
    let cli = Cli::parse();
    let code = match run(cli) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("error: {message}");
            if anneal_exec::is_cancelled() {
                130
            } else {
                2
            }
        }
    };
    std::process::exit(code);
}

fn run(cli: Cli) -> Result<i32, String> {
    let root = match &cli.config.workspace_root {
        Some(dir) => dir.clone(),
        None => std::env::current_dir().map_err(|e| format!("cannot read current dir: {e}"))?,
    };
    let config = build_config(&cli.config)?;
    let opts = build_exec_options(&cli.config);
    match cli.command {
        Command::Build { target } => pipeline::build(&target, &config, &root, &opts),
        Command::Run { target, bin, args } => {
            pipeline::run_target(&target, bin.as_deref(), &args, &config, &root, &opts)
        }
        Command::Test { target, base } => match (target, base) {
            (Some(target), None) => pipeline::test(&target, &config, &root, &opts),
            (None, Some(base)) => pipeline::test_affected(&base, &config, &root, &opts),
            (None, None) => Err("specify a target label or --base <git-ref>".to_owned()),
            (Some(target), Some(_)) => Err(format!(
                "specify either a target ({target}) or --base, not both"
            )),
        },
        Command::Materialize {
            target,
            check,
            clean,
            list,
            force,
        } => {
            if list {
                materialize::list(&root)
            } else if clean {
                materialize::clean(target.as_deref(), force, &root)
            } else {
                let target = target.as_deref().ok_or_else(|| {
                    "materialize requires a target label (or --clean / --list)".to_owned()
                })?;
                materialize::apply(target, check, force, &config, &root, &opts)
            }
        }
        Command::Affected {
            since,
            base,
            format,
            explain,
        } => query::affected(
            since.as_deref(),
            base.as_deref(),
            format.as_deref(),
            explain,
            &root,
        ),
        Command::Why {
            from,
            to,
            since,
            all,
        } => query::why(&from, to.as_deref(), since.as_deref(), all, &root),
        Command::Cache { command } => match command {
            CacheCommand::Stats => cache::stats(&root),
            CacheCommand::Gc {
                dry_run,
                max_bytes,
                max_age_days,
                prune_warm,
            } => cache::gc(
                &root,
                dry_run,
                max_bytes.as_deref(),
                max_age_days,
                prune_warm,
            ),
        },
    }
}
