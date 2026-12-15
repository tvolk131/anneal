//! The materializer (§3.4): the CAS ↔ filesystem bridge.
//!
//! Answers *where do the bytes go?* It prepares a fresh sandbox root, hardlinks
//! declared inputs from the CAS into it (via [`Cas::link_into`], which owns the
//! hardlink-vs-copy mechanism), and after execution captures declared outputs back
//! into the CAS. It knows nothing about isolation — that is the sandbox's job.
//!
//! Path convention: the command runs with cwd = `<root>/<working_directory>`; input
//! and output paths are relative to that cwd. `HOME` and `TMPDIR` are dedicated
//! subdirectories of the root so tools have somewhere to write.
//!
//! [`Cas::link_into`]: anneal_cas::Cas::link_into

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anneal_cas::Cas;
use anneal_core::Digest;
use anneal_store::WorkspaceGuard;

use crate::error::ExecError;
use anneal_action::{Action, ArtifactKind, Input, InputSource};

/// A prepared sandbox: directories created and inputs materialized, ready to run.
pub(crate) struct PreparedSandbox {
    /// Root of the per-action sandbox (removed after the run unless retained).
    pub root: PathBuf,
    /// The command's working directory (`root/working_directory`).
    pub cwd: PathBuf,
    /// Canonical `HOME` for the action.
    pub home: PathBuf,
    /// Canonical `TMPDIR` for the action.
    pub tmp: PathBuf,
    /// Pre-execution signature for the checkout-local macOS package tree.
    pub vendor_stamp: Option<Digest>,
    pub sources: Option<crate::test_sources::Staged>,
    /// Relative input path -> host directory exposed only via a read-only bind.
    pub tree_mounts: BTreeMap<PathBuf, PathBuf>,
}

/// Create a fresh sandbox at `root` and materialize all declared inputs into it.
/// The caller owns the directory naming (a nonce for normal actions, a stable name
/// for snapshot-based ones).
pub(crate) fn prepare_at(
    guard: &WorkspaceGuard,
    action: &Action,
    root: PathBuf,
    fresh_inputs: bool,
    reuse_vendor: bool,
    reuse_sources: bool,
) -> Result<PreparedSandbox, ExecError> {
    let mut prepared = layout(guard, action, root)?;
    if reuse_vendor {
        prepared.vendor_stamp = crate::test_vendor::take(guard, action, &prepared.cwd)?;
    }
    let sources = reuse_sources
        .then(|| crate::test_sources::Sources::candidate(action))
        .flatten();
    let restored = match &sources {
        Some(s) if s.restore(guard, &prepared.cwd)? => Some(s),
        _ => None,
    };
    materialize_inputs(
        guard.store().cas(),
        action,
        &prepared.cwd,
        fresh_inputs,
        prepared.vendor_stamp.is_some(),
        restored,
    )?;
    prepared.sources = sources.and_then(|s| s.staged(&prepared.cwd));
    if reuse_vendor && prepared.vendor_stamp.is_none() {
        prepared.vendor_stamp =
            crate::test_vendor::signature(action, &prepared.cwd.join("vendor")).ok();
    }
    Ok(prepared)
}

/// Only sealed Linux actions can enforce a read-only directory mount.
/// Routed data remains in the ordinary per-file warm sync, where changed
/// files must have fresh mtimes for the inner build tool.
pub(crate) fn mount_tree(action: &Action, input: &Input) -> bool {
    cfg!(target_os = "linux")
        && action.execution_mode() == anneal_action::ExecutionMode::Sealed
        && input.kind == ArtifactKind::Tree
        && !input.writable
        && !input.mirror_to_tree
}

/// Create the sandbox directories and prepare read-only mounts for both
/// fresh and warm runs. Warm reuse then syncs only changed workspace files.
pub(crate) fn layout(
    guard: &WorkspaceGuard,
    action: &Action,
    root: PathBuf,
) -> Result<PreparedSandbox, ExecError> {
    // Joining a bare "." would append a CurDir component that `create_dir_all`
    // rejects, so treat the default working directory as the root itself.
    let cwd = if action.working_directory() == Path::new(".") {
        root.clone()
    } else {
        root.join(action.working_directory())
    };
    let home = root.join(".home");
    let tmp = root.join(".tmp");

    std::fs::create_dir_all(&cwd).map_err(ExecError::Io)?;
    std::fs::create_dir_all(&home).map_err(ExecError::Io)?;
    std::fs::create_dir_all(&tmp).map_err(ExecError::Io)?;

    // Pre-create parent directories for declared outputs, so an action can write to a
    // nested output path (e.g. `gen/config.json`) without creating the dir itself.
    for output in action.outputs().values() {
        if let Some(parent) = cwd.join(output).parent() {
            std::fs::create_dir_all(parent).map_err(ExecError::Io)?;
        }
    }

    let mut tree_mounts = BTreeMap::new();
    // Cargo fetch mode reserves the entire vendor directory for package
    // trees. Other dependency inputs may share a parent with writable files.
    let mut packages = BTreeMap::new();
    for input in action.inputs().values().filter(|i| mount_tree(action, i)) {
        let digest = input_digest(input)?;
        if action.env().contains_key("ANNEAL_CARGO_BUILD_EPOCH")
            && input.path.parent() == Some(Path::new("vendor"))
        {
            packages.insert(PathBuf::from(input.path.file_name().unwrap()), *digest);
        } else {
            tree_mounts.insert(input.path.clone(), guard.tree_mount(digest)?);
        }
    }
    if !packages.is_empty() {
        tree_mounts.insert(PathBuf::from("vendor"), guard.tree_set_mount(&packages)?);
    }
    Ok(PreparedSandbox {
        vendor_stamp: None,
        sources: None,
        tree_mounts,
        root,
        cwd,
        home,
        tmp,
    })
}

/// The scheduler resolves all producer outputs before staging.
fn input_digest(input: &Input) -> Result<&Digest, ExecError> {
    match &input.source {
        InputSource::Blob(digest) => Ok(digest),
        InputSource::Output { action, name } => Err(ExecError::UnresolvedInput {
            action: action.clone(),
            output: name.clone(),
        }),
    }
}

/// Place all inputs that are not mounted directly from the store.
fn materialize_inputs(
    cas: &Cas,
    action: &Action,
    cwd: &Path,
    fresh_inputs: bool,
    vendor_restored: bool,
    restored: Option<&crate::test_sources::Sources>,
) -> Result<(), ExecError> {
    for input in action.inputs().values() {
        if restored.is_some_and(|s| s.covers(&input.path))
            || mount_tree(action, input)
            || (vendor_restored && input.path.starts_with("vendor"))
        {
            continue;
        }
        let digest = input_digest(input)?;
        let dest = cwd.join(&input.path);
        match input.kind {
            ArtifactKind::File if !input.writable && !fresh_inputs => {
                cas.link_into(digest, &dest)?;
            }
            ArtifactKind::File | ArtifactKind::Executable => {
                cas.clone_private_into(
                    digest,
                    &dest,
                    input.writable,
                    input.kind == ArtifactKind::Executable,
                )?;
            }
            ArtifactKind::Tree => {
                anneal_snapshot::tree::materialize_with_freshness(
                    cas,
                    digest,
                    &dest,
                    input.writable,
                    fresh_inputs,
                )?;
            }
        }
    }
    Ok(())
}

/// Read each declared output from the sandbox and store it in the CAS, returning the
/// logical-name → content-digest map. A missing declared output is an action error.
pub(crate) fn capture(
    cas: &Cas,
    action: &Action,
    prepared: &PreparedSandbox,
    warm_outputs: bool,
) -> Result<BTreeMap<String, Digest>, ExecError> {
    let mut outputs = BTreeMap::new();
    for (name, rel_path) in action.outputs() {
        let path = prepared.cwd.join(rel_path);
        let digest = match action.output_kind(name) {
            ArtifactKind::File | ArtifactKind::Executable => {
                let captured = if warm_outputs {
                    cas.ingest_warm_output(&path)
                } else {
                    std::fs::read(&path).and_then(|bytes| cas.put(&bytes))
                };
                captured.map_err(|e| {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        ExecError::MissingOutput(name.clone())
                    } else {
                        ExecError::Io(e)
                    }
                })?
            }
            ArtifactKind::Tree => anneal_snapshot::tree::capture(cas, &path).map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    ExecError::MissingOutput(name.clone())
                } else {
                    ExecError::Io(e)
                }
            })?,
        };
        outputs.insert(name.clone(), digest);
    }
    Ok(outputs)
}
