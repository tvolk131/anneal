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
    Digest::of(format!("anneal-test-compile-v1\0{}", compile.name()).as_bytes())
}

const INCREMENTAL: &str = "target/debug/incremental";

/// Bind the filesystem inventory and saved revision to the current compiler
/// inputs. Only Rust sources may change across an incremental compilation.
/// rustc owns invalidation within the query graph, never Cargo fingerprints.
fn stamp(slot: &Path, compile: &Action, revision: Digest) -> io::Result<Digest> {
    let mut hash = DigestHasher::new();
    hash.update(revision.as_bytes());
    hash.update(
        tool_input_digest(compile, |path| {
            path.extension().is_none_or(|ext| ext != "rs")
                || path.ends_with("build.rs")
                || path.starts_with("vendor")
        })
        .as_bytes(),
    );
    for arg in compile.command() {
        hash.update(arg.as_bytes());
        hash.update(&[0]);
    }
    warm::inventory(slot, &mut hash, 0)?;
    Ok(hash.finalize())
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
        fs::File::open(cwd.join(path))?.set_modified(UNIX_EPOCH + Duration::from_nanos(nanos))?;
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

fn save(txn: &WarmTxn<'_>, compile: &Action, cwd: &Path, linked: bool) -> io::Result<()> {
    let slot = txn.warm_dir();
    fs::create_dir(&slot)?;
    for dir in ["target", "target/debug", INCREMENTAL] {
        if !cwd.join(dir).symlink_metadata()?.is_dir() {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    let inc = slot.join("incremental");
    fs::rename(cwd.join(INCREMENTAL), &inc)?;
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
    let revision = action_digest(compile);
    entries.insert(PathBuf::from("target"), stamp(&slot, compile, revision)?);
    entries.insert(PathBuf::from(INCREMENTAL), revision);
    txn.commit(&WarmManifest::record(compile.name(), cwd, &entries)?)
}

pub(crate) fn run(
    guard: &WorkspaceGuard,
    txn: &WarmTxn<'_>,
    compile: &Action,
    test: &Action,
    cwd: &Path,
    mut execute: impl FnMut(&Action) -> Result<CommandOutput, ExecError>,
) -> Result<(CommandOutput, &'static str), ExecError> {
    let slot = txn.warm_dir();
    let previous = guard.store().load_warm_manifest(&key(compile));
    let clean = match &previous {
        Ok(Recovered::Clean(old)) => old.entry(Path::new(INCREMENTAL)).and_then(|revision| {
            let expected = old.entry(Path::new("target"))?;
            let actual = stamp(&slot, compile, revision.digest).ok()?;
            (actual == expected.digest).then_some((old, revision.digest))
        }),
        _ => None,
    };

    if let Some((old, _)) = clean
        .filter(|(_, revision)| *revision == action_digest(compile) && slot.join("target").is_dir())
    {
        if restore_linked(compile, old, &slot, cwd).is_ok() {
            return Ok((execute(test)?, "linked"));
        }
        if cwd.join("target").exists() {
            fs::remove_dir_all(cwd.join("target"))?;
        }
    }
    if txn.begin().is_err() {
        return Ok((execute(test)?, "checkpoint skipped"));
    }
    if clean.is_some() {
        fs::create_dir_all(cwd.join("target/debug"))?;
        fs::rename(slot.join("incremental"), cwd.join(INCREMENTAL))?;
    }
    if slot.symlink_metadata().is_ok() {
        fs::remove_dir_all(&slot)?;
    }
    let output = execute(compile)?;
    let status = if clean.is_some() {
        "incremental"
    } else {
        "cold"
    };
    if output.exit_code != 0 {
        return Ok((output, status));
    }
    let linked =
        test.command().iter().any(|arg| arg == "--") && guard.store().cas().supports_sharing(cwd);
    // Failure to checkpoint is a missed optimization. The original compiled
    // outputs are still in place and no test output is ever saved.
    let saved = save(txn, compile, cwd, linked).is_ok();
    Ok((
        execute(test)?,
        if saved { status } else { "checkpoint skipped" },
    ))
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
        Action::builder("test", ["cargo", "test", "--lib", "--", "--exact", case])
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
        save(&txn, &compile, &cwd, true).unwrap();
        fs::write(target.join("object"), "test wrote here").unwrap();
        assert_eq!(fs::read(&saved).unwrap(), b"data");
        let exercise = |test: Action, expected: &str, fail_compile: bool| {
            fs::remove_dir_all(&target).unwrap();
            let mut commands = Vec::new();
            let compile = test.without_run_arguments("--no-run");
            let (out, status) = run(&guard, &txn, &compile, &test, &cwd, |step| {
                let building = step.command().ends_with(&["--no-run".into()]);
                commands.push(building);
                if building {
                    assert_eq!(state.exists(), expected == "incremental");
                    assert!(!linked.exists());
                    fs::create_dir_all(state.parent().unwrap()).unwrap();
                    fs::write(&state, "data").unwrap();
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
        exercise(selection("fixed", "repin", "a"), "cold", false);
    }
}
