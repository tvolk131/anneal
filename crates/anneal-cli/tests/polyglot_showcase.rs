//! End-to-end verification of `examples/polyglot/`:
//! Nickel → Rust (`cargo_workspace`) → generated TypeScript (`rust_ts_types` .bzl macro
//! using `//api:api[bin:ts-export]` subtarget) → multi-package `pnpm_workspace` →
//! `tar_pkg` (remapped FHS layout) + `command_test`.
//!
//! Copies `examples/polyglot/` into a temporary git repo so the checked-in showcase
//! directory stays completely clean.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn showcase_src() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/polyglot")
        .canonicalize()
        .expect("examples/polyglot exists")
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if matches!(
            name.to_str(),
            Some(".anneal" | "target" | "node_modules" | ".pnpm-store" | ".git")
        ) {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        if entry.file_type().unwrap().is_dir() {
            copy_dir_recursive(&from, &to);
        } else {
            fs::copy(&from, &to).unwrap();
        }
    }
}

fn init_git_repo(root: &Path) {
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .expect("git available");
        assert!(
            out.status.success(),
            "git {:?} failed:\n{}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-q"]);
    run(&["config", "user.name", "Anneal Test"]);
    run(&["config", "user.email", "test@anneal.invalid"]);
    run(&["add", "."]);
    run(&["commit", "-q", "-m", "initial showcase"]);
}

fn anneal(root: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
    cmd.env("ANNEAL_STORE_DIR", "local");
    if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none() {
        cmd.env("ANNEAL_HOST_TOOLCHAINS", "1");
    }
    cmd.arg("--workspace-root")
        .arg(root)
        .args(args)
        .output()
        .expect("run anneal")
}

fn assert_ok(out: &Output, label: &str) -> String {
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        out.status.success(),
        "{label} failed (exit {:?}):\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}",
        out.status.code()
    );
    stdout
}

fn has_tool_on_path(bin: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {bin} >/dev/null 2>&1")])
        .status()
        .is_ok_and(|s| s.success())
}

fn has_full_polyglot_toolchains() -> bool {
    if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_some() {
        return true;
    }
    has_tool_on_path("nickel") && has_tool_on_path("node") && has_tool_on_path("pnpm")
}

#[test]
fn polyglot_showcase_why_all_explains_cross_language_paths() {
    let tmp = tempfile::tempdir().unwrap();
    copy_dir_recursive(&showcase_src(), tmp.path());

    let out = anneal(
        tmp.path(),
        &["why", "--all", "//release:bundle", "//config:app_config"],
    );
    let stdout = assert_ok(&out, "anneal why --all");
    assert!(
        stdout.contains("//release:bundle → //api:api → //config:app_config"),
        "expected direct Rust path in why --all:\n{stdout}"
    );
    assert!(
        stdout.contains(
            "//release:bundle → //web:web → //api:ts_types → //api:api → //config:app_config"
        ),
        "expected Rust→TS→web path in why --all:\n{stdout}"
    );
    assert!(
        stdout.contains("//release:bundle → //web:web → //config:app_config"),
        "expected direct Nickel→web path in why --all:\n{stdout}"
    );
}

#[test]
fn polyglot_showcase_builds_tests_runs_materializes_and_early_cutoffs() {
    if !has_full_polyglot_toolchains() {
        eprintln!(
            "skipping polyglot_showcase e2e: ANNEAL_TOOLCHAIN_MANIFEST not set and nickel/node/pnpm not all on PATH"
        );
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    copy_dir_recursive(&showcase_src(), root);
    init_git_repo(root);

    // 1. Build the entire workspace with `//...` and verify clean tree stays Hermetic.
    let build_out = assert_ok(&anneal(root, &["build", "//..."]), "build //...");
    assert!(
        build_out.contains("exec mode: 0 incremental /"),
        "clean tree should stay 0 incremental:\n{build_out}"
    );
    assert!(build_out.contains("nickel_eval //config:app_config"));
    assert!(build_out.contains("cargo_workspace build //api:api"));
    assert!(build_out.contains("genrule //api:ts_types"));
    assert!(build_out.contains("pnpm_workspace build //web:web build"));
    assert!(build_out.contains("tar_pkg //release:bundle"));
    assert!(build_out.contains("oci_image //release:image"));

    // 2. Run ALL tests across Nickel, Rust (unit+doc+integration), Node, and tar_pkg smoke
    //    with a single `anneal test //...` invocation!
    let all_tests = assert_ok(&anneal(root, &["test", "//..."]), "test //...");
    assert!(
        all_tests.contains("0 failed"),
        "expected all workspace tests to pass:\n{all_tests}"
    );
    assert!(
        all_tests.contains("command_test //release:smoke")
            && all_tests.contains("command_test //config:config_check"),
        "expected command_test targets in test //...:\n{all_tests}"
    );

    // 3. `anneal run` using Buck2-style subtarget selection (`//api:api[bin:api-server]`,
    //    no `--bin` flag required!).
    let run_out = assert_ok(
        &anneal(
            root,
            &["run", "//api:api[bin:api-server]", "--", "--health"],
        ),
        "run //api:api[bin:api-server] -- --health",
    );
    assert!(
        run_out.contains("\"service_name\":\"anneal-polyglot-demo\"")
            && run_out.contains("\"schema_version\":1"),
        "unexpected api-server output:\n{run_out}"
    );

    // 4. `--incremental //api:api` pins `//api:api` + its dependents incremental on a clean
    //    tree while keeping upstream `//config:app_config` hermetic — and dirtying an unowned
    //    root doc (`README.md`) does NOT widen the incremental cone!
    let readme = root.join("README.md");
    let orig_readme = fs::read_to_string(&readme).unwrap();
    fs::write(&readme, format!("{orig_readme}\n<!-- note -->\n")).unwrap();
    let root_doc_build = assert_ok(
        &anneal(root, &["build", "//release:bundle"]),
        "build with dirty root README.md",
    );
    assert!(
        root_doc_build.contains("exec mode: 0 incremental / 8 hermetic target(s)"),
        "dirty unowned root README.md must NOT flip targets to Incremental:\n{root_doc_build}"
    );
    fs::write(&readme, orig_readme).unwrap();

    let pinned_build = assert_ok(
        &anneal(
            root,
            &["build", "//release:bundle", "--incremental", "//api:api"],
        ),
        "build --incremental //api:api",
    );
    assert!(
        pinned_build.contains("exec mode: 6 incremental / 2 hermetic target(s)"),
        "expected //api:api + 5 dependents incremental and //config:* hermetic:\n{pinned_build}"
    );

    // 5. Early cutoff across the Rust → TypeScript boundary:
    //    Edit `ts_export.rs` so the `ts-export` binary actually recompiles (causing
    //    `//api:ts_types` to re-run), while its emitted `api-types.ts` stays byte-identical.
    //    `//web:web` (install, build, AND test) must ALL hit cache!
    let ts_export = root.join("api/crates/server/src/bin/ts_export.rs");
    let orig_ts_export = fs::read_to_string(&ts_export).unwrap();
    fs::write(
        &ts_export,
        "fn main() {\n    let rendered = polyglot_core::export_typescript_types();\n    print!(\"{rendered}\");\n}\n",
    )
    .unwrap();

    let cutoff_build = assert_ok(
        &anneal(root, &["build", "//web:web"]),
        "build //web:web after ts-export refactor",
    );
    assert!(
        cutoff_build
            .lines()
            .any(|l| l.trim_start().starts_with("ok") && l.contains("genrule //api:ts_types")),
        "expected //api:ts_types to re-run after ts-export binary changed:\n{cutoff_build}"
    );
    assert!(
        cutoff_build
            .lines()
            .any(|l| l.contains("CACHED") && l.contains("pnpm_workspace build //web:web build")),
        "expected early-cutoff CACHE HIT on //web:web build:\n{cutoff_build}"
    );

    let cutoff_test = assert_ok(
        &anneal(root, &["test", "//web:web"]),
        "test //web:web after ts-export refactor",
    );
    assert!(
        cutoff_test
            .lines()
            .any(|l| l.contains("CACHED") && l.contains("pnpm_workspace test //web:web test")),
        "expected early-cutoff CACHE HIT on //web:web test:\n{cutoff_test}"
    );
    fs::write(&ts_export, orig_ts_export).unwrap();

    // 6. Structured `node --test` failure reporting via `anneal-test`'s TAP/Node parser.
    let app_test = root.join("web/packages/app/src/app.test.ts");
    let orig_test = fs::read_to_string(&app_test).unwrap();
    fs::write(&app_test, orig_test.replace("8080", "9999")).unwrap();
    let fail_out = anneal(root, &["test", "//web:web"]);
    assert!(
        !fail_out.status.success(),
        "broken JS test must exit non-zero"
    );
    let fail_stdout = String::from_utf8_lossy(&fail_out.stdout);
    assert!(
        fail_stdout
            .contains("x validates Nickel-generated app config against Rust-exported contract"),
        "expected structured failing case name from node:test parser:\n{fail_stdout}"
    );
    fs::write(&app_test, orig_test).unwrap();

    // 7. Cross-language `affected --explain` when editing `config/app.ncl`.
    let app_ncl = root.join("config/app.ncl");
    let orig_ncl = fs::read_to_string(&app_ncl).unwrap();
    fs::write(&app_ncl, orig_ncl.replace("8080", "9090")).unwrap();
    let affected_out = assert_ok(
        &anneal(root, &["affected", "--since", "HEAD", "--explain"]),
        "affected --since HEAD --explain",
    );
    for expected in [
        "//config:app_config",
        "//config:config_check",
        "//api:api",
        "//api:ts_types",
        "//web:web",
        "//release:bundle",
        "//release:smoke",
    ] {
        assert!(
            affected_out.contains(expected),
            "expected {expected} in affected --explain:\n{affected_out}"
        );
    }
    assert!(
        affected_out.contains("config/app.ncl"),
        "expected changed file config/app.ncl in affected --explain:\n{affected_out}"
    );
    fs::write(&app_ncl, orig_ncl).unwrap();

    // 8. `anneal materialize` works uniformly across BOTH `//api:api` (dict `data` routing!)
    //    and `//web:web` (`--check` + `--clean`).
    let mat_api_cfg = root.join("api/crates/core/generated/app.json");
    assert_ok(
        &anneal(root, &["materialize", "//api:api"]),
        "materialize //api:api",
    );
    assert!(mat_api_cfg.is_file(), "expected materialized api app.json");
    assert_ok(
        &anneal(root, &["materialize", "--clean", "//api:api"]),
        "materialize --clean //api:api",
    );
    assert!(!mat_api_cfg.exists());

    let mat_cfg = root.join("web/packages/app/generated/app-config.json");
    let mat_ts = root.join("web/packages/client/generated/api-types.ts");
    assert!(!mat_cfg.exists() && !mat_ts.exists());

    assert_ok(
        &anneal(root, &["setup"]),
        "refresh native copies for both configured consumers",
    );
    assert!(mat_api_cfg.is_file());
    assert!(mat_cfg.is_file(), "expected materialized app-config.json");
    assert!(mat_ts.is_file(), "expected materialized api-types.ts");
    assert!(fs::read_to_string(&mat_ts)
        .unwrap()
        .contains("export interface HealthResponse"));

    assert_ok(
        &anneal(root, &["setup", "--check"]),
        "check both configured consumers",
    );
    assert_ok(
        &anneal(root, &["materialize", "--clean"]),
        "clean both configured consumers",
    );
    assert!(!mat_api_cfg.exists());
    assert!(!mat_cfg.exists() && !mat_ts.exists());
}
