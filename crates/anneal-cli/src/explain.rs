//! Last successful single-target build, local to this workspace. This is
//! diagnostic history only. Neither execution nor cache admission reads it.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::cache::FamilyEvidence;
use anneal_action::{
    action_digest, action_family_digest, Action, ArtifactKind, CachePolicy, ExecutionMode,
    InputSource, StateAccess,
};
use anneal_core::{Digest, Label};
use anneal_exec::ActionResult;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct Report {
    version: u32,
    ok: bool,
    target: String,
    has_baseline: bool,
    actions: Vec<Row>,
    removed_actions: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct Row {
    name: String,
    outcome: Outcome,
    policy: String,
    action_key: String,
    comparison: Comparison,
    changes: Vec<Change>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trust: Option<Trust>,
    // Private comparison data is dropped before emitting public JSON.
    #[serde(skip_serializing_if = "Option::is_none")]
    inputs: Option<BTreeMap<String, String>>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Executed,
    LocalHit,
    RemoteHit,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Comparison {
    NoBaseline,
    Added,
    Changed,
    Unchanged,
}

#[derive(Serialize, Deserialize)]
struct Change {
    input: String,
    change: ChangeKind,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ChangeKind {
    Added,
    Changed,
    Removed,
}

#[derive(Serialize, Deserialize)]
struct Trust {
    #[serde(default)]
    assurance: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    family_evidence: Option<FamilyEvidence>,
    #[serde(default)]
    local_assurance: Option<String>,
    #[serde(default)]
    remote_assurance: Option<String>,
    #[serde(default)]
    execution_policy: Option<String>,
    exec_mode: String,
    isolation: String,
    state_owner: Option<String>,
    host_toolchain: bool,
    network: bool,
    provenance: Option<Provenance>,
}

fn family_evidence(exec: &anneal_exec::LocalExecutor, action: &Action) -> Option<FamilyEvidence> {
    if action.cache_policy() != CachePolicy::Deterministic
        || action.execution_mode() != ExecutionMode::Sealed
    {
        return None;
    }
    let family = action_family_digest(action);
    let p = exec.store().actions().progress(&family).ok()?;
    Some(FamilyEvidence::new(family, p))
}

#[derive(Serialize, Deserialize)]
struct Provenance {
    platform: String,
    grade: String,
    tier: String,
    warm_state: bool,
}

// Action names can contain package identifiers from lockfiles. Keep ordinary
// identifiers and relative paths readable, but never copy URLs or queries.
pub(crate) fn identifier(value: &str) -> String {
    if value.contains("://")
        || value.contains(['?', '=', '\\', '#'])
        || value.contains(char::is_control)
    {
        format!(
            "<redacted-{}>",
            &Digest::of(value.as_bytes()).to_hex()[..16]
        )
    } else {
        value.to_owned()
    }
}

fn fingerprint(value: impl Serialize) -> String {
    // All callers pass infallibly serializable collections of strings.
    Digest::of(&serde_json::to_vec(&value).expect("string collection")).to_hex()
}

// Explanatory detail only. The canonical resolved action_digest is always
// authoritative, even if none of the fields tracked here explains a change.
fn inputs(action: &Action) -> BTreeMap<String, String> {
    let mut fields = BTreeMap::new();
    for input in action.inputs().values() {
        if let InputSource::Blob(digest) = input.source {
            let path = identifier(&input.path.to_string_lossy());
            let kind = if input.kind == ArtifactKind::Tree {
                "tree"
            } else {
                "file"
            };
            fields.insert(format!("{kind} {path}"), digest.to_hex());
        }
    }
    if let Some(profile) = action.execution_profile() {
        fields.insert("execution policy".into(), profile.to_hex());
    }
    if !action.command().is_empty() {
        fields.insert("command".into(), fingerprint(action.command()));
    }
    if !action.env().is_empty() {
        fields.insert("environment".into(), fingerprint(action.env()));
    }
    for tc in action.toolchains().values() {
        fields.insert(
            format!("toolchain {}", identifier(tc.name())),
            fingerprint(tc.identity()),
        );
    }
    if action.platform_sensitive() {
        fields.insert(
            "platform".into(),
            fingerprint(action.config().platform().target_triple()),
        );
    }
    for (axis, value) in action.config().axes().consumed(action.consumed_axes()) {
        fields.insert(format!("configuration {axis}"), value.to_owned());
    }
    for state in action.read_states() {
        let mut paths: Vec<_> = state
            .paths
            .iter()
            .map(|p| identifier(&p.to_string_lossy()))
            .collect();
        paths.sort();
        fields.insert(
            format!("read state {}", paths.join(", ")),
            state.key.to_hex(),
        );
    }
    fields
}

fn changes(old: &BTreeMap<String, String>, new: &BTreeMap<String, String>) -> Vec<Change> {
    let mut changes = Vec::new();
    for (input, value) in new {
        let change = match old.get(input) {
            None => ChangeKind::Added,
            Some(previous) if previous != value => ChangeKind::Changed,
            Some(_) => continue,
        };
        changes.push(Change {
            input: input.clone(),
            change,
        });
    }
    for input in old.keys().filter(|key| !new.contains_key(*key)) {
        changes.push(Change {
            input: input.clone(),
            change: ChangeKind::Removed,
        });
    }
    changes
}

fn compare(
    exec: Option<&anneal_exec::LocalExecutor>,
    target: String,
    actions: &[Action],
    results: &[ActionResult],
    previous: Option<Report>,
) -> Option<Report> {
    if actions.len() != results.len() || results.iter().any(|r| !r.success()) {
        return None;
    }
    let has_baseline = previous.is_some();
    let mut old: BTreeMap<_, _> = previous
        .into_iter()
        .flat_map(|report| report.actions)
        .map(|row| (row.name.clone(), row))
        .collect();
    let outputs: HashMap<_, _> = actions
        .iter()
        .zip(results)
        .map(|(a, r)| (a.name(), &r.outputs))
        .collect();
    let mut rows = Vec::with_capacity(actions.len());
    for (action, result) in actions.iter().zip(results) {
        // Match the scheduler's key, including the actual bytes of generated
        // inputs. A producer can rerun without changing a consumer's key.
        let mut resolved = Cow::Borrowed(action);
        if !action.is_resolved() {
            resolved
                .to_mut()
                .resolve_outputs_with(|producer, output| {
                    outputs.get(producer)?.get(output).copied()
                })
                .ok()?;
        }
        let name = identifier(action.name());
        let effective = exec
            .map(|e| e.effective_action(&resolved))
            .transpose()
            .ok()?;
        let resolved = effective.as_deref().unwrap_or(&resolved);
        let key = action_digest(resolved);
        let action_key = key.to_hex();
        let (comparison, changes, current) = match old.remove(&name) {
            None if !has_baseline => (Comparison::NoBaseline, vec![], inputs(resolved)),
            None => (Comparison::Added, vec![], inputs(resolved)),
            // Don't re-encode every path, environment and command on a warm build.
            Some(row) if row.action_key == action_key => {
                (Comparison::Unchanged, vec![], row.inputs?)
            }
            Some(row) => {
                let current = inputs(resolved);
                (
                    Comparison::Changed,
                    changes(&row.inputs?, &current),
                    current,
                )
            }
        };
        let outcome = if result.remote_cache_hit {
            Outcome::RemoteHit
        } else if result.cache_hit {
            Outcome::LocalHit
        } else {
            Outcome::Executed
        };
        let policy = match resolved.cache_policy() {
            CachePolicy::Deterministic => "deterministic",
            CachePolicy::FixedOutput { .. } => "fixed_output",
            CachePolicy::NonCacheable => "non_cacheable",
        };
        let provenance = result.provenance.as_ref().map(|p| Provenance {
            platform: identifier(&p.platform),
            grade: p.grade.as_str().into(),
            tier: p.tier.as_str().into(),
            warm_state: p.warm_state,
        });
        rows.push(Row {
            name,
            outcome,
            policy: policy.into(),
            action_key,
            comparison,
            changes,
            trust: Some(Trust {
                assurance: exec
                    .and_then(|e| e.assurance(resolved, &key, &result.stored()).ok())
                    .map(|a| a.as_str().into()),
                family_evidence: exec.and_then(|e| family_evidence(e, resolved)),
                local_assurance: exec.map(|e| e.admission_policy().local.as_str().into()),
                remote_assurance: exec.map(|e| e.admission_policy().remote.as_str().into()),
                execution_policy: exec.map(|e| e.policy().name().to_owned()),
                exec_mode: action.config().axes().exec_mode.as_str().into(),
                isolation: match action.execution_mode() {
                    ExecutionMode::Sealed => "sealed",
                    ExecutionMode::Permeable => "permeable",
                    ExecutionMode::Native => "native",
                }
                .into(),
                state_owner: action.state_owner().map(|s| {
                    if s.access == StateAccess::Mutate {
                        "mutate"
                    } else {
                        "produce"
                    }
                    .into()
                }),
                host_toolchain: action.toolchains().values().any(|t| t.is_host_probed()),
                network: action.allows_network(),
                provenance,
            }),
            inputs: Some(current),
        });
    }
    Some(Report {
        version: 1,
        ok: true,
        target,
        has_baseline,
        actions: rows,
        removed_actions: old.into_keys().collect(),
    })
}

fn report_path(local_root: &Path, target: &str) -> PathBuf {
    local_root
        .join("explain")
        .join(format!("{}.json", Digest::of(target.as_bytes())))
}

fn read(path: &Path, target: &str) -> io::Result<Report> {
    decode(&fs::read(path)?, target)
}

fn decode(bytes: &[u8], target: &str) -> io::Result<Report> {
    let report: Report = serde_json::from_slice(bytes)?;
    if report.version != 1
        || !report.ok
        || report.target != target
        || report
            .actions
            .iter()
            .any(|a| a.inputs.is_none() || a.trust.is_none())
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(report)
}

pub fn record(
    exec: &anneal_exec::LocalExecutor,
    target: &str,
    actions: &[Action],
    results: &[ActionResult],
    print: bool,
) {
    let Ok(label) = Label::parse(target) else {
        return;
    };
    let target = label.to_string();
    let path = report_path(exec.store().local_root(), &target);
    let bytes = fs::read(&path).ok();
    let previous = bytes.as_deref().and_then(|b| decode(b, &target).ok());
    let Some(report) = compare(Some(exec), target, actions, results, previous) else {
        eprintln!("warning: incomplete build results, explanation unavailable");
        return;
    };
    if let Err(err) = crate::history::save(&path, bytes.as_deref(), &report) {
        eprintln!("warning: could not save build explanation ({})", err.kind());
    }
    if print {
        print_report(&report, false);
    }
}

/// List only records with matching target names and paths. Never emit
/// private action inputs from the saved explanations.
pub fn list(root: &Path, json: bool) -> Result<i32, String> {
    let local = root.join(".anneal/local");
    let mut targets = Vec::new();
    match fs::read_dir(local.join("explain")) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(|e| e.to_string())?;
                if !entry.file_type().is_ok_and(|t| t.is_file()) {
                    continue;
                }
                let path = entry.path();
                let Ok(bytes) = fs::read(&path) else { continue };
                #[derive(Deserialize)]
                struct Header {
                    target: String,
                    version: u32,
                    ok: bool,
                }
                let Ok(h) = serde_json::from_slice::<Header>(&bytes) else {
                    continue;
                };
                if h.ok
                    && h.version == 1
                    && Label::parse(&h.target).is_ok()
                    && path == report_path(&local, &h.target)
                {
                    targets.push(h.target);
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.to_string()),
    }
    targets.sort();
    if json {
        println!(
            "{}",
            serde_json::json!({"version":1,"ok":true,"targets":targets})
        );
    } else if targets.is_empty() {
        println!("No recorded builds. Run anneal build TARGET, then anneal explain TARGET.");
    } else {
        for target in targets {
            println!("anneal explain '{target}'");
        }
    }
    Ok(0)
}

pub fn show(root: &Path, target: &str, trust: bool, json: bool) -> Result<i32, String> {
    if crate::query::is_target_pattern(target) {
        return Err("explain requires a single target".into());
    }
    let target = Label::parse(target)
        .map_err(|e| format!("invalid target: {e}"))?
        .to_string();
    // Both store layouts use this root. Opening a Store would create directories.
    let path = report_path(&root.join(".anneal/local"), &target);
    let mut report = read(&path, &target).map_err(|e| {
        let reason = if e.kind() == io::ErrorKind::NotFound {
            "no successful build recorded"
        } else {
            "cannot read the recorded build explanation"
        };
        let arg=crate::plan::shell_arg(&target);
        format!("{reason} for {target}. Run `anneal build {arg}` for a single-target explanation. For outputs from verification or pattern builds, use `anneal outputs {arg}`.")
    })?;
    if json {
        for row in &mut report.actions {
            row.inputs = None;
            if !trust {
                row.trust = None;
            }
        }
        println!(
            "{}",
            serde_json::to_string(&report).map_err(|e| e.to_string())?
        );
    } else {
        print_report(&report, trust);
    }
    Ok(0)
}

fn print_report(report: &Report, trust: bool) {
    println!("explain {} — last successful build", report.target);
    if !report.has_baseline {
        println!("  No previous build recorded for comparison.");
    }
    for row in &report.actions {
        let outcome = match row.outcome {
            Outcome::Executed => "executed",
            Outcome::LocalHit => "local cache hit",
            Outcome::RemoteHit => "remote cache hit",
        };
        let comparison = match row.comparison {
            Comparison::NoBaseline => "no baseline",
            Comparison::Added => "new action",
            Comparison::Changed if row.changes.is_empty() => {
                "action key changed (detail unavailable)"
            }
            Comparison::Changed => "action key changed",
            Comparison::Unchanged => "action key unchanged",
        };
        println!("  {} — {outcome}, {comparison}, {}", row.name, row.policy);
        for change in &row.changes {
            let kind = match change.change {
                ChangeKind::Added => "added",
                ChangeKind::Changed => "changed",
                ChangeKind::Removed => "removed",
            };
            println!("    {kind} {}", change.input);
        }
        if let Some(t) = row.trust.as_ref().filter(|_| trust) {
            println!(
                "    execution_policy={} exec_mode={} isolation={} state_owner={} host_toolchain={} network={}",
                t.execution_policy.as_deref().unwrap_or("standard"),
                t.exec_mode,
                t.isolation,
                t.state_owner.as_deref().unwrap_or("none"),
                t.host_toolchain,
                t.network
            );
            println!(
                "    assurance={} local_minimum={} remote_minimum={}",
                t.assurance.as_deref().unwrap_or("unknown"),
                t.local_assurance.as_deref().unwrap_or("unknown"),
                t.remote_assurance.as_deref().unwrap_or("unknown")
            );
            if let Some(f) = &t.family_evidence {
                f.print();
            }
            if let Some(p) = &t.provenance {
                println!(
                    "    tier={} grade={} platform={} warm_state={}",
                    p.tier, p.grade, p.platform, p.warm_state
                );
            } else {
                println!("    provenance unavailable");
            }
        }
    }
    for name in &report.removed_actions {
        println!("  removed action {name}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn success() -> ActionResult {
        ActionResult {
            exit_code: 0,
            test_exit_code: None,
            outputs: BTreeMap::new(),
            cache_hit: false,
            remote_cache_hit: false,
            provenance: None,
            skipped_dependency: None,
            failure_output: None,
        }
    }

    #[test]
    fn generated_inputs_follow_content_even_on_remote_hits() {
        let actions = [
            Action::builder("producer", ["./make"])
                .output("out", "out")
                .build(),
            Action::builder("consumer", ["./use"])
                .dependency_input("generated", "generated.txt", "producer", "out")
                .build(),
        ];
        let mut results = [success(), success()];
        results[0].outputs.insert("out".into(), Digest::of(b"A"));
        let run = |results: &[ActionResult], old| {
            compare(None, "//:app".into(), &actions, results, old).unwrap()
        };
        let first = run(&results, None);
        assert!(matches!(
            first.actions[1].comparison,
            Comparison::NoBaseline
        ));
        let same = run(&results, Some(first));
        assert!(matches!(same.actions[1].comparison, Comparison::Unchanged));
        assert!(matches!(same.actions[1].outcome, Outcome::Executed));
        results[0].outputs.insert("out".into(), Digest::of(b"B"));
        results[1].cache_hit = true;
        results[1].remote_cache_hit = true;
        let next = run(&results, Some(same));
        let consumer = &next.actions[1];
        assert!(matches!(consumer.outcome, Outcome::RemoteHit));
        assert!(matches!(consumer.comparison, Comparison::Changed));
        assert_eq!(consumer.changes[0].input, "file generated.txt");
        assert!(consumer.trust.as_ref().unwrap().provenance.is_none());
    }

    #[test]
    fn private_values_never_reach_disk_and_bad_history_can_be_replaced() {
        let root = tempfile::tempdir().unwrap();
        let exec = anneal_exec::LocalExecutor::new(root.path()).unwrap();
        let path = report_path(exec.store().local_root(), "//:app");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"{").unwrap();
        let actions = [
            Action::builder("task", ["./run", "command-secret"])
                .env("TOKEN", "env-secret")
                .build(),
            Action::builder("fetch https://user:pass-secret@host", Vec::<String>::new())
                .output("archive", "archive")
                .fetch("https://host/file?token=url-secret", Digest::of(b"content"))
                .build(),
        ];
        record(&exec, "//:app", &actions, &[success(), success()], false);
        let saved = fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("secret"));
        assert!(!saved.contains("https://"));
        assert!(!read(&path, "//:app").unwrap().has_baseline);
        let failed = ActionResult {
            exit_code: 1,
            ..success()
        };
        record(&exec, "//:app", &actions, &[failed, success()], false);
        assert_eq!(saved, fs::read_to_string(&path).unwrap());
    }
}
