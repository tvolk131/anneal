//! Offline `load("@alias//…")` of locked, digest-verified external libraries,
//! and load-cache invalidation across library upgrades, reverts and tampering.

use std::fs;
use std::path::Path;

use anneal_loader::libraries::{
    store, LibraryTree, LockedLibrary, LockedOrigin, Lockfile, Version, LOCK_FILE,
};
use anneal_loader::{load_workspace, load_workspace_cached_with_stats, TargetGraph};
use anneal_rules::builtin_rules;

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

fn tree(name: &str, version: &str, deps: &[(&str, &str)], files: &[(&str, &str)]) -> LibraryTree {
    let mut manifest =
        format!("[library]\nname = \"{name}\"\nversion = \"{version}\"\n\n[dependencies]\n");
    for (alias, lib) in deps {
        manifest.push_str(&format!(
            "{alias} = {{ library = \"{lib}\", version = \"*\" }}\n"
        ));
    }
    let mut t = LibraryTree::new();
    t.insert("anneal-library.toml", manifest.into_bytes())
        .unwrap();
    for (path, body) in files {
        t.insert(path, body.as_bytes().to_vec()).unwrap();
    }
    t
}

fn locked(t: &LibraryTree, name: &str, version: &str, deps: &[(&str, &str)]) -> LockedLibrary {
    let version = Version::parse(version).unwrap();
    LockedLibrary {
        name: name.into(),
        origin: LockedOrigin::Index {
            source: "local".into(),
            path: format!("{name}/{version}"),
        },
        version,
        archive: None,
        tree: t.digest(),
        deps: deps
            .iter()
            .map(|(a, l)| ((*a).to_owned(), (*l).to_owned()))
            .collect(),
    }
}

struct Fixture {
    _tmp: tempfile::TempDir,
    root: std::path::PathBuf,
    v1: Lockfile,
    v2: Lockfile,
}

/// web_rules@1 and @2 both depend on shell_kit; the workspace declares `@web` only.
fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let shell = tree(
        "shell_kit",
        "1.0.0",
        &[],
        &[("quote.bzl", "def quote(s):\n    return \"'\" + s + \"'\"\n")],
    );
    let web = |version: &str, suffix: &str| {
        tree(
            "web_rules",
            version,
            &[("shell", "shell_kit")],
            &[
                (
                    "defs.bzl",
                    "load(\"@shell//:quote.bzl\", \"quote\")\n\
                     load(\"//internal:names.bzl\", \"target_name\")\n\
                     def site(name, msg):\n    \
                     genrule(name = target_name(name), outs = [name + \".txt\"], cmd = \"echo \" + quote(msg) + \" > $@\")\n",
                ),
                (
                    "internal/names.bzl",
                    "load(\":suffix.bzl\", \"SUFFIX\")\ndef target_name(n):\n    return n + SUFFIX\n",
                ),
                ("internal/suffix.bzl", &format!("SUFFIX = \"{suffix}\"\n")),
            ],
        )
    };
    let web1 = web("1.0.0", "_v1");
    let web2 = web("2.0.0", "_v2");
    for t in [&shell, &web1, &web2] {
        assert!(store::materialize(&root, t).unwrap());
        assert!(
            !store::materialize(&root, t).unwrap(),
            "second materialize is a no-op"
        );
    }
    let mk = |web_tree: &LibraryTree, version: &str| {
        let mut lock = Lockfile::default();
        lock.roots.insert("web".into(), "web_rules".into());
        lock.libraries.insert(
            "shell_kit".into(),
            locked(&shell, "shell_kit", "1.0.0", &[]),
        );
        lock.libraries.insert(
            "web_rules".into(),
            locked(web_tree, "web_rules", version, &[("shell", "shell_kit")]),
        );
        lock
    };
    let v1 = mk(&web1, "1.0.0");
    let v2 = mk(&web2, "2.0.0");
    write(&root.join(LOCK_FILE), &v1.render());
    write(
        &root.join("macros/local.bzl"),
        "def local(name):\n    filegroup(name = name, srcs = [\"a.txt\"])\n",
    );
    write(
        &root.join("app/BUILD"),
        "load(\"@web//:defs.bzl\", \"site\")\n\
         load(\"//macros:local.bzl\", \"local\")\n\
         site(name = \"hello\", msg = \"hi\")\n\
         local(name = \"plain\")\n",
    );
    write(
        &root.join("other/BUILD"),
        "filegroup(name = \"o\", srcs = [\"o.txt\"])\n",
    );
    Fixture {
        _tmp: tmp,
        root,
        v1,
        v2,
    }
}

fn names(graph: &TargetGraph) -> Vec<String> {
    let mut v: Vec<String> = graph.targets().map(|d| d.label.to_string()).collect();
    v.sort();
    v
}

fn err(root: &Path) -> String {
    load_workspace(root, &builtin_rules())
        .map(|g| panic!("expected an error, loaded {:?}", names(&g)))
        .unwrap_err()
        .to_string()
}

#[test]
fn loads_library_macros_and_keeps_workspace_loads() {
    let f = fixture();
    let graph = load_workspace(&f.root, &builtin_rules()).unwrap();
    assert_eq!(
        names(&graph),
        ["//app:hello_v1", "//app:plain", "//other:o"]
    );
    let hello = graph
        .targets()
        .find(|d| d.label.to_string() == "//app:hello_v1")
        .unwrap();
    let rendered = format!("{:?}", hello.attrs);
    assert!(rendered.contains("echo 'hi' > $@"), "{rendered}");
}

#[test]
fn cache_invalidates_on_upgrade_revert_and_tamper_without_fetching() {
    let f = fixture();
    let registry = builtin_rules();
    let cache = f.root.join(".anneal/local/load-cache");
    let load = || load_workspace_cached_with_stats(&f.root, &registry, &cache);

    let (g, s) = load().unwrap();
    assert_eq!(names(&g)[0], "//app:hello_v1");
    assert_eq!((s.cache_hits, s.cache_misses), (0, 2));
    let (_, s) = load().unwrap();
    assert_eq!((s.cache_hits, s.cache_misses, s.bzl_evals), (2, 0, 0));

    // Upgrade: BUILD is unchanged, only the lock moves. Only //app re-evaluates.
    write(&f.root.join(LOCK_FILE), &f.v2.render());
    let (g, s) = load().unwrap();
    assert_eq!(names(&g)[0], "//app:hello_v2");
    assert_eq!((s.cache_hits, s.cache_misses), (1, 1));

    // Revert (e.g. `git checkout anneal.libraries.lock`): the older tree is
    // still in the content-addressed store, so this works offline.
    write(&f.root.join(LOCK_FILE), &f.v1.render());
    let (g, s) = load().unwrap();
    assert_eq!(names(&g)[0], "//app:hello_v1");
    assert_eq!((s.cache_hits, s.cache_misses), (1, 1));

    // Tamper with a loaded store file behind a warm cache: detected.
    let suffix =
        store::store_path(&f.root, &f.v1.libraries["web_rules"].tree).join("internal/suffix.bzl");
    make_writable(&suffix);
    fs::write(&suffix, "SUFFIX = \"_evil\"\n").unwrap();
    let e = load().unwrap_err().to_string();
    assert!(e.contains("does not match anneal.libraries.lock"), "{e}");
    assert!(e.contains("anneal libraries sync"), "{e}");

    // Restored bytes match what the cache recorded again.
    fs::write(&suffix, "SUFFIX = \"_v1\"\n").unwrap();
    let (_, s) = load().unwrap();
    assert_eq!((s.cache_hits, s.cache_misses), (2, 0));

    // Any evaluation verifies the whole tree: an added file is tampering
    // too, even though no load names it.
    let dir = suffix.parent().unwrap().to_path_buf();
    fs::write(dir.join("extra.bzl"), "X = 1\n").unwrap();
    fs::remove_dir_all(&cache).unwrap();
    assert!(err(&f.root).contains("does not match"));
    fs::remove_file(dir.join("extra.bzl")).unwrap();

    // Missing store: never fetched on load.
    fs::remove_dir_all(f.root.join(".anneal/libraries")).unwrap();
    let e = load().unwrap_err().to_string();
    assert!(e.contains("is not materialized"), "{e}");
    assert!(e.contains("loads never fetch"), "{e}");
    assert!(!f.root.join(".anneal/libraries").exists());
}

#[test]
fn edges_are_owned_by_the_declaring_side() {
    let f = fixture();
    // The workspace cannot reach a transitive dependency.
    write(
        &f.root.join("app/BUILD"),
        "load(\"@shell//:quote.bzl\", \"quote\")\n",
    );
    let e = err(&f.root);
    assert!(
        e.contains("`@shell` is not a library declared by this workspace"),
        "{e}"
    );
    assert!(e.contains("only a dependency of another library"), "{e}");

    // A library cannot reach an alias it did not declare, nor workspace files.
    let mut lock = f.v1.clone();
    let mut evil = tree(
        "evil",
        "1.0.0",
        &[],
        &[
            ("undeclared.bzl", "load(\"@web//:defs.bzl\", \"site\")\n"),
            ("escape.bzl", "load(\"//macros:local.bzl\", \"local\")\n"),
        ],
    );
    evil.insert("README.md", b"x".to_vec()).unwrap();
    store::materialize(&f.root, &evil).unwrap();
    lock.libraries
        .insert("evil".into(), locked(&evil, "evil", "1.0.0", &[]));
    lock.roots.insert("evil".into(), "evil".into());
    write(&f.root.join(LOCK_FILE), &lock.render());
    write(
        &f.root.join("app/BUILD"),
        "load(\"@evil//:undeclared.bzl\", \"site\")\n",
    );
    let e = err(&f.root);
    assert!(e.contains("library `evil@1.0.0` loads `@web`"), "{e}");
    write(
        &f.root.join("app/BUILD"),
        "load(\"@evil//:escape.bzl\", \"local\")\n",
    );
    let e = err(&f.root);
    assert!(
        e.contains("@evil@1.0.0//macros/local.bzl"),
        "resolves inside the library: {e}"
    );
}

#[test]
fn malicious_load_paths_and_locks_fail_closed() {
    let f = fixture();
    for path in [
        "@web//:../escape.bzl",
        "@web//..:defs.bzl",
        "@web///abs:defs.bzl",
        "@../x//:defs.bzl",
        "@web:defs.bzl",
        "@//:defs.bzl",
        "@web//:defs.txt",
    ] {
        write(
            &f.root.join("app/BUILD"),
            &format!("load(\"{path}\", \"site\")\n"),
        );
        let e = err(&f.root);
        assert!(!e.is_empty(), "{path}");
    }

    // A lock edited into a cycle, or pointing at a forged digest, is refused.
    write(
        &f.root.join("app/BUILD"),
        "load(\"@web//:defs.bzl\", \"site\")\nsite(name = \"x\", msg = \"m\")\n",
    );
    let text =
        f.v1.render()
            .replace("deps = []", "deps = [\"back=web_rules\"]");
    write(&f.root.join(LOCK_FILE), &text);
    let e = err(&f.root);
    assert!(e.contains("dependency cycle"), "{e}");
    let forged = f.v1.render().replace(
        &f.v1.libraries["web_rules"].tree.to_string(),
        &format!("sha256:{}", "0".repeat(64)),
    );
    write(&f.root.join(LOCK_FILE), &forged);
    assert!(err(&f.root).contains("is not materialized"));

    // No lock at all.
    fs::remove_file(f.root.join(LOCK_FILE)).unwrap();
    let e = err(&f.root);
    assert!(e.contains("has no anneal.libraries.lock"), "{e}");

    // A symlinked store is refused even if its content would verify.
    write(&f.root.join(LOCK_FILE), &f.v1.render());
    let real = f.root.join("elsewhere");
    fs::rename(f.root.join(".anneal/libraries"), &real).unwrap();
    std::os::unix::fs::symlink(&real, f.root.join(".anneal/libraries")).unwrap();
    let e = err(&f.root);
    assert!(e.contains("symlinks are refused"), "{e}");
}

fn make_writable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
}

#[test]
fn store_files_are_read_only() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture();
    let dir = store::store_path(&f.root, &f.v1.libraries["shell_kit"].tree);
    let mode = fs::metadata(dir.join("quote.bzl"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o444);
}
