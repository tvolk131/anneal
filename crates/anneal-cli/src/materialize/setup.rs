//! Native checkout preparation. Build and verify must never dispatch host commands.
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anneal_core::{Configuration, Digest};
use anneal_query::changes;
use serde::Deserialize;

use crate::config::ExecOptions;

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Setup {
    #[serde(default)]
    install: Vec<Install>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Install {
    cwd: PathBuf,
    argv: Vec<String>,
}

fn installs(root: &Path) -> Result<Vec<Install>, String> {
    let Some(table) = crate::settings::read(&root.join("anneal.toml"))?.remove("setup") else {
        return Ok(Vec::new());
    };
    let setup: Setup = table
        .try_into()
        .map_err(|e| format!("anneal.toml [setup]: {e}"))?;
    for step in &setup.install {
        if step.argv.first().is_none_or(|s| s.trim().is_empty()) {
            return Err("[[setup.install]] needs an argv array starting with an executable".into());
        }
        let mut dir = root.to_path_buf();
        for component in step.cwd.components() {
            match component {
                Component::CurDir => continue,
                Component::Normal(name) => dir.push(name),
                _ => return Err("setup.install cwd must be relative to the workspace".into()),
            }
            if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                return Err(format!(
                    "setup.install requires an existing directory without symlinks: {}",
                    dir.display()
                ));
            }
        }
    }
    Ok(setup.install)
}

pub(super) fn require_ignored(root: &Path, files: &[(PathBuf, Digest)]) -> Result<(), String> {
    if !changes::has_git_worktree(root).map_err(|e| e.to_string())? {
        return Ok(());
    }
    let unignored: Vec<_> = files
        .iter()
        .filter(|(p, _)| !changes::ignored(root, p))
        .map(|(p, _)| p.clone())
        .collect();
    if !unignored.is_empty() {
        return Err(format!("setup requires untracked, gitignored destinations. Check .gitignore and the Git index for: {}", super::join_paths(&unignored)));
    }
    Ok(())
}

pub(crate) fn setup(
    root: &Path,
    config: &Configuration,
    opts: &ExecOptions,
    check: bool,
    install: bool,
) -> Result<i32, String> {
    let entries = super::entries(root)?;
    let steps = installs(root)?;
    if entries.is_empty() && steps.is_empty() {
        println!("No native setup configured. Managed builds consume generated inputs directly. See anneal setup --help.");
        return Ok(0);
    }
    let mut status = 0;
    for entry in entries {
        if !entry.native() {
            println!(
                "Skipping tracked copies for {}. Use materialize --check to check them.",
                entry.target
            );
            continue;
        }
        println!("{}:", entry.target);
        let code = super::apply_inner(
            &entry.target,
            super::Mode::Setup { check },
            &[],
            config,
            root,
            opts,
        )?;
        if code != 0 && !check {
            return Ok(code);
        }
        status = status.max(code);
    }
    if !steps.is_empty() && !install {
        println!("Native dependencies were not installed. Review [[setup.install]] and use anneal setup --install to run them on the host.");
    }
    if install {
        for step in steps {
            let program = &step.argv[0];
            println!(
                "Running {program} in {} on the host (outside the sandbox)",
                step.cwd.display()
            );
            let result = Command::new(program)
                .args(&step.argv[1..])
                .current_dir(root.join(&step.cwd))
                .status()
                .map_err(|e| format!("running {program}: {e}"))?;
            if !result.success() {
                return Err(format!(
                    "native setup failed in {}: {result}",
                    step.cwd.display()
                ));
            }
        }
    }
    Ok(status)
}
