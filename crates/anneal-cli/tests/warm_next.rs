//! End-to-end soundness and reuse regression tests for audited warm Cargo
//! workspace target reuse, incremental checkpoints, and `OUT_DIR`
//! verification.

mod common;
use common::run_with_wrapper as run_anneal;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn make_multi_crate_workspace(root: &Path) -> PathBuf {
    let ws = root.join("ws");
    for rel in [
        ".cargo",
        "vendor/reg_core/src",
        "crates/ws-macros/src",
        "crates/ws-build-info/src",
        "crates/ws-core/src",
        "crates/ws-mid/src",
        "crates/ws-codec/src",
        "crates/ws-app/src",
    ] {
        fs::create_dir_all(ws.join(rel)).unwrap();
    }

    // Vendored registry dependency.
    fs::write(
        ws.join("vendor/reg_core/Cargo.toml"),
        "[package]\nname = \"reg_core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        ws.join("vendor/reg_core/src/lib.rs"),
        "pub const REG_TAG: &str = \"reg-v1\";\n",
    )
    .unwrap();
    fs::write(
        ws.join("vendor/reg_core/.cargo-checksum.json"),
        r#"{"files":{}}"#,
    )
    .unwrap();
    fs::write(
        ws.join(".cargo/config.toml"),
        "[source.crates-io]\nreplace-with = \"vendored-sources\"\n\n\
         [source.vendored-sources]\ndirectory = \"vendor\"\n",
    )
    .unwrap();

    // Workspace Cargo.toml + BUILD.
    fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\n\
         \"crates/ws-macros\",\n\
         \"crates/ws-build-info\",\n\
         \"crates/ws-core\",\n\
         \"crates/ws-mid\",\n\
         \"crates/ws-codec\",\n\
         \"crates/ws-app\",\n\
         ]\n",
    )
    .unwrap();
    fs::write(
        ws.join("BUILD"),
        "cargo_workspace(name = \"ws\", incremental_tests = True, \
         vendor_proc_macro_inputs = [], reuse_test_dependencies = True)\n",
    )
    .unwrap();

    // Undeclared .rs files read by workspace build script and workspace proc-macro.
    fs::write(ws.join("bs_env.rs"), "env-1").unwrap();
    fs::write(ws.join("bs_out.rs"), "out-1").unwrap();
    fs::write(ws.join("macro_secret.rs"), "mac-1").unwrap();

    // 1. Workspace proc-macro crate reading an undeclared workspace .rs file.
    fs::write(
        ws.join("crates/ws-macros/Cargo.toml"),
        "[package]\nname = \"ws-macros\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [lib]\nproc-macro = true\n",
    )
    .unwrap();
    fs::write(
        ws.join("crates/ws-macros/src/lib.rs"),
        r#"extern crate proc_macro;
#[proc_macro]
pub fn secret(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let val = std::fs::read_to_string(format!("{dir}/../../macro_secret.rs")).unwrap();
    format!("{val:?}").parse().unwrap()
}
"#,
    )
    .unwrap();

    // 2. Workspace build-script crate with compile-time include_str!, undeclared
    //    cargo:rustc-env read, and undeclared OUT_DIR file mutation.
    fs::write(
        ws.join("crates/ws-build-info/Cargo.toml"),
        "[package]\nname = \"ws-build-info\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(ws.join("crates/ws-build-info/script_inc.rs"), "inc-1").unwrap();
    fs::write(
        ws.join("crates/ws-build-info/build.rs"),
        r#"use std::{env, fs, path::PathBuf};
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let inc = include_str!("script_inc.rs");
    let env_val = fs::read_to_string("../../bs_env.rs").unwrap();
    println!("cargo:rustc-env=BS_ENV={env_val}:{inc}");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let out_val = fs::read_to_string("../../bs_out.rs").unwrap();
    fs::write(out.join("gen.rs"), format!("{out_val:?}")).unwrap();
}
"#,
    )
    .unwrap();
    fs::write(
        ws.join("crates/ws-build-info/src/lib.rs"),
        r#"pub const BS_ENV: &str = env!("BS_ENV");
pub const BS_OUT: &str = include!(concat!(env!("OUT_DIR"), "/gen.rs"));
"#,
    )
    .unwrap();

    // 3. Macro-free workspace dependency chain: ws-core -> ws-build-info + reg_core.
    fs::write(
        ws.join("crates/ws-core/Cargo.toml"),
        "[package]\nname = \"ws-core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\nws-build-info = { path = \"../ws-build-info\" }\nreg_core = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        ws.join("crates/ws-core/src/lib.rs"),
        "pub fn summary() -> (&'static str, &'static str, &'static str) { \
         (ws_build_info::BS_ENV, ws_build_info::BS_OUT, reg_core::REG_TAG) }\n",
    )
    .unwrap();

    // 4. Macro-free mid crate with submodule `inner.rs` (for module-conflict & fanout tests).
    fs::write(
        ws.join("crates/ws-mid/Cargo.toml"),
        "[package]\nname = \"ws-mid\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\nws-core = { path = \"../ws-core\" }\n",
    )
    .unwrap();
    fs::write(
        ws.join("crates/ws-mid/src/inner.rs"),
        "pub const MID_VAL: &str = \"mid-1\";\n",
    )
    .unwrap();
    fs::write(
        ws.join("crates/ws-mid/src/lib.rs"),
        "mod inner;\npub use inner::MID_VAL;\n\
         pub fn core_summary() -> (&'static str, &'static str, &'static str) { ws_core::summary() }\n",
    )
    .unwrap();

    // 5. Macro consumer crate: ws-codec -> ws-macros + ws-core.
    fs::write(
        ws.join("crates/ws-codec/Cargo.toml"),
        "[package]\nname = \"ws-codec\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\nws-macros = { path = \"../ws-macros\" }\nws-core = { path = \"../ws-core\" }\n",
    )
    .unwrap();
    fs::write(
        ws.join("crates/ws-codec/src/lib.rs"),
        "pub fn macro_val() -> &'static str { ws_macros::secret!() }\n",
    )
    .unwrap();

    // 6. Selected test crate: ws-app.
    fs::write(
        ws.join("crates/ws-app/Cargo.toml"),
        "[package]\nname = \"ws-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\nws-mid = { path = \"../ws-mid\" }\nws-codec = { path = \"../ws-codec\" }\n",
    )
    .unwrap();
    write_app_lib(&ws, "leaf-1", "leaf-1", false);

    let lock = Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(&ws)
        .output()
        .expect("cargo generate-lockfile");
    assert!(
        lock.status.success(),
        "cargo generate-lockfile failed:\n{}",
        String::from_utf8_lossy(&lock.stderr)
    );
    ws
}

fn write_app_lib(ws: &Path, actual: &str, expected: &str, poison_deps: bool) {
    let poison = if poison_deps {
        r#"
    let exe = std::env::current_exe().unwrap();
    let mut mutated = false;
    for entry in std::fs::read_dir(exe.parent().unwrap()).unwrap().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("libws_core-") && name.ends_with(".rlib") {
            std::fs::write(entry.path(), "test mutation").unwrap();
            mutated = true;
        }
    }
    assert!(mutated, "missing ws-core artifact");"#
    } else {
        ""
    };
    fs::write(
        ws.join("crates/ws-app/src/lib.rs"),
        format!(
            r#"
#[test]
fn check() {{
    {poison}
    let (bs_env, bs_out, reg) = ws_mid::core_summary();
    assert_eq!(reg, "reg-v1", "reg");
    assert_eq!(bs_env, "env-1:inc-1", "bs_env");
    assert_eq!(bs_out, "out-1", "bs_out");
    assert_eq!(ws_mid::MID_VAL, "mid-1", "mid_val");
    assert_eq!(ws_codec::macro_val(), "mac-1", "macro_val");
    assert_eq!("{actual}", "{expected}", "leaf");
}}

#[test]
fn sibling() {{
    assert_eq!(ws_mid::MID_VAL, "mid-1");
}}
"#
        ),
    )
    .unwrap();
}

#[test]
fn audited_workspace_checkpoint_reuses_unchanged_units_and_catches_all_invalidations() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let store = tmp.path().join("store");
    let ws = make_multi_crate_workspace(&root);

    let cloned =
        cow_core::probe_cow_support(tmp.path(), tmp.path()).unwrap() == cow_core::CloneKind::Cloned;
    let warm_state = if cloned {
        "dependencies"
    } else {
        "incremental"
    };

    let invoke = |case: &str, expect_fail: Option<&str>| -> serde_json::Value {
        let output = run_anneal(
            &root,
            &store,
            &[
                "test",
                "//ws:ws[test:unit:ws-app]",
                "--exec-mode",
                "incremental",
                "--case",
                case,
                "--json",
                "-v",
            ],
        );
        assert_eq!(
            output.status.code(),
            Some(i32::from(expect_fail.is_some())),
            "case={case} expect_fail={expect_fail:?}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let test = &report["actions"][0];
        assert_eq!(test["cache"], "none", "{report}");
        if let Some(needle) = expect_fail {
            assert!(
                report.to_string().contains(needle),
                "expected `{needle}` in {report}"
            );
        }
        report
    };

    // 1. Cold prime run.
    let cold = invoke("check", None);
    assert_eq!(cold["actions"][0]["cargo_test"]["state"], "cold");

    assert_eq!(
        cold["actions"][0]["cargo_test"]["fallback"],
        "no usable checkpoint"
    );

    // 2. Exact case switch without edits -> `linked` reuse.
    let linked = invoke("sibling", None);
    if cloned {
        assert_eq!(linked["actions"][0]["cargo_test"]["state"], "linked");
        assert!(linked["actions"][0]["cargo_test"].get("fallback").is_none());
    }

    // 3. Leaf edit + test mutates `target/debug/deps/libws_core-*.rlib` (private sandbox!).
    //    Refreshing the workspace build script makes Cargo reconsider
    //    its dependents. Four unchanged units come back from the wrapper.
    write_app_lib(&ws, "leaf-2", "leaf-2", true);
    let leaf = invoke("check", None);
    assert_eq!(leaf["actions"][0]["cargo_test"]["state"], warm_state);
    if cloned {
        assert_eq!(
            leaf["rustc"]["workspace_test_hits"], 4,
            "the wrapper should reuse unchanged units: {leaf}"
        );
    }

    // 4. Subsequent leaf edits verify prior test's mutation of deps/ did NOT poison checkpoint,
    //    unchanged units remain reusable on consecutive edits,
    //    and deliberate leaf failure is caught.
    write_app_lib(&ws, "leaf-3", "leaf-3", false);
    let leaf2 = invoke("check", None);
    assert_eq!(leaf2["actions"][0]["cargo_test"]["state"], warm_state);
    if cloned {
        assert_eq!(
            leaf2["rustc"]["workspace_test_hits"], 4,
            "consecutive leaf edit must also reuse unchanged units: {leaf2}"
        );
    }
    write_app_lib(&ws, "leaf-3b", "leaf-expected-mismatch", false);
    let leaf_fail = invoke("check", Some("leaf"));
    assert_eq!(leaf_fail["actions"][0]["cargo_test"]["state"], warm_state);
    write_app_lib(&ws, "leaf-4", "leaf-4", false);
    let leaf_recover = invoke("check", None);
    assert_eq!(
        leaf_recover["actions"][0]["cargo_test"]["state"],
        warm_state
    );
    if cloned {
        assert_eq!(
            leaf_recover["rustc"]["workspace_test_hits"], 4,
            "leaf recovery after failure must reuse unchanged units: {leaf_recover}"
        );
    }

    // 5. Same-length dependency edit in `ws-mid/src/inner.rs` -> caught! Then revert -> passes!
    fs::write(
        ws.join("crates/ws-mid/src/inner.rs"),
        "pub const MID_VAL: &str = \"mid-2\";\n",
    )
    .unwrap();
    let mid_fail = invoke("check", Some("mid_val"));
    assert_eq!(mid_fail["actions"][0]["cargo_test"]["state"], warm_state);
    fs::write(
        ws.join("crates/ws-mid/src/inner.rs"),
        "pub const MID_VAL: &str = \"mid-1\";\n",
    )
    .unwrap();
    write_app_lib(&ws, "leaf-5", "leaf-5", false);
    let mid_recover = invoke("check", None);
    assert_eq!(mid_recover["actions"][0]["cargo_test"]["state"], warm_state);

    // 6. Undeclared workspace build.rs `cargo:rustc-env` read (`bs_env.rs`) -> caught!
    fs::write(ws.join("bs_env.rs"), "env-2").unwrap();
    let env_fail = invoke("check", Some("bs_env"));
    assert_eq!(env_fail["actions"][0]["cargo_test"]["state"], warm_state);
    fs::write(ws.join("bs_env.rs"), "env-1").unwrap();
    write_app_lib(&ws, "leaf-6", "leaf-6", false);
    let env_recover = invoke("check", None);
    assert_eq!(env_recover["actions"][0]["cargo_test"]["state"], warm_state);

    // 7. Undeclared workspace build.rs `OUT_DIR` mutation (`bs_out.rs`, stdout unchanged!) -> caught!
    fs::write(ws.join("bs_out.rs"), "out-2").unwrap();
    let out_fail = invoke("check", Some("bs_out"));
    assert_eq!(out_fail["actions"][0]["cargo_test"]["state"], warm_state);
    fs::write(ws.join("bs_out.rs"), "out-1").unwrap();
    write_app_lib(&ws, "leaf-7", "leaf-7", false);
    let out_recover = invoke("check", None);
    assert_eq!(out_recover["actions"][0]["cargo_test"]["state"], warm_state);

    // 8. Compile-time `include_str!` inside workspace `build.rs` (`script_inc.rs`) -> caught!
    fs::write(ws.join("crates/ws-build-info/script_inc.rs"), "inc-2").unwrap();
    let inc_fail = invoke("check", Some("bs_env"));
    assert_eq!(inc_fail["actions"][0]["cargo_test"]["state"], warm_state);
    fs::write(ws.join("crates/ws-build-info/script_inc.rs"), "inc-1").unwrap();
    write_app_lib(&ws, "leaf-8", "leaf-8", false);
    let inc_recover = invoke("check", None);
    assert_eq!(inc_recover["actions"][0]["cargo_test"]["state"], warm_state);

    // 9. Undeclared workspace proc-macro read (`macro_secret.rs`) -> caught!
    fs::write(ws.join("macro_secret.rs"), "mac-2").unwrap();
    let mac_fail = invoke("check", Some("macro_val"));
    assert_eq!(mac_fail["actions"][0]["cargo_test"]["state"], warm_state);
    fs::write(ws.join("macro_secret.rs"), "mac-1").unwrap();
    write_app_lib(&ws, "leaf-9", "leaf-9", false);
    let mac_recover = invoke("check", None);
    assert_eq!(mac_recover["actions"][0]["cargo_test"]["state"], warm_state);

    // 10. A failed compile cannot publish a poisoned checkpoint. A clone
    // preserves the original, while a filesystem without CoW has consumed it.
    fs::write(
        ws.join("crates/ws-app/src/lib.rs"),
        "fn broken() { missing_function(); }\n",
    )
    .unwrap();
    let compile_fail = invoke("check", Some("E0425"));
    assert_eq!(
        compile_fail["actions"][0]["cargo_test"]["state"],
        warm_state
    );
    write_app_lib(&ws, "leaf-10", "leaf-10", false);
    let after_compile_fix = invoke("check", None);
    assert_eq!(
        after_compile_fix["actions"][0]["cargo_test"]["state"],
        if cloned { warm_state } else { "cold" }
    );

    // 11. Adding conflicting module path (`crates/ws-mid/src/inner/mod.rs`) -> E0761 caught!
    fs::create_dir(ws.join("crates/ws-mid/src/inner")).unwrap();
    fs::write(
        ws.join("crates/ws-mid/src/inner/mod.rs"),
        "pub const MID_VAL: &str = \"mid-1\";\n",
    )
    .unwrap();
    invoke("check", Some("E0761"));
    fs::remove_dir_all(ws.join("crates/ws-mid/src/inner")).unwrap();
    write_app_lib(&ws, "leaf-11", "leaf-11", false);
    invoke("check", None);

    // 12. Clean verification bypass (`--verify-macro-inputs`) skips cache and passes.
    let verified = run_anneal(
        &root,
        &store,
        &[
            "test",
            "//ws:ws[test:unit:ws-app]",
            "--exec-mode",
            "incremental",
            "--case",
            "check",
            "--verify-macro-inputs",
            "--json",
        ],
    );
    assert!(
        verified.status.success(),
        "verify failed:\n{}",
        String::from_utf8_lossy(&verified.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&verified.stdout).unwrap();
    assert_eq!(report["rustc"]["hits"], 0, "{report}");
    assert_eq!(report["actions"][0]["cache"], "none", "{report}");
}
