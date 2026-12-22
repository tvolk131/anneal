//! Target graph, `anneal.toml`, declared generated routes, and consumer/materialization checks.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

use anneal_core::Label;
use anneal_loader::{load_workspace, TargetDecl, TargetGraph};
use anneal_query::interpret::{self, Producer};
use anneal_rules::{builtin_rules, AttrValue};
use serde::Serialize;

use super::scan::{
    display_dir, join_rel, normalize_rel, read_bounded_text, WorkspaceScan, MAX_MANIFEST_BYTES,
};
use super::{Basis, Finding, Proposal, Severity};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GraphSummary {
    pub configured: bool,
    pub targets: usize,
    pub packages: usize,
    pub rules: BTreeMap<String, usize>,
    pub materialize_entries: usize,
    pub native_checks: usize,
    pub setup_installs: usize,
}

#[derive(Debug, Clone, Default)]
pub(super) struct MaterializeEntry {
    pub target: String,
    pub tracked: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct NativeCheckEntry {
    pub cwd: String,
    pub argv: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct AnnealConfig {
    pub verification_error: Option<String>,
    pub materialize: Vec<MaterializeEntry>,
    pub native_checks: Vec<NativeCheckEntry>,
    pub setup_installs: usize,
    /// Raw `[audit]` table, validated by the hygiene pass.
    pub audit: Option<toml::Value>,
    /// `[[verify.required]]` `target` and `when` labels as written.
    pub required_labels: Vec<String>,
    /// `[[setup.install]]` argv words, searched for label mentions.
    pub setup_argv: Vec<String>,
}

#[derive(Debug, Clone)]
pub(super) struct DeclaredRoute {
    pub consumer: String,
    pub consumer_kind: String,
    pub consumer_pkg: String,
    pub attr: &'static str,
    pub producer: Option<String>,
    pub destination: String,
    directory: bool,
    pub workspace_path: String,
}

#[derive(Debug, Clone)]
pub(super) struct ProducerOutput {
    pub producer: String,
    pub producer_kind: String,
    pub workspace_path: String,
}

#[derive(Debug, Clone)]
pub(super) struct ConsumerRef {
    pub label: String,
    pub kind: String,
}

pub(super) struct GraphContext {
    pub graph: TargetGraph,
    pub config: AnnealConfig,
    pub summary: GraphSummary,
    pub routes: Vec<DeclaredRoute>,
    pub direct_outputs: Vec<ProducerOutput>,
    pub declared_generated_paths: BTreeSet<String>,
    pub rdeps: BTreeMap<String, Vec<ConsumerRef>>,
    targets_by_pkg: BTreeMap<String, Vec<Label>>,
    mentions_exact: HashSet<String>,
    cmds: Vec<String>,
    js_scripts_by_pkg: BTreeMap<String, BTreeSet<String>>,
    normalized_native_checks: Vec<(String, Vec<String>)>,
}

impl GraphContext {
    pub(super) fn load(root: &Path, allow_load_error: bool) -> Result<Self, String> {
        let graph = match load_workspace(root, &builtin_rules()) {
            Ok(g) => g,
            Err(_) if allow_load_error => TargetGraph::default(),
            Err(e) => return Err(format!("loading workspace BUILD files: {e}")),
        };
        let config = match parse_anneal_toml(root, &graph) {
            Ok(c) => c,
            Err(_) if allow_load_error => AnnealConfig::default(),
            Err(e) => return Err(e),
        };

        let mut rules = BTreeMap::new();
        let mut packages = BTreeSet::new();
        let mut routes = Vec::new();
        let mut direct_outputs = Vec::new();
        let mut declared_generated_paths = BTreeSet::new();
        let mut rdeps: BTreeMap<String, Vec<ConsumerRef>> = BTreeMap::new();
        let mut targets_by_pkg: BTreeMap<String, Vec<Label>> = BTreeMap::new();
        let mut mentions_exact: HashSet<String> = HashSet::new();
        let mut cmds: Vec<String> = Vec::new();
        let mut js_scripts_by_pkg: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

        for decl in graph.targets() {
            *rules.entry(decl.kind.clone()).or_insert(0) += 1;
            let pkg = decl.label.package();
            packages.insert(pkg.to_owned());
            let consumer_label = decl.label.base().to_string();
            for dep in &decl.deps {
                let dep_base = dep.base().to_string();
                let entry = rdeps.entry(dep_base).or_default();
                if !entry.iter().any(|c| c.label == consumer_label) {
                    entry.push(ConsumerRef {
                        label: consumer_label.clone(),
                        kind: decl.kind.clone(),
                    });
                }
            }

            // Preserve reverse edges into external builds, but do not claim
            // local manifests or materialization paths for archive contents.
            if decl.attrs.label("src").is_ok() && decl.kind.ends_with("_workspace") {
                continue;
            }
            targets_by_pkg
                .entry(pkg.to_owned())
                .or_default()
                .push(decl.label.base());

            for src in crate::discover::local_sources(decl) {
                mentions_exact.insert(src.to_owned());
                mentions_exact.insert(join_rel(pkg, src));
            }
            if let Ok(Some(cmd)) = decl.attrs.string_opt("cmd") {
                cmds.push(cmd.to_owned());
            }
            if matches!(decl.kind.as_str(), "pnpm_workspace" | "npm_workspace") {
                if let Ok(Some(scripts)) = decl.attrs.dict_opt("scripts") {
                    let entry = js_scripts_by_pkg.entry(pkg.to_owned()).or_default();
                    for name in scripts.keys() {
                        entry.insert(name.clone());
                    }
                }
            }

            // Collect routed generated inputs (`deps` and `data` dicts).
            for attr in ["data", "deps"] {
                let Some(AttrValue::LabelKeyedStringDict(pairs)) = decl.attrs.get(attr) else {
                    continue;
                };
                for (source, raw_dest) in pairs {
                    let Some(destination) = normalize_rel(raw_dest) else {
                        continue;
                    };
                    let producer = match interpret::producer(&graph, source) {
                        Producer::SourceOnly => continue,
                        Producer::Generated(concrete) => Some(concrete.label.base().to_string()),
                        Producer::Unidentifiable => None,
                    };
                    // The selected output group may come from the route itself or be
                    // pinned by an alias on the way to the producer.
                    let directory = interpret::resolve(&graph, source)
                        .is_ok_and(|r| routes_directory(r.decl, r.subtarget()));
                    let workspace_path = join_rel(pkg, &destination);
                    declared_generated_paths.insert(workspace_path.clone());
                    mentions_exact.insert(workspace_path.clone());
                    mentions_exact.insert(destination.clone());
                    routes.push(DeclaredRoute {
                        consumer: consumer_label.clone(),
                        consumer_kind: decl.kind.clone(),
                        consumer_pkg: pkg.to_owned(),
                        attr,
                        producer,
                        destination,
                        directory,
                        workspace_path,
                    });
                }
            }

            // Collect direct declared producer output paths (`outs`, `out_dirs`, `out`, `wheel`).
            for out_rel in declared_producer_outputs(decl) {
                let workspace_path = join_rel(pkg, &out_rel);
                declared_generated_paths.insert(workspace_path.clone());
                direct_outputs.push(ProducerOutput {
                    producer: consumer_label.clone(),
                    producer_kind: decl.kind.clone(),
                    workspace_path,
                });
            }
        }

        for consumers in rdeps.values_mut() {
            consumers.sort_by(|a, b| a.label.cmp(&b.label));
        }

        let normalized_native_checks: Vec<(String, Vec<String>)> = config
            .native_checks
            .iter()
            .map(|c| (normalize_cwd(&c.cwd), c.argv.clone()))
            .collect();

        let summary = GraphSummary {
            configured: !graph.is_empty(),
            targets: graph.len(),
            packages: packages.len(),
            rules,
            materialize_entries: config.materialize.len(),
            native_checks: config.native_checks.len(),
            setup_installs: config.setup_installs,
        };

        Ok(Self {
            graph,
            config,
            summary,
            routes,
            direct_outputs,
            declared_generated_paths,
            rdeps,
            targets_by_pkg,
            mentions_exact,
            cmds,
            js_scripts_by_pkg,
            normalized_native_checks,
        })
    }

    pub(super) fn has_rule_in_pkg(&self, pkg: &str, kinds: &[&str]) -> bool {
        self.targets_by_pkg.get(pkg).is_some_and(|labels| {
            labels.iter().any(|label| {
                self.graph
                    .get(label)
                    .is_some_and(|d| kinds.contains(&d.kind.as_str()))
            })
        })
    }

    pub(super) fn targets_in_pkg(&self, pkg: &str) -> Vec<&TargetDecl> {
        self.targets_by_pkg
            .get(pkg)
            .map(|labels| labels.iter().filter_map(|l| self.graph.get(l)).collect())
            .unwrap_or_default()
    }

    /// Declared script names on `pnpm_workspace` or `npm_workspace` targets in `pkg`.
    pub(super) fn js_workspace_scripts(&self, pkg: &str) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for decl in self.targets_in_pkg(pkg) {
            if !matches!(decl.kind.as_str(), "pnpm_workspace" | "npm_workspace") {
                continue;
            }
            if let Ok(Some(scripts)) = decl.attrs.dict_opt("scripts") {
                for (name, spec) in scripts {
                    let kind = spec
                        .as_dict()
                        .and_then(|t| t.get("kind"))
                        .and_then(AttrValue::as_str)
                        .unwrap_or("unknown");
                    out.insert(name.clone(), kind.to_owned());
                }
            }
        }
        out
    }

    pub(super) fn has_native_check_in_dir(
        &self,
        dir: &str,
        pred: impl Fn(&[String]) -> bool,
    ) -> bool {
        let norm_dir = normalize_cwd(dir);
        self.normalized_native_checks
            .iter()
            .any(|(cwd, argv)| *cwd == norm_dir && pred(argv))
    }

    /// Check whether any target in the graph (`srcs`, `src`, `cmd`, `scripts`, routed
    /// destinations) or any `[[verify.native]]` entry references `needle`.
    pub(super) fn graph_mentions(&self, pkg_hint: Option<&str>, needle: &str) -> bool {
        if self.mentions_exact.contains(needle) {
            return true;
        }
        if self.cmds.iter().any(|cmd| cmd.contains(needle)) {
            return true;
        }
        match pkg_hint {
            Some(pkg) => {
                if self
                    .js_scripts_by_pkg
                    .get(pkg)
                    .is_some_and(|scripts| scripts.contains(needle))
                {
                    return true;
                }
            }
            None => {
                if self
                    .js_scripts_by_pkg
                    .values()
                    .any(|scripts| scripts.contains(needle))
                {
                    return true;
                }
            }
        }
        let norm_hint = pkg_hint.map(normalize_cwd);
        self.normalized_native_checks.iter().any(|(cwd, argv)| {
            norm_hint.as_deref().is_none_or(|p| cwd == p)
                && argv.iter().any(|arg| arg.contains(needle))
        })
    }

    /// Check whether a workspace-relative file path is already covered by a declared
    /// generated route destination or direct producer output.
    pub(super) fn is_declared_generated_path(&self, rel: &str) -> bool {
        if self.declared_generated_paths.contains(rel) {
            return true;
        }
        let mut end = rel.len();
        while let Some(slash) = rel[..end].rfind('/') {
            if self.declared_generated_paths.contains(&rel[..slash]) {
                return true;
            }
            end = slash;
        }
        false
    }

    pub(super) fn materialize_for_target(&self, target: &str) -> Option<&MaterializeEntry> {
        self.config.materialize.iter().find(|m| m.target == target)
    }

    pub(super) fn is_tracked_by_materialize(&self, target: &str, path: &str) -> bool {
        self.materialize_for_target(target)
            .is_some_and(|m| m.tracked.iter().any(|p| p == path))
    }

    /// Check whether a workspace-relative directory has a `BUILD` file (not `BUILD.anneal`).
    pub(super) fn build_file_in_dir(&self, dir: &str) -> Option<&str> {
        self.graph.build_file(dir)
    }
}

pub(super) fn normalize_cwd(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        String::new()
    } else {
        normalize_rel(trimmed).unwrap_or_else(|| trimmed.to_owned())
    }
}

pub(super) fn tracked_matches_for_graph(
    root: &Path,
    ctx: &GraphContext,
    git: &super::scan::GitState,
) -> Option<BTreeMap<String, Vec<String>>> {
    if ctx.graph.is_empty() && ctx.config.materialize.is_empty() {
        return None;
    }
    git.tracked_matches_batch(
        root,
        ctx.routes
            .iter()
            .map(|r| r.workspace_path.as_str())
            .chain(ctx.direct_outputs.iter().map(|o| o.workspace_path.as_str())),
    )
}

/// Collect `(rel, is_directory)` ignore probes for untracked `[[materialize]]`
/// route destinations so they can be resolved in the same `git check-ignore`
/// batch as `scan::finalize_scan`.
pub(super) fn collect_materialize_ignore_queries(
    ctx: &GraphContext,
    tracked_map: Option<&BTreeMap<String, Vec<String>>>,
) -> Vec<(String, bool)> {
    if ctx.graph.is_empty() && ctx.config.materialize.is_empty() {
        return Vec::new();
    }
    let mut routes_by_consumer: BTreeMap<&str, Vec<&DeclaredRoute>> = BTreeMap::new();
    for route in &ctx.routes {
        routes_by_consumer
            .entry(route.consumer.as_str())
            .or_default()
            .push(route);
    }
    let mut queries = Vec::new();
    for entry in &ctx.config.materialize {
        if !entry.tracked.is_empty() {
            continue;
        }
        let Some(decl) = Label::parse(&entry.target)
            .ok()
            .and_then(|l| ctx.graph.get(&l.base()))
        else {
            continue;
        };
        if decl.kind == "alias" {
            continue;
        }
        let Some(consumer_routes) = routes_by_consumer.get(entry.target.as_str()) else {
            continue;
        };
        for route in consumer_routes {
            let Some(norm) = normalize_rel(&route.workspace_path) else {
                continue;
            };
            let tracked = tracked_map
                .and_then(|map| map.get(&norm))
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if tracked.is_empty() {
                queries.push((norm, route.directory));
            }
        }
    }
    queries
}

pub(super) fn audit_graph(
    ctx: &GraphContext,
    scan: &WorkspaceScan,
    tracked_map: Option<&BTreeMap<String, Vec<String>>>,
    ignored_routes: &BTreeSet<(String, bool)>,
    facts: &mut Vec<Finding>,
    heuristics: &mut Vec<Finding>,
    proposals: &mut Vec<Proposal>,
) {
    if let Some(err) = &ctx.config.verification_error {
        facts.push(Finding {
            code: "invalid_verification_policy",
            basis: Basis::Fact,
            severity: Severity::High,
            subject: "anneal.toml".into(),
            summary: "The verification policy cannot be applied".into(),
            evidence: vec![err.clone()],
            suggestion: "Check the declared labels and operations with anneal describe and anneal guide verification.".into(),
        });
    }
    if ctx.graph.is_empty() && ctx.config.materialize.is_empty() {
        return;
    }

    let mut routes_by_consumer: BTreeMap<&str, Vec<&DeclaredRoute>> = BTreeMap::new();
    for route in &ctx.routes {
        routes_by_consumer
            .entry(route.consumer.as_str())
            .or_default()
            .push(route);
    }

    let tracked_for = |rel: &str| -> Option<&[String]> {
        let map = tracked_map?;
        let norm = normalize_rel(rel)?;
        map.get(&norm).map(Vec::as_slice)
    };

    // 1. Validate `[[materialize]]` entries against the target graph (FACT).
    for entry in &ctx.config.materialize {
        let parsed = Label::parse(&entry.target).ok();
        let decl = parsed.as_ref().and_then(|l| ctx.graph.get(&l.base()));
        match decl {
            None => {
                facts.push(Finding {
                    code: "materialize_missing_target",
                    basis: Basis::Fact,
                    severity: Severity::High,
                    subject: entry.target.clone(),
                    summary: format!(
                        "anneal.toml [[materialize]] references `{}`, which does not exist in the target graph",
                        entry.target
                    ),
                    evidence: vec![format!("anneal.toml: [[materialize]] target = \"{}\"", entry.target)],
                    suggestion: format!(
                        "Remove the stale [[materialize]] entry for `{}` or declare the consumer target in its BUILD file.",
                        entry.target
                    ),
                });
            }
            Some(d) if d.kind == "alias" => {
                let actual = interpret::alias_actual(d)
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "<concrete target>".to_owned());
                facts.push(Finding {
                    code: "materialize_alias_target",
                    basis: Basis::Fact,
                    severity: Severity::High,
                    subject: entry.target.clone(),
                    summary: format!(
                        "anneal.toml [[materialize]] points at alias `{}`; materialize requires the concrete consumer target",
                        entry.target
                    ),
                    evidence: vec![
                        format!("anneal.toml: [[materialize]] target = \"{}\"", entry.target),
                        format!("{} is an alias to {}", entry.target, actual),
                    ],
                    suggestion: format!(
                        "Point [[materialize]] at `{actual}` directly instead of alias `{}`.",
                        entry.target
                    ),
                });
            }
            Some(_) => {
                let consumer_routes = routes_by_consumer
                    .get(entry.target.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                if consumer_routes.is_empty() {
                    facts.push(Finding {
                        code: "materialize_no_routes",
                        basis: Basis::Fact,
                        severity: Severity::Medium,
                        subject: entry.target.clone(),
                        summary: format!(
                            "anneal.toml [[materialize]] lists `{}`, which routes no generated inputs via deps or data",
                            entry.target
                        ),
                        evidence: vec![format!(
                            "anneal.toml: [[materialize]] target = \"{}\"",
                            entry.target
                        )],
                        suggestion: format!(
                            "Route generated producer outputs into `{}` via `deps` or `data`, or remove the unused [[materialize]] entry.",
                            entry.target
                        ),
                    });
                } else if entry.tracked.is_empty() && scan.git.in_repo {
                    for route in consumer_routes {
                        let tracked = tracked_for(&route.workspace_path).unwrap_or(&[]);
                        if !tracked.is_empty() {
                            continue;
                        }
                        let Some(norm) = normalize_rel(&route.workspace_path) else {
                            continue;
                        };
                        let is_ignored = (!route.directory && scan.ignored.contains(&norm))
                            || ignored_routes.contains(&(norm, route.directory));
                        if !is_ignored {
                            facts.push(Finding {
                                code: "materialize_destination_unignored",
                                basis: Basis::Fact,
                                severity: Severity::Medium,
                                subject: route.workspace_path.clone(),
                                summary: format!(
                                    "materialized destination `{}` for `{}` is not gitignored (`anneal setup` requires ignored destinations)",
                                    route.workspace_path, entry.target
                                ),
                                evidence: vec![
                                    format!(
                                        "{} routes {} -> {} via {}",
                                        route.consumer,
                                        route.producer.as_deref().unwrap_or("<producer>"),
                                        route.workspace_path,
                                        route.attr
                                    ),
                                    format!("git check-ignore reports `{}` is not ignored", route.workspace_path),
                                ],
                                suggestion: format!(
                                    "Add `/{}` to `.gitignore` so `anneal setup` can populate it cleanly without dirtying Git status.",
                                    route.workspace_path
                                ),
                            });
                        }
                    }
                }
            }
        }
    }

    // 2. Declared generated paths committed in Git (FACT).
    let mut reported_committed_paths: BTreeSet<String> = BTreeSet::new();
    for route in &ctx.routes {
        if let Some(tracked) = tracked_for(&route.workspace_path) {
            if !tracked.is_empty() {
                let tracked_configured = tracked
                    .iter()
                    .all(|p| ctx.is_tracked_by_materialize(&route.consumer, p));
                reported_committed_paths.insert(route.workspace_path.clone());
                for p in tracked {
                    reported_committed_paths.insert(p.clone());
                }
                let producer_str = route.producer.as_deref().unwrap_or("<unknown producer>");
                let mut evidence = vec![
                    format!(
                        "{} ({}) routes {} via `{}` -> `{}`",
                        route.consumer,
                        route.consumer_kind,
                        producer_str,
                        route.attr,
                        route.workspace_path
                    ),
                    format!(
                        "git ls-files reports {} tracked file(s): {}",
                        tracked.len(),
                        preview_list(tracked, 4)
                    ),
                ];
                if tracked_configured {
                    evidence.push(format!(
                        "anneal.toml [[materialize]] declares tracked compatibility list for {}",
                        route.consumer
                    ));
                    facts.push(Finding {
                        code: "declared_generated_committed",
                        basis: Basis::Fact,
                        severity: Severity::Info,
                        subject: route.workspace_path.clone(),
                        summary: format!(
                            "declared generated destination `{}` (consumer `{}`) is committed in Git under [[materialize]] tracked compatibility mode",
                            route.workspace_path, route.consumer
                        ),
                        evidence,
                        suggestion: format!(
                            "In CI run `anneal materialize {} --check` (`anneal setup --check` skips tracked groups). If upstream distribution does not require committed copies, migrate out of Git: add `/{}` to `.gitignore`, run `git rm {}`, remove `tracked` from [[materialize]], and run `anneal setup`.",
                            route.consumer,
                            route.workspace_path,
                            tracked.join(" ")
                        ),
                    });
                    proposals.push(Proposal {
                        basis: Basis::Fact,
                        kind: "migrate_generated_out_of_git",
                        subject: route.workspace_path.clone(),
                        summary: format!(
                            "Migrate tracked generated path `{}` out of Git (currently tracked compatibility mode on `{}`)",
                            route.workspace_path, route.consumer
                        ),
                        commands: vec![
                            format!("git rm {}", route.workspace_path),
                            "anneal verify --full".to_owned(),
                            "anneal setup".to_owned(),
                        ],
                    });
                } else {
                    facts.push(Finding {
                        code: "declared_generated_committed",
                        basis: Basis::Fact,
                        severity: Severity::High,
                        subject: route.workspace_path.clone(),
                        summary: format!(
                            "declared generated destination `{}` (consumer `{}`) is tracked in Git without a [[materialize]] tracked list",
                            route.workspace_path, route.consumer
                        ),
                        evidence,
                        suggestion: format!(
                            "`anneal setup` and `anneal materialize` refuse to overwrite tracked paths. Preferred: add `/{}` to `.gitignore`, run `git rm {}`, configure `[[materialize]] target = \"{}\"` (without `tracked`), and run `anneal setup`. If committed copies are required upstream, declare `tracked = [...]` explicitly on a dedicated consumer.",
                            route.workspace_path,
                            tracked.join(" "),
                            route.consumer
                        ),
                    });
                    proposals.push(Proposal {
                        basis: Basis::Fact,
                        kind: "migrate_generated_out_of_git",
                        subject: route.workspace_path.clone(),
                        summary: format!(
                            "Stop tracking declared generated path `{}` in Git and prepare native copies with `anneal setup`",
                            route.workspace_path
                        ),
                        commands: vec![
                            format!("git rm {}", route.workspace_path),
                            "anneal verify --full".to_owned(),
                            "anneal setup".to_owned(),
                        ],
                    });
                }
            }
        }
    }

    // Also check direct producer output paths (`genrule.outs`, `nickel_eval.out`, etc.)
    // when committed in Git and not already reported as a routed destination.
    for out in &ctx.direct_outputs {
        if reported_committed_paths.contains(&out.workspace_path) {
            continue;
        }
        if let Some(tracked) = tracked_for(&out.workspace_path) {
            if !tracked.is_empty() {
                reported_committed_paths.insert(out.workspace_path.clone());
                facts.push(Finding {
                    code: "declared_generated_committed",
                    basis: Basis::Fact,
                    severity: Severity::Medium,
                    subject: out.workspace_path.clone(),
                    summary: format!(
                        "declared output `{}` of `{}` ({}) is also committed in Git",
                        out.workspace_path, out.producer, out.producer_kind
                    ),
                    evidence: vec![
                        format!("{} ({}) declares output `{}`", out.producer, out.producer_kind, out.workspace_path),
                        format!("git ls-files reports tracked file(s): {}", preview_list(tracked, 4)),
                    ],
                    suggestion: format!(
                        "Route `{}` to consumers via `deps`/`data` and remove `{}` from Git (or use a dedicated `[[materialize]]` tracked group if checked-in copies are required).",
                        out.producer, out.workspace_path
                    ),
                });
            }
        }
    }

    // 3. Generated route destination duplicated in consumer's own `srcs` (FACT).
    for route in &ctx.routes {
        let Ok(label) = Label::parse(&route.consumer) else {
            continue;
        };
        let Some(decl) = ctx.graph.get(&label) else {
            continue;
        };
        let in_srcs = decl.attrs.string_list_opt("srcs").ok().is_some_and(|list| {
            list.iter()
                .filter_map(|s| normalize_rel(s))
                .any(|s| s == route.destination)
        }) || decl
            .attrs
            .string_opt("src")
            .ok()
            .flatten()
            .and_then(normalize_rel)
            .is_some_and(|s| s == route.destination);
        if in_srcs {
            facts.push(Finding {
                code: "generated_path_in_srcs",
                basis: Basis::Fact,
                severity: Severity::High,
                subject: route.consumer.clone(),
                summary: format!(
                    "`{}` routes generated `{}` via `{}` but also lists `{}` in `srcs`",
                    route.consumer, route.workspace_path, route.attr, route.destination
                ),
                evidence: vec![
                    format!(
                        "{} declares {} -> `{}`",
                        route.consumer, route.attr, route.destination
                    ),
                    format!("{} also lists `{}` in srcs/src", route.consumer, route.destination),
                ],
                suggestion: format!(
                    "Remove `{}` from `srcs` on `{}` so clean checkouts without generated copies still build.",
                    route.destination, route.consumer
                ),
            });
        }
    }

    // 4. Missing consumers: unconsumed producers (FACT) and drift-check-only producers (HEURISTIC).
    let materialized_targets: BTreeSet<&str> = ctx
        .config
        .materialize
        .iter()
        .map(|m| m.target.as_str())
        .collect();

    for decl in ctx.graph.targets() {
        if !is_generator_rule(decl) {
            continue;
        }
        let label = decl.label.base().to_string();
        let consumers = ctx.rdeps.get(&label).map(Vec::as_slice).unwrap_or(&[]);
        if consumers.is_empty() && !materialized_targets.contains(label.as_str()) {
            let outs = declared_producer_outputs(decl);
            let outs_desc = if outs.is_empty() {
                "outputs".to_owned()
            } else {
                preview_list(&outs, 3)
            };
            facts.push(Finding {
                code: "unconsumed_producer",
                basis: Basis::Fact,
                severity: Severity::Medium,
                subject: label.clone(),
                summary: format!(
                    "generator `{label}` ({}) produces {outs_desc} but has no downstream consumers in the target graph",
                    decl.kind
                ),
                evidence: vec![
                    format!("{label} is a `{}` target", decl.kind),
                    "0 reverse dependencies in TargetGraph; not listed in [[materialize]]".to_owned(),
                ],
                suggestion: format!(
                    "Route `{label}` into its actual build/test consumer via `deps` or `data` (e.g. `deps = {{\"{label}\": \"<dest>\"}}`), or remove it if obsolete."
                ),
            });
            proposals.push(Proposal {
                basis: Basis::Fact,
                kind: "wire_missing_consumer",
                subject: label.clone(),
                summary: format!(
                    "Wire unconsumed producer `{label}` into its real consumer target via `deps` or `data`"
                ),
                commands: vec![format!("anneal rdeps {label}")],
            });
        } else if !consumers.is_empty()
            && !materialized_targets.contains(label.as_str())
            && consumers
                .iter()
                .all(|c| matches!(c.kind.as_str(), "command_test" | "browser_test"))
        {
            let test_names: Vec<String> = consumers.iter().map(|c| c.label.clone()).collect();
            heuristics.push(Finding {
                code: "drift_check_only_producer",
                basis: Basis::Heuristic,
                severity: Severity::Medium,
                subject: label.clone(),
                summary: format!(
                    "generator `{label}` ({}) is only consumed by `command_test` target(s) ({}) and no build/workspace consumer",
                    decl.kind,
                    preview_list(&test_names, 3)
                ),
                evidence: vec![
                    format!("all {} consumer(s) of {label} have kind `command_test`", consumers.len()),
                    "no cargo_workspace, pnpm_workspace, npm_workspace, python_workspace, genrule, tar_pkg, or oci_image depends on it".to_owned(),
                ],
                suggestion: format!(
                    "Verify whether the actual application/workspace build should consume `{label}` directly via `deps`/`data` instead of only comparing against a checked-in copy."
                ),
            });
        }
    }

    // 5. Missing [[materialize]] for consumers routing generated files into native project dirs (HEURISTIC).
    let native_manifest_dirs = collect_native_manifest_dirs(scan);
    for (consumer, consumer_routes) in routes_by_consumer {
        if materialized_targets.contains(consumer) {
            continue;
        }
        // Only flag consumers whose routed destinations land inside a native project tree
        // (and skip pure packaging targets like tar_pkg / oci_image that don't expose native source trees).
        if matches!(
            consumer_routes[0].consumer_kind.as_str(),
            "tar_pkg" | "oci_image" | "command_test" | "browser_test"
        ) {
            continue;
        }
        let mut matching_manifests = BTreeSet::new();
        let mut dest_paths = Vec::new();
        for r in &consumer_routes {
            dest_paths.push(r.workspace_path.clone());
            for (dir, manifest) in &native_manifest_dirs {
                let inside = if dir.is_empty() {
                    true
                } else {
                    r.consumer_pkg == *dir || r.workspace_path.starts_with(&format!("{dir}/"))
                };
                if inside {
                    matching_manifests.insert(join_rel(dir, manifest));
                }
            }
        }
        if !matching_manifests.is_empty() {
            let manifests: Vec<String> = matching_manifests.into_iter().collect();
            heuristics.push(Finding {
                code: "missing_materialize_config",
                basis: Basis::Heuristic,
                severity: Severity::Medium,
                subject: consumer.to_owned(),
                summary: format!(
                    "consumer `{consumer}` routes {} generated file(s) into a native project tree without a [[materialize]] entry in anneal.toml",
                    dest_paths.len()
                ),
                evidence: vec![
                    format!("routed generated paths: {}", preview_list(&dest_paths, 4)),
                    format!("native manifests in scope: {}", preview_list(&manifests, 4)),
                    "no matching [[materialize]] entry in anneal.toml".to_owned(),
                ],
                suggestion: format!(
                    "If native tools read these files in a fresh checkout, ignore the destinations in `.gitignore`, add `[[materialize]] target = \"{consumer}\"` to `anneal.toml`, and run `anneal setup`."
                ),
            });
            proposals.push(Proposal {
                basis: Basis::Heuristic,
                kind: "configure_materialize",
                subject: consumer.to_owned(),
                summary: format!(
                    "Add `[[materialize]] target = \"{consumer}\"` to `anneal.toml` so `anneal setup` populates generated inputs for native tools"
                ),
                commands: vec![
                    format!("anneal materialize {consumer} --check"),
                    "anneal setup".to_owned(),
                ],
            });
        }
    }

    // 6. CMake `BUILD` collision check (FACT if BUILD exists alongside CMakeLists.txt).
    for dir in &scan.cmake_dirs {
        if let Some(build_file) = ctx.build_file_in_dir(dir) {
            let file_name = build_file.rsplit('/').next().unwrap_or(build_file);
            if file_name == "BUILD" {
                facts.push(Finding {
                    code: "cmake_build_filename_collision",
                    basis: Basis::Fact,
                    severity: Severity::Medium,
                    subject: build_file.to_owned(),
                    summary: format!(
                        "`{build_file}` sits alongside `{}` and collides with CMake's default `build/` directory on case-insensitive filesystems",
                        join_rel(dir, "CMakeLists.txt")
                    ),
                    evidence: vec![
                        format!("found `{}` and `{build_file}` in `{}`", join_rel(dir, "CMakeLists.txt"), display_dir(dir)),
                    ],
                    suggestion: format!(
                        "Rename `{build_file}` to `{}` (`git mv {build_file} {}`) so `cmake -S . -B build` works on macOS/Windows.",
                        join_rel(dir, "BUILD.anneal"),
                        join_rel(dir, "BUILD.anneal")
                    ),
                });
            }
        }
    }
}

fn collect_native_manifest_dirs(scan: &WorkspaceScan) -> Vec<(String, &'static str)> {
    let mut out = Vec::new();
    for d in &scan.cargo_dirs {
        out.push((d.clone(), "Cargo.toml"));
    }
    for d in &scan.package_json_dirs {
        out.push((d.clone(), "package.json"));
    }
    for d in &scan.pyproject_dirs {
        out.push((d.clone(), "pyproject.toml"));
    }
    for d in &scan.cmake_dirs {
        out.push((d.clone(), "CMakeLists.txt"));
    }
    out
}

fn is_generator_rule(decl: &TargetDecl) -> bool {
    match decl.kind.as_str() {
        "genrule" | "nickel_eval" | "http_file" | "http_archive" => true,
        "python_workspace" => decl.attrs.get("generate").is_some(),
        "npm_workspace" | "pnpm_workspace" => !declared_producer_outputs(decl).is_empty(),
        _ => false,
    }
}

// A mapped dependency selects one output. Account for named script
// groups when a package also has unrelated file-producing scripts.
fn routes_directory(decl: &TargetDecl, group: Option<&str>) -> bool {
    match decl.kind.as_str() {
        "http_archive" => true,
        "python_workspace" if group == Some("env") => true,
        "python_workspace" | "genrule" => decl
            .attrs
            .string_list_opt("out_dirs")
            .is_ok_and(|paths| !paths.is_empty()),
        "npm_workspace" | "pnpm_workspace" => decl
            .attrs
            .dict_opt("scripts")
            .ok()
            .flatten()
            .is_some_and(|scripts| {
                scripts.iter().any(|(name, spec)| {
                    group.is_none_or(|g| g == name)
                        && spec
                            .as_dict()
                            .and_then(|s| s.get("output_dirs"))
                            .and_then(AttrValue::as_string_list)
                            .is_some_and(|paths| !paths.is_empty())
                })
            }),
        _ => false,
    }
}

pub(super) fn declared_producer_outputs(decl: &TargetDecl) -> Vec<String> {
    let mut out = Vec::new();
    match decl.kind.as_str() {
        "npm_workspace" | "pnpm_workspace" => {
            if let Ok(Some(scripts)) = decl.attrs.dict_opt("scripts") {
                for spec in scripts.values().filter_map(AttrValue::as_dict) {
                    for key in ["outputs", "output_dirs"] {
                        if let Some(paths) = spec.get(key).and_then(AttrValue::as_string_list) {
                            out.extend(paths.iter().filter_map(|s| normalize_rel(s)));
                        }
                    }
                }
            }
        }
        "genrule" | "python_workspace" if decl.attrs.get("wheel").is_none() => {
            if let Ok(outs) = decl.attrs.string_list_opt("outs") {
                out.extend(outs.iter().filter_map(|s| normalize_rel(s)));
            }
            if let Ok(out_dirs) = decl.attrs.string_list_opt("out_dirs") {
                out.extend(out_dirs.iter().filter_map(|s| normalize_rel(s)));
            }
        }
        "nickel_eval" => {
            let explicit = decl.attrs.string_opt("out").ok().flatten();
            let path = match explicit {
                Some(p) => normalize_rel(p),
                None => {
                    let ext = match decl.attrs.string_opt("format").ok().flatten() {
                        Some("toml") => "toml",
                        Some("yaml" | "yaml-documents") => "yaml",
                        Some("text") => "txt",
                        _ => "json",
                    };
                    Some(format!("output.{ext}"))
                }
            };
            if let Some(p) = path {
                out.push(p);
            }
        }
        "tar_pkg" => {
            if let Ok(Some(p)) = decl.attrs.string_opt("out") {
                if let Some(norm) = normalize_rel(p) {
                    out.push(norm);
                }
            }
        }
        "oci_image" => {
            if let Ok(Some(p)) = decl.attrs.string_opt("out") {
                if let Some(norm) = normalize_rel(p) {
                    out.push(norm);
                }
            }
        }
        "http_file" => {
            if let Ok(Some(p)) = decl.attrs.string_opt("out") {
                if let Some(norm) = normalize_rel(p) {
                    out.push(norm);
                }
            }
        }
        "http_archive" => {
            if let Ok(Some(p)) = decl.attrs.string_opt("out_dir") {
                if let Some(norm) = normalize_rel(p) {
                    out.push(norm);
                }
            }
        }
        "python_workspace" => {
            if let Ok(Some(w)) = decl.attrs.string_opt("wheel") {
                if let Some(norm) = normalize_rel(&format!("dist/{w}")) {
                    out.push(norm);
                }
            }
        }
        _ => {}
    }
    out.sort();
    out.dedup();
    out
}

fn parse_anneal_toml(root: &Path, graph: &TargetGraph) -> Result<AnnealConfig, String> {
    let Some(text) = read_bounded_text(root, "anneal.toml", MAX_MANIFEST_BYTES) else {
        return Ok(AnnealConfig::default());
    };
    let doc: toml::Value = text
        .parse()
        .map_err(|e| format!("parsing anneal.toml: {e}"))?;
    let mut cfg = AnnealConfig::default();
    // Use the audit's bounded, symlink-safe read, and the same policy and
    // target validation as verify. An empty selection validates every rule.
    if let Some(value) = doc.get("verify") {
        cfg.verification_error = value
            .clone()
            .try_into::<crate::verify::Verification>()
            .map_err(|err| err.to_string())
            .and_then(|policy| {
                crate::native_checks::validate_checks(root, &policy.native)?;
                crate::verify::requirements(graph, &policy.required, &[])
            })
            .err();
    }

    if let Some(arr) = doc.get("materialize").and_then(toml::Value::as_array) {
        for item in arr {
            let Some(tbl) = item.as_table() else {
                continue;
            };
            let Some(target) = tbl.get("target").and_then(toml::Value::as_str) else {
                continue;
            };
            let tracked = tbl
                .get("tracked")
                .and_then(toml::Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(toml::Value::as_str)
                        .filter_map(normalize_rel)
                        .collect()
                })
                .unwrap_or_default();
            cfg.materialize.push(MaterializeEntry {
                target: target.to_owned(),
                tracked,
            });
        }
    }

    if let Some(arr) = doc
        .get("verify")
        .and_then(|v| v.get("native"))
        .and_then(toml::Value::as_array)
    {
        for item in arr {
            let Some(tbl) = item.as_table() else {
                continue;
            };
            let cwd = tbl
                .get("cwd")
                .and_then(toml::Value::as_str)
                .unwrap_or(".")
                .to_owned();
            let argv = tbl
                .get("argv")
                .and_then(toml::Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(toml::Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            cfg.native_checks.push(NativeCheckEntry { cwd, argv });
        }
    }

    if let Some(arr) = doc
        .get("setup")
        .and_then(|s| s.get("install"))
        .and_then(toml::Value::as_array)
    {
        cfg.setup_installs = arr.iter().filter(|v| v.is_table()).count();
        cfg.setup_argv = arr
            .iter()
            .filter_map(|v| v.get("argv").and_then(toml::Value::as_array))
            .flatten()
            .filter_map(toml::Value::as_str)
            .map(str::to_owned)
            .collect();
    }

    if let Some(arr) = doc
        .get("verify")
        .and_then(|v| v.get("required"))
        .and_then(toml::Value::as_array)
    {
        for item in arr {
            let when = item.get("when").and_then(toml::Value::as_array);
            cfg.required_labels.extend(
                item.get("target")
                    .into_iter()
                    .chain(when.into_iter().flatten())
                    .filter_map(toml::Value::as_str)
                    .map(str::to_owned),
            );
        }
    }
    cfg.audit = doc.get("audit").cloned();

    Ok(cfg)
}

pub(super) fn preview_list(items: &[String], max: usize) -> String {
    if items.len() <= max {
        items.join(", ")
    } else {
        let head = items[..max].join(", ");
        format!("{head} (+{} more)", items.len() - max)
    }
}
