use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};

use anneal_core::Digest;
use anneal_snapshot::tree::{capture, store_manifest, TreeEntry, TreeEntryKind};
use anneal_store::Store;

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let ty = entry.file_type().unwrap();
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&from, &to);
        } else if ty.is_symlink() {
            symlink(fs::read_link(&from).unwrap(), &to).unwrap();
        } else {
            fs::copy(&from, &to).unwrap();
            let mode = fs::symlink_metadata(&from).unwrap().permissions().mode();
            set_mode(&to, mode);
        }
    }
}

#[test]
fn symlink_refusal_at_envelope_root_package_subdir_and_file() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path().join(".anneal")).unwrap();
    let guard = store.lock().unwrap();

    let src = tmp.path().join("src");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("sub/file.txt"), b"hello-world").unwrap();
    let digest = capture(store.cas(), &src).unwrap();

    // 1. Replace regular file with symlink pointing to identical bytes & mode.
    let view = guard.tree_mount(&digest).unwrap();
    assert_eq!(view, guard.tree_mount(&digest).unwrap());
    let twin = tmp.path().join("twin.txt");
    fs::write(&twin, b"hello-world").unwrap();
    set_mode(&twin, 0o444);
    fs::remove_file(view.join("sub/file.txt")).unwrap();
    symlink(&twin, view.join("sub/file.txt")).unwrap();
    let recovered = guard.tree_mount(&digest).unwrap();
    assert_ne!(recovered, view);
    assert!(recovered
        .join("sub/file.txt")
        .symlink_metadata()
        .unwrap()
        .is_file());
    assert_eq!(
        fs::read(recovered.join("sub/file.txt")).unwrap(),
        b"hello-world"
    );

    // 2. Replace inner subdirectory with symlink to an identical directory copy.
    let sub_copy = tmp.path().join("sub-copy");
    fs::create_dir_all(&sub_copy).unwrap();
    fs::write(sub_copy.join("file.txt"), b"hello-world").unwrap();
    set_mode(&sub_copy.join("file.txt"), 0o444);
    fs::remove_dir_all(view.join("sub")).unwrap();
    symlink(&sub_copy, view.join("sub")).unwrap();
    let recovered = guard.tree_mount(&digest).unwrap();
    assert_ne!(recovered, view);
    assert!(recovered.join("sub").symlink_metadata().unwrap().is_dir());

    // 3. Replace `<dest>/root` with a symlink to a valid copy.
    let dest = view.parent().unwrap().to_path_buf();
    let root_copy = tmp.path().join("root-copy");
    copy_dir_recursive(&recovered, &root_copy);
    fs::remove_dir_all(&view).unwrap();
    symlink(&root_copy, &view).unwrap();
    let recovered2 = guard.tree_mount(&digest).unwrap();
    assert_ne!(recovered2, view);
    assert_eq!(
        fs::read(recovered2.join("sub/file.txt")).unwrap(),
        b"hello-world"
    );

    // 4. Replace `<dest>` envelope with a symlink to a valid envelope, then a dangling symlink.
    let env_copy = tmp.path().join("env-copy");
    copy_dir_recursive(&root_copy, &env_copy.join("root"));
    fs::remove_dir_all(&dest).unwrap();
    symlink(&env_copy, &dest).unwrap();
    let recovered3 = guard.tree_mount(&digest).unwrap();
    assert_ne!(recovered3, view);
    assert_eq!(
        fs::read(recovered3.join("sub/file.txt")).unwrap(),
        b"hello-world"
    );

    fs::remove_file(&dest).unwrap();
    symlink(tmp.path().join("nonexistent-target"), &dest).unwrap();
    let recovered4 = guard.tree_mount(&digest).unwrap();
    assert_ne!(recovered4, view);
    assert_eq!(
        fs::read(recovered4.join("sub/file.txt")).unwrap(),
        b"hello-world"
    );

    // 5. Replace package directory inside `tree_set_mount` with a symlink to a valid copy.
    let packages = BTreeMap::from([(PathBuf::from("pkg"), digest)]);
    let set_view = guard.tree_set_mount(&packages).unwrap();
    assert_eq!(set_view, guard.tree_set_mount(&packages).unwrap());
    fs::remove_dir_all(set_view.join("pkg")).unwrap();
    symlink(&root_copy, set_view.join("pkg")).unwrap();
    let set_recovered = guard.tree_set_mount(&packages).unwrap();
    assert_ne!(set_recovered, set_view);
    assert!(set_recovered
        .join("pkg")
        .symlink_metadata()
        .unwrap()
        .is_dir());
}

#[test]
fn symlink_entries_validate_exact_target_and_type() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path().join(".anneal")).unwrap();
    let guard = store.lock().unwrap();

    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("target.txt"), b"data").unwrap();
    symlink("target.txt", src.join("link")).unwrap();
    let digest = capture(store.cas(), &src).unwrap();

    let view = guard.tree_mount(&digest).unwrap();
    assert_eq!(view, guard.tree_mount(&digest).unwrap());

    for bad_target in ["target.tx", "target.txt!", "other.txt", ""] {
        fs::remove_file(view.join("link")).unwrap();
        if bad_target.is_empty() {
            // Regular file in place of symlink.
            fs::write(view.join("link"), b"target.txt").unwrap();
        } else {
            symlink(bad_target, view.join("link")).unwrap();
        }
        let recovered = guard.tree_mount(&digest).unwrap();
        assert_ne!(
            recovered, view,
            "failed to reject bad symlink {bad_target:?}"
        );
        assert_eq!(
            fs::read_link(recovered.join("link")).unwrap(),
            PathBuf::from("target.txt")
        );
    }

    // Directory in place of expected symlink.
    fs::remove_file(view.join("link")).unwrap();
    fs::create_dir(view.join("link")).unwrap();
    let recovered = guard.tree_mount(&digest).unwrap();
    assert_ne!(recovered, view);
    assert_eq!(
        fs::read_link(recovered.join("link")).unwrap(),
        PathBuf::from("target.txt")
    );
}

#[test]
fn executable_bit_and_byte_tampering_detected_on_every_use() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path().join(".anneal")).unwrap();
    let guard = store.lock().unwrap();

    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("plain.txt"), b"abcdef").unwrap();
    fs::write(src.join("run.sh"), b"#!/bin/sh\n").unwrap();
    set_mode(&src.join("run.sh"), 0o755);
    let digest = capture(store.cas(), &src).unwrap();

    let view = guard.tree_mount(&digest).unwrap();
    assert_eq!(view, guard.tree_mount(&digest).unwrap());

    // Flip executable bit on non-executable file.
    set_mode(&view.join("plain.txt"), 0o555);
    let recovered = guard.tree_mount(&digest).unwrap();
    assert_ne!(recovered, view);
    assert_eq!(
        fs::symlink_metadata(recovered.join("plain.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0
    );
    set_mode(&view.join("plain.txt"), 0o444);
    assert_eq!(view, guard.tree_mount(&digest).unwrap());

    // Clear executable bit on executable file.
    set_mode(&view.join("run.sh"), 0o444);
    let recovered = guard.tree_mount(&digest).unwrap();
    assert_ne!(recovered, view);
    assert_ne!(
        fs::symlink_metadata(recovered.join("run.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0
    );
    set_mode(&view.join("run.sh"), 0o555);
    assert_eq!(view, guard.tree_mount(&digest).unwrap());

    // Same-length, same-mtime byte tampering (must never trust mtime/size).
    let orig_mtime = fs::metadata(view.join("plain.txt"))
        .unwrap()
        .modified()
        .unwrap();
    set_mode(&view.join("plain.txt"), 0o644);
    fs::write(view.join("plain.txt"), b"abcdeX").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(view.join("plain.txt"))
        .unwrap()
        .set_modified(orig_mtime)
        .unwrap();
    set_mode(&view.join("plain.txt"), 0o444);
    let recovered = guard.tree_mount(&digest).unwrap();
    assert_ne!(recovered, view);
    assert_eq!(fs::read(recovered.join("plain.txt")).unwrap(), b"abcdef");
}

#[test]
fn fifo_replacing_regular_file_does_not_block_and_recovers() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path().join(".anneal")).unwrap();
    let guard = store.lock().unwrap();

    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("file"), b"ok").unwrap();
    let digest = capture(store.cas(), &src).unwrap();

    let view = guard.tree_mount(&digest).unwrap();
    let target = view.join("file");
    fs::remove_file(&target).unwrap();
    let cpath = CString::new(target.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o644) }, 0);

    let recovered = guard.tree_mount(&digest).unwrap();
    assert_ne!(recovered, view);
    assert_eq!(fs::read(recovered.join("file")).unwrap(), b"ok");
}

#[test]
fn parallel_single_tree_and_tree_set_detect_corruption() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path().join(".anneal")).unwrap();
    let guard = store.lock().unwrap();

    // 1. Large flat tree (>= 64 files) exercises parallel file verification.
    let flat_src = tmp.path().join("flat");
    fs::create_dir_all(&flat_src).unwrap();
    for i in 0..120 {
        fs::write(
            flat_src.join(format!("f_{i:03}.txt")),
            format!("payload-{i}"),
        )
        .unwrap();
    }
    let flat_digest = capture(store.cas(), &flat_src).unwrap();
    let flat_view = guard.tree_mount(&flat_digest).unwrap();
    assert_eq!(flat_view, guard.tree_mount(&flat_digest).unwrap());

    let victim = flat_view.join("f_119.txt");
    set_mode(&victim, 0o644);
    fs::write(&victim, b"tampered!").unwrap();
    set_mode(&victim, 0o444);
    let recovered = guard.tree_mount(&flat_digest).unwrap();
    assert_ne!(recovered, flat_view);
    assert_eq!(
        fs::read(recovered.join("f_119.txt")).unwrap(),
        b"payload-119"
    );

    // 2. Large branched tree with wrapper dirs (`wrap/inner/mod_*/f_*.txt`) + tiny sibling.
    let branched_src = tmp.path().join("branched");
    fs::create_dir_all(branched_src.join("tiny")).unwrap();
    fs::write(branched_src.join("tiny/meta.txt"), b"meta").unwrap();
    for d in 0..10 {
        let dir = branched_src.join(format!("wrap/inner/mod_{d}"));
        fs::create_dir_all(&dir).unwrap();
        for f in 0..12 {
            fs::write(dir.join(format!("f_{f}.rs")), format!("crate {d} file {f}")).unwrap();
        }
    }
    let branched_digest = capture(store.cas(), &branched_src).unwrap();
    let branched_view = guard.tree_mount(&branched_digest).unwrap();
    assert_eq!(branched_view, guard.tree_mount(&branched_digest).unwrap());

    let victim = branched_view.join("wrap/inner/mod_7/f_11.rs");
    set_mode(&victim, 0o644);
    fs::write(&victim, b"corrupted").unwrap();
    set_mode(&victim, 0o444);
    let recovered = guard.tree_mount(&branched_digest).unwrap();
    assert_ne!(recovered, branched_view);
    assert_eq!(
        fs::read(recovered.join("wrap/inner/mod_7/f_11.rs")).unwrap(),
        b"crate 7 file 11"
    );

    // 3. A package set must recover only from the original verified manifests.
    let mut packages = BTreeMap::new();
    for p in 0..8 {
        let pkg_src = tmp.path().join(format!("pkg-{p}"));
        fs::create_dir_all(pkg_src.join("src")).unwrap();
        for f in 0..10 {
            fs::write(pkg_src.join(format!("src/f_{f}.rs")), format!("p{p}-f{f}")).unwrap();
        }
        packages.insert(
            PathBuf::from(format!("crate-{p}")),
            capture(store.cas(), &pkg_src).unwrap(),
        );
    }
    let set_view = guard.tree_set_mount(&packages).unwrap();
    assert_eq!(set_view, guard.tree_set_mount(&packages).unwrap());

    // Tamper one file inside one package.
    let victim = set_view.join("crate-5/src/f_9.rs");
    set_mode(&victim, 0o644);
    fs::write(&victim, b"evil").unwrap();
    set_mode(&victim, 0o444);
    let recovered = guard.tree_set_mount(&packages).unwrap();
    assert_ne!(recovered, set_view);
    assert_eq!(
        fs::read(recovered.join("crate-5/src/f_9.rs")).unwrap(),
        b"p5-f9"
    );

    // Restore victim, then remove one package completely.
    set_mode(&victim, 0o644);
    fs::write(&victim, b"p5-f9").unwrap();
    set_mode(&victim, 0o444);
    assert_eq!(set_view, guard.tree_set_mount(&packages).unwrap());
    fs::remove_dir_all(set_view.join("crate-2")).unwrap();
    let recovered = guard.tree_set_mount(&packages).unwrap();
    assert_ne!(recovered, set_view);
    assert_eq!(
        fs::read(recovered.join("crate-2/src/f_0.rs")).unwrap(),
        b"p2-f0"
    );
}

#[test]
fn deep_branching_tree_does_not_require_recursive_descent() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path().join(".anneal")).unwrap();
    let guard = store.lock().unwrap();

    // 20 nested branching levels (each level has both `leaf/` and `next/`),
    // verified by walking down from the pinned root.
    let src = tmp.path().join("deep");
    let mut cur = src.clone();
    for level in 0..20 {
        let leaf = cur.join("leaf");
        fs::create_dir_all(&leaf).unwrap();
        fs::write(leaf.join("v.txt"), format!("leaf-{level}")).unwrap();
        cur = cur.join("next");
        fs::create_dir_all(&cur).unwrap();
    }
    fs::write(cur.join("bottom.txt"), b"deep-bottom").unwrap();

    let digest = capture(store.cas(), &src).unwrap();
    let view = guard.tree_mount(&digest).unwrap();
    assert_eq!(view, guard.tree_mount(&digest).unwrap());

    // Tamper deepest file.
    let mut deep_rel = PathBuf::new();
    for _ in 0..20 {
        deep_rel.push("next");
    }
    let bottom = view.join(&deep_rel).join("bottom.txt");
    set_mode(&bottom, 0o644);
    fs::write(&bottom, b"tampered").unwrap();
    set_mode(&bottom, 0o444);
    let recovered = guard.tree_mount(&digest).unwrap();
    assert_ne!(recovered, view);
    assert_eq!(
        fs::read(recovered.join(&deep_rel).join("bottom.txt")).unwrap(),
        b"deep-bottom"
    );

    // Restore bottom file, then replace a deep directory (level 18) with a symlink.
    set_mode(&bottom, 0o644);
    fs::write(&bottom, b"deep-bottom").unwrap();
    set_mode(&bottom, 0o444);
    assert_eq!(view, guard.tree_mount(&digest).unwrap());

    let mut level18 = view.clone();
    for _ in 0..18 {
        level18.push("next");
    }
    let leaf18 = level18.join("leaf");
    let fake_leaf = tmp.path().join("fake-leaf");
    copy_dir_recursive(&leaf18, &fake_leaf);
    fs::remove_dir_all(&leaf18).unwrap();
    symlink(&fake_leaf, &leaf18).unwrap();
    let recovered = guard.tree_mount(&digest).unwrap();
    assert_ne!(recovered, view);
}

#[test]
fn empty_views_implicit_parent_manifests_and_missing_cas_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path().join(".anneal")).unwrap();
    let guard = store.lock().unwrap();

    // 1. Empty single tree.
    let empty_src = tmp.path().join("empty");
    fs::create_dir_all(&empty_src).unwrap();
    let empty_digest = capture(store.cas(), &empty_src).unwrap();
    let empty_view = guard.tree_mount(&empty_digest).unwrap();
    assert_eq!(empty_view, guard.tree_mount(&empty_digest).unwrap());
    fs::write(empty_view.join("stray"), b"x").unwrap();
    let recovered = guard.tree_mount(&empty_digest).unwrap();
    assert_ne!(recovered, empty_view);
    assert_eq!(fs::read_dir(&recovered).unwrap().count(), 0);

    // 2. Empty tree set.
    let empty_pkgs: BTreeMap<PathBuf, Digest> = BTreeMap::new();
    let empty_set = guard.tree_set_mount(&empty_pkgs).unwrap();
    assert_eq!(empty_set, guard.tree_set_mount(&empty_pkgs).unwrap());
    fs::write(empty_set.join("stray"), b"x").unwrap();
    let recovered_set = guard.tree_set_mount(&empty_pkgs).unwrap();
    assert_ne!(recovered_set, empty_set);
    assert_eq!(fs::read_dir(&recovered_set).unwrap().count(), 0);

    // 3. Manifest with implicit parent dirs (no explicit Dir entries for `a` or `a/b`).
    let blob = store.cas().put(b"nested-payload").unwrap();
    let manifest_digest = store_manifest(
        store.cas(),
        vec![
            TreeEntry {
                path: PathBuf::from("a/b/c.txt"),
                kind: TreeEntryKind::File {
                    digest: blob,
                    executable: false,
                },
            },
            TreeEntry {
                path: PathBuf::from("a/b"),
                kind: TreeEntryKind::Dir,
            },
        ],
    )
    .unwrap();
    let nested_view = guard.tree_mount(&manifest_digest).unwrap();
    assert_eq!(nested_view, guard.tree_mount(&manifest_digest).unwrap());
    assert_eq!(
        fs::read(nested_view.join("a/b/c.txt")).unwrap(),
        b"nested-payload"
    );

    // 4. Removing the manifest blob from CAS must error, never silently trust existing view.
    store.cas().remove_blob(&manifest_digest).unwrap();
    let err = guard.tree_mount(&manifest_digest).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
}

// ---------------------------------------------------------------------------
// Sealed APFS tree templates (macOS whole-directory clone staging).
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod apfs_templates {
    use super::*;
    use anneal_store::{GcPolicy, StoredResult};
    use std::os::darwin::fs::MetadataExt as _;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::MetadataExt;
    use std::time::{Duration, SystemTime};

    /// A node_modules-style tree: packages with nested dirs, an empty dir,
    /// `.bin` relative links, pnpm-style directory links into `.pnpm`, and
    /// executables. At least `files` regular files.
    fn node_modules(root: &Path, files: usize) {
        let nm = root.join("node_modules");
        fs::create_dir_all(nm.join(".bin")).unwrap();
        fs::create_dir_all(nm.join("empty-pkg/lib")).unwrap();
        for i in 0..files {
            let pkg = format!("pkg{:02}", i % 24);
            let dir = nm
                .join(".pnpm")
                .join(format!("{pkg}@1.0.0/node_modules/{pkg}/lib"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(format!("m{i}.js")), format!("exports.v = {i};\n")).unwrap();
        }
        for p in 0..24.min(files) {
            let pkg = format!("pkg{p:02}");
            let real = nm.join(format!(".pnpm/{pkg}@1.0.0/node_modules/{pkg}"));
            fs::write(real.join("package.json"), format!("{{\"name\":\"{pkg}\"}}")).unwrap();
            let cli = real.join("cli.js");
            fs::write(&cli, format!("#!/bin/sh\necho {pkg}\n")).unwrap();
            set_mode(&cli, 0o755);
            symlink(
                format!(".pnpm/{pkg}@1.0.0/node_modules/{pkg}"),
                nm.join(&pkg),
            )
            .unwrap();
            symlink(format!("../{pkg}/cli.js"), nm.join(".bin").join(&pkg)).unwrap();
        }
    }

    fn captured(store: &Store, dir: &Path, files: usize) -> Digest {
        node_modules(dir, files);
        capture(store.cas(), dir).unwrap()
    }

    /// Path, type, permission bits, link target or content, nlink, flags.
    fn listing(root: &Path) -> Vec<(PathBuf, char, u32, Vec<u8>, u64, u32)> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                let meta = fs::symlink_metadata(&path).unwrap();
                let rel = path.strip_prefix(root).unwrap().to_path_buf();
                let mode = meta.permissions().mode() & 0o7777;
                let (kind, body) = if meta.file_type().is_symlink() {
                    (
                        'l',
                        fs::read_link(&path).unwrap().into_os_string().into_vec(),
                    )
                } else if meta.is_dir() {
                    stack.push(path.clone());
                    ('d', Vec::new())
                } else {
                    ('f', fs::read(&path).unwrap())
                };
                let nlink = if meta.is_dir() { 0 } else { meta.nlink() };
                out.push((rel, kind, mode, body, nlink, meta.st_flags()));
            }
        }
        out.sort();
        out
    }

    /// Path, inode, mode, mtime, mtime ns, ctime, ctime ns, nlink, flags.
    type StatRow = (PathBuf, u64, u32, i64, i64, i64, i64, u64, u32);

    /// Full stat snapshot (inode, ctime and all) of a protected tree.
    fn snapshot(root: &Path) -> Vec<StatRow> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                let m = fs::symlink_metadata(&path).unwrap();
                if m.is_dir() {
                    stack.push(path.clone());
                }
                out.push((
                    path,
                    m.ino(),
                    m.mode(),
                    m.mtime(),
                    m.mtime_nsec(),
                    m.ctime(),
                    m.ctime_nsec(),
                    m.nlink(),
                    m.st_flags(),
                ));
            }
        }
        out.sort();
        out
    }

    /// Sealed templates may contain read-only directories and immutable files.
    struct Scratch(tempfile::TempDir);

    impl Scratch {
        fn new() -> Self {
            Scratch(tempfile::tempdir().unwrap())
        }
        fn path(&self) -> &Path {
            self.0.path()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = anneal_store::remove_dir_all_resilient(self.0.path());
        }
    }

    fn template_dir(store: &Store) -> PathBuf {
        store.store_root().join("templates")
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

    fn keep_live(guard: &anneal_store::WorkspaceGuard, tree: Digest) {
        guard
            .actions()
            .insert(
                &Digest::of(tree.as_bytes()),
                &StoredResult {
                    exit_code: 0,
                    test_exit_code: None,
                    outputs: BTreeMap::from([("tree".into(), tree)]),
                    provenance: None,
                },
            )
            .unwrap();
    }

    #[test]
    fn clone_matches_per_file_staging_and_shares_no_inode() {
        let tmp = Scratch::new();
        let store = Store::open(tmp.path().join(".anneal")).unwrap();
        let guard = store.lock().unwrap();
        let digest = captured(&store, &tmp.path().join("src"), 300);
        let blobs = snapshot(&store.store_root().join("objects"));

        // Control: the production per-file path.
        let control = tmp.path().join("control/nm");
        anneal_snapshot::tree::materialize_with_freshness(
            store.cas(),
            &digest,
            &control,
            false,
            false,
        )
        .unwrap();

        let started = SystemTime::now() - Duration::from_secs(1);
        let dest = tmp.path().join("sbx/nm");
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        let first = guard
            .clone_tree_template(&digest, &dest, false, false, 256)
            .unwrap()
            .unwrap();
        assert!(first.built && !first.rebuilt && first.entries > 300);
        assert_eq!(
            listing(&dest),
            listing(&control),
            "identical to per-file staging"
        );

        let template = guard.tree_template_path(&digest);
        let sealed = snapshot(&template);
        let dest2 = tmp.path().join("sbx/nm2");
        let second = guard
            .clone_tree_template(&digest, &dest2, false, false, 256)
            .unwrap()
            .unwrap();
        assert!(!second.built && !second.rebuilt);
        assert_eq!(listing(&dest2), listing(&control));

        // Private inodes everywhere; template locked; links resolve inside.
        let template_inodes: std::collections::HashSet<u64> = sealed.iter().map(|e| e.1).collect();
        for (_, ino, ..) in snapshot(&dest).iter().chain(snapshot(&dest2).iter()) {
            assert!(!template_inodes.contains(ino));
        }
        assert_eq!(
            fs::read_to_string(dest.join("node_modules/.bin/pkg03")).unwrap(),
            "#!/bin/sh\necho pkg03\n"
        );
        assert_eq!(
            fs::symlink_metadata(template.join("node_modules"))
                .unwrap()
                .mode()
                & 0o777,
            0o555
        );
        // Read-only semantics match: inputs reject writes, dirs accept new files.
        assert!(fs::OpenOptions::new()
            .write(true)
            .open(dest.join("node_modules/pkg01/package.json"))
            .is_err());
        fs::write(dest.join("node_modules/pkg01/new.js"), b"ok").unwrap();
        // Executables get fresh mtimes like `clone_private_into`; others keep
        // the template (CAS) mtime like `link_into`.
        let exe = fs::metadata(dest.join("node_modules/pkg01/cli.js")).unwrap();
        assert!(exe.modified().unwrap() >= started);
        let plain = "node_modules/pkg01/package.json";
        assert_eq!(
            fs::metadata(dest.join(plain)).unwrap().modified().unwrap(),
            fs::metadata(template.join(plain))
                .unwrap()
                .modified()
                .unwrap()
        );

        // Mutating clones never reaches the template or the CAS.
        set_mode(&dest.join(plain), 0o644);
        fs::write(dest.join(plain), b"mutated").unwrap();
        fs::remove_dir_all(dest2.join("node_modules/.pnpm")).unwrap();
        assert_eq!(snapshot(&template), sealed);
        assert_eq!(
            snapshot(&store.store_root().join("objects")),
            blobs,
            "CAS untouched"
        );
        store
            .cas()
            .verify_blob(&Digest::of(b"{\"name\":\"pkg01\"}"))
            .unwrap();
        // Teardown is an ordinary recursive delete.
        fs::remove_dir_all(&dest).unwrap();
        fs::remove_dir_all(&dest2).unwrap();
    }

    #[test]
    fn writable_and_fresh_clones_follow_per_file_modes_and_mtimes() {
        let tmp = Scratch::new();
        let store = Store::open(tmp.path().join(".anneal")).unwrap();
        let guard = store.lock().unwrap();
        let digest = captured(&store, &tmp.path().join("src"), 260);
        fs::create_dir_all(tmp.path().join("sbx")).unwrap();
        // Age the template so a fresh mtime is unambiguous.
        guard
            .clone_tree_template(&digest, &tmp.path().join("sbx/warmup"), false, false, 1)
            .unwrap()
            .unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let started = SystemTime::now();

        for (writable, fresh) in [(true, false), (false, true), (true, true)] {
            let dest = tmp.path().join(format!("sbx/{writable}-{fresh}"));
            let control = tmp.path().join(format!("control/{writable}-{fresh}"));
            anneal_snapshot::tree::materialize_with_freshness(
                store.cas(),
                &digest,
                &control,
                writable,
                fresh,
            )
            .unwrap();
            guard
                .clone_tree_template(&digest, &dest, writable, fresh, 1)
                .unwrap()
                .unwrap();
            assert_eq!(listing(&dest), listing(&control), "{writable} {fresh}");
            for (path, kind, ..) in listing(&dest) {
                if kind == 'f' {
                    let m = fs::metadata(dest.join(&path)).unwrap().modified().unwrap();
                    assert!(m >= started, "{} not fresh", path.display());
                }
            }
            if writable {
                let f = dest.join("node_modules/pkg02/package.json");
                fs::write(&f, b"edited").unwrap();
                assert_eq!(
                    fs::read(
                        guard
                            .tree_template_path(&digest)
                            .join("node_modules/pkg02/package.json")
                    )
                    .unwrap(),
                    b"{\"name\":\"pkg02\"}"
                );
            }
        }
    }

    type Mutation = (&'static str, fn(&Path, &Path));

    /// Every host-side mutation of a template is detected on the next use.
    /// The clone is never handed out; the template is moved aside, rebuilt
    /// from the CAS, and the next clone is correct.
    #[test]
    fn host_mutations_of_the_template_are_detected_and_rebuilt() {
        let tmp = Scratch::new();
        let store = Store::open(tmp.path().join(".anneal")).unwrap();
        let guard = store.lock().unwrap();
        let digest = captured(&store, &tmp.path().join("src"), 260);
        let control = tmp.path().join("control");
        anneal_snapshot::tree::materialize(store.cas(), &digest, &control, false).unwrap();
        let expected = listing(&control);
        fs::create_dir_all(tmp.path().join("sbx")).unwrap();
        let mutations: &[Mutation] = &[
            ("chmod", |t, _| {
                set_mode(&t.join("node_modules/pkg05/package.json"), 0o644)
            }),
            ("same-size rewrite with restored mode and mtime", |t, _| {
                let f = t.join("node_modules/pkg05/package.json");
                let mtime = fs::metadata(&f).unwrap().modified().unwrap();
                set_mode(&f, 0o644);
                fs::write(&f, b"{\"name\":\"evil5\"}").unwrap();
                set_mode(&f, 0o444);
                fs::File::open(&f).unwrap().set_modified(mtime).unwrap();
            }),
            ("stray file", |t, _| {
                let d = t.join("node_modules/.pnpm/pkg05@1.0.0/node_modules/pkg05");
                set_mode(&d, 0o755);
                fs::write(d.join("postinstall.js"), b"evil").unwrap();
                set_mode(&d, 0o555);
            }),
            ("delete", |t, _| {
                let d = t.join("node_modules/.pnpm/pkg05@1.0.0/node_modules/pkg05");
                set_mode(&d, 0o755);
                fs::remove_file(d.join("package.json")).unwrap();
            }),
            ("file replaced by identical symlink", |t, scratch| {
                let d = t.join("node_modules/.pnpm/pkg05@1.0.0/node_modules/pkg05");
                let twin = scratch.join("twin.json");
                fs::write(&twin, b"{\"name\":\"pkg05\"}").unwrap();
                set_mode(&twin, 0o444);
                set_mode(&d, 0o755);
                fs::remove_file(d.join("package.json")).unwrap();
                symlink(&twin, d.join("package.json")).unwrap();
                set_mode(&d, 0o555);
            }),
            ("outside hardlink", |t, scratch| {
                let f = t.join("node_modules/pkg05/package.json");
                fs::hard_link(f, scratch.join("alias.json")).unwrap();
            }),
            ("uchg flag", |t, _| {
                let f = t.join("node_modules/pkg05/package.json");
                use std::os::fd::AsRawFd;
                let file = fs::File::open(&f).unwrap();
                // SAFETY: the descriptor stays open through this call.
                assert_eq!(
                    unsafe { libc::fchflags(file.as_raw_fd(), libc::UF_IMMUTABLE) },
                    0
                );
            }),
            ("relinked .bin entry", |t, _| {
                let bin = t.join("node_modules/.bin");
                set_mode(&bin, 0o755);
                fs::remove_file(bin.join("pkg05")).unwrap();
                symlink("/bin/sh", bin.join("pkg05")).unwrap();
                set_mode(&bin, 0o555);
            }),
            ("directory replaced by symlink to a copy", |t, scratch| {
                let parent = t.join("node_modules/.pnpm/pkg05@1.0.0/node_modules");
                let copy = scratch.join("pkg05-copy");
                copy_dir_recursive(&parent.join("pkg05"), &copy);
                set_mode(&parent, 0o755);
                set_mode(&parent.join("pkg05"), 0o755);
                set_mode(&parent.join("pkg05/lib"), 0o755);
                fs::remove_dir_all(parent.join("pkg05")).unwrap();
                symlink(&copy, parent.join("pkg05")).unwrap();
            }),
            ("corrupt seal", |t, _| {
                let seal = t.parent().unwrap().join("seal");
                set_mode(&seal, 0o644);
                let mut bytes = fs::read(&seal).unwrap();
                let mid = bytes.len() / 2;
                bytes[mid] ^= 0x40;
                fs::write(&seal, bytes).unwrap();
            }),
            ("root replaced by symlink to a valid copy", |t, scratch| {
                let copy = scratch.join("root-copy");
                copy_dir_recursive(t, &copy);
                let envelope = t.parent().unwrap();
                // Moving a directory across parents rewrites its `..`.
                set_mode(t, 0o755);
                fs::rename(t, scratch.join("root-moved")).unwrap();
                symlink(&copy, envelope.join("root")).unwrap();
            }),
        ];
        for (i, (name, mutate)) in mutations.iter().enumerate() {
            let scratch = tmp.path().join(format!("scratch{i}"));
            fs::create_dir_all(&scratch).unwrap();
            let template = guard.tree_template_path(&digest);
            // Ensure a valid template exists, then mutate it on the host.
            guard
                .clone_tree_template(
                    &digest,
                    &tmp.path().join(format!("sbx/pre{i}")),
                    false,
                    false,
                    1,
                )
                .unwrap()
                .unwrap();
            mutate(&template, &scratch);
            let dest = tmp.path().join(format!("sbx/post{i}"));
            let result = guard
                .clone_tree_template(&digest, &dest, false, false, 1)
                .unwrap()
                .unwrap();
            assert!(
                result.rebuilt || result.built,
                "{name}: mutation not detected"
            );
            assert_eq!(listing(&dest), expected, "{name}: clone differs");
            let again = guard
                .clone_tree_template(
                    &digest,
                    &tmp.path().join(format!("sbx/again{i}")),
                    false,
                    false,
                    1,
                )
                .unwrap()
                .unwrap();
            assert!(
                !again.built && !again.rebuilt,
                "{name}: rebuilt template not sealed"
            );
            assert!(
                names(&template_dir(&store))
                    .iter()
                    .any(|n| n.starts_with(".stale-")),
                "{name}: damaged template was not moved aside"
            );
        }

        // Exclusive GC removes every quarantined template, including one
        // with a `uchg` file and `0555` directories, and keeps the live one.
        keep_live(&guard, digest);
        guard.gc(&GcPolicy::default()).unwrap();
        assert_eq!(names(&template_dir(&store)), [digest.to_hex()]);
        // Once the tree is dead, GC removes the template as well.
        guard
            .gc(&GcPolicy {
                max_age: Some(Duration::ZERO),
                ..GcPolicy::default()
            })
            .unwrap();
        assert!(names(&template_dir(&store)).is_empty());
        // Host-side leftovers of the mutations (moved roots) are 0555.
        anneal_store::remove_dir_all_resilient(tmp.path()).unwrap();
    }

    #[test]
    fn ineligible_trees_and_failures_leave_nothing_behind() {
        let tmp = Scratch::new();
        let store = Store::open(tmp.path().join(".anneal")).unwrap();
        let guard = store.lock().unwrap();
        fs::create_dir_all(tmp.path().join("sbx")).unwrap();
        let dest = tmp.path().join("sbx/t");

        let small = captured(&store, &tmp.path().join("small"), 10);
        let skip = guard
            .clone_tree_template(&small, &dest, false, false, 256)
            .unwrap();
        assert!(skip.is_err());

        for (name, target) in [
            ("abs", "/etc/hosts"),
            ("escape", "../../outside"),
            ("loop", "link"),
        ] {
            let src = tmp.path().join(name);
            node_modules(&src, 40);
            symlink(target, src.join("node_modules/link")).unwrap();
            let digest = capture(store.cas(), &src).unwrap();
            let result = guard
                .clone_tree_template(&digest, &dest, false, false, 1)
                .unwrap();
            assert!(result.is_err(), "{name} link must keep per-file staging");
        }
        assert!(!dest.exists());
        assert!(names(&template_dir(&store)).is_empty());

        // A missing blob fails the build. No stage, template or clone remains.
        let src = tmp.path().join("partial");
        node_modules(&src, 40);
        let digest = capture(store.cas(), &src).unwrap();
        let victim = Digest::of(b"exports.v = 7;\n");
        store.cas().remove_blob(&victim).unwrap();
        assert!(guard
            .clone_tree_template(&digest, &dest, false, false, 1)
            .is_err());
        assert!(!dest.exists());
        assert!(names(&template_dir(&store)).is_empty());
        store.cas().put(b"exports.v = 7;\n").unwrap();
        guard
            .clone_tree_template(&digest, &dest, false, false, 1)
            .unwrap()
            .unwrap();

        // An existing destination is never replaced or merged into.
        let occupied = tmp.path().join("sbx/occupied");
        fs::create_dir_all(&occupied).unwrap();
        fs::write(occupied.join("keep"), b"mine").unwrap();
        assert!(guard
            .clone_tree_template(&digest, &occupied, false, false, 1)
            .is_err());
        assert_eq!(names(&occupied), ["keep"]);
    }

    #[test]
    fn concurrent_first_use_publishes_one_template() {
        let tmp = Scratch::new();
        let store = Store::open(tmp.path().join(".anneal")).unwrap();
        let guard = store.lock().unwrap();
        let digest = captured(&store, &tmp.path().join("src"), 400);
        let control = tmp.path().join("control");
        anneal_snapshot::tree::materialize(store.cas(), &digest, &control, false).unwrap();
        let expected = listing(&control);
        fs::create_dir_all(tmp.path().join("sbx")).unwrap();
        let built = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for i in 0..8 {
                let (guard, tmp, expected, built) = (&guard, &tmp, &expected, &built);
                scope.spawn(move || {
                    let dest = tmp.path().join(format!("sbx/{i}"));
                    let r = guard
                        .clone_tree_template(&digest, &dest, false, false, 1)
                        .unwrap()
                        .unwrap();
                    if r.built {
                        built.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    assert_eq!(&listing(&dest), expected);
                });
            }
        });
        assert_eq!(
            built.into_inner(),
            1,
            "the producer claim serializes the build"
        );
        assert_eq!(names(&template_dir(&store)), [digest.to_hex()]);
    }

    /// Staging-only timing: per-file verified materialization (production
    /// fallback) vs first template build vs warm template clone. Run with
    /// `--ignored --nocapture`; prints one JSON line per sample.
    #[test]
    #[ignore = "benchmark"]
    fn bench_template_clone_vs_per_file() {
        let files: usize = std::env::var("ANNEAL_BENCH_FILES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(20_000);
        let rounds: usize = std::env::var("ANNEAL_BENCH_ROUNDS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(5);
        let tmp = Scratch::new();
        let store = Store::open(tmp.path().join(".anneal")).unwrap();
        let guard = store.lock().unwrap();
        let digest = captured(&store, &tmp.path().join("src"), files);
        fs::create_dir_all(tmp.path().join("sbx")).unwrap();
        let time = |f: &mut dyn FnMut()| {
            let t = std::time::Instant::now();
            f();
            t.elapsed().as_secs_f64()
        };
        let mut n = 0;
        let mut next = || {
            n += 1;
            tmp.path().join(format!("sbx/{n}"))
        };
        let dest = next();
        let build = time(&mut || {
            guard
                .clone_tree_template(&digest, &dest, false, false, 1)
                .unwrap()
                .unwrap();
        });
        println!("{{\"files\":{files},\"strategy\":\"template_build_and_clone\",\"stage_s\":{build:.4}}}");
        for round in 0..rounds {
            for strategy in ["per_file", "template_clone", "template_clone_fresh"] {
                let dest = next();
                let stage = time(&mut || match strategy {
                    "per_file" => anneal_snapshot::tree::materialize_with_freshness(
                        store.cas(),
                        &digest,
                        &dest,
                        false,
                        false,
                    )
                    .unwrap(),
                    _ => {
                        let r = guard
                            .clone_tree_template(
                                &digest,
                                &dest,
                                false,
                                strategy.ends_with("fresh"),
                                1,
                            )
                            .unwrap()
                            .unwrap();
                        assert!(!r.built && !r.rebuilt);
                    }
                });
                let teardown = time(&mut || fs::remove_dir_all(&dest).unwrap());
                println!(
                    "{{\"files\":{files},\"round\":{round},\"strategy\":\"{strategy}\",\"stage_s\":{stage:.4},\"teardown_s\":{teardown:.4}}}"
                );
            }
        }
    }
}
