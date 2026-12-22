//! Declarative real-repository acceptance runner (`anneal scenario <file.toml> [--json]`).
//!
//! Replays deterministic multi-step Anneal acceptance scenarios in a clean,
//! private temporary workspace with isolated Git history and retained `.anneal`
//! and store state across steps. Sources must be either approved Anneal source
//! targets (`http_archive`, `github_repository`, `git_repository`, `patch_tree`,
//! `overlay_tree`, `subtree`, `http_file`, `tar_pkg`) built via the current
//! `anneal` binary or SHA-256 digest-pinned local archive fixtures. Host shell
//! commands, host toolchain opt-ins, native host checks, arbitrary `git clone`,
//! and `.git`/symlink escape writes are rejected.

mod runner;
mod safety;
mod source;
mod spec;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use runner::ScenarioReport;

/// CLI arguments for `anneal scenario`.
#[derive(Debug, Clone, clap::Args)]
pub struct Args {
    /// Path to the declarative scenario TOML file.
    pub file: PathBuf,
    /// Emit machine-readable version 1 JSON output.
    #[arg(long)]
    pub json: bool,
}

/// Execute `anneal scenario <file.toml> [--json]` using the current executable.
pub fn run(root: &Path, args: &Args, config: &crate::config::ConfigArgs) -> Result<i32, String> {
    let policy = config.resolve_policy()?;
    if !root.is_dir() {
        return Err(format!(
            "workspace root {} is not a directory",
            root.display()
        ));
    }
    let exe =
        std::env::current_exe().map_err(|e| format!("locating current anneal executable: {e}"))?;
    let resolved_file = if args.file.is_absolute() {
        args.file.clone()
    } else {
        root.join(&args.file)
    };
    let spec = spec::ScenarioSpec::load(&resolved_file)?;
    let display = args.file.display().to_string();
    let child = ScenarioBinary {
        path: exe,
        policy: policy.name(),
        recheck: config.recheck_cache,
        cache_args: config.preferences.cache_args(),
    };
    let report = runner::run_scenario(root, &display, &spec, &child)?;
    let rendered = format_report(&report, args.json)?;
    print!("{rendered}");
    Ok(i32::from(!report.ok))
}

fn format_report(report: &ScenarioReport, json: bool) -> Result<String, String> {
    if json {
        let mut s = serde_json::to_string(report)
            .map_err(|e| format!("serializing scenario JSON report: {e}"))?;
        s.push('\n');
        return Ok(s);
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "scenario {} ({}) [source: {}]",
        report.name, report.file, report.initial_source
    );
    if let Some(desc) = &report.description {
        let _ = writeln!(out, "  {desc}");
    }
    for step in &report.steps {
        let tag = match step.status {
            "passed" => "PASS",
            "failed" => "FAIL",
            _ => "SKIP",
        };
        let _ = writeln!(
            out,
            "  [{tag}] {}. {} ({}, {} ms)",
            step.index, step.name, step.kind, step.wall_ms
        );
        if let Some(details) = &step.details {
            if let Some(v) = details.get("verify") {
                let _ = writeln!(
                    out,
                    "         mode={} ok={} complete={} executed={} local_hits={}",
                    v["mode"].as_str().unwrap_or("?"),
                    v["ok"].as_bool().unwrap_or(false),
                    v["complete"].as_bool().unwrap_or(false),
                    v["summary"]["executed"].as_u64().unwrap_or(0),
                    v["summary"]["local_hits"].as_u64().unwrap_or(0),
                );
            } else if let (Some(warm), Some(clean)) = (details.get("warm"), details.get("clean")) {
                let _ = writeln!(
                    out,
                    "         parity={} warm(ok={}, exec={}, hits={}, {}ms) clean(ok={}, exec={}, hits={}, {}ms)",
                    details["parity_ok"].as_bool().unwrap_or(false),
                    warm["ok"].as_bool().unwrap_or(false),
                    warm["summary"]["executed"].as_u64().unwrap_or(0),
                    warm["summary"]["local_hits"].as_u64().unwrap_or(0),
                    warm["wall_ms"].as_u64().unwrap_or(0),
                    clean["ok"].as_bool().unwrap_or(false),
                    clean["summary"]["executed"].as_u64().unwrap_or(0),
                    clean["summary"]["local_hits"].as_u64().unwrap_or(0),
                    clean["wall_ms"].as_u64().unwrap_or(0),
                );
            }
        }
        for mismatch in &step.mismatches {
            let _ = writeln!(out, "         mismatch: {mismatch}");
        }
    }
    let _ = writeln!(
        out,
        "{}  {}/{} step(s) passed ({} failed, {} skipped) in {} ms",
        if report.ok { "PASSED" } else { "FAILED" },
        report.summary.passed_steps,
        report.summary.total_steps,
        report.summary.failed_steps,
        report.summary.skipped_steps,
        report.wall_ms
    );
    Ok(out)
}

// Pass only the selected policy and its explicit pins through the scenario's
// sanitized environment, including when the CLI overrides an inherited policy.
struct ScenarioBinary {
    path: PathBuf,
    policy: &'static str,
    recheck: bool,
    cache_args: Vec<String>,
}

impl ScenarioBinary {
    fn command(&self) -> std::process::Command {
        let mut cmd = std::process::Command::new(&self.path);
        cmd.env_clear()
            .args(["--execution-policy", self.policy])
            .args(&self.cache_args);
        if self.recheck {
            cmd.arg("--recheck-cache");
        }
        if self.policy == "hermit" {
            for key in [
                "ANNEAL_HERMIT_BIN",
                "ANNEAL_HERMIT_SHA256",
                "ANNEAL_HERMIT_ROOTS",
            ] {
                if let Some(value) = std::env::var_os(key) {
                    cmd.env(key, value);
                }
            }
        }
        cmd
    }
}
