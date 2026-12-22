//! Analysis-derived input → target ownership index (`ActionGraph::source_index`):
//! direct reads grouped by workspace-relative path across labels, including a
//! root `cargo_workspace` that reads through a nested `BUILD` package,
//! directory membership for added / deleted files, absence probes, memo hits,
//! dependents expansion and the conservative fallback signal.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anneal_analysis::{ActionGraph, Analyzer};
use anneal_cas::Cas;
use anneal_core::{AxisValues, Configuration, Label, Platform};
use anneal_loader::load_workspace;
use anneal_rules::builtin_rules;

fn host_config() -> Configuration {
    Configuration::new(Platform::new("host", "host"), AxisValues::default())
}

fn label(s: &str) -> Label {
    Label::parse(s).unwrap()
}

fn labels(items: &[&str]) -> BTreeSet<Label> {
    items.iter().map(|s| label(s)).collect()
}

fn write(root: &Path, rel: &str, contents: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn analyze(root: &Path, cas: &Cas, roots: &[&str]) -> ActionGraph {
    let registry = builtin_rules();
    let graph = load_workspace(root, &registry).unwrap();
    let config = host_config();
    let roots: Vec<Label> = roots.iter().map(|s| label(s)).collect();
    Analyzer::new(&graph, &registry, &config, root, cas)
        .analyze_many(&roots)
        .unwrap()
}

/// A root `cargo_workspace` whose walk crosses into `crates/foo`, which has a
/// `BUILD` of its own declaring a filegroup over one of the same files.
fn nested_cargo_fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write(root, "BUILD", "cargo_workspace(name = \"ws\")\n");
    write(
        root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n",
    );
    write(
        root,
        "crates/foo/Cargo.toml",
        "[package]\nname = \"foo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(root, "crates/foo/src/lib.rs", "pub fn f() -> i32 { 1 }\n");
    write(root, "crates/foo/src/extra.rs", "pub fn g() {}\n");
    write(
        root,
        "crates/foo/BUILD",
        "filegroup(name = \"srcs\", srcs = [\"src/lib.rs\"])\n",
    );
    // Ignored by the cargo walk, and a nested standalone workspace.
    write(root, "target/debug/stale.txt", "stale\n");
    write(root, "nested/anneal.toml", "[toolchains]\n");
    write(root, "nested/x.rs", "// separate workspace\n");
    let status = std::process::Command::new("cargo")
        .arg("generate-lockfile")
        .arg("--offline")
        .current_dir(root)
        .status()
        .expect("cargo must be available to set up the fixture");
    assert!(status.success(), "cargo generate-lockfile failed");
    tmp
}

#[test]
fn root_cargo_workspace_owns_sources_under_a_nested_build_package() {
    let tmp = nested_cargo_fixture();
    let root = tmp.path();
    let cas_dir = tempfile::tempdir().unwrap();
    let cas = Cas::open(cas_dir.path().join("cas")).unwrap();
    let graph = analyze(root, &cas, &["//:ws", "//crates/foo:srcs"]);
    let index = graph.source_index();

    // The simple grouped view crosses the nested BUILD boundary.
    let lib = Path::new("crates/foo/src/lib.rs");
    assert_eq!(
        index.readers().get(lib),
        Some(&labels(&["//:ws", "//crates/foo:srcs"])),
    );
    assert_eq!(
        index.readers().get(Path::new("crates/foo/src/extra.rs")),
        Some(&labels(&["//:ws"])),
    );
    // Each target owns its BUILD file; the nested BUILD is also walked by the root.
    assert!(index.readers()[Path::new("BUILD")].contains(&label("//:ws")));
    assert!(index.readers()[Path::new("crates/foo/BUILD")].contains(&label("//crates/foo:srcs")));
    assert!(graph
        .source_reads(&label("//:ws"))
        .unwrap()
        .dirs
        .contains(Path::new("crates/foo/src")));

    let changes = index.owners_of_changes(["crates/foo/src/lib.rs"]);
    assert_eq!(changes.direct, labels(&["//:ws", "//crates/foo:srcs"]));
    assert!(changes.unowned.is_empty() && !changes.requires_full());
    let lib_owners = &changes.by_path[lib];
    assert_eq!(lib_owners.read, labels(&["//:ws", "//crates/foo:srcs"]));

    // Added file in a walked directory, and a whole new crate directory:
    // membership of the root walk only.
    for added in [
        "crates/foo/src/new.rs",
        "crates/bar/src/lib.rs",
        "./crates/bar/",
    ] {
        let owners = index.owners(Path::new(added)).unwrap();
        assert_eq!(owners.read, BTreeSet::new(), "{added}");
        assert_eq!(owners.member, labels(&["//:ws"]), "{added}");
    }

    // Ignored dir and nested standalone workspace are not members.
    for skipped in ["target/debug/new.txt", "nested/y.rs", "nested/x.rs"] {
        let changes = index.owners_of_changes([skipped]);
        assert!(changes.direct.is_empty(), "{skipped}: {changes:?}");
        assert!(changes.unowned.contains(Path::new(skipped)));
    }

    // A deleted directory maps to everything read beneath it.
    let owners = index.owners(Path::new("crates/foo")).unwrap();
    assert_eq!(owners.read, labels(&["//:ws", "//crates/foo:srcs"]));
}

#[test]
fn deleted_file_is_owned_through_directory_membership_after_reanalysis() {
    let tmp = nested_cargo_fixture();
    let root = tmp.path();
    let cas_dir = tempfile::tempdir().unwrap();
    let cas = Cas::open(cas_dir.path().join("cas")).unwrap();

    let before = analyze(root, &cas, &["//:ws"]).source_index();
    assert!(before
        .owners(Path::new("crates/foo/src/extra.rs"))
        .unwrap()
        .read
        .contains(&label("//:ws")));

    std::fs::remove_file(root.join("crates/foo/src/extra.rs")).unwrap();
    let after = analyze(root, &cas, &["//:ws", "//crates/foo:srcs"]).source_index();
    let changes = after.owners_of_changes(["crates/foo/src/extra.rs"]);
    assert_eq!(changes.direct, labels(&["//:ws"]));
    assert_eq!(
        changes.by_path[Path::new("crates/foo/src/extra.rs")].member,
        labels(&["//:ws"])
    );
    assert!(changes.unowned.is_empty());
}

/// Absence probes made by a real rule are indexed: creating the probed path
/// maps back to the prober.
#[test]
fn absence_probes_own_later_created_paths() {
    let tmp = nested_cargo_fixture();
    let root = tmp.path();
    let cas_dir = tempfile::tempdir().unwrap();
    let cas = Cas::open(cas_dir.path().join("cas")).unwrap();
    let graph = analyze(root, &cas, &["//:ws"]);
    let index = graph.source_index();
    let reads = graph.source_reads(&label("//:ws")).unwrap();
    assert!(
        !reads.absent.is_empty(),
        "cargo_workspace analysis probes optional files (e.g. toolchain or config files)"
    );
    for probe in &reads.absent {
        assert!(
            !root.join(probe).exists(),
            "{} recorded absent",
            probe.display()
        );
        let owners = index.owners(probe).unwrap();
        assert!(
            owners.probed.contains(&label("//:ws")),
            "{}",
            probe.display()
        );
        assert!(index.absent_probes()[probe].contains(&label("//:ws")));
    }
}

fn filegroup_fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write(root, "a/in.txt", "a\n");
    write(
        root,
        "a/BUILD",
        "filegroup(name = \"fg\", srcs = [\"in.txt\"])\n",
    );
    write(root, "b/in.txt", "b\n");
    write(
        root,
        "b/BUILD",
        "filegroup(name = \"fg\", srcs = [\"in.txt\"])\n\
         alias(name = \"top\", actual = \"//a:fg\")\n",
    );
    write(root, "docs/readme.md", "docs\n");
    tmp
}

#[test]
fn reads_survive_memo_hits_and_expand_to_dependents() {
    let tmp = filegroup_fixture();
    let root = tmp.path();
    let cas_dir = tempfile::tempdir().unwrap();
    let cas = Cas::open(cas_dir.path().join("cas")).unwrap();
    let registry = builtin_rules();
    let graph = load_workspace(root, &registry).unwrap();
    let config = host_config();
    let analyzer = Analyzer::new(&graph, &registry, &config, root, &cas).with_shared_snapshot();

    analyzer.analyze(&label("//a:fg")).unwrap();
    let evals = analyzer.rule_eval_count();
    let second = analyzer
        .analyze_many(&[label("//b:top"), label("//b:fg")])
        .unwrap();
    assert_eq!(
        analyzer.rule_eval_count(),
        evals + 2,
        "//a:fg must be a memo hit in the second analysis"
    );

    let index = second.source_index();
    assert_eq!(index.readers()[Path::new("a/in.txt")], labels(&["//a:fg"]));
    assert_eq!(index.readers()[Path::new("a/BUILD")], labels(&["//a:fg"]));
    assert_eq!(
        index.readers()[Path::new("b/BUILD")],
        labels(&["//b:fg", "//b:top"])
    );

    let changes = index.owners_of_changes(["a/in.txt", "docs/readme.md"]);
    assert_eq!(changes.direct, labels(&["//a:fg"]));
    assert_eq!(changes.affected, labels(&["//a:fg", "//b:top"]));
    assert_eq!(
        changes.unowned,
        [PathBuf::from("docs/readme.md")].into_iter().collect()
    );
    assert!(!changes.requires_full());
}

#[test]
fn graph_inputs_and_unclean_paths_require_a_full_run() {
    let tmp = filegroup_fixture();
    let root = tmp.path();
    let cas_dir = tempfile::tempdir().unwrap();
    let cas = Cas::open(cas_dir.path().join("cas")).unwrap();
    let index = analyze(root, &cas, &["//b:top", "//b:fg"]).source_index();

    // An owned BUILD file is attributed by reads, not a fallback.
    let owned_build = index.owners_of_changes(["b/BUILD"]);
    assert!(!owned_build.requires_full());
    assert_eq!(owned_build.direct, labels(&["//b:fg", "//b:top"]));

    for path in [
        "anneal.toml",
        "tools/defs.bzl",
        "anneal.libraries.lock",
        "c/BUILD",
        "../outside.txt",
        "/abs/path",
    ] {
        let changes = index.owners_of_changes([path]);
        assert!(changes.requires_full(), "{path}: {changes:?}");
    }
    // A nested anneal.toml is a separate workspace, not a graph input here.
    assert!(!index.owners_of_changes(["sub/anneal.toml"]).requires_full());
}
