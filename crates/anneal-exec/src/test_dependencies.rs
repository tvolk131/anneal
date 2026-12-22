//! Optional dependency reuse for selected incremental Cargo tests
//! (`reuse_test_dependencies`).
//!
//! The private Cargo `target/` is cloned whole into each fresh sandbox, and
//! Cargo's own documented freshness rules decide what to rebuild. Anneal only
//! sets the timestamps Cargo compares, and never reads or edits Cargo's
//! private target layout:
//!
//! - A staged input whose bytes match the checkpoint gets its recorded mtime
//!   back. A changed or new input gets an mtime from the filesystem clock that
//!   is newer than the checkpoint. Cargo then rebuilds every unit whose rustc
//!   dep-info names a changed file, and their dependents, even for backdated
//!   edits and A -> B -> A reverts.
//! - An added path can make an existing `mod` declaration ambiguous without
//!   changing any file a unit read, so any addition marks every workspace
//!   input changed.
//! - Workspace build scripts may read files their rerun directives omit, so
//!   every staged path package's build-script source is marked changed too.
//!   Cargo recompiles the script (normally a compiler cache hit), reruns it,
//!   and rebuilds the package and its dependents after it ran. Nothing Cargo
//!   judged before a script ran can consume that script's output.
//! - Procedural macro consumers carry the wrapper's env-dep on the full input
//!   digest, which Cargo compares itself on every edit.
//!
//! A script that rewrites a staged input (generating into `src/`) can still
//! race units that do not depend on it, so such a compile is run again. The
//! checkpoint is saved by a generic tree sync that knows nothing about Cargo's
//! layout. A file is reused only if Cargo left it untouched.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anneal_action::{Action, ArtifactKind, InputSource};
use anneal_store::WarmManifest;

use crate::sandbox_files::Directory;
use crate::warm;

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

/// A reading of the filesystem's own clock, which Cargo's timestamps also use.
/// The system clock can run ahead of coarse file timestamps.
#[derive(Clone, Copy)]
struct Clock {
    mtime: SystemTime,
    ctime: (i64, i64),
}

fn clock(dir: &Path) -> io::Result<Clock> {
    let meta = tempfile::tempfile_in(dir)?.metadata()?;
    Ok(Clock {
        mtime: meta.modified()?,
        ctime: (meta.ctime(), meta.ctime_nsec()),
    })
}

pub(super) struct RestoredTarget {
    /// ctime of the first instant after restoration. Older target files are
    /// still the checkpoint's own clones.
    epoch: (i64, i64),
}

/// The one package a dependency-reusing compile selects. Flags that move the
/// workspace root, target directory, profile or target triple would put
/// Cargo's state somewhere the checkpoint does not save.
pub(super) fn audited_package(compile: &Action) -> Option<&str> {
    let args = compile.command();
    let moved = |arg: &str| {
        [
            "--manifest-path",
            "--target",
            "--target-dir",
            "--artifact-dir",
            "--profile",
            "--release",
            "--config",
        ]
        .iter()
        .any(|flag| arg == *flag || arg.strip_prefix(flag).is_some_and(|v| v.starts_with('=')))
            || arg.starts_with("-Z")
            || arg == "-r"
    };
    if args.iter().any(|arg| moved(arg)) {
        return None;
    }
    let mut found = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--package" || args[i] == "-p" {
            let pkg = args.get(i + 1)?.as_str();
            if found.replace(pkg).is_some() {
                return None;
            }
            i += 2;
            continue;
        }
        if let Some(pkg) = args[i].strip_prefix("--package=") {
            if found.replace(pkg).is_some() {
                return None;
            }
        }
        i += 1;
    }
    found
}

/// Build-script sources of staged path packages, read from their manifests,
/// relative to the workspace. Vendored registry packages are excluded: their
/// scripts never rerun here and their hidden reads are declared instead.
fn build_scripts(cwd: &Path, compile: &Action) -> io::Result<BTreeSet<PathBuf>> {
    let inputs: BTreeSet<&Path> = compile
        .inputs()
        .values()
        .map(|input| input.path.as_path())
        .collect();
    // Checksum freshness ignores the mtimes that force scripts to rerun.
    if compile
        .env()
        .keys()
        .any(|key| key.starts_with("CARGO_UNSTABLE_"))
    {
        return Err(invalid());
    }
    let mut scripts = BTreeSet::new();
    for path in &inputs {
        if path.parent().is_some_and(|dir| dir.ends_with(".cargo"))
            && fs::read(cwd.join(path))?
                .windows(b"checksum-freshness".len())
                .any(|w| w == b"checksum-freshness")
        {
            return Err(invalid());
        }
        if path.file_name().is_none_or(|name| name != "Cargo.toml") || path.starts_with("vendor") {
            continue;
        }
        let manifest: toml::Table = fs::read_to_string(cwd.join(path))?
            .parse()
            .map_err(|_| invalid())?;
        let Some(package) = manifest.get("package").or_else(|| manifest.get("project")) else {
            continue;
        };
        let package = package.as_table().ok_or_else(invalid)?;
        let dir = path.parent().unwrap_or(Path::new(""));
        let mut declared = Vec::new();
        match package.get("build") {
            None | Some(toml::Value::Boolean(true)) => {
                let default = dir.join("build.rs");
                if inputs.contains(default.as_path()) || cwd.join(&default).exists() {
                    scripts.insert(default);
                }
            }
            Some(toml::Value::Boolean(false)) => {}
            Some(toml::Value::String(script)) => declared.push(script.as_str()),
            Some(toml::Value::Array(list)) => {
                for script in list {
                    declared.push(script.as_str().ok_or_else(invalid)?);
                }
            }
            Some(_) => return Err(invalid()),
        }
        for script in declared {
            let script = Path::new(script);
            // A script outside the staged tree cannot be marked changed.
            if script.is_absolute()
                || script
                    .components()
                    .any(|c| !matches!(c, std::path::Component::Normal(_)))
            {
                return Err(invalid());
            }
            scripts.insert(dir.join(script));
        }
    }
    Ok(scripts)
}

/// Give unchanged staged inputs their checkpoint mtimes, and changed or new
/// inputs, plus every path in `forced`, an mtime after the checkpoint
/// (`bound`).
fn normalize_sources(
    cwd: &Path,
    compile: &Action,
    old: &WarmManifest,
    forced: &BTreeSet<PathBuf>,
    bound: SystemTime,
    fresh: SystemTime,
) -> io::Result<()> {
    if fresh <= bound {
        return Err(invalid());
    }
    let mut current = BTreeMap::new();
    for input in compile
        .inputs()
        .values()
        .filter(|i| i.kind != ArtifactKind::Tree)
    {
        let InputSource::Blob(digest) = input.source else {
            return Err(invalid());
        };
        current.insert(input.path.as_path(), digest);
    }
    // A build script Cargo knows about but Anneal did not stage would keep
    // its old time.
    if forced
        .iter()
        .any(|path| !current.contains_key(path.as_path()))
    {
        return Err(invalid());
    }
    let added = current.keys().any(|path| old.entry(path).is_none());
    let plan = current
        .into_iter()
        .map(|(path, digest)| {
            let recorded = old
                .entry(path)
                .filter(|entry| {
                    entry.digest == digest
                        && entry.mtime_nanos > 0
                        && !forced.contains(path)
                        && (!added || path.starts_with("vendor"))
                })
                .map(|entry| {
                    u64::try_from(entry.mtime_nanos)
                        .map(|nanos| UNIX_EPOCH + Duration::from_nanos(nanos))
                        .map_err(|_| invalid())
                })
                .transpose()?;
            Ok((cwd.join(path), recorded))
        })
        .collect::<io::Result<Vec<_>>>()?;
    warm::parallel_for_each(&plan, 32, |(path, recorded)| {
        let mtime = fs::symlink_metadata(path)?.modified()?;
        let desired = match recorded {
            Some(time) => *time,
            None if mtime > bound => return Ok(()),
            None => fresh,
        };
        // Setting even the same mtime changes ctime, which private source
        // directories check before they are kept.
        if mtime != desired {
            fs::File::open(path)?.set_modified(desired)?;
        }
        Ok(())
    })
}

/// Clone the checkpoint's whole target and prepare it for Cargo. `bound` is a
/// filesystem time no earlier than anything the checkpoint recorded.
pub(super) fn restore(
    slot: &Path,
    cwd: &Path,
    compile: &Action,
    old: &WarmManifest,
    bound: SystemTime,
) -> io::Result<RestoredTarget> {
    audited_package(compile).ok_or_else(invalid)?;
    let scripts = build_scripts(cwd, compile)?;
    // `slot` has already passed `WarmManifest::private_inventory`.
    let target = cwd.join("target");
    warm::clone_entry(&slot.join("target"), &target)?;
    let now = clock(&target)?;
    normalize_sources(cwd, compile, old, &scripts, bound, now.mtime)?;
    Ok(RestoredTarget { epoch: now.ctime })
}

/// A build script may have replaced any component during compilation.
/// Open beneath the sandbox and reject aliases before setting the time.
fn restore_time(cwd: &Path, rel: &Path, time: SystemTime) -> io::Result<()> {
    let dir = Directory::beneath(cwd, rel.parent().ok_or_else(invalid)?, false)?;
    let file = dir.read(rel.file_name().ok_or_else(invalid)?)?;
    let meta = file.metadata()?;
    if meta.nlink() != 1 {
        return Err(invalid());
    }
    if meta.modified()? != time {
        file.set_modified(time)?;
    }
    Ok(())
}

/// Decide after Cargo exits whether its view may have been stale. Every
/// consumer of a workspace build script was compiled after the script ran,
/// but a script that rewrote a staged input (`rewritten`) may have raced a
/// unit that does not depend on it. Give those inputs a fresh mtime, so Cargo
/// sees them even if the script preserved the old one, and return `true` so
/// the caller runs Cargo again.
pub(super) fn verify_after_compile(
    cwd: &Path,
    _restored: &RestoredTarget,
    rewritten: &[PathBuf],
) -> io::Result<bool> {
    if rewritten.is_empty() {
        return Ok(false);
    }
    let fresh = clock(cwd)?.mtime;
    for rel in rewritten {
        restore_time(cwd, rel, fresh)?;
    }
    Ok(true)
}

fn remove_path(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

enum Op {
    Remove(PathBuf),
    Clone(PathBuf, PathBuf),
}

fn entries(dir: &Path) -> io::Result<BTreeMap<OsString, fs::Metadata>> {
    let mut map = BTreeMap::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        map.insert(entry.file_name(), entry.path().symlink_metadata()?);
    }
    Ok(map)
}

fn plan_sync(
    src: &Path,
    dst: &Path,
    epoch: (i64, i64),
    skip: &Path,
    depth: usize,
) -> io::Result<Vec<Op>> {
    if depth > 128 {
        return Err(invalid());
    }
    let (from, to) = (entries(src)?, entries(dst)?);
    let mut ops = Vec::new();
    for name in to.keys() {
        if !from.contains_key(name) {
            ops.push(Op::Remove(dst.join(name)));
        }
    }
    let mut both = Vec::new();
    for (name, meta) in &from {
        let (s, d) = (src.join(name), dst.join(name));
        if s == skip {
            continue;
        }
        let existing = to.get(name);
        if meta.is_dir() {
            if existing.is_some_and(|m| m.is_dir()) {
                both.push((s, d));
                continue;
            }
        } else if !meta.is_file() {
            return Err(invalid());
        } else if existing.is_some_and(|m| {
            m.is_file()
                && m.len() == meta.len()
                && m.modified().ok() == meta.modified().ok()
                && (meta.ctime(), meta.ctime_nsec()) < epoch
        }) {
            continue;
        }
        if existing.is_some() {
            ops.push(Op::Remove(d.clone()));
        }
        ops.push(Op::Clone(s, d));
    }
    for nested in warm::parallel_map(&both, 8, |(s, d)| plan_sync(s, d, epoch, skip, depth + 1))? {
        ops.extend(nested);
    }
    Ok(ops)
}

/// Make `slot_target` an exact private copy of `cwd_target`, except rustc's
/// incremental directory, which is saved separately. Only files Cargo touched
/// after restoration, or that differ in size or mtime, are cloned again.
/// The caller holds the exclusive warm transaction and validates the slot with
/// `WarmManifest::private_inventory` before committing.
pub(super) fn sync_target(
    cwd_target: &Path,
    slot_target: &Path,
    restored: &RestoredTarget,
) -> io::Result<()> {
    sync_target_with(cwd_target, slot_target, restored, warm::clone_entry)
}

fn sync_target_with(
    cwd_target: &Path,
    slot_target: &Path,
    restored: &RestoredTarget,
    clone: fn(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    if !slot_target.symlink_metadata()?.is_dir() {
        return Err(invalid());
    }
    let skip = cwd_target.join("debug/incremental");
    let ops = plan_sync(cwd_target, slot_target, restored.epoch, &skip, 0)?;
    let (removals, clones): (Vec<_>, Vec<_>) =
        ops.into_iter().partition(|op| matches!(op, Op::Remove(_)));
    warm::parallel_for_each(&removals, 8, |op| match op {
        Op::Remove(path) => remove_path(path),
        Op::Clone(..) => Ok(()),
    })?;
    warm::parallel_for_each(&clones, 4, |op| match op {
        Op::Clone(src, dst) => clone(src, dst),
        Op::Remove(_) => Ok(()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use anneal_core::Digest;

    fn put(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    /// A Cargo target in a layout Anneal does not know: nothing here may be
    /// parsed, and every file must survive restoration and saving.
    fn fixture(root: &Path) -> PathBuf {
        let target = root.join("target");
        for (rel, body) in [
            (
                "debug/.fingerprint/a-00000000000000a2/run-build-script",
                "fp",
            ),
            ("debug/.fingerprint/future-layout", "unknown"),
            ("debug/build/a/00000000000000a2/out/gen.rs", "1"),
            ("debug/build/a-00000000000000a3/build-script-build", "exe"),
            ("debug/deps/liba-00000000000000a1.rlib", "rlib"),
            ("debug/.fingerprint/b-00000000000000b1/lib-b", "fp"),
        ] {
            put(&target.join(rel), body);
        }
        target
    }

    #[test]
    fn moved_layouts_never_qualify() {
        let action = |extra: &[&str]| {
            let command = ["./cargo", "test", "--package", "app", "--lib", "--no-run"]
                .into_iter()
                .chain(extra.iter().copied());
            Action::builder("probe", command).build()
        };
        assert_eq!(audited_package(&action(&[])), Some("app"));
        for moved in [
            &["--manifest-path", "other/Cargo.toml"][..],
            &["--manifest-path=other/Cargo.toml"],
            &["--target", "x86_64-unknown-linux-gnu"],
            &["--target-dir=elsewhere"],
            &["--config", "build.build-dir='b'"],
            &["--release"],
            &["-r"],
            &["-Zbuild-dir-new-layout"],
            &["-p", "second"],
        ] {
            assert_eq!(audited_package(&action(moved)), None, "{moved:?}");
        }
    }

    fn staged(cwd: &Path, files: &[(&str, &str)]) -> Action {
        let mut builder = Action::builder("probe", ["./probe"]);
        for (path, body) in files {
            put(&cwd.join(path), body);
            builder = builder.source_input(*path, *path, Digest::of(body.as_bytes()));
        }
        builder.build()
    }

    fn paths(list: &[&str]) -> BTreeSet<PathBuf> {
        list.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn build_scripts_come_from_path_package_manifests() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        let action = staged(
            cwd,
            &[
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = ['a', 'b', 'c', 'd', 'e', 'f']\n",
                ),
                ("a/Cargo.toml", "[package]\nname = 'a'\n"),
                ("a/build.rs", "fn main() {}"),
                ("b/Cargo.toml", "[package]\nname = 'b'\nbuild = false\n"),
                ("b/build.rs", "fn main() {}"),
                (
                    "c/Cargo.toml",
                    "[package]\nname = 'c'\nbuild = 'gen/main.rs'\n",
                ),
                ("c/gen/main.rs", "fn main() {}"),
                ("d/Cargo.toml", "[package]\nname = 'd'\n"),
                ("e/Cargo.toml", "[project]\nname = 'e'\n"),
                ("e/build.rs", "fn main() {}"),
                (
                    "f/Cargo.toml",
                    "[package]\nname = 'f'\nbuild = ['x.rs', 'y.rs']\n",
                ),
                ("vendor/r/Cargo.toml", "[package]\nname = 'r'\n"),
                ("vendor/r/build.rs", "fn main() {}"),
            ],
        );
        assert_eq!(
            build_scripts(cwd, &action).unwrap(),
            paths(&[
                "a/build.rs",
                "c/gen/main.rs",
                "e/build.rs",
                "f/x.rs",
                "f/y.rs"
            ])
        );
        let action = staged(
            cwd,
            &[(
                ".cargo/config.toml",
                "[unstable]\nchecksum-freshness = true\n",
            )],
        );
        assert!(build_scripts(cwd, &action).is_err());
        for manifest in [
            "[package",
            "[package]\nbuild = '../escape.rs'\n",
            "[package]\nbuild = '/abs.rs'\n",
            "[package]\nbuild = 1\n",
        ] {
            let action = staged(cwd, &[("d/Cargo.toml", manifest)]);
            assert!(build_scripts(cwd, &action).is_err(), "{manifest}");
        }
    }

    fn record(cwd: &Path, action: &Action) -> WarmManifest {
        let digests = action
            .inputs()
            .values()
            .map(|i| match i.source {
                InputSource::Blob(d) => (i.path.clone(), d),
                _ => unreachable!(),
            })
            .collect();
        WarmManifest::record(action.name(), cwd, &digests).unwrap()
    }

    fn mtime(path: &Path) -> SystemTime {
        path.metadata().unwrap().modified().unwrap()
    }

    fn recorded(old: &WarmManifest, path: &str) -> SystemTime {
        let nanos = old.entry(Path::new(path)).unwrap().mtime_nanos;
        UNIX_EPOCH + Duration::from_nanos(u64::try_from(nanos).unwrap())
    }

    #[test]
    fn mtimes_follow_content_for_backdated_edits_reverts_and_additions() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        let none = BTreeSet::new();
        let old_time = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let a = cwd.join("crates/a/src/lib.rs");
        let b = cwd.join("crates/b/src/lib.rs");
        let base = [("crates/a/src/lib.rs", "a1"), ("crates/b/src/lib.rs", "b1")];
        let old = record(cwd, &staged(cwd, &base));
        std::thread::sleep(Duration::from_millis(20));
        let bound = clock(cwd).unwrap().mtime;
        std::thread::sleep(Duration::from_millis(20));

        // A backdated same-length edit becomes newer than the checkpoint, and
        // an mtime-only rewrite of unchanged bytes gets its old time back.
        let edit = [("crates/a/src/lib.rs", "a2"), ("crates/b/src/lib.rs", "b1")];
        let action = staged(cwd, &edit);
        fs::File::open(&a).unwrap().set_modified(old_time).unwrap();
        let fresh = clock(cwd).unwrap().mtime;
        normalize_sources(cwd, &action, &old, &none, bound, fresh).unwrap();
        assert_eq!(mtime(&a), fresh);
        assert_eq!(mtime(&b), recorded(&old, "crates/b/src/lib.rs"));

        // Reverting to the checkpoint's bytes restores its timestamps, unless
        // the path is forced (a workspace build script).
        let action = staged(cwd, &base);
        fs::File::open(&a).unwrap().set_modified(old_time).unwrap();
        normalize_sources(cwd, &action, &old, &none, bound, fresh).unwrap();
        assert_eq!(mtime(&a), recorded(&old, "crates/a/src/lib.rs"));
        let forced = paths(&["crates/a/src/lib.rs"]);
        normalize_sources(cwd, &action, &old, &forced, bound, fresh).unwrap();
        assert_eq!(mtime(&a), fresh);
        assert_eq!(mtime(&b), recorded(&old, "crates/b/src/lib.rs"));
        // A forced path Anneal did not stage would keep its old time.
        let missing = paths(&["crates/c/build.rs"]);
        assert!(normalize_sources(cwd, &action, &old, &missing, bound, fresh).is_err());

        // A changed file already newer than the checkpoint is left alone.
        let action = staged(cwd, &edit);
        let later = mtime(&a);
        assert!(later > bound);
        normalize_sources(cwd, &action, &old, &none, bound, fresh).unwrap();
        assert_eq!(mtime(&a), later);

        // Any added path marks every workspace input changed.
        let mut added = base.to_vec();
        added.push(("crates/a/src/lib/mod.rs", "ambiguous"));
        added.push(("vendor/reg/src/lib.rs", "reg"));
        let action = staged(cwd, &added);
        let reg = cwd.join("vendor/reg/src/lib.rs");
        fs::File::open(&reg)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        fs::File::open(&b).unwrap().set_modified(old_time).unwrap();
        normalize_sources(cwd, &action, &old, &none, bound, fresh).unwrap();
        assert_eq!(mtime(&b), fresh);
        assert_eq!(mtime(&reg), fresh, "new vendor files are changed files");

        // A filesystem clock behind the checkpoint cannot order an edit.
        assert!(normalize_sources(cwd, &action, &old, &none, fresh, bound).is_err());
    }

    #[test]
    fn restore_clones_any_layout_verbatim_and_marks_build_scripts_changed() {
        let tmp = tempfile::tempdir().unwrap();
        let slot = tmp.path().join("slot");
        let cwd = tmp.path().join("work");
        let target = fixture(&slot);
        let files = [
            ("Cargo.toml", "[workspace]\nmembers = ['a']\n"),
            ("a/Cargo.toml", "[package]\nname = 'a'\n"),
            ("a/build.rs", "fn main() {}"),
            ("a/src/lib.rs", "pub fn a() {}"),
        ];
        let old = record(&cwd, &staged(&cwd, &files));
        std::thread::sleep(Duration::from_millis(20));
        let bound = clock(&cwd).unwrap().mtime;
        let selected = Action::builder("probe", ["./cargo", "test", "-p", "a", "--no-run"]);
        let compile = files
            .iter()
            .fold(selected, |b, (path, body)| {
                b.source_input(*path, *path, Digest::of(body.as_bytes()))
            })
            .build();
        let restored = restore(&slot, &cwd, &compile, &old, bound);
        if cow_core::probe_cow_support(tmp.path(), tmp.path()).unwrap()
            != cow_core::CloneKind::Cloned
        {
            // The caller must fall back to incremental state on this volume.
            assert!(restored.is_err());
            assert_eq!(mtime(&cwd.join("a/build.rs")), recorded(&old, "a/build.rs"));
            return;
        }
        let restored = restored.unwrap();
        assert!(mtime(&cwd.join("a/build.rs")) > bound);
        assert_eq!(
            mtime(&cwd.join("a/src/lib.rs")),
            recorded(&old, "a/src/lib.rs")
        );
        fs::remove_file(cwd.join("a/build.rs")).unwrap();
        let mut ours = tree(&cwd.join("target"));
        let mut theirs = tree(&target);
        ours.retain(|path, _| !path.starts_with("a"));
        theirs.retain(|path, _| !path.starts_with("a"));
        assert_eq!(ours, theirs);
        assert!(restored.epoch > (0, 0));

        // Not a single selected package: never restored.
        let tmp = tempfile::tempdir().unwrap();
        let unselected = Action::builder("probe", ["./cargo", "test", "--no-run"]).build();
        assert!(restore(&slot, tmp.path(), &unselected, &old, bound).is_err());
        assert!(!tmp.path().join("target").exists());
    }

    #[test]
    fn verification_reruns_cargo_only_for_rewritten_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        let restored = RestoredTarget { epoch: (0, 0) };
        assert!(!verify_after_compile(cwd, &restored, &[]).unwrap());
        let old_time = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let src = cwd.join("crates/core/src/generated.rs");
        put(&src, "new");
        fs::File::open(&src)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        let rewritten = [PathBuf::from("crates/core/src/generated.rs")];
        assert!(verify_after_compile(cwd, &restored, &rewritten).unwrap());
        assert!(mtime(&src) > old_time);
    }

    #[test]
    fn freshness_updates_refuse_links_left_by_build_scripts() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let restored = RestoredTarget { epoch: (0, 0) };
        let outside = tmp.path().join("other/generated.rs");
        put(&outside, "unchanged");
        let old = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        fs::File::open(&outside).unwrap().set_modified(old).unwrap();
        std::os::unix::fs::symlink(outside.parent().unwrap(), cwd.join("src")).unwrap();
        let changed = [PathBuf::from("src/generated.rs")];
        assert!(verify_after_compile(&cwd, &restored, &changed).is_err());
        assert_eq!(mtime(&outside), old);

        put(&cwd.join("lib/a.rs"), "");
        fs::hard_link(&outside, cwd.join("lib/b.rs")).unwrap();
        let changed = [PathBuf::from("lib/b.rs")];
        assert!(verify_after_compile(&cwd, &restored, &changed).is_err());
        assert_eq!(mtime(&outside), old);
    }

    fn tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
        let mut map = BTreeMap::new();
        let mut dirs = vec![root.to_owned()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                let rel = path.strip_prefix(root).unwrap().to_owned();
                if path.is_dir() {
                    map.insert(rel, None);
                    dirs.push(path);
                } else {
                    map.insert(rel, Some(fs::read(&path).unwrap()));
                }
            }
        }
        map
    }

    #[test]
    fn saving_reuses_only_untouched_files_and_skips_incremental_state() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let slot = fixture(&root.join("slot"));
        let cwd = root.join("work/target");
        fs::create_dir_all(cwd.parent().unwrap()).unwrap();
        warm::copy_private(&slot, &cwd).unwrap();
        // Linux stamps ctimes from a coarse clock. A file sharing the epoch's
        // tick counts as touched, which costs a copy but is never stale.
        std::thread::sleep(Duration::from_millis(20));
        let epoch = clock(&cwd).unwrap().ctime;
        std::thread::sleep(Duration::from_millis(20));
        let restored = RestoredTarget { epoch };
        let deps = "debug/deps/liba-00000000000000a1.rlib";
        let kept = slot.join(deps).metadata().unwrap().ino();
        // Same size and mtime, but rewritten after restoration.
        let rewritten = cwd.join("debug/build/a/00000000000000a2/out/gen.rs");
        let time = mtime(&rewritten);
        fs::write(&rewritten, "9").unwrap();
        fs::File::open(&rewritten)
            .unwrap()
            .set_modified(time)
            .unwrap();
        put(
            &cwd.join("debug/.fingerprint/new-0000000000000009/lib-new"),
            "new",
        );
        fs::remove_dir_all(cwd.join("debug/.fingerprint/b-00000000000000b1")).unwrap();
        put(&cwd.join("debug/incremental/a-1/s-1/query"), "private");
        let script = cwd.join("debug/build/a-00000000000000a3/build-script-build");
        fs::remove_file(&script).unwrap();
        fs::create_dir(&script).unwrap();

        sync_target_with(&cwd, &slot, &restored, warm::copy_private).unwrap();
        assert_eq!(slot.join(deps).metadata().unwrap().ino(), kept);
        let synced = slot.join("debug/build/a/00000000000000a2/out/gen.rs");
        assert_eq!(fs::read(&synced).unwrap(), b"9");
        assert!(slot
            .join("debug/.fingerprint/new-0000000000000009/lib-new")
            .is_file());
        assert!(!slot.join("debug/.fingerprint/b-00000000000000b1").exists());
        assert!(!slot.join("debug/incremental").exists());
        assert!(slot
            .join("debug/build/a-00000000000000a3/build-script-build")
            .is_dir());
        fs::remove_dir_all(cwd.join("debug/incremental")).unwrap();
        assert_eq!(tree(&slot), tree(&cwd));
        WarmManifest::private_inventory(&slot).unwrap();
        std::os::unix::fs::symlink("x", cwd.join("debug/link")).unwrap();
        assert!(sync_target_with(&cwd, &slot, &restored, warm::copy_private).is_err());
    }
}
