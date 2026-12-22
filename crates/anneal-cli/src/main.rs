//! `anneal` — the Anneal command-line interface.
//!
//! A thin dispatcher: parses CLI flags, constructs the universal configuration
//! and execution options, and delegates each subcommand to its focused module.

mod artifacts;
mod audit;
mod cache;
mod cases;
mod config;
mod dev;
mod diagnostics;
mod discover;
mod dispatch;
mod doctor;
mod explain;
mod freshness;
mod generate;
mod guide;
mod help;
mod history;
mod infer;
mod init;
mod journal;
mod libraries;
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
mod repro_runner;
mod reproducibility;
mod resources;
mod rule_notes;
mod scenario;
mod sense;
mod serve;
mod settings;
mod shard;
mod tar_members;
mod test_options;
mod toolchain_cmd;
mod tuning;
mod verify;
mod workspace;

use std::path::PathBuf;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};

use crate::config::ConfigArgs;
use crate::dispatch::Settings;

/// Build and verify projects with their native tools.
#[derive(Parser)]
#[command(name = "anneal", version, defer = help::root)]
struct Cli {
    /// Infer missing BUILD packages in memory. Use --infer=partial to allow reported gaps.
    #[arg(long, global = true, value_name = "MODE", num_args = 0..=1, default_missing_value = "strict", require_equals = true)]
    infer: Option<infer::InferMode>,
    #[command(subcommand)]
    command: Command,
    #[command(flatten)]
    config: ConfigArgs,
}

#[derive(Subcommand)]
enum Command {
    /// Compare independent cold builds of a stock or custom target.
    Reproducibility {
        #[command(flatten)]
        args: reproducibility::Args,
        #[arg(long, global=true, hide=true, value_parser=clap::value_parser!(u32).range(0..16))]
        replay_index: Option<u32>,
        #[arg(long, global = true)]
        json: bool,
    },
    /// Inspect adoption gaps and generated files without executing project scripts.
    Audit(audit::Args),
    /// Inspect declared paths from source files to checks and tests without running them.
    Coverage {
        /// Show only files with no recognized verification path.
        #[arg(long)]
        gaps: bool,
        #[arg(long)]
        json: bool,
    },
    /// Explain why a target is included in or excluded from change-based verification.
    WhyNot(verify::WhyNot),
    /// Read or search the offline workflow guide, or install the portable skill.
    Guide(guide::Args),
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
    /// Preview affected targets, generated files and required checks for a hypothetical edit.
    Impact {
        path: String,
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
    /// Reverify a target or the full workspace on Git-visible content edits.
    Watch(verify::watch::Args),
    /// Observe Python or Node script inputs inside a declared test sandbox.
    Sense(sense::Args),
    /// Start a private service graph and optionally run a client inside it.
    Dev(dev::Args),
    /// Verify the workspace and record a comparison baseline.
    Baseline {
        #[command(subcommand)]
        command: BaselineCommand,
    },
    /// Repeat the last failed verification steps using current sources.
    Retry {
        /// With --json, use the same compact result as verify.
        #[arg(long, requires = "json")]
        compact: bool,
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
    /// Refresh or check generated copies for editors and native tools.
    #[command(
        after_help = "Uses [[materialize]] consumers in anneal.toml. Ignored copies follow setup rules and tracked copies follow refresh rules. --watch follows Git-visible source changes."
    )]
    Gen(generate::Args),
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
    Init(init::Args),
    /// Sync, check and update locked external Starlark rule libraries.
    Libraries(libraries::Args),
    /// Manage pinned toolchains in `anneal.toml`.
    Toolchain(toolchain_cmd::Args),
    /// Replay a pinned workspace and assert command outcomes.
    Scenario(scenario::Args),
    /// Inspect local worker slots and resource usage.
    #[command(visible_aliases = ["jobs", "agents"])]
    Resources(resources::Args),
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
    /// Inspect or exchange observational family evidence. Imports never grant cache trust.
    Evidence {
        /// Show a single family digest from reproducibility check or explain --trust.
        #[arg(long, value_name = "SHA256")]
        family: Option<String>,
        /// Write an unsigned summary for --family to a new file.
        #[arg(long, requires = "family", value_name = "FILE")]
        export: Option<PathBuf>,
        /// Merge an unsigned summary from a trusted peer or CI job.
        #[arg(long, conflicts_with_all = ["family", "export"], value_name = "FILE")]
        import: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// List recorded conflicts in the selected local store.
    Quarantine {
        #[arg(long)]
        json: bool,
    },
    /// Show counts and byte sizes of CAS blobs, action entries, snapshots, and warm trees.
    Stats {
        /// Scan this workspace's warm trees and the whole store for shared disk blocks.
        #[arg(long)]
        physical: bool,
        /// Print machine-readable accounting (logical, dedup, filesystem, retention, physical).
        #[arg(long)]
        json: bool,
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
        /// Free space until the disk has this much free (SIZE or N%, at most 50%):
        /// unreferenced data first, then this checkout's warm trees, then the
        /// oldest shared cache entries. Combine with --dry-run to preview.
        #[arg(
            long,
            value_name = "SIZE|PCT",
            conflicts_with_all = ["max_bytes", "max_age_days", "prune_warm", "warm_max_age_days"]
        )]
        min_free: Option<String>,
        #[arg(long)]
        json: bool,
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
        /// Also write portable verification evidence to a new file.
        #[arg(long, value_name = "PATH")]
        receipt: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
}

/// Error output follows the selected command's flag even if setup fails.
/// A literal `--json` forwarded to a child is never a flag here.
fn json_requested(matches: &clap::ArgMatches) -> bool {
    matches!(matches.try_get_one::<bool>("json"), Ok(Some(true)))
        || matches
            .subcommand()
            .is_some_and(|(_, sub)| json_requested(sub))
}

fn main() {
    anneal_exec::install_signal_handlers();
    let mut matches = Cli::command().get_matches();
    let json = json_requested(&matches);
    let cli = Cli::from_arg_matches_mut(&mut matches)
        .unwrap_or_else(|error| error.format(&mut Cli::command()).exit());
    let code = match run(cli, json) {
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

fn run(cli: Cli, json: bool) -> Result<i32, String> {
    let Cli {
        infer,
        command,
        config: args,
    } = cli;
    let inv = dispatch::Invocation {
        args: &args,
        infer,
        json,
    };
    let store_dir = args.store_dir.as_deref();
    match command {
        Command::Guide(guide_args) => {
            inv.without_inference()?;
            guide::run(&guide_args).map(|()| 0)
        }
        Command::Init(init_args) => init::run_args(&inv.workspace()?.root, &init_args),
        Command::Resources(resource_args) => {
            resources::run(&inv.workspace()?.root, &args, &resource_args)
        }
        Command::Scenario(scenario_args) => {
            scenario::run(&inv.workspace()?.root, &scenario_args, &args)
        }
        Command::Toolchain(toolchain_args) => {
            toolchain_cmd::run(&inv.workspace()?.root, &toolchain_args)
        }
        Command::Libraries(library_args) => libraries::run(&inv.workspace()?.root, &library_args),
        Command::Audit(audit_args) => audit::run(&inv.workspace()?.root, audit_args),
        Command::Coverage { json, gaps } => {
            audit::coverage::run(&inv.workspace()?.root, json, gaps)
        }
        Command::WhyNot(why_not) => verify::why_not(&inv.workspace()?.root, &why_not),
        Command::Outputs { target, json } => artifacts::show(
            &inv.workspace()?.root,
            store_dir,
            &target,
            artifacts::View::Outputs,
            json,
        ),
        Command::Inspect {
            target,
            output,
            text,
            files,
            json,
        } => artifacts::show(
            &inv.workspace()?.root,
            store_dir,
            &target,
            artifacts::View::Inspect {
                files,
                text,
                output: output.as_deref(),
            },
            json,
        ),
        Command::Diff { target, json, .. } => artifacts::show(
            &inv.workspace()?.root,
            store_dir,
            &target,
            artifacts::View::Diff,
            json,
        ),
        Command::Rules {
            kind,
            examples,
            json,
        } => {
            inv.workspace()?;
            reference::show(kind.as_deref(), examples, json)
        }
        Command::Config { command } => {
            let ws = inv.workspace()?;
            let (explain, json) = match command {
                Some(ConfigCommand::Paths { json }) => return settings::paths(&ws.root, json),
                Some(ConfigCommand::Show { explain, json }) => (explain, json),
                None => (false, false),
            };
            ws.settings(&ws.config()?)?.show(explain, json)
        }
        Command::Describe { target, json } => {
            let ws = inv.inferred()?;
            discover::show(&ws.root, "describe", target.as_deref(), json)
        }
        Command::Owners { path, json } => {
            let ws = inv.inferred()?;
            discover::show(&ws.root, "owners", Some(&path), json)
        }
        Command::Deps { target, json } => {
            let ws = inv.inferred()?;
            discover::show(&ws.root, "deps", Some(&target), json)
        }
        Command::Rdeps { target, json } => {
            let ws = inv.inferred()?;
            discover::show(&ws.root, "rdeps", Some(&target), json)
        }
        Command::Impact { path, json } => {
            discover::impact::show(&inv.workspace()?.root, &path, json)
        }
        Command::TestsFor { path, line, json } => {
            discover::tests_for(&inv.workspace()?.root, &path, line, json)
        }
        Command::Status { json } => {
            journal::show(&inv.workspace()?.root, journal::View::Status, json)
        }
        Command::History { json } => {
            journal::show(&inv.workspace()?.root, journal::View::History, json)
        }
        Command::Failures { new, json } => {
            journal::show(&inv.workspace()?.root, journal::View::Failures(new), json)
        }
        Command::Plan { base, since, json } => {
            let ws = inv.inferred()?;
            let inference = ws.activation.as_ref().map(infer::Activation::report);
            plan::show(&ws.root, base.as_deref(), since.as_deref(), json, inference)
        }
        Command::Explain {
            target,
            trust,
            json,
        } => {
            let ws = inv.workspace()?;
            match target {
                Some(target) => explain::show(&ws.root, &target, trust, json),
                None => explain::list(&ws.root, json),
            }
        }
        Command::Gen(gen_args) => {
            let ws = inv.workspace()?;
            generate::run(&ws.root, &ws.config()?, &args, &gen_args)
        }
        Command::Watch(watch_args) => {
            let ws = inv.workspace()?;
            verify::watch::run(&ws.root, &ws.config()?, &args, &watch_args)
        }
        Command::Reproducibility {
            args: repro_args,
            replay_index,
            ..
        } => {
            let ws = inv.workspace()?;
            let (config, opts) = ws.exec(Settings::Resolve)?;
            repro_runner::run(repro_args, &ws.root, &config, &opts, replay_index)
        }
        Command::Stage { target, check } => {
            let ws = inv.workspace()?;
            let (config, opts) = ws.exec(Settings::Resolve)?;
            materialize::stage(&target, &ws.root, &config, &opts, check)
        }
        Command::Build {
            target,
            out,
            explain,
            ..
        } => {
            let ws = inv.inferred()?;
            let (config, mut opts) = ws.exec(Settings::Resolve)?;
            opts.explain = explain;
            pipeline::build(&target, out.as_deref(), &config, &ws.root, &opts)
        }
        Command::Check { target, .. } => {
            let ws = inv.inferred()?;
            let (config, opts) = ws.exec(Settings::Resolve)?;
            pipeline::check(&target, &config, &ws.root, &opts)
        }
        Command::Doctor { target, .. } => {
            let ws = inv.workspace()?;
            let (config, opts) = ws.exec(Settings::Doctor)?;
            doctor::run(target.as_deref(), &ws.root, &config, &opts)
        }
        Command::Sense(sense_args) => {
            let ws = inv.workspace()?;
            let (config, opts) = ws.exec(Settings::Resolve)?;
            sense::run(&ws.root, &config, &opts, sense_args)
        }
        Command::Dev(dev_args) => {
            let ws = inv.workspace()?;
            let (config, opts) = ws.exec(Settings::Resolve)?;
            dev::run(&ws.root, &config, &opts, dev_args)
        }
        Command::Verify { mut selection, .. } => {
            let ws = inv.inferred()?;
            let (config, opts) = ws.exec(Settings::Resolve)?;
            if let Some(activation) = &ws.activation {
                selection.inferred(activation.report());
            }
            verify::run(&ws.root, &config, &opts, verify::Request::Verify(selection))
        }
        Command::Retry { compact, .. } => {
            let ws = inv.workspace()?;
            let (config, opts) = ws.exec(Settings::Resolve)?;
            verify::run(&ws.root, &config, &opts, verify::Request::Retry { compact })
        }
        Command::Baseline {
            command: BaselineCommand::Create { receipt, .. },
        } => {
            let ws = inv.workspace()?;
            let (config, opts) = ws.exec(Settings::Resolve)?;
            verify::run(&ws.root, &config, &opts, verify::Request::Baseline(receipt))
        }
        Command::Run { target, bin, args } => {
            let ws = inv.workspace()?;
            let (config, opts) = ws.exec(Settings::Resolve)?;
            if opts.execution_policy.is_hermit() {
                return Err("hermit cannot cover a host-side run command".into());
            }
            pipeline::run_target(&target, bin.as_deref(), &args, &config, &ws.root, &opts)
        }
        Command::Test {
            target,
            base,
            failed,
            selection,
            ..
        } => {
            let ws = inv.inferred()?;
            // Verbose test JSON includes structured phase timings. The progress
            // observer independently suppresses human-readable output in JSON.
            let (config, mut opts) = ws.exec_verbose(Settings::Resolve)?;
            opts.test = selection;
            if failed {
                return pipeline::retry_failed(&config, &ws.root, &opts);
            }
            match (target, base) {
                (Some(target), None) => pipeline::test(&target, &config, &ws.root, &opts),
                (None, Some(base)) => pipeline::test_affected(&base, &config, &ws.root, &opts),
                (None, None) => Err("specify a target label or --base <git-ref>".to_owned()),
                (Some(target), Some(_)) => Err(format!(
                    "specify either a target ({target}) or --base, not both"
                )),
            }
        }
        Command::Setup { check, install } => {
            let ws = inv.workspace()?;
            let (config, opts) = ws.exec(Settings::Resolve)?;
            materialize::setup(&ws.root, &config, &opts, check, install)
        }
        Command::Materialize {
            target,
            refresh,
            check,
            clean,
            list,
            force,
        } => {
            let ws = inv.workspace()?;
            let (config, opts) = ws.exec(Settings::Resolve)?;
            let root = &ws.root;
            if list {
                materialize::list(root, &opts)
            } else if clean {
                materialize::clean(target.as_deref(), force, root, &opts)
            } else if refresh || (check && target.is_none()) {
                materialize::configured(target.as_deref(), check, &config, root, &opts)
            } else {
                let target = target.as_deref().ok_or_else(|| {
                    "materialize requires a target label or --refresh / --check / --clean / --list".to_owned()
                })?;
                materialize::apply(target, check, force, &config, root, &opts)
            }
        }
        // Queries ignore execution options but still reject invalid global
        // configuration and runtime flags like executing commands.
        Command::Affected {
            since,
            base,
            format,
            explain,
        } => {
            let ws = inv.inferred()?;
            ws.exec(Settings::Default)?;
            query::affected(
                since.as_deref(),
                base.as_deref(),
                format.as_deref(),
                explain,
                &ws.root,
            )
        }
        Command::Why {
            from,
            to,
            since,
            all,
        } => {
            let ws = inv.workspace()?;
            ws.exec(Settings::Default)?;
            query::why(&from, to.as_deref(), since.as_deref(), all, &ws.root)
        }
        Command::Cache { command } => {
            let ws = inv.workspace()?;
            let (_, opts) = ws.exec(Settings::Default)?;
            let root = &ws.root;
            match command {
                CacheCommand::Evidence {
                    family,
                    export,
                    import,
                    json,
                } => cache::evidence(
                    root,
                    &opts,
                    family.as_deref(),
                    export.as_deref(),
                    import.as_deref(),
                    json,
                ),
                CacheCommand::Quarantine { json } => cache::quarantine(root, &opts, json),
                CacheCommand::Stats { physical, json } => cache::stats(root, &opts, physical, json),
                CacheCommand::Gc {
                    dry_run,
                    max_bytes,
                    max_age_days,
                    prune_warm,
                    warm_max_age_days,
                    min_free,
                    json,
                } => cache::gc(
                    root,
                    &opts,
                    dry_run,
                    max_bytes.as_deref(),
                    max_age_days,
                    prune_warm,
                    warm_max_age_days,
                    min_free.as_deref(),
                    json,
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
            }
        }
    }
}

#[test]
fn json_follows_the_selected_command_and_ignores_forwarded_arguments() {
    let json = |args: &str| {
        let parsed = Cli::command()
            .try_get_matches_from(args.split_whitespace())
            .unwrap();
        json_requested(&parsed)
    };
    assert!(json("anneal cache stats --json"));
    assert!(json("anneal toolchain status --json"));
    assert!(json("anneal libraries list --json"));
    assert!(!json("anneal run //:app -- --json"));
    assert!(!json("anneal test //:app"));
}
