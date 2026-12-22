//! Production graph hygiene: intermediate targets that no repository
//! entrypoint reaches.
//!
//! Consumers own dependency edges (DESIGN.md, docs/rules.md). This pass never
//! asks a producer to list its consumers. It walks the declared `deps` of every
//! root (tests, services, workspaces, exports, aliases, tools, staged
//! manifests, `[[materialize]]` and `[[verify.required]]` targets, explicit
//! `[audit] entrypoints` and labels that repository scripts, CI files and docs
//! name) and reports the intermediate targets left over.
//!
//! A finding is definite only when the evidence is closed: the configuration
//! parsed, and either `[audit] entrypoints` lists every direct request and
//! export, or every target that could reach the intermediate only supplies
//! source inputs. Everything else is reported as uncertain.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use anneal_core::Label;
use anneal_loader::TargetDecl;
use serde::{Deserialize, Serialize};

use super::graph::{declared_producer_outputs, preview_list, GraphContext};
use super::scan::{join_rel, read_prefix_bytes, WorkspaceScan};
use super::{Basis, Finding, Proposal, Severity};

pub(super) const UNUSED: &str = "unused_intermediate";
pub(super) const UNREACHABLE: &str = "unreachable_intermediate";
pub(super) const UNUSED_OUTPUT: &str = "unused_output";
pub(super) const INVALID_POLICY: &str = "invalid_audit_policy";
pub(super) const UNMATCHED_ENTRYPOINT: &str = "audit_entrypoint_unmatched";

/// Codes emitted by this pass, excluded from `anneal init` onboarding hints.
pub(super) const CODES: &[&str] = &[
    UNUSED,
    UNREACHABLE,
    UNUSED_OUTPUT,
    INVALID_POLICY,
    UNMATCHED_ENTRYPOINT,
];

const MAX_MENTION_FILES: usize = 2048;
const MAX_MENTION_FILE_BYTES: usize = 256 * 1024;
const MAX_MENTION_TOTAL_BYTES: usize = 32 * 1024 * 1024;

/// Intermediates whose output someone might request directly (`anneal build`,
/// `anneal run`, `anneal stage`) or export. Without a closed entrypoint
/// policy an unreachable one is only uncertain.
const REQUESTABLE: &[&str] = &[
    "genrule",
    "nickel_eval",
    "http_file",
    "http_archive",
    "github_repository",
    "git_repository",
];

/// Intermediates that only supply inputs to a consumer. Requesting one alone
/// produces nothing a person or tool uses.
const INPUT_ONLY: &[&str] = &["filegroup", "patch_tree", "overlay_tree", "subtree"];

/// Files whose generation means `anneal stage` writes into the source tree for
/// a native tool to read.
const STAGED_NAMES: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "package.json",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "pnpm-lock.yaml",
    "pnpm-workspace.yaml",
    "yarn.lock",
    "pyproject.toml",
    "uv.lock",
    "go.mod",
    "go.sum",
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Enforcement {
    #[default]
    Warn,
    Deny,
}

/// Graph hygiene summary in `anneal audit --json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Hygiene {
    /// `closed` when `[audit] entrypoints` lists every direct request and
    /// export; `open` otherwise.
    pub entrypoints: &'static str,
    /// Whether `anneal audit --strict` blocks on `unused_intermediate`.
    pub unused_intermediates: Enforcement,
    /// Root counts by reason. A target can count under several reasons.
    pub roots: BTreeMap<&'static str, usize>,
    pub reachable: usize,
    pub intermediates: usize,
    pub definite_unused: usize,
    pub uncertain_unused: usize,
    pub unused_outputs: usize,
    pub mention_files: usize,
    /// False when missing evidence prevents definite findings.
    pub complete: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub incomplete: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct PolicySpec {
    entrypoints: Option<Vec<String>>,
    unused_intermediates: Option<Enforcement>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Pattern {
    Exact(Label),
    /// `//pkg/...` (or `//...` with an empty prefix).
    Recursive(String),
}

impl Pattern {
    fn parse(raw: &str) -> Result<Self, String> {
        if raw == "//..." {
            return Ok(Self::Recursive(String::new()));
        }
        if let Some(pkg) = raw.strip_prefix("//").and_then(|r| r.strip_suffix("/...")) {
            // Validate the package through the label grammar.
            let probe = Label::parse(&format!("//{pkg}:probe"))
                .map_err(|e| format!("entrypoint {raw:?}: {e}"))?;
            if probe.package().is_empty() {
                return Err(format!("entrypoint {raw:?}: empty package"));
            }
            return Ok(Self::Recursive(pkg.to_owned()));
        }
        let label = Label::parse(raw).map_err(|e| format!("entrypoint {raw:?}: {e}"))?;
        if label.subtarget().is_some() {
            return Err(format!(
                "entrypoint {raw:?}: name the base target without a [subtarget]"
            ));
        }
        Ok(Self::Exact(label))
    }

    fn matches(&self, label: &Label) -> bool {
        match self {
            Self::Exact(l) => l == label,
            Self::Recursive(p) => {
                p.is_empty()
                    || label.package() == p
                    || label
                        .package()
                        .strip_prefix(p.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            }
        }
    }
}

struct Policy {
    entrypoints: Option<Vec<(String, Pattern)>>,
    enforcement: Enforcement,
    error: Option<String>,
}

fn parse_policy(raw: Option<&toml::Value>) -> Policy {
    let mut policy = Policy {
        entrypoints: None,
        enforcement: Enforcement::Warn,
        error: None,
    };
    let Some(raw) = raw else {
        return policy;
    };
    let spec: PolicySpec = match raw.clone().try_into() {
        Ok(spec) => spec,
        Err(e) => {
            policy.error = Some(format!("anneal.toml [audit]: {e}"));
            return policy;
        }
    };
    policy.enforcement = spec.unused_intermediates.unwrap_or_default();
    if let Some(list) = spec.entrypoints {
        let mut parsed = Vec::new();
        let mut errors = Vec::new();
        for raw in list {
            match Pattern::parse(&raw) {
                Ok(p) => parsed.push((raw, p)),
                Err(e) => errors.push(e),
            }
        }
        if errors.is_empty() {
            policy.entrypoints = Some(parsed);
        } else {
            policy.error = Some(format!("anneal.toml [audit]: {}", errors.join("; ")));
        }
    }
    policy
}

struct Mentions {
    labels: BTreeMap<Label, String>,
    files: usize,
    incomplete: Option<String>,
}

/// Run the hygiene pass, append findings, and return the summary.
pub(super) fn audit(
    root: &Path,
    ctx: &GraphContext,
    scan: &WorkspaceScan,
    facts: &mut Vec<Finding>,
    heuristics: &mut Vec<Finding>,
    proposals: &mut Vec<Proposal>,
) -> Hygiene {
    let policy = parse_policy(ctx.config.audit.as_ref());
    let mut out = Hygiene {
        entrypoints: "open",
        unused_intermediates: policy.enforcement,
        complete: true,
        ..Hygiene::default()
    };
    if let Some(err) = &policy.error {
        facts.push(Finding {
            code: INVALID_POLICY,
            basis: Basis::Fact,
            severity: Severity::High,
            subject: "anneal.toml".into(),
            summary: "The [audit] graph hygiene policy cannot be applied".into(),
            evidence: vec![err.clone()],
            suggestion: "Use `entrypoints = [\"//pkg:target\", \"//pkg/...\"]` and `unused_intermediates = \"warn\"` or `\"deny\"` under [audit].".into(),
        });
        out.incomplete
            .push("anneal.toml [audit] is invalid, so declared entrypoints are unknown".into());
    }
    if ctx.graph.is_empty() {
        out.complete = out.incomplete.is_empty();
        return out;
    }
    if ctx.config.verification_error.is_some() {
        out.incomplete.push(
            "anneal.toml [verify] is invalid, so [[verify.required]] roots are unknown".into(),
        );
    }
    let closed = policy.entrypoints.is_some();
    if closed {
        out.entrypoints = "closed";
    }

    // Forward edges keep subtargets; reverse edges use base labels.
    let mut rdeps: BTreeMap<Label, BTreeSet<Label>> = BTreeMap::new();
    let mut selections: BTreeMap<Label, Vec<Option<String>>> = BTreeMap::new();
    for decl in ctx.graph.targets() {
        let consumer = decl.label.base();
        for dep in &decl.deps {
            let base = dep.base();
            if ctx.graph.get(&base).is_none() {
                continue;
            }
            rdeps
                .entry(base.clone())
                .or_default()
                .insert(consumer.clone());
            selections
                .entry(base)
                .or_default()
                .push(dep.subtarget().map(str::to_owned));
        }
    }

    let mut roots: BTreeMap<Label, BTreeSet<&'static str>> = BTreeMap::new();
    fn add_root(roots: &mut BTreeMap<Label, BTreeSet<&'static str>>, l: Label, why: &'static str) {
        roots.entry(l).or_default().insert(why);
    }

    let local_sources: BTreeSet<String> = ctx
        .graph
        .targets()
        .flat_map(|d| {
            let pkg = d.label.package().to_owned();
            crate::discover::local_sources(d)
                .into_iter()
                .map(move |s| join_rel(&pkg, s))
        })
        .collect();

    for decl in ctx.graph.targets() {
        if let Some(why) = kind_root(decl) {
            add_root(&mut roots, decl.label.base(), why);
        } else if is_staged(decl, &local_sources) {
            add_root(&mut roots, decl.label.base(), "staged");
        }
    }
    let parse_existing = |raw: &str| {
        Label::parse(raw)
            .ok()
            .map(|l| l.base())
            .filter(|l| ctx.graph.get(l).is_some())
    };
    for m in &ctx.config.materialize {
        if let Some(l) = parse_existing(&m.target) {
            add_root(&mut roots, l, "materialize");
        }
    }
    for raw in &ctx.config.required_labels {
        if let Some(l) = parse_existing(raw) {
            add_root(&mut roots, l, "required");
        }
    }

    if let Some(patterns) = &policy.entrypoints {
        for (raw, pattern) in patterns {
            let matched: Vec<Label> = ctx
                .graph
                .targets()
                .map(|d| d.label.base())
                .filter(|l| pattern.matches(l))
                .collect();
            if matched.is_empty() {
                facts.push(Finding {
                    code: UNMATCHED_ENTRYPOINT,
                    basis: Basis::Fact,
                    severity: Severity::High,
                    subject: raw.clone(),
                    summary: format!(
                        "anneal.toml [audit] entrypoint `{raw}` matches no target in the graph"
                    ),
                    evidence: vec![format!("anneal.toml: [audit] entrypoints contains {raw:?}")],
                    suggestion: format!(
                        "Remove the stale entrypoint `{raw}` or restore the target it named."
                    ),
                });
            }
            for l in matched {
                add_root(&mut roots, l, "entrypoint");
            }
        }
    }

    let mentions = scan_mentions(root, ctx, scan);
    out.mention_files = mentions.files;
    for l in mentions.labels.keys() {
        add_root(&mut roots, l.clone(), "mentioned");
    }
    if let Some(why) = &mentions.incomplete {
        if !closed {
            out.incomplete.push(why.clone());
        }
    }
    out.complete = out.incomplete.is_empty();

    for reasons in roots.values() {
        for why in reasons {
            *out.roots.entry(why).or_insert(0) += 1;
        }
    }

    // Reachability from every root over consumer-owned edges.
    let mut reached: BTreeSet<Label> = BTreeSet::new();
    let mut queue: VecDeque<Label> = roots.keys().cloned().collect();
    while let Some(l) = queue.pop_front() {
        if !reached.insert(l.clone()) {
            continue;
        }
        if let Some(decl) = ctx.graph.get(&l) {
            for dep in &decl.deps {
                let base = dep.base();
                if ctx.graph.get(&base).is_some() && !reached.contains(&base) {
                    queue.push_back(base);
                }
            }
        }
    }
    out.reachable = reached.len();

    let intermediates: Vec<&TargetDecl> = ctx
        .graph
        .targets()
        .filter(|d| !roots.contains_key(&d.label.base()))
        .collect();
    out.intermediates = intermediates.len();

    // Configuration-level root evidence answers zero-consumer advice. Label
    // mentions in text are weaker, so they only prevent new definite claims.
    let intended: BTreeSet<&Label> = roots
        .iter()
        .filter(|(_, why)| {
            why.iter()
                .any(|w| matches!(*w, "entrypoint" | "required" | "staged" | "tool"))
        })
        .map(|(l, _)| l)
        .collect();
    if !intended.is_empty() {
        let keep = |subject: &str| {
            Label::parse(subject)
                .map(|l| !intended.contains(&l.base()))
                .unwrap_or(true)
        };
        facts.retain(|f| f.code != "unconsumed_producer" || keep(&f.subject));
        proposals.retain(|p| p.kind != "wire_missing_consumer" || keep(&p.subject));
    }
    let zero_rdep_reported: BTreeSet<String> = facts
        .iter()
        .filter(|f| f.code == "unconsumed_producer")
        .map(|f| f.subject.clone())
        .collect();

    let root_desc = describe_roots(&out.roots);
    for decl in intermediates {
        let label = decl.label.base();
        if reached.contains(&label) {
            continue;
        }
        // Every transitive consumer is unreachable too, or this one would be.
        let mut chain: BTreeSet<Label> = BTreeSet::new();
        let mut q = VecDeque::from([label.clone()]);
        while let Some(l) = q.pop_front() {
            if !chain.insert(l.clone()) {
                continue;
            }
            for c in rdeps.get(&l).into_iter().flatten() {
                q.push_back(c.clone());
            }
        }
        let heads: Vec<String> = chain
            .iter()
            .filter(|l| rdeps.get(*l).is_none_or(BTreeSet::is_empty))
            .map(ToString::to_string)
            .collect();
        let requestable: Vec<String> = chain
            .iter()
            .filter_map(|l| ctx.graph.get(l))
            .filter(|d| REQUESTABLE.contains(&d.kind.as_str()))
            .map(|d| format!("{} ({})", d.label.base(), d.kind))
            .collect();
        let consumers: Vec<String> = rdeps
            .get(&label)
            .into_iter()
            .flatten()
            .map(ToString::to_string)
            .collect();
        let definite = out.complete && (closed || requestable.is_empty());
        let label_s = label.to_string();

        let mut evidence = vec![match &decl.location {
            Some(loc) => format!("{label_s} is a `{}` target at {loc}", decl.kind),
            None => format!("{label_s} is a `{}` target", decl.kind),
        }];
        if consumers.is_empty() {
            evidence.push("0 reverse dependencies".into());
        } else {
            evidence.push(format!(
                "consumed only by unreachable target(s): {}",
                preview_list(&consumers, 4)
            ));
        }
        if heads.len() != 1 || heads[0] != label_s {
            evidence.push(if heads.is_empty() {
                "every consumer sits in a dependency cycle with no root".into()
            } else {
                format!("unreachable chain head(s): {}", preview_list(&heads, 4))
            });
        }
        evidence.push(format!("reached by none of {root_desc}"));

        if definite {
            evidence.push(if closed {
                "[audit] entrypoints lists every direct request and export".into()
            } else {
                format!(
                    "every target in the chain only supplies inputs ({})",
                    INPUT_ONLY.join(", ")
                )
            });
            out.definite_unused += 1;
            facts.push(Finding {
                code: UNUSED,
                basis: Basis::Fact,
                severity: Severity::Medium,
                subject: label_s.clone(),
                summary: format!(
                    "`{label_s}` ({}) is not reachable from any repository entrypoint",
                    decl.kind
                ),
                evidence,
                suggestion: format!(
                    "Remove `{label_s}` if it is obsolete, or add it to the `deps`, `data` or `src` of the consumer that needs it. If it is requested directly or exported, list it in [audit] entrypoints."
                ),
            });
            if consumers.is_empty() {
                proposals.push(Proposal {
                    basis: Basis::Fact,
                    kind: "prune_unused_intermediate",
                    subject: label_s.clone(),
                    summary: format!(
                        "Remove `{label_s}` and any intermediates only it consumes, or connect it from the consumer that needs it"
                    ),
                    commands: vec![format!("anneal deps {label_s}")],
                });
            }
        } else {
            out.uncertain_unused += 1;
            if zero_rdep_reported.contains(&label_s) {
                // `unconsumed_producer` already reports this chain head.
                continue;
            }
            if !requestable.is_empty() && !closed {
                evidence.push(format!(
                    "may be requested directly or exported: {}",
                    preview_list(&requestable, 4)
                ));
            }
            evidence.extend(out.incomplete.iter().cloned());
            heuristics.push(Finding {
                code: UNREACHABLE,
                basis: Basis::Heuristic,
                severity: Severity::Low,
                subject: label_s.clone(),
                summary: format!(
                    "`{label_s}` ({}) is not reachable from a test, service, workspace, export or configured root, but may still be used",
                    decl.kind
                ),
                evidence,
                suggestion: format!(
                    "If `{label_s}` or its chain head is requested directly or exported, list it in [audit] entrypoints. Otherwise remove it or connect it from its consumer. Declaring entrypoints makes this check definitive."
                ),
            });
        }
    }

    unused_outputs(ctx, &selections, heuristics, &mut out);
    out
}

fn kind_root(decl: &TargetDecl) -> Option<&'static str> {
    match decl.kind.as_str() {
        "command_test" | "browser_test" => Some("test"),
        "service" => Some("service"),
        "alias" => Some("alias"),
        "tar_pkg" | "oci_image" => Some("export"),
        "cargo_workspace" | "python_workspace" | "npm_workspace" | "pnpm_workspace" => {
            Some("workspace")
        }
        "http_file"
            if decl
                .attrs
                .bool_opt("executable")
                .ok()
                .flatten()
                .unwrap_or(false) =>
        {
            Some("tool")
        }
        k if REQUESTABLE.contains(&k) || INPUT_ONLY.contains(&k) => None,
        // Preserve rule kinds this pass does not classify.
        _ => Some("unclassified"),
    }
}

fn is_staged(decl: &TargetDecl, local_sources: &BTreeSet<String>) -> bool {
    if !matches!(decl.kind.as_str(), "genrule" | "nickel_eval") {
        return false;
    }
    let pkg = decl.label.package();
    declared_producer_outputs(decl).iter().any(|out| {
        let name = out.rsplit('/').next().unwrap_or(out);
        STAGED_NAMES.contains(&name) || local_sources.contains(&join_rel(pkg, out))
    })
}

fn describe_roots(counts: &BTreeMap<&'static str, usize>) -> String {
    if counts.is_empty() {
        return "0 roots".into();
    }
    let parts: Vec<String> = counts.iter().map(|(k, v)| format!("{k}={v}")).collect();
    format!("the roots ({})", parts.join(", "))
}

/// Script output groups of a consumed JavaScript workspace that no consumer
/// selects. Scripts may still write them for their own use, so this is
/// advisory.
fn unused_outputs(
    ctx: &GraphContext,
    selections: &BTreeMap<Label, Vec<Option<String>>>,
    heuristics: &mut Vec<Finding>,
    out: &mut Hygiene,
) {
    for decl in ctx.graph.targets() {
        if !matches!(decl.kind.as_str(), "npm_workspace" | "pnpm_workspace") {
            continue;
        }
        let label = decl.label.base();
        let Some(selected) = selections.get(&label) else {
            continue;
        };
        if selected.iter().any(Option::is_none) {
            continue;
        }
        let selected: BTreeSet<&str> = selected.iter().flatten().map(String::as_str).collect();
        let Ok(Some(scripts)) = decl.attrs.dict_opt("scripts") else {
            continue;
        };
        for (name, spec) in scripts {
            let Some(spec) = spec.as_dict() else {
                continue;
            };
            let paths: Vec<String> = ["outputs", "output_dirs"]
                .iter()
                .filter_map(|k| {
                    spec.get(*k)
                        .and_then(anneal_rules::AttrValue::as_string_list)
                })
                .flatten()
                .cloned()
                .collect();
            if paths.is_empty() || selected.contains(name.as_str()) {
                continue;
            }
            out.unused_outputs += 1;
            let groups: Vec<String> = selected.iter().map(|s| format!("[{s}]")).collect();
            heuristics.push(Finding {
                code: UNUSED_OUTPUT,
                basis: Basis::Heuristic,
                severity: Severity::Info,
                subject: format!("{label}[{name}]"),
                summary: format!(
                    "no consumer selects script output group `{name}` of `{label}`"
                ),
                evidence: vec![
                    format!("script `{name}` declares {}", preview_list(&paths, 3)),
                    format!("consumers select only {}", preview_list(&groups, 4)),
                ],
                suggestion: format!(
                    "Keep `{name}` if people or native tools build it directly. Otherwise drop its declared outputs or route `{label}[{name}]` into the consumer that reads them."
                ),
            });
        }
    }
}

fn scan_mentions(root: &Path, ctx: &GraphContext, scan: &WorkspaceScan) -> Mentions {
    let mut m = Mentions {
        labels: BTreeMap::new(),
        files: 0,
        incomplete: None,
    };
    let record = |text: &str, origin: &str, labels: &mut BTreeMap<Label, String>| {
        for token in label_tokens(text) {
            if let Ok(l) = Label::parse(token) {
                let base = l.base();
                if ctx.graph.get(&base).is_some() {
                    labels.entry(base).or_insert_with(|| origin.to_owned());
                }
            }
        }
    };
    for argv in ctx
        .config
        .native_checks
        .iter()
        .flat_map(|c| c.argv.iter())
        .chain(&ctx.config.setup_argv)
    {
        record(argv, "anneal.toml", &mut m.labels);
    }

    let mut candidates: BTreeSet<String> = BTreeSet::new();
    if scan.git.in_repo {
        if scan.git.tracked_truncated {
            m.incomplete =
                Some("the Git file list was truncated while searching for direct requests".into());
        }
        candidates.extend(
            scan.git
                .tracked_files
                .iter()
                .filter(|p| is_mention_path(p))
                .cloned(),
        );
    } else {
        if scan.stats.truncated {
            m.incomplete = Some(
                "the bounded workspace scan was truncated while searching for direct requests"
                    .into(),
            );
        }
        candidates.extend(
            scan.ci_workflows
                .iter()
                .chain(&scan.make_or_just_files)
                .chain(&scan.generator_scripts)
                .chain(&scan.tox_configs)
                .chain(&scan.header_candidates)
                .filter(|p| is_mention_path(p))
                .cloned(),
        );
        candidates.extend(
            scan.package_json_dirs
                .iter()
                .map(|d| join_rel(d, "package.json")),
        );
        candidates.insert("README.md".into());
    }

    let mut total = 0usize;
    for rel in &candidates {
        if m.files >= MAX_MENTION_FILES || total >= MAX_MENTION_TOTAL_BYTES {
            m.incomplete = Some(format!(
                "searched only {} of {} candidate files for direct requests",
                m.files,
                candidates.len()
            ));
            break;
        }
        let Some(bytes) = read_prefix_bytes(root, rel, MAX_MENTION_FILE_BYTES + 1) else {
            continue;
        };
        if bytes.len() > MAX_MENTION_FILE_BYTES {
            m.incomplete.get_or_insert_with(|| {
                format!("{rel} exceeds {MAX_MENTION_FILE_BYTES} bytes and was not searched for direct requests")
            });
            continue;
        }
        m.files += 1;
        total += bytes.len();
        if let Ok(text) = std::str::from_utf8(&bytes) {
            record(text, rel, &mut m.labels);
        }
    }
    m
}

/// Repository text likely to request targets directly: CI, task runners,
/// scripts, package scripts, docs and configuration. BUILD files declare
/// edges, not requests. `anneal.toml` is parsed structurally instead.
fn is_mention_path(rel: &str) -> bool {
    const SKIP: &[&str] = &[
        ".git",
        ".anneal",
        "node_modules",
        "target",
        "vendor",
        ".venv",
        "venv",
        "__pycache__",
        "dist",
    ];
    let segs: Vec<&str> = rel.split('/').collect();
    if segs.iter().any(|s| SKIP.contains(s)) {
        return false;
    }
    let name = segs.last().copied().unwrap_or(rel);
    if matches!(name, "BUILD" | "BUILD.anneal" | "anneal.toml") || name.ends_with(".bzl") {
        return false;
    }
    if matches!(
        name,
        "Makefile"
            | "GNUmakefile"
            | "makefile"
            | "justfile"
            | "Justfile"
            | ".justfile"
            | "Taskfile.yml"
            | "Taskfile.yaml"
            | "package.json"
            | "tox.ini"
            | "noxfile.py"
            | "Jenkinsfile"
            | "Earthfile"
            | "turbo.json"
            | "nx.json"
            | "project.json"
    ) || name.starts_with("Dockerfile")
    {
        return true;
    }
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    let Some(ext) = ext else {
        return false;
    };
    if matches!(
        ext.as_str(),
        "sh" | "bash"
            | "zsh"
            | "fish"
            | "ps1"
            | "md"
            | "mdx"
            | "rst"
            | "adoc"
            | "yml"
            | "yaml"
            | "toml"
            | "nix"
    ) {
        return true;
    }
    let scripted = segs[..segs.len() - 1].iter().any(|s| {
        matches!(
            *s,
            "scripts"
                | "script"
                | "tools"
                | "bin"
                | "ci"
                | "hack"
                | "dev"
                | ".github"
                | ".buildkite"
                | ".circleci"
        )
    });
    scripted
        && matches!(
            ext.as_str(),
            "py" | "js" | "mjs" | "cjs" | "ts" | "mts" | "rb" | "pl" | "go"
        )
}

/// Absolute label tokens (`//pkg:name`, `//pkg`, `//pkg:name[group]`) in text.
/// URLs and comment markers are skipped; patterns are not requests.
fn label_tokens(text: &str) -> impl Iterator<Item = &str> {
    text.match_indices("//").filter_map(move |(i, _)| {
        if let Some(prev) = text[..i].chars().next_back() {
            if prev.is_ascii_alphanumeric() || matches!(prev, ':' | '/' | '.' | '_' | '-' | '$') {
                return None;
            }
        }
        let rest = &text[i + 2..];
        let len = rest
            .find(|c: char| {
                !(c.is_ascii_alphanumeric()
                    || matches!(
                        c,
                        '_' | '.' | '/' | ':' | '+' | '-' | '=' | '@' | '~' | '[' | ']'
                    ))
            })
            .unwrap_or(rest.len());
        // Reject recursive patterns before trimming punctuation. Otherwise
        // `//app/...` becomes the apparent package request `//app/`.
        let raw = &text[i..i + 2 + len];
        let token = raw.trim_end_matches(['.', ',', ':', ';']);
        (token.len() > 2 && !raw.contains("...")).then_some(token)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(text: &str) -> Vec<&str> {
        label_tokens(text).collect()
    }

    #[test]
    fn label_tokens_skip_urls_comments_and_patterns() {
        assert_eq!(
            tokens("run: anneal build //release:bundle && anneal run '//tools:fmt[bin:fmt]'."),
            ["//release:bundle", "//tools:fmt[bin:fmt]"]
        );
        assert!(tokens("see https://example.com/x and // comment").is_empty());
        assert!(tokens("anneal build //... //app/...").is_empty());
        assert_eq!(tokens("`//:docs`, (//web)"), ["//:docs", "//web"]);
    }

    #[test]
    fn entrypoint_patterns_match_packages_and_reject_subtargets() {
        let l = |s| Label::parse(s).unwrap();
        let rec = Pattern::parse("//tools/...").unwrap();
        assert!(rec.matches(&l("//tools:a")));
        assert!(rec.matches(&l("//tools/x:b")));
        assert!(!rec.matches(&l("//toolsmith:c")));
        assert!(Pattern::parse("//...").unwrap().matches(&l("//:root")));
        assert!(Pattern::parse("//app:app[build]").is_err());
        assert!(Pattern::parse("app:app").is_err());
        assert_eq!(
            Pattern::parse("//app").unwrap(),
            Pattern::Exact(l("//app:app"))
        );
    }

    #[test]
    fn mention_paths_cover_ci_and_scripts_but_not_build_files() {
        assert!(is_mention_path(".github/workflows/release.yml"));
        assert!(is_mention_path("Makefile"));
        assert!(is_mention_path("scripts/release.py"));
        assert!(is_mention_path("docs/release.md"));
        assert!(!is_mention_path("BUILD"));
        assert!(!is_mention_path("anneal.toml"));
        assert!(!is_mention_path("app/BUILD.anneal"));
        assert!(!is_mention_path("src/lib.py"));
        assert!(!is_mention_path("node_modules/x/README.md"));
    }
}
