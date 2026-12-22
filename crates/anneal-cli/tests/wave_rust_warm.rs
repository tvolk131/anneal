//! Regression tests for wave-rust warm checkpoint optimizations:
//! - Safe pure deletions (referenced deletion fails compile; unreferenced deletion
//!   keeps unaffected workspace libraries Fresh and reconciles `test_sources`).
//! - Module conflict additions (`E0761`) still invalidate cleanly.
//! - Workspace build script (`OUT_DIR` + `cargo:rustc-env`) and workspace proc-macro
//!   invalidations remain sound.
//! - Private sandbox isolation: mutating deps and planting symlinks inside `target/`
//!   cannot poison the checkpoint or delete files outside the sandbox during parallel
//!   post-test cleanup.

mod common;
use common::run_with_wrapper as run_anneal;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn make_workspace(root: &Path, sentinel: &Path) -> PathBuf {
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

    fs::write(ws.join("bs_out.rs"), "out-1").unwrap();
    fs::write(ws.join("macro_secret.rs"), "mac-1").unwrap();

    // Populate >= 64 files under `crates/` so `test_sources` activates too.
    for i in 0..64 {
        fs::write(
            ws.join(format!("crates/ws-core/src/m{i:02}.rs")),
            format!("pub const M{i:02}: u32 = {i};\n"),
        )
        .unwrap();
    }
    // An unreferenced file inside `crates/ws-core/src/` to test pure deletion.
    fs::write(
        ws.join("crates/ws-core/src/unused_extra.rs"),
        "pub const UNUSED: u32 = 99;\n",
    )
    .unwrap();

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

    fs::write(
        ws.join("crates/ws-build-info/Cargo.toml"),
        "[package]\nname = \"ws-build-info\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        ws.join("crates/ws-build-info/build.rs"),
        r#"use std::{env, fs, path::PathBuf};
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let out_val = fs::read_to_string("../../bs_out.rs").unwrap();
    fs::write(out.join("gen.rs"), format!("{out_val:?}")).unwrap();
}
"#,
    )
    .unwrap();
    fs::write(
        ws.join("crates/ws-build-info/src/lib.rs"),
        r#"pub const BS_OUT: &str = include!(concat!(env!("OUT_DIR"), "/gen.rs"));"#,
    )
    .unwrap();

    fs::write(
        ws.join("crates/ws-core/Cargo.toml"),
        "[package]\nname = \"ws-core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\nws-build-info = { path = \"../ws-build-info\" }\nreg_core = \"0.1.0\"\n",
    )
    .unwrap();
    let mods: String = (0..64).map(|i| format!("pub mod m{i:02};\n")).collect();
    fs::write(
        ws.join("crates/ws-core/src/lib.rs"),
        format!(
            "{mods}\npub fn info() -> (&'static str, &'static str, u32) {{ \
             (ws_build_info::BS_OUT, reg_core::REG_TAG, m00::M00 + m63::M63) }}\n"
        ),
    )
    .unwrap();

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
         pub fn core_info() -> (&'static str, &'static str, u32) { ws_core::info() }\n",
    )
    .unwrap();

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

    fs::write(
        ws.join("crates/ws-app/Cargo.toml"),
        "[package]\nname = \"ws-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\nws-mid = { path = \"../ws-mid\" }\nws-codec = { path = \"../ws-codec\" }\n",
    )
    .unwrap();
    write_app_lib(&ws, "leaf-1", Some(sentinel));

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

fn write_app_lib(ws: &Path, tag: &str, plant_symlink_to: Option<&Path>) {
    let symlink_block = match plant_symlink_to {
        Some(target) => format!(
            r#"
    let exe = std::env::current_exe().unwrap();
    let deps = exe.parent().unwrap();
    for entry in std::fs::read_dir(deps).unwrap().flatten() {{
        if entry.file_name().to_string_lossy().starts_with("libws_core-") {{
            std::fs::write(entry.path(), "poison").unwrap();
        }}
    }}
    let _ = std::os::unix::fs::symlink({:?}, deps.join("escape-link"));
"#,
            target.display().to_string()
        ),
        None => String::new(),
    };
    fs::write(
        ws.join("crates/ws-app/src/lib.rs"),
        format!(
            r#"
#[test]
fn check() {{
    {symlink_block}
    let (bs_out, reg, sum) = ws_mid::core_info();
    assert_eq!(bs_out, "out-1", "bs_out");
    assert_eq!(reg, "reg-v1", "reg");
    assert_eq!(sum, 63, "sum");
    assert_eq!(ws_mid::MID_VAL, "mid-1", "mid");
    assert_eq!(ws_codec::macro_val(), "mac-1", "macro");
    assert_eq!("{tag}", "{tag}");
}}
"#
        ),
    )
    .unwrap();
}

#[test]
fn wave_rust_deletions_isolation_build_scripts_and_macros_remain_sound() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let store = tmp.path().join("store");
    let sentinel = tmp.path().join("outside-sentinel.txt");
    fs::write(&sentinel, b"must-survive").unwrap();
    let ws = make_workspace(&root, &sentinel);

    let cloned =
        cow_core::probe_cow_support(tmp.path(), tmp.path()).unwrap() == cow_core::CloneKind::Cloned;
    let warm_state = if cloned {
        "dependencies"
    } else {
        "incremental"
    };

    let invoke = |expect_fail: Option<&str>| -> serde_json::Value {
        let output = run_anneal(
            &root,
            &store,
            &[
                "test",
                "//ws:ws[test:unit:ws-app]",
                "--exec-mode",
                "incremental",
                "--case",
                "check",
                "--json",
                "-v",
            ],
        );
        assert_eq!(
            output.status.code(),
            Some(i32::from(expect_fail.is_some())),
            "expect_fail={expect_fail:?}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["actions"][0]["cache"], "none", "{report}");
        if let Some(needle) = expect_fail {
            assert!(
                report.to_string().contains(needle),
                "expected `{needle}` in {report}"
            );
        }
        report
    };

    // 1. Cold prime (also plants symlink + poisons deps in sandbox).
    let cold = invoke(None);
    assert_eq!(cold["actions"][0]["cargo_test"]["state"], "cold");
    assert_eq!(
        fs::read(&sentinel).unwrap(),
        b"must-survive",
        "parallel post-test target cleanup must never follow symlinks outside sandbox"
    );

    // 2. Delete an unreferenced `.rs` file -> unaffected workspace libraries stay Fresh!
    fs::remove_file(ws.join("crates/ws-core/src/unused_extra.rs")).unwrap();
    let after_unused_del = invoke(None);
    assert_eq!(
        after_unused_del["actions"][0]["cargo_test"]["state"],
        warm_state
    );
    if cloned {
        assert_eq!(
            after_unused_del["rustc"]["workspace_test_hits"], 0,
            "pure deletion of unreferenced .rs must keep unaffected crates Fresh: {after_unused_del}"
        );
    }

    // 3. Delete a referenced module (`crates/ws-mid/src/inner.rs`) -> must fail compile!
    fs::remove_file(ws.join("crates/ws-mid/src/inner.rs")).unwrap();
    let missing_mod = invoke(Some("file not found for module `inner`"));
    assert_eq!(missing_mod["actions"][0]["cargo_test"]["state"], warm_state);

    // Restore `inner.rs` and verify recovery.
    fs::write(
        ws.join("crates/ws-mid/src/inner.rs"),
        "pub const MID_VAL: &str = \"mid-1\";\n",
    )
    .unwrap();
    write_app_lib(&ws, "leaf-2", None);
    let recovered = invoke(None);
    // Without filesystem cloning, the failed compile consumed the old
    // checkpoint. Recovery must start cold and publish a fresh one.
    assert_eq!(
        recovered["actions"][0]["cargo_test"]["state"],
        if cloned { warm_state } else { "cold" }
    );

    // 4. Add a conflicting module (`crates/ws-mid/src/inner/mod.rs`) -> E0761 caught!
    fs::create_dir(ws.join("crates/ws-mid/src/inner")).unwrap();
    fs::write(
        ws.join("crates/ws-mid/src/inner/mod.rs"),
        "pub const MID_VAL: &str = \"mid-1\";\n",
    )
    .unwrap();
    invoke(Some("E0761"));
    fs::remove_dir_all(ws.join("crates/ws-mid/src/inner")).unwrap();

    // 5. Build script OUT_DIR mutation without stdout change -> caught!
    fs::write(ws.join("bs_out.rs"), "out-2").unwrap();
    invoke(Some("bs_out"));
    fs::write(ws.join("bs_out.rs"), "out-1").unwrap();

    // 6. Workspace proc-macro undeclared read -> caught!
    fs::write(ws.join("macro_secret.rs"), "mac-2").unwrap();
    invoke(Some("macro"));
    fs::write(ws.join("macro_secret.rs"), "mac-1").unwrap();
    write_app_lib(&ws, "leaf-3", None);
    invoke(None);
}
