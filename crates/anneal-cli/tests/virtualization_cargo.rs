//! End-to-end checks for the simplified selected-test dependency checkpoint
//! (`reuse_test_dependencies = True`, see `docs/benchmarks/virtualization-cargo.md`).
//!
//! The checkpoint keeps a private Cargo `target/` and makes Cargo's own
//! freshness rules follow staged content: unchanged sources get their recorded
//! mtimes back, changed or new ones get a newer time, and workspace build
//! scripts always rerun. Each scenario changes something retained Cargo state
//! cannot see directly and requires what a cold build of the same sources
//! would observe:
//!
//! - registry reuse through `--case` filter changes and a test that poisons
//!   `target/` (copied from `shared_store.rs`);
//! - module edits, an added conflicting module path (E0761) and a script
//!   `include_str!` input (copied from `shared_store.rs` likewise);
//! - a build script that regenerates a retained sibling's source with a new
//!   symbol, so the first compile fails against stale state and must be rerun;
//! - a workspace proc macro that reads an undeclared `.rs` file, and an edit to
//!   a `.rs` file nothing uses.

mod common;
use common::write_path as write;

use common::require_ancestor_wrapper;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn anneal(root: &Path, store: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
    // CI turns on clean macro verification, which bypasses the reuse under test.
    cmd.env_remove("CI")
        .env("ANNEAL_STORE_DIR", store)
        .env("ANNEAL_RUSTC_WRAPPER", require_ancestor_wrapper());
    if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none() {
        cmd.env("ANNEAL_HOST_TOOLCHAINS", "1");
    }
    cmd.arg("--workspace-root")
        .arg(root)
        .args(args)
        .output()
        .expect("run anneal")
}

fn lockfile(ws: &Path) {
    let lock = Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(ws)
        .output()
        .expect("cargo generate-lockfile");
    assert!(
        lock.status.success(),
        "{}",
        String::from_utf8_lossy(&lock.stderr)
    );
}

fn cloned(tmp: &Path) -> bool {
    cow_core::probe_cow_support(tmp, tmp).unwrap() == cow_core::CloneKind::Cloned
}

/// `app` with a vendored registry dependency `shared_core`.
fn make_rust_repo(root: &Path) -> PathBuf {
    let ws = root.join("app");
    write(
        &ws.join("vendor/shared_core/Cargo.toml"),
        "[package]\nname = \"shared_core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &ws.join("vendor/shared_core/src/lib.rs"),
        "pub fn double(x: i32) -> i32 { x * 2 }\n",
    );
    write(
        &ws.join("vendor/shared_core/.cargo-checksum.json"),
        r#"{"files":{}}"#,
    );
    write(
        &ws.join(".cargo/config.toml"),
        "[source.crates-io]\nreplace-with = \"vendored-sources\"\n\n\
         [source.vendored-sources]\ndirectory = \"vendor\"\n",
    );
    write(
        &ws.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\nshared_core = \"0.1.0\"\n",
    );
    write(&ws.join("src/main.rs"), "fn main() {}\n");
    lockfile(&ws);
    ws
}

#[test]
fn registry_reuse_survives_case_filters_and_test_poison() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let store = tmp.path().join("store");
    let app = make_rust_repo(&root);
    write(
        &app.join("BUILD"),
        r#"cargo_workspace(name="ws", incremental_tests=True,
        vendor_proc_macro_inputs=["hidden.rs"], reuse_test_dependencies=True)"#,
    );
    // Neither script tells Cargo about its extra input. Only the registry
    // script needs a declaration: workspace scripts must run on every edit.
    for (dir, input) in [("", "value.rs"), ("vendor/shared_core", "../../hidden.rs")] {
        write(
            &app.join(dir).join("build.rs"),
            &format!(
                r#"fn main() {{
            println!("cargo:rerun-if-changed=build.rs");
            println!("cargo:rustc-env=VALUE={{}}", std::fs::read_to_string("{input}").unwrap());
        }}"#
            ),
        );
    }
    write(
        &app.join("vendor/shared_core/src/lib.rs"),
        r#"pub const READ: &str = env!("VALUE");"#,
    );
    // The test poisons the private target. Nothing it writes may be saved.
    write(
        &app.join("src/main.rs"),
        r#"
        fn main() {}
        #[test] fn edited() {
            assert_eq!(env!("VALUE"), "1", "workspace script");
            assert_eq!(shared_core::READ, "A", "registry script");
            for entry in std::fs::read_dir("target/debug/deps").unwrap().flatten() {
                if entry.file_name().to_string_lossy().starts_with("libshared_core-") {
                    std::fs::write(entry.path(), "test mutation").unwrap();
                }
            }
        }
    "#,
    );
    let invoke = |value: &str, hidden: &str, case: bool, failure: Option<&str>| {
        fs::write(app.join("value.rs"), value).unwrap();
        fs::write(app.join("hidden.rs"), hidden).unwrap();
        let mut args = vec![
            "test",
            "//app:ws[test:bin:app:app]",
            "--exec-mode",
            "incremental",
            "--json",
            "-v",
        ];
        if case {
            args.extend(["--case", "edited"]);
        }
        let output = anneal(&root, &store, &args);
        assert_eq!(
            output.status.code(),
            Some(i32::from(failure.is_some())),
            "{output:?}"
        );
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let test = &report["actions"][0];
        assert_eq!(test["cache"], "none", "{report}");
        if let Some(needle) = failure {
            assert!(
                test["message"].as_str().unwrap().contains(needle),
                "{report}"
            );
        }
        (
            test["cargo_test"]["state"].as_str().unwrap().to_owned(),
            report,
        )
    };
    let edited = if cloned(tmp.path()) {
        "dependencies"
    } else {
        "incremental"
    };
    assert_eq!(invoke("1", "A", false, None).0, "cold");
    let (state, report) = invoke("2", "A", true, Some("workspace script"));
    assert_eq!(state, edited, "{report}");
    if edited == "dependencies" {
        // Cargo reruns the script and the wrapper reuses its executable.
        assert_eq!(report["rustc"]["workspace_test_hits"], 1, "{report}");
    }
    // Revert the bytes and switch the case filter to avoid a verdict hit.
    assert_eq!(invoke("1", "A", true, None).0, edited);
    assert_eq!(invoke("1", "B", true, Some("registry script")).0, "cold");
}

#[test]
fn module_and_included_script_edits_rebuild_what_cold_cargo_would() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let store = tmp.path().join("store");
    let app = make_rust_repo(&root);
    write(
        &app.join("BUILD"),
        r#"cargo_workspace(name="ws", incremental_tests=True,
        vendor_proc_macro_inputs=[], reuse_test_dependencies=True)"#,
    );
    // No `rerun-if-changed`: Cargo reruns the script on any package edit.
    write(
        &app.join("build.rs"),
        r#"fn main() {
        println!("cargo:rustc-env=VALUE={}", include_str!("script.rs"));
    }"#,
    );
    write(&app.join("script.rs"), "1");
    write(&app.join("src/lib.rs"), "mod inner; pub use inner::VALUE;");
    let module = app.join("src/inner.rs");
    write(&module, "pub const VALUE: u8 = 1;");
    let invoke = |n, error: Option<&str>| {
        write(
            &app.join("src/main.rs"),
            &format!(
                r#"fn main() {{}}
            #[test] fn check() {{
                assert_eq!(env!("VALUE"), "1", "included script {n}");
                assert_eq!(app::VALUE, 1, "library module {n}");
            }}"#
            ),
        );
        let output = anneal(
            &root,
            &store,
            &[
                "test",
                "//app:ws[test:bin:app:app]",
                "--exec-mode",
                "incremental",
                "--json",
                "-v",
            ],
        );
        assert_eq!(output.status.success(), error.is_none(), "{output:?}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        if let Some(needle) = error {
            assert!(report.to_string().contains(needle), "{report}");
        }
        report
    };
    invoke(1, None);
    let reused = invoke(2, None);
    if cloned(tmp.path()) {
        assert_eq!(reused["actions"][0]["cargo_test"]["state"], "dependencies");
        // The wrapper supplies both the script executable and the library.
        assert_eq!(reused["rustc"]["workspace_test_hits"], 2, "{reused}");
    }
    let verified = anneal(
        &root,
        &store,
        &[
            "test",
            "//app:ws[test:bin:app:app]",
            "--exec-mode",
            "incremental",
            "--verify-macro-inputs",
            "--json",
        ],
    );
    assert!(verified.status.success(), "{verified:?}");
    let report: serde_json::Value = serde_json::from_slice(&verified.stdout).unwrap();
    assert_eq!(report["rustc"]["hits"], 0, "{report}");
    assert_eq!(report["actions"][0]["cache"], "none", "{report}");
    fs::write(&module, "pub const VALUE: u8 = 2;").unwrap();
    invoke(3, Some("library module 3"));
    fs::write(&module, "pub const VALUE: u8 = 1;").unwrap();
    invoke(4, None);
    fs::write(app.join("script.rs"), "2").unwrap();
    invoke(5, Some("included script 5"));
    fs::write(app.join("script.rs"), "1").unwrap();
    fs::create_dir(app.join("src/inner")).unwrap();
    fs::copy(&module, app.join("src/inner/mod.rs")).unwrap();
    invoke(6, Some("E0761"));
    // Deleting the original path resolves the conflict: the new path wins.
    fs::remove_file(&module).unwrap();
    invoke(7, None);
}

/// `app` (selected) -> {`core`, `gen`}. `core` consumes the workspace proc
/// macro `mac`, which reads the undeclared `macro_input.rs`. `gen` depends on
/// `codegen`, whose build script rewrites `gen/src/generated.rs`.
fn make_generated_workspace(root: &Path) -> PathBuf {
    let ws = root.join("ws");
    // The mode requires a vendored registry dependency.
    write(
        &ws.join("vendor/reg_core/Cargo.toml"),
        "[package]\nname = \"reg_core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &ws.join("vendor/reg_core/src/lib.rs"),
        "pub const REG: u32 = 100;\n",
    );
    write(
        &ws.join("vendor/reg_core/.cargo-checksum.json"),
        r#"{"files":{}}"#,
    );
    write(
        &ws.join(".cargo/config.toml"),
        "[source.crates-io]\nreplace-with = \"vendored-sources\"\n\n\
         [source.vendored-sources]\ndirectory = \"vendor\"\n",
    );
    write(
        &ws.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\n\
         members = [\"crates/mac\", \"crates/core\", \"crates/codegen\", \"crates/gen\", \"crates/app\"]\n",
    );
    write(
        &ws.join("BUILD"),
        "cargo_workspace(name = \"ws\", incremental_tests = True, \
         vendor_proc_macro_inputs = [], reuse_test_dependencies = True)\n",
    );
    write(&ws.join("macro_input.rs"), "1");
    write(&ws.join("codegen_input.rs"), "1");
    write(&ws.join("unused.rs"), "// referenced by nothing\n");
    write(
        &ws.join("crates/mac/Cargo.toml"),
        "[package]\nname = \"mac\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [lib]\nproc-macro = true\n",
    );
    write(
        &ws.join("crates/mac/src/lib.rs"),
        r#"use proc_macro::TokenStream;
#[proc_macro]
pub fn value(_: TokenStream) -> TokenStream {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    std::fs::read_to_string(format!("{dir}/../../macro_input.rs"))
        .unwrap()
        .parse()
        .unwrap()
}
"#,
    );
    write(
        &ws.join("crates/core/Cargo.toml"),
        "[package]\nname = \"core-lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\nmac = { path = \"../mac\" }\n",
    );
    write(
        &ws.join("crates/core/src/lib.rs"),
        "pub const MAC: u32 = mac::value!();\n",
    );
    write(
        &ws.join("crates/codegen/Cargo.toml"),
        "[package]\nname = \"codegen\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &ws.join("crates/codegen/build.rs"),
        r#"use std::fs;
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let n = fs::read_to_string("../../codegen_input.rs").unwrap();
    let body = format!("pub fn generated_{n}() -> u32 {{ {n} }}\n");
    let path = "../gen/src/generated.rs";
    if fs::read_to_string(path).ok().as_deref() != Some(body.as_str()) {
        let tmp = "../gen/src/generated.rs.tmp";
        fs::write(tmp, body).unwrap();
        fs::rename(tmp, path).unwrap();
    }
}
"#,
    );
    write(&ws.join("crates/codegen/src/lib.rs"), "");
    write(
        &ws.join("crates/gen/Cargo.toml"),
        "[package]\nname = \"gen\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\ncodegen = { path = \"../codegen\" }\n",
    );
    write(
        &ws.join("crates/gen/src/generated.rs"),
        "pub fn generated_1() -> u32 { 1 }\n",
    );
    write(
        &ws.join("crates/gen/src/lib.rs"),
        "include!(\"generated.rs\");\n",
    );
    write(
        &ws.join("crates/app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\ncore-lib = { path = \"../core\" }\ngen = { path = \"../gen\" }\n\
         reg_core = \"0.1.0\"\n",
    );
    write_app(&ws, 1, 1, "first");
    lockfile(&ws);
    ws
}

fn write_app(ws: &Path, mac: u32, generated: u32, tag: &str) {
    write(
        &ws.join("crates/app/src/lib.rs"),
        &format!(
            r#"#[test]
fn check() {{
    assert_eq!(core_lib::MAC, {mac}, "macro-value");
    assert_eq!(reg_core::REG, 100);
    assert_eq!(gen::generated_{generated}(), {generated}, "generated-value");
    let _ = "{tag}";
}}
"#
        ),
    );
}

fn invoke(root: &Path, store: &Path, step: &str, failure: Option<&str>) -> serde_json::Value {
    let output = anneal(
        root,
        store,
        &[
            "test",
            "//ws:ws[test:unit:app]",
            "--exec-mode",
            "incremental",
            "--json",
            "-v",
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        output.status.code(),
        Some(i32::from(failure.is_some())),
        "{step}\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["actions"][0]["cache"], "none", "{step}: {report}");
    if let Some(needle) = failure {
        assert!(
            stdout.contains(needle),
            "{step}: expected `{needle}` in {report}"
        );
    }
    report
}

#[test]
fn stale_generated_symbols_rerun_cargo_and_macro_reads_stay_live() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let store = tmp.path().join("store");
    let ws = make_generated_workspace(&root);
    let warm = if cloned(tmp.path()) {
        "dependencies"
    } else {
        "incremental"
    };
    let state = |report: &serde_json::Value| {
        report["actions"][0]["cargo_test"]["state"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };

    assert_eq!(state(&invoke(&root, &store, "cold", None)), "cold");
    write_app(&ws, 1, 1, "leaf");
    let leaf = invoke(&root, &store, "leaf", None);
    assert_eq!(state(&leaf), warm, "{leaf}");

    // A `.rs` file nothing uses keeps the checkpoint and changes nothing.
    write(&ws.join("unused.rs"), "// still referenced by nothing\n");
    write_app(&ws, 1, 1, "unused");
    let unused = invoke(&root, &store, "unused input", None);
    assert_eq!(state(&unused), warm, "{unused}");

    // The macro's undeclared input: Cargo's dep-info never lists it.
    write(&ws.join("macro_input.rs"), "2");
    write_app(&ws, 1, 1, "stale-macro");
    invoke(
        &root,
        &store,
        "macro edit, stale expectation",
        Some("macro-value"),
    );
    write_app(&ws, 2, 1, "macro");
    let macro_edit = invoke(&root, &store, "macro edit", None);
    assert_eq!(state(&macro_edit), warm, "{macro_edit}");

    // The script regenerates retained `gen` with a new symbol. Cargo judged
    // `gen` Fresh before the script ran, so the first compile fails with
    // E0425 and only a rerun matches a cold build.
    write(&ws.join("codegen_input.rs"), "2");
    write_app(&ws, 2, 2, "codegen");
    let blocked =
        cfg!(target_os = "linux").then_some("failed to run custom build command for `codegen");
    let codegen = invoke(&root, &store, "codegen symbol", blocked);
    assert_eq!(state(&codegen), warm, "{codegen}");
    if blocked.is_none() && warm == "dependencies" {
        assert_eq!(
            codegen["actions"][0]["cargo_test"]["fallback"],
            "staged inputs changed or could not be verified",
            "{codegen}"
        );
    }

    // Back to bytes the worktree already has: no rewrite, warm again.
    write(&ws.join("codegen_input.rs"), "1");
    write_app(&ws, 2, 1, "reverted");
    invoke(&root, &store, "codegen revert", None);
    write_app(&ws, 2, 1, "settled");
    let settled = invoke(&root, &store, "settled", None);
    assert_eq!(state(&settled), warm, "{settled}");
}
