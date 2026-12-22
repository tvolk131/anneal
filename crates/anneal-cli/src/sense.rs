//! Advisory script-level observations in the original sealed action. Never
//! grant an input, edit a declaration, or publish a verification verdict.
use crate::{config::ExecOptions, diagnostics, pipeline};
use anneal_action::{Action, ArtifactKind, ExecutionMode, LocalIpc};
use anneal_core::Configuration;
use serde_json::json;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

#[derive(clap::Args)]
pub struct Args {
    /// A command_test running a direct Python or Node script.
    target: String,
    #[arg(long)]
    pub json: bool,
}

/// Whether `anneal sense` can observe this action's script.
pub(crate) fn supports(action: &Action) -> bool {
    instrument(action).is_ok()
}

fn instrument(action: &Action) -> Result<Vec<String>, String> {
    let unsupported = "sense requires a sealed command_test running a single literal 'python3 [flags] script.py' or 'node script.js' command without services";
    let [shell, flag, script] = action.command() else {
        return Err(unsupported.into());
    };
    if shell != "sh"
        || flag != "-c"
        || !action.is_test()
        || action.local_ipc() != LocalIpc::None
        || action.execution_mode() != ExecutionMode::Sealed
        || action.allows_network()
        || !action.states().is_empty()
        || !script
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" _-./=:".contains(&b))
    {
        return Err(unsupported.into());
    }
    let mut words = script.split_ascii_whitespace().peekable();
    let exe = words.next().ok_or(unsupported)?;
    let mut cmd = vec![exe.to_string()];
    match exe {
        "python3" => {
            while let Some(&arg @ ("-I" | "-B" | "-S" | "-u")) = words.peek() {
                cmd.push(arg.to_owned());
                words.next();
            }
            cmd.extend(["-c".into(), include_str!("sense/python.py").into()]);
        }
        "node" => cmd.extend([
            "-e".into(),
            include_str!("sense/node.cjs").into(),
            "--".into(),
        ]),
        _ => return Err(unsupported.into()),
    }
    let entry = words.peek().ok_or(unsupported)?;
    if entry.starts_with('-') || diagnostics::clean_relative_path(entry).is_none() {
        return Err(unsupported.into());
    }
    cmd.extend(words.map(str::to_owned));
    Ok(cmd)
}

#[derive(Default, serde::Serialize)]
struct Observations {
    reads: BTreeSet<String>,
    writes: BTreeSet<String>,
    tools: BTreeSet<String>,
    environment: BTreeSet<String>,
    truncated: bool,
}

fn observations(log: &str) -> Result<Observations, String> {
    let mut seen = Observations::default();
    let mut started = false;
    for (idx, raw) in log
        .lines()
        .filter_map(|l| l.strip_prefix("ANNEAL_OBSERVE "))
        .enumerate()
    {
        if idx >= 2050 {
            seen.truncated = true;
            break;
        }
        if raw.len() > 2048 {
            continue;
        }
        let Ok([kind, value]) = serde_json::from_str::<[String; 2]>(raw) else {
            continue;
        };
        if value.is_empty() || value.len() > 256 {
            continue;
        }
        match kind.as_str() {
            "started" => started = true,
            "truncated" => seen.truncated = true,
            "env"
                if value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_') =>
            {
                seen.environment.insert(value);
            }
            "tool"
                if value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.+".contains(&b)) =>
            {
                seen.tools.insert(value);
            }
            "read" | "write" if !value.contains(['?', '#', '=']) => {
                if let Some(path) = diagnostics::clean_relative_path(&value) {
                    if kind == "read" {
                        seen.reads.insert(path);
                    } else {
                        seen.writes.insert(path);
                    }
                }
            }
            _ => (),
        }
    }
    if !started {
        return Err("script observation did not start or its output was truncated".into());
    }
    Ok(seen)
}

pub fn run(
    root: &Path,
    cfg: &Configuration,
    opts: &ExecOptions,
    args: Args,
) -> Result<i32, String> {
    let pipe = pipeline::analyze_target(&args.target, cfg, root, opts)?;
    let label = pipe.alias_actual.as_ref().unwrap_or(&pipe.label);
    let mut actions = anneal_analysis::demanded_actions(&pipe.graph, label, true);
    let name = format!("command_test {label}");
    let index = actions
        .iter()
        .position(|a| a.name() == name)
        .ok_or("sense currently supports direct command_test scripts")?;
    let action = &actions[index];
    let command = instrument(action)?;
    let inputs: Vec<(PathBuf, _)> = action
        .inputs()
        .values()
        .map(|i| (i.path.clone(), i.kind))
        .collect();
    let read_only: Vec<PathBuf> = action
        .inputs()
        .values()
        .filter(|i| !i.writable)
        .map(|i| i.path.clone())
        .collect();
    let original = action.clone();
    actions[index] = action.observation_probe(command);
    let results = pipe
        .exec
        .execute_graph(&actions)
        .map_err(|e| e.to_string())?;
    let (ok, log) = pipeline::read_test_result(&pipe.exec, &results[index])
        .ok_or("no script observations available. Check prerequisites with anneal test")?;
    let seen = observations(&log)?;
    let covers = |input: &(PathBuf, ArtifactKind), p: &String| {
        let path = Path::new(p);
        path == input.0 || (input.1 == ArtifactKind::Tree && path.starts_with(&input.0))
    };
    let missing: Vec<_> = seen
        .reads
        .iter()
        .filter(|p| !seen.writes.contains(*p) && !inputs.iter().any(|i| covers(i, p)))
        .collect();
    // Writes to a declared input fail on Linux (read-only mount) and macOS
    // (read-only file mode); the observation shows the attempt either way.
    let input_writes: Vec<_> = seen
        .writes
        .iter()
        .filter(|p| read_only.iter().any(|i| Path::new(p) == i.as_path()))
        .collect();
    let failure = if ok {
        Vec::new()
    } else {
        failure_findings(root, &original, label.package(), &log, &seen)
    };
    let unobserved: Vec<_> = inputs
        .iter()
        .filter(|i| !seen.reads.iter().any(|p| covers(i, p)))
        .map(|i| &i.0)
        .collect();
    if args.json {
        println!(
            "{}",
            json!({"version":1,"ok":ok,"advisory":true,"target":label.to_string(),
            "observations":seen,"undeclared_reads":missing,"unobserved_inputs":unobserved,
            "input_writes":input_writes,"failure_findings":failure})
        );
    } else {
        println!("Advisory observations for {label} (partial, script process only)");
        for (what, items) in [
            ("read", &seen.reads),
            ("write", &seen.writes),
            ("tool", &seen.tools),
            ("environment", &seen.environment),
        ] {
            for value in items {
                println!("  {what}  {value:?}");
            }
        }
        for value in missing {
            println!("  review undeclared read  {value:?}");
        }
        for value in unobserved {
            println!("  input not observed  {value:?}");
        }
        for value in input_writes {
            println!("  review write to read-only input  {value:?}");
        }
        for row in &failure {
            println!(
                "  {} {}  {}",
                row["confidence"].as_str().unwrap_or_default(),
                row["kind"].as_str().unwrap_or_default().replace('_', " "),
                row["message"].as_str().unwrap_or_default()
            );
            for line in row["evidence"].as_array().into_iter().flatten() {
                println!("      evidence: {}", line.as_str().unwrap_or_default());
            }
        }
        if seen.truncated {
            println!("  observation limit reached");
        }
        if !ok {
            eprintln!("The observed script failed. Run anneal test {label} for diagnostics.");
        }
    }
    Ok(if ok { 0 } else { 1 })
}

/// Classify why the observed script failed, and strengthen a missing-input
/// finding the script was actually seen reading. Observation lines are
/// removed first so their paths are never mistaken for tool output.
fn failure_findings(
    root: &Path,
    action: &Action,
    package: &str,
    log: &str,
    seen: &Observations,
) -> Vec<serde_json::Value> {
    use anneal_exec::failure_diagnosis::{self as fd, Confidence, FailureKind, Place};
    let output: String = log
        .lines()
        .filter(|l| !l.starts_with("ANNEAL_OBSERVE "))
        .flat_map(|l| [l, "\n"])
        .collect();
    let mut ctx = fd::Context::new(action);
    ctx.package = Some(package);
    ctx.workspace_root = Some(root);
    let mut findings = fd::diagnose(&ctx, &output);
    for f in &mut findings {
        let observed = f.kind == FailureKind::InaccessibleInput
            && matches!(&f.place, Some(Place::Tree(rel))
                if rel.to_str().is_some_and(|p| seen.reads.contains(p)));
        if observed {
            f.confidence = Confidence::Likely;
            f.evidence
                .push("observed: the script read this path".into());
        }
    }
    findings.sort_by_key(|f| f.confidence);
    findings
        .into_iter()
        .map(|f| diagnostics::sandbox_finding_json(f, None))
        .collect()
}
