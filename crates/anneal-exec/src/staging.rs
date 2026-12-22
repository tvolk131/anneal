//! The materializer (§3.4): the CAS ↔ filesystem bridge.
//!
//! Answers *where do the bytes go?* It prepares a fresh sandbox root, places
//! verified inputs from the CAS into it via [`Cas::link_into`], and after
//! execution captures declared outputs back
//! into the CAS. It knows nothing about isolation — that is the sandbox's job.
//!
//! Path convention: the command runs with cwd = `<root>/<working_directory>`; input
//! and output paths are relative to that cwd. `HOME` and `TMPDIR` are dedicated
//! subdirectories of the root so tools have somewhere to write.
//!
//! [`Cas::link_into`]: anneal_cas::Cas::link_into

use std::collections::{BTreeMap, HashSet};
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
    /// The executor allocated a fresh path for this invocation only.
    pub unique_root: bool,
    /// The command's working directory (`root/working_directory`).
    pub cwd: PathBuf,
    /// Canonical `HOME` for the action.
    pub home: PathBuf,
    /// Canonical `TMPDIR` for the action.
    pub tmp: PathBuf,
    pub sources: Option<crate::test_sources::Staged>,
    /// Guest path to private host view. Read-only bind or disposable overlay.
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
    let vendor_staged = reuse_vendor && crate::test_vendor::stage(guard, action, &prepared.cwd)?;
    let sources = reuse_sources
        .then(|| crate::test_sources::Sources::candidate(action))
        .flatten();
    let restored = match &sources {
        Some(s) if s.restore(guard, &prepared.cwd)? => Some(s),
        _ => None,
    };
    materialize_inputs(
        guard,
        action,
        &prepared,
        fresh_inputs,
        vendor_staged,
        restored,
    )?;
    prepared.sources = sources.and_then(|s| s.staged(&prepared.cwd));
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
    // Copy-up can change rename semantics. Only explicitly opted-in,
    // disposable and uncached actions may use a writable overlay.
    #[cfg(target_os = "linux")]
    if action.cache_policy() == anneal_action::CachePolicy::NonCacheable
        && action.states().is_empty()
    {
        for input in action.inputs().values().filter(|input| input.writable) {
            if crate::sandbox::writable_tree_overlay(action, input, &guard.store().sandboxes_root())
            {
                let lower = guard.tree_overlay_lower(input_digest(input)?)?;
                tree_mounts.insert(input.path.clone(), lower);
            }
        }
    }
    Ok(PreparedSandbox {
        unique_root: false,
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

/// Check whether any declared inputs share a destination or have a prefix
/// overlap between file and tree paths. Component-lexicographic sorting makes
/// the check exact in O((F + T) log T).
fn has_path_overlap(files: &[(&Input, Digest)], trees: &[(&Input, Digest)]) -> bool {
    let mut seen_files = HashSet::with_capacity(files.len());
    for (input, _) in files {
        if !seen_files.insert(input.path.as_path()) {
            return true;
        }
    }
    if trees.is_empty() {
        return false;
    }
    let mut tree_paths: Vec<&Path> = trees.iter().map(|(i, _)| i.path.as_path()).collect();
    tree_paths.sort_unstable();
    for pair in tree_paths.windows(2) {
        if pair[1].starts_with(pair[0]) {
            return true;
        }
    }
    for (input, _) in files {
        let p = input.path.as_path();
        match tree_paths.binary_search(&p) {
            Ok(_) => return true,
            Err(idx) => {
                if (idx > 0 && p.starts_with(tree_paths[idx - 1]))
                    || (idx < tree_paths.len() && tree_paths[idx].starts_with(p))
                {
                    return true;
                }
            }
        }
    }
    false
}

fn materialize_one(
    cas: &Cas,
    input: &Input,
    digest: &Digest,
    cwd: &Path,
    fresh_inputs: bool,
) -> std::io::Result<()> {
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
    Ok(())
}

/// Fail if `rel` or any of its parents below `cwd` is already a symlink.
/// Only used for overlapping inputs; disjoint inputs cannot nest.
fn refuse_staged_symlink(cwd: &Path, rel: &Path) -> Result<(), ExecError> {
    let mut cur = cwd.to_path_buf();
    for part in rel.components() {
        cur.push(part);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(ExecError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "input `{}` would be staged through symlink `{}`",
                        rel.display(),
                        cur.strip_prefix(cwd).unwrap_or(&cur).display()
                    ),
                )))
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(ExecError::Io(e)),
        }
    }
    Ok(())
}

/// Place all inputs that are not mounted directly from the store.
fn materialize_inputs(
    guard: &WorkspaceGuard,
    action: &Action,
    prepared: &PreparedSandbox,
    fresh_inputs: bool,
    vendor_restored: bool,
    restored: Option<&crate::test_sources::Sources>,
) -> Result<(), ExecError> {
    let cwd = &prepared.cwd;
    let cas = guard.store().cas();
    let mut ordered = Vec::new();
    let mut files = Vec::new();
    let mut trees = Vec::new();
    for input in action.inputs().values() {
        if restored.is_some_and(|s| s.covers(&input.path))
            || mount_tree(action, input)
            || (input.writable && prepared.tree_mounts.contains_key(&input.path))
            || (vendor_restored && input.path.starts_with("vendor"))
        {
            continue;
        }
        let digest = *input_digest(input)?;
        ordered.push((input, digest));
        match input.kind {
            ArtifactKind::File | ArtifactKind::Executable => files.push((input, digest)),
            ArtifactKind::Tree => trees.push((input, digest)),
        }
    }
    if ordered.is_empty() {
        return Ok(());
    }
    if has_path_overlap(&files, &trees) {
        // Overlapping inputs are placed one at a time, so a tree placed
        // earlier may contain a symlink at (or above) a later input's path.
        // Placing through it would write outside the sandbox: refuse instead.
        for (input, digest) in &ordered {
            refuse_staged_symlink(cwd, &input.path)?;
            materialize_one(cas, input, digest, cwd, fresh_inputs)?;
        }
        return Ok(());
    }
    // Pre-create unique parent directories once before fanning out so workers
    // do not repeat redundant `create_dir_all` checks on shared directories.
    if files.len() >= 16 {
        let mut parents = HashSet::new();
        for (input, _) in &files {
            if let Some(parent) = input.path.parent().filter(|p| !p.as_os_str().is_empty()) {
                if parents.insert(parent) {
                    std::fs::create_dir_all(cwd.join(parent)).map_err(ExecError::Io)?;
                }
            }
        }
    }
    crate::warm::parallel_for_each(&files, 8, |(input, digest)| {
        materialize_one(cas, input, digest, cwd, fresh_inputs)
    })?;
    crate::warm::parallel_for_each(&trees, 1, |(input, digest)| {
        if clone_tree(guard, input, digest, cwd, fresh_inputs)? {
            return Ok(());
        }
        materialize_one(cas, input, digest, cwd, fresh_inputs)
    })?;
    Ok(())
}

/// Trees with at least this many manifest entries are staged on macOS by
/// cloning a sealed store template in one `fclonefileat(2)`. Smaller trees
/// stay on the per-file path, where the template build and validation walk
/// would cost more than they save.
pub(crate) const TREE_CLONE_MIN_ENTRIES: usize = 256;

/// `ANNEAL_TREE_CLONE=0` forces per-file staging (an operational control).
fn tree_clone_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        !matches!(
            std::env::var("ANNEAL_TREE_CLONE").as_deref(),
            Ok("0" | "off" | "false")
        )
    })
}

/// Stage a large tree from a validated private template when the platform
/// and volume allow it. Returns `false` (with nothing left at the
/// destination) when the caller must use the per-file path instead. The
/// clone has per-file staging's modes and mtimes: read-only files stay
/// `0444`/`0555`, directories are `0755`, and executables, writable inputs
/// and `fresh_inputs` get fresh mtimes.
fn clone_tree(
    guard: &WorkspaceGuard,
    input: &Input,
    digest: &Digest,
    cwd: &Path,
    fresh_inputs: bool,
) -> std::io::Result<bool> {
    if !cfg!(target_os = "macos") || input.kind != ArtifactKind::Tree || !tree_clone_enabled() {
        return Ok(false);
    }
    let dest = cwd.join(&input.path);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Only a fresh destination is cloned into. Anything already there is
    // left for the per-file path's own (merge or refusal) semantics.
    match dest.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        _ => return Ok(false),
    }
    match guard.clone_tree_template(
        digest,
        &dest,
        input.writable,
        fresh_inputs,
        TREE_CLONE_MIN_ENTRIES,
    ) {
        Ok(Ok(_)) => Ok(true),
        // A failed clone may have required best-effort cleanup. Never merge
        // verified inputs into a partial or untrusted clone.
        Ok(Err(_)) | Err(_) => match dest.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
            Ok(_) => Err(std::io::Error::other(format!(
                "incomplete tree clone at {}",
                dest.display()
            ))),
        },
    }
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
                    capture_fresh_file(cas, &path)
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

/// Avoid reading a large fresh artifact into a Vec and writing the same
/// bytes back to disk. Hash the private CoW clone (or stream a verified
/// copy) without consulting the warm identity cache. Keep the cheap
/// in-memory put for small files and existing symlink-output semantics.
fn capture_fresh_file(cas: &Cas, path: &Path) -> std::io::Result<Digest> {
    let meta = path.symlink_metadata()?;
    if meta.is_file() && meta.len() >= 1024 * 1024 {
        return cas.put_file_cow(path).map(|(digest, _)| digest);
    }
    cas.put(&std::fs::read(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn parallel_materialize_verifies_all_files_and_trees_and_catches_corruption() {
        let tmp = tempfile::tempdir().unwrap();
        let store = anneal_store::Store::open(tmp.path().join("store")).unwrap();
        let guard = store.lock().unwrap();
        let cas = store.cas();

        // Build two disjoint tree artifacts.
        let mut tree_digests = Vec::new();
        for t in 0..2 {
            let src = tmp.path().join(format!("tree_src_{t}"));
            fs::create_dir_all(src.join("sub")).unwrap();
            fs::write(src.join("sub/a.txt"), format!("tree-{t}-a")).unwrap();
            fs::write(src.join("sub/b.txt"), format!("tree-{t}-b")).unwrap();
            tree_digests.push(anneal_snapshot::tree::capture(cas, &src).unwrap());
        }

        // Build an action with 64 regular/writable/executable files + 2 disjoint trees.
        let mut builder = Action::builder("parallel_stage", ["./probe"]);
        let mut expected_digests = Vec::new();
        for i in 0..64 {
            let body = format!("payload-{i:03}\n");
            let d = cas.put(body.as_bytes()).unwrap();
            expected_digests.push((i, body, d));
            let rel = format!("src/g{:02}/f_{i:03}.txt", i / 8);
            if i % 16 == 0 {
                builder = builder.data_executable_input(format!("f{i}"), rel, InputSource::Blob(d));
            } else if i % 16 == 1 {
                builder = builder.writable_source_input(format!("f{i}"), rel, d);
            } else {
                builder = builder.source_input(format!("f{i}"), rel, d);
            }
        }
        builder = builder
            .data_tree_input("t0", "trees/t0", InputSource::Blob(tree_digests[0]))
            .data_tree_input("t1", "trees/t1", InputSource::Blob(tree_digests[1]));
        let action = builder.build();

        let root = tmp.path().join("sbx_ok");
        let prepared = prepare_at(&guard, &action, root, false, false, false).unwrap();
        for (i, body, _) in &expected_digests {
            let p = prepared.cwd.join(format!("src/g{:02}/f_{i:03}.txt", i / 8));
            assert_eq!(fs::read_to_string(&p).unwrap(), *body);
            let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            if i % 16 == 0 {
                assert_eq!(mode, 0o555);
            } else if i % 16 == 1 {
                assert_eq!(mode, 0o644);
            } else {
                assert_eq!(mode, 0o444);
            }
        }
        // Sealed Linux runs mount immutable trees at launch. Before launch
        // the backing directory is available through the prepared mount map.
        let tree_dir = |path: &str| {
            prepared
                .tree_mounts
                .get(Path::new(path))
                .cloned()
                .unwrap_or_else(|| prepared.cwd.join(path))
        };
        assert_eq!(
            fs::read_to_string(tree_dir("trees/t0").join("sub/a.txt")).unwrap(),
            "tree-0-a"
        );
        assert_eq!(
            fs::read_to_string(tree_dir("trees/t1").join("sub/b.txt")).unwrap(),
            "tree-1-b"
        );

        // Corrupt one CAS blob in place and verify parallel materialization fails closed.
        let corrupt_digest = expected_digests[37].2;
        let hex = corrupt_digest.to_hex();
        let blob_path = store
            .store_root()
            .join("objects")
            .join(&hex[..2])
            .join(&hex[2..]);
        fs::set_permissions(&blob_path, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(&blob_path, b"corrupted-bytes").unwrap();

        let bad_root = tmp.path().join("sbx_corrupt");
        let err = prepare_at(&guard, &action, bad_root.clone(), false, false, false);
        assert!(err.is_err(), "corrupted CAS blob must fail materialization");
        assert!(
            !bad_root.join("src/g04/f_037.txt").exists(),
            "corrupted bytes must never be published into sandbox"
        );
    }

    /// Large disjoint trees stage from a sealed template on macOS; a tree
    /// with an overlapping input keeps the ordered per-file path, so a later
    /// input can never be placed through a cloned link.
    #[cfg(target_os = "macos")]
    #[test]
    fn large_disjoint_trees_clone_and_overlapping_trees_stay_per_file() {
        let tmp = tempfile::tempdir().unwrap();
        let store = anneal_store::Store::open(tmp.path().join("store")).unwrap();
        let guard = store.lock().unwrap();
        let cas = store.cas();
        let src = tmp.path().join("big");
        for i in 0..TREE_CLONE_MIN_ENTRIES {
            let dir = src.join(format!("d{}", i % 7));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(format!("f{i}")), format!("{i}")).unwrap();
        }
        std::os::unix::fs::symlink("d0/f0", src.join("link")).unwrap();
        let tree = anneal_snapshot::tree::capture(cas, &src).unwrap();
        let template = guard.tree_template_path(&tree);
        let payload = cas.put(b"extra").unwrap();

        let overlapping = Action::builder("overlap", ["./probe"])
            .data_tree_input("t", "t", InputSource::Blob(tree))
            .source_input("x", "t/d0/extra", payload)
            .build();
        let prepared = prepare_at(
            &guard,
            &overlapping,
            tmp.path().join("a"),
            false,
            false,
            false,
        )
        .unwrap();
        assert!(!template.exists(), "overlapping inputs never clone");
        assert_eq!(fs::read(prepared.cwd.join("t/d0/extra")).unwrap(), b"extra");

        let disjoint = Action::builder("disjoint", ["./probe"])
            .data_tree_input("t", "deps/t", InputSource::Blob(tree))
            .source_input("x", "src/extra", payload)
            .build();
        let prepared =
            prepare_at(&guard, &disjoint, tmp.path().join("b"), false, false, false).unwrap();
        assert!(
            template.is_dir(),
            "large disjoint tree stages from a template"
        );
        let staged = prepared.cwd.join("deps/t");
        assert_eq!(
            fs::read_link(staged.join("link")).unwrap(),
            Path::new("d0/f0")
        );
        assert_eq!(fs::read(staged.join("d3/f3")).unwrap(), b"3");
        let mode = fs::metadata(staged.join("d3/f3"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o444);
        anneal_store::remove_dir_all_resilient(template.parent().unwrap()).unwrap();
        fs::remove_dir_all(&prepared.root).unwrap();
    }

    #[test]
    fn overlap_detector_catches_duplicates_and_nested_paths() {
        let d = Digest::of(b"x");
        let action_dup = Action::builder("dup", ["./probe"])
            .source_input("a", "same.txt", d)
            .build();
        // ActionBuilder already rejects duplicate paths. Exercise the
        // staging guard directly by passing the same input twice.
        let input = &action_dup.inputs()["a"];
        let files_dup = [(input, d), (input, d)];
        assert!(has_path_overlap(&files_dup, &[]));

        let action_nested = Action::builder("nested", ["./probe"])
            .data_tree_input("t0", "a", InputSource::Blob(d))
            .data_tree_input("t1", "a/b", InputSource::Blob(d))
            .build();
        let trees_nested: Vec<_> = action_nested.inputs().values().map(|i| (i, d)).collect();
        assert!(has_path_overlap(&[], &trees_nested));

        let action_file_in_tree = Action::builder("fit", ["./probe"])
            .data_tree_input("t0", "dir", InputSource::Blob(d))
            .source_input("f0", "dir/sub/file.txt", d)
            .build();
        let files: Vec<_> = action_file_in_tree
            .inputs()
            .values()
            .filter(|i| i.kind != ArtifactKind::Tree)
            .map(|i| (i, d))
            .collect();
        let trees: Vec<_> = action_file_in_tree
            .inputs()
            .values()
            .filter(|i| i.kind == ArtifactKind::Tree)
            .map(|i| (i, d))
            .collect();
        assert!(has_path_overlap(&files, &trees));

        let action_disjoint = Action::builder("ok", ["./probe"])
            .data_tree_input("t0", "dir", InputSource::Blob(d))
            .data_tree_input("t1", "dir2", InputSource::Blob(d))
            .source_input("f0", "dir_other/file.txt", d)
            .build();
        let files: Vec<_> = action_disjoint
            .inputs()
            .values()
            .filter(|i| i.kind != ArtifactKind::Tree)
            .map(|i| (i, d))
            .collect();
        let trees: Vec<_> = action_disjoint
            .inputs()
            .values()
            .filter(|i| i.kind == ArtifactKind::Tree)
            .map(|i| (i, d))
            .collect();
        assert!(!has_path_overlap(&files, &trees));
    }

    #[test]
    fn outcome_fidelity_staging_keeps_tree_links_and_refuses_write_through() {
        let tmp = tempfile::tempdir().unwrap();
        let store = anneal_store::Store::open(tmp.path().join("store")).unwrap();
        let guard = store.lock().unwrap();
        let cas = store.cas();
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();

        // An archive-like tree with relative links (file, chain, directory).
        let src = tmp.path().join("repo");
        fs::create_dir_all(src.join("fixtures/other-dir")).unwrap();
        fs::create_dir_all(src.join("fixtures/another-dir")).unwrap();
        fs::create_dir_all(src.join("docs")).unwrap();
        fs::write(src.join("fixtures/pm"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(src.join("fixtures/pm"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(src.join("docs/a.md"), "a").unwrap();
        std::os::unix::fs::symlink("./pm", src.join("fixtures/pmlink")).unwrap();
        std::os::unix::fs::symlink("../pm", src.join("fixtures/other-dir/pm")).unwrap();
        std::os::unix::fs::symlink("../other-dir/pm", src.join("fixtures/another-dir/pm")).unwrap();
        std::os::unix::fs::symlink("docs", src.join("manual")).unwrap();
        std::os::unix::fs::symlink(&outside, src.join("escape")).unwrap();
        let tree = anneal_snapshot::tree::capture(cas, &src).unwrap();

        let action = Action::builder("links", ["./probe"])
            .data_tree_input("repo", "repo", InputSource::Blob(tree))
            .build();
        let prepared =
            prepare_at(&guard, &action, tmp.path().join("sbx"), false, false, false).unwrap();
        let repo = prepared
            .tree_mounts
            .get(Path::new("repo"))
            .cloned()
            .unwrap_or_else(|| prepared.cwd.join("repo"));
        assert_eq!(
            fs::read_link(repo.join("fixtures/another-dir/pm")).unwrap(),
            Path::new("../other-dir/pm")
        );
        assert_eq!(
            fs::read_to_string(repo.join("fixtures/another-dir/pm")).unwrap(),
            "#!/bin/sh\n"
        );
        assert_eq!(fs::read_to_string(repo.join("manual/a.md")).unwrap(), "a");
        let mode = fs::metadata(repo.join("fixtures/pm"))
            .unwrap()
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0, "executable bit survives staging");

        // A file input overlapping the tree at a path below its `escape`
        // link must never be written through it.
        let payload = cas.put(b"pwned").unwrap();
        let overlap = Action::builder("overlap", ["./probe"])
            .data_tree_input("repo", "repo", InputSource::Blob(tree))
            .source_input("z", "repo/escape/planted", payload)
            .build();
        let err = prepare_at(
            &guard,
            &overlap,
            tmp.path().join("sbx2"),
            false,
            false,
            false,
        );
        if !cfg!(target_os = "linux") {
            // Linux sealed runs mount the tree read-only and never stage it here.
            let err = err
                .err()
                .expect("write-through must be refused")
                .to_string();
            assert!(err.contains("through symlink `repo/escape`"), "{err}");
        }
        assert!(!outside.join("planted").exists());
    }
}
