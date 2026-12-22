//! Private rustc state for opted-in Cargo test selectors. The sandbox path is
//! stable for embedded paths, but its contents are recreated on every run.
//! Only the compile-only process contributes to the checkpoint. Test code
//! runs after publication and never receives writable aliases to that state.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use anneal_action::{action_digest, tool_input_digest, Action, ArtifactKind, InputSource};
use anneal_core::{Digest, DigestHasher, ExecMode};
use anneal_store::{Recovered, WarmManifest, WarmTxn, WorkspaceGuard};

use crate::process::CommandOutput;
use crate::{warm, ExecError};

pub(crate) fn selected(action: &Action) -> bool {
    action.is_test()
        && action.states().is_empty()
        && action.config().axes().exec_mode == ExecMode::Incremental
        && action
            .env()
            .get("ANNEAL_INCREMENTAL_TEST")
            .map(String::as_str)
            == Some("1")
        && action.env().get("CARGO_INCREMENTAL").map(String::as_str) == Some("1")
        && action.env().contains_key("ANNEAL_CARGO_BUILD_EPOCH")
        && matches!(action.command(), [cargo, test, ..] if cargo == "cargo" && test == "test")
        && action.working_directory() == Path::new(".")
}

/// Bound storage to one checkpoint per selected binary, even when pins or
/// compilation settings change. A slot name never establishes validity.
pub(crate) fn key(compile: &Action) -> Digest {
    WarmManifest::test_checkpoint_key(compile.name())
}

const INCREMENTAL: &str = "target/debug/incremental";

/// Bind the filesystem inventory and saved revision to the current compiler
/// inputs. Only Rust sources may change across an incremental compilation.
/// Workspace Cargo fingerprints never cross edits. The optional registry
/// seed additionally binds the stable path and every declared hidden read.
fn stamp(compile: &Action, revision: Digest, cwd: &Path) -> DigestHasher {
    let mut hash = DigestHasher::new();
    hash.update(revision.as_bytes());
    let audited = dependency_inputs(compile);
    if audited.is_some() {
        hash.update(cwd.as_os_str().as_encoded_bytes());
        hash.update(&[0]);
    }
    hash.update(
        tool_input_digest(compile, |path| {
            path.extension().is_none_or(|ext| ext != "rs")
                || path.ends_with("build.rs")
                || path.starts_with("vendor")
                || audited.as_ref().is_some_and(|inputs| inputs.covers(path))
        })
        .as_bytes(),
    );
    for arg in compile.command() {
        hash.update(arg.as_bytes());
        hash.update(&[0]);
    }
    hash
}

fn dependency_inputs(compile: &Action) -> Option<crate::rustc_cache::MacroInputs> {
    compile.env().get("ANNEAL_TEST_DEPENDENCIES")?;
    compile.env().get("ANNEAL_VENDOR_MACRO_INPUTS")?;
    crate::rustc_cache::MacroInputs::from_action(compile)
}

fn restore_linked(compile: &Action, old: &WarmManifest, slot: &Path, cwd: &Path) -> io::Result<()> {
    // Only for an exact compile digest. Restore source timestamps on the
    // private staged inputs so Cargo can verify its existing fingerprints.
    // `slot` has already passed `WarmManifest::private_inventory`.
    let src = slot.join("target");
    let dst = cwd.join("target");
    if warm::clone_entry(&src, &dst).is_err() {
        if dst.symlink_metadata().is_ok() {
            fs::remove_dir_all(&dst)?;
        }
        warm::copy_private(&src, &dst)?;
    }
    // Never use a path supplied by a cache record to address the filesystem.
    let mut mtime_targets = Vec::new();
    for input in compile
        .inputs()
        .values()
        .filter(|i| i.kind != ArtifactKind::Tree)
    {
        let path = &input.path;
        let entry = old.entry(path).ok_or(io::ErrorKind::InvalidData)?;
        if !matches!(input.source, InputSource::Blob(d) if entry.digest == d) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let nanos = u64::try_from(entry.mtime_nanos).map_err(|_| io::ErrorKind::InvalidData)?;
        mtime_targets.push((cwd.join(path), UNIX_EPOCH + Duration::from_nanos(nanos)));
    }
    warm::parallel_for_each(&mtime_targets, 32, |(path, desired)| {
        // Setting even the same mtime invalidates the source inventory's ctime.
        if path.metadata()?.modified()? != *desired {
            fs::File::open(path)?.set_modified(*desired)?;
        }
        Ok(())
    })?;
    Ok(())
}

// Both rustc metadata and unpacked debug objects can have aliases in
// target/debug/deps. Detach just these files. Moving the rest is cheap even
// on filesystems without copy-on-write support.
fn detach_objects(dir: &Path, depth: usize) -> io::Result<()> {
    if depth > 128 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if meta.is_dir() {
            detach_objects(&entry.path(), depth + 1)?;
        } else if !meta.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        } else if meta.nlink() > 1 {
            warm::detach_file(&entry.path())?;
        }
    }
    Ok(())
}

/// rustc keeps the previous session alongside the new one. Record the
/// completed sessions before compiling so we never have to infer ordering
/// from rustc's private filename encoding, mtimes or the wall clock.
type Sessions = BTreeMap<PathBuf, BTreeMap<String, PathBuf>>;

fn unit_sessions(unit_dir: &Path) -> io::Result<BTreeMap<String, PathBuf>> {
    let mut completed = BTreeMap::new();
    for entry in fs::read_dir(unit_dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Some((prefix, hash)) = name.rsplit_once('-') else {
            continue;
        };
        let valid = |s: &str, len| {
            s.len() == len
                && s.bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        };
        let mut parts = prefix.split('-');
        if parts.next() != Some("s")
            || !parts.next().is_some_and(|s| valid(s, 10))
            || !parts.next().is_some_and(|s| valid(s, 7))
            || parts.next().is_some()
            || !valid(hash, 25)
        {
            continue;
        }
        let lock = unit_dir.join(format!("{prefix}.lock"));
        if lock
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() == 0 && m.nlink() == 1)
            && ["dep-graph.bin", "work-products.bin"].iter().all(|file| {
                entry
                    .path()
                    .join(file)
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file())
            })
        {
            completed.insert(name, lock);
        }
    }
    Ok(completed)
}

fn sessions(root: &Path) -> io::Result<Sessions> {
    if !root.symlink_metadata()?.is_dir() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut unit_dirs = Vec::new();
    for unit in fs::read_dir(root)? {
        let unit = unit?;
        if !unit.file_type()?.is_dir() {
            continue;
        }
        unit_dirs.push((PathBuf::from(unit.file_name()), unit.path()));
    }
    let scanned = warm::parallel_map(&unit_dirs, 2, |(name, path)| {
        Ok((name.clone(), unit_sessions(path)?))
    })?;
    Ok(scanned.into_iter().collect())
}

fn trim_unit_sessions(unit_dir: &Path, old: &BTreeMap<String, PathBuf>) -> io::Result<()> {
    let current = unit_sessions(unit_dir)?;
    if current
        .keys()
        .filter(|name| !old.contains_key(*name))
        .count()
        != 1
    {
        return Ok(());
    }
    for (name, lock) in &current {
        if !old.contains_key(name) || current.values().filter(|l| *l == lock).count() != 1 {
            continue;
        }
        let guard = fs::File::open(lock)?;
        if guard.try_lock().is_ok() {
            fs::remove_dir_all(unit_dir.join(name))?;
            fs::remove_file(lock)?;
        }
    }
    Ok(())
}

fn trim_sessions(root: &Path, before: &Sessions) -> io::Result<()> {
    for (unit, old) in before {
        let unit_dir = root.join(unit);
        if unit_dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            trim_unit_sessions(&unit_dir, old)?;
        }
    }
    Ok(())
}

fn collect_input_entries(compile: &Action) -> io::Result<BTreeMap<PathBuf, Digest>> {
    let mut entries = BTreeMap::new();
    for input in compile
        .inputs()
        .values()
        .filter(|i| i.kind != ArtifactKind::Tree)
    {
        let InputSource::Blob(digest) = input.source else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        entries.insert(input.path.clone(), digest);
    }
    Ok(entries)
}

/// Staged inputs whose stat facts moved since `staged` was recorded, or every
/// input when there is no record to compare against.
fn rewritten_inputs(compile: &Action, cwd: &Path, staged: Option<&WarmManifest>) -> Vec<PathBuf> {
    let Ok(inputs) = collect_input_entries(compile) else {
        return compile
            .inputs()
            .values()
            .map(|input| input.path.clone())
            .collect();
    };
    let current = staged.and_then(|_| WarmManifest::record(compile.name(), cwd, &inputs).ok());
    match (staged, current) {
        (Some(staged), Some(current)) => inputs
            .keys()
            .filter(|path| staged.entry(path) != current.entry(path))
            .cloned()
            .collect(),
        _ => inputs.into_keys().collect(),
    }
}

fn copy_target_to_slot(cwd: &Path, slot: &Path) -> io::Result<()> {
    let src = cwd.join("target");
    let dst = slot.join("target");
    if warm::clone_entry(&src, &dst).is_ok() {
        return Ok(());
    }
    if dst.symlink_metadata().is_ok() {
        fs::remove_dir_all(&dst)?;
    }
    warm::copy_private(&src, &dst)
}

fn save(
    txn: &WarmTxn<'_>,
    compile: &Action,
    cwd: &Path,
    linked: bool,
    prior: Option<&Sessions>,
) -> io::Result<()> {
    let slot = txn.warm_dir();
    fs::create_dir(&slot)?;
    for dir in ["target", "target/debug", INCREMENTAL] {
        if !cwd.join(dir).symlink_metadata()?.is_dir() {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    let inc = slot.join("incremental");
    fs::rename(cwd.join(INCREMENTAL), &inc)?;
    // Only prune the private copy after a successful compilation. Unknown
    // layouts retain all sessions. Prune before detaching hard links.
    if let Some(prior) = prior {
        let _ = trim_sessions(&inc, prior);
    }
    detach_objects(&inc, 0)?;
    let mut entries = BTreeMap::new();
    if linked && copy_target_to_slot(cwd, &slot).is_ok() {
        entries = collect_input_entries(compile)?;
    } else if slot.join("target").exists() {
        fs::remove_dir_all(slot.join("target"))?;
    }
    publish(txn, compile, cwd, entries)
}

fn save_in_place(
    txn: &WarmTxn<'_>,
    compile: &Action,
    cwd: &Path,
    linked: bool,
    prior: Option<&Sessions>,
    restored: Option<&crate::test_dependencies::RestoredTarget>,
) -> io::Result<()> {
    let slot = txn.warm_dir();
    for dir in ["target", "target/debug", INCREMENTAL] {
        if !cwd.join(dir).symlink_metadata()?.is_dir() {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    let cwd_inc = cwd.join(INCREMENTAL);
    let slot_inc = slot.join("incremental");
    if !slot_inc.symlink_metadata()?.is_dir() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    // Move only the unit directories that were restored or compiled in this
    // run into `slot/incremental`, leaving untouched crate caches in place.
    // Overlap `slot/incremental` updates with `slot/target` in-place sync since
    // both directory trees are completely disjoint.
    let unit_entries = fs::read_dir(&cwd_inc)?.collect::<io::Result<Vec<_>>>()?;
    let slot_target = slot.join("target");
    let can_sync_target_concurrently = linked && restored.is_some() && slot_target.is_dir();

    let (inc_res, concurrent_sync_ok) = std::thread::scope(|scope| {
        let slot_target_ref = slot_target.as_path();
        let target_handle = can_sync_target_concurrently.then(|| {
            let r = restored.unwrap();
            let cwd_target = cwd.join("target");
            scope.spawn(move || {
                crate::test_dependencies::sync_target(&cwd_target, slot_target_ref, r).is_ok()
            })
        });
        let inc_res = warm::parallel_for_each(&unit_entries, 2, |entry| {
            let meta = entry.path().symlink_metadata()?;
            let name = entry.file_name();
            let dst = slot_inc.join(&name);
            if meta.is_dir() {
                if dst.symlink_metadata().is_ok() {
                    fs::remove_dir_all(&dst)?;
                }
                fs::rename(entry.path(), &dst)?;
                if let Some(old) = prior.and_then(|p| p.get(&PathBuf::from(&name))) {
                    let _ = trim_unit_sessions(&dst, old);
                }
                detach_objects(&dst, 0)?;
            } else if meta.is_file() {
                if dst.symlink_metadata().is_ok() {
                    if dst.symlink_metadata()?.is_dir() {
                        fs::remove_dir_all(&dst)?;
                    } else {
                        fs::remove_file(&dst)?;
                    }
                }
                fs::rename(entry.path(), &dst)?;
                if dst.symlink_metadata()?.nlink() > 1 {
                    warm::detach_file(&dst)?;
                }
            } else {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(())
        });
        let synced = target_handle.is_some_and(|h| h.join().unwrap_or(false));
        (inc_res, synced)
    });
    inc_res?;
    fs::remove_dir(&cwd_inc)?;

    let mut entries = BTreeMap::new();
    if linked {
        let target_ok = if concurrent_sync_ok {
            true
        } else {
            if slot_target.symlink_metadata().is_ok() {
                fs::remove_dir_all(&slot_target)?;
            }
            copy_target_to_slot(cwd, &slot).is_ok()
        };
        if target_ok {
            entries = collect_input_entries(compile)?;
        } else if slot_target.exists() {
            fs::remove_dir_all(&slot_target)?;
        }
    } else if slot_target.exists() {
        fs::remove_dir_all(&slot_target)?;
    }
    publish(txn, compile, cwd, entries)
}

fn publish(
    txn: &WarmTxn<'_>,
    compile: &Action,
    cwd: &Path,
    mut entries: BTreeMap<PathBuf, Digest>,
) -> io::Result<()> {
    let slot = txn.warm_dir();
    let revision = action_digest(compile);
    let (inventory, _) = WarmManifest::private_inventory(&slot)?;
    let mut hash = stamp(compile, revision, cwd);
    hash.update(inventory.as_bytes());
    entries.insert(PathBuf::from("target"), hash.finalize());
    entries.insert(PathBuf::from("target/debug"), inventory);
    entries.insert(PathBuf::from(INCREMENTAL), revision);
    txn.commit(&WarmManifest::record(compile.name(), cwd, &entries)?)
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CheckpointStatus {
    pub state: &'static str,
    pub fallback: Option<&'static str>,
}

// Stable diagnostics never include private filesystem paths or OS messages.
fn validate_checkpoint<'a>(
    compile: &Action,
    old: &'a WarmManifest,
    slot: &Path,
    cwd: &Path,
) -> Result<(&'a WarmManifest, Digest), &'static str> {
    let entry = |key: &str| old.entry(Path::new(key)).ok_or("incomplete checkpoint");
    let revision = entry(INCREMENTAL)?.digest;
    let expected = entry("target")?.digest;
    let inventory = entry("target/debug")?.digest;
    let (actual, _) =
        WarmManifest::private_inventory(slot).map_err(|_| "cannot inspect checkpoint")?;
    if inventory != actual {
        return Err("checkpoint contents changed");
    }
    let mut hash = stamp(compile, revision, cwd);
    hash.update(actual.as_bytes());
    if hash.finalize() != expected {
        return Err("compile inputs or context changed");
    }
    Ok((old, revision))
}

pub(crate) fn run(
    guard: &WorkspaceGuard,
    txn: &WarmTxn<'_>,
    compile: &Action,
    test: &Action,
    cwd: &Path,
    native_launch: bool,
    mut execute: impl FnMut(
        &Action,
        Option<crate::test_artifacts::Artifacts>,
    ) -> Result<CommandOutput, ExecError>,
) -> Result<(CommandOutput, CheckpointStatus), ExecError> {
    let slot = txn.warm_dir();
    let previous = guard.store().load_warm_manifest(&key(compile));
    let checked = match &previous {
        Ok(Recovered::Clean(old)) => validate_checkpoint(compile, old, &slot, cwd),
        Ok(Recovered::Absent) => Err("no usable checkpoint"),
        Ok(Recovered::Degraded { .. }) => Err("incomplete checkpoint"),
        Err(_) => Err("cannot read checkpoint"),
    };
    let mut fallback = checked.err();
    let clean = checked.ok();

    if let Some((old, _)) = clean
        .filter(|(_, revision)| *revision == action_digest(compile) && slot.join("target").is_dir())
    {
        if restore_linked(compile, old, &slot, cwd).is_ok() {
            let out = execute(test, None)?;
            if test.outputs().is_empty() {
                let _ = warm::remove_dir_contents_parallel(&cwd.join("target"));
            }
            return Ok((
                out,
                CheckpointStatus {
                    state: "linked",
                    fallback: None,
                },
            ));
        }
        fallback = Some("linked restore failed");
        if cwd.join("target").exists() {
            let _ = warm::remove_dir_contents_parallel(&cwd.join("target"));
            fs::remove_dir_all(cwd.join("target"))?;
        }
    }
    let cases = test.command().iter().any(|arg| arg == "--");
    // Custom runners, config includes and alternate target layouts are outside
    // the registry seed contract. Keep their existing compilation behavior.
    let audited = native_launch
        && dependency_inputs(compile).is_some()
        && crate::test_dependencies::audited_package(compile).is_some();
    let sharing = (cases || audited || cfg!(target_os = "linux"))
        && guard.store().cas().supports_sharing(cwd);
    if clean.is_some() && compile.env().contains_key("ANNEAL_TEST_DEPENDENCIES") {
        if !audited {
            fallback.get_or_insert("unsupported dependency configuration");
        } else if !sharing {
            fallback.get_or_insert("filesystem cloning unavailable");
        }
    }
    let mut restored_target = None;
    if let Some((old, _)) = clean.filter(|_| audited && sharing) {
        // The manifest is committed after every compile it describes, so its
        // filesystem time bounds the checkpoint's own timestamps.
        let restored = fs::symlink_metadata(guard.store().warm_manifest_path(&key(compile)))
            .and_then(|meta| meta.modified())
            .and_then(|bound| crate::test_dependencies::restore(&slot, cwd, compile, old, bound));
        match restored {
            Ok(restored) => restored_target = Some(restored),
            Err(_) => {
                fallback = Some("dependency restore failed");
                if cwd.join("target").try_exists()? {
                    fs::remove_dir_all(cwd.join("target"))?;
                }
            }
        }
    }
    let dependencies = restored_target.is_some();
    // A broken edit must not poison a previous successful compilation.
    // Clone into the fresh sandbox when cheap. Otherwise consume the old
    // checkpoint transactionally, without copying hundreds of MiB.
    let mut consumed = false;
    if clean.is_some() {
        let dest = cwd.join(INCREMENTAL);
        fs::create_dir_all(cwd.join("target/debug"))?;
        let source = slot.join("incremental");
        let cloned = warm::clone_entry(&source, &dest).is_ok();
        if !cloned {
            if dest.symlink_metadata().is_ok() {
                fs::remove_dir_all(&dest)?;
            }
            if txn.begin().is_err() {
                return Ok((
                    execute(test, None)?,
                    CheckpointStatus {
                        state: "checkpoint skipped",
                        fallback: Some("cannot start checkpoint transaction"),
                    },
                ));
            }
            fs::rename(source, dest)?;
            consumed = true;
        }
    }
    let inc = cwd.join(INCREMENTAL);
    let prior = clean.and_then(|_| sessions(&inc).ok());
    let artifacts = if cfg!(target_os = "linux") && !sharing {
        let view = (compile
            .env()
            .get("ANNEAL_SHARED_TEST_ARTIFACTS")
            .is_some_and(|s| s == "1"))
        .then(|| crate::sandbox::test_artifact_view(&guard.store().sandboxes_root()))
        .flatten();
        crate::test_artifacts::Artifacts::new(cwd, &slot, consumed).map(|a| a.with_view(view))
    } else {
        None
    };
    let linked = (cases || audited) && sharing;
    // Cargo can judge a unit Fresh before an unrelated build script runs, and
    // a checkpoint records the staged inputs' stat facts as matching their
    // declared digests. Anything Cargo runs that rewrites a staged input (a
    // build script generating into `src/`) breaks both, so snapshot them now.
    let inputs = linked
        .then(|| collect_input_entries(compile).ok())
        .flatten();
    let snapshot = || {
        let inputs = inputs.as_ref()?;
        WarmManifest::record(compile.name(), cwd, inputs).ok()
    };
    let staged = snapshot();
    let intact = || staged.is_some() && snapshot() == staged;
    let mut output = execute(compile, artifacts.clone())?;
    let mut checked = None;
    if let Some(restored) = &restored_target {
        // A rewritten staged input can make even a failed compile stale, so
        // check after failures as well.
        let rewritten = rewritten_inputs(compile, cwd, staged.as_ref());
        let rerun = match crate::test_dependencies::verify_after_compile(cwd, restored, &rewritten)
        {
            Ok(rerun) => rerun,
            // Unknown freshness: rebuild everything from an empty target.
            Err(_) => {
                fallback.get_or_insert("dependency verification failed");
                fs::remove_dir_all(cwd.join("target"))?;
                true
            }
        };
        if rerun {
            let _ = fs::remove_file(cwd.join(".tmp/.anneal-test-launch"));
            output = execute(compile, artifacts.clone())?;
        } else {
            checked = Some(rewritten.is_empty());
        }
    }
    let (files, test_view) = artifacts.map(|a| a.finish()).unwrap_or_default();
    let status = if dependencies {
        "dependencies"
    } else if clean.is_some() {
        "incremental"
    } else {
        "cold"
    };
    if output.exit_code != 0 {
        if test.outputs().is_empty() {
            let _ = warm::remove_dir_contents_parallel(&cwd.join("target"));
        }
        return Ok((
            output,
            CheckpointStatus {
                state: status,
                fallback,
            },
        ));
    }
    // Inputs that no longer match their declared digests are never recorded,
    // so the next run rebuilds workspace code instead of trusting them.
    let linked = linked && {
        let valid = checked.unwrap_or_else(intact);
        if !valid {
            fallback.get_or_insert("staged inputs changed or could not be verified");
        }
        valid
    };
    // Failure to checkpoint is a missed optimization. The original compiled
    // outputs are still in place and no test output is ever saved.
    let can_save_in_place = clean.is_some() && !consumed && slot.join("incremental").is_dir();
    let saved = if can_save_in_place {
        txn.begin().is_ok()
            && save_in_place(
                txn,
                compile,
                cwd,
                linked,
                prior.as_ref(),
                restored_target.as_ref(),
            )
            .is_ok()
    } else {
        (consumed || txn.begin().is_ok())
            && (!slot.try_exists().unwrap_or(true) || fs::remove_dir_all(&slot).is_ok())
            && save(txn, compile, cwd, linked, prior.as_ref()).is_ok()
    };
    let result = execute(test, test_view)?;
    // Preserve the pre-test commit through cancellation. Only after the test
    // exits, attach unmodified private artifacts to the same retention budget.
    let saved = saved
        && (files.is_empty()
            || (txn.begin().is_ok()
                && files.retain(&slot).is_ok()
                && publish(txn, compile, cwd, BTreeMap::new()).is_ok()));
    if test.outputs().is_empty() {
        // Clear `cwd/target` contents in parallel before returning so sandbox
        // teardown does not unlink thousands of artifacts sequentially.
        let _ = warm::remove_dir_contents_parallel(&cwd.join("target"));
    }
    let status = if saved {
        CheckpointStatus {
            state: status,
            fallback,
        }
    } else {
        CheckpointStatus {
            state: "checkpoint skipped",
            fallback: Some("checkpoint publication failed"),
        }
    };
    Ok((result, status))
}

#[cfg(test)]
mod tests {
    use super::*;
    use anneal_action::Toolchain;
    use anneal_core::{AxisValues, Configuration, Platform};
    use anneal_store::{CacheTier, EnforcementGrade, Store};

    fn selection(source: &str, lock: &str, case: &str) -> Action {
        let rust =
            Toolchain::new("rust", "pinned", vec!["/bin".into()], vec!["/bin".into()]).unwrap();
        Action::builder(
            "cargo_workspace test //:ws[test:unit:app]",
            ["cargo", "test", "--lib", "--", "--exact", case],
        )
        .configured(
            Configuration::new(
                Platform::new("host", "host"),
                AxisValues {
                    exec_mode: ExecMode::Incremental,
                    ..Default::default()
                },
            ),
            [],
        )
        .toolchain(rust)
        .env("CARGO_INCREMENTAL", "1")
        .env("ANNEAL_INCREMENTAL_TEST", "1")
        .env("ANNEAL_CARGO_BUILD_EPOCH", "4")
        .source_input("lib", "lib.rs", Digest::of(source.as_bytes()))
        .source_input("pins", "Cargo.lock", Digest::of(lock.as_bytes()))
        .test_action()
        .build()
    }

    #[test]
    fn prune_only_superseded_unlocked_sessions_after_success() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let create = |unit: &str, n: u32| {
            let prefix = format!("s-{n:010}-0000000");
            let dir = root.join(unit).join(format!("{prefix}-{}", "a".repeat(25)));
            fs::create_dir_all(&dir).unwrap();
            for name in ["dep-graph.bin", "work-products.bin"] {
                fs::write(dir.join(name), b"ok").unwrap();
            }
            let lock = root.join(unit).join(format!("{prefix}.lock"));
            fs::write(&lock, []).unwrap();
            (dir, lock)
        };
        let (old, lock) = create("edited", 3);
        let (unchanged, _) = create("unchanged", 3);
        let (busy, busy_lock) = create("edited", 4);
        let guard = fs::File::open(busy_lock).unwrap();
        guard.try_lock().unwrap();
        let (ambiguous, _) = create("ambiguous", 1);
        let unknown = root.join("edited/s-unknown");
        fs::create_dir(&unknown).unwrap();
        std::os::unix::fs::symlink(
            &unchanged,
            root.join("edited/s-0000000005-0000000-aaaaaaaaaaaaaaaaaaaaaaaaa"),
        )
        .unwrap();
        let prior = sessions(root).unwrap();
        let (new, _) = create("edited", 1);
        create("ambiguous", 2);
        create("ambiguous", 3);
        trim_sessions(root, &prior).unwrap();
        assert!(!old.exists() && !lock.exists());
        for keep in [new, unchanged, busy, ambiguous, unknown] {
            assert!(keep.is_dir(), "{}", keep.display());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn retained_files_count_toward_the_checkout_checkpoint_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join("store")).unwrap();
        let cwd = tmp.path().canonicalize().unwrap().join("work");
        fs::create_dir_all(&cwd).unwrap();
        if store.cas().supports_sharing(&cwd) {
            return;
        }
        let test = selection("old", "pin", "a");
        let compile = test.without_run_arguments("--no-run");
        let slot = {
            let guard = store.lock().unwrap();
            let warm = guard.warm(&key(&compile));
            let txn = warm.lock();
            let file = cwd.join("target/debug/deps/libapp.rlib");
            let (_, status) = run(
                &guard,
                &txn,
                &compile,
                &test,
                &cwd,
                true,
                |step, artifacts| {
                    if step.command().ends_with(&["--no-run".into()]) {
                        fs::create_dir_all(cwd.join(INCREMENTAL))?;
                        fs::create_dir_all(file.parent().unwrap())?;
                        let bytes = vec![1; 64 * 1024];
                        fs::write(&file, &bytes)?;
                        artifacts.unwrap().remember(&file, Digest::of(&bytes));
                    } else {
                        assert!(file.is_file() && artifacts.is_none());
                    }
                    Ok(CommandOutput {
                        exit_code: 0,
                        stdout: vec![],
                        stderr: vec![],
                        failure_output: None,
                    })
                },
            )
            .unwrap();
            assert_eq!(status.state, "cold");
            assert!(!file.exists());
            txn.warm_dir()
        };
        let report = store
            .try_maintain(&anneal_store::MaintenancePolicy {
                test_max_bytes: Some(32 * 1024),
                ..Default::default()
            })
            .unwrap()
            .unwrap();
        assert!(report.warm_bytes_freed >= 64 * 1024);
        assert!(!slot.exists());
    }

    #[test]
    fn case_reuse_is_private_and_edits_restore_only_compiler_state() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join("store")).unwrap();
        let guard = store.lock().unwrap();
        let test = selection("old", "pin", "a");
        assert!(selected(&test));
        assert_eq!(
            crate::trust::compute_tier(&test, EnforcementGrade::Enforced),
            CacheTier::Local
        );
        let compile = test.without_run_arguments("--no-run");
        assert_eq!(compile.command(), ["cargo", "test", "--lib", "--no-run"]);
        let warm = guard.warm(&key(&compile));
        let txn = warm.lock();
        let cwd = tmp.path().join("work");
        let target = cwd.join("target");
        let linked = target.join("exe");
        let state = cwd.join(INCREMENTAL).join("query");
        let saved = txn.warm_dir().join("incremental/query");
        fs::create_dir_all(state.parent().unwrap()).unwrap();
        fs::write(cwd.join("lib.rs"), "old").unwrap();
        fs::write(cwd.join("Cargo.lock"), "pin").unwrap();
        fs::write(&state, "data").unwrap();
        fs::write(&linked, "original").unwrap();
        fs::hard_link(&state, target.join("object")).unwrap();
        save(&txn, &compile, &cwd, true, None).unwrap();
        fs::write(target.join("object"), "test wrote here").unwrap();
        assert_eq!(fs::read(&saved).unwrap(), b"data");
        let exercise = |test: Action, expected: &str, fail_compile: bool| {
            fs::remove_dir_all(&target).unwrap();
            let mut commands = Vec::new();
            let compile = test.without_run_arguments("--no-run");
            let (out, status) = run(&guard, &txn, &compile, &test, &cwd, true, |step, _| {
                let building = step.command().ends_with(&["--no-run".into()]);
                commands.push(building);
                if building {
                    assert_eq!(state.exists(), expected == "incremental");
                    assert!(!linked.exists());
                    fs::create_dir_all(state.parent().unwrap()).unwrap();
                    if state.exists() {
                        assert_eq!(fs::read(&state).unwrap(), b"data");
                    }
                    fs::write(&state, if fail_compile { "bad data" } else { "data" }).unwrap();
                    fs::write(&linked, "original").unwrap();
                } else {
                    assert!(!state.exists());
                    assert_eq!(fs::read(&linked).unwrap(), b"original");
                    fs::write(&linked, "test mutation").unwrap();
                }
                Ok(CommandOutput {
                    exit_code: if fail_compile { 101 } else { 0 },
                    stdout: vec![],
                    stderr: vec![],
                    failure_output: None,
                })
            })
            .unwrap();
            assert_eq!(status.state, expected);
            assert_eq!(out.exit_code != 0, fail_compile);
            let calls = match (expected, fail_compile) {
                ("linked", _) => vec![false],
                (_, true) => vec![true],
                _ => vec![true, false],
            };
            assert_eq!(commands, calls);
        };
        exercise(selection("old", "pin", "b"), "linked", false);
        exercise(selection("old", "pin", "c"), "linked", false);
        exercise(selection("new", "pin", "a"), "incremental", false);
        exercise(selection("new", "repin", "a"), "cold", false);
        fs::write(&saved, "drift").unwrap();
        exercise(selection("new", "repin", "b"), "cold", false);
        exercise(selection("broken", "repin", "a"), "incremental", true);
        let recovery = if cow_core::probe_cow_support(tmp.path(), tmp.path()).unwrap()
            == cow_core::CloneKind::Cloned
        {
            assert_eq!(fs::read(&saved).unwrap(), b"data");
            "incremental"
        } else {
            "cold"
        };
        exercise(selection("fixed", "repin", "a"), recovery, false);
    }
}
