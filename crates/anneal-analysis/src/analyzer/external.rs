//! A workspace needs its manifests before the language rule can enumerate
//! actions. Restrict this early phase to pinned archives and tree operations.
//! In particular, an output with type Tree alone is insufficient authority.

use super::{AnalysisError, AnalyzedTarget, Analyzer};
use anneal_action::ArtifactKind;
use anneal_core::Label;
use anneal_exec::tree::{decode_manifest, TreeEntryKind};
use anneal_loader::TargetGraph;
use anneal_rules::{Artifact, ArtifactSource, RuleError};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

pub(super) struct Source {
    pub label: Label,
    prefix: PathBuf,
    closure: HashSet<Label>,
}

fn invalid(label: &Label, message: impl ToString) -> AnalysisError {
    AnalysisError::Rule {
        label: label.clone(),
        error: RuleError::Message(format!("workspace source: {}", message.to_string())),
    }
}

impl Source {
    pub fn parse(graph: &TargetGraph, owner: &Label) -> Result<Option<Self>, AnalysisError> {
        let decl = graph
            .get(owner)
            .ok_or_else(|| AnalysisError::MissingTarget(owner.clone()))?;
        if !matches!(
            decl.kind.as_str(),
            "cargo_workspace" | "npm_workspace" | "pnpm_workspace" | "python_workspace"
        ) {
            return Ok(None);
        }
        let subdir = decl
            .attrs
            .string_opt("subdir")
            .map_err(|e| invalid(owner, e))?;
        if decl.attrs.get("src").is_none() {
            if subdir.is_some() {
                return Err(invalid(owner, "subdir requires src"));
            }
            return Ok(None);
        }
        let label = decl
            .attrs
            .label("src")
            .map_err(|e| invalid(owner, e))?
            .clone();
        if label.subtarget().is_some() {
            return Err(invalid(owner, "src must name a whole source tree target"));
        }
        if let Some(dir) = subdir {
            if dir.contains(['\\', '\0'])
                || dir.split('/').any(|part| matches!(part, "" | "." | ".."))
            {
                return Err(invalid(owner, "subdir must be a clean relative directory"));
            }
        }
        let mut closure = HashSet::new();
        let mut todo = vec![label.clone()];
        while let Some(dep) = todo.pop() {
            if !closure.insert(dep.clone()) {
                continue;
            }
            let source = graph
                .get(&dep)
                .ok_or_else(|| AnalysisError::MissingTarget(dep.clone()))?;
            match source.kind.as_str() {
                "http_archive" | "github_repository" | "git_repository" | "patch_tree" | "overlay_tree" | "subtree" => (),
                kind => return Err(invalid(owner,format!("{dep} ({kind}) is not a pinned archive or supported source tree transformation"))),
            }
            todo.extend(source.deps.iter().map(Label::base));
        }
        Ok(Some(Self {
            label,
            prefix: PathBuf::from(subdir.unwrap_or_default()),
            closure,
        }))
    }

    pub fn prepare(
        &self,
        analyzer: &Analyzer<'_>,
        targets: &HashMap<Label, AnalyzedTarget>,
        order: &[Label],
    ) -> Result<BTreeMap<PathBuf, Artifact>, AnalysisError> {
        let fail = |message: &str| invalid(&self.label, message);
        let runner = analyzer.executor.ok_or_else(|| {
            fail("external workspaces require an executor to prepare the pinned source")
        })?;
        let Some(
            [Artifact {
                kind: ArtifactKind::Tree,
                source: ArtifactSource::Output { action, name },
                ..
            }],
        ) = targets[&self.label]
            .providers
            .files
            .as_ref()
            .map(|f| f.files.as_slice())
        else {
            return Err(fail("expected exactly one tree output"));
        };
        let actions = order
            .iter()
            .filter(|l| self.closure.contains(*l))
            .flat_map(|l| targets[l].actions.iter().cloned())
            .collect::<Vec<_>>();
        let digest = runner
            .prepare_source(&actions, action, name)
            .map_err(|e| invalid(&self.label, e))?;
        let entries =
            decode_manifest(analyzer.cas, &digest).map_err(|e| invalid(&self.label, e))?;
        let mut files = BTreeMap::new();
        for entry in entries {
            let Ok(path) = entry.path.strip_prefix(&self.prefix) else {
                continue;
            };
            match entry.kind {
                TreeEntryKind::Dir => continue,
                TreeEntryKind::Symlink(_) => {
                    return Err(fail(&format!(
                        "unsupported symlink in external workspace: {}",
                        entry.path.display()
                    )))
                }
                TreeEntryKind::File { digest, executable } => {
                    if path.as_os_str().is_empty() {
                        return Err(fail("subdir points to a file"));
                    }
                    let file = Artifact {
                        path: path.to_path_buf(),
                        source: ArtifactSource::Source(digest),
                        kind: if executable {
                            ArtifactKind::Executable
                        } else {
                            ArtifactKind::File
                        },
                    };
                    files.insert(file.path.clone(), file);
                }
            }
        }
        if files.is_empty() {
            return Err(fail(&format!(
                "no files under source directory '{}'",
                self.prefix.display()
            )));
        }
        Ok(files)
    }
}
