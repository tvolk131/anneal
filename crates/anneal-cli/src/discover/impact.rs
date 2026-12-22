//! Hypothetical edits use the current graph only. No diff, historical
//! graph, analysis, toolchain resolution or artifact store is needed.
use super::*;
use crate::verify;

#[derive(Serialize)]
struct Report {
    version: u32,
    command: &'static str,
    ok: bool,
    path: String,
    configured: bool,
    granularity: &'static str,
    package: Option<String>,
    workspace_wide: bool,
    affected: Vec<Impact>,
    generated_inputs: Vec<GeneratedRoute>,
    downstream_routes: Vec<GeneratedRoute>,
    required: BTreeSet<verify::Step>,
    native_checks: Vec<String>,
}

#[derive(Serialize)]
struct Impact {
    target: String,
    kind: String,
    /// One shortest producer-to-consumer path, empty on conservative fallback.
    chain: Vec<String>,
    supports: Vec<&'static str>,
    explicit_input: bool,
    via_explicit_input: bool,
}

pub(crate) fn show(root: &Path, raw: &str, json: bool) -> Result<i32, String> {
    let (rel, path) = normalize_workspace_path(root, raw)?;
    let query = query_path_for(root, &rel);
    let graph = load_graph(root)?;
    let policy = verify::configured(root)?;
    let configured = crate::materialize::entries(root)?;
    let package = anneal_query::owner(root, &query)
        .as_deref()
        .map(format_package);
    let (selection, explanations) = affected_explained(root, &graph, &[query]);
    let selected: BTreeSet<_> = selection.targets.iter().map(Label::base).collect();
    let mut affected = Vec::new();
    let generated_inputs = matching_generated_routes(root, &graph, &path)?;
    let mut downstream_routes = Vec::new();
    // A single package can contain both a released and an active schema.
    // Prefer paths starting at the declared input over incidental package
    // siblings, without narrowing the selection used for verification.
    let explicit: BTreeSet<_> = selected
        .iter()
        .filter_map(|label| graph.get(label))
        .filter(|d| {
            local_sources(d)
                .iter()
                .any(|src| Path::new(d.label.package()).join(src) == rel)
        })
        .map(|d| d.label.clone())
        .collect();
    for explanation in explanations {
        let decl = require_target(&graph, &explanation.target.base())?;
        let direct = if explicit.is_empty() || selection.workspace_wide {
            None
        } else {
            anneal_query::shortest_path(&graph, &decl.label, &explicit)
        };
        let via_explicit_input = direct.is_some();
        let chain = direct
            .unwrap_or(explanation.path)
            .iter()
            .rev()
            .map(|l| l.base().to_string())
            .collect();
        affected.push(Impact {
            target: decl.label.base().to_string(),
            kind: decl.kind.clone(),
            chain,
            supports: interpret::supports(&graph, decl),
            explicit_input: explicit.contains(&decl.label),
            via_explicit_input,
        });
    }
    affected.sort_by(|a, b| {
        b.via_explicit_input
            .cmp(&a.via_explicit_input)
            .then(a.chain.len().cmp(&b.chain.len()))
            .then(a.target.cmp(&b.target))
    });
    // An edited destination needs the upstream producer even if that producer
    // isn't selected. A change to one producer mustn't implicate its siblings.
    if !selection.workspace_wide {
        for decl in selected.iter().filter_map(|label| graph.get(label)) {
            downstream_routes.extend(filtered_routes(
                &graph,
                decl,
                &configured,
                |source, _, dest| {
                    selected.contains(&source.base())
                        && !generated_inputs.iter().any(|r| {
                            r.path == dest
                                && r.consumer == decl.label.base().to_string()
                                && r.source == source.to_string()
                        })
                },
            ));
        }
    }
    sort_and_dedup_routes(&mut downstream_routes);
    let report = Report {
        version: 1,
        command: "impact",
        ok: true,
        path,
        configured: !graph.is_empty(),
        granularity: "package",
        package,
        workspace_wide: selection.workspace_wide,
        affected,
        generated_inputs,
        downstream_routes,
        required: verify::requirements(&graph, &policy.required, &selection.targets)?,
        native_checks: policy.native.into_iter().map(|c| c.name).collect(),
    };
    emit(&report, json, print_human)?;
    Ok(0)
}

fn print_human(report: &Report) {
    println!("Potential impact of editing {}", report.path);
    if !report.configured {
        println!(
            "  No declared targets. Use anneal audit to inspect native integration opportunities."
        );
    } else if report.workspace_wide {
        println!("  No enclosing package. Verification falls back to the whole workspace.");
    } else if let Some(pkg) = &report.package {
        println!(
            "  Conservative package selection from {pkg}. Unchanged outputs can stop propagation."
        );
    }
    for route in &report.generated_inputs {
        println!(
            "  Generated input · edit the producer instead\n    {}",
            format_route_line(route, true)
        );
    }
    for step in &report.affected {
        let chain = if step.chain.is_empty() {
            step.target.clone()
        } else {
            step.chain.join(" → ")
        };
        let input = if step.explicit_input {
            ", explicit input"
        } else if !step.via_explicit_input && !report.workspace_wide {
            ", package match"
        } else {
            ""
        };
        println!(
            "  {chain} [{}{input}]  {}",
            step.kind,
            step.supports.join(", ")
        );
    }
    for route in &report.downstream_routes {
        println!("  Generated route · {}", format_route_line(route, true));
    }
    for step in &report.required {
        println!("  Required by policy · {}", step.argv().join(" "));
    }
    for name in &report.native_checks {
        println!("  Configured native check · {name}");
    }
}
