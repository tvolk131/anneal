//! Explicit workspace checks that require the developer's native environment.
//! Discovered commands are advice only and cannot enter this execution path.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Verification {
    #[serde(default)]
    native: Vec<Check>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Check {
    pub name: String,
    pub cwd: PathBuf,
    pub argv: Vec<String>,
    timeout_seconds: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    Pending,
    Blocked,
    Passed,
    Failed,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Outcome {
    pub name: String,
    pub status: State,
    pub exit: Option<i32>,
}

impl Outcome {
    pub fn print(&self) -> String {
        let state = match self.status {
            State::Pending => "pending",
            State::Blocked => "blocked",
            State::Passed => "passed",
            State::Failed => "FAILED",
        };
        format!("  native  {}  {state}", self.name)
    }
}

pub(crate) fn validate(root: &Path, cwd: &Path, argv: &[String], key: &str) -> Result<(), String> {
    if argv.first().is_none_or(|s| s.trim().is_empty()) || argv.iter().any(|s| s.contains('\0')) {
        return Err(format!(
            "[[{key}]] needs an argv array starting with an executable"
        ));
    }
    let mut dir = root.to_path_buf();
    for part in cwd.components() {
        match part {
            Component::CurDir => continue,
            Component::Normal(name) => dir.push(name),
            _ => return Err(format!("{key} cwd must be relative to the workspace")),
        }
        if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            return Err(format!(
                "{key} requires an existing directory without symlinks: {}",
                dir.display()
            ));
        }
    }
    Ok(())
}

pub fn configured(root: &Path) -> Result<Vec<Check>, String> {
    let Some(table) = crate::settings::read(&root.join("anneal.toml"))?.remove("verify") else {
        return Ok(Vec::new());
    };
    let spec: Verification = table
        .try_into()
        .map_err(|e| format!("anneal.toml [verify]: {e}"))?;
    let mut names = BTreeSet::new();
    for check in &spec.native {
        let name = &check.name;
        if name.is_empty()
            || name.len() > 128
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || !names.insert(name)
        {
            return Err("[[verify.native]] needs unique names of 1 to 128 letters, digits, dots, underscores or hyphens".into());
        }
        if check
            .timeout_seconds
            .is_some_and(|s| !(1..=86400).contains(&s))
        {
            return Err(format!(
                "verify.native {name} timeout_seconds must be in 1..=86400"
            ));
        }
        validate(root, &check.cwd, &check.argv, "verify.native")?;
    }
    Ok(spec.native)
}

impl Check {
    pub fn outcome(&self, status: State) -> Outcome {
        Outcome {
            name: self.name.clone(),
            status,
            exit: None,
        }
    }
}

pub fn run(root: &Path, checks: &[Check]) -> Result<Vec<Outcome>, String> {
    let mut outcomes = Vec::new();
    for check in checks {
        let mut outcome = check.outcome(State::Failed);
        validate(root, &check.cwd, &check.argv, "verify.native")?;
        eprintln!(
            "Running native check {} on the host (uncached, outside the sandbox)",
            check.name
        );
        let mut command = Command::new(&check.argv[0]);
        command
            .args(&check.argv[1..])
            .current_dir(root.join(&check.cwd))
            .stdin(Stdio::null())
            .stdout(std::io::stderr());
        match anneal_exec::run_host_check(
            &mut command,
            check.timeout_seconds.unwrap_or(1800) * 1000,
        ) {
            Ok(status) => {
                outcome.exit = status.code();
                if status.success() {
                    outcome.status = State::Passed;
                } else {
                    eprintln!("Native check {} failed ({status})", check.name);
                }
            }
            Err(e) if anneal_exec::is_cancelled() => return Err(e.to_string()),
            Err(e) => eprintln!("Native check {} failed: {e}", check.name),
        }
        outcomes.push(outcome);
    }
    Ok(outcomes)
}
