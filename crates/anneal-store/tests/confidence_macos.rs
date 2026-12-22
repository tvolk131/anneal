//! Interruption and endurance checks for sealed APFS tree templates.
//! See docs/benchmarks/confidence-macos.md.
#![cfg(target_os = "macos")]

use std::fs;
use std::os::macos::fs::MetadataExt as _;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anneal_core::Digest;
use anneal_store::{GcPolicy, Store};

/// Descriptor counts are process-wide, so the tests here run one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

const CHILD_STORE: &str = "ANNEAL_CONFIDENCE_CHILD_STORE";
const CHILD_TREE: &str = "ANNEAL_CONFIDENCE_CHILD_TREE";
const CHILD_DEST: &str = "ANNEAL_CONFIDENCE_CHILD_DEST";

fn tree(root: &Path, packages: usize) {
    for p in 0..packages {
        let lib = root.join(format!("node_modules/pkg{p}/lib"));
        fs::create_dir_all(&lib).unwrap();
        for f in 0..9 {
            fs::write(
                lib.join(format!("f{f}.js")),
                format!("module.exports = {p}.{f};\n"),
            )
            .unwrap();
        }
        let bin = lib.join("cli.js");
        fs::write(&bin, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::create_dir_all(root.join("node_modules/.bin")).unwrap();
    std::os::unix::fs::symlink("../pkg0/lib/cli.js", root.join("node_modules/.bin/cli")).unwrap();
}

/// Path, kind, permission bits, contents or link target, and the stat
/// fields any mutation changes.
type Entry = (PathBuf, u32, Vec<u8>, u64, i64, i64, u64, u32);

fn listing(root: &Path, stats: bool) -> Vec<Entry> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let m = fs::symlink_metadata(&path).unwrap();
            let body = if m.file_type().is_symlink() {
                fs::read_link(&path)
                    .unwrap()
                    .into_os_string()
                    .into_encoded_bytes()
            } else if m.is_file() {
                fs::read(&path).unwrap()
            } else {
                stack.push(path.clone());
                Vec::new()
            };
            let rel = path.strip_prefix(root).unwrap().to_path_buf();
            let mode = m.mode() & if m.is_dir() { 0o170000 } else { 0o177777 };
            out.push(if stats {
                (
                    rel,
                    mode,
                    body,
                    m.ino(),
                    m.mtime_nsec(),
                    m.ctime_nsec(),
                    m.nlink(),
                    m.st_flags(),
                )
            } else {
                (rel, mode, body, 0, 0, 0, 0, 0)
            });
        }
    }
    out.sort();
    out
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<_> = fs::read_dir(dir)
        .map(|rd| {
            rd.map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn open_descriptors() -> usize {
    fs::read_dir("/dev/fd").unwrap().count()
}

struct Scratch(tempfile::TempDir);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = anneal_store::remove_dir_all_resilient(self.0.path());
    }
}

fn scratch() -> Scratch {
    Scratch(tempfile::tempdir().unwrap())
}

/// Spawned by `interrupted_template_build_recovers_on_next_use`.
#[test]
#[ignore = "child process of interrupted_template_build_recovers_on_next_use"]
fn child_builds_template_until_killed() {
    let (Some(store), Some(tree), Some(dest)) = (
        std::env::var_os(CHILD_STORE),
        std::env::var(CHILD_TREE).ok(),
        std::env::var_os(CHILD_DEST),
    ) else {
        return;
    };
    let store = Store::open(PathBuf::from(store)).unwrap();
    let guard = store.lock().unwrap();
    let digest = Digest::from_hex(&tree).unwrap();
    let _ = guard.clone_tree_template(&digest, Path::new(&dest), false, false, 1);
}

#[test]
fn interrupted_template_build_recovers_on_next_use() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = scratch();
    let root = tmp.0.path();
    let store = Store::open(root.join(".anneal")).unwrap();
    tree(&root.join("src"), 600);
    let digest = anneal_snapshot::tree::capture(store.cas(), &root.join("src")).unwrap();
    let control = root.join("control");
    anneal_snapshot::tree::materialize(store.cas(), &digest, &control, false).unwrap();
    fs::create_dir_all(root.join("sbx")).unwrap();
    let templates = store.store_root().join("templates");

    // Kill a builder while its stage is half written.
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "child_builds_template_until_killed",
            "--ignored",
            "--nocapture",
        ])
        .env(CHILD_STORE, root.join(".anneal"))
        .env(CHILD_TREE, digest.to_hex())
        .env(CHILD_DEST, root.join("sbx/child"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    let staged = loop {
        let stage = names(&templates)
            .into_iter()
            .find(|n| n.starts_with(".tmp-"))
            .map(|n| templates.join(n).join("view/root/node_modules"));
        if let Some(stage) = stage.filter(|s| names(s).len() >= 8) {
            break names(&stage).len();
        }
        assert!(
            child.try_wait().unwrap().is_none(),
            "child finished before the kill"
        );
        assert!(Instant::now() < deadline, "no stage appeared");
        std::thread::sleep(Duration::from_millis(1));
    };
    child.kill().unwrap();
    child.wait().unwrap();
    let debris = names(&templates);
    assert!(debris.iter().all(|n| n.starts_with(".tmp-")), "{debris:?}");
    assert!(!root.join("sbx/child").exists());

    // The claim died with the child, so the next use builds without waiting.
    let guard = store.lock().unwrap();
    let started = Instant::now();
    let dest = root.join("sbx/next");
    let clone = guard
        .clone_tree_template(&digest, &dest, false, false, 1)
        .unwrap()
        .unwrap();
    let elapsed = started.elapsed();
    assert!(clone.built && !clone.rebuilt);
    assert!(
        elapsed < Duration::from_secs(25),
        "waited on a dead claim: {elapsed:?}"
    );
    assert_eq!(listing(&dest, false), listing(&control, false));
    println!(
        "{{\"kind\":\"template-interrupt\",\"stage_packages_at_kill\":{staged},\"recovery_ms\":{}}}",
        elapsed.as_millis()
    );

    // Exclusive GC removes the abandoned stage and keeps nothing else.
    drop(guard);
    let guard = store.lock_exclusive_store().unwrap();
    guard.gc(&GcPolicy::default()).unwrap();
    assert!(
        names(&templates).iter().all(|n| !n.starts_with('.')),
        "{:?}",
        names(&templates)
    );
}

#[test]
fn repeated_clones_leave_no_descriptors_debris_or_template_drift() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = scratch();
    let root = tmp.0.path();
    let store = Store::open(root.join(".anneal")).unwrap();
    let guard = store.lock().unwrap();
    tree(&root.join("src"), 40);
    let digest = anneal_snapshot::tree::capture(store.cas(), &root.join("src")).unwrap();
    let control = root.join("control");
    anneal_snapshot::tree::materialize(store.cas(), &digest, &control, false).unwrap();
    let expected = listing(&control, false);
    let sbx = root.join("sbx");
    fs::create_dir_all(&sbx).unwrap();
    let first = guard
        .clone_tree_template(&digest, &sbx.join("first"), false, false, 1)
        .unwrap()
        .unwrap();
    assert!(first.built);
    anneal_store::remove_dir_all_resilient(&sbx.join("first")).unwrap();
    let template = guard.tree_template_path(&digest);
    let pristine = listing(&template, true);
    let descriptors = open_descriptors();

    let cycles = 64;
    let mut times = Vec::with_capacity(cycles);
    for i in 0..cycles {
        let (writable, fresh) = (i % 2 == 1, i % 4 >= 2);
        let dest = sbx.join(format!("c{i}"));
        let started = Instant::now();
        let clone = guard
            .clone_tree_template(&digest, &dest, writable, fresh, 1)
            .unwrap()
            .unwrap();
        times.push(started.elapsed());
        assert!(!clone.built && !clone.rebuilt, "cycle {i}");
        let file = dest.join("node_modules/pkg3/lib/f2.js");
        assert_eq!(fs::read(&file).unwrap(), b"module.exports = 3.2;\n");
        let mode = fs::metadata(&file).unwrap().mode() & 0o777;
        assert_eq!(mode, if writable { 0o644 } else { 0o444 }, "cycle {i}");
        if i == 0 {
            let got = listing(&dest, false);
            let shape = |l: &[Entry]| l.iter().map(|e| e.0.clone()).collect::<Vec<_>>();
            assert_eq!(shape(&got), shape(&expected));
        }
        // Writes into a writable clone never reach the template.
        if writable {
            fs::write(&file, b"changed").unwrap();
        }
        anneal_store::remove_dir_all_resilient(&dest).unwrap();
    }
    assert_eq!(open_descriptors(), descriptors, "descriptor leak");
    assert!(names(&sbx).is_empty(), "debris: {:?}", names(&sbx));
    assert_eq!(
        names(&store.store_root().join("templates")),
        [digest.to_hex()]
    );
    assert_eq!(listing(&template, true), pristine, "template drifted");
    let quarter = cycles / 4;
    let median = |s: &mut [Duration]| {
        s.sort();
        s[s.len() / 2].as_secs_f64() * 1e3
    };
    println!(
        "{{\"kind\":\"template-endurance\",\"cycles\":{cycles},\"first_quarter_ms\":{:.2},\"last_quarter_ms\":{:.2}}}",
        median(&mut times[..quarter].to_vec()),
        median(&mut times[cycles - quarter..].to_vec())
    );
}
