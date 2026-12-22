//! Compare checkout copies against the same immutable outputs consumed by
//! verification. Never run a second generator or modify the checkout here.
use super::*;
use anneal_rules::ArtifactSource::Output;
use serde::Serialize;

#[derive(Clone, Serialize, serde::Deserialize)]
pub(crate) struct Issue {
    pub target: String,
    pub code: String,
    pub path: PathBuf,
}

impl Issue {
    pub fn message(&self) -> String {
        let hint = match self.code.as_str() {
            "tracked_generated" => "remove the generated output from Git and ignore it",
            "edited_generated" => {
                "preserve any edits, then restore the ignored copy with anneal setup"
            }
            _ => "run anneal materialize --check and migrate this copy out of Git",
        };
        format!(
            "{} {} ({}): {hint}",
            self.code,
            self.path.display(),
            self.target
        )
    }
}

#[derive(Default)]
pub(crate) struct Copies {
    groups: BTreeMap<String, Vec<Artifact>>,
}

impl Copies {
    pub fn record(&mut self, label: &Label, artifacts: &[Artifact]) {
        self.groups
            .insert(label.base().to_string(), artifacts.to_vec());
    }

    pub fn check(
        &self,
        root: &Path,
        exec: &LocalExecutor,
        actions: &[Action],
        results: &[ActionResult],
    ) -> Result<Vec<Issue>, String> {
        let mut issues = Vec::new();
        let store = MaterializeStore::open(exec.store().local_root(), root)
            .map_err(|e| format!("reading materialize manifest: {e}"))?;
        let available: BTreeSet<_> = actions.iter().map(|a| a.name()).collect();
        // Every generated route is private by default, including consumers
        // that never need editor copies. Check directory roots as well so Git
        // cannot retain files that a generator stopped emitting.
        let groups = entries(root)?;
        let legacy: BTreeSet<_> = groups
            .iter()
            .filter(|g| self.groups.contains_key(&g.target))
            .flat_map(|g| &g.tracked)
            .collect();
        let mut routes = BTreeMap::new();
        for (target, artifacts) in &self.groups {
            for artifact in artifacts {
                if matches!(artifact.source, Output { .. }) {
                    routes.insert(artifact.path.as_path(), target);
                }
            }
        }
        for path in git_tracked(root, routes.keys().copied())? {
            if legacy.contains(&path) {
                continue;
            }
            let target = path
                .ancestors()
                .find_map(|parent| routes.get(parent))
                .ok_or_else(|| format!("unexpected tracked output: {}", path.display()))?;
            issues.push(Issue {
                target: target.to_string(),
                path,
                code: "tracked_generated".into(),
            });
        }
        for group in groups.into_iter().filter(|g| !g.native()) {
            let Some(artifacts) = self.groups.get(&group.target) else {
                continue;
            };
            let mut issue = |code: &str, path: &Path| {
                issues.push(Issue {
                    target: group.target.clone(),
                    path: path.to_owned(),
                    code: code.into(),
                })
            };
            // Compatibility copies must agree in both membership and bytes.
            // A check-only target can prune a producer. Never claim parity
            // without its actual output.
            if let Some(artifact) = artifacts.iter().find(|a| {
                matches!(&a.source,
                Output {action, ..} if !available.contains(action.as_str()))
            }) {
                issue("unverified_generated", &artifact.path);
                continue;
            }
            let expanded = generated_files(artifacts, actions, results, exec)?;
            let mut missing: BTreeSet<_> = group.tracked.iter().cloned().collect();
            for path in expanded.skipped.iter().map(|link| &link.path) {
                validate_destination(path)?;
                missing.remove(path);
                issue("stale_generated", path);
            }
            for entry in expanded.files {
                let path = entry.path;
                validate_destination(&path)?;
                // Tracked copies are regular files (refresh refuses links).
                if entry.kind.tag() == Tag::Symlink
                    || !missing.remove(&path)
                    || !destination_exists(root, &path, "verify")?
                    || Digest::of(
                        &fs::read(root.join(&path))
                            .map_err(|e| format!("reading {}: {e}", path.display()))?,
                    ) != entry.digest
                {
                    issue("stale_generated", &path);
                }
            }
            for path in missing {
                issue("stale_generated", &path);
            }
        }
        // A missing ignored copy is fine, as is an intact copy from an older
        // generation. Only report a local edit relative to what setup wrote.
        for entry in store.entries() {
            if self.groups.contains_key(&entry.label)
                && destination_state(root, &entry.path, "verify", true)?
                && matches!(
                    store.tree_state(&entry).map_err(|e| e.to_string())?,
                    TreeState::Edited
                )
            {
                issues.push(Issue {
                    target: entry.label,
                    path: entry.path,
                    code: "edited_generated".into(),
                });
            }
        }
        Ok(issues)
    }
}
