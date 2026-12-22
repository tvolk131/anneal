//! Explain the same selection that verify executes. No analysis, queries or writes.
use super::*;

#[derive(clap::Args)]
pub(crate) struct WhyNot {
    /// Canonical target label.
    target: String,
    #[arg(long, conflicts_with = "since")]
    base: Option<String>,
    #[arg(long)]
    since: Option<String>,
    /// Explain quick-mode deferral as well.
    #[arg(long)]
    quick: bool,
    #[arg(long)]
    pub json: bool,
}

#[derive(Serialize)]
pub(super) struct Reason {
    target: String,
    reason: &'static str,
    path: Vec<String>,
    files: Vec<std::path::PathBuf>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    triggers: Vec<String>,
}

impl Reason {
    pub(super) fn display(&self) -> String {
        let mut text = format!("{}  {}", self.target, self.reason);
        if !self.triggers.is_empty() {
            text.push_str(&format!(" via {}", self.triggers.join(", ")));
        }
        if self.path.len() > 1 {
            text.push_str(&format!("  {}", self.path.join(" -> ")));
        }
        for file in self.files.iter().take(3) {
            text.push_str(&format!("  {}", file.display().to_string().escape_debug()));
        }
        text
    }
}

impl Scope {
    pub(super) fn explain_selection(
        &mut self,
        affected: Vec<anneal_query::AffectedExplanation>,
        rules: &[Requirement],
    ) {
        let mut roots: BTreeSet<_> = self.targets.iter().cloned().collect();
        roots.extend(self.deferred.iter().map(|s| s.target.clone()));
        let affected: BTreeMap<_, _> = affected
            .into_iter()
            .map(|r| (r.target.to_string(), r))
            .collect();
        for target in roots {
            let mut triggers = BTreeSet::new();
            for rule in rules.iter().filter(|r| {
                self.required
                    .iter()
                    .any(|s| s.target == target && r.matches(s))
            }) {
                if rule.when.is_empty() {
                    triggers.insert("any change".to_string());
                } else {
                    triggers.extend(
                        rule.when
                            .iter()
                            .filter(|l| self.workspace_wide || affected.contains_key(*l))
                            .cloned(),
                    );
                }
            }
            let info = affected.get(&target);
            let reason = if self.unsupported.contains(&target) {
                "unsupported"
            } else if self.input_groups.contains(&target) {
                "input_group"
            } else if self.mode == "full" {
                "full_workspace"
            } else if self.fallback_reason.is_some() {
                "history_unavailable"
            } else if self.workspace_wide {
                "unowned_change"
            } else if let Some(r) = info {
                if r.path.len() > 1 {
                    "downstream"
                } else {
                    "changed_package"
                }
            } else if !triggers.is_empty() {
                "required"
            } else {
                "explicit_target"
            };
            self.explanations.push(Reason {
                target,
                reason,
                path: info
                    .map(|r| r.path.iter().map(ToString::to_string).collect())
                    .unwrap_or_default(),
                files: info.map(|r| r.files.clone()).unwrap_or_default(),
                triggers: triggers.into_iter().collect(),
            });
        }
    }
}

pub(crate) fn why_not(root: &Path, args: &WhyNot) -> Result<i32, String> {
    let policy = configured(root)?;
    let sel = Selection {
        explain: true,
        base: args.base.clone(),
        since: args.since.clone(),
        quick: args.quick,
        ..Default::default()
    };
    let (scope, graph) = Scope::plan(root, &sel, &policy.required, None)?;
    let label = Label::parse(&args.target).map_err(|e| e.to_string())?;
    let decl = graph
        .get(&label.base())
        .ok_or_else(|| format!("unknown target {label}"))?;
    if label.subtarget().is_some() {
        return Err(format!(
            "use the base label {} for change-based selection",
            label.base()
        ));
    }
    let target = label.to_string();
    let matches =
        |step: &&Step| step.target == target || step.target.starts_with(&format!("{target}["));
    let selected: Vec<_> = scope.steps.iter().filter(matches).collect();
    let deferred: Vec<_> = scope.deferred.iter().filter(matches).collect();
    let explanation = scope.explanations.iter().find(|r| r.target == target);
    let reason = if selected.is_empty() && !deferred.is_empty() {
        "deferred"
    } else if let Some(r) = explanation {
        r.reason
    } else if scope.changed.is_empty() {
        "no_changes"
    } else {
        "outside_affected_graph"
    };
    let hint = match reason {
        "deferred"=>"Quick mode deferred this work. Run anneal verify without --quick.",
        "no_changes"=>"No changes selected. Use anneal verify --full for a clean checkout.",
        "outside_affected_graph"=>"No dependency path to an edited package or matching requirement. Review deps, data and [[verify.required]].",
        "unsupported"=>"This declaration has no supported verification step.",
        "input_group"=>"The selected actions consume this filegroup as input.",
        _=>"This target is in scope. Inspect the selected operations with anneal plan.",
    };
    if args.json {
        println!(
            "{}",
            json!({"version":1,"ok":true,"command":"why-not","target":target,"selected":!selected.is_empty(),"reason":reason,"explanation":explanation,"steps":selected,"deferred":deferred,"supported":interpret::supports(&graph,decl),"hint":hint})
        );
    } else {
        println!("{target}  {reason}\n{hint}");
        if let Some(info) = explanation {
            println!("  {}", info.display());
        }
        for step in selected {
            println!("  {}", step.argv().join(" "));
        }
        for step in deferred {
            println!("  deferred  {}", step.argv().join(" "));
        }
    }
    Ok(0)
}
