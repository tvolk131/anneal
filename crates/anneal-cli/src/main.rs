//! `anneal` — the Anneal command-line interface.
//!
//! A thin dispatcher: parses CLI flags, constructs the universal configuration
//! and execution options, and delegates each subcommand to its focused module.

mod cache;
mod config;
mod doctor;
mod explain;
mod history;
mod init;
mod maintenance;
mod materialize;
mod pipeline;
mod plan;
mod query;
mod serve;
mod settings;
mod shard;
mod test_options;
mod toolchain_cmd;
mod tuning;

use std::path::PathBuf;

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
    /// Inspect developer and workspace settings without opening the store.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Build a target: analyze it and run its action graph.
    Build {
        /// The target label, e.g. `//app:app`.
        target: String,
        #[arg(long, conflicts_with = "json")]
        explain: bool,
        #[arg(long)]
        json: bool,
    },
    /// Validate toolchains, storage and sandbox support. Optionally analyze a target.
    Doctor {
        target: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Explain the last successful single-target build in this workspace.
    Explain {
        target: String,
        #[arg(long)]
        trust: bool,
        #[arg(long)]
        json: bool,
    },
    /// Run the target's check group without demanding its normal build outputs.
    Check {
        target: String,
        #[arg(long)]
        json: bool,
    },
    /// Generate manifests before a separate build or check analyzes them.
    Stage {
        target: String,
        /// Verify the generated files are current without writing them.
        #[arg(long)]
        check: bool,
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
        /// Retry only failed test actions from the last test run in this workspace.
        #[arg(long, conflicts_with_all = ["target", "base"])]
        failed: bool,
        #[command(flatten)]
        selection: test_options::TestOptions,
        #[arg(long)]
        json: bool,
    },
    /// Recommend verification commands for changed files without running them.
    Plan {
        /// Compare against this revision (defaults to uncommitted changes).
        #[arg(long, conflicts_with = "base")]
        since: Option<String>,
        /// Compare against the merge base of HEAD and this revision.
        #[arg(long)]
        base: Option<String>,
        #[arg(long)]
        json: bool,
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
    /// Inspect, garbage-collect, or serve the Anneal cache store.
    Cache {
        #[command(subcommand)]
        command: CacheCommand,
    },
    /// Non-destructively scaffold starter `BUILD` file(s) and `anneal.toml`.
    Init {
        /// Preview files that would be created without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Resolve and SHA-256 pin detected toolchains (`rust-toolchain.toml`,
        /// `.node-version`, `packageManager`, `go.mod`) into `anneal.toml`.
        #[arg(long)]
        pin_toolchains: bool,
    },
    /// Manage pinned toolchains in `anneal.toml`.
    Toolchain {
        #[command(subcommand)]
        command: ToolchainCommand,
    },
}

#[derive(Subcommand)]
enum ToolchainCommand {
    /// Resolve an official upstream release manifest (`rust`, `node`, `pnpm`,
    /// `go`, `uv`, `nickel`) and write per-platform SHA-256 pins into `anneal.toml`.
    Add {
        /// Preset name: `rust`, `node`, `pnpm`, `go`, `uv`, or `nickel`.
        preset: String,
        /// Version string (e.g. `1.85.0`, `22.14.0`, `10.6.0`, `1.24.1`, `0.6.6`).
        version: String,
        /// Comma-separated platforms to pin (default: `macos-aarch64,macos-x86_64,linux-x86_64,linux-aarch64`).
        #[arg(long, value_delimiter = ',', value_name = "OS-ARCH")]
        platforms: Vec<String>,
    },
    /// Download a toolchain archive/binary, compute its SHA-256, and pin it in `anneal.toml`.
    Pin {
        /// Logical toolchain name (e.g. `mytool`, `rust`, `node`, `nickel`).
        name: String,
        /// Download URL for the toolchain archive or binary.
        url: String,
        /// Optional expected SHA-256 hex digest to verify before writing.
        #[arg(long, value_name = "HEX")]
        sha256: Option<String>,
        /// Optional platform key (e.g. `macos-aarch64`, `linux-x86_64`) to write under `platforms.<KEY>`.
        #[arg(long, value_name = "OS-ARCH")]
        platform: Option<String>,
        /// Archive format: `tar` (default) or `binary`.
        #[arg(long, value_name = "FMT")]
        format: Option<String>,
        /// Optional top-level directory prefix to strip when unpacking a tar archive.
        #[arg(long, value_name = "DIR")]
        strip_prefix: Option<String>,
        /// Logical tool mapping `NAME=RELATIVE_PATH` (repeatable, e.g. `--tool mytool=bin/mytool`).
        #[arg(long = "tool", value_name = "NAME=PATH")]
        tools: Vec<String>,
    },
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Print effective performance preferences.
    Show {
        #[arg(long)]
        explain: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum CacheCommand {
    /// Show counts and byte sizes of CAS blobs, action entries, snapshots, and warm trees.
    Stats {
        /// Scan this workspace's warm trees and the whole store for shared disk blocks.
        #[arg(long)]
        physical: bool,
    },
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
        /// Prune local warm working trees older than this many days without
        /// expiring shared store CAS/action entries (0 prunes all warm trees).
        #[arg(long, value_name = "DAYS")]
        warm_max_age_days: Option<u64>,
    },
    /// Run a self-hosted, disk-backed HTTP remote cache server (`--remote-cache`).
    Serve {
        /// Listen address (`host:port`).
        #[arg(long, default_value = "127.0.0.1:8080", value_name = "ADDR")]
        bind: String,
        /// Storage directory (defaults to `<workspace>/.anneal/cache-server`).
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
        /// Require `Authorization: Bearer <TOKEN>` (or set `ANNEAL_CACHE_SERVER_TOKEN`).
        #[arg(long, value_name = "TOKEN")]
        bearer_token: Option<String>,
        /// Reject `PUT` requests with `403 Forbidden`.
        #[arg(long)]
        read_only: bool,
        /// Evict oldest stored objects when disk usage exceeds this budget (e.g. `500M`, `10G`).
        #[arg(long, value_name = "SIZE")]
        max_bytes: Option<String>,
    },
}

impl Command {
    fn json(&self) -> bool {
        match self {
            Self::Config {
                command: ConfigCommand::Show { json, .. },
            }
            | Self::Build { json, .. }
            | Self::Check { json, .. }
            | Self::Test { json, .. }
            | Self::Doctor { json, .. }
            | Self::Plan { json, .. }
            | Self::Explain { json, .. } => *json,
            _ => false,
        }
    }
}

fn main() {
    anneal_exec::install_signal_handlers();
    let cli = Cli::parse();
    let json = cli.command.json();
    let code = match run(cli) {
        Ok(code) => code,
        Err(message) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({"version":1, "ok":false, "error":{"code": if anneal_exec::is_cancelled() { "cancelled" } else { "command_failed" }, "message":message}})
                );
            } else {
                eprintln!("error: {message}");
            }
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
    if let Command::Plan { base, since, json } = &cli.command {
        return plan::show(&root, base.as_deref(), since.as_deref(), *json);
    }
    if let Command::Explain {
        target,
        trust,
        json,
    } = &cli.command
    {
        return explain::show(&root, target, *trust, *json);
    }
    let config = build_config(&cli.config)?;
    let settings = match &cli.command {
        Command::Config {
            command: ConfigCommand::Show { explain, json },
        } => {
            return settings::resolve(&root, &cli.config, &config)?.show(*explain, *json);
        }
        Command::Build { .. }
        | Command::Test { .. }
        | Command::Check { .. }
        | Command::Doctor { .. }
        | Command::Run { .. }
        | Command::Stage { .. }
        | Command::Materialize { .. } => settings::resolve(&root, &cli.config, &config)?,
        _ => settings::Resolved::default(),
    };
    let mut opts = build_exec_options(&cli.config, &settings)?;
    opts.json = cli.command.json();
    if let Command::Test { selection, .. } = &cli.command {
        opts.test = selection.clone();
    }
    if opts.json {
        opts.verbose = false;
    }
    match cli.command {
        Command::Stage { target, check } => {
            materialize::stage(&target, &root, &config, &opts, check)
        }
        Command::Build {
            target, explain, ..
        } => {
            opts.explain = explain;
            pipeline::build(&target, &config, &root, &opts)
        }
        Command::Check { target, .. } => pipeline::check(&target, &config, &root, &opts),
        Command::Doctor { target, .. } => doctor::run(target.as_deref(), &root, &config, &opts),
        Command::Config { .. } | Command::Plan { .. } | Command::Explain { .. } => {
            unreachable!("handled before loading execution options")
        }
        Command::Run { target, bin, args } => {
            pipeline::run_target(&target, bin.as_deref(), &args, &config, &root, &opts)
        }
        Command::Test { failed: true, .. } => pipeline::retry_failed(&config, &root, &opts),
        Command::Test { target, base, .. } => match (target, base) {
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
                materialize::list(&root, &opts)
            } else if clean {
                materialize::clean(target.as_deref(), force, &root, &opts)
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
            CacheCommand::Stats { physical } => cache::stats(&root, &opts, physical),
            CacheCommand::Gc {
                dry_run,
                max_bytes,
                max_age_days,
                prune_warm,
                warm_max_age_days,
            } => cache::gc(
                &root,
                &opts,
                dry_run,
                max_bytes.as_deref(),
                max_age_days,
                prune_warm,
                warm_max_age_days,
            ),
            CacheCommand::Serve {
                bind,
                dir,
                bearer_token,
                read_only,
                max_bytes,
            } => serve::serve(serve::ServeOptions {
                bind,
                dir: dir.unwrap_or_else(|| root.join(".anneal/cache-server")),
                bearer_token,
                read_only,
                max_bytes,
            }),
        },
        Command::Init {
            dry_run,
            pin_toolchains,
        } => init::run(&root, dry_run, pin_toolchains),
        Command::Toolchain { command } => match command {
            ToolchainCommand::Add {
                preset,
                version,
                platforms,
            } => toolchain_cmd::add(
                &root,
                toolchain_cmd::AddOptions {
                    preset,
                    version,
                    platforms,
                },
            ),
            ToolchainCommand::Pin {
                name,
                url,
                sha256,
                platform,
                format,
                strip_prefix,
                tools,
            } => toolchain_cmd::pin(
                &root,
                toolchain_cmd::PinOptions {
                    name,
                    url,
                    sha256,
                    platform,
                    format,
                    strip_prefix,
                    tools,
                },
            ),
        },
    }
}
