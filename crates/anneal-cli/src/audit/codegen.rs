//! Heuristic detection of unmodeled OpenAPI / SDK generators and
//! tracked files carrying generated-file header banners.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::Value;

use crate::init::adoption::{
    discover_generated_imports, extract_openapi_output_dir, infer_producer_hint, DiscoveryInput,
    GeneratedArtifact, GeneratedImportLink,
};

use super::graph::{preview_list, GraphContext};
use super::scan::{
    display_dir, is_binary, join_rel, read_bounded_text, DirSafetyCache, WorkspaceScan,
    MAX_HEADER_BYTES, MAX_MANIFEST_BYTES,
};
use super::{Basis, Finding, Proposal, Severity};

const OPENAPI_TOOLS: &[&str] = &[
    "@hey-api/openapi-ts",
    "openapi-ts",
    "openapi-typescript",
    "@openapitools/openapi-generator-cli",
    "openapi-generator-cli",
    "openapi-generator",
    "orval",
    "swagger-typescript-api",
    "openapi-python-client",
    "datamodel-code-generator",
    "datamodel-codegen",
    "oapi-codegen",
    "kiota",
    "@fern-api/",
    "speakeasy",
    "swagger-codegen",
];

pub(super) fn looks_like_openapi_token(lower: &str) -> bool {
    lower.contains("openapi")
        || lower.contains("swagger")
        || lower.contains("generate-client")
        || lower.contains("generate:client")
        || lower.contains("gen-client")
        || lower.contains("gen:client")
        || lower.contains("orval")
        || lower.contains("kiota")
        || lower.contains("oapi-codegen")
        || lower.contains("datamodel-codegen")
        || lower.contains(".openapi()")
}

pub(super) fn audit_codegen(
    root: &Path,
    ctx: &GraphContext,
    scan: &WorkspaceScan,
    heuristics: &mut Vec<Finding>,
    proposals: &mut Vec<Proposal>,
) {
    let openapi_ctx = audit_openapi_generators(root, ctx, scan, heuristics, proposals);
    let header_matches = audit_tracked_generated_headers(root, ctx, scan, heuristics, proposals);
    audit_generated_source_imports(
        root,
        ctx,
        scan,
        &openapi_ctx,
        &header_matches,
        heuristics,
        proposals,
    );
}

#[derive(Default)]
struct OpenApiDiscoveryContext {
    has_fastapi: bool,
    output_dirs: BTreeMap<String, String>,
}

// ---------------------------------------------------------------------------
// OpenAPI / SDK generators
// ---------------------------------------------------------------------------

#[derive(Default)]
struct OpenApiGroup {
    configs: BTreeSet<String>,
    specs: BTreeSet<String>,
    scripts: BTreeSet<String>,
    tools: BTreeSet<String>,
    export_scripts: BTreeSet<String>,
}

impl OpenApiGroup {
    fn is_empty(&self) -> bool {
        self.configs.is_empty()
            && self.specs.is_empty()
            && self.scripts.is_empty()
            && self.tools.is_empty()
            && self.export_scripts.is_empty()
    }
}

fn audit_openapi_generators(
    root: &Path,
    ctx: &GraphContext,
    scan: &WorkspaceScan,
    heuristics: &mut Vec<Finding>,
    proposals: &mut Vec<Proposal>,
) -> OpenApiDiscoveryContext {
    let mut groups: BTreeMap<String, OpenApiGroup> = BTreeMap::new();
    let mut output_dirs: BTreeMap<String, String> = BTreeMap::new();

    // 1. OpenAPI / SDK config files.
    for cfg in &scan.openapi_configs {
        let dir = parent_dir(cfg);
        groups.entry(dir).or_default().configs.insert(cfg.clone());
        if let Some(out_dir) = extract_openapi_output_dir(root, cfg) {
            output_dirs.insert(out_dir, cfg.clone());
        }
    }

    // 2. OpenAPI spec files confirmed by content keys (`openapi` / `swagger`).
    for spec in &scan.openapi_specs {
        if let Some(text) = read_bounded_text(root, spec, 4096) {
            let lower = text.to_ascii_lowercase();
            if lower.contains("\"openapi\"")
                || lower.contains("openapi:")
                || lower.contains("\"swagger\"")
                || lower.contains("swagger:")
            {
                let dir = parent_dir(spec);
                groups.entry(dir).or_default().specs.insert(spec.clone());
            }
        }
    }

    // 3. `package.json` scripts and dependencies referencing OpenAPI/SDK tools.
    for dir in &scan.package_json_dirs {
        let pkg_rel = join_rel(dir, "package.json");
        let Some(text) = read_bounded_text(root, &pkg_rel, MAX_MANIFEST_BYTES) else {
            continue;
        };
        let Ok(pkg) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let mut found_tools = Vec::new();
        for section in ["dependencies", "devDependencies"] {
            if let Some(obj) = pkg.get(section).and_then(Value::as_object) {
                for dep_name in obj.keys() {
                    let lower = dep_name.to_ascii_lowercase();
                    if OPENAPI_TOOLS
                        .iter()
                        .any(|t| lower == *t || lower.starts_with(t))
                    {
                        found_tools.push(dep_name.clone());
                    }
                }
            }
        }
        let mut found_scripts = Vec::new();
        if let Some(scripts) = pkg.get("scripts").and_then(Value::as_object) {
            for (name, val) in scripts {
                let Some(cmd) = val.as_str() else {
                    continue;
                };
                let lower_name = name.to_ascii_lowercase();
                let lower_cmd = cmd.to_ascii_lowercase();
                if looks_like_openapi_token(&lower_name) || looks_like_openapi_token(&lower_cmd) {
                    found_scripts.push(format!("{pkg_rel} script `{name}`"));
                }
            }
        }
        if !found_tools.is_empty() || !found_scripts.is_empty() {
            let g = groups.entry(dir.clone()).or_default();
            g.tools.extend(found_tools);
            g.scripts.extend(found_scripts);
        }
    }

    // 4. `pyproject.toml` OpenAPI generator dependencies and generator scripts calling `.openapi()`.
    let mut has_fastapi = false;
    for dir in &scan.pyproject_dirs {
        let py_rel = join_rel(dir, "pyproject.toml");
        let Some(text) = read_bounded_text(root, &py_rel, MAX_MANIFEST_BYTES) else {
            continue;
        };
        let lower = text.to_ascii_lowercase();
        if lower.contains("fastapi") {
            has_fastapi = true;
        }
        for tool in ["openapi-python-client", "datamodel-code-generator"] {
            if lower.contains(tool) {
                groups
                    .entry(dir.clone())
                    .or_default()
                    .tools
                    .insert(tool.to_owned());
            }
        }
    }

    for script in &scan.generator_scripts {
        let lower_path = script.to_ascii_lowercase();
        let snippet = read_bounded_text(root, script, 8192).unwrap_or_default();
        let lower_body = snippet.to_ascii_lowercase();
        if looks_like_openapi_token(&lower_path) || looks_like_openapi_token(&lower_body) {
            let dir = parent_dir(script);
            groups
                .entry(dir)
                .or_default()
                .export_scripts
                .insert(script.clone());
        }
    }

    // Evaluate each discovered group against the Anneal target graph and `[[verify.native]]`.
    for (dir, group) in groups {
        if group.is_empty() {
            continue;
        }
        // Only treat a standalone spec without any config/tool/script as an OpenAPI generator
        // if there is at least one config, tool, script, or export script in the group (or FastAPI).
        let has_generator_signal = !group.configs.is_empty()
            || !group.tools.is_empty()
            || !group.scripts.is_empty()
            || !group.export_scripts.is_empty();
        if !has_generator_signal && !has_fastapi {
            continue;
        }

        // Check whether any config, script, or openapi token in this group is already modeled.
        let modeled = group
            .configs
            .iter()
            .any(|c| ctx.graph_mentions(Some(&dir), c) || ctx.graph_mentions(None, c))
            || group
                .export_scripts
                .iter()
                .any(|s| ctx.graph_mentions(None, s))
            || group.scripts.iter().any(|s| {
                s.split('`')
                    .nth(1)
                    .is_some_and(|name| ctx.graph_mentions(Some(&dir), name))
            })
            || ctx.has_native_check_in_dir(&dir, |argv| {
                argv.iter()
                    .any(|a| looks_like_openapi_token(&a.to_ascii_lowercase()))
            });
        if modeled {
            continue;
        }

        let loc = display_dir(&dir);
        let mut evidence = Vec::new();
        if !group.configs.is_empty() {
            let items: Vec<String> = group.configs.iter().cloned().collect();
            evidence.push(format!("generator config(s): {}", preview_list(&items, 4)));
        }
        if !group.tools.is_empty() {
            let items: Vec<String> = group.tools.iter().cloned().collect();
            evidence.push(format!("generator package(s): {}", preview_list(&items, 4)));
        }
        if !group.scripts.is_empty() {
            let items: Vec<String> = group.scripts.iter().cloned().collect();
            evidence.push(format!("package script(s): {}", preview_list(&items, 4)));
        }
        if !group.export_scripts.is_empty() {
            let items: Vec<String> = group.export_scripts.iter().cloned().collect();
            evidence.push(format!(
                "generator/export script(s): {}",
                preview_list(&items, 4)
            ));
        }
        if !group.specs.is_empty() {
            let items: Vec<String> = group.specs.iter().cloned().collect();
            evidence.push(format!("OpenAPI spec(s): {}", preview_list(&items, 4)));
        }
        if has_fastapi {
            evidence.push(
                "FastAPI backend detected; schema export may require the live Python app environment"
                    .to_owned(),
            );
        }

        let suggestion = if has_fastapi || !group.export_scripts.is_empty() {
            format!(
                "OpenAPI SDK generation in `{loc}` is outside the Anneal graph. Export the real app schema with `python_workspace` using `generate` and `outs`. Route it to a client generator with `data`, then route the generated tree to type checks and behavioral tests. Keep generated files out of Git."
            )
        } else {
            format!(
                "Model OpenAPI/SDK generation in `{loc}` as a deterministic `genrule` (or `npm_workspace`/`pnpm_workspace` build script) and route generated outputs via `deps`/`data`, or add a `[[verify.native]]` regeneration check."
            )
        };

        heuristics.push(Finding {
            code: "unmodeled_openapi_generator",
            basis: Basis::Heuristic,
            severity: Severity::High,
            subject: loc.to_owned(),
            summary: format!(
                "OpenAPI / SDK code generator detected in `{loc}` with no matching Anneal target or [[verify.native]] check"
            ),
            evidence,
            suggestion,
        });
        proposals.push(Proposal {
            basis: Basis::Heuristic,
            kind: "model_openapi_generator",
            subject: loc.to_owned(),
            summary: format!(
                "Model or verify OpenAPI/SDK codegen in `{loc}` so schema/client drift cannot pass verification unnoticed"
            ),
            commands: vec!["anneal rules genrule --examples".to_owned()],
        });
    }

    OpenApiDiscoveryContext {
        has_fastapi,
        output_dirs,
    }
}

// ---------------------------------------------------------------------------
// Tracked generated file headers
// ---------------------------------------------------------------------------

struct HeaderMatch {
    path: String,
    marker_line: String,
}

fn audit_tracked_generated_headers(
    root: &Path,
    ctx: &GraphContext,
    scan: &WorkspaceScan,
    heuristics: &mut Vec<Finding>,
    proposals: &mut Vec<Proposal>,
) -> Vec<HeaderMatch> {
    let mut all_matches: Vec<HeaderMatch> = Vec::new();
    let mut by_dir: BTreeMap<String, Vec<HeaderMatch>> = BTreeMap::new();

    let mut dir_cache = DirSafetyCache::default();
    let mut buf = [0u8; MAX_HEADER_BYTES];
    for rel in &scan.header_candidates {
        // Declared generated paths already produce an exact FACT finding in `graph.rs`.
        if ctx.is_declared_generated_path(rel) {
            continue;
        }
        let Some(n) = dir_cache.read_prefix_into(root, rel, &mut buf) else {
            continue;
        };
        let bytes = &buf[..n];
        if bytes.is_empty() || is_binary(bytes) {
            continue;
        }
        let text = String::from_utf8_lossy(bytes);
        if let Some(marker_line) = detect_generated_header(&text) {
            let dir = parent_dir(rel);
            all_matches.push(HeaderMatch {
                path: rel.clone(),
                marker_line: marker_line.clone(),
            });
            by_dir.entry(dir).or_default().push(HeaderMatch {
                path: rel.clone(),
                marker_line,
            });
        }
    }

    let tracked_label = if scan.git.in_repo {
        "tracked"
    } else {
        "workspace (Git unavailable)"
    };

    for (dir, matches) in by_dir {
        let loc = display_dir(&dir);
        let sample_paths: Vec<String> = matches.iter().map(|m| m.path.clone()).collect();
        let sample_header = matches[0].marker_line.clone();
        let subject = if matches.len() == 1 {
            matches[0].path.clone()
        } else {
            format!("{loc}/")
        };

        let mut evidence = vec![
            format!(
                "{} {tracked_label} file(s) with generated-file header(s): {}",
                matches.len(),
                preview_list(&sample_paths, 4)
            ),
            format!("sample header in `{}`: {}", matches[0].path, sample_header),
        ];

        // Check whether the enclosing directory corresponds to a configured or native consumer
        // that lacks a declared generated route for these files.
        let enclosing_pkg_targets: Vec<String> = ctx
            .graph
            .targets()
            .filter(|d| {
                let pkg = d.label.package();
                !matches!(d.kind.as_str(), "filegroup" | "alias")
                    && (pkg.is_empty() || dir == pkg || dir.starts_with(&format!("{pkg}/")))
            })
            .map(|d| d.label.base().to_string())
            .collect();
        if !enclosing_pkg_targets.is_empty() {
            evidence.push(format!(
                "no declared `deps`/`data` route covers these files for enclosing target(s): {}",
                preview_list(&enclosing_pkg_targets, 3)
            ));
        } else {
            evidence.push("no Anneal generator route covers these files".to_owned());
        }

        heuristics.push(Finding {
            code: "tracked_generated_header",
            basis: Basis::Heuristic,
            severity: Severity::Medium,
            subject: subject.clone(),
            summary: format!(
                "{} {tracked_label} file(s) in `{loc}` carry generated-file header markers and are not modeled as Anneal generated routes",
                matches.len()
            ),
            evidence,
            suggestion: format!(
                "Confirm whether `{subject}` is generated. If so, model its generator in Anneal, route outputs to consumers via `deps`/`data`, omit them from `srcs`, and move them out of Git with `.gitignore` + `[[materialize]]` + `anneal setup` (or use `[[materialize]] tracked = [...]` only if upstream requires committed copies)."
            ),
        });
        proposals.push(Proposal {
            basis: Basis::Heuristic,
            kind: "model_tracked_generated_files",
            subject,
            summary: format!(
                "Review {} {tracked_label} generated file(s) in `{loc}` for generator modeling and Git removal",
                matches.len()
            ),
            commands: vec!["anneal rules genrule --examples".to_owned()],
        });
    }

    all_matches
}

// ---------------------------------------------------------------------------
// Cross-language static source imports into generated files & migration proposals
// ---------------------------------------------------------------------------

fn audit_generated_source_imports(
    root: &Path,
    ctx: &GraphContext,
    scan: &WorkspaceScan,
    openapi_ctx: &OpenApiDiscoveryContext,
    header_matches: &[HeaderMatch],
    heuristics: &mut Vec<Finding>,
    proposals: &mut Vec<Proposal>,
) {
    let proto_files: Vec<String> = scan
        .header_candidates
        .iter()
        .filter(|p| p.ends_with(".proto"))
        .cloned()
        .collect();
    let nickel_files: Vec<String> = scan
        .header_candidates
        .iter()
        .filter(|p| p.ends_with(".ncl"))
        .cloned()
        .collect();

    let mut artifacts = Vec::new();
    let mut seen_paths = BTreeSet::new();

    // 1. Header-detected generated files (not yet declared as Anneal generated routes).
    for m in header_matches {
        if !seen_paths.insert(m.path.clone()) {
            continue;
        }
        let tracked_in_git = scan.git.in_repo && scan.git.tracked_files.contains(&m.path);
        let openapi_cfg = openapi_ctx
            .output_dirs
            .iter()
            .find(|(out_dir, _)| m.path == **out_dir || m.path.starts_with(&format!("{out_dir}/")))
            .map(|(_, cfg)| cfg.as_str());
        let (producer_hint, producer_language) = infer_producer_hint(
            &m.path,
            Some(&m.marker_line),
            openapi_cfg,
            openapi_ctx.has_fastapi,
            &scan.openapi_configs,
            &proto_files,
            &nickel_files,
        );
        artifacts.push(GeneratedArtifact {
            path: m.path.clone(),
            dir: parent_dir(&m.path),
            is_declared: false,
            tracked_in_git,
            header_marker: Some(m.marker_line.clone()),
            producer_hint,
            producer_language,
        });
    }

    // 2. Files residing inside statically parsed OpenAPI generator output directories.
    for rel in &scan.header_candidates {
        if seen_paths.contains(rel) || ctx.is_declared_generated_path(rel) {
            continue;
        }
        let Some((_, cfg)) = openapi_ctx
            .output_dirs
            .iter()
            .find(|(out_dir, _)| rel == *out_dir || rel.starts_with(&format!("{out_dir}/")))
        else {
            continue;
        };
        seen_paths.insert(rel.clone());
        let tracked_in_git = scan.git.in_repo && scan.git.tracked_files.contains(rel);
        let (producer_hint, producer_language) = infer_producer_hint(
            rel,
            None,
            Some(cfg),
            openapi_ctx.has_fastapi,
            &scan.openapi_configs,
            &proto_files,
            &nickel_files,
        );
        artifacts.push(GeneratedArtifact {
            path: rel.clone(),
            dir: parent_dir(rel),
            is_declared: false,
            tracked_in_git,
            header_marker: None,
            producer_hint,
            producer_language,
        });
    }

    // 3. Declared generated paths (checked only for unrouted consumers importing them;
    //    never duplicates `tracked_generated_header`).
    for rel in &ctx.declared_generated_paths {
        if seen_paths.insert(rel.clone()) {
            let tracked_in_git = scan.git.in_repo && scan.git.tracked_files.contains(rel);
            let producer_hint = ctx
                .routes
                .iter()
                .find(|r| r.workspace_path == *rel)
                .and_then(|r| r.producer.clone())
                .or_else(|| {
                    ctx.direct_outputs
                        .iter()
                        .find(|o| o.workspace_path == *rel)
                        .map(|o| o.producer.clone())
                });
            artifacts.push(GeneratedArtifact {
                path: rel.clone(),
                dir: parent_dir(rel),
                is_declared: true,
                tracked_in_git,
                header_marker: None,
                producer_hint,
                producer_language: None,
            });
        }
    }

    if artifacts.is_empty() {
        return;
    }

    let mut routed_consumer_paths = BTreeSet::new();
    for route in &ctx.routes {
        routed_consumer_paths.insert((route.consumer.clone(), route.workspace_path.clone()));
    }

    let discovery = discover_generated_imports(&DiscoveryInput {
        root,
        artifacts: &artifacts,
        candidate_source_files: &scan.header_candidates,
        graph: Some(&ctx.graph),
        consumer_hints: &[],
        routed_consumer_paths: &routed_consumer_paths,
        cargo_dirs: &scan.cargo_dirs,
        package_json_dirs: &scan.package_json_dirs,
        pyproject_dirs: &scan.pyproject_dirs,
    });

    // Group unrouted import links by `(generated_group, consumer_target)`.
    let mut grouped_links: BTreeMap<(String, String), Vec<&GeneratedImportLink>> = BTreeMap::new();
    for link in &discovery.links {
        if link.already_routed {
            continue;
        }
        let gen_dir = parent_dir(&link.generated_file);
        let group_key = if gen_dir.is_empty() {
            link.generated_file.clone()
        } else {
            format!("{gen_dir}/")
        };
        grouped_links
            .entry((group_key, link.consumer_target.clone()))
            .or_default()
            .push(link);
    }

    for ((group_subject, consumer_target), links) in grouped_links {
        let first = links[0];
        let any_cross_lang = links.iter().any(|l| l.cross_language);
        let code = if any_cross_lang {
            "cross_language_generated_import"
        } else {
            "unrouted_generated_import"
        };

        let mut source_files: Vec<String> = links.iter().map(|l| l.source_file.clone()).collect();
        source_files.sort();
        source_files.dedup();

        let mut link_samples: Vec<String> = links
            .iter()
            .map(|l| {
                format!(
                    "{} [{}] imports `{}` -> `{}`",
                    l.source_file, l.source_language, l.import_specifier, l.generated_file
                )
            })
            .collect();
        link_samples.sort();
        link_samples.dedup();

        let mut langs = BTreeSet::new();
        if let Some(pl) = &first.producer_language {
            langs.insert(pl.clone());
        }
        for l in &links {
            langs.insert(l.source_language.clone());
            langs.insert(l.generated_language.clone());
        }
        let lang_list: Vec<String> = langs.into_iter().collect();

        let mut evidence = vec![format!(
            "static import(s): {}",
            preview_list(&link_samples, 3)
        )];
        if let Some(hint) = &first.producer_hint {
            evidence.push(format!("producer hint: `{hint}`"));
        }
        let dest_note = match &first.route_destination {
            Some(dest) => format!(
                "inferred consumer `{consumer_target}` ({}) via `{} = {{<producer>: \"{dest}\"}}`",
                first.consumer_rule, first.route_attr
            ),
            None => format!(
                "inferred consumer `{consumer_target}` ({}) is outside generated path `{group_subject}` (use a shared package root or consumer-local route)",
                first.consumer_rule
            ),
        };
        evidence.push(dest_note);
        if links.iter().any(|l| l.tracked_in_git) {
            evidence.push(
                "imported generated file(s) are tracked in Git (Anneal never untracks or deletes files automatically)"
                    .to_owned(),
            );
        }

        let summary = if any_cross_lang {
            format!(
                "{} source file(s) in `{}` import generated `{group_subject}` across languages ({}) without a declared Anneal route",
                source_files.len(),
                first.consumer_dir,
                lang_list.join(" / ")
            )
        } else {
            format!(
                "{} source file(s) in `{}` import generated `{group_subject}` without a declared Anneal route",
                source_files.len(),
                first.consumer_dir
            )
        };

        let matching_mig = discovery.migrations.iter().find(|m| {
            m.generated_path == group_subject
                || format!("{}/", parent_dir(&m.generated_path)) == group_subject
        });
        let suggestion = if let Some(mig) = matching_mig {
            let route_part = match &mig.route_destination {
                Some(dest) => format!(
                    "Model producer `{}` and route it into `{}` via `{} = {{\"{}\": \"{}\"}}` (omit generated paths from `srcs`)",
                    mig.producer_target_proposal,
                    mig.consumer_target,
                    mig.route_attr,
                    mig.producer_target_proposal,
                    dest
                ),
                None => format!(
                    "Model producer `{}` and route it into `{}` via `{}` from a common ancestor package",
                    mig.producer_target_proposal, mig.consumer_target, mig.route_attr
                ),
            };
            if mig.tracked_in_git {
                format!(
                    "{route_part}. To migrate out of Git safely without automatic deletion: add `{}` to `.gitignore`, add `[[materialize]] target = \"{}\"` to `anneal.toml`, verify parity, then manually remove tracked copies with `git rm` and run `anneal setup`.",
                    mig.gitignore_entry, mig.consumer_target
                )
            } else {
                format!(
                    "{route_part}. Add `{}` to `.gitignore`, register `[[materialize]] target = \"{}\"` in `anneal.toml`, and run `anneal setup` for native tools.",
                    mig.gitignore_entry, mig.consumer_target
                )
            }
        } else {
            format!(
                "Model the generator producing `{group_subject}`, route outputs into `{consumer_target}` via `{}`, and prepare native copies with `[[materialize]]` + `anneal setup`.",
                first.route_attr
            )
        };

        heuristics.push(Finding {
            code,
            basis: Basis::Heuristic,
            severity: Severity::Medium,
            subject: group_subject,
            summary,
            evidence,
            suggestion,
        });
    }

    // Emit concrete producer/consumer routing and non-destructive out-of-Git
    // migration proposals for unmodeled generated groups that have importers.
    for mig in &discovery.migrations {
        if mig.importing_files.is_empty() {
            continue;
        }
        let route_desc = match &mig.route_destination {
            Some(dest) => format!(
                "{} = {{\"{}\": \"{}\"}}",
                mig.route_attr, mig.producer_target_proposal, dest
            ),
            None => format!("{} -> {}", mig.route_attr, mig.generated_path),
        };
        proposals.push(Proposal {
            basis: Basis::Heuristic,
            kind: "wire_generated_route",
            subject: mig.generated_path.clone(),
            summary: format!(
                "Wire `{}` into `{}` ({}) via `{route_desc}` (imported by {})",
                mig.producer_target_proposal,
                mig.consumer_target,
                mig.consumer_rule,
                preview_list(&mig.importing_files, 3)
            ),
            commands: vec![
                "anneal rules genrule --examples".to_owned(),
                format!("anneal rules {} --examples", mig.consumer_rule),
            ],
        });

        if mig.tracked_in_git && mig.basis == "heuristic" {
            let rm_cmd = if mig.is_directory {
                format!(
                    "git rm -r -- {}  # manual only after verifying generator output",
                    mig.generated_path.trim_end_matches('/')
                )
            } else {
                format!(
                    "git rm -- {}  # manual only after verifying generator output",
                    mig.generated_path
                )
            };
            proposals.push(Proposal {
                basis: Basis::Heuristic,
                kind: "migrate_generated_out_of_git",
                subject: mig.generated_path.clone(),
                summary: format!(
                    "Migrate tracked generated `{}` out of Git (add `{}` to .gitignore, wire `{}` + [[materialize]], then manually untrack; Anneal never deletes files)",
                    mig.generated_path, mig.gitignore_entry, mig.consumer_target
                ),
                commands: vec![
                    rm_cmd,
                    "anneal verify --full".to_owned(),
                    "anneal setup".to_owned(),
                ],
            });
        }
    }
}

/// Where the generic "generated by"/"generated from" phrases may match inside a
/// banner comment. Explicit markers (`@generated`, "do not edit", ...) always
/// match anywhere in the comment line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GenericMarkers {
    /// `audit`: any comment banner line mentioning the phrase.
    Anywhere,
    /// `init` adoption: only a comment that starts with the phrase, so prose in
    /// module docs ("methods generated by a macro") stays hand-written.
    Leading,
}

/// Inspect the top lines of a text file for generated-file header banners
/// using `audit`'s policy.
pub(super) fn detect_generated_header(text: &str) -> Option<String> {
    detect_generated_header_with(text, GenericMarkers::Anywhere)
}

/// Shared generated-file header detector. Requires the matching line to be a
/// comment/banner line so source code that inspects or tests marker strings is
/// not misclassified.
pub(crate) fn detect_generated_header_with(text: &str, generic: GenericMarkers) -> Option<String> {
    let mut in_block_comment = false;
    for raw_line in text.lines().take(20) {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let is_comment = in_block_comment
            || line.starts_with("//")
            || line.starts_with("/*")
            || line.starts_with('*')
            || line.starts_with('#')
            || line.starts_with("--")
            || line.starts_with("<!--")
            || line.starts_with(";;")
            || line.starts_with("; ")
            || line.starts_with("\"\"\"")
            || line.starts_with("'''")
            || (generic == GenericMarkers::Anywhere
                && line.to_ascii_uppercase().starts_with("REM "));

        if line.starts_with("/*") && !line.contains("*/") {
            in_block_comment = true;
        }
        if in_block_comment && line.contains("*/") {
            in_block_comment = false;
        }

        if !is_comment {
            // A banner inside a function can describe a generated region
            // in hand-maintained source (for example an Alembic migration).
            break;
        }

        let lower = line.to_ascii_lowercase();
        let generic_hit = |phrase: &str| match generic {
            GenericMarkers::Anywhere => lower.contains(phrase),
            GenericMarkers::Leading => lower
                .trim_start_matches(|c: char| !c.is_ascii_alphanumeric())
                .starts_with(phrase),
        };
        let matched = (lower.contains("@generated") && !lower.contains("@not-generated"))
            || lower.contains("do not edit")
            || lower.contains("do not modify")
            || lower.contains("don't edit")
            || lower.contains("do not hand-edit")
            || lower.contains("auto-generated")
            || lower.contains("autogenerated")
            || lower.contains("automatically generated")
            || lower.contains("this file is generated")
            || lower.contains("this file was generated")
            || lower.contains("code generated by")
            || generic_hit("generated by ")
            || generic_hit("generated from ")
            || lower.contains("machine generated")
            || lower.contains("machine-generated");
        if matched {
            let trimmed: String = line.chars().take(120).collect();
            return Some(trimmed);
        }
    }
    None
}

pub(crate) fn parent_dir(rel: &str) -> String {
    match rel.rsplit_once('/') {
        Some((dir, _)) => dir.to_owned(),
        None => String::new(),
    }
}
