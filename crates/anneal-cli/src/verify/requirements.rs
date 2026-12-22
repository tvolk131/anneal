//! Selection policy shared by plan and verify. Only explicit declarations
//! can add work. Detected package scripts remain advisory.
use super::{Kind, Step};
use anneal_core::Label;
use anneal_loader::TargetGraph;
use anneal_query::interpret;
use serde::Deserialize;
use std::{collections::BTreeSet, path::Path};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Verification {
    #[serde(default)]
    pub required: Vec<Requirement>,
    #[serde(default)]
    pub strict: bool,
    #[serde(default)]
    pub no_new_gaps: bool,
    #[serde(default)]
    pub native: Vec<crate::native_checks::Check>,
}

pub(crate) fn configured(root: &Path) -> Result<Verification, String> {
    let Some(table) = crate::settings::read(&root.join("anneal.toml"))?.remove("verify") else {
        return Ok(Verification::default());
    };
    let spec: Verification = table
        .try_into()
        .map_err(|e| format!("anneal.toml [verify]: {e}"))?;
    if spec.strict && spec.no_new_gaps {
        return Err("anneal.toml [verify]: strict and no_new_gaps cannot both be true".into());
    }
    crate::native_checks::validate_checks(root, &spec.native)?;
    Ok(spec)
}

/// A verification edge adds a root without passing artifacts to it. A suite
/// must still declare its inputs, just as if it were requested directly.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Requirement {
    target: String,
    kind: Kind,
    #[serde(default)]
    pub(super) when: Vec<String>,
    pub(super) min_cases: Option<u64>,
}

impl Requirement {
    pub(super) fn matches(&self, step: &Step) -> bool {
        self.target == step.target && self.kind == step.kind
    }
}

pub(crate) fn requirements(
    graph: &TargetGraph,
    rules: &[Requirement],
    affected: &[Label],
) -> Result<BTreeSet<Step>, String> {
    let mut result = BTreeSet::new();
    let selected: BTreeSet<_> = affected.iter().map(Label::base).collect();
    let resolve = |name: &str| {
        let label = Label::parse(name).map_err(|e| format!("[[verify.required]]: {e}"))?;
        if label.subtarget().is_some() || label.to_string() != name || graph.get(&label).is_none() {
            return Err(format!(
                "[[verify.required]] expected a declared target label, got {name:?}"
            ));
        }
        Ok(label)
    };
    for rule in rules {
        let label = resolve(&rule.target)?;
        if rule
            .min_cases
            .is_some_and(|n| n == 0 || rule.kind != Kind::Test)
        {
            return Err(format!("[[verify.required]] {label} min_cases requires a positive count and kind = \"test\""));
        }
        let step = Step {
            target: rule.target.clone(),
            kind: rule.kind,
        };
        let decl = graph.get(&label).unwrap();
        if !interpret::supports(graph, decl).contains(&step.argv()[1]) {
            let hint = if rule.kind == Kind::Build && interpret::has_build_script(decl, "typecheck")
            {
                ". For the typecheck script use kind = \"check\" in [[verify.required]]"
            } else {
                ""
            };
            return Err(format!(
                "[[verify.required]] {label} has no {} action{hint}",
                step.argv()[1]
            ));
        }
        let mut applies = rule.when.is_empty();
        for name in &rule.when {
            applies |= selected.contains(&resolve(name)?);
        }
        if applies && !selected.is_empty() {
            result.insert(step);
        }
    }
    Ok(result)
}
