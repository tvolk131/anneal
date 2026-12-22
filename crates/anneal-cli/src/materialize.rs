//! Export generated files for native tools. Materialize mirrors routed inputs,
//! while stage publishes a producer's manifests for the next analysis.

mod generate;
mod refresh;
mod setup;
pub(crate) mod verification;
pub(crate) use generate::{generate, owned_paths};
pub(crate) use refresh::{configured, entries, Entry};
pub(crate) use setup::setup;

#[derive(Clone, Copy)]
enum Mode {
    Write { force: bool },
    Check,
    Setup { check: bool },
}

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};

use anneal_action::{Action, ArtifactKind};
use anneal_core::{Configuration, Digest, Label};
use anneal_exec::materialize::{
    ApplyReport, CheckReport, Generated, MaterializeStore, Tag, TreeState,
};
use anneal_exec::{ActionResult, LocalExecutor};
use anneal_rules::{Artifact, ArtifactSource};

use crate::config::{open_workspace_store, ExecOptions};
use crate::pipeline::{analyze_target, failure_counts, print_action_status, Pipeline};

pub fn apply(
    target: &str,
    check: bool,
    force: bool,
    config: &Configuration,
    root: &Path,
    opts: &ExecOptions,
) -> Result<i32, String> {
    // An ordinary write never opts into tracked replacement. A targeted
    // check should enforce the same declared set as a workspace check.
    let tracked = if check {
        entries(root)?
            .into_iter()
            .find(|e| e.target == target)
            .map(|e| e.tracked)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let mode = if check {
        Mode::Check
    } else {
        Mode::Write { force }
    };
    apply_inner(target, mode, &tracked, config, root, opts)
}

fn apply_inner(
    target: &str,
    mode: Mode,
    tracked: &[PathBuf],
    config: &Configuration,
    root: &Path,
    opts: &ExecOptions,
) -> Result<i32, String> {
    let check = matches!(mode, Mode::Check | Mode::Setup { check: true });
    let force = matches!(mode, Mode::Write { force: true });
    let pipeline = analyze_target(target, config, root, opts)?;
    let label = &pipeline.label;

    if let Some(actual) = &pipeline.alias_actual {
        return Err(format!(
            "{label} is an alias; materialize its underlying target directly: \
             `anneal materialize {actual}`"
        ));
    }

    let routed = pipeline
        .graph
        .routed_data(label)
        .ok_or_else(|| format!("{label} was not analyzed"))?;
    if routed.is_empty() && tracked.is_empty() {
        println!("{label} routes no generated files — nothing to materialize");
        return Ok(0);
    }

    let Some(expanded) = run_producers("materialize", &pipeline, routed)? else {
        return Ok(1);
    };
    print_skipped(&expanded.skipped);
    let files = expanded.files;
    if files.is_empty() && tracked.is_empty() {
        println!("{label}'s routed data is all source-backed — already in the tree");
        return Ok(0);
    }

    let local_root = pipeline.exec.store().local_root();
    let staged = stage_store(local_root, root)?.paths();
    for entry in &files {
        let path = &entry.path;
        validate_destination(path)?;
        if tracked.is_empty() {
            // The store replaces (never follows) a final symlink it owns, and
            // refuses a foreign one; a symlinked parent is always an error.
            destination_state(root, path, "materialize", true)?;
        }
        if staged.contains(path) {
            return Err(format!("{} is owned by anneal stage", path.display()));
        }
    }
    if matches!(mode, Mode::Setup { .. }) {
        setup::require_ignored(root, &files)?;
    }
    let mut store = MaterializeStore::open(local_root, root)
        .map_err(|e| format!("reading materialize manifest: {e}"))?;
    if !tracked.is_empty() {
        let files = regular_files(&files)?;
        return refresh::tracked(root, &pipeline.exec, &store, tracked, &files, check);
    }
    let owner = label.to_string();

    if check {
        let report = store
            .check_entries(&owner, &files)
            .map_err(|e| format!("checking materialized files: {e}"))?;
        return Ok(print_check(report));
    }

    check_destinations(root, &store, Some(&owner), &files, force)?;

    let report = store
        .apply_entries(&owner, &files, pipeline.exec.cas(), force)
        .map_err(|e| format!("materializing: {e}"))?;
    let status = print_apply(root, report);
    if status != 0 && matches!(mode, Mode::Setup { .. }) {
        eprintln!(
            "Save local edits first. The override `anneal materialize {label} --force` can replace or remove copies across this group."
        );
    }
    Ok(status)
}

// Both apply (orphan pruning) and clean can remove previously owned paths.
// Check those alongside any new destinations before mutating the tree.
fn check_destinations(
    root: &Path,
    store: &MaterializeStore,
    owner: Option<&str>,
    files: &[Generated],
    force: bool,
) -> Result<(), String> {
    let entries = store.entries();
    let mut paths: BTreeSet<_> = files.iter().map(|entry| entry.path.as_path()).collect();
    for entry in &entries {
        if owner.is_none_or(|label| label == entry.label) {
            validate_destination(&entry.path)?;
            destination_state(root, &entry.path, "materialize", true)?;
            paths.insert(entry.path.as_path());
        }
    }
    if force {
        return Ok(());
    }
    let tracked = git_tracked(root, paths.into_iter())?;
    if !tracked.is_empty() {
        return Err(format!(
            "destination(s) tracked in git: {} — generated files should be gitignored; \
             use a [[materialize]] tracked list and --refresh for committed copies, or pass --force to proceed anyway",
            join_paths(&tracked)
        ));
    }
    Ok(())
}

fn print_check(report: CheckReport) -> i32 {
    for path in &report.fresh {
        println!("   fresh  {}", path.display());
    }
    for path in &report.stale {
        println!("   STALE  {}", path.display());
    }
    if report.stale.is_empty() {
        0
    } else {
        1
    }
}

fn print_apply(root: &Path, report: ApplyReport) -> i32 {
    for path in &report.written {
        println!("   wrote      {}", path.display());
    }
    for path in &report.unchanged {
        println!("   unchanged  {}", path.display());
    }
    for path in &report.pruned {
        println!("   pruned     {}", path.display());
    }
    for refusal in &report.refused {
        eprintln!(
            "   refused    {} — {}",
            refusal.path.display(),
            refusal.reason
        );
    }
    warn_unignored(root, report.written.iter().chain(&report.unchanged));

    if report.refused.is_empty() {
        0
    } else {
        1
    }
}

// Stage uses the same digest-guarded writer under the same workspace lock,
// but its files must stay visible to source walks in subsequent invocations.
fn stage_store(local_root: &Path, root: &Path) -> Result<MaterializeStore, String> {
    MaterializeStore::open(local_root.join("stage"), root)
        .map_err(|e| format!("reading stage manifest: {e}"))
}

pub fn stage(
    target: &str,
    root: &Path,
    config: &Configuration,
    opts: &ExecOptions,
    check: bool,
) -> Result<i32, String> {
    let pipeline = analyze_target(target, config, root, opts)?;
    let label = &pipeline.label;
    if let Some(actual) = &pipeline.alias_actual {
        return Err(format!(
            "{label} is an alias; use `anneal stage {actual}` directly"
        ));
    }
    let mut outputs = pipeline
        .graph
        .providers_for(label)
        .and_then(|p| p.files)
        .filter(|set| !set.files.is_empty())
        .ok_or_else(|| format!("{label} provides no files to stage"))?
        .files;
    for output in &mut outputs {
        if !matches!(output.source, ArtifactSource::Output { .. })
            || output.kind != ArtifactKind::File
        {
            return Err(format!(
                "stage requires generated regular files: {}",
                output.path.display()
            ));
        }
        output.path = Path::new(label.package()).join(&output.path);
        validate_stage_path(&output.path)?;
    }
    let Some(expanded) = run_producers("stage", &pipeline, &outputs)? else {
        return Ok(1);
    };
    let files = regular_files(&expanded.files)?;

    let owner = label.to_string();
    let local_root = pipeline.exec.store().local_root();
    let mut store = stage_store(local_root, root)?;
    let materialized = MaterializeStore::open(local_root, root)
        .map_err(|e| format!("reading materialize manifest: {e}"))?;
    let report = preflight_stage(root, &owner, &files, &store, &materialized, check)?;
    if check {
        return Ok(print_check(report));
    }
    let report = store
        .apply(&owner, &files, pipeline.exec.cas(), false)
        .map_err(|e| format!("staging: {e}"))?;
    Ok(print_apply(root, report))
}

// Check the entire set before updating a manifest/lockfile pair. In addition
// to content, stage requires ownership even when the bytes already match.
fn preflight_stage(
    root: &Path,
    owner: &str,
    files: &[(PathBuf, Digest)],
    store: &MaterializeStore,
    materialized: &MaterializeStore,
    check: bool,
) -> Result<CheckReport, String> {
    let mut desired: BTreeMap<_, _> = files
        .iter()
        .map(|(path, digest)| (path.as_path(), Some(*digest)))
        .collect();
    if desired.len() != files.len() {
        return Err(format!("{owner} provides duplicate stage destinations"));
    }
    let entries = store.entries();
    let mut owned = HashMap::new();
    for entry in &entries {
        if entry.label == owner {
            // Include orphans that apply would prune.
            validate_stage_path(&entry.path)?;
            desired.entry(entry.path.as_path()).or_insert(None);
            owned.insert(entry.path.as_path(), entry);
        } else if desired.contains_key(entry.path.as_path()) {
            return Err(format!(
                "{} is already staged by {}",
                entry.path.display(),
                entry.label
            ));
        }
    }
    let tracked = git_tracked(root, desired.keys().copied())?;
    if !tracked.is_empty() {
        return Err(format!(
            "stage refused destination(s) tracked in git: {}",
            join_paths(&tracked)
        ));
    }
    let materialized = materialized.paths();
    let mut report = CheckReport::default();
    for (path, digest) in desired {
        if materialized.contains(path) {
            return Err(format!("{} is owned by anneal materialize", path.display()));
        }
        let exists = destination_exists(root, path, "stage")?;
        if let Some(entry) = owned.get(path) {
            let state = store
                .tree_state(entry)
                .map_err(|e| format!("checking {}: {e}", path.display()))?;
            if state == TreeState::Intact && digest == Some(entry.digest) {
                report.fresh.push(path.to_owned());
                continue;
            }
            if !check && state == TreeState::Edited {
                return Err(format!(
                    "stage refused {}: edited since staged",
                    path.display()
                ));
            }
        } else if !check && exists {
            return Err(format!(
                "stage refused {}: existing file was not staged by anneal",
                path.display()
            ));
        }
        report.stale.push(path.to_owned());
    }
    Ok(report)
}

fn validate_stage_path(path: &Path) -> Result<(), String> {
    if !matches!(
        path.file_name().and_then(|n| n.to_str()),
        Some(
            "Cargo.toml"
                | "Cargo.lock"
                | "package.json"
                | "package-lock.json"
                | "pnpm-lock.yaml"
                | "pnpm-workspace.yaml"
        )
    ) {
        return Err(format!(
            "stage requires Cargo, npm or pnpm manifests and lockfiles: {}",
            path.display()
        ));
    }
    validate_destination(path)
}

fn validate_destination(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("empty materialization destination".into());
    }
    for component in path.components() {
        let Component::Normal(name) = component else {
            return Err(format!("invalid destination: {}", path.display()));
        };
        if name.eq_ignore_ascii_case(".git")
            || name.eq_ignore_ascii_case(".anneal")
            || name.to_string_lossy().contains(['\n', '\r'])
        {
            return Err(format!("invalid destination: {}", path.display()));
        }
    }
    Ok(())
}

// Never follow a link through a destination's parent or its final component,
// even for a missing file or an orphan that would be pruned.
fn destination_exists(root: &Path, path: &Path, operation: &str) -> Result<bool, String> {
    destination_state(root, path, operation, false)
}

// As above, but a final symlink is an existing destination rather than an
// error. Only the digest-guarded store may then replace (never follow) it.
fn destination_state(
    root: &Path,
    path: &Path,
    operation: &str,
    allow_leaf_link: bool,
) -> Result<bool, String> {
    let mut dest = root.to_path_buf();
    let mut components = path.components().peekable();
    while let Some(component) = components.next() {
        dest.push(component);
        match fs::symlink_metadata(&dest) {
            Ok(meta) if meta.is_symlink() && allow_leaf_link && components.peek().is_none() => {
                return Ok(true)
            }
            Ok(meta) if meta.is_symlink() => {
                return Err(format!("{operation} refused symlink: {}", dest.display()))
            }
            Ok(meta) if components.peek().is_none() && !meta.is_file() => {
                return Err(format!(
                    "{operation} requires a regular file: {}",
                    dest.display()
                ))
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(format!("checking {}: {e}", dest.display())),
        }
    }
    Ok(true)
}

pub fn list(root: &Path, opts: &ExecOptions) -> Result<i32, String> {
    let store = open_workspace_store(root, opts.store_dir.as_deref())?;
    let store = MaterializeStore::open(store.local_root().to_path_buf(), root)
        .map_err(|e| format!("reading materialize manifest: {e}"))?;
    let entries = store.entries();
    if entries.is_empty() {
        println!("nothing materialized");
        return Ok(0);
    }
    for entry in &entries {
        let state = match store
            .tree_state(entry)
            .map_err(|e| format!("checking {}: {e}", entry.path.display()))?
        {
            TreeState::Intact => "intact",
            TreeState::Edited => "EDITED",
            TreeState::Missing => "MISSING",
        };
        println!("  {state:>7}  {}  ({})", entry.path.display(), entry.label);
    }
    Ok(0)
}

pub fn clean(
    target: Option<&str>,
    force: bool,
    root: &Path,
    opts: &ExecOptions,
) -> Result<i32, String> {
    let label = target
        .map(|t| Label::parse(t).map_err(|e| format!("invalid target {t:?}: {e}")))
        .transpose()?
        .map(|l| l.to_string());
    let _store = open_workspace_store(root, opts.store_dir.as_deref())?;
    let _guard = _store
        .lock()
        .map_err(|e| format!("acquiring workspace lock: {e}"))?;
    let mut store = MaterializeStore::open(_store.local_root().to_path_buf(), root)
        .map_err(|e| format!("reading materialize manifest: {e}"))?;
    check_destinations(root, &store, label.as_deref(), &[], force)?;
    let report = store
        .clean(label.as_deref(), force)
        .map_err(|e| format!("cleaning materialized files: {e}"))?;
    if report.removed.is_empty() && report.refused.is_empty() {
        println!("nothing materialized");
        return Ok(0);
    }
    for path in &report.removed {
        println!("   removed  {}", path.display());
    }
    for refusal in &report.refused {
        eprintln!(
            "   kept     {} — {}",
            refusal.path.display(),
            refusal.reason
        );
    }
    Ok(if report.refused.is_empty() { 0 } else { 1 })
}

/// Everything a set of routed artifacts expands to in a checkout. Unsafe
/// symlinks from tree outputs are listed separately and never written.
#[derive(Default)]
pub(crate) struct Expanded {
    pub files: Vec<Generated>,
    pub skipped: Vec<Skipped>,
}

/// A tree symlink that is absolute, escapes its tree, loops or is malformed.
pub(crate) struct Skipped {
    pub path: PathBuf,
    pub target: String,
    pub risk: &'static str,
}

fn print_skipped(skipped: &[Skipped]) {
    for link in skipped {
        eprintln!(
            "   skipped    {} -> {} — unsafe symlink ({}), never recreated outside the sandbox",
            link.path.display(),
            link.target.escape_debug(),
            link.risk
        );
    }
}

/// Plain `(path, digest)` pairs for flows that only handle regular files.
fn regular_files(files: &[Generated]) -> Result<Vec<(PathBuf, Digest)>, String> {
    files
        .iter()
        .map(|entry| {
            if entry.kind.tag() == Tag::Symlink {
                Err(format!(
                    "{} is a symlink; tracked and staged copies support regular files only",
                    entry.path.display()
                ))
            } else {
                Ok((entry.path.clone(), entry.digest))
            }
        })
        .collect()
}

fn run_producers(
    command: &str,
    pipeline: &Pipeline,
    artifacts: &[Artifact],
) -> Result<Option<Expanded>, String> {
    let producers = producer_subgraph(&pipeline.actions, artifacts);
    let results = pipeline
        .exec
        .execute_graph_observed(&producers, &|action, result| {
            print_action_status(action, result)
        })
        .map_err(|e| e.to_string())?;
    let (failed, skipped) = failure_counts(&results);
    if failed > 0 || skipped > 0 {
        eprintln!(
            "{command} FAILED — {failed}/{} producing action(s) failed ({skipped} skipped)",
            producers.len()
        );
        return Ok(None);
    }

    generated_files(artifacts, &producers, &results, &pipeline.exec).map(Some)
}

fn producer_subgraph(actions: &[Action], artifacts: &[Artifact]) -> Vec<Action> {
    let terminals: Vec<anneal_exec::Terminal> = artifacts
        .iter()
        .filter_map(|artifact| match &artifact.source {
            ArtifactSource::Output { action, name } => Some(anneal_exec::Terminal {
                action: action.clone(),
                output: name.clone(),
            }),
            ArtifactSource::Source(_) => None,
        })
        .collect();
    anneal_exec::demanded(actions, &terminals)
}

fn generated_files(
    artifacts: &[Artifact],
    actions: &[Action],
    results: &[ActionResult],
    exec: &LocalExecutor,
) -> Result<Expanded, String> {
    let result_by_action: HashMap<&str, &ActionResult> =
        actions.iter().map(|a| a.name()).zip(results).collect();
    let mut out = Expanded::default();
    for artifact in artifacts {
        match &artifact.source {
            ArtifactSource::Source(_) => continue,
            ArtifactSource::Output { action, name } => {
                let result = result_by_action.get(action.as_str()).ok_or_else(|| {
                    format!("artifact references an action not in the graph: {action:?}")
                })?;
                let digest = result
                    .outputs
                    .get(name)
                    .ok_or_else(|| format!("action {action:?} did not produce output {name:?}"))?;
                match artifact.kind {
                    ArtifactKind::File | ArtifactKind::Executable => {
                        out.files.push(Generated::file(
                            artifact.path.clone(),
                            *digest,
                            artifact.kind == ArtifactKind::Executable,
                        ));
                    }
                    ArtifactKind::Tree => expand_tree(exec, digest, &artifact.path, &mut out)?,
                }
            }
        }
    }
    Ok(out)
}

/// Expand a tree output with its executable bits and its contained relative
/// symlinks. Link safety is decided against the tree manifest alone (see
/// `anneal_exec::tree::link_risk`), so a link can never reach a sibling of
/// the tree in the checkout.
fn expand_tree(
    exec: &LocalExecutor,
    digest: &Digest,
    prefix: &Path,
    out: &mut Expanded,
) -> Result<(), String> {
    use anneal_exec::tree::Leaf;
    let leaves = anneal_exec::tree::leaves_under(exec.cas(), digest, prefix)
        .map_err(|e| format!("expanding tree artifact `{}`: {e}", prefix.display()))?;
    for (path, leaf) in leaves {
        match leaf {
            Leaf::File { digest, executable } => {
                out.files.push(Generated::file(path, digest, executable))
            }
            Leaf::Symlink { target } => out.files.push(Generated::symlink(path, target)),
            Leaf::UnsafeSymlink { target, risk } => out.skipped.push(Skipped {
                path,
                target,
                risk: risk.as_str(),
            }),
        }
    }
    Ok(())
}

fn git_tracked<'p>(
    root: &Path,
    paths: impl Iterator<Item = &'p Path>,
) -> Result<Vec<PathBuf>, String> {
    anneal_query::changes::tracked(root, paths).map_err(|e| format!("checking git index: {e}"))
}

fn warn_unignored<'p>(root: &Path, paths: impl Iterator<Item = &'p PathBuf>) {
    let unignored = match anneal_query::changes::unignored(root, paths.map(PathBuf::as_path)) {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("note: could not check generated paths against .gitignore: {error}");
            return;
        }
    };
    if !unignored.is_empty() {
        eprintln!(
            "note: not gitignored: {} — add to .gitignore so generated copies don't dirty \
             `git status` (and the focus cone)",
            join_paths(&unignored)
        );
    }
}

fn join_paths(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}
