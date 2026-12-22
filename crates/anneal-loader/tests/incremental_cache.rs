//! Correctness tests for the content-verified persistent `BUILD`/`.bzl` load cache
//! and shared `.bzl` evaluation session.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use anneal_core::Label;
use anneal_loader::{
    load_closure, load_closure_cached_with_stats, load_closure_with_stats, load_package,
    load_workspace, load_workspace_cached, load_workspace_cached_with_stats,
    load_workspace_with_stats,
};
use anneal_rules::builtin_rules;

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

/// Overwrite `path` with `new_contents` while restoring its previous mtime so
/// tests verify content-digest invalidation rather than mtime luck.
fn write_preserving_mtime(path: &Path, new_contents: &str) {
    let orig_mtime = fs::metadata(path).unwrap().modified().unwrap();
    fs::write(path, new_contents).unwrap();
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(orig_mtime).unwrap();
}

#[test]
fn warm_load_hits_cache_and_shares_bzl_evals() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let cache_dir = root.join(".anneal/local/load-cache");

    write(&root.join("helpers.bzl"), "TAG = \"v1\"\n");
    write(
        &root.join("macros.bzl"),
        r#"
load("//:helpers.bzl", "TAG")

def make_rule(name):
    genrule(name = name, outs = [name + ".out"], cmd = "echo " + TAG + " > " + name + ".out")
"#,
    );
    for i in 0..15 {
        write(
            &root.join(format!("pkg_{i:02}/BUILD")),
            &format!("load(\"//:macros.bzl\", \"make_rule\")\nmake_rule(name = \"t{i:02}\")\n"),
        );
    }
    write(
        &root.join("standalone/BUILD"),
        "filegroup(name = \"s\", srcs = [\"a.txt\"])\n",
    );

    let registry = builtin_rules();

    // Cold load: all 16 packages miss, but the 2 shared `.bzl` files evaluate once each.
    let (g1, s1) = load_workspace_cached_with_stats(root, &registry, &cache_dir).unwrap();
    assert_eq!(g1.len(), 16);
    assert_eq!(s1.cache_hits, 0);
    assert_eq!(s1.cache_misses, 16);
    assert_eq!(s1.bzl_evals, 2);

    let cache_file = cache_dir.join("v1.bin");
    assert!(cache_file.is_file());
    let first_mtime = fs::metadata(&cache_file).unwrap().modified().unwrap();

    // Warm load: all 16 packages hit, 0 Starlark evals, cache file not rewritten.
    let (g2, s2) = load_workspace_cached_with_stats(root, &registry, &cache_dir).unwrap();
    assert_eq!(g2.len(), 16);
    assert_eq!(s2.cache_hits, 16);
    assert_eq!(s2.cache_misses, 0);
    assert_eq!(s2.bzl_evals, 0);
    assert_eq!(
        fs::metadata(&cache_file).unwrap().modified().unwrap(),
        first_mtime
    );

    // Read-only load reuses the populated cache without writing.
    let (g3, s3) = load_workspace_with_stats(root, &registry).unwrap();
    assert_eq!(g3.len(), 16);
    assert_eq!(s3.cache_hits, 16);
    assert_eq!(s3.cache_misses, 0);
    assert_eq!(s3.bzl_evals, 0);
}

#[test]
fn invalidates_on_same_length_same_mtime_build_and_transitive_bzl_edits() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let cache_dir = root.join(".anneal/local/load-cache");

    write(&root.join("helpers.bzl"), "TAG = \"aaaa\"\n");
    write(
        &root.join("macros.bzl"),
        r#"
load("//:helpers.bzl", "TAG")

def make_rule(name, suffix):
    genrule(name = name, outs = [name + ".out"], cmd = "echo " + TAG + "_" + suffix + " > out")
"#,
    );
    write(
        &root.join("p1/BUILD"),
        "load(\"//:macros.bzl\", \"make_rule\")\nmake_rule(name = \"t\", suffix = \"1111\")\n",
    );
    write(
        &root.join("p2/BUILD"),
        "load(\"//:macros.bzl\", \"make_rule\")\nmake_rule(name = \"t\", suffix = \"2222\")\n",
    );
    write(
        &root.join("independent/BUILD"),
        "genrule(name = \"ind\", outs = [\"o\"], cmd = \"echo ok > o\")\n",
    );

    let registry = builtin_rules();
    let _ = load_workspace_cached_with_stats(root, &registry, &cache_dir).unwrap();

    // 1. Same-length, same-mtime edit to p1/BUILD: only p1 misses.
    write_preserving_mtime(
        &root.join("p1/BUILD"),
        "load(\"//:macros.bzl\", \"make_rule\")\nmake_rule(name = \"t\", suffix = \"9999\")\n",
    );
    let (g, s) = load_workspace_cached_with_stats(root, &registry, &cache_dir).unwrap();
    assert_eq!(s.cache_hits, 2);
    assert_eq!(s.cache_misses, 1);
    assert_eq!(
        g.get(&Label::parse("//p1:t").unwrap())
            .unwrap()
            .attrs
            .string("cmd")
            .unwrap(),
        "echo aaaa_9999 > out"
    );

    // 2. Same-length, same-mtime edit to transitive helpers.bzl: p1 and p2 miss, independent hits!
    write_preserving_mtime(&root.join("helpers.bzl"), "TAG = \"zzzz\"\n");
    let (g, s) = load_workspace_cached_with_stats(root, &registry, &cache_dir).unwrap();
    assert_eq!(s.cache_hits, 1, "independent package must still hit cache");
    assert_eq!(s.cache_misses, 2, "both transitive dependents must miss");
    assert_eq!(s.bzl_evals, 2);
    assert_eq!(
        g.get(&Label::parse("//p1:t").unwrap())
            .unwrap()
            .attrs
            .string("cmd")
            .unwrap(),
        "echo zzzz_9999 > out"
    );
    assert_eq!(
        g.get(&Label::parse("//p2:t").unwrap())
            .unwrap()
            .attrs
            .string("cmd")
            .unwrap(),
        "echo zzzz_2222 > out"
    );

    // 3. Deleting transitive helpers.bzl misses and reports the Starlark load error.
    fs::remove_file(root.join("helpers.bzl")).unwrap();
    let err = load_workspace_cached(root, &registry, &cache_dir).unwrap_err();
    assert!(
        err.to_string().contains("helpers.bzl"),
        "expected missing helpers.bzl error, got: {err}"
    );
}

#[test]
fn graph_changes_build_anneal_renames_and_boundaries_invalidate_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let cache_dir = root.join(".anneal/local/load-cache");
    let registry = builtin_rules();

    let body = "filegroup(name = \"a\", srcs = [\"x.txt\"])\n";
    write(&root.join("pkg/BUILD"), body);
    write(&root.join("sub/BUILD"), body);

    let (g, _) = load_workspace_cached_with_stats(root, &registry, &cache_dir).unwrap();
    assert_eq!(g.len(), 2);
    assert_eq!(g.build_file("pkg"), Some("pkg/BUILD"));

    // Rename pkg/BUILD -> pkg/BUILD.anneal with identical contents: must miss and update build_file.
    fs::rename(root.join("pkg/BUILD"), root.join("pkg/BUILD.anneal")).unwrap();
    let (g, s) = load_workspace_cached_with_stats(root, &registry, &cache_dir).unwrap();
    assert_eq!(s.cache_hits, 1);
    assert_eq!(s.cache_misses, 1);
    assert_eq!(g.build_file("pkg"), Some("pkg/BUILD.anneal"));

    // Adding BOTH BUILD and BUILD.anneal must still be rejected as ambiguous.
    write(&root.join("pkg/BUILD"), body);
    let err = load_workspace_cached(root, &registry, &cache_dir).unwrap_err();
    assert!(err.to_string().contains("ambiguous"), "{err}");
    fs::remove_file(root.join("pkg/BUILD")).unwrap();

    // Adding a new package is discovered while existing packages hit cache.
    write(&root.join("added/BUILD"), body);
    let (g, s) = load_workspace_cached_with_stats(root, &registry, &cache_dir).unwrap();
    assert_eq!(g.len(), 3);
    assert_eq!(s.cache_hits, 2);
    assert_eq!(s.cache_misses, 1);

    // Adding nested anneal.toml hides sub/BUILD.
    write(&root.join("sub/anneal.toml"), "[toolchains]\n");
    let (g, _) = load_workspace_cached_with_stats(root, &registry, &cache_dir).unwrap();
    assert_eq!(g.len(), 2);
    assert!(g.get(&Label::parse("//sub:a").unwrap()).is_none());

    // Replacing added/BUILD with a symlink hides it from workspace discovery.
    fs::remove_file(root.join("added/BUILD")).unwrap();
    symlink(root.join("pkg/BUILD.anneal"), root.join("added/BUILD")).unwrap();
    let (g, _) = load_workspace_cached_with_stats(root, &registry, &cache_dir).unwrap();
    assert_eq!(g.len(), 1);
    assert!(g.get(&Label::parse("//added:a").unwrap()).is_none());
}

#[test]
fn corrupt_relocated_and_symlinked_cache_degrades_safely() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("ws1");
    let cache_dir = root.join(".anneal/local/load-cache");
    let registry = builtin_rules();

    write(
        &root.join("macros.bzl"),
        "def mk(name):\n    filegroup(name = name, srcs = [\"a.txt\"])\n",
    );
    write(
        &root.join("pkg/BUILD"),
        "load(\"//:macros.bzl\", \"mk\")\nmk(name = \"t\")\n",
    );
    let _ = load_workspace_cached(root.as_path(), &registry, &cache_dir).unwrap();

    // 1. Corrupt cache file degrades cleanly to live evaluation.
    let cache_file = cache_dir.join("v1.bin");
    let mut corrupt = fs::read(&cache_file).unwrap();
    let last = corrupt.len() - 1;
    corrupt[last] ^= 0xFF;
    fs::write(&cache_file, &corrupt).unwrap();
    let (g, s) = load_workspace_with_stats(&root, &registry).unwrap();
    assert_eq!(g.len(), 1);
    assert_eq!(s.cache_hits, 0);
    assert_eq!(s.cache_misses, 1);

    // Heal cache in ws1, then copy entire ws1 (including .anneal) to ws2.
    let _ = load_workspace_cached(&root, &registry, &cache_dir).unwrap();
    let ws2 = tmp.path().join("ws2");
    write(
        &ws2.join("macros.bzl"),
        &fs::read_to_string(root.join("macros.bzl")).unwrap(),
    );
    write(
        &ws2.join("pkg/BUILD"),
        &fs::read_to_string(root.join("pkg/BUILD")).unwrap(),
    );
    fs::create_dir_all(ws2.join(".anneal/local/load-cache")).unwrap();
    fs::copy(&cache_file, ws2.join(".anneal/local/load-cache/v1.bin")).unwrap();

    // 2. Relocated workspace must NOT reuse ws1's cached locations.
    let (g2, s2) = load_workspace_with_stats(&ws2, &registry).unwrap();
    assert_eq!(s2.cache_hits, 0);
    assert_eq!(s2.cache_misses, 1);
    let loc = g2
        .get(&Label::parse("//pkg:t").unwrap())
        .unwrap()
        .location
        .as_deref()
        .unwrap();
    assert!(
        loc.contains("ws2") && !loc.contains("ws1"),
        "relocated workspace leaked old location: {loc}"
    );

    // 3. Symlinked cache_dir refuses to write outside target boundary.
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    let sym_cache = tmp.path().join("sym-load-cache");
    symlink(&outside, &sym_cache).unwrap();
    let g3 = load_workspace_cached(&ws2, &registry, &sym_cache).unwrap();
    assert_eq!(g3.len(), 1);
    assert!(
        !outside.join("v1.bin").exists(),
        "cache flush must never follow a symlinked cache_dir"
    );
}

#[test]
fn read_only_loads_perform_zero_writes_and_closure_cache_merges() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let registry = builtin_rules();

    write(
        &root.join("a/BUILD"),
        "filegroup(name = \"a\", srcs = [\"a.txt\"])\n",
    );
    write(
        &root.join("b/BUILD"),
        "filegroup(name = \"b\", srcs = [\"b.txt\"])\n",
    );

    // Read-only loads on a fresh workspace must never create `.anneal`.
    assert_eq!(load_package(root, "a", &registry).unwrap().len(), 1);
    assert_eq!(
        load_closure(root, &Label::parse("//a:a").unwrap(), &registry)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(load_workspace(root, &registry).unwrap().len(), 2);
    assert!(
        !root.join(".anneal").exists(),
        "read-only load APIs must never create .anneal/"
    );

    // Populate closure cache incrementally: first //a:a, then //b:b.
    let cache_dir = root.join(".anneal/local/load-cache");
    let (_, sa) = load_closure_cached_with_stats(
        root,
        &Label::parse("//a:a").unwrap(),
        &registry,
        &cache_dir,
    )
    .unwrap();
    assert_eq!(sa.cache_misses, 1);

    let (_, sb) = load_closure_cached_with_stats(
        root,
        &Label::parse("//b:b").unwrap(),
        &registry,
        &cache_dir,
    )
    .unwrap();
    assert_eq!(sb.cache_misses, 1);

    // Both closures now hit without evicting each other.
    let (_, sa2) =
        load_closure_with_stats(root, &Label::parse("//a:a").unwrap(), &registry).unwrap();
    assert_eq!(sa2.cache_hits, 1);
    let (_, sb2) =
        load_closure_with_stats(root, &Label::parse("//b:b").unwrap(), &registry).unwrap();
    assert_eq!(sb2.cache_hits, 1);

    // Edit a/BUILD, then call read-only load_workspace: sees edit, does NOT mutate v1.bin.
    let cache_file = cache_dir.join("v1.bin");
    let before_bytes = fs::read(&cache_file).unwrap();
    write(
        &root.join("a/BUILD"),
        "filegroup(name = \"a2\", srcs = [\"a.txt\"])\n",
    );
    let (g, s) = load_workspace_with_stats(root, &registry).unwrap();
    assert!(g.get(&Label::parse("//a:a2").unwrap()).is_some());
    assert_eq!(s.cache_hits, 1);
    assert_eq!(s.cache_misses, 1);
    assert_eq!(
        fs::read(&cache_file).unwrap(),
        before_bytes,
        "read-only load must not modify v1.bin"
    );
}

#[test]
fn redirected_cache_parent_cannot_supply_or_receive_workspace_entries() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let cache = root.join(".anneal/local/load-cache");
    let outside = tmp.path().join("outside");
    let registry = builtin_rules();
    write(&root.join("BUILD"), "filegroup(name='old', srcs=[])\n");
    load_workspace_cached(&root, &registry, &cache).unwrap();
    let bytes = fs::read(cache.join("v1.bin")).unwrap();
    fs::rename(root.join(".anneal/local"), &outside).unwrap();
    symlink(&outside, root.join(".anneal/local")).unwrap();

    let (_, stats) = load_workspace_with_stats(&root, &registry).unwrap();
    assert_eq!(stats.cache_hits, 0);
    write(&root.join("BUILD"), "filegroup(name='new', srcs=[])\n");
    let graph = load_workspace_cached(&root, &registry, &cache).unwrap();
    assert!(graph.get(&Label::parse("//:new").unwrap()).is_some());
    assert_eq!(bytes, fs::read(outside.join("load-cache/v1.bin")).unwrap());
}
