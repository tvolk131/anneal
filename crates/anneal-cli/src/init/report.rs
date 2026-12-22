//! Incremental adoption report and static CI / tool / service / dependency
//! inference for `anneal init`.
//!
//! Strictly read-only, bounded, and symlink-safe:
//! - Never executes project scripts or host tools.
//! - Never reads secret files (`.env`, `.env.local`); only inspects key names
//!   from `.env.example` / `.env.sample` / `.env.template`.
//! - Clearly separates observed facts (`"fact"`) from heuristics (`"heuristic"`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::Serialize;

use super::adoption::AdoptionDiscovery;
use crate::workspace::scan::{
    display_rel, CrossPackageDep, DetectedToolchain, Scan, ToolchainConflict, UnmodeledManifest,
};

const MAX_TEXT_READ_BYTES: usize = 128 * 1024;
const MAX_LOCK_READ_BYTES: usize = 512 * 1024;
const MAX_WORKFLOW_FILES: usize = 32;
const MAX_COMPOSE_FILES: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AdoptedTarget {
    pub label: String,
    pub rule: String,
    pub dir: String,
    pub build_file: String,
    pub status: &'static str,
    pub verify_cmd: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkippedProject {
    pub dir: String,
    pub manifest: String,
    pub ecosystem: String,
    pub reason: String,
    pub next_step: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InferredEdge {
    pub kind: &'static str,
    pub basis: &'static str,
    pub from: String,
    pub to: String,
    pub artifact: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route_attr: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route_destination: Option<String>,
    pub blocks_auto_wiring: bool,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CiCheckGap {
    pub source_file: String,
    pub line: usize,
    pub dir: String,
    pub command: String,
    pub category: &'static str,
    pub covered_by_init: bool,
    pub suggestion: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolNeed {
    pub kind: &'static str,
    pub name: String,
    pub source: String,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServiceNeed {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<&'static str>,
    pub source: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub env_vars: Vec<String>,
    pub summary: String,
    pub snippet: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AdoptionGap {
    pub category: &'static str,
    pub severity: &'static str,
    pub subject: String,
    pub summary: String,
    pub action: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AdoptionReport {
    pub scan_depth: usize,
    pub scanned_dirs: usize,
    pub scan_truncated: bool,
    pub dir_scan_truncated: bool,
    pub import_scan_truncated: bool,
    /// True only when at least one starter target is adopted, a trusted
    /// toolchain provider is configured, and no high-severity prerequisite
    /// (`cargo_lock`, `pnpm_version`) blocks verification.
    pub verify_ready: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub blocking_prereqs: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub adopted_targets: Vec<AdoptedTarget>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped_projects: Vec<SkippedProject>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub inferred_edges: Vec<InferredEdge>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ci_checks: Vec<CiCheckGap>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tool_needs: Vec<ToolNeed>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub service_needs: Vec<ServiceNeed>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub remaining_gaps: Vec<AdoptionGap>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub next_steps: Vec<String>,
}

/// Synthesize a complete, read-only incremental adoption report from the
/// workspace scan, toolchain hints, and static cross-language discovery.
pub(super) fn build_adoption_report(
    root: &Path,
    scan: &Scan,
    hints: &[DetectedToolchain],
    hint_conflicts: &[ToolchainConflict],
    discovery: &AdoptionDiscovery,
) -> AdoptionReport {
    let mut preserved = BTreeMap::new();
    let mut adopted_targets = collect_adopted_targets(root, scan, &mut preserved);
    adopted_targets.sort_by(|a, b| a.label.cmp(&b.label));

    let mut skipped_projects = collect_skipped_projects(scan);
    for (dir, file) in &preserved {
        skipped_projects.push(SkippedProject {
            dir: dir.clone(),
            manifest: file.clone(),
            ecosystem: "anneal".to_owned(),
            reason: "Existing declarations differ from the starter. Anneal will preserve them."
                .into(),
            next_step: "Review the current targets with `anneal describe` and `anneal audit`."
                .into(),
        });
    }
    let inferred_edges = collect_inferred_edges(root, scan, discovery);
    let mut ci_checks = Vec::new();
    let mut ci_services = Vec::new();
    let mut ci_only_signals = Vec::new();
    inspect_ci_workflows(
        root,
        scan,
        &mut ci_checks,
        &mut ci_services,
        &mut ci_only_signals,
    );
    inspect_tox_and_task_runners(root, scan, &mut ci_checks);
    for check in &mut ci_checks {
        if preserved.contains_key(&check.dir) {
            check.covered_by_init = false;
            check.suggestion = "Check the existing BUILD declarations with `anneal audit`. The starter will be skipped.".into();
        }
    }
    ci_checks.sort_by(|a, b| {
        a.source_file
            .cmp(&b.source_file)
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.command.cmp(&b.command))
    });
    ci_checks.dedup();

    let tool_needs = collect_tool_needs(root, scan, hints, hint_conflicts, &ci_checks);
    let service_needs = collect_service_needs(root, scan, &ci_services);

    let mut remaining_gaps = synthesize_remaining_gaps(
        scan,
        &skipped_projects,
        &inferred_edges,
        &ci_checks,
        &ci_only_signals,
        &tool_needs,
        &service_needs,
    );
    for target in &adopted_targets {
        let rel = if target.dir == "." {
            Path::new("")
        } else {
            Path::new(&target.dir)
        };
        let dir = root.join(rel);
        if target.rule == "cargo_workspace"
            && !crate::workspace::scan::is_regular_file(&dir.join("Cargo.lock"))
            && !dir.join("vendor").is_dir()
        {
            let ignored = crate::workspace::gitignore_ignores_cargo_lock(root, rel);
            let mut action = format!(
                "Run `cargo generate-lockfile` in `{}` and review the resulting lockfile before verification.",
                target.dir
            );
            if ignored {
                action.push_str(
                    " Also remove the `.gitignore` rule ignoring `Cargo.lock` so the lockfile stays tracked.",
                );
            }
            remaining_gaps.push(AdoptionGap {
                category: "cargo_lock",
                severity: "high",
                subject: target.label.clone(),
                summary: if ignored {
                    "Offline Cargo verification needs a regular Cargo.lock file (currently missing and ignored by .gitignore)."
                        .into()
                } else {
                    "Offline Cargo verification needs a regular Cargo.lock file.".into()
                },
                action,
            });
        } else if target.rule == "pnpm_workspace" {
            if let Some((wanted, actual)) = crate::workspace::active_pnpm_pin_mismatch(&dir) {
                remaining_gaps.push(AdoptionGap {
                    category: "pnpm_version",
                    severity: "high",
                    subject: target.label.clone(),
                    summary: format!(
                        "package.json requests pnpm@{wanted} but the active toolchain manifest supplies pnpm@{actual}; automatic version switching can fail offline."
                    ),
                    action: format!(
                        "Align the provisioned `node` toolchain (`ANNEAL_TOOLCHAIN_MANIFEST` / `flake.nix` or `[toolchains.node]`) with pnpm@{wanted} (or update `packageManager`) before running `anneal verify {}`; standalone `anneal toolchain add pnpm` does not satisfy `pnpm_workspace`.",
                        target.label
                    ),
                });
            }
        }
    }
    let nix_manifest_active = std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_some();
    let toml_has_toolchains = read_safe_text(&root.join("anneal.toml"), MAX_TEXT_READ_BYTES)
        .is_some_and(|text| crate::workspace::toml_configures_toolchains(&text));
    let mut blocking_prereqs = Vec::new();
    for gap in &remaining_gaps {
        if matches!(gap.category, "cargo_lock" | "pnpm_version") {
            blocking_prereqs.push(format!("{}: {}", gap.subject, gap.summary));
        }
    }
    if adopted_targets.is_empty() {
        blocking_prereqs.push("no starter BUILD targets could be scaffolded".to_owned());
    } else if !nix_manifest_active && !toml_has_toolchains {
        blocking_prereqs.push(
            "no trusted toolchain provider configured (`ANNEAL_TOOLCHAIN_MANIFEST` or `[toolchains]` in `anneal.toml`)"
                .to_owned(),
        );
    }
    let verify_ready = !adopted_targets.is_empty() && blocking_prereqs.is_empty();
    let next_steps = build_next_steps(
        root,
        &adopted_targets,
        &skipped_projects,
        hints,
        nix_manifest_active,
        &inferred_edges,
        &service_needs,
        &remaining_gaps,
    );

    AdoptionReport {
        scan_depth: scan.max_depth,
        scanned_dirs: scan.scanned_dirs,
        scan_truncated: scan.scan_truncated || discovery.truncated,
        dir_scan_truncated: scan.scan_truncated,
        import_scan_truncated: discovery.truncated,
        verify_ready,
        blocking_prereqs,
        adopted_targets,
        skipped_projects,
        inferred_edges,
        ci_checks,
        tool_needs,
        service_needs,
        remaining_gaps,
        next_steps,
    }
}

fn collect_adopted_targets(
    root: &Path,
    scan: &Scan,
    preserved: &mut BTreeMap<String, String>,
) -> Vec<AdoptedTarget> {
    let mut out = Vec::new();
    for (build_rel, file) in &scan.planned {
        let content = file.content.as_str();
        let exists = fs::symlink_metadata(root.join(build_rel)).is_ok();
        let status = if exists { "existing" } else { "create" };
        let dir = build_rel
            .parent()
            .map(display_rel)
            .unwrap_or_else(|| ".".to_owned());
        // A skipped proposal cannot establish that its labels exist. Avoid
        // evaluating user BUILD code or sending users to a fictional target.
        if exists
            && read_safe_text(&root.join(build_rel), MAX_TEXT_READ_BYTES).as_deref()
                != Some(content)
        {
            preserved.insert(
                dir,
                build_rel
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
            );
            continue;
        }
        let build_file = display_rel(build_rel);
        for target in &file.targets {
            let label = &target.label;
            let rule = target.rule.to_owned();
            out.push(AdoptedTarget {
                verify_cmd: format!("anneal verify {label}"),
                label: label.clone(),
                rule,
                dir: dir.clone(),
                build_file: build_file.clone(),
                status,
            });
        }
    }
    out
}

fn collect_skipped_projects(scan: &Scan) -> Vec<SkippedProject> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();

    for proj in &scan.projects {
        if proj.eligible {
            continue;
        }
        let dir = display_rel(&proj.dir);
        let key = (dir.clone(), proj.manifest.to_owned());
        if !seen.insert(key) {
            continue;
        }
        let ecosystem = match proj.manifest {
            "Cargo.toml" => "rust",
            "package.json" => "javascript",
            "pyproject.toml" => "python",
            _ => "other",
        };
        let reason = proj.notes.first().cloned().unwrap_or_else(|| {
            format!(
                "{} in `{dir}` could not be scaffolded automatically",
                proj.manifest
            )
        });
        let next_step = suggest_skipped_next_step(proj.manifest, &dir, &reason);
        out.push(SkippedProject {
            dir,
            manifest: proj.manifest.to_owned(),
            ecosystem: ecosystem.to_owned(),
            reason,
            next_step,
        });
    }

    for UnmodeledManifest {
        dir,
        manifest,
        ecosystem,
        reason,
        next_step,
    } in &scan.unmodeled_manifests
    {
        let dir_s = display_rel(dir);
        let key = (dir_s.clone(), (*manifest).to_owned());
        if !seen.insert(key) {
            continue;
        }
        out.push(SkippedProject {
            dir: dir_s,
            manifest: (*manifest).to_owned(),
            ecosystem: (*ecosystem).to_owned(),
            reason: reason.clone(),
            next_step: next_step.clone(),
        });
    }

    out.sort_by(|a, b| a.dir.cmp(&b.dir).then_with(|| a.manifest.cmp(&b.manifest)));
    out
}

fn suggest_skipped_next_step(manifest: &str, dir: &str, reason: &str) -> String {
    let lower = reason.to_ascii_lowercase();
    let gi_ignored = lower.contains(".gitignore");
    match manifest {
        "pyproject.toml" => {
            if lower.contains("without uv.lock") || lower.contains("instead of uv.lock") {
                let mut step = format!(
                    "Run `uv lock` in `{dir}` (with pinned binary wheels) and re-run `anneal init --only {dir}`, or keep native pytest via `anneal plan`."
                );
                if gi_ignored {
                    step.push_str(" Also unignore `uv.lock` in `.gitignore` so it stays tracked.");
                }
                step
            } else if lower.contains("missing local wheel") {
                format!("Commit the referenced local `.whl` file(s) in `{dir}` or route them via `deps`, then re-run `anneal init --only {dir}`.")
            } else if lower.contains("unsupported") || lower.contains("not a `.whl`") {
                format!("Replace or vendor sdist-only / non-wheel dependencies as pinned binary wheels in `{dir}/uv.lock` (python_workspace runs `uv sync --no-build`), or keep native pytest via `anneal plan`.")
            } else {
                format!("Review `{dir}/pyproject.toml` and `uv.lock` constraints (`anneal rules python_workspace --examples`).")
            }
        }
        "package.json" => {
            if lower.contains("yarn") || lower.contains("bun") {
                "Yarn/Bun workspaces are not auto-scaffolded yet; use `anneal plan` for native test commands or wrap explicit checks with `command_test`.".to_owned()
            } else if lower.contains("without a lockfile") {
                let mut step = format!(
                    "Run `pnpm install` or `npm install --package-lock-only` in `{dir}` to generate a lockfile, then re-run `anneal init --only {dir}` (or use `anneal plan` for native test suggestions)."
                );
                if gi_ignored {
                    step.push_str(" Also unignore the chosen lockfile in `.gitignore` so it stays tracked.");
                }
                step
            } else if lower.contains("without pnpm-lock.yaml") {
                let mut step = format!(
                    "Run `pnpm install` in `{dir}` to create `pnpm-lock.yaml`, then re-run `anneal init --only {dir}`."
                );
                if gi_ignored {
                    step.push_str(" Also unignore `pnpm-lock.yaml` in `.gitignore` so it stays tracked.");
                }
                step
            } else if lower.contains("npm workspace") {
                "`npm_workspace` supports single packages; adopt individual leaf packages with their own lockfile or switch to pnpm.".to_owned()
            } else if lower.contains(".npmrc") || lower.contains("shrinkwrap") {
                format!("Review `{dir}/.npmrc` / `npm-shrinkwrap.json` against `npm_workspace` offline registry requirements (`anneal rules npm_workspace --examples`), or use `anneal plan` for native test suggestions.")
            } else if lower.contains("package-lock.json") {
                format!("Verify `{dir}/package-lock.json` uses v2/v3 HTTPS npm registry tarballs with SHA-512 integrity (`anneal rules npm_workspace --examples`).")
            } else if lower.contains("watch mode") || lower.contains("watch-mode") {
                format!("Add a one-shot test script (e.g. `\"test:run\": \"vitest run\"`) in `{dir}/package.json` or declare one explicitly in `BUILD`, then re-run `anneal init --only {dir}`.")
            } else {
                format!("Declare safe one-shot `check`/`typecheck`/`test` scripts in `{dir}/package.json` or author a manual `BUILD` stanza.")
            }
        }
        "Cargo.toml" => {
            if lower.contains("escapes") {
                format!("Place a Cargo `[workspace]` at a common ancestor covering `{dir}` and its path dependencies, then re-run `anneal init`.")
            } else {
                format!("Inspect `{dir}/Cargo.toml` manually (`anneal rules cargo_workspace --examples`).")
            }
        }
        _ => format!("Inspect `{dir}/{manifest}` and model checks explicitly via `genrule` / `command_test`."),
    }
}

// ---------------------------------------------------------------------------
// Dependency and generated edge inference
// ---------------------------------------------------------------------------

fn collect_inferred_edges(
    root: &Path,
    scan: &Scan,
    discovery: &AdoptionDiscovery,
) -> Vec<InferredEdge> {
    let mut edges = Vec::new();
    let mut seen = BTreeSet::new();

    // 1. Cross-language / generated import migrations already discovered statically.
    for mig in &discovery.migrations {
        let from = mig.producer_target_proposal.clone();
        let to = mig.consumer_target.clone();
        let key = (
            "generated_import",
            from.clone(),
            to.clone(),
            mig.generated_path.clone(),
        );
        if seen.insert(key) {
            edges.push(InferredEdge {
                kind: "generated_import",
                basis: mig.basis,
                from,
                to,
                artifact: mig.generated_path.clone(),
                route_attr: Some(mig.route_attr),
                route_destination: mig.route_destination.clone(),
                blocks_auto_wiring: mig.tracked_in_git || mig.route_destination.is_none(),
                summary: format!(
                    "{} imported by {} file(s); keep out of auto-wired BUILD until removed from Git/srcs to avoid path collisions",
                    mig.generated_path,
                    mig.importing_files.len().max(1)
                ),
                snippet: Some(mig.build_snippet.clone()),
            });
        }
    }

    // 2. Cross-package local dependency edges recorded during manifest scan.
    for CrossPackageDep {
        ecosystem,
        from_dir,
        to_path,
        detail,
    } in &scan.cross_package_deps
    {
        let from = display_rel(from_dir);
        let key = (
            "cross_package_dep",
            from.clone(),
            to_path.clone(),
            (*ecosystem).to_owned(),
        );
        if seen.insert(key) {
            edges.push(InferredEdge {
                kind: "cross_package_dep",
                basis: "fact",
                from,
                to: to_path.clone(),
                artifact: (*ecosystem).to_owned(),
                route_attr: None,
                route_destination: None,
                blocks_auto_wiring: true,
                summary: detail.clone(),
                snippet: None,
            });
        }
    }

    // 3. FastAPI / OpenAPI -> Frontend SDK pipeline inference.
    let mut fastapi_dirs = Vec::new();
    let mut openapi_frontend_dirs = Vec::new();
    let mut rust_binding_producers: Vec<(String, &'static str)> = Vec::new();
    let mut proto_dirs = Vec::new();
    let nickel_targets: Vec<_> = scan
        .planned
        .values()
        .flat_map(|file| &file.targets)
        .filter(|t| t.rule == "nickel_eval")
        .map(|t| t.label.clone())
        .collect();

    for rel in &scan.discovered_dirs {
        let dir = if rel.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        let loc = display_rel(rel);

        if let Some(py) = read_safe_text(&dir.join("pyproject.toml"), MAX_TEXT_READ_BYTES) {
            if py.to_ascii_lowercase().contains("fastapi") {
                fastapi_dirs.push(loc.clone());
            }
        }

        if let Some(pkg) = read_safe_text(&dir.join("package.json"), MAX_TEXT_READ_BYTES) {
            let lower = pkg.to_ascii_lowercase();
            if lower.contains("openapi-ts")
                || lower.contains("openapi-generator")
                || lower.contains("orval")
                || lower.contains("swagger-typescript-api")
                || lower.contains("generate-client")
            {
                openapi_frontend_dirs.push(loc.clone());
            }
        }

        if let Some(cargo) = read_safe_text(&dir.join("Cargo.toml"), MAX_TEXT_READ_BYTES) {
            let lower = cargo.to_ascii_lowercase();
            for (crate_name, kind_label) in [
                ("ts-rs", "TypeScript bindings (ts-rs)"),
                ("specta", "TypeScript bindings (specta)"),
                ("typeshare", "cross-language bindings (typeshare)"),
                ("cbindgen", "C/C++ header bindings (cbindgen)"),
                ("uniffi", "FFI bindings (uniffi)"),
                ("pyo3", "Python extension bindings (pyo3)"),
            ] {
                if lower.contains(crate_name) {
                    rust_binding_producers.push((loc.clone(), kind_label));
                }
            }
        }

        if dir_has_extension(&dir, "proto") || safe_file_exists(&dir.join("buf.gen.yaml")) {
            proto_dirs.push(loc.clone());
        }
    }

    for backend in &fastapi_dirs {
        for frontend in &openapi_frontend_dirs {
            if backend == frontend {
                continue;
            }
            let backend_label = target_in_dir(scan, backend).unwrap_or_else(|| {
                if backend == "." {
                    "//:openapi".to_owned()
                } else {
                    format!("//{backend}:openapi")
                }
            });
            let frontend_label = target_in_dir(scan, frontend).unwrap_or_else(|| {
                if frontend == "." {
                    "//:web".to_owned()
                } else {
                    format!("//{frontend}:web")
                }
            });
            let key = (
                "openapi_pipeline",
                backend_label.clone(),
                frontend_label.clone(),
                "openapi.json".to_owned(),
            );
            if seen.insert(key) {
                let snippet = format!(
                    "# 1. Export OpenAPI schema from {backend_label} via python_workspace(generate = [...], outs = [\"openapi.json\"], deterministic = True)\n\
                     # 2. Route schema into {frontend} client generator via data = {{\"{backend_label}\": \"openapi.json\"}}\n\
                     # 3. In anneal.toml:\n\
                     # [[verify.required]]\n\
                     # target = \"{frontend_label}\"\n\
                     # kind = \"test\"\n\
                     # when = [\"{backend_label}\"]"
                );
                edges.push(InferredEdge {
                    kind: "openapi_pipeline",
                    basis: "heuristic",
                    from: backend_label,
                    to: frontend_label,
                    artifact: "openapi.json -> generated client".to_owned(),
                    route_attr: Some("data"),
                    route_destination: Some("openapi.json".to_owned()),
                    blocks_auto_wiring: true,
                    summary: format!(
                        "FastAPI backend in `{backend}` + OpenAPI client toolchain in `{frontend}` form a two-stage codegen pipeline"
                    ),
                    snippet: Some(snippet),
                });
            }
        }
    }

    for (rust_dir, binding_kind) in &rust_binding_producers {
        let from_label =
            target_in_dir(scan, rust_dir).unwrap_or_else(|| format!("//{rust_dir}:rust"));
        let key = (
            "rust_bindings",
            from_label.clone(),
            binding_kind.to_string(),
            rust_dir.clone(),
        );
        if seen.insert(key) {
            edges.push(InferredEdge {
                kind: "rust_bindings",
                basis: "heuristic",
                from: from_label,
                to: "downstream consumer".to_owned(),
                artifact: (*binding_kind).to_owned(),
                route_attr: Some("data"),
                route_destination: None,
                blocks_auto_wiring: true,
                summary: format!(
                    "`{rust_dir}/Cargo.toml` references {binding_kind}; model its export step as a deterministic `genrule` and route outputs via `data`/`deps`"
                ),
                snippet: None,
            });
        }
    }

    for proto_dir in &proto_dirs {
        let key = (
            "protobuf",
            proto_dir.clone(),
            "protobuf consumers".to_owned(),
            "*.proto".to_owned(),
        );
        if seen.insert(key) {
            edges.push(InferredEdge {
                kind: "protobuf",
                basis: "heuristic",
                from: proto_dir.clone(),
                to: "generated stubs".to_owned(),
                artifact: format!("{proto_dir}/*.proto"),
                route_attr: Some("deps"),
                route_destination: None,
                blocks_auto_wiring: true,
                summary: format!(
                    "Protobuf definitions detected in `{proto_dir}`; route generated stubs from a deterministic `genrule` (see docs/protobuf.md)"
                ),
                snippet: None,
            });
        }
    }

    if !nickel_targets.is_empty() && scan.planned.len() > 1 {
        for ncl_label in &nickel_targets {
            let already_covered = edges.iter().any(|e| e.from == *ncl_label);
            if !already_covered {
                let key = (
                    "nickel_export",
                    ncl_label.clone(),
                    "workspace consumers".to_owned(),
                    ncl_label.clone(),
                );
                if seen.insert(key) {
                    edges.push(InferredEdge {
                        kind: "nickel_export",
                        basis: "fact",
                        from: ncl_label.clone(),
                        to: "consumers via data/deps".to_owned(),
                        artifact: "evaluated Nickel output".to_owned(),
                        route_attr: Some("data"),
                        route_destination: None,
                        blocks_auto_wiring: false,
                        summary: format!(
                            "Starter target `{ncl_label}` evaluates Nickel config and can be routed directly into sibling targets via `data` or `deps`"
                        ),
                        snippet: None,
                    });
                }
            }
        }
    }

    edges.sort_by(|a, b| {
        a.kind
            .cmp(b.kind)
            .then_with(|| a.from.cmp(&b.from))
            .then_with(|| a.to.cmp(&b.to))
            .then_with(|| a.artifact.cmp(&b.artifact))
    });
    edges
}

fn target_in_dir(scan: &Scan, dir: &str) -> Option<String> {
    for (build_rel, file) in &scan.planned {
        let pkg_dir = build_rel
            .parent()
            .map(display_rel)
            .unwrap_or_else(|| ".".to_owned());
        if pkg_dir == dir {
            if let Some(first) = file.targets.first() {
                return Some(first.label.clone());
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// CI workflows, tox.ini, and task runner inspection (read-only)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct DetectedServiceSignal {
    name: String,
    image: String,
    source: String,
    env_vars: Vec<String>,
}

fn inspect_ci_workflows(
    root: &Path,
    scan: &Scan,
    ci_checks: &mut Vec<CiCheckGap>,
    ci_services: &mut Vec<DetectedServiceSignal>,
    ci_only_signals: &mut Vec<(String, String)>,
) {
    let workflows_dir = root.join(".github/workflows");
    if !safe_dir_exists(&root.join(".github")) || !safe_dir_exists(&workflows_dir) {
        return;
    }
    let Ok(rd) = fs::read_dir(&workflows_dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|ft| ft.is_file()))
        .map(|e| e.path())
        .filter(|p| matches!(p.extension().and_then(|e| e.to_str()), Some("yml" | "yaml")))
        .collect();
    files.sort();
    files.truncate(MAX_WORKFLOW_FILES);

    for path in files {
        let rel = path
            .strip_prefix(root)
            .map(display_rel)
            .unwrap_or_else(|_| path.display().to_string());
        let Some(text) = read_safe_text(&path, MAX_TEXT_READ_BYTES) else {
            continue;
        };

        // Detect CI-only platform / secrets signals.
        if text.contains("strategy:") && text.contains("matrix:") {
            ci_only_signals.push((
                rel.clone(),
                "CI matrix builds (OS / version matrix) stay in CI while Anneal verifies the pinned local toolchain.".to_owned(),
            ));
        }
        if text.contains("secrets.") {
            ci_only_signals.push((
                rel.clone(),
                "Workflow references CI secrets (`secrets.*`); keep secret-bearing deploy/publish steps outside Anneal.".to_owned(),
            ));
        }

        // Parse `services:` blocks in GitHub Actions YAML.
        parse_yaml_services(&rel, &text, ci_services);

        // Parse `- run:` step blocks with `working-directory:` and `cd`.
        let lines: Vec<&str> = text.lines().collect();
        let mut start = 0;
        while start < lines.len() {
            let first = lines[start];
            let trimmed = first.trim_start();
            if !trimmed.starts_with("- ") {
                start += 1;
                continue;
            }
            let indent = first.len() - trimmed.len();
            let end = (start + 1..lines.len())
                .find(|&i| {
                    let t = lines[i].trim_start();
                    !t.is_empty() && lines[i].len() - t.len() <= indent
                })
                .unwrap_or(lines.len());
            let step = &lines[start..end];
            let cwd = step
                .iter()
                .find_map(|s| {
                    s.trim()
                        .trim_start_matches("- ")
                        .strip_prefix("working-directory:")
                })
                .map(clean_yaml_scalar)
                .unwrap_or(".");
            let mut dir = normalize_dir_label(cwd);
            let mut in_multiline = false;

            for (offset, line) in step.iter().enumerate() {
                let t = line.trim_start();
                let command = if let Some(run) = t.trim_start_matches("- ").strip_prefix("run:") {
                    in_multiline = run.trim().starts_with(['|', '>']);
                    clean_yaml_scalar(run)
                } else if in_multiline && line.len() - t.len() > indent + 2 {
                    t
                } else {
                    continue;
                };
                if command.is_empty() || command.starts_with('#') {
                    continue;
                }
                for part in command.split([';', '&', '|']) {
                    let tokens: Vec<&str> =
                        part.split_whitespace().map(clean_yaml_scalar).collect();
                    if let ["cd", dest] = tokens.as_slice() {
                        dir = join_dir_label(&dir, dest);
                        continue;
                    }
                    if let Some((cmd_name, category, covered, suggestion)) =
                        classify_ci_tokens(&tokens, &dir, scan)
                    {
                        let target_dir = tokens
                            .windows(2)
                            .find(|w| w[0] == "--manifest-path")
                            .and_then(|w| w[1].strip_suffix("/Cargo.toml"))
                            .map(|sub| join_dir_label(&dir, sub))
                            .unwrap_or_else(|| dir.clone());
                        ci_checks.push(CiCheckGap {
                            source_file: rel.clone(),
                            line: start + offset + 1,
                            dir: target_dir,
                            command: cmd_name,
                            category,
                            covered_by_init: covered,
                            suggestion,
                        });
                    }
                }
            }
            start = end;
        }
    }
}

fn inspect_tox_and_task_runners(root: &Path, scan: &Scan, ci_checks: &mut Vec<CiCheckGap>) {
    for rel in &scan.discovered_dirs {
        let dir = if rel.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        let dir_label = display_rel(rel);
        let tox_path = dir.join("tox.ini");
        if let Some(text) = read_safe_text(&tox_path, MAX_TEXT_READ_BYTES) {
            let source_file = if rel.as_os_str().is_empty() {
                "tox.ini".to_owned()
            } else {
                format!("{dir_label}/tox.ini")
            };
            let mut in_env = false;
            let mut in_cmds = false;
            for (idx, line) in text.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.starts_with('[') {
                    in_env = trimmed == "[testenv]" || trimmed.starts_with("[testenv:");
                    in_cmds = false;
                } else if in_env && !trimmed.is_empty() && !trimmed.starts_with(['#', ';']) {
                    let cmd = if in_cmds && line.starts_with(char::is_whitespace) {
                        trimmed
                    } else {
                        in_cmds = false;
                        let Some((k, v)) = trimmed.split_once('=') else {
                            continue;
                        };
                        if k.trim() != "commands" {
                            continue;
                        }
                        in_cmds = true;
                        v.trim()
                    };
                    let tokens: Vec<&str> = cmd.split_whitespace().collect();
                    if let Some((cmd_name, category, covered, suggestion)) =
                        classify_ci_tokens(&tokens, &dir_label, scan)
                    {
                        ci_checks.push(CiCheckGap {
                            source_file: source_file.clone(),
                            line: idx + 1,
                            dir: dir_label.clone(),
                            command: cmd_name,
                            category,
                            covered_by_init: covered,
                            suggestion,
                        });
                    }
                }
            }
        }
    }
}

fn classify_ci_tokens(
    raw_tokens: &[&str],
    dir: &str,
    scan: &Scan,
) -> Option<(String, &'static str, bool, String)> {
    let mut words = raw_tokens;
    while words.first().is_some_and(|w| {
        w.split_once('=').is_some_and(|(k, _)| {
            !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
    }) {
        words = &words[1..];
    }
    let cmd = match words {
        ["nix", "develop", ..] => {
            let pos = words.iter().position(|s| *s == "--command")?;
            &words[pos + 1..]
        }
        ["uv", "run", rest @ ..] | ["npx", rest @ ..] => rest,
        other => other,
    };

    let build_content = build_content_for_dir(scan, dir);

    match cmd {
        ["cargo", "test" | "nextest", rest @ ..] => {
            let has_cargo = build_content.is_some_and(|c| c.contains("cargo_workspace("));
            let extra_features = rest.iter().any(|a| {
                matches!(*a, "--all-features" | "--no-default-features" | "--features" | "-F")
                    || a.starts_with("--features=")
            });
            let covered = has_cargo && !extra_features;
            let suggestion = if covered {
                "Covered by starter `cargo_workspace` target.".to_owned()
            } else if has_cargo {
                "Starter `cargo_workspace` tests default features; add a sibling `cargo_workspace` with `all_features = True` / `features = [...]` for feature matrix parity.".to_owned()
            } else {
                format!("Adopt `{dir}` as `cargo_workspace` or verify why Cargo scaffolding skipped it.")
            };
            let label = if extra_features {
                "cargo test (custom features)".to_owned()
            } else {
                "cargo test".to_owned()
            };
            Some((label, "test", covered, suggestion))
        }
        ["cargo", "check" | "build", ..] => {
            let covered = build_content.is_some_and(|c| c.contains("cargo_workspace("));
            Some((
                format!("cargo {}", cmd[1]),
                "build",
                covered,
                if covered {
                    "Covered by starter `cargo_workspace` target.".to_owned()
                } else {
                    format!("Adopt `{dir}` as `cargo_workspace`.")
                },
            ))
        }
        ["cargo", "clippy", ..] => Some((
            "cargo clippy".to_owned(),
            "lint",
            false,
            "Enable `clippy = True` (and optional `clippy_args = [\"-D\", \"warnings\"]`) on `cargo_workspace` once the `clippy` toolchain is provisioned.".to_owned(),
        )),
        ["cargo", "fmt", ..] => Some((
            "cargo fmt".to_owned(),
            "format",
            false,
            "Enable `rustfmt = True` on `cargo_workspace` once the `rustfmt` toolchain is provisioned.".to_owned(),
        )),
        [pm @ ("pnpm" | "npm" | "yarn" | "bun"), "run" | "run-script", script, ..]
            if !matches!(*script, "dev" | "start" | "preview") =>
        {
            let covered = build_content.is_some_and(|c| {
                c.contains(&format!("{pm}_workspace("))
                    && c.contains(&format!("\"{script}\":"))
            });
            let category = script_category(script);
            let suggestion = if covered {
                format!("Covered by starter `{pm}_workspace` script `{script}`.")
            } else if *script == "build" {
                format!("Confirm output directory and add `\"build\": {{\"kind\": \"build\", \"output_dirs\": [\"<dir>\"]}}` to `{dir}` BUILD.")
            } else if matches!(*pm, "yarn" | "bun") {
                format!("`{pm}` is not a built-in workspace rule yet; wrap `{pm} run {script}` in `command_test` or keep in native/CI verification.")
            } else {
                format!("Review and add `{script}` to `{pm}_workspace(scripts = {{...}})` if safe and deterministic.")
            };
            Some((format!("{pm} run {script}"), category, covered, suggestion))
        }
        [pm @ ("pnpm" | "npm" | "yarn" | "bun"), script @ ("test" | "lint" | "build" | "check" | "typecheck"), ..] => {
            let covered = build_content.is_some_and(|c| {
                c.contains(&format!("{pm}_workspace("))
                    && c.contains(&format!("\"{script}\":"))
            });
            let category = script_category(script);
            let suggestion = if covered {
                format!("Covered by starter `{pm}_workspace` script `{script}`.")
            } else {
                format!("Review and declare `{script}` in `{dir}` BUILD or document as CI-only.")
            };
            Some((format!("{pm} {script}"), category, covered, suggestion))
        }
        ["python" | "python3" | ".venv/bin/python" | ".venv/bin/python3", "-m", tool @ ("pytest" | "unittest" | "ruff" | "mypy"), ..] => {
            classify_python_tool(tool, dir, build_content)
        }
        [tool @ ("pytest" | "ruff" | "mypy" | "pyright"), ..] => {
            classify_python_tool(tool, dir, build_content)
        }
        ["go", "test", ..] => Some((
            "go test".to_owned(),
            "test",
            false,
            "Go has no built-in workspace rule yet; pin `go` toolchain and model tests with `command_test` or keep in CI.".to_owned(),
        )),
        [tool @ ("playwright" | "cypress"), ..] => Some((
            (*tool).to_owned(),
            "test",
            false,
            format!("Browser E2E suite (`{tool}`) requires browsers/network or `service(...)` wiring; keep in CI or isolate explicitly."),
        )),
        [tool @ ("openapi-ts" | "openapi-generator" | "buf"), ..] => Some((
            (*tool).to_owned(),
            "codegen",
            false,
            format!("Code generator (`{tool}`) should be modeled as a deterministic `genrule` / script target routed via `data` or `deps`."),
        )),
        [tool @ ("ctest" | "cmake"), ..] => Some((
            (*tool).to_owned(),
            "build",
            false,
            "CMake targets use `BUILD.anneal` to avoid `build/` collisions; model C/C++ build and test actions explicitly.".to_owned(),
        )),
        ["pre-commit", "run", ..] => Some((
            "pre-commit".to_owned(),
            "lint",
            false,
            "Review individual `pre-commit` hooks and model deterministic linters in BUILD rather than running pre-commit inside a sandbox.".to_owned(),
        )),
        _ => None,
    }
}

fn classify_python_tool(
    tool: &str,
    dir: &str,
    build_content: Option<&str>,
) -> Option<(String, &'static str, bool, String)> {
    let has_py = build_content.is_some_and(|c| c.contains("python_workspace("));
    let runs_tool = build_content.is_some_and(|c| c.contains(&format!("\"{tool}\"")));
    let covered = has_py && runs_tool;
    let category = match tool {
        "pytest" | "unittest" => "test",
        "mypy" | "pyright" => "typecheck",
        _ => "lint",
    };
    let suggestion = if covered {
        format!("Covered by starter `python_workspace` (`{tool}`).")
    } else if has_py && matches!(tool, "ruff" | "mypy" | "pyright") {
        format!("Add a sibling `python_workspace` reusing `venv = \":<env>\"` with `test = [\"-m\", \"{tool}\", ...]` (or a `command_test`) for `{tool}` parity.")
    } else {
        format!(
            "Lock `{tool}` in `{dir}/uv.lock` or keep running `{tool}` via native/CI verification."
        )
    };
    Some((tool.to_owned(), category, covered, suggestion))
}

fn script_category(script: &str) -> &'static str {
    let lower = script.to_ascii_lowercase();
    if lower.contains("test") {
        "test"
    } else if lower.contains("typecheck") || lower.contains("tsc") {
        "typecheck"
    } else if lower.contains("lint") || lower.contains("fmt") || lower.contains("format") {
        "lint"
    } else if lower.contains("gen") || lower.contains("openapi") || lower.contains("proto") {
        "codegen"
    } else {
        "build"
    }
}

fn build_content_for_dir<'a>(scan: &'a Scan, dir: &str) -> Option<&'a str> {
    for (build_rel, file) in &scan.planned {
        let pkg = build_rel
            .parent()
            .map(display_rel)
            .unwrap_or_else(|| ".".to_owned());
        if pkg == dir {
            return Some(file.content.as_str());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Service and safe `.env.example` key discovery (NEVER reads real `.env`)
// ---------------------------------------------------------------------------

fn collect_service_needs(
    root: &Path,
    scan: &Scan,
    ci_services: &[DetectedServiceSignal],
) -> Vec<ServiceNeed> {
    let mut signals: Vec<DetectedServiceSignal> = ci_services.to_vec();

    // 1. Scan compose files in discovered dirs (bounded).
    let mut compose_count = 0usize;
    for rel in &scan.discovered_dirs {
        let dir = if rel.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        let loc = display_rel(rel);
        for fname in [
            "docker-compose.yml",
            "docker-compose.yaml",
            "compose.yml",
            "compose.yaml",
        ] {
            if compose_count >= MAX_COMPOSE_FILES {
                break;
            }
            let p = dir.join(fname);
            if let Some(text) = read_safe_text(&p, MAX_TEXT_READ_BYTES) {
                compose_count += 1;
                let source = if rel.as_os_str().is_empty() {
                    fname.to_owned()
                } else {
                    format!("{loc}/{fname}")
                };
                parse_yaml_services(&source, &text, &mut signals);
            }
        }
    }

    // 2. Collect safe env variable NAMES ONLY from `.env.example` / `.env.sample` / `.env.template`.
    //    NEVER reads `.env` or `.env.local`!
    let mut env_keys = BTreeSet::new();
    for rel in &scan.discovered_dirs {
        let dir = if rel.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        for fname in [".env.example", ".env.sample", ".env.template"] {
            if let Some(text) = read_safe_text(&dir.join(fname), 32 * 1024) {
                for line in text.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() || trimmed.starts_with('#') {
                        continue;
                    }
                    let stripped = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
                    if let Some((key, _)) = stripped.split_once('=') {
                        let k = key.trim();
                        if !k.is_empty()
                            && k.len() <= 64
                            && k.bytes()
                                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                        {
                            env_keys.insert(k.to_owned());
                        }
                    }
                }
            }
        }
    }

    // 3. Deduplicate and classify service signals into Anneal `service(...)` needs.
    let mut by_key: BTreeMap<String, ServiceNeed> = BTreeMap::new();
    for sig in signals {
        let lower_img = sig.image.to_ascii_lowercase();
        let lower_name = sig.name.to_ascii_lowercase();
        let (canonical, preset, summary, snippet, matching_prefix) = if lower_img
            .contains("postgres")
            || lower_img.contains("postgis")
            || lower_img.contains("timescale")
            || lower_name == "postgres"
            || lower_name == "postgresql"
        {
            let snippet = "service(\n    name = \"db\",\n    preset = \"postgres\",\n    export_env = {\"DATABASE_URL\": \"${ANNEAL_SERVICE_DB_URL}\"},\n)".to_owned();
            (
                    "postgres".to_owned(),
                    Some("postgres"),
                    format!("PostgreSQL service `{}` detected in `{}`; maps to Anneal's built-in `service(preset = \"postgres\")` (provision via `nix develop .#services` or pinned postgres toolchain).", sig.name, sig.source),
                    snippet,
                    Some(&["POSTGRES_", "PG", "DATABASE_URL"][..]),
                )
        } else if lower_img.contains("redis")
            || lower_img.contains("valkey")
            || lower_name == "redis"
        {
            let snippet = "service(\n    name = \"cache\",\n    preset = \"redis\",\n    export_env = {\"REDIS_URL\": \"${ANNEAL_SERVICE_CACHE_URL}\"},\n)".to_owned();
            (
                    "redis".to_owned(),
                    Some("redis"),
                    format!("Redis service `{}` detected in `{}`; maps to Anneal's built-in `service(preset = \"redis\")` (provision via `nix develop .#services` or pinned redis toolchain).", sig.name, sig.source),
                    snippet,
                    Some(&["REDIS_"][..]),
                )
        } else if is_known_external_service(&lower_img, &lower_name) {
            let sname = sanitize_service_name(&sig.name);
            let snippet = format!(
                    "service(\n    name = \"{sname}\",\n    cmd = \"<pinned-daemon-command>\",\n    readiness = {{\"kind\": \"unix_socket\"}},\n)"
                );
            (
                    sname.clone(),
                    None,
                    format!("Runtime service `{}` (image `{}`) detected in `{}`; model with a pinned `service(...)` target or keep integration tests gated in CI.", sig.name, sig.image, sig.source),
                    snippet,
                    None,
                )
        } else {
            continue;
        };

        let mut related_env: Vec<String> = sig.env_vars;
        if let Some(prefixes) = matching_prefix {
            for k in &env_keys {
                if prefixes.iter().any(|p| k.starts_with(p) || k == *p) && !related_env.contains(k)
                {
                    related_env.push(k.clone());
                }
            }
        }
        related_env.sort();
        related_env.dedup();

        by_key
            .entry(canonical.clone())
            .and_modify(|existing| {
                for v in &related_env {
                    if !existing.env_vars.contains(v) {
                        existing.env_vars.push(v.clone());
                    }
                }
                existing.env_vars.sort();
            })
            .or_insert(ServiceNeed {
                name: canonical,
                preset,
                source: sig.source,
                env_vars: related_env,
                summary,
                snippet,
            });
    }

    // 4. If no compose/CI service was declared, still surface `.env.example` DB/Redis hints.
    if !by_key.contains_key("postgres")
        && env_keys
            .iter()
            .any(|k| k == "DATABASE_URL" || k.starts_with("POSTGRES_"))
    {
        let vars: Vec<String> = env_keys
            .iter()
            .filter(|k| *k == "DATABASE_URL" || k.starts_with("POSTGRES_"))
            .cloned()
            .collect();
        by_key.insert(
            "postgres".to_owned(),
            ServiceNeed {
                name: "postgres".to_owned(),
                preset: Some("postgres"),
                source: ".env.example".to_owned(),
                env_vars: vars,
                summary: "`.env.example` declares PostgreSQL environment keys; integration tests needing a database can use `service(preset = \"postgres\")` or synthetic `env = {...}`.".to_owned(),
                snippet: "service(\n    name = \"db\",\n    preset = \"postgres\",\n    export_env = {\"DATABASE_URL\": \"${ANNEAL_SERVICE_DB_URL}\"},\n)".to_owned(),
            },
        );
    }
    if !by_key.contains_key("redis") && env_keys.iter().any(|k| k.starts_with("REDIS_")) {
        let vars: Vec<String> = env_keys
            .iter()
            .filter(|k| k.starts_with("REDIS_"))
            .cloned()
            .collect();
        by_key.insert(
            "redis".to_owned(),
            ServiceNeed {
                name: "redis".to_owned(),
                preset: Some("redis"),
                source: ".env.example".to_owned(),
                env_vars: vars,
                summary: "`.env.example` declares Redis environment keys; integration tests needing Redis can use `service(preset = \"redis\")`.".to_owned(),
                snippet: "service(\n    name = \"cache\",\n    preset = \"redis\",\n    export_env = {\"REDIS_URL\": \"${ANNEAL_SERVICE_CACHE_URL}\"},\n)".to_owned(),
            },
        );
    }

    by_key.into_values().collect()
}

fn parse_yaml_services(source: &str, text: &str, out: &mut Vec<DetectedServiceSignal>) {
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let raw = lines[i];
        let trimmed = raw.trim();
        if trimmed == "services:" {
            let base_indent = raw.len() - raw.trim_start().len();
            i += 1;
            let mut cur_name: Option<String> = None;
            let mut cur_indent: Option<usize> = None;
            let mut cur_image = String::new();
            let mut cur_env = Vec::new();
            let mut in_env = false;

            while i < lines.len() {
                let l = lines[i];
                let t = l.trim();
                if t.is_empty() || t.starts_with('#') {
                    i += 1;
                    continue;
                }
                let ind = l.len() - l.trim_start().len();
                if ind <= base_indent {
                    break;
                }
                if cur_indent.is_none() || Some(ind) == cur_indent {
                    if let Some(name) = t.strip_suffix(':') {
                        if let Some(prev) = cur_name.take() {
                            if !cur_image.is_empty() {
                                out.push(DetectedServiceSignal {
                                    name: prev,
                                    image: std::mem::take(&mut cur_image),
                                    source: source.to_owned(),
                                    env_vars: std::mem::take(&mut cur_env),
                                });
                            }
                        }
                        cur_indent = Some(ind);
                        cur_name = Some(clean_yaml_scalar(name).to_owned());
                        in_env = false;
                        i += 1;
                        continue;
                    }
                }
                if cur_name.is_some() {
                    if let Some(img) = t.strip_prefix("image:") {
                        cur_image = clean_yaml_scalar(img).to_owned();
                        in_env = false;
                    } else if t == "env:" || t == "environment:" {
                        in_env = true;
                    } else if in_env {
                        let candidate = t.strip_prefix("- ").unwrap_or(t);
                        let key = candidate
                            .split_once('=')
                            .or_else(|| candidate.split_once(':'))
                            .map(|(k, _)| k.trim())
                            .unwrap_or("");
                        if !key.is_empty()
                            && key
                                .bytes()
                                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                        {
                            cur_env.push(key.to_owned());
                        }
                    }
                }
                i += 1;
            }
            if let Some(prev) = cur_name.take() {
                if !cur_image.is_empty() {
                    out.push(DetectedServiceSignal {
                        name: prev,
                        image: cur_image,
                        source: source.to_owned(),
                        env_vars: cur_env,
                    });
                }
            }
            continue;
        }
        i += 1;
    }
}

fn is_known_external_service(lower_img: &str, lower_name: &str) -> bool {
    const KNOWN: &[&str] = &[
        "mysql",
        "mariadb",
        "mongo",
        "rabbitmq",
        "kafka",
        "redpanda",
        "minio",
        "localstack",
        "elasticsearch",
        "opensearch",
        "memcached",
        "mailpit",
        "mailhog",
        "nats",
        "clickhouse",
    ];
    KNOWN
        .iter()
        .any(|k| lower_img.contains(k) || lower_name.contains(k))
}

fn sanitize_service_name(raw: &str) -> String {
    let s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = s.trim_matches('_');
    if trimmed.is_empty() {
        "svc".to_owned()
    } else {
        trimmed.to_owned()
    }
}

// ---------------------------------------------------------------------------
// Toolchain, native library, and test-tool needs
// ---------------------------------------------------------------------------

fn collect_tool_needs(
    root: &Path,
    scan: &Scan,
    hints: &[DetectedToolchain],
    hint_conflicts: &[ToolchainConflict],
    ci_checks: &[CiCheckGap],
) -> Vec<ToolNeed> {
    let mut needs = Vec::new();
    let mut seen = BTreeSet::new();

    for conflict in hint_conflicts {
        let key = (
            "toolchain_conflict",
            conflict.preset.clone(),
            conflict.versions.join(","),
        );
        if seen.insert(key) {
            needs.push(ToolNeed {
                kind: "toolchain_conflict",
                name: conflict.preset.clone(),
                source: conflict.sources.join(", "),
                detail: format!(
                    "Conflicting `{}` versions detected across subdirectories ({}); standardize or pin explicitly in anneal.toml.",
                    conflict.preset,
                    conflict.versions.join(" vs ")
                ),
                snippet: None,
            });
        }
    }

    // Detect Cargo `-sys` crates requiring `native_libs` (libpq, openssl, zlib, curl, sqlite, libgit2).
    const NATIVE_LIB_CRATES: &[(&str, &str)] = &[
        ("openssl-sys", "openssl"),
        ("pq-sys", "libpq"),
        ("libpq-sys", "libpq"),
        ("libz-sys", "zlib"),
        ("curl-sys", "curl"),
        ("libsqlite3-sys", "sqlite"),
        ("libgit2-sys", "libgit2"),
        ("rdkafka-sys", "rdkafka"),
    ];

    for rel in &scan.discovered_dirs {
        let dir = if rel.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        let loc = display_rel(rel);
        if !safe_file_exists(&dir.join("Cargo.toml")) {
            continue;
        }
        let manifest =
            read_safe_text(&dir.join("Cargo.toml"), MAX_TEXT_READ_BYTES).unwrap_or_default();
        let lock = read_safe_text(&dir.join("Cargo.lock"), MAX_LOCK_READ_BYTES).unwrap_or_default();
        for (crate_name, lib_name) in NATIVE_LIB_CRATES {
            let in_manifest = manifest.contains(crate_name);
            let in_lock = lock.contains(&format!("name = \"{crate_name}\""));
            if in_manifest || in_lock {
                let key = ("native_lib", (*lib_name).to_owned(), loc.clone());
                if seen.insert(key) {
                    needs.push(ToolNeed {
                        kind: "native_lib",
                        name: (*lib_name).to_owned(),
                        source: format!("{loc}/Cargo.toml ({crate_name})"),
                        detail: format!(
                            "Cargo workspace in `{loc}` references `{crate_name}`; if not vendored/bundled, declare `native_libs = [\"{lib_name}\"]` on `cargo_workspace`."
                        ),
                        snippet: Some(format!("native_libs = [\"{lib_name}\"]")),
                    });
                }
            }
        }
    }

    // Detect `clippy` / `rustfmt` needs from CI checks or config files.
    let has_cargo = scan.planned_rules.contains("cargo_workspace");
    if has_cargo {
        if ci_checks.iter().any(|c| c.command == "cargo clippy")
            || safe_file_exists(&root.join("clippy.toml"))
            || safe_file_exists(&root.join(".clippy.toml"))
        {
            let key = ("cargo_lint", "clippy".to_owned(), "workspace".to_owned());
            if seen.insert(key) {
                needs.push(ToolNeed {
                    kind: "cargo_lint",
                    name: "clippy".to_owned(),
                    source: "CI / clippy config".to_owned(),
                    detail: "Clippy detected; once the `clippy` toolchain is provisioned, add `clippy = True` to `cargo_workspace`.".to_owned(),
                    snippet: Some("clippy = True".to_owned()),
                });
            }
        }
        if ci_checks.iter().any(|c| c.command == "cargo fmt")
            || safe_file_exists(&root.join("rustfmt.toml"))
            || safe_file_exists(&root.join(".rustfmt.toml"))
        {
            let key = ("cargo_format", "rustfmt".to_owned(), "workspace".to_owned());
            if seen.insert(key) {
                needs.push(ToolNeed {
                    kind: "cargo_format",
                    name: "rustfmt".to_owned(),
                    source: "CI / rustfmt config".to_owned(),
                    detail: "rustfmt detected; once the `rustfmt` toolchain is provisioned, add `rustfmt = True` to `cargo_workspace`.".to_owned(),
                    snippet: Some("rustfmt = True".to_owned()),
                });
            }
        }
    }

    // Detect `.python-version` or `requires-python` guidance for Python workspaces.
    if scan.planned_rules.contains("python_workspace") {
        for rel in &scan.discovered_dirs {
            let dir = if rel.as_os_str().is_empty() {
                root.to_path_buf()
            } else {
                root.join(rel)
            };
            let loc = display_rel(rel);
            if let Some(pyver) = read_safe_text(&dir.join(".python-version"), 1024) {
                if let Some(ver) = pyver
                    .lines()
                    .next()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let key = ("python_version", ver.to_owned(), loc.clone());
                    if seen.insert(key) {
                        needs.push(ToolNeed {
                            kind: "python_version",
                            name: format!("python {ver}"),
                            source: if rel.as_os_str().is_empty() {
                                ".python-version".to_owned()
                            } else {
                                format!("{loc}/.python-version")
                            },
                            detail: format!(
                                "Python version `{ver}` requested; ensure the provisioned `python` (`python3`) toolchain matches `requires-python`."
                            ),
                            snippet: None,
                        });
                    }
                }
            }
        }
    }

    // Record detected exact toolchain pins.
    for h in hints {
        let key = ("toolchain_pin", h.preset.clone(), h.version.clone());
        if seen.insert(key) {
            needs.push(ToolNeed {
                kind: "toolchain_pin",
                name: format!("{} {}", h.preset, h.version),
                source: h.source.clone(),
                detail: format!("Detected exact toolchain pin from `{}`.", h.source),
                snippet: Some(format!("anneal toolchain add {} {}", h.preset, h.version)),
            });
        }
    }

    needs
}

// ---------------------------------------------------------------------------
// Remaining gap synthesis & next steps
// ---------------------------------------------------------------------------

fn synthesize_remaining_gaps(
    scan: &Scan,
    skipped: &[SkippedProject],
    edges: &[InferredEdge],
    ci_checks: &[CiCheckGap],
    ci_only_signals: &[(String, String)],
    tool_needs: &[ToolNeed],
    service_needs: &[ServiceNeed],
) -> Vec<AdoptionGap> {
    let mut gaps = Vec::new();

    if scan.scan_truncated {
        gaps.push(AdoptionGap {
            category: "discovery",
            severity: "medium",
            subject: ".".to_owned(),
            summary: format!(
                "Directory scan reached its safety cap ({} dirs, max depth {}); deeper projects may not have been inspected.",
                scan.scanned_dirs, scan.max_depth
            ),
            action: "Use `anneal init --only <dir>` to adopt specific deeper packages explicitly."
                .to_owned(),
        });
    }

    for proj in skipped {
        gaps.push(AdoptionGap {
            category: "unmodeled_project",
            severity: "medium",
            subject: format!("{}/{}", proj.dir, proj.manifest)
                .trim_start_matches("./")
                .to_owned(),
            summary: proj.reason.clone(),
            action: proj.next_step.clone(),
        });
    }

    for edge in edges {
        if edge.blocks_auto_wiring {
            gaps.push(AdoptionGap {
                category: "generated_or_dep_edge",
                severity: "medium",
                subject: format!("{} -> {}", edge.from, edge.to),
                summary: edge.summary.clone(),
                action: "Review the inferred edge, verify deterministic generation, route via `data`/`deps`, and add `[[materialize]]` before untracking generated copies manually.".to_owned(),
            });
        }
    }

    for check in ci_checks {
        if !check.covered_by_init {
            gaps.push(AdoptionGap {
                category: "ci_parity",
                severity: if check.category == "test" {
                    "high"
                } else {
                    "low"
                },
                subject: format!("{}:{} ({})", check.source_file, check.line, check.command),
                summary: format!(
                    "CI step `{}` in `{}` is not yet modeled by starter BUILD targets.",
                    check.command, check.dir
                ),
                action: check.suggestion.clone(),
            });
        }
    }

    for (src, msg) in ci_only_signals {
        gaps.push(AdoptionGap {
            category: "ci_environment",
            severity: "info",
            subject: src.clone(),
            summary: msg.clone(),
            action:
                "Keep CI-specific matrix or secret steps in CI workflows alongside `anneal verify`."
                    .to_owned(),
        });
    }

    for tool in tool_needs {
        if matches!(tool.kind, "toolchain_conflict" | "native_lib") {
            gaps.push(AdoptionGap {
                category: "toolchain",
                severity: "medium",
                subject: tool.source.clone(),
                summary: tool.detail.clone(),
                action: tool.snippet.clone().unwrap_or_else(|| {
                    "Resolve toolchain configuration in `anneal.toml`.".to_owned()
                }),
            });
        }
    }

    for svc in service_needs {
        gaps.push(AdoptionGap {
            category: "service",
            severity: "medium",
            subject: format!("{} ({})", svc.name, svc.source),
            summary: svc.summary.clone(),
            action: if let Some(preset) = svc.preset {
                format!(
                    "Wire `service(preset = \"{}\")` into integration tests and provision its toolchain (see docs/services.md).",
                    preset
                )
            } else {
                "Wire a pinned `service(...)` target or keep external-service integration tests in CI.".to_owned()
            },
        });
    }

    gaps
}

#[allow(clippy::too_many_arguments)]
fn build_next_steps(
    root: &Path,
    adopted: &[AdoptedTarget],
    skipped: &[SkippedProject],
    hints: &[DetectedToolchain],
    nix_manifest_active: bool,
    edges: &[InferredEdge],
    services: &[ServiceNeed],
    gaps: &[AdoptionGap],
) -> Vec<String> {
    let mut steps = Vec::new();
    let has_pnpm_workspace = adopted.iter().any(|t| t.rule == "pnpm_workspace");
    let non_pnpm_hints = hints
        .iter()
        .any(|h| !(has_pnpm_workspace && h.preset == "pnpm"));
    if non_pnpm_hints && !nix_manifest_active {
        steps.push(
            "Pin detected toolchains with `anneal init --pin-toolchains` (or run inside `nix develop`)."
                .to_owned(),
        );
    }
    if !adopted.is_empty() {
        steps.extend(
            gaps.iter()
                .filter(|gap| matches!(gap.category, "cargo_lock" | "pnpm_version"))
                .map(|gap| gap.action.clone()),
        );
        if !nix_manifest_active && !non_pnpm_hints {
            steps.push(
                "Check toolchain setup with `anneal toolchain doctor` (provision via `nix develop` or `anneal toolchain add <preset> <version>`, or pass `--host-toolchains` explicitly for local-only runs)."
                    .to_owned(),
            );
        }
        if adopted.len() == 1 {
            let target = &adopted[0];
            steps.push(format!(
                "Validate target and toolchains: `anneal doctor {}`",
                target.label
            ));
            steps.push(format!(
                "Run first managed verification: `{}`",
                target.verify_cmd
            ));
        } else {
            steps.push("Validate workspace configuration: `anneal doctor`".to_owned());
            for target in adopted {
                if target.rule == "pnpm_workspace" {
                    let pkg_dir = if target.dir == "." {
                        root.to_path_buf()
                    } else {
                        root.join(&target.dir)
                    };
                    if read_safe_text(&pkg_dir.join("package.json"), MAX_TEXT_READ_BYTES)
                        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                        .and_then(|v| {
                            v.get("packageManager")
                                .and_then(serde_json::Value::as_str)
                                .map(|pm| pm.starts_with("pnpm@"))
                        })
                        .unwrap_or(false)
                    {
                        steps.push(format!(
                            "Verify pinned pnpm version matches toolchain: `anneal doctor {}`",
                            target.label
                        ));
                    }
                }
            }
            steps.push(
                "Run managed verification on starter targets: `anneal verify --full`".to_owned(),
            );
        }
    } else {
        // Elevate concrete remediation steps from skipped root/top-level projects
        // ahead of the generic `anneal plan` fallback.
        let mut prioritized: Vec<&SkippedProject> = skipped.iter().collect();
        prioritized.sort_by_key(|p| {
            let depth = if p.dir == "." {
                0usize
            } else {
                p.dir.matches('/').count() + 1
            };
            (depth, p.dir.as_str(), p.manifest.as_str())
        });
        for proj in prioritized.into_iter().take(3) {
            if !proj.next_step.is_empty() && !steps.contains(&proj.next_step) {
                steps.push(proj.next_step.clone());
            }
        }
        steps.push(
            "Inspect native test commands with `anneal plan` and review skipped projects below."
                .to_owned(),
        );
    }
    if edges.iter().any(|e| e.blocks_auto_wiring) {
        steps.push(
            "Run `anneal audit` to review generated-file routing and manual out-of-Git migration steps."
                .to_owned(),
        );
    }
    if !services.is_empty() {
        steps.push(
            "Configure runtime `service(...)` targets for database/cache integration tests (see docs/services.md)."
                .to_owned(),
        );
    }
    if !gaps.is_empty() {
        steps.push(format!(
            "Address {} remaining adoption gap(s) incrementally without breaking existing builds.",
            gaps.len()
        ));
    }
    steps
}

// ---------------------------------------------------------------------------
// Console summary & Markdown report rendering
// ---------------------------------------------------------------------------

pub(super) fn render_console_summary(report: &AdoptionReport) -> Vec<String> {
    let mut lines = Vec::new();
    let uncovered_ci = report
        .ci_checks
        .iter()
        .filter(|c| !c.covered_by_init)
        .count();
    let covered_ci = report.ci_checks.len().saturating_sub(uncovered_ci);

    if !report.adopted_targets.is_empty()
        || !report.skipped_projects.is_empty()
        || !report.inferred_edges.is_empty()
        || !report.ci_checks.is_empty()
        || !report.service_needs.is_empty()
    {
        lines.push(format!(
            "adoption summary: {} starter target(s), {} skipped/unmodeled manifest(s), {} inferred edge(s), {} CI gap(s) ({} covered), {} service need(s), {} remaining gap(s)",
            report.adopted_targets.len(),
            report.skipped_projects.len(),
            report.inferred_edges.len(),
            uncovered_ci,
            covered_ci,
            report.service_needs.len(),
            report.remaining_gaps.len(),
        ));
    }

    for svc in report.service_needs.iter().take(4) {
        if let Some(preset) = svc.preset {
            lines.push(format!(
                "  service need: {} (built-in preset = \"{preset}\", from {})",
                svc.name, svc.source
            ));
        } else {
            lines.push(format!(
                "  service need: {} (custom service, from {})",
                svc.name, svc.source
            ));
        }
    }

    for tool in report
        .tool_needs
        .iter()
        .filter(|t| matches!(t.kind, "toolchain_conflict" | "native_lib"))
        .take(4)
    {
        lines.push(format!("  tool need ({}): {}", tool.kind, tool.detail));
    }

    lines
}

pub(super) fn render_markdown(report: &AdoptionReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Anneal Incremental Adoption Report");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "`anneal init` inspected the workspace without executing project scripts. Review the prerequisites below before running verification."
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "## Summary");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "- **Discovery scope:** {} director{} scanned (max depth {}{})",
        report.scanned_dirs,
        if report.scanned_dirs == 1 { "y" } else { "ies" },
        report.scan_depth,
        if report.scan_truncated {
            ", truncated"
        } else {
            ""
        }
    );
    let _ = writeln!(
        out,
        "- **Starter targets:** {}",
        report.adopted_targets.len()
    );
    let _ = writeln!(
        out,
        "- **Skipped / unmodeled manifests:** {}",
        report.skipped_projects.len()
    );
    let _ = writeln!(
        out,
        "- **Inferred dependency / generated edges:** {}",
        report.inferred_edges.len()
    );
    let uncovered_ci = report
        .ci_checks
        .iter()
        .filter(|c| !c.covered_by_init)
        .count();
    let _ = writeln!(
        out,
        "- **CI checks:** {} detected ({} covered by starter targets, {} remaining)",
        report.ci_checks.len(),
        report.ci_checks.len().saturating_sub(uncovered_ci),
        uncovered_ci
    );
    let _ = writeln!(
        out,
        "- **Runtime service needs:** {}",
        report.service_needs.len()
    );
    let _ = writeln!(
        out,
        "- **Remaining adoption gaps:** {}",
        report.remaining_gaps.len()
    );

    if !report.adopted_targets.is_empty() {
        let _ = writeln!(out, "\n## Starter Targets\n");
        let _ = writeln!(out, "| Target | Rule | File | Status | Verify |");
        let _ = writeln!(out, "| --- | --- | --- | --- | --- |");
        for t in &report.adopted_targets {
            let _ = writeln!(
                out,
                "| `{}` | `{}` | `{}` | {} | `{}` |",
                t.label, t.rule, t.build_file, t.status, t.verify_cmd
            );
        }
    }

    if !report.skipped_projects.is_empty() {
        let _ = writeln!(out, "\n## Skipped and Unmodeled Manifests\n");
        for p in &report.skipped_projects {
            let _ = writeln!(
                out,
                "- **`{}/{}`** ({}): {}\n  - Next step: {}",
                p.dir, p.manifest, p.ecosystem, p.reason, p.next_step
            );
        }
    }

    if !report.inferred_edges.is_empty() {
        let _ = writeln!(out, "\n## Inferred Dependency and Generated Edges\n");
        for e in &report.inferred_edges {
            let _ = writeln!(
                out,
                "- **[{} / {}] `{}` -> `{}`** (`{}`): {}",
                e.basis, e.kind, e.from, e.to, e.artifact, e.summary
            );
            if let Some(snippet) = &e.snippet {
                let _ = writeln!(out, "\n```python\n{snippet}\n```\n");
            }
        }
    }

    if !report.ci_checks.is_empty() {
        let _ = writeln!(out, "\n## CI and Task-Runner Coverage\n");
        let _ = writeln!(
            out,
            "| Source | Dir | Command | Category | Covered | Guidance |"
        );
        let _ = writeln!(out, "| --- | --- | --- | --- | --- | --- |");
        for c in &report.ci_checks {
            let _ = writeln!(
                out,
                "| `{}:{}` | `{}` | `{}` | {} | {} | {} |",
                c.source_file,
                c.line,
                c.dir,
                c.command,
                c.category,
                if c.covered_by_init { "yes" } else { "no" },
                c.suggestion
            );
        }
    }

    if !report.tool_needs.is_empty() {
        let _ = writeln!(out, "\n## Toolchain and Native Library Needs\n");
        for t in &report.tool_needs {
            let _ = writeln!(
                out,
                "- **[{}]** `{}` ({}): {}",
                t.kind, t.name, t.source, t.detail
            );
            if let Some(s) = &t.snippet {
                let _ = writeln!(out, "  - Suggested config/command: `{s}`");
            }
        }
    }

    if !report.service_needs.is_empty() {
        let _ = writeln!(out, "\n## Runtime Service and Environment Needs\n");
        for s in &report.service_needs {
            let _ = writeln!(out, "### `{}` (from `{}`)\n", s.name, s.source);
            let _ = writeln!(out, "{}\n", s.summary);
            if !s.env_vars.is_empty() {
                let _ = writeln!(
                    out,
                    "Environment keys observed (values never read): {}\n",
                    s.env_vars
                        .iter()
                        .map(|k| format!("`{k}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            let _ = writeln!(out, "```python\n{}\n```\n", s.snippet);
        }
    }

    if !report.remaining_gaps.is_empty() {
        let _ = writeln!(out, "\n## Remaining Gaps\n");
        for g in &report.remaining_gaps {
            let _ = writeln!(
                out,
                "- **[{} / {}] `{}`**: {} — {}",
                g.severity, g.category, g.subject, g.summary, g.action
            );
        }
    }

    if !report.next_steps.is_empty() {
        let _ = writeln!(out, "\n## Recommended Next Steps\n");
        for (idx, step) in report.next_steps.iter().enumerate() {
            let _ = writeln!(out, "{}. {step}", idx + 1);
        }
    }

    out
}

// ---------------------------------------------------------------------------
// Symlink-safe I/O and path helpers
// ---------------------------------------------------------------------------

fn safe_file_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

fn safe_dir_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

fn read_safe_text(path: &Path, limit: usize) -> Option<String> {
    if !safe_file_exists(path) {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(limit as u64).read_to_end(&mut buf).ok()?;
    String::from_utf8(buf).ok()
}

fn dir_has_extension(dir: &Path, ext: &str) -> bool {
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    for entry in rd.take(256).flatten() {
        if entry.file_type().is_ok_and(|ft| ft.is_file())
            && entry
                .path()
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case(ext))
        {
            return true;
        }
    }
    false
}

fn clean_yaml_scalar(raw: &str) -> &str {
    raw.trim().trim_matches(['\'', '"'])
}

fn normalize_dir_label(raw: &str) -> String {
    let cleaned = raw.trim().trim_matches('/');
    if cleaned.is_empty() || cleaned == "." {
        return ".".to_owned();
    }
    let mut parts = Vec::new();
    for comp in Path::new(cleaned).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(s) => {
                if let Some(s) = s.to_str() {
                    parts.push(s.to_owned());
                }
            }
            Component::ParentDir => {
                parts.pop();
            }
            Component::RootDir | Component::Prefix(_) => return "<dynamic>".to_owned(),
        }
    }
    if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

fn join_dir_label(base: &str, sub: &str) -> String {
    if base == "." || base.is_empty() {
        normalize_dir_label(sub)
    } else {
        normalize_dir_label(&format!("{base}/{sub}"))
    }
}

/// Validate a `--report` output path: must be clean, workspace-relative,
/// non-empty, and contain no parent traversal or symlinks along existing components.
pub(super) fn validate_report_path(root: &Path, raw: &Path) -> Result<PathBuf, String> {
    if raw.as_os_str().is_empty() {
        return Err("--report path must not be empty".to_owned());
    }
    if raw.is_absolute() {
        return Err(format!(
            "--report path `{}` must be relative to the workspace root",
            raw.display()
        ));
    }
    let mut clean = PathBuf::new();
    for comp in raw.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => clean.push(seg),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "--report path `{}` must stay inside the workspace root",
                    raw.display()
                ));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err("--report path must name a file inside the workspace".to_owned());
    }
    let mut cur = root.to_path_buf();
    for comp in clean.components() {
        cur.push(comp);
        if let Ok(meta) = fs::symlink_metadata(&cur) {
            if meta.is_symlink() {
                return Err(format!(
                    "refusing to write report through symlink `{}`",
                    clean.display()
                ));
            }
        }
    }
    Ok(clean)
}
