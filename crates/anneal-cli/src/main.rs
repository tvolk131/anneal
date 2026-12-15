//! `anneal` — the Anneal command-line interface.
//!
//! A thin dispatcher: parses CLI flags, constructs the universal configuration
//! and execution options, and delegates each subcommand to its focused module.

mod artifacts;
mod cache;
mod cases;
mod config;
mod diagnostics;
mod discover;
mod doctor;
mod explain;
mod freshness;
mod history;
mod init;
mod journal;
mod maintenance;
mod materialize;
mod member_tests;
mod native;
mod native_checks;
mod pipeline;
mod plan;
mod python_inputs;
mod query;
mod reference;
mod rule_notes;
mod serve;
mod settings;
mod shard;
mod tar_members;
mod test_options;
mod toolchain_cmd;
mod tuning;
mod verify;

use std::path::PathBuf;

use clap::{Parser, Subcommand};

use crate::config::{build_config, build_exec_options, ConfigArgs};

/// Anneal — a native-tool-preserving build system.
#[derive(Parser)]
#[command(name = "anneal", version, about, mut_subcommands = |cmd| cmd.defer(compact_help))]
struct Cli {
    #[command(subcommand)]
    command: Command,
    #[command(flatten)]
    config: ConfigArgs,
}

// Clap propagates global arguments before building each subcommand. Keep
// them parseable at every depth, with one reference list at the top level.
fn compact_help(cmd: clap::Command) -> clap::Command {
    cmd.mut_args(|arg| {
        if arg.is_global_set() {
            arg.hide(true)
        } else {
            arg
        }
    })
    .mut_subcommands(|sub| sub.defer(compact_help))
    .before_help("See 'anneal --help' for global options.")
}

#[derive(Subcommand)]
enum Command {
    /// List built-in rules or show a rule's BUILD attributes, outputs and toolchains.
    Rules {
        kind: Option<String>,
        /// Include a sample BUILD declaration.
        #[arg(long, requires = "kind")]
        examples: bool,
        #[arg(long)]
        json: bool,
    },
    /// Inspect developer and workspace settings without opening the store.
    Config {
        #[command(subcommand)]
        command: Option<ConfigCommand>,
    },
    /// Build a target: analyze it and run its action graph.
    Build {
        /// The target label, e.g. `//app:app`.
        target: String,
        /// Export one generated file to a new path, relative to the current directory.
        #[arg(long, value_name = "FILE")]
        out: Option<PathBuf>,
        #[arg(long, conflicts_with = "json")]
        explain: bool,
        #[arg(long)]
        json: bool,
    },
    /// List generated outputs recorded by the last successful build.
    Outputs {
        target: String,
        #[arg(long)]
        json: bool,
    },
    /// Inspect recorded files, trees, wheels, ZIPs and tar archives without rebuilding.
    Inspect {
        target: String,
        /// Select one logical output path listed by outputs.
        output: Option<String>,
        /// Print a single UTF-8 file (up to 1 MiB) without rebuilding.
        #[arg(long, conflicts_with = "files")]
        text: bool,
        /// Show all members instead of previewing the first 20 per output.
        #[arg(long)]
        files: bool,
        #[arg(long)]
        json: bool,
    },
    /// Compare outputs and members with the preceding successful build.
    Diff {
        target: String,
        #[arg(long,default_value="previous",value_parser=["previous"])]
        against: String,
        #[arg(long)]
        json: bool,
    },
    /// Validate toolchains, storage and sandbox support. Optionally analyze a target.
    Doctor {
        target: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Explain a successful single-target build, or list recorded targets.
    Explain {
        #[arg(required_if_eq("trust", "true"))]
        target: Option<String>,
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
    #[command(
        after_help = "Quote labels containing brackets, e.g. anneal run '//api:api[bin:ts-export]'"
    )]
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
    #[command(
        after_help = "Cargo examples:\n  anneal test '//:app[test:unit:core]' --case tests::round_trip\n  anneal test '//:app[test:integration:server:invoice]'\n  anneal test '//:app[test:bin:server:cli]'\nQuote labels containing brackets. Use anneal plan for suggestions."
    )]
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
    /// Discover native tests without setup, or describe configured targets.
    Describe {
        target: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Find the package and targets owning a workspace-relative file.
    Owners {
        path: String,
        #[arg(long)]
        json: bool,
    },
    /// List direct dependencies of a target.
    Deps {
        target: String,
        #[arg(long)]
        json: bool,
    },
    /// List direct consumers of a target.
    Rdeps {
        target: String,
        #[arg(long)]
        json: bool,
    },
    /// Find native tests or declared test targets for a file.
    TestsFor {
        path: String,
        /// Filter native coverage evidence to one line in the recorded source.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        line: Option<u32>,
        #[arg(long)]
        json: bool,
    },
    /// Check, test and build affected targets, or a specific target or pattern.
    Verify {
        #[command(flatten)]
        selection: verify::Selection,
        #[arg(long)]
        json: bool,
    },
    /// Verify the workspace and record a comparison baseline.
    Baseline {
        #[command(subcommand)]
        command: BaselineCommand,
    },
    /// Repeat the last failed verification steps using current sources.
    Retry {
        #[arg(long)]
        json: bool,
    },
    /// Show the last completed verification in this worktree.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// List recent verification runs in this worktree.
    History {
        #[arg(long)]
        json: bool,
    },
    /// Show root failures from the last verification.
    Failures {
        /// Only regressions from an explicit comparison.
        #[arg(long)]
        new: bool,
        #[arg(long)]
        json: bool,
    },
    /// Recommend native tests or Anneal verification for Git changes without running them.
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
    /// List targets affected by working tree edits or a Git comparison.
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
    /// Prepare ignored generated inputs for native tools. Managed builds need no setup.
    #[command(
        after_help = "Route generated files through deps or data. Leave them out of Git. For native tools, ignore each destination and add a [[materialize]] entry with target = \"//pkg:consumer\" to anneal.toml. Setup skips tracked groups. Review [[setup.install]] commands before opting in."
    )]
    Setup {
        /// Check native copies without writing them or installing dependencies.
        #[arg(long, conflicts_with = "install")]
        check: bool,
        /// Also run configured dependency commands on the host, outside the sandbox.
        #[arg(long)]
        install: bool,
    },
    /// Mirror generated inputs of a consumer. Prefer setup for native development.
    Materialize {
        /// Consumer label. Omit with --refresh or --check for all [[materialize]] entries.
        target: Option<String>,
        /// Prepare configured consumers, including explicitly declared clean Git copies.
        #[arg(long, conflicts_with_all = ["clean", "list", "check", "force"])]
        refresh: bool,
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
    /// Scaffold BUILD or BUILD.anneal and anneal.toml without overwriting files.
    Init {
        /// Scaffold only this detected directory (use . for the root) plus root config.
        #[arg(long, value_name = "DIR", conflicts_with = "pin_toolchains")]
        only: Option<PathBuf>,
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
    /// Locate workspace, personal and checkout preferences without parsing them.
    Paths {
        #[arg(long)]
        json: bool,
    },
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

#[derive(Subcommand)]
enum BaselineCommand {
    /// Run full verification and save its results, including failures.
    Create {
        #[arg(long)]
        json: bool,
    },
}

impl Command {
    fn json(&self) -> bool {
        match self {
            Self::Config {
                command: Some(ConfigCommand::Show { json, .. }),
            }
            | Self::Config {
                command: Some(ConfigCommand::Paths { json }),
            }
            | Self::Outputs { json, .. }
            | Self::Inspect { json, .. }
            | Self::Diff { json, .. }
            | Self::Rules { json, .. }
            | Self::Baseline {
                command: BaselineCommand::Create { json },
            }
            | Self::Describe { json, .. }
            | Self::Owners { json, .. }
            | Self::Deps { json, .. }
            | Self::Rdeps { json, .. }
            | Self::TestsFor { json, .. }
            | Self::Status { json, .. }
            | Self::History { json, .. }
            | Self::Failures { json, .. }
            | Self::Verify { json, .. }
            | Self::Retry { json, .. }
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
    match &cli.command {
        Command::Outputs { target, json } => {
            return artifacts::show(
                &root,
                cli.config.store_dir.as_deref(),
                target,
                artifacts::View::Outputs,
                *json,
            )
        }
        Command::Inspect {
            target,
            output,
            text,
            files,
            json,
        } => {
            return artifacts::show(
                &root,
                cli.config.store_dir.as_deref(),
                target,
                artifacts::View::Inspect {
                    files: *files,
                    text: *text,
                    output: output.as_deref(),
                },
                *json,
            )
        }
        Command::Diff { target, json, .. } => {
            return artifacts::show(
                &root,
                cli.config.store_dir.as_deref(),
                target,
                artifacts::View::Diff,
                *json,
            )
        }
        Command::Rules {
            kind,
            examples,
            json,
        } => return reference::show(kind.as_deref(), *examples, *json),
        Command::Config {
            command: Some(ConfigCommand::Paths { json }),
        } => return settings::paths(&root, *json),
        Command::Describe { target, json } => {
            return discover::show(&root, "describe", target.as_deref(), *json)
        }
        Command::Owners { path, json } => {
            return discover::show(&root, "owners", Some(path), *json)
        }
        Command::Deps { target, json } => {
            return discover::show(&root, "deps", Some(target), *json)
        }
        Command::Rdeps { target, json } => {
            return discover::show(&root, "rdeps", Some(target), *json)
        }
        Command::TestsFor { path, line, json } => {
            return discover::tests_for(&root, path, *line, *json)
        }
        Command::Status { json } => return journal::show(&root, journal::View::Status, *json),
        Command::History { json } => return journal::show(&root, journal::View::History, *json),
        Command::Failures { new, json } => {
            return journal::show(&root, journal::View::Failures(*new), *json)
        }
        _ => {}
    }
    if let Command::Plan { base, since, json } = &cli.command {
        return plan::show(&root, base.as_deref(), since.as_deref(), *json);
    }
    if let Command::Explain {
        target,
        trust,
        json,
    } = &cli.command
    {
        return match target {
            Some(target) => explain::show(&root, target, *trust, *json),
            None => explain::list(&root, *json),
        };
    }
    let config = build_config(&cli.config)?;
    let settings = match &cli.command {
        Command::Config { command: None } => {
            return settings::resolve(&root, &cli.config, &config)?.show(false, false)
        }
        Command::Config {
            command: Some(ConfigCommand::Show { explain, json }),
        } => {
            return settings::resolve(&root, &cli.config, &config)?.show(*explain, *json);
        }
        Command::Verify { .. }
        | Command::Retry { .. }
        | Command::Baseline { .. }
        | Command::Build { .. }
        | Command::Test { .. }
        | Command::Check { .. }
        | Command::Doctor { .. }
        | Command::Run { .. }
        | Command::Stage { .. }
        | Command::Setup { .. }
        | Command::Materialize { .. } => settings::resolve(&root, &cli.config, &config)?,
        _ => settings::Resolved::default(),
    };
    let mut opts = build_exec_options(&cli.config, &settings)?;
    opts.json = cli.command.json();
    if let Command::Test { selection, .. } = &cli.command {
        opts.test = selection.clone();
        // Verbose test JSON includes structured phase timings. The progress
        // observer independently suppresses human-readable output in JSON.
    } else if opts.json {
        opts.verbose = false;
    }
    match cli.command {
        Command::Stage { target, check } => {
            materialize::stage(&target, &root, &config, &opts, check)
        }
        Command::Build {
            target,
            out,
            explain,
            ..
        } => {
            opts.explain = explain;
            pipeline::build(&target, out.as_deref(), &config, &root, &opts)
        }
        Command::Check { target, .. } => pipeline::check(&target, &config, &root, &opts),
        Command::Doctor { target, .. } => doctor::run(target.as_deref(), &root, &config, &opts),
        Command::Verify { selection, .. } => {
            verify::run(&root, &config, &opts, verify::Request::Verify(selection))
        }
        Command::Retry { .. } => verify::run(&root, &config, &opts, verify::Request::Retry),
        Command::Baseline { .. } => verify::run(&root, &config, &opts, verify::Request::Baseline),
        Command::Outputs { .. }
        | Command::Inspect { .. }
        | Command::Diff { .. }
        | Command::Rules { .. }
        | Command::History { .. }
        | Command::Status { .. }
        | Command::Failures { .. }
        | Command::Describe { .. }
        | Command::Owners { .. }
        | Command::Deps { .. }
        | Command::Rdeps { .. }
        | Command::TestsFor { .. }
        | Command::Config { .. }
        | Command::Plan { .. }
        | Command::Explain { .. } => {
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
        Command::Setup { check, install } => {
            materialize::setup(&root, &config, &opts, check, install)
        }
        Command::Materialize {
            target,
            refresh,
            check,
            clean,
            list,
            force,
        } => {
            if list {
                materialize::list(&root, &opts)
            } else if clean {
                materialize::clean(target.as_deref(), force, &root, &opts)
            } else if refresh || (check && target.is_none()) {
                materialize::configured(target.as_deref(), check, &config, &root, &opts)
            } else {
                let target = target.as_deref().ok_or_else(|| {
                    "materialize requires a target label or --refresh / --check / --clean / --list".to_owned()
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
            only,
        } => init::run(&root, dry_run, pin_toolchains, only.as_deref()),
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
