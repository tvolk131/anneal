//! Cheap host checks. An optional label also exercises real analysis and tool resolution.
use crate::config::{open_workspace_store, ExecOptions};
use anneal_core::Configuration;
use serde::Serialize;
use serde_json::json;
use std::path::Path;

#[derive(Debug, Clone, Serialize)]
struct ReadinessBlocker {
    code: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    summary: String,
    next_step: String,
}

fn push_unique_step(steps: &mut Vec<String>, step: String) {
    if !steps.contains(&step) {
        steps.push(step);
    }
}

pub fn run(
    target: Option<&str>,
    root: &Path,
    config: &Configuration,
    opts: &ExecOptions,
) -> Result<i32, String> {
    if !root.is_dir() {
        return Err(format!("missing workspace directory {}", root.display()));
    }
    let store = open_workspace_store(root, opts.store_dir.as_deref())?;
    let mut issues = Vec::new();
    let mut warnings = Vec::new();
    let mut next_steps = Vec::new();
    let mut blockers = Vec::new();
    let sandbox = match anneal_exec::probe_sandbox() {
        Ok(grade) => {
            if opts.require_enforced && grade != anneal_exec::EnforcementGrade::Enforced {
                issues.push("This host cannot satisfy --require-enforced. Use a Linux runner with Bubblewrap.".to_string());
                blockers.push(ReadinessBlocker {
                    code: "sandbox_not_enforced",
                    target: None,
                    summary: "Host sandbox cannot satisfy --require-enforced.".into(),
                    next_step: "Run on a Linux host with Bubblewrap or omit `--require-enforced`."
                        .into(),
                });
            }
            grade.to_string()
        }
        Err(err) => {
            blockers.push(ReadinessBlocker {
                code: "sandbox_unavailable",
                target: None,
                summary: err.clone(),
                next_step: "Install or enable the host sandbox backend before verifying.".into(),
            });
            issues.push(err);
            "unavailable".into()
        }
    };
    let warm = store.local_root().join("warm");
    let filesystem = match cow_core::probe_cow_support(store.store_root(), &warm) {
        Ok(cow_core::CloneKind::Cloned) => "copy-on-write",
        Ok(cow_core::CloneKind::Copied) => "copy fallback",
        Err(e) => {
            issues.push(format!("Store to warm-tree transfer failed: {e}"));
            "unavailable"
        }
    };
    let wrapper = anneal_exec::resolve_wrapper_binary();
    let targets = match target {
        Some(label) => {
            let mut quiet = opts.clone();
            quiet.json = true;
            quiet.auto_maintenance = false;
            match crate::pipeline::analyze_target(label, config, root, &quiet) {
                Ok(p) => {
                    if opts.machine_jobs.is_some()
                        && wrapper.is_none()
                        && p.actions.iter().any(anneal_exec::uses_rustc_wrapper)
                    {
                        issues.push("Install anneal-rustc-wrapper beside anneal to use --machine-jobs with Cargo.".into());
                    }
                    if opts.require_enforced
                        && p.actions
                            .iter()
                            .any(|a| a.toolchains().values().any(|t| t.is_host_probed()))
                    {
                        issues.push("Host toolchains cannot satisfy --require-enforced. Pin your toolchains.".into());
                    }
                    for target in p.graph.order() {
                        let Some(install) = p
                            .graph
                            .target_actions(target)
                            .unwrap_or_default()
                            .iter()
                            .find(|a| a.name().starts_with("pnpm_workspace install "))
                        else {
                            continue;
                        };
                        if let Some((wanted, actual, warning)) =
                            install.toolchains().get("node").and_then(|tc| {
                                pnpm_mismatch_detail(&root.join(target.package()), tc.bin_dirs())
                            })
                        {
                            warnings.push(format!("{target} {warning}"));
                            let align_step = format!(
                                "Align the `node` toolchain (`ANNEAL_TOOLCHAIN_MANIFEST` / `flake.nix` or `[toolchains.node]`) with pnpm@{wanted} (currently pnpm@{actual}) or update `packageManager` before running `anneal verify {label}`"
                            );
                            push_unique_step(&mut next_steps, align_step.clone());
                            blockers.push(ReadinessBlocker {
                                code: "pnpm_version_mismatch",
                                target: Some(target.to_string()),
                                summary: format!(
                                    "package.json requests pnpm@{wanted} but the resolved toolchain supplies pnpm@{actual}"
                                ),
                                next_step: align_step,
                            });
                        }
                    }
                    if issues.is_empty() {
                        push_unique_step(
                            &mut next_steps,
                            format!("Run managed verification: `anneal verify {label}`"),
                        );
                    }
                    Some(1)
                }
                Err(e) => {
                    append_target_error_hints(root, label, &e, &mut next_steps);
                    blockers.push(ReadinessBlocker {
                        code: "target_analysis_failed",
                        target: Some(label.to_owned()),
                        summary: e.clone(),
                        next_step: next_steps.first().cloned().unwrap_or_else(|| {
                            format!("Fix target analysis error and re-run `anneal doctor {label}`")
                        }),
                    });
                    issues.push(e);
                    None
                }
            }
        }
        None => match anneal_loader::load_workspace(root, &anneal_rules::builtin_rules()) {
            Ok(graph) if !graph.is_empty() => {
                inspect_workspace_readiness(
                    root,
                    &graph,
                    opts,
                    &mut warnings,
                    &mut next_steps,
                    &mut blockers,
                );
                Some(graph.len())
            }
            Ok(_) => {
                issues.push("No targets found. Review detection with `anneal init --dry-run` or use `anneal rules` to define targets in BUILD or BUILD.anneal.".into());
                inspect_unconfigured_workspace(root, &mut warnings, &mut next_steps, &mut blockers);
                Some(0)
            }
            Err(e) => {
                blockers.push(ReadinessBlocker {
                    code: "workspace_load_failed",
                    target: None,
                    summary: e.to_string(),
                    next_step: "Fix the BUILD / BUILD.anneal load error and re-run `anneal doctor`."
                        .into(),
                });
                issues.push(e.to_string());
                None
            }
        },
    };
    let toolchain = toolchain_diagnostics(
        root,
        opts,
        &mut issues,
        &mut warnings,
        &mut next_steps,
        &mut blockers,
    );
    let ok = issues.is_empty();
    let verify_ready = ok && targets.is_some_and(|n| n > 0) && blockers.is_empty();
    if opts.json {
        println!(
            "{}",
            json!({"version":1,"ok":ok,"verify_ready":verify_ready,"targets":targets,"execution_policy":opts.execution_policy.name(),"sandbox":sandbox,"store":store.store_root(),
            "filesystem":filesystem,"rustc_wrapper":wrapper,"machine_jobs":opts.machine_jobs,"issues":issues,"warnings":warnings,"blockers":blockers,"next_steps":next_steps,
            "toolchain_ready":toolchain.as_ref().map(|t| t.ready),
            "toolchain_diagnostics":toolchain.as_ref().map(|t| &t.diagnostics)})
        );
    } else {
        println!("execution policy  {}", opts.execution_policy.name());
        println!(
            "sandbox  {sandbox}\nstore    {} ({filesystem})",
            store.store_root().display()
        );
        println!(
            "wrapper  {}",
            wrapper.map_or_else(
                || "missing, Rust compiler reuse disabled".to_owned(),
                |p| p.display().to_string()
            )
        );
        if let Some(limit) = opts.machine_jobs {
            println!("shared budget  {limit} actions and {limit} rustc jobs");
        }
        if let Some(n) = targets {
            println!("targets  {n}");
            if verify_ready {
                println!("readiness  ready");
            } else {
                println!(
                    "readiness  blocked ({} prerequisite/blocker(s))",
                    blockers.len().max(issues.len())
                );
            }
        }
        for warning in warnings {
            eprintln!("warning: {warning}");
        }
        for issue in issues {
            eprintln!("error: {issue}");
        }
        for step in next_steps {
            println!("next: {step}");
        }
    }
    Ok(i32::from(!ok))
}

/// Fold read-only `anneal toolchain doctor` diagnostics into doctor output.
/// A set-but-unusable manifest or unparsable anneal.toml fails every verify,
/// so those are issues; per-toolchain gaps stay warnings with concrete steps.
fn toolchain_diagnostics(
    root: &Path,
    opts: &ExecOptions,
    issues: &mut Vec<String>,
    warnings: &mut Vec<String>,
    next_steps: &mut Vec<String>,
    blockers: &mut Vec<ReadinessBlocker>,
) -> Option<crate::toolchain_cmd::diagnose::DoctorReport> {
    use crate::toolchain_cmd::diagnose::{Severity, StepEffect};
    let report = crate::toolchain_cmd::doctor_report(root).ok()?;
    let mut any = false;
    for d in &report.diagnostics {
        if opts.host_toolchains && d.code == "toolchain_missing" {
            continue;
        }
        let line = format!("[{}] {}", d.code, d.message);
        let blocking = d.code.starts_with("manifest_") || d.code.starts_with("anneal_toml_");
        let is_dup_pnpm = d.code == "pnpm_version_mismatch"
            && blockers.iter().any(|b| b.code == "pnpm_version_mismatch");
        match d.severity {
            Severity::Error if blocking => {
                if !issues.iter().any(|i| i.contains(&d.message)) {
                    issues.push(line);
                }
            }
            Severity::Error | Severity::Warning => {
                if !is_dup_pnpm && !warnings.iter().any(|w| w.contains(&d.message)) {
                    warnings.push(line);
                }
            }
            Severity::Info => continue,
        }
        let first_safe_step = d
            .steps
            .iter()
            .find(|s| s.effect != StepEffect::LocalOnlyHostTrust)
            .map(|s| format!("{}: `{}`", s.why, s.run))
            .unwrap_or_else(|| "Run `anneal toolchain doctor` for ordered setup steps.".into());
        let is_blocker = d.severity == Severity::Error || d.code == "pnpm_version_mismatch";
        if is_blocker && !is_dup_pnpm {
            blockers.push(ReadinessBlocker {
                code: d.code,
                target: d.toolchain.clone(),
                summary: d.message.clone(),
                next_step: first_safe_step,
            });
        }
        if !is_dup_pnpm {
            any = true;
        }
    }
    if any {
        let has_ws_pnpm_step = next_steps
            .iter()
            .any(|s| s.contains("Align the `node` toolchain") && s.contains("pnpm@"));
        let first: Vec<String> = report
            .plan
            .iter()
            .filter(|s| {
                s.effect != StepEffect::LocalOnlyHostTrust
                    && s.effect != StepEffect::Verify
                    && !(has_ws_pnpm_step && s.run.starts_with("align pnpm:"))
            })
            .take(3)
            .map(|s| format!("{}: `{}`", s.why, s.run))
            .filter(|s| !next_steps.contains(s))
            .collect();
        next_steps.splice(0..0, first);
        push_unique_step(
            next_steps,
            "Full toolchain diagnosis with ordered safe steps: `anneal toolchain doctor`".into(),
        );
    }
    Some(report)
}

/// Inspect an unconfigured workspace (0 targets) read-only and emit concrete
/// onboarding next steps without writing files or executing scripts.
fn inspect_unconfigured_workspace(
    root: &Path,
    warnings: &mut Vec<String>,
    next_steps: &mut Vec<String>,
    blockers: &mut Vec<ReadinessBlocker>,
) {
    let detected = crate::workspace::scan::projects(root);
    let starters: Vec<String> = detected.iter().filter_map(|p| p.starter.clone()).collect();
    if !starters.is_empty() {
        let preview = if starters.len() <= 4 {
            starters.join(", ")
        } else {
            format!(
                "{} (+{} more)",
                starters[..4].join(", "),
                starters.len() - 4
            )
        };
        push_unique_step(
            next_steps,
            format!(
                "Preview {} detected starter target(s) ({preview}): `anneal init --dry-run`",
                starters.len()
            ),
        );
        push_unique_step(
            next_steps,
            "Scaffold starter BUILD and anneal.toml: `anneal init`".into(),
        );
        blockers.push(ReadinessBlocker {
            code: "unconfigured_workspace",
            target: None,
            summary: format!(
                "No BUILD targets declared yet ({} starter target(s) detected).",
                starters.len()
            ),
            next_step:
                "Run `anneal init --dry-run` then `anneal init` to scaffold starter BUILD files."
                    .into(),
        });
        // Surface known prerequisites on detected starters even before `anneal init`.
        for proj in &detected {
            let Some(label) = &proj.starter else {
                continue;
            };
            let pkg_dir = if proj.dir.as_os_str().is_empty() {
                root.to_path_buf()
            } else {
                root.join(&proj.dir)
            };
            let loc = if proj.dir.as_os_str().is_empty() {
                ".".to_owned()
            } else {
                proj.dir.to_string_lossy().replace('\\', "/")
            };
            if proj.manifest == "Cargo.toml"
                && !pkg_dir
                    .join("Cargo.lock")
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file())
                && !pkg_dir.join("vendor").is_dir()
            {
                let ignored = crate::workspace::gitignore_ignores_cargo_lock(root, &proj.dir);
                let mut msg = format!(
                    "{label}: missing Cargo.lock (and vendor/); run `cargo generate-lockfile` in `{loc}` before verification"
                );
                if ignored {
                    msg.push_str(
                        " (and unignore `Cargo.lock` in `.gitignore` so it stays tracked)",
                    );
                }
                warnings.push(msg.clone());
                let step = if ignored {
                    format!("Run `cargo generate-lockfile` in `{loc}` and unignore `Cargo.lock` in `.gitignore`")
                } else {
                    format!("Run `cargo generate-lockfile` in `{loc}`")
                };
                push_unique_step(next_steps, step.clone());
                blockers.push(ReadinessBlocker {
                    code: "cargo_missing_lockfile",
                    target: Some(label.clone()),
                    summary: msg,
                    next_step: step,
                });
            } else if proj.manifest == "package.json" {
                if let Some((wanted, actual)) = crate::workspace::active_pnpm_pin_mismatch(&pkg_dir)
                {
                    let msg = format!(
                        "{label}: package.json requests pnpm@{wanted} but the active toolchain supplies pnpm@{actual}"
                    );
                    warnings.push(msg.clone());
                    let step = format!(
                        "Align the `node` toolchain (`ANNEAL_TOOLCHAIN_MANIFEST` / `flake.nix` or `[toolchains.node]`) with pnpm@{wanted} (or update `packageManager`)"
                    );
                    push_unique_step(next_steps, step.clone());
                    blockers.push(ReadinessBlocker {
                        code: "pnpm_version_mismatch",
                        target: Some(label.clone()),
                        summary: msg,
                        next_step: step,
                    });
                }
            }
        }
    } else if !detected.is_empty() {
        for proj in detected.iter().take(3) {
            let loc = if proj.dir.as_os_str().is_empty() {
                ".".to_owned()
            } else {
                proj.dir.to_string_lossy().replace('\\', "/")
            };
            if let Some(note) = proj.notes.first() {
                warnings.push(note.clone());
                let lower = note.to_ascii_lowercase();
                let (code, step) = if lower.contains("without a lockfile") {
                    let gi = if lower.contains(".gitignore") {
                        " and unignore the chosen lockfile in `.gitignore`"
                    } else {
                        ""
                    };
                    (
                        "unconfigured_missing_lockfile",
                        format!(
                            "Generate a lockfile in `{loc}` (`pnpm install` or `npm install --package-lock-only`{gi}), then re-run `anneal init`"
                        ),
                    )
                } else if lower.contains("without uv.lock") || lower.contains("instead of uv.lock")
                {
                    let gi = if lower.contains(".gitignore") {
                        " and unignore `uv.lock` in `.gitignore`"
                    } else {
                        ""
                    };
                    (
                        "unconfigured_missing_lockfile",
                        format!("Generate `uv.lock` in `{loc}` (`uv lock`{gi}), then re-run `anneal init`"),
                    )
                } else if lower.contains("without pnpm-lock.yaml") {
                    (
                        "unconfigured_missing_lockfile",
                        format!("Generate `pnpm-lock.yaml` in `{loc}` (`pnpm install`), then re-run `anneal init`"),
                    )
                } else if lower.contains("no sha-256 pinned binary wheels")
                    || lower.contains("missing local wheel")
                    || lower.contains("unsupported")
                {
                    (
                        "unconfigured_python_unsupported_lock",
                        format!("Lock dependencies in `{loc}/uv.lock` as pinned binary/local wheels (`--no-build`), or keep native pytest via `anneal plan`"),
                    )
                } else if lower.contains("watch mode") || lower.contains("watch-mode") {
                    (
                        "unconfigured_watch_mode_script",
                        format!("Add a one-shot test script (e.g. `\"test:run\": \"vitest run\"`) in `{loc}/package.json` or declare one explicitly in `BUILD`"),
                    )
                } else {
                    (
                        "unconfigured_workspace",
                        "Inspect detected manifests and readiness gaps: `anneal init --dry-run`"
                            .into(),
                    )
                };
                push_unique_step(next_steps, step.clone());
                blockers.push(ReadinessBlocker {
                    code,
                    target: Some(format!("{loc}/{}", proj.manifest)),
                    summary: note.clone(),
                    next_step: step,
                });
            }
        }
        push_unique_step(
            next_steps,
            "Inspect detected manifests and readiness gaps: `anneal init --dry-run`".into(),
        );
        push_unique_step(
            next_steps,
            "Get read-only native test suggestions before adding BUILD files: `anneal plan`".into(),
        );
    } else {
        blockers.push(ReadinessBlocker {
            code: "unconfigured_workspace",
            target: None,
            summary: "No BUILD targets or supported starter manifests were found.".into(),
            next_step: "Use `anneal rules` to define targets in BUILD or BUILD.anneal.".into(),
        });
    }
}

/// Cheap, read-only readiness checks across a loaded workspace graph.
/// Never executes project scripts or modifies files; surfaces actionable
/// warnings, structured blockers, and concrete prerequisite commands before verify.
fn inspect_workspace_readiness(
    root: &Path,
    graph: &anneal_loader::TargetGraph,
    opts: &ExecOptions,
    warnings: &mut Vec<String>,
    next_steps: &mut Vec<String>,
    blockers: &mut Vec<ReadinessBlocker>,
) {
    let manifest_node_bins = crate::workspace::toolchain_manifest_node_bins();
    let mut needs_toolchain = false;
    let mut labels = Vec::new();
    let mut pnpm_targets_to_check = Vec::new();
    let mut prereq_steps = Vec::new();

    for decl in graph.targets() {
        let label = decl.label.base().to_string();
        labels.push(label.clone());
        let is_external = decl.attrs.label("src").is_ok();
        let pkg = decl.label.package();
        let pkg_rel = Path::new(pkg);
        let pkg_dir = if pkg.is_empty() {
            root.to_path_buf()
        } else {
            root.join(pkg_rel)
        };
        let loc = if pkg.is_empty() { "." } else { pkg };

        match decl.kind.as_str() {
            "cargo_workspace" => {
                needs_toolchain = true;
                if !is_external {
                    let has_lock = pkg_dir
                        .join("Cargo.lock")
                        .symlink_metadata()
                        .is_ok_and(|m| m.is_file());
                    let has_vendor = pkg_dir.join("vendor").is_dir();
                    if !has_lock && !has_vendor {
                        let ignored = crate::workspace::gitignore_ignores_cargo_lock(root, pkg_rel);
                        let mut msg = format!(
                            "{label}: missing Cargo.lock (and vendor/); run `cargo generate-lockfile` in `{loc}` before `anneal verify {label}`"
                        );
                        if ignored {
                            msg.push_str(
                                " (and unignore `Cargo.lock` in `.gitignore` so it stays tracked)",
                            );
                        }
                        warnings.push(msg.clone());
                        let step = if ignored {
                            format!("Generate `Cargo.lock` in `{loc}` (`cargo generate-lockfile`) and unignore `Cargo.lock` in `.gitignore` before `anneal verify {label}`")
                        } else {
                            format!("Generate `Cargo.lock` in `{loc}` (`cargo generate-lockfile`) before `anneal verify {label}`")
                        };
                        push_unique_step(&mut prereq_steps, step.clone());
                        blockers.push(ReadinessBlocker {
                            code: "cargo_missing_lockfile",
                            target: Some(label.clone()),
                            summary: msg,
                            next_step: step,
                        });
                    }
                }
            }
            "python_workspace" => {
                needs_toolchain = true;
                if !is_external && decl.attrs.label("venv").is_err() {
                    let has_lock = pkg_dir
                        .join("uv.lock")
                        .symlink_metadata()
                        .is_ok_and(|m| m.is_file());
                    if !has_lock {
                        let ignored =
                            crate::workspace::gitignore_ignores_file(root, pkg_rel, "uv.lock");
                        let mut msg = format!(
                            "{label}: missing uv.lock; run `uv lock` in `{loc}` before `anneal verify {label}`"
                        );
                        if ignored {
                            msg.push_str(
                                " (and unignore `uv.lock` in `.gitignore` so it stays tracked)",
                            );
                        }
                        warnings.push(msg.clone());
                        let step = if ignored {
                            format!("Generate `uv.lock` in `{loc}` (`uv lock`) and unignore `uv.lock` in `.gitignore` before `anneal verify {label}`")
                        } else {
                            format!("Generate `uv.lock` in `{loc}` (`uv lock`) before `anneal verify {label}`")
                        };
                        push_unique_step(&mut prereq_steps, step.clone());
                        blockers.push(ReadinessBlocker {
                            code: "python_missing_uv_lock",
                            target: Some(label.clone()),
                            summary: msg,
                            next_step: step,
                        });
                    }
                }
            }
            "pnpm_workspace" => {
                needs_toolchain = true;
                if !is_external {
                    if !pkg_dir
                        .join("pnpm-lock.yaml")
                        .symlink_metadata()
                        .is_ok_and(|m| m.is_file())
                    {
                        let ignored = crate::workspace::gitignore_ignores_file(
                            root,
                            pkg_rel,
                            "pnpm-lock.yaml",
                        );
                        let mut msg = format!(
                            "{label}: missing pnpm-lock.yaml; run `pnpm install` in `{loc}` before `anneal verify {label}`"
                        );
                        if ignored {
                            msg.push_str(" (and unignore `pnpm-lock.yaml` in `.gitignore` so it stays tracked)");
                        }
                        warnings.push(msg.clone());
                        let step = if ignored {
                            format!("Generate `pnpm-lock.yaml` in `{loc}` (`pnpm install`) and unignore `pnpm-lock.yaml` in `.gitignore` before `anneal verify {label}`")
                        } else {
                            format!("Generate `pnpm-lock.yaml` in `{loc}` (`pnpm install`) before `anneal verify {label}`")
                        };
                        push_unique_step(&mut prereq_steps, step.clone());
                        blockers.push(ReadinessBlocker {
                            code: "pnpm_missing_lockfile",
                            target: Some(label.clone()),
                            summary: msg,
                            next_step: step,
                        });
                    } else if let Some(bins) = manifest_node_bins.as_deref() {
                        if let Some((wanted, actual, warning)) =
                            pnpm_mismatch_detail(&pkg_dir, bins)
                        {
                            warnings.push(format!("{label} {warning}"));
                            let step = format!(
                                "Align the `node` toolchain (`ANNEAL_TOOLCHAIN_MANIFEST` / `flake.nix` or `[toolchains.node]`) with pnpm@{wanted} (currently pnpm@{actual}) or update `packageManager` before `anneal verify {label}`"
                            );
                            push_unique_step(&mut prereq_steps, step.clone());
                            blockers.push(ReadinessBlocker {
                                code: "pnpm_version_mismatch",
                                target: Some(label.clone()),
                                summary: format!(
                                    "{label} package.json requests pnpm@{wanted} but the resolved toolchain supplies pnpm@{actual}"
                                ),
                                next_step: step,
                            });
                        }
                    } else if package_pins_pnpm(&pkg_dir) {
                        pnpm_targets_to_check.push(label.clone());
                    }
                }
            }
            "npm_workspace" => {
                needs_toolchain = true;
                if !is_external
                    && decl.attrs.label("node_modules").is_err()
                    && !pkg_dir
                        .join("package-lock.json")
                        .symlink_metadata()
                        .is_ok_and(|m| m.is_file())
                {
                    let ignored = crate::workspace::gitignore_ignores_file(
                        root,
                        pkg_rel,
                        "package-lock.json",
                    );
                    let mut msg = format!(
                        "{label}: missing package-lock.json; run `npm install --package-lock-only` in `{loc}` before `anneal verify {label}`"
                    );
                    if ignored {
                        msg.push_str(
                            " (and unignore `package-lock.json` in `.gitignore` so it stays tracked)",
                        );
                    }
                    warnings.push(msg.clone());
                    let step = if ignored {
                        format!("Generate `package-lock.json` in `{loc}` (`npm install --package-lock-only`) and unignore `package-lock.json` in `.gitignore` before `anneal verify {label}`")
                    } else {
                        format!("Generate `package-lock.json` in `{loc}` (`npm install --package-lock-only`) before `anneal verify {label}`")
                    };
                    push_unique_step(&mut prereq_steps, step.clone());
                    blockers.push(ReadinessBlocker {
                        code: "npm_missing_lockfile",
                        target: Some(label.clone()),
                        summary: msg,
                        next_step: step,
                    });
                }
            }
            "nickel_eval" | "genrule" | "command_test" | "browser_test" => {
                needs_toolchain = true;
            }
            _ => {}
        }
    }

    if needs_toolchain
        && std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none()
        && !opts.host_toolchains
        && !anneal_toml_configures_toolchains(root)
    {
        warnings.push(
            "No toolchain manifest or pinned [toolchains] detected in anneal.toml. Run inside `nix develop`, pin toolchains with `anneal toolchain add <preset> <version>`, or pass `--host-toolchains` explicitly for local-only runs."
                .into(),
        );
    }

    for step in prereq_steps {
        push_unique_step(next_steps, step);
    }

    for label in pnpm_targets_to_check {
        push_unique_step(
            next_steps,
            format!(
                "Check pinned pnpm version against resolved toolchain: `anneal doctor {label}`"
            ),
        );
    }

    if labels.len() == 1 {
        let only = &labels[0];
        push_unique_step(
            next_steps,
            format!("Check target analysis and toolchains: `anneal doctor {only}`"),
        );
        push_unique_step(
            next_steps,
            format!("Run first managed verification: `anneal verify {only}`"),
        );
    } else if !labels.is_empty() {
        push_unique_step(
            next_steps,
            format!(
                "Check one target's toolchains directly: `anneal doctor {}`",
                labels[0]
            ),
        );
        push_unique_step(
            next_steps,
            "Run full managed verification: `anneal verify --full`".into(),
        );
    }
}

fn append_target_error_hints(root: &Path, label: &str, err: &str, next_steps: &mut Vec<String>) {
    let lower = err.to_ascii_lowercase();
    let pkg_rel = label
        .strip_prefix("//")
        .and_then(|rest| rest.split(':').next())
        .map(Path::new)
        .unwrap_or(Path::new(""));
    if lower.contains("cargo.lock") {
        let gi = if crate::workspace::gitignore_ignores_cargo_lock(root, pkg_rel) {
            " and unignore `Cargo.lock` in `.gitignore`"
        } else {
            ""
        };
        push_unique_step(
            next_steps,
            format!("Generate a lockfile (`cargo generate-lockfile`{gi}), then re-run `anneal doctor {label}`"),
        );
    } else if lower.contains("uv.lock") {
        let gi = if crate::workspace::gitignore_ignores_file(root, pkg_rel, "uv.lock") {
            " and unignore `uv.lock` in `.gitignore`"
        } else {
            ""
        };
        push_unique_step(
            next_steps,
            format!("Generate a uv lockfile (`uv lock`{gi}), then re-run `anneal doctor {label}`"),
        );
    } else if lower.contains("pnpm-lock.yaml") {
        let gi = if crate::workspace::gitignore_ignores_file(root, pkg_rel, "pnpm-lock.yaml") {
            " and unignore `pnpm-lock.yaml` in `.gitignore`"
        } else {
            ""
        };
        push_unique_step(
            next_steps,
            format!("Generate a pnpm lockfile (`pnpm install`{gi}), then re-run `anneal doctor {label}`"),
        );
    } else if lower.contains("package-lock.json") {
        let gi = if crate::workspace::gitignore_ignores_file(root, pkg_rel, "package-lock.json") {
            " and unignore `package-lock.json` in `.gitignore`"
        } else {
            ""
        };
        push_unique_step(
            next_steps,
            format!("Generate an npm lockfile (`npm install --package-lock-only`{gi}), then re-run `anneal doctor {label}`"),
        );
    } else if lower.contains("no compatible wheel") || lower.contains("--no-build") {
        push_unique_step(
            next_steps,
            "Lock compatible binary wheels for your Python/platform (or vendor local `.whl` files) in `uv.lock`, or use `anneal plan` for native pytest commands.".into(),
        );
    } else if lower.contains("git source") {
        push_unique_step(
            next_steps,
            "Replace Git dependencies in `uv.lock` with pinned registry wheels or local `.whl` files, or use `anneal plan` for native pytest commands.".into(),
        );
    } else if lower.contains("toolchain") || lower.contains("provider") {
        push_unique_step(
            next_steps,
            "Inspect missing/broken toolchains with `anneal toolchain doctor` (provision via `nix develop`, `anneal toolchain add <preset> <version>`, or explicit local `--host-toolchains`).".into(),
        );
    }
}

fn package_pins_pnpm(dir: &Path) -> bool {
    let path = dir.join("package.json");
    let Ok(meta) = path.symlink_metadata() else {
        return false;
    };
    if !meta.is_file() || meta.len() > 1024 * 1024 {
        return false;
    }
    std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|v| {
            v.get("packageManager")
                .and_then(serde_json::Value::as_str)
                .map(|pm| pm.starts_with("pnpm@"))
        })
        .unwrap_or(false)
}

fn anneal_toml_configures_toolchains(root: &Path) -> bool {
    let path = root.join("anneal.toml");
    path.symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= 1024 * 1024)
        && std::fs::read_to_string(path)
            .is_ok_and(|text| crate::workspace::toml_configures_toolchains(&text))
}

fn pnpm_mismatch_detail(
    package: &Path,
    bins: &[std::path::PathBuf],
) -> Option<(String, String, String)> {
    let (wanted, actual) = crate::workspace::pnpm_pin_mismatch(package, bins)?;
    let msg = format!(
        "package.json requests pnpm@{wanted} but the resolved toolchain supplies pnpm@{actual}. Automatic version switching can fail offline. Select a Node toolchain with pnpm@{wanted} before building."
    );
    Some((wanted, actual, msg))
}

#[cfg(test)]
fn pnpm_warning(package: &Path, bins: &[std::path::PathBuf]) -> Option<String> {
    pnpm_mismatch_detail(package, bins).map(|(_, _, msg)| msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn pnpm_advice_requires_an_exact_pin_and_identifiable_toolchain() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let bin = root.join("installed/bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("pnpm"), "never run me").unwrap();
        let project = root.join("package.json");
        let installed = root.join("installed/package.json");
        let warning = || pnpm_warning(root, std::slice::from_ref(&bin));
        fs::write(&project, r#"{"packageManager":"pnpm@9.12.3+sha512.abc"}"#).unwrap();
        assert!(warning().is_none());
        fs::write(&installed, r#"{"name":"corepack","version":"1.0.0"}"#).unwrap();
        assert!(warning().is_none());
        fs::write(&installed, r#"{"name":"pnpm","version":"9.12.3"}"#).unwrap();
        assert!(warning().is_none());
        fs::write(&installed, r#"{"name":"pnpm","version":"11.1.2"}"#).unwrap();
        let message = warning().unwrap();
        assert!(message.contains("pnpm@9.12.3") && message.contains("pnpm@11.1.2"));
        fs::write(&project, r#"{"packageManager":"pnpm@^9"}"#).unwrap();
        assert!(warning().is_none());
    }
}
