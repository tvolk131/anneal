//! Regression tests for centralized `BUILD` / `BUILD.anneal` package resolution,
//! ambiguity rejection, diagnostic paths, and case-insensitive `build/` coexistence.

use std::fs;
use std::os::unix::fs::symlink;

use anneal_core::Label;
use anneal_loader::{
    inspect_build_file, load_closure, load_package, load_workspace, BuildFileResolution,
};
use anneal_rules::builtin_rules;

fn write(path: std::path::PathBuf, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

#[test]
fn loads_build_and_build_anneal_across_package_closure_and_workspace() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    // Root uses BUILD.anneal alongside an existing `build/` directory.
    fs::create_dir_all(root.join("build")).unwrap();
    write(
        root.join("BUILD.anneal"),
        "genrule(name = \"top\", deps = [\"//lib:lib\", \"//alt:alt\"], outs = [\"t\"], cmd = \"true\")\n",
    );
    // Conventional BUILD subpackage.
    write(
        root.join("lib/BUILD"),
        "genrule(name = \"lib\", outs = [\"l\"], cmd = \"true\")\n",
    );
    // Alternative BUILD.anneal subpackage alongside a `build/` dir.
    fs::create_dir_all(root.join("alt/build")).unwrap();
    write(
        root.join("alt/BUILD.anneal"),
        "genrule(name = \"alt\", deps = [\"//lib:lib\"], outs = [\"a\"], cmd = \"true\")\n",
    );

    let registry = builtin_rules();

    let pkg = load_package(root, "alt", &registry).unwrap();
    assert_eq!(pkg.build_file("alt"), Some("alt/BUILD.anneal"));
    assert!(pkg.get(&Label::parse("//alt:alt").unwrap()).is_some());

    let closure = load_closure(root, &Label::parse("//:top").unwrap(), &registry).unwrap();
    assert_eq!(closure.len(), 3);
    assert_eq!(closure.build_file(""), Some("BUILD.anneal"));
    assert_eq!(closure.build_file("lib"), Some("lib/BUILD"));
    assert_eq!(closure.build_file("alt"), Some("alt/BUILD.anneal"));

    let ws = load_workspace(root, &registry).unwrap();
    assert_eq!(ws.len(), 3);
    assert_eq!(ws.build_file(""), Some("BUILD.anneal"));
    assert_eq!(ws.build_file("lib"), Some("lib/BUILD"));
    assert_eq!(ws.build_file("alt"), Some("alt/BUILD.anneal"));
}

#[test]
fn diagnostics_report_actual_build_anneal_filename() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    write(root.join("BUILD.anneal"), "genrule(name = \"bad\")\n");
    let root_err = load_package(root, "", &builtin_rules()).unwrap_err();
    let root_loc = root_err.location().expect("root error should be located");
    assert!(
        root_loc.starts_with("BUILD.anneal:"),
        "expected BUILD.anneal location, got: {root_loc}"
    );

    write(
        root.join("sub/BUILD.anneal"),
        "genrule(name = \"bad\", outs = [\"a\"])\n",
    );
    let sub_err = load_package(root, "sub", &builtin_rules()).unwrap_err();
    let sub_loc = sub_err.location().expect("sub error should be located");
    assert!(
        sub_loc.starts_with("sub/BUILD.anneal:"),
        "expected sub/BUILD.anneal location, got: {sub_loc}"
    );
}

#[test]
fn rejects_ambiguous_dual_regular_declarations() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    write(
        root.join("pkg/BUILD"),
        "filegroup(name = \"a\", srcs = [])\n",
    );
    write(
        root.join("pkg/BUILD.anneal"),
        "filegroup(name = \"b\", srcs = [])\n",
    );

    assert_eq!(
        inspect_build_file(&root.join("pkg")).unwrap(),
        BuildFileResolution::Ambiguous
    );

    let registry = builtin_rules();
    let pkg_err = load_package(root, "pkg", &registry).unwrap_err();
    let msg = pkg_err.to_string();
    assert!(
        msg.contains("ambiguous") && msg.contains("pkg/BUILD") && msg.contains("pkg/BUILD.anneal"),
        "expected helpful ambiguity error, got: {msg}"
    );

    let ws_err = load_workspace(root, &registry).unwrap_err();
    assert!(
        ws_err.to_string().contains("pkg/BUILD") && ws_err.to_string().contains("pkg/BUILD.anneal"),
        "expected workspace ambiguity error, got: {ws_err}"
    );

    // Root-level ambiguity is also rejected cleanly.
    let root_tmp = tempfile::tempdir().unwrap();
    write(
        root_tmp.path().join("BUILD"),
        "filegroup(name = \"a\", srcs = [])\n",
    );
    write(
        root_tmp.path().join("BUILD.anneal"),
        "filegroup(name = \"b\", srcs = [])\n",
    );
    let err = load_package(root_tmp.path(), "", &registry).unwrap_err();
    assert!(
        err.to_string().contains("BUILD") && err.to_string().contains("BUILD.anneal"),
        "expected root ambiguity error, got: {err}"
    );
}

#[test]
fn distinguishes_build_dirs_lowercase_files_and_symlinks_without_writes() {
    let registry = builtin_rules();

    // 1. Directory named `BUILD/` alongside regular `BUILD.anneal` is unambiguous.
    let dir_build = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir_build.path().join("BUILD")).unwrap();
    write(
        dir_build.path().join("BUILD.anneal"),
        "filegroup(name = \"ok\", srcs = [])\n",
    );
    assert_eq!(
        inspect_build_file(dir_build.path()).unwrap(),
        BuildFileResolution::Found("BUILD.anneal")
    );
    let g = load_workspace(dir_build.path(), &registry).unwrap();
    assert_eq!(g.len(), 1);
    assert_eq!(g.build_file(""), Some("BUILD.anneal"));

    // 2. Lowercase regular file `build` is never misread as `BUILD` (even on macOS).
    let lower_only = tempfile::tempdir().unwrap();
    write(lower_only.path().join("build"), "#!/bin/sh\necho hi\n");
    assert_eq!(
        inspect_build_file(lower_only.path()).unwrap(),
        BuildFileResolution::None
    );
    assert!(load_workspace(lower_only.path(), &registry)
        .unwrap()
        .is_empty());
    assert!(load_package(lower_only.path(), "", &registry).is_err());

    // 3. Lowercase regular file `build` alongside `BUILD.anneal` loads `BUILD.anneal`.
    write(
        lower_only.path().join("BUILD.anneal"),
        "filegroup(name = \"ok\", srcs = [])\n",
    );
    assert_eq!(
        inspect_build_file(lower_only.path()).unwrap(),
        BuildFileResolution::Found("BUILD.anneal")
    );
    let g = load_workspace(lower_only.path(), &registry).unwrap();
    assert_eq!(g.len(), 1);

    // 4. Dangling symlink `BUILD` alongside regular `BUILD.anneal` is not a dual regular declaration.
    let sym = tempfile::tempdir().unwrap();
    symlink(sym.path().join("does-not-exist"), sym.path().join("BUILD")).unwrap();
    write(
        sym.path().join("BUILD.anneal"),
        "filegroup(name = \"ok\", srcs = [])\n",
    );
    assert_eq!(
        inspect_build_file(sym.path()).unwrap(),
        BuildFileResolution::Found("BUILD.anneal")
    );
    let g = load_workspace(sym.path(), &registry).unwrap();
    assert_eq!(g.len(), 1);

    // 5. CMake build directory (`CMakeCache.txt`) is not descended into by `load_workspace`.
    let cmake = tempfile::tempdir().unwrap();
    write(
        cmake.path().join("BUILD.anneal"),
        "filegroup(name = \"root\", srcs = [])\n",
    );
    write(
        cmake.path().join("build/CMakeCache.txt"),
        "CMAKE_PROJECT_NAME:STATIC=demo\n",
    );
    write(
        cmake.path().join("build/_deps/third_party/BUILD"),
        "not valid starlark (\n",
    );
    let g = load_workspace(cmake.path(), &registry).unwrap();
    assert_eq!(g.len(), 1);
    assert!(g.get(&Label::parse("//:root").unwrap()).is_some());
}
