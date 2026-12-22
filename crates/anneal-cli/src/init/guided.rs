//! Guided interactive onboarding (`anneal init --interactive`) and
//! machine-readable dry-run proposals (`anneal init --dry-run --json`).
//!
//! Preserves all non-destructive guarantees of `anneal init`:
//! - Never overwrites existing files or follows symlinks.
//! - Never executes project scripts or host tools implicitly.
//! - Never untracks or deletes files in Git (migration steps are advisory only).

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use anneal_loader::is_build_file_name;
use serde::Serialize;

use crate::toolchain_cmd::{self, AddOptions};

use super::adoption::{discover_for_init, GeneratedImportLink, MigrationProposal};
use super::report::{self, AdoptionReport};
use super::{
    build_consumer_hints, check_anneal_toml_writable_for_pinning, detect_toolchain_hints_detailed,
    display_rel, gitignore_has_anneal, render_starter_anneal_toml, scan, DetectedToolchain, Scan,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlannedFile {
    pub path: String,
    pub action: &'static str,
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<String>,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProjectProposal {
    pub dir: String,
    pub manifest: &'static str,
    pub eligible: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starter: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolchainHintPlan {
    pub preset: String,
    pub version: String,
    pub source: String,
    pub command: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolchainRecommendation {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub required: Vec<String>,
    pub nix_manifest_active: bool,
    pub flake_detected: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<ToolchainHintPlan>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub recommendations: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuditAdoptionSummary {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub suggestions: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cross_language_imports: Vec<GeneratedImportLink>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub migration_proposals: Vec<MigrationProposal>,
    pub discovery_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InitSummary {
    pub would_create: usize,
    pub skipped_existing: usize,
    pub creates_build: bool,
    pub existing_build: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InitProposal {
    pub version: u32,
    pub ok: bool,
    pub command: &'static str,
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub only: Option<String>,
    pub files: Vec<PlannedFile>,
    pub projects: Vec<ProjectProposal>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    pub gitignore_needs_anneal: bool,
    pub toolchains: ToolchainRecommendation,
    pub audit: AuditAdoptionSummary,
    pub report: AdoptionReport,
    pub summary: InitSummary,
}

/// Compute recommended toolchain provisioning based on detected starter rules,
/// version hint files, and Nix environment signals. Never runs host tools or
/// contacts the network.
pub(crate) fn recommend_toolchains(
    root: &Path,
    required_rules: &BTreeSet<String>,
    hints: &[DetectedToolchain],
) -> ToolchainRecommendation {
    let mut required = BTreeSet::new();
    for rule in required_rules {
        match rule.as_str() {
            "cargo_workspace" => {
                required.insert("rust".to_owned());
            }
            "pnpm_workspace" => {
                required.insert("node".to_owned());
                required.insert("pnpm".to_owned());
            }
            "npm_workspace" => {
                required.insert("node".to_owned());
            }
            "python_workspace" => {
                required.insert("python".to_owned());
                required.insert("uv".to_owned());
            }
            "nickel_eval" => {
                required.insert("nickel".to_owned());
            }
            _ => {}
        }
    }

    let nix_manifest_active = std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_some();
    let flake_detected = root.join("flake.nix").is_file();

    let has_pnpm_workspace = required_rules.contains("pnpm_workspace");
    let hint_plans: Vec<ToolchainHintPlan> = hints
        .iter()
        .map(|h| ToolchainHintPlan {
            preset: h.preset.clone(),
            version: h.version.clone(),
            source: h.source.clone(),
            command: if has_pnpm_workspace && h.preset == "pnpm" {
                format!(
                    "# align `node` toolchain (`ANNEAL_TOOLCHAIN_MANIFEST` / `[toolchains.node]`) with pnpm@{}",
                    h.version
                )
            } else {
                format!("anneal toolchain add {} {}", h.preset, h.version)
            },
        })
        .collect();
    let hinted_presets: BTreeSet<&str> = hints.iter().map(|h| h.preset.as_str()).collect();

    let mut recommendations = Vec::new();
    if nix_manifest_active {
        recommendations.push(
            "ANNEAL_TOOLCHAIN_MANIFEST is active; Nix-supplied toolchains will be used without pinning."
                .to_owned(),
        );
    } else if flake_detected {
        recommendations.push(
            "flake.nix detected: run inside `nix develop` to supply ANNEAL_TOOLCHAIN_MANIFEST, or pin toolchains in anneal.toml."
                .to_owned(),
        );
    }

    if hint_plans
        .iter()
        .any(|h| !(has_pnpm_workspace && h.preset == "pnpm"))
    {
        recommendations.push(
            "Pin detected toolchains with `anneal init --pin-toolchains` or run the `anneal toolchain add ...` commands above."
                .to_owned(),
        );
    }
    if has_pnpm_workspace && !nix_manifest_active {
        recommendations.push(
            "`pnpm_workspace` resolves both `node` and `pnpm` from the `node` toolchain (`ANNEAL_TOOLCHAIN_MANIFEST` or `[toolchains.node]` declaring `pnpm`); standalone `anneal toolchain add pnpm` is only for `genrule`/`command_test`."
                .to_owned(),
        );
    }

    if !nix_manifest_active {
        let missing: Vec<&str> = required
            .iter()
            .map(String::as_str)
            .filter(|tool| !hinted_presets.contains(tool))
            .collect();
        if !missing.is_empty() {
            let addable: Vec<&str> = missing
                .iter()
                .copied()
                .filter(|t| matches!(*t, "rust" | "node" | "pnpm" | "uv" | "nickel"))
                .collect();
            if !addable.is_empty() {
                recommendations.push(format!(
                    "Detected targets need {} toolchain(s); provision via Nix (`ANNEAL_TOOLCHAIN_MANIFEST`) or pin with `anneal toolchain add <preset> <version>` ({}).",
                    missing.join(", "),
                    addable.join(", ")
                ));
            } else {
                recommendations.push(format!(
                    "Detected targets need {} toolchain(s); provision via Nix (`ANNEAL_TOOLCHAIN_MANIFEST`) or `anneal toolchain pin`.",
                    missing.join(", ")
                ));
            }
            recommendations.push(
                "For quick local-only experimentation without Nix or pins, pass `--host-toolchains` explicitly (never enabled implicitly)."
                    .to_owned(),
            );
        }
    }

    ToolchainRecommendation {
        required: required.into_iter().collect(),
        nix_manifest_active,
        flake_detected,
        hints: hint_plans,
        recommendations,
    }
}

/// Build the full read-only dry-run proposal for `root`.
#[allow(dead_code)]
pub fn build_proposal(root: &Path, only: Option<&Path>) -> Result<InitProposal, String> {
    build_proposal_with_report(root, only, None)
}

/// Build the full read-only dry-run proposal for `root`, optionally including
/// a Markdown incremental adoption report file at `report_path`.
pub fn build_proposal_with_report(
    root: &Path,
    only: Option<&Path>,
    report_path: Option<&Path>,
) -> Result<InitProposal, String> {
    if !root.is_dir() {
        return Err(format!("missing workspace directory {}", root.display()));
    }
    let validated_report = match report_path {
        Some(path) => Some(report::validate_report_path(root, path)?),
        None => None,
    };
    let only = only.map(|p| p.strip_prefix(".").unwrap_or(p));
    let scan_result = scan(root, only);

    if let Some(dir) = only {
        if scan_result.planned.is_empty() {
            return Err(format!(
                "no starter BUILD for `{}`. Run `anneal init --dry-run` to see available directories and skips.",
                display_rel(dir)
            ));
        }
    }

    let (hints, hint_conflicts) = if only.is_none() {
        detect_toolchain_hints_detailed(root, &scan_result.discovered_dirs)
    } else {
        (Vec::new(), Vec::new())
    };
    let toolchains = recommend_toolchains(root, &scan_result.planned_rules, &hints);
    let consumer_hints = build_consumer_hints(&scan_result);

    let (suggestions, discovery) = if only.is_none() {
        let suggestions = crate::audit::suggestions(root);
        let discovery = discover_for_init(root, &consumer_hints);
        (suggestions, discovery)
    } else {
        (Vec::new(), super::adoption::AdoptionDiscovery::default())
    };

    let adoption_report =
        report::build_adoption_report(root, &scan_result, &hints, &hint_conflicts, &discovery);

    let Scan {
        mut planned,
        projects,
        notes,
        existing_build,
        ..
    } = scan_result;

    planned.insert(
        PathBuf::from("anneal.toml"),
        render_starter_anneal_toml(&hints, &adoption_report).into(),
    );
    if let Some(rel_report) = &validated_report {
        planned.insert(
            rel_report.clone(),
            report::render_markdown(&adoption_report).into(),
        );
    }

    let mut files = Vec::new();
    let mut would_create = 0usize;
    let mut skipped_existing = 0usize;
    let mut creates_build = false;

    for (rel, file) in planned {
        let content = file.content;
        let abs = root.join(&rel);
        let exists = fs::symlink_metadata(&abs).is_ok();
        let is_build = rel
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_build_file_name);
        let is_report = validated_report.as_ref().is_some_and(|r| r == &rel);
        let targets = file
            .targets
            .into_iter()
            .map(|target| target.label)
            .collect();

        if exists {
            skipped_existing += 1;
        } else {
            would_create += 1;
            creates_build |= is_build;
        }

        files.push(PlannedFile {
            path: display_rel(&rel),
            action: if exists { "skip_existing" } else { "create" },
            kind: if is_build {
                "build"
            } else if is_report {
                "report"
            } else {
                "config"
            },
            targets,
            content,
        });
    }

    let project_proposals: Vec<ProjectProposal> = projects
        .into_iter()
        .map(|p| ProjectProposal {
            dir: display_rel(&p.dir),
            manifest: p.manifest,
            eligible: p.eligible,
            starter: p.starter,
            notes: p.notes,
        })
        .collect();

    Ok(InitProposal {
        version: 1,
        ok: true,
        command: "init",
        dry_run: true,
        only: only.map(display_rel),
        files,
        projects: project_proposals,
        notes,
        gitignore_needs_anneal: !gitignore_has_anneal(root),
        toolchains,
        audit: AuditAdoptionSummary {
            suggestions,
            cross_language_imports: discovery.links,
            migration_proposals: discovery.migrations,
            discovery_truncated: discovery.truncated,
        },
        report: adoption_report,
        summary: InitSummary {
            would_create,
            skipped_existing,
            creates_build,
            existing_build,
        },
    })
}

/// Emit machine-readable version 1 JSON dry-run proposals without writing files.
#[allow(dead_code)]
pub fn run_json(root: &Path, only: Option<&Path>) -> Result<i32, String> {
    run_json_with_report(root, only, None)
}

/// Emit machine-readable version 1 JSON dry-run proposals (optionally including a planned report file).
pub fn run_json_with_report(
    root: &Path,
    only: Option<&Path>,
    report_path: Option<&Path>,
) -> Result<i32, String> {
    let proposal = build_proposal_with_report(root, only, report_path)?;
    let json = serde_json::to_string(&proposal).map_err(|e| e.to_string())?;
    println!("{json}");
    Ok(0)
}

/// Run guided interactive `anneal init --interactive` using stdin/stdout.
#[allow(dead_code)]
pub fn run_interactive(
    root: &Path,
    only: Option<&Path>,
    pin_toolchains_default: bool,
) -> Result<i32, String> {
    run_interactive_with_report(root, only, pin_toolchains_default, None)
}

/// Run guided interactive `anneal init --interactive` with optional `--report` file.
pub fn run_interactive_with_report(
    root: &Path,
    only: Option<&Path>,
    pin_toolchains_default: bool,
    report_path: Option<&Path>,
) -> Result<i32, String> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();
    run_interactive_io_with_report(
        root,
        only,
        pin_toolchains_default,
        report_path,
        &mut reader,
        &mut writer,
        |ws_root, hints| {
            for hint in hints {
                println!(
                    "pinning detected toolchain `{} {}` (from {})...",
                    hint.preset, hint.version, hint.source
                );
                toolchain_cmd::add(
                    ws_root,
                    AddOptions {
                        preset: hint.preset.clone(),
                        version: hint.version.clone(),
                        platforms: Vec::new(),
                    },
                )?;
            }
            Ok(())
        },
    )
}

/// Testable core for guided interactive `anneal init --interactive`.
/// Never writes any files until the user explicitly reviews, chooses, previews,
/// and confirms with `y`/`yes`. Aborts safely without changes on EOF or cancel.
#[allow(dead_code)]
pub fn run_interactive_io<R, W, F>(
    root: &Path,
    only: Option<&Path>,
    pin_toolchains_default: bool,
    input: &mut R,
    output: &mut W,
    pin_fn: F,
) -> Result<i32, String>
where
    R: BufRead,
    W: Write,
    F: FnMut(&Path, &[DetectedToolchain]) -> Result<(), String>,
{
    run_interactive_io_with_report(
        root,
        only,
        pin_toolchains_default,
        None,
        input,
        output,
        pin_fn,
    )
}

pub fn run_interactive_io_with_report<R, W, F>(
    root: &Path,
    only: Option<&Path>,
    pin_toolchains_default: bool,
    report_path: Option<&Path>,
    input: &mut R,
    output: &mut W,
    mut pin_fn: F,
) -> Result<i32, String>
where
    R: BufRead,
    W: Write,
    F: FnMut(&Path, &[DetectedToolchain]) -> Result<(), String>,
{
    let proposal = build_proposal_with_report(root, only, report_path)?;

    writeln!(output, "Anneal guided init — read-only discovery complete")
        .map_err(|e| e.to_string())?;
    writeln!(
        output,
        "(Non-destructive: existing files are never overwritten, and Git files are never untracked or deleted.)"
    )
    .map_err(|e| e.to_string())?;
    writeln!(output).map_err(|e| e.to_string())?;

    let creatable: Vec<&PlannedFile> = proposal
        .files
        .iter()
        .filter(|f| f.action == "create")
        .collect();
    let skipped: Vec<&PlannedFile> = proposal
        .files
        .iter()
        .filter(|f| f.action == "skip_existing")
        .collect();

    writeln!(output, "Proposed files to create ({}):", creatable.len())
        .map_err(|e| e.to_string())?;
    if creatable.is_empty() {
        writeln!(output, "  none (all planned files already exist)").map_err(|e| e.to_string())?;
    } else {
        for (idx, file) in creatable.iter().enumerate() {
            if file.targets.is_empty() {
                writeln!(output, "  [{}] {} ({})", idx + 1, file.path, file.kind)
                    .map_err(|e| e.to_string())?;
            } else {
                writeln!(
                    output,
                    "  [{}] {} ({}) -> {}",
                    idx + 1,
                    file.path,
                    file.kind,
                    file.targets.join(", ")
                )
                .map_err(|e| e.to_string())?;
            }
        }
    }

    if !skipped.is_empty() {
        writeln!(output, "\nExisting files preserved ({}):", skipped.len())
            .map_err(|e| e.to_string())?;
        for file in &skipped {
            writeln!(output, "  skipped  {} (already exists)", file.path)
                .map_err(|e| e.to_string())?;
        }
    }

    if !proposal.notes.is_empty() {
        writeln!(output, "\nNotes:").map_err(|e| e.to_string())?;
        for note in &proposal.notes {
            writeln!(output, "  note: {note}").map_err(|e| e.to_string())?;
        }
    }

    // Surface audit suggestions and concrete cross-language migration proposals.
    if !proposal.audit.suggestions.is_empty()
        || !proposal.audit.cross_language_imports.is_empty()
        || !proposal.audit.migration_proposals.is_empty()
    {
        writeln!(output, "\nAudit & adoption findings (advisory, read-only):")
            .map_err(|e| e.to_string())?;
        for s in &proposal.audit.suggestions {
            writeln!(output, "  {s}").map_err(|e| e.to_string())?;
        }
        if !proposal.audit.migration_proposals.is_empty() {
            writeln!(
                output,
                "\nConcrete producer/consumer & out-of-Git migration proposals (manual; never auto-deleted):"
            )
            .map_err(|e| e.to_string())?;
            for mig in &proposal.audit.migration_proposals {
                let lang_tag = if mig.languages.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", mig.languages.join(" -> "))
                };
                writeln!(
                    output,
                    "  - `{}`{lang_tag} -> consumer `{}` via `{}` (producer proposal: `{}`)",
                    mig.generated_path,
                    mig.consumer_target,
                    mig.route_attr,
                    mig.producer_target_proposal
                )
                .map_err(|e| e.to_string())?;
                if !mig.importing_files.is_empty() {
                    writeln!(
                        output,
                        "    imported by: {}",
                        mig.importing_files.join(", ")
                    )
                    .map_err(|e| e.to_string())?;
                }
                if let Some(step) = mig.manual_steps.first() {
                    writeln!(output, "    first step: {step}").map_err(|e| e.to_string())?;
                }
                if mig.tracked_in_git {
                    writeln!(
                        output,
                        "    out-of-Git: add `{}` to `.gitignore`, configure `[[materialize]]`, then remove manually with `git rm`",
                        mig.gitignore_entry
                    )
                    .map_err(|e| e.to_string())?;
                }
            }
        }
    }

    // Surface recommended toolchain provisioning.
    if !proposal.toolchains.hints.is_empty() || !proposal.toolchains.recommendations.is_empty() {
        writeln!(output, "\nToolchain provisioning:").map_err(|e| e.to_string())?;
        for hint in &proposal.toolchains.hints {
            writeln!(output, "  {}   # from {}", hint.command, hint.source)
                .map_err(|e| e.to_string())?;
        }
        for rec in &proposal.toolchains.recommendations {
            writeln!(output, "  tip: {rec}").map_err(|e| e.to_string())?;
        }
    }

    // Surface incremental adoption summary (CI gaps, service needs, native libs).
    let summary_lines = report::render_console_summary(&proposal.report);
    if !summary_lines.is_empty() {
        writeln!(output, "\nIncremental adoption overview:").map_err(|e| e.to_string())?;
        for line in summary_lines {
            writeln!(output, "  {line}").map_err(|e| e.to_string())?;
        }
    }

    if proposal.gitignore_needs_anneal {
        writeln!(
            output,
            "\nnote: add `.anneal/` to `.gitignore` so local build state stays untracked"
        )
        .map_err(|e| e.to_string())?;
    }

    if creatable.is_empty() {
        writeln!(
            output,
            "\ninit (interactive): no new files to create. Run `anneal describe` or `anneal audit` to inspect the workspace."
        )
        .map_err(|e| e.to_string())?;
        return Ok(0);
    }

    // Step 1: Choose which files to create.
    let selected_indices = match prompt_selection(creatable.len(), input, output)? {
        Some(indices) if !indices.is_empty() => indices,
        _ => {
            writeln!(
                output,
                "init (interactive): cancelled — no files were written."
            )
            .map_err(|e| e.to_string())?;
            return Ok(0);
        }
    };

    // Step 2: Optional explicit toolchain pinning prompt when hints exist.
    let detected_hints: Vec<DetectedToolchain> = proposal
        .toolchains
        .hints
        .iter()
        .map(|h| DetectedToolchain {
            preset: h.preset.clone(),
            version: h.version.clone(),
            source: h.source.clone(),
        })
        .collect();
    let pin_after = if !detected_hints.is_empty() && only.is_none() {
        match prompt_yes_no(
            "Pin detected toolchains into anneal.toml after writing?",
            pin_toolchains_default,
            input,
            output,
        )? {
            Some(choice) => choice,
            None => {
                writeln!(
                    output,
                    "init (interactive): input closed — cancelled without writing any files."
                )
                .map_err(|e| e.to_string())?;
                return Ok(0);
            }
        }
    } else {
        false
    };

    // Step 3: Full preview of selected files before applying.
    writeln!(output, "\nPreview of selected changes:").map_err(|e| e.to_string())?;
    for &idx in &selected_indices {
        let file = creatable[idx];
        writeln!(output, "  would create  {}", file.path).map_err(|e| e.to_string())?;
        for line in file.content.lines() {
            writeln!(output, "    | {line}").map_err(|e| e.to_string())?;
        }
    }
    if pin_after {
        writeln!(
            output,
            "  would pin {} detected toolchain(s) into anneal.toml",
            detected_hints.len()
        )
        .map_err(|e| e.to_string())?;
    }

    // Step 4: Explicit final confirmation (default: No).
    let confirmed = match prompt_yes_no("Apply these changes?", false, input, output)? {
        Some(yes) => yes,
        None => {
            writeln!(
                output,
                "init (interactive): input closed — cancelled without writing any files."
            )
            .map_err(|e| e.to_string())?;
            return Ok(0);
        }
    };

    if !confirmed {
        writeln!(
            output,
            "init (interactive): cancelled — no files were written."
        )
        .map_err(|e| e.to_string())?;
        return Ok(0);
    }

    if pin_after {
        check_anneal_toml_writable_for_pinning(root)?;
    }

    // Apply selected files non-destructively (`create_new(true)` + symlink check).
    let mut created = 0usize;
    let mut skipped_now = skipped.len();
    let mut created_build = false;
    for &idx in &selected_indices {
        let file = creatable[idx];
        let rel = Path::new(&file.path);
        let abs = root.join(rel);
        if fs::symlink_metadata(&abs).is_ok() {
            writeln!(output, "  skipped  {} (already exists)", file.path)
                .map_err(|e| e.to_string())?;
            skipped_now += 1;
            continue;
        }
        if let Some(parent) = abs.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("creating `{}`: {e}", parent.display()))?;
        }
        let mut handle = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&abs)
            .map_err(|e| format!("writing `{}`: {e}", abs.display()))?;
        handle
            .write_all(file.content.as_bytes())
            .map_err(|e| format!("writing `{}`: {e}", abs.display()))?;
        writeln!(output, "  created  {}", file.path).map_err(|e| e.to_string())?;
        created += 1;
        created_build |= file.kind == "build";
    }

    if pin_after {
        pin_fn(root, &detected_hints)?;
    }

    if created_build {
        writeln!(
            output,
            "init (interactive) ok — created {created} file(s), skipped {skipped_now} existing file(s)"
        )
        .map_err(|e| e.to_string())?;
        writeln!(
            output,
            "Next: run `anneal doctor`, `anneal check //...`, or `anneal audit` to review migration steps."
        )
        .map_err(|e| e.to_string())?;
    } else {
        writeln!(
            output,
            "init (interactive) — created {created} file(s) with no new BUILD targets, skipped {skipped_now} existing file(s)."
        )
        .map_err(|e| e.to_string())?;
    }

    Ok(0)
}

fn prompt_selection<R: BufRead, W: Write>(
    count: usize,
    input: &mut R,
    output: &mut W,
) -> Result<Option<Vec<usize>>, String> {
    const MAX_ATTEMPTS: usize = 5;
    for _ in 0..MAX_ATTEMPTS {
        write!(
            output,
            "\nSelect files to create [all / comma-separated numbers 1..{count} / none] (default: all): "
        )
        .map_err(|e| e.to_string())?;
        output.flush().map_err(|e| e.to_string())?;

        let mut line = String::new();
        let bytes = input.read_line(&mut line).map_err(|e| e.to_string())?;
        if bytes == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("all")
            || trimmed.eq_ignore_ascii_case("a")
        {
            return Ok(Some((0..count).collect()));
        }
        if matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "none" | "n" | "q" | "quit" | "cancel"
        ) {
            return Ok(Some(Vec::new()));
        }

        match parse_index_selection(trimmed, count) {
            Ok(selected) => return Ok(Some(selected)),
            Err(msg) => {
                writeln!(output, "invalid selection: {msg}").map_err(|e| e.to_string())?;
            }
        }
    }
    writeln!(output, "too many invalid responses; aborting safely.").map_err(|e| e.to_string())?;
    Ok(None)
}

fn parse_index_selection(raw: &str, count: usize) -> Result<Vec<usize>, String> {
    let mut selected = BTreeSet::new();
    for token in raw.split(|c: char| c == ',' || c.is_ascii_whitespace()) {
        if token.is_empty() {
            continue;
        }
        let n: usize = token
            .parse()
            .map_err(|_| format!("`{token}` is not a number in 1..={count}"))?;
        if n == 0 || n > count {
            return Err(format!("`{n}` is out of range (expected 1..={count})"));
        }
        selected.insert(n - 1);
    }
    if selected.is_empty() {
        return Err(format!("enter `all`, `none`, or numbers in 1..={count}"));
    }
    Ok(selected.into_iter().collect())
}

fn prompt_yes_no<R: BufRead, W: Write>(
    prompt: &str,
    default: bool,
    input: &mut R,
    output: &mut W,
) -> Result<Option<bool>, String> {
    let suffix = if default { "[Y/n]" } else { "[y/N]" };
    const MAX_ATTEMPTS: usize = 5;
    for _ in 0..MAX_ATTEMPTS {
        write!(output, "{prompt} {suffix}: ").map_err(|e| e.to_string())?;
        output.flush().map_err(|e| e.to_string())?;
        let mut line = String::new();
        let bytes = input.read_line(&mut line).map_err(|e| e.to_string())?;
        if bytes == 0 {
            return Ok(None);
        }
        match line.trim().to_ascii_lowercase().as_str() {
            "" => return Ok(Some(default)),
            "y" | "yes" => return Ok(Some(true)),
            "n" | "no" | "q" | "quit" => return Ok(Some(false)),
            other => {
                writeln!(output, "please answer `y` or `n` (got `{other}`)")
                    .map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn write_file(root: &Path, rel: &str, content: &str) {
        let p = root.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, content).unwrap();
    }

    #[test]
    fn build_proposal_emits_machine_readable_plan_without_writing_files() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path();
        write_file(
            root,
            "api/Cargo.toml",
            "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write_file(root, "api/Cargo.lock", "version = 4\n");
        write_file(
            root,
            "rust-toolchain.toml",
            "[toolchain]\nchannel = \"1.85.0\"\n",
        );
        write_file(
            root,
            "web/package.json",
            r#"{"name":"web","scripts":{"typecheck":"tsc --noEmit","test":"vitest run"}}"#,
        );
        write_file(root, "web/pnpm-lock.yaml", "lockfileVersion: '9.0'\n");
        write_file(
            root,
            "web/openapi-ts.config.ts",
            "export default { input: './openapi.json', output: './src/client' };\n",
        );
        write_file(
            root,
            "web/src/client/sdk.gen.ts",
            "// This file is auto-generated by @hey-api/openapi-ts\nexport const list = () => [];\n",
        );
        write_file(
            root,
            "web/src/App.tsx",
            "import { list } from './client/sdk.gen';\nexport const App = () => list();\n",
        );

        let proposal = build_proposal(root, None).unwrap();
        assert_eq!(proposal.version, 1);
        assert!(proposal.ok);
        assert!(proposal.dry_run);
        assert_eq!(proposal.command, "init");
        assert_eq!(proposal.summary.would_create, 3);
        assert!(proposal.summary.creates_build);
        assert!(proposal.toolchains.required.contains(&"rust".to_owned()));
        assert!(proposal.toolchains.required.contains(&"node".to_owned()));
        assert!(proposal.toolchains.required.contains(&"pnpm".to_owned()));
        assert_eq!(proposal.toolchains.hints.len(), 1);
        assert_eq!(
            proposal.toolchains.hints[0].command,
            "anneal toolchain add rust 1.85.0"
        );
        assert!(
            !proposal.audit.cross_language_imports.is_empty(),
            "expected cross-language import in proposal: {:?}",
            proposal.audit
        );
        assert!(
            !proposal.audit.migration_proposals.is_empty(),
            "expected concrete migration proposal: {:?}",
            proposal.audit
        );
        // Must remain strictly read-only.
        assert!(!root.join("anneal.toml").exists());
        assert!(!root.join("api/BUILD").exists());
        assert!(!root.join("web/BUILD").exists());
        assert!(!root.join(".anneal").exists());

        // Must serialize cleanly to valid JSON.
        let val: serde_json::Value = serde_json::to_value(&proposal).expect("serialize proposal");
        assert_eq!(val["version"], 1);
        assert_eq!(val["dry_run"], true);
    }

    #[test]
    fn interactive_choose_subset_preview_and_apply_writes_only_selected() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path();
        write_file(
            root,
            "api/Cargo.toml",
            "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write_file(
            root,
            "web/package.json",
            r#"{"name":"web","scripts":{"check":"true"}}"#,
        );
        write_file(root, "web/pnpm-lock.yaml", "lockfileVersion: '9.0'\n");

        // Planned files sorted by path:
        // [1] anneal.toml, [2] api/BUILD, [3] web/BUILD
        let mut input = Cursor::new("1,2\ny\n");
        let mut out = Vec::new();
        let mut pinned = false;
        let code = run_interactive_io(root, None, false, &mut input, &mut out, |_, _| {
            pinned = true;
            Ok(())
        })
        .unwrap();
        assert_eq!(code, 0);
        assert!(!pinned);

        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Preview of selected changes:"), "{text}");
        assert!(text.contains("would create  api/BUILD"), "{text}");
        assert!(text.contains("cargo_workspace(name = \"api\")"), "{text}");
        assert!(!text.contains("would create  web/BUILD"), "{text}");
        assert!(root.join("anneal.toml").is_file());
        assert!(root.join("api/BUILD").is_file());
        assert!(!root.join("web/BUILD").exists());
    }

    #[test]
    fn interactive_decline_or_eof_writes_nothing() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path();
        write_file(
            root,
            "api/Cargo.toml",
            "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );

        // 1. Decline at final confirmation.
        let mut input = Cursor::new("all\nn\n");
        let mut out = Vec::new();
        let code =
            run_interactive_io(root, None, false, &mut input, &mut out, |_, _| Ok(())).unwrap();
        assert_eq!(code, 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("cancelled — no files were written"), "{text}");
        assert!(!root.join("anneal.toml").exists());
        assert!(!root.join("api/BUILD").exists());

        // 2. Empty stdin (EOF) aborts safely with zero writes.
        let mut eof = Cursor::new("");
        let mut out2 = Vec::new();
        let code2 =
            run_interactive_io(root, None, false, &mut eof, &mut out2, |_, _| Ok(())).unwrap();
        assert_eq!(code2, 0);
        assert!(!root.join("anneal.toml").exists());
        assert!(!root.join("api/BUILD").exists());
    }

    #[test]
    fn interactive_toolchain_pinning_is_explicit_opt_in_only() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path();
        write_file(
            root,
            "api/Cargo.toml",
            "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write_file(
            root,
            "rust-toolchain.toml",
            "[toolchain]\nchannel = \"1.85.0\"\n",
        );

        // User accepts all files, says `y` to pinning, and `y` to apply.
        let mut input = Cursor::new("all\ny\ny\n");
        let mut out = Vec::new();
        let mut pinned_presets = Vec::new();
        let code = run_interactive_io(root, None, false, &mut input, &mut out, |_, hints| {
            pinned_presets.extend(hints.iter().map(|h| format!("{}@{}", h.preset, h.version)));
            Ok(())
        })
        .unwrap();
        assert_eq!(code, 0);
        assert_eq!(pinned_presets, vec!["rust@1.85.0"]);
        assert!(root.join("api/BUILD").is_file());
    }

    #[test]
    fn interactive_preserves_existing_files_and_refuses_symlink_on_pin() {
        use std::os::unix::fs::symlink;

        let ws = tempfile::tempdir().unwrap();
        let root = ws.path();
        let outside = tempfile::NamedTempFile::new().unwrap();
        symlink(outside.path(), root.join("anneal.toml")).unwrap();
        write_file(
            root,
            "api/Cargo.toml",
            "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write_file(
            root,
            "rust-toolchain.toml",
            "[toolchain]\nchannel = \"1.85.0\"\n",
        );
        write_file(root, "existing/BUILD", "# user-owned\n");

        // User chooses all creatable files (api/BUILD), opts into pinning, confirms apply.
        let mut input = Cursor::new("all\ny\ny\n");
        let mut out = Vec::new();
        let err = run_interactive_io(root, None, false, &mut input, &mut out, |_, _| Ok(()))
            .expect_err("must refuse pinning through symlink anneal.toml");
        assert!(err.contains("symlink"), "{err}");
        assert!(!root.join("api/BUILD").exists());
        assert_eq!(
            fs::read_to_string(root.join("existing/BUILD")).unwrap(),
            "# user-owned\n"
        );
        assert!(fs::read(outside.path()).unwrap().is_empty());
    }
}
