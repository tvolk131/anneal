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
    warm::copy_private(&slot.join("target"), &cwd.join("target"))?;
    // Never use a path supplied by a cache record to address the filesystem.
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
        let path = cwd.join(path);
        let desired = UNIX_EPOCH + Duration::from_nanos(nanos);
        // Setting even the same mtime invalidates the source inventory's ctime.
        if path.metadata()?.modified()? != desired {
            fs::File::open(path)?.set_modified(desired)?;
        }
    }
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
            let temp = tempfile::tempdir_in(dir)?;
            let private = temp.path().join("object");
            warm::copy_private(&entry.path(), &private)?;
            fs::rename(private, entry.path())?;
        }
    }
    Ok(())
}

/// rustc keeps the previous session alongside the new one. Record the
/// completed sessions before compiling so we never have to infer ordering
/// from rustc's private filename encoding, mtimes or the wall clock.
type Sessions = BTreeMap<PathBuf, BTreeMap<String, PathBuf>>;

fn sessions(root: &Path) -> io::Result<Sessions> {
    let mut units = BTreeMap::new();
    if !root.symlink_metadata()?.is_dir() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    for unit in fs::read_dir(root)? {
        let unit = unit?;
        if !unit.file_type()?.is_dir() {
            continue;
        }
        let mut completed = BTreeMap::new();
        for entry in fs::read_dir(unit.path())? {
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
            let lock = unit.path().join(format!("{prefix}.lock"));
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
        units.insert(PathBuf::from(unit.file_name()), completed);
    }
    Ok(units)
}

fn trim_sessions(root: &Path, before: &Sessions) -> io::Result<()> {
    for (unit, current) in sessions(root)? {
        let Some(old) = before.get(&unit) else {
            continue;
        };
        if current
            .keys()
            .filter(|name| !old.contains_key(*name))
            .count()
            != 1
        {
            continue;
        }
        for (name, lock) in &current {
            if !old.contains_key(name) || current.values().filter(|l| *l == lock).count() != 1 {
                continue;
            }
            let guard = fs::File::open(lock)?;
            if guard.try_lock().is_ok() {
                fs::remove_dir_all(root.join(&unit).join(name))?;
                fs::remove_file(lock)?;
            }
        }
    }
    Ok(())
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
    if linked && warm::copy_private(&cwd.join("target"), &slot.join("target")).is_ok() {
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
    } else if slot.join("target").exists() {
        fs::remove_dir_all(slot.join("target"))?;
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
) -> Result<(CommandOutput, &'static str), ExecError> {
    let slot = txn.warm_dir();
    let previous = guard.store().load_warm_manifest(&key(compile));
    let clean = match &previous {
        Ok(Recovered::Clean(old)) => old.entry(Path::new(INCREMENTAL)).and_then(|revision| {
            let expected = old.entry(Path::new("target"))?;
            let mut hash = stamp(compile, revision.digest, cwd);
            if let Some(inventory) = old.entry(Path::new("target/debug")) {
                let (actual, _) = WarmManifest::private_inventory(&slot).ok()?;
                if inventory.digest != actual {
                    return None;
                }
                hash.update(actual.as_bytes());
            } else {
                // Legacy checkpoints predate separate retention fingerprints.
                WarmManifest::hash_tree(&slot, &mut hash).ok()?;
            }
            let actual = hash.finalize();
            (actual == expected.digest).then_some((old, revision.digest))
        }),
        _ => None,
    };

    if let Some((old, _)) = clean
        .filter(|(_, revision)| *revision == action_digest(compile) && slot.join("target").is_dir())
    {
        if restore_linked(compile, old, &slot, cwd).is_ok() {
            return Ok((execute(test, None)?, "linked"));
        }
        if cwd.join("target").exists() {
            fs::remove_dir_all(cwd.join("target"))?;
        }
    }
    let cases = test.command().iter().any(|arg| arg == "--");
    // Custom runners, config includes and alternate target layouts are outside
    // the registry seed contract. Keep their existing compilation behavior.
    let audited = native_launch && dependency_inputs(compile).is_some();
    let sharing = (cases || audited || cfg!(target_os = "linux"))
        && guard.store().cas().supports_sharing(cwd);
    let mut dependencies = false;
    if audited && sharing && clean.is_some() && slot.join("target").is_dir() {
        dependencies = crate::test_dependencies::restore(&slot, cwd).is_ok();
        if !dependencies && cwd.join("target").try_exists()? {
            fs::remove_dir_all(cwd.join("target"))?;
        }
    }
    // A broken edit must not poison a previous successful compilation.
    // Clone into the fresh sandbox when cheap. Otherwise consume the old
    // checkpoint transactionally, without copying hundreds of MiB.
    let mut consumed = false;
    if clean.is_some() {
        let dest = cwd.join(INCREMENTAL);
        fs::create_dir_all(cwd.join("target/debug"))?;
        let source = slot.join("incremental");
        if warm::clone_private(&source, &dest).is_err() {
            if dest.symlink_metadata().is_ok() {
                fs::remove_dir_all(&dest)?;
            }
            if txn.begin().is_err() {
                return Ok((execute(test, None)?, "checkpoint skipped"));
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
    let output = execute(compile, artifacts.clone())?;
    let (files, test_view) = artifacts.map(|a| a.finish()).unwrap_or_default();
    let status = if dependencies {
        "dependencies"
    } else if clean.is_some() {
        "incremental"
    } else {
        "cold"
    };
    if output.exit_code != 0 {
        return Ok((output, status));
    }
    let linked = (cases || audited) && sharing;
    // Failure to checkpoint is a missed optimization. The original compiled
    // outputs are still in place and no test output is ever saved.
    let saved = (consumed || txn.begin().is_ok())
        && (!slot.try_exists().unwrap_or(true) || fs::remove_dir_all(&slot).is_ok())
        && save(txn, compile, cwd, linked, prior.as_ref()).is_ok();
    let result = execute(test, test_view)?;
    // Preserve the pre-test commit through cancellation. Only after the test
    // exits, attach unmodified private artifacts to the same retention budget.
    let saved = saved
        && (files.is_empty()
            || (txn.begin().is_ok()
                && files.retain(&slot).is_ok()
                && publish(txn, compile, cwd, BTreeMap::new()).is_ok()));
    Ok((result, if saved { status } else { "checkpoint skipped" }))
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
            assert_eq!(status, "cold");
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
            assert_eq!(status, expected);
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
