//! Bounded, symlink-safe, zero-execution static discovery of cross-language
//! source imports into generated files, plus concrete producer/consumer and
//! out-of-Git migration proposals.
//!
//! Shared between `anneal audit` (`audit::codegen`) and `anneal init`
//! (`init::guided` / `init --dry-run --json`) so both report consistent,
//! actionable proposals without ever untracking, deleting, or executing code.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};

use anneal_loader::{load_workspace, TargetDecl, TargetGraph};
use anneal_rules::builtin_rules;
use serde::Serialize;

use crate::audit::{
    detect_generated_header_with, display_dir, is_excluded_source_path, is_openapi_config_name,
    join_rel, normalize_rel, parent_dir, read_bounded_text, read_prefix_bytes, safe_regular_file,
    sort_dedup_all, walk_bounded, GenericMarkers, GitState, WalkLimits,
};

pub(crate) const MAX_IMPORT_SCAN_FILES: usize = 512;
pub(crate) const MAX_IMPORT_READ_BYTES: usize = 16 * 1024;
pub(crate) const MAX_IMPORTS_PER_FILE: usize = 64;
pub(crate) const MAX_TOTAL_IMPORT_LINKS: usize = 256;

/// `init` walks a smaller budget than `audit` because it runs on every
/// adoption pass; traversal rules are shared with `audit::scan`.
const INIT_WALK_LIMITS: WalkLimits = WalkLimits {
    max_depth: 6,
    max_dirs: 256,
    max_files: 2048,
    max_dir_entries: 512,
};
const MAX_HEADER_READ_BYTES: usize = 2048;

/// Metadata about a discovered or declared generated file in the workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GeneratedArtifact {
    pub path: String,
    pub dir: String,
    pub is_declared: bool,
    pub tracked_in_git: bool,
    pub header_marker: Option<String>,
    pub producer_hint: Option<String>,
    pub producer_language: Option<String>,
}

/// Hint about a known or proposed target in the workspace (from an existing
/// `TargetGraph` or from `anneal init`'s planned starter targets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConsumerTargetHint {
    pub package: String,
    pub label: String,
    pub rule: String,
}

/// A statically discovered source import/include targeting a generated file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GeneratedImportLink {
    pub source_file: String,
    pub source_language: String,
    pub import_specifier: String,
    pub generated_file: String,
    pub generated_language: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub producer_hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub producer_language: Option<String>,
    pub cross_language: bool,
    pub consumer_dir: String,
    pub consumer_target: String,
    pub consumer_rule: String,
    pub route_attr: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route_destination: Option<String>,
    pub already_routed: bool,
    pub tracked_in_git: bool,
}

/// A concrete, non-destructive producer/consumer routing and out-of-Git
/// migration proposal for generated files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MigrationProposal {
    pub basis: &'static str,
    pub generated_path: String,
    pub is_directory: bool,
    pub tracked_in_git: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tracked_files: Vec<String>,
    pub total_tracked_files: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub producer_hint: Option<String>,
    pub producer_target_proposal: String,
    pub consumer_dir: String,
    pub consumer_target: String,
    pub consumer_rule: String,
    pub route_attr: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route_destination: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub importing_files: Vec<String>,
    pub cross_language: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub languages: Vec<String>,
    pub build_snippet: String,
    pub materialize_snippet: String,
    pub gitignore_entry: String,
    pub manual_steps: Vec<String>,
}

/// Result of bounded static import + migration discovery.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AdoptionDiscovery {
    pub links: Vec<GeneratedImportLink>,
    pub migrations: Vec<MigrationProposal>,
    pub truncated: bool,
}

/// Inputs for running import and migration discovery from `audit::codegen`
/// (reusing its already-computed workspace scan, Git state, and TargetGraph).
pub(crate) struct DiscoveryInput<'a> {
    pub root: &'a Path,
    pub artifacts: &'a [GeneratedArtifact],
    pub candidate_source_files: &'a [String],
    pub graph: Option<&'a TargetGraph>,
    pub consumer_hints: &'a [ConsumerTargetHint],
    pub routed_consumer_paths: &'a BTreeSet<(String, String)>,
    pub cargo_dirs: &'a [String],
    pub package_json_dirs: &'a [String],
    pub pyproject_dirs: &'a [String],
}

/// Bounded static discovery of source imports into `input.artifacts`, plus
/// concrete producer/consumer routing and out-of-Git migration proposals.
pub(crate) fn discover_generated_imports(input: &DiscoveryInput<'_>) -> AdoptionDiscovery {
    if input.artifacts.is_empty() {
        return AdoptionDiscovery::default();
    }

    let mut artifact_by_path: BTreeMap<String, &GeneratedArtifact> = BTreeMap::new();
    let mut artifacts_by_dir: BTreeMap<String, Vec<&GeneratedArtifact>> = BTreeMap::new();
    for art in input.artifacts {
        artifact_by_path.insert(art.path.clone(), art);
        artifacts_by_dir
            .entry(art.dir.clone())
            .or_default()
            .push(art);
    }

    let mut links = Vec::new();
    let mut seen_links = BTreeSet::new();
    let mut truncated = false;
    let mut scanned = 0usize;

    for source_rel in input.candidate_source_files {
        // Skip generated files themselves so sibling generated imports do not
        // masquerade as hand-written consumers.
        if artifact_by_path.contains_key(source_rel) {
            continue;
        }
        let Some(source_lang) = language_for_path(source_rel) else {
            continue;
        };
        if !supports_import_parsing(source_lang) {
            continue;
        }
        if scanned >= MAX_IMPORT_SCAN_FILES {
            truncated = true;
            break;
        }
        if links.len() >= MAX_TOTAL_IMPORT_LINKS {
            truncated = true;
            break;
        }
        scanned += 1;

        let Some(text) = read_bounded_text(input.root, source_rel, MAX_IMPORT_READ_BYTES) else {
            continue;
        };

        let consumer = resolve_consumer_for_file(
            input.root,
            source_rel,
            input.graph,
            input.consumer_hints,
            input.cargo_dirs,
            input.package_json_dirs,
            input.pyproject_dirs,
        );

        let raw_imports = extract_imports(source_lang, &text);
        for spec in raw_imports.into_iter().take(MAX_IMPORTS_PER_FILE) {
            let matched = resolve_import_to_artifact(
                source_rel,
                source_lang,
                &spec,
                &consumer.dir,
                &artifact_by_path,
                &artifacts_by_dir,
            );
            let Some(art) = matched else {
                continue;
            };
            // Avoid counting another file inside the exact same generated
            // subdirectory if both are in a generated folder (e.g. index.ts).
            if !art.dir.is_empty()
                && parent_dir(source_rel) == art.dir
                && art.header_marker.is_some()
            {
                // Still allow hand-written sibling file in root or non-generated dir.
                let is_generated_folder = artifacts_by_dir
                    .get(&art.dir)
                    .is_some_and(|list| list.len() >= 2);
                if is_generated_folder {
                    continue;
                }
            }

            let key = (source_rel.clone(), art.path.clone(), spec.clone());
            if !seen_links.insert(key) {
                continue;
            }

            let generated_lang = language_for_path(&art.path)
                .unwrap_or("generated")
                .to_owned();
            let cross_language = is_cross_language(
                source_lang,
                &generated_lang,
                art.producer_language.as_deref(),
                &consumer.dir,
                art.producer_hint.as_deref(),
            );
            let route_destination = relative_to_package(&consumer.dir, &art.path);
            let already_routed = art.is_declared
                && is_consumer_routed(
                    input.routed_consumer_paths,
                    &consumer.target,
                    &art.path,
                    &art.dir,
                );

            links.push(GeneratedImportLink {
                source_file: source_rel.clone(),
                source_language: source_lang.to_owned(),
                import_specifier: spec,
                generated_file: art.path.clone(),
                generated_language: generated_lang,
                producer_hint: art.producer_hint.clone(),
                producer_language: art.producer_language.clone(),
                cross_language,
                consumer_dir: display_dir(&consumer.dir).to_owned(),
                consumer_target: consumer.target.clone(),
                consumer_rule: consumer.rule.clone(),
                route_attr: consumer.route_attr,
                route_destination,
                already_routed,
                tracked_in_git: art.tracked_in_git,
            });
            if links.len() >= MAX_TOTAL_IMPORT_LINKS {
                truncated = true;
                break;
            }
        }
    }

    links.sort_by(|a, b| {
        a.generated_file
            .cmp(&b.generated_file)
            .then_with(|| a.source_file.cmp(&b.source_file))
            .then_with(|| a.import_specifier.cmp(&b.import_specifier))
    });

    let migrations = build_migration_proposals(input, &links);
    AdoptionDiscovery {
        links,
        migrations,
        truncated,
    }
}

/// Standalone discovery entry point used by `anneal init --dry-run --json` and
/// `anneal init --interactive` so `init` surfaces concrete cross-language
/// generated-file imports and migration proposals without modifying `audit.rs`.
pub(crate) fn discover_for_init(
    root: &Path,
    consumer_hints: &[ConsumerTargetHint],
) -> AdoptionDiscovery {
    if !root.is_dir() {
        return AdoptionDiscovery::default();
    }

    let graph = load_workspace(root, &builtin_rules()).ok();
    let mut declared_paths = BTreeSet::new();
    let mut routed_consumer_paths = BTreeSet::new();

    if let Some(g) = &graph {
        for decl in g.targets() {
            let pkg = decl.label.package();
            let consumer = decl.label.base().to_string();
            for attr in ["data", "deps"] {
                if let Some(anneal_rules::AttrValue::LabelKeyedStringDict(pairs)) =
                    decl.attrs.get(attr)
                {
                    for (_, raw_dest) in pairs {
                        if let Some(dest) = normalize_rel(raw_dest) {
                            let ws = join_rel(pkg, &dest);
                            declared_paths.insert(ws.clone());
                            routed_consumer_paths.insert((consumer.clone(), ws));
                        }
                    }
                }
            }
            for out_attr in ["out", "wheel"] {
                if let Ok(Some(val)) = decl.attrs.string_opt(out_attr) {
                    if let Some(norm) = normalize_rel(val) {
                        declared_paths.insert(join_rel(pkg, &norm));
                    }
                }
            }
            for list_attr in ["outs", "out_dirs"] {
                if let Ok(vals) = decl.attrs.string_list_opt(list_attr) {
                    for val in vals {
                        if let Some(norm) = normalize_rel(val) {
                            declared_paths.insert(join_rel(pkg, &norm));
                        }
                    }
                }
            }
        }
    }

    let git = GitState::detect(root);
    let tracked = git.in_repo.then_some(git.tracked_files);
    let walk = walk_workspace_bounded(root);
    let candidate_files: Vec<String> = if let Some(tracked_set) = &tracked {
        tracked_set
            .iter()
            .filter(|p| is_source_candidate(p))
            .take(INIT_WALK_LIMITS.max_files)
            .cloned()
            .collect()
    } else {
        walk.source_files.clone()
    };

    // Infer workspace-wide producer context (FastAPI, OpenAPI configs, Protobuf, Nickel).
    let has_fastapi = walk.pyproject_dirs.iter().any(|dir| {
        read_bounded_text(root, &join_rel(dir, "pyproject.toml"), 64 * 1024)
            .is_some_and(|t| t.to_ascii_lowercase().contains("fastapi"))
    });
    let mut openapi_out_dirs: BTreeMap<String, String> = BTreeMap::new();
    for cfg in &walk.openapi_configs {
        if let Some(out_dir) = extract_openapi_output_dir(root, cfg) {
            openapi_out_dirs.insert(out_dir, cfg.clone());
        }
    }

    let mut artifacts: Vec<GeneratedArtifact> = Vec::new();
    let mut seen_art = BTreeSet::new();

    for rel in &candidate_files {
        let is_declared = is_declared_path(&declared_paths, rel);
        let tracked_in_git = tracked.as_ref().is_some_and(|set| set.contains(rel));

        // Check header banner on candidate files.
        let header_marker = read_prefix_bytes(root, rel, MAX_HEADER_READ_BYTES)
            .filter(|b| !b.is_empty() && !b.contains(&0))
            .and_then(|b| detect_generated_header(&String::from_utf8_lossy(&b)));

        let matched_openapi_cfg = openapi_out_dirs
            .iter()
            .find(|(out_dir, _)| rel == *out_dir || rel.starts_with(&format!("{out_dir}/")))
            .map(|(_, cfg)| cfg.clone());

        if header_marker.is_none() && matched_openapi_cfg.is_none() && !is_declared {
            continue;
        }
        if !seen_art.insert(rel.clone()) {
            continue;
        }

        let (producer_hint, producer_language) = infer_producer_hint(
            rel,
            header_marker.as_deref(),
            matched_openapi_cfg.as_deref(),
            has_fastapi,
            &walk.openapi_configs,
            &walk.proto_files,
            &walk.nickel_files,
        );

        artifacts.push(GeneratedArtifact {
            path: rel.clone(),
            dir: parent_dir(rel),
            is_declared,
            tracked_in_git,
            header_marker,
            producer_hint,
            producer_language,
        });
    }

    let input = DiscoveryInput {
        root,
        artifacts: &artifacts,
        candidate_source_files: &candidate_files,
        graph: graph.as_ref(),
        consumer_hints,
        routed_consumer_paths: &routed_consumer_paths,
        cargo_dirs: &walk.cargo_dirs,
        package_json_dirs: &walk.package_json_dirs,
        pyproject_dirs: &walk.pyproject_dirs,
    };

    let mut result = discover_generated_imports(&input);
    result.truncated |= walk.truncated;
    result
}

/// Statically extract an output directory from common OpenAPI/SDK config files
/// (e.g., `openapi-ts.config.ts`, `orval.config.ts`, `buf.gen.yaml`) without executing JS/TS.
pub(crate) fn extract_openapi_output_dir(root: &Path, config_rel: &str) -> Option<String> {
    let text = read_bounded_text(root, config_rel, 16 * 1024)?;
    let cfg_dir = parent_dir(config_rel);
    let is_buf = config_rel.ends_with("buf.gen.yaml") || config_rel.ends_with("buf.gen.yml");
    let mut in_output_obj = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("//") || trimmed.starts_with('*') || trimmed.starts_with('#') {
            continue;
        }
        if is_buf {
            if let Some(rest) = trimmed.strip_prefix("out:") {
                let raw = rest.trim().trim_matches(['\'', '"']);
                if !raw.is_empty() && !raw.starts_with("http://") && !raw.starts_with("https://") {
                    if let Some(resolved) = resolve_rel_path(&cfg_dir, raw) {
                        return Some(resolved);
                    }
                }
            }
            continue;
        }
        // Handle nested `output: { path: './src/client' }` across single or multiple lines.
        if let Some(idx) = trimmed.find("output:").or_else(|| trimmed.find("output :")) {
            let after = trimmed[idx..]
                .split_once(':')
                .map(|(_, r)| r.trim())
                .unwrap_or("");
            if after.starts_with('{') {
                if let Some(pidx) = after.find("path:").or_else(|| after.find("path :")) {
                    let tail = after[pidx..]
                        .split_once(':')
                        .map(|(_, r)| r.trim())
                        .unwrap_or("");
                    if let Some(raw) = extract_first_quoted(tail) {
                        if !raw.is_empty()
                            && !raw.starts_with("http://")
                            && !raw.starts_with("https://")
                        {
                            if let Some(resolved) = resolve_rel_path(&cfg_dir, &raw) {
                                return Some(resolved);
                            }
                        }
                    }
                } else {
                    in_output_obj = true;
                }
            }
        }
        if in_output_obj {
            if let Some(pidx) = trimmed.find("path:").or_else(|| trimmed.find("path :")) {
                let tail = trimmed[pidx..]
                    .split_once(':')
                    .map(|(_, r)| r.trim())
                    .unwrap_or("");
                if let Some(raw) = extract_first_quoted(tail) {
                    if !raw.is_empty()
                        && !raw.starts_with("http://")
                        && !raw.starts_with("https://")
                    {
                        if let Some(resolved) = resolve_rel_path(&cfg_dir, &raw) {
                            return Some(resolved);
                        }
                    }
                }
            }
            if trimmed.contains('}') {
                in_output_obj = false;
            }
        }
        for key in ["output:", "output :", "path:", "target:"] {
            if let Some(idx) = trimmed.find(key) {
                let after = trimmed[idx + key.len()..].trim();
                if let Some(raw) = extract_first_quoted(after) {
                    if raw.is_empty() || raw.starts_with("http://") || raw.starts_with("https://") {
                        continue;
                    }
                    if let Some(resolved) = resolve_rel_path(&cfg_dir, &raw) {
                        return Some(resolved);
                    }
                }
            }
        }
    }
    None
}

/// Infer producer hint and source language from a generated file's header,
/// OpenAPI config, or sibling `.proto`/`.ncl` sources.
pub(crate) fn infer_producer_hint(
    rel: &str,
    header: Option<&str>,
    openapi_cfg: Option<&str>,
    has_fastapi: bool,
    all_openapi_configs: &[String],
    proto_files: &[String],
    nickel_files: &[String],
) -> (Option<String>, Option<String>) {
    let lower_header = header.unwrap_or("").to_ascii_lowercase();
    let lower_path = rel.to_ascii_lowercase();

    if let Some(cfg) = openapi_cfg {
        let lang = if has_fastapi { "python" } else { "openapi" };
        return (Some(cfg.to_owned()), Some(lang.to_owned()));
    }

    if lower_header.contains("openapi")
        || lower_header.contains("swagger")
        || lower_header.contains("orval")
        || lower_header.contains("hey-api")
        || lower_path.ends_with(".gen.ts")
        || lower_path.ends_with(".gen.js")
    {
        let cfg_hint = all_openapi_configs
            .iter()
            .find(|c| {
                let cdir = parent_dir(c);
                cdir.is_empty() || rel.starts_with(&format!("{cdir}/"))
            })
            .cloned()
            .or_else(|| all_openapi_configs.first().cloned())
            .or_else(|| Some("OpenAPI/SDK generator".to_owned()));
        let lang = if has_fastapi { "python" } else { "openapi" };
        return (cfg_hint, Some(lang.to_owned()));
    }

    if lower_header.contains("protoc")
        || lower_header.contains("protobuf")
        || lower_header.contains("prost")
        || lower_header.contains("tonic")
        || lower_path.ends_with(".pb.go")
        || lower_path.ends_with("_pb2.py")
        || lower_path.ends_with("_pb2.pyi")
        || lower_path.ends_with("_pb.ts")
        || lower_path.ends_with("_pb.js")
    {
        let hint = proto_files
            .first()
            .cloned()
            .or_else(|| Some("protobuf compiler (protoc)".to_owned()));
        return (hint, Some("protobuf".to_owned()));
    }

    if lower_header.contains("nickel") {
        let hint = nickel_files
            .first()
            .cloned()
            .or_else(|| Some("nickel_eval".to_owned()));
        return (hint, Some("nickel".to_owned()));
    }

    if lower_header.contains("ts-rs")
        || lower_header.contains("specta")
        || lower_header.contains("typeshare")
        || lower_header.contains("cbindgen")
        || lower_header.contains("uniffi")
    {
        return (
            Some("Rust code generator".to_owned()),
            Some("rust".to_owned()),
        );
    }

    if lower_header.contains("sqlc") || lower_header.contains("prisma") {
        return (
            Some("schema/SQL generator".to_owned()),
            Some("sql".to_owned()),
        );
    }

    if lower_header.contains("graphql") {
        return (
            Some("GraphQL code generator".to_owned()),
            Some("graphql".to_owned()),
        );
    }

    if !nickel_files.is_empty() && (lower_path.ends_with(".json") || lower_path.ends_with(".yaml"))
    {
        return (nickel_files.first().cloned(), Some("nickel".to_owned()));
    }

    if let Some(h) = header {
        if let Some(tool) = extract_generated_by_tool(h) {
            return (Some(tool), Some("codegen".to_owned()));
        }
    }

    (None, None)
}

fn extract_generated_by_tool(header: &str) -> Option<String> {
    let lower = header.to_ascii_lowercase();
    for needle in ["generated by ", "generated from "] {
        if let Some(idx) = lower.find(needle) {
            let rest = header[idx + needle.len()..].trim();
            let tool: String = rest
                .chars()
                .take_while(|c| !matches!(c, '.' | ',' | ';' | '!' | '\n' | '\r' | ')'))
                .take(48)
                .collect();
            let trimmed = tool.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Migration proposal synthesis (strictly read-only; never untracks/deletes)
// ---------------------------------------------------------------------------

fn build_migration_proposals(
    input: &DiscoveryInput<'_>,
    links: &[GeneratedImportLink],
) -> Vec<MigrationProposal> {
    // Group artifacts by their parent directory (or file path if in root).
    let mut by_group: BTreeMap<String, Vec<&GeneratedArtifact>> = BTreeMap::new();
    for art in input.artifacts {
        // Skip already-declared artifacts unless they have an unrouted import.
        let has_unrouted_import = links
            .iter()
            .any(|l| l.generated_file == art.path && !l.already_routed);
        if art.is_declared && !has_unrouted_import {
            continue;
        }
        let group_key = if art.dir.is_empty() {
            art.path.clone()
        } else {
            art.dir.clone()
        };
        by_group.entry(group_key).or_default().push(art);
    }

    let mut proposals = Vec::new();
    for (group_key, arts) in by_group {
        let is_directory = arts.len() > 1
            || (!arts[0].dir.is_empty() && arts[0].dir == group_key && group_key != arts[0].path);
        let generated_path = if arts.len() == 1 {
            arts[0].path.clone()
        } else {
            format!("{group_key}/")
        };
        let is_dir_route = arts.len() > 1;

        let group_paths: BTreeSet<&str> = arts.iter().map(|a| a.path.as_str()).collect();
        let group_links: Vec<&GeneratedImportLink> = links
            .iter()
            .filter(|l| group_paths.contains(l.generated_file.as_str()))
            .collect();

        // Only synthesize a proposal if we have either hand-written importers
        // or tracked generated files.
        let tracked_files: Vec<String> = arts
            .iter()
            .filter(|a| a.tracked_in_git)
            .map(|a| a.path.clone())
            .collect();
        if group_links.is_empty() && tracked_files.is_empty() {
            continue;
        }

        // Choose primary consumer: prefer the consumer inferred from actual
        // importing source files; fall back to enclosing package of the
        // generated artifact.
        let (consumer_dir, consumer_target, consumer_rule, route_attr) =
            if let Some(first_link) = group_links.first() {
                (
                    first_link.consumer_dir.clone(),
                    first_link.consumer_target.clone(),
                    first_link.consumer_rule.clone(),
                    first_link.route_attr,
                )
            } else {
                let c = resolve_consumer_for_file(
                    input.root,
                    &arts[0].path,
                    input.graph,
                    input.consumer_hints,
                    input.cargo_dirs,
                    input.package_json_dirs,
                    input.pyproject_dirs,
                );
                (
                    display_dir(&c.dir).to_owned(),
                    c.target,
                    c.rule,
                    c.route_attr,
                )
            };

        let consumer_pkg_norm = if consumer_dir == "." {
            ""
        } else {
            consumer_dir.as_str()
        };
        let target_for_rel = if is_dir_route {
            group_key.as_str()
        } else {
            arts[0].path.as_str()
        };
        let route_destination = relative_to_package(consumer_pkg_norm, target_for_rel);

        let producer_hint = group_links
            .iter()
            .find_map(|l| l.producer_hint.clone())
            .or_else(|| arts.iter().find_map(|a| a.producer_hint.clone()));
        let producer_lang = group_links
            .iter()
            .find_map(|l| l.producer_language.clone())
            .or_else(|| arts.iter().find_map(|a| a.producer_language.clone()));

        let producer_target_proposal = propose_producer_label(
            consumer_pkg_norm,
            &group_key,
            producer_hint.as_deref(),
            producer_lang.as_deref(),
            input.consumer_hints,
        );

        let mut importing_files: Vec<String> =
            group_links.iter().map(|l| l.source_file.clone()).collect();
        importing_files.sort();
        importing_files.dedup();

        let mut languages = BTreeSet::new();
        if let Some(pl) = &producer_lang {
            languages.insert(pl.clone());
        }
        for l in &group_links {
            languages.insert(l.source_language.clone());
            languages.insert(l.generated_language.clone());
        }
        if languages.is_empty() {
            if let Some(lang) = language_for_path(&arts[0].path) {
                languages.insert(lang.to_owned());
            }
        }
        let cross_language = group_links.iter().any(|l| l.cross_language) || languages.len() > 1;

        let gitignore_entry = if is_dir_route {
            format!("/{group_key}/")
        } else {
            format!("/{}", arts[0].path)
        };

        let dest_for_snippet = route_destination
            .clone()
            .unwrap_or_else(|| format!("<path-relative-to-{consumer_dir}>"));
        let build_snippet = render_build_migration_snippet(
            &producer_target_proposal,
            producer_hint.as_deref(),
            &consumer_target,
            &consumer_rule,
            route_attr,
            &dest_for_snippet,
            is_dir_route,
            &arts[0].path,
        );
        let materialize_snippet = format!("[[materialize]]\ntarget = \"{consumer_target}\"");

        let mut manual_steps = Vec::new();
        if let Some(hint) = &producer_hint {
            manual_steps.push(format!(
                "Model producer `{producer_target_proposal}` (from `{hint}`) and verify it reproduces the generated bytes deterministically"
            ));
        } else {
            manual_steps.push(format!(
                "Model producer `{producer_target_proposal}` as a deterministic generator target and confirm its outputs"
            ));
        }
        if let Some(dest) = &route_destination {
            manual_steps.push(format!(
                "Route outputs into `{consumer_target}` via `{route_attr} = {{\"{producer_target_proposal}\": \"{dest}\"}}` and omit generated paths from `srcs`"
            ));
        } else {
            manual_steps.push(format!(
                "Generated path `{generated_path}` sits outside `{consumer_dir}`; declare a common ancestor package or give `{consumer_target}` a consumer-local destination"
            ));
        }
        if !tracked_files.is_empty() {
            let rm_target = if is_dir_route {
                format!("git rm -r -- {group_key}")
            } else {
                format!("git rm -- {}", arts[0].path)
            };
            manual_steps.push(format!(
                "Add `{gitignore_entry}` to `.gitignore` and add `[[materialize]] target = \"{consumer_target}\"` to `anneal.toml` for native tools/IDEs"
            ));
            manual_steps.push(format!(
                "When ready to stop tracking generated files in Git, run manually: `{rm_target}` (Anneal never untracks or deletes files automatically)"
            ));
            manual_steps.push(
                "Verify clean managed builds with `anneal verify --full`, then run `anneal setup` for ignored native copies"
                    .to_owned(),
            );
        } else {
            manual_steps.push(format!(
                "Add `{gitignore_entry}` to `.gitignore`, add `[[materialize]] target = \"{consumer_target}\"` to `anneal.toml`, and run `anneal setup`"
            ));
        }

        let total_tracked_files = tracked_files.len();
        let tracked_preview: Vec<String> = tracked_files.into_iter().take(8).collect();
        let importing_preview: Vec<String> = importing_files.into_iter().take(8).collect();
        let basis = if arts.iter().all(|a| a.is_declared) {
            "fact"
        } else {
            "heuristic"
        };

        proposals.push(MigrationProposal {
            basis,
            generated_path,
            is_directory: is_directory && is_dir_route,
            tracked_in_git: total_tracked_files > 0,
            tracked_files: tracked_preview,
            total_tracked_files,
            producer_hint,
            producer_target_proposal,
            consumer_dir,
            consumer_target,
            consumer_rule,
            route_attr,
            route_destination,
            importing_files: importing_preview,
            cross_language,
            languages: languages.into_iter().collect(),
            build_snippet,
            materialize_snippet,
            gitignore_entry,
            manual_steps,
        });
    }

    proposals.sort_by(|a, b| a.generated_path.cmp(&b.generated_path));
    proposals
}

fn propose_producer_label(
    consumer_pkg: &str,
    group_key: &str,
    producer_hint: Option<&str>,
    producer_lang: Option<&str>,
    known_targets: &[ConsumerTargetHint],
) -> String {
    let stem = group_key
        .rsplit('/')
        .next()
        .unwrap_or("generated")
        .split('.')
        .next()
        .unwrap_or("generated");
    let sanitized = sanitize_name(stem);

    if let Some(hint) = producer_hint {
        if hint.starts_with("//") {
            return hint.to_owned();
        }
        let hint_dir = parent_dir(hint);
        if producer_lang == Some("nickel") {
            if let Some(ncl) = known_targets
                .iter()
                .find(|t| t.rule == "nickel_eval" && t.package == hint_dir)
            {
                return ncl.label.clone();
            }
        }
        let name = match producer_lang {
            Some("python") | Some("openapi") => format!("{sanitized}_gen"),
            Some("protobuf") => format!("{sanitized}_proto"),
            Some("nickel") => format!("{sanitized}_config"),
            _ => format!("{sanitized}_gen"),
        };
        if !hint_dir.is_empty() && is_valid_pkg_path(&hint_dir) {
            return format!("//{hint_dir}:{name}");
        }
    }

    if !consumer_pkg.is_empty() && is_valid_pkg_path(consumer_pkg) {
        format!("//{consumer_pkg}:{sanitized}_gen")
    } else {
        format!("//:{sanitized}_gen")
    }
}

#[allow(clippy::too_many_arguments)]
fn render_build_migration_snippet(
    producer_label: &str,
    producer_hint: Option<&str>,
    consumer_target: &str,
    consumer_rule: &str,
    route_attr: &str,
    dest: &str,
    is_dir_route: bool,
    sample_path: &str,
) -> String {
    let prod_name = producer_label.split(':').nth(1).unwrap_or("generated");
    let out_attr = if is_dir_route {
        let dir_name = dest.rsplit('/').next().unwrap_or("generated");
        format!("out_dirs = [\"{dir_name}\"]")
    } else {
        let file_name = sample_path.rsplit('/').next().unwrap_or("generated");
        format!("outs = [\"{file_name}\"]")
    };
    let hint_comment = producer_hint
        .map(|h| format!("# Producer derived from {h}\n"))
        .unwrap_or_default();
    let consumer_name = consumer_target.split(':').nth(1).unwrap_or("consumer");

    format!(
        "{hint_comment}genrule(\n    name = \"{prod_name}\",\n    srcs = [\"<authoritative-inputs>\"],\n    {out_attr},\n    cmd = \"<deterministic-generator-command>\",\n    deterministic = True,\n)\n\n# In {consumer_target} ({consumer_rule}):\n{consumer_rule}(\n    name = \"{consumer_name}\",\n    {route_attr} = {{\"{producer_label}\": \"{dest}\"}},\n)"
    )
}

// ---------------------------------------------------------------------------
// Consumer inference
// ---------------------------------------------------------------------------

struct ResolvedConsumer {
    dir: String,
    target: String,
    rule: String,
    route_attr: &'static str,
}

fn resolve_consumer_for_file(
    root: &Path,
    file_rel: &str,
    graph: Option<&TargetGraph>,
    consumer_hints: &[ConsumerTargetHint],
    cargo_dirs: &[String],
    package_json_dirs: &[String],
    pyproject_dirs: &[String],
) -> ResolvedConsumer {
    let file_dir = parent_dir(file_rel);

    // 1. Existing target in TargetGraph whose package encloses `file_rel`
    //    (prefer deepest package and workspace rules over filegroup/alias).
    if let Some(g) = graph {
        let mut candidates: Vec<&TargetDecl> = g
            .targets()
            .filter(|d| {
                !matches!(d.kind.as_str(), "filegroup" | "alias")
                    && dir_encloses(d.label.package(), &file_dir)
            })
            .collect();
        candidates.sort_by(|a, b| {
            b.label
                .package()
                .len()
                .cmp(&a.label.package().len())
                .then_with(|| rule_priority(&b.kind).cmp(&rule_priority(&a.kind)))
                .then_with(|| a.label.base().to_string().cmp(&b.label.base().to_string()))
        });
        if let Some(best) = candidates.first() {
            return ResolvedConsumer {
                dir: best.label.package().to_owned(),
                target: best.label.base().to_string(),
                rule: best.kind.clone(),
                route_attr: route_attr_for_rule(&best.kind),
            };
        }
    }

    // 2. Planned starter target hint from `anneal init`.
    let mut matching_hints: Vec<&ConsumerTargetHint> = consumer_hints
        .iter()
        .filter(|h| dir_encloses(&h.package, &file_dir))
        .collect();
    matching_hints.sort_by(|a, b| {
        b.package
            .len()
            .cmp(&a.package.len())
            .then_with(|| rule_priority(&b.rule).cmp(&rule_priority(&a.rule)))
            .then_with(|| a.label.cmp(&b.label))
    });
    if let Some(best) = matching_hints.first() {
        return ResolvedConsumer {
            dir: best.package.clone(),
            target: best.label.clone(),
            rule: best.rule.clone(),
            route_attr: route_attr_for_rule(&best.rule),
        };
    }

    // 3. Nearest enclosing native manifest directory.
    let mut best_manifest: Option<(usize, String, &'static str)> = None;
    for dir in package_json_dirs {
        if dir_encloses(dir, &file_dir) {
            let rule = if safe_regular_file(root, &join_rel(dir, "pnpm-lock.yaml")).is_some() {
                "pnpm_workspace"
            } else {
                "npm_workspace"
            };
            let score = dir.len() + 1;
            if best_manifest.as_ref().is_none_or(|m| score > m.0) {
                best_manifest = Some((score, dir.clone(), rule));
            }
        }
    }
    for dir in cargo_dirs {
        if dir_encloses(dir, &file_dir) {
            let score = dir.len() + 1;
            if best_manifest.as_ref().is_none_or(|m| score > m.0) {
                best_manifest = Some((score, dir.clone(), "cargo_workspace"));
            }
        }
    }
    for dir in pyproject_dirs {
        if dir_encloses(dir, &file_dir) {
            let score = dir.len() + 1;
            if best_manifest.as_ref().is_none_or(|m| score > m.0) {
                best_manifest = Some((score, dir.clone(), "python_workspace"));
            }
        }
    }

    if let Some((_, dir, rule)) = best_manifest {
        let name = if dir.is_empty() {
            "app".to_owned()
        } else {
            sanitize_name(dir.rsplit('/').next().unwrap_or("app"))
        };
        let target = if dir.is_empty() {
            format!("//:{name}")
        } else {
            format!("//{dir}:{name}")
        };
        return ResolvedConsumer {
            dir,
            target,
            rule: rule.to_owned(),
            route_attr: route_attr_for_rule(rule),
        };
    }

    // 4. Fallback: enclosing directory / root target.
    let top_dir = file_dir.split('/').next().unwrap_or("").to_owned();
    let pkg = if !top_dir.is_empty() && is_valid_pkg_path(&top_dir) {
        top_dir
    } else {
        String::new()
    };
    let name = if pkg.is_empty() {
        "consumer".to_owned()
    } else {
        sanitize_name(&pkg)
    };
    let target = if pkg.is_empty() {
        format!("//:{name}")
    } else {
        format!("//{pkg}:{name}")
    };
    ResolvedConsumer {
        dir: pkg,
        target,
        rule: "command_test".to_owned(),
        route_attr: "deps",
    }
}

fn rule_priority(kind: &str) -> u8 {
    match kind {
        "pnpm_workspace" | "npm_workspace" | "cargo_workspace" | "python_workspace" => 3,
        "genrule" | "tar_pkg" | "oci_image" => 2,
        "command_test" => 1,
        _ => 0,
    }
}

pub(crate) fn route_attr_for_rule(rule: &str) -> &'static str {
    match rule {
        "cargo_workspace" | "pnpm_workspace" | "npm_workspace" => "data",
        _ => "deps",
    }
}

fn dir_encloses(parent: &str, child: &str) -> bool {
    parent.is_empty() || child == parent || child.starts_with(&format!("{parent}/"))
}

fn relative_to_package(pkg: &str, ws_path: &str) -> Option<String> {
    if pkg.is_empty() {
        return Some(ws_path.to_owned());
    }
    let prefix = format!("{pkg}/");
    ws_path.strip_prefix(&prefix).map(str::to_owned)
}

fn is_consumer_routed(
    routed: &BTreeSet<(String, String)>,
    consumer: &str,
    art_path: &str,
    art_dir: &str,
) -> bool {
    if routed.contains(&(consumer.to_owned(), art_path.to_owned())) {
        return true;
    }
    if !art_dir.is_empty() && routed.contains(&(consumer.to_owned(), art_dir.to_owned())) {
        return true;
    }
    routed.iter().any(|(c, dest)| {
        c == consumer && !dest.is_empty() && art_path.starts_with(&format!("{dest}/"))
    })
}

fn is_cross_language(
    source_lang: &str,
    generated_lang: &str,
    producer_lang: Option<&str>,
    consumer_dir: &str,
    producer_hint: Option<&str>,
) -> bool {
    if let Some(pl) = producer_lang {
        if pl != source_lang && !same_language_family(pl, source_lang) {
            return true;
        }
    }
    if generated_lang != source_lang && !same_language_family(generated_lang, source_lang) {
        return true;
    }
    if let Some(hint) = producer_hint {
        let hint_dir = parent_dir(hint);
        if !hint_dir.is_empty() && !consumer_dir.is_empty() && hint_dir != consumer_dir {
            let hint_top = hint_dir.split('/').next().unwrap_or("");
            let cons_top = consumer_dir.split('/').next().unwrap_or("");
            if hint_top != cons_top {
                return true;
            }
        }
    }
    false
}

fn same_language_family(a: &str, b: &str) -> bool {
    matches!(
        (a, b),
        ("typescript", "javascript") | ("javascript", "typescript") | ("c", "cpp") | ("cpp", "c")
    )
}

// ---------------------------------------------------------------------------
// Multi-language static import extraction (zero regex, bounded)
// ---------------------------------------------------------------------------

fn language_for_path(rel: &str) -> Option<&'static str> {
    let ext = Path::new(rel)
        .extension()
        .and_then(|e| e.to_str())?
        .to_ascii_lowercase();
    match ext.as_str() {
        "ts" | "tsx" | "mts" | "cts" => Some("typescript"),
        "js" | "jsx" | "mjs" | "cjs" => Some("javascript"),
        "py" | "pyi" => Some("python"),
        "rs" => Some("rust"),
        "go" => Some("go"),
        "c" | "h" => Some("c"),
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "inc" => Some("cpp"),
        "proto" => Some("protobuf"),
        "ncl" => Some("nickel"),
        "json" => Some("json"),
        "yaml" | "yml" => Some("yaml"),
        "sql" => Some("sql"),
        "graphql" | "gql" => Some("graphql"),
        _ => None,
    }
}

fn supports_import_parsing(lang: &str) -> bool {
    matches!(
        lang,
        "typescript"
            | "javascript"
            | "python"
            | "rust"
            | "go"
            | "c"
            | "cpp"
            | "protobuf"
            | "nickel"
    )
}

fn extract_imports(lang: &str, text: &str) -> Vec<String> {
    match lang {
        "typescript" | "javascript" => extract_js_ts_imports(text),
        "python" => extract_python_imports(text),
        "rust" => extract_rust_imports(text),
        "go" => extract_go_imports(text),
        "c" | "cpp" => extract_c_cpp_includes(text),
        "protobuf" => extract_proto_imports(text),
        "nickel" => extract_nickel_imports(text),
        _ => Vec::new(),
    }
}

fn extract_js_ts_imports(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_block_comment = false;

    for raw in text.lines() {
        let mut line = raw.trim();
        if in_block_comment {
            if let Some(end) = line.find("*/") {
                line = line[end + 2..].trim();
                in_block_comment = false;
            } else {
                continue;
            }
        }
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        if line.starts_with("/*") {
            if let Some(end) = line.find("*/") {
                line = line[end + 2..].trim();
            } else {
                in_block_comment = true;
                continue;
            }
        }

        // `... from './client/sdk'` or `} from "./client"`
        if let Some(idx) = find_keyword_followed_by_quote(line, "from") {
            if let Some(spec) = extract_first_quoted(&line[idx..]) {
                push_unique(&mut out, spec);
            }
        }
        // Side-effect `import './client/init'`
        if let Some(rest) = line.strip_prefix("import") {
            let trimmed = rest.trim_start();
            if trimmed.starts_with('\'') || trimmed.starts_with('"') {
                if let Some(spec) = extract_first_quoted(trimmed) {
                    push_unique(&mut out, spec);
                }
            }
        }
        // `require('...')` and dynamic `import('...')`
        for call in ["require(", "import("] {
            let mut cursor = line;
            while let Some(idx) = cursor.find(call) {
                let after = &cursor[idx + call.len()..];
                if let Some(spec) = extract_first_quoted(after.trim_start()) {
                    push_unique(&mut out, spec);
                }
                cursor = after;
            }
        }
        if out.len() >= MAX_IMPORTS_PER_FILE {
            break;
        }
    }
    out
}

fn find_keyword_followed_by_quote(line: &str, keyword: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let klen = keyword.len();
    let mut pos = 0;
    while let Some(found) = line[pos..].find(keyword) {
        let idx = pos + found;
        let before_ok =
            idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric() && bytes[idx - 1] != b'_';
        let after_idx = idx + klen;
        let after_ok = after_idx < bytes.len() && bytes[after_idx].is_ascii_whitespace();
        if before_ok && after_ok {
            let rest = line[after_idx..].trim_start();
            if rest.starts_with('\'') || rest.starts_with('"') {
                return Some(after_idx);
            }
        }
        pos = idx + klen;
    }
    None
}

fn extract_python_imports(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("from ") {
            let rest = rest.trim_start();
            if let Some(import_idx) = rest.find(" import ") {
                let module = rest[..import_idx].trim();
                let imported = rest[import_idx + " import ".len()..].trim();
                if !module.is_empty() {
                    push_unique(&mut out, module.to_owned());
                    // Also record `module.item` for `from . import types_gen` or `from pkg import generated`
                    for item in imported.trim_matches(['(', ')']).split(',') {
                        let name = item.split_whitespace().next().unwrap_or("").trim();
                        if !name.is_empty() && name != "*" && is_py_ident(name) {
                            if module.ends_with('.') {
                                push_unique(&mut out, format!("{module}{name}"));
                            } else {
                                push_unique(&mut out, format!("{module}.{name}"));
                            }
                        }
                    }
                }
            }
        } else if let Some(rest) = line.strip_prefix("import ") {
            for item in rest.split(',') {
                let module = item.split_whitespace().next().unwrap_or("").trim();
                if !module.is_empty() {
                    push_unique(&mut out, module.to_owned());
                }
            }
        }
        if out.len() >= MAX_IMPORTS_PER_FILE {
            break;
        }
    }
    out
}

fn is_py_ident(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn extract_rust_imports(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        // `include!("...")`, `include_str!("...")`, `include_bytes!("...")`
        for macro_name in ["include!(", "include_str!(", "include_bytes!("] {
            if let Some(idx) = line.find(macro_name) {
                let after = &line[idx + macro_name.len()..];
                if let Some(mdir_idx) = after.find("\"CARGO_MANIFEST_DIR\"") {
                    let tail = &after[mdir_idx + "\"CARGO_MANIFEST_DIR\"".len()..];
                    if let Some(spec) = extract_first_quoted(tail) {
                        let clean = spec.trim_start_matches('/');
                        if !clean.is_empty() {
                            push_unique(&mut out, format!("CARGO_MANIFEST_DIR:{clean}"));
                        }
                    }
                } else if let Some(spec) = extract_first_quoted(after) {
                    push_unique(&mut out, spec);
                }
            }
        }
        // `#[path = "..."]`
        if let Some(idx) = line.find("path") {
            if line.starts_with("#[") {
                let after = &line[idx + 4..];
                if let Some(eq_idx) = after.find('=') {
                    if let Some(spec) = extract_first_quoted(&after[eq_idx + 1..]) {
                        push_unique(&mut out, spec);
                    }
                }
            }
        }
        // `mod foo;` / `pub mod foo;` / `pub(crate) mod foo;`
        if let Some(mod_idx) = line.find("mod ") {
            let prefix = line[..mod_idx].trim();
            if prefix.is_empty() || prefix.starts_with("pub") {
                let rest = line[mod_idx + 4..].trim();
                if let Some(name) = rest.strip_suffix(';') {
                    let name = name.trim();
                    if !name.is_empty() && is_py_ident(name) {
                        push_unique(&mut out, format!("mod:{name}"));
                    }
                }
            }
        }
        if out.len() >= MAX_IMPORTS_PER_FILE {
            break;
        }
    }
    out
}

fn extract_go_imports(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_block = false;
    for raw in text.lines() {
        let line = raw.split("//").next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if in_block {
            if line.starts_with(')') {
                in_block = false;
                continue;
            }
            if let Some(spec) = extract_first_quoted(line) {
                push_unique(&mut out, spec);
            }
        } else if let Some(rest) = line.strip_prefix("import") {
            let trimmed = rest.trim();
            if trimmed.starts_with('(') {
                in_block = !trimmed.contains(')');
                if let Some(spec) = extract_first_quoted(trimmed) {
                    push_unique(&mut out, spec);
                }
            } else if !trimmed.is_empty() {
                if let Some(spec) = extract_first_quoted(trimmed) {
                    push_unique(&mut out, spec);
                }
            }
        }
        if out.len() >= MAX_IMPORTS_PER_FILE {
            break;
        }
    }
    out
}

fn extract_c_cpp_includes(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        let Some(rest) = line.strip_prefix('#') else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(after) = rest.strip_prefix("include") else {
            continue;
        };
        let after = after.trim_start();
        if let Some(inner) = after.strip_prefix('"') {
            if let Some(end) = inner.find('"') {
                push_unique(&mut out, inner[..end].to_owned());
            }
        } else if let Some(inner) = after.strip_prefix('<') {
            if let Some(end) = inner.find('>') {
                push_unique(&mut out, inner[..end].to_owned());
            }
        }
        if out.len() >= MAX_IMPORTS_PER_FILE {
            break;
        }
    }
    out
}

fn extract_proto_imports(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.split("//").next().unwrap_or("").trim();
        if let Some(rest) = line.strip_prefix("import ") {
            if let Some(spec) = extract_first_quoted(rest) {
                push_unique(&mut out, spec);
            }
        }
        if out.len() >= MAX_IMPORTS_PER_FILE {
            break;
        }
    }
    out
}

fn extract_nickel_imports(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if let Some(idx) = line.find("import ") {
            if let Some(spec) = extract_first_quoted(&line[idx + 7..]) {
                push_unique(&mut out, spec);
            }
        }
        if out.len() >= MAX_IMPORTS_PER_FILE {
            break;
        }
    }
    out
}

fn extract_first_quoted(s: &str) -> Option<String> {
    for (idx, ch) in s.char_indices() {
        if ch == '"' || ch == '\'' {
            let rest = &s[idx + 1..];
            if let Some(end) = rest.find(ch) {
                let inner = &rest[..end];
                if !inner.is_empty() && !inner.contains('\n') {
                    return Some(inner.to_owned());
                }
            }
            return None;
        }
    }
    None
}

fn push_unique(out: &mut Vec<String>, item: String) {
    if !item.is_empty() && !out.contains(&item) {
        out.push(item);
    }
}

// ---------------------------------------------------------------------------
// Import resolution to known generated artifacts
// ---------------------------------------------------------------------------

fn resolve_import_to_artifact<'a>(
    source_rel: &str,
    source_lang: &str,
    spec: &str,
    consumer_dir: &str,
    artifact_by_path: &BTreeMap<String, &'a GeneratedArtifact>,
    artifacts_by_dir: &BTreeMap<String, Vec<&'a GeneratedArtifact>>,
) -> Option<&'a GeneratedArtifact> {
    let source_dir = parent_dir(source_rel);

    match source_lang {
        "typescript" | "javascript" => {
            let mut base_candidates = Vec::new();
            if spec.starts_with("./") || spec.starts_with("../") {
                if let Some(resolved) = resolve_rel_path(&source_dir, spec) {
                    base_candidates.push(resolved);
                }
            } else if let Some(aliased) =
                spec.strip_prefix("@/").or_else(|| spec.strip_prefix("~/"))
            {
                let src_base = join_rel(consumer_dir, "src");
                if let Some(r) = resolve_rel_path(&src_base, aliased) {
                    base_candidates.push(r);
                }
                if let Some(r) = resolve_rel_path(consumer_dir, aliased) {
                    base_candidates.push(r);
                }
            } else {
                return None;
            }

            let exts = [
                "",
                ".ts",
                ".tsx",
                ".mts",
                ".cts",
                ".js",
                ".jsx",
                ".mjs",
                ".cjs",
                ".d.ts",
                ".json",
                "/index.ts",
                "/index.tsx",
                "/index.js",
                "/index.mjs",
                "/index.d.ts",
            ];
            for base in base_candidates {
                // Direct & extension candidates.
                for ext in exts {
                    let cand = format!("{base}{ext}");
                    if let Some(art) = artifact_by_path.get(&cand) {
                        return Some(*art);
                    }
                }
                // TypeScript ESM imports often write `.js` for `.ts` source files.
                for (js_ext, ts_alts) in [
                    (".js", &[".ts", ".tsx", ".d.ts"][..]),
                    (".mjs", &[".mts"][..]),
                    (".cjs", &[".cts"][..]),
                ] {
                    if let Some(stem) = base.strip_suffix(js_ext) {
                        for ts_ext in ts_alts {
                            let cand = format!("{stem}{ts_ext}");
                            if let Some(art) = artifact_by_path.get(&cand) {
                                return Some(*art);
                            }
                        }
                    }
                }
                // Directory-level import (e.g. `import { ... } from './client'`).
                if let Some(list) = artifacts_by_dir.get(&base) {
                    if let Some(art) = list.first() {
                        return Some(*art);
                    }
                }
            }
            None
        }
        "python" => {
            let mut mod_bases = Vec::new();
            if spec.starts_with('.') {
                let dots = spec.bytes().take_while(|&b| b == b'.').count();
                let rest = &spec[dots..];
                let mut base = source_dir.clone();
                for _ in 1..dots {
                    base = parent_dir(&base);
                }
                let subpath = rest.replace('.', "/");
                let resolved = if subpath.is_empty() {
                    base
                } else {
                    join_rel(&base, &subpath)
                };
                if !resolved.is_empty() {
                    mod_bases.push(resolved);
                }
            } else {
                let subpath = spec.replace('.', "/");
                if !consumer_dir.is_empty() {
                    mod_bases.push(join_rel(&join_rel(consumer_dir, "src"), &subpath));
                    mod_bases.push(join_rel(consumer_dir, &subpath));
                }
                mod_bases.push(join_rel("src", &subpath));
                mod_bases.push(subpath);
            }
            for base in mod_bases {
                for suffix in [".py", ".pyi", "/__init__.py"] {
                    let cand = format!("{base}{suffix}");
                    if let Some(art) = artifact_by_path.get(&cand) {
                        return Some(*art);
                    }
                }
                if let Some(list) = artifacts_by_dir.get(&base) {
                    if let Some(art) = list.first() {
                        return Some(*art);
                    }
                }
            }
            None
        }
        "rust" => {
            if let Some(rel_manifest) = spec.strip_prefix("CARGO_MANIFEST_DIR:") {
                if let Some(resolved) = resolve_rel_path(consumer_dir, rel_manifest) {
                    if let Some(art) = artifact_by_path.get(&resolved) {
                        return Some(*art);
                    }
                }
            } else if let Some(mod_name) = spec.strip_prefix("mod:") {
                let stem = Path::new(source_rel)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                let mut cands = vec![
                    join_rel(&source_dir, &format!("{mod_name}.rs")),
                    join_rel(&source_dir, &format!("{mod_name}/mod.rs")),
                ];
                if !matches!(stem, "lib" | "main" | "mod") && !stem.is_empty() {
                    cands.push(join_rel(&source_dir, &format!("{stem}/{mod_name}.rs")));
                }
                for cand in cands {
                    if let Some(art) = artifact_by_path.get(&cand) {
                        return Some(*art);
                    }
                }
            } else {
                if let Some(resolved) = resolve_rel_path(&source_dir, spec) {
                    if let Some(art) = artifact_by_path.get(&resolved) {
                        return Some(*art);
                    }
                }
                if let Some(resolved) = resolve_rel_path(consumer_dir, spec) {
                    if let Some(art) = artifact_by_path.get(&resolved) {
                        return Some(*art);
                    }
                }
            }
            None
        }
        "go" => {
            // Go imports are module-prefixed package paths (e.g. `example.com/app/gen/pb`).
            // Match against generated directory suffixes.
            for (dir, list) in artifacts_by_dir {
                if dir.is_empty() {
                    continue;
                }
                if spec == dir || spec.ends_with(&format!("/{dir}")) {
                    if let Some(art) = list.first() {
                        return Some(*art);
                    }
                }
            }
            None
        }
        "c" | "cpp" => {
            for base in [
                source_dir.as_str(),
                consumer_dir,
                &join_rel(consumer_dir, "include"),
                "",
            ] {
                if let Some(resolved) = resolve_rel_path(base, spec) {
                    if let Some(art) = artifact_by_path.get(&resolved) {
                        return Some(*art);
                    }
                }
            }
            // Suffix match for generated headers included via `-I<gen_dir>`.
            let suffix = format!("/{spec}");
            for (path, art) in artifact_by_path {
                if path == spec || path.ends_with(&suffix) {
                    return Some(*art);
                }
            }
            None
        }
        "protobuf" | "nickel" => {
            if let Some(resolved) = resolve_rel_path(&source_dir, spec) {
                if let Some(art) = artifact_by_path.get(&resolved) {
                    return Some(*art);
                }
            }
            if let Some(art) = artifact_by_path.get(spec) {
                return Some(*art);
            }
            None
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Bounded standalone scanner (used by `init` without touching `audit/scan.rs`)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct BoundedWalk {
    cargo_dirs: Vec<String>,
    package_json_dirs: Vec<String>,
    pyproject_dirs: Vec<String>,
    openapi_configs: Vec<String>,
    proto_files: Vec<String>,
    nickel_files: Vec<String>,
    source_files: Vec<String>,
    truncated: bool,
}

fn walk_workspace_bounded(root: &Path) -> BoundedWalk {
    let mut walk = BoundedWalk::default();
    let stats = walk_bounded(root, INIT_WALK_LIMITS, |rel_dir, name, rel_path| {
        match name {
            "Cargo.toml" => walk.cargo_dirs.push(rel_dir.to_owned()),
            "package.json" => walk.package_json_dirs.push(rel_dir.to_owned()),
            "pyproject.toml" => walk.pyproject_dirs.push(rel_dir.to_owned()),
            _ => {}
        }
        if is_openapi_config_name(name, rel_path) {
            walk.openapi_configs.push(rel_path.to_owned());
        }
        if name.ends_with(".proto") {
            walk.proto_files.push(rel_path.to_owned());
        }
        if name.ends_with(".ncl") {
            walk.nickel_files.push(rel_path.to_owned());
        }
        if is_source_candidate(rel_path) {
            walk.source_files.push(rel_path.to_owned());
        }
    });
    walk.truncated = stats.truncated;
    sort_dedup_all(&mut [
        &mut walk.cargo_dirs,
        &mut walk.package_json_dirs,
        &mut walk.pyproject_dirs,
        &mut walk.openapi_configs,
        &mut walk.proto_files,
        &mut walk.nickel_files,
        &mut walk.source_files,
    ]);
    walk
}

/// Adoption considers every language it can route (including JSON), unlike
/// `audit`'s header scan, but shares its lockfile/build-file exclusions.
fn is_source_candidate(rel: &str) -> bool {
    !is_excluded_source_path(rel) && language_for_path(rel).is_some()
}

fn detect_generated_header(text: &str) -> Option<String> {
    detect_generated_header_with(text, GenericMarkers::Leading)
}

// ---------------------------------------------------------------------------
// Path & symlink-safe I/O helpers
// ---------------------------------------------------------------------------

fn is_declared_path(declared: &BTreeSet<String>, rel: &str) -> bool {
    declared.contains(rel)
        || declared
            .iter()
            .any(|d| !d.is_empty() && rel.starts_with(&format!("{d}/")))
}

fn resolve_rel_path(base_dir: &str, rel: &str) -> Option<String> {
    if rel.is_empty() || rel.contains('\0') {
        return None;
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return None;
    }
    let mut parts: Vec<String> = if base_dir.is_empty() {
        Vec::new()
    } else {
        base_dir.split('/').map(str::to_owned).collect()
    };
    for comp in p.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(s) => parts.push(s.to_str()?.to_owned()),
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn sanitize_name(raw: &str) -> String {
    let mapped: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = mapped.trim_start_matches('-');
    if trimmed.is_empty() {
        "generated".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn is_valid_pkg_path(pkg: &str) -> bool {
    pkg.split('/').all(|seg| {
        let mut chars = seg.chars();
        match chars.next() {
            Some(c) if c.is_ascii_alphanumeric() || c == '_' => {}
            _ => return false,
        }
        chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn generated_headers_distinguish_file_markers_from_documentation() {
        assert!(detect_generated_header("//! Methods generated by a macro.").is_none());
        assert!(detect_generated_header("// Generated by a tool").is_some());
        assert!(detect_generated_header("# Generated from schema.proto").is_some());
    }

    #[test]
    fn extracts_cross_language_imports_statically() {
        let ts = r#"
// import './ignored'
import { listItems, type Item } from './client/sdk.gen';
export * from '../generated/types.js';
const cfg = require('./gen/config.json');
"#;
        let ts_imports = extract_imports("typescript", ts);
        assert!(
            ts_imports.contains(&"./client/sdk.gen".to_owned()),
            "{ts_imports:?}"
        );
        assert!(
            ts_imports.contains(&"../generated/types.js".to_owned()),
            "{ts_imports:?}"
        );
        assert!(
            ts_imports.contains(&"./gen/config.json".to_owned()),
            "{ts_imports:?}"
        );
        assert!(
            !ts_imports.iter().any(|s| s.contains("ignored")),
            "{ts_imports:?}"
        );

        let py = "from .gen import schema_pb2\nimport app.generated.types as t\n";
        let py_imports = extract_imports("python", py);
        assert!(
            py_imports.contains(&".gen.schema_pb2".to_owned()),
            "{py_imports:?}"
        );
        assert!(
            py_imports.contains(&"app.generated.types".to_owned()),
            "{py_imports:?}"
        );

        let rs = r#"
include!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/generated/proto.rs"));
const CFG: &str = include_str!("../gen/schema.json");
mod generated_types;
"#;
        let rs_imports = extract_imports("rust", rs);
        assert!(
            rs_imports.contains(&"CARGO_MANIFEST_DIR:src/generated/proto.rs".to_owned()),
            "{rs_imports:?}"
        );
        assert!(
            rs_imports.contains(&"../gen/schema.json".to_owned()),
            "{rs_imports:?}"
        );
        assert!(
            rs_imports.contains(&"mod:generated_types".to_owned()),
            "{rs_imports:?}"
        );

        let go = "package main\nimport (\n    \"fmt\"\n    pb \"github.com/org/repo/gen/pb\"\n)\n";
        let go_imports = extract_imports("go", go);
        assert!(
            go_imports.contains(&"github.com/org/repo/gen/pb".to_owned()),
            "{go_imports:?}"
        );

        let cpp = "#include \"generated/version.h\"\n#include <pb/service.hpp>\n";
        let cpp_imports = extract_imports("cpp", cpp);
        assert!(
            cpp_imports.contains(&"generated/version.h".to_owned()),
            "{cpp_imports:?}"
        );
        assert!(
            cpp_imports.contains(&"pb/service.hpp".to_owned()),
            "{cpp_imports:?}"
        );
    }

    #[test]
    fn discovers_cross_language_import_and_concrete_migration_proposal() {
        let ws = tempfile::tempdir().unwrap();
        let root = ws.path();

        fs::create_dir_all(root.join("backend")).unwrap();
        fs::create_dir_all(root.join("frontend/src/client")).unwrap();
        fs::write(
            root.join("backend/pyproject.toml"),
            "[project]\nname = \"api\"\ndependencies = [\"fastapi\"]\n",
        )
        .unwrap();
        fs::write(
            root.join("frontend/package.json"),
            r#"{"name":"web","scripts":{"typecheck":"tsc --noEmit"}}"#,
        )
        .unwrap();
        fs::write(
            root.join("frontend/pnpm-lock.yaml"),
            "lockfileVersion: '9.0'\n",
        )
        .unwrap();
        fs::write(
            root.join("frontend/openapi-ts.config.ts"),
            "export default { input: './openapi.json', output: './src/client' };\n",
        )
        .unwrap();
        fs::write(
            root.join("frontend/src/client/sdk.gen.ts"),
            "// This file is auto-generated by @hey-api/openapi-ts\nexport const ping = () => 'ok';\n",
        )
        .unwrap();
        fs::write(
            root.join("frontend/src/client/types.gen.ts"),
            "// This file is auto-generated by @hey-api/openapi-ts\nexport type Ping = string;\n",
        )
        .unwrap();
        fs::write(
            root.join("frontend/src/App.tsx"),
            "import { ping } from './client/sdk.gen';\nexport const App = () => ping();\n",
        )
        .unwrap();

        let discovery = discover_for_init(
            root,
            &[ConsumerTargetHint {
                package: "frontend".to_owned(),
                label: "//frontend:web".to_owned(),
                rule: "pnpm_workspace".to_owned(),
            }],
        );

        assert_eq!(discovery.links.len(), 1, "{:?}", discovery.links);
        let link = &discovery.links[0];
        assert_eq!(link.source_file, "frontend/src/App.tsx");
        assert_eq!(link.generated_file, "frontend/src/client/sdk.gen.ts");
        assert_eq!(link.consumer_target, "//frontend:web");
        assert_eq!(link.route_attr, "data");
        assert_eq!(
            link.route_destination.as_deref(),
            Some("src/client/sdk.gen.ts")
        );
        assert!(
            link.cross_language,
            "FastAPI -> TS import should be cross-language"
        );

        assert_eq!(discovery.migrations.len(), 1, "{:?}", discovery.migrations);
        let mig = &discovery.migrations[0];
        assert_eq!(mig.generated_path, "frontend/src/client/");
        assert_eq!(mig.consumer_target, "//frontend:web");
        assert_eq!(mig.route_attr, "data");
        assert_eq!(mig.route_destination.as_deref(), Some("src/client"));
        assert_eq!(mig.gitignore_entry, "/frontend/src/client/");
        assert!(
            mig.build_snippet.contains("data = {"),
            "{}",
            mig.build_snippet
        );
        assert!(mig
            .materialize_snippet
            .contains("target = \"//frontend:web\""));
    }
}
