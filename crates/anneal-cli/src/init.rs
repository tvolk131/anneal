//! `anneal init`: non-destructive workspace scaffolding.
//!
//! Scans an existing repository for Cargo workspaces, npm and pnpm workspaces,
//! offline-locked uv Python workspaces, and Nickel files and emits starter
//! `BUILD` file(s) and `anneal.toml` **without ever overwriting existing
//! files**.

use std::collections::BTreeSet;
pub(crate) mod adoption;
pub mod guided;
pub mod report;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anneal_loader::is_build_file_name;

use crate::toolchain_cmd::{self, AddOptions};
use crate::workspace::scan::{
    detect_toolchain_hints_detailed, display_rel, scan, DetectedToolchain, Scan,
};

/// CLI arguments for `anneal init`.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct Args {
    /// Scaffold only this detected directory (use . for the root) plus root config.
    #[arg(long, value_name = "DIR", conflicts_with = "pin_toolchains")]
    pub only: Option<PathBuf>,
    /// Preview files that would be created without writing anything.
    #[arg(long)]
    pub dry_run: bool,
    /// Resolve and SHA-256 pin detected toolchains (`rust-toolchain.toml`,
    /// `.node-version`, `packageManager`, `go.mod`) into `anneal.toml`.
    #[arg(long)]
    pub pin_toolchains: bool,
    /// Interactively review detected targets, adoption proposals, and file previews before applying.
    #[arg(long, short = 'i', conflicts_with_all = ["dry_run", "json"])]
    pub interactive: bool,
    /// Emit machine-readable version 1 JSON dry-run proposals without writing any files.
    #[arg(long, conflicts_with_all = ["interactive", "pin_toolchains"])]
    pub json: bool,
    /// Write a Markdown incremental adoption report to a new workspace-relative file (never overwrites).
    #[arg(long, value_name = "PATH")]
    pub report: Option<PathBuf>,
}

/// Dispatch `anneal init` from parsed CLI `Args` (supports noninteractive,
/// `--dry-run`, `--json` machine-readable dry-run proposals, `--report`, and `--interactive`).
pub fn run_args(root: &Path, args: &Args) -> Result<i32, String> {
    if args.interactive {
        guided::run_interactive_with_report(
            root,
            args.only.as_deref(),
            args.pin_toolchains,
            args.report.as_deref(),
        )
    } else if args.json {
        guided::run_json_with_report(root, args.only.as_deref(), args.report.as_deref())
    } else {
        run_with_report(
            root,
            args.dry_run,
            args.pin_toolchains,
            args.only.as_deref(),
            args.report.as_deref(),
        )
    }
}

pub(super) fn check_anneal_toml_writable_for_pinning(root: &Path) -> Result<(), String> {
    match fs::symlink_metadata(root.join("anneal.toml")) {
        Ok(meta) if !meta.is_file() => {
            Err("cannot pin toolchains through a symlink or non-file anneal.toml".into())
        }
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("checking anneal.toml: {error}"))
        }
        _ => Ok(()),
    }
}

pub(super) fn gitignore_has_anneal(root: &Path) -> bool {
    let gitignore = root.join(".gitignore");
    fs::read_to_string(&gitignore)
        .map(|s| {
            s.lines()
                .any(|l| l.trim() == ".anneal" || l.trim() == ".anneal/")
        })
        .unwrap_or(false)
}

#[allow(dead_code)]
pub fn run(
    root: &Path,
    dry_run: bool,
    pin_toolchains: bool,
    only: Option<&Path>,
) -> Result<i32, String> {
    run_with_report(root, dry_run, pin_toolchains, only, None)
}

pub fn run_with_report(
    root: &Path,
    dry_run: bool,
    pin_toolchains: bool,
    only: Option<&Path>,
    report_path: Option<&Path>,
) -> Result<i32, String> {
    // The optional toolchain writer updates a config in place. Refuse a
    // redirected destination before creating even the first BUILD file.
    if pin_toolchains && !dry_run {
        check_anneal_toml_writable_for_pinning(root)?;
    }
    let validated_report = match report_path {
        Some(path) => Some(report::validate_report_path(root, path)?),
        None => None,
    };
    let only = only.map(|p| p.strip_prefix(".").unwrap_or(p));
    let scan_result = scan(root, only);
    if let Some(dir) = only {
        if scan_result.planned.is_empty() {
            return Err(format!("no starter BUILD for `{}`. Run `anneal init --dry-run` to see available directories and skips.", display_rel(dir)));
        }
    }

    let (hints, hint_conflicts) = if only.is_none() {
        detect_toolchain_hints_detailed(root, &scan_result.discovered_dirs)
    } else {
        (Vec::new(), Vec::new())
    };
    let consumer_hints = build_consumer_hints(&scan_result);
    let discovery = if only.is_none() {
        adoption::discover_for_init(root, &consumer_hints)
    } else {
        adoption::AdoptionDiscovery::default()
    };
    let adoption_report =
        report::build_adoption_report(root, &scan_result, &hints, &hint_conflicts, &discovery);

    let Scan {
        mut planned,
        planned_rules,
        notes,
        existing_build,
        ..
    } = scan_result;

    // Always offer a starter `anneal.toml` at workspace root.
    planned.insert(
        PathBuf::from("anneal.toml"),
        render_starter_anneal_toml(&hints, &adoption_report).into(),
    );
    if let Some(rel_report) = validated_report {
        planned.insert(rel_report, report::render_markdown(&adoption_report).into());
    }

    let mut creates_build = false;
    let mut created = 0usize;
    let mut skipped = 0usize;
    for (rel, file) in &planned {
        let content = &file.content;
        let abs = root.join(rel);
        // Use symlink_metadata so existing files, directories, AND dangling symlinks
        // are never overwritten or followed.
        if fs::symlink_metadata(&abs).is_ok() {
            println!("  skipped  {} (already exists)", rel.display());
            skipped += 1;
            continue;
        }
        creates_build |= rel
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_build_file_name);
        if dry_run {
            println!("  would create  {}", rel.display());
            for line in content.lines() {
                println!("    | {line}");
            }
            created += 1;
        } else {
            if let Some(parent) = abs.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("creating `{}`: {e}", parent.display()))?;
            }
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&abs)
                .map_err(|e| format!("writing `{}`: {e}", abs.display()))?;
            file.write_all(content.as_bytes())
                .map_err(|e| format!("writing `{}`: {e}", abs.display()))?;
            println!("  created  {}", rel.display());
            created += 1;
        }
    }

    for note in &notes {
        println!("note: {note}");
    }

    for conflict in &hint_conflicts {
        println!(
            "note: conflicting `{}` versions detected ({}) in {}",
            conflict.preset,
            conflict.versions.join(" vs "),
            conflict.sources.join(", ")
        );
    }

    if dry_run && only.is_none() {
        for suggestion in crate::audit::suggestions(root) {
            println!("  {suggestion}");
        }
    }

    if only.is_none() {
        for line in report::render_console_summary(&adoption_report) {
            println!("{line}");
        }
    }

    if !adoption_report.next_steps.is_empty() {
        println!("next steps:");
        for (idx, step) in adoption_report.next_steps.iter().enumerate() {
            println!("  {}. {step}", idx + 1);
        }
    }

    // Friendly .gitignore check (never modifies .gitignore).
    if !gitignore_has_anneal(root) {
        println!("note: add `.anneal/` to `.gitignore` so local build state stays untracked");
    }

    let has_pnpm_workspace = planned_rules.contains("pnpm_workspace");
    if !hints.is_empty() {
        if pin_toolchains && !dry_run {
            for hint in &hints {
                if has_pnpm_workspace && hint.preset == "pnpm" {
                    println!(
                        "note: skipped standalone `anneal toolchain add pnpm {}` because `pnpm_workspace` resolves `pnpm` from the `node` toolchain (`ANNEAL_TOOLCHAIN_MANIFEST` or `[toolchains.node]`)",
                        hint.version
                    );
                    continue;
                }
                println!(
                    "pinning detected toolchain `{} {}` (from {})...",
                    hint.preset, hint.version, hint.source
                );
                toolchain_cmd::add(
                    root,
                    AddOptions {
                        preset: hint.preset.clone(),
                        version: hint.version.clone(),
                        platforms: Vec::new(),
                    },
                )?;
            }
        } else {
            println!("detected toolchain version hints:");
            for hint in &hints {
                if has_pnpm_workspace && hint.preset == "pnpm" {
                    println!(
                        "  pnpm@{} (from {}) — align the `node` toolchain (`ANNEAL_TOOLCHAIN_MANIFEST` / `flake.nix` or `[toolchains.node]`); standalone `anneal toolchain add pnpm {}` is only for genrule/command_test",
                        hint.version, hint.source, hint.version
                    );
                } else {
                    println!(
                        "  anneal toolchain add {} {}   # from {}",
                        hint.preset, hint.version, hint.source
                    );
                }
            }
            if !pin_toolchains
                && hints
                    .iter()
                    .any(|h| !(has_pnpm_workspace && h.preset == "pnpm"))
            {
                println!("tip: re-run with `anneal init --pin-toolchains` or run the commands above to pin them in anneal.toml");
            }
        }
    } else if !planned_rules.is_empty() && only.is_none() {
        let rec = guided::recommend_toolchains(root, &planned_rules, &hints);
        for line in &rec.recommendations {
            println!("tip: {line}");
        }
    }

    println!("Use anneal rules RULE --examples for BUILD syntax and anneal config paths for local settings.");
    if !creates_build {
        let mode = if dry_run { "init (dry-run)" } else { "init" };
        println!("{mode} — no new BUILD targets. anneal.toml alone defines no targets.");
        if existing_build {
            println!("Run `anneal describe` to see targets in existing BUILD files.");
        } else {
            println!(
                "Review the notes above or use `anneal rules` to define a BUILD target manually."
            );
        }
    } else if dry_run {
        println!(
            "init (dry-run): would create {created} file(s), skipped {skipped} existing file(s)"
        );
    } else {
        println!("init ok — created {created} file(s), skipped {skipped} existing file(s)");
    }
    Ok(0)
}

pub(super) fn build_consumer_hints(scan: &Scan) -> Vec<adoption::ConsumerTargetHint> {
    let mut hints = Vec::new();
    for (build_rel, file) in &scan.planned {
        let pkg = build_rel
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(display_rel)
            .unwrap_or_default();
        for target in &file.targets {
            hints.push(adoption::ConsumerTargetHint {
                package: pkg.clone(),
                label: target.label.clone(),
                rule: target.rule.to_owned(),
            });
        }
    }
    hints
}

pub(super) fn render_starter_anneal_toml(
    hints: &[DetectedToolchain],
    adoption_report: &report::AdoptionReport,
) -> String {
    let mut out = String::from(
        "\
# Anneal workspace configuration.
#
# Toolchain resolution order:
#   1. ANNEAL_TOOLCHAIN_MANIFEST (Nix manifest, e.g. under `nix develop`)
#   2. Hash-pinned archive/binary entries below (`anneal toolchain add ...` / `pin ...`)
#   3. Explicit local-only opt-in: `--host-toolchains` or `provider = \"host\"`
#
# Example: pin an archive with `anneal toolchain pin mytool https://... --tool mytool=bin/mytool`
",
    );

    let has_pnpm_workspace = adoption_report
        .adopted_targets
        .iter()
        .any(|t| t.rule == "pnpm_workspace");
    if !hints.is_empty() {
        out.push_str("#\n# Detected toolchain pins (run `anneal init --pin-toolchains` or add individually):\n");
        for hint in hints {
            if has_pnpm_workspace && hint.preset == "pnpm" {
                out.push_str(&format!(
                    "#   pnpm@{} (from {}) — pnpm_workspace resolves pnpm from the `node` toolchain (`ANNEAL_TOOLCHAIN_MANIFEST` or `[toolchains.node]`)\n",
                    hint.version, hint.source
                ));
            } else {
                out.push_str(&format!(
                    "#   anneal toolchain add {} {}  # from {}\n",
                    hint.preset, hint.version, hint.source
                ));
            }
        }
    }

    if !adoption_report.service_needs.is_empty() {
        let names: Vec<&str> = adoption_report
            .service_needs
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        out.push_str(&format!(
            "#\n# Runtime services detected ({}): see docs/services.md (or `nix develop .#services`).\n",
            names.join(", ")
        ));
    }

    // Surface inferred consumer targets as commented `[[materialize]]` templates.
    let materialize_targets: BTreeSet<&str> = adoption_report
        .inferred_edges
        .iter()
        .filter(|e| e.kind == "generated_import" || e.kind == "openapi_pipeline")
        .filter(|e| e.to.starts_with("//"))
        .map(|e| e.to.as_str())
        .collect();
    out.push_str(
        "\n# Route generated inputs with deps or data. Keep generated copies out of Git.\n\
         # Optional for native tools: ignore the destination paths and run `anneal setup`.\n",
    );
    if materialize_targets.is_empty() {
        out.push_str("# [[materialize]]\n# target = \"//pkg:consumer\"\n");
    } else {
        for target in materialize_targets {
            out.push_str(&format!("# [[materialize]]\n# target = {target:?}\n"));
        }
    }

    if let Some(first) = adoption_report.adopted_targets.first() {
        out.push_str(
            "\n# Optional CI verification policy gates (uncomment after confirming green runs):\n",
        );
        out.push_str(&format!(
            "# [[verify.required]]\n# target = {:?}\n# kind = \"test\"\n",
            first.label
        ));
    }

    out.push_str(
        "\n[toolchains]\n\
         # Uncomment for quick local-only experimentation without Nix or pinned archives:\n\
         # provider = \"host\"\n",
    );
    out
}
