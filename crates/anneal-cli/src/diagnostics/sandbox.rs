//! Structured sandbox failure findings for `--json` reports and `anneal sense`.
//!
//! The classification lives in `anneal_exec::failure_diagnosis`, next to the
//! sandbox it describes, so `anneal build` text and JSON rows agree. This
//! module only adds what the CLI knows: the checkout (to tell a missing
//! declaration from a typo), the stable JSON shape, and whether `anneal sense`
//! can observe the target.

use std::path::Path;

use anneal_action::Action;
use anneal_exec::failure_diagnosis::{self as fd, FailureKind, Finding, Place};
use serde_json::{json, Value};

/// Classify failure output into bounded JSON diagnostics, most likely first.
/// Empty for an ordinary tool error. Never edits a declaration.
pub(crate) fn sandbox_findings(
    text: &str,
    action: &Action,
    package: &str,
    workspace_root: Option<&Path>,
    exit_code: Option<i32>,
) -> Vec<Value> {
    let mut ctx = fd::Context::new(action);
    if fd::target_of(action).is_some() {
        ctx.package = Some(package);
    }
    ctx.exit_code = exit_code;
    ctx.workspace_root = workspace_root;
    let sense = crate::sense::supports(action)
        .then(|| fd::target_of(action))
        .flatten();
    fd::diagnose(&ctx, text)
        .into_iter()
        .map(|f| to_json(f, sense))
        .collect()
}

/// The JSON shape shared by `verify --json` rows and `sense --json`.
pub(crate) fn to_json(f: Finding, sense: Option<&str>) -> Value {
    let mut message = f.suggestion.clone();
    let tree = match &f.place {
        Some(Place::Tree(rel)) => Some(rel.clone()),
        _ => None,
    };
    let undeclared = f.kind == FailureKind::InaccessibleInput
        && f.workspace_path.is_some()
        && tree
            .as_deref()
            .is_some_and(|rel| rel.components().next() != Some(std::path::Component::ParentDir));
    if f.kind == FailureKind::InaccessibleInput {
        if let Some(target) = sense {
            message.push_str(&format!(
                " `anneal sense {target}` lists the files the script reads."
            ));
        }
    }
    let code = if undeclared {
        // Kept from the first version of this hint; `verify` prints it.
        "possible_undeclared_input"
    } else {
        f.kind.code()
    };
    let mut row = json!({
        "code": code,
        "kind": f.kind.code().trim_start_matches("sandbox_"),
        "confidence": f.confidence.as_str(),
        "subject": f.subject,
        "location": null,
        "message": message,
        "evidence": f.evidence,
    });
    if let Some(ws) = &f.workspace_path {
        row["workspace_file"] = json!(ws);
    }
    if let Some(rel) = tree.as_deref().and_then(Path::to_str) {
        row["file"] = json!(rel);
    }
    if f.declared_input {
        row["declared_input"] = json!(true);
    }
    row
}
