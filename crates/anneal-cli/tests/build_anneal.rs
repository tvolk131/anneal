//! End-to-end CLI regression tests for `BUILD.anneal` support, dual-declaration
//! rejection, case-insensitive `build/` coexistence, CMake / `.gitignore` setup
//! guidance, and read-only discovery reporting.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

fn anneal(root: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
    cmd.env("ANNEAL_STORE_DIR", "local")
        .env_remove("ANNEAL_REMOTE_CACHE");
    if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none() {
        cmd.env("ANNEAL_HOST_TOOLCHAINS", "1");
    }
    cmd.arg("--workspace-root")
        .arg(root)
        .args(args)
        .output()
        .expect("run anneal")
}

fn ok(root: &Path, args: &[&str]) -> String {
    let out = anneal(root, args);
    assert!(
        out.status.success(),
        "{args:?} failed (code {:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8(out.stdout).unwrap()
}

fn ok_json(root: &Path, args: &[&str]) -> Value {
    let raw = ok(root, args);
    let val: Value =
        serde_json::from_str(&raw).unwrap_or_else(|e| panic!("invalid JSON ({e}):\n{raw}"));
    assert_eq!(val["version"], 1, "{val}");
    assert_eq!(val["ok"], true, "{val}");
    val
}

fn write_file(root: &Path, rel: &str, contents: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

fn strings(val: &Value) -> Vec<String> {
    val.as_array()
        .expect("expected JSON array")
        .iter()
        .map(|v| v.as_str().expect("expected JSON string").to_owned())
        .collect()
}

#[test]
fn init_guides_cmake_and_gitignore_repos_toward_build_anneal_without_writing_on_dry_run() {
    // Reproduces the cmark layout from docs/benchmarks/agent-polyglot.md:
    // top-level CMakeLists.txt, child src/CMakeLists.txt (add_subdirectory),
    // and `.gitignore` containing `build` (which ignores `BUILD` on macOS).
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write_file(
        root,
        "CMakeLists.txt",
        "cmake_minimum_required(VERSION 3.10)\nproject(cmark VERSION 0.31.1)\nadd_subdirectory(src)\n",
    );
    write_file(
        root,
        "src/CMakeLists.txt",
        "add_library(cmark STATIC a.c)\n",
    );
    write_file(root, ".gitignore", "build\n");

    let dry = ok(root, &["init", "--dry-run"]);
    assert!(dry.contains("CMakeLists.txt"), "{dry}");
    assert!(dry.contains(".gitignore"), "{dry}");
    assert!(dry.contains("BUILD.anneal"), "{dry}");
    // Child add_subdirectory CMakeLists.txt should not emit redundant noise.
    assert!(!dry.contains("src/BUILD.anneal"), "{dry}");
    // Dry-run must not write any files.
    assert!(!root.join("anneal.toml").exists());
    assert!(!root.join("BUILD").exists());
    assert!(!root.join("BUILD.anneal").exists());
    assert!(!root.join(".anneal").exists());

    let real = ok(root, &["init"]);
    assert!(real.contains("BUILD.anneal"), "{real}");
    assert!(root.join("anneal.toml").is_file());
    assert!(!root.join("BUILD").exists());
}

#[test]
fn init_prefers_build_anneal_on_cmake_build_dir_or_gitignore_and_keeps_default_otherwise() {
    // 1. CMakeLists.txt + Cargo.toml (even before `build/` exists) -> scaffolds BUILD.anneal.
    let cmake_ws = tempfile::tempdir().unwrap();
    write_file(
        cmake_ws.path(),
        "CMakeLists.txt",
        "cmake_minimum_required(VERSION 3.16)\nproject(hybrid)\n",
    );
    write_file(
        cmake_ws.path(),
        "Cargo.toml",
        "[package]\nname = \"hybrid\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(cmake_ws.path(), "src/lib.rs", "pub fn x() {}\n");

    let dry = ok(cmake_ws.path(), &["init", "--dry-run"]);
    assert!(dry.contains("would create  BUILD.anneal"), "{dry}");
    assert!(dry.contains("CMakeLists.txt"), "{dry}");
    assert!(!cmake_ws.path().join("BUILD.anneal").exists());

    let real = ok(cmake_ws.path(), &["init"]);
    assert!(real.contains("created  BUILD.anneal"), "{real}");
    assert!(real.contains("init ok"), "{real}");
    assert!(cmake_ws.path().join("BUILD.anneal").is_file());
    assert!(!cmake_ws.path().join("BUILD").exists());

    let desc = ok_json(cmake_ws.path(), &["describe", "--json"]);
    assert_eq!(desc["descriptions"][0]["build_file"], "BUILD.anneal");
    assert!(!cmake_ws.path().join(".anneal").exists());

    // Re-running init preserves existing BUILD.anneal without creating BUILD.
    let again = ok(cmake_ws.path(), &["init"]);
    assert!(
        again.contains("skipped  BUILD.anneal (already exists)"),
        "{again}"
    );
    assert!(!cmake_ws.path().join("BUILD").exists());

    // 2. Existing `build/` directory + Nickel config -> scaffolds BUILD.anneal, keeps `build/`.
    let dir_ws = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir_ws.path().join("build")).unwrap();
    write_file(
        dir_ws.path(),
        "build/CMakeCache.txt",
        "CMAKE_PROJECT_NAME:STATIC=x\n",
    );
    write_file(dir_ws.path(), "cfg.ncl", "{ ok = true }\n");

    let out = ok(dir_ws.path(), &["init"]);
    assert!(out.contains("created  BUILD.anneal"), "{out}");
    assert!(out.contains("existing `build/`"), "{out}");
    assert!(dir_ws.path().join("BUILD.anneal").is_file());
    assert!(dir_ws.path().join("build").is_dir());

    // 3. `.gitignore` with `build/` -> prefers BUILD.anneal; negated `!BUILD` keeps BUILD.
    let gi_ws = tempfile::tempdir().unwrap();
    write_file(gi_ws.path(), ".gitignore", "/build/\n");
    write_file(gi_ws.path(), "cfg.ncl", "{ ok = true }\n");
    let gi_out = ok(gi_ws.path(), &["init"]);
    assert!(gi_out.contains("created  BUILD.anneal"), "{gi_out}");
    assert!(gi_ws.path().join("BUILD.anneal").is_file());

    let negated_ws = tempfile::tempdir().unwrap();
    write_file(negated_ws.path(), ".gitignore", "build\n!BUILD\n");
    write_file(negated_ws.path(), "cfg.ncl", "{ ok = true }\n");
    let neg_out = ok(negated_ws.path(), &["init"]);
    assert!(neg_out.contains("created  BUILD"), "{neg_out}");
    assert!(negated_ws.path().join("BUILD").is_file());
    assert!(!negated_ws.path().join("BUILD.anneal").exists());

    // 4. Existing `BUILD` alongside `CMakeLists.txt` is preserved with a rename warning.
    let warn_ws = tempfile::tempdir().unwrap();
    write_file(
        warn_ws.path(),
        "CMakeLists.txt",
        "cmake_minimum_required(VERSION 3.16)\nproject(warn)\n",
    );
    write_file(
        warn_ws.path(),
        "BUILD",
        "filegroup(name = \"keep\", srcs = [])\n",
    );
    let warn_out = ok(warn_ws.path(), &["init", "--dry-run"]);
    assert!(
        warn_out.contains("consider renaming `BUILD` to `BUILD.anneal`"),
        "{warn_out}"
    );
    assert!(warn_ws.path().join("BUILD").is_file());
    assert!(!warn_ws.path().join("BUILD.anneal").exists());

    // 5. `--only sub` scaffolds `sub/BUILD.anneal` when `sub` is a standalone CMake project.
    let only_ws = tempfile::tempdir().unwrap();
    write_file(
        only_ws.path(),
        "sub/CMakeLists.txt",
        "cmake_minimum_required(VERSION 3.16)\nproject(sub)\n",
    );
    write_file(only_ws.path(), "sub/cfg.ncl", "{ ok = true }\n");
    write_file(only_ws.path(), "other/cfg.ncl", "{ ok = true }\n");
    let only_out = ok(only_ws.path(), &["init", "--only", "sub"]);
    assert!(only_out.contains("created  sub/BUILD.anneal"), "{only_out}");
    assert!(only_ws.path().join("sub/BUILD.anneal").is_file());
    assert!(!only_ws.path().join("sub/BUILD").exists());
    assert!(!only_ws.path().join("other/BUILD").exists());
}

#[test]
fn discovery_and_build_support_mixed_build_and_build_anneal_alongside_build_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    // Root uses BUILD.anneal while a CMake `build/` directory sits right next to it.
    fs::create_dir_all(root.join("build")).unwrap();
    write_file(
        root,
        "build/CMakeCache.txt",
        "CMAKE_PROJECT_NAME:STATIC=demo\n",
    );
    write_file(
        root,
        "BUILD.anneal",
        r#"
genrule(
    name = "root_gen",
    deps = ["//lib:lib"],
    outs = ["out.txt"],
    cmd = "printf ok > $(OUTS)",
    deterministic = True,
)
command_test(name = "root_test", deps = ["//:root_gen"], cmd = "true")
"#,
    );
    // Conventional BUILD subpackage.
    write_file(
        root,
        "lib/BUILD",
        "genrule(name = \"lib\", outs = [\"l.txt\"], cmd = \"printf l > $(OUTS)\", deterministic = True)\n",
    );
    // Empty BUILD.anneal subpackage with its own `build/` directory.
    fs::create_dir_all(root.join("empty_alt/build")).unwrap();
    write_file(root, "empty_alt/BUILD.anneal", "# placeholder\n");
    // Directory with only a `build/` dir and no build file should be owned by root.
    fs::create_dir_all(root.join("plain/build")).unwrap();
    write_file(root, "plain/file.c", "int main(void) { return 0; }\n");

    let desc = ok_json(root, &["describe", "--json"]);
    assert_eq!(
        strings(&desc["targets"]),
        vec!["//:root_gen", "//:root_test", "//lib:lib"]
    );
    let root_desc = desc["descriptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["target"] == "//:root_gen")
        .unwrap();
    assert_eq!(root_desc["build_file"], "BUILD.anneal");
    let lib_desc = desc["descriptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["target"] == "//lib:lib")
        .unwrap();
    assert_eq!(lib_desc["build_file"], "lib/BUILD");

    let root_human = ok(root, &["describe", "//:root_gen"]);
    assert!(root_human.contains("(BUILD.anneal)"), "{root_human}");

    let own_plain = ok_json(root, &["owners", "plain/file.c", "--json"]);
    assert_eq!(own_plain["owned"], true);
    assert_eq!(own_plain["package"], "//");
    assert_eq!(own_plain["build_file"], "BUILD.anneal");

    let own_build_file = ok_json(root, &["owners", "BUILD.anneal", "--json"]);
    assert_eq!(own_build_file["owned"], true);
    assert_eq!(own_build_file["package"], "//");
    assert_eq!(own_build_file["build_file"], "BUILD.anneal");

    let own_empty_alt = ok_json(root, &["owners", "empty_alt", "--json"]);
    assert_eq!(own_empty_alt["owned"], true);
    assert_eq!(own_empty_alt["package"], "//empty_alt");
    assert_eq!(own_empty_alt["build_file"], "empty_alt/BUILD.anneal");

    let tests_for = ok_json(root, &["tests-for", "lib/src.c", "--json"]);
    assert_eq!(strings(&tests_for["targets"]), vec!["//:root_test"]);

    let deps = ok_json(root, &["deps", "//:root_gen", "--json"]);
    assert_eq!(strings(&deps["targets"]), vec!["//lib:lib"]);
    let rdeps = ok_json(root, &["rdeps", "//lib:lib", "--json"]);
    assert_eq!(strings(&rdeps["targets"]), vec!["//:root_gen"]);

    // Discovery commands must never write `.anneal/`.
    assert!(!root.join(".anneal").exists());

    // Real execution of `//:root_gen` succeeds alongside `build/`.
    ok(root, &["build", "//:root_gen"]);
    assert!(root.join("build/CMakeCache.txt").is_file());
}

#[test]
fn cli_rejects_ambiguous_dual_build_and_build_anneal_with_helpful_diagnostics() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write_file(root, "pkg/BUILD", "filegroup(name = \"a\", srcs = [])\n");
    write_file(
        root,
        "pkg/BUILD.anneal",
        "filegroup(name = \"b\", srcs = [])\n",
    );

    for args in [
        &["describe"][..],
        &["owners", "pkg/src.rs"],
        &["doctor"],
        &["build", "//pkg:a"],
    ] {
        let out = anneal(root, args);
        assert!(
            !out.status.success(),
            "expected {args:?} to reject dual BUILD + BUILD.anneal"
        );
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            combined.contains("pkg/BUILD") && combined.contains("pkg/BUILD.anneal"),
            "{args:?} error should mention both files:\n{combined}"
        );
    }

    // `init --dry-run` warns about ambiguity without modifying either file.
    let init_out = ok(root, &["init", "--dry-run"]);
    assert!(
        init_out.contains("ambiguous")
            && init_out.contains("pkg/BUILD")
            && init_out.contains("pkg/BUILD.anneal"),
        "{init_out}"
    );
}
